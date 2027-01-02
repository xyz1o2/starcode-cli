//! LSP stdio 客户端：管理一个 LSP 子进程及其 stdio JSON-RPC 通道。
//!
//! 线程模型：两个后台 task——writer 从 `mpsc::Sender<String>` 取消息并写入子进程
//! stdin；reader 从 stdout 读取 `Content-Length` 帧，把响应按请求 id 分发给
//! `pending_requests`，把 `textDocument/publishDiagnostics` 通知写入 `diagnostics`。
//!
//! 错误处理：reader 遇到非法/超限帧头或读取失败时记录日志并结束任务（流已失步，
//! 不再尝试重新同步），同时关闭全部等待中的请求通道；等待响应的请求由
//! `LSP_REQUEST_TIMEOUT` 兜底，不会永久挂起。子进程启用 `kill_on_drop`，
//! `LspClient` 被丢弃（包括 `initialize` 失败返回）时子进程随之终止。

use lsp_types::{
    notification::{Initialized, Notification},
    request::{Initialize, Request},
    ClientCapabilities, Diagnostic, InitializeParams, Uri,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, Mutex};
use url::Url;

/// 单条 LSP 消息体允许的最大字节数（8 MiB）。
///
/// 长度完全由服务端声明，未设上限时超大 `Content-Length` 会触发无界分配并导致
/// 进程 OOM abort（`catch_unwind` 捕获不了 abort）。
const MAX_LSP_MESSAGE_BYTES: usize = 8 * 1024 * 1024;

/// 等待单个 LSP 请求响应的超时。
const LSP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// `Content-Length` 头前缀；与既有解析路径一致，只接受精确拼写。
const CONTENT_LENGTH_PREFIX: &str = "Content-Length: ";

/// 从原子计数器分配下一个请求 ID。
///
/// 只需要唯一且单调递增，`Relaxed` 足够；`initialize` 固定占用 0，因此计数器从 1 开始。
fn allocate_request_id(counter: &AtomicU64) -> u64 {
    counter.fetch_add(1, Ordering::Relaxed)
}

/// 解析 `Content-Length` 行；非法、为零或超过 [`MAX_LSP_MESSAGE_BYTES`] 时返回 `None`。
fn parse_content_length(line: &str) -> Option<usize> {
    let raw = line.strip_prefix(CONTENT_LENGTH_PREFIX)?;
    let len: usize = raw.trim().parse().ok()?;
    if len == 0 || len > MAX_LSP_MESSAGE_BYTES {
        return None;
    }
    Some(len)
}

/// 从 reader 读取一条完整的 LSP 消息体。
///
/// 返回 `Ok(None)` 表示流已结束（EOF）；`Err(reason)` 表示帧头非法/超限或读取失败，
/// 调用方应终止 reader 任务。`line` 是调用方复用的行缓冲。
async fn read_lsp_message<R>(reader: &mut R, line: &mut String) -> Result<Option<Vec<u8>>, String>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        line.clear();
        match reader.read_line(line).await {
            Ok(0) => return Ok(None),
            Ok(_) => {}
            Err(e) => return Err(format!("failed to read header line: {e}")),
        }

        if !line.starts_with(CONTENT_LENGTH_PREFIX) {
            // 非消息头行（例如其它 header 或空行）按原逻辑忽略，继续读下一行。
            continue;
        }

        let len = parse_content_length(line).ok_or_else(|| {
            // 截断后再进日志，避免异常服务端用超长行撑爆日志。
            let head: String = line.trim().chars().take(200).collect();
            format!("invalid or oversized Content-Length header, message dropped: {head}")
        })?;

        // Skip empty line
        line.clear();
        match reader.read_line(line).await {
            Ok(0) => return Ok(None),
            Ok(_) => {}
            Err(e) => return Err(format!("failed to read header terminator: {e}")),
        }

        // 用 try_reserve 替代 vec![0u8; len]：分配失败返回 Err 而不是 abort 进程。
        let mut buffer = Vec::new();
        if buffer.try_reserve_exact(len).is_err() {
            return Err(format!("failed to reserve {len} bytes for message body"));
        }
        buffer.resize(len, 0);
        reader
            .read_exact(&mut buffer)
            .await
            .map_err(|e| format!("failed to read message body: {e}"))?;

        return Ok(Some(buffer));
    }
}

/// 把一条已解析的 LSP 消息分发给等待中的请求或诊断缓存。
async fn dispatch_lsp_message(
    value: Value,
    pending_requests: &Mutex<HashMap<u64, mpsc::Sender<Value>>>,
    diagnostics: &Mutex<HashMap<Uri, Vec<Diagnostic>>>,
) {
    if let Some(id) = value.get("id").and_then(|v| v.as_u64()) {
        // 先取出发送端再 await，避免持锁等待通道容量。
        let tx = pending_requests.lock().await.remove(&id);
        if let Some(tx) = tx {
            // 接收端可能已超时放弃，发送失败时丢弃响应即可。
            let _ = tx.send(value).await;
        }
    } else if let Some(method) = value.get("method").and_then(|v| v.as_str()) {
        if method == "textDocument/publishDiagnostics" {
            if let Some(params) = value.get("params") {
                if let (Some(uri_str), Some(diags)) = (
                    params.get("uri").and_then(|v| v.as_str()),
                    params.get("diagnostics").and_then(|v| v.as_array()),
                ) {
                    if let Ok(uri) = Uri::from_str(uri_str) {
                        let parsed_diags: Vec<Diagnostic> = diags
                            .iter()
                            .filter_map(|d| serde_json::from_value(d.clone()).ok())
                            .collect();
                        diagnostics.lock().await.insert(uri, parsed_diags);
                    }
                }
            }
        }
    }
}

/// 等待请求响应，区分超时与通道关闭（服务端/reader 任务已结束）。
async fn recv_response(rx: &mut mpsc::Receiver<Value>, timeout: Duration) -> Result<Value, String> {
    match tokio::time::timeout(timeout, rx.recv()).await {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Err("No response from LSP server".to_string()),
        Err(_) => Err("LSP request timed out".to_string()),
    }
}

pub struct LspClient {
    writer_tx: mpsc::Sender<String>,
    pending_requests: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>,
    pub diagnostics: Arc<Mutex<HashMap<Uri, Vec<Diagnostic>>>>,
    /// 请求 ID 计数器；`initialize` 固定用 0，因此从 1 开始分配。
    next_request_id: AtomicU64,
    _child: Child,
}

impl LspClient {
    pub async fn new(server_path: &str, args: &[String]) -> Result<Self, String> {
        let root_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::new_with_root(server_path, args, root_dir).await
    }

    /// 分配下一个请求 ID，保证同一客户端的请求 ID 互不相同。
    fn next_id(&self) -> u64 {
        allocate_request_id(&self.next_request_id)
    }

    pub async fn new_with_root(
        server_path: &str,
        args: &[String],
        root_dir: PathBuf,
    ) -> Result<Self, String> {
        // kill_on_drop：tokio Child 默认 kill_on_drop(false)，若不加，则 `initialize`
        // 失败返回 Err 时 child 随局部变量 drop，LSP 子进程会变成孤儿继续驻留。
        let mut child = Command::new(server_path)
            .args(args)
            .current_dir(&root_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("Failed to spawn LSP server: {}", e))?;

        let mut stdin = child.stdin.take().ok_or("Failed to open stdin")?;
        let stdout = child.stdout.take().ok_or("Failed to open stdout")?;

        let (writer_tx, mut writer_rx) = mpsc::channel::<String>(32);
        let pending_requests = Arc::new(Mutex::new(HashMap::<u64, mpsc::Sender<Value>>::new()));
        let diagnostics = Arc::new(Mutex::new(HashMap::new()));

        // Writer task
        tokio::spawn(async move {
            while let Some(msg) = writer_rx.recv().await {
                let frame = format!("Content-Length: {}\r\n\r\n{}", msg.len(), msg);
                if stdin.write_all(frame.as_bytes()).await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
            }
        });

        // Reader task
        let pending_clone = pending_requests.clone();
        let diag_clone = diagnostics.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();

            loop {
                match read_lsp_message(&mut reader, &mut line).await {
                    Ok(Some(buffer)) => {
                        if let Ok(value) = serde_json::from_slice::<Value>(&buffer) {
                            dispatch_lsp_message(value, &pending_clone, &diag_clone).await;
                        }
                    }
                    Ok(None) => break,
                    Err(reason) => {
                        crate::utils::logging::append_agent_log_line(&format!(
                            "[LSP] reader stopped: {reason}"
                        ));
                        break;
                    }
                }
            }

            // reader 结束后流不可再用：清空 pending 表，让仍在等待的请求立即得到
            // 「No response from LSP server」，而不是等到超时。
            pending_clone.lock().await.clear();
        });

        let client = Self {
            writer_tx,
            pending_requests,
            diagnostics,
            next_request_id: AtomicU64::new(1),
            _child: child,
        };

        // Perform initialization
        client.initialize(&root_dir).await?;

        Ok(client)
    }

    async fn initialize(&self, root_dir: &Path) -> Result<(), String> {
        let root_url =
            Url::from_directory_path(root_dir).map_err(|_| "Invalid root path".to_string())?;
        let root_uri =
            Uri::from_str(root_url.as_str()).map_err(|e| format!("Invalid root URI: {}", e))?;

        let params = InitializeParams {
            process_id: Some(std::process::id()),
            capabilities: ClientCapabilities::default(),
            workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
                uri: root_uri,
                name: "root".to_string(),
            }]),
            ..Default::default()
        };

        // ID 0 for initialize
        let _result = self.send_request::<Initialize>(0, params).await?;

        self.send_notification::<Initialized>(lsp_types::InitializedParams {})
            .await?;

        Ok(())
    }

    pub async fn send_request<R>(&self, id: u64, params: R::Params) -> Result<Value, String>
    where
        R: Request,
    {
        let (tx, mut rx) = mpsc::channel(1);
        {
            let mut pending = self.pending_requests.lock().await;
            pending.insert(id, tx);
        }

        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": R::METHOD,
            "params": params
        });

        self.writer_tx
            .send(req.to_string())
            .await
            .map_err(|e| e.to_string())?;

        recv_response(&mut rx, LSP_REQUEST_TIMEOUT).await
    }

    pub async fn send_notification<N>(&self, params: N::Params) -> Result<(), String>
    where
        N: Notification,
    {
        let notif = json!({
            "jsonrpc": "2.0",
            "method": N::METHOD,
            "params": params
        });

        self.writer_tx
            .send(notif.to_string())
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn goto_definition(
        &self,
        url: Url,
        line: u32,
        character: u32,
    ) -> Result<Vec<lsp_types::Location>, String> {
        let uri = Uri::from_str(url.as_str()).map_err(|e| format!("Invalid URI: {}", e))?;
        let params = lsp_types::GotoDefinitionParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri },
                position: lsp_types::Position { line, character },
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };

        // 自增唯一 ID；旧实现用毫秒时间戳，同毫秒内并发请求会互相覆盖 pending 表
        let id = self.next_id();

        let response = self
            .send_request::<lsp_types::request::GotoDefinition>(id, params)
            .await?;

        if let Ok(location) = serde_json::from_value::<lsp_types::Location>(response.clone()) {
            Ok(vec![location])
        } else if let Ok(locations) =
            serde_json::from_value::<Vec<lsp_types::Location>>(response.clone())
        {
            Ok(locations)
        } else if let Ok(links) = serde_json::from_value::<Vec<lsp_types::LocationLink>>(response) {
            // Convert LocationLink to Location (simplified)
            Ok(links
                .into_iter()
                .map(|l| lsp_types::Location {
                    uri: l.target_uri,
                    range: l.target_range,
                })
                .collect())
        } else {
            // It might be null if no definition found
            Ok(vec![])
        }
    }

    pub async fn hover(
        &self,
        url: Url,
        line: u32,
        character: u32,
    ) -> Result<Option<lsp_types::Hover>, String> {
        let uri = Uri::from_str(url.as_str()).map_err(|e| format!("Invalid URI: {}", e))?;
        let params = lsp_types::HoverParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri },
                position: lsp_types::Position { line, character },
            },
            work_done_progress_params: Default::default(),
        };

        let id = self.next_id();

        let response = self
            .send_request::<lsp_types::request::HoverRequest>(id, params)
            .await?;

        if response.is_null() {
            return Ok(None);
        }

        serde_json::from_value(response).map_err(|e| e.to_string())
    }

    pub async fn references(
        &self,
        url: Url,
        line: u32,
        character: u32,
    ) -> Result<Vec<lsp_types::Location>, String> {
        let uri = Uri::from_str(url.as_str()).map_err(|e| format!("Invalid URI: {}", e))?;
        let params = lsp_types::ReferenceParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri },
                position: lsp_types::Position { line, character },
            },
            context: lsp_types::ReferenceContext {
                include_declaration: true,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };

        let id = self.next_id();

        let response = self
            .send_request::<lsp_types::request::References>(id, params)
            .await?;

        if response.is_null() {
            return Ok(vec![]);
        }

        serde_json::from_value(response).map_err(|e| e.to_string())
    }

    pub async fn document_symbol(
        &self,
        url: Url,
    ) -> Result<Vec<lsp_types::DocumentSymbol>, String> {
        let uri = Uri::from_str(url.as_str()).map_err(|e| format!("Invalid URI: {}", e))?;
        let params = lsp_types::DocumentSymbolParams {
            text_document: lsp_types::TextDocumentIdentifier { uri },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };

        let id = self.next_id();

        let response = self
            .send_request::<lsp_types::request::DocumentSymbolRequest>(id, params)
            .await?;

        if response.is_null() {
            return Ok(vec![]);
        }

        // Response can be DocumentSymbol[] or SymbolInformation[]
        if let Ok(symbols) =
            serde_json::from_value::<Vec<lsp_types::DocumentSymbol>>(response.clone())
        {
            Ok(symbols)
        } else if let Ok(infos) =
            serde_json::from_value::<Vec<lsp_types::SymbolInformation>>(response)
        {
            // Convert SymbolInformation to DocumentSymbol (lossy but usable structure)
            // Note: This is a simplification. DocumentSymbol is hierarchical, SymbolInformation is flat.
            // For now, we just map them flatly.
            Ok(infos
                .into_iter()
                .map(|info| {
                    #[allow(deprecated)]
                    lsp_types::DocumentSymbol {
                        name: info.name,
                        detail: None,
                        kind: info.kind,
                        tags: info.tags,
                        deprecated: info.deprecated,
                        range: info.location.range,
                        selection_range: info.location.range,
                        children: None,
                    }
                })
                .collect())
        } else {
            Ok(vec![])
        }
    }

    pub async fn workspace_symbol(
        &self,
        query: String,
    ) -> Result<Vec<lsp_types::SymbolInformation>, String> {
        let params = lsp_types::WorkspaceSymbolParams {
            query,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };

        let id = self.next_id();

        let response = self
            .send_request::<lsp_types::request::WorkspaceSymbolRequest>(id, params)
            .await?;

        if response.is_null() {
            return Ok(vec![]);
        }

        serde_json::from_value(response).map_err(|e| e.to_string())
    }

    pub async fn type_definition(
        &self,
        url: Url,
        line: u32,
        character: u32,
    ) -> Result<Vec<lsp_types::Location>, String> {
        let uri = Uri::from_str(url.as_str()).map_err(|e| format!("Invalid URI: {}", e))?;
        let params = lsp_types::GotoDefinitionParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri },
                position: lsp_types::Position { line, character },
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };

        let id = self.next_id();

        let response = self
            .send_request::<lsp_types::request::GotoTypeDefinition>(id, params)
            .await?;

        if let Ok(location) = serde_json::from_value::<lsp_types::Location>(response.clone()) {
            Ok(vec![location])
        } else if let Ok(locations) =
            serde_json::from_value::<Vec<lsp_types::Location>>(response.clone())
        {
            Ok(locations)
        } else if let Ok(links) = serde_json::from_value::<Vec<lsp_types::LocationLink>>(response) {
            Ok(links
                .into_iter()
                .map(|l| lsp_types::Location {
                    uri: l.target_uri,
                    range: l.target_range,
                })
                .collect())
        } else {
            Ok(vec![])
        }
    }

    pub async fn implementation(
        &self,
        url: Url,
        line: u32,
        character: u32,
    ) -> Result<Vec<lsp_types::Location>, String> {
        let uri = Uri::from_str(url.as_str()).map_err(|e| format!("Invalid URI: {}", e))?;
        let params = lsp_types::GotoDefinitionParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri },
                position: lsp_types::Position { line, character },
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };

        let id = self.next_id();

        let response = self
            .send_request::<lsp_types::request::GotoImplementation>(id, params)
            .await?;

        if let Ok(location) = serde_json::from_value::<lsp_types::Location>(response.clone()) {
            Ok(vec![location])
        } else if let Ok(locations) =
            serde_json::from_value::<Vec<lsp_types::Location>>(response.clone())
        {
            Ok(locations)
        } else if let Ok(links) = serde_json::from_value::<Vec<lsp_types::LocationLink>>(response) {
            Ok(links
                .into_iter()
                .map(|l| lsp_types::Location {
                    uri: l.target_uri,
                    range: l.target_range,
                })
                .collect())
        } else {
            Ok(vec![])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试夹具：把配置目录指向工作树内临时目录，并关闭日志。
    /// lib 套件单线程运行，且已有测试同样设置这两个变量。
    fn init_test_env() {
        let config_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join("lsp-client-tests");
        std::env::set_var("STAR_CONFIG_DIR", config_dir);
        std::env::set_var("STAR_LOG_ENABLED", "0");
    }

    #[test]
    fn allocate_request_id_is_strictly_increasing_and_unique() {
        init_test_env();
        let counter = AtomicU64::new(1);
        let ids: Vec<u64> = (0..1000).map(|_| allocate_request_id(&counter)).collect();
        assert_eq!(ids[0], 1, "第一个 ID 应为 1，给 initialize 的 0 留出");
        for pair in ids.windows(2) {
            assert!(
                pair[1] > pair[0],
                "ID 必须严格递增，但出现 {} -> {}",
                pair[0],
                pair[1]
            );
        }
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "ID 不得重复");
    }

    #[test]
    fn parse_content_length_accepts_valid_length() {
        init_test_env();
        assert_eq!(
            parse_content_length("Content-Length: 100\r\n"),
            Some(100),
            "合法 Content-Length 应解析为 100"
        );
    }

    #[test]
    fn parse_content_length_rejects_zero() {
        init_test_env();
        assert_eq!(
            parse_content_length("Content-Length: 0\r\n"),
            None,
            "零长度消息应被拒绝"
        );
    }

    #[test]
    fn parse_content_length_rejects_oversized() {
        init_test_env();
        assert_eq!(
            parse_content_length("Content-Length: 99999999999\r\n"),
            None,
            "超限 Content-Length 应被拒绝"
        );
        let over = format!("Content-Length: {}\r\n", MAX_LSP_MESSAGE_BYTES + 1);
        assert_eq!(parse_content_length(&over), None, "超过上限 1 字节也应拒绝");
        let at_limit = format!("Content-Length: {}\r\n", MAX_LSP_MESSAGE_BYTES);
        assert_eq!(
            parse_content_length(&at_limit),
            Some(MAX_LSP_MESSAGE_BYTES),
            "恰好等于上限应接受"
        );
    }

    #[test]
    fn parse_content_length_rejects_non_numeric() {
        init_test_env();
        assert_eq!(
            parse_content_length("Content-Length: abc\r\n"),
            None,
            "非数字 Content-Length 应被拒绝"
        );
        assert_eq!(
            parse_content_length("Content-Length: -5\r\n"),
            None,
            "负数 Content-Length 应被拒绝"
        );
    }

    #[test]
    fn parse_content_length_ignores_other_headers() {
        init_test_env();
        assert_eq!(
            parse_content_length("X-Foo: 1\r\n"),
            None,
            "非 Content-Length 头应返回 None"
        );
    }

    fn framed(body: &str) -> String {
        format!("Content-Length: {}\r\n\r\n{}", body.len(), body)
    }

    #[tokio::test]
    async fn read_lsp_message_parses_multiple_frames() {
        init_test_env();
        let mut input = Vec::new();
        input.extend_from_slice(framed(r#"{"jsonrpc":"2.0","id":1,"result":null}"#).as_bytes());
        input.extend_from_slice(
            framed(r#"{"jsonrpc":"2.0","method":"x/y","params":{}}"#).as_bytes(),
        );
        let mut reader = BufReader::new(&input[..]);
        let mut line = String::new();

        let first = read_lsp_message(&mut reader, &mut line)
            .await
            .expect("第一帧应解析成功")
            .expect("第一帧应存在");
        let first: Value = serde_json::from_slice(&first).expect("第一帧应是合法 JSON");
        assert_eq!(first.get("id").and_then(Value::as_u64), Some(1));

        let second = read_lsp_message(&mut reader, &mut line)
            .await
            .expect("第二帧应解析成功")
            .expect("第二帧应存在");
        let second: Value = serde_json::from_slice(&second).expect("第二帧应是合法 JSON");
        assert_eq!(second.get("method").and_then(Value::as_str), Some("x/y"));

        assert!(
            read_lsp_message(&mut reader, &mut line)
                .await
                .expect("EOF 不是错误")
                .is_none(),
            "流结束后应返回 Ok(None)"
        );
    }

    #[tokio::test]
    async fn read_lsp_message_rejects_oversized_header_without_allocating() {
        init_test_env();
        let input = b"Content-Length: 99999999999\r\n\r\n";
        let mut reader = BufReader::new(&input[..]);
        let mut line = String::new();

        let result = read_lsp_message(&mut reader, &mut line).await;
        let reason = result.err().expect("超限帧头应返回错误");
        assert!(
            reason.contains("oversized"),
            "错误信息应说明帧头非法/超限，实际为: {reason}"
        );
    }

    #[tokio::test]
    async fn dispatch_routes_response_by_id_and_stores_diagnostics() {
        init_test_env();
        let pending: Mutex<HashMap<u64, mpsc::Sender<Value>>> = Mutex::new(HashMap::new());
        let diagnostics: Mutex<HashMap<Uri, Vec<Diagnostic>>> = Mutex::new(HashMap::new());

        let (tx, mut rx) = mpsc::channel(1);
        pending.lock().await.insert(7, tx);
        dispatch_lsp_message(
            json!({"jsonrpc":"2.0","id":7,"result":{"ok":true}}),
            &pending,
            &diagnostics,
        )
        .await;
        let response = rx.recv().await.expect("响应应送达等待中的请求");
        assert_eq!(response["result"]["ok"], Value::Bool(true));
        assert!(
            pending.lock().await.is_empty(),
            "响应送达后应移出 pending 表"
        );

        let uri = "file:///tmp/a.rs";
        dispatch_lsp_message(
            json!({
                "jsonrpc":"2.0",
                "method":"textDocument/publishDiagnostics",
                "params":{"uri": uri, "diagnostics":[{
                    "range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},
                    "severity":1,
                    "message":"boom"
                }]}
            }),
            &pending,
            &diagnostics,
        )
        .await;
        let stored = diagnostics.lock().await;
        let entry = stored
            .get(&Uri::from_str(uri).expect("测试 URI 应合法"))
            .expect("诊断应按 URI 写入缓存");
        assert_eq!(entry.len(), 1, "应写入 1 条诊断");
        assert_eq!(entry[0].message, "boom");
    }

    #[tokio::test]
    async fn recv_response_times_out_when_no_response_arrives() {
        init_test_env();
        // 发送端保留但从不发送：模拟服务端不回包。
        let (_tx, mut rx) = mpsc::channel::<Value>(1);
        let err = recv_response(&mut rx, Duration::from_millis(20))
            .await
            .expect_err("无响应时应超时");
        assert_eq!(err, "LSP request timed out");
    }

    #[tokio::test]
    async fn recv_response_reports_closed_channel() {
        init_test_env();
        let (tx, mut rx) = mpsc::channel::<Value>(1);
        drop(tx);
        let err = recv_response(&mut rx, Duration::from_secs(1))
            .await
            .expect_err("发送端关闭后不应得到响应");
        assert_eq!(err, "No response from LSP server");
    }
}

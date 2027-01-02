use crate::core::mcp::types::{McpError, TransportConfig};
use crate::core::tools::mcp_auth::{parse_www_authenticate, McpOAuthState};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

/// 单条 MCP 消息（stdio 单行、HTTP 响应体）允许的最大字节数。
/// 超出即拒绝，避免恶意或故障服务器用超长消息把进程读爆内存。
const MAX_MCP_MESSAGE_BYTES: usize = 8 * 1024 * 1024;

/// 纯函数：消息负载字节数是否在上限内（上限本身允许）。
fn mcp_message_within_limit(len: usize) -> bool {
    len <= MAX_MCP_MESSAGE_BYTES
}

/// 有界读取一行的结果。
enum BoundedLine {
    /// 读到 EOF 且没有剩余数据。
    Eof,
    /// 完整的一行（含结尾换行符，若有）。
    Line(Vec<u8>),
    /// 该行负载超过上限。
    TooLong,
}

/// 从带缓冲的异步读端读取一行，负载（不含换行符）不得超过 [`MAX_MCP_MESSAGE_BYTES`]。
///
/// - 返回 `TooLong` 时，若 `drain_overflow` 为 true 会继续丢弃该行剩余字节直到换行，
///   保持流对齐（用于 stderr 日志这类可以继续读的场景）；为 false 时立即返回、
///   不再消耗读端（用于 stdio 消息通道，调用方会因此结束读取任务）。
async fn read_bounded_line<R>(reader: &mut R, drain_overflow: bool) -> std::io::Result<BoundedLine>
where
    R: AsyncBufRead + Unpin,
{
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if buf.is_empty() {
                BoundedLine::Eof
            } else {
                BoundedLine::Line(buf)
            });
        }
        let newline = available.iter().position(|&b| b == b'\n');
        let consumed = newline.map(|pos| pos + 1).unwrap_or(available.len());
        let payload_len = if newline.is_some() {
            consumed - 1
        } else {
            consumed
        };
        if !mcp_message_within_limit(payload_len)
            || !mcp_message_within_limit(buf.len().saturating_add(payload_len))
        {
            if !drain_overflow {
                return Ok(BoundedLine::TooLong);
            }
            reader.consume(consumed);
            if newline.is_none() {
                loop {
                    let avail = reader.fill_buf().await?;
                    if avail.is_empty() {
                        break;
                    }
                    match avail.iter().position(|&b| b == b'\n') {
                        Some(pos) => {
                            reader.consume(pos + 1);
                            break;
                        }
                        None => {
                            let n = avail.len();
                            reader.consume(n);
                        }
                    }
                }
            }
            return Ok(BoundedLine::TooLong);
        }
        buf.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(BoundedLine::Line(buf));
        }
    }
}

/// 有界读取 HTTP 响应体：先看 `Content-Length`，再按块累加，超限即返回 `Err`。
async fn read_http_body_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, McpError> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(format!(
                "MCP HTTP response body exceeds limit (Content-Length: {} bytes > {} bytes)",
                len, max_bytes
            )
            .into());
        }
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Failed to read response body: {}", e))?
    {
        let next_len = body.len().saturating_add(chunk.len());
        if next_len > max_bytes {
            return Err(
                format!("MCP HTTP response body exceeds limit ({} bytes)", max_bytes).into(),
            );
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[async_trait]
pub trait Transport: Send + Sync {
    async fn start(&self) -> Result<(), McpError>;
    async fn send(&self, message: Value) -> Result<(), McpError>;
    /// 独立控制发送路径。默认复用普通发送；stdio 的发送只短暂占用外层状态锁，
    /// 取到写入端Arc后立即释放外层锁，因此等待响应时取消通知仍能被写出。
    async fn send_control(&self, message: Value) -> Result<(), McpError> {
        self.send(message).await
    }
    async fn receive(&self) -> Result<Option<Value>, McpError>;
    async fn close(&self) -> Result<(), McpError>;
}

struct StdioTransportState {
    child: Option<Child>,
    stdin: Option<Arc<Mutex<ChildStdin>>>,
    reader: Option<Arc<Mutex<BufReader<ChildStdout>>>>,
}

pub struct StdioTransport {
    config: TransportConfig,
    state: Arc<Mutex<StdioTransportState>>,
}

impl StdioTransport {
    pub fn new(config: &TransportConfig) -> Result<Self, McpError> {
        Ok(Self {
            config: config.clone(),
            state: Arc::new(Mutex::new(StdioTransportState {
                child: None,
                stdin: None,
                reader: None,
            })),
        })
    }
}

#[async_trait]
impl Transport for StdioTransport {
    async fn start(&self) -> Result<(), McpError> {
        let mut state = self.state.lock().await;
        if state.child.is_some() {
            return Ok(());
        }

        let cmd_str = self
            .config
            .command
            .clone()
            .ok_or("No command specified for stdio transport")?;
        let args = self.config.args.clone().unwrap_or_default();
        let env = self.config.env.clone().unwrap_or_default();

        let mut cmd = Command::new(cmd_str);
        cmd.kill_on_drop(true);
        cmd.args(args);
        cmd.envs(env);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        // On Windows, we might need to set creation flags to avoid popping up windows
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn process: {}", e))?;
        let stdin = child.stdin.take().ok_or("Failed to open stdin")?;
        let stdout = child.stdout.take().ok_or("Failed to open stdout")?;
        let reader = BufReader::new(stdout);

        // Drain stderr into debug log so npm/npx errors don't leak to the terminal
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                loop {
                    match read_bounded_line(&mut reader, true).await {
                        Ok(BoundedLine::Eof) => break,
                        Ok(BoundedLine::Line(bytes)) => {
                            let line = String::from_utf8_lossy(&bytes);
                            crate::utils::logging::append_debug_log_line(&format!(
                                "[MCP-stderr] {}",
                                line.trim()
                            ));
                        }
                        Ok(BoundedLine::TooLong) => {
                            crate::utils::logging::append_debug_log_line(&format!(
                                "[MCP-stderr] <line exceeded {} bytes, truncated>",
                                MAX_MCP_MESSAGE_BYTES
                            ));
                        }
                        Err(_) => break,
                    }
                }
            });
        }

        state.child = Some(child);
        state.stdin = Some(Arc::new(Mutex::new(stdin)));
        state.reader = Some(Arc::new(Mutex::new(reader)));

        Ok(())
    }

    async fn send(&self, message: Value) -> Result<(), McpError> {
        let stdin = {
            let state = self.state.lock().await;
            state.stdin.clone().ok_or("Not connected")?
        };

        let mut json_str = serde_json::to_string(&message)?;
        json_str.push('\n');

        let mut stdin = stdin.lock().await;
        stdin.write_all(json_str.as_bytes()).await?;
        stdin.flush().await?;

        Ok(())
    }

    async fn receive(&self) -> Result<Option<Value>, McpError> {
        let reader = {
            let state = self.state.lock().await;
            state.reader.clone().ok_or("Not connected")?
        };

        let bytes = match read_bounded_line(&mut *reader.lock().await, false).await? {
            BoundedLine::Eof => return Ok(None), // EOF
            BoundedLine::Line(bytes) => bytes,
            BoundedLine::TooLong => {
                return Err(format!(
                    "MCP message exceeds limit ({} bytes)",
                    MAX_MCP_MESSAGE_BYTES
                )
                .into());
            }
        };
        let line = String::from_utf8_lossy(&bytes);

        let value: Value = serde_json::from_str(line.trim_end_matches(['\r', '\n']))
            .map_err(|e| format!("Failed to parse JSON: {} | Line: {}", e, line))?;
        Ok(Some(value))
    }

    async fn close(&self) -> Result<(), McpError> {
        let mut state = self.state.lock().await;
        if let Some(mut child) = state.child.take() {
            let _ = child.kill().await;
        }
        state.stdin = None;
        state.reader = None;
        Ok(())
    }
}

use futures::StreamExt;
use reqwest_eventsource::{Event, EventSource};

fn parse_sse_data(text: &str) -> Vec<Value> {
    let mut results = Vec::new();
    let mut data_parts: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(data) = line.strip_prefix("data: ") {
            data_parts.push(data.to_string());
        } else if line.is_empty() && !data_parts.is_empty() {
            let joined = data_parts.join("");
            if let Ok(v) = serde_json::from_str::<Value>(&joined) {
                results.push(v);
            }
            data_parts.clear();
        }
    }
    if !data_parts.is_empty() {
        let joined = data_parts.join("");
        if let Ok(v) = serde_json::from_str::<Value>(&joined) {
            results.push(v);
        }
    }
    results
}

pub struct SseTransport {
    config: TransportConfig,
    client: reqwest::Client,
    event_source: Arc<Mutex<Option<EventSource>>>,
    post_endpoint: Arc<Mutex<Option<String>>>,
    oauth_state: Arc<Mutex<Option<McpOAuthState>>>,
}

impl SseTransport {
    pub fn new(config: &TransportConfig) -> Result<Self, McpError> {
        Ok(Self {
            config: config.clone(),
            client: reqwest::Client::new(),
            event_source: Arc::new(Mutex::new(None)),
            post_endpoint: Arc::new(Mutex::new(None)),
            oauth_state: Arc::new(Mutex::new(None)),
        })
    }

    pub async fn set_oauth_state(&self, state: McpOAuthState) {
        *self.oauth_state.lock().await = Some(state);
    }

    pub async fn get_oauth_state(&self) -> Option<McpOAuthState> {
        self.oauth_state.lock().await.clone()
    }

    fn build_auth_header(oauth_state: &Option<McpOAuthState>) -> Option<String> {
        oauth_state.as_ref().and_then(|s| {
            if s.has_valid_token() {
                s.access_token.as_ref().map(|t| format!("Bearer {}", t))
            } else {
                None
            }
        })
    }

    async fn handle_401_response(&self, url: &str, resp: &reqwest::Response) -> McpError {
        let www_auth = resp
            .headers()
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let params = parse_www_authenticate(&www_auth);

        let mut state = McpOAuthState::new(self.config.url.clone().unwrap_or_default());
        state.auth_url = params.get("authorization_uri").cloned().or_else(|| {
            if !www_auth.is_empty() {
                Some(format!(
                    "{}{}",
                    url.trim_end_matches('/'),
                    "/.well-known/oauth-authorization-server"
                ))
            } else {
                None
            }
        });
        state.token_url = params.get("token_uri").cloned();
        state.client_id = params.get("client_id").cloned();
        state.scopes = params
            .get("scope")
            .map(|s| s.split(' ').map(String::from).collect())
            .unwrap_or_default();

        *self.oauth_state.lock().await = Some(state.clone());

        format!(
            "MCP OAuth required for '{}'. Auth URL: {}",
            self.config.url.clone().unwrap_or_default(),
            state.auth_url.unwrap_or_else(|| "unknown".to_string())
        )
        .into()
    }
}

#[async_trait]
impl Transport for SseTransport {
    async fn start(&self) -> Result<(), McpError> {
        let url = self
            .config
            .url
            .as_ref()
            .ok_or("No URL specified for SSE transport")?;

        // Note: reqwest-eventsource 0.5 uses reqwest 0.11 internally.
        // Auth headers for SSE connection are passed via URL query params or
        // handled at the HTTP transport level. The POST endpoint (send) uses
        // the main reqwest 0.12 client with proper auth headers.
        let es = EventSource::get(url);

        let mut event_source_guard = self.event_source.lock().await;
        *event_source_guard = Some(es);

        Ok(())
    }

    async fn send(&self, message: Value) -> Result<(), McpError> {
        let endpoint = {
            let guard = self.post_endpoint.lock().await;
            guard.clone()
        };

        let post_url = if let Some(ep) = endpoint {
            if ep.starts_with("http") {
                ep
            } else {
                let base_url = self.config.url.as_ref().ok_or("Base URL missing")?;
                let base = reqwest::Url::parse(base_url)
                    .map_err(|e| format!("Invalid base URL: {}", e))?;
                base.join(&ep)
                    .map_err(|e| format!("Invalid endpoint URL: {}", e))?
                    .to_string()
            }
        } else {
            return Err("SSE endpoint not yet received from server".into());
        };

        let mut req = self.client.post(&post_url).json(&message);
        if let Some(auth) = Self::build_auth_header(&self.oauth_state.lock().await.clone()) {
            req = req.header(reqwest::header::AUTHORIZATION, auth);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| format!("Failed to send POST request: {}", e))?;

        if resp.status().as_u16() == 401 {
            return Err(self.handle_401_response(&post_url, &resp).await);
        }

        if !resp.status().is_success() {
            return Err(format!("POST request failed with status: {}", resp.status()).into());
        }

        Ok(())
    }

    async fn receive(&self) -> Result<Option<Value>, McpError> {
        let mut es_guard = self.event_source.lock().await;
        let es = es_guard.as_mut().ok_or("EventSource not initialized")?;

        loop {
            let event = match es.next().await {
                Some(Ok(event)) => event,
                Some(Err(e)) => return Err(format!("SSE error: {}", e).into()),
                None => return Ok(None),
            };

            match event {
                Event::Open => continue,
                Event::Message(message) => {
                    if message.event == "endpoint" {
                        let mut ep_guard = self.post_endpoint.lock().await;
                        *ep_guard = Some(message.data);
                        continue;
                    } else if message.event == "message" {
                        let value: Value = serde_json::from_str(&message.data)
                            .map_err(|e| format!("Failed to parse SSE JSON: {}", e))?;
                        return Ok(Some(value));
                    }
                }
            }
        }
    }

    async fn close(&self) -> Result<(), McpError> {
        let mut es_guard = self.event_source.lock().await;
        if let Some(mut es) = es_guard.take() {
            es.close();
        }
        Ok(())
    }
}

pub struct StreamableHttpTransport {
    config: TransportConfig,
    client: reqwest::Client,
    session_id: Arc<Mutex<Option<String>>>,
    buffer: Arc<Mutex<VecDeque<Value>>>,
    oauth_state: Arc<Mutex<Option<McpOAuthState>>>,
}

impl StreamableHttpTransport {
    pub fn new(config: &TransportConfig) -> Result<Self, McpError> {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(hdrs) = &config.headers {
            for (k, v) in hdrs {
                let name = reqwest::header::HeaderName::from_bytes(k.as_bytes())
                    .map_err(|e| format!("Invalid header name {}: {}", k, e))?;
                let mut val = reqwest::header::HeaderValue::from_str(v)
                    .map_err(|e| format!("Invalid header value for {}: {}", k, e))?;
                val.set_sensitive(true);
                headers.insert(name, val);
            }
        }
        let mut client = reqwest::Client::builder();
        if !headers.is_empty() {
            // 任意自定义头都可能携带凭据，不能随跨源跳转发送。
            let limit = reqwest::redirect::Policy::default();
            client = client.redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt
                    .previous()
                    .first()
                    .is_some_and(|origin| origin.origin() != attempt.url().origin())
                {
                    attempt.stop()
                } else {
                    limit.redirect(attempt)
                }
            }));
        }
        let client = client
            .default_headers(headers)
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|e| format!("Failed to build HTTP client: {}", e))?;
        Ok(Self {
            config: config.clone(),
            client,
            session_id: Arc::new(Mutex::new(None)),
            buffer: Arc::new(Mutex::new(VecDeque::new())),
            oauth_state: Arc::new(Mutex::new(None)),
        })
    }

    pub async fn set_oauth_state(&self, state: McpOAuthState) {
        *self.oauth_state.lock().await = Some(state);
    }

    pub async fn get_oauth_state(&self) -> Option<McpOAuthState> {
        self.oauth_state.lock().await.clone()
    }

    fn build_auth_header(oauth_state: &Option<McpOAuthState>) -> Option<String> {
        oauth_state.as_ref().and_then(|s| {
            if s.has_valid_token() {
                s.access_token.as_ref().map(|t| format!("Bearer {}", t))
            } else {
                None
            }
        })
    }

    async fn handle_401_response(&self, resp: &reqwest::Response) -> McpError {
        let url = self.config.url.clone().unwrap_or_default();
        let www_auth = resp
            .headers()
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let params = parse_www_authenticate(&www_auth);

        let mut state = McpOAuthState::new(url.clone());
        state.auth_url = params.get("authorization_uri").cloned().or_else(|| {
            if !www_auth.is_empty() {
                Some(format!(
                    "{}{}",
                    url.trim_end_matches('/'),
                    "/.well-known/oauth-authorization-server"
                ))
            } else {
                None
            }
        });
        state.token_url = params.get("token_uri").cloned();
        state.client_id = params.get("client_id").cloned();
        state.scopes = params
            .get("scope")
            .map(|s| s.split(' ').map(String::from).collect())
            .unwrap_or_default();

        *self.oauth_state.lock().await = Some(state.clone());

        format!(
            "MCP OAuth required for '{}'. Auth URL: {}",
            url,
            state.auth_url.unwrap_or_else(|| "unknown".to_string())
        )
        .into()
    }
}

#[async_trait]
impl Transport for StreamableHttpTransport {
    async fn start(&self) -> Result<(), McpError> {
        Ok(())
    }

    async fn send(&self, message: Value) -> Result<(), McpError> {
        let url = self
            .config
            .url
            .as_ref()
            .ok_or("No URL specified for streamable_http transport")?;

        let session_id = self.session_id.lock().await.clone();

        let mut req = self
            .client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(&message);

        if let Some(sid) = session_id {
            req = req.header("Mcp-Session-Id", sid);
        }

        if let Some(auth) = Self::build_auth_header(&self.oauth_state.lock().await.clone()) {
            req = req.header(reqwest::header::AUTHORIZATION, auth);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| format!("HTTP POST failed: {}", e))?;

        if resp.status().as_u16() == 401 {
            return Err(self.handle_401_response(&resp).await);
        }

        let status = resp.status();

        if let Some(sid_val) = resp.headers().get("Mcp-Session-Id") {
            if let Ok(sid_str) = sid_val.to_str() {
                *self.session_id.lock().await = Some(sid_str.to_string());
            }
        }

        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let mut buf = self.buffer.lock().await;
        let body = read_http_body_bounded(resp, MAX_MCP_MESSAGE_BYTES).await?;
        if content_type.contains("text/event-stream") {
            let text = String::from_utf8_lossy(&body);
            for v in parse_sse_data(&text) {
                buf.push_back(v);
            }
        } else if !body.is_empty() {
            let v: Value = serde_json::from_slice(&body)
                .map_err(|e| format!("Failed to parse JSON response: {}", e))?;
            buf.push_back(v);
        }

        if !status.is_success() && status.as_u16() != 202 {
            return Err(format!("HTTP POST failed with status: {}", status).into());
        }

        Ok(())
    }

    async fn receive(&self) -> Result<Option<Value>, McpError> {
        loop {
            let message = self.buffer.lock().await.pop_front();
            if let Some(message) = message {
                return Ok(Some(message));
            }
            // HTTP 请求是逐次 POST：没有后台推送时缓冲区为空是正常的，
            // 不能把它当作连接关闭，否则读取任务会永久退出。
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    async fn close(&self) -> Result<(), McpError> {
        *self.session_id.lock().await = None;
        self.buffer.lock().await.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_control_send_is_not_blocked_by_pending_receive() {
        let config: TransportConfig = serde_json::from_value(serde_json::json!({
            "type": "stdio",
            "command": "sh",
            "args": ["-c", "while IFS= read -r line; do printf '%s\\n' \"$line\"; done"]
        }))
        .unwrap();
        let transport = StdioTransport::new(&config).unwrap();
        transport.start().await.unwrap();

        let receive_transport = StdioTransport {
            config: transport.config.clone(),
            state: transport.state.clone(),
        };
        let receiver = tokio::spawn(async move { receive_transport.receive().await });

        tokio::task::yield_now().await;
        tokio::time::timeout(Duration::from_secs(2), transport.send_control(serde_json::json!({"method": "notifications/cancelled", "params": {"requestId": 7}})))
            .await
            .expect("control send must complete while receive is pending")
            .expect("control send should succeed");

        let received = tokio::time::timeout(Duration::from_secs(2), receiver)
            .await
            .expect("receive should complete after control send")
            .expect("receiver task should not panic")
            .expect("receive should return a value");
        let value = received.expect("receive should yield a JSON message");
        assert_eq!(value["method"], "notifications/cancelled");
        assert_eq!(value["params"]["requestId"], 7);
        transport.close().await.unwrap();
    }

    #[tokio::test]
    async fn http_headers_reach_the_configured_origin_but_not_a_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect = other.local_addr().unwrap();
        let config = serde_json::from_value(serde_json::json!({
            "type": "http", "url": url, "headers": {"X-Fixture": "fixture-value"}
        }))
        .unwrap();
        let transport = StreamableHttpTransport::new(&config).unwrap();
        let origin = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut found = false;
            loop {
                let mut line = String::new();
                assert!(socket.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("X-Fixture") {
                        assert_eq!(value.trim(), "fixture-value");
                        found = true;
                    }
                }
            }
            assert!(found);
            socket.get_mut().write_all(format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{redirect}/mcp\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ).as_bytes()).await.unwrap();
        };
        let request = async {
            let error = transport.send(serde_json::json!({})).await.unwrap_err();
            assert!(error.to_string().contains("307"));
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                _ = async { tokio::join!(origin, request); } => {},
                connection = other.accept() => panic!("cross-origin redirect followed: {}", connection.is_ok()),
            }
        }).await.expect("HTTP fixture timed out");
    }

    #[test]
    fn mcp_message_limit_boundary() {
        assert!(mcp_message_within_limit(0));
        assert!(mcp_message_within_limit(MAX_MCP_MESSAGE_BYTES));
        assert!(!mcp_message_within_limit(MAX_MCP_MESSAGE_BYTES + 1));
        assert_eq!(MAX_MCP_MESSAGE_BYTES, 8 * 1024 * 1024);
    }

    #[tokio::test]
    async fn bounded_line_accepts_line_at_limit_and_rejects_over_limit() {
        let exact = vec![b'a'; MAX_MCP_MESSAGE_BYTES];
        let mut reader = BufReader::new(&exact[..]);
        match read_bounded_line(&mut reader, false).await.unwrap() {
            BoundedLine::Line(bytes) => assert_eq!(bytes.len(), MAX_MCP_MESSAGE_BYTES),
            _ => panic!("line at limit must be accepted"),
        }

        let mut over = vec![b'a'; MAX_MCP_MESSAGE_BYTES + 1];
        over.push(b'\n');
        let mut reader = BufReader::new(&over[..]);
        assert!(matches!(
            read_bounded_line(&mut reader, false).await.unwrap(),
            BoundedLine::TooLong
        ));

        let mut empty = BufReader::new(&b""[..]);
        assert!(matches!(
            read_bounded_line(&mut empty, false).await.unwrap(),
            BoundedLine::Eof
        ));
    }

    #[tokio::test]
    async fn bounded_line_drains_oversized_line_and_keeps_stream_aligned() {
        let mut data = vec![b'x'; MAX_MCP_MESSAGE_BYTES + 10];
        data.push(b'\n');
        data.extend_from_slice(b"ok\n");
        let mut reader = BufReader::new(&data[..]);
        assert!(matches!(
            read_bounded_line(&mut reader, true).await.unwrap(),
            BoundedLine::TooLong
        ));
        match read_bounded_line(&mut reader, true).await.unwrap() {
            BoundedLine::Line(bytes) => assert_eq!(bytes, b"ok\n"),
            _ => panic!("next line must remain readable after draining"),
        }
    }

    #[tokio::test]
    async fn http_body_limit_rejects_declared_and_streamed_oversize() {
        async fn serve_once(response: Vec<u8>) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut req_buf = [0u8; 4096];
                let _ = socket.read(&mut req_buf).await;
                let _ = socket.write_all(&response).await;
            });
            format!("http://{}/", addr)
        }

        // 声明的 Content-Length 超过上限：不读 body 直接拒绝。
        let url = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 999999999\r\nConnection: close\r\n\r\n{}".to_vec(),
        )
        .await;
        let resp = reqwest::Client::new().get(&url).send().await.unwrap();
        let err = read_http_body_bounded(resp, 16).await.unwrap_err();
        assert!(err.to_string().contains("exceeds limit"));

        // 未声明长度（chunked）的流式 body 超限：累加时拒绝。
        let mut chunked = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        for _ in 0..8 {
            chunked.extend_from_slice(b"10\r\n0123456789abcdef\r\n");
        }
        chunked.extend_from_slice(b"0\r\n\r\n");
        let url = serve_once(chunked).await;
        let resp = reqwest::Client::new().get(&url).send().await.unwrap();
        let err = read_http_body_bounded(resp, 64).await.unwrap_err();
        assert!(err.to_string().contains("exceeds limit"));

        // 上限内的小 body 正常返回。
        let url = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec(),
        )
        .await;
        let resp = reqwest::Client::new().get(&url).send().await.unwrap();
        assert_eq!(read_http_body_bounded(resp, 64).await.unwrap(), b"{}");
    }
}

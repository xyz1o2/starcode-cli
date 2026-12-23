//! MCP 返回层的结果预算：注册工具与动态工具共用，不改变远端参数或请求生命周期。
//! 小结果保留原来的文本/JSON 展示；超限结果原子发布到当前调用方 Storage，事件只带
//! 有界预览与读取凭据。磁盘写入使用 blocking worker，取消和 future 丢弃会协作停止；
//! 仅完整文件可以公开，不把保存失败说成远端失败或宣称远端已停止。

use super::types::{McpError, McpJsonRpcError};
use crate::core::config::storage::Storage;
use crate::core::i18n;
use crate::core::tools::tools::{ToolError, ToolResult};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

const WRITE_CHUNK_BYTES: usize = 64 * 1024;
const READABLE_LINE_BYTES: usize = 1000;
const MAX_ERROR_CHARS: usize = 384;

#[derive(Clone, Copy)]
pub(crate) enum ResultView {
    Json,
    Text,
}

/// 两个调用入口必须使用同一结果预算，而不是只在 provider 请求前截断正文。
pub(crate) async fn prepare_result(
    result: Result<Value, McpError>,
    view: ResultView,
    storage: Option<&Storage>,
    registered_name: &str,
    signal: Option<&CancellationToken>,
) -> ToolResult {
    let limit = crate::core::tools::result_budget::default_max_result_size(registered_name);
    prepare_with_limit(result, view, storage, limit, signal).await
}

async fn prepare_with_limit(
    result: Result<Value, McpError>,
    view: ResultView,
    storage: Option<&Storage>,
    limit: usize,
    signal: Option<&CancellationToken>,
) -> ToolResult {
    let (value, execution_error, received) = match result {
        Ok(value) => (value, None, true),
        Err(error) => {
            let message = error.to_string();
            // 协议错误的 data 也可能很大；保留真实字段，不把协议响应冒充工具结果。
            let diagnostic = if let Some(rpc) = error.downcast_ref::<McpJsonRpcError>() {
                json!({"error": {"code": rpc.code, "message": rpc.message, "data": rpc.data},
                       "remote_result_received": false})
            } else {
                json!({"error": message, "remote_result_received": false})
            };
            (diagnostic, Some(message), false)
        }
    };
    let full_json = match serde_json::to_string_pretty(&value) {
        Ok(text) => text,
        Err(error) => {
            let notice = i18n::t1("mcp.output.serialize_failed")
                .replace("{reason}", &bounded_reason(&error));
            return core_result(
                fit_preview("", &notice, limit),
                Some("mcp_output_error"),
                None,
            );
        }
    };
    let remote_error = execution_error.is_some()
        || value
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let error_kind = if execution_error.is_some() {
        Some("mcp_execution_error")
    } else if remote_error {
        Some("mcp_error")
    } else {
        None
    };
    let text = if let Some(error) = execution_error.as_deref() {
        Cow::Borrowed(error)
    } else {
        match view {
            ResultView::Json => Cow::Borrowed(full_json.as_str()),
            ResultView::Text => {
                Cow::Owned(decoded_text(&value).unwrap_or_else(|| value.to_string()))
            }
        }
    };
    let text_chars = text.chars().count();
    let json_chars = full_json.chars().count();
    let json_bytes = full_json.len();
    if text_chars <= limit && json_chars <= limit {
        let output = text.into_owned();
        let data = (received && matches!(view, ResultView::Json)).then_some(value);
        let mut result = core_result(output, error_kind, data);
        if execution_error.is_some() && matches!(view, ResultView::Text) {
            // 已注册 wrapper 的传输失败原本只写 error，不把短诊断重复写进 output。
            result.output.clear();
        }
        return result;
    }

    // 提示置于正文之前，后续的消息级行数预算不会把完整结果路径从尾部裁掉。
    // 预先只留下有界预览，发布凭据中绝不夹带原始大 JSON 或完整错误文本。
    let preview: String = text.chars().filter(|ch| *ch != '\0').take(limit).collect();
    let owned_text = match text {
        Cow::Owned(text) => Some(text),
        Cow::Borrowed(_) => None,
    };
    let readable = readable_view(&value, owned_text, &full_json, storage.is_some());
    // 磁盘等待期间只保留待写内容和有界预览，不再持有原始树或大错误副本。
    drop(value);
    drop(execution_error);
    let mut metadata = json!({
        "truncated": true,
        "file_path": null,
        "text_file_path": null,
        "text_sanitized": readable.sanitized,
        "text_wrapped": readable.wrapped,
        "text_view_kind": readable.kind,
        "inline_limit_chars": limit,
        "text_chars": text_chars,
        "json_chars": json_chars,
        "json_bytes": json_bytes,
        "remote_result_received": received,
        "remote_is_error": received.then_some(remote_error),
    });
    let Some(storage) = storage else {
        let notice = i18n::t1("mcp.output.storage_unavailable");
        metadata["output_error"] = json!("storage_unavailable");
        return core_result(
            fit_preview(&preview, &notice, limit),
            Some("mcp_output_error"),
            Some(json!({"mcp_output": metadata})),
        );
    };
    let cancel = signal
        .map(CancellationToken::child_token)
        .unwrap_or_default();
    let _stop_on_drop = cancel.clone().drop_guard();
    let directory = storage.tool_outputs_dir();
    if directory.to_str().is_none() {
        metadata["output_error"] = json!("path_not_utf8");
        return core_result(
            fit_preview(&preview, &i18n::t1("mcp.output.path_not_utf8"), limit),
            Some("mcp_output_error"),
            Some(json!({"mcp_output": metadata})),
        );
    }
    let worker_cancel = cancel.clone();
    let saved = tokio::task::spawn_blocking(move || {
        persist_result(
            &directory,
            &full_json,
            readable.text.as_deref(),
            &worker_cancel,
        )
    })
    .await;
    match saved {
        Ok(Ok(saved)) => {
            metadata["file_path"] = json!(saved.json);
            metadata["text_file_path"] = json!(saved.text);
            let notice = i18n::t1("mcp.output.saved")
                .replace("{limit}", &limit.to_string())
                .replace("{characters}", &text_chars.max(json_chars).to_string())
                .replace("{path}", &saved.json.display().to_string());
            let mut notice = file_notice(notice, &saved.json);
            if let Some(path) = &saved.text {
                let text_notice =
                    i18n::t1("mcp.output.text_view").replace("{path}", &path.display().to_string());
                notice = format!("{}{}", file_notice(text_notice, path), notice);
            }
            let reference = saved.text.as_deref().unwrap_or(&saved.json);
            match fit_published_preview(&preview, &notice, reference, limit) {
                Ok(output) => {
                    core_result(output, error_kind, Some(json!({"mcp_output": metadata})))
                }
                Err(required) => {
                    metadata["output_error"] = json!("reference_budget_too_small");
                    metadata["reference_chars_required"] = json!(required);
                    core_result(
                        fit_preview(
                            "",
                            &i18n::t1("mcp.output.reference_budget_too_small"),
                            limit,
                        ),
                        Some("mcp_output_budget_error"),
                        Some(json!({"mcp_output": metadata})),
                    )
                }
            }
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {
            metadata["output_error"] = json!("cancelled");
            core_result(
                fit_preview(&preview, &i18n::t1("mcp.output.cancelled"), limit),
                Some("mcp_output_cancelled"),
                Some(json!({"mcp_output": metadata})),
            )
        }
        Ok(Err(error)) => failed_output(&preview, metadata, &error, limit),
        Err(error) => failed_output(&preview, metadata, &error, limit),
    }
}

struct ReadableView {
    text: Option<String>,
    sanitized: bool,
    wrapped: bool,
    kind: &'static str,
}

fn readable_view(
    value: &Value,
    owned: Option<String>,
    full_json: &str,
    available: bool,
) -> ReadableView {
    if !available {
        return ReadableView {
            text: None,
            sanitized: false,
            wrapped: false,
            kind: "unavailable",
        };
    }
    let content = value.get("content").and_then(Value::as_array);
    let decoded = if content.is_some() {
        owned.or_else(|| decoded_text(value))
    } else {
        None
    }
    .filter(|text| !text.is_empty());
    let (text, kind) = if let Some(text) = decoded {
        (text, "decoded_text")
    } else if content.is_some_and(|parts| {
        parts
            .iter()
            .any(|part| matches!(part["type"].as_str(), Some("image" | "audio")))
    }) {
        // 不把不可感知的二进制载荷再复制一遍；原始 JSON 仍完整保存。
        return ReadableView {
            text: None,
            sanitized: false,
            wrapped: false,
            kind: "opaque_json",
        };
    } else {
        (full_json.to_owned(), "json_view")
    };
    let sanitized = text.contains('\0');
    let text = if sanitized {
        text.replace('\0', "")
    } else {
        text
    };
    let (text, wrapped) = wrap_readable_lines(text);
    ReadableView {
        text: Some(text),
        sanitized,
        wrapped,
        kind,
    }
}

/// Read 的单行限制不能使完整输出不可取回；可读副本只在超长行插入换行。
/// 原始 JSON 保持不变，可读副本不是需要机器重新解析的 JSON 协议。
fn wrap_readable_lines(text: String) -> (String, bool) {
    if text.lines().all(|line| line.len() <= READABLE_LINE_BYTES) {
        return (text, false);
    }
    let mut output = String::new();
    for line in text.split_inclusive('\n') {
        let (mut body, suffix) = if let Some(body) = line.strip_suffix("\r\n") {
            (body, "\r\n")
        } else if let Some(body) = line.strip_suffix('\n') {
            (body, "\n")
        } else {
            (line, "")
        };
        while body.len() > READABLE_LINE_BYTES {
            let end = body.floor_char_boundary(READABLE_LINE_BYTES);
            output.push_str(&body[..end]);
            output.push('\n');
            body = &body[end..];
        }
        output.push_str(body);
        output.push_str(suffix);
    }
    (output, true)
}

fn decoded_text(value: &Value) -> Option<String> {
    value
        .get("content")
        .and_then(Value::as_array)
        .map(|content| {
            content
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
}

fn failed_output(
    preview: &str,
    mut metadata: Value,
    error: &dyn std::fmt::Display,
    limit: usize,
) -> ToolResult {
    let reason = bounded_reason(error);
    metadata["output_error"] = json!(reason);
    let notice = i18n::t1("mcp.output.save_failed").replace("{reason}", &reason);
    core_result(
        fit_preview(preview, &notice, limit),
        Some("mcp_output_error"),
        Some(json!({"mcp_output": metadata})),
    )
}

fn bounded_reason(error: &dyn std::fmt::Display) -> String {
    error
        .to_string()
        .chars()
        .filter(|ch| *ch != '\0')
        .take(MAX_ERROR_CHARS)
        .collect()
}

fn core_result(output: String, error_kind: Option<&str>, data: Option<Value>) -> ToolResult {
    ToolResult {
        error: error_kind.map(|kind| ToolError {
            error_type: kind.into(),
            message: output.clone(),
        }),
        output,
        data,
        ..Default::default()
    }
}

/// 未初始化或用户覆盖的词典也不能抹掉已发布文件的实际路径。
fn file_notice(notice: String, path: &Path) -> String {
    let reference = path.display().to_string();
    if notice.contains(&reference) {
        notice
    } else {
        format!("{reference}\n{notice}")
    }
}

/// 成功交付至少保留一个完整地址；结构化 data 并不会自动进入模型消息。
fn fit_published_preview(
    preview: &str,
    notice: &str,
    path: &Path,
    limit: usize,
) -> Result<String, usize> {
    let reference = path.display().to_string();
    let required = reference.chars().count();
    if required > limit {
        return Err(required);
    }
    Ok(fit_preview(
        preview,
        &format!("{reference}\n{notice}"),
        limit,
    ))
}

/// 提示和预览共用字符预算；错误结果也必须有界，不能以完整错误文本绕过预算。
fn fit_preview(preview: &str, notice: &str, limit: usize) -> String {
    let mut output: String = notice
        .chars()
        .filter(|ch| *ch != '\0')
        .take(limit)
        .collect();
    let remaining = limit.saturating_sub(output.chars().count());
    output.extend(preview.chars().filter(|ch| *ch != '\0').take(remaining));
    output
}

fn check_cancelled(signal: &CancellationToken) -> io::Result<()> {
    if signal.is_cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "MCP output persistence cancelled",
        ))
    } else {
        Ok(())
    }
}

struct SavedOutput {
    json: PathBuf,
    text: Option<PathBuf>,
}

/// 只持有本次成功创建的链接；事务未提交时不会留下可被误报成功的半套凭据。
#[derive(Default)]
struct PendingLinks(Vec<PathBuf>);

impl Drop for PendingLinks {
    fn drop(&mut self) {
        for path in &self.0 {
            if let Err(error) = std::fs::remove_file(path) {
                if error.kind() != io::ErrorKind::NotFound {
                    crate::utils::logging::append_agent_log_line(&format!(
                        "[McpOutput] rollback cleanup failed for {}: {error}",
                        path.display()
                    ));
                }
            }
        }
    }
}

fn persist_result(
    directory: &Path,
    full_json: &str,
    readable: Option<&str>,
    signal: &CancellationToken,
) -> io::Result<SavedOutput> {
    persist_with_id(
        directory,
        full_json,
        readable,
        signal,
        &uuid::Uuid::new_v4().to_string(),
    )
}

fn persist_with_id(
    directory: &Path,
    full_json: &str,
    readable: Option<&str>,
    signal: &CancellationToken,
    id: &str,
) -> io::Result<SavedOutput> {
    check_cancelled(signal)?;
    // 拒绝已存在的状态/输出目录链接；实际 id 只来自本地 UUID，不包含远端输入。
    for path in [directory.parent(), Some(directory)].into_iter().flatten() {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "MCP output directory is a symlink",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)?;
    // 两份数据先完整写入，再逐份以不可覆盖的硬链接发布；凭据只在全部成功后返回。
    let json_temp = stage_file(directory, full_json, signal)?;
    let text_temp = readable
        .map(|text| stage_file(directory, text, signal))
        .transpose()?;
    let json_path = directory.join(format!("mcp-{id}.json"));
    let text_path = text_temp
        .as_ref()
        .map(|_| directory.join(format!("mcp-{id}.txt")));
    let mut pending = PendingLinks::default();
    check_cancelled(signal)?;
    std::fs::hard_link(&json_temp, &json_path)?;
    pending.0.push(json_path.clone());
    if let (Some(source), Some(target)) = (&text_temp, &text_path) {
        check_cancelled(signal)?;
        std::fs::hard_link(source, target)?;
        pending.0.push(target.clone());
    }
    pending.0.clear();
    // 已发布文件完整；临时文件清理失败只记日志，不谎报保存失败。
    for temporary in [Some(json_temp), text_temp].into_iter().flatten() {
        if let Err(error) = temporary.close() {
            crate::utils::logging::append_agent_log_line(&format!(
                "[McpOutput] result published; temporary cleanup failed: {error}"
            ));
        }
    }
    Ok(SavedOutput {
        json: json_path,
        text: text_path,
    })
}

fn stage_file(
    directory: &Path,
    content: &str,
    signal: &CancellationToken,
) -> io::Result<tempfile::TempPath> {
    let mut temporary = tempfile::Builder::new()
        .prefix(".mcp-output-")
        .suffix(".tmp")
        .tempfile_in(directory)?;
    for chunk in content.as_bytes().chunks(WRITE_CHUNK_BYTES) {
        check_cancelled(signal)?;
        temporary.write_all(chunk)?;
    }
    temporary.as_file().sync_all()?;
    Ok(temporary.into_temp_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, Storage) {
        crate::core::i18n::reset_for_tests();
        let root = tempfile::tempdir().expect("MCP output project");
        let storage = Storage::for_worktree(root.path().to_path_buf());
        (root, storage)
    }

    fn payload(body: String) -> Value {
        json!({"isError": false, "content": [{"type": "text", "text": body}], "z_marker": "COMPLETE_RESULT_END"})
    }

    fn file_path(result: &ToolResult) -> PathBuf {
        PathBuf::from(
            result.data.as_ref().expect("output receipt")["mcp_output"]["file_path"]
                .as_str()
                .expect("published file path"),
        )
    }

    #[tokio::test]
    async fn exact_json_boundary_preserves_inline_data_without_creating_files() {
        let (_root, storage) = fixture();
        let value = payload("boundary".into());
        let full = serde_json::to_string_pretty(&value).unwrap();
        let result = prepare_with_limit(
            Ok(value.clone()),
            ResultView::Json,
            Some(&storage),
            full.chars().count(),
            None,
        )
        .await;
        assert_eq!(result.output, full);
        assert_eq!(result.data, Some(value));
        assert!(result.error.is_none());
        assert!(!storage.tool_outputs_dir().exists());
    }

    #[tokio::test]
    async fn multibyte_text_is_counted_as_characters_not_bytes() {
        let (_root, storage) = fixture();
        let value = payload("中".repeat(1500));
        let full = serde_json::to_string_pretty(&value).unwrap();
        assert!(full.len() > 2048 && full.chars().count() < 2048);
        let result =
            prepare_with_limit(Ok(value), ResultView::Text, Some(&storage), 2048, None).await;
        assert_eq!(result.output, "中".repeat(1500));
        assert!(result.data.is_none());
        assert!(!storage.tool_outputs_dir().exists());
    }

    #[tokio::test]
    async fn oversized_json_is_complete_on_disk_and_absent_from_the_receipt() {
        let (_root, storage) = fixture();
        let value = payload("中🙂".repeat(5000));
        let result = prepare_with_limit(
            Ok(value.clone()),
            ResultView::Json,
            Some(&storage),
            2048,
            None,
        )
        .await;
        let path = file_path(&result);
        let saved = tokio::fs::read_to_string(&path).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), value);
        assert!(result.output.chars().count() <= 2048);
        assert!(
            result.output.contains(&path.display().to_string()),
            "{path:?}: {}",
            result.output
        );
        assert!(!serde_json::to_string(&result.data)
            .unwrap()
            .contains("COMPLETE_RESULT_END"));
        assert_eq!(
            result.data.as_ref().unwrap()["mcp_output"]["remote_result_received"],
            true
        );
        assert!(result.error.is_none());
        assert!(path.starts_with(storage.tool_outputs_dir()));
    }

    #[tokio::test]
    async fn oversized_error_stays_failed_and_has_a_complete_saved_diagnostic() {
        let (_root, storage) = fixture();
        let mut value = payload("remote diagnostic ".repeat(1000));
        value["isError"] = json!(true);
        let result = prepare_with_limit(
            Ok(value.clone()),
            ResultView::Text,
            Some(&storage),
            2048,
            None,
        )
        .await;
        assert_eq!(result.error.as_ref().unwrap().error_type, "mcp_error");
        assert!(result.error.as_ref().unwrap().message.chars().count() <= 2048);
        assert_eq!(
            serde_json::from_slice::<Value>(&tokio::fs::read(file_path(&result)).await.unwrap())
                .unwrap(),
            value
        );
        assert_eq!(
            result.data.as_ref().unwrap()["mcp_output"]["remote_is_error"],
            true
        );
    }

    #[tokio::test]
    async fn protocol_failure_is_bounded_without_claiming_a_remote_tool_result() {
        let (_root, storage) = fixture();
        let error: McpError = "protocol diagnostic ".repeat(1000).into();
        let result =
            prepare_with_limit(Err(error), ResultView::Json, Some(&storage), 2048, None).await;
        assert_eq!(
            result.error.as_ref().unwrap().error_type,
            "mcp_execution_error"
        );
        assert!(result.output.chars().count() <= 2048);
        assert_eq!(
            result.data.as_ref().unwrap()["mcp_output"]["remote_result_received"],
            false
        );
        assert!(file_path(&result).exists());
    }

    #[tokio::test]
    async fn concurrent_outputs_have_distinct_complete_files() {
        let (_root, storage) = fixture();
        let first = payload("first ".repeat(2000));
        let second = payload("second ".repeat(2000));
        let (left, right) = tokio::join!(
            prepare_with_limit(
                Ok(first.clone()),
                ResultView::Text,
                Some(&storage),
                2048,
                None
            ),
            prepare_with_limit(
                Ok(second.clone()),
                ResultView::Text,
                Some(&storage),
                2048,
                None
            ),
        );
        assert_ne!(file_path(&left), file_path(&right));
        for (result, original) in [(left, first), (right, second)] {
            assert_eq!(
                serde_json::from_slice::<Value>(
                    &tokio::fs::read(file_path(&result)).await.unwrap()
                )
                .unwrap(),
                original
            );
        }
        let files = std::fs::read_dir(storage.tool_outputs_dir())
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(files.len(), 4);
        assert_eq!(
            files
                .iter()
                .filter(|entry| entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "json"))
                .count(),
            2
        );
        assert_eq!(
            files
                .iter()
                .filter(|entry| entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "txt"))
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn cancellation_publishes_no_file_and_preserves_remote_result_knowledge() {
        let (_root, storage) = fixture();
        let signal = CancellationToken::new();
        signal.cancel();
        let result = prepare_with_limit(
            Ok(payload("x".repeat(5000))),
            ResultView::Text,
            Some(&storage),
            2048,
            Some(&signal),
        )
        .await;
        assert_eq!(
            result.error.as_ref().unwrap().error_type,
            "mcp_output_cancelled"
        );
        assert!(result.data.as_ref().unwrap()["mcp_output"]["file_path"].is_null());
        assert_eq!(
            result.data.as_ref().unwrap()["mcp_output"]["remote_result_received"],
            true
        );
        assert!(!storage.tool_outputs_dir().exists());
    }

    #[tokio::test]
    async fn persistence_failure_is_explicit_and_does_not_expose_raw_data() {
        let (_root, storage) = fixture();
        std::fs::create_dir_all(storage.star_dir()).unwrap();
        std::fs::write(storage.tool_outputs_dir(), "blocked directory").unwrap();
        let result = prepare_with_limit(
            Ok(payload("x".repeat(5000))),
            ResultView::Json,
            Some(&storage),
            2048,
            None,
        )
        .await;
        assert_eq!(
            result.error.as_ref().unwrap().error_type,
            "mcp_output_error"
        );
        assert!(result.data.as_ref().unwrap()["mcp_output"]["file_path"].is_null());
        assert!(result.output.chars().count() <= 2048);
        assert!(!format!("{result:?}").contains("COMPLETE_RESULT_END"));
    }

    #[tokio::test]
    async fn missing_storage_and_tiny_budgets_remain_bounded() {
        let result = prepare_with_limit(
            Ok(payload("x".repeat(5000))),
            ResultView::Json,
            None,
            32,
            None,
        )
        .await;
        assert!(result.output.chars().count() <= 32);
        assert!(result.data.as_ref().unwrap()["mcp_output"]["file_path"].is_null());
        assert_eq!(
            result.error.as_ref().unwrap().error_type,
            "mcp_output_error"
        );
        let (_root, storage) = fixture();
        let zero = prepare_with_limit(
            Ok(payload("x".repeat(5000))),
            ResultView::Text,
            Some(&storage),
            0,
            None,
        )
        .await;
        assert!(zero.output.is_empty());
        assert!(file_path(&zero).exists());
        assert_eq!(
            zero.error.as_ref().unwrap().error_type,
            "mcp_output_budget_error"
        );
        assert_eq!(
            zero.data.as_ref().unwrap()["mcp_output"]["output_error"],
            "reference_budget_too_small"
        );
    }

    #[test]
    fn published_path_survives_missing_translation_placeholders() {
        let path = Path::new("result-file.json");
        let notice = file_notice("mcp.output.saved".into(), path);
        assert!(notice.starts_with("result-file.json\n"));
        assert!(fit_preview("payload", &notice, 32).chars().count() <= 32);
    }

    #[test]
    fn long_utf8_lines_get_a_readable_view_without_changing_raw_data() {
        let original = "中🙂".repeat(1000);
        let (wrapped, changed) = wrap_readable_lines(original.clone());
        assert!(changed);
        assert!(wrapped
            .lines()
            .all(|line| line.len() <= READABLE_LINE_BYTES));
        assert_eq!(wrapped.replace('\n', ""), original);
        let short = "first\r\nsecond\n".to_string();
        assert_eq!(wrap_readable_lines(short.clone()), (short, false));
    }

    #[test]
    fn publication_never_overwrites_existing_json_or_text_and_rolls_back_its_own_link() {
        for extension in ["json", "txt"] {
            let (_root, storage) = fixture();
            let directory = storage.tool_outputs_dir();
            std::fs::create_dir_all(&directory).unwrap();
            let existing = directory.join(format!("mcp-fixed.{extension}"));
            std::fs::write(&existing, "existing owner content").unwrap();
            let result = persist_with_id(
                &directory,
                "{}",
                Some("readable"),
                &CancellationToken::new(),
                "fixed",
            );
            assert!(result.is_err());
            assert_eq!(
                std::fs::read_to_string(&existing).unwrap(),
                "existing owner content"
            );
            assert_eq!(
                std::fs::read_dir(&directory).unwrap().count(),
                1,
                "temporary/partial links must be removed"
            );
        }
    }

    #[tokio::test]
    async fn readable_nul_cleanup_does_not_modify_the_original_json() {
        let (_root, storage) = fixture();
        let value = payload("line\0\n".repeat(1000));
        let result = prepare_with_limit(
            Ok(value.clone()),
            ResultView::Text,
            Some(&storage),
            2048,
            None,
        )
        .await;
        let receipt = &result.data.as_ref().unwrap()["mcp_output"];
        let text_path = PathBuf::from(receipt["text_file_path"].as_str().unwrap());
        assert_eq!(receipt["text_sanitized"], true);
        assert_eq!(
            tokio::fs::read_to_string(text_path).await.unwrap(),
            "line\n".repeat(1000)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&tokio::fs::read(file_path(&result)).await.unwrap())
                .unwrap(),
            value
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_utf8_output_roots_fail_without_panicking_or_publishing() {
        use std::os::unix::ffi::OsStringExt;
        let (root, _) = fixture();
        let storage =
            Storage::for_worktree(root.path().join(std::ffi::OsString::from_vec(vec![0xff])));
        let result = prepare_with_limit(
            Ok(payload("x".repeat(5000))),
            ResultView::Json,
            Some(&storage),
            2048,
            None,
        )
        .await;
        assert_eq!(
            result.error.as_ref().unwrap().error_type,
            "mcp_output_error"
        );
        assert_eq!(
            result.data.as_ref().unwrap()["mcp_output"]["output_error"],
            "path_not_utf8"
        );
        assert!(result.data.as_ref().unwrap()["mcp_output"]["file_path"].is_null());
        assert!(!storage.tool_outputs_dir().exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_directory_links_are_rejected_and_files_are_private() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let (_root, storage) = fixture();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(storage.star_dir()).unwrap();
        symlink(outside.path(), storage.tool_outputs_dir()).unwrap();
        let result = prepare_with_limit(
            Ok(payload("x".repeat(5000))),
            ResultView::Json,
            Some(&storage),
            2048,
            None,
        )
        .await;
        assert!(result.error.is_some());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        std::fs::remove_file(storage.tool_outputs_dir()).unwrap();
        let result = prepare_with_limit(
            Ok(payload("x".repeat(5000))),
            ResultView::Json,
            Some(&storage),
            2048,
            None,
        )
        .await;
        assert_eq!(
            std::fs::metadata(file_path(&result))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    mod live_pipeline;
}

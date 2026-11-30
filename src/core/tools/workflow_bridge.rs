//! 普通工具编排的协议边界：校验准确名称和参数，限制跨进程消息与模型输出。
//!
//! 工具只由父模块的 ToolExecutor 执行，本模块不提供执行或授权捷径。
//! 超限内容写入当前运行目录的私有产物，只向调用方返回显式标记与读取引用。

use crate::core::i18n;
use futures::future::BoxFuture;
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path, sync::Arc};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt};

pub(super) const MAX_PROTOCOL_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MAX_INTERMEDIATE_BYTES: usize = 1024 * 1024;
pub(super) const MAX_RESULT_BYTES: usize = 512 * 1024;
pub(super) const MAX_ERROR_BYTES: usize = 4096;

pub(super) struct Call {
    pub name: String,
    pub arguments: Value,
    pub agent: bool,
}

pub(super) type Backend =
    Arc<dyn Fn(Call) -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;
pub(super) type Catalog = BTreeMap<String, ToolSpec>;

pub(super) struct ToolSpec {
    pub parameters: Value,
    pub read_only: bool,
}

pub(super) struct ToolArguments {
    pub name: String,
    pub label: String,
    pub arguments: Value,
    pub read_only: bool,
}

/// 第一版禁止嵌套编排、交互和脱离当前生命周期的任务。
fn restricted(name: &str, arguments: &Value) -> bool {
    matches!(
        name,
        "Agent"
            | "WorkflowTool"
            | "AskUserQuestion"
            | "EnterPlanMode"
            | "ExitPlanMode"
            | "Skill"
            | "SendMessage"
            | "CronCreate"
            | "CronDelete"
            | "TaskStop"
            | "Bash"
            | "BackgroundTask"
            | "Monitor"
            | "ScheduleWakeup"
            | "RemoteTrigger"
            | "EnterWorktree"
            | "ExitWorktree"
            | "GitPrSubscribe"
            | "KillShell"
    ) || ["background", "run_in_background"]
        .iter()
        .any(|key| arguments.get(key).and_then(Value::as_bool) == Some(true))
}

pub(super) fn tool_arguments(message: &Value, catalog: &Catalog) -> Result<ToolArguments, String> {
    let name = message["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| i18n::t1("workflow.dynamic.invalid_tool_name"))?;
    let arguments = message["params"]
        .as_object()
        .ok_or_else(|| i18n::t1("workflow.dynamic.invalid_tool_params"))?;
    let options = message["opts"]
        .as_object()
        .ok_or_else(|| i18n::t1("workflow.dynamic.invalid_tool_options"))?;
    if options.keys().any(|key| key != "label") {
        return Err(i18n::t1("workflow.dynamic.invalid_tool_options"));
    }
    let label = options
        .get("label")
        .and_then(Value::as_str)
        .filter(|label| !label.trim().is_empty())
        .ok_or_else(|| i18n::t1("workflow.dynamic.invalid_tool_label"))?;
    if restricted(name, &message["params"]) {
        return Err(i18n::t1("workflow.dynamic.restricted_tool").replace("{tool}", name));
    }
    let spec = catalog
        .get(name)
        .ok_or_else(|| i18n::t1("workflow.dynamic.unknown_tool").replace("{tool}", name))?;
    let validator = jsonschema::validator_for(&spec.parameters).map_err(|error| {
        i18n::t1("workflow.dynamic.invalid_tool_schema")
            .replace("{tool}", name)
            .replace("{error}", &error.to_string())
    })?;
    // 不把校验器中可能含有口令等参数原文的错误直接写入模型上下文。
    if !validator.is_valid(&message["params"]) {
        return Err(i18n::t1("workflow.dynamic.invalid_tool_arguments").replace("{tool}", name));
    }
    Ok(ToolArguments {
        name: name.to_owned(),
        label: label.to_owned(),
        arguments: Value::Object(arguments.clone()),
        read_only: spec.read_only,
    })
}

pub(super) async fn private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = private_open(path).await?;
    file.write_all(bytes)
        .await
        .map_err(|error| error.to_string())?;
    file.flush().await.map_err(|error| error.to_string())
}

async fn private_open(path: &Path) -> Result<tokio::fs::File, String> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path).await.map_err(|error| error.to_string())
}

pub(super) async fn bounded_value(
    root: &Path,
    prefix: &str,
    value: Value,
    limit: usize,
) -> Result<Value, String> {
    let bytes = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
    if bytes.len() <= limit {
        return Ok(value);
    }
    let path = root.join(format!("{prefix}-{}.json", uuid::Uuid::new_v4()));
    private_file(&path, &bytes).await?;
    Ok(json!({"truncated": true, "original_bytes": bytes.len(), "artifact": path}))
}

pub(super) async fn bounded_error(root: &Path, error: String) -> Result<String, String> {
    if error.len() <= MAX_ERROR_BYTES {
        return Ok(error);
    }
    let path = root.join(format!("error-{}.txt", uuid::Uuid::new_v4()));
    private_file(&path, error.as_bytes()).await?;
    Ok(json!({"truncated":true,"original_bytes":error.len(),"artifact":path}).to_string())
}

/// 在分配完整消息前检查大小；超限后流式保存，保留准确字节数且不继续扩大缓冲。
pub(super) async fn read_message<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    root: &Path,
) -> Result<Option<Value>, String> {
    let mut bytes = Vec::new();
    let mut overflow = None;
    let mut original_bytes = 0;
    loop {
        let available = reader.fill_buf().await.map_err(|error| error.to_string())?;
        if available.is_empty() {
            if original_bytes == 0 {
                return Ok(None);
            }
            break;
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let count = newline.map_or(available.len(), |index| index + 1);
        let chunk = &available[..count];
        original_bytes += count;
        if overflow.is_none() && bytes.len() + chunk.len() > MAX_PROTOCOL_BYTES {
            let path = root.join(format!("protocol-overflow-{}.json", uuid::Uuid::new_v4()));
            let mut file = private_open(&path).await?;
            file.write_all(&bytes)
                .await
                .map_err(|error| error.to_string())?;
            bytes.clear();
            overflow = Some((file, path));
        }
        if let Some((file, _)) = &mut overflow {
            file.write_all(chunk)
                .await
                .map_err(|error| error.to_string())?;
        } else {
            bytes.extend_from_slice(chunk);
        }
        reader.consume(count);
        if newline.is_some() {
            break;
        }
    }
    if let Some((mut file, path)) = overflow {
        file.flush().await.map_err(|error| error.to_string())?;
        return Err(i18n::t1("workflow.dynamic.protocol_limit")
            .replace("{bytes}", &original_bytes.to_string())
            .replace("{path}", &path.to_string_lossy()));
    }
    serde_json::from_slice(&bytes).map(Some).map_err(|error| {
        i18n::t1("workflow.dynamic.invalid_message").replace("{error}", &error.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn assert_artifact(marker: &Value, bytes: &[u8], root: &Path) {
        assert_eq!(marker["truncated"], true);
        assert_eq!(marker["original_bytes"], bytes.len());
        let path = Path::new(marker["artifact"].as_str().unwrap());
        assert_eq!(path.parent(), Some(root));
        assert_eq!(tokio::fs::read(path).await.unwrap(), bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                tokio::fs::metadata(path)
                    .await
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[tokio::test]
    async fn value_and_error_limits_count_utf8_bytes_and_preserve_private_artifacts() {
        let root = tempfile::tempdir().unwrap();
        let exact = json!("a".repeat(MAX_RESULT_BYTES - 2));
        assert_eq!(
            bounded_value(root.path(), "result", exact.clone(), MAX_RESULT_BYTES)
                .await
                .unwrap(),
            exact
        );
        let oversized = json!("中".repeat(MAX_RESULT_BYTES / 3 + 1));
        let marker = bounded_value(root.path(), "result", oversized.clone(), MAX_RESULT_BYTES)
            .await
            .unwrap();
        assert_artifact(
            &marker,
            &serde_json::to_vec(&oversized).unwrap(),
            root.path(),
        )
        .await;

        let exact = "a".repeat(MAX_ERROR_BYTES);
        assert_eq!(
            bounded_error(root.path(), exact.clone()).await.unwrap(),
            exact
        );
        let error = "错".repeat(MAX_ERROR_BYTES / 3 + 1);
        let marker: Value =
            serde_json::from_str(&bounded_error(root.path(), error.clone()).await.unwrap())
                .unwrap();
        assert_artifact(&marker, error.as_bytes(), root.path()).await;
        let path = Path::new(marker["artifact"].as_str().unwrap());
        assert!(private_file(path, b"must not overwrite").await.is_err());
        assert_eq!(tokio::fs::read(path).await.unwrap(), error.as_bytes());
    }

    #[tokio::test]
    async fn chunked_protocol_overflow_preserves_full_line_and_next_message() {
        i18n::reset_for_tests();
        let root = tempfile::tempdir().unwrap();
        let mut oversized =
            serde_json::to_vec(&json!({"type":"result","value":"x".repeat(MAX_PROTOCOL_BYTES)}))
                .unwrap();
        oversized.push(b'\n');
        let mut input = oversized.clone();
        input.extend_from_slice(b"{\"type\":\"result\",\"value\":42}\n");
        let mut reader = tokio::io::BufReader::with_capacity(113, input.as_slice());
        let error = read_message(&mut reader, root.path()).await.unwrap_err();
        assert!(error.contains(&oversized.len().to_string()), "{error}");
        let mut entries = tokio::fs::read_dir(root.path()).await.unwrap();
        let artifact = entries.next_entry().await.unwrap().unwrap().path();
        assert!(error.contains(artifact.to_str().unwrap()), "{error}");
        assert_artifact(
            &json!({"truncated":true,"original_bytes":oversized.len(),"artifact":artifact}),
            &oversized,
            root.path(),
        )
        .await;
        assert_eq!(
            read_message(&mut reader, root.path()).await.unwrap(),
            Some(json!({"type":"result","value":42}))
        );
        assert!(read_message(&mut reader, root.path())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn protocol_accepts_exact_limit_and_unterminated_final_line() {
        let root = tempfile::tempdir().unwrap();
        let mut exact = vec![b' '; MAX_PROTOCOL_BYTES - 3];
        exact.extend_from_slice(b"{}\n");
        let mut reader = tokio::io::BufReader::with_capacity(127, exact.as_slice());
        assert_eq!(
            read_message(&mut reader, root.path()).await.unwrap(),
            Some(json!({}))
        );
        let mut reader = tokio::io::BufReader::with_capacity(2, &b"{\"ok\":true}"[..]);
        assert_eq!(
            read_message(&mut reader, root.path()).await.unwrap(),
            Some(json!({"ok":true}))
        );
    }
}

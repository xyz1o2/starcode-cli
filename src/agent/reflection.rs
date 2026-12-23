use crate::agent::tool_routing::{is_memory_tool_name, truncate_chars};
use crate::types::{StarToolCall, ToolResult};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

const MAX_REFLECTION_ERROR_CHARS: usize = 200;
const MAX_AUTO_REFLECTION_WRITES: usize = 32;

static REFLECTION_RECORDS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn reflection_records() -> &'static Mutex<HashSet<String>> {
    REFLECTION_RECORDS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// `STAR_AUTO_REFLECTION` 改为显式 opt-in：只有 `1` / `true` / `on` 才启用旧写入。
fn reflection_enabled_from_value(raw: Option<&str>) -> bool {
    match raw.map(str::trim) {
        Some(value) => matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "on"),
        None => false,
    }
}

fn reflection_enabled_from_env() -> bool {
    match std::env::var("STAR_AUTO_REFLECTION") {
        Ok(raw) => reflection_enabled_from_value(Some(raw.as_str())),
        Err(_) => reflection_enabled_from_value(None),
    }
}

/// 只使用工具实际失败状态，不通过工具名或日志关键词推断成功结果失败。
fn tool_failure_summary(tool_name: &str, result: &ToolResult) -> Option<String> {
    if result.success {
        return None;
    }
    let error = truncate_chars(
        result.error.as_deref().unwrap_or("unknown error"),
        MAX_REFLECTION_ERROR_CHARS,
    );
    Some(format!("tool '{}' failed: {}", tool_name, error))
}

fn reflection_dedupe_key(working_dir: &Path, tool_name: &str, summary: &str) -> String {
    format!("{}\0{}\0{}", working_dir.display(), tool_name, summary)
}

/// 进程内去重并限制自动写入总数；返回 false 表示应跳过本条反思。
fn reserve_reflection_slot(key: &str) -> bool {
    let mut records = reflection_records()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if records.contains(key) || records.len() >= MAX_AUTO_REFLECTION_WRITES {
        return false;
    }
    records.insert(key.to_string());
    true
}

fn release_reflection_slot(key: &str) {
    let mut records = reflection_records()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    records.remove(key);
}

pub(crate) async fn maybe_write_reflection_memory(
    working_dir: &Path,
    user_input: &str,
    tool_call: &StarToolCall,
    result: &ToolResult,
) {
    if !reflection_enabled_from_env() {
        return;
    }

    if is_memory_tool_name(tool_call.function.name.as_str()) {
        return;
    }

    let Some(summary) = tool_failure_summary(&tool_call.function.name, result) else {
        return;
    };

    let key = reflection_dedupe_key(working_dir, &tool_call.function.name, &summary);
    if !reserve_reflection_slot(&key) {
        return;
    }

    let task_excerpt = truncate_chars(user_input, 180);
    let reflection_text = format!(
        "Reflexion: task='{}'; {}. Consider adjusting inputs or approach.",
        task_excerpt, summary
    );

    let tool = crate::tools::memory::MemoryTool::with_base_dir(working_dir.to_path_buf());
    let params = crate::tools::memory::MemoryParams {
        action: "save".to_string(),
        content: Some(reflection_text),
        query: None,
    };

    if let Err(err) = tool.execute_memory_op(&params).await {
        release_reflection_slot(&key);
        crate::utils::logging::append_debug_log_line(&format!(
            "[REFLEXION] Failed to write memory: {}",
            err
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{StarToolCallFunction, ToolResult};

    struct EnvGuard {
        previous: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(value: Option<&str>) -> Self {
            let previous = std::env::var_os("STAR_AUTO_REFLECTION");
            match value {
                Some(value) => std::env::set_var("STAR_AUTO_REFLECTION", value),
                None => std::env::remove_var("STAR_AUTO_REFLECTION"),
            }
            Self { previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var("STAR_AUTO_REFLECTION", value),
                None => std::env::remove_var("STAR_AUTO_REFLECTION"),
            }
        }
    }

    fn call(name: &str) -> StarToolCall {
        StarToolCall {
            id: format!("call-{name}"),
            call_type: "function".to_string(),
            function: StarToolCallFunction {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
        }
    }

    fn failed(error: &str) -> ToolResult {
        ToolResult {
            success: false,
            output: None,
            error: Some(error.to_string()),
            data: None,
            llm_content: None,
        }
    }

    #[test]
    fn reflection_switch_is_explicit_opt_in() {
        assert!(!reflection_enabled_from_value(None));
        assert!(!reflection_enabled_from_value(Some("")));
        assert!(!reflection_enabled_from_value(Some("0")));
        assert!(!reflection_enabled_from_value(Some("false")));
        assert!(!reflection_enabled_from_value(Some("off")));
        assert!(!reflection_enabled_from_value(Some("yes")));
        assert!(reflection_enabled_from_value(Some("1")));
        assert!(reflection_enabled_from_value(Some("true")));
        assert!(reflection_enabled_from_value(Some("ON")));
    }

    #[tokio::test]
    async fn default_disabled_does_not_write_memory() {
        let _guard = EnvGuard::set(None);
        let dir = tempfile::tempdir().expect("tempdir");
        let tool_call = call("Bash");
        let result = failed("command exited with code 1");
        maybe_write_reflection_memory(dir.path(), "fix tests", &tool_call, &result).await;
        let memory = dir.path().join(".star").join("memory.md");
        assert!(!memory.exists(), "default must not write long-term memory");
    }

    #[tokio::test]
    async fn explicit_opt_in_dedupes_and_skips_memory_tool_failures() {
        let _guard = EnvGuard::set(Some("1"));
        let dir = tempfile::tempdir().expect("tempdir");
        let tool_call = call("Bash");
        let result = failed("command exited with code 1");
        maybe_write_reflection_memory(dir.path(), "fix tests", &tool_call, &result).await;
        maybe_write_reflection_memory(dir.path(), "fix tests", &tool_call, &result).await;
        let memory = dir.path().join(".star").join("memory.md");
        let content = std::fs::read_to_string(&memory).expect("memory file");
        assert_eq!(content.matches("Reflexion:").count(), 1, "{content}");

        let memory_call = call("Memory");
        let memory_failure = failed("disk full");
        maybe_write_reflection_memory(dir.path(), "fix tests", &memory_call, &memory_failure).await;
        let content = std::fs::read_to_string(&memory).expect("memory file");
        assert_eq!(
            content.matches("Reflexion:").count(),
            1,
            "memory tool failure must be skipped"
        );

        let different = failed("permission denied");
        maybe_write_reflection_memory(dir.path(), "fix tests", &tool_call, &different).await;
        let content = std::fs::read_to_string(&memory).expect("memory file");
        assert_eq!(content.matches("Reflexion:").count(), 2, "{content}");
    }

    #[tokio::test]
    async fn explicit_zero_disables_memory_write() {
        let _guard = EnvGuard::set(Some("0"));
        let dir = tempfile::tempdir().expect("tempdir");
        maybe_write_reflection_memory(dir.path(), "fix tests", &call("Bash"), &failed("boom"))
            .await;
        assert!(!dir.path().join(".star").join("memory.md").exists());
    }

    #[test]
    fn dedupe_key_includes_working_dir_tool_and_summary() {
        let a = reflection_dedupe_key(Path::new("/a"), "Bash", "summary");
        let b = reflection_dedupe_key(Path::new("/b"), "Bash", "summary");
        let c = reflection_dedupe_key(Path::new("/a"), "Read", "summary");
        let d = reflection_dedupe_key(Path::new("/a"), "Bash", "other");
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
    }
}

use crate::agent::tool_routing::{is_memory_tool_name, truncate_chars};
use crate::types::{StarToolCall, ToolResult};

/// 只使用工具实际失败状态，不通过工具名或日志关键词推断成功结果失败。
fn tool_failure_summary(tool_name: &str, result: &ToolResult) -> Option<String> {
    if result.success {
        return None;
    }
    Some(format!(
        "tool '{}' failed: {}",
        tool_name,
        result.error.as_deref().unwrap_or("unknown error")
    ))
}

pub(crate) async fn maybe_write_reflection_memory(
    working_dir: &std::path::Path,
    user_input: &str,
    tool_call: &StarToolCall,
    result: &ToolResult,
) {
    let enabled = std::env::var("STAR_AUTO_REFLECTION")
        .ok()
        .map(|v| {
            let v = v.to_lowercase();
            !(v == "0" || v == "false" || v == "off")
        })
        .unwrap_or(true);
    if !enabled {
        return;
    }

    if is_memory_tool_name(tool_call.function.name.as_str()) {
        return;
    }

    let Some(summary) = tool_failure_summary(&tool_call.function.name, result) else {
        return;
    };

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
        crate::utils::logging::append_debug_log_line(&format!(
            "[REFLEXION] Failed to write memory: {}",
            err
        ));
    }
}

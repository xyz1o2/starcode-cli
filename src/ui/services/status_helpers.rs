use crate::ui::utils::text::format_elapsed_for_tool;

use crate::ui::state::store::ChatState;

pub(super) fn should_suppress_redundant_result_after_confirmation(
    tool_call: &crate::types::StarToolCall,
    tool_result: &crate::types::ToolResult,
) -> bool {
    tool_result.success
        && matches!(
            tool_call.function.name.as_str(),
            "EnterPlanMode" | "ExitPlanMode"
        )
}

pub(super) fn truncate_status_detail(detail: &str, max_chars: usize) -> String {
    let mut truncated = String::new();
    for (idx, ch) in detail.chars().enumerate() {
        if idx >= max_chars {
            truncated.push_str("...");
            return truncated;
        }
        truncated.push(ch);
    }
    truncated
}

pub(super) fn format_tool_name_for_status(name: &str) -> String {
    crate::ui::utils::format::tool_display_name(name)
}

pub(super) fn format_running_tool_label(
    state: &ChatState,
    tool_call_id: &str,
    tool_name: &str,
) -> String {
    let pretty_name = format_tool_name_for_status(tool_name);
    match state
        .tool_started_at
        .get(tool_call_id)
        .map(|started_at| started_at.elapsed().as_millis())
    {
        Some(ms) if ms >= 1_000 => format!("{} ({})", pretty_name, format_elapsed_for_tool(ms)),
        _ => pretty_name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_labels_share_the_tool_call_display_names() {
        for tool in crate::core::tools::constants::ToolName::all_builtin() {
            assert_eq!(format_tool_name_for_status(tool.as_str()), tool.as_str());
        }
        assert_eq!(
            format_tool_name_for_status("mcp__exa__web_search"),
            "exa:web_search"
        );
    }

    #[test]
    fn running_tool_labels_keep_the_registered_name_with_elapsed_time() {
        let mut state = ChatState::test_fixture();
        assert_eq!(
            format_running_tool_label(&state, "edit-1", "MultiEdit"),
            "MultiEdit"
        );
        state.tool_started_at.insert(
            "edit-1".into(),
            std::time::Instant::now() - std::time::Duration::from_secs(2),
        );
        let label = format_running_tool_label(&state, "edit-1", "MultiEdit");
        assert!(label.starts_with("MultiEdit ("), "{label}");
        assert!(label.ends_with(')'), "{label}");
    }
}

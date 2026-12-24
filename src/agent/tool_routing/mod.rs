use crate::types::StarTool;
use std::collections::HashSet;

mod auto_plan;
mod helpers;
mod loop_detection;
mod query_rewrite;
mod tool_call_builders;
mod triggers;

pub(crate) use auto_plan::{maybe_generate_auto_plan, AutoPlanDecision};
pub(crate) use helpers::{
    build_tool_loop_signature, build_tool_selection_system_message, is_edit_tool_name,
    is_memory_tool_name, is_read_only_tool_name, request_complexity_label,
    resolved_read_only_turn_limit, select_tools_for_turn_for_client, truncate_chars,
    CORE_TOOL_NAMES,
};
pub(crate) use loop_detection::{detect_tool_loop, resolved_tool_loop_repeat_threshold};
pub(crate) use query_rewrite::{needs_rewrite, rewrite_search_query_in};
pub(crate) use tool_call_builders::json_fallback_extract_tool_call;
pub(crate) use triggers::{dynamic_context_first_turn_enabled, json_fallback_enabled};

/// 工具选择结果
#[derive(Debug, Clone)]
pub(crate) struct ToolSelection {
    pub(crate) tools: Vec<StarTool>,
    pub(crate) selected_names: HashSet<String>,
    pub(crate) rationale: String,
    pub(crate) total_tools: usize,
}

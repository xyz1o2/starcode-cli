//! 子代理终态 / 暂停交接状态包构造器。
//!
//! 纯本地确定性逻辑，不调用模型：
//! 无论子代理是正常完成、Max turns、时间/请求预算耗尽、超时、异常、取消还是暂停，
//! 都保证产出一份可供 main 直接消费的 `SubAgentHandoff`。

use crate::core::agents::{HandoffStatus, SubAgentHandoff};
use crate::types::StarMessage;

const MAX_EVIDENCE_ITEMS: usize = 12;
const MAX_EVIDENCE_ITEM_CHARS: usize = 600;
const MAX_PARTIAL_CHARS: usize = 8_000;

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!(
            "{}… (truncated)",
            text.chars().take(max).collect::<String>()
        )
    }
}

/// 当前任务起点：最后一条非通知、非 hook 的用户任务消息下标。
fn current_task_start(messages: &[StarMessage]) -> usize {
    messages
        .iter()
        .rposition(|m| {
            m.role == "user"
                && m.tool_call_id.is_none()
                && m.content.as_deref().is_some_and(|c| {
                    !c.trim_start().starts_with("<task-notification>")
                        && !c.trim_start().starts_with("[Hook ")
                })
        })
        .map(|i| i + 1)
        .unwrap_or(0)
}

/// 判断给定消息列表在本轮任务之后是否给出了无工具调用的助手结论文本。
pub(crate) fn final_answer_in(messages: &[StarMessage]) -> Option<String> {
    let start = current_task_start(messages);
    messages[start..]
        .iter()
        .rev()
        .find(|m| {
            m.role == "assistant"
                && m.tool_calls.as_ref().is_none_or(Vec::is_empty)
                && m.content.as_deref().is_some_and(|c| !c.trim().is_empty())
        })
        .and_then(|m| m.content.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, MAX_PARTIAL_CHARS))
}

fn tool_name_for(messages: &[StarMessage], tool_call_id: &str) -> String {
    for m in messages.iter().rev() {
        if let Some(calls) = &m.tool_calls {
            if let Some(call) = calls.iter().find(|c| c.id == tool_call_id) {
                return call.function.name.clone();
            }
        }
    }
    "Tool".to_string()
}

/// 提取当前任务期间真实返回的工具结果摘要作为证据链。
/// 只读已执行结果，不重跑工具、不虚构路径；空结果或失败也会如实标注。
pub(crate) fn extract_evidence(messages: &[StarMessage]) -> Vec<String> {
    let start = current_task_start(messages);
    let mut items = Vec::new();
    for m in &messages[start..] {
        if m.role != "tool" {
            continue;
        }
        let name = m
            .tool_call_id
            .as_deref()
            .map(|id| tool_name_for(messages, id))
            .unwrap_or_else(|| "Tool".to_string());
        let body = m
            .content
            .as_deref()
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if body.is_empty() {
            continue;
        }
        let preview = truncate_chars(&body, MAX_EVIDENCE_ITEM_CHARS);
        items.push(format!("- {name}: {preview}"));
    }
    // 保留最近 MAX_EVIDENCE_ITEMS 条，避免长历史挤爆 main 上下文。
    let keep_from = items.len().saturating_sub(MAX_EVIDENCE_ITEMS);
    let mut out = items.split_off(keep_from);
    // 同样截断单次总证据字节，避免极端单行大文件撑爆。
    let mut budget = 6_000usize;
    out.retain(|line| {
        if line.len() > budget {
            false
        } else {
            budget -= line.len();
            true
        }
    });
    out
}

/// 失败但无最终正文时，尝试提取最近一次非空的助手中间说明作为线索，并明确标注非结论。
fn last_interim_assistant_note(messages: &[StarMessage]) -> Option<String> {
    let start = current_task_start(messages);
    messages[start..]
        .iter()
        .rev()
        .find(|m| {
            m.role == "assistant" && m.content.as_deref().is_some_and(|c| !c.trim().is_empty())
        })
        .and_then(|m| m.content.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, MAX_PARTIAL_CHARS))
}

pub(crate) struct HandoffContext {
    pub task_id: String,
    pub attempt: u32,
    pub resumed_from: Option<String>,
    pub origin_task_id: Option<String>,
    pub remaining_turn_budget: Option<u32>,
    pub status: HandoffStatus,
    pub reason: String,
    pub messages: Vec<StarMessage>,
    pub streamed_text: String,
    pub turns_used: u32,
    pub max_rounds: u32,
    pub requests_used: u32,
    pub request_budget: Option<u32>,
    pub tool_use_count: u32,
    pub total_tokens: u32,
    pub duration_ms: u64,
    pub checkpoint_saved: bool,
    pub is_explorer: bool,
}

pub(crate) fn build_handoff(ctx: HandoffContext) -> SubAgentHandoff {
    let final_text = final_answer_in(&ctx.messages);
    let (partial_result, has_final_conclusion) = match &final_text {
        Some(text) if ctx.status.is_completed() => (text.clone(), true),
        Some(text) => (text.clone(), false),
        None => {
            if !ctx.streamed_text.trim().is_empty() && ctx.status.is_completed() {
                (truncate_chars(&ctx.streamed_text, MAX_PARTIAL_CHARS), true)
            } else if let Some(interim) = last_interim_assistant_note(&ctx.messages) {
                (
                    format!("[Interim note only — NOT a verified conclusion]\n{interim}"),
                    false,
                )
            } else {
                (String::new(), false)
            }
        }
    };

    let evidence = extract_evidence(&ctx.messages);
    let incomplete = !ctx.status.is_completed() || !has_final_conclusion;
    let unfinished = if ctx.status.is_completed() && has_final_conclusion {
        "None reported by subagent (main must still verify consequential claims).".to_string()
    } else {
        match ctx.status {
            HandoffStatus::MaxTurns => format!(
                "Task did NOT complete within its turn budget (used {}/{} turns). The original delegated scope is unfinished and must not be reported as done.",
                ctx.turns_used, ctx.max_rounds
            ),
            HandoffStatus::Timeout => "Task did NOT complete within its wall-clock time budget. Work in progress was cut off at a turn/tool boundary.".to_string(),
            HandoffStatus::BudgetExhausted => "Task stopped because its tool/request budget was exhausted before a verified answer.".to_string(),
            HandoffStatus::Paused => "Task is PAUSED at a safe boundary (not cancelled, not complete). Remaining scope stays open until resumed or closed.".to_string(),
            HandoffStatus::Cancelled => "Task was CANCELLED by caller/main before completing; do not count its unfinished scope as covered.".to_string(),
            HandoffStatus::Stopped => "Task was STOPPED before reaching completion.".to_string(),
            _ => "Task did NOT complete successfully; any unverified parts of the brief remain open.".to_string(),
        }
    };

    let resume_action = if ctx.checkpoint_saved {
        format!(
            "If the missing evidence is still needed, continue from saved context with a narrower prompt: `Agent(resume=\"{}\", prompt=\"<only the named missing gap>\")` (remaining budget is bounded; do NOT repeat the broad audit from scratch)",
            ctx.task_id
        )
    } else {
        "Session checkpoint was NOT saved — `resume` is unavailable for this attempt. Re-check the few named gaps directly in main (small lookups) rather than relaunching a broad audit.".to_string()
    };
    let next_step = match ctx.status {
        HandoffStatus::Completed if has_final_conclusion => {
            "Integrate the findings above, spot-check consequential file:line claims with Read/Grep in main, and report the result to the user. Do not re-run the whole investigation.".to_string()
        }
        HandoffStatus::Paused => format!(
            "Converge now using partial results above, or resume later via `{resume_action}`, or close/cancel this task via TaskStop if it is no longer needed."
        ),
        _ => {
            if !ctx.checkpoint_saved {
                resume_action
            } else {
                format!(
                    "Main must converge with the user now (state clearly what is verified vs unfinished). {resume_action}"
                )
            }
        }
    };

    // Explorer 只读契约提示：续派仍然只读，不转为编辑。
    let next_step = if ctx.is_explorer && incomplete {
        format!("{next_step} Explorer remains read-only (locate/trace only, no edits, no audits).")
    } else {
        next_step
    };

    SubAgentHandoff {
        origin_task_id: ctx.origin_task_id.or_else(|| Some(ctx.task_id.clone())),
        task_id: ctx.task_id,
        attempt: ctx.attempt,
        resumed_from: ctx.resumed_from,
        remaining_turn_budget: ctx.remaining_turn_budget,
        status: ctx.status,
        reason: ctx.reason,
        partial_result,
        evidence,
        unfinished,
        next_step,
        turns_used: ctx.turns_used,
        max_rounds: ctx.max_rounds,
        requests_used: ctx.requests_used,
        request_budget: ctx.request_budget,
        tool_use_count: ctx.tool_use_count,
        total_tokens: ctx.total_tokens,
        duration_ms: ctx.duration_ms,
        checkpoint_saved: ctx.checkpoint_saved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_without_final_text_explicitly_states_no_acceptable_conclusion() {
        let messages = vec![
            StarMessage::user("investigate retries"),
            StarMessage::assistant_with_tool_calls(vec![crate::types::StarToolCall {
                id: "r1".into(),
                call_type: "function".into(),
                function: crate::types::StarToolCallFunction {
                    name: "Read".into(),
                    arguments: "{\"file_path\":\"src/a.rs\"}".into(),
                },
            }]),
            StarMessage::tool("r1", "src/a.rs:42 retry loop calls client"),
        ];
        let h = build_handoff(HandoffContext {
            task_id: "agent-x".into(),
            attempt: 1,
            resumed_from: None,
            origin_task_id: None,
            remaining_turn_budget: None,
            status: HandoffStatus::MaxTurns,
            reason: "Max turns reached; final summary could not complete within the turn budget"
                .into(),
            messages,
            streamed_text: String::new(),
            turns_used: 12,
            max_rounds: 12,
            requests_used: 12,
            request_budget: None,
            tool_use_count: 1,
            total_tokens: 100,
            duration_ms: 187_000,
            checkpoint_saved: true,
            is_explorer: true,
        });
        assert_eq!(h.status, HandoffStatus::MaxTurns);
        assert!(h.partial_result.is_empty());
        assert!(!h.evidence.is_empty());
        assert!(h.evidence[0].contains("src/a.rs:42 retry loop"));
        let rendered = h.render_for_main();
        assert!(rendered.contains("none — task did not produce an acceptable conclusion"));
        assert!(rendered.contains("false)"));
        assert!(!rendered.contains("Task completed"));
    }

    #[test]
    fn handoff_with_final_summary_marks_it_partial_on_max_turns() {
        let messages = vec![
            StarMessage::user("investigate retries"),
            StarMessage::assistant("Found retry in A; B not verified yet"),
        ];
        let h = build_handoff(HandoffContext {
            task_id: "agent-y".into(),
            attempt: 1,
            resumed_from: None,
            origin_task_id: None,
            remaining_turn_budget: None,
            status: HandoffStatus::MaxTurns,
            reason: "Max turns reached; partial final summary retained".into(),
            messages,
            streamed_text: String::new(),
            turns_used: 12,
            max_rounds: 12,
            requests_used: 12,
            request_budget: None,
            tool_use_count: 0,
            total_tokens: 50,
            duration_ms: 1200,
            checkpoint_saved: true,
            is_explorer: true,
        });
        assert!(h.partial_result.contains("Found retry in A"));
        assert!(!h.status.is_completed());
        assert!(h.render_for_main().contains("is this completed? false"));
    }
}

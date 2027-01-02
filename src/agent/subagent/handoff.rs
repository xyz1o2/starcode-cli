//! 子代理终态 / 暂停交接状态包构造器。
//!
//! 纯本地确定性逻辑，不调用模型：
//! 无论子代理是正常完成、Max turns、时间/请求预算耗尽、超时、异常、取消还是暂停，
//! 都保证产出一份可供 main 直接消费的 `SubAgentHandoff`。

use crate::core::agents::{HandoffStatus, SubAgentHandoff};
use crate::types::StarMessage;

const MAX_EVIDENCE_ITEMS: usize = 12;
const MAX_EVIDENCE_ITEM_CHARS: usize = 600;
/// 单次证据链的总字符上限（按字符计，不是字节）。
const MAX_EVIDENCE_TOTAL_CHARS: usize = 6_000;
/// 进入主模型上下文的摘要上限（字符）。完整文本另存 `partial_result_full`。
pub(crate) const MAX_PARTIAL_CHARS: usize = 8_000;

/// 把进入主模型上下文的正文收敛到 [`MAX_PARTIAL_CHARS`]。
///
/// 完成态与部分完成态共用同一上限：`final_answer_in` 返回完整原文，是为了写入终态
/// 记录的 `partial_result_full` 与 `.txt` 交接包；但 `SubAgentResult.output`、
/// `Agent` 工具的 `llm_content` 以及 `<task-notification>` 都会进入主模型上下文，
/// 而 `Agent` 在工具结果预算里是豁免的，所以这里必须有界（超限带 `… (truncated)` 标记）。
pub(crate) fn bounded_for_main(text: &str) -> String {
    truncate_chars(text, MAX_PARTIAL_CHARS)
}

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

/// 生成给主上下文用的有界摘要，并在发生截断时返回完整原文。
///
/// 返回 `(bounded, full)`：`full` 仅在原文超过 `MAX_PARTIAL_CHARS` 时是 `Some`，
/// 由 `build_handoff` 写入终态记录的 `partial_result_full` 字段；主上下文只看到
/// `bounded`（带 `… (truncated)` 标记），完整版可从终态记录读取。
fn bounded_summary(text: &str) -> (String, Option<String>) {
    if text.chars().count() <= MAX_PARTIAL_CHARS {
        (text.to_string(), None)
    } else {
        (bounded_for_main(text), Some(text.to_string()))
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
///
/// 返回**完整**文本（不截断）：完成态它是交付正文；完成态与部分完成态都由
/// `build_handoff` 截出有界摘要并把完整文本存入终态记录，避免第 16 轮总结尾部结论被 8K 截断丢掉。
/// 调用方若要把返回值放进主模型上下文（`SubAgentResult.output`），必须经过
/// [`bounded_for_main`]。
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
        .map(str::to_string)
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
    let out = items.split_off(keep_from);
    // 总证据按**字符**计（不是字节），且从最新条目往旧累加预算：
    // 最近发生的工具调用最能代表当前结论，最早条目先被丢弃。
    let mut budget = MAX_EVIDENCE_TOTAL_CHARS;
    let mut kept: Vec<String> = Vec::with_capacity(out.len());
    for line in out.into_iter().rev() {
        let chars = line.chars().count();
        if chars > budget {
            break;
        }
        budget -= chars;
        kept.push(line);
    }
    kept.reverse();
    kept
}

/// 失败但无最终正文时，尝试提取最近一次非空的助手中间说明作为线索，并明确标注非结论。
///
/// 返回**完整**文本（不截断）：由 `build_handoff` 截出有界摘要，完整版存入
/// `partial_result_full`，避免 8K 截断丢掉尾部结论。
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
        .map(str::to_string)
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
    // 先得到完整结论文本，再截出进入主上下文的有界摘要。
    // 完整原文只在被截断时写入 `partial_result_full`，避免第 16 轮总结尾部的
    // 结论因 8K 上限丢失；主模型上下文与通知摘要仍只看到有界版本。
    let (full_text, has_final_conclusion) = match &final_text {
        Some(text) if ctx.status.is_completed() => (text.clone(), true),
        Some(text) => (text.clone(), false),
        None => {
            if !ctx.streamed_text.trim().is_empty() && ctx.status.is_completed() {
                (ctx.streamed_text.clone(), true)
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
    let (partial_result, partial_result_full) = bounded_summary(&full_text);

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
        partial_result_full,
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

    /// 超长总结（如第 16 轮 14083 字符的最终总结）不得因 8K 截断丢失尾部结论：
    /// 主上下文看有界摘要（带截断标记），终态记录看完整原文。
    #[test]
    fn long_final_summary_keeps_full_text_out_of_the_main_context() {
        let full = format!(
            "HEAD_MARKER {}{} TAIL_CONCLUSION_MARKER",
            "结论".repeat(4_000),
            " detail ".repeat(1_000)
        );
        assert!(full.chars().count() > MAX_PARTIAL_CHARS);
        let messages = vec![
            StarMessage::user("investigate retries"),
            StarMessage::assistant(full.clone()),
        ];
        let h = build_handoff(HandoffContext {
            task_id: "agent-long".into(),
            attempt: 1,
            resumed_from: None,
            origin_task_id: None,
            remaining_turn_budget: None,
            status: HandoffStatus::MaxTurns,
            reason: "Max turns reached; partial final summary retained".into(),
            messages,
            streamed_text: String::new(),
            turns_used: 24,
            max_rounds: 24,
            requests_used: 24,
            request_budget: None,
            tool_use_count: 1,
            total_tokens: 500,
            duration_ms: 1000,
            checkpoint_saved: true,
            is_explorer: true,
        });

        // 主模型上下文的有界摘要：截断到 MAX_PARTIAL_CHARS 并带标记，不包含尾部。
        assert!(h.partial_result.chars().count() <= MAX_PARTIAL_CHARS + 16);
        assert!(h.partial_result.ends_with("… (truncated)"));
        assert!(h.partial_result.contains("HEAD_MARKER"));
        assert!(!h.partial_result.contains("TAIL_CONCLUSION_MARKER"));

        // 完整原文保存在终态记录字段，且落盘包与详情页都能看到尾部结论。
        assert_eq!(h.partial_result_full.as_deref(), Some(full.as_str()));
        let terminal = h.render_terminal_package();
        assert!(terminal.contains("TAIL_CONCLUSION_MARKER"), "{terminal}");
        assert!(h.render_for_detail().contains("TAIL_CONCLUSION_MARKER"));
        // 主上下文文本明确说明截断并指向完整字段。
        let main = h.render_for_main();
        assert!(main.contains("Summary truncated"));
        assert!(main.contains("partial_result_full"));
        assert!(!main.contains("TAIL_CONCLUSION_MARKER"), "{main}");
    }

    /// 未超限的总结不写 partial_result_full，也不带截断标记。
    #[test]
    fn short_final_summary_is_not_marked_truncated() {
        let messages = vec![
            StarMessage::user("investigate retries"),
            StarMessage::assistant("Found retry in A; B not verified yet"),
        ];
        let h = build_handoff(HandoffContext {
            task_id: "agent-short".into(),
            attempt: 1,
            resumed_from: None,
            origin_task_id: None,
            remaining_turn_budget: None,
            status: HandoffStatus::MaxTurns,
            reason: "Max turns reached; partial final summary retained".into(),
            messages,
            streamed_text: String::new(),
            turns_used: 4,
            max_rounds: 4,
            requests_used: 4,
            request_budget: None,
            tool_use_count: 1,
            total_tokens: 100,
            duration_ms: 1000,
            checkpoint_saved: true,
            is_explorer: true,
        });
        assert!(h.partial_result_full.is_none());
        assert!(!h.partial_result.contains("(truncated)"));
        assert!(!h.render_for_main().contains("Summary truncated"));
    }

    /// extract_evidence 的总预算从最新条目往旧累加（按字符计），保留最近证据、
    /// 丢弃最早条目；不能保留最早条目而丢掉最新结论。
    #[test]
    fn extract_evidence_keeps_newest_entries_and_counts_chars() {
        let mut messages = vec![StarMessage::user("investigate")];
        for i in 0..12 {
            messages.push(StarMessage::tool(
                &format!("call-{i}"),
                format!("EVIDENCE_ITEM_{i} {}", "字".repeat(550)),
            ));
        }
        let evidence = extract_evidence(&messages);
        assert!(!evidence.is_empty());
        // 最新条目必须在，最早条目被预算挤掉。
        assert!(evidence.iter().any(|e| e.contains("EVIDENCE_ITEM_11")));
        assert!(!evidence.iter().any(|e| e.contains("EVIDENCE_ITEM_0")));
        // 总量按字符计不超过预算（含条目前缀 "- Tool: "）。
        let total: usize = evidence.iter().map(|e| e.chars().count()).sum();
        assert!(
            total <= MAX_EVIDENCE_TOTAL_CHARS,
            "evidence chars {total} exceeds {MAX_EVIDENCE_TOTAL_CHARS}"
        );
        // 结果按时间顺序排列（最旧在前、最新在后）。
        let last = evidence.last().unwrap();
        assert!(last.contains("EVIDENCE_ITEM_11"), "{last}");
    }

    /// Completed 路径：主上下文有界（≤ 8K + 截断标记），完整原文在 `partial_result_full`
    /// 与终态 `.txt` 包里。
    #[test]
    fn completed_long_final_answer_is_bounded_for_main() {
        let full = format!(
            "COMPLETED_HEAD {} COMPLETED_TAIL_CONCLUSION",
            "结论".repeat(4_000)
        );
        assert!(full.chars().count() > MAX_PARTIAL_CHARS);
        let messages = vec![
            StarMessage::user("audit the repo"),
            StarMessage::assistant(full.clone()),
        ];
        let h = build_handoff(HandoffContext {
            task_id: "agent-completed-long".into(),
            attempt: 1,
            resumed_from: None,
            origin_task_id: None,
            remaining_turn_budget: None,
            status: HandoffStatus::Completed,
            reason: "Subagent completed its task and returned a final handoff".into(),
            messages,
            streamed_text: String::new(),
            turns_used: 3,
            max_rounds: 24,
            requests_used: 3,
            request_budget: Some(40),
            tool_use_count: 2,
            total_tokens: 300,
            duration_ms: 900,
            checkpoint_saved: true,
            is_explorer: true,
        });
        assert_eq!(h.status, HandoffStatus::Completed);
        // 主上下文的有界摘要：不超上限、带标记、不含尾部。
        assert!(h.partial_result.chars().count() <= MAX_PARTIAL_CHARS + 16);
        assert!(h.partial_result.ends_with("… (truncated)"));
        assert!(h.partial_result.contains("COMPLETED_HEAD"));
        assert!(!h.partial_result.contains("COMPLETED_TAIL_CONCLUSION"));
        // 完整原文留在终态记录字段与落盘包。
        assert_eq!(h.partial_result_full.as_deref(), Some(full.as_str()));
        let terminal = h.render_terminal_package();
        assert!(terminal.contains("COMPLETED_TAIL_CONCLUSION"), "{terminal}");
        assert!(h.render_for_detail().contains("COMPLETED_TAIL_CONCLUSION"));
        // 主上下文文本不含尾部结论，并说明完整版位置。
        let main = h.render_for_main();
        assert!(main.contains("Summary truncated"));
        assert!(!main.contains("COMPLETED_TAIL_CONCLUSION"), "{main}");
    }

    /// `bounded_for_main` 是 Completed 输出进主上下文的统一入口：超限截断并带标记，
    /// 未超限原样返回且不带标记。
    #[test]
    fn bounded_for_main_marks_only_overlong_text() {
        let short = "short final answer";
        assert_eq!(bounded_for_main(short), short);
        assert!(!bounded_for_main(short).contains("(truncated)"));

        let long = format!("HEAD {} TAIL", "字".repeat(MAX_PARTIAL_CHARS + 100));
        let bounded = bounded_for_main(&long);
        assert!(bounded.chars().count() <= MAX_PARTIAL_CHARS + 16);
        assert!(bounded.ends_with("… (truncated)"));
        assert!(!bounded.contains("TAIL"));
        // 边界值：恰好等于上限不截断。
        let exact = "x".repeat(MAX_PARTIAL_CHARS);
        assert_eq!(bounded_for_main(&exact), exact);
    }
}

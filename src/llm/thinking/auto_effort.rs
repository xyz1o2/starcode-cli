//! 每次请求的 Auto 思考档位适配。
//!
//! 同步复用现有 Router 的复杂度分类，只负责将分类结果映射为具体档位。
//! 不维护关键词规则，不猜续写意图，不读取全局状态，也不执行 I/O 或请求模型。
//! 显式档位原样保留；Auto 只产生 Low、Medium 或 High。

use crate::agent::router::Router;
use crate::core::routing::RequestComplexity;
use crate::types::{StarMessage, StarTool, ThinkingEffort};

/// 为一次 provider 请求解析最终档位，避免把内部的 Auto 值发给服务端。
pub fn resolve_effort_for_request(
    requested: &ThinkingEffort,
    messages: &[StarMessage],
    tools: &Option<Vec<StarTool>>,
) -> ThinkingEffort {
    if !matches!(requested, ThinkingEffort::Auto) {
        return requested.clone();
    }

    let mut user_messages = messages
        .iter()
        .rev()
        .filter(|message| message.role == "user");
    // 只取最近的用户消息；空内容也代表当前输入，不能回溯到更早的任务。
    let prompt = user_messages
        .next()
        .and_then(|message| message.content.as_deref())
        .unwrap_or_default();
    let complexity = Router::classify(prompt, user_messages.count());
    let has_tools = tools.as_ref().is_some_and(|tools| !tools.is_empty());
    effort_for_complexity(complexity, has_tools)
}

fn effort_for_complexity(complexity: RequestComplexity, has_tools: bool) -> ThinkingEffort {
    match complexity {
        RequestComplexity::Simple if !has_tools => ThinkingEffort::Low,
        RequestComplexity::Simple | RequestComplexity::Medium => ThinkingEffort::Medium,
        RequestComplexity::Complex => ThinkingEffort::High,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complexity_mapping_is_explicit_and_never_selects_extended_effort() {
        for (complexity, has_tools, expected) in [
            (RequestComplexity::Simple, false, ThinkingEffort::Low),
            (RequestComplexity::Simple, true, ThinkingEffort::Medium),
            (RequestComplexity::Medium, false, ThinkingEffort::Medium),
            (RequestComplexity::Medium, true, ThinkingEffort::Medium),
            (RequestComplexity::Complex, false, ThinkingEffort::High),
            (RequestComplexity::Complex, true, ThinkingEffort::High),
        ] {
            assert_eq!(effort_for_complexity(complexity, has_tools), expected);
        }
    }

    #[test]
    fn requests_use_the_existing_router_without_diagnostic_overrides() {
        for prompt in [
            "hello",
            "Debug this concurrent memory leak",
            "排查并发任务中的内存泄漏根因",
            "review changes across the codebase",
        ] {
            assert_eq!(
                resolve_effort_for_request(
                    &ThinkingEffort::Auto,
                    &[StarMessage::user(prompt)],
                    &None,
                ),
                effort_for_complexity(Router::classify(prompt, 0), false),
                "{prompt}",
            );
        }
    }

    #[test]
    fn latest_user_message_is_used_without_inheriting_earlier_task_text() {
        let earlier_task = StarMessage::user("界".repeat(801));
        for prompt in ["continue", "继续。", "hello", ""] {
            let messages = [
                earlier_task.clone(),
                StarMessage::assistant("prior work"),
                StarMessage::user(prompt),
                StarMessage::tool("call-1", "tool output is not user input"),
            ];
            assert_eq!(
                resolve_effort_for_request(&ThinkingEffort::Auto, &messages, &None),
                ThinkingEffort::Low,
                "{prompt:?}",
            );
        }
        let mut empty = StarMessage::user("");
        empty.content = None;
        assert_eq!(
            resolve_effort_for_request(&ThinkingEffort::Auto, &[earlier_task, empty], &None),
            ThinkingEffort::Low,
        );
    }

    #[test]
    fn auto_preserves_router_history_and_prompt_length_thresholds() {
        for (user_turns, expected) in [
            (1, ThinkingEffort::Low),
            (4, ThinkingEffort::Low),
            (5, ThinkingEffort::Medium),
            (8, ThinkingEffort::Medium),
            (9, ThinkingEffort::High),
        ] {
            let messages = vec![StarMessage::user("hello"); user_turns];
            assert_eq!(
                resolve_effort_for_request(&ThinkingEffort::Auto, &messages, &None),
                expected,
                "user turns: {user_turns}",
            );
        }
        for (length, expected) in [
            (200, ThinkingEffort::Low),
            (201, ThinkingEffort::Medium),
            (800, ThinkingEffort::Medium),
            (801, ThinkingEffort::High),
        ] {
            let messages = [StarMessage::user("界".repeat(length))];
            assert_eq!(
                resolve_effort_for_request(&ThinkingEffort::Auto, &messages, &None),
                expected,
                "characters: {length}",
            );
        }
    }

    #[test]
    fn absent_and_empty_tool_lists_do_not_raise_effort() {
        let tools: Option<Vec<StarTool>> = Some(vec![serde_json::from_value(serde_json::json!({
            "type": "function",
            "function": {
                "name": "Read", "description": "Read a file",
                "parameters": {"type": "object", "properties": {}, "required": []}
            }
        }))
        .unwrap()]);
        let messages = [StarMessage::user("hello")];
        for empty_tools in [None, Some(Vec::new())] {
            assert_eq!(
                resolve_effort_for_request(&ThinkingEffort::Auto, &messages, &empty_tools),
                ThinkingEffort::Low,
            );
        }
        assert_eq!(
            resolve_effort_for_request(&ThinkingEffort::Auto, &messages, &tools),
            ThinkingEffort::Medium,
        );
    }

    #[test]
    fn assistant_and_tool_messages_do_not_inflate_user_history() {
        let mut messages = vec![StarMessage::user("hello")];
        for _ in 0..10 {
            messages.push(StarMessage::assistant("assistant output"));
            messages.push(StarMessage::tool("call-1", "tool output"));
        }
        assert_eq!(
            resolve_effort_for_request(&ThinkingEffort::Auto, &messages, &None),
            ThinkingEffort::Low,
        );
        assert_eq!(
            resolve_effort_for_request(&ThinkingEffort::Auto, &[], &None),
            ThinkingEffort::Low,
        );
    }

    #[test]
    fn explicit_effort_is_never_reclassified() {
        let messages = [StarMessage::user("界".repeat(801))];
        for effort in [
            ThinkingEffort::Off,
            ThinkingEffort::Low,
            ThinkingEffort::Medium,
            ThinkingEffort::High,
            ThinkingEffort::Xhigh,
            ThinkingEffort::Max,
        ] {
            assert_eq!(
                resolve_effort_for_request(&effort, &messages, &None),
                effort
            );
        }
    }
}

//! 旧版会话 transcript 重建为 agent 协议消息。
//!
//! 该转换是纯内存操作，由 session manager 在快照缺失原生 agent 消息时调用；
//! 按历史顺序保留可验证的用户、助手、工具调用与工具结果，不创建 I/O 或异步任务。

use crate::types::{ChatEntry, ChatEntryType, StarMessage, StarToolCall};
use std::collections::HashSet;

pub(super) fn reconstruct_legacy_agent_messages(history: &[ChatEntry]) -> Vec<StarMessage> {
    let mut messages = Vec::new();
    let mut known_tool_call_ids = HashSet::new();

    for entry in history {
        if entry.is_welcome || entry.is_streaming == Some(true) {
            continue;
        }

        match entry.entry_type {
            ChatEntryType::User if !entry.content.trim().is_empty() || !entry.images.is_empty() => {
                let mut message = StarMessage::user(entry.content.clone());
                message.images = entry.images.clone();
                messages.push(message);
            }
            ChatEntryType::User => {}
            ChatEntryType::Assistant => {
                let tool_calls = entry
                    .tool_calls
                    .as_ref()
                    .map(|calls| valid_tool_calls(calls))
                    .unwrap_or_default();
                let has_content = !entry.content.trim().is_empty();
                let has_reasoning = entry
                    .reasoning_content
                    .as_ref()
                    .is_some_and(|reasoning| !reasoning.trim().is_empty());

                if has_content || has_reasoning || !tool_calls.is_empty() {
                    let mut message = StarMessage::assistant(entry.content.clone());
                    if has_reasoning {
                        message = message.with_reasoning(
                            entry.reasoning_content.clone().expect("checked above"),
                        );
                    }
                    if !tool_calls.is_empty() {
                        known_tool_call_ids.extend(tool_calls.iter().map(|call| call.id.clone()));
                        message = message.with_tool_calls(tool_calls);
                    }
                    messages.push(message);
                }
            }
            ChatEntryType::ToolCall => {
                let tool_call = entry
                    .tool_call
                    .as_ref()
                    .filter(|call| valid_tool_call(call))
                    .cloned();
                if let Some(tool_call) = tool_call {
                    known_tool_call_ids.insert(tool_call.id.clone());
                    messages.push(StarMessage::assistant_with_tool_calls(vec![tool_call]));
                }
            }
            ChatEntryType::ToolResult => {
                let Some(tool_call_id) = entry
                    .tool_call
                    .as_ref()
                    .map(|call| call.id.as_str())
                    .filter(|id| known_tool_call_ids.contains(*id))
                else {
                    continue;
                };
                let output = entry
                    .tool_result
                    .as_ref()
                    .and_then(|result| result.output.as_deref().or(result.error.as_deref()))
                    .filter(|output| !output.trim().is_empty());
                if let Some(output) = output {
                    messages.push(StarMessage::tool(tool_call_id, output));
                }
            }
            _ => {}
        }
    }

    messages
}

fn valid_tool_calls(calls: &[StarToolCall]) -> Vec<StarToolCall> {
    calls
        .iter()
        .filter(|call| valid_tool_call(call))
        .cloned()
        .collect()
}

fn valid_tool_call(call: &StarToolCall) -> bool {
    !call.id.trim().is_empty()
        && !call.function.name.trim().is_empty()
        && serde_json::from_str::<serde_json::Value>(&call.function.arguments).is_ok()
}

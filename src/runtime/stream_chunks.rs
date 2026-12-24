use crate::core::i18n;
use crate::runtime::messages::StreamMessage;
use crate::types::StreamingChunkType;
use tokio::sync::mpsc;

pub async fn handle_stream_chunk(
    tx: &mpsc::Sender<StreamMessage>,
    message_id: u64,
    chunk: crate::types::StreamingChunk,
) -> bool {
    match chunk.chunk_type {
        StreamingChunkType::Content => {
            if let Some(content) = chunk.content {
                let _ = tx
                    .send(StreamMessage::Content {
                        message_id,
                        content,
                    })
                    .await;
            }
        }
        StreamingChunkType::TextDelta => {
            if let Some(content) = chunk.content {
                let _ = tx
                    .send(StreamMessage::TextDelta {
                        message_id,
                        content,
                    })
                    .await;
            }
        }
        StreamingChunkType::ReasoningDelta => {
            if let Some(content) = chunk.content {
                let _ = tx
                    .send(StreamMessage::ReasoningDelta {
                        message_id,
                        content,
                    })
                    .await;
            }
        }
        StreamingChunkType::Thinking => {
            if let Some(content) = chunk.content {
                let _ = tx
                    .send(StreamMessage::Thinking {
                        message_id,
                        content,
                    })
                    .await;
            }
        }
        StreamingChunkType::AssistantNote => {
            if let Some(content) = chunk.content {
                let _ = tx
                    .send(StreamMessage::AssistantNote {
                        message_id,
                        content,
                    })
                    .await;
            }
        }
        StreamingChunkType::Trace => {
            if let Some(trace_event) = chunk.trace_event {
                let _ = tx
                    .send(StreamMessage::Trace {
                        message_id,
                        event: trace_event.event,
                        payload: trace_event.payload,
                    })
                    .await;
            }
        }
        StreamingChunkType::TokenCount => {
            if let Some(tokens) = chunk.token_count {
                let _ = tx
                    .send(StreamMessage::TokenCount {
                        message_id,
                        tokens,
                        usage: chunk.token_usage.clone(),
                    })
                    .await;
            }
        }
        StreamingChunkType::ToolCalls => {
            if let Some(tool_calls) = chunk.tool_calls {
                let _ = tx
                    .send(StreamMessage::ToolCalls {
                        message_id,
                        tool_calls,
                    })
                    .await;
                // Yield to let the UI render tool call entries before results arrive
                tokio::task::yield_now().await;
            }
        }
        StreamingChunkType::ToolResult => {
            if let (Some(tool_call), Some(tool_result)) = (chunk.tool_call, chunk.tool_result) {
                if crate::core::tools::constants::resolve_registered_tool_name(
                    &tool_call.function.name,
                ) == "TodoWrite"
                {
                    let _ = tx.send(StreamMessage::ReloadTasks).await;
                }
                let _ = tx
                    .send(StreamMessage::ToolResult {
                        message_id,
                        tool_call,
                        tool_result,
                    })
                    .await;
                // Yield between tool results so the UI can render each one separately
                tokio::task::yield_now().await;
            }
        }
        StreamingChunkType::ToolProgress => {
            if let Some(progress) = chunk.progress {
                if progress.status == crate::types::ToolProgressStatus::Running {
                    let _ = tx
                        .send(StreamMessage::ToolOutput {
                            message_id,
                            tool_call_id: progress
                                .tool_call_id
                                .unwrap_or(progress.tool_name.clone()),
                            output: progress.message,
                        })
                        .await;
                } else {
                    let prefix = match progress.status {
                        crate::types::ToolProgressStatus::Starting => {
                            i18n::t1("ui.status.starting")
                        }
                        crate::types::ToolProgressStatus::Running => i18n::t1("ui.status.running"),
                        crate::types::ToolProgressStatus::Completed => i18n::t1("ui.status.done"),
                        crate::types::ToolProgressStatus::Failed => {
                            i18n::t1("ui.status.error_prefix")
                        }
                    };

                    let content = format!("{}{} {}", prefix, progress.tool_name, progress.message);
                    let _ = tx
                        .send(StreamMessage::AssistantNote {
                            message_id,
                            content,
                        })
                        .await;
                }
            }
        }
        StreamingChunkType::ToolConfirmation => {
            if let Some(confirmation) = chunk.confirmation {
                let originating_tool_call_id = chunk.tool_call.as_ref().map(|tc| tc.id.clone());
                let tool_call_id = originating_tool_call_id
                    .clone()
                    .unwrap_or_else(|| confirmation.tool_name.clone());
                let _ = tx
                    .send(StreamMessage::ToolConfirmationRequest {
                        message_id,
                        tool_call_id,
                        // chunk 上的 id 本身就是模型侧 tool_call.id，回去时它同时
                        // 能当 correlation 用；仍然标出来源，免得下游按"缺失"处理。
                        originating_tool_call_id,
                        confirmation,
                    })
                    .await;
            }
        }
        StreamingChunkType::Done => {
            let _ = tx.send(StreamMessage::Done { message_id }).await;
            return true;
        }
        StreamingChunkType::Error => {
            // 返回 true 结束这一轮：错误之后没有 Done 可等，
            // 不收尾的话流式会话会一直挂在 select 上。
            let _ = tx
                .send(StreamMessage::Error {
                    message_id,
                    error: chunk.content.unwrap_or_else(|| "Unknown error".to_string()),
                })
                .await;
            return true;
        }
        StreamingChunkType::AgentTaskUpdate => {
            if let (Some(task_id), Some(agent_type), Some(description), Some(status)) = (
                chunk.agent_task_id,
                chunk.agent_type,
                chunk.agent_description,
                chunk.agent_status,
            ) {
                let _ = tx
                    .send(StreamMessage::AgentTaskUpdate {
                        message_id,
                        originating_tool_call_id: chunk.tool_call.map(|call| call.id),
                        task_id,
                        agent_type,
                        description,
                        status,
                        tool_use_count: chunk.agent_tool_use_count.unwrap_or(0),
                        tokens: chunk.agent_tokens.unwrap_or(0),
                        duration_ms: chunk.agent_duration_ms,
                        is_async: chunk.agent_is_async.unwrap_or(false),
                        is_resolved: chunk.agent_is_resolved.unwrap_or(false),
                        is_error: chunk.agent_is_error.unwrap_or(false),
                        last_tool_info: chunk.agent_last_tool_info,
                        name: chunk.agent_name,
                        task_description: chunk.agent_task_description,
                        new_sub_entries: chunk.agent_new_sub_entries.unwrap_or_default(),
                        sub_entries_is_snapshot: chunk
                            .agent_sub_entries_is_snapshot
                            .unwrap_or(false),
                        handoff_summary: chunk.agent_handoff_summary,
                    })
                    .await;
            }
        }
        StreamingChunkType::AgentTeamSnapshot => {
            // content 携带 AgentTeamMember 的 JSON 数组；解析失败按 hub 缺席
            // 处理（清空快照），而不是静默显示上一帧的陈局成员。
            let members = chunk.content.as_deref().and_then(|c| {
                serde_json::from_str::<Vec<crate::runtime::messages::AgentTeamMember>>(c).ok()
            });
            let _ = tx.send(StreamMessage::AgentTeamUpdate(members)).await;
        }
    }
    false
}

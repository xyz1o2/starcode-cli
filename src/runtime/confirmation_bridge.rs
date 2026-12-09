use crate::core::confirmation_bus::types::Message;
use crate::core::i18n;
use crate::runtime::messages::StreamMessage;
use tokio::sync::mpsc;

mod ask_user_question;
mod tool_confirmation;
use ask_user_question::build_ask_user_question_confirmation;
pub use tool_confirmation::build_confirmation_from_tool_call;

#[cfg(test)]
mod tests;

pub async fn relay_confirmation_bus_message(
    tx: &mpsc::Sender<StreamMessage>,
    message_id: u64,
    message: Message,
) {
    match message {
        Message::ToolConfirmationRequest(req) => {
            let args_value = req.tool_call.args.clone().unwrap_or(serde_json::json!({}));
            let args_json = serde_json::to_string(&args_value).unwrap_or_else(|_| "{}".to_string());

            // ask_user_question gets its own confirmation type with parsed options
            let mut confirmation = if req.tool_call.name == "AskUserQuestion" {
                match build_ask_user_question_confirmation(&args_value) {
                    Ok(confirmation) => confirmation,
                    Err(error) => crate::types::ToolConfirmation {
                        tool_name: req.tool_call.name.clone(),
                        operation_type: crate::types::ConfirmationType::AskUserQuestion,
                        details: crate::types::ConfirmationDetails::AskUserQuestion {
                            questions: vec![],
                        },
                        is_dangerous: false,
                        // 正常 executor 已在 create_invocation 拒绝；旧/外部坏请求
                        // 只能展示失败记录，不能变成一个可批准的 permission 卡。
                        outcome: Some(format!("Invalid AskUserQuestion: {error}")),
                        outcome_state: crate::types::ConfirmationOutcomeState::Rejected,
                        reason: None,
                        presentation: Default::default(),
                    },
                }
            } else {
                let synthetic_tool_call = crate::types::StarToolCall {
                    id: req.correlation_id.clone(),
                    call_type: "function".to_string(),
                    function: crate::types::StarToolCallFunction {
                        name: req.tool_call.name.clone(),
                        arguments: args_json,
                    },
                };

                build_confirmation_from_tool_call(&synthetic_tool_call).await
            };

            // Bash 的动作参数已经结构化，不能被说明段落覆盖成 Generic。
            let is_bash =
                crate::core::tools::constants::resolve_registered_tool_name(&req.tool_call.name)
                    == "Bash";
            confirmation.presentation = req.presentation.clone();
            if is_bash {
                // 兼容旧请求：没有展示元数据时仍完整保留原工具提示，不能吞掉安全信息。
                if confirmation.presentation.tool_warning.is_none()
                    && !confirmation.presentation.auto_fallback
                    && req.reason.is_none()
                {
                    confirmation.presentation.tool_warning =
                        req.prompt.clone().or(req.title.clone());
                }
            } else if !matches!(
                confirmation.operation_type,
                crate::types::ConfirmationType::AskUserQuestion
            ) {
                if let Some(prompt) = &req.prompt {
                    if let Some(rest) = prompt.strip_prefix("DIFF_VIEW:") {
                        let mut parts = rest.splitn(2, '\n');
                        let path = parts.next().unwrap_or("unknown").to_string();
                        let diff = parts.next().unwrap_or("").to_string();
                        confirmation.operation_type = crate::types::ConfirmationType::EditFile;
                        confirmation.details = crate::types::ConfirmationDetails::EditFile {
                            file_path: path,
                            diff,
                            old_lines: 0,
                            new_lines: 0,
                        };
                    } else if !prompt.trim().is_empty() {
                        confirmation.operation_type = crate::types::ConfirmationType::Generic;
                        confirmation.details = crate::types::ConfirmationDetails::Generic {
                            title: req
                                .title
                                .clone()
                                .unwrap_or_else(|| "Permission confirmation".to_string()),
                            prompt: prompt.clone(),
                        };
                        confirmation.is_dangerous = true;
                    }
                } else if let Some(title) = &req.title {
                    confirmation.operation_type = crate::types::ConfirmationType::Generic;
                    confirmation.details = crate::types::ConfirmationDetails::Generic {
                        title: title.clone(),
                        prompt: format!("是否允许执行工具 `{}`？", req.tool_call.name),
                    };
                }
            }

            confirmation.tool_name = req.tool_call.name.clone();
            // 权限层原因原样保留，不能用泛用 Auto 提示冒充分类器的实际结果。
            confirmation.reason = req.reason.clone();
            let _ = tx
                .send(StreamMessage::ToolConfirmationRequest {
                    message_id,
                    tool_call_id: req.correlation_id,
                    originating_tool_call_id: req.originating_tool_call_id.clone(),
                    confirmation,
                })
                .await;
        }
        Message::ToolPolicyRejection(rej) => {
            let args_value = rej.tool_call.args.clone().unwrap_or(serde_json::json!({}));
            let args_json = serde_json::to_string(&args_value).unwrap_or_else(|_| "{}".to_string());
            let tool_call_id = format!("policy_reject:{}:{}", message_id, rej.tool_call.name);
            let synthetic_tool_call = crate::types::StarToolCall {
                id: tool_call_id.clone(),
                call_type: "function".to_string(),
                function: crate::types::StarToolCallFunction {
                    name: rej.tool_call.name.clone(),
                    arguments: args_json,
                },
            };

            let mut confirmation = build_confirmation_from_tool_call(&synthetic_tool_call).await;
            confirmation.tool_name = rej.tool_call.name.clone();
            confirmation.outcome = Some(i18n::t1("ui.tool.policy_rejected"));
            confirmation.outcome_state = crate::types::ConfirmationOutcomeState::Rejected;

            let _ = tx
                .send(StreamMessage::ToolConfirmationRequest {
                    message_id,
                    tool_call_id,
                    originating_tool_call_id: None,
                    confirmation,
                })
                .await;
        }
        Message::ToolConfirmationResponse(response) if !response.confirmed => {
            // bus 在 waiter 中断/拒绝时广播精确 correlation；它不属于当前主流。
            // 不依赖转发时的 message_id，避免误取消并发子代理的另一张审批卡。
            let _ = tx
                .send(StreamMessage::Trace {
                    message_id,
                    event: "tool_confirmation_cancelled".to_string(),
                    payload: serde_json::json!({
                        "correlation_id": response.correlation_id,
                    }),
                })
                .await;
        }
        Message::ToolApprovalRecorded(receipt) => {
            let _ = tx
                .send(StreamMessage::ToolApprovalRecorded {
                    correlation_id: receipt.correlation_id,
                    originating_tool_call_id: receipt.originating_tool_call_id,
                    persisted: receipt.persisted,
                    requested_persist: receipt.requested_persist,
                    error: receipt.error,
                })
                .await;
        }
        Message::ContextUpdated(_ctx) => {
            let _ = tx
                .send(StreamMessage::StatsUpdate {
                    au2_compressed: true,
                    // Compression reports a context estimate, not provider usage.
                    token_usage: None,
                })
                .await;
        }
        _ => {}
    }
}

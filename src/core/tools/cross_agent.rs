//! Cross-agent messaging tools — merged from push_notification + send_message + send_user_file

use crate::agent::subagent::runner::AsyncSubagentRunner;
use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, ToolInvocation, ToolLocation, ToolResult,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

// ── SendMessage ──────────────────────────────────────────────────────

/// 消息类型（结构化协议消息）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MessageType {
    #[serde(rename = "plain_text")]
    #[default]
    PlainText,
    #[serde(rename = "broadcast")]
    Broadcast,
    #[serde(rename = "shutdown_request")]
    ShutdownRequest,
    #[serde(rename = "plan_approval_request")]
    PlanApprovalRequest,
    #[serde(rename = "permission_request")]
    PermissionRequest,
}

fn default_message_type() -> MessageType {
    MessageType::PlainText
}

#[derive(Clone)]
pub struct SendMessageTool {
    config: Arc<crate::core::config::Config>,
    agent_registry: Option<Arc<AsyncSubagentRunner>>,
}

impl SendMessageTool {
    pub fn new(config: Arc<crate::core::config::Config>) -> Self {
        Self {
            config,
            agent_registry: None,
        }
    }

    /// 注入 agent 注册表（启用 broadcast/protocol 消息功能）
    pub fn with_agent_registry(mut self, registry: Arc<AsyncSubagentRunner>) -> Self {
        self.agent_registry = Some(registry);
        self
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct SendMessageParams {
    pub target_agent: String,
    pub message: String,
    pub summary: String,
    #[serde(default = "default_message_type")]
    pub message_type: MessageType,
    #[serde(default = "default_priority")]
    pub priority: String,
}

fn default_priority() -> String {
    "normal".to_string()
}

pub struct SendMessageInvocation {
    config: Arc<crate::core::config::Config>,
    params: SendMessageParams,
    agent_registry: Option<Arc<AsyncSubagentRunner>>,
}

impl ToolInvocation for SendMessageInvocation {
    fn set_agent_parent_identity(&mut self, identity: Option<String>) {
        let mut config = (*self.config).clone();
        config.agent_identity = identity;
        self.config = Arc::new(config);
    }

    fn get_description(&self) -> String {
        format!(
            "Send [{}] to agent '{}' (priority: {})",
            self.params.summary, self.params.target_agent, self.params.priority
        )
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        vec![]
    }

    fn execute(
        &self,
        _signal: Option<&tokio_util::sync::CancellationToken>,
        _update_output: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<ToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let config = self.config.clone();
        let params = self.params.clone();
        let registry = self.agent_registry.clone();

        Box::pin(async move {
            if params.summary.trim().is_empty() {
                return Err("SendMessage requires a non-empty 'summary' field".into());
            }

            // hub 路径（Phase 4）：deliver 全走 AgentRouter —— 单播 /
            // 广播 / UnknownTarget 显式报错，绝不写死信文件。
            // 发件人身份：lead 的 config.agent_identity 是 None，固定 "lead"；
            // 子 agent 由 runner 写入自己的身份。
            if let Some(ref reg) = registry {
                let from_identity = config
                    .agent_identity
                    .clone()
                    .unwrap_or_else(|| crate::agent::messaging::LEAD_IDENTITY.to_string());

                let hub_type = match params.message_type {
                    MessageType::Broadcast => crate::agent::messaging::HubMessageType::PlainText,
                    MessageType::PlainText => crate::agent::messaging::HubMessageType::PlainText,
                    MessageType::ShutdownRequest => {
                        crate::agent::messaging::HubMessageType::TaskAssignment // 关停请求在 hub 侧暂归 plain_text 处理
                    }
                    MessageType::PlanApprovalRequest => {
                        crate::agent::messaging::HubMessageType::PlanApprovalRequest
                    }
                    MessageType::PermissionRequest => {
                        crate::agent::messaging::HubMessageType::PermissionRequest
                    }
                };
                let to = if params.target_agent.trim() == "*all" {
                    // 跨机广播：本地广播 + 转发全部对端（§7.2 第 3 条）。
                    // 必须原样传给 runner，不能在这里归一成 "*"。
                    "*all".to_string()
                } else if params.message_type == MessageType::Broadcast {
                    "*".to_string()
                } else {
                    params.target_agent.clone()
                };

                if params.message_type == MessageType::ShutdownRequest {
                    let target = params.target_agent.trim().to_owned();
                    if target == "*" || target == "*all" {
                        return Ok(ToolResult {
                            llm_content: Some("Refused broadcast shutdown_request: use TaskStop per task_id so you don't accidentally stop unrelated background agents.".into()),
                            return_display: Some("Broadcast shutdown refused".into()),
                            output: String::new(),
                            error: Some(crate::core::tools::tools::ToolError {
                                error_type: "InvalidShutdownTarget".into(),
                                message: "Broadcast shutdown_request is not allowed; pass a specific target_agent/task_id.".into(),
                            }),
                            data: None,
                        });
                    }
                    // 优先按任务注册表解析目标；name 别名通过 hub.resolve 解析（分两步加锁，不嵌套锁）。
                    let resolved_task_id: Option<String> = {
                        if let Some(tasks) = config.runtime_subagent_tasks() {
                            if tasks.lock().await.get(&target).is_some() {
                                Some(target.clone())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    };
                    let resolved_task_id = match resolved_task_id {
                        Some(id) => Some(id),
                        None => {
                            if let (Some(hub), Some(tasks)) =
                                (config.runtime_agent_hub(), config.runtime_subagent_tasks())
                            {
                                let resolved_key = hub.lock().await.resolve(&target);
                                if let Some(k) = resolved_key {
                                    let exists = tasks.lock().await.get(&k).is_some();
                                    if exists {
                                        Some(k)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        }
                    };
                    if let Some(task_id) = resolved_task_id {
                        if let Some(tasks) = config.runtime_subagent_tasks() {
                            let requested = tasks.lock().await.request_stop(&task_id);
                            return Ok(ToolResult {
                                llm_content: Some(match requested {
                                    Ok(true) => format!("Shutdown/cancel propagated to subagent {task_id} ({target}). Cancellation is being executed; wait for its <task-notification> with status cancelled and any partial handoff before reporting it stopped."),
                                    Ok(false) => format!("Subagent {task_id} is already finished, paused, stopping, or closed; no cancellation was sent."),
                                    Err(ref e) => format!("Failed to send shutdown to {task_id}: {e}"),
                                }),
                                return_display: Some(format!("Shutdown propagated to {task_id}")),
                                output: String::new(),
                                error: None,
                                data: Some(serde_json::json!({
                                    "shutdown_propagated": matches!(requested, Ok(true)),
                                    "task_id": task_id,
                                })),
                            });
                        }
                    }
                    // 未在本地任务注册表中：回退给 deliver_message 明确报错（不写死信）。
                }
                return reg
                    .deliver_message(
                        &from_identity,
                        &to,
                        &params.message,
                        &params.summary,
                        hub_type,
                    )
                    .await;
            }

            let is_protocol = matches!(
                params.message_type,
                MessageType::ShutdownRequest
                    | MessageType::PlanApprovalRequest
                    | MessageType::PermissionRequest
            );

            // hub 未接线（registry None）：显式失败。旧兜底曾把消息写进
            // `.star/messages/` 文件然后报告成功 —— 全仓库没有消费者，消息
            // 发出去即消失（设计文档 §2 断点 1 的死信反模式）。宁可让模型
            // 看到 "not configured"，也不给它一个假成功。
            let _ = is_protocol;
            Err(
                "Messaging hub is not configured in this runtime (SendMessage registry missing). \
                 This session cannot deliver agent-to-agent messages."
                    .into(),
            )
        })
    }
}

impl BaseDeclarativeTool for SendMessageTool {
    fn name(&self) -> &str {
        "SendMessage"
    }

    fn display_name(&self) -> &str {
        "Send Message"
    }

    fn description(&self) -> &str {
        "Send a message to another agent. Use target_agent='*' for local broadcast, \
         '*all' for broadcast across local agents AND LAN peers, and 'name@peer' to target \
         one specific machine (peer = instance name / id / host; unknown peer is an explicit error). \
         Use message_type for structured protocol messages (shutdown_request/plan_approval_request/permission_request). \
         summary is REQUIRED (3-10 word short description)."
    }

    fn kind(&self) -> Kind {
        Kind::Execute
    }

    fn parameter_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "target_agent": {
                    "type": "string",
                    "description": "Target agent name; '*' broadcasts to local team members; \
                     '*all' broadcasts to local agents AND LAN peers; 'name@peer' sends to that agent on \
                     one specific peer machine."
                },
                "message": {
                    "type": "string",
                    "description": "Full message content."
                },
                "summary": {
                    "type": "string",
                    "description": "A short 3-10 word summary of the message. REQUIRED."
                },
                "message_type": {
                    "type": "string",
                    "enum": ["plain_text", "broadcast", "shutdown_request", "plan_approval_request", "permission_request"],
                    "description": "Type of message. Default: plain_text."
                },
                "priority": {
                    "type": "string",
                    "enum": ["normal", "high"],
                    "description": "Message priority (default: normal)"
                }
            },
            "required": ["target_agent", "message", "summary"]
        })
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let params: SendMessageParams = serde_json::from_value(params)?;
        Ok(Box::new(SendMessageInvocation {
            config: self.config.clone(),
            params,
            agent_registry: self.agent_registry.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shared_message_tool_uses_the_executing_workers_identity() {
        let config = Arc::new(crate::core::config::Config::new(Default::default()));
        let hub = crate::agent::messaging::new_shared_router();
        hub.lock().await.register_entry("lead", "lead", None);
        hub.lock()
            .await
            .register_entry("worker-id", "worker-id", Some("worker".into()));
        let runner = crate::agent::subagent::runner::StarAgentRunner::shared(
            crate::llm::client::StarClient::new("", None, None, None, None),
            config.clone(),
        );
        let registry = Arc::new(
            AsyncSubagentRunner::new(
                runner,
                Arc::new(tokio::sync::Mutex::new(
                    crate::agent::subagent::notification::NotificationQueue::new(),
                )),
            )
            .with_agent_hub(hub.clone()),
        );
        let tool = SendMessageTool::new(config.clone()).with_agent_registry(registry);
        let mut invocation = tool
            .create_invocation(serde_json::json!({
                "target_agent": "lead", "message": "found the caller", "summary": "caller found"
            }))
            .unwrap();
        invocation.set_agent_parent_identity(Some("worker-id".into()));
        invocation.execute(None, None).await.unwrap();
        let messages = hub.lock().await.drain("lead");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].from, "worker-id");
        assert!(config.agent_identity.is_none());
    }
    #[tokio::test]
    async fn shutdown_request_propagates_real_cancel_to_subagent_and_refuses_broadcast() {
        let mut config = crate::core::config::Config::new(Default::default());
        let bus = std::sync::Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let hub = crate::agent::messaging::new_shared_router();
        let services = crate::core::config::RuntimeServices::new(
            None,
            bus,
            None,
            std::sync::Arc::new(crate::core::state::GlobalState::new()),
        )
        .with_agent_hub(hub.clone());
        let tasks = services.subagent_tasks();
        config.install_runtime_services(services);
        let config = std::sync::Arc::new(config);

        let task_id = "agent-shutdown-msg-test";
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let mut g = tasks.lock().await;
            g.register(task_id, "worker".into(), std::path::PathBuf::from("o.txt"));
            g.attach_cancel(task_id, cancel.clone());
        }
        hub.lock()
            .await
            .register_entry(task_id, task_id, Some("worker-alias".into()));

        let tool = SendMessageTool::new(config.clone()).with_agent_registry(std::sync::Arc::new(
            AsyncSubagentRunner::new(
                crate::agent::subagent::runner::StarAgentRunner::shared(
                    crate::llm::client::StarClient::new("", None, None, None, None),
                    config.clone(),
                ),
                std::sync::Arc::new(tokio::sync::Mutex::new(
                    crate::agent::subagent::notification::NotificationQueue::new(),
                )),
            ),
        ));
        // Broadcast shutdown_request must be refused and not cancel anything.
        let broadcast = tool.create_invocation(serde_json::json!({
            "target_agent": "*", "message": "stop all", "summary": "shutdown all", "message_type": "shutdown_request"
        })).unwrap().execute(None, None).await.unwrap();
        assert!(broadcast.error.is_some());
        assert!(!cancel.load(std::sync::atomic::Ordering::SeqCst));

        // Unicast via alias resolves to task_id and propagates cancellation flag immediately.
        let direct = tool.create_invocation(serde_json::json!({
            "target_agent": "worker-alias", "message": "shutdown", "summary": "shutdown worker", "message_type": "shutdown_request"
        })).unwrap().execute(None, None).await.unwrap();
        assert!(direct.error.is_none(), "{:?}", direct.error);
        assert_eq!(
            direct.data.as_ref().unwrap()["shutdown_propagated"],
            serde_json::json!(true)
        );
        assert!(cancel.load(std::sync::atomic::Ordering::SeqCst));
    }
}

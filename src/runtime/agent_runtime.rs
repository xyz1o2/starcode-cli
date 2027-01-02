use crate::agent::messaging::AsyncMessageQueue;
use crate::agent::StarAgent;
use crate::core::confirmation_bus::types::Message;
use crate::runtime::messages::{AgentRequest, StreamMessage, StreamStartKind};
use crate::utils::logging::append_debug_log_line;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::Notify;

pub enum AgentRuntimeOutcome {
    Completed,
    WorkerClosed,
    Shutdown(tokio::sync::mpsc::Sender<Result<(), String>>),
}

pub struct AgentRuntimeContext<'a> {
    pub tx: &'a mpsc::Sender<StreamMessage>,
    pub rx: &'a mut mpsc::Receiver<AgentRequest>,
    pub bus_rx: &'a mut Option<broadcast::Receiver<Message>>,
    pub project_root: Option<&'a Path>,
    pub steering_queue: &'a Arc<AsyncMessageQueue<(u64, crate::types::UserInput)>>,
    pub steering_signal: &'a Arc<Notify>,
    pub message_bus: &'a Arc<crate::core::confirmation_bus::MessageBus>,
}

pub async fn process_control_request(
    agent: &mut StarAgent,
    tx: &mpsc::Sender<StreamMessage>,
    request: AgentRequest,
) {
    if let Some(action) = crate::runtime::control_requests::handle_request(agent, tx, request).await
    {
        crate::runtime::checkpoints::handle_checkpoint_action(agent, tx, action).await;
    }
}

/// Process a user message through the agent runtime.
///
/// # Flow
/// 1. Send Start message to UI
/// 2. Run preflight hooks
/// 3. Check for blocking hook failures
/// 4. Run streaming session (LLM + tools)
/// 5. Run after-agent hooks
/// 6. Apply deferred runtime actions
///
/// # Error Handling
/// - Hook failures block the request
/// - Streaming errors are forwarded to UI
/// - Abort flag allows user cancellation
///
pub async fn process_message(
    agent: &mut StarAgent,
    context: AgentRuntimeContext<'_>,
    message_id: u64,
    input: &crate::types::UserInput,
) -> AgentRuntimeOutcome {
    let message = input.text.as_str();
    // 系统唤醒（后台子代理终态通知）不是用户回合：不发 `UserTurn` 的 Start，
    // 不跑 preflight/after-agent hooks，避免伪造用户消息、误触发一次用户回合的
    // 统计重置和 hooks 副作用。真正内容由 agent 循环在 turn 起点 drain
    // `<task-notification>` 注入。仍发 `Operation` Start 与 Done，界面才能正确
    // 管理处理中状态。
    let is_system_wakeup = input.intent == crate::types::InputIntent::SystemWakeup;
    append_debug_log_line(&format!(
        "[AgentRuntime] Processing message id={}, len={}",
        message_id,
        message.len()
    ));

    let current_model_snapshot = agent.model();
    let hook_once_ledger = agent.hook_once_ledger();
    let start_kind = if is_system_wakeup {
        StreamStartKind::Operation
    } else {
        StreamStartKind::UserTurn {
            model: current_model_snapshot.clone(),
        }
    };
    let _ = context
        .tx
        .send(StreamMessage::Start {
            message_id,
            kind: start_kind,
        })
        .await;
    let preflight_summary = if is_system_wakeup {
        crate::runtime::hooks::HookExecutionSummary::default()
    } else {
        let has_preflight_hooks =
            crate::runtime::hooks::has_preflight_hooks(context.project_root).await;
        if has_preflight_hooks {
            let _ = context
                .tx
                .send(StreamMessage::AssistantNote {
                    message_id,
                    content: "Status: running preflight checks".to_string(),
                })
                .await;
        }

        let summary = crate::runtime::hooks::run_preflight_hooks(
            context.project_root,
            message,
            &hook_once_ledger,
        )
        .await;
        for note in &summary.assistant_notes {
            let _ = context
                .tx
                .send(StreamMessage::AssistantNote {
                    message_id,
                    content: note.clone(),
                })
                .await;
        }
        summary
    };

    if !preflight_summary.blocking_failures.is_empty() {
        let error_msg = format!(
            "Request blocked due to failing blocking hooks:\n- {}",
            preflight_summary.blocking_failures.join("\n- ")
        );
        append_debug_log_line(&format!("[AgentRuntime] {}", error_msg));
        let _ = context
            .tx
            .send(StreamMessage::Error {
                message_id,
                error: error_msg,
            })
            .await;
        crate::runtime::hooks::emit_notification_hook(
            context.project_root,
            "blocking hook failure",
            "hook_blocking_failure",
            &hook_once_ledger,
        )
        .await;
        // 本轮未进入 agent 消费边界，不能把停止指令带到下一条用户请求。
        hook_once_ledger.cancel_pending().await;
        let _ = context.tx.send(StreamMessage::Done { message_id }).await;
        return AgentRuntimeOutcome::Completed;
    }

    let abort_flag = agent.abort_handle();
    let _ = context
        .tx
        .send(StreamMessage::AssistantNote {
            message_id,
            content: "Status: processing request".to_string(),
        })
        .await;

    let mut deferred = crate::runtime::session::DeferredRuntimeActions::default();

    append_debug_log_line("[AgentRuntime] Starting streaming session");
    // 运行中切模型的交接槽：回合跑起来之后 `StarAgent` 被独占借出，运行时
    // 够不到它的 client —— 靠这个共享槽把用户选中的模型递进去。
    let model_switch_cell = agent.model_switch_cell();

    match crate::runtime::streaming_session::run_streaming_session(
        agent,
        &mut deferred,
        crate::runtime::streaming_session::StreamingSessionContext {
            mcp_control: None,
            tx: context.tx,
            rx: context.rx,
            bus_rx: context.bus_rx,
            message_id,
            user_message: message,
            input_intent: input.intent,
            images: &input.images,
            current_model_snapshot: &current_model_snapshot,
            project_root: context.project_root,
            hook_once_ledger: &hook_once_ledger,
            abort_flag: &abort_flag,
            steering_queue: context.steering_queue,
            steering_signal: context.steering_signal,
            message_bus: context.message_bus,
            model_switch_cell: &model_switch_cell,
        },
    )
    .await
    {
        crate::runtime::streaming_session::StreamingSessionResult::Completed => {}
        crate::runtime::streaming_session::StreamingSessionResult::WorkerClosed => {
            append_debug_log_line("[AgentRuntime] Streaming session returned WorkerClosed");
            return AgentRuntimeOutcome::WorkerClosed;
        }
        crate::runtime::streaming_session::StreamingSessionResult::Shutdown => {
            append_debug_log_line("[AgentRuntime] Streaming session drained for Shutdown");
            crate::runtime::session::apply_deferred_runtime_settings(
                agent,
                &mut deferred,
                context.tx,
            )
            .await;
            let Some(response) =
                crate::runtime::session::apply_deferred_context_actions(agent, &mut deferred).await
            else {
                append_debug_log_line(
                    "[AgentRuntime] Shutdown result had no deferred lifecycle acknowledgement",
                );
                return AgentRuntimeOutcome::WorkerClosed;
            };
            return AgentRuntimeOutcome::Shutdown(response);
        }
    }
    append_debug_log_line("[AgentRuntime] Streaming session completed");

    // 计划工具在回合中更改总线策略；同步到长寿命 agent 和 UI，避免下一条消息
    // 仍用旧模式、状态栏也未随之更新。用户在回合中提交的模式切换稍后再应用。
    if let Some(bus) = agent.runtime_message_bus() {
        let policy_mode = bus.approval_mode().await;
        let mode: crate::types::ApprovalMode = policy_mode.into();
        if mode != agent.get_approval_mode() {
            agent.set_approval_mode(mode.clone());
            let _ = context
                .tx
                .send(StreamMessage::ApprovalModeChanged { mode })
                .await;
        }
    }

    if abort_flag.load(std::sync::atomic::Ordering::SeqCst) {
        hook_once_ledger.cancel_pending().await;
    }
    agent.reset_abort();

    if !is_system_wakeup {
        for note in crate::runtime::hooks::run_after_agent_hooks(
            context.project_root,
            message,
            &hook_once_ledger,
        )
        .await
        {
            let _ = context
                .tx
                .send(StreamMessage::AssistantNote {
                    message_id,
                    content: note,
                })
                .await;
        }
    }

    crate::runtime::session::apply_deferred_runtime_actions(agent, &mut deferred, context.tx).await;

    if let Some(action) = deferred.pending_checkpoint_action.take() {
        crate::runtime::checkpoints::handle_checkpoint_action(agent, context.tx, action).await;
    }

    append_debug_log_line(&format!(
        "[AgentRuntime] Message id={} processing complete",
        message_id
    ));
    AgentRuntimeOutcome::Completed
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::core::config::{Config, ConfigParameters};
    use crate::core::hooks::store::{save_store, HookStore};

    /// 阻断提前返回不走 provider，且同一会话下一轮不能再读到旧停止指令。
    #[tokio::test]
    async fn blocked_preflight_drains_stop_results_before_next_request() {
        let directory = tempfile::tempdir().unwrap();
        crate::core::config::trusted_folders::mark_dir_trusted_for_test(directory.path());
        let mut config = Config::new(ConfigParameters {
            target_dir: directory.path().to_owned(),
            cwd: directory.path().to_owned(),
            core_tools: Some(Vec::new()),
            mcp_enabled: Some(false),
            enable_agents: Some(false),
            ..Default::default()
        });
        config.initialize().await.unwrap();
        let mut agent = StarAgent::new(
            "test-api-key",
            Some("test-model".into()),
            Some("http://127.0.0.1:9".into()),
            None,
            None,
            Some(Arc::new(config)),
        )
        .await
        .unwrap();
        let ledger = agent.hook_once_ledger();
        // Notification 也可产生停止输出，必须和 preflight 一并清账。
        let hooks = ["UserPromptSubmit", "Notification"].map(|event| {
            serde_json::from_value(serde_json::json!({
                "name": event, "event": event,
                "command": "printf '%s' '{\"continue\":false,\"stopReason\":\"blocked turn\"}'",
                "timeout_secs": 5, "blocking": false, "enabled": true,
                "created_at": 0, "updated_at": 0
            }))
            .unwrap()
        });
        save_store(
            directory.path(),
            &HookStore {
                hooks: hooks.into(),
            },
        )
        .await
        .unwrap();
        let (tx, mut events) = mpsc::channel(16);
        let (_requests, mut rx) = mpsc::channel(1);
        let mut bus_rx = None;
        let steering_queue = Arc::new(AsyncMessageQueue::new());
        let steering_signal = Arc::new(Notify::new());
        let message_bus = agent.runtime_message_bus().unwrap();
        let input = "blocked".into();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            process_message(
                &mut agent,
                AgentRuntimeContext {
                    tx: &tx,
                    rx: &mut rx,
                    bus_rx: &mut bus_rx,
                    project_root: Some(directory.path()),
                    steering_queue: &steering_queue,
                    steering_signal: &steering_signal,
                    message_bus: &message_bus,
                },
                7,
                &input,
            ),
        )
        .await
        .expect("blocked preflight must not reach the provider");
        assert!(matches!(outcome, AgentRuntimeOutcome::Completed));
        let mut saw_error = false;
        let mut saw_done = false;
        while let Ok(event) = events.try_recv() {
            match event {
                StreamMessage::Error { message_id, error } => {
                    assert_eq!(message_id, 7);
                    assert!(error.contains("blocked turn"));
                    saw_error = true;
                }
                StreamMessage::Done { message_id } => {
                    assert_eq!(message_id, 7);
                    saw_done = true;
                }
                _ => {}
            }
        }
        assert!(saw_error && saw_done);
        assert!(ledger.drain_results_since(0).is_empty());
        save_store(directory.path(), &HookStore { hooks: Vec::new() })
            .await
            .unwrap();
        assert!(crate::runtime::hooks::run_preflight_hooks(
            Some(directory.path()),
            "next request",
            &ledger,
        )
        .await
        .blocking_failures
        .is_empty());
        assert!(ledger.drain_results_since(0).is_empty());
    }
}

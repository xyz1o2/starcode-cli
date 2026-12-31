use crate::agent::messaging::AsyncMessageQueue;
use crate::agent::StarAgent;
use crate::runtime::messages::{AgentRequest, StreamMessage};
use crate::utils::logging::append_debug_log_line;
use tokio::sync::mpsc;

/// 主流结束后后台任务仍可能询问权限或撤销确认；空闲 worker 必须持续转发。
/// 同一个 receiver 在空闲与流式处理间移交，避免重复订阅造成重复卡片。
async fn receive_idle_request(
    rx: &mut mpsc::Receiver<AgentRequest>,
    bus_rx: &mut Option<
        tokio::sync::broadcast::Receiver<crate::core::confirmation_bus::types::Message>,
    >,
    tx: &mpsc::Sender<StreamMessage>,
) -> Option<AgentRequest> {
    loop {
        tokio::select! {
            // 控制请求优先，避免繁忙总线阻塞批准、取消或退出。
            biased;
            _ = tx.closed() => return None,
            request = rx.recv() => return request,
            message = async {
                match bus_rx {
                    Some(receiver) => receiver.recv().await,
                    None => std::future::pending().await,
                }
            } => match message {
                Ok(message) => crate::runtime::confirmation_bridge::relay_confirmation_bus_message(
                    tx, 0, message,
                ).await,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => *bus_rx = None,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {},
            }
        }
    }
}

static IDLE_WAKE_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1_000_000_000);
fn next_idle_message_id(_agent: &StarAgent) -> u64 {
    IDLE_WAKE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Agent worker — processes requests from the UI and sends stream messages back.
///
/// Architecture:
/// - Runs in a dedicated tokio task (not a thread)
/// - Receives AgentRequest from UI via `rx`
/// - Sends StreamMessage back to UI via `tx`
/// - Uses steering_queue for interrupt/steering messages
/// - Subscribes to message_bus for tool confirmation requests
///
/// Error handling strategy:
/// - Channel errors (tx closed) → exit gracefully (UI was closed)
/// - Agent processing errors → send StreamMessage::Error back to UI
/// - Panics are caught by tokio's task panic handler
pub async fn agent_worker(
    mut agent: StarAgent,
    mut rx: mpsc::Receiver<AgentRequest>,
    tx: mpsc::Sender<StreamMessage>,
) {
    let steering_queue = std::sync::Arc::new(AsyncMessageQueue::new());
    agent.set_steering_queue(steering_queue.clone());

    let steering_signal = std::sync::Arc::new(tokio::sync::Notify::new());
    agent.set_steering_signal(steering_signal.clone());
    let notification_wakeup = agent
        .runtime_notification_queue()
        .and_then(|q| q.try_lock().ok().map(|guard| guard.wakeup_signal()));

    let worker_cwd = agent.hook_root();

    let message_bus = agent.runtime_message_bus().unwrap_or_else(|| {
        use crate::core::policy::{PolicyEngine, PolicyEngineConfig};
        // 兜底路径要同时带上**权限规则**和**审批模式**：前者不装规则会静默失效，
        // 后者不传的话用户选的 bypassPermissions/plan 在 runtime 缺席时会悄悄退回逐次询问。
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let approval_mode = agent.policy_approval_mode();
        std::sync::Arc::new(crate::core::confirmation_bus::MessageBus::new(
            PolicyEngine::with_project_rules(
                PolicyEngineConfig {
                    approval_mode: Some(approval_mode),
                    ..Default::default()
                },
                &cwd,
            ),
            false,
        ))
    });
    let mut bus_rx = Some(message_bus.subscribe());

    crate::runtime::hooks::run_session_start(worker_cwd.as_deref(), &agent.hook_once_ledger())
        .await;

    // ── 后台代理进度的常驻转发 ──
    // 会话 sink 只活在一个 turn 内（接收端是那条流的一部分），而后台代理会跑过
    // turn 边界。这里留一条与进程同寿的通道：主循环空闲时，后台代理的进度/终态
    // 依旧能变成 StreamMessage 送到 UI，选择器才不会一直显示 Running。
    {
        let (bg_tx, mut bg_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::types::StreamingChunk>();
        crate::agent::subagent::progress::set_bg_progress_sink(bg_tx);
        let fwd_tx = tx.clone();
        tokio::spawn(async move {
            while let Some(chunk) = bg_rx.recv().await {
                // 只转发 Agent 任务更新与 team 快照：其余类型都属于某个具体
                // turn 的流，用一个假的 message_id 混进 UI 只会错位。
                if !matches!(
                    chunk.chunk_type,
                    crate::types::StreamingChunkType::AgentTaskUpdate
                        | crate::types::StreamingChunkType::AgentTeamSnapshot
                ) {
                    continue;
                }
                if fwd_tx.is_closed() {
                    return;
                }
                crate::runtime::stream_chunks::handle_stream_chunk(&fwd_tx, 0, chunk).await;
            }
        });
    }

    append_debug_log_line("[Worker] Started, entering main loop");
    let _ = tx
        .send(StreamMessage::SandboxSession(agent.session_sandbox()))
        .await;

    // 把启动时真正生效的审批模式告诉 UI。`ChatState` 一律以 Default 起步，
    // 而 `--permission-mode` / `--dangerously-skip-permissions` /
    // settings 里的 `permissions.defaultMode` 只落在了 agent 侧 ——
    // 不补这一条，状态栏和 `/permissions` 会一直谎报 default。
    {
        let mode = agent.get_approval_mode();
        if mode != crate::types::ApprovalMode::Default {
            append_debug_log_line(&format!("[Worker] Initial approval mode: {:?}", mode));
        }
        let _ = tx.send(StreamMessage::ApprovalModeChanged { mode }).await;
    }

    {
        let acknowledgement = agent.initial_runtime_settings_acknowledgement();
        let _ = tx
            .send(StreamMessage::RuntimeSettingsAcknowledged(acknowledgement))
            .await;
    }

    let stop_reason = loop {
        // Priority: check steering queue first (for interrupts/steering)
        enum IdleChoice {
            Steering((u64, crate::types::UserInput)),
            Request(Option<AgentRequest>),
            WakeupCheck,
        }
        let choice = if let Some(msg) = steering_queue.try_next() {
            IdleChoice::Steering(msg)
        } else {
            append_debug_log_line("[Worker] Waiting for message on rx...");
            tokio::select! {
                biased;
                req = receive_idle_request(&mut rx, &mut bus_rx, &tx) => IdleChoice::Request(req),
                _ = async {
                    if let Some(sig) = notification_wakeup.as_ref() {
                        sig.notified().await;
                    } else {
                        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                    }
                } => IdleChoice::WakeupCheck,
                _ = tokio::time::sleep(std::time::Duration::from_millis(2000)) => IdleChoice::WakeupCheck,
            }
        };

        let next_message = match choice {
            IdleChoice::Steering(msg) => {
                append_debug_log_line("[Worker] Got message from steering_queue");
                Some(msg)
            }
            IdleChoice::WakeupCheck => {
                let has_ready = match agent.runtime_notification_queue() {
                    Some(q) => q.lock().await.pending_count() > 0,
                    None => false,
                };
                if !has_ready {
                    continue;
                }
                // 系统唤醒：只触发主循环去 drain `<task-notification>`，不以用户消息
                // 身份进入对话。`SystemWakeup` 让运行时跳过 preflight/after-agent hooks
                // 与 UserTurn 开始类型，文本本身不进历史（真正内容由 agent_loop 在 turn
                // 起点注入）。
                let wake_id = next_idle_message_id(&agent);
                Some((
                    wake_id,
                    crate::types::UserInput {
                        text: "Background subagent completion/failure notifications are now available. Read the <task-notification> messages with their handoff packages (status, partial evidence, unfinished scope, next steps), integrate verified findings into your answer, and state incomplete/paused/cancelled outcomes honestly. Do not treat unfinished subagent work as successful.".to_string(),
                        intent: crate::types::InputIntent::SystemWakeup,
                        images: Vec::new(),
                    },
                ))
            }
            IdleChoice::Request(None) => {
                append_debug_log_line("[Worker] rx closed, exiting");
                break ("worker_channel_closed", None);
            }
            IdleChoice::Request(Some(AgentRequest::SendMessage {
                message_id,
                message,
            })) => {
                append_debug_log_line(&format!(
                    "[Worker] Received SendMessage: id={}, msg_len={}",
                    message_id,
                    message.len()
                ));
                Some((message_id, message.into()))
            }
            IdleChoice::Request(Some(AgentRequest::SendUserInput { message_id, input })) => {
                Some((message_id, input))
            }
            IdleChoice::Request(Some(AgentRequest::Shutdown { response })) => {
                append_debug_log_line("[Worker] Received Shutdown while idle");
                break ("ui_shutdown", Some(response));
            }
            IdleChoice::Request(Some(other)) => {
                append_debug_log_line(&format!(
                    "[Worker] Received control request: {:?}",
                    std::mem::discriminant(&other)
                ));
                crate::runtime::agent_runtime::process_control_request(&mut agent, &tx, other)
                    .await;
                continue;
            }
        };

        let Some((message_id, input)) = next_message else {
            continue;
        };
        let message = input;
        append_debug_log_line(&format!("[Worker] Processing message id={}", message_id));

        // Check if tx is still open before processing
        if tx.is_closed() {
            append_debug_log_line("[Worker] tx closed before processing, exiting");
            break ("ui_channel_closed", None);
        }

        let worker_cwd = agent.hook_root();
        match crate::runtime::agent_runtime::process_message(
            &mut agent,
            crate::runtime::agent_runtime::AgentRuntimeContext {
                tx: &tx,
                rx: &mut rx,
                bus_rx: &mut bus_rx,
                project_root: worker_cwd.as_deref(),
                steering_queue: &steering_queue,
                steering_signal: &steering_signal,
                message_bus: &message_bus,
            },
            message_id,
            &message,
        )
        .await
        {
            crate::runtime::agent_runtime::AgentRuntimeOutcome::Completed => {
                append_debug_log_line(&format!(
                    "[Worker] Message id={} processing complete",
                    message_id
                ));
            }
            crate::runtime::agent_runtime::AgentRuntimeOutcome::WorkerClosed => {
                append_debug_log_line("[Worker] process_message returned WorkerClosed");
                break ("worker_channel_closed", None);
            }
            crate::runtime::agent_runtime::AgentRuntimeOutcome::Shutdown(response) => {
                append_debug_log_line("[Worker] process_message completed Shutdown");
                break ("ui_shutdown", Some(response));
            }
        }
    };

    // 退出前传播关闭给所有后台子代理：取消在途请求并短暂等待收尾，关闭后绝不复活。
    agent.shutdown_background_subagents(3000).await;

    let notes = crate::runtime::hooks::run_session_end(
        agent.hook_root().as_deref(),
        stop_reason.0,
        &agent.hook_once_ledger(),
    )
    .await;
    for content in notes {
        let _ = tx.try_send(StreamMessage::AssistantNote {
            message_id: 0,
            content,
        });
    }
    if let Some(response) = stop_reason.1 {
        let _ = response.send(Ok(())).await;
    }
    append_debug_log_line(&format!("[Worker] Exited: {}", stop_reason.0));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::confirmation_bus::types::{
        Message, MessageBusType, ToolConfirmationRequest, ToolConfirmationResponse,
    };

    #[tokio::test]
    async fn idle_worker_relays_background_approval_and_cancellation() {
        let (bus_tx, receiver) = tokio::sync::broadcast::channel(8);
        let mut bus_rx = Some(receiver);
        let (request_tx, mut request_rx) = mpsc::channel(4);
        let (stream_tx, mut stream_rx) = mpsc::channel(4);
        let wait = receive_idle_request(&mut request_rx, &mut bus_rx, &stream_tx);
        let interaction = async {
            bus_tx
                .send(Message::ToolConfirmationRequest(ToolConfirmationRequest {
                    message_type: MessageBusType::ToolConfirmationRequest,
                    tool_call: crate::core::policy::FunctionCall {
                        name: "PluginAction".into(),
                        args: Some(serde_json::json!({})),
                        read_only: None,
                    },
                    policy_identity: None,
                    correlation_id: "background-approval".into(),
                    server_name: None,
                    title: None,
                    prompt: None,
                    reason: None,
                    presentation: Default::default(),
                    originating_tool_call_id: Some("child-call".into()),
                }))
                .unwrap();
            assert!(
                matches!(stream_rx.recv().await, Some(StreamMessage::ToolConfirmationRequest {
                message_id: 0, ref tool_call_id, ..
            }) if tool_call_id == "background-approval")
            );
            bus_tx
                .send(Message::ToolConfirmationResponse(
                    ToolConfirmationResponse::from_user_decision(
                        "background-approval".into(),
                        crate::types::ToolConfirmationOutcome::Cancel,
                        None,
                    ),
                ))
                .unwrap();
            assert!(matches!(stream_rx.recv().await, Some(StreamMessage::Trace {
                ref event, ref payload, ..
            }) if event == "tool_confirmation_cancelled" && payload["correlation_id"] == "background-approval"));
            request_tx
                .send(AgentRequest::EmitStatus("ready".into()))
                .await
                .unwrap();
        };
        let (request, ()) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(wait, interaction)
        })
        .await
        .expect("background approval must be forwarded while idle");
        assert!(matches!(request, Some(AgentRequest::EmitStatus(status)) if status == "ready"));
    }

    #[tokio::test]
    async fn idle_worker_handles_closed_bus_and_ui_without_spinning() {
        let (bus_tx, receiver) = tokio::sync::broadcast::channel(1);
        let mut bus_rx = Some(receiver);
        drop(bus_tx);
        let (request_tx, mut request_rx) = mpsc::channel(1);
        let (stream_tx, mut stream_rx) = mpsc::channel(1);
        let interaction = async {
            tokio::task::yield_now().await;
            request_tx
                .send(AgentRequest::EmitStatus("ready".into()))
                .await
                .unwrap();
        };
        let (request, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(
                receive_idle_request(&mut request_rx, &mut bus_rx, &stream_tx),
                interaction
            )
        })
        .await
        .expect("closed bus must not block requests");
        assert!(matches!(request, Some(AgentRequest::EmitStatus(_))));
        stream_rx.close();
        assert!(
            receive_idle_request(&mut request_rx, &mut bus_rx, &stream_tx)
                .await
                .is_none()
        );
    }
}

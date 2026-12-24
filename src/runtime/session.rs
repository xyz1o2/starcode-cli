use crate::agent::messaging::AsyncMessageQueue;
use crate::agent::StarAgent;
use crate::core::confirmation_bus::types::{Message, ToolConfirmationResponse};
use crate::runtime::messages::{
    AgentRequest, PendingCheckpointAction, RuntimeSettingsMutation, StreamMessage, StreamStartKind,
};
use crate::utils::logging::append_debug_log_line;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::sync::Notify;

/// 流式回合结束后才可接触 agent 原生上下文的操作。
///
/// 必须保持收到请求的顺序：例如 `AppendContext` 后的 save 应保存追加内容，
/// 而 save 后的 `AppendContext` 则不应提前混入那个快照。
enum DeferredContextAction {
    Append {
        content: String,
    },
    Reset,
    Save {
        id: String,
        history: Vec<crate::types::ChatEntry>,
        last_usage: Option<crate::types::StarUsage>,
        response: mpsc::Sender<Result<(), String>>,
    },
    /// `/subtask` 在流式回合中到达时不能读 agent 的最终上下文；排到回合结束后
    /// 启动，fork 才能看到本轮完整产出。
    RunSubtask {
        task: String,
        description: String,
        response: mpsc::Sender<Result<crate::agent::subagent::runner::AsyncLaunchResult, String>>,
    },
    /// 详情页对结束/暂停子代理的续派：与 `/subtask` 一样排到主回合结束后启动，
    /// 避免用旧上下文克隆抢跑，回执返回新 agent_id。
    ResumeSubagent {
        task_id: String,
        input: crate::types::UserInput,
        response: mpsc::Sender<Result<String, String>>,
    },
    /// 此项排在先到达的上下文变更之后，确保退出快照拿到本轮同步的原生消息。
    Shutdown {
        response: mpsc::Sender<Result<(), String>>,
    },
}

#[derive(Default)]
pub struct DeferredRuntimeActions {
    /// 取消状态与 abort flag 分离，保证重复 Abort 不会重复运行 hook 或发送提示。
    abort_notified: bool,
    /// 运行时设置必须保留 UI 到达顺序：在流式回合结束后逐项确认，绝不能把
    /// 模型和 thinking 的最新值各自覆盖成两条无序的副作用。
    pending_runtime_settings: VecDeque<RuntimeSettingsMutation>,
    /// `Some(force)` = 流式期间来过 ListModels，回合结束后补上（force 语义见
    /// `AgentRequest::ListModels`）；多次请求里只要有一次 force 就按 force 算。
    pub pending_models_request: Option<bool>,
    pub pending_plugin_tools_refresh: bool,
    pub pending_mcp_refresh: bool,
    pub pending_mcp_list_servers: bool,
    pub pending_mcp_list_tools: Option<String>,
    pub pending_set_approval_mode: Option<crate::types::ApprovalMode>,
    pub pending_tool_confirmation: Option<(Vec<crate::types::StarToolCall>, u64, bool, bool)>,
    pub pending_checkpoint_action: Option<PendingCheckpointAction>,
    pub pending_update_provider_config: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        Option<bool>,
        Option<String>,
    )>,
    pub pending_compress_request: Option<(u64, Option<String>)>,
    pub pending_generate_note: Option<(crate::runtime::messages::NoteKind, u64, Option<String>)>,
    pub pending_mark_as_read: Vec<String>,
    /// 流式过程中收到的会话上下文变更。必须按接收顺序串行执行，避免
    /// `AppendContext`、save、restore 之间的边界互相穿插。
    pending_context_actions: VecDeque<DeferredContextAction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingRequestOutcome {
    Continue,
    Break,
    /// 已请求中断；继续 drain 当前 stream，等待 agent 同步最终原生上下文。
    Abort,
    Return,
    /// 已请求终止；继续 drain 当前 stream，等待 agent 同步最终原生上下文。
    Shutdown,
}

pub struct StreamingRequestContext<'a> {
    pub mcp_control: Option<crate::core::config::Config>,
    pub tx: &'a mpsc::Sender<StreamMessage>,
    pub message_id: u64,
    pub user_message: &'a str,
    pub current_model_snapshot: &'a str,
    pub project_root: Option<&'a Path>,
    pub hook_once_ledger: &'a crate::core::hooks::runner::OnceLedger,
    pub abort_flag: &'a std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub steering_queue: &'a Arc<AsyncMessageQueue<(u64, crate::types::UserInput)>>,
    pub steering_signal: &'a Arc<Notify>,
    pub message_bus: &'a Arc<crate::core::confirmation_bus::MessageBus>,
    pub(crate) subagent_tasks: Option<crate::agent::subagent::tasks::SharedSubagentTasks>,
    /// 运行中切模型的交接槽。回合跑起来之后 `StarAgent` 是被独占借出的，
    /// 运行时够不到它的 client —— 靠这个槽把用户选中的模型递进去。
    pub model_switch_cell: &'a crate::agent::model_switch::ModelSwitchCell,
}

pub async fn handle_streaming_request(
    deferred: &mut DeferredRuntimeActions,
    request: Option<AgentRequest>,
    context: StreamingRequestContext<'_>,
) -> StreamingRequestOutcome {
    if deferred
        .pending_context_actions
        .iter()
        .any(|action| matches!(action, DeferredContextAction::Shutdown { .. }))
    {
        // Shutdown 是上下文队列的屏障：其后的动作不会执行，必须及时答复而非悬空。
        // 不挡确认、定向停止等安全控制，也不在这里启动新的主回合。
        match request {
            Some(AgentRequest::SendSubagentInput { response, .. }) => {
                let _ = response.try_send(Err(
                    "Cannot send subagent input after Shutdown has been requested.".to_string(),
                ));
                return StreamingRequestOutcome::Continue;
            }
            Some(AgentRequest::SaveSession { response, .. }) => {
                let _ = response
                    .send(Err(crate::core::i18n::t1("ui.session.restore.worker_busy")))
                    .await;
                return StreamingRequestOutcome::Continue;
            }
            Some(AgentRequest::ResumeBackgroundAgent { .. }) => {
                // 关闭屏障：不再复活任何代理。
                return StreamingRequestOutcome::Continue;
            }
            Some(AgentRequest::ResumeSubagentFromDetail { response, .. }) => {
                let _ = response.try_send(Err(
                    "Cannot resume a subagent after Shutdown has been requested.".to_string(),
                ));
                return StreamingRequestOutcome::Continue;
            }
            Some(AgentRequest::RunSubtask { response, .. }) => {
                let _ = response
                    .send(Err(crate::core::i18n::t1("ui.session.restore.worker_busy")))
                    .await;
                return StreamingRequestOutcome::Continue;
            }
            Some(AgentRequest::AppendContext { .. } | AgentRequest::ResetSession) => {
                return StreamingRequestOutcome::Continue;
            }
            _ => {}
        }
    }
    match request {
        Some(AgentRequest::Abort) => {
            context.abort_flag.store(true, Ordering::SeqCst);
            if deferred.abort_notified {
                return StreamingRequestOutcome::Abort;
            }
            deferred.abort_notified = true;
            // ESC 不是正常完成，取消进行中的同步和后台 hook，不再运行 Stop。
            context.hook_once_ledger.cancel_background();
            let _ = context
                .tx
                .send(StreamMessage::AssistantNote {
                    message_id: context.message_id,
                    content: "Status: operation cancelled by user (ESC)".to_string(),
                })
                .await;
            crate::runtime::hooks::emit_notification_hook(
                context.project_root,
                "Status: operation cancelled by user (ESC)",
                "user_abort",
                context.hook_once_ledger,
            )
            .await;
            // Done 由流的拥有者在排空并交还原生上下文后统一发布。
            StreamingRequestOutcome::Abort
        }
        Some(AgentRequest::SendSubagentInput {
            task_id,
            message_id,
            input,
            response,
        }) => {
            let result = match context.subagent_tasks.as_ref() {
                Some(tasks) => tasks.lock().await.send_input(&task_id, message_id, input),
                None => Err("Background task registry unavailable".to_string()),
            };
            let _ = response.try_send(result);
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::PauseBackgroundAgent { task_id }) => {
            let result = match context.subagent_tasks.as_ref() {
                Some(tasks) => tasks.lock().await.request_pause(&task_id).map(|requested| {
                    if requested {
                        "Pause requested; waiting for safe boundary confirmation.".to_string()
                    } else {
                        "Task is not currently running (already paused, finished, or closed)."
                            .to_string()
                    }
                }),
                None => Err("Background task registry unavailable".to_string()),
            };
            let _ = context
                .tx
                .send(StreamMessage::BackgroundAgentLifecycleResult {
                    task_id,
                    action: "pause".to_string(),
                    result,
                })
                .await;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::ResumeSubagentFromDetail {
            task_id,
            input,
            response,
        }) => {
            deferred
                .pending_context_actions
                .push_back(DeferredContextAction::ResumeSubagent {
                    task_id,
                    input,
                    response,
                });
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::ResumeBackgroundAgent { task_id, .. }) => {
            let _ = context
                .tx
                .send(StreamMessage::BackgroundAgentLifecycleResult {
                    task_id,
                    action: "resume".to_string(),
                    result: Err("Main session is busy; retry resume after this turn finishes (or use /subagent resume while idle).".to_string()),
                })
                .await;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::CloseBackgroundAgent { task_id }) => {
            let result = match context.subagent_tasks.as_ref() {
                Some(tasks) => {
                    let mut guard = tasks.lock().await;
                    let closed = guard.close_task(&task_id);
                    let needs = guard
                        .get(&task_id)
                        .is_some_and(|t| !t.is_executing() && t.status.is_none());
                    drop(guard);
                    if needs {
                        if let Some(cfg) = context.mcp_control.as_ref() {
                            // 使用与 TaskStop 相同的确定性关闭交接构造路径。
                            let config = cfg.clone();
                            let task_id_for_close = task_id.clone();
                            tokio::spawn(async move {
                                crate::core::tools::task_management::close_inactive_task_and_notify(
                                    std::sync::Arc::new(config),
                                    &task_id_for_close,
                                )
                                .await;
                            });
                        }
                    }
                    closed.map(|ok| {
                        if ok {
                            "Task closed permanently.".to_string()
                        } else {
                            "Task was already closed.".to_string()
                        }
                    })
                }
                None => Err("Background task registry unavailable".to_string()),
            };
            let _ = context
                .tx
                .send(StreamMessage::BackgroundAgentLifecycleResult {
                    task_id,
                    action: "close".to_string(),
                    result,
                })
                .await;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::StopBackgroundAgent { task_id }) => {
            let result = if task_id.starts_with("mcp:") {
                match context.mcp_control.as_ref() {
                    Some(config) => crate::tools::mcp_tool::stop_registered(config, &task_id).await,
                    None => Err("MCP control unavailable".to_string()),
                }
            } else {
                match context.subagent_tasks.as_ref() {
                    Some(tasks) => tasks.lock().await.request_stop(&task_id),
                    None => Err("Background task registry unavailable".to_string()),
                }
            };
            let _ = context
                .tx
                .send(StreamMessage::BackgroundAgentStopResult { task_id, result })
                .await;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::Shutdown { response }) => {
            if deferred
                .pending_context_actions
                .iter()
                .any(|action| matches!(action, DeferredContextAction::Shutdown { .. }))
            {
                // 首个退出请求拥有最终快照回执，重复请求不能被静默排到它之后。
                let _ = response
                    .send(Err(crate::core::i18n::t1("ui.session.restore.worker_busy")))
                    .await;
                return StreamingRequestOutcome::Shutdown;
            }
            // 不直接丢掉 outer stream：它负责接收 agent loop 的最终 session_messages。
            // 保持 drain，等取消后的 Done 抵达再让 worker 统一收尾。
            context.abort_flag.store(true, Ordering::SeqCst);
            if let Some(tasks) = context.subagent_tasks.as_ref() {
                tasks.lock().await.shutdown_all();
            }
            deferred
                .pending_context_actions
                .push_back(DeferredContextAction::Shutdown { response });
            StreamingRequestOutcome::Shutdown
        }
        Some(AgentRequest::LoadConfiguredProviders) => {
            // provider 列表仅供 UI 菜单显示；不得在流式回合内从磁盘重置已冻结的
            // runtime model/provider，也不发送会冒充 active 状态的旧消息。
            let store = crate::core::config::provider_store::ProviderStore::new();
            let ids = store.configured_provider_ids().await.unwrap_or_default();
            let _ = context
                .tx
                .send(StreamMessage::ConfiguredProviders(ids))
                .await;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::SetModel { model, provider_id })
        | Some(AgentRequest::UpdateModel { model, provider_id }) => {
            deferred
                .pending_runtime_settings
                .push_back(RuntimeSettingsMutation::legacy_model(model, provider_id));
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::UpdateRuntimeSettings(mutation)) => {
            // 运行中切模型：改动落在**下一次请求**上（/ OpenCode 的
            // 做法），不是等整轮结束。
            //
            // 原来这里只把 mutation 排队，轮末才生效 —— 于是"切不动"：一轮跑得
            // 久、或者卡住时，切换就一直不落地，用户看起来像按了没反应。
            //
            // 回合跑起来之后 `StarAgent` 是被借走的，运行时够不到它的 client，
            // 所以把用户选中的那对 (model, provider) 递进共享槽；回合在每次发
            // 请求前取走它、解析并套到自己的 client 上。
            if let Some(selection) = mutation.model.as_ref() {
                crate::agent::model_switch::publish(
                    context.model_switch_cell,
                    crate::agent::model_switch::PendingModelSwitch {
                        model: selection.model.clone(),
                        provider_id: selection.provider_id.clone(),
                    },
                )
                .await;
            }
            deferred.pending_runtime_settings.push_back(mutation);
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::ListModels { force }) => {
            let pending = deferred.pending_models_request.unwrap_or(false);
            deferred.pending_models_request = Some(pending || force);
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::PluginToolsRefresh) => {
            deferred.pending_plugin_tools_refresh = true;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::McpRefresh) => {
            deferred.pending_mcp_refresh = true;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::McpListServers) => {
            deferred.pending_mcp_list_servers = true;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::McpListTools { server }) => {
            deferred.pending_mcp_list_tools = Some(server);
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::UpdateProviderConfig {
            provider_id,
            api_key,
            base_url,
            is_openai_compatible,
            model,
        }) => {
            let key_preview = api_key.as_ref().map(|k| {
                if k.len() > 8 {
                    format!("{}...{}", &k[..4], &k[k.len() - 4..])
                } else if k == "API_KEY_NOT_SET" {
                    "API_KEY_NOT_SET".to_string()
                } else {
                    "***".to_string()
                }
            });
            append_debug_log_line(&format!(
                "[Worker/Streaming] Deferred UpdateProviderConfig: api_key={:?}, model={:?}",
                key_preview, model
            ));
            deferred.pending_update_provider_config =
                Some((provider_id, api_key, base_url, is_openai_compatible, model));
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::UpdateGitStatus { cwd, status }) => {
            let _ = context
                .tx
                .send(StreamMessage::UpdateGitStatus { cwd, status })
                .await;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::WithdrawMessage { message_id }) => {
            let withdrawn = context
                .steering_queue
                .remove_first(|(id, _)| *id == message_id)
                .is_some();
            let _ = context
                .tx
                .send(StreamMessage::MessageWithdrawal {
                    message_id,
                    withdrawn,
                })
                .await;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::SendMessage {
            message_id,
            message,
        }) => {
            let _ = context.steering_queue.enqueue((message_id, message.into()));
            context.steering_signal.notify_one();
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::SendUserInput { message_id, input }) => {
            let _ = context.steering_queue.enqueue((message_id, input));
            context.steering_signal.notify_one();
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::MarkFilesAsRead(paths)) => {
            deferred.pending_mark_as_read.extend(paths);
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::AppendContext { content }) => {
            deferred
                .pending_context_actions
                .push_back(DeferredContextAction::Append { content });
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::Compress {
            message_id,
            instructions,
        }) => {
            deferred.pending_compress_request = Some((message_id, instructions));
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::GenerateNote {
            kind,
            message_id,
            question,
        }) => {
            deferred.pending_generate_note = Some((kind, message_id, question));
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::ResetSession) => {
            deferred
                .pending_context_actions
                .push_back(DeferredContextAction::Reset);
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::RunSubtask {
            task,
            description,
            response,
        }) => {
            // The streaming path does not own `StarAgent`; the fork must be
            // created after the turn has synced its final native messages.
            deferred
                .pending_context_actions
                .push_back(DeferredContextAction::RunSubtask {
                    task,
                    description,
                    response,
                });
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::LensRebuild { message_id, .. }) => {
            // 重建可能很重（带 --enrich 时是一批模型调用），不在流式回合内跑；
            // 回执一句提示让用户空闲时再触发。空闲路径走 control_requests::handle_request。
            let _ = context
                .tx
                .send(StreamMessage::AssistantNote {
                    message_id,
                    content:
                        "StarLens: 当前回合进行中，已跳过本次重建；请在空闲时再运行 /lens build。"
                            .to_string(),
                })
                .await;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::SetApprovalMode(mode)) => {
            deferred.pending_set_approval_mode = Some(mode);
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::ReloadPermissions) => {
            // 不推迟：用户刚在 `/permissions allow` 里放行的规则，同一回合的下一个
            // 工具调用就该认。重载走 PolicyEngine 的写锁，和检查路径互不阻塞。
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let count = context.message_bus.reload_permission_rules(&cwd).await;
            append_debug_log_line(&format!(
                "[Worker/Streaming] permission rules reloaded ({} settings rules)",
                count
            ));
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::GetAutoClassifierStats { response }) => {
            // 纯读，不推迟：统计住在 PolicyEngine 里（MessageBus 持有），
            // 流式回合内也能直接读到。
            let stats = context.message_bus.auto_classifier_stats().await;
            let _ = response.send(Ok(stats)).await;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::SetThinkingEffort(effort)) => {
            // 本轮跑完再生效。中途打开思考会让接下来的一次请求带上
            // thinking 参数，而历史里已经有不含 thinking block 的
            // assistant 轮次 —— Anthropic 会因此报错。
            deferred
                .pending_runtime_settings
                .push_back(RuntimeSettingsMutation::legacy_thinking_effort(effort));
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::ListCheckpoints { message_id }) => {
            context.abort_flag.store(true, Ordering::SeqCst);
            deferred.pending_checkpoint_action = Some(PendingCheckpointAction::List { message_id });
            StreamingRequestOutcome::Break
        }
        Some(AgentRequest::RestoreCheckpoint { message_id, id }) => {
            context.abort_flag.store(true, Ordering::SeqCst);
            deferred.pending_checkpoint_action =
                Some(PendingCheckpointAction::Restore { message_id, id });
            StreamingRequestOutcome::Break
        }
        Some(AgentRequest::ToolConfirmationResponse {
            tool_calls,
            message_id,
            approved,
            always_allow,
        }) => {
            context.abort_flag.store(true, Ordering::SeqCst);
            deferred.pending_tool_confirmation =
                Some((tool_calls, message_id, approved, always_allow));
            StreamingRequestOutcome::Break
        }
        Some(AgentRequest::ConfirmTool {
            tool_call_id,
            outcome,
            feedback,
        }) => {
            let msg = Message::ToolConfirmationResponse(
                ToolConfirmationResponse::from_user_decision(tool_call_id, outcome, feedback),
            );
            let _ = context.message_bus.publish(msg).await;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::EmitStatus(status)) => {
            let _ = context
                .tx
                .send(StreamMessage::StatusUpdate {
                    message_id: context.message_id,
                    status,
                })
                .await;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::SaveSession {
            id,
            history,
            last_usage,
            response,
        }) => {
            deferred
                .pending_context_actions
                .push_back(DeferredContextAction::Save {
                    id,
                    history,
                    last_usage,
                    response,
                });
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::RestoreSession { .. }) => {
            // UI 取消宽限期结束不代表 worker 已结束当前回合。正在流式时不换上下文，
            // 否则本轮迟到的输出或收尾动作可能落到新会话。
            let _ = context
                .tx
                .send(StreamMessage::SessionRestoreFinished(Err(
                    crate::core::i18n::t1("ui.session.restore.worker_busy"),
                )))
                .await;
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::ChangeWorkingDirectory { response, .. }) => {
            // Moving the root while tools are in flight could split one turn
            // across two projects. `/cd` already refuses during a turn; keep
            // this guard for any other caller and fail fast instead of queueing.
            let _ = response
                .send(Err(
                    "Cannot change the working directory while a turn is running.".to_string(),
                ))
                .await;
            StreamingRequestOutcome::Continue
        }
        None => {
            context.abort_flag.store(true, Ordering::SeqCst);
            StreamingRequestOutcome::Return
        }
        Some(AgentRequest::PluginOp { project_root, op }) => {
            // 插件市场后台操作不依赖 agent：即使正在流式回复中也直接执行
            crate::runtime::control_requests::spawn_plugin_op(context.tx, project_root, op);
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::RunGlobalSearch {
            request_id,
            query,
            cwd,
            cancellation,
        }) => {
            // 全局搜索与主 agent 回合无关，必须立刻后台执行，不能等流式结束。
            crate::runtime::control_requests::spawn_global_search(
                context.tx,
                request_id,
                query,
                cwd,
                cancellation,
            );
            StreamingRequestOutcome::Continue
        }
        Some(AgentRequest::InitAgentMail { response }) => {
            // 本请求只在启动时由 UI 发一次（turn 开始前），正常走 worker 的
            // control_requests 分支。这里兜「回合进行中又收到」的边缘：StarAgent
            // 此刻被独占借出拿不到 config，listener 拉不起来；给 UI 回显式失败
            // 说明而不是让它干等。
            let _ = response
                .send(Err(
                    "InitAgentMail arrived mid-turn; retry when the turn ends.".to_string(),
                ))
                .await;
            StreamingRequestOutcome::Continue
        }
    }
}

pub async fn apply_deferred_context_actions(
    agent: &mut StarAgent,
    deferred: &mut DeferredRuntimeActions,
) -> Option<mpsc::Sender<Result<(), String>>> {
    // 在 agent 已完成本回合并同步原生消息后，按请求抵达的原始顺序处理。
    // 这样 `!command` 输出、重置、restore、save 都不会越过彼此的上下文边界。
    while let Some(action) = deferred.pending_context_actions.pop_front() {
        match action {
            DeferredContextAction::Append { content } => agent.append_session_context(content),
            DeferredContextAction::Reset => {
                agent.hook_once_ledger().reset_session().await;
                agent.clear_session_context();
            }
            DeferredContextAction::Save {
                id,
                history,
                last_usage,
                response,
            } => {
                let result = agent.save_owned_session(&id, &history, last_usage).await;
                let _ = response.send(result).await;
            }
            DeferredContextAction::RunSubtask {
                task,
                description,
                response,
            } => {
                let result = agent
                    .spawn_forked_background_subtask(task, description)
                    .await;
                let _ = response.send(result).await;
            }
            DeferredContextAction::ResumeSubagent {
                task_id,
                input,
                response,
            } => {
                let description = format!("Follow-up on {task_id}");
                let result = agent
                    .resume_background_subagent(&task_id, input, description)
                    .await
                    .map(|launch| launch.agent_id);
                let _ = response.send(result).await;
            }
            DeferredContextAction::Shutdown { response } => return Some(response),
        }
    }

    None
}

/// 按 UI 到达顺序安装本轮结束后才可生效的设置，并为每项发送终态确认。
#[derive(Default)]
struct RuntimeSettingFields {
    model: bool,
    context_window: bool,
    thinking_effort: bool,
}

impl RuntimeSettingFields {
    fn from_mutation(mutation: &RuntimeSettingsMutation) -> Self {
        Self {
            model: mutation.model.is_some(),
            context_window: mutation.context_window.is_some(),
            thinking_effort: mutation.thinking_effort.is_some(),
        }
    }

    fn is_empty(&self) -> bool {
        !self.model && !self.context_window && !self.thinking_effort
    }

    fn cover(&mut self, mutation: &RuntimeSettingsMutation) {
        self.model |= mutation.model.is_some();
        self.context_window |= mutation.context_window.is_some();
        self.thinking_effort |= mutation.thinking_effort.is_some();
    }

    fn covers(&self, fields: &Self) -> bool {
        (!fields.model || self.model)
            && (!fields.context_window || self.context_window)
            && (!fields.thinking_effort || self.thinking_effort)
    }
}

/// 只有 revisioned 请求才参与 supersession：旧协议讯息既不能成为候选项，也不该
/// 覆盖新 UI 意图。持久化请求还要求后续的 persistent 更新覆盖每一个字段，避免
/// 丢掉用户最后一次需要写盘的意图。
fn is_fully_superseded<'a>(
    candidate: &RuntimeSettingsMutation,
    later_mutations: impl Iterator<Item = &'a RuntimeSettingsMutation>,
) -> bool {
    if candidate.ui_revision == RuntimeSettingsMutation::LEGACY_UI_REVISION {
        return false;
    }
    let candidate_fields = RuntimeSettingFields::from_mutation(candidate);
    if candidate_fields.is_empty() {
        return false;
    }

    let mut all_later_fields = RuntimeSettingFields::default();
    let mut persistent_later_fields = RuntimeSettingFields::default();
    for later in later_mutations {
        if later.ui_revision == RuntimeSettingsMutation::LEGACY_UI_REVISION {
            continue;
        }
        all_later_fields.cover(later);
        if later.persistence
            == crate::runtime::messages::RuntimeSettingsPersistencePolicy::Persistent
        {
            persistent_later_fields.cover(later);
        }
    }

    all_later_fields.covers(&candidate_fields)
        && (candidate.persistence
            != crate::runtime::messages::RuntimeSettingsPersistencePolicy::Persistent
            || persistent_later_fields.covers(&candidate_fields))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::context_policy::ContextWindowSelection;
    use crate::runtime::messages::{
        RuntimeModelSelection, RuntimeSettingsMutation, RuntimeSettingsPersistencePolicy,
    };
    use crate::types::ThinkingEffort;
    use std::sync::atomic::AtomicBool;

    fn mutation(
        ui_revision: u64,
        persistence: RuntimeSettingsPersistencePolicy,
        model: bool,
        context_window: bool,
        thinking_effort: bool,
    ) -> RuntimeSettingsMutation {
        RuntimeSettingsMutation {
            ui_revision,
            persistence,
            model: model.then(|| RuntimeModelSelection {
                model: format!("model-{ui_revision}"),
                provider_id: Some("test-provider".to_string()),
            }),
            context_window: context_window
                .then_some(ContextWindowSelection::Fixed(200_000 + ui_revision as u32)),
            thinking_effort: thinking_effort.then_some(ThinkingEffort::High),
        }
    }

    #[test]
    fn runtime_setting_supersession_requires_full_field_and_persistence_coverage() {
        use RuntimeSettingsPersistencePolicy::{Persistent, SessionOnly};

        let cases = [
            (
                mutation(1, Persistent, true, false, false),
                vec![mutation(2, Persistent, true, false, false)],
                true,
                "persistent same field",
            ),
            (
                mutation(1, SessionOnly, true, false, false),
                vec![mutation(2, Persistent, true, false, false)],
                true,
                "session-only replaced persistently",
            ),
            (
                mutation(1, Persistent, true, false, false),
                vec![mutation(2, SessionOnly, true, false, false)],
                false,
                "persistent intent cannot be replaced session-only",
            ),
            (
                mutation(1, Persistent, true, false, false),
                vec![mutation(2, Persistent, false, false, true)],
                false,
                "disjoint fields",
            ),
            (
                mutation(1, Persistent, true, true, false),
                vec![mutation(2, Persistent, true, false, false)],
                false,
                "partial coverage",
            ),
            (
                mutation(1, Persistent, true, true, false),
                vec![
                    mutation(2, Persistent, true, false, false),
                    mutation(3, Persistent, false, true, false),
                ],
                true,
                "collective persistent coverage",
            ),
            (
                mutation(1, Persistent, true, true, false),
                vec![
                    mutation(2, Persistent, true, false, false),
                    mutation(3, SessionOnly, false, true, false),
                ],
                false,
                "collective runtime coverage without persistence coverage",
            ),
        ];

        for (candidate, later, expected, label) in cases {
            assert_eq!(
                is_fully_superseded(&candidate, later.iter()),
                expected,
                "{label}"
            );
        }
    }

    #[test]
    fn legacy_and_empty_runtime_mutations_are_never_superseded() {
        use RuntimeSettingsPersistencePolicy::Persistent;

        let legacy = mutation(
            RuntimeSettingsMutation::LEGACY_UI_REVISION,
            Persistent,
            true,
            false,
            false,
        );
        assert!(!is_fully_superseded(
            &legacy,
            [mutation(1, Persistent, true, false, false)].iter()
        ));

        let candidate = mutation(1, Persistent, true, false, false);
        assert!(!is_fully_superseded(
            &candidate,
            [mutation(
                RuntimeSettingsMutation::LEGACY_UI_REVISION,
                Persistent,
                true,
                false,
                false,
            )]
            .iter()
        ));

        let empty = mutation(1, Persistent, false, false, false);
        assert!(!is_fully_superseded(
            &empty,
            [mutation(2, Persistent, true, false, false)].iter()
        ));
    }

    #[tokio::test]
    async fn deferred_runtime_settings_acknowledge_supersession_before_applying_survivor() {
        use RuntimeSettingsPersistencePolicy::SessionOnly;

        let mut agent = crate::agent::StarAgent::new_for_runtime_settings_test().await;
        let mut deferred = DeferredRuntimeActions::default();
        deferred
            .pending_runtime_settings
            .push_back(mutation(1, SessionOnly, false, true, false));
        deferred
            .pending_runtime_settings
            .push_back(mutation(2, SessionOnly, false, true, false));
        let (tx, mut rx) = mpsc::channel(3);

        apply_deferred_runtime_settings(&mut agent, &mut deferred, &tx).await;

        let first = rx.recv().await.expect("superseded acknowledgement");
        let second = rx.recv().await.expect("surviving acknowledgement");
        let StreamMessage::RuntimeSettingsAcknowledged(first) = first else {
            panic!("expected first runtime settings acknowledgement");
        };
        let StreamMessage::RuntimeSettingsAcknowledged(second) = second else {
            panic!("expected second runtime settings acknowledgement");
        };

        assert_eq!(
            (
                first.ui_revision,
                first.outcome,
                first.snapshot.runtime_revision
            ),
            (
                1,
                crate::core::context_policy::RuntimeSettingOutcome::Superseded,
                0
            )
        );
        assert_eq!(
            (
                second.ui_revision,
                second.outcome,
                second.snapshot.runtime_revision
            ),
            (
                2,
                crate::core::context_policy::RuntimeSettingOutcome::Applied,
                1
            )
        );
        assert_eq!(
            second.snapshot.active.context_policy.selection,
            ContextWindowSelection::Fixed(200_002)
        );
        assert!(deferred.pending_runtime_settings.is_empty());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), rx.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn deferred_disjoint_runtime_settings_apply_in_fifo_order() {
        use RuntimeSettingsPersistencePolicy::SessionOnly;

        let mut agent = crate::agent::StarAgent::new_for_runtime_settings_test().await;
        let mut deferred = DeferredRuntimeActions::default();
        deferred
            .pending_runtime_settings
            .push_back(mutation(1, SessionOnly, false, true, false));
        deferred
            .pending_runtime_settings
            .push_back(mutation(2, SessionOnly, false, false, true));
        let (tx, mut rx) = mpsc::channel(3);

        apply_deferred_runtime_settings(&mut agent, &mut deferred, &tx).await;

        let first = rx.recv().await.expect("first runtime acknowledgement");
        let second = rx.recv().await.expect("second runtime acknowledgement");
        let StreamMessage::RuntimeSettingsAcknowledged(first) = first else {
            panic!("expected first runtime settings acknowledgement");
        };
        let StreamMessage::RuntimeSettingsAcknowledged(second) = second else {
            panic!("expected second runtime settings acknowledgement");
        };

        assert_eq!(
            (
                first.ui_revision,
                first.outcome,
                first.snapshot.runtime_revision
            ),
            (
                1,
                crate::core::context_policy::RuntimeSettingOutcome::Applied,
                1
            )
        );
        assert_eq!(
            first.snapshot.active.context_policy.selection,
            ContextWindowSelection::Fixed(200_001)
        );
        assert_eq!(
            (
                second.ui_revision,
                second.outcome,
                second.snapshot.runtime_revision
            ),
            (
                2,
                crate::core::context_policy::RuntimeSettingOutcome::Applied,
                2
            )
        );
        assert_eq!(
            second.snapshot.active.context_policy.selection,
            ContextWindowSelection::Fixed(200_001)
        );
        assert_eq!(second.snapshot.active.thinking_effort, ThinkingEffort::High);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), rx.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn stopping_a_background_agent_does_not_abort_the_lead_turn() {
        let mut deferred = DeferredRuntimeActions::default();
        let (tx, mut rx) = mpsc::channel(2);
        let steering_queue = Arc::new(AsyncMessageQueue::new());
        let steering_signal = Arc::new(Notify::new());
        let message_bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let abort_flag = Arc::new(AtomicBool::new(false));
        let model_switch_cell = crate::agent::model_switch::new_cell();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let tasks = Arc::new(tokio::sync::Mutex::new(
            crate::agent::subagent::tasks::SubagentTasks::default(),
        ));
        {
            let mut registry = tasks.lock().await;
            registry.register("background-a", "scan".into(), "unused.txt".into());
            registry.attach_cancel("background-a", cancel_flag.clone());
        }
        let outcome = handle_streaming_request(
            &mut deferred,
            Some(AgentRequest::StopBackgroundAgent {
                task_id: "background-a".into(),
            }),
            StreamingRequestContext {
                mcp_control: None,
                tx: &tx,
                message_id: 7,
                user_message: "lead turn remains active",
                current_model_snapshot: "model-a",
                project_root: None,
                hook_once_ledger: &crate::core::hooks::runner::OnceLedger::new(),
                abort_flag: &abort_flag,
                steering_queue: &steering_queue,
                steering_signal: &steering_signal,
                message_bus: &message_bus,
                subagent_tasks: Some(tasks),
                model_switch_cell: &model_switch_cell,
            },
        )
        .await;

        assert_eq!(outcome, StreamingRequestOutcome::Continue);
        assert!(matches!(
            rx.recv().await,
            Some(StreamMessage::BackgroundAgentStopResult {
                task_id,
                result: Ok(true),
            }) if task_id == "background-a"
        ));
        assert!(cancel_flag.load(Ordering::SeqCst));
        assert!(!abort_flag.load(Ordering::SeqCst));
    }

    /// 运行中切模型：改动要被递进共享槽 —— 运行中的回合靠它在下一次请求前换上
    /// 新模型（/ OpenCode 的做法）。原来这里只排队等轮末生效，于是
    /// "切不动"：一轮跑得久、或者卡住时，切换就一直不落地。
    #[tokio::test]
    async fn a_model_change_during_a_turn_reaches_the_running_turn() {
        use crate::runtime::messages::{
            RuntimeModelSelection, RuntimeSettingsMutation, RuntimeSettingsPersistencePolicy,
        };

        let mut deferred = DeferredRuntimeActions::default();
        let (tx, _rx) = mpsc::channel(1);
        let steering_queue = Arc::new(AsyncMessageQueue::new());
        let steering_signal = Arc::new(Notify::new());
        let message_bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let abort_flag = Arc::new(AtomicBool::new(false));
        let model_switch_cell = crate::agent::model_switch::new_cell();

        let outcome = handle_streaming_request(
            &mut deferred,
            Some(AgentRequest::UpdateRuntimeSettings(
                RuntimeSettingsMutation {
                    ui_revision: 1,
                    persistence: RuntimeSettingsPersistencePolicy::SessionOnly,
                    model: Some(RuntimeModelSelection {
                        model: "model-b".to_string(),
                        provider_id: Some("local".to_string()),
                    }),
                    context_window: None,
                    thinking_effort: None,
                },
            )),
            StreamingRequestContext {
                mcp_control: None,
                tx: &tx,
                message_id: 7,
                user_message: "test",
                current_model_snapshot: "active-model",
                project_root: None,
                hook_once_ledger: &crate::core::hooks::runner::OnceLedger::new(),
                abort_flag: &abort_flag,
                steering_queue: &steering_queue,
                steering_signal: &steering_signal,
                message_bus: &message_bus,
                subagent_tasks: None,
                model_switch_cell: &model_switch_cell,
            },
        )
        .await;

        assert_eq!(outcome, StreamingRequestOutcome::Continue);

        let published = crate::agent::model_switch::take(&model_switch_cell)
            .await
            .expect("切换应当被递进槽里");
        assert_eq!(published.model, "model-b");
        assert_eq!(published.provider_id.as_deref(), Some("local"));

        // 轮末的权威安装与回执仍要排队 —— 长寿命 agent 的 client 和 UI 的
        // acknowledgement 都由它负责。
        assert_eq!(deferred.pending_runtime_settings.len(), 1);
    }

    #[tokio::test]
    async fn streaming_message_reaches_current_turn_queue_once() {
        let mut deferred = DeferredRuntimeActions::default();
        let (tx, _rx) = mpsc::channel(1);
        let steering_queue = Arc::new(AsyncMessageQueue::new());
        let steering_signal = Arc::new(Notify::new());
        let message_bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let abort_flag = Arc::new(AtomicBool::new(false));
        let model_switch_cell = crate::agent::model_switch::new_cell();
        let outcome = handle_streaming_request(
            &mut deferred,
            Some(AgentRequest::SendMessage {
                message_id: 8,
                message: "只分析，不要改文件".into(),
            }),
            StreamingRequestContext {
                mcp_control: None,
                tx: &tx,
                message_id: 7,
                user_message: "test",
                current_model_snapshot: "local-model",
                project_root: None,
                hook_once_ledger: &crate::core::hooks::runner::OnceLedger::new(),
                abort_flag: &abort_flag,
                steering_queue: &steering_queue,
                steering_signal: &steering_signal,
                message_bus: &message_bus,
                subagent_tasks: None,
                model_switch_cell: &model_switch_cell,
            },
        )
        .await;
        assert_eq!(outcome, StreamingRequestOutcome::Continue);
        let (id, input) = steering_queue
            .try_next()
            .expect("current turn receives steering");
        assert_eq!(id, 8);
        assert_eq!(input.text, "只分析，不要改文件");
        assert!(steering_queue.try_next().is_none());
        assert!(deferred.pending_context_actions.is_empty());
        assert!(!abort_flag.load(std::sync::atomic::Ordering::SeqCst));
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            steering_signal.notified(),
        )
        .await
        .expect("steering wakes the worker");
    }

    #[tokio::test]
    async fn streaming_subtask_waits_for_the_turn_before_forking_context() {
        let mut deferred = DeferredRuntimeActions::default();
        let (tx, _rx) = mpsc::channel(1);
        let steering_queue = Arc::new(AsyncMessageQueue::new());
        let steering_signal = Arc::new(Notify::new());
        let message_bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let abort_flag = Arc::new(AtomicBool::new(false));
        let model_switch_cell = crate::agent::model_switch::new_cell();
        let (response_tx, mut response_rx) = mpsc::channel(1);

        let outcome = handle_streaming_request(
            &mut deferred,
            Some(AgentRequest::RunSubtask {
                task: "check the regression".to_string(),
                description: "check the regression".to_string(),
                response: response_tx,
            }),
            StreamingRequestContext {
                mcp_control: None,
                tx: &tx,
                message_id: 9,
                user_message: "test",
                current_model_snapshot: "active-model",
                project_root: None,
                hook_once_ledger: &crate::core::hooks::runner::OnceLedger::new(),
                abort_flag: &abort_flag,
                steering_queue: &steering_queue,
                steering_signal: &steering_signal,
                message_bus: &message_bus,
                subagent_tasks: None,
                model_switch_cell: &model_switch_cell,
            },
        )
        .await;

        assert_eq!(outcome, StreamingRequestOutcome::Continue);
        assert!(
            response_rx.try_recv().is_err(),
            "a streaming subtask must not launch before the turn syncs its context"
        );
        assert_eq!(deferred.pending_context_actions.len(), 1);
        assert!(matches!(
            deferred.pending_context_actions.front(),
            Some(DeferredContextAction::RunSubtask { task, .. })
                if task == "check the regression"
        ));
    }

    #[tokio::test]
    async fn restore_during_an_active_turn_is_rejected_without_deferring_a_context_swap() {
        let mut deferred = DeferredRuntimeActions::default();
        let (tx, mut rx) = mpsc::channel(1);
        let steering_queue = Arc::new(AsyncMessageQueue::new());
        let steering_signal = Arc::new(Notify::new());
        let message_bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let abort_flag = Arc::new(AtomicBool::new(false));
        let model_switch_cell = crate::agent::model_switch::new_cell();

        let outcome = handle_streaming_request(
            &mut deferred,
            Some(AgentRequest::RestoreSession {
                lease: None,
                messages: Vec::new(),
                pending_local_context: Vec::new(),
            }),
            StreamingRequestContext {
                mcp_control: None,
                tx: &tx,
                message_id: 7,
                user_message: "fixture turn",
                current_model_snapshot: "active-model",
                project_root: None,
                hook_once_ledger: &crate::core::hooks::runner::OnceLedger::new(),
                abort_flag: &abort_flag,
                steering_queue: &steering_queue,
                steering_signal: &steering_signal,
                message_bus: &message_bus,
                subagent_tasks: None,
                model_switch_cell: &model_switch_cell,
            },
        )
        .await;

        assert_eq!(outcome, StreamingRequestOutcome::Continue);
        assert!(matches!(
            rx.try_recv(),
            Ok(StreamMessage::SessionRestoreFinished(Err(_)))
        ));
        assert!(deferred.pending_context_actions.is_empty());
        assert!(!abort_flag.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn configured_provider_loading_emits_metadata_only() {
        let mut deferred = DeferredRuntimeActions::default();
        let (tx, mut rx) = mpsc::channel(1);
        let steering_queue = Arc::new(AsyncMessageQueue::new());
        let steering_signal = Arc::new(Notify::new());
        let message_bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let abort_flag = Arc::new(AtomicBool::new(false));
        let model_switch_cell = crate::agent::model_switch::new_cell();

        let outcome = handle_streaming_request(
            &mut deferred,
            Some(AgentRequest::LoadConfiguredProviders),
            StreamingRequestContext {
                mcp_control: None,
                tx: &tx,
                message_id: 7,
                user_message: "test",
                current_model_snapshot: "active-model",
                project_root: None,
                hook_once_ledger: &crate::core::hooks::runner::OnceLedger::new(),
                abort_flag: &abort_flag,
                steering_queue: &steering_queue,
                steering_signal: &steering_signal,
                message_bus: &message_bus,
                subagent_tasks: None,
                model_switch_cell: &model_switch_cell,
            },
        )
        .await;

        assert_eq!(outcome, StreamingRequestOutcome::Continue);
        assert!(matches!(
            rx.recv().await,
            Some(StreamMessage::ConfiguredProviders(_))
        ));
        assert!(deferred.pending_runtime_settings.is_empty());
    }
}

pub async fn apply_deferred_runtime_settings(
    agent: &mut StarAgent,
    deferred: &mut DeferredRuntimeActions,
    tx: &mpsc::Sender<StreamMessage>,
) {
    while let Some(mutation) = deferred.pending_runtime_settings.pop_front() {
        if is_fully_superseded(&mutation, deferred.pending_runtime_settings.iter()) {
            crate::runtime::control_requests::acknowledge_superseded_runtime_settings(
                agent,
                tx,
                mutation.ui_revision,
            )
            .await;
        } else {
            crate::runtime::control_requests::apply_runtime_settings_and_persist(
                agent, tx, mutation,
            )
            .await;
        }
    }
}

pub async fn apply_deferred_runtime_actions(
    agent: &mut StarAgent,
    deferred: &mut DeferredRuntimeActions,
    tx: &mpsc::Sender<StreamMessage>,
) {
    if let Some((provider_id, api_key, base_url, is_openai_compatible, model)) =
        deferred.pending_update_provider_config.take()
    {
        agent.update_provider_config(provider_id, api_key, base_url, is_openai_compatible, model);
    }

    if deferred.pending_plugin_tools_refresh {
        deferred.pending_plugin_tools_refresh = false;
        agent.refresh_plugin_tools().await;
    }

    if deferred.pending_mcp_refresh {
        deferred.pending_mcp_refresh = false;
        let res = agent.initialize_mcp().await;
        let ready = agent.is_mcp_ready();
        let _ = tx
            .send(StreamMessage::McpStatus {
                ready,
                error: res.err().map(|e| e.to_string()),
            })
            .await;
    }

    if deferred.pending_mcp_list_servers {
        deferred.pending_mcp_list_servers = false;
        let servers = agent.mcp_list_servers().await;
        let _ = tx.send(StreamMessage::McpServers(servers)).await;
    }

    if let Some(server) = deferred.pending_mcp_list_tools.take() {
        match agent.mcp_list_tools(&server).await {
            Ok(tools) => {
                let _ = tx.send(StreamMessage::McpTools { server, tools }).await;
            }
            Err(e) => {
                let _ = tx
                    .send(StreamMessage::McpStatus {
                        ready: agent.is_mcp_ready(),
                        error: Some(e.to_string()),
                    })
                    .await;
            }
        }
    }

    apply_deferred_runtime_settings(agent, deferred, tx).await;

    if let Some(force) = deferred.pending_models_request.take() {
        match agent.list_models_cached(force).await {
            Ok(result) => {
                // 和非流式的 ListModels 一样：列表是刚从 store 扇出来的，provider
                // 名单要跟着一起刷，否则 UI 手里的 `configured_providers` 会停在启动
                // 那一刻，把外部刚加的 provider 判成已死。
                let store = crate::core::config::provider_store::ProviderStore::new();
                let ids = store.configured_provider_ids().await.unwrap_or_default();
                let _ = tx.send(StreamMessage::ConfiguredProviders(ids)).await;
                let _ = tx
                    .send(StreamMessage::ModelsList {
                        models: result.models,
                        cache_age_secs: result.cache_age_secs,
                    })
                    .await;
            }
            Err(e) => {
                let _ = tx.send(StreamMessage::ModelsError(e)).await;
            }
        }
    }

    if !deferred.pending_mark_as_read.is_empty() {
        for path in deferred.pending_mark_as_read.drain(..) {
            agent.mark_file_as_read(&path).await;
        }
    }

    if let Some(response) = apply_deferred_context_actions(agent, deferred).await {
        // 正常路径不应看到 Shutdown：agent_runtime 会在流 drain 后先截获它，
        // 再由 worker 在 SessionEnd 后确认。保留防御性错误，避免调用方无止境等待。
        let _ = response
            .send(Err("Shutdown bypassed the worker lifecycle.".to_string()))
            .await;
        return;
    }

    if let Some((message_id, instructions)) = deferred.pending_compress_request.take() {
        crate::runtime::control_requests::handle_compress_request(
            agent,
            tx,
            message_id,
            instructions,
        )
        .await;
    }

    if let Some((kind, message_id, question)) = deferred.pending_generate_note.take() {
        let content = match agent.generate_note(kind, question).await {
            Ok(text) => text,
            Err(e) => format!("{}", e),
        };
        let _ = tx
            .send(StreamMessage::NoteGenerated {
                message_id,
                kind,
                content,
            })
            .await;
    }

    if let Some(mode) = deferred.pending_set_approval_mode.take() {
        agent.set_approval_mode(mode.clone());
        let _ = tx.send(StreamMessage::ApprovalModeChanged { mode }).await;
    }

    if let Some((tool_calls, message_id, approved, always_allow)) =
        deferred.pending_tool_confirmation.take()
    {
        if approved || always_allow {
            let _ = tx
                .send(StreamMessage::Start {
                    message_id,
                    kind: StreamStartKind::Operation,
                })
                .await;

            for tool_call in tool_calls {
                let _ = tx
                    .send(StreamMessage::ToolCalls {
                        message_id,
                        tool_calls: vec![tool_call.clone()],
                    })
                    .await;

                match agent.execute_tool(&tool_call).await {
                    Ok(result) => {
                        agent.append_tool_result_message(&tool_call, &result);
                        let _ = tx
                            .send(StreamMessage::ToolResult {
                                message_id,
                                tool_call: tool_call.clone(),
                                tool_result: result,
                            })
                            .await;
                    }
                    Err(e) => {
                        let result = crate::types::ToolResult {
                            success: false,
                            output: None,
                            error: Some(e.to_string()),
                            data: None,
                            llm_content: None,
                        };
                        agent.append_tool_result_message(&tool_call, &result);
                        let _ = tx
                            .send(StreamMessage::ToolResult {
                                message_id,
                                tool_call: tool_call.clone(),
                                tool_result: result,
                            })
                            .await;
                    }
                }

                // 计划工具只在实际执行成功后切换策略；读取总线中的已提交状态，
                // 再同步到长寿命 agent 与 UI，不能用预先缓存的模式伪造成功。
                if matches!(
                    crate::core::tools::constants::resolve_registered_tool_name(
                        &tool_call.function.name
                    ),
                    "EnterPlanMode" | "ExitPlanMode"
                ) {
                    if let Some(bus) = agent.runtime_message_bus() {
                        let mode: crate::types::ApprovalMode = bus.approval_mode().await.into();
                        if mode != agent.get_approval_mode() {
                            agent.set_approval_mode(mode.clone());
                            let _ = tx.send(StreamMessage::ApprovalModeChanged { mode }).await;
                        }
                    }
                }
            }

            let _ = tx.send(StreamMessage::Done { message_id }).await;
        } else {
            let _ = tx
                .send(StreamMessage::AssistantNote {
                    message_id,
                    content: "Tool execution cancelled.".to_string(),
                })
                .await;
            let _ = tx.send(StreamMessage::Done { message_id }).await;
        }
    }
}

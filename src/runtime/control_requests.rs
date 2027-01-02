use crate::agent::messaging::MailWakeupSignal;
use crate::agent::StarAgent;
use crate::runtime::messages::{
    AgentRequest, InitAgentMailResult, PendingCheckpointAction, RuntimeSettingsMutation,
    StreamMessage, StreamStartKind,
};
use crate::utils::logging::append_debug_log_line;
use futures::FutureExt;
use std::panic::AssertUnwindSafe;
use tokio::sync::mpsc;

pub async fn handle_request(
    agent: &mut StarAgent,
    tx: &mpsc::Sender<StreamMessage>,
    request: AgentRequest,
) -> Option<PendingCheckpointAction> {
    match request {
        AgentRequest::UpdateGitStatus { cwd, status } => {
            let _ = tx
                .send(StreamMessage::UpdateGitStatus { cwd, status })
                .await;
        }
        AgentRequest::Abort => {
            agent.abort();
        }
        AgentRequest::SendSubagentInput {
            task_id,
            message_id,
            input,
            response,
        } => {
            let result = match agent.runtime_subagent_tasks() {
                Some(tasks) => tasks.lock().await.send_input(&task_id, message_id, input),
                None => Err("Background task registry unavailable".to_string()),
            };
            // 回执仅报告入队结果，调用方未取走回执不能阻塞控制面。
            let _ = response.try_send(result);
        }
        AgentRequest::StopBackgroundAgent { task_id } => {
            let result = agent.request_stop_background_agent(&task_id).await;
            let _ = tx
                .send(StreamMessage::BackgroundAgentStopResult { task_id, result })
                .await;
        }
        AgentRequest::PauseBackgroundAgent { task_id } => {
            let result = agent.request_pause_background_agent(&task_id).await;
            let _ = tx
                .send(StreamMessage::BackgroundAgentLifecycleResult {
                    task_id,
                    action: "pause".to_string(),
                    result: result.map(|requested| {
                        if requested {
                            "Pause requested; waiting for safe boundary confirmation.".to_string()
                        } else {
                            "Task is not currently running (already paused, finished, or closed)."
                                .to_string()
                        }
                    }),
                })
                .await;
        }
        AgentRequest::ResumeSubagentFromDetail {
            task_id,
            input,
            response,
        } => {
            let description = "Follow-up on ".to_string() + &task_id;
            let result = agent
                .resume_background_subagent(&task_id, input, description)
                .await
                .map(|launch| launch.agent_id);
            let _ = response.send(result).await;
        }
        AgentRequest::ResumeBackgroundAgent { task_id, prompt } => {
            let result = agent
                .resume_background_subagent(
                    &task_id,
                    crate::types::UserInput::from(prompt),
                    format!("Resume {task_id}"),
                )
                .await
                .map(|launch| format!("Resumed as new agent_id: {}", launch.agent_id));
            let _ = tx
                .send(StreamMessage::BackgroundAgentLifecycleResult {
                    task_id,
                    action: "resume".to_string(),
                    result,
                })
                .await;
        }
        AgentRequest::CloseBackgroundAgent { task_id } => {
            let result = agent.close_background_agent(&task_id).await;
            let _ = tx
                .send(StreamMessage::BackgroundAgentLifecycleResult {
                    task_id,
                    action: "close".to_string(),
                    result: result.map(|closed| {
                        if closed {
                            "Task closed permanently; cancellation propagated.".to_string()
                        } else {
                            "Task was already closed.".to_string()
                        }
                    }),
                })
                .await;
        }
        AgentRequest::WithdrawMessage { message_id } => {
            let _ = tx
                .send(StreamMessage::MessageWithdrawal {
                    message_id,
                    withdrawn: false,
                })
                .await;
        }
        AgentRequest::Shutdown { response } => {
            if let Some(tasks) = agent.runtime_subagent_tasks() {
                tasks.lock().await.shutdown_all();
            }
            // worker 在空闲状态截获此请求，经过唯一的 SessionEnd epilogue 后才确认。
            let _ = response
                .send(Err(
                    "Shutdown must be handled by the agent worker.".to_string()
                ))
                .await;
        }
        AgentRequest::SetModel { model, provider_id }
        | AgentRequest::UpdateModel { model, provider_id } => {
            apply_runtime_settings_and_persist(
                agent,
                tx,
                RuntimeSettingsMutation::legacy_model(model, provider_id),
            )
            .await;
        }
        AgentRequest::UpdateRuntimeSettings(mutation) => {
            apply_runtime_settings_and_persist(agent, tx, mutation).await;
        }
        AgentRequest::ListCheckpoints { message_id } => {
            return Some(PendingCheckpointAction::List { message_id });
        }
        AgentRequest::RestoreCheckpoint { message_id, id } => {
            return Some(PendingCheckpointAction::Restore { message_id, id });
        }
        AgentRequest::ListModels { force } => {
            handle_list_models_request(agent, tx, force).await;
        }
        AgentRequest::PluginToolsRefresh => {
            agent.refresh_plugin_tools().await;
        }
        AgentRequest::McpRefresh => {
            let res = agent.initialize_mcp().await;
            let ready = agent.is_mcp_ready();
            let _ = tx
                .send(StreamMessage::McpStatus {
                    ready,
                    error: res.err().map(|e| e.to_string()),
                })
                .await;
        }
        AgentRequest::McpListServers => {
            let servers = agent.mcp_list_servers().await;
            let _ = tx.send(StreamMessage::McpServers(servers)).await;
        }
        AgentRequest::McpListTools { server } => match agent.mcp_list_tools(&server).await {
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
        },
        AgentRequest::UpdateProviderConfig {
            provider_id,
            api_key,
            base_url,
            is_openai_compatible,
            model,
        } => {
            handle_update_provider_config(
                agent,
                provider_id,
                api_key,
                base_url,
                is_openai_compatible,
                model,
            );
        }
        AgentRequest::MarkFilesAsRead(paths) => {
            for path in paths {
                agent.mark_file_as_read(&path).await;
            }
        }
        AgentRequest::AppendContext { content } => {
            agent.append_session_context(content);
        }
        AgentRequest::RunSubtask {
            task,
            description,
            response,
        } => {
            let result = agent
                .spawn_forked_background_subtask(task, description)
                .await;
            let _ = response.send(result).await;
        }
        AgentRequest::SendMessage { .. } | AgentRequest::SendUserInput { .. } => {
            // Handled in worker main loop
        }
        AgentRequest::SetApprovalMode(mode) => {
            agent.set_approval_mode(mode.clone());
            let _ = tx.send(StreamMessage::ApprovalModeChanged { mode }).await;
        }
        AgentRequest::ReloadPermissions => {
            let count = reload_permission_rules(agent).await;
            crate::utils::logging::append_agent_log_line(&format!(
                "[AgentRuntime] permission rules reloaded ({} settings rules)",
                count
            ));
        }
        AgentRequest::GetAutoClassifierStats { response } => {
            // PolicyEngine 活在 MessageBus 里，统计只能从那儿取。
            let stats = agent
                .policy_auto_classifier_stats()
                .await
                .unwrap_or_else(crate::core::auto_mode::service::ClassifierStats::default);
            let _ = response.send(Ok(stats)).await;
        }
        AgentRequest::SetThinkingEffort(effort) => {
            apply_runtime_settings_and_persist(
                agent,
                tx,
                RuntimeSettingsMutation::legacy_thinking_effort(effort),
            )
            .await;
        }
        AgentRequest::Compress {
            message_id,
            instructions,
        } => {
            handle_compress_request(agent, tx, message_id, instructions).await;
        }
        AgentRequest::ResetSession => {
            agent.hook_once_ledger().reset_session().await;
            agent.clear_session_context();
        }
        AgentRequest::LensRebuild { message_id, enrich } => {
            handle_lens_rebuild(agent, tx, message_id, enrich).await;
        }
        AgentRequest::LoadConfiguredProviders => {
            // 这里只加载 provider 菜单元数据。启动时的 model/provider 已在构造 StarAgent
            // 前按 CLI/env/settings 优先级解析；绝不能在初始 runtime acknowledgement 后再
            // 由磁盘 provider store 覆盖运行中 client。
            let store = crate::core::config::provider_store::ProviderStore::new();
            let ids = store.configured_provider_ids().await.unwrap_or_default();
            let _ = tx.send(StreamMessage::ConfiguredProviders(ids)).await;
        }
        AgentRequest::InitAgentMail { response } => {
            handle_init_agent_mail(agent, response).await;
        }
        AgentRequest::ToolConfirmationResponse {
            tool_calls,
            message_id,
            approved,
            always_allow,
        } => {
            handle_tool_confirmation_response(
                agent,
                tx,
                tool_calls,
                message_id,
                approved,
                always_allow,
            )
            .await;
        }
        AgentRequest::ConfirmTool {
            tool_call_id,
            outcome,
            feedback,
        } => {
            handle_confirm_tool(agent, tx, tool_call_id, outcome, feedback).await;
        }
        AgentRequest::EmitStatus(status) => {
            let _ = tx
                .send(StreamMessage::StatusUpdate {
                    message_id: 0,
                    status,
                })
                .await;
        }
        AgentRequest::SaveSession {
            id,
            history,
            last_usage,
            response,
        } => {
            let result = agent.save_owned_session(&id, &history, last_usage).await;
            let _ = response.send(result).await;
        }
        AgentRequest::RestoreSession {
            lease,
            messages,
            pending_local_context,
        } => {
            let Some(lease) = lease else {
                let _ = tx
                    .send(StreamMessage::SessionRestoreFinished(Err(
                        "Session restore requires an exclusive lease".to_string(),
                    )))
                    .await;
                return None;
            };
            agent.hook_once_ledger().reset_session().await;
            agent.replace_session_context(messages, pending_local_context);
            agent.adopt_session_lease(lease);
            let _ = tx.send(StreamMessage::SessionRestoreFinished(Ok(()))).await;
        }
        AgentRequest::ChangeWorkingDirectory { path, response } => {
            let result = agent.change_working_directory(&path).await;
            let _ = response.send(result).await;
        }
        AgentRequest::GenerateNote {
            kind,
            message_id,
            question,
        } => {
            // 非流式控制路径：与 ListModels 等一致，直接在 worker 上生成，
            // 结果经 NoteGenerated 回 UI（session.rs 的 deferred 路径同样直等）。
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
        AgentRequest::PluginOp { project_root, op } => {
            spawn_plugin_op(tx, project_root, op);
        }
        AgentRequest::RunGlobalSearch {
            request_id,
            query,
            cwd,
            cancellation,
        } => {
            spawn_global_search(tx, request_id, query, cwd, cancellation);
        }
    }
    None
}

/// 发送已被后续排队更新完全覆盖的确认。此路径刻意不调用 agent 的应用入口，
/// 也绝不能启动 settings 文件持久化。
/// 拉取模型列表并把结果回送 UI；超时或 panic 都必须给出终态消息。
async fn handle_list_models_request(
    agent: &mut StarAgent,
    tx: &mpsc::Sender<StreamMessage>,
    force: bool,
) {
    append_debug_log_line(&format!(
        "[DEBUG] Worker: Handling ListModels request (force={})",
        force
    ));
    // `/models` 可能触发网络请求（最长 8 秒超时），如果在主循环中 await，
    // 这段时间内用户发送的 UpdateRuntimeSettings / UpdateProviderConfig 等
    // 控制请求都会被积压在 channel 里，导致“切换模型卡住”。因此把列表拉取
    // 放到后台任务，主循环立即继续处理后续请求。
    let client = agent.client.clone();
    let tx_in_task = tx.clone();
    // 这个 spawn 的结果**必须**回到 UI —— `awaiting_models` 只在收到
    // `ModelsList` / `ModelsError` 时清掉。所以下面必须保证任何退出路径
    // 都发得出消息：panic 被 catch 住并补一条 `ModelsError`。
    //
    // 以前裸 `tokio::spawn` + `match`：future 一旦 panic，JoinHandle 没人
    // await，**一条日志、一条消息都没有**，UI 那边 `awaiting_models` 就永远
    // 停在 true，模型面板的转圈停不下来。真实事故：日志里出现
    // `[ListModels] Client state: …` 却再也没有后续，而进程本身活得很好。
    //
    // spawn 结束时把「列表非空」带回外层：外层据此重算上下文策略
    // （agent 不允许跨 spawn 持有 &mut 引用，见下方 refresh_targets 处注释）。
    let (fetch_tx, mut fetch_rx) = tokio::sync::oneshot::channel::<bool>();
    tokio::spawn(async move {
        // 整条链路的**硬上限**。
        //
        // `active_fetch_timeout()` 只罩住了 `/models` 这一次网络请求。围绕它的
        // 还有 `ProviderStore::load()`（读 user-settings.json + 从 cwd 往上找
        // 项目级覆盖）、上下文窗口缓存灌盘、模型列表落盘 —— 这些**都没有超时**。
        // 在 WSL 的 `/mnt/h` 上，任何一次文件 I/O 卡住，整条链路就永远不返回：
        // 真实事故里日志停在 `[ListModels] Client state: …` 之后 70 多秒毫无
        // 动静，而进程本身活得好好的（`base_url=https://api.apinex.bond`，8 秒
        // 的网络超时早该生效了，卡的是别处）。
        //
        // 所以把"拉一次模型列表"整体圈进一个 deadline：超时也要**带着已经拿到的
        // 结果回去**，而不是让 UI 干等。
        let reply = AssertUnwindSafe(async {
            match tokio::time::timeout(
                crate::agent::model_list::whole_list_timeout(),
                crate::agent::model_list::list_models_with_mode(&client, force),
            )
            .await
            {
                Ok(inner) => inner,
                Err(_) => {
                    append_debug_log_line(&format!(
                        "[DEBUG] Worker: ListModels exceeded the whole-request \
                                 deadline ({}s); returning whatever was gathered",
                        crate::agent::model_list::whole_list_timeout().as_secs()
                    ));
                    // 超时不是"没有结果"：把磁盘缓存里的那份交回去，面板照样
                    // 有东西看。拿不到才让调用方去显示错误。
                    Ok(crate::agent::model_list::stale_snapshot_for(&client))
                }
            }
        })
        .catch_unwind()
        .await;
        match reply {
            Ok(Ok(result)) => {
                append_debug_log_line(&format!(
                    "[DEBUG] Worker: ListModels success, count={}, cache_age={:?}",
                    result.models.len(),
                    result.cache_age_secs
                ));
                // 列表是刚从 store 扇出来的，所以顺手把 provider 名单也
                // 同步一次，两者必须看到同一份配置。
                //
                // 不发的话，UI 手里的 `configured_providers` 会停在启动那一刻：
                // 外部工具（switch 之类）直接改配置新增的 provider，它的模型
                // 会出现在列表里、归属也写得清清楚楚，但 `ChatState::
                // provider_is_live` 却判它是已死的 —— 于是那个本来能用的模型
                // 反而不被采信，退到当前 provider 上。这就是"刚加完 provider
                // 就切不过去"的来源。
                let store = crate::core::config::provider_store::ProviderStore::new();
                let ids = store.configured_provider_ids().await.unwrap_or_default();
                let _ = tx_in_task
                    .send(StreamMessage::ConfiguredProviders(ids))
                    .await;
                // 模型能力的目录缓存（context_window / safe cap）在
                // `list_models_with_mode` 内已经更新。外层（spawn 之外）
                // 会在拿到非空列表时重算上下文策略。缓存命中路径
                // （`cache_age_secs` 有值）同样算"有结果"。
                let has_models = !result.models.is_empty() || result.cache_age_secs.is_some();
                let _ = tx_in_task
                    .send(StreamMessage::ModelsList {
                        models: result.models,
                        cache_age_secs: result.cache_age_secs,
                    })
                    .await;
                let _ = fetch_tx.send(has_models);
            }
            Ok(Err(e)) => {
                append_debug_log_line(&format!("[DEBUG] Worker: ListModels failed: {}", e));
                let _ = tx_in_task.send(StreamMessage::ModelsError(e)).await;
            }
            Err(_) => {
                append_debug_log_line(
                    "[DEBUG] Worker: ListModels panicked; replying with ModelsError so \
                             the UI stops waiting",
                );
                let _ = tx_in_task
                    .send(StreamMessage::ModelsError(
                        "Model list request failed unexpectedly.".to_string(),
                    ))
                    .await;
                let _ = fetch_tx.send(false);
            }
        }
    });

    // 模型能力的目录缓存（context_window / safe cap）已由
    // `list_models_with_mode` 灌进内存。若会话的上下文策略还停在
    // built-in fallback（缓存冷时 `StarAgent::new` 算不出真实窗口），
    // 现在重算一次，让压缩阈值对齐模型的真实上下文 —— 不然 1M 模型
    // 会按 200K 的默认窗口收窄压缩预算，真正需要的压缩反而迟来。
    //
    // 发全 None 的 mutation 即可：`apply_runtime_settings` 对
    // `context_window: None` 保留 requested 选择、按新 evidence 重算
    // policy，并把 ack 发回 UI。revision 是 legacy 0（不占 UI 的单调
    // 序列）、persistence 会话限定（不覆写用户的设置文件）。
    //
    // 拉取在后台跑，外层不阻塞地探一次结果：没回来就跳过 —— 拉到之后
    // 用户随便发一条消息，后续 ListModels（面板/其他路径）还会再走到这。
    // 典型时序下本地缓存几乎立即命中，几乎每次都能赶上。
    if let Ok(has_models) = fetch_rx.try_recv() {
        if has_models {
            apply_runtime_settings_and_persist(
                agent,
                tx,
                RuntimeSettingsMutation {
                    ui_revision: RuntimeSettingsMutation::LEGACY_UI_REVISION,
                    persistence:
                        crate::runtime::messages::RuntimeSettingsPersistencePolicy::SessionOnly,
                    model: None,
                    context_window: None,
                    thinking_effort: None,
                },
            )
            .await;
        }
    }
}

/// 更新 provider 配置并记录脱敏日志。
fn handle_update_provider_config(
    agent: &mut StarAgent,
    provider_id: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    is_openai_compatible: Option<bool>,
    model: Option<String>,
) {
    let key_preview = api_key
        .as_ref()
        .map(|k| crate::runtime::api_key_preview::mask_api_key(k));
    append_debug_log_line(&format!(
                "[Worker] UpdateProviderConfig: provider={:?}, api_key={:?}, base_url={:?}, openai_compatible={:?}, model={:?}",
                provider_id, key_preview, base_url, is_openai_compatible, model
            ));
    agent.update_provider_config(provider_id, api_key, base_url, is_openai_compatible, model);
}

/// 压缩上下文并把 Start/Trace/Content/Done/Error 回送 UI。
pub(super) async fn handle_compress_request(
    agent: &mut StarAgent,
    tx: &mpsc::Sender<StreamMessage>,
    message_id: u64,
    instructions: Option<String>,
) {
    let _ = tx
        .send(StreamMessage::Start {
            message_id,
            kind: StreamStartKind::Operation,
        })
        .await;
    let outcome = agent
        .compress_context_with_stats(instructions.as_deref())
        .await;
    for content in agent.hook_once_ledger().take_notes() {
        let _ = tx
            .send(StreamMessage::AssistantNote {
                message_id,
                content,
            })
            .await;
    }
    match outcome {
        Ok((msg, trace_payload)) => {
            if let Some(payload) = trace_payload {
                let _ = tx
                    .send(StreamMessage::Trace {
                        message_id,
                        event: "auto_compact".to_string(),
                        payload,
                    })
                    .await;
            }
            let _ = tx
                .send(StreamMessage::Content {
                    message_id,
                    content: msg,
                })
                .await;
            let _ = tx.send(StreamMessage::Done { message_id }).await;
        }
        Err(e) => {
            let _ = tx
                .send(StreamMessage::Error {
                    message_id,
                    error: e.to_string(),
                })
                .await;
        }
    }
}

/// 重建 StarLens 索引并把结果/Done/Error 回送 UI。
async fn handle_lens_rebuild(
    agent: &mut StarAgent,
    tx: &mpsc::Sender<StreamMessage>,
    message_id: u64,
    enrich: bool,
) {
    let _ = tx
        .send(StreamMessage::Start {
            message_id,
            kind: StreamStartKind::Operation,
        })
        .await;
    let storage =
        crate::core::config::storage::Storage::new(std::env::current_dir().unwrap_or_default());
    let profile = crate::core::context::lens_service::scope_profile();
    let outcome = if enrich {
        let client = agent.get_client();
        crate::core::context::lens_service::rebuild_enriched(&storage, profile, &client)
                    .await
                    .map(|(r, n)| {
                        format!(
                            "# StarLens build (enriched)\n\n- indexed: {}\n- enriched (F/R/S): {}\n- observed: {}\n- excluded: {}",
                            r.stats.indexed, n, r.stats.observed, r.stats.excluded
                        )
                    })
    } else {
        crate::core::context::lens_service::rebuild(&storage, profile).map(|r| {
            format!(
                "# StarLens build\n\n- indexed: {}\n- observed: {}\n- excluded: {}",
                r.stats.indexed, r.stats.observed, r.stats.excluded
            )
        })
    };
    match outcome {
        Ok(msg) => {
            let _ = tx
                .send(StreamMessage::Content {
                    message_id,
                    content: msg,
                })
                .await;
            let _ = tx.send(StreamMessage::Done { message_id }).await;
        }
        Err(e) => {
            let _ = tx
                .send(StreamMessage::Error {
                    message_id,
                    error: e.to_string(),
                })
                .await;
        }
    }
}

/// 启动 AgentMail listener 并回送绑定地址/唤醒信号/peers。
async fn handle_init_agent_mail(
    agent: &StarAgent,
    response: tokio::sync::mpsc::Sender<Result<InitAgentMailResult, String>>,
) {
    // AgentMail 装配（listener + 局域网发现）统一走
    // `start_mail_surface`：幂等，headless 路径已在 build_runtime_services
    // 里调过，这里拿到的是同一份状态。默认关闭；开了也只是回环绑定 ——
    // 安全闸门在 MailServerConfig::is_safe_to_start 里，非回环无密钥直接
    // 拒绝启动。失败不致命：单机/局域网互通是增量能力，折日志即可。
    // 到信信号属于现有 hub，不能另建一个没有投递者的 UI 信号。
    let wakeup = match agent.agent_hub() {
        Some(hub) => hub.lock().await.wakeup_signal(),
        None => MailWakeupSignal::new(),
    };
    let result = match agent.agent_hub() {
        None => Err("hub missing".to_string()),
        Some(hub) => {
            let surface = crate::agent::messaging::remote::start_mail_surface(hub).await;
            surface.bound.ok_or_else(|| {
                "listener not started (STAR_AGENT_MAIL_ENABLED unset or unsafe config)".to_string()
            })
        }
    };
    let peers = crate::agent::messaging::remote::PeerMailClient::from_env().peer_base_urls();
    let result = InitAgentMailResult {
        bound: result.ok(),
        wakeup,
        peers,
    };
    let _ = response.send(Ok(result)).await;
}

pub(crate) async fn acknowledge_superseded_runtime_settings(
    agent: &StarAgent,
    tx: &mpsc::Sender<StreamMessage>,
    ui_revision: u64,
) {
    let _ = tx
        .send(StreamMessage::RuntimeSettingsAcknowledged(
            agent.superseded_runtime_settings_acknowledgement(ui_revision),
        ))
        .await;
}

/// 通过唯一的 session-owned coordinator 应用设置。worker acknowledgement 先精确
/// 表示 runtime 安装状态；用户设置文件持久化随后经独立事件回 UI，绝不能混为一谈。
pub(crate) async fn apply_runtime_settings_and_persist(
    agent: &mut StarAgent,
    tx: &mpsc::Sender<StreamMessage>,
    mutation: RuntimeSettingsMutation,
) {
    let persistence_mutation = mutation.clone();
    let acknowledgement = agent.apply_runtime_settings(mutation).await;
    let persistence_revision = acknowledgement.ui_revision;
    let runtime_applied = matches!(
        acknowledgement.outcome,
        crate::core::context_policy::RuntimeSettingOutcome::Applied
            | crate::core::context_policy::RuntimeSettingOutcome::Degraded
    );

    let _ = tx
        .send(StreamMessage::RuntimeSettingsAcknowledged(acknowledgement))
        .await;

    if !runtime_applied
        || persistence_revision == RuntimeSettingsMutation::LEGACY_UI_REVISION
        || persistence_mutation.persistence
            == crate::runtime::messages::RuntimeSettingsPersistencePolicy::SessionOnly
    {
        return;
    }

    let tx = tx.clone();
    tokio::spawn(async move {
        // 持久化任务必须保证发出完成回执：panic 也要补一条错误，否则 UI 永远停在“保存中”。
        let result = AssertUnwindSafe(async {
            let manager = crate::core::config::settings_manager::SettingsManager::new()
                .map_err(|error| error.to_string())?;
            let mut settings = manager
                .load_user_settings()
                .await
                .map_err(|error| error.to_string())?;
            if let Some(context_window) = persistence_mutation.context_window {
                settings.context_window = context_window.as_fixed();
            }
            if let Some(thinking_effort) = persistence_mutation.thinking_effort {
                settings.thinking_effort = Some(thinking_effort.as_str().to_string());
            }
            manager
                .save_user_settings(&settings)
                .await
                .map_err(|error| error.to_string())?;

            if let Some(model) = persistence_mutation.model {
                let store = crate::core::config::provider_store::ProviderStore::new();
                if let Some(provider_id) = model.provider_id.as_deref() {
                    store
                        .set_active_provider_and_model(provider_id, &model.model)
                        .await
                        .map_err(|error| error.to_string())?;
                } else {
                    store
                        .set_active_model(&model.model)
                        .await
                        .map_err(|error| error.to_string())?;
                }
            }
            Ok::<(), String>(())
        })
        .catch_unwind()
        .await;
        let error = match result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => {
                append_debug_log_line(
                    "[DEBUG] Worker: runtime settings persistence panicked; replying with error",
                );
                Some("Settings persistence failed unexpectedly.".to_string())
            }
        };

        let _ = tx
            .send(StreamMessage::RuntimeSettingsPersistenceCompleted {
                ui_revision: persistence_revision,
                error,
            })
            .await;
    });
}

/// 在后台任务中执行插件市场操作（git clone 等可能耗时数秒），
/// 完成后把结果经 [`StreamMessage::PluginOpResult`] 推回 UI。
/// 控制请求路径与流式会话路径共用此入口。
pub fn spawn_plugin_op(
    tx: &mpsc::Sender<StreamMessage>,
    project_root: std::path::PathBuf,
    op: crate::runtime::messages::PluginOp,
) {
    spawn_plugin_op_future(tx, async move { run_plugin_op(&project_root, op).await });
}

/// 通用插件操作后台任务：任何退出路径（包括 panic）都发一条 `PluginOpResult`，
/// 保证 UI 的 `plugin_op_pending` 能被释放。
fn spawn_plugin_op_future<F>(tx: &mpsc::Sender<StreamMessage>, fut: F)
where
    F: std::future::Future<Output = Option<String>> + Send + 'static,
{
    let tx = tx.clone();
    tokio::spawn(async move {
        // 插件操作 panic 时必须回 `PluginOpResult`：否则 UI 的 `plugin_op_pending`
        // 永远停在 true，面板一直显示 "Registering/Installing…"。
        let outcome = AssertUnwindSafe(fut).catch_unwind().await;
        let message = match outcome {
            Ok(message) => message,
            Err(payload) => {
                // `payload` 是 `Box<dyn Any + Send>`；必须取内部 dyn，不能把 Box 本身当 Any。
                let detail = panic_payload_message(payload.as_ref());
                append_debug_log_line(&format!(
                    "[DEBUG] Worker: plugin op panicked; replying with failure: {}",
                    detail
                ));
                Some(format!("Plugin operation failed: {}", detail))
            }
        };
        let _ = tx.send(StreamMessage::PluginOpResult { message }).await;
    });
}

/// 从 panic payload 中提取可读文本，供回执与日志使用。
fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        return (*s).to_string();
    }
    if let Some(s) = payload.downcast_ref::<String>() {
        return s.clone();
    }
    "unknown panic".to_string()
}

/// 在后台执行全局搜索。取消的请求不会发送结果，UI 端的请求 ID 仍是最终竞态保护。
pub fn spawn_global_search(
    tx: &mpsc::Sender<StreamMessage>,
    request_id: u64,
    query: String,
    cwd: std::path::PathBuf,
    cancellation: tokio_util::sync::CancellationToken,
) {
    let tx = tx.clone();
    tokio::spawn(async move {
        if cancellation.is_cancelled() {
            return;
        }
        let result =
            crate::ui::components::highlight::search::execute_search(&query, &cwd, &cancellation)
                .await;
        if cancellation.is_cancelled() {
            return;
        }
        if let Some((results, truncated)) = result {
            let _ = tx
                .send(StreamMessage::GlobalSearchResults {
                    request_id,
                    results,
                    truncated,
                })
                .await;
        }
    });
}

/// 执行插件市场后台操作，返回要显示给用户的消息（None = 静默成功）。
async fn run_plugin_op(
    project_root: &std::path::Path,
    op: crate::runtime::messages::PluginOp,
) -> Option<String> {
    use crate::core::plugins::marketplace as mp;
    use crate::runtime::messages::PluginOp;
    match op {
        PluginOp::EnsureDefaultMarketplace => {
            match mp::ensure_default_marketplace(project_root).await {
                Ok(Some(name)) => Some(format!("Auto-registered default marketplace '{}'", name)),
                Ok(None) => Some("Default marketplace auto-registration skipped".to_string()),
                Err(e) => Some(format!("Default marketplace: {}", e)),
            }
        }
        PluginOp::AddMarketplace { source } => {
            match mp::add_marketplace(project_root, &source).await {
                Ok(m) => Some(format!("Added marketplace '{}'", m.name)),
                Err(e) => Some(format!("Error: {}", e)),
            }
        }
        PluginOp::RemoveMarketplace { name } => {
            match mp::remove_marketplace(project_root, &name).await {
                Ok(true) => Some(format!("Removed marketplace {}", name)),
                Ok(false) => Some(format!("Marketplace not found: {}", name)),
                Err(e) => Some(format!("Error: {}", e)),
            }
        }
        PluginOp::InstallPlugin { plugin, scope } => {
            match mp::install_marketplace_plugin(project_root, &plugin, &scope).await {
                Ok(_) => Some(format!("Installed plugin {} ({})", plugin.name, scope)),
                Err(e) => Some(format!("Error: {}", e)),
            }
        }
        PluginOp::UpdateMarketplace { name } => {
            match mp::update_marketplace(project_root, &name).await {
                Ok(msg) => Some(msg),
                Err(e) => Some(format!("Error: {}", e)),
            }
        }
    }
}

async fn handle_tool_confirmation_response(
    agent: &mut StarAgent,
    tx: &mpsc::Sender<StreamMessage>,
    tool_calls: Vec<crate::types::StarToolCall>,
    message_id: u64,
    approved: bool,
    always_allow: bool,
) {
    let verbose_logging = true;
    if verbose_logging {
        append_debug_log_line(&format!(
            "[DEBUG] Worker: received confirmation response - approved={}, always_allow={}, tool_calls={}",
            approved,
            always_allow,
            tool_calls.len()
        ));
    }

    if approved || always_allow {
        if verbose_logging {
            append_debug_log_line("[DEBUG] Worker: starting tool execution");
        }
        let _ = tx
            .send(StreamMessage::Start {
                message_id,
                kind: StreamStartKind::Operation,
            })
            .await;

        for (tool_idx, tool_call) in tool_calls.iter().enumerate() {
            let _ = tx
                .send(StreamMessage::ToolCalls {
                    message_id,
                    tool_calls: vec![tool_call.clone()],
                })
                .await;

            if verbose_logging {
                append_debug_log_line(&format!(
                    "[DEBUG] Worker: running tool {} (id: {})",
                    tool_call.function.name, tool_call.id
                ));
            }
            let _ = tx
                .send(StreamMessage::AssistantNote {
                    message_id,
                    content: format!(
                        "Running tool: {} ({} of {})",
                        tool_call.function.name,
                        tool_idx + 1,
                        tool_calls.len()
                    ),
                })
                .await;

            let default_timeout_secs = match tool_call.function.name.as_str() {
                "SmartEdit" | "Skill" => 240,
                "Bash" | "shell" => 120,
                _ => 180,
            };

            let timeout_secs =
                crate::core::self_tuning::u64_value("tools.confirmed_call_timeout_secs")
                    .unwrap_or(default_timeout_secs);

            let exec_fut = agent.execute_tool(tool_call);
            match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), exec_fut).await
            {
                Ok(Ok(result)) => {
                    if verbose_logging {
                        if result.success {
                            append_debug_log_line(&format!(
                                "[DEBUG] Worker: tool succeeded {} (id: {})",
                                tool_call.function.name, tool_call.id
                            ));
                        } else {
                            let err = result.error.as_deref().unwrap_or("unknown error");
                            append_debug_log_line(&format!(
                                "[DEBUG] Worker: tool failed {} (id: {}): {}",
                                tool_call.function.name, tool_call.id, err
                            ));
                        }
                    }
                    agent.append_tool_result_message(tool_call, &result);
                    let _ = tx
                        .send(StreamMessage::ToolResult {
                            message_id,
                            tool_call: tool_call.clone(),
                            tool_result: result,
                        })
                        .await;
                }
                Ok(Err(e)) => {
                    let result = crate::types::ToolResult {
                        success: false,
                        output: None,
                        error: Some(e.to_string()),
                        data: None,
                        llm_content: None,
                    };
                    agent.append_tool_result_message(tool_call, &result);
                    let _ = tx
                        .send(StreamMessage::ToolResult {
                            message_id,
                            tool_call: tool_call.clone(),
                            tool_result: result,
                        })
                        .await;
                }
                Err(_) => {
                    let error_msg = format!("Tool execution timed out ({}s)", timeout_secs);
                    if verbose_logging {
                        append_debug_log_line(&format!(
                            "[DEBUG] Worker: tool timeout {} (id: {})",
                            tool_call.function.name, tool_call.id
                        ));
                    }
                    let result = crate::types::ToolResult {
                        success: false,
                        output: None,
                        error: Some(error_msg),
                        data: Some(serde_json::json!({
                            "error_type": "timeout"
                        })),
                        llm_content: None,
                    };
                    agent.append_tool_result_message(tool_call, &result);
                    let _ = tx
                        .send(StreamMessage::ToolResult {
                            message_id,
                            tool_call: tool_call.clone(),
                            tool_result: result,
                        })
                        .await;
                }
            }
        }

        if verbose_logging {
            append_debug_log_line("[DEBUG] Worker: all tools finished, sending Done");
        }
        let _ = tx.send(StreamMessage::Done { message_id }).await;
    } else {
        if verbose_logging {
            append_debug_log_line("[DEBUG] Worker: user rejected execution (approved=false)");
        }
        let _ = tx
            .send(StreamMessage::AssistantNote {
                message_id,
                content: "Tool execution cancelled.".to_string(),
            })
            .await;
        let _ = tx.send(StreamMessage::Done { message_id }).await;
    }
}

/// 让运行时的 PolicyEngine 重新读盘。规则活在 MessageBus 里，
/// UI 侧改完 `.star/settings.local.json` 只能靠这条路生效。
async fn reload_permission_rules(agent: &StarAgent) -> usize {
    let Some(bus) = agent.runtime_message_bus() else {
        return 0;
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    bus.reload_permission_rules(&cwd).await
}

async fn handle_confirm_tool(
    agent: &StarAgent,
    _tx: &mpsc::Sender<StreamMessage>,
    tool_call_id: String,
    outcome: crate::types::ToolConfirmationOutcome,
    feedback: Option<String>,
) {
    use crate::core::confirmation_bus::types::{Message, ToolConfirmationResponse};

    let message_bus = agent.runtime_message_bus().unwrap_or_else(|| {
        use crate::core::policy::{PolicyEngine, PolicyEngineConfig};
        // 同 worker.rs 的兜底：规则和审批模式都要带上，否则 runtime 缺席时
        // 用户选的 bypassPermissions/plan 会退化成逐次询问。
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
    let msg = Message::ToolConfirmationResponse(ToolConfirmationResponse::from_user_decision(
        tool_call_id,
        outcome,
        feedback,
    ));

    let _ = message_bus.publish(msg).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    #[derive(Debug)]
    struct FailedSummary;

    #[async_trait::async_trait]
    impl crate::llm::LlmClient for FailedSummary {
        async fn chat_completion(
            &self,
            messages: Vec<crate::types::StarMessage>,
            _tools: Option<Vec<crate::types::StarTool>>,
        ) -> Result<crate::types::StarResponse, Box<dyn std::error::Error + Send + Sync>> {
            let prompt = messages[0].content.as_deref().unwrap();
            assert!(prompt.contains("preserve migration details"));
            assert!(prompt.contains("early history"));
            assert!(!prompt.contains("recent message"));
            Err("HTTP 503: private provider details".into())
        }

        fn get_model_info(&self) -> Option<crate::llm::ModelInfo> {
            None
        }
    }

    #[tokio::test]
    async fn manual_compact_failure_keeps_session_and_emits_only_error_after_start() {
        use crate::types::StarMessage;

        crate::core::i18n::reset_for_tests();
        let root = tempfile::tempdir().unwrap();
        crate::core::config::trusted_folders::mark_dir_trusted_for_test(root.path());
        let mut agent = StarAgent::new_for_runtime_settings_test().await;
        let inner: &mut crate::agent::Agent = &mut agent;
        inner.client = inner
            .client
            .clone()
            .with_inner_for_test(Box::new(FailedSummary));
        inner
            .config
            .set_session_hook_root(root.path().to_owned())
            .unwrap();
        #[cfg(unix)]
        {
            use crate::core::hooks::store::{save_store, HookStore};
            let hook = serde_json::from_value(serde_json::json!({
                "name": "record-post", "event": "PostCompact", "matcher": "manual",
                "command": "touch post-ran", "timeout_secs": 5, "blocking": false,
                "enabled": true, "created_at": 0, "updated_at": 0
            }))
            .unwrap();
            crate::core::config::trusted_folders::mark_dir_trusted_for_test(root.path());
            save_store(root.path(), &HookStore { hooks: vec![hook] })
                .await
                .unwrap();
        }
        let mut history = vec![StarMessage::user("early history ".repeat(200))];
        history.extend(vec![StarMessage::assistant("recent message"); 8]);
        agent.replace_session_context(history, vec!["pending".into()]);
        let before = serde_json::to_value(agent.session_context_snapshot()).unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        let focus = Some("preserve migration details".into());
        handle_compress_request(&mut agent, &tx, 42, focus).await;
        assert!(matches!(rx.try_recv(), Ok(StreamMessage::Start { .. })));
        let StreamMessage::Error { message_id, error } = rx.try_recv().unwrap() else {
            panic!("expected a compression error without a success trace");
        };
        assert_eq!(message_id, 42);
        let reason = crate::llm::LlmErrorKind::ServerError.label();
        assert_eq!(
            error,
            crate::core::i18n::t1("agent.compact.request_failed").replace("{reason}", &reason)
        );
        assert!(!error.contains("private provider details"));
        assert!(rx.try_recv().is_err());
        assert!(!root.path().join("post-ran").exists());
        assert_eq!(
            serde_json::to_value(agent.session_context_snapshot()).unwrap(),
            before
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn manual_compact_hooks_share_once_across_idle_and_deferred_requests() {
        use crate::core::hooks::store::{save_store, HookStore};
        use crate::runtime::session::{apply_deferred_runtime_actions, DeferredRuntimeActions};
        use crate::types::StarMessage;

        crate::core::i18n::reset_for_tests();
        let root = tempfile::tempdir().unwrap();
        crate::core::config::trusted_folders::mark_dir_trusted_for_test(root.path());
        let mut agent = StarAgent::new_for_runtime_settings_test().await;
        let inner: &mut crate::agent::Agent = &mut agent;
        inner.client =
            inner
                .client
                .clone()
                .with_inner_for_test(Box::new(crate::llm::MockClient::new(Some(
                    "test summary".into(),
                ))));
        agent
            .config
            .set_session_hook_root(root.path().to_owned())
            .unwrap();
        let hook = |event: &str, matcher: &str, command: &str| {
            serde_json::from_value(serde_json::json!({
                "name": matcher, "event": event, "matcher": matcher, "command": command,
                "timeout_secs": 5, "blocking": false, "enabled": true, "once": true,
                "created_at": 0, "updated_at": 0
            }))
            .unwrap()
        };
        let hooks = vec![
            hook(
                "PreCompact",
                "manual",
                r#"printf '%s' '{"continue":false,"stopReason":"hold"}'"#,
            ),
            hook(
                "PreCompact",
                "manual|auto",
                r#"printf '%s\n' "$STAR_HOOK_TOOL_ARGUMENTS" >> events"#,
            ),
            hook(
                "PostCompact",
                "^manual$",
                r#"printf '%s\n' "$STAR_HOOK_TOOL_ARGUMENTS" >> events; printf '%s' '{"systemMessage":"after","hookSpecificOutput":{"additionalContext":"do not leak"}}'"#,
            ),
            hook("PostCompact", "auto", "touch wrong-trigger"),
        ];
        save_store(root.path(), &HookStore { hooks }).await.unwrap();
        let (tx, mut rx) = mpsc::channel(32);
        let request = |message_id| AgentRequest::Compress {
            message_id,
            instructions: None,
        };
        // 刚好只剩保留段，不能提前消费一次性 PreCompact。
        agent.replace_session_context(vec![StarMessage::user("short"); 8], vec![]);
        handle_request(&mut agent, &tx, request(1)).await;
        assert!(matches!(rx.recv().await, Some(StreamMessage::Start { .. })));
        assert!(matches!(
            rx.recv().await,
            Some(StreamMessage::Content { .. })
        ));
        assert!(matches!(rx.recv().await, Some(StreamMessage::Done { .. })));

        // 历史正文要足够长，计入续跑提示后仍能实际减少 token。
        let history = vec![StarMessage::assistant("history ".repeat(100)); 12];
        agent.replace_session_context(history, vec![]);
        handle_request(&mut agent, &tx, request(2)).await;
        assert!(matches!(rx.recv().await, Some(StreamMessage::Start { .. })));
        let blocked = rx.try_recv().unwrap();
        assert!(
            matches!(&blocked, StreamMessage::Error { error, .. } if error.contains("hold")),
            "{blocked:?}"
        );
        assert_eq!(agent.session_messages.len(), 12);
        assert!(agent.hook_once_ledger().pending_stop().is_none());
        assert!(!root.path().join("events").exists());

        let mut deferred = DeferredRuntimeActions::default();
        deferred.pending_compress_request = Some((3, Some("keep tests".into())));
        apply_deferred_runtime_actions(&mut agent, &mut deferred, &tx).await;
        assert!(matches!(
            rx.recv().await,
            Some(StreamMessage::Start { message_id: 3, .. })
        ));
        assert!(
            matches!(rx.recv().await, Some(StreamMessage::AssistantNote { content, .. }) if content == "after")
        );
        assert!(matches!(rx.recv().await, Some(StreamMessage::Trace { .. })));
        assert!(matches!(
            rx.recv().await,
            Some(StreamMessage::Content { .. })
        ));
        assert!(matches!(rx.recv().await, Some(StreamMessage::Done { .. })));
        let log = std::fs::read_to_string(root.path().join("events")).unwrap();
        let events: Vec<serde_json::Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["trigger"], "manual");
        assert_eq!(events[0]["custom_instructions"], "keep tests");
        assert_eq!(events[1]["trigger"], "manual");
        assert!(events[1]["after_tokens"].is_number());
        assert!(!root.path().join("wrong-trigger").exists());
        assert!(agent.hook_once_ledger().drain_results_since(0).is_empty());
    }

    #[tokio::test]
    async fn idle_subagent_input_uses_shared_registry_and_preserves_native_payload() {
        use crate::agent::messaging::AsyncMessageQueue;
        use crate::core::config::{Config, ConfigParameters};
        use crate::types::{ImageAttachment, InputIntent, UserInput};
        use std::sync::atomic::Ordering;
        use std::sync::Arc;

        for with_registry in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let mut config = Config::new(ConfigParameters {
                target_dir: directory.path().to_owned(),
                core_tools: Some(Vec::new()),
                mcp_enabled: Some(false),
                enable_agents: Some(false),
                ..Default::default()
            });
            config.initialize().await.unwrap();
            let mut agent = StarAgent::new(
                "test-api-key",
                Some("test-model".into()),
                Some("http://127.0.0.1:9".to_string()),
                None,
                None,
                Some(Arc::new(config)),
            )
            .await
            .unwrap();
            if !with_registry {
                // 先正常构造 agent，再模拟控制面服务缺失，避免夹具先在工具装配时 panic。
                let mut config = (*agent.config).clone();
                config.runtime_services = None;
                agent.config = Arc::new(config);
            }
            let tasks = agent.runtime_subagent_tasks();
            let control = if let Some(tasks) = tasks.as_ref() {
                let mut registry = tasks.lock().await;
                registry.register("child", "native input".into(), "unused.txt".into());
                Some(registry.input_control("child").unwrap())
            } else {
                None
            };
            let parent_queue = Arc::new(AsyncMessageQueue::new());
            parent_queue.enqueue((99, "parent only".into())).unwrap();
            let parent_signal = Arc::new(tokio::sync::Notify::new());
            agent.set_steering_queue(parent_queue.clone());
            agent.set_steering_signal(parent_signal.clone());
            let snapshot = agent.session_context_snapshot();
            let (tx, mut events) = mpsc::channel(1);
            let input = UserInput {
                text: "/literal !body @child".into(),
                intent: InputIntent::Literal,
                images: vec![ImageAttachment {
                    media_type: "image/png".into(),
                    data: "child-image".into(),
                    width: 2,
                    height: 3,
                }],
            };
            for task_id in ["child", "missing"] {
                let (response, mut reply) = mpsc::channel(1);
                assert!(tokio::time::timeout(
                    Duration::from_secs(2),
                    handle_request(
                        &mut agent,
                        &tx,
                        AgentRequest::SendSubagentInput {
                            task_id: task_id.into(),
                            message_id: 42,
                            input: input.clone(),
                            response,
                        },
                    ),
                )
                .await
                .expect("空闲控制面不应等待子代理运行")
                .is_none());
                let result = reply.try_recv().expect("必须及时返回入队回执");
                if with_registry && task_id == "child" {
                    assert_eq!(result, Ok(()));
                    let control = control.as_ref().unwrap();
                    assert_eq!(control.queue.try_next(), Some((42, input.clone())));
                    assert!(control.queue.try_next().is_none());
                    assert!(control.signal.notified().now_or_never().is_some());
                } else {
                    let error = result.expect_err("无注册表或无效 ID 必须拒绝");
                    assert!(error.contains(if with_registry {
                        "not found"
                    } else {
                        "unavailable"
                    }));
                }
            }
            assert_eq!(parent_queue.try_next(), Some((99, "parent only".into())));
            assert!(parent_queue.try_next().is_none());
            assert!(parent_signal.notified().now_or_never().is_none());
            assert!(!agent.abort_handle().load(Ordering::SeqCst));
            assert_eq!(
                serde_json::to_value(agent.session_context_snapshot()).unwrap(),
                serde_json::to_value(snapshot).unwrap(),
            );
            assert!(events.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn superseded_settings_acknowledgement_emits_no_persistence_event() {
        let agent = StarAgent::new_for_runtime_settings_test().await;
        let (tx, mut rx) = mpsc::channel(2);

        acknowledge_superseded_runtime_settings(&agent, &tx, 17).await;

        let message = rx.recv().await.expect("superseded acknowledgement");
        match message {
            StreamMessage::RuntimeSettingsAcknowledged(acknowledgement) => {
                assert_eq!(acknowledgement.ui_revision, 17);
                assert_eq!(
                    acknowledgement.outcome,
                    crate::core::context_policy::RuntimeSettingOutcome::Superseded
                );
            }
            other => panic!("expected runtime settings acknowledgement, got {other:?}"),
        }
        assert!(tokio::time::timeout(Duration::from_millis(25), rx.recv())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn cancelled_global_search_emits_no_results() {
        let (tx, mut rx) = mpsc::channel(1);
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        spawn_global_search(
            &tx,
            7,
            "needle".to_string(),
            std::path::PathBuf::from("."),
            cancellation,
        );

        assert!(tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err());
    }

    /// M4：插件操作 panic 时仍必须回 `PluginOpResult`，否则 UI 的 pending 永不释放。
    #[tokio::test]
    async fn plugin_op_panic_still_emits_result() {
        let (tx, mut rx) = mpsc::channel(2);
        spawn_plugin_op_future(&tx, async {
            panic!("simulated plugin op panic");
        });

        let message = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("panic 后必须回执")
            .expect("channel 不应关闭");
        match message {
            StreamMessage::PluginOpResult { message } => {
                let text = message.expect("panic 回执必须带消息");
                assert!(text.starts_with("Plugin operation failed: "), "{text}");
                assert!(text.contains("simulated plugin op panic"), "{text}");
            }
            other => panic!("expected PluginOpResult, got {other:?}"),
        }
    }

    #[test]
    fn panic_payload_message_extracts_str_and_string() {
        let s: &str = "borrowed";
        let owned = String::from("owned");
        assert_eq!(panic_payload_message(&s), "borrowed");
        assert_eq!(panic_payload_message(&owned), "owned");
        assert_eq!(panic_payload_message(&42u32), "unknown panic");
    }
    #[tokio::test]
    async fn resume_subagent_from_detail_idle_and_deferred_both_launch_from_checkpoint() {
        // 真实本地 SSE 端点：按顺序回复两段文本。
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let answers = [
                "answer from idle detail resume",
                "answer from deferred detail resume",
            ];
            for ans in answers {
                'conn: loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut req = Vec::new();
                    let mut buf = [0u8; 8192];
                    loop {
                        let n = match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => continue 'conn,
                            Ok(n) => n,
                        };
                        req.extend_from_slice(&buf[..n]);
                        if let Some(end) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&req[..end]);
                            let len = headers
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            if req.len() >= end + 4 + len {
                                let body: serde_json::Value =
                                    serde_json::from_slice(&req[end + 4..end + 4 + len]).unwrap();
                                if body.get("stream").and_then(|v| v.as_bool()) != Some(true) {
                                    let c = r#"{"id":"p","object":"chat.completion","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":""},"finish_reason":"stop"}]}"#;
                                    let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{c}", c.len()).as_bytes()).await;
                                    continue 'conn;
                                }
                                let frame = serde_json::json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":ans}}]});
                                let sse = format!("data: {frame}\n\ndata: {{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n");
                                let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}", sse.len()).as_bytes()).await;
                                break 'conn;
                            }
                        }
                    }
                }
            }
        });
        struct SrvGuard(tokio::task::AbortHandle);
        impl Drop for SrvGuard {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _guard = SrvGuard(server.abort_handle());

        let root = tempfile::tempdir().unwrap();
        let mut config = crate::core::config::Config::new(crate::core::config::ConfigParameters {
            target_dir: root.path().to_owned(),
            cwd: root.path().to_owned(),
            core_tools: Some(vec![]),
            mcp_enabled: Some(false),
            enable_agents: Some(false),
            ..Default::default()
        });
        config.initialize().await.unwrap();
        let config = std::sync::Arc::new(config);
        let mut agent = crate::agent::StarAgent::new_with_provider(
            "local-key",
            Some("local-model".into()),
            Some(endpoint),
            None,
            Some(true),
            Some(config.clone()),
            Some("local-test".into()),
        )
        .await
        .unwrap();
        let (tx, _rx) = mpsc::channel(16);

        // 先手动保存一个 Explorer 的原生快照作为续派来源（无真实首轮请求，直接落盘合法快照）。
        let storage = config.storage();
        let sess = crate::agent::subagent::session::AgentSession::new(
            storage,
            "agent-detail-src".into(),
            crate::core::agents::SubagentType::Explorer,
            vec![
                crate::types::StarMessage::user("prior question"),
                crate::types::StarMessage::assistant("prior partial finding"),
            ],
            Vec::new(),
        )
        .unwrap();
        sess.save(storage).await.unwrap();

        // A. 真实选择器 R → 空闲 worker → 本地 SSE，续派不依赖手抄来源 ID。
        let mut ui = crate::ui::state::ChatState::test_fixture();
        let (ui_tx, mut ui_rx) = mpsc::channel(16);
        let (requests_tx, mut requests_rx) = mpsc::channel(16);
        let payload = crate::types::AgentTaskUpdatePayload::new("agent-detail-src", "Explore")
            .with_async(true)
            .with_status(crate::types::AgentTaskStatus::Failed)
            .with_handoff_summary("## Partial findings\nprior partial finding");
        crate::runtime::stream_chunks::handle_stream_chunk(
            &ui_tx,
            0,
            crate::types::StreamingChunk::agent_task_update(payload),
        )
        .await;
        crate::ui::services::stream::handle_stream_update(
            &mut ui,
            ui_rx.recv().await.unwrap(),
            &requests_tx,
        )
        .await
        .unwrap();
        ui.bg_agent_selection = Some(1);
        crate::ui::events::input::handle_key_event(
            &mut ui,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('r'),
                crossterm::event::KeyModifiers::NONE,
            ),
            &requests_tx,
            None,
        )
        .await
        .unwrap();
        let request = requests_rx
            .try_recv()
            .expect("selector R emits resume request");
        let handled = handle_request(&mut agent, &tx, request).await;
        assert!(handled.is_none());
        let new_id_a = tokio::time::timeout(
            Duration::from_secs(5),
            ui.pending_subagent_resume.as_mut().unwrap().response.recv(),
        )
        .await
        .unwrap()
        .unwrap()
        .expect("idle detail resume returns new agent_id");
        assert_ne!(new_id_a, "agent-detail-src");

        // 在第一次续派仍在启动/运行窗口内并发再发一个同源续派：要么在 handle_request 回执立即拒绝，
        // 要么 spawn 后立即以 failed 状态拒绝（绝不产生第二次成功的模型执行）。
        let (early_tx, mut early_rx) = mpsc::channel(1);
        handle_request(
            &mut agent,
            &tx,
            AgentRequest::ResumeSubagentFromDetail {
                task_id: "agent-detail-src".into(),
                input: crate::types::UserInput::from(
                    "concurrent second resume while first running",
                ),
                response: early_tx,
            },
        )
        .await;
        let early_result = tokio::time::timeout(Duration::from_secs(5), early_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let Ok(early_id) = early_result {
            // 若 spawn 已返回 ID，该条目必须在限定时间内落定为非 Completed 的拒绝终态，且 partial_result 为空。
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let status_and_reason = {
                        let tasks = config.runtime_subagent_tasks().unwrap();
                        let guard = tasks.lock().await;
                        guard.get(&early_id).map(|t| {
                            (
                                t.status.clone(),
                                t.handoff.as_ref().map(|h| {
                                    (
                                        h.status.as_str(),
                                        h.partial_result.clone(),
                                        h.reason.clone(),
                                    )
                                }),
                            )
                        })
                    };
                    if let Some((Some(_st), Some((hs, partial, _reason)))) = status_and_reason {
                        assert_ne!(
                            hs, "completed",
                            "concurrent resume of running source must not succeed"
                        );
                        assert!(
                            partial.is_empty(),
                            "rejected concurrent resume must not invent partial result"
                        );
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                let tasks = config.runtime_subagent_tasks().unwrap();
                let all: Vec<_> = tasks
                    .try_lock()
                    .map(|g| {
                        g.list()
                            .into_iter()
                            .map(|t| {
                                (
                                    t.task_id,
                                    t.status.clone(),
                                    t.handoff.map(|h| {
                                        (
                                            h.status.as_str(),
                                            h.reason.clone(),
                                            h.partial_result.clone(),
                                        )
                                    }),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                panic!(
                    "early spawned task {:?} did not settle in 10s; all tasks: {:?}",
                    early_id, all
                );
            });
        }

        // 等待第一次续派 A 完成，再从同一来源启动 B（真实场景：第一次结束后再追问）。
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let tasks = config.runtime_subagent_tasks().unwrap();
                let guard = tasks.lock().await;
                if guard.get(&new_id_a).and_then(|t| t.status.clone())
                    == Some(crate::agent::subagent::notification::NotificationStatus::Completed)
                {
                    break;
                }
                drop(guard);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("first detail resume completes before second");

        // B. 同一选择器 R 在主回合忙时进入 deferred；不得在回合结束前声称启动。
        ui.pending_subagent_resume = None;
        ui.is_processing = true;
        ui.is_streaming = true;
        crate::ui::events::input::handle_key_event(
            &mut ui,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('r'),
                crossterm::event::KeyModifiers::NONE,
            ),
            &requests_tx,
            None,
        )
        .await
        .unwrap();
        let request = requests_rx
            .try_recv()
            .expect("busy selector R emits deferred resume");
        let mut deferred = crate::runtime::session::DeferredRuntimeActions::default();
        let context = crate::runtime::session::StreamingRequestContext {
            mcp_control: Some((*config).clone()),
            tx: &tx,
            message_id: 77,
            user_message: "busy main",
            current_model_snapshot: "local-model",
            project_root: None,
            hook_once_ledger: &agent.hook_once_ledger(),
            abort_flag: &agent.abort_handle(),
            steering_queue: &std::sync::Arc::new(crate::agent::messaging::AsyncMessageQueue::new()),
            steering_signal: &std::sync::Arc::new(tokio::sync::Notify::new()),
            message_bus: &agent.runtime_message_bus().unwrap(),
            subagent_tasks: config.runtime_subagent_tasks(),
            model_switch_cell: &agent.model_switch_cell(),
        };
        let resp_rx2 = &mut ui.pending_subagent_resume.as_mut().unwrap().response;
        let outcome = crate::runtime::session::handle_streaming_request(
            &mut deferred,
            Some(request),
            context,
        )
        .await;
        assert_eq!(
            outcome,
            crate::runtime::session::StreamingRequestOutcome::Continue
        );
        assert!(
            resp_rx2.try_recv().is_err(),
            "must not claim resumed before main turn finishes"
        );

        // 主回合结束：apply_deferred_context_actions 消费 deferred 并真实启动新子代理。
        tokio::time::timeout(Duration::from_secs(20), async {
            let shutdown_ack =
                crate::runtime::session::apply_deferred_context_actions(&mut agent, &mut deferred)
                    .await;
            assert!(shutdown_ack.is_none());
            let id = resp_rx2.recv().await.unwrap().unwrap();
            assert_ne!(id, "agent-detail-src");
            // 等两次续派都完成，避免 server 句柄提前 abort 时 panic。
            for expected in [
                "answer from idle detail resume",
                "answer from deferred detail resume",
            ] {
                let mut found = false;
                let mut last_texts = Vec::new();
                for _ in 0..200 {
                    let texts: Vec<String> = {
                        let tasks = config.runtime_subagent_tasks().unwrap();
                        let guard = tasks.lock().await;
                        guard
                            .list()
                            .into_iter()
                            .filter_map(|t| {
                                t.handoff.map(|h| {
                                    format!("{} :: {}", h.status.as_str(), h.partial_result)
                                })
                            })
                            .collect()
                    };
                    last_texts = texts.clone();
                    if texts.iter().any(|t| t.contains(expected)) {
                        found = true;
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                assert!(
                    found,
                    "expected resumed partial result in SubagentTasks handoffs, got: {:?}",
                    last_texts
                );
            }
            agent.shutdown_background_subagents(2000).await;
        })
        .await
        .expect("deferred detail resume and task execution must complete");
        server.await.unwrap();
    }
}

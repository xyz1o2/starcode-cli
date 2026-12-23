use crate::agent::messaging::queue::AsyncMessageQueue;
use crate::agent::messaging::AgentEvent;

/// 一轮运行的完整结果 —— 给 headless 的 `stream-json` 输出用。
///
/// 事件流是**额外**的通道：`entries` 仍然只有最终助手正文（和
/// `process_user_message_with_usage` 一致），而 `events` 带上了工具轨迹、
/// 逐字增量、token 用量、错误分类 —— 这些以前在 `Agent::run` 里被丢掉了。
#[derive(Debug, Clone)]
pub struct AgentRunOutcome {
    /// 最终对话条目（目前只有一条 assistant）。
    pub entries: Vec<ChatEntry>,
    /// 最后一次上报的 token 用量。
    pub usage: Option<crate::types::StarUsage>,
    /// 全部事件，按发生顺序。
    pub events: Vec<AgentEvent>,
}
use crate::agent::Agent;
use crate::core::config::Config;
use crate::core::context_policy::{
    ContextWindowEvidence, ResolvedContextPolicy, RuntimeSettingOutcome,
};
use crate::core::state::{FileSnapshot, ReadFileState};
use crate::llm::client::StarClient;
use crate::runtime::messages::{
    ActiveRuntimeSettings, RequestedRuntimeSettings, RuntimeModelSelection,
    RuntimeSettingsAcknowledgement, RuntimeSettingsMutation, RuntimeSettingsSnapshot,
};
use crate::types::ApprovalMode;
use crate::types::StarToolCall;
use crate::types::{
    ChatEntry, StarMessage, StarUsage, StreamingChunk, StreamingChunkType, ToolResult,
};
use futures::Stream;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use tokio::sync::Notify;

/// 当前会话在下一条逻辑用户回合要冻结的运行时设置。
///
/// 只由 `StarAgent` 持有：长期 `inner` 和每轮新建的 `Agent` 都从这里取一致快照，
/// 所以流式工具循环期间到达的变更绝不会改变已经开始的请求。
#[derive(Clone, Debug)]
pub struct TurnRuntimeSnapshot {
    pub context_policy: ResolvedContextPolicy,
    pub thinking_effort: crate::types::ThinkingEffort,
}

pub struct StarAgent {
    inner: Agent,
    abort_flag: Arc<AtomicBool>,
    client: StarClient,
    approval_mode_lock: Arc<Mutex<ApprovalMode>>,
    fallback_mcp_manager: Option<Arc<crate::core::mcp::MCPManager>>,
    is_mcp_initialized: Arc<AtomicBool>,
    steering_queue: Option<Arc<AsyncMessageQueue<(u64, crate::types::UserInput)>>>,
    steering_signal: Option<Arc<Notify>>,
    /// 最近一次被用户请求的值；即使 provider 将实际容量降级，也不能改写它。
    requested_runtime_settings: RequestedRuntimeSettings,
    /// 当前已经安装到长期 inner agent、可供下一轮使用的确认值。
    active_runtime_settings: ActiveRuntimeSettings,
    /// worker 自己的状态版本号；不依赖 UI revision 的连续性。
    runtime_settings_revision: u64,
    /// 下一条用户回合要复制进 fresh Agent 的不可变设置快照。
    turn_runtime_snapshot: TurnRuntimeSnapshot,
}

impl StarAgent {
    /// 旁路功能（如 StarLens 语义增强）复用的 client 克隆。
    pub fn get_client(&self) -> StarClient {
        self.client.clone()
    }

    /// 运行时服务里的 Agent 间消息 hub 句柄（AgentMail listener 装配用）。
    pub fn agent_hub(&self) -> Option<crate::agent::messaging::SharedAgentRouter> {
        self.inner.config.runtime_agent_hub()
    }

    /// UI 生命周期与每轮内部 Agent 共用同一份 hook 会话账本。
    pub(crate) fn hook_root(&self) -> Option<std::path::PathBuf> {
        self.inner.config.session_hook_root().ok()
    }

    pub(crate) fn hook_once_ledger(&self) -> crate::core::hooks::runner::OnceLedger {
        self.inner.config.hook_once_ledger.clone()
    }

    /// 后台子代理的共享任务注册表，供运行时控制请求定向取消任务。
    pub(crate) fn runtime_subagent_tasks(
        &self,
    ) -> Option<crate::agent::subagent::tasks::SharedSubagentTasks> {
        self.inner.config.runtime_subagent_tasks()
    }

    /// 直接投递完整用户输入；成功仅表示入队，不启动或中断主代理回合。
    pub async fn send_subagent_input(
        &self,
        task_id: &str,
        message_id: u64,
        input: crate::types::UserInput,
    ) -> Result<(), String> {
        let tasks = self
            .runtime_subagent_tasks()
            .ok_or_else(|| "Background task registry unavailable".to_owned())?;
        let result = tasks.lock().await.send_input(task_id, message_id, input);
        result
    }

    /// 从已结束执行的原生快照恢复；返回新的执行 ID，旧 ID 始终保持关闭。
    pub async fn resume_background_subagent(
        &self,
        task_id: &str,
        input: crate::types::UserInput,
        description: String,
    ) -> Result<crate::agent::subagent::runner::AsyncLaunchResult, String> {
        if input.text.trim().is_empty() && input.images.is_empty() {
            return Err("Subagent input cannot be empty".into());
        }
        let config = self.inner.config.clone();
        let queue = config
            .runtime_notification_queue()
            .ok_or_else(|| "Subagent resume requires a runtime notification queue".to_owned())?;
        if let Some(tasks) = config.runtime_subagent_tasks() {
            if tasks
                .lock()
                .await
                .get(task_id)
                .is_some_and(|task| task.status.is_none())
            {
                return Err("Cannot resume a running agent".into());
            }
        }
        let runner = Arc::new(crate::agent::subagent::runner::StarAgentRunner::new(
            self.client.clone(),
            config.clone(),
        ));
        let mut options = crate::core::agents::AgentToolFullInput {
            prompt: input.text.clone(),
            description: description.clone(),
            resume: Some(task_id.to_owned()),
            background: Some(true),
            parent_depth: config.recursion_depth,
            subagent_type: None,
            name: None,
            model: None,
            effort: None,
            isolation: None,
            max_rounds: None,
        };
        runner
            .resolve_resume_type(&mut options)
            .await
            .map_err(|error| error.to_string())?;
        crate::agent::skills::custom::apply_definition_defaults(
            &mut options,
            &runner.project_root(),
        )?;
        if options.effort.is_none() {
            options.effort = Some(self.turn_runtime_snapshot.thinking_effort.clone());
        }
        let crate::agent::subagent::router::AgentRoute::AsyncAgent { mut request, .. } =
            crate::agent::subagent::router::route_agent_call(&options, false, false)
        else {
            return Err("Subagent resume did not resolve to a background execution".into());
        };
        request.parent_tools = config.core_tools().map(<[String]>::to_vec);
        let request = request.with_user_input(input);
        let label = request.subagent_type.user_facing_name().to_owned();
        Ok(
            crate::agent::subagent::runner::AsyncSubagentRunner::new(runner, queue)
                .spawn_background(request, None, description, label)
                .await,
        )
    }

    /// 请求停止单个后台任务，不影响 lead agent 的当前回合。
    ///
    /// Bash 后台任务与子代理共用控制入口，但走各自的注册表；两者都只发停止请求，
    /// 终态仍由后续通知发布。
    pub(crate) async fn request_stop_background_agent(
        &self,
        task_id: &str,
    ) -> Result<bool, String> {
        let config = &self.inner.config;
        if let Some(rest) = task_id.strip_prefix("mcp:") {
            let Some((server, id_text)) = rest.rsplit_once(':') else {
                return Err(format!("Invalid MCP task id: {task_id}"));
            };
            let Ok(id) = id_text.parse::<crate::core::mcp::request::RequestId>() else {
                return Err(format!("Invalid MCP request id: {task_id}"));
            };
            let Some(manager) = config.runtime_mcp_manager() else {
                return Err("MCP manager unavailable".to_string());
            };
            let outcome = manager.cancel_request(server, id).await;
            if let Some(requests) = config.runtime_mcp_requests() {
                requests
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(task_id);
            }
            return Ok(matches!(
                outcome,
                crate::core::mcp::request::CancelOutcome::Sent { .. }
            ));
        }
        if crate::core::tools::bash_tasks::is_bash_task_id(task_id) {
            let owner = config.run_identity(task_id, None);
            return crate::core::tools::bash_tasks::request_stop_bash_task(task_id, &owner).await;
        }
        let tasks = self
            .runtime_subagent_tasks()
            .ok_or_else(|| "Background task registry unavailable".to_string())?;
        let result = tasks.lock().await.request_stop(task_id);
        result
    }

    /// `/subtask`：fork 当前会话并放到后台执行。
    ///
    /// 与普通 AgentTool 后台任务的区别是父会话的 `StarMessage` 会被完整
    /// 安装到子代理，而不是把历史截断成一段 prompt。子代理使用同一份
    /// client/provider 与运行时通知队列，因此结果会通过现有的
    /// `<task-notification>` 通道回到下一轮对话，UI 也能收到 AgentTaskUpdate。
    pub async fn spawn_forked_background_subtask(
        &self,
        task: String,
        description: String,
    ) -> Result<crate::agent::subagent::runner::AsyncLaunchResult, String> {
        let config = self.inner.config.clone();
        let notification_queue = config.runtime_notification_queue().ok_or_else(|| {
            "Subtask requires an initialized runtime notification queue.".to_string()
        })?;

        let (messages, pending_context) = self.session_context_snapshot();
        let request = crate::core::agents::SubAgentRequest::new(task)
            .with_parent_context(messages, pending_context)
            .with_effort(self.turn_runtime_snapshot.thinking_effort.clone());
        let runner = Arc::new(crate::agent::subagent::runner::StarAgentRunner::new(
            self.client.clone(),
            config,
        ));
        let async_runner =
            crate::agent::subagent::runner::AsyncSubagentRunner::new(runner, notification_queue);

        Ok(async_runner
            .spawn_background(request, None, description, "Fork".to_string())
            .await)
    }

    fn initial_approval_mode(config: &Config) -> ApprovalMode {
        config.approval_mode().clone().into()
    }

    /// 当前生效的审批模式。
    ///
    /// 存在的理由：`runtime_message_bus()` 返回 None 时的兜底构造要重新建一个
    /// `PolicyEngine`，而 `PolicyEngineConfig::default()` 只会给出 `Default` ——
    /// 用户选了 bypassPermissions/plan，runtime 一缺席确认判断就悄悄退回逐次询问。
    pub fn approval_mode(&self) -> ApprovalMode {
        self.approval_mode_lock
            .lock()
            .map(|m| m.clone())
            .unwrap_or(ApprovalMode::Default)
    }

    /// 把 session 侧的 `ApprovalMode` 转成 `PolicyEngine` 侧的那个。
    ///
    /// 两个枚举是分开的（session 要给 UI 显示，policy 要给规则引擎），转换只在这里
    /// 做一次，避免三个兜底构造点各写一遍 match。
    pub fn policy_approval_mode(&self) -> crate::core::policy::ApprovalMode {
        self.approval_mode().into()
    }

    /// auto 档位分类器的统计快照。
    ///
    /// PolicyEngine 活在 MessageBus 里，所以要走它才拿得到计数器。
    /// 没有总线时返回 `None` —— 调用方据此显示"不可用"，而不是显示全零
    /// （全零会被误读成"分类了一次都没有"，而真实情况是根本没接线）。
    pub async fn policy_auto_classifier_stats(
        &self,
    ) -> Option<crate::core::auto_mode::service::ClassifierStats> {
        let bus = self.runtime_message_bus()?;
        Some(bus.auto_classifier_stats().await)
    }

    /// 子代理能到达的最大深度。
    ///
    /// 与 `agent::subagent::runner::MAX_SUBAGENT_DEPTH` 同值 —— 派生处
    /// （runner）与构造处（这里）必须同一条线，否则超限会被包装成
    /// `InitializationFailed` 而不是 `RecursionLimitExceeded`。
    const MAX_RECURSION_DEPTH: usize = crate::agent::subagent::runner::MAX_SUBAGENT_DEPTH;

    pub async fn new(
        api_key: &str,
        model: Option<String>,
        base_url: impl Into<Option<String>>,
        max_subagent_rounds: Option<u32>,
        is_openai_compatible: Option<bool>,
        config: Option<Arc<Config>>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Self::new_with_provider(
            api_key,
            model,
            base_url,
            max_subagent_rounds,
            is_openai_compatible,
            config,
            None,
        )
        .await
    }

    /// 同 [`Self::new`]，但调用方知道当前生效的 provider id。
    ///
    /// # 为什么必须把 provider id 一路带进 client
    ///
    /// `StarClient::new(.., provider_id = None)` 不是"缺省"，而是**主动关掉**了三件事
    /// （见 `llm/client.rs`）：
    ///
    /// 1. `infer_provider` 的聚合网关短路（`is_aggregator_provider(pid)`）要靠
    ///    provider_id。缺了它，OpenRouter 上的 `deepseek-…` 会按模型名关键字命中
    ///    `LlmProvider::DeepSeek` 分支，请求走错协议/端点。
    /// 2. `provider_env_id` 靠 provider_id 定位该家的 key 环境变量。缺了它会退回
    ///    `DEEPSEEK_API_KEY` / `OPENAI_API_KEY` 等**别家**的变量，而
    ///    `resolve_runtime_api_key_with_source` 里环境变量优先级高于用户在
    ///    `/provider` 里存下的 key —— 表现为"配置换了却仍然 401/403"。
    /// 3. `current_runtime_model_selection()` 报出来的 provider 是 `None`，UI 的
    ///    Settings 面板于是把 Provider 显示成 `Not set`，而 Model 却有值。
    ///
    /// 调用方应当传自己那份 client 的 `provider_id`（子 agent/skills 直接继承父
    /// client 的），只有真正无从得知时才传 `None`。
    pub async fn new_with_provider(
        api_key: &str,
        model: Option<String>,
        base_url: impl Into<Option<String>>,
        max_subagent_rounds: Option<u32>,
        is_openai_compatible: Option<bool>,
        config: Option<Arc<Config>>,
        provider_id: Option<String>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let config = config.ok_or_else(|| "Config not initialized".to_string())?;

        if config.recursion_depth >= Self::MAX_RECURSION_DEPTH {
            return Err(format!(
                "Maximum recursion depth reached ({}). Cannot create nested agent.",
                Self::MAX_RECURSION_DEPTH
            )
            .into());
        }

        // AgentTool 的 max_rounds 参数在此生效：覆盖该 agent 的循环轮次上限。
        // 之前这个参数被忽略，导致子 Agent 永远跑主会话的 max_session_turns。
        let config = match max_subagent_rounds {
            Some(rounds) if rounds > 0 => {
                let mut cloned = (*config).clone();
                cloned.set_max_session_turns(rounds as i32);
                Arc::new(cloned)
            }
            _ => config,
        };

        let client = StarClient::new(
            api_key,
            model,
            base_url.into(),
            is_openai_compatible,
            provider_id.and_then(|id| {
                let trimmed = id.trim().to_string();
                (!trimmed.is_empty()).then_some(trimmed)
            }),
        );
        let initial_mode = Self::initial_approval_mode(config.as_ref());
        let abort_flag = Arc::new(AtomicBool::new(false));

        let initial_context_policy = ResolvedContextPolicy::from_evidence(
            config.configured_context_window_selection(),
            Self::context_window_evidence_for(&client, None),
        );
        let initial_model = RuntimeModelSelection {
            model: client.model.clone(),
            provider_id: client.provider_id.clone(),
        };
        let initial_thinking_effort = crate::llm::thinking::current_effort();
        let requested_runtime_settings = RequestedRuntimeSettings {
            model: initial_model.clone(),
            context_window: initial_context_policy.selection,
            thinking_effort: initial_thinking_effort.clone(),
        };
        let active_runtime_settings = ActiveRuntimeSettings {
            model: initial_model,
            context_policy: initial_context_policy.clone(),
            thinking_effort: initial_thinking_effort.clone(),
        };
        let turn_runtime_snapshot = TurnRuntimeSnapshot {
            context_policy: initial_context_policy.clone(),
            thinking_effort: initial_thinking_effort,
        };

        crate::utils::logging::append_agent_log_line("[INIT] Creating Agent::new...");
        let mut inner = Agent::new(client.clone(), config);
        inner.apply_runtime_snapshot(
            initial_context_policy,
            turn_runtime_snapshot.thinking_effort.clone(),
        );
        crate::utils::logging::append_agent_log_line("[INIT] Agent::new completed");

        inner.set_abort_flag(abort_flag.clone());
        inner.set_approval_mode(initial_mode.clone());

        // refresh_plugin_tools 延迟到首次使用时调用（在 lazy_init 中）
        crate::utils::logging::append_agent_log_line(
            "[INIT] StarAgent::new completed (plugin tools deferred)",
        );

        Ok(Self {
            inner,
            abort_flag,
            client,
            approval_mode_lock: Arc::new(Mutex::new(initial_mode.clone())),
            fallback_mcp_manager: None,
            is_mcp_initialized: Arc::new(AtomicBool::new(false)),
            steering_queue: None,
            steering_signal: None,
            requested_runtime_settings,
            active_runtime_settings,
            runtime_settings_revision: 0,
            turn_runtime_snapshot,
        })
    }

    fn context_window_evidence_for(
        client: &StarClient,
        configured_default: Option<u32>,
    ) -> ContextWindowEvidence {
        let provider_id = client.provider_id.as_deref();
        let model = client.get_current_model();
        ContextWindowEvidence {
            provider_capability: crate::agent::model_catalog::get_cached_context_window(
                provider_id,
                model,
            ),
            known_model_capability: None,
            environment_default: std::env::var("STAR_CONTEXT_WINDOW")
                .ok()
                .and_then(|value| crate::core::context_policy::parse_context_window(&value).ok()),
            configured_default,
            provider_safe_cap: crate::agent::model_catalog::get_provider_safe_context_cap(
                provider_id,
                model,
            ),
        }
    }

    fn current_runtime_model_selection(&self) -> RuntimeModelSelection {
        RuntimeModelSelection {
            model: self.client.model.clone(),
            provider_id: self.client.provider_id.clone(),
        }
    }

    fn runtime_settings_snapshot(&self) -> RuntimeSettingsSnapshot {
        RuntimeSettingsSnapshot {
            runtime_revision: self.runtime_settings_revision,
            requested: self.requested_runtime_settings.clone(),
            active: self.active_runtime_settings.clone(),
        }
    }

    /// 返回当前 session 的完整初始快照，使 UI 不必根据配置、环境或模型名自行推断。
    pub fn initial_runtime_settings_acknowledgement(&self) -> RuntimeSettingsAcknowledgement {
        RuntimeSettingsAcknowledgement {
            ui_revision: RuntimeSettingsMutation::LEGACY_UI_REVISION,
            outcome: self.active_runtime_settings.context_policy.outcome,
            snapshot: self.runtime_settings_snapshot(),
            reason: self.active_runtime_settings.context_policy.reason.clone(),
        }
    }

    /// 为已被后续排队 mutation 完全覆盖的 UI 请求构造终态确认。
    /// 它只报告当前 worker 状态，不能改变下一轮将使用的设置或版本号。
    pub(crate) fn superseded_runtime_settings_acknowledgement(
        &self,
        ui_revision: u64,
    ) -> RuntimeSettingsAcknowledgement {
        RuntimeSettingsAcknowledgement {
            ui_revision,
            outcome: RuntimeSettingOutcome::Superseded,
            snapshot: self.runtime_settings_snapshot(),
            reason: Some("Superseded by later queued runtime settings updates.".to_string()),
        }
    }

    /// 将一条 UI revision 变更原子地安装到下一条逻辑用户回合。
    ///
    /// 当前回合已经持有独立的 fresh Agent，因此此方法只改变长寿命 inner 和
    /// `turn_runtime_snapshot`；不会中途影响正在执行的模型或工具请求。
    pub async fn apply_runtime_settings(
        &mut self,
        mutation: RuntimeSettingsMutation,
    ) -> RuntimeSettingsAcknowledgement {
        let acknowledgement = self.apply_runtime_settings_inner(mutation).await;
        // 结果一定要进日志。
        //
        // 之前每条拒绝/失败路径都只把 `reason` 塞进 acknowledgement —— 那个字段
        // 最终只渲染到状态栏那一行，而且会被下一次设置覆盖。日志里一个字都没有，
        // 于是"模型切不动"这件事在 worker 侧**完全不可观测**：只能看到
        // `[Worker] Received control request: Discriminant(4)`，看不到它到底成功
        // 了、被拒了、还是失败了，更看不到原因。排查一个"切不动"只能靠猜。
        crate::utils::logging::append_debug_log_line(&format!(
            "[RuntimeSettings] rev={} outcome={:?} reason={:?} active_model={} active_provider={:?}",
            acknowledgement.ui_revision,
            acknowledgement.outcome,
            acknowledgement.reason,
            acknowledgement.snapshot.active.model.model,
            acknowledgement.snapshot.active.model.provider_id,
        ));
        acknowledgement
    }

    async fn apply_runtime_settings_inner(
        &mut self,
        mutation: RuntimeSettingsMutation,
    ) -> RuntimeSettingsAcknowledgement {
        if !mutation.has_changes() {
            return RuntimeSettingsAcknowledgement {
                ui_revision: mutation.ui_revision,
                outcome: RuntimeSettingOutcome::Rejected,
                snapshot: self.runtime_settings_snapshot(),
                reason: Some("Runtime settings update contained no changes.".to_string()),
            };
        }
        if matches!(mutation.context_window, Some(selection) if !selection.is_valid()) {
            return RuntimeSettingsAcknowledgement {
                ui_revision: mutation.ui_revision,
                outcome: RuntimeSettingOutcome::Rejected,
                snapshot: self.runtime_settings_snapshot(),
                reason: Some("Context window size must be greater than zero.".to_string()),
            };
        }

        let prior_requested = self.requested_runtime_settings.clone();
        let mut requested = prior_requested.clone();
        if let Some(model) = mutation.model.clone() {
            requested.model = model;
        }
        if let Some(context_window) = mutation.context_window {
            requested.context_window = context_window;
        }
        if let Some(thinking_effort) = mutation.thinking_effort.clone() {
            requested.thinking_effort = thinking_effort;
        }

        if let Some(model) = mutation.model.as_ref() {
            if let Err(reason) = self
                .apply_model_selection(&model.model, model.provider_id.as_deref())
                .await
            {
                return RuntimeSettingsAcknowledgement {
                    ui_revision: mutation.ui_revision,
                    outcome: RuntimeSettingOutcome::Failed,
                    snapshot: self.runtime_settings_snapshot(),
                    reason: Some(reason),
                };
            }
        }

        let policy = ResolvedContextPolicy::from_evidence(
            requested.context_window,
            Self::context_window_evidence_for(
                &self.client,
                self.inner
                    .config
                    .configured_context_window_selection()
                    .as_fixed(),
            ),
        );
        let active_model = self.current_runtime_model_selection();
        self.inner
            .apply_runtime_snapshot(policy.clone(), requested.thinking_effort.clone());

        self.requested_runtime_settings = requested;
        self.active_runtime_settings = ActiveRuntimeSettings {
            model: active_model,
            context_policy: policy.clone(),
            thinking_effort: self.requested_runtime_settings.thinking_effort.clone(),
        };
        self.turn_runtime_snapshot = TurnRuntimeSnapshot {
            context_policy: policy.clone(),
            thinking_effort: self.requested_runtime_settings.thinking_effort.clone(),
        };
        self.runtime_settings_revision = self.runtime_settings_revision.saturating_add(1);

        RuntimeSettingsAcknowledgement {
            ui_revision: mutation.ui_revision,
            outcome: policy.outcome,
            snapshot: self.runtime_settings_snapshot(),
            reason: policy.reason,
        }
    }

    pub fn turn_runtime_snapshot(&self) -> TurnRuntimeSnapshot {
        self.turn_runtime_snapshot.clone()
    }

    pub(crate) fn set_turn_thinking_effort(&mut self, effort: crate::types::ThinkingEffort) {
        self.inner.thinking_effort = effort.clone();
        self.inner
            .tool_executor
            .set_agent_parent_thinking_effort(effort.clone());
        self.requested_runtime_settings.thinking_effort = effort.clone();
        self.active_runtime_settings.thinking_effort = effort.clone();
        self.turn_runtime_snapshot.thinking_effort = effort;
    }

    /// 解析并验证一个模型/provider 选择，然后同步长期 Agent 与外层 client。
    /// 不能把未知 provider 静默降级为当前 provider，否则 acknowledgement 会谎报
    /// 完整模型切换已经生效。
    async fn apply_model_selection(
        &mut self,
        model: &str,
        provider_id: Option<&str>,
    ) -> Result<(), String> {
        if model.trim().is_empty() {
            return Err("Model name cannot be empty.".to_string());
        }

        if let Some(provider_id) = provider_id {
            let store = crate::core::config::provider_store::ProviderStore::new();
            let config = store.load().await.map_err(|error| {
                format!(
                    "Could not load provider '{}' configuration: {}",
                    provider_id, error
                )
            })?;
            let configured = config
                .providers
                .keys()
                .any(|id| id.eq_ignore_ascii_case(provider_id));
            let built_in =
                crate::core::config::providers::get_provider_by_id(provider_id).is_some();
            if !configured && !built_in {
                return Err(format!("Provider '{}' is not configured.", provider_id));
            }

            // 空密钥：**不拦下切换**，只降级并说清楚。
            //
            // 这里曾经想直接 `Err` 拒掉（这样至少能立刻解释失败），但那是错的：
            // key 完全可能来自环境变量、别的进程、或者用户马上就要补上的操作，
            // 硬拒会把一次本来合法的切换变成"切不动"。免鉴权的本地 provider
            // （Ollama / LM Studio）由 `provider_has_usable_credentials` 放行。
            //
            // 真正的浪费在**扇出**那一步（白等一个注定 401 的 3 秒超时），那边已经
            // 跳过了。这里只留一条日志：切换本身照常生效。
            //
            // 刻意**不**把 outcome 降级 —— `Degraded` 在 UI 上是"已应用 · 上下文被
            // 削减"，拿它表达"没密钥"会显示成一句风马牛不相不相干的话；而硬拒
            // 又会把一次本来合法的切换变成"切不动"。可见性交给 Provider 菜单上
            // 那枚常驻的"未配置密钥"标记，它比一次性的状态栏提示更管用。
            let settings = config.providers.iter().find_map(|(id, settings)| {
                id.eq_ignore_ascii_case(provider_id).then_some(settings)
            });
            if !crate::core::config::providers::provider_has_usable_credentials(
                provider_id,
                settings,
            ) {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[SetModel] WARNING: provider '{}' has no usable credentials; switching \
                     anyway, but requests will fail until a key is configured",
                    provider_id
                ));
            }
        }

        // `provider_id: None` 的语义是"沿用当前 provider"，不是"provider 变成 None"：
        // `set_model_with_provider` 的 else 分支只调 `set_model`，而 `StarClient::set_model`
        // 不动 `provider_id`。所以期望值必须取调用前的 provider，否则一次已经真正生效的
        // 切换会仅仅因为 client 上还留着上一个 provider 而被判成 did-not-activate，
        // UI 于是显示 "Runtime settings not applied"，模型其实已经换了。
        let expected_provider = provider_id
            .map(|id| id.to_string())
            .or_else(|| self.client.provider_id.clone());

        self.set_model_with_provider(model, provider_id).await;
        let active = self.current_runtime_model_selection();
        if active.model != model || active.provider_id != expected_provider {
            return Err(format!(
                "Provider/model transition did not activate '{}'.",
                model
            ));
        }
        self.warm_model_capabilities().await;
        Ok(())
    }

    /// 模型切换生效后预热能力缓存。
    ///
    /// `/models` 声明的上下文窗口与 max_output_tokens 是状态栏、压缩策略和
    /// 请求构造（Anthropic 显式 max_tokens）的输入，而这些消费方读的是
    /// `model_catalog` 的缓存键 —— 不预热的话，切换后的第一轮请求全部按
    /// 兜底值发，直到用户恰好打开过模型面板才被填上。预热失败只降级：
    /// 拉不到列表就返回，缺声明值走 env / 硬编码兜底，不许把切换本身判失败。
    async fn warm_model_capabilities(&self) {
        match crate::agent::model_list::list_models_with_mode(&self.client, false).await {
            Ok(result) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[SetModel] capability cache warmed: {} models (age {:?})",
                    result.models.len(),
                    result
                        .cache_age_secs
                        .map(std::time::Duration::from_secs)
                        .map(|d| format!("{d:?}"))
                        .unwrap_or_else(|| "fresh".to_string()),
                ));
            }
            Err(e) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[SetModel] capability cache warm skipped: {e}"
                ));
            }
        }
    }

    /// 为兼容旧调用点立即应用模型选择；新的 UI 路径应使用
    /// `apply_runtime_settings`，以便得到 revision acknowledgement。
    pub async fn set_model(&mut self, model: &str) {
        self.inner.set_model(model);
        self.client = self.inner.get_client();
    }

    /// 解析并安装一次模型选择。
    ///
    /// 解析规则只有一份（`agent::model_switch::resolve`）—— 运行中切模型走的是
    /// 同一套，两条路径给出的 base_url / key 必须一致，否则"运行中切过去"和
    /// "轮末切过去"会落在不同的 provider 上。
    pub async fn set_model_with_provider(&mut self, model: &str, provider_id: Option<&str>) {
        let resolved =
            match crate::agent::model_switch::resolve(model, provider_id, &self.client).await {
                Ok(resolved) => resolved,
                Err(reason) => {
                    // 到这里说明 provider 既没有配置也没有内建元数据 —— 上游的
                    // `apply_model_selection` 已经拒过这种 provider，这里只改模型名。
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[SetModel] {}; setting model '{}' WITHOUT switching provider",
                        reason, model
                    ));
                    self.inner.set_model(model);
                    self.client = self.inner.get_client();
                    return;
                }
            };

        crate::utils::logging::append_debug_log_line(&format!(
            "[SetModel] Switching to model={}, provider={:?}, base_url={}",
            resolved.model, resolved.provider_id, resolved.base_url
        ));

        if resolved.switch_provider {
            self.inner.switch_provider(
                &resolved.model,
                &resolved.base_url,
                &resolved.api_key,
                resolved.is_openai_compatible,
                resolved.provider_id.clone(),
            );
        } else {
            self.inner.set_model(&resolved.model);
        }
        self.client = self.inner.get_client();
    }

    pub async fn process_user_message(
        &mut self,
        prompt: &str,
    ) -> Result<Vec<ChatEntry>, Box<dyn std::error::Error + Send + Sync>> {
        self.process_user_message_with_usage(prompt)
            .await
            .map(|(entries, _)| entries)
    }

    /// 非流式调用也保留最新一次真实 provider 的用量，供 headless 会话快照使用。
    pub async fn process_user_message_with_usage(
        &mut self,
        prompt: &str,
    ) -> Result<(Vec<ChatEntry>, Option<StarUsage>), Box<dyn std::error::Error + Send + Sync>> {
        let (text, usage) = self.inner.run(prompt).await?;
        Ok((vec![ChatEntry::assistant(text)], usage))
    }

    /// 跑一轮并把**全部事件**带回来 —— headless 的 `--output-format stream-json`
    /// 用它把 agent 的完整过程（工具轨迹、逐字增量、token 用量、错误）吐给外部
    /// harness。
    ///
    /// 返回的 `ChatEntry` 仍然只有最终助手正文（和 `process_user_message_with_usage`
    /// 一致），事件流是额外的通道 —— 两者不互相取代。
    pub async fn process_user_message_collecting_events(
        &mut self,
        prompt: &str,
    ) -> Result<AgentRunOutcome, Box<dyn std::error::Error + Send + Sync>> {
        let outcome = self.inner.run_collecting_events(prompt).await?;
        Ok(AgentRunOutcome {
            entries: vec![ChatEntry::assistant(outcome.final_response.clone())],
            usage: outcome.usage.clone(),
            events: outcome.events,
        })
    }

    /// 跑一轮并把**事件流**交给调用方 —— headless 的 `--output-format stream-json`
    /// 用它边跑边输出，而不是等整轮跑完再一次性吐。
    ///
    /// # 为什么不用 [`Self::process_user_message_stream`]（合并流）
    ///
    /// 那个把 Branch A（`AgentEvent`）和 Branch B（`StreamingChunk` 直接流）
    /// 用 `select()` 合并。`select()` 要等**两个分支都结束**才返回，而
    /// Branch B 的接收端只有在所有 sender 被 drop 时才结束。`run_stream` 现在
    /// 会在回合结束时释放 sender；headless 不需要 UI 的 direct channel，
    /// 因此直接走 Branch A 更简单，也不会与 UI sink 争用。
    ///
    /// 缺的那部分（实时文本 / 思考增量）由
    /// `agent_llm.rs` 在**没有 UI 通道时**补发 `AgentEvent::TextDelta` /
    /// `ReasoningDelta` 补上 —— 事件流因此是完整的。
    pub fn process_user_message_streaming<'a>(
        &'a mut self,
        prompt: &'a str,
    ) -> crate::agent::messaging::events::AgentEventStream<'a> {
        self.inner.run_stream(prompt.to_string())
    }

    pub async fn execute_tool(
        &mut self,
        tool_call: &StarToolCall,
    ) -> Result<ToolResult, Box<dyn std::error::Error + Send + Sync>> {
        let results = self.inner.execute_tool_calls(vec![tool_call.clone()]).await;
        Ok(results.into_iter().next().unwrap_or(ToolResult {
            success: false,
            output: None,
            error: Some("tool executor returned no result".to_string()),
            data: None,
            llm_content: None,
        }))
    }

    pub fn append_tool_result_message(
        &mut self,
        tool_call: &StarToolCall,
        tool_result: &ToolResult,
    ) {
        self.inner
            .append_external_tool_result(tool_call, tool_result);
    }

    pub async fn compress_context(
        &mut self,
        instructions: Option<&str>,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.compress_context_with_stats(instructions).await?.0)
    }

    /// 与 [`Self::compress_context`] 走同一条压缩路径，但额外返回 `auto_compact`
    /// trace payload（没有真正压缩时为 `None`）。
    ///
    /// 手动 `/compact` 此前只回一行文本，UI 既不弹 toast 也不写
    /// 压缩摘要行，用户看到那行字之后什么都没发生。这里把压缩前后的 token 与
    /// 实际策略交给运行时发 trace，复用自动压缩那套可见反馈。
    pub async fn compress_context_with_stats(
        &mut self,
        instructions: Option<&str>,
    ) -> Result<(String, Option<serde_json::Value>), Box<dyn std::error::Error + Send + Sync>> {
        let result = self
            .inner
            .force_compress_session_messages(instructions)
            .await?;
        if result.messages.is_empty() {
            return Ok((
                "Session context is empty; no compression needed.".to_string(),
                None,
            ));
        }
        if result.decision == "force_skipped_ineffective" {
            return Ok((crate::core::i18n::t1("agent.compact.no_savings"), None));
        }
        if !result.was_compacted {
            return Ok((
                format!(
                    "No compression needed: current context is about {} tokens.",
                    result.new_token_count
                ),
                None,
            ));
        }
        let payload = Self::compression_trace_payload(
            result.original_token_count,
            result.new_token_count,
            result.decision,
        );
        Ok((
            format!(
                "Context compressed: tokens {} -> {}, message count {}.",
                result.original_token_count,
                result.new_token_count,
                result.messages.len()
            ),
            payload,
        ))
    }

    /// 压缩完成事件的 payload；字段与自动压缩路径保持一致，UI 的
    /// `auto_compact` 分支据此弹 toast 并把摘要行写进聊天历史。
    fn compression_trace_payload(
        tokens_before: usize,
        tokens_after: usize,
        strategy: &str,
    ) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "on": true,
            "tokens_before": tokens_before,
            "tokens_after": tokens_after,
            "strategy": strategy,
        }))
    }

    /// /summary、/recap、/btw：对当前会话消息做一次旁路 LLM 生成（对标 Claude Code
    /// 手动 Session Memory 提取与 away-summary）。
    /// 不修改 session_messages —— 结果仅回显给用户。
    pub async fn generate_note(
        &mut self,
        kind: crate::runtime::messages::NoteKind,
        question: Option<String>,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        use crate::runtime::messages::NoteKind;

        let messages = &self.inner.session_messages;
        // 只统计有实际内容的 user/assistant 消息
        let has_content = messages.iter().any(|m| {
            (m.role == "user" || m.role == "assistant")
                && m.content
                    .as_deref()
                    .map(|c| !c.trim().is_empty())
                    .unwrap_or(false)
        });
        // /btw 是独立提问，空会话也应该能回答
        if !has_content && kind != NoteKind::Aside {
            return Err("Nothing to summarize yet — send a message first.".into());
        }

        // 压缩 transcript：跳过空内容与超长 tool 输出
        let mut transcript = String::new();
        for msg in messages {
            let role = msg.role.as_str();
            if role != "user" && role != "assistant" && role != "tool" {
                continue;
            }
            let content = msg.content.as_deref().unwrap_or("[tool calls]").trim();
            if content.is_empty() {
                continue;
            }
            let safe_end = content
                .char_indices()
                .nth(2000)
                .map(|(i, _)| i)
                .unwrap_or(content.len());
            let body = if safe_end < content.len() {
                format!("{}…[truncated]", &content[..safe_end])
            } else {
                content.to_string()
            };
            transcript.push_str(&format!("{}: {}\n", role, body));
        }

        let prompt = match kind {
            NoteKind::Summary => format!(
                "Summarize the conversation below for the user.\n\
                 Cover: (1) the user's goal, (2) key decisions made, (3) work completed \
                 (files changed, commands run), (4) current state and any pending next steps.\n\
                 Be factual and concise. Use short markdown sections or bullets. \
                 Write in the same language as the conversation.\n\n\
                 ## Conversation:\n{}",
                transcript
            ),
            NoteKind::Recap => format!(
                "Produce a ONE-sentence recap (max 40 words, plain text, no markdown) \
                 of the conversation below: what the user is trying to accomplish, \
                 what just happened, and what happens next. \
                 Write in the same language as the conversation.\n\n\
                 ## Conversation:\n{}",
                transcript
            ),
            NoteKind::Aside => {
                let q = question.unwrap_or_default();
                if transcript.trim().is_empty() {
                    format!(
                        "Answer the following question directly and concisely. \
                         Write in the same language as the question.\n\n\
                         ## Question:\n{}",
                        q
                    )
                } else {
                    format!(
                        "Answer the user's side question directly and concisely. It is a detour \
                         from the ongoing work — do not restart or continue that work, and do not \
                         propose changes to it unless the question asks for them. The conversation \
                         is background only; use it just to resolve references in the question. \
                         Write in the same language as the question.\n\n\
                         ## Question:\n{}\n\n## Conversation (background):\n{}",
                        q, transcript
                    )
                }
            }
        };

        self.client.chat_completion_simple(&prompt).await
    }

    pub async fn list_checkpoints(
        &mut self,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        // New file-history API: return snapshot ids (newest last).
        // Legacy list_checkpoints() walked tmp/checkpoints/*.json which was
        // never populated (create_checkpoint had 0 callers).
        Ok(crate::utils::checkpoint_manager::list_snapshots(None)
            .await?
            .into_iter()
            .map(|s| s.snapshot_id)
            .collect())
    }

    pub async fn restore_checkpoint(
        &mut self,
        id: &str,
    ) -> Result<(Vec<ChatEntry>, String), Box<dyn std::error::Error + Send + Sync>> {
        // New file-history API: rewind to snapshot by id.
        // The new API is file-only (does not restore chat history), so we
        // return an empty chat_history to signal "no chat restore" — callers
        // that relied on chat_history restore (e.g. /undo via runtime channel)
        // will see an empty history and not overwrite the current one.
        let changed = crate::utils::checkpoint_manager::rewind(id, None).await?;
        let summary = if changed.is_empty() {
            format!(
                "Snapshot `{}` restored. No files changed (already at this state).",
                id
            )
        } else {
            format!(
                "Snapshot `{}` restored. Restored {} file(s):\n{}",
                id,
                changed.len(),
                changed.join("\n")
            )
        };
        Ok((Vec::new(), summary))
    }

    pub async fn list_models(&self) -> Result<Vec<crate::types::ModelInfo>, String> {
        // Use the full model list implementation that fetches from API
        crate::agent::model_list::list_models(&self.client).await
    }

    /// 带来源信息的模型列表。`force = true` 时跳过缓存并扇出到所有已配置
    /// provider（面板里的显式刷新）；否则走缓存优先的便宜路径。
    pub async fn list_models_cached(
        &self,
        force: bool,
    ) -> Result<crate::agent::model_list::ModelListResult, String> {
        crate::agent::model_list::list_models_with_mode(&self.client, force).await
    }

    /// Expose the runtime GlobalState so external callers (e.g. the streaming
    /// session worker) can set `current_message_id` for file-history
    /// checkpoint association before tool execution begins.
    pub fn runtime_global_state(&self) -> Option<Arc<crate::core::state::GlobalState>> {
        self.inner.runtime_global_state()
    }

    pub fn abort(&self) {
        crate::agent::abort::abort(&self.abort_flag);
    }

    /// 后台任务控制与内部执行循环使用同一标志，避免两层中断状态分离。
    pub(crate) fn bind_abort_handle(&mut self, flag: Arc<AtomicBool>) {
        self.abort_flag = flag.clone();
        self.inner.set_abort_flag(flag);
    }

    pub fn abort_handle(&self) -> Arc<AtomicBool> {
        self.abort_flag.clone()
    }

    pub fn reset_abort(&self) {
        crate::agent::abort::reset_abort(&self.abort_flag);
    }

    /// 运行时消息总线（工具确认的应答通道）。
    ///
    /// headless 挂外部 harness 时，外部 harness 批准工具要往这条总线上发
    /// `ToolConfirmationResponse` —— 没有它，等待层会认为"没人能回答"而直接
    /// 拒绝。
    pub fn runtime_message_bus(
        &self,
    ) -> Option<std::sync::Arc<crate::core::confirmation_bus::MessageBus>> {
        self.inner.runtime_message_bus()
    }

    pub fn clear_session_context(&mut self) {
        self.inner.clear_session_messages();
        self.abort_flag.store(false, Ordering::SeqCst);
    }

    pub(crate) fn turn_context_handed_back(&self) -> bool {
        self.inner.turn_context_handed_back
    }

    /// 取得 worker 所有的原生 provider 上下文与尚未注入的本地命令输出。
    pub fn session_context_snapshot(&self) -> (Vec<StarMessage>, Vec<String>) {
        (
            self.inner.session_messages.clone(),
            self.inner.pending_local_context.clone(),
        )
    }

    /// 用已验证的原生 provider 上下文和本地命令输出替换当前会话。
    pub fn replace_session_context(
        &mut self,
        messages: Vec<StarMessage>,
        pending_local_context: Vec<String>,
    ) {
        self.inner.replace_session_messages(messages);
        self.inner.pending_local_context = pending_local_context;
        self.abort_flag.store(false, Ordering::SeqCst);
    }

    /// 把 `!command` 的输出攒进上下文，等下一条用户消息一起发出去
    ///
    /// 给 `!command` 用：命令输出得进上下文，模型下一轮才看得见；
    /// 又不该因为跑了个 `git status` 就触发一次回答。
    pub fn append_session_context(&mut self, content: String) {
        self.inner.pending_local_context.push(content);
    }

    pub async fn process_user_message_stream(
        &mut self,
        prompt: &str,
    ) -> Result<
        Pin<
            Box<
                dyn Stream<Item = Result<StreamingChunk, Box<dyn std::error::Error + Send + Sync>>>
                    + Send
                    + '_,
            >,
        >,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        self.process_user_input_stream(prompt.to_string().into())
            .await
    }

    pub async fn process_user_input_stream(
        &mut self,
        input: crate::types::UserInput,
    ) -> Result<
        Pin<
            Box<
                dyn Stream<Item = Result<StreamingChunk, Box<dyn std::error::Error + Send + Sync>>>
                    + Send
                    + '_,
            >,
        >,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        self.process_user_input_stream_with_routing(input, None)
            .await
    }

    /// 子代理首轮可交接原始路由文本，不改变流通道、正文或事件协议。
    pub(crate) async fn process_user_input_stream_with_routing(
        &mut self,
        input: crate::types::UserInput,
        routing_input: Option<String>,
    ) -> Result<
        Pin<
            Box<
                dyn Stream<Item = Result<StreamingChunk, Box<dyn std::error::Error + Send + Sync>>>
                    + Send
                    + '_,
            >,
        >,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        // Create a direct-to-UI channel so that thinking / text deltas
        // emitted during the LLM stream reach the UI in real-time, without
        // waiting for the agent loop to finish.
        let (stream_tx, stream_rx) = tokio::sync::mpsc::unbounded_channel::<StreamingChunk>();
        self.inner.stream_tx = Some(stream_tx.clone());

        // 把顶层会话的 chunk 发送端登记为全局 UI sink，供 AgentTool 在
        // 同步/后台路径中推送子 Agent 进度（对标参考实现的 AsyncLocalStorage
        // 透传 UI 回调）。只有 depth==0 才注册，否则子 Agent 会覆盖父级 sink。
        if self.inner.recursion_depth() == 0 {
            crate::agent::subagent::progress::set_ui_sink(stream_tx);
        }

        let event_stream = self
            .inner
            .run_input_stream_with_routing(input, routing_input);

        // Branch A: AgentEvent → StreamingChunk (tool calls, final messages, etc.)
        // Branch B is always active (we just set stream_tx above), so skip
        // TextDelta and ReasoningDelta here because Branch B already sent them
        // in real-time via emit_direct_chunk(). This prevents duplicate text.
        let event_chunks = Box::pin(async_stream::try_stream! {
            use futures::StreamExt;
            let mut stream = event_stream;
            let mut streamed_text_buf = String::new();

            while let Some(event_result) = stream.next().await {
                let event = event_result?;
                let chunk = match event {
                    AgentEvent::TextDelta(content) => {
                        streamed_text_buf.push_str(&content);
                        // Branch B already sent this via emit_direct_chunk — skip
                        None
                    }
                    AgentEvent::ReasoningDelta(_content) => {
                        // Branch B already sent this via emit_direct_chunk — skip
                        None
                    }
                    AgentEvent::Trace { event, payload } => {
                        Some(StreamingChunk::trace_event(event, payload))
                    }
                    AgentEvent::Message(content) => {
                        let is_duplicate_final =
                            !streamed_text_buf.is_empty() && streamed_text_buf == content;
                        streamed_text_buf.clear();
                        if is_duplicate_final {
                            None
                        } else {
                            Some(StreamingChunk::content(content))
                        }
                    }
                    AgentEvent::ToolStarted { tool_call } => {
                        streamed_text_buf.clear();
                        Some(StreamingChunk::tool_calls(vec![tool_call]))
                    }
                    AgentEvent::ToolFinished { tool_call, result } => {
                        Some(StreamingChunk {
                            chunk_type: StreamingChunkType::ToolResult,
                            tool_call: Some(tool_call),
                            tool_result: Some(result),
                            ..Default::default()
                        })
                    }
                    AgentEvent::ToolProgress {
                        tool_name,
                        tool_call_id,
                        status,
                        message,
                        current,
                        total,
                    } => Some(StreamingChunk::tool_progress(crate::types::ToolProgress {
                        tool_name,
                        tool_call_id,
                        status,
                        message,
                        current,
                        total,
                    })),
                    AgentEvent::Error(err) => {
                        // 走 Error 通道而不是伪装成一段助手文本 —— 只有这一路
                        // 才会触发 UI 的错误分类、清理 processing 状态、
                        // 并按可重试性决定要不要开重试浮层。
                        streamed_text_buf.clear();
                        Some(StreamingChunk::error(err))
                    }
                    AgentEvent::TurnFinished | AgentEvent::Done => {
                        // Done 要等 direct channel 中已排队的后台任务终态/文本
                        // 全部送出后才发；否则 UI 收到 Done 就停读，尾部进度丢失。
                        streamed_text_buf.clear();
                        None
                    }
                    AgentEvent::StatsUpdate { token_usage } => {
                        let tokens = token_usage.as_ref().map(|u: &StarUsage| u.total_tokens).unwrap_or(0);
                        Some(StreamingChunk {
                            chunk_type: StreamingChunkType::TokenCount,
                            token_count: Some(tokens),
                            token_usage,
                            ..Default::default()
                        })
                    }
                };
                if let Some(chunk) = chunk {
                    yield chunk;
                }
            }
        });

        // Branch B: real-time thinking / text deltas emitted directly from
        // call_llm() via emit_direct_chunk().  These bypass the AgentEvent
        // stream so they reach the UI concurrently with the agent loop.
        use tokio_stream::wrappers::UnboundedReceiverStream;
        let direct_stream = tokio_stream::StreamExt::map(
            UnboundedReceiverStream::new(stream_rx),
            |c: StreamingChunk| -> Result<StreamingChunk, Box<dyn std::error::Error + Send + Sync>> { Ok(c) },
        );

        // 两路全部结束后才发 Done：确保 direct channel 中排队的终态更新
        // 不会因 UI 提前停止读流而丢失。
        let merged = futures::stream::select(event_chunks, Box::pin(direct_stream));
        Ok(Box::pin(futures::StreamExt::chain(
            merged,
            futures::stream::once(async { Ok(StreamingChunk::done()) }),
        )))
    }

    pub async fn initialize_mcp(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Some(manager) = self.inner.runtime_mcp_manager() {
            manager.initialize_mcp_servers().await?;
            // 插件带来的 MCP server —— 必须在 `discover_all()` **之前**注册，
            // 否则它们的工具不会进 registry，`ToolSearch` 搜不到。
            //
            // 现场（用户报告）：`/plugin` 装了 exa，`ToolSearch` 也搜到了
            // 「exa web search」，但真正调用时模型挑的是别的 MCP server
            // （`mcp__chrome-devtools__navigate_page`）—— exa 的工具
            // 压根没进 registry。
            //
            // 根因：`discover_plugin_mcp_servers()`（读插件 manifest 的
            // `mcpServers`）与 `initialize_plugin_mcp_servers()`（把解析结果
            // 注册进 manager）**各自都写好了，但都没有调用者**。插件的
            // MCP server 从来没接进运行时。
            //
            // 这与 Claude Code 的同类缺陷一致（issue #86154：
            // "claude mcp list reports Connected, but ToolSearch finds no
            // mcp__* tools"）。
            self.load_plugin_mcp_servers(manager.as_ref()).await;
            let errs = manager.discover_all().await;
            self.inner.refresh_mcp_tools().await;
            self.is_mcp_initialized.store(true, Ordering::SeqCst);
            if errs.is_empty() {
                return Ok(());
            }
            let details = errs
                .into_iter()
                .map(|(server, err)| format!("{}: {}", server, err))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(format!("MCP discover failed: {}", details).into());
        }

        if self.fallback_mcp_manager.is_none() {
            let manager = Arc::new(crate::core::mcp::MCPManager::new());
            manager.initialize_mcp_servers().await?;
            self.fallback_mcp_manager = Some(manager);
        }

        if let Some(manager) = &self.fallback_mcp_manager {
            // 插件 MCP server 同样必须在 `discover_all()` 之前注册。
            // 以前只有上面的 runtime manager 分支做了这一步，走 fallback 的
            // 会话里插件的工具不存在 —— 与 `ecf28da` 修掉的主路径故障同型。
            self.load_plugin_mcp_servers(manager.as_ref()).await;
            let errs = manager.discover_all().await;
            self.is_mcp_initialized.store(true, Ordering::SeqCst);
            self.inner.refresh_mcp_tools().await;
            if errs.is_empty() {
                Ok(())
            } else {
                let details = errs
                    .into_iter()
                    .map(|(server, err)| format!("{}: {}", server, err))
                    .collect::<Vec<_>>()
                    .join("; ");
                Err(format!("MCP discover failed: {}", details).into())
            }
        } else {
            Err("MCP initialization failed".into())
        }
    }

    /// 把**插件**声明的 MCP server 注册进 manager。
    ///
    /// 插件的 MCP 配置来自插件自己的 manifest（`.star-plugin/plugin.json`
    /// 等）的 `mcpServers` 字段 —— 与 `.mcp.json` / `.star/mcp.json` 是
    /// **不同的来源**，运行时以前只读后者，所以插件的 server 永远进不来。
    ///
    /// 失败不中断整个初始化：插件的 MCP 配错了不该让其它 server 也起不来。
    async fn load_plugin_mcp_servers(&self, manager: &crate::core::mcp::MCPManager) {
        let project_root = self.inner.config.project_root().clone();
        let servers = match crate::core::plugins::discover_plugin_mcp_servers(&project_root).await {
            Ok(servers) => servers,
            Err(error) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[MCP] plugin MCP discovery failed: {error}"
                ));
                return;
            }
        };
        if servers.is_empty() {
            return;
        }
        match manager.initialize_plugin_mcp_servers(servers).await {
            Ok(()) => {
                crate::utils::logging::append_debug_log_line("[MCP] plugin MCP servers registered")
            }
            // 除 debug 日志外升级为 warn：这是一条用户可感知的功能缺口
            // （"/plugin 显示已装但调不着"），只留在 debug 日志里排障成本太高。
            Err(error) => {
                log::warn!("failed to register plugin MCP servers: {error}");
                crate::utils::logging::append_debug_log_line(&format!(
                    "[MCP] failed to register plugin MCP servers: {error}"
                ));
            }
        }
    }

    pub fn is_mcp_ready(&self) -> bool {
        self.is_mcp_initialized.load(Ordering::SeqCst)
    }

    pub async fn mcp_list_servers(&self) -> Vec<String> {
        if let Some(manager) = self.inner.runtime_mcp_manager() {
            return manager.list_server_names().await;
        }
        if let Some(manager) = &self.fallback_mcp_manager {
            return manager.list_server_names().await;
        }
        Vec::new()
    }

    pub async fn mcp_list_tools(
        &self,
        server: &str,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        if let Some(manager) = self.inner.runtime_mcp_manager() {
            let tools = manager.list_tools(server).await?;
            return Ok(tools.into_iter().map(|t| t.name).collect());
        }
        if let Some(manager) = &self.fallback_mcp_manager {
            let tools = manager.list_tools(server).await?;
            return Ok(tools.into_iter().map(|t| t.name).collect());
        }
        Err("MCP not initialized".into())
    }

    pub fn update_provider_config(
        &mut self,
        provider_id: Option<String>,
        api_key: Option<String>,
        base_url: Option<String>,
        is_openai_compatible: Option<bool>,
        model: Option<String>,
    ) {
        let next_api_key = match api_key {
            Some(k) => k,
            None => self.client.api_key.clone(),
        };
        let next_base_url = base_url.unwrap_or_else(|| self.client.base_url.clone());
        let next_is_openai_compatible =
            is_openai_compatible.unwrap_or(self.client.is_openai_compatible);
        let next_model = model.unwrap_or_else(|| self.inner.model());

        // Keep the outer client and the agent's inner client in sync. Chat requests
        // go through `inner`, so updating only `self.client` causes stale API key errors.
        self.inner.switch_provider(
            &next_model,
            &next_base_url,
            &next_api_key,
            Some(next_is_openai_compatible),
            provider_id,
        );
        self.client = self.inner.get_client();
    }

    pub async fn mark_file_as_read(&mut self, path: &str) {
        let Some(global_state) = self.inner.runtime_global_state() else {
            return;
        };

        let resolved = match std::fs::canonicalize(path) {
            Ok(p) => p,
            Err(_) => {
                let p = PathBuf::from(path);
                if p.is_absolute() {
                    p
                } else {
                    match std::env::current_dir() {
                        Ok(cwd) => cwd.join(p),
                        Err(_) => p,
                    }
                }
            }
        };
        // 键必须和 Edit/Write 查表时用同一个函数算（见 paths::read_state_key），
        // 否则 @ 内联过的文件仍会被 [edit_file_not_read] 拦下。
        let abs_path = crate::core::utils::paths::read_state_key(&resolved);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let fs_ts = std::fs::metadata(&resolved)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(now_ms);

        let content = tokio::fs::read_to_string(&resolved)
            .await
            .unwrap_or_default();
        let hash = { crate::core::utils::paths::sha256_hex(content.as_bytes()) };

        {
            let mut read_state = global_state.read_file_state.write().await;
            read_state.insert(
                abs_path.clone(),
                ReadFileState {
                    content: content.clone(),
                    timestamp: now_ms,
                    file_system_timestamp: fs_ts,
                },
            );
        }

        {
            let mut exec_state = global_state.execution_state.write().await;
            exec_state.mark_file_read(
                abs_path,
                FileSnapshot {
                    content,
                    timestamp: now_ms,
                    hash,
                },
            );
        }
    }

    pub fn set_approval_mode(&mut self, mode: crate::types::ApprovalMode) {
        let safe_mode =
            if self.inner.is_bypass_mode_disabled() && mode == ApprovalMode::BypassPermissions {
                ApprovalMode::Default
            } else {
                mode
            };

        // Sync mode to inner agent for plan mode reminder injection
        self.inner.set_approval_mode(safe_mode.clone());

        if let Some(bus) = self.inner.runtime_message_bus() {
            crate::agent::approval::set_approval_mode(safe_mode, &self.approval_mode_lock, &bus);
            return;
        }

        let mut m = self
            .approval_mode_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *m = safe_mode;
    }

    /// Get the current approval mode
    pub fn get_approval_mode(&self) -> crate::types::ApprovalMode {
        let mode = self
            .approval_mode_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        crate::utils::logging::append_debug_log_line(&format!(
            "[STAR_AGENT] get_approval_mode: {:?}",
            mode
        ));
        mode
    }

    pub fn set_steering_queue(
        &mut self,
        queue: Arc<AsyncMessageQueue<(u64, crate::types::UserInput)>>,
    ) {
        self.steering_queue = Some(queue.clone());
        // 真正跑工具循环的是 `inner`（每条用户消息再派生一个 fresh Agent），
        // 队列必须一路传下去，否则运行中插入的需求没人消费。
        self.inner.set_steering_queue(queue);
    }

    pub fn set_steering_signal(&mut self, signal: Arc<Notify>) {
        self.steering_signal = Some(signal.clone());
        self.inner.steering_signal = Some(signal);
    }

    /// 运行中切模型的交接槽（见 `agent::model_switch`）。
    ///
    /// 回合跑起来之后 `StarAgent` 被独占借出，运行时够不到 agent 的 client ——
    /// 靠这个槽把用户选中的模型递进去。
    pub fn model_switch_cell(&self) -> crate::agent::model_switch::ModelSwitchCell {
        self.inner.model_switch_cell.clone()
    }

    #[cfg(test)]
    pub(crate) async fn new_for_runtime_settings_test() -> Self {
        Self::new_for_runtime_settings_test_with_provider(None).await
    }

    #[cfg(test)]
    pub(crate) async fn new_for_runtime_settings_test_with_provider(
        provider_id: Option<String>,
    ) -> Self {
        let mut parameters = crate::core::config::ConfigParameters::default();
        parameters.model = "test-model".to_string();
        parameters.core_tools = Some(Vec::new());
        parameters.mcp_enabled = Some(false);
        parameters.enable_agents = Some(false);

        let mut config = Config::new(parameters);
        config
            .initialize()
            .await
            .expect("runtime settings test config must initialize");

        Self::new_with_provider(
            "test-api-key",
            Some("test-model".to_string()),
            Some("http://127.0.0.1:9".to_string()),
            None,
            None,
            Some(Arc::new(config)),
            provider_id,
        )
        .await
        .expect("runtime settings test agent must initialize")
    }
}

impl Deref for StarAgent {
    type Target = Agent;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for StarAgent {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::messages::RuntimeSettingsPersistencePolicy;
    use futures::StreamExt;

    #[tokio::test]
    async fn merged_stream_drains_direct_updates_before_done() {
        let event_chunks =
            futures::stream::iter(vec![Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                StreamingChunk::content("answer"),
            )]);
        let direct_chunks =
            futures::stream::iter(vec![Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                StreamingChunk::agent_task_update(
                    crate::types::AgentTaskUpdatePayload::new("child", "Explore")
                        .with_status(crate::types::AgentTaskStatus::Completed),
                ),
            )]);
        let stream = futures::stream::select(event_chunks, direct_chunks)
            .chain(futures::stream::once(async { Ok(StreamingChunk::done()) }));
        futures::pin_mut!(stream);
        let mut types = Vec::new();
        while let Some(chunk) = stream.next().await {
            types.push(chunk.unwrap().chunk_type);
        }
        assert_eq!(types.len(), 3);
        assert!(matches!(
            types[0],
            StreamingChunkType::Content | StreamingChunkType::AgentTaskUpdate
        ));
        assert!(matches!(
            types[1],
            StreamingChunkType::Content | StreamingChunkType::AgentTaskUpdate
        ));
        assert!(matches!(types[2], StreamingChunkType::Done));
    }

    /// 回归：启动时 client 必须带着 provider id。
    ///
    /// 真实事故：用户在 OpenRouter 上跑 `deepseek-…:free`，启动时
    /// `StarClient::new(.., provider_id = None)`。于是
    /// - `infer_provider` 的聚合网关短路失效，模型名里的 "deepseek" 命中官方
    ///   SDK 分支；
    /// - `provider_env_id` 定位不到 OpenRouter 的 key 环境变量，反而去读
    ///   `DEEPSEEK_API_KEY`，而环境变量在 `resolve_runtime_api_key_with_source`
    ///   里**优先于**用户在 `/provider` 存下的 key；
    /// - Settings 面板的 Provider 一栏显示 `Not set`。
    ///
    /// 三条症状同一个根因，所以用一条断言把 provider id 钉在 client 上。
    #[tokio::test]
    async fn startup_client_carries_the_provider_id() {
        let agent =
            StarAgent::new_for_runtime_settings_test_with_provider(Some("openrouter".to_string()))
                .await;

        assert_eq!(
            agent.client.provider_id.as_deref(),
            Some("openrouter"),
            "启动 client 必须带 provider id，否则协议推断、key 环境变量解析和 \
             Settings 面板的 Provider 一栏同时失灵"
        );
        assert_eq!(
            agent
                .runtime_settings_snapshot()
                .active
                .model
                .provider_id
                .as_deref(),
            Some("openrouter"),
            "初始 runtime 快照报出来的 provider 也要是它 —— UI 的 Settings 面板 \
             就是读这个字段的"
        );
    }

    /// 空白/全空格的 provider id 必须归一成 `None`，不能变成一个查不到元数据的
    /// 幽灵 id（`get_provider_by_id("")` 查不到，但 `provider_id: Some("")` 会
    /// 让 `provider_env_id` 走进一条永远解析不出 key 的分支）。
    #[tokio::test]
    async fn a_blank_provider_id_normalizes_to_none() {
        let agent =
            StarAgent::new_for_runtime_settings_test_with_provider(Some("   ".to_string())).await;

        assert_eq!(
            agent.client.provider_id, None,
            "空白 provider id 应当按“没有 provider”处理"
        );
    }

    #[tokio::test]
    async fn steering_signal_reaches_the_inner_agent() {
        let mut agent = StarAgent::new_for_runtime_settings_test().await;
        let signal = Arc::new(Notify::new());
        agent.set_steering_signal(signal.clone());
        assert!(Arc::ptr_eq(
            agent.inner.steering_signal.as_ref().unwrap(),
            &signal
        ));
    }

    #[tokio::test]
    async fn stop_background_agent_routes_bash_tasks_with_current_owner() {
        let agent = StarAgent::new_for_runtime_settings_test().await;
        let task_id = "bash-agent-stop-route";
        let owner = agent.inner.config.run_identity(task_id, None);
        let handle =
            crate::core::tools::bash_tasks::register_running_test_bash_task(task_id, &owner);

        assert!(agent.request_stop_background_agent(task_id).await.unwrap());
        assert!(handle.is_running());
        assert!(matches!(
            crate::core::tools::bash_tasks::bash_run_registry()
                .with_record(task_id, &owner, |record| record.control.clone())
                .unwrap(),
            crate::core::run_identity::ControlState::Signalled {
                signal: crate::core::run_identity::StopSignal::Term,
                ..
            }
        ));
        crate::core::tools::bash_tasks::unregister_test_bash_task(task_id);
    }

    #[tokio::test]
    async fn superseded_acknowledgement_does_not_mutate_runtime_settings() {
        let agent = StarAgent::new_for_runtime_settings_test().await;
        let before = agent.runtime_settings_snapshot();
        let before_turn = agent.turn_runtime_snapshot();

        let acknowledgement = agent.superseded_runtime_settings_acknowledgement(42);

        assert_eq!(acknowledgement.ui_revision, 42);
        assert_eq!(acknowledgement.outcome, RuntimeSettingOutcome::Superseded);
        assert_eq!(acknowledgement.snapshot, before);
        assert_eq!(
            acknowledgement.reason.as_deref(),
            Some("Superseded by later queued runtime settings updates.")
        );
        assert_eq!(agent.runtime_settings_snapshot(), before);
        assert_eq!(
            agent.turn_runtime_snapshot().context_policy,
            before_turn.context_policy
        );
        assert_eq!(
            agent.turn_runtime_snapshot().thinking_effort,
            before_turn.thinking_effort
        );
    }

    /// 回归：一次 ESC 不能废掉会话里后续的所有对话。
    ///
    /// 轮询任务把 abort_flag 翻译成 token.cancel()，而 `CancellationToken::cancel()`
    /// 不可撤销；`reset_abort` 只清 flag。修复前 token 只在 `StarAgent::new` 建一次，
    /// 于是第一个 ESC 之后每个回合都拿到已取消的 token —— LLM 流在第一个 chunk
    /// 之前就被 select 的中断分支掐断（回空内容），工具被
    /// "cancelled before start" 直接拒掉。
    #[tokio::test]
    async fn abort_token_is_rearmed_per_turn_after_user_abort() {
        let mut agent = StarAgent::new_for_runtime_settings_test().await;
        let flag = agent.abort_handle();

        // 第一回合：模拟 ESC，等轮询任务（150ms 间隔）把 token cancel 掉
        agent.abort();
        tokio::time::sleep(std::time::Duration::from_millis(450)).await;
        let aborted_token = agent
            .abort_token
            .clone()
            .expect("set_abort_flag must install a token");
        assert!(aborted_token.is_cancelled(), "ESC 必须能取消本回合的 token");

        // 回合结束：worker 走 reset_abort，只清 flag
        agent.reset_abort();
        assert!(!flag.load(std::sync::atomic::Ordering::SeqCst));

        // 下一回合开始：必须是一个干净的 token。旧 token 仍然 cancelled ——
        // 这正是必须换新的原因。
        agent.arm_abort_token();
        let next_token = agent
            .abort_token
            .as_ref()
            .expect("arm_abort_token must install a fresh token");
        assert!(
            !next_token.is_cancelled(),
            "新回合不能继承上一回合的取消状态，否则 ESC 之后会话永久失效"
        );
        assert!(aborted_token.is_cancelled());

        // 新 token 仍要对本回合的 ESC 有反应
        agent.abort();
        tokio::time::sleep(std::time::Duration::from_millis(450)).await;
        assert!(
            next_token.is_cancelled(),
            "rearm 之后 ESC 仍必须能取消当前 token"
        );
    }

    fn model_mutation(
        ui_revision: u64,
        model: &str,
        provider_id: Option<&str>,
    ) -> RuntimeSettingsMutation {
        RuntimeSettingsMutation {
            ui_revision,
            persistence: RuntimeSettingsPersistencePolicy::Persistent,
            model: Some(RuntimeModelSelection {
                model: model.to_string(),
                provider_id: provider_id.map(|id| id.to_string()),
            }),
            context_window: None,
            thinking_effort: None,
        }
    }

    /// 回归：从模型面板选一个模型必须真的切换成功。
    ///
    /// `PaletteAction::SetModel` 在拿不到 provider 归属时会发出 `provider_id: None`
    /// （`model_provider_map` 只收录带 provider 的条目，回退是 `current_provider_id`，
    /// 两者都可能为空）。这条路径以前会让 `apply_model_selection` 判定
    /// "transition did not activate" 而把切换整体拒绝掉。
    #[tokio::test]
    async fn model_switch_without_provider_id_activates_model() {
        let mut agent = StarAgent::new_for_runtime_settings_test().await;
        assert_eq!(agent.current_runtime_model_selection().model, "test-model");

        let acknowledgement = agent
            .apply_runtime_settings(model_mutation(1, "next-model", None))
            .await;

        assert_eq!(
            acknowledgement.outcome,
            RuntimeSettingOutcome::Applied,
            "reason: {:?}",
            acknowledgement.reason
        );
        assert_eq!(acknowledgement.snapshot.active.model.model, "next-model");
        assert_eq!(agent.current_runtime_model_selection().model, "next-model");
    }

    /// 回归：先切到带 provider 的模型，再用 `provider_id: None` 切模型。
    ///
    /// `StarClient::set_model` 只改 model、不动 `provider_id`，所以 client 上仍留着
    /// 上一个 provider。此时"保留当前 provider"和"provider 未变化"必须都成立，
    /// 否则这次切换会被误判成没有生效。
    #[tokio::test]
    async fn model_switch_without_provider_id_keeps_active_provider() {
        let mut agent = StarAgent::new_for_runtime_settings_test().await;

        let first = agent
            .apply_runtime_settings(model_mutation(1, "gpt-4o-mini", Some("openai")))
            .await;
        assert_eq!(
            first.outcome,
            RuntimeSettingOutcome::Applied,
            "built-in provider must be accepted; reason: {:?}",
            first.reason
        );
        assert_eq!(
            agent
                .current_runtime_model_selection()
                .provider_id
                .as_deref(),
            Some("openai")
        );

        let second = agent
            .apply_runtime_settings(model_mutation(2, "gpt-4o", None))
            .await;

        assert_eq!(
            second.outcome,
            RuntimeSettingOutcome::Applied,
            "provider_id: None must mean 'keep current provider'; reason: {:?}",
            second.reason
        );
        assert_eq!(second.snapshot.active.model.model, "gpt-4o");
        assert_eq!(
            second.snapshot.active.model.provider_id.as_deref(),
            Some("openai"),
            "沿用当前 provider，不能因为请求里没写就丢掉归属"
        );
    }
}

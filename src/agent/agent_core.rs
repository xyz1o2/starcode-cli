use crate::agent::messaging::AgentEvent;
use crate::agent::subagent::notification::NotificationQueue;
use crate::agent::tool_executor::ToolExecutor;
use crate::agent::workflows::context_compression::ContextCompressor;
use crate::core::config::Config;
use crate::llm::client::StarClient;
use crate::types::{StarMessage, StreamingChunk};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

/// 子代理一次运行的结构化退出原因；runner 与 fresh loop 通过 Arc 共享，不依赖错误字符串解析。
#[derive(Debug, Default)]
pub(crate) struct RunExitState {
    /// 暂停请求标志（来自 SubagentTasks 或外部暂停请求）。
    pub pause_requested: std::sync::atomic::AtomicBool,
    pub cancelled: std::sync::atomic::AtomicBool,
    /// 在安全边界确认暂停后置为 true。
    pub pause_confirmed: std::sync::atomic::AtomicBool,
    /// 到达墙钟截止时间；后台请求看守器据此取消正在进行的模型流。
    pub timed_out: std::sync::atomic::AtomicBool,
    /// provider 请求预算耗尽。
    pub request_budget_exhausted: std::sync::atomic::AtomicBool,
    /// 循环记录的具体停止类别（max_turns / tool_budget / consecutive_failures）。
    pub stop_label: std::sync::Mutex<Option<String>>,
    /// 本次运行发出的 provider 请求次数（跨 preflight planner / compaction 单独计数主请求）。
    pub requests_made: std::sync::atomic::AtomicU32,
    /// 起始剩余 provider 请求预算（None 表示无请求数上限）。
    pub request_budget: std::sync::Mutex<Option<u32>>,
    pub deadline: std::sync::Mutex<Option<tokio::time::Instant>>,
    /// 用于超时/关闭时立即中断在途 LLM 流与退避等待；不污染 stop 取消标志。
    pub abort_stream: tokio_util::sync::CancellationToken,
    /// 最近一次已到达安全边界的会话消息（用于超时/panic 时提取 partial 与证据）。
    pub partial_messages: std::sync::Mutex<Vec<crate::types::StarMessage>>,
    /// 外部追加输入回合累计消耗的 turn 数偏移。
    pub turn_offset: std::sync::atomic::AtomicU32,
    pub turns_used: std::sync::atomic::AtomicU32,
    pub registry_cancel_for_bridge:
        std::sync::Mutex<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>>,
}

impl RunExitState {
    pub fn record_safe_boundary(&self, messages: &[crate::types::StarMessage], turn_in_run: u32) {
        if let Ok(mut guard) = self.partial_messages.lock() {
            *guard = messages
                .iter()
                .filter(|m| crate::agent::message_processing::is_session_message(m))
                .cloned()
                .collect();
        }
        let total = self
            .turn_offset
            .load(std::sync::atomic::Ordering::SeqCst)
            .saturating_add(turn_in_run);
        self.turns_used
            .store(total, std::sync::atomic::Ordering::SeqCst);
    }
}

impl RunExitState {
    pub fn mark_cancelled(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn was_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn request_budget_remaining(&self) -> Option<u32> {
        self.request_budget.lock().ok().and_then(|b| *b)
    }

    /// 检查并扣减一次 provider 请求额度；无预算时恒 true，有预算耗尽时置位并返回 false。
    pub fn try_acquire_request(&self) -> bool {
        let mut guard = match self.request_budget.lock() {
            Ok(g) => g,
            Err(_) => return true,
        };
        match guard.as_mut() {
            Some(rem) if *rem == 0 => {
                self.request_budget_exhausted
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                false
            }
            Some(rem) => {
                *rem -= 1;
                true
            }
            None => true,
        }
    }

    pub fn is_paused(&self) -> bool {
        self.pause_confirmed
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn pause_requested_or_stop(&self) -> bool {
        self.pause_requested
            .load(std::sync::atomic::Ordering::SeqCst)
            || self
                .pause_confirmed
                .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn label(&self) -> Option<String> {
        self.stop_label.lock().ok().and_then(|l| l.clone())
    }

    pub fn set_label(&self, label: &str) {
        if let Ok(mut slot) = self.stop_label.lock() {
            *slot = Some(label.to_string());
        }
    }

    pub fn timed_out_or_now(&self) -> bool {
        if self.timed_out.load(std::sync::atomic::Ordering::SeqCst) {
            return true;
        }
        if let Ok(guard) = self.deadline.lock() {
            if let Some(deadline) = *guard {
                return tokio::time::Instant::now() >= deadline;
            }
        }
        false
    }
}

pub struct Agent {
    pub(crate) client: StarClient,
    pub(crate) config: Arc<Config>,
    pub(crate) tool_executor: Arc<ToolExecutor>,
    pub(crate) streaming_executor: crate::agent::streaming_executor::StreamingToolExecutor,
    pub(crate) context_compressor: ContextCompressor,
    pub(crate) compact_manager: crate::agent::compact::CompactManager,
    pub(crate) context_engine: crate::core::context::engine::ContextEngine,
    pub(crate) session_messages: Vec<StarMessage>,
    /// 本次内部循环是否已交回上下文；异常退出时不得发布旧会话为新快照。
    pub(crate) turn_context_handed_back: bool,
    /// 子代理本次运行的退出原因与预算状态（fresh loop 与 runner 共享同一实例）。
    pub(crate) run_exit: Arc<crate::agent::agent_core::RunExitState>,
    #[cfg(test)]
    pub(crate) panic_loop_before_handoff: bool,
    /// `!command` 跑出来的输出，等下一条用户消息一起发出去
    ///
    /// 不直接 push 成一条独立的 user 消息：Anthropic 要求 user/assistant 交替，
    /// 连续两条 user 会被拒。所以攒在这里，`run_stream` 组装当轮 user 消息时带上。
    pub(crate) pending_local_context: Vec<String>,
    pub(crate) abort_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub(crate) abort_token: Option<tokio_util::sync::CancellationToken>,
    /// 本回合 token 轮询任务的句柄。`CancellationToken::cancel()` 不可撤销，
    /// 所以 token 必须每回合换新；上一回合没撞上中断的轮询任务靠它回收。
    pub(crate) abort_watcher: Option<tokio::task::JoinHandle<()>>,
    pub(crate) approval_mode: crate::types::ApprovalMode,
    /// Optional event sender — when set, streaming events (TextDelta, ReasoningDelta,
    /// ToolStarted, ToolFinished) are sent through this channel during the agent loop.
    pub(crate) event_tx: Option<tokio::sync::mpsc::UnboundedSender<AgentEvent>>,
    /// Direct-to-UI streaming sender — bypasses the AgentEvent→StreamingChunk
    /// conversion. Used for real-time thinking/content deltas during the LLM stream
    /// so the UI updates without waiting for the agent loop to finish.
    pub(crate) stream_tx: Option<tokio::sync::mpsc::UnboundedSender<StreamingChunk>>,
    /// Whether content was streamed in real-time during the last call_llm().
    /// Set in agent_loop.rs; checked in agent_run.rs to prevent duplicate emission.
    pub(crate) last_content_streamed: bool,
    /// Whether reasoning was streamed in real-time during the last call_llm().
    pub(crate) last_reasoning_streamed: bool,
    /// Lazy cache for tool schema JSON lengths (tool_name → bytes),
    /// avoiding repeated serde_json::to_string per turn for token estimation.
    pub(crate) tool_schema_len_cache: HashMap<String, usize>,
    /// Session-scoped denial tracker: detects same-tool consecutive denials
    /// and injects system nudge messages to break infinite retry loops.
    /// 与连续拒绝跟踪一致（≥3 次连续拒绝 → 自动注入提示）。
    pub(crate) denial_tracker: crate::core::permission_rules::deny_log::DenialTracker,
    /// 异步 SubAgent 通知队列：每轮 turn 开始前消费后台 agent 的完成通知。
    pub(crate) async_notification_queue: Option<Arc<Mutex<NotificationQueue>>>,
    /// 运行中插入的需求（steering）。
    ///
    /// 用户在 agent 还在跑的时候又提了一条要求，这条要进**当前这一轮**的对话，
    /// 而不是等本轮跑完才发出去 —— 否则 agent 可能已经沿着错误的方向跑完了，
    /// 用户还得再等一整轮才看得到自己的补充被采纳。
    ///
    /// runtime 侧（`runtime/session.rs`）把回合期间收到的 `SendMessage` 收进这个
    /// 队列；这里在每轮 turn 开始时消费，把它们作为 user 消息插进对话。
    pub(crate) steering_queue:
        Option<Arc<crate::agent::messaging::AsyncMessageQueue<(u64, crate::types::UserInput)>>>,
    /// 入队唤醒信号只结束等待，不消费消息；正文仍在 turn 边界注入。
    pub(crate) steering_signal: Option<Arc<tokio::sync::Notify>>,
    /// Agent 间消息 hub：`SendMessage` 投递进来的邮箱。
    ///
    /// lead 与 worker 跑的是同一份 `agent_loop.rs`，所以 drain 注入写一次两个
    /// 身份同时受益 —— 子 agent 自己每个 turn 开头也会消费发给它的消息。
    /// 设计文档：`docs/03-agent-messaging.md` §4/§6 Phase 3。
    pub(crate) agent_hub: Option<crate::agent::messaging::SharedAgentRouter>,
    /// 本 agent 在 [`Self::agent_hub`] 里的身份（mailbox 键）。
    /// `None` = not addressable（无 hub / 尚未委派身份），drain 跳过。
    pub(crate) hub_identity: Option<String>,
    /// 运行中切模型的交接槽（见 `agent::model_switch`）。
    ///
    /// 用户在 agent 还在跑的时候切模型：改动落在**下一次请求**上（
    /// / OpenCode 的做法），不是等整轮结束。运行时把用户选中的那对
    /// (model, provider) 放进这个槽，回合在每次发请求前取走它。
    ///
    /// 长寿命 agent 与每回合派生的 fresh agent **共用同一个槽** —— 运行时够不到
    /// 任何一个（回合跑起来之后 `StarAgent` 被独占借出），槽就是唯一的通道。
    pub(crate) model_switch_cell: crate::agent::model_switch::ModelSwitchCell,
    /// Current task complexity level (Simple/Medium/Complex) set by the router.
    /// Used to dynamically adjust thinking limits and other parameters.
    pub(crate) task_complexity: crate::core::routing::RequestComplexity,
    /// Memory manager for persisting project and user knowledge
    pub(crate) memory_manager: crate::core::memory::MemoryManager,
    /// ContextEngine 延迟初始化标记
    pub(crate) context_engine_initialized: bool,
    /// Token预算跟踪器
    pub(crate) token_budget_tracker: crate::agent::token_budget::TokenBudgetTracker,
    /// Reactive Compact管理器
    pub(crate) reactive_compact_manager:
        crate::agent::compact::reactive_compact::ReactiveCompactManager,
    /// 当前逻辑回合冻结的上下文策略。由顶层 `StarAgent` 在开始用户回合前安装。
    pub(crate) context_policy: crate::core::context_policy::ResolvedContextPolicy,
    /// 当前逻辑回合冻结的思考力度，并随每次 provider request 显式传递。
    pub(crate) thinking_effort: crate::types::ThinkingEffort,
    /// 模型回退管理器：跨 turn 存活，处理 STAR_FALLBACK_MODELS / STAR_FALLBACK_BASE_URLS
    /// 等列表式回退配置（单值 STAR_FALLBACK_MODEL / STAR_FALLBACK_BASE_URL 仍由
    /// agent_llm.rs 优先生效）。
    pub(crate) model_fallback: crate::agent::model_fallback::ModelFallbackManager,
    /// 项目本地 Runtime Journal；同一用户回合的 fresh Agent 共享该句柄。
    pub(crate) runtime_journal: Option<crate::core::observability::RuntimeJournal>,
    /// 当前用户回合的根 run 身份；由 `run_input_stream` 创建并传给 fresh Agent。
    pub(crate) journal_run: Option<crate::core::run_identity::RunId>,
    /// 当前 agentic loop 轮次，只用于 journal 事件标注。
    pub(crate) journal_turn: Option<u32>,
    /// 当前 agentic loop 的轮次是否仍是「用户回合首轮」（方案 D 的 first 标注）。
    pub(crate) loop_first_turn: bool,
    /// 上一轮响应之后是否发生过压缩（方案 D 的 after_compact 标注）。
    pub(crate) compacted_since_last_response: bool,
    /// 会话内的缓存命中率样本（剔除首轮口径）。
    pub(crate) cache_stats: crate::agent::cache_stats::CacheHitStats,
}

/// 这一层 agent 是否消费后台 SubAgent 的完成通知。
///
/// 只有 **lead**（`recursion_depth == 0`）消费。
///
/// 通知队列是进程级单例，lead 与所有子代理共享同一个实例。若子代理也
/// drain，主 agent 的 `<task-notification>` 会被子代理偷进自己的上下文 ——
/// lead 在下一轮 turn 开头 drain 时队列已经空了，汇总永远不发生。
///
/// （本次事故：主 agent turn 2 即退出，3 个后台 Explore 的结果既没回到
/// 主对话，也没留在队列里 —— 通知被并发跑的子代理 drain 掉了。）
///
/// 子代理派出的**再下一层**后台代理结果仍会正常回到队列，只是由 lead
/// 取走 —— 队列是共享的，消费权是单一的。
pub(crate) fn consumes_subagent_notifications(recursion_depth: usize) -> bool {
    recursion_depth == 0
}

/// 等待后台子代理的结果。
///
/// 调用方必须按这个区分下一步：有通知或新输入才继续下一轮；
/// `TimedOut` 必须收工 —— 否则会死循环（超时后继续，模型又
/// Done，in-flight 还在，又等、又超时……）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackgroundWaitOutcome {
    /// 终态通知已入队，下一轮 turn 开头会被 drain 注入。
    GotNotifications,
    /// 用户补充或邮箱来信待处理，返回 turn 边界处理，不提前取走输入。
    GotInput,
    /// 等待超时，或在等的过程中队列被别的消费者取空了 —— 没有可汇总的。
    TimedOut,
    /// 用户中断了。
    Aborted,
}

/// 队列状态 → 等待是否该结束。`None` = 还得继续等。
///
/// 独立成函数是为了可测：等待的三种结局（有通知 / 没得等了 / 超时）
/// 各有一条判据，不必真的等 600 秒才能验证。
fn background_wait_signal(queue: &mut NotificationQueue) -> Option<BackgroundWaitOutcome> {
    if queue.pending_count() > 0 {
        return Some(BackgroundWaitOutcome::GotNotifications);
    }
    if !queue.has_inflight() {
        // 没有在跑的了但也没有通知 —— 队列被别的消费者拿走了，
        // 没有可汇总的东西，收工。
        return Some(BackgroundWaitOutcome::TimedOut);
    }
    None
}

/// 主循环等待后台子代理的默认时限（秒）。
const DEFAULT_BG_WAIT_TIMEOUT_SECS: u64 = 600;

/// 读取等待时限：环境变量 `STAR_BG_WAIT_TIMEOUT_SECS` 优先，未设置或无法解析时用默认值。
/// 返回实际生效的秒数，便于日志与调用方拿到同一个数。
fn background_wait_timeout_secs() -> u64 {
    std::env::var("STAR_BG_WAIT_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_BG_WAIT_TIMEOUT_SECS)
}

impl Agent {
    pub fn new(client: StarClient, config: Arc<Config>) -> Self {
        crate::utils::logging::append_agent_log_line("[INIT] Agent::new starting...");

        let config = if config.recursion_depth > 0 {
            crate::core::config::runtime_bootstrap::isolate_agent_tool_registry(config)
        } else {
            config
        };
        crate::utils::logging::append_agent_log_line("[INIT] build_agent_runtime_artifacts...");
        let runtime =
            crate::core::config::runtime_bootstrap::build_agent_runtime_artifacts(&client, &config);
        crate::utils::logging::append_agent_log_line(
            "[INIT] build_agent_runtime_artifacts completed",
        );

        let _tool_registry = runtime.tool_registry.clone();

        crate::utils::logging::append_agent_log_line("[INIT] ToolExecutor::new...");
        let tool_executor = ToolExecutor::new(
            client.clone(),
            runtime.tool_registry,
            Some(runtime.message_bus),
            config.clone(),
        );
        crate::utils::logging::append_agent_log_line("[INIT] ToolExecutor::new completed");

        // lead 与 SkillTool 共用模型切换槽；子代理使用独立槽，不能消费 lead 请求。
        //
        // 在结构体字面量之前取出来：`config` 会被 move 进 `Agent`。
        let model_switch_cell = config
            .runtime_model_switch_cell()
            .unwrap_or_else(crate::agent::model_switch::new_cell);

        // ContextEngine: 延迟初始化，不在构造函数中做任何 I/O
        let context_engine = crate::core::context::engine::ContextEngine::new();

        let context_policy = crate::core::context_policy::ResolvedContextPolicy::from_evidence(
            config.configured_context_window_selection(),
            crate::core::context_policy::ContextWindowEvidence::default(),
        );
        let tool_executor_arc = Arc::new(tool_executor);
        let streaming_executor = crate::agent::streaming_executor::StreamingToolExecutor::new(
            tool_executor_arc.clone(),
            4,
        );

        let compact_manager = crate::agent::compact::CompactManager::new(
            crate::agent::compact::CompactConfig::from_context_policy(&context_policy),
        );

        let memory_manager = crate::core::memory::MemoryManager::new(config.agent_working_dir());
        let runtime_journal = config.runtime_journal();
        let mut agent = Self {
            client,
            config,
            tool_executor: tool_executor_arc,
            streaming_executor,
            context_compressor: ContextCompressor::from_context_policy(&context_policy),
            compact_manager,
            context_engine,
            session_messages: Vec::new(),
            turn_context_handed_back: false,
            run_exit: Arc::new(RunExitState::default()),
            #[cfg(test)]
            panic_loop_before_handoff: false,
            pending_local_context: Vec::new(),
            abort_flag: None,
            abort_token: None,
            abort_watcher: None,
            approval_mode: crate::types::ApprovalMode::Default,
            event_tx: None,
            stream_tx: None,
            last_content_streamed: false,
            last_reasoning_streamed: false,
            tool_schema_len_cache: HashMap::new(),
            denial_tracker: crate::core::permission_rules::deny_log::DenialTracker::new(),
            async_notification_queue: None,
            steering_queue: None,
            steering_signal: None,
            agent_hub: None,
            hub_identity: None,
            model_switch_cell,
            task_complexity: crate::core::routing::RequestComplexity::Medium,
            memory_manager,
            context_engine_initialized: false,
            token_budget_tracker: crate::agent::token_budget::TokenBudgetTracker::new(),
            reactive_compact_manager:
                crate::agent::compact::reactive_compact::ReactiveCompactManager::new(),
            context_policy,
            thinking_effort: crate::types::ThinkingEffort::default(),
            model_fallback: crate::agent::model_fallback::ModelFallbackManager::new(),
            runtime_journal,
            journal_run: None,
            journal_turn: None,
            loop_first_turn: true,
            compacted_since_last_response: false,
            cache_stats: crate::agent::cache_stats::CacheHitStats::new(),
        };
        // 原生会话由启动解析器或 UI→worker RestoreSession 显式安装。
        // 不在构造期间读取旧 sidecar，避免它覆盖用户明确选择的 canonical JSON 会话。
        crate::utils::logging::append_agent_log_line(
            "[INIT] Session context starts empty pending explicit restoration",
        );
        crate::utils::logging::append_agent_log_line("[INIT] Agent::new completed");

        // 连接后台 SubAgent 通知队列（若 runtime 已初始化）
        //
        // **只有 lead（recursion_depth == 0）接队列。** 队列是进程级单例，
        // 子代理共享同一个实例；若子代理也 drain，主 agent 的
        // `<task-notification>` 会被子代理偷进自己的上下文 —— 主 agent
        // 的 turn 开头 drain 时队列已空，汇总永远不发生（本次事故：
        // 3 个后台 Explore 的结果既没回到主对话，也没留在队列里）。
        //
        // 子代理自己的后台子代理结果仍会正常回到队列，只是由 lead 取走。
        if consumes_subagent_notifications(agent.config.recursion_depth) {
            if let Some(queue) = agent.config.runtime_notification_queue() {
                agent.set_notification_queue(queue);
            }
        } else {
            crate::utils::logging::append_agent_log_line(
                "[INIT] Sub-agent skips notification queue (lead-only consumer)",
            );
        }

        // 同一核心按配置身份连接邮箱；只有主会话使用 lead 默认身份。
        if let Some(hub) = agent.config.runtime_agent_hub() {
            let identity = agent
                .config
                .agent_identity
                .clone()
                .unwrap_or_else(|| crate::agent::messaging::LEAD_IDENTITY.to_owned());
            agent.set_agent_hub(hub, identity);
        }

        agent
    }

    /// 延迟初始化：在首次实际使用时调用，不在构造函数中阻塞
    pub async fn lazy_init(&mut self) {
        if self.context_engine_initialized {
            return;
        }
        self.context_engine_initialized = true;

        crate::utils::logging::append_agent_log_line("[INIT-LAZY] starting lazy initialization...");

        // 1. refresh_plugin_tools（之前在 StarAgent::new 中同步调用）
        crate::utils::logging::append_agent_log_line("[INIT-LAZY] refresh_plugin_tools...");
        self.refresh_plugin_tools().await;

        // 2. ContextEngine 初始化
        {
            let project_root =
                crate::core::utils::paths::resolve_project_root(self.config.agent_working_dir());
            crate::utils::logging::append_agent_log_line("[INIT-LAZY] init_project_components...");
            self.context_engine.init_project_components(&project_root);

            // 后台索引协调器：watcher + 低优先级增量重建（免阻塞，见 watcher.rs）。
            // 注入语义引擎缓存后启动，Edit/Write 的脏标记与文件监听统一由此驱动。
            // 注入**进程级共享**的缓存：watcher 把建好的索引写进它，
            // `CodebaseSearchTool` 读的是同一个对象。
            //
            // 以前这里注入的是 `self.context_engine.search_cache` —— 而工具在
            // runtime_bootstrap 里**独立**创建了自己的一份。两边不是同一个
            // 对象，于是 watcher 建好的索引工具永远读不到，每次检索都退回
            // 同步全量重建。

            // 装 watcher + 请求首轮重建**必须**离开这条关键路径。
            //
            // `watcher::ensure_started` 里的
            // `notify::Watcher::watch(.., RecursiveMode::Recursive)` 是**同步**的：
            // 它要把整棵目录树逐个登记一遍。而这段代码位于 `lazy_init`，也就是
            // 第一条用户消息在发出第一个 LLM 请求**之前**必须走完的路。
            //
            // 在 WSL 的 `/mnt/d`（Windows 盘）上实测 83.7 秒 —— 也就是用户看到的
            // 「首次特别慢」：首轮白等 80 多秒，而且整个 agent worker 都被占住，
            // Esc 只能排在后面。而 `git status` 的轮询在同一时间还在抢同一块慢
            // I/O（见 `core::services::git_service`）。
            //
            // 放后台没有任何语义损失：重建本来就是后台增量做的，早 10 秒开始
            // 只早 10 秒就绪；真用到索引时（CodebaseSearch）它要么已经建好，
            // 要么如实返回 "index is building"，与同步等待的结果一致。
            let root = project_root.clone();
            let _ = std::thread::Builder::new()
                .name("star-index-watch-setup".into())
                .spawn(move || {
                    if let Err(error) = crate::core::context::watcher::request_refresh(&root) {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[Context] watcher startup failed for {}: {error}",
                            root.display()
                        ));
                    }
                });

            if self
                .context_engine
                .has_dynamic_context_candidates(&project_root)
            {
                crate::utils::logging::append_agent_log_line("[INIT-LAZY] prewarm_index_cache...");
                self.context_engine.prewarm_index_cache();
            }

            // 工具必须与 watcher 读**同一个**缓存对象。
            //
            // 这里的 `with_cache(...)` 是会**覆盖** `runtime_bootstrap` 里那个
            // 工具的（`register_tool` 按名字覆盖），所以它传的缓存必须是
            // 共享单例 —— 否则等于用"读另一份缓存"的工具把那个好工具顶掉。
            //
            // 事故原样：这里曾经传 `self.context_engine.search_cache`，
            // 而 ContextEngine 当时持有的是一份**独立**实例，于是
            // watcher 写进共享单例、工具读独立实例 —— 索引明明建好了
            // （ARTEX 日志：`semantic engine updated in background: full
            // rebuild, 639 files in 4.34s`），查询却一直回 "still building"，
            // 模型连着 11 次重试后给用户写了"索引构建卡住"的错误结论。
            //
            // 现在 `context_engine.search_cache` 本身就是共享单例，
            // 两边不可能分家。
            if let Some(tool_registry) = self.runtime_tool_registry() {
                let cached_tool =
                    crate::core::tools::codebase_search::CodebaseSearchTool::with_cache(
                        self.config.clone(),
                        self.context_engine.search_cache.clone(),
                    );
                tool_registry.register_tool(Arc::new(cached_tool));
            }

            crate::core::tools::project_map::spawn_project_map_prewarm(project_root);
        }

        crate::utils::logging::append_agent_log_line("[INIT-LAZY] install_auto_classifier...");
        // 子代理共享父会话的 message_bus，不能用自己的 client 覆盖主会话的 auto 分类器。
        if self.config.recursion_depth == 0 {
            self.install_auto_classifier().await;
        }

        crate::utils::logging::append_agent_log_line("[INIT-LAZY] completed");
    }

    /// 把 auto 档位的 LLM 分类器装进策略引擎。
    ///
    /// 放在 lazy_init 而不是构造期：这里才有 client（分类器要调模型），
    /// 而且构造期不做 I/O —— 分类器装配要读 provider store。
    ///
    /// 装配失败（没 provider / 被环境变量关掉）不影响主流程：auto 档位
    /// 退回纯本地护栏，仍然工作，只是不再自主判定。
    async fn install_auto_classifier(&mut self) {
        let Some(message_bus) = self.runtime_message_bus() else {
            return;
        };
        let Some(global_state) = self.runtime_global_state() else {
            return;
        };
        crate::core::auto_mode::wiring::install_auto_classifier(
            &self.client,
            &message_bus,
            &global_state,
        )
        .await;
    }

    pub fn set_abort_flag(&mut self, flag: Arc<std::sync::atomic::AtomicBool>) {
        self.abort_flag = Some(flag);
        self.arm_abort_token();
    }

    /// 挂一个尚未取消的中断 token，供本回合的 LLM 流和工具执行协作取消。
    ///
    /// `CancellationToken::cancel()` 是**永久**的，而 `set_abort_flag` 只在
    /// `StarAgent::new` 调一次。若跨回合复用同一个 token，会话里第一次 ESC
    /// 就会把它永远留在 cancelled 状态：
    /// - `agent_llm.rs` 的流式 select 会在第一个 chunk 之前立刻命中中断分支，
    ///   响应还没开始就被掐断，之后每条消息都回空内容；
    /// - `tool_executor.rs` 的 `is_cancelled()` 预检会让之后所有工具直接失败。
    ///
    /// 所以每个用户回合开始前必须换一个新 token，并顺手回收上一回合没退出的
    /// 轮询任务（否则每个回合攒一个永不结束的 sleep 循环）。
    pub(crate) fn arm_abort_token(&mut self) {
        if let Some(watcher) = self.abort_watcher.take() {
            watcher.abort();
        }
        let Some(flag) = self.abort_flag.clone() else {
            self.abort_token = None;
            return;
        };
        let token = tokio_util::sync::CancellationToken::new();
        let child = token.clone();
        // 只活到本回合：撞上中断就 cancel 并退出，下一回合的 arm 会把还没退出的
        // 旧任务 abort 掉，不会每个回合攒一个常驻 sleep 循环。
        let watcher = tokio::spawn(async move {
            loop {
                if flag.load(std::sync::atomic::Ordering::SeqCst) {
                    child.cancel();
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
        });
        self.abort_token = Some(token);
        self.abort_watcher = Some(watcher);
    }

    /// 把结构化事件同步写入 Runtime Journal（若当前回合挂载了 journal 与 run）。
    ///
    /// 只记录 Trace / ToolStarted / ToolFinished / StatsUpdate(usage) / Error；
    /// 逐 token 增量不会进入 journal。外层 `run_input_stream` 直接 `yield` 的
    /// 事件不经过本函数，需要在 yield 前单独调用它。
    pub(crate) fn record_journal_event(&self, event: &AgentEvent) {
        if let (Some(journal), Some(run)) = (&self.runtime_journal, &self.journal_run) {
            crate::core::observability::record_agent_event(journal, run, event, self.journal_turn);
        }
    }

    /// 标记「本 turn 开始前刚发生过压缩」，供下一轮 `[TOKEN-API]` 的 `after_compact` 标注。
    pub(crate) fn note_compaction(&mut self) {
        self.compacted_since_last_response = true;
    }

    /// 记录一轮 provider 响应并生成 `[TOKEN-API]` 日志。
    ///
    /// 返回 `(first, after_compact)` 供测试断言。`first` = 本 loop 的轮次是否
    /// 仍是用户回合首轮（`loop_first_turn`）；`after_compact` = 本 turn 开始前
    /// 是否刚发生过压缩（`compacted_since_last_response`，读后清零）。
    pub(crate) fn record_token_api_usage(
        &mut self,
        usage: &crate::types::StarUsage,
        current_turn: i32,
    ) -> (bool, bool) {
        let first = self.loop_first_turn;
        let after_compact = self.compacted_since_last_response;
        self.compacted_since_last_response = false;

        // 命中率用跨 provider 的分母（见 `types::cache_hit_rate`）—— 直接拿
        // cache_read / prompt_tokens 在 Anthropic 侧会算出 >100% 的荒谬值。
        crate::utils::logging::append_debug_log_line(
            &crate::agent::cache_stats::format_token_api_line(
                current_turn,
                usage,
                first,
                after_compact,
            ),
        );

        self.cache_stats
            .record(crate::agent::cache_stats::CacheTurnSample::from_usage(
                usage, first,
            ));
        if let Some(rate) = self.cache_stats.weighted_hit_rate_excluding_first_turn() {
            crate::utils::logging::append_debug_log_line(&format!(
                "[CACHE-STATS] weighted hit rate excluding first turns: {:.1}% ({} turns counted, {} first turns excluded)",
                rate,
                self.cache_stats.counted_turns(),
                self.cache_stats.excluded_first_turns(),
            ));
        }
        (first, after_compact)
    }

    /// Emit an event through the event channel if configured.
    /// Silently ignores send errors (channel may be closed / UI disconnected).
    pub(crate) fn emit_event(&self, event: AgentEvent) {
        self.record_journal_event(&event);
        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(event);
        }
    }

    /// Emit a StreamingChunk directly to the UI bypassing the AgentEvent
    /// stream conversion. Used during the LLM stream for real-time
    /// thinking / content updates.
    pub(crate) fn emit_direct_chunk(&self, chunk: StreamingChunk) {
        if let Some(ref tx) = self.stream_tx {
            let _ = tx.send(chunk);
        }
    }

    /// 直接通过 stream_tx 发送工具事件，实现实时显示
    /// 绕过 event_tx 的缓冲机制
    pub(crate) fn emit_tool_started(&self, tool_call: &crate::types::StarToolCall) {
        self.emit_direct_chunk(StreamingChunk::tool_calls(vec![tool_call.clone()]));
    }

    pub(crate) fn emit_tool_finished(
        &self,
        tool_call: &crate::types::StarToolCall,
        result: &crate::types::ToolResult,
    ) {
        self.emit_direct_chunk(StreamingChunk::tool_result(
            tool_call.clone(),
            result.clone(),
        ));
    }

    /// 注入异步通知队列（启用后台 SubAgent 完成通知的回流）
    pub fn set_notification_queue(&mut self, queue: Arc<Mutex<NotificationQueue>>) {
        self.async_notification_queue = Some(queue);
    }

    /// 通知队列里是否已有就绪未注入的终态通知。
    ///
    /// Done 分支（agent_loop.rs）用它在收工前把队列里的结果捞进对话。
    pub(crate) async fn has_ready_subagent_notifications(&self) -> bool {
        match &self.async_notification_queue {
            Some(q) => q.lock().await.pending_count() > 0,
            None => false,
        }
    }

    pub(crate) async fn pending_subagent_notification_count(&self) -> usize {
        match &self.async_notification_queue {
            Some(q) => q.lock().await.pending_count(),
            None => 0,
        }
    }

    /// 是否还有已 spawn 未终态的后台子代理。
    pub(crate) async fn has_inflight_subagents(&self) -> bool {
        match &self.async_notification_queue {
            Some(q) => q.lock().await.has_inflight(),
            None => false,
        }
    }

    /// 等到后台终态或新输入；steering 用信号立即唤醒，邮箱用轮询兜底。
    /// 新输入和通知均留在原队列，返回后由 turn 边界统一消费。
    ///
    /// 不在这里消费通知 —— 醒来后由 Done 分支 `continue` 进下一轮 turn 开头
    /// 的 drain 统一注入，保持「通知只在 turn 边界进对话」的既有不变量。
    ///
    /// 超时兜底（默认 600s，`STAR_BG_WAIT_TIMEOUT_SECS` 可调）：子代理卡死
    /// 或通知丢失时不能把主循环永久挂住 —— 等待只是收尾的延迟，不是死锁。
    /// abort 标志置位时立即返回，让外层的 abort 检查正常退出。
    ///
    /// **返回值是必需的**：调用方必须区分「等到了结果，继续下一轮让模型
    /// 汇总」与「超时了，收工别再等」。不区分就会死循环 —— 超时后
    /// `continue` 进下一轮，模型看到没变化的对话又 Done，in-flight 还在，
    /// 于是又等、又超时、又 continue……
    pub(crate) async fn wait_for_background_subagents(&self) -> BackgroundWaitOutcome {
        self.wait_for_background_subagents_with_timeout(background_wait_timeout_secs())
            .await
    }

    /// [`Self::wait_for_background_subagents`] 的可测形态：时限由调用方显式给出，
    /// 生产路径经环境变量解析，测试注入短时限，不必真的等待。
    async fn wait_for_background_subagents_with_timeout(
        &self,
        timeout_secs: u64,
    ) -> BackgroundWaitOutcome {
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(timeout_secs);
        // 500ms 轮询：实现简单且足够快（终态本就以秒计）。子代理跑完的信号
        // 是队列终态入队（in-flight 移除），这里只等状态翻转，不碰队列内容。
        let mut interval = tokio::time::interval(tokio::time::Duration::from_millis(500));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // notify_one 会保留一个许可；队列检查覆盖先入队，许可覆盖检查后入队。
            // 空许可只导致重新检查，不能凭空启动下一次 provider 请求。
            let input_ready = async {
                if let Some(signal) = &self.steering_signal {
                    signal.notified().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::pin!(input_ready);
            if self
                .abort_flag
                .as_ref()
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
            {
                return BackgroundWaitOutcome::Aborted;
            }
            if self
                .steering_queue
                .as_ref()
                .is_some_and(|queue| !queue.is_empty())
            {
                return BackgroundWaitOutcome::GotInput;
            }
            if let (Some(hub), Some(identity)) = (&self.agent_hub, &self.hub_identity) {
                if hub.lock().await.pending_count(identity) > 0 {
                    return BackgroundWaitOutcome::GotInput;
                }
            }
            let Some(ref q) = self.async_notification_queue else {
                return BackgroundWaitOutcome::TimedOut;
            };
            let outcome = {
                let mut guard = q.lock().await;
                background_wait_signal(&mut guard)
            };
            if let Some(outcome) = outcome {
                return outcome;
            }
            let queue_wake = {
                let guard = q.lock().await;
                guard.wakeup_signal()
            };
            tokio::select! {
                _ = &mut input_ready => {}
                _ = queue_wake.notified() => {}
                _ = interval.tick() => {}
                _ = tokio::time::sleep_until(deadline) => {
                    crate::utils::logging::append_agent_log_line(&format!(
                        "[AGENT] background subagent wait timed out after {}s; proceeding without their results",
                        timeout_secs,
                    ));
                    // 这里只返回 TimedOut，**不**在此处清空 in-flight：放弃等待、
                    // 请求取消与生成 Timeout 交接包必须看到同一份在途编号，
                    // 由紧随其后调用的 `deliver_abandoned_subagent_timeouts`
                    // 在同一把队列锁内原子完成。若在这里先清空，交接函数只会
                    // 拿到空列表——既不取消子代理，也不留下任何交接记录。
                    //
                    // 死循环保护不受影响：交接函数在返回前一定把在途集合清空，
                    // 所以下一轮不会再次认为「还有人在跑」而重新等待。
                    return BackgroundWaitOutcome::TimedOut;
                }
            }
        }
    }

    /// 等待预算耗尽时，为仍未交回终态的后台子代理生成确定性 Timeout 交接包并写进主会话上下文。
    ///
    /// 取出在途编号与标记放弃在同一把队列锁内原子完成：之后到达的真实终态
    /// 不再触发新一轮主代理回合，结果仍可在任务记录与 `TaskOutput` 中查到。
    /// 返回实际写入主会话的交接包数量；为 0 表示超时时刻没有仍在途的任务
    /// （例如子代理恰好在等待结束的同一时刻完成，其真实通知已进入队列），
    /// 调用方据此如实提示，不得声称已注入交接包。
    pub(crate) async fn deliver_abandoned_subagent_timeouts(
        &self,
        messages: &mut Vec<StarMessage>,
    ) -> usize {
        use crate::agent::subagent::handoff::{build_handoff, HandoffContext};
        use crate::agent::subagent::notification::{
            NotificationStatus, NotificationUsage, TaskNotification,
        };
        use crate::core::agents::HandoffStatus;

        let Some(ref queue) = self.async_notification_queue else {
            return 0;
        };
        let inflight: Vec<String> = {
            let mut guard = queue.lock().await;
            let ids = guard.inflight_ids();
            guard.abandon_inflight();
            ids
        };
        if inflight.is_empty() {
            return 0;
        }
        let mut delivered = 0usize;
        for id in inflight {
            let snap = match self.config.runtime_subagent_tasks() {
                Some(tasks) => tasks.lock().await.get(&id),
                None => None,
            };
            // 若快照已经完成（竞态），不伪造超时。
            if snap.as_ref().is_some_and(|t| t.status.is_some()) {
                continue;
            }
            let partial_messages = snap
                .as_ref()
                .and_then(|t| t.progress.as_ref())
                .and_then(|p| p.partial_messages.lock().ok().map(|m| m.clone()))
                .unwrap_or_default();
            let turns = snap
                .as_ref()
                .and_then(|t| t.progress.as_ref())
                .map(|p| p.turns_used.load(std::sync::atomic::Ordering::SeqCst))
                .unwrap_or(0);
            let reqs = snap
                .as_ref()
                .and_then(|t| t.progress.as_ref())
                .map(|p| p.requests_made.load(std::sync::atomic::Ordering::SeqCst))
                .unwrap_or(0);
            let desc = snap
                .as_ref()
                .map(|t| t.description.clone())
                .unwrap_or_else(|| id.clone());
            // 取消仍卡死的子代理，防止主代理收工后子任务变成孤儿。
            if let Some(tasks) = self.config.runtime_subagent_tasks() {
                let _ = tasks.lock().await.request_stop(&id);
            }
            let handoff = build_handoff(HandoffContext {
                task_id: id.clone(),
                attempt: snap.as_ref().map(|t| t.attempt).unwrap_or(1),
                resumed_from: None,
                origin_task_id: Some(id.clone()),
                remaining_turn_budget: None,
                status: HandoffStatus::Timeout,
                reason: format!("Background task '{desc}' did not report back within the main-agent wait budget; lead abandoned the wait and requested cancellation. Partial evidence retained below."),
                messages: partial_messages,
                streamed_text: String::new(),
                turns_used: turns,
                max_rounds: 0,
                requests_used: reqs,
                request_budget: None,
                tool_use_count: 0,
                total_tokens: 0,
                duration_ms: 0,
                checkpoint_saved: false,

                is_explorer: false,
            });
            let notification = TaskNotification {
                task_id: id.clone(),
                tool_use_id: None,
                run_id: None,
                status: NotificationStatus::Killed,
                summary: desc,
                result: handoff.render_for_main(),
                usage: NotificationUsage {
                    total_tokens: handoff.total_tokens as u64,
                    tool_uses: handoff.tool_use_count as u64,
                    duration_ms: 0,
                },
                entries: Vec::new(),
                agent_type: Some("Agent".to_string()),
                name: None,
                handoff: Some(handoff.clone()),
            };
            messages.push(notification.to_message());
            self.emit_direct_chunk(crate::types::StreamingChunk::agent_task_update(
                notification.ui_payload(),
            ));
            delivered += 1;
        }
        delivered
    }

    /// 会话/headless 关闭：取消所有仍在运行的子任务并等待短暂收尾，确保关闭后不会复活或留下孤儿流。
    pub(crate) async fn shutdown_background_subagents(&self, grace_ms: u64) {
        if let Some(tasks) = self.config.runtime_subagent_tasks() {
            {
                tasks.lock().await.shutdown_all();
            }
            let start = tokio::time::Instant::now();
            while start.elapsed() < std::time::Duration::from_millis(grace_ms) {
                let still_running = {
                    let guard = tasks.lock().await;
                    guard.list().into_iter().any(|t| t.is_executing())
                };
                if !still_running {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }

    /// 注入 steering 队列：运行中插入的需求从这里进对话。
    pub fn set_steering_queue(
        &mut self,
        queue: Arc<crate::agent::messaging::AsyncMessageQueue<(u64, crate::types::UserInput)>>,
    ) {
        self.steering_queue = Some(queue);
    }

    /// 注入 Agent 间消息 hub，并登记本 agent 的身份（mailbox 键）。
    ///
    /// lead 用 [`LEAD_IDENTITY`]（`"lead"`），命名 worker 用它的 name，
    /// 匿名后台 worker 用 agent_id。见 `docs/03-agent-messaging.md` §4。
    pub fn set_agent_hub(
        &mut self,
        hub: crate::agent::messaging::SharedAgentRouter,
        identity: impl Into<String>,
    ) {
        self.agent_hub = Some(hub);
        self.hub_identity = Some(identity.into());
    }

    pub fn set_approval_mode(&mut self, mode: crate::types::ApprovalMode) {
        crate::utils::logging::append_debug_log_line(&format!(
            "[AGENT] Approval mode changed: {:?}",
            mode
        ));
        self.approval_mode = mode;
    }

    pub fn get_approval_mode(&self) -> crate::types::ApprovalMode {
        self.approval_mode.clone()
    }

    pub async fn refresh_mcp_tools(&self) {
        let Some(mcp_manager) = self.runtime_mcp_manager() else {
            return;
        };
        let Some(tool_registry) = self.runtime_tool_registry() else {
            return;
        };

        crate::tools::mcp_tool::sync_registry(&mcp_manager, &tool_registry).await;
    }

    pub async fn refresh_plugin_tools(&self) {
        let Some(tool_registry) = self.runtime_tool_registry() else {
            return;
        };

        match crate::core::plugins::discover_plugin_tools(self.config.project_root()).await {
            Ok(resolved_tools) => {
                let declarative_tools =
                    crate::core::plugins::build_plugin_declarative_tools(resolved_tools);
                let skipped = tool_registry.sync_plugin_tools(declarative_tools);
                crate::utils::logging::append_debug_log_line(&format!(
                    "[PluginTools] Synced plugin tools (skipped={})",
                    skipped.len()
                ));
            }
            Err(error) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[PluginTools] Failed to refresh plugin tools: {}",
                    error
                ));
            }
        }
    }

    /// Move the agent to a new project root after the UI has validated the
    /// path. This runs on the worker thread and updates all process-scoped and
    /// agent-scoped state in one place.
    pub async fn change_working_directory(&mut self, path: &std::path::Path) -> Result<(), String> {
        let actual = crate::core::utils::paths::set_current_dir(path)?;
        self.config.hook_once_ledger.cancel_pending().await;
        self.config.hook_once_ledger.take_notes();
        self.config.set_session_hook_root(actual.clone())?;

        // Memory and project context are resolved per project. Reset the
        // lazy-init marker so the next turn rebuilds the watcher, plugin tools
        // and context components against the new root.
        self.memory_manager = crate::core::memory::MemoryManager::new(&actual);
        self.context_engine_initialized = false;
        self.tool_schema_len_cache.clear();
        self.refresh_plugin_tools().await;

        crate::utils::logging::append_agent_log_line(&format!(
            "[CWD] Session moved to {}",
            actual.display()
        ));
        // 工作目录真的换过去了才发 CwdChanged；hook 出错不影响切换结果。
        crate::runtime::hooks::emit_lifecycle_hook(
            Some(actual.as_path()),
            crate::core::hooks::store::ManagedHookEvent::CwdChanged,
            "",
            "cwd_changed",
            None,
            Some(&serde_json::json!({ "path": actual.display().to_string() }).to_string()),
            &self.config.hook_once_ledger,
        )
        .await;
        Ok(())
    }

    pub fn model(&self) -> String {
        self.client.model.clone()
    }

    /// 当前 Agent 的嵌套深度（0 = 顶层会话）
    pub fn recursion_depth(&self) -> usize {
        self.config.recursion_depth
    }

    pub(crate) fn runtime_tool_registry(&self) -> Option<Arc<crate::core::tools::ToolRegistry>> {
        self.config.runtime_tool_registry()
    }

    pub(crate) fn runtime_message_bus(
        &self,
    ) -> Option<Arc<crate::core::confirmation_bus::MessageBus>> {
        self.config.runtime_message_bus()
    }

    pub(crate) fn runtime_mcp_manager(&self) -> Option<Arc<crate::core::mcp::MCPManager>> {
        self.config.runtime_mcp_manager()
    }

    pub(crate) fn runtime_global_state(&self) -> Option<Arc<crate::core::state::GlobalState>> {
        self.config.runtime_global_state()
    }

    pub fn set_model(&mut self, model: &str) {
        self.client.set_model(model);
    }

    pub fn switch_provider(
        &mut self,
        model: &str,
        base_url: &str,
        api_key: &str,
        is_openai_compatible: Option<bool>,
        provider_id: Option<String>,
    ) {
        self.client
            .switch_provider(model, base_url, api_key, is_openai_compatible, provider_id);
    }

    pub fn get_client(&self) -> StarClient {
        self.client.clone()
    }

    /// 用 worker 已解析的会话策略重新配置所有上下文敏感组件。
    /// 此方法只在逻辑用户回合的边界调用，因此不会改变正在进行的工具循环。
    pub fn apply_runtime_snapshot(
        &mut self,
        context_policy: crate::core::context_policy::ResolvedContextPolicy,
        thinking_effort: crate::types::ThinkingEffort,
    ) {
        let compact_config =
            crate::agent::compact::CompactConfig::from_context_policy(&context_policy);
        self.context_compressor = ContextCompressor::from_context_policy(&context_policy);
        self.compact_manager = crate::agent::compact::CompactManager::new(compact_config);
        self.reactive_compact_manager =
            crate::agent::compact::reactive_compact::ReactiveCompactManager::new();
        self.context_policy = context_policy;
        self.thinking_effort = thinking_effort.clone();
        self.tool_executor
            .set_agent_parent_thinking_effort(thinking_effort);
    }

    pub fn context_policy(&self) -> &crate::core::context_policy::ResolvedContextPolicy {
        &self.context_policy
    }

    /// 获取压缩管理器的引用
    pub fn compact_manager(&self) -> &crate::agent::compact::CompactManager {
        &self.compact_manager
    }

    pub async fn execute_tool_calls(
        &mut self,
        tool_calls: Vec<crate::types::StarToolCall>,
    ) -> Vec<crate::types::ToolResult> {
        if tool_calls.iter().any(|call| {
            matches!(
                crate::core::tools::constants::resolve_registered_tool_name(&call.function.name),
                "Agent" | "Skill" | "WorkflowTool"
            )
        }) {
            self.tool_executor
                .set_agent_parent_context(&self.session_messages);
            self.tool_executor.set_agent_parent_client(&self.client);
        }
        let names: Vec<String> = tool_calls
            .iter()
            .map(|call| call.function.name.clone())
            .collect();
        let results = if tool_calls.len() > 1 {
            self.streaming_executor
                .execute_partitioned(tool_calls, self.abort_token.clone())
                .await
        } else {
            self.tool_executor
                .execute_batch(tool_calls, None, self.abort_token.clone())
                .await
        };
        // 一批工具跑完后补发 PostToolBatch：让 hook 能对"这一轮工具"整体做事
        // （审计、汇总），而不必逐个工具挂 PostToolUse。
        if let Some(root) = self.config.session_hook_root().ok() {
            crate::runtime::hooks::emit_lifecycle_hook(
                Some(root.as_path()),
                crate::core::hooks::store::ManagedHookEvent::PostToolBatch,
                "",
                "after_tool_batch",
                None,
                Some(&serde_json::json!(names).to_string()),
                &self.config.hook_once_ledger,
            )
            .await;
        }
        results
    }

    pub fn is_bypass_mode_disabled(&self) -> bool {
        self.config.is_bypass_mode_disabled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn child_model_switches_cannot_consume_lead_or_sibling_requests() {
        use crate::agent::model_switch::{new_cell, publish, take, PendingModelSwitch};
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::new(crate::core::config::ConfigParameters {
            target_dir: dir.path().to_path_buf(),
            ..Default::default()
        });
        let registry = Arc::new(crate::core::tools::ToolRegistry::new(Arc::new(
            config.clone(),
        )));
        let bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::policy_engine::PolicyEngine::new(Default::default()),
            false,
        ));
        let lead_cell = new_cell();
        config.install_runtime_services(
            crate::core::config::RuntimeServices::new(
                Some(registry),
                bus,
                None,
                Arc::new(crate::core::state::GlobalState::new()),
            )
            .with_model_switch_cell(lead_cell.clone()),
        );
        let client = StarClient::new("", None, None, None, None);
        let lead = Agent::new(client.clone(), Arc::new(config.clone()));
        let lead_registry = lead.runtime_tool_registry().unwrap();
        let lead_runner = lead_registry.get_tool("Agent").unwrap();
        let lead_workflow = lead_registry.get_tool("WorkflowTool").unwrap();
        let lead_generation = lead_registry.generation();
        config.recursion_depth = 1;
        let first = Agent::new(client.clone(), Arc::new(config.clone()));
        let second = Agent::new(client, Arc::new(config));
        let first_registry = first.runtime_tool_registry().unwrap();
        let second_registry = second.runtime_tool_registry().unwrap();
        assert!(!Arc::ptr_eq(&lead_registry, &first_registry));
        assert!(!Arc::ptr_eq(&first_registry, &second_registry));
        assert!(Arc::ptr_eq(
            &lead_runner,
            &lead_registry.get_tool("Agent").unwrap()
        ));
        assert!(Arc::ptr_eq(
            &lead_workflow,
            &lead_registry.get_tool("WorkflowTool").unwrap()
        ));
        assert!(!Arc::ptr_eq(
            &lead_runner,
            &first_registry.get_tool("Agent").unwrap()
        ));
        assert!(!Arc::ptr_eq(
            &first_registry.get_tool("Agent").unwrap(),
            &second_registry.get_tool("Agent").unwrap()
        ));
        assert_eq!(lead_registry.generation(), lead_generation);
        assert_eq!(first_registry.get_config().recursion_depth, 1);
        assert!(Arc::ptr_eq(
            &lead.config.runtime_message_bus().unwrap(),
            &first.config.runtime_message_bus().unwrap()
        ));
        assert!(Arc::ptr_eq(
            &first.model_switch_cell,
            &first.config.runtime_model_switch_cell().unwrap()
        ));
        let fresh_loop = Agent::new(first.client.clone(), first.config.clone());
        assert!(Arc::ptr_eq(
            &first.model_switch_cell,
            &fresh_loop.model_switch_cell
        ));
        assert!(Arc::ptr_eq(
            &fresh_loop.model_switch_cell,
            &fresh_loop.config.runtime_model_switch_cell().unwrap()
        ));
        assert!(Arc::ptr_eq(&lead.model_switch_cell, &lead_cell));
        publish(
            &lead_cell,
            PendingModelSwitch {
                model: "lead-next".into(),
                provider_id: None,
            },
        )
        .await;
        publish(
            &first.model_switch_cell,
            PendingModelSwitch {
                model: "first-next".into(),
                provider_id: None,
            },
        )
        .await;
        assert!(take(&second.model_switch_cell).await.is_none());
        assert_eq!(
            take(&first.model_switch_cell).await.unwrap().model,
            "first-next"
        );
        assert!(take(&first.model_switch_cell).await.is_none());
        assert_eq!(
            take(&lead.model_switch_cell).await.unwrap().model,
            "lead-next"
        );
    }

    #[tokio::test]
    async fn custom_agent_restrictions_survive_registry_isolation() {
        use crate::core::{
            agents::{SubAgentRequest, SubagentType},
            config::{ConfigParameters, RuntimeServices},
        };
        let dir = tempfile::tempdir().unwrap();
        let agents = dir.path().join(".star/agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("isolation-fixture.md"), "---\nname: isolation-fixture\ntools: Read, Write, Bash\ndisallowedTools: Bash\n---\nInspect only.\n").unwrap();
        let mut config = Config::new(ConfigParameters {
            target_dir: dir.path().to_owned(),
            core_tools: Some(vec!["Read".into(), "Write".into(), "Bash".into()]),
            exclude_tools: Some(vec!["Write".into()]),
            ..Default::default()
        });
        let registry = Arc::new(crate::core::tools::ToolRegistry::new(Arc::new(
            config.clone(),
        )));
        let bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        config.install_runtime_services(RuntimeServices::new(
            Some(registry),
            bus,
            None,
            Arc::new(crate::core::state::GlobalState::new()),
        ));
        let client = StarClient::new("", None, None, None, None);
        let lead = Agent::new(client.clone(), Arc::new(config.clone()));
        let parent_registry = lead.runtime_tool_registry().unwrap();
        config.recursion_depth = 1;
        let mut request = SubAgentRequest::new("inspect");
        request.subagent_type = SubagentType::Custom("isolation-fixture".into());
        crate::agent::skills::custom::configure_custom_agent(&mut request, &mut config, dir.path())
            .await
            .unwrap();
        let mut child = Agent::new(client, Arc::new(config));
        let definitions = child.tool_executor.get_tool_definitions();
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].function.name, "Read");
        for name in ["Write", "Bash"] {
            let result = child
                .execute_tool_calls(vec![crate::types::StarToolCall {
                    id: format!("restricted-{name}"),
                    call_type: "function".into(),
                    function: crate::types::StarToolCallFunction {
                        name: name.into(),
                        arguments: "{}".into(),
                    },
                }])
                .await;
            assert!(!result[0].success);
            assert!(result[0]
                .error
                .as_deref()
                .unwrap()
                .contains("unavailable for this sub-agent"));
            assert!(parent_registry.get_tool(name).is_some());
        }
    }

    #[tokio::test]
    async fn public_tool_batches_receive_the_current_abort_token() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::new(crate::core::config::ConfigParameters {
            target_dir: dir.path().to_path_buf(),
            ..Default::default()
        });
        let registry = Arc::new(crate::core::tools::ToolRegistry::new(Arc::new(
            config.clone(),
        )));
        let bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::policy_engine::PolicyEngine::new(Default::default()),
            false,
        ));
        config.install_runtime_services(crate::core::config::RuntimeServices::new(
            Some(registry),
            bus,
            None,
            Arc::new(crate::core::state::GlobalState::new()),
        ));
        let mut agent = Agent::new(
            StarClient::new("", None, None, None, None),
            Arc::new(config),
        );
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        agent.abort_token = Some(token);
        for count in [1, 2] {
            let calls = (0..count)
                .map(|i| crate::types::StarToolCall {
                    id: format!("cancelled-{i}"),
                    call_type: "function".into(),
                    function: crate::types::StarToolCallFunction {
                        name: "Read".into(),
                        arguments: "{}".into(),
                    },
                })
                .collect();
            let results = agent.execute_tool_calls(calls).await;
            assert_eq!(results.len(), count);
            for result in results {
                assert!(!result.success);
                assert!(result
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("cancelled"));
            }
        }
    }

    #[test]
    fn only_the_lead_consumes_background_subagent_notifications() {
        // lead 消费 —— 主 agent 必须能拿到 `<task-notification>`。
        assert!(consumes_subagent_notifications(0));

        // 子代理不消费。通知队列是进程级单例，子代理 drain 一次，主 agent
        // 的通知就没了（本次事故的根因）。
        assert!(!consumes_subagent_notifications(1));
        assert!(!consumes_subagent_notifications(2));
        assert!(!consumes_subagent_notifications(3));
    }

    fn waiting_agent(root: &std::path::Path) -> Agent {
        let mut config = Config::new(crate::core::config::ConfigParameters {
            target_dir: root.to_path_buf(),
            ..Default::default()
        });
        let registry = Arc::new(crate::core::tools::ToolRegistry::new(Arc::new(
            config.clone(),
        )));
        let bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::policy_engine::PolicyEngine::new(Default::default()),
            false,
        ));
        config.install_runtime_services(crate::core::config::RuntimeServices::new(
            Some(registry),
            bus,
            None,
            Arc::new(crate::core::state::GlobalState::new()),
        ));
        let mut agent = Agent::new(
            StarClient::new("", None, None, None, None),
            Arc::new(config),
        );
        let mut notifications = NotificationQueue::new();
        notifications.mark_spawned("still-running");
        agent.set_notification_queue(Arc::new(Mutex::new(notifications)));
        agent.set_steering_queue(Arc::new(crate::agent::messaging::AsyncMessageQueue::new()));
        agent.steering_signal = Some(Arc::new(tokio::sync::Notify::new()));
        agent
    }

    #[tokio::test]
    async fn background_wait_handles_input_queued_before_wait_without_consuming_it() {
        let root = tempfile::tempdir().unwrap();
        let agent = waiting_agent(root.path());
        let queue = agent.steering_queue.as_ref().unwrap();
        queue
            .enqueue((42, "Focus on registration".to_string().into()))
            .unwrap();
        assert_eq!(
            agent.wait_for_background_subagents().await,
            BackgroundWaitOutcome::GotInput
        );
        assert_eq!(queue.try_next().unwrap().0, 42);
        assert!(agent.has_inflight_subagents().await);
    }

    #[tokio::test]
    async fn background_wait_wakes_for_steering_and_ignores_stale_notify() {
        let root = tempfile::tempdir().unwrap();
        let agent = waiting_agent(root.path());
        let signal = agent.steering_signal.as_ref().unwrap();
        signal.notify_one();
        let wait = agent.wait_for_background_subagents();
        tokio::pin!(wait);
        // 空许可不能凭空触发一次 provider turn；轮询进入真正等待后再投递输入。
        assert!(futures::poll!(&mut wait).is_pending());
        tokio::task::yield_now().await;
        assert!(futures::poll!(&mut wait).is_pending());
        agent
            .steering_queue
            .as_ref()
            .unwrap()
            .enqueue((43, "Stop investigating unrelated files".to_string().into()))
            .unwrap();
        signal.notify_one();
        let outcome = tokio::time::timeout(std::time::Duration::from_millis(100), &mut wait)
            .await
            .expect("Notify should wake before the 500ms fallback tick");
        assert_eq!(outcome, BackgroundWaitOutcome::GotInput);
        assert_eq!(
            agent.steering_queue.as_ref().unwrap().try_next().unwrap().0,
            43
        );
    }

    #[tokio::test]
    async fn background_wait_handles_mail_and_abort_without_abandoning_children() {
        let root = tempfile::tempdir().unwrap();
        let mut agent = waiting_agent(root.path());
        let hub = Arc::new(Mutex::new(crate::agent::messaging::AgentRouter::new()));
        agent.set_agent_hub(hub.clone(), "lead");
        // 使用真实投递 API，等待只观察当前身份邮箱，不提前消费来信。
        hub.lock().await.register_entry("worker", "worker", None);
        hub.lock().await.register_entry("lead", "lead", None);
        hub.lock().await.deliver(
            crate::agent::messaging::AgentMessage::new("worker", "Findings ready", "result"),
            "lead",
            "worker",
        );
        assert_eq!(
            agent.wait_for_background_subagents().await,
            BackgroundWaitOutcome::GotInput
        );
        assert_eq!(hub.lock().await.pending_count("lead"), 1);
        agent.abort_flag = Some(Arc::new(std::sync::atomic::AtomicBool::new(true)));
        assert_eq!(
            agent.wait_for_background_subagents().await,
            BackgroundWaitOutcome::Aborted
        );
        assert!(agent.has_inflight_subagents().await);
    }

    fn completed(task_id: &str) -> crate::agent::subagent::notification::TaskNotification {
        crate::agent::subagent::notification::TaskNotification {
            task_id: task_id.to_string(),
            tool_use_id: None,
            run_id: None,
            status: crate::agent::subagent::notification::NotificationStatus::Completed,
            summary: "done".to_string(),
            result: "result".to_string(),
            usage: crate::agent::subagent::notification::NotificationUsage {
                total_tokens: 1,
                tool_uses: 1,
                duration_ms: 1,
            },
            entries: Vec::new(),
            agent_type: None,
            name: None,
            handoff: None,
        }
    }

    #[test]
    fn the_lead_keeps_waiting_while_a_subagent_is_still_running() {
        // 子代理还在跑 → 还得等（返回 None = 继续等）。
        let mut q = NotificationQueue::new();
        q.mark_spawned("agent-live");
        assert_eq!(background_wait_signal(&mut q), None);
    }

    #[test]
    fn the_wait_ends_when_a_notification_arrives() {
        // 终态入队 → 等待结束，下一轮 drain 会注入，模型可以汇总。
        let mut q = NotificationQueue::new();
        q.mark_spawned("agent-live");
        q.enqueue(completed("agent-live"));
        assert_eq!(
            background_wait_signal(&mut q),
            Some(BackgroundWaitOutcome::GotNotifications)
        );
    }

    #[test]
    fn the_wait_gives_up_when_nothing_is_running_and_nothing_is_pending() {
        // 没有在跑的、也没有通知可取 → 没有可汇总的东西，收工。
        //
        // 这一条是**死循环的闸门**：若这里返回 None（继续等），调用方会
        // `continue` 进下一轮，模型又 Done → 又等 → 又超时 → 无限循环。
        let mut q = NotificationQueue::new();
        assert_eq!(
            background_wait_signal(&mut q),
            Some(BackgroundWaitOutcome::TimedOut)
        );
    }

    #[test]
    fn a_drained_queue_ends_the_wait_instead_of_looping_forever() {
        // 通知被别的消费者取走了 → 队列空、也没有在跑的 → 收工。
        let mut q = NotificationQueue::new();
        q.mark_spawned("agent-live");
        q.enqueue(completed("agent-live"));
        let _drained = q.drain_for_next_turn();
        assert_eq!(
            background_wait_signal(&mut q),
            Some(BackgroundWaitOutcome::TimedOut)
        );
    }

    /// 带共享任务注册表的等待用 agent：交接函数要靠它读取任务描述并请求取消。
    fn waiting_agent_with_tasks(
        root: &std::path::Path,
    ) -> (
        Agent,
        Arc<Mutex<crate::agent::subagent::tasks::SubagentTasks>>,
    ) {
        let tasks = Arc::new(Mutex::new(
            crate::agent::subagent::tasks::SubagentTasks::default(),
        ));
        let mut config = Config::new(crate::core::config::ConfigParameters {
            target_dir: root.to_path_buf(),
            ..Default::default()
        });
        let registry = Arc::new(crate::core::tools::ToolRegistry::new(Arc::new(
            config.clone(),
        )));
        let bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::policy_engine::PolicyEngine::new(Default::default()),
            false,
        ));
        config.install_runtime_services(
            crate::core::config::RuntimeServices::new(
                Some(registry),
                bus,
                None,
                Arc::new(crate::core::state::GlobalState::new()),
            )
            .with_subagent_tasks(tasks.clone()),
        );
        let mut agent = Agent::new(
            StarClient::new("", None, None, None, None),
            Arc::new(config),
        );
        agent.set_steering_queue(Arc::new(crate::agent::messaging::AsyncMessageQueue::new()));
        agent.steering_signal = Some(Arc::new(tokio::sync::Notify::new()));
        (agent, tasks)
    }

    /// 超时后：仍在途的子代理必须被请求取消，并留下 Timeout 交接包；
    /// 交接之后在途集合必须为空，否则下一轮又会重新等待。
    ///
    /// 回归：等待层曾在超时分支里先清空在途集合，交接函数只能拿到空列表，
    /// 结果既不取消子代理，也不生成交接包，而界面仍提示「已注入」。
    #[tokio::test]
    async fn wait_timeout_cancels_stuck_subagent_and_delivers_timeout_handoff() {
        let root = tempfile::tempdir().unwrap();
        let (mut agent, tasks) = waiting_agent_with_tasks(root.path());
        let queue = Arc::new(Mutex::new(NotificationQueue::new()));
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stuck = "agent-stuck";
        {
            let mut guard = tasks.lock().await;
            guard.register(
                stuck,
                "trace the retry path".to_string(),
                root.path().join("stuck.txt"),
            );
            guard.attach_cancel(stuck, cancel.clone());
        }
        queue.lock().await.mark_spawned(stuck);
        agent.set_notification_queue(queue.clone());

        assert_eq!(
            agent.wait_for_background_subagents_with_timeout(0).await,
            BackgroundWaitOutcome::TimedOut
        );

        let mut messages = Vec::new();
        let delivered = agent
            .deliver_abandoned_subagent_timeouts(&mut messages)
            .await;

        assert_eq!(delivered, 1, "one stuck subagent must produce one handoff");
        assert_eq!(messages.len(), 1);
        let body = messages[0].content.as_deref().unwrap_or_default();
        assert!(body.contains("<task-notification>"), "{body}");
        assert!(body.contains("<status>timeout</status>"), "{body}");
        assert!(
            body.contains("did not report back within the main-agent wait budget"),
            "{body}"
        );
        assert!(
            cancel.load(std::sync::atomic::Ordering::SeqCst),
            "the stuck subagent must be asked to stop"
        );
        assert!(
            !queue.lock().await.has_inflight(),
            "abandoned tasks must not be waited for again on the next turn"
        );
    }

    /// 超时那一刻已没有在途任务：不得声称注入过交接包。
    #[tokio::test]
    async fn wait_timeout_without_inflight_tasks_delivers_no_handoff() {
        let root = tempfile::tempdir().unwrap();
        let (mut agent, _tasks) = waiting_agent_with_tasks(root.path());
        agent.set_notification_queue(Arc::new(Mutex::new(NotificationQueue::new())));

        assert_eq!(
            agent.wait_for_background_subagents_with_timeout(0).await,
            BackgroundWaitOutcome::TimedOut
        );
        let mut messages = Vec::new();
        assert_eq!(
            agent
                .deliver_abandoned_subagent_timeouts(&mut messages)
                .await,
            0
        );
        assert!(messages.is_empty());
    }

    /// 主代理（lead）必须在路由里有条目：子代理发给 `lead` 的消息能被投递，
    /// 并由主代理从自己的邮箱读出。
    ///
    /// 回归：lead 只设置过 `hub_identity`，从未调用 `register_entry`，
    /// 于是 `SendMessage(target_agent="lead")` 返回 `UnknownTarget`。
    #[tokio::test]
    async fn lead_is_registered_in_the_message_router_and_receives_worker_reports() {
        let root = tempfile::tempdir().unwrap();
        let mut config = Config::new(crate::core::config::ConfigParameters {
            target_dir: root.path().to_path_buf(),
            ..Default::default()
        });
        // 走生产装配路径：hub 由这里创建，lead 条目也在这一步登记。
        let bootstrap =
            crate::core::config::runtime_bootstrap::build_runtime_services(&config, None)
                .await
                .expect("runtime services bootstrap");
        let hub = bootstrap
            .services
            .agent_hub()
            .expect("bootstrap creates a message hub");
        config.install_runtime_services(bootstrap.services);

        // 主代理经真实构造路径接入 hub，身份应为 lead。
        let mut agent = Agent::new(
            StarClient::new("", None, None, None, None),
            Arc::new(config),
        );
        assert_eq!(
            agent.hub_identity.as_deref(),
            Some(crate::agent::messaging::LEAD_IDENTITY)
        );
        agent.set_steering_queue(Arc::new(crate::agent::messaging::AsyncMessageQueue::new()));

        // 一个子代理身份向 lead 回报。
        hub.lock()
            .await
            .register_entry("worker-1", "agent-w1", None);
        let delivery = hub.lock().await.deliver(
            crate::agent::messaging::AgentMessage::new(
                "worker-1",
                "found the caller",
                "caller found",
            ),
            crate::agent::messaging::LEAD_IDENTITY,
            "worker-1",
        );
        assert!(
            matches!(
                delivery,
                crate::agent::messaging::Delivery::Delivered { .. }
            ),
            "a message addressed to lead must be delivered, got {delivery:?}"
        );

        // 主代理在 turn 边界从自己的邮箱读出这条消息。
        let drained = hub
            .lock()
            .await
            .drain(crate::agent::messaging::LEAD_IDENTITY);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].from, "worker-1");
        assert_eq!(drained[0].content, "found the caller");
    }
}

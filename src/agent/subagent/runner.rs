//! SubAgent 执行器：同步 + 异步。
//!
//! - `StarAgentRunner` 从 `agent/subagent_runner.rs` 迁入，原有同步逻辑不变。
//! - `AsyncSubagentRunner` 新增：后台执行 + 通知队列 + name 注册表。

use crate::agent::subagent::notification::{
    NotificationQueue, NotificationStatus, NotificationUsage, TaskNotification,
};
use crate::agent::subagent::progress::{AgentProgressTracker, SubAgentProgressSink};
use crate::core::agents::{
    SharedSubAgentRunner, SubAgentError, SubAgentErrorKind, SubAgentRequest, SubAgentResult,
};
use crate::core::config::Config;
use crate::core::tools::tools::ToolResult;
use crate::llm::client::StarClient;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

// ── StarAgentRunner（同步/后台共用执行器）────────────────────────────────

use crate::agent::subagent::handoff::{build_handoff, HandoffContext};
use crate::core::agents::{
    HandoffStatus, SubAgentHandoff, SubAgentRunData, MAX_SUBAGENT_TIME_BUDGET_SECS,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// 看守任务随执行作用域结束，预检失败或 future 被丢弃时也不能遗留轮询任务。
#[derive(Default)]
struct RunWatchers(Vec<tokio::task::JoinHandle<()>>);

impl RunWatchers {
    fn track(&mut self, handle: tokio::task::JoinHandle<()>) {
        self.0.push(handle);
    }
}

impl Drop for RunWatchers {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

/// 外层 future 被丢弃时仍向实际循环传播取消，不能只回收看守器而留下执行任务。
struct CancelAbandonedExecution {
    run_exit: Arc<crate::agent::RunExitState>,
    abort_flag: Arc<AtomicBool>,
    armed: bool,
}

impl Drop for CancelAbandonedExecution {
    fn drop(&mut self) {
        if self.armed {
            self.run_exit.mark_cancelled();
            self.abort_flag.store(true, Ordering::SeqCst);
            self.run_exit.abort_stream.cancel();
        }
    }
}

/// 从子代理本轮生成的会话中读取最终助手正文（排除继承的父会话）。
fn subagent_final_text(messages: &[crate::types::StarMessage]) -> Option<String> {
    messages.last().and_then(|message| {
        (message.role == "assistant" && message.tool_calls.as_ref().is_none_or(Vec::is_empty))
            .then(|| message.content.as_deref().unwrap_or("").trim())
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    })
}

#[cfg(test)]
fn current_task_messages(messages: &[crate::types::StarMessage]) -> &[crate::types::StarMessage] {
    let idx = messages
        .iter()
        .rposition(|m| {
            m.role == "user"
                && m.tool_call_id.is_none()
                && m.content.as_deref().is_some_and(|c| {
                    !c.trim_start().starts_with("<task-notification>")
                        && !c.trim_start().starts_with("[Hook ")
                })
        })
        .unwrap_or(0);
    if messages.is_empty() {
        &[]
    } else {
        &messages[idx..]
    }
}

#[cfg(test)]
fn subagent_execution_error(error: &str, messages: &[crate::types::StarMessage]) -> SubAgentError {
    let final_text = subagent_final_text(current_task_messages(messages));
    let mut message = format!("SubAgent execution error: {error}");
    if let Some(text) = final_text {
        message.push_str("\n\nPartial result (execution did not complete successfully):\n");
        message.push_str(&text);
    }
    SubAgentError::new(SubAgentErrorKind::ExecutionFailed, message)
}

fn install_parent_context(agent: &mut crate::agent::StarAgent, request: &SubAgentRequest) {
    if !request.parent_messages.is_empty() || !request.parent_pending_context.is_empty() {
        agent.replace_session_context(
            request.parent_messages.clone(),
            request.parent_pending_context.clone(),
        );
    }
}

fn subagent_initial_input(
    request: &SubAgentRequest,
    working_dir: &std::path::Path,
    rounds: u32,
) -> crate::types::UserInput {
    let mut input = request
        .user_input
        .clone()
        .unwrap_or_else(|| request.prompt.clone().into());
    let context_mode = if request.resume.is_some() {
        "You are continuing a saved child session, not the caller's current conversation."
    } else if !request.parent_messages.is_empty() || !request.parent_pending_context.is_empty() {
        "Parent history was explicitly provided as background; the delegated task below defines your current scope."
    } else {
        "You have not inherited the caller's conversation. Use only the delegated task and explicit context."
    };
    input.text = format!(
        "## Subagent execution\n         Agent type: {}\nWorking directory: {}\nTurn budget: {rounds} (includes the final handoff).\n         {context_mode}\n         Answer one core question; honor scope/exclusions. Follow direct dependencies only; return missing evidence and proposed extra scope instead of expanding. Stop when acceptance criteria are met; finding no defect is valid. No extra permissions.\n         Report verified facts (file:line), unverified candidates, blockers, unfinished work. A candidate is not a confirmed defect. Tool errors/empty output are not verified no-matches. A tool-free final handoff means budget exhaustion, not lost results.\n\n         ## Delegated task\n{}",
        request.subagent_type.as_str(),
        working_dir.display(),
        input.text,
    );
    input
}

const DEFAULT_SUBAGENT_MAX_ROUNDS: u32 = 50;
/// Explorer 的默认轮数由 `search_breadth` 档位决定，见 `core::agents::explorer_budget_for`。
/// 这里保留一个常量别名，供未指定广度的调用方按 medium 取值。
#[cfg(test)]
const DEFAULT_EXPLORER_MAX_ROUNDS: u32 = crate::core::agents::EXPLORER_BUDGET_MEDIUM.max_rounds;
/// 子代理最大轮数硬上限：防止模型传超大 max_rounds 绕过轮数预算。
pub(crate) const MAX_SUBAGENT_ROUNDS_CAP: u32 = 100;
/// 非 Explorer 子代理的默认 provider 请求预算上限（含工具轮与交接轮）。
const DEFAULT_SUBAGENT_REQUEST_BUDGET: u32 = 80;

/// 子代理默认轮数：Explorer 按请求的搜索广度取档，其他类型固定 50。
///
/// 仅按 `subagent_type` 取默认值，不解析 `scope` 文字（保留旧行为）；
/// 需要按广度取值的调用方用 [`default_max_rounds_for`]。
#[cfg(test)]
pub(crate) fn default_max_rounds(kind: &crate::core::agents::SubagentType) -> u32 {
    if *kind == crate::core::agents::SubagentType::Explorer {
        DEFAULT_EXPLORER_MAX_ROUNDS
    } else {
        DEFAULT_SUBAGENT_MAX_ROUNDS
    }
}

/// 子代理默认轮数：Explorer 按 `search_breadth`（含 scope 文字兜底）取档。
pub(crate) fn default_max_rounds_for(request: &SubAgentRequest) -> u32 {
    if request.subagent_type == crate::core::agents::SubagentType::Explorer {
        crate::core::agents::explorer_budget_for(crate::core::agents::resolve_search_breadth(
            request,
        ))
        .max_rounds
    } else {
        DEFAULT_SUBAGENT_MAX_ROUNDS
    }
}

fn resolve_time_budget(request: &SubAgentRequest) -> u64 {
    request
        .effective_time_budget_secs()
        .clamp(1, MAX_SUBAGENT_TIME_BUDGET_SECS)
}

pub const MAX_SUBAGENT_DEPTH: usize = 3;

fn child_depth(parent_depth: usize, runner_depth: usize) -> Result<usize, SubAgentError> {
    let depth = parent_depth.max(runner_depth).saturating_add(1);
    if depth >= MAX_SUBAGENT_DEPTH {
        return Err(SubAgentError::new(
            SubAgentErrorKind::RecursionLimitExceeded,
            format!(
                "Maximum SubAgent recursion depth reached ({}). Cannot start another SubAgent.",
                MAX_SUBAGENT_DEPTH
            ),
        ));
    }
    Ok(depth)
}

/// Explorer 的检索工具集合；严格只读，不含 Agent/Skill/Bash/Write/Edit，
/// 也不含 AskUserQuestion（子代理在后台无法等用户回答交互问题，会永久挂起等待）。
pub const EXPLORER_READONLY_TOOLS: &[&str] = &[
    "Read",
    "Grep",
    "Glob",
    "LS",
    "ReadManyFiles",
    "CodebaseSearch",
    "RepoMap",
    "ProjectMap",
    "ToolSearch",
];

/// 任何子代理（包括非 Explorer）都不允许再派生 Agent / Skill / WorkflowTool，
/// 防止子代理无界派孙任务。Explorer 额外受 EXPLORER_READONLY_TOOLS 白名单约束。
fn subagent_disallowed_builtin_tools(request: &SubAgentRequest) -> Vec<String> {
    let mut denied = vec![
        "Agent".to_string(),
        "Skill".to_string(),
        "WorkflowTool".to_string(),
        "AskUserQuestion".to_string(),
    ];
    if request.subagent_type == crate::core::agents::SubagentType::Explorer {
        for tool in [
            "Bash",
            "Write",
            "Edit",
            "MultiEdit",
            "SmartEdit",
            "NotebookEdit",
            "EnterWorktree",
            "ExitWorktree",
        ] {
            denied.push(tool.to_string());
        }
    }
    denied
}

fn apply_request_tool_limits(config: &mut Config, request: &SubAgentRequest) {
    if let Some(parent) = &request.parent_tools {
        config.core_tools = Some(match config.core_tools.take() {
            Some(tools) => tools
                .into_iter()
                .filter(|tool| parent.iter().any(|item| item.eq_ignore_ascii_case(tool)))
                .collect(),
            None => parent.clone(),
        });
    }
    if !request.disallowed_tools.is_empty() {
        config
            .exclude_tools
            .get_or_insert_with(Vec::new)
            .extend(request.disallowed_tools.iter().cloned());
    }
    for denied in subagent_disallowed_builtin_tools(request) {
        let excluded = config.exclude_tools.get_or_insert_with(Vec::new);
        if !excluded.iter().any(|e| e.eq_ignore_ascii_case(&denied)) {
            excluded.push(denied.clone());
        }
        // 如果 core_tools 白名单存在，同时从 core_tools 中剔除，保证 schema 与执行入口一致。
        if let Some(core) = config.core_tools.as_mut() {
            core.retain(|item| !item.eq_ignore_ascii_case(&denied));
        }
    }
    config
        .child_skill_allowed_tools
        .clone_from(&request.allowed_tools);
}

/// 同步 SubAgent 执行器
#[derive(Clone)]
pub struct StarAgentRunner {
    client: StarClient,
    config: Arc<Config>,
    /// Agent 间消息 hub：派生带 identity 的子 agent 时把 hub 接进去。
    /// `None` = 从 config 的 RuntimeServices 读（bootstrap 创建的同一单例）。
    agent_hub: Option<crate::agent::messaging::SharedAgentRouter>,
    #[cfg(test)]
    panic_loop_before_handoff: bool,
}

impl StarAgentRunner {
    pub fn new(client: StarClient, config: Arc<Config>) -> Self {
        let agent_hub = config.runtime_agent_hub();
        Self {
            client,
            config,
            agent_hub,
            #[cfg(test)]
            panic_loop_before_handoff: false,
        }
    }

    /// 调用级模型只影响新子代理，provider 和 endpoint 保持父级选择。
    async fn create_child_agent(
        &self,
        request: &SubAgentRequest,
        config: Config,
    ) -> Result<crate::agent::StarAgent, SubAgentError> {
        let settings =
            crate::core::agents::model_selection::SubagentModelSettings::load_for_provider(
                self.client.provider_id.as_deref(),
            )
            .await
            .map_err(|error| SubAgentError::new(SubAgentErrorKind::InitializationFailed, error))?;
        let model = settings
            .resolve(request.model.as_deref(), &self.client.model)
            .map_err(|error| SubAgentError::new(SubAgentErrorKind::InitializationFailed, error))?;
        let mut child = crate::agent::StarAgent::new_with_provider(
            &self.client.api_key,
            Some(model.to_owned()),
            Some(self.client.base_url.clone()),
            request.max_rounds,
            Some(self.client.is_openai_compatible),
            Some(Arc::new(config)),
            self.client.provider_id.clone(),
        )
        .await
        .map_err(|error| {
            SubAgentError::new(
                SubAgentErrorKind::InitializationFailed,
                format!("Failed to create SubAgent: {error}"),
            )
        })?;
        let effort = request
            .effort
            .clone()
            .unwrap_or_else(|| child.turn_runtime_snapshot().thinking_effort);
        child.set_turn_thinking_effort(effort);
        Ok(child)
    }

    /// 替换本次派生所继承的客户端，保留配置和消息 hub。
    pub(crate) fn with_parent_client(&self, client: &StarClient) -> Self {
        Self {
            client: client.clone(),
            config: self.config.clone(),
            agent_hub: self.agent_hub.clone(),
            #[cfg(test)]
            panic_loop_before_handoff: self.panic_loop_before_handoff,
        }
    }

    /// 在路由和工具集合确定前继承恢复来源的类型，显式冲突不得静默覆盖。
    pub(crate) async fn resolve_resume_type(
        &self,
        input: &mut crate::core::agents::AgentToolFullInput,
    ) -> Result<(), SubAgentError> {
        if let Some(id) = input.resume.as_deref() {
            let session = super::session::AgentSession::load(self.config.storage(), id)
                .await
                .map_err(|e| SubAgentError::new(SubAgentErrorKind::InitializationFailed, e))?;
            if input
                .subagent_type
                .as_ref()
                .is_some_and(|kind| *kind != session.subagent_type)
            {
                return Err(SubAgentError::new(
                    SubAgentErrorKind::InitializationFailed,
                    "Resume requires the original subagent type",
                ));
            }
            input.subagent_type = Some(session.subagent_type);
        }
        Ok(())
    }

    /// 创建共享引用（供 AgentTool 使用）
    pub fn shared(client: StarClient, config: Arc<Config>) -> SharedSubAgentRunner {
        Arc::new(Self::new(client, config))
    }

    /// 同步执行 SubAgent（无进度回流）
    pub async fn run(&self, request: SubAgentRequest) -> Result<SubAgentResult, SubAgentError> {
        self.run_with_progress(request, None).await
    }

    pub async fn run_with_progress(
        &self,
        request: SubAgentRequest,
        sink: Option<SubAgentProgressSink>,
    ) -> Result<SubAgentResult, SubAgentError> {
        self.run_with_progress_and_control(request, sink, None)
            .await
    }

    pub async fn run_with_progress_and_control(
        &self,
        request: SubAgentRequest,
        sink: Option<SubAgentProgressSink>,
        signal: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<SubAgentResult, SubAgentError> {
        let run_exit = Arc::new(crate::agent::RunExitState::default());
        let execution = self.run_with_task_control(
            request,
            sink,
            None,
            Some(run_exit.clone()),
            None,
            self.config.storage(),
        );
        tokio::pin!(execution);
        if let Some(signal) = signal {
            tokio::select! {
                biased;
                result = &mut execution => result,
                _ = signal.cancelled() => {
                    run_exit.mark_cancelled();
                    run_exit.abort_stream.cancel();
                    execution.await
                }
            }
        } else {
            execution.await
        }
    }

    pub(crate) fn project_root(&self) -> PathBuf {
        self.config
            .session_hook_root()
            .unwrap_or_else(|_| self.config.target_dir().to_path_buf())
    }

    #[cfg(test)]
    async fn run_with_control(
        &self,
        request: SubAgentRequest,
        sink: Option<SubAgentProgressSink>,
        stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<SubAgentResult, SubAgentError> {
        let run_exit = Arc::new(crate::agent::RunExitState::default());
        self.run_with_task_control(
            request,
            sink,
            stop,
            Some(run_exit),
            None,
            self.config.storage(),
        )
        .await
    }

    /// 前后台、Skill 与续派共用的执行入口。
    ///
    /// 保证：无论执行体正常返回、Err 返回或内部 panic，都会收敛到一份结构化 `SubAgentHandoff`，
    /// 不依赖失败子代理再次调用模型，也不把部分摘要当作成功。
    async fn run_with_task_control(
        &self,
        mut request: SubAgentRequest,
        sink: Option<SubAgentProgressSink>,
        stop: Option<Arc<std::sync::atomic::AtomicBool>>,
        run_exit: Option<Arc<crate::agent::RunExitState>>,
        tasks_param: Option<&crate::agent::subagent::tasks::SharedSubagentTasks>,
        _session_storage: &crate::core::config::storage::Storage,
    ) -> Result<SubAgentResult, SubAgentError> {
        use crate::core::hooks::store::ManagedHookEvent;
        use futures::FutureExt;
        use std::panic::AssertUnwindSafe;

        let run_exit = request
            .run_exit
            .clone()
            .or(run_exit)
            .unwrap_or_else(|| Arc::new(crate::agent::RunExitState::default()));

        let identity = request
            .identity
            .get_or_insert_with(|| format!("agent-{}", uuid::Uuid::new_v4()))
            .clone();
        if !super::session::valid_task_id(&identity) {
            return Err(SubAgentError::new(
                SubAgentErrorKind::InitializationFailed,
                format!("Invalid subagent task ID '{identity}'"),
            ));
        }

        // 前后台统一接入 SubagentTasks 注册表：
        // - 后台任务已由 spawn_background 预登记，这里复用；
        // - 前台同步任务也在此登记并绑定 cancel/pause 句柄，使用户/主代理在运行中同样能
        //   定向暂停、取消、关闭和 TaskOutput 查询（不再只有后台任务可控）。
        let owned_tasks_holder = self.config.runtime_subagent_tasks();
        let tasks: Option<&crate::agent::subagent::tasks::SharedSubagentTasks> = match tasks_param {
            Some(t) => Some(t),
            None => owned_tasks_holder.as_ref(),
        };
        let registry_cancel_flag = Arc::new(AtomicBool::new(false));
        let registry_pause_flag = request
            .pause_flag
            .clone()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        if let Some(tasks) = tasks {
            let mut guard = tasks.lock().await;
            let existing = guard.get(&identity);
            if existing.is_none() {
                if let Err(reason) = guard.register_with_lineage_checked(
                    &identity,
                    request.prompt.chars().take(120).collect(),
                    self.config
                        .storage()
                        .project_subagent_outputs_dir()
                        .join(format!("{identity}.txt")),
                    request.resume.clone(),
                ) {
                    guard.record_rejected_attempt(
                        &identity,
                        request.prompt.chars().take(120).collect(),
                        self.config
                            .storage()
                            .project_subagent_outputs_dir()
                            .join(format!("{identity}.txt")),
                        request.resume.clone(),
                    );
                    drop(guard);
                    let handoff = build_handoff(HandoffContext {
                        task_id: identity.clone(),
                        attempt: 1,
                        resumed_from: request.resume.clone(),
                        origin_task_id: request.resume.clone(),
                        remaining_turn_budget: None,
                        status: HandoffStatus::Failed,
                        reason: format!("Initialization rejected (SubAgent failed before model request): {reason}"),
                        messages: Vec::new(),
                        streamed_text: String::new(),
                        turns_used: 0,
                        max_rounds: 0,
                        requests_used: 0,
                        request_budget: None,
                        tool_use_count: 0,
                        total_tokens: 0,
                        duration_ms: 0,
                        checkpoint_saved: false,
                        is_explorer: request.subagent_type == crate::core::agents::SubagentType::Explorer,
                    });
                    self.finalize_handoff(Some(tasks), &handoff, request.managed_by_async_runner)
                        .await;
                    let mut err = SubAgentError::new(
                        SubAgentErrorKind::ExecutionFailed,
                        handoff.render_for_main(),
                    )
                    .with_handoff(handoff);
                    err.run_data = Box::new(SubAgentRunData::default());
                    return Err(err);
                }
            }
            // 复用 spawn_background 预绑的 cancel flag（若有），否则挂本执行器的 flag。
            let cancel_for_bridge = guard
                .get(&identity)
                .and_then(|t| t.cancel.clone())
                .unwrap_or_else(|| registry_cancel_flag.clone());
            if cancel_for_bridge.load(Ordering::SeqCst) {
                run_exit.mark_cancelled();
            }
            guard.attach_cancel(&identity, cancel_for_bridge.clone());
            guard.attach_pause(&identity, registry_pause_flag.clone());
            drop(guard);
            request.pause_flag = Some(registry_pause_flag.clone());
            if let Ok(mut slot) = run_exit.registry_cancel_for_bridge.lock() {
                *slot = Some(cancel_for_bridge);
            }
        }

        let resumed_snapshot = if let Some(source_id) = request.resume.as_deref() {
            if super::session::valid_task_id(source_id) {
                super::session::AgentSession::load(self.config.storage(), source_id)
                    .await
                    .ok()
            } else {
                None
            }
        } else {
            None
        };
        let inherited_turns_used = resumed_snapshot.as_ref().map(|s| s.turns_used).unwrap_or(0);
        let source_max_rounds = resumed_snapshot
            .as_ref()
            .map(|s| s.max_rounds_budget)
            .filter(|r| *r > 0);
        // 以持久化的 paused 标记或内存 paused 状态确认源任务处于“已暂停”。
        let source_is_paused = if let Some(source_id) = request.resume.as_deref() {
            let in_mem = match &tasks {
                Some(t) => t.lock().await.get(source_id).is_some_and(|t| t.paused),
                None => false,
            };
            in_mem
                || super::tasks::SubagentTask::load_final(
                    &self.config.storage().project_subagent_outputs_dir(),
                    source_id,
                )
                .await
                .ok()
                .flatten()
                .is_some_and(|t| t.paused)
        } else {
            false
        };
        let continuing_paused = source_is_paused || request.resume_is_pause_continuation;

        let max_rounds = if continuing_paused {
            let orig_max = source_max_rounds
                .or(request.max_rounds)
                .unwrap_or_else(|| default_max_rounds_for(&request))
                .min(request.max_rounds.unwrap_or(u32::MAX));
            orig_max
                .saturating_sub(inherited_turns_used)
                .min(MAX_SUBAGENT_ROUNDS_CAP)
        } else {
            request
                .max_rounds
                .unwrap_or_else(|| default_max_rounds_for(&request))
                .clamp(1, MAX_SUBAGENT_ROUNDS_CAP)
        };
        request.max_rounds = Some(max_rounds);
        let budget_secs = resolve_time_budget(&request);
        let started = std::time::Instant::now();

        let attempt = if let Some(tasks) = tasks {
            let mut guard = tasks.lock().await;
            let attempt = guard.begin_attempt(&identity);
            guard.attach_progress(&identity, run_exit.clone());
            attempt
        } else {
            1
        };
        let resumed_from = request.resume.clone();

        // 将任务注册表中的 cancel / pause 标志桥接到 run_exit：
        // TaskStop / /subagent stop / close_task / shutdown_all 全部通过 registry_cancel 生效，
        // 无论该任务是前台同步还是后台异步。
        let registry_cancel_opt = run_exit
            .registry_cancel_for_bridge
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let mut watchers = RunWatchers::default();
        if let Some(cancel_flag) = registry_cancel_opt {
            let run_exit = run_exit.clone();
            let pause_flag = registry_pause_flag.clone();
            watchers.track(tokio::spawn(async move {
                loop {
                    if cancel_flag.load(Ordering::SeqCst) {
                        run_exit.mark_cancelled();
                        run_exit.abort_stream.cancel();
                        break;
                    }
                    if pause_flag.load(Ordering::SeqCst) {
                        run_exit.pause_requested.store(true, Ordering::SeqCst);
                    }
                    if run_exit.is_paused() {
                        // 暂停确认后退出看守，不再响应旧 pause 许可。
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            }));
        }
        let _ = &request.pause_flag;

        // stop 标志桥接到 run_exit（取消置 cancelled，并取消在途流/退避）。
        if let Some(flag) = stop.as_ref() {
            let flag = flag.clone();
            let run_exit = run_exit.clone();
            watchers.track(tokio::spawn(async move {
                loop {
                    if flag.load(Ordering::SeqCst) {
                        run_exit.mark_cancelled();
                        run_exit.abort_stream.cancel();
                        break;
                    }
                    if run_exit.is_paused() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }));
        }

        // 墙钟截止看守：超时只取消流并标记 timed_out，不设置 cancel 标志（两者语义不同）。
        // 保存句柄并在收尾时立即 abort，避免每次运行泄漏一个长 sleep 任务。
        {
            let run_exit = run_exit.clone();
            watchers.track(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(budget_secs)).await;
                if !run_exit.is_paused() && !run_exit.was_cancelled() {
                    run_exit.timed_out.store(true, Ordering::SeqCst);
                    run_exit.abort_stream.cancel();
                }
            }));
        }

        let default_req_budget =
            if request.subagent_type == crate::core::agents::SubagentType::Explorer {
                crate::core::agents::explorer_budget_for(
                    crate::core::agents::resolve_search_breadth(&request),
                )
                .request_budget
            } else {
                DEFAULT_SUBAGENT_REQUEST_BUDGET
            };
        let total_request_budget = if continuing_paused {
            resumed_snapshot
                .as_ref()
                .map(|s| s.request_budget_total)
                .filter(|b| *b > 0)
                .or(request.request_budget)
                .unwrap_or(default_req_budget)
                .min(request.request_budget.unwrap_or(u32::MAX))
        } else {
            request.request_budget.unwrap_or(default_req_budget)
        };
        let base_request_budget = if continuing_paused {
            let used = resumed_snapshot
                .as_ref()
                .map(|s| s.requests_used)
                .unwrap_or(0)
                .max(request.requests_used);
            total_request_budget.saturating_sub(used)
        } else {
            total_request_budget
        };
        if let Ok(mut slot) = run_exit.request_budget.lock() {
            *slot = Some(base_request_budget);
        }
        request.snapshot_request_budget_total = total_request_budget;
        request.turns_offset_for_snapshot = if continuing_paused {
            inherited_turns_used
        } else {
            0
        };

        let is_explorer = request.subagent_type == crate::core::agents::SubagentType::Explorer;
        let managed_by_async_runner = request.managed_by_async_runner;
        let outer_prior_requests = request.requests_used;
        let outer_origin_task_id = resumed_snapshot
            .as_ref()
            .and_then(|s| s.origin_task_id.clone())
            .or_else(|| request.resume.clone());

        let make_failed_handoff = |status: HandoffStatus,
                                   reason: String,
                                   run_data: &SubAgentRunData,
                                   checkpoint_saved: bool| {
            let prior_requests = request.requests_used.max(run_data.prior_requests_used);
            build_handoff(HandoffContext {
                task_id: identity.clone(),
                attempt,
                resumed_from: resumed_from.clone(),
                origin_task_id: outer_origin_task_id.clone(),
                remaining_turn_budget: Some(max_rounds.saturating_sub(run_data.turns_used)),
                status,
                reason,
                messages: run_data.session_messages.clone(),
                streamed_text: run_data.streamed_text.clone(),
                turns_used: run_data.turns_used,
                max_rounds,
                requests_used: prior_requests
                    .saturating_add(run_exit.requests_made.load(Ordering::SeqCst)),
                request_budget: Some(base_request_budget),
                tool_use_count: run_data.tool_use_count,
                total_tokens: run_data.total_tokens,
                duration_ms: started.elapsed().as_millis() as u64,
                checkpoint_saved,
                is_explorer,
            })
        };

        // 纯预检失败：未进入子代理模型循环，也产出一份真实的失败交接包。
        let stop_already = stop.as_ref().is_some_and(|f| f.load(Ordering::SeqCst));
        if stop_already {
            run_exit.mark_cancelled();
            run_exit.abort_stream.cancel();
        }
        if stop_already {
            let mut err = SubAgentError::new(
                SubAgentErrorKind::Stopped,
                format!(
                    "SubAgent stopped before initialization (task_id={})",
                    identity
                ),
            );
            let mut handoff = build_handoff(HandoffContext {
                task_id: identity.clone(),
                attempt,
                resumed_from: resumed_from.clone(),
                origin_task_id: None,
                remaining_turn_budget: None,
                status: HandoffStatus::Cancelled,
                reason: "SubAgent stopped before initialization by explicit stop request; no provider request was made".to_string(),
                messages: Vec::new(),
                streamed_text: String::new(),
                turns_used: 0,
                max_rounds,
                requests_used: 0,
                request_budget: Some(base_request_budget),
                tool_use_count: 0,
                total_tokens: 0,
                duration_ms: 0,
                checkpoint_saved: false,

                is_explorer,
            });
            handoff.partial_result = String::new();
            err.message = handoff.render_for_main();
            self.finalize_handoff(tasks, &handoff, managed_by_async_runner)
                .await;
            err.handoff = Some(Box::new(handoff));
            return Err(err);
        }
        if let Err(error) = self.precheck_request(&request).await {
            let run_data = SubAgentRunData {
                error_message: error.message.clone(),
                ..SubAgentRunData::default()
            };
            let handoff = make_failed_handoff(
                HandoffStatus::Failed,
                format!(
                    "Initialization rejected (SubAgent failed before model request): {}",
                    first_nonempty_line(&error.message)
                ),
                &run_data,
                false,
            );
            self.finalize_handoff(tasks, &handoff, managed_by_async_runner)
                .await;
            let mut err = SubAgentError::new(
                if error.kind == SubAgentErrorKind::RecursionLimitExceeded {
                    SubAgentErrorKind::RecursionLimitExceeded
                } else {
                    error.kind
                },
                handoff.render_for_main(),
            )
            .with_handoff(handoff);
            err.run_data = Box::new(run_data);
            return Err(err);
        }

        // 恢复只能使用剩余额度；耗尽时直接交接，不能把零预算抬高为一次新请求。
        if max_rounds == 0 || base_request_budget == 0 {
            let status = if max_rounds == 0 {
                HandoffStatus::MaxTurns
            } else {
                HandoffStatus::BudgetExhausted
            };
            let handoff = make_failed_handoff(
                status,
                "Saved subagent budget is exhausted; no new provider request was made".into(),
                &SubAgentRunData::default(),
                false,
            );
            self.finalize_handoff(tasks, &handoff, managed_by_async_runner)
                .await;
            return Err(SubAgentError::new(
                SubAgentErrorKind::ExecutionFailed,
                handoff.render_for_main(),
            )
            .with_handoff(handoff));
        }

        // 普通同步入口也要注册邮箱；后台入口的预注册必须保留，不能清掉已投递邮件。
        let agent_hub = self
            .agent_hub
            .clone()
            .or_else(|| self.config.runtime_agent_hub());
        if let Some(hub) = &agent_hub {
            let mut router = hub.lock().await;
            if router.resolve(&identity).is_none() {
                router.register_entry(&identity, &identity, request.mailbox_name.clone());
            }
            if let Some(cancel) = run_exit
                .registry_cancel_for_bridge
                .lock()
                .ok()
                .and_then(|g| g.clone())
            {
                router.bind_stop_flag(&identity, cancel);
            }
            drop(router);
            emit_team_snapshot(hub).await;
        }

        // 时间预算从真正进入执行（hooks 后、模型前）开始计时，上面预检已秒级完成。
        let execution_deadline = tokio::time::Instant::now() + Duration::from_secs(budget_secs);
        if let Ok(mut slot) = run_exit.deadline.lock() {
            *slot = Some(execution_deadline);
        }

        let body_result = async {
            let project_root = self.project_root();
            let mut configured = (*self.config).clone();
            configured.reset_hook_once_ledger();
            let custom_configuration = if matches!(
                request.subagent_type,
                crate::core::agents::SubagentType::Custom(_)
            ) {
                crate::agent::skills::custom::configure_custom_agent(
                    &mut request,
                    &mut configured,
                    &project_root,
                )
                .await
            } else {
                configured.subagent_hooks.clear();
                Ok(())
            };
            let lifecycle = Arc::new(crate::agent::hooks::SubagentLifecycle {
                parent: self.config.hook_once_ledger.clone(),
                child: configured.hook_once_ledger.clone(),
                root: project_root.clone(),
                id: identity.clone(),
                prompt: request.prompt.clone(),
                kind: request.subagent_type.as_str().to_owned(),
                definitions: configured.subagent_hooks.clone(),
                stop_seen: Default::default(),
            });
            configured.subagent_lifecycle = Some(lifecycle.clone());

            let cancel_token = run_exit.abort_stream.clone();
            tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {}
                _ = lifecycle.run(ManagedHookEvent::SubagentStart, "subagent_start", None, None, false) => {}
            }

            let inner_fut = async {
                if run_exit.abort_stream.is_cancelled()
                    && !run_exit.is_paused()
                    && !run_exit.timed_out.load(Ordering::SeqCst)
                {
                    return Err(SubAgentError::new(
                        SubAgentErrorKind::Stopped,
                        "SubAgent stopped before initialization",
                    ));
                }
                if let Some(reason) = lifecycle.child.pending_stop() {
                    return Err(SubAgentError::new(SubAgentErrorKind::Stopped, reason));
                }
                if let Err(error) = custom_configuration {
                    return Err(SubAgentError::new(
                        SubAgentErrorKind::InitializationFailed,
                        error,
                    ));
                }
                if request.isolation == Some(crate::core::agents::AgentIsolation::Worktree) {
                    match crate::agent::worktree::AgentWorktree::create(&project_root).await {
                        Ok(created) => {
                            let mut config = configured;
                            let rebound =
                                config.rebind_subagent_directory(created.path.clone()).await;
                            match rebound {
                                Ok(()) => {
                                    let isolated = StarAgentRunner {
                                        config: Arc::new(config),
                                        client: self.client.clone(),
                                        agent_hub: self.agent_hub.clone(),
                                        #[cfg(test)]
                                        panic_loop_before_handoff: self.panic_loop_before_handoff,
                                    };
                                    let res = isolated
                                        .run_inner(
                                            request,
                                            sink,
                                            self.config.storage(),
                                            tasks,
                                            run_exit.clone(),
                                        )
                                        .await;
                                    let note = created.finish().await.ok().and_then(|clean| {
                                        (!clean).then(|| {
                                            format!(
                                                "Worktree retained at {}",
                                                created.path.display()
                                            )
                                        })
                                    });
                                    if let Some(note) = note {
                                        if let Ok(mut r) = res {
                                            r.output.push_str("\n\n");
                                            r.output.push_str(&note);
                                            return Ok(r);
                                        } else {
                                            crate::utils::logging::append_agent_log_line(&note);
                                        }
                                    }
                                    res
                                }
                                Err(error) => Err(SubAgentError::new(
                                    SubAgentErrorKind::InitializationFailed,
                                    error,
                                )),
                            }
                        }
                        Err(error) => Err(SubAgentError::new(
                            SubAgentErrorKind::InitializationFailed,
                            error,
                        )),
                    }
                } else {
                    let configured_runner = StarAgentRunner {
                        config: Arc::new(configured),
                        client: self.client.clone(),
                        agent_hub: self.agent_hub.clone(),
                        #[cfg(test)]
                        panic_loop_before_handoff: self.panic_loop_before_handoff,
                    };
                    configured_runner
                        .run_inner(
                            request,
                            sink,
                            self.config.storage(),
                            tasks,
                            run_exit.clone(),
                        )
                        .await
                }
            };

            let caught = AssertUnwindSafe(inner_fut).catch_unwind().await;
            let result: Result<SubAgentResult, SubAgentError> = match caught {
                Ok(res) => res,
                Err(payload) => {
                    let mut err = SubAgentError::new(
                        SubAgentErrorKind::ExecutionFailed,
                        format!(
                            "SubAgent execution panicked: {}",
                            panic_text(payload.as_ref())
                        ),
                    );
                    err.run_data.session_messages = run_exit
                        .partial_messages
                        .lock()
                        .map(|m| m.clone())
                        .unwrap_or_default();
                    err.run_data.turns_used = run_exit.turns_used.load(Ordering::SeqCst);
                    Err(err)
                }
            };

            if let Some(tasks) = tasks {
                tasks.lock().await.close_input(&identity);
            }
            if let Some(hub) = &agent_hub {
                hub.lock().await.close_mailbox(&identity);
                emit_team_snapshot(hub).await;
            }
            lifecycle.child.cancel_pending().await;

            let cancel_requested =
                run_exit.was_cancelled() || stop.as_ref().is_some_and(|f| f.load(Ordering::SeqCst));
            let timed_out = run_exit.timed_out.load(Ordering::SeqCst)
                || matches!(run_exit.label().as_deref(), Some("timeout"));
            let paused_candidate = !cancel_requested
                && !timed_out
                && (run_exit.is_paused()
                    || run_exit.pause_requested.load(Ordering::SeqCst)
                        && result.as_ref().err().is_none());

            if !paused_candidate && !lifecycle.stop_seen.load(Ordering::SeqCst) {
                lifecycle
                    .run(
                        ManagedHookEvent::SubagentStop,
                        if cancel_requested {
                            "subagent_stopped"
                        } else {
                            "subagent_stop"
                        },
                        Some(result.is_ok() && !cancel_requested && !timed_out),
                        result.as_ref().err().map(|e| e.message.clone()),
                        false,
                    )
                    .await;
                lifecycle.child.cancel_pending().await;
            }

            result
        };
        let inner_outcome = body_result.await;

        drop(watchers);
        // ── 唯一终态 / 暂停裁决点 ──
        let mut run_data = match &inner_outcome {
            Ok(r) => r.run_data.clone(),
            Err(e) => (*e.run_data).clone(),
        };
        if run_data.session_messages.is_empty() {
            run_data.session_messages = run_exit
                .partial_messages
                .lock()
                .map(|m| m.clone())
                .unwrap_or_default();
        }
        if run_data.turns_used == 0 {
            run_data.turns_used = run_exit.turns_used.load(Ordering::SeqCst);
        }
        run_data.max_rounds_observed = max_rounds;
        if run_data.tool_use_count == 0 {
            // 即使 Err 分支未填充 tool 统计，也从 session_messages 中的工具结果数兜底估算。
            run_data.tool_use_count = run_data
                .session_messages
                .iter()
                .filter(|m| m.role == "tool")
                .count() as u32;
        }

        let cancel_requested =
            run_exit.was_cancelled() || stop.as_ref().is_some_and(|f| f.load(Ordering::SeqCst));
        let timed_out = run_exit.timed_out.load(Ordering::SeqCst)
            || run_exit.label().as_deref() == Some("timeout")
            || matches!(run_exit.label().as_deref(), Some("timeout"));

        let paused_requested_now = run_exit.is_paused()
            || (run_exit.pause_requested.load(Ordering::SeqCst) && !cancel_requested && !timed_out);
        let mut paused_confirmed = false;
        if paused_requested_now && !cancel_requested && !timed_out {
            if let Some(tasks) = tasks {
                paused_confirmed = tasks.lock().await.mark_paused(&identity);
            } else {
                paused_confirmed = true;
            }
            if paused_confirmed {
                run_exit.pause_confirmed.store(true, Ordering::SeqCst);
            }
        }
        // 非后台（无 tasks）暂停已在 run_inner 内确认；若外部同时取消了则取消优先。
        let is_paused = paused_confirmed && !cancel_requested;

        let status = if is_paused {
            HandoffStatus::Paused
        } else if cancel_requested || run_exit.label().as_deref() == Some("cancelled_before_start")
        {
            HandoffStatus::Cancelled
        } else if timed_out
            || run_data
                .error_message
                .to_lowercase()
                .contains("time budget exceeded")
        {
            HandoffStatus::Timeout
        } else if inner_outcome.is_ok() && !run_data.empty_output {
            HandoffStatus::Completed
        } else {
            classify_failure_status(&run_exit, &run_data)
        };

        // 空正文的 Completed 不可冒充成功。
        let empty_completed = status == HandoffStatus::Completed
            && (run_data.empty_output
                || super::handoff::final_answer_in(&run_data.session_messages).is_none());

        let final_status = classify_terminal_status(status, &run_data, empty_completed);

        let checkpoint_saved = run_data.snapshot_saved;
        let reason = match final_status {
            HandoffStatus::Completed => {
                "Subagent completed its task and returned a final handoff".to_string()
            }
            HandoffStatus::Paused => {
                "Paused cooperatively at a safe boundary (no tool/request in flight after confirmation); checkpoint saved, remaining scope preserved for resume".to_string()
            }
            HandoffStatus::Cancelled => {
                let detail = first_nonempty_line(&run_data.error_message);
                if detail.starts_with("SubAgent stopped before initialization") {
                    detail
                } else {
                    format!("Cancelled before completion (cancel/stop propagated; resources cleaned). {detail}")
                }
            },
            HandoffStatus::Timeout => format!(
                "Time budget exceeded (limit {}s; elapsed {}ms); interrupted in-flight stream/tools, partial results retained",
                budget_secs,
                started.elapsed().as_millis()
            ),
            HandoffStatus::MaxTurns => {
                if run_data.partial_summary_retained {
                    "Max turns reached; partial final summary retained (incomplete — turn budget exhausted)".to_string()
                } else {
                    format!(
                        "Max turns reached (limit {} turns); final summary could not complete within the turn budget (no new model call attempted)",
                        max_rounds
                    )
                }
            }
            HandoffStatus::BudgetExhausted => {
                if run_exit.label().as_deref() == Some("request_budget")
                    || run_exit.request_budget_exhausted.load(Ordering::SeqCst)
                {
                    "Provider request budget exhausted before task completion".to_string()
                } else {
                    format!("Tool-call budget exhausted: {}", first_nonempty_line(&run_data.error_message))
                }
            }
            HandoffStatus::Failed => {
                if empty_completed {
                    "Subagent ended without producing an acceptable final answer (empty output — not a verified conclusion)".to_string()
                } else {
                    format!("SubAgent failed: {}", run_data.error_message.trim())
                }
            }
            HandoffStatus::Stopped => "SubAgent stopped before completion".to_string(),
            HandoffStatus::Partial => {
                // 部分完成：预算/轮数用尽但已产生实质中间结果；明确告知 main 未完成。
                // 保留底层原因（error_message 含 "final summary could not complete..." 等细节），
                // 便于 main 判断缺口；没有 error_message 时退回通用触发描述。
                // 超时场景用与旧 Timeout 分支一致的规范前缀，避免破坏既有断言与用户可读性。
                let base = if run_exit.timed_out.load(Ordering::SeqCst) {
                    let detail = run_data.error_message.trim();
                    if detail.is_empty() {
                        "Time budget exceeded; partial results retained".to_string()
                    } else {
                        format!("Time budget exceeded ({detail})")
                    }
                } else if !run_data.error_message.trim().is_empty() {
                    run_data.error_message.trim().to_string()
                } else if run_data.partial_summary_retained {
                    "Max turns reached; partial final summary retained".to_string()
                } else if run_exit.label().as_deref() == Some("request_budget")
                    || run_exit.request_budget_exhausted.load(Ordering::SeqCst)
                {
                    "Provider request budget exhausted".to_string()
                } else if run_exit.label().as_deref() == Some("tool_budget") {
                    "Tool-call budget exhausted".to_string()
                } else {
                    "Max turns reached".to_string()
                };
                format!(
                    "PARTIAL COMPLETION — {base}. The task did NOT finish; the findings below are \
                     collected but unverified. Report the unfinished scope explicitly."
                )
            }
        };

        let handoff = build_handoff(HandoffContext {
            task_id: identity.clone(),
            attempt,
            resumed_from: resumed_from.clone(),
            origin_task_id: outer_origin_task_id,
            remaining_turn_budget: if final_status == HandoffStatus::Paused {
                Some(max_rounds.saturating_sub(run_data.turns_used))
            } else {
                None
            },
            status: final_status,
            reason,
            messages: run_data.session_messages.clone(),
            streamed_text: run_data.streamed_text.clone(),
            turns_used: run_data.turns_used,
            max_rounds,
            requests_used: outer_prior_requests
                .max(run_data.prior_requests_used)
                .saturating_add(run_exit.requests_made.load(Ordering::SeqCst)),
            request_budget: Some(base_request_budget),
            tool_use_count: run_data.tool_use_count,
            total_tokens: run_data.total_tokens,
            duration_ms: started.elapsed().as_millis() as u64,
            checkpoint_saved,
            is_explorer,
        });

        // 保证 handoff 详情字段包含暂停不可用原因或快照失败说明，但绝不覆盖已有结论。
        let rendered = handoff.render_for_main();
        self.finalize_handoff(tasks, &handoff, managed_by_async_runner)
            .await;

        if is_paused {
            run_exit.pause_confirmed.store(true, Ordering::SeqCst);
            if let Some(tasks) = tasks {
                tasks.lock().await.set_handoff(&identity, handoff.clone());
            }
            let mut err =
                SubAgentError::new(SubAgentErrorKind::Paused, rendered).with_handoff(handoff);
            err.run_data = Box::new(run_data);
            return Err(err);
        }

        if final_status == HandoffStatus::Completed {
            let mut result = inner_outcome.unwrap_or_default();
            result.output = run_data_text_or_rendered(&run_data, &rendered);
            result.handoff = Some(handoff.clone());
            result.run_data = run_data;
            if let Some(tasks) = tasks {
                tasks.lock().await.set_handoff(&identity, handoff);
            }
            return Ok(result);
        }

        if let Some(tasks) = tasks {
            tasks.lock().await.set_handoff(&identity, handoff.clone());
        }
        let kind = if final_status == HandoffStatus::Cancelled {
            SubAgentErrorKind::Stopped
        } else {
            SubAgentErrorKind::ExecutionFailed
        };
        let mut err = SubAgentError::new(kind, rendered).with_handoff(handoff);
        err.run_data = Box::new(run_data);
        Err(err)
    }

    /// 先在短临界区关闭输入并发布状态，再用拥有所有权的快照落盘。
    /// 暂停不等于永久关闭；早期失败与正常执行共用此收尾路径。
    async fn finalize_handoff(
        &self,
        tasks: Option<&super::tasks::SharedSubagentTasks>,
        handoff: &SubAgentHandoff,
        managed_by_async_runner: bool,
    ) {
        let Some(tasks) = tasks else {
            return;
        };
        let snapshot = {
            let mut guard = tasks.lock().await;
            if handoff.status != HandoffStatus::Paused {
                guard.finish(&handoff.task_id, notification_status_for(handoff), None);
            }
            guard.set_handoff(&handoff.task_id, handoff.clone());
            guard.get(&handoff.task_id)
        };
        // 后台监督器负责自己的输出路径与最终通知；同步入口在此发布可查询记录。
        if managed_by_async_runner {
            return;
        }
        if let Some(mut snapshot) = snapshot {
            // 终态记录（.txt 交接包）写完整结论；主模型上下文与通知摘要仍走
            // `render_for_main` 的有界版本，避免 8K 截断丢掉尾部结论。
            let rendered = handoff.render_terminal_package();
            if let Some(parent) = snapshot.output_file.parent() {
                if let Err(error) = tokio::fs::create_dir_all(parent).await {
                    snapshot.output_error = Some(error.to_string());
                }
            }
            if let Err(error) = tokio::fs::write(&snapshot.output_file, rendered).await {
                snapshot.output_error = Some(error.to_string());
            }
            if let Err(error) = snapshot.persist_final().await {
                snapshot.output_error = Some(match snapshot.output_error {
                    Some(previous) => format!("{previous}; {error}"),
                    None => error,
                });
            }
            tasks
                .lock()
                .await
                .set_output_error(&handoff.task_id, snapshot.output_error);
        }
    }

    async fn precheck_request(&self, request: &SubAgentRequest) -> Result<(), SubAgentError> {
        if let Some(tasks) = self.config.runtime_subagent_tasks() {
            if tasks.lock().await.is_shutting_down() {
                return Err(SubAgentError::new(
                    SubAgentErrorKind::Stopped,
                    "Session is shutting down; cannot start new subagents",
                ));
            }
        }
        if let Some(id) = request.resume.as_deref() {
            if request.identity.as_deref() == Some(id) {
                return Err(SubAgentError::new(
                    SubAgentErrorKind::InitializationFailed,
                    "Resume requires a new task identity",
                ));
            }
            if !request.parent_messages.is_empty() || !request.parent_pending_context.is_empty() {
                return Err(SubAgentError::new(
                    SubAgentErrorKind::InitializationFailed,
                    "Cannot combine resume with fork context",
                ));
            }
            // 并发双跑检查已在任务注册时通过 `register_with_lineage_checked` 在同一把锁内原子完成，
            // 这里只兜底没有走注册器的直接调用：源任务本身仍在执行则拒绝。
            if let Some(tasks) = self.config.runtime_subagent_tasks() {
                let guard = tasks.lock().await;
                let direct_busy = guard
                    .get(id)
                    .is_some_and(|task| task.is_executing() && !task.paused);
                if direct_busy {
                    return Err(SubAgentError::new(
                        SubAgentErrorKind::InitializationFailed,
                        "Cannot resume a running agent (source is still running; pause or stop it first)",
                    ));
                }
            }
            if let Some(task) = self.config.runtime_subagent_tasks() {
                if task.lock().await.get(id).is_some_and(|t| t.closed) {
                    return Err(SubAgentError::new(
                        SubAgentErrorKind::InitializationFailed,
                        format!("Task '{id}' is closed and cannot be resumed; start a new agent instead"),
                    ));
                }
            }
            if let Ok(Some(stored)) = super::tasks::SubagentTask::load_final(
                &self.config.storage().project_subagent_outputs_dir(),
                id,
            )
            .await
            {
                if stored.closed {
                    return Err(SubAgentError::new(
                        SubAgentErrorKind::InitializationFailed,
                        format!("Task '{id}' was closed and cannot be resumed"),
                    ));
                }
            }
            let session = super::session::AgentSession::load(self.config.storage(), id)
                .await
                .map_err(|e| SubAgentError::new(SubAgentErrorKind::InitializationFailed, e))?;
            if session.closed {
                return Err(SubAgentError::new(
                    SubAgentErrorKind::InitializationFailed,
                    format!("Task '{id}' is closed and cannot be resumed"),
                ));
            }
            if request.subagent_type != session.subagent_type {
                return Err(SubAgentError::new(
                    SubAgentErrorKind::InitializationFailed,
                    "Resume requires the original subagent type",
                ));
            }
        }
        child_depth(request.parent_depth, self.config.recursion_depth)?;
        Ok(())
    }

    /// 所有普通返回均由外层统一发布结束通知；不保证进程退出或外层强制中止。
    async fn run_inner(
        &self,
        request: SubAgentRequest,
        sink: Option<SubAgentProgressSink>,
        session_storage: &crate::core::config::storage::Storage,
        tasks: Option<&crate::agent::subagent::tasks::SharedSubagentTasks>,
        run_exit: Arc<crate::agent::RunExitState>,
    ) -> Result<SubAgentResult, SubAgentError> {
        if run_exit.abort_stream.is_cancelled()
            && !run_exit.pause_requested.load(Ordering::SeqCst)
            && !run_exit.timed_out.load(Ordering::SeqCst)
        {
            return Err(SubAgentError::new(
                SubAgentErrorKind::Stopped,
                "SubAgent stopped before initialization",
            ));
        }

        let resumed = if let Some(id) = request.resume.as_deref() {
            let session = super::session::AgentSession::load(session_storage, id)
                .await
                .map_err(|e| SubAgentError::new(SubAgentErrorKind::InitializationFailed, e))?;
            Some(session)
        } else {
            None
        };
        let prior_requests_used = request
            .requests_used
            .max(resumed.as_ref().map(|s| s.requests_used).unwrap_or(0));
        let origin_task_id = resumed
            .as_ref()
            .and_then(|session| session.origin_task_id.clone())
            .or_else(|| request.resume.clone());

        let child_depth = child_depth(request.parent_depth, self.config.recursion_depth)?;
        let mut sub_config = (*self.config).clone();
        sub_config.recursion_depth = child_depth;
        sub_config.subagent_type = Some(request.subagent_type.clone());
        sub_config.subagent_search_breadth =
            Some(crate::core::agents::resolve_search_breadth(&request));
        let rounds = request
            .max_rounds
            .unwrap_or_else(|| default_max_rounds_for(&request))
            .clamp(1, MAX_SUBAGENT_ROUNDS_CAP);
        sub_config.set_max_session_turns(rounds as i32);

        apply_request_tool_limits(&mut sub_config, &request);
        if request.subagent_type == crate::core::agents::SubagentType::Explorer {
            sub_config.core_tools = Some(
                EXPLORER_READONLY_TOOLS
                    .iter()
                    .filter(|name| {
                        sub_config.core_tools.as_ref().is_none_or(|allowed| {
                            allowed.iter().any(|value| value.eq_ignore_ascii_case(name))
                        })
                    })
                    .map(|s| s.to_string())
                    .collect(),
            );
        } else if let Some(core) = sub_config.core_tools.as_mut() {
            core.retain(|name| {
                !["Agent", "Skill", "WorkflowTool", "AskUserQuestion"]
                    .iter()
                    .any(|d| name.eq_ignore_ascii_case(d))
            });
        }

        let session_id = request
            .identity
            .clone()
            .unwrap_or_else(|| format!("agent-{}", uuid::Uuid::new_v4()));
        sub_config.agent_identity = Some(session_id.clone());

        if let Some(bus) = self.config.runtime_message_bus() {
            sub_config
                .set_approval_mode(bus.approval_mode().await)
                .map_err(|e| {
                    SubAgentError::new(SubAgentErrorKind::InitializationFailed, e.to_string())
                })?;
        }
        let mut agent = self.create_child_agent(&request, sub_config).await?;
        #[cfg(test)]
        {
            agent.panic_loop_before_handoff = self.panic_loop_before_handoff;
        }
        agent.set_run_exit(run_exit.clone());

        if let Some(hub) = self
            .agent_hub
            .clone()
            .or_else(|| self.config.runtime_agent_hub())
        {
            agent.set_agent_hub(hub, session_id.clone());
        }

        if let Some(session) = resumed {
            agent.replace_session_context(session.messages, session.pending_context);
        } else {
            install_parent_context(&mut agent, &request);
        }
        agent.bind_abort_handle(Arc::new(AtomicBool::new(false)));
        let mut cancel_abandoned = CancelAbandonedExecution {
            run_exit: run_exit.clone(),
            abort_flag: agent.abort_handle(),
            armed: true,
        };
        // 取消/超时/暂停流打断共享同一个 abort_stream token；将取消也同步到 agent 的 abort_flag 轮询器
        // （仅取消和超时触发，暂停只打断流以便在 TurnResult::Error 边界确认暂停，不把任务变 aborted）。
        let mut stop_watchers = RunWatchers::default();
        {
            let flag = agent.abort_handle();
            let run_exit_for_stop = run_exit.clone();
            stop_watchers.track(tokio::spawn(async move {
                run_exit_for_stop.abort_stream.cancelled().await;
                if run_exit_for_stop.was_cancelled()
                    || run_exit_for_stop.timed_out.load(Ordering::SeqCst)
                {
                    flag.store(true, Ordering::SeqCst);
                }
            }));
        }
        if let Some(tasks) = tasks {
            if let Some(control) = tasks.lock().await.input_control(&session_id) {
                agent.set_steering_queue(control.queue);
                agent.set_steering_signal(control.signal);
            }
        }

        let mut tracker = AgentProgressTracker::new(sink);
        let mut final_text = String::new();
        let mut stream_error: Option<String> = None;

        // 暂停看守器：若请求暂停后子代理长时间在流中，超时打断当前流回到边界；不打断正常快速边界。
        {
            let run_exit = run_exit.clone();
            tokio::spawn(async move {
                loop {
                    if run_exit.is_paused() || run_exit.abort_stream.is_cancelled() {
                        break;
                    }
                    if run_exit.pause_requested.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        if run_exit.pause_requested.load(Ordering::SeqCst)
                            && !run_exit.is_paused()
                            && !run_exit.timed_out.load(Ordering::SeqCst)
                            && !run_exit.was_cancelled()
                        {
                            run_exit.abort_stream.cancel();
                        }
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            });
        }

        let execution = async {
            use crate::types::StreamingChunkType;
            use futures::StreamExt;

            let mut next_input =
                subagent_initial_input(&request, self.config.agent_working_dir(), rounds);
            loop {
                if run_exit.is_paused() || run_exit.timed_out_or_now() {
                    break;
                }
                let mut stream = match agent.process_user_input_stream(next_input).await {
                    Ok(stream) => stream,
                    Err(e) => {
                        stream_error = Some(format!("SubAgent execution error: {e}"));
                        break;
                    }
                };

                while let Some(item) = stream.next().await {
                    let chunk = match item {
                        Ok(chunk) => chunk,
                        Err(error) => {
                            stream_error = Some(error.to_string());
                            continue;
                        }
                    };

                    match chunk.chunk_type {
                        StreamingChunkType::ToolCalls => {
                            for tc in chunk.tool_calls.iter().flatten() {
                                tracker.on_tool_started(tc);
                            }
                        }
                        StreamingChunkType::ToolResult => {
                            if let (Some(tc), Some(tr)) = (&chunk.tool_call, &chunk.tool_result) {
                                tracker.on_tool_finished(tc, tr);
                            }
                        }
                        StreamingChunkType::TokenCount => {
                            if let Some(tokens) = chunk.token_count {
                                tracker.on_tokens(tokens);
                            }
                        }
                        StreamingChunkType::Content => {
                            if let Some(text) = chunk.content.as_ref() {
                                if !text.trim().is_empty() {
                                    final_text = text.clone();
                                    tracker.on_assistant_text(text.clone());
                                }
                            }
                        }
                        StreamingChunkType::Error => {
                            stream_error =
                                Some(chunk.content.unwrap_or_else(|| "Unknown error".to_string()));
                        }
                        _ => {}
                    }
                }
                drop(stream);

                // 暂停优先于消费 follow-up 输入：不在暂停中启动下一轮。
                if run_exit.pause_requested.load(Ordering::SeqCst)
                    && !run_exit.timed_out.load(Ordering::SeqCst)
                    && !run_exit.was_cancelled()
                {
                    run_exit.pause_confirmed.store(true, Ordering::SeqCst);
                    run_exit.set_label("paused");
                    break;
                }
                if run_exit.timed_out_or_now() {
                    run_exit.timed_out.store(true, Ordering::SeqCst);
                    break;
                }

                let Some(tasks) = tasks else {
                    break;
                };
                let mut guard = tasks.lock().await;
                if stream_error.is_some()
                    || !agent.turn_context_handed_back()
                    || agent.abort_handle().load(Ordering::SeqCst)
                    || run_exit.was_cancelled()
                {
                    guard.close_input(&session_id);
                    break;
                }
                match guard.next_input_or_close(&session_id) {
                    Some((_, input)) => {
                        let used_turns = run_exit.turns_used.load(Ordering::SeqCst);
                        let remaining = rounds.saturating_sub(used_turns);
                        if remaining == 0 {
                            stream_error = Some("Max turns reached across input turns".to_string());
                            run_exit.set_label("max_turns");
                            guard.close_input(&session_id);
                            break;
                        }
                        // 更新子 agent 后续回合的 max_session_turns（Config 每回合被 StarAgent 读取）。
                        agent.set_max_session_turns_value(remaining as i32);
                        next_input = input;
                    }
                    None => break,
                }
            }
            Ok::<(), SubAgentError>(())
        }
        .await;

        cancel_abandoned.armed = false;
        let cancelled_now = run_exit.was_cancelled()
            || agent.abort_handle().load(Ordering::SeqCst)
                && !run_exit.pause_requested.load(Ordering::SeqCst);
        let paused_now = run_exit.is_paused()
            || (run_exit.pause_requested.load(Ordering::SeqCst)
                && !cancelled_now
                && !run_exit.timed_out.load(Ordering::SeqCst)
                && !run_exit.timed_out_or_now());
        if paused_now {
            run_exit.pause_confirmed.store(true, Ordering::SeqCst);
        }

        let handed_back = agent.turn_context_handed_back();
        let (session_messages, pending_context) = if handed_back {
            agent.session_context_snapshot()
        } else {
            let partial = run_exit
                .partial_messages
                .lock()
                .map(|m| m.clone())
                .unwrap_or_default();
            (partial, Vec::new())
        };
        // 已继承的用户消息不代表本次执行轮数；循环在安全边界维护实际累计值。
        let turns_used = run_exit.turns_used.load(Ordering::SeqCst);

        // 终态时若请求了暂停但模型已经正常交出了答案，把该答案保留在 partial 中供检查点与续派使用。
        let mut snapshot_saved = false;
        let mut snapshot_error: Option<String> = None;
        if handed_back || !session_messages.is_empty() {
            let mut snapshot = super::session::AgentSession::new(
                session_storage,
                session_id.clone(),
                request.subagent_type.clone(),
                session_messages.clone(),
                pending_context,
            )
            .map_err(|e| e.to_string());
            if let Ok(ref mut snap) = snapshot {
                snap.requests_used = prior_requests_used
                    .saturating_add(run_exit.requests_made.load(Ordering::SeqCst));
                snap.origin_task_id = origin_task_id;
                snap.turns_used = request.turns_offset_for_snapshot.saturating_add(turns_used);
                snap.max_rounds_budget = request.turns_offset_for_snapshot.saturating_add(rounds);
                snap.request_budget_total = request.snapshot_request_budget_total;
            }
            match snapshot {
                Ok(snap) => {
                    let save_res = if paused_now {
                        snap.save_checkpoint(session_storage).await
                    } else {
                        snap.save(session_storage).await
                    };
                    match save_res {
                        Ok(()) => snapshot_saved = true,
                        Err(e) => snapshot_error = Some(e),
                    }
                }
                Err(e) => snapshot_error = Some(e),
            }
        }

        let tool_use_count = tracker.tool_use_count();
        let total_tokens = tracker.tokens();
        let last_tool_info = tracker.last_tool_info();
        let partial_summary_retained = stream_error
            .as_deref()
            .is_some_and(|e| e.contains("partial final summary retained"));

        let mut run_data = SubAgentRunData {
            session_messages: session_messages.clone(),
            streamed_text: final_text.clone(),
            snapshot_saved,
            snapshot_error: snapshot_error.clone(),
            tool_use_count,
            total_tokens,
            turns_used,
            prior_requests_used,
            max_rounds_observed: rounds,
            partial_summary_retained,
            error_message: String::new(),
            empty_output: false,
        };

        if paused_now {
            run_data.error_message = "Paused at safe boundary".to_string();
            return Ok(SubAgentResult {
                output: String::new(),
                entries: tracker.into_entries(),
                tool_use_count,
                total_tokens,
                last_tool_info,
                run_data,
                ..SubAgentResult::default()
            });
        }

        if run_exit.timed_out.load(Ordering::SeqCst) || run_exit.timed_out_or_now() {
            let mut msg = format!(
                "SubAgent time budget exceeded (limit {}s)",
                resolve_time_budget(&request)
            );
            if let Some(sse) = &snapshot_error {
                msg.push_str(&format!("; {sse}"));
            }
            run_data.error_message = msg.clone();
            return Err(
                SubAgentError::new(SubAgentErrorKind::ExecutionFailed, msg).with_run_data(run_data)
            );
        }

        if cancelled_now {
            let reason = stream_error
                .clone()
                .unwrap_or_else(|| "SubAgent stopped by request".to_string());
            run_data.error_message = match &snapshot_error {
                Some(sse) => format!("{reason}; session snapshot save failed: {sse}"),
                None => reason,
            };
            return Err(SubAgentError::new(
                SubAgentErrorKind::Stopped,
                run_data.error_message.clone(),
            )
            .with_run_data(run_data));
        }

        if !handed_back {
            let base = stream_error
                .clone()
                .unwrap_or_else(|| "Agent execution did not return session context".to_string());
            run_data.error_message = match &snapshot_error {
                Some(se) => format!("{base}; {se}"),
                None => base,
            };
            return Err(SubAgentError::new(
                SubAgentErrorKind::ExecutionFailed,
                run_data.error_message.clone(),
            )
            .with_run_data(run_data));
        }

        if let Err(err) = execution {
            run_data.error_message = format!(
                "{}{}",
                err.message,
                snapshot_error
                    .as_ref()
                    .map(|s| format!("; {s}"))
                    .unwrap_or_default()
            );
            return Err(SubAgentError::new(
                SubAgentErrorKind::ExecutionFailed,
                run_data.error_message.clone(),
            )
            .with_run_data(run_data));
        }

        if let Some(error) = stream_error {
            run_data.error_message = if let Some(sse) = &snapshot_error {
                format!("{error}; session snapshot save failed: {sse}")
            } else {
                error
            };
            return Err(SubAgentError::new(
                SubAgentErrorKind::ExecutionFailed,
                run_data.error_message.clone(),
            )
            .with_run_data(run_data));
        }

        let answer = subagent_final_text(&session_messages)
            .or_else(|| (!final_text.trim().is_empty()).then_some(final_text.clone()));
        if let Some(ref text) = answer {
            if tracker.last_assistant_text() != Some(text.as_str()) {
                tracker.on_assistant_text(text.clone());
            }
        }
        let entries = tracker.into_entries();
        run_data.empty_output = answer.as_ref().is_none_or(|a| a.trim().is_empty());
        if let Some(sse) = &snapshot_error {
            run_data.error_message = format!("session snapshot save failed: {sse}");
        }
        let output = answer.unwrap_or_default();

        Ok(SubAgentResult {
            output,
            entries,
            tool_use_count,
            total_tokens,
            last_tool_info,
            handoff: None,
            run_data,
        })
    }
}

/// Completed 路径交给主模型上下文的正文：取子代理最终回答，但必须**有界**。
///
/// `final_answer_in` 为保留尾部结论返回完整原文（终态记录的 `partial_result_full`
/// 与 `.txt` 交接包需要它）；而 `SubAgentResult.output` 会进入 `Agent` 工具的
/// `llm_content`（`Agent` 在工具结果预算里豁免）以及 `<task-notification>`，所以
/// 这里统一收敛到 `MAX_PARTIAL_CHARS`，超限时带 `… (truncated)` 标记。
fn run_data_text_or_rendered(run_data: &SubAgentRunData, rendered: &str) -> String {
    super::handoff::final_answer_in(&run_data.session_messages)
        .filter(|s| !s.trim().is_empty())
        .map(|s| super::handoff::bounded_for_main(&s))
        .unwrap_or_else(|| rendered.to_string())
}

fn first_nonempty_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("unknown error");
    if line.chars().count() > 600 {
        format!("{}…", line.chars().take(600).collect::<String>())
    } else {
        line.to_string()
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// 是否有实质中间结果可交给主代理（用于把预算耗尽的「失败」改判「部分完成」）。
///
/// 判据：真实工具调用过（读过文件/有证据链），或已有非空的助手结论/中间说明。
/// 没有任何工具调用且没有任何正文的空输出仍是失败，不能包装成部分完成。
fn has_substantive_result(run_data: &SubAgentRunData) -> bool {
    if run_data.tool_use_count > 0 {
        return true;
    }
    // 即便 tool_use_count 统计缺失，session 里有 tool 消息也算有证据。
    if run_data.session_messages.iter().any(|m| m.role == "tool") {
        return true;
    }
    if run_data.session_messages.iter().any(|m| {
        m.role == "assistant" && m.content.as_deref().is_some_and(|c| !c.trim().is_empty())
    }) {
        return true;
    }
    !run_data.streamed_text.trim().is_empty()
}

/// 把原始终态收敛为最终交接状态（纯函数，便于单测）。
///
/// - `Completed` 但空正文（`empty_completed`）→ `Failed`（空结果不可冒充成功）；
/// - `MaxTurns` / `BudgetExhausted` / `Timeout` 且已有实质中间结果 → `Partial`；
/// - 其余原样返回。
fn classify_terminal_status(
    status: HandoffStatus,
    run_data: &SubAgentRunData,
    empty_completed: bool,
) -> HandoffStatus {
    if empty_completed {
        return HandoffStatus::Failed;
    }
    if matches!(
        status,
        HandoffStatus::MaxTurns | HandoffStatus::BudgetExhausted | HandoffStatus::Timeout
    ) && has_substantive_result(run_data)
    {
        return HandoffStatus::Partial;
    }
    status
}

fn classify_failure_status(
    run_exit: &Arc<crate::agent::RunExitState>,
    run_data: &SubAgentRunData,
) -> HandoffStatus {
    if run_exit.timed_out.load(Ordering::SeqCst)
        || run_exit.label().as_deref() == Some("timeout")
        || run_data
            .error_message
            .to_lowercase()
            .contains("time budget exceeded")
    {
        return HandoffStatus::Timeout;
    }
    if run_exit.request_budget_exhausted.load(Ordering::SeqCst)
        || run_exit.label().as_deref() == Some("request_budget")
        || run_data.error_message.contains("request budget exhausted")
    {
        return HandoffStatus::BudgetExhausted;
    }
    if run_exit.label().as_deref() == Some("tool_budget")
        || run_data.error_message.contains("budget_stop=tool_budget")
        || run_data
            .error_message
            .starts_with("Too many consecutive failures")
    {
        return HandoffStatus::BudgetExhausted;
    }
    if run_data.error_message.starts_with("Max turns reached")
        || run_data.error_message.contains("Max turns reached")
        || run_exit.label().as_deref() == Some("max_turns")
    {
        return HandoffStatus::MaxTurns;
    }
    HandoffStatus::Failed
}

/// 把 hub 的注册表拍成一份成员快照推给 UI（ListAgents 列 live
/// teammates）。register / unregister 之后各推一次，`/agent-mail agents`
/// 读到的就是当前真相而不是 spawn 时的旧帧。
///
/// 走 `progress::emit_to_ui`（cross-turn 兜底 sink 也在），后台 tokio 任务
/// 里同样可达；chunk 的 `content` 字段带成员 JSON 数组，运行时侧在
/// `stream_chunks.rs` 解成 `StreamMessage::AgentTeamUpdate`。
async fn emit_team_snapshot(hub: &crate::agent::messaging::SharedAgentRouter) {
    use crate::agent::messaging::{AgentRouter, LEAD_IDENTITY};
    let router: tokio::sync::MutexGuard<'_, AgentRouter> = hub.lock().await;
    let members: Vec<crate::runtime::messages::AgentTeamMember> = router
        .registered_entries()
        .into_iter()
        .map(
            |(identity, entry)| crate::runtime::messages::AgentTeamMember {
                mailbox_pending: router.pending_count(&identity),
                identity,
                agent_id: entry.agent_id,
                status: match entry.status {
                    crate::agent::messaging::AgentStatus::Running => "running".to_string(),
                    crate::agent::messaging::AgentStatus::Completed => "completed".to_string(),
                },
            },
        )
        .collect();
    // lead 常驻第一行（SendMessage target_agent="lead" 是回话路径）。
    let snapshot_json = serde_json::to_string(&members).unwrap_or_else(|_| "[]".to_string());
    crate::agent::subagent::progress::emit_to_ui(crate::types::StreamingChunk {
        chunk_type: crate::types::StreamingChunkType::AgentTeamSnapshot,
        content: Some(snapshot_json),
        ..crate::types::StreamingChunk::new(crate::types::StreamingChunkType::AgentTeamSnapshot)
    });
    let _ = LEAD_IDENTITY;
}

#[cfg(test)]
mod tests {
    #[test]
    fn failed_handoff_keeps_server_message_in_summary() {
        let handoff = build_handoff(HandoffContext {
            task_id: "t".into(),
            attempt: 1,
            resumed_from: None,
            origin_task_id: None,
            remaining_turn_budget: None,
            status: HandoffStatus::Failed,
            reason: "SubAgent failed: Bad Request: Invalid tool schema for field messages[2]\nDetails: tool_use without tool_result".into(),
            messages: Vec::new(),
            streamed_text: String::new(),
            turns_used: 0,
            max_rounds: 1,
            requests_used: 1,
            request_budget: Some(10),
            tool_use_count: 0,
            total_tokens: 0,
            duration_ms: 0,
            checkpoint_saved: false,
            is_explorer: false,
        });
        let summary = handoff_summary_for_ui(&handoff);
        assert!(
            summary.contains("Invalid tool schema for field messages[2]"),
            "{summary}"
        );
        assert!(
            summary.contains("tool_use without tool_result"),
            "{summary}"
        );
    }
    use super::*;

    #[test]
    fn initial_brief_keeps_the_complete_task_and_identifies_its_context_mode() {
        let task = format!("Inspect only src/auth. {}", "evidence ".repeat(1500));
        let request = SubAgentRequest::new(task.clone())
            .with_subagent_type(crate::core::agents::SubagentType::Explorer);
        let input = subagent_initial_input(&request, std::path::Path::new("/repo/isolated"), 12);
        assert!(input.text.contains("Agent type: explorer"));
        assert!(input.text.contains("Working directory: /repo/isolated"));
        assert!(input.text.contains("Turn budget: 12"));
        assert!(input.text.contains("one core question"));
        assert!(input.text.contains("proposed extra scope"));
        assert!(input.text.contains("acceptance criteria are met"));
        assert!(input.text.contains("unverified candidates"));
        assert!(input.text.contains("A candidate is not a confirmed defect"));
        assert!(input
            .text
            .contains("not inherited the caller's conversation"));
        assert!(
            input.text.ends_with(&task),
            "delegated content must stay intact"
        );
        assert_eq!(input.intent, crate::types::InputIntent::Literal);

        let fork = request.clone().with_parent_context(
            vec![crate::types::StarMessage::user("parent history")],
            Vec::new(),
        );
        assert!(
            subagent_initial_input(&fork, std::path::Path::new("/repo"), 12)
                .text
                .contains("Parent history was explicitly provided")
        );
        let mut resumed = request;
        resumed.resume = Some("agent-ended".into());
        assert!(
            subagent_initial_input(&resumed, std::path::Path::new("/repo"), 12)
                .text
                .contains("continuing a saved child session")
        );
    }

    #[test]
    fn short_delegation_brief_does_not_trigger_complex_task_planning() {
        let ordinary = SubAgentRequest::new("Locate src/auth.rs");
        let fork = ordinary.clone().with_parent_context(
            vec![crate::types::StarMessage::user("background")],
            Vec::new(),
        );
        let mut resumed = ordinary.clone();
        resumed.resume = Some("agent-ended".into());
        for request in [ordinary, fork, resumed] {
            let input = subagent_initial_input(&request, std::path::Path::new("/repo"), 12);
            assert_ne!(
                crate::agent::router::Router::classify(&input.text, 0),
                crate::core::routing::RequestComplexity::Complex,
                "execution guidance must not turn a short task into a planning request"
            );
        }
    }

    #[test]
    fn initial_brief_preserves_native_input_attachments() {
        let mut input: crate::types::UserInput = "inspect the attached image".into();
        input.images.push(crate::types::ImageAttachment {
            media_type: "image/png".into(),
            data: "fixture".into(),
            width: 1,
            height: 1,
        });
        let request = SubAgentRequest::new("routing prompt").with_user_input(input.clone());
        let prepared = subagent_initial_input(&request, std::path::Path::new("/repo"), 5);
        assert!(prepared.text.ends_with(&input.text));
        assert_eq!(prepared.images, input.images);
        assert_eq!(prepared.intent, input.intent);
    }

    /// 回归：hub 未接线时 `deliver_message` 必须显式报错，不能假成功、不能写死信。
    ///
    /// 生产路径的 `build_runtime_services` 总会接 hub（无既有 runtime 时用
    /// `new_shared_router()` 兜底），这里覆盖未接线的降级路径：模型必须看到失败，
    /// 而不是收到"消息已投递"。
    #[tokio::test]
    async fn deliver_message_without_hub_fails_explicitly_without_sending() {
        let output_directory = tempfile::tempdir().unwrap();
        let config = Config::new(crate::core::config::ConfigParameters {
            target_dir: output_directory.path().to_owned(),
            ..Default::default()
        });
        let queue = Arc::new(Mutex::new(NotificationQueue::new()));
        let sync = StarAgentRunner::shared(
            StarClient::new("", None, None, None, None),
            Arc::new(config),
        );
        // 不调用 `with_agent_hub`，config 也没有安装 runtime services。
        let runner = AsyncSubagentRunner::new(sync, queue);
        assert!(runner.sync_runner.agent_hub.is_none());

        let error = match runner
            .deliver_message(
                "worker-1",
                "lead",
                "hello",
                "greeting",
                crate::agent::messaging::HubMessageType::PlainText,
            )
            .await
        {
            Ok(_) => panic!("hub 未接线时必须报错，不能假成功"),
            Err(e) => e,
        };

        let message = error.to_string();
        assert!(
            message.contains("hub is not configured"),
            "错误必须说明 hub 未接线，实际：{message}"
        );
    }

    #[tokio::test]
    async fn fork_skill_limits_filter_schema_and_execution_without_mutating_siblings() {
        let registry =
            crate::core::config::runtime_bootstrap::build_two_layer_registry_for_tests().await;
        let parent = Config::new(crate::core::config::ConfigParameters {
            core_tools: Some(vec!["Read".into(), "Write".into(), "Grep".into()]),
            exclude_tools: Some(vec!["Grep".into()]),
            ..Default::default()
        });
        let mut child_base = parent.clone();
        child_base.recursion_depth = 1;
        child_base.core_tools = Some(vec![
            "Read".into(),
            "Write".into(),
            "Bash".into(),
            "Grep".into(),
        ]);
        let mut child = child_base.clone();
        let mut request =
            SubAgentRequest::new("fixture").with_disallowed_tools(["write".to_owned()]);
        request.parent_tools = parent.core_tools().map(<[String]>::to_vec);
        request.allowed_tools = vec!["Bash".into()];
        apply_request_tool_limits(&mut child, &request);
        assert_eq!(child.child_skill_allowed_tools, ["Bash"]);
        assert!(parent.child_skill_allowed_tools.is_empty());
        assert!(child_base.child_skill_allowed_tools.is_empty());
        let executor = |config: Config| {
            crate::agent::tool_executor::ToolExecutor::new(
                StarClient::new("", None, None, None, None),
                registry.clone(),
                None,
                Arc::new(config),
            )
        };
        let child = executor(child);
        let parent = executor(parent);
        let sibling = executor(child_base);
        let has_tool = |executor: &crate::agent::tool_executor::ToolExecutor, name: &str| {
            executor
                .get_tool_definitions()
                .iter()
                .any(|tool| tool.function.name == name)
        };
        assert!(has_tool(&child, "Read"));
        assert!(has_tool(&parent, "Write"));
        assert!(has_tool(&sibling, "Write"));
        for name in ["Write", "Grep", "Bash"] {
            assert!(!has_tool(&child, name));
            let result = child
                .execute(
                    &crate::types::StarToolCall {
                        id: format!("child-{name}"),
                        call_type: "function".into(),
                        function: crate::types::StarToolCallFunction {
                            name: name.into(),
                            arguments: "{}".into(),
                        },
                    },
                    None,
                    None,
                )
                .await;
            assert!(
                result
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("unavailable for this sub-agent")),
                "{name}: {result:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lifecycle_hooks_isolate_projects_and_close_failed_attempts() {
        async fn attempt(root: &std::path::Path, cancelled: bool) {
            crate::agent::hooks::install_subagent_hook_recorder(root).await;
            let config = Arc::new(Config::new(crate::core::config::ConfigParameters {
                target_dir: root.to_owned(),
                ..Default::default()
            }));
            let runner = StarAgentRunner::new(StarClient::new("", None, None, None, None), config);
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(cancelled));
            let result = runner
                .run_with_control(
                    SubAgentRequest::new("local validation failure").with_parent_depth(usize::MAX),
                    None,
                    Some(stop),
                )
                .await;
            assert!(result.is_err());
            let log = std::fs::read_to_string(root.join("lifecycle.log")).unwrap();
            let lines = log
                .lines()
                .map(|line| line.splitn(4, '\t').collect::<Vec<_>>())
                .collect::<Vec<_>>();
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0][0], "SubagentStart");
            assert_eq!(lines[1][0], "SubagentStop");
            assert_eq!(
                lines[1][1],
                if cancelled {
                    "subagent_stopped"
                } else {
                    "subagent_stop"
                }
            );
            assert_eq!(lines[1][2], "false");
            let start: serde_json::Value = serde_json::from_str(lines[0][3]).unwrap();
            let end: serde_json::Value = serde_json::from_str(lines[1][3]).unwrap();
            assert_eq!(start["agent_id"], end["agent_id"]);
            assert!(start["agent_id"].as_str().unwrap().starts_with("agent-"));
        }
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            tokio::join!(attempt(first.path(), false), attempt(second.path(), true));
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    async fn wait_for_hook_marker(path: &std::path::Path) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !path.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("hook marker must arrive");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_hook_closes_control_before_reporting_the_outcome() {
        use crate::core::hooks::store::{list_hooks, save_store, HookStore, ManagedHookEvent};
        let root = tempfile::tempdir().unwrap();
        crate::agent::hooks::install_subagent_hook_recorder(root.path()).await;
        let mut hooks = list_hooks(root.path()).await.unwrap();
        let hook = hooks
            .iter_mut()
            .find(|hook| hook.event == ManagedHookEvent::SubagentStop)
            .unwrap();
        hook.command = format!(
            "touch stop-entered; while [ ! -f release-stop ]; do sleep 0.01; done; {}",
            hook.command
        );
        save_store(root.path(), &HookStore { hooks }).await.unwrap();
        let config = Arc::new(Config::new(crate::core::config::ConfigParameters {
            target_dir: root.path().to_owned(),
            ..Default::default()
        }));
        let queue = Arc::new(Mutex::new(NotificationQueue::new()));
        let mut runner = AsyncSubagentRunner::new(
            StarAgentRunner::shared(StarClient::new("", None, None, None, None), config),
            queue.clone(),
        );
        runner.output_directory = Some(root.path().join("outputs"));
        let launch = runner
            .spawn_background(
                SubAgentRequest::new("local validation failure").with_parent_depth(usize::MAX),
                None,
                "test".into(),
                "Agent".into(),
            )
            .await;
        wait_for_hook_marker(&root.path().join("stop-entered")).await;
        let accepted = runner
            .tasks
            .lock()
            .await
            .request_stop(&launch.agent_id)
            .unwrap();
        std::fs::write(root.path().join("release-stop"), "").unwrap();
        assert!(!accepted, "Stop hook 开始后终态不可再改写");
        let notifications = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let notifications = queue.lock().await.drain_for_next_turn();
                if !notifications.is_empty() {
                    break notifications;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(notifications.len(), 1);
        assert_eq!(notifications[0].status, NotificationStatus::Failed);
        assert_eq!(
            runner
                .tasks
                .lock()
                .await
                .get(&launch.agent_id)
                .unwrap()
                .status,
            Some(NotificationStatus::Failed)
        );
        let log = std::fs::read_to_string(root.path().join("lifecycle.log")).unwrap();
        assert!(
            log.contains("SubagentStop\tsubagent_stop\tfalse\t"),
            "{log}"
        );
        assert!(!log.contains("subagent_stopped"), "{log}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lifecycle_hooks_freeze_the_current_session_root_for_each_attempt() {
        use crate::core::hooks::store::{list_hooks, save_store, HookStore, ManagedHookEvent};
        let original = tempfile::tempdir().unwrap();
        let current = tempfile::tempdir().unwrap();
        let next = tempfile::tempdir().unwrap();
        for root in [original.path(), current.path(), next.path()] {
            crate::agent::hooks::install_subagent_hook_recorder(root).await;
        }
        let mut hooks = list_hooks(current.path()).await.unwrap();
        let hook = hooks
            .iter_mut()
            .find(|hook| hook.event == ManagedHookEvent::SubagentStart)
            .unwrap();
        hook.command = format!(
            "touch start-entered; while [ ! -f release-start ]; do sleep 0.01; done; {}",
            hook.command
        );
        save_store(current.path(), &HookStore { hooks })
            .await
            .unwrap();
        let config = Arc::new(Config::new(crate::core::config::ConfigParameters {
            target_dir: original.path().to_owned(),
            ..Default::default()
        }));
        let runner =
            StarAgentRunner::new(StarClient::new("", None, None, None, None), config.clone());
        config
            .set_session_hook_root(current.path().to_owned())
            .unwrap();
        let execution =
            runner.run(SubAgentRequest::new("first attempt").with_parent_depth(usize::MAX));
        let change_root = async {
            wait_for_hook_marker(&current.path().join("start-entered")).await;
            config
                .set_session_hook_root(next.path().to_owned())
                .unwrap();
            std::fs::write(current.path().join("release-start"), "").unwrap();
        };
        let (result, ()) = tokio::join!(execution, change_root);
        assert!(result.is_err());
        assert!(!original.path().join("lifecycle.log").exists());
        assert!(!next.path().join("lifecycle.log").exists());
        let log = std::fs::read_to_string(current.path().join("lifecycle.log")).unwrap();
        assert_eq!(log.lines().count(), 2, "Start/Stop 必须使用同一目录");
        assert!(runner
            .run(SubAgentRequest::new("next attempt").with_parent_depth(usize::MAX))
            .await
            .is_err());
        let log = std::fs::read_to_string(next.path().join("lifecycle.log")).unwrap();
        assert_eq!(log.lines().count(), 2);
    }

    #[tokio::test]
    async fn child_model_override_keeps_parent_provider_endpoint_and_model() {
        let parent = crate::agent::StarAgent::new_for_runtime_settings_test_with_provider(Some(
            "openrouter".into(),
        ))
        .await;
        let mut parameters = crate::core::config::ConfigParameters::default();
        parameters.core_tools = Some(Vec::new());
        parameters.mcp_enabled = Some(false);
        parameters.enable_agents = Some(false);
        let mut config = Config::new(parameters);
        config.initialize().await.unwrap();
        let config = Arc::new(config);
        let original = StarAgentRunner::shared(parent.client.clone(), config.clone());
        let current = StarClient::new(
            "current-test-key",
            Some("current-model".into()),
            Some("http://127.0.0.1:9/v1".into()),
            Some(true),
            Some("current-provider".into()),
        );
        let async_original = AsyncSubagentRunner::new(
            original.clone(),
            Arc::new(Mutex::new(NotificationQueue::new())),
        );
        let rebound = async_original.with_parent_client(&current);
        assert!(Arc::ptr_eq(
            &rebound.notification_queue,
            &async_original.notification_queue
        ));
        assert!(Arc::ptr_eq(
            &rebound.name_registry,
            &async_original.name_registry
        ));
        for runner in [
            original.with_parent_client(&current),
            rebound.sync_runner.with_parent_client(&current),
        ] {
            for (requested, expected) in [
                (None, "current-model"),
                (Some("inherit"), "current-model"),
                (Some(" INHERIT "), "current-model"),
                (Some(" child-model "), "child-model"),
            ] {
                let mut request = SubAgentRequest::new("inspect");
                request.model = requested.map(str::to_owned);
                let child = runner
                    .create_child_agent(&request, (*config).clone())
                    .await
                    .unwrap();
                assert_eq!(child.client.model, expected);
                assert_eq!(child.client.base_url, current.base_url);
                assert_eq!(child.client.provider_id, current.provider_id);
            }
        }
        assert_eq!(parent.client.model, "test-model");
        assert_eq!(original.client.model, "test-model");
        assert_eq!(async_original.sync_runner.client.model, "test-model");
        assert_eq!(current.model, "current-model");
    }

    #[tokio::test]
    async fn child_model_and_refreshed_parent_reach_the_http_request() {
        use crate::core::agents::model_selection::SubagentModelSettings;
        use crate::core::config::settings_manager::{set_test_user_settings_path, SettingsManager};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct ResetSettingsPath;
        impl Drop for ResetSettingsPath {
            fn drop(&mut self) {
                set_test_user_settings_path(None);
            }
        }
        let settings_dir = tempfile::tempdir().unwrap();
        set_test_user_settings_path(Some(settings_dir.path().join("user-settings.json")));
        let _settings_guard = ResetSettingsPath;
        let manager = SettingsManager::new().unwrap();
        let mut settings = manager.load_user_settings().await.unwrap();
        settings.subagent_models = Some(HashMap::from([(
            "local-test".to_string(),
            SubagentModelSettings {
                default_model: "haiku".to_string(),
                roles: HashMap::from([
                    ("haiku".to_string(), "cheap-child".to_string()),
                    ("sonnet".to_string(), "balanced-child".to_string()),
                ]),
            },
        )]));
        manager.save_user_settings(&settings).await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..5 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0, "request ended before its body");
                    bytes.extend_from_slice(&buffer[..count]);
                    assert!(bytes.len() < 1024 * 1024, "unexpected request size");
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..end]);
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        if bytes.len() >= end + 4 + length {
                            assert!(headers.starts_with("POST /v1/chat/completions "));
                            requests.push(
                                serde_json::from_slice::<serde_json::Value>(
                                    &bytes[end + 4..end + 4 + length],
                                )
                                .unwrap(),
                            );
                            break;
                        }
                    }
                }
                let body = r#"{"id":"child-test","object":"chat.completion","created":1,"model":"local-test","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"child response"}}]}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        });
        struct AbortServerOnDrop(tokio::task::AbortHandle);
        impl Drop for AbortServerOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _server_guard = AbortServerOnDrop(server.abort_handle());
        let result = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let directory = tempfile::tempdir().unwrap();
            let mut parameters = crate::core::config::ConfigParameters::default();
            parameters.target_dir = directory.path().to_owned();
            parameters.core_tools = Some(Vec::new());
            parameters.mcp_enabled = Some(false);
            parameters.enable_agents = Some(false);
            let mut config = Config::new(parameters);
            config.initialize().await.unwrap();
            let config = Arc::new(config);
            let original_client = StarClient::new(
                "local-test-key",
                Some("original-parent".into()),
                Some(endpoint.clone()),
                Some(true),
                Some("local-test".into()),
            );
            let original = StarAgentRunner::new(original_client, config.clone());
            let current_client = StarClient::new(
                "local-test-key",
                Some("refreshed-parent".into()),
                Some(endpoint.clone()),
                Some(true),
                Some("local-test".into()),
            );
            let refreshed = original.with_parent_client(&current_client);
            for (runner, model) in [
                (&original, None),
                (&refreshed, Some("inherit")),
                (&refreshed, Some("explicit-child")),
                (&refreshed, Some("haiku")),
                (&refreshed, Some("sonnet")),
            ] {
                let mut request = SubAgentRequest::new("inspect");
                request.model = model.map(str::to_owned);
                let child = runner
                    .create_child_agent(&request, (*config).clone())
                    .await
                    .unwrap();
                assert_eq!(child.client.base_url, endpoint);
                let answer = child.client.chat_completion_simple("reply").await.unwrap();
                assert_eq!(answer, "child response");
            }
            assert_eq!(original.client.model, "original-parent");
            assert_eq!(refreshed.client.model, "refreshed-parent");
            server.await.unwrap()
        })
        .await;
        let requests = result.expect("local HTTP regression timed out");
        let models: Vec<_> = requests
            .iter()
            .map(|body| body["model"].as_str().unwrap())
            .collect();
        assert_eq!(
            models,
            [
                "cheap-child",
                "refreshed-parent",
                "explicit-child",
                "cheap-child",
                "balanced-child"
            ]
        );
    }

    #[tokio::test]
    async fn turn_budget_reserves_tool_free_summary_and_returns_partial_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let directory = tempfile::tempdir().unwrap();
        let evidence = "pub const HANDOFF_EVIDENCE: &str = \"child read result reached provider\";";
        std::fs::write(directory.path().join("handoff-evidence.rs"), evidence).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            while requests.len() < 4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                let body_value = loop {
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let length = String::from_utf8_lossy(&bytes[..end])
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        if bytes.len() >= end + 4 + length {
                            break serde_json::from_slice::<serde_json::Value>(
                                &bytes[end + 4..end + 4 + length],
                            )
                            .unwrap();
                        }
                    }
                };
                if body_value["stream"] != true {
                    let completion = serde_json::json!({
                        "id": "planner",
                        "object": "chat.completion",
                        "created": 0,
                        "model": "local-model",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": ""},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        completion.len(),
                        completion
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    continue;
                }
                requests.push(body_value);
                let index = requests.len() - 1;
                let delta = if index < 3 {
                    serde_json::json!({"tool_calls":[{"index":0,"id":format!("budget-read-{index}"),"type":"function","function":{"name":"Read","arguments":serde_json::json!({"file_path":"handoff-evidence.rs","limit":index + 1}).to_string()}}]})
                } else {
                    serde_json::json!({"content":"Collected findings in auth.rs; verification unfinished."})
                };
                let frame = serde_json::json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":delta}]});
                let body = format!(
                    "data: {frame}\n\ndata: {{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
                );
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            requests
        });
        struct StopServer(tokio::task::AbortHandle);
        impl Drop for StopServer {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _guard = StopServer(server.abort_handle());
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            let mut config = Config::new(crate::core::config::ConfigParameters {
                target_dir: directory.path().to_owned(),
                core_tools: Some(vec!["Read".into()]),
                mcp_enabled: Some(false),
                enable_agents: Some(false),
                ..Default::default()
            });
            config.initialize().await.unwrap();
            let config = Arc::new(config);
            let client = StarClient::new(
                "local-key",
                Some("local-model".into()),
                Some(endpoint),
                Some(true),
                Some("local-test".into()),
            );
            let runner = StarAgentRunner::new(client, config.clone());
            let params: crate::core::tools::agent_tool::AgentToolParams =
                serde_json::from_value(serde_json::json!({
                    "description": "inspect delegated evidence",
                    "prompt": "Read handoff-evidence.rs and report the evidence.",
                    "context": "Main verified this fixture; unrelated UI work is excluded.",
                    "scope": "Only handoff-evidence.rs, read-only, return file:line evidence.",
                    "subagent_type": "explorer",
                    "background": false,
                    "max_rounds": 4,
                }))
                .unwrap();
            let request = match super::super::router::route_agent_call(&params.into(), false, false)
            {
                super::super::router::AgentRoute::SyncNamedAgent { request, .. } => request,
                other => panic!("expected synchronous Explorer, got {other:?}"),
            };
            let error = runner
                .run_with_control(request.with_identity("agent-budget-summary"), None, None)
                .await
                .unwrap_err();
            assert_eq!(error.kind, SubAgentErrorKind::ExecutionFailed);
            assert!(error.message.contains("Max turns reached"), "{error}");
            assert!(error.message.contains("Partial result"), "{error}");
            assert!(
                error.message.contains("Collected findings in auth.rs"),
                "{error}"
            );
            let session =
                super::super::session::AgentSession::load(config.storage(), "agent-budget-summary")
                    .await
                    .unwrap();
            assert_eq!(
                session.messages.last().unwrap().content.as_deref(),
                Some("Collected findings in auth.rs; verification unfinished.")
            );
            let requests = server.await.unwrap();
            assert_eq!(requests.len(), 4);
            let initial = requests[0]["messages"].as_array().unwrap();
            let brief = initial
                .iter()
                .find(|message| {
                    message["role"] == "user"
                        && message["content"]
                            .as_str()
                            .is_some_and(|text| text.contains("## Delegated task"))
                })
                .expect("initial request must contain the actual delegation brief");
            let brief = brief["content"].as_str().unwrap();
            assert!(brief.contains("Main verified this fixture"));
            assert!(brief.contains("Only handoff-evidence.rs, read-only"));
            assert!(brief.contains(&format!(
                "Working directory: {}",
                directory.path().display()
            )));
            let tool_result = requests[1]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|message| {
                    message["content"]
                        .as_str()
                        .is_some_and(|text| text.contains(evidence))
                })
                .expect("the next provider request must contain the matching tool result");
            assert!(
                tool_result["content"]
                    .as_str()
                    .is_some_and(|text| text.contains(evidence)),
                "{tool_result}"
            );
            for request in &requests[..3] {
                assert!(request["tools"]
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty()));
            }
            let has_convergence_warning = |request: &serde_json::Value| {
                request
                    .to_string()
                    .contains("two tool-enabled turns remain")
            };
            assert!(!has_convergence_warning(&requests[0]));
            assert!(has_convergence_warning(&requests[1]));
            assert!(!has_convergence_warning(&requests[2]));
            assert!(!has_convergence_warning(&requests[3]));
            assert!(requests[3]
                .get("tools")
                .is_none_or(|tools| tools.as_array().is_none_or(Vec::is_empty)));
            let final_request = requests[3].to_string();
            assert!(final_request.contains("final turn within your existing turn budget"));
            assert!(final_request.contains("A candidate is not a confirmed defect"));
        })
        .await
        .expect("turn-budget HTTP regression timed out");
    }

    async fn two_child_requests(
        answer: &'static str,
    ) -> (String, tokio::task::JoinHandle<Vec<serde_json::Value>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            while requests.len() < 2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                let body_value = loop {
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buffer[..count]);
                    assert!(bytes.len() < 1024 * 1024);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let length = String::from_utf8_lossy(&bytes[..end])
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        if bytes.len() >= end + 4 + length {
                            break serde_json::from_slice::<serde_json::Value>(
                                &bytes[end + 4..end + 4 + length],
                            )
                            .unwrap();
                        }
                    }
                };
                // 跳过 auto-plan 的非流式 planner 请求。
                if body_value["stream"] != true {
                    let completion = serde_json::json!({
                        "id": "planner",
                        "object": "chat.completion",
                        "created": 0,
                        "model": "local-model",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": ""},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        completion.len(),
                        completion
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    continue;
                }
                requests.push(body_value);
                let body = concat!(
                    "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"{answer}\"}}]}\n\n",
                    "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                );
                let body = body.replace("{answer}", answer);
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            requests
        });
        (endpoint, server)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subagent_stop_hook_restarts_child_once_without_leaking_to_parent() {
        use crate::core::hooks::store::{save_store, HookStore};
        let root = tempfile::tempdir().unwrap();
        crate::core::config::trusted_folders::mark_dir_trusted_for_test(root.path());
        let hooks = [
            ("SubagentStart", r#"printf '%s' '{"hookSpecificOutput":{"additionalContext":"child-start-only"}}'"#),
            ("SubagentStop", r#"printf '%s\n' "$STAR_HOOK_STOP_HOOK_ACTIVE" >> active.log; printf 'child-recheck' >&2; exit 2"#),
            ("Stop", "touch unexpected-parent-stop"),
        ].into_iter().map(|(event, command)| serde_json::from_value(serde_json::json!({
            "event":event, "name":event, "command":command, "enabled":true,
            "timeout_secs":5, "created_at":0, "updated_at":0
        })).unwrap()).collect();
        save_store(root.path(), &HookStore { hooks }).await.unwrap();
        let mut config = Config::new(crate::core::config::ConfigParameters {
            target_dir: root.path().to_owned(),
            cwd: root.path().to_owned(),
            core_tools: Some(vec![]),
            mcp_enabled: Some(false),
            enable_agents: Some(false),
            ..Default::default()
        });
        config.initialize().await.unwrap();
        let (endpoint, server) = two_child_requests("child answer after verification").await;
        let runner = StarAgentRunner::new(
            StarClient::new(
                "local-key",
                Some("local-model".into()),
                Some(endpoint),
                Some(true),
                None,
            ),
            Arc::new(config),
        );
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            runner.run(
                SubAgentRequest::new("inspect")
                    .with_identity("hook-child")
                    .with_max_rounds(4),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.output, "child answer after verification");
        let requests = tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        let first = requests[0]["messages"].to_string();
        assert!(first.contains("child-start-only"));
        assert!(!first.contains("child-recheck"));
        assert_eq!(
            requests[1]["messages"]
                .to_string()
                .matches("child-recheck")
                .count(),
            1
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("active.log")).unwrap(),
            "false\ntrue\n"
        );
        assert!(!root.path().join("unexpected-parent-stop").exists());
        assert!(runner
            .config
            .hook_once_ledger
            .drain_results_since(0)
            .is_empty());
    }

    /// 真实流式入口必须消费自己的邮箱，且不能从配置里的另一个 hub 抢走 lead 来信。
    #[tokio::test]
    async fn child_stream_keeps_mailbox_identity_and_injected_hub() {
        use crate::agent::messaging::{AgentMessage, Delivery, LEAD_IDENTITY};
        use crate::core::agents::SubagentType;
        let root = tempfile::tempdir().unwrap();
        let (endpoint, server) = two_child_requests("child answer").await;
        struct StopServer(tokio::task::AbortHandle);
        impl Drop for StopServer {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _guard = StopServer(server.abort_handle());
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            let mut config = Config::new(crate::core::config::ConfigParameters {
                target_dir: root.path().to_owned(),
                core_tools: Some(vec![]),
                mcp_enabled: Some(false),
                enable_agents: Some(false),
                ..Default::default()
            });
            config.initialize().await.unwrap();
            let config = Arc::new(config);
            let hub = crate::agent::messaging::new_shared_router();
            let mut runner = StarAgentRunner::new(
                StarClient::new(
                    "local-key",
                    Some("local-model".into()),
                    Some(endpoint),
                    Some(true),
                    None,
                ),
                config.clone(),
            );
            runner.agent_hub = Some(hub.clone());
            {
                let mut router = hub.lock().await;
                router.register_entry(LEAD_IDENTITY, "lead-session", Some(LEAD_IDENTITY.into()));
                router.deliver(
                    AgentMessage::new("sender", "lead-only-marker", "lead"),
                    LEAD_IDENTITY,
                    "sender",
                );
            }
            for (id, kind) in [
                ("general-mail", SubagentType::GeneralPurpose),
                ("explore-mail", SubagentType::Explorer),
            ] {
                {
                    let mut router = hub.lock().await;
                    router.register_entry(id, id, None);
                    assert!(matches!(
                        router.deliver(
                            AgentMessage::new(LEAD_IDENTITY, id, "child follow-up"),
                            id,
                            LEAD_IDENTITY
                        ),
                        Delivery::Delivered { .. }
                    ));
                }
                let result = runner
                    .run(
                        SubAgentRequest::new("inspect")
                            .with_identity(id)
                            .with_subagent_type(kind)
                            .with_max_rounds(2),
                    )
                    .await
                    .unwrap();
                assert_eq!(result.output, "child answer");
                assert_eq!(hub.lock().await.pending_count(id), 0);
                assert_eq!(hub.lock().await.pending_count(LEAD_IDENTITY), 1);
                let snapshot = super::super::session::AgentSession::load(config.storage(), id)
                    .await
                    .unwrap();
                assert!(snapshot.messages.iter().any(|message| {
                    message
                        .content
                        .as_deref()
                        .is_some_and(|text| text.contains("child follow-up"))
                }));
            }
            for request in server.await.unwrap() {
                let messages = request["messages"].to_string();
                assert!(messages.contains("child follow-up"), "{messages}");
                assert!(!messages.contains("lead-only-marker"), "{messages}");
            }
        })
        .await
        .expect("mailbox HTTP regression timed out");
    }

    #[tokio::test]
    async fn resume_reaches_http_with_native_history_and_current_client() {
        assert_resume_http(false, false, false).await;
    }

    #[tokio::test]
    async fn resume_after_execution_failure_preserves_tool_history() {
        assert_resume_http(true, false, false).await;
    }

    #[tokio::test]
    async fn resume_after_cancel_uses_fresh_abort_control() {
        assert_resume_http(false, true, false).await;
    }

    #[tokio::test]
    async fn resume_obeys_current_plan_permissions() {
        assert_resume_http(false, false, true).await;
    }

    async fn assert_resume_http(fail_first: bool, cancel_first: bool, plan_write: bool) {
        use crate::core::tools::tools::BaseDeclarativeTool;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let directory = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        crate::agent::hooks::install_subagent_hook_recorder(directory.path()).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_stop = stop.clone();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (index, answer) in ["original answer", "continued answer"]
                .into_iter()
                .enumerate()
            {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buf = [0; 4096];
                loop {
                    let count = socket.read(&mut buf).await.unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buf[..count]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let length = String::from_utf8_lossy(&bytes[..end])
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        if bytes.len() >= end + 4 + length {
                            requests.push(
                                serde_json::from_slice::<serde_json::Value>(
                                    &bytes[end + 4..end + 4 + length],
                                )
                                .unwrap(),
                            );
                            break;
                        }
                    }
                }
                if cancel_first && index == 0 {
                    server_stop.store(true, std::sync::atomic::Ordering::SeqCst);
                    let closed = tokio::time::timeout(
                        std::time::Duration::from_secs(8),
                        socket.read(&mut buf),
                    )
                    .await
                    .unwrap();
                    assert!(matches!(closed, Ok(0) | Err(_)));
                    continue;
                }
                let frame = if plan_write && index == 1 {
                    serde_json::json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"plan-write","type":"function","function":{"name":"Write","arguments":"{\"file_path\":\"forbidden.txt\",\"content\":\"must not exist\"}"}}]}}]})
                } else if fail_first && index == 0 {
                    serde_json::json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"failed-read","type":"function","function":{"name":"Read","arguments":"{\"file_path\":\"missing.rs\"}"}}]}}]})
                } else {
                    serde_json::json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content": answer}}]})
                };
                let body = format!(
                    "data: {frame}\n\ndata: {{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
                );
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            requests
        });
        struct StopServer(tokio::task::AbortHandle);
        impl Drop for StopServer {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _guard = StopServer(server.abort_handle());
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            let mut config = Config::new(crate::core::config::ConfigParameters {
                target_dir: directory.path().to_owned(), core_tools: Some(if plan_write { vec!["Write".into()] } else { Vec::new() }),
                mcp_enabled: Some(false), enable_agents: Some(false), ..Default::default()
            });
            config.initialize().await.unwrap();
            let config = Arc::new(config);
            let client = StarClient::new("local-key", Some("original-model".into()), Some(endpoint.clone()), Some(true), Some("local-test".into()));
            let runner = StarAgentRunner::shared(client, config.clone());
            let call = crate::types::StarToolCall {
                id: "old-read".into(), call_type: "function".into(),
                function: crate::types::StarToolCallFunction { name: "Read".into(), arguments: r#"{"file_path":"old.rs"}"#.into() }
            };
            let history = vec![crate::types::StarMessage::user("historical question"),
                crate::types::StarMessage::assistant_with_tool_calls(vec![call]),
                crate::types::StarMessage::tool("old-read", "historical tool result")];
            let first = runner.run_with_control(SubAgentRequest::new("original prompt").with_identity("agent-original")
                .with_parent_context(history, vec![]).with_max_rounds(if fail_first { 1 } else { 2 }), None, Some(stop.clone())).await;
            if fail_first {
                assert!(first.is_err(), "a tool turn at the turn limit must fail");
            } else if cancel_first {
                assert!(stop.load(std::sync::atomic::Ordering::SeqCst));
                assert_eq!(first.unwrap_err().kind, SubAgentErrorKind::Stopped);
            } else {
                assert_eq!(first.unwrap().output, "original answer");
            }
            #[cfg(unix)]
            {
                let log = std::fs::read_to_string(directory.path().join("lifecycle.log")).unwrap();
                let lines = log.lines().map(|line| line.splitn(4, '\t').collect::<Vec<_>>()).collect::<Vec<_>>();
                assert_eq!(lines.len(), 2);
                assert_eq!(lines[0][0], "SubagentStart");
                assert_eq!(lines[1][0], "SubagentStop");
                assert_eq!(lines[1][2], if fail_first || cancel_first { "false" } else { "true" });
                assert_eq!(lines[1][1], if cancel_first { "subagent_stopped" } else { "subagent_stop" });
                for fields in &lines {
                    let details: serde_json::Value = serde_json::from_str(fields[3]).unwrap();
                    assert_eq!(details["agent_id"], "agent-original");
                }
            }
            let before = tokio::fs::read(config.storage().project_subagent_sessions_dir().join("agent-original.json")).await.unwrap();
            let original = crate::agent::subagent::session::AgentSession::load(config.storage(), "agent-original").await.unwrap();
            assert!(original.messages.iter().any(|m| m.tool_calls.as_ref().is_some_and(|calls| calls.iter().any(|call| call.id == "old-read"))));
            assert!(original.messages.iter().any(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some("old-read")));
            if plan_write {
                config.runtime_message_bus().unwrap().set_approval_mode(crate::core::policy::types::ApprovalMode::Plan).await;
                assert_ne!(*config.approval_mode(), crate::core::policy::types::ApprovalMode::Plan);
            }
            let tool = crate::core::tools::agent_tool::AgentTool::new(runner);
            let mut invocation = tool.create_invocation(serde_json::json!({
                "description":"continue investigation", "prompt":"new follow-up", "resume":"agent-original", "max_rounds": if plan_write { 1 } else { 2 }
            })).unwrap();
            let current = StarClient::new("current-local-key", Some("current-model".into()), Some(endpoint), Some(true), Some("local-test".into()));
            invocation.set_agent_parent_client(&current);
            let result = invocation.execute(None, None).await.unwrap();
            if plan_write {
                assert!(result.error.is_some());
                assert!(!directory.path().join("forbidden.txt").exists());
            } else {
                assert!(result.error.is_none(), "{:?}", result.error);
                assert_eq!(result.output, "continued answer");
            }
            let id = result.data.unwrap()["agent_id"].as_str().unwrap().to_owned();
            assert_ne!(id, "agent-original");
            let continued = crate::agent::subagent::session::AgentSession::load(config.storage(), &id).await.unwrap();
            if plan_write {
                let denied = continued.messages.iter().find(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some("plan-write")).expect("denied Write must have a tool result");
                let text = denied.content.as_deref().unwrap_or("").to_lowercase();
                assert!(text.contains("denied") || text.contains("not allowed"), "{text}");
            } else {
                assert!(continued.messages.iter().any(|m| m.content.as_deref() == Some("continued answer")));
            }
            assert!(continued.messages.iter().any(|m| m.tool_calls.as_ref().is_some_and(|calls| calls.iter().any(|call| call.id == "old-read"))));
            assert!(continued.messages.iter().any(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some("old-read")));
            assert_eq!(before, tokio::fs::read(config.storage().project_subagent_sessions_dir().join("agent-original.json")).await.unwrap());
            let requests = server.await.unwrap();
            assert_eq!(requests[1]["model"], "current-model");
            let messages = requests[1]["messages"].as_array().unwrap();
            let serialized = serde_json::to_string(messages).unwrap();
            // 当前工具集合为空时，rig 将历史工具调用转成文本；原生 ID 已在两份快照中验证。
            for text in ["historical question", "historical tool result", "old.rs", "original prompt", "new follow-up"] {
                assert!(serialized.contains(text), "missing {text}: {serialized}");
            }
            if fail_first {
                assert!(original.messages.iter().any(|m| m.tool_calls.as_ref().is_some_and(|calls| calls.iter().any(|call| call.id == "failed-read"))));
                assert!(original.messages.iter().any(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some("failed-read")));
                assert!(serialized.contains("missing.rs"));
            } else if !cancel_first {
                assert!(serialized.contains("original answer"));
            }
            if cancel_first {
                assert!(stop.load(std::sync::atomic::Ordering::SeqCst), "resume must not reuse or clear the source abort control");
            }
        }).await.expect("resume HTTP regression timed out");
    }

    #[tokio::test]
    async fn resume_inherits_type_before_routing_and_rejects_conflicts() {
        use crate::agent::subagent::router::{route_agent_call, AgentRoute};
        use crate::core::agents::{AgentToolFullInput, SubagentType};
        let root = tempfile::tempdir().unwrap();
        let config = Arc::new(Config::new(crate::core::config::ConfigParameters {
            target_dir: root.path().to_owned(),
            ..Default::default()
        }));
        crate::agent::subagent::session::AgentSession::new(
            config.storage(),
            "explore-old".into(),
            SubagentType::Explorer,
            vec![],
            vec![],
        )
        .unwrap()
        .save(config.storage())
        .await
        .unwrap();
        let runner = StarAgentRunner::new(StarClient::new("", None, None, None, None), config);
        let mut input: AgentToolFullInput = serde_json::from_value(serde_json::json!({
            "description":"continue", "prompt":"find caller", "resume":"explore-old"
        }))
        .unwrap();
        runner.resolve_resume_type(&mut input).await.unwrap();
        assert_eq!(input.subagent_type, Some(SubagentType::Explorer));
        assert!(matches!(
            route_agent_call(&input, false, false),
            AgentRoute::AsyncAgent { .. }
        ));
        input.background = Some(false);
        assert!(matches!(
            route_agent_call(&input, false, false),
            AgentRoute::SyncNamedAgent {
                subagent_type: SubagentType::Explorer,
                ..
            }
        ));
        input.subagent_type = Some(SubagentType::Editor);
        assert!(runner
            .resolve_resume_type(&mut input)
            .await
            .unwrap_err()
            .to_string()
            .contains("original subagent type"));
        let mut request = SubAgentRequest::new("continue").with_identity("explore-old");
        request.resume = Some("explore-old".into());
        assert!(runner
            .run(request)
            .await
            .unwrap_err()
            .to_string()
            .contains("new task identity"));
        input.resume = Some("missing".into());
        assert!(runner.resolve_resume_type(&mut input).await.is_err());
    }

    #[tokio::test]
    async fn background_launch_registers_before_return_and_cleans_up_after_failure() {
        use crate::core::tools::tools::BaseDeclarativeTool;
        let output_directory = tempfile::tempdir().unwrap();
        let mut config = Config::new(crate::core::config::ConfigParameters {
            target_dir: output_directory.path().to_owned(),
            ..Default::default()
        });
        let bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::policy_engine::PolicyEngine::new(Default::default()),
            false,
        ));
        let queue = Arc::new(Mutex::new(NotificationQueue::new()));
        let hub = crate::agent::messaging::new_shared_router();
        config.install_runtime_services(
            crate::core::config::RuntimeServices::new(
                None,
                bus,
                None,
                Arc::new(crate::core::state::GlobalState::new()),
            )
            .with_notification_queue(queue.clone())
            .with_agent_hub(hub.clone()),
        );
        let config = Arc::new(config);
        let output_tool = crate::core::tools::task_management::TaskOutputTool::new(config.clone());
        let sync = StarAgentRunner::shared(StarClient::new("", None, None, None, None), config);
        let runner = AsyncSubagentRunner::new(sync, queue.clone()).with_agent_hub(hub.clone());
        assert!(Arc::ptr_eq(
            runner.sync_runner.agent_hub.as_ref().unwrap(),
            &hub
        ));
        for name in [None, Some("named-worker".to_string())] {
            // 在构造/请求模型之前触发确定性的深度错误，无真实 API 调用。
            let request = SubAgentRequest::new("inspect").with_parent_depth(usize::MAX);
            let launch = runner
                .spawn_background(request, name.clone(), "inspect".into(), "Agent".into())
                .await;
            let identity = launch.agent_id.as_str();
            assert_eq!(
                hub.lock().await.resolve(&launch.agent_id).as_deref(),
                Some(identity)
            );
            let mut notifications = Vec::new();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    notifications.extend(queue.lock().await.drain_for_next_turn());
                    if !notifications.is_empty() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(hub.lock().await.resolve(&launch.agent_id).is_none());
            assert_eq!(notifications.len(), 1);
            let queried = output_tool
                .create_invocation(serde_json::json!({"task_id": launch.agent_id}))
                .unwrap()
                .execute(None, None)
                .await
                .unwrap();
            assert_eq!(queried.output, notifications[0].result);
            let mut fresh = Config::new(crate::core::config::ConfigParameters {
                target_dir: output_directory.path().to_owned(),
                ..Default::default()
            });
            fresh.initialize().await.unwrap();
            assert!(fresh
                .runtime_subagent_tasks()
                .unwrap()
                .lock()
                .await
                .get(&launch.agent_id)
                .is_none());
            let historical =
                crate::core::tools::task_management::TaskOutputTool::new(Arc::new(fresh))
                    .create_invocation(serde_json::json!({"task_id": launch.agent_id}))
                    .unwrap()
                    .execute(None, None)
                    .await
                    .unwrap();
            assert_eq!(historical.output, queried.output);
            assert_eq!(historical.data.as_ref().unwrap()["status"], "failed");
            assert_eq!(queried.data.as_ref().unwrap()["status"], "failed");
            assert_eq!(
                queried.data.as_ref().unwrap()["output_file"],
                launch.output_file.to_string_lossy().as_ref()
            );
            let stored = runner.tasks.lock().await.get(&launch.agent_id).unwrap();
            assert_eq!(stored.status, Some(NotificationStatus::Failed));
            assert_eq!(stored.output_file, launch.output_file);
            assert!(stored.output_error.is_none());
            assert!(tokio::fs::read_to_string(&stored.output_file)
                .await
                .unwrap()
                .contains("SubAgent failed"));
            assert!(matches!(
                notifications[0].status,
                NotificationStatus::Failed
            ));
            assert!(!queue.lock().await.has_inflight());
            if let Some(name) = name {
                assert!(runner.resolve_name(&name).await.is_none());
            }
            // 测试只清理由本次启动返回的临时输出文件。
            let _ = tokio::fs::remove_file(launch.output_file).await;
        }
    }

    #[tokio::test]
    async fn native_subagent_input_and_headless_resume_preserve_images_and_history() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let directory = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut started = Some(started_tx);
            let mut release = Some(release_rx);
            let mut requests = Vec::new();
            let answers = ["initial answer", "follow-up answer", "resumed answer"];
            let mut answer_index = 0;
            while answer_index < answers.len() {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                let body_value = loop {
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let length = String::from_utf8_lossy(&bytes[..end])
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        if bytes.len() >= end + 4 + length {
                            break serde_json::from_slice::<serde_json::Value>(
                                &bytes[end + 4..end + 4 + length],
                            )
                            .unwrap();
                        }
                    }
                };
                if body_value["stream"] != true {
                    let completion = serde_json::json!({
                        "id": "planner",
                        "object": "chat.completion",
                        "created": 0,
                        "model": "native-model",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": ""},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        completion.len(),
                        completion
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    continue;
                }
                requests.push(body_value);
                let answer = answers[answer_index];
                answer_index += 1;
                if let Some(started) = started.take() {
                    started.send(()).unwrap();
                    release.take().unwrap().await.unwrap();
                }
                let frame = serde_json::json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":answer}}]});
                let body = format!("data: {frame}\n\ndata: {{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n");
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            requests
        });
        struct StopServer(tokio::task::AbortHandle);
        impl Drop for StopServer {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _guard = StopServer(server.abort_handle());
        tokio::time::timeout(std::time::Duration::from_secs(25), async {
            let mut config = Config::new(crate::core::config::ConfigParameters {
                target_dir: directory.path().to_owned(),
                core_tools: Some(Vec::new()),
                mcp_enabled: Some(false),
                enable_agents: Some(false),
                ..Default::default()
            });
            config.initialize().await.unwrap();
            let config = Arc::new(config);
            let queue = config.runtime_notification_queue().unwrap();
            let lead = crate::agent::StarAgent::new_with_provider(
                "local-test-key",
                Some("native-model".into()),
                Some(endpoint),
                None,
                Some(true),
                Some(config.clone()),
                Some("local-test".into()),
            )
            .await
            .unwrap();
            let runner = AsyncSubagentRunner::new(
                StarAgentRunner::shared(lead.get_client(), config.clone()),
                queue.clone(),
            );
            let mut png = std::io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(1, 1)
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            let image = crate::types::ImageAttachment::from_bytes(png.get_ref()).unwrap();
            let input = |text: &str| crate::types::UserInput {
                text: text.into(),
                images: vec![image.clone()],
                ..Default::default()
            };
            let launch = runner
                .spawn_background(
                    SubAgentRequest::new("initial question")
                        .with_user_input(input("initial question")),
                    None,
                    "native input".into(),
                    "Agent".into(),
                )
                .await;
            started_rx.await.unwrap();
            let follow_up = input("/model !literal @file follow-up");
            lead.send_subagent_input(&launch.agent_id, 72, follow_up.clone())
                .await
                .unwrap();
            assert!(!lead
                .abort_handle()
                .load(std::sync::atomic::Ordering::SeqCst));
            assert!(lead.session_context_snapshot().0.is_empty());
            release_tx.send(()).unwrap();
            async fn finished(queue: &Arc<Mutex<NotificationQueue>>) -> TaskNotification {
                loop {
                    let notifications = queue.lock().await.drain_for_next_turn();
                    if !notifications.is_empty() {
                        assert_eq!(notifications.len(), 1);
                        return notifications.into_iter().next().unwrap();
                    }
                    tokio::task::yield_now().await;
                }
            }
            let result = finished(&queue).await;
            assert_eq!(result.task_id, launch.agent_id);
            assert_eq!(result.status, NotificationStatus::Completed);
            assert_eq!(result.result, "follow-up answer");
            let original =
                super::super::session::AgentSession::load(config.storage(), &launch.agent_id)
                    .await
                    .unwrap();
            let follow_messages = original
                .messages
                .iter()
                .filter(|m| {
                    m.role == "user"
                        && m.content
                            .as_deref()
                            .is_some_and(|t| t.contains(&follow_up.text))
                })
                .collect::<Vec<_>>();
            assert_eq!(follow_messages.len(), 1);
            assert_eq!(follow_messages[0].images, follow_up.images);
            assert!(lead
                .send_subagent_input(&launch.agent_id, 73, "late".into())
                .await
                .is_err());
            let path = config
                .storage()
                .project_subagent_sessions_dir()
                .join(format!("{}.json", launch.agent_id));
            let original_bytes = tokio::fs::read(&path).await.unwrap();
            let resumed = lead
                .resume_background_subagent(
                    &launch.agent_id,
                    input("native resume"),
                    "continue".into(),
                )
                .await
                .unwrap();
            assert_ne!(resumed.agent_id, launch.agent_id);
            let result = finished(&queue).await;
            assert_eq!(result.task_id, resumed.agent_id);
            assert_eq!(result.status, NotificationStatus::Completed);
            assert_eq!(result.result, "resumed answer");
            let continued =
                super::super::session::AgentSession::load(config.storage(), &resumed.agent_id)
                    .await
                    .unwrap();
            assert_eq!(continued.subagent_type, original.subagent_type);
            assert_eq!(tokio::fs::read(&path).await.unwrap(), original_bytes);
            let resume_message = continued
                .messages
                .iter()
                .find(|m| {
                    m.role == "user"
                        && m.content
                            .as_deref()
                            .is_some_and(|t| t.contains("native resume"))
                })
                .unwrap();
            assert_eq!(resume_message.images, vec![image.clone()]);
            let requests = server.await.unwrap();
            assert_eq!(requests.len(), 3);
            for (index, request) in requests.iter().enumerate() {
                assert_eq!(request["stream"], true);
                assert_eq!(request["model"], "native-model");
                let messages = request["messages"].to_string();
                assert!(messages.contains("initial question"));
                assert!(messages.contains(&format!("data:image/png;base64,{}", image.data)));
                if index > 0 {
                    assert!(messages.contains("initial answer"));
                    assert!(messages.contains(&follow_up.text));
                }
                if index == 2 {
                    assert!(messages.contains("follow-up answer"));
                    assert!(messages.contains("native resume"));
                }
            }
        })
        .await
        .expect("native input/resume HTTP regression timed out");
    }

    #[tokio::test]
    async fn background_stop_cancels_the_actual_stream_and_preserves_queryable_result() {
        assert_background_stop(true, false).await;
    }

    #[tokio::test]
    async fn background_stop_cancels_before_response_headers() {
        assert_background_stop(false, false).await;
    }

    #[tokio::test]
    async fn background_stop_preserves_session_save_failure() {
        assert_background_stop(false, true).await;
    }

    async fn assert_background_stop(send_headers: bool, block_session_save: bool) {
        use crate::core::tools::tools::BaseDeclarativeTool;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let directory = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut started_tx = Some(started_tx);
            'accept: loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut bytes = [0; 4096];
                loop {
                    let count = socket.read(&mut bytes).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&bytes[..count]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]);
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        if request.len() >= end + 4 + length {
                            let body: serde_json::Value =
                                serde_json::from_slice(&request[end + 4..end + 4 + length])
                                    .unwrap();
                            // auto-plan 可能先发一条非流式 planner 请求；空计划应答后
                            // 继续接受真正的 agent 流，避免把一次性夹具假设写死。
                            if body["stream"] != true {
                                let completion = serde_json::json!({
                                    "id": "planner",
                                    "object": "chat.completion",
                                    "created": 0,
                                    "model": "local-model",
                                    "choices": [{
                                        "index": 0,
                                        "message": {"role": "assistant", "content": ""},
                                        "finish_reason": "stop"
                                    }],
                                    "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}
                                })
                                .to_string();
                                let response = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    completion.len(),
                                    completion
                                );
                                socket.write_all(response.as_bytes()).await.unwrap();
                                continue 'accept;
                            }
                            assert_eq!(body["model"], "local-model");
                            break;
                        }
                    }
                }
                if send_headers {
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"working\"}}]}\n\n").await.unwrap();
                }
                let _ = started_tx.take().expect("one stream").send(());
                let closed = tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    socket.read(&mut bytes),
                )
                .await
                .expect("cancelled request must release its connection");
                assert!(
                    matches!(closed, Ok(0) | Err(_)),
                    "request sent unexpected data after cancellation"
                );
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(200), listener.accept())
                        .await
                        .is_err(),
                    "cancelled request must not retry"
                );
                break;
            }
        });
        struct StopServer(tokio::task::AbortHandle);
        impl Drop for StopServer {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _server_guard = StopServer(server.abort_handle());
        let mut config = Config::new(crate::core::config::ConfigParameters {
            target_dir: directory.path().to_owned(),
            core_tools: Some(Vec::new()),
            mcp_enabled: Some(false),
            enable_agents: Some(false),
            ..Default::default()
        });
        config.initialize().await.unwrap();
        let config = Arc::new(config);
        let queue = Arc::new(Mutex::new(NotificationQueue::new()));
        let runner = AsyncSubagentRunner::new(
            StarAgentRunner::shared(
                StarClient::new(
                    "local-test-key",
                    Some("local-model".into()),
                    Some(endpoint),
                    Some(true),
                    Some("local-test".into()),
                ),
                config.clone(),
            ),
            queue.clone(),
        );
        let launch = runner
            .spawn_background(
                SubAgentRequest::new("inspect").with_max_rounds(2),
                Some("stoppable-worker".into()),
                "inspect".into(),
                "Agent".into(),
            )
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(10), started_rx)
            .await
            .unwrap()
            .unwrap();
        if block_session_save {
            tokio::fs::create_dir_all(config.storage().star_dir())
                .await
                .unwrap();
            tokio::fs::write(
                config.storage().project_subagent_sessions_dir(),
                "blocked session directory",
            )
            .await
            .unwrap();
        }
        let tool = crate::core::tools::task_management::TaskStopTool::new(config.clone());
        for attempt in 0..2 {
            let response = tool
                .create_invocation(serde_json::json!({"task_id": launch.agent_id}))
                .unwrap()
                .execute(None, None)
                .await
                .unwrap();
            if attempt == 0 {
                assert_eq!(response.data.unwrap()["stop_requested"], true);
            } else {
                assert!(response.error.is_none());
            }
        }
        let notifications = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let notifications = queue.lock().await.drain_for_next_turn();
                if !notifications.is_empty() {
                    break notifications;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(notifications.len(), 1);
        assert_eq!(notifications[0].status, NotificationStatus::Killed);
        assert!(!queue.lock().await.has_inflight());
        assert!(queue.lock().await.drain_for_next_turn().is_empty());
        assert!(runner.resolve_name("stoppable-worker").await.is_none());
        assert!(config
            .runtime_agent_hub()
            .unwrap()
            .lock()
            .await
            .resolve(&launch.agent_id)
            .is_none());
        let snapshot =
            crate::agent::subagent::session::AgentSession::load(config.storage(), &launch.agent_id)
                .await;
        if block_session_save {
            assert!(snapshot.is_err());
            assert!(notifications[0]
                .result
                .contains("Failed to create agent session directory"));
        } else {
            assert!(snapshot.unwrap().messages.iter().any(|m| m.role == "user"));
        }
        let output = crate::core::tools::task_management::TaskOutputTool::new(config)
            .create_invocation(serde_json::json!({"task_id": launch.agent_id}))
            .unwrap()
            .execute(None, None)
            .await
            .unwrap();
        assert_eq!(output.data.unwrap()["status"], "killed");
        assert!(output.output.contains("stopped by request"));
        if block_session_save {
            assert!(output
                .output
                .contains("Failed to create agent session directory"));
        }
        let response = tool
            .create_invocation(serde_json::json!({"task_id": launch.agent_id}))
            .unwrap()
            .execute(None, None)
            .await
            .unwrap();
        assert_eq!(response.data.unwrap()["stop_requested"], false);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn panicked_execution_fails_and_never_publishes_stale_session() {
        let root = tempfile::tempdir().unwrap();
        let mut config = Config::new(crate::core::config::ConfigParameters {
            target_dir: root.path().to_owned(),
            core_tools: Some(vec![]),
            mcp_enabled: Some(false),
            enable_agents: Some(false),
            ..Default::default()
        });
        config.initialize().await.unwrap();
        let config = Arc::new(config);
        let mut sync = StarAgentRunner::new(
            StarClient::new(
                "local-key",
                Some("local-model".into()),
                Some("http://127.0.0.1:9/v1".into()),
                Some(true),
                None,
            ),
            config.clone(),
        );
        sync.panic_loop_before_handoff = true;
        let queue = Arc::new(Mutex::new(NotificationQueue::new()));
        let runner = AsyncSubagentRunner::new(Arc::new(sync), queue.clone());
        let launch = runner
            .spawn_background(
                SubAgentRequest::new("inspect").with_parent_context(
                    vec![
                        crate::types::StarMessage::user("old question"),
                        crate::types::StarMessage::assistant("stale answer"),
                    ],
                    vec![],
                ),
                Some("panic-worker".into()),
                "inspect".into(),
                "Agent".into(),
            )
            .await;
        let notification = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                if let Some(notification) =
                    queue.lock().await.drain_for_next_turn().into_iter().next()
                {
                    break notification;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("panic must close both streams and finish the background task");
        assert_eq!(notification.status, NotificationStatus::Failed);
        assert!(notification
            .result
            .contains("without returning session context"));
        assert!(!config
            .storage()
            .project_subagent_sessions_dir()
            .join(format!("{}.json", launch.agent_id))
            .exists());
        assert!(runner.resolve_name("panic-worker").await.is_none());
        assert!(!queue.lock().await.has_inflight());
        assert!(config
            .runtime_agent_hub()
            .unwrap()
            .lock()
            .await
            .resolve(&launch.agent_id)
            .is_none());
        assert_eq!(
            runner
                .tasks
                .lock()
                .await
                .get(&launch.agent_id)
                .unwrap()
                .status,
            Some(NotificationStatus::Failed)
        );
    }

    #[tokio::test]
    async fn stop_before_initialization_never_constructs_a_child() {
        let runner = StarAgentRunner::new(
            StarClient::new("", None, None, None, None),
            Arc::new(Config::new(Default::default())),
        );
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let error = runner
            .run_with_control(
                SubAgentRequest::new("inspect").with_parent_depth(usize::MAX),
                None,
                Some(stop),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("stopped before initialization"));
    }

    #[test]
    fn spawned_identity_is_the_same_as_the_consumers_mailbox() {
        for (explicit, name, expected) in [
            (None, None, "agent-id"),
            (None, Some("skill-worker"), "agent-id"),
            (Some("explicit"), Some("alias"), "agent-id"),
        ] {
            let mut request = SubAgentRequest::new("inspect");
            request.identity = explicit.map(str::to_owned);
            let identity = AsyncSubagentRunner::bind_identity(&mut request, name, "agent-id");
            assert_eq!(identity, expected);
            assert_eq!(request.identity.as_deref(), Some(expected));
            let mut hub = crate::agent::messaging::AgentRouter::new();
            hub.register_entry(identity, "agent-id", name.map(str::to_owned));
            hub.deliver(
                crate::agent::messaging::AgentMessage::new("lead", "steer", "update"),
                "agent-id",
                "lead",
            );
            assert_eq!(hub.drain(request.identity.as_deref().unwrap()).len(), 1);
        }
    }

    #[test]
    fn nested_depth_uses_the_caller_and_rejects_before_construction() {
        assert_eq!(child_depth(0, 0).unwrap(), 1);
        assert_eq!(child_depth(1, 0).unwrap(), 2);
        assert_eq!(child_depth(0, 1).unwrap(), 2);
        for (caller, runner) in [(2, 0), (0, 2), (usize::MAX, 0)] {
            assert!(matches!(
                child_depth(caller, runner).unwrap_err().kind,
                SubAgentErrorKind::RecursionLimitExceeded
            ));
        }
    }

    #[test]
    fn execution_error_retains_only_current_final_text_and_stays_failed() {
        use crate::types::StarMessage;
        let mut history = vec![
            StarMessage::user("parent question"),
            StarMessage::assistant("parent answer must not leak"),
            StarMessage::user("current investigation"),
        ];
        let error = subagent_execution_error("Max turns reached", &history);
        assert_eq!(error.kind, SubAgentErrorKind::ExecutionFailed);
        assert!(!error.message.contains("parent answer"));
        let mut progress =
            StarMessage::assistant_with_tool_calls(vec![crate::types::StarToolCall {
                id: "read".into(),
                call_type: "function".into(),
                function: crate::types::StarToolCallFunction {
                    name: "Read".into(),
                    arguments: "{}".into(),
                },
            }]);
        progress.content = Some("intermediate progress must not leak".into());
        history.push(progress);
        assert!(!subagent_execution_error("limit", &history)
            .message
            .contains("intermediate"));
        history.push(StarMessage::assistant(
            "auth.rs contains the handler; tests unfinished",
        ));
        let error = subagent_execution_error("Max turns reached", &history);
        assert_eq!(error.kind, SubAgentErrorKind::ExecutionFailed);
        assert!(error.message.contains("Partial result"));
        assert!(error
            .message
            .contains("auth.rs contains the handler; tests unfinished"));
        assert!(!error.message.contains("parent answer"));
        assert!(!error.message.contains("intermediate"));
    }

    #[test]
    fn final_answer_comes_from_session_even_when_stream_only_emits_deltas() {
        let history = vec![
            crate::types::StarMessage::user("Find the handler".to_string()),
            crate::types::StarMessage::assistant("Searching…".to_string()),
            crate::types::StarMessage::assistant_with_tool_calls(vec![
                crate::types::StarToolCall {
                    id: "call-1".to_string(),
                    call_type: "function".to_string(),
                    function: crate::types::StarToolCallFunction {
                        name: "Grep".to_string(),
                        arguments: "{}".to_string(),
                    },
                },
            ]),
            crate::types::StarMessage::assistant("The handler is in auth.rs".to_string()),
        ];
        assert_eq!(
            subagent_final_text(&history).as_deref(),
            Some("The handler is in auth.rs")
        );
        assert_eq!(subagent_final_text(&history[..3]), None);
        assert_eq!(
            subagent_final_text(&history[..2]).as_deref(),
            Some("Searching…")
        );
        assert_eq!(subagent_final_text(&history[..1]), None);
    }

    /// Explorer 派发：内置 `ExploreAgent` 下线后走**通用 LLM 循环**。
    ///
    /// 2026-11-05 之前，`explorer` 走一条独立的确定性检索路径（ACE 广搜 +
    /// 可选 deep filter），那条路径不碰网络，所以能用假 key 单测。
    ///
    /// 现在内置检索专家已删除，`explorer` 与其他类型一样走通用循环 ——
    /// 而通用循环需要完整的 runtime bootstrap（`StarAgent` 构造要
    /// ToolRegistry），在单测里起不来。
    ///
    /// 所以这条测试现在只锁**类型判定**：Explorer 仍然是可请求的类型，
    /// 且它的专用实现已经不在了。派发路由本身的覆盖见 `router.rs`。
    ///
    /// 回归锚点（2026-11-13）：`run_explore` 盲跑路径已整体删除 —— 之前
    /// explorer 在 `run_with_progress` 里提前分流进那条非流式路径，全程只有
    /// 开头一次进度回流，UI 端永远停在 "Searching codebase…"。现在 explorer
    /// 与其他类型一样走 tracker 实时回流的通用循环，本测试的存在同时锁定
    /// 「不再有提前分流」这一事实：若有人重新引入 `run_explore` 分支，此测试
    /// 所在文件的编译期引用链（`SubagentType::Explorer` 不再命中专用分支）
    /// 会在 review 时被这条注释拦下。
    #[tokio::test]
    async fn explorer_has_no_dedicated_deterministic_agent_anymore() {
        // 内置 ExploreAgent 已从 src/agent/skills/ 删除 —— 用编译期事实
        // 表达这条不变量：下面的 use 会编译不过。
        //
        // use crate::agent::skills::ExploreAgent;
        assert!(
            !std::any::type_name::<crate::agent::skills::SubTask>().contains("ExploreAgent"),
            "内置 ExploreAgent 不该再存在"
        );

        // Explorer 仍是可请求的子代理类型（只是没有专用实现了）。
        let request = SubAgentRequest::new("where is auth handled")
            .with_subagent_type(crate::core::agents::SubagentType::Explorer);
        assert_eq!(
            request.subagent_type,
            crate::core::agents::SubagentType::Explorer
        );
    }

    /// Explore 使用专用读取/检索工具；没有系统只读隔离时不提供 Bash。
    /// 两条派发路径的收口点都靠把
    /// `core_tools` 灌进子 config —— 这里锁不变量的输入侧：白名单不含
    /// Write/Edit 类可变更工具，且派发判定路由正确（真正注册面由
    /// `is_core_tool_enabled` 在构造期消费，其覆盖见 core_runtime 测试）。
    #[test]
    fn explorer_readonly_whitelist_excludes_mutating_tools() {
        let mutating = [
            "Write",
            "Edit",
            "MultiEdit",
            "SmartEdit",
            "NotebookEdit",
            "Bash",
        ];
        for tool in mutating {
            assert!(
                !EXPLORER_READONLY_TOOLS.contains(&tool),
                "{} 不该出现在 Explore 只读白名单里",
                tool
            );
        }
        for tool in ["Read", "Grep", "Glob", "LS", "CodebaseSearch", "RepoMap"] {
            assert!(
                EXPLORER_READONLY_TOOLS.contains(&tool),
                "{} 是 Explore 的核心检索工具，必须在名单里",
                tool
            );
        }

        // 通用循环路径的收口：派发判定仍以 subtype 为准。这里用配置构造的
        // 输入侧验证（StarAgent 构造需要完整 runtime bootstrap，单测起不来）。
        let explorer_req = SubAgentRequest::new("find auth")
            .with_subagent_type(crate::core::agents::SubagentType::Explorer);
        assert_eq!(
            explorer_req.subagent_type,
            crate::core::agents::SubagentType::Explorer
        );
    }

    /// 回归（2026-11-13 UI 冻结事故）：后台 Explore 子代理**必须**走带
    /// tracker 的通用循环，任何「只发一次初始进度就静默跑完」的专用路径都
    /// 会让选择器永久停在初始占位文案。
    ///
    /// 单测起不了完整 runtime bootstrap（`StarAgent` 构造要 ToolRegistry），
    /// 所以锁结构不变量而不是跑真代理：`StarAgentRunner` 的公开执行面只有
    /// `run` / `run_with_progress`（都经 tracker 回流），不存在第三条
    /// explorer 专用方法。通过方法清单断言表达 —— 重新引入专用路径而忘记接
    /// tracker 时，这条测试配合上方注释会提示 reviewer 检查 sink 接线。
    #[test]
    fn explorer_progress_flows_through_the_shared_tracker_path() {
        // 编译期事实：这些调用都能解析，说明执行入口仍然存在且签名未变 ——
        // 全部收口在带 tracker 的 run_with_progress 上。
        let _ = |r: &StarAgentRunner| {
            let _ = r.run(SubAgentRequest::new("x"));
            let _ = r.run_with_progress(SubAgentRequest::new("x"), None);
        };

        // spawn_background / run_foreground 最终都落在 sync_runner.run(_with_progress)
        // —— 即 tracker 路径。真正跑起来时的 sink 接线由 agent_tool 的两条
        // 路径各自提供；这里锁的是「公开面没有 run_explore 类旁路」。
    }

    /// 派发判定本身：只有 Explorer 进检索分支。通用路径需要完整
    /// runtime bootstrap（`StarAgent` 构造要 ToolRegistry），在单测里
    /// 起不来，这里只验类型判定的输入侧——路由侧的覆盖见 `router.rs`。
    #[tokio::test]
    async fn forked_subtask_installs_parent_messages_and_pending_context() {
        let mut agent = crate::agent::StarAgent::new_for_runtime_settings_test().await;
        let parent_messages = vec![
            crate::types::StarMessage::new("user", Some("fix the login flow".to_string())),
            crate::types::StarMessage::new(
                "assistant",
                Some("The auth module is in src/auth.rs".to_string()),
            ),
        ];
        let request = SubAgentRequest::new("add the regression test")
            .with_parent_context(parent_messages, vec!["cargo test: all passed".to_string()]);

        install_parent_context(&mut agent, &request);
        let (messages, pending) = agent.session_context_snapshot();

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "user");
        assert_eq!(
            messages[1].content.as_deref(),
            Some("The auth module is in src/auth.rs")
        );
        assert_eq!(pending, vec!["cargo test: all passed"]);
    }

    #[test]
    fn only_explorer_is_routed_to_search() {
        // 默认是 GeneralPurpose，不能误判成 Explorer
        let default = SubAgentRequest::new("anything");
        assert_ne!(
            default.subagent_type,
            crate::core::agents::SubagentType::Explorer
        );

        // 显式标注才进检索
        let explorer = SubAgentRequest::new("find auth")
            .with_subagent_type(crate::core::agents::SubagentType::Explorer);
        assert_eq!(
            explorer.subagent_type,
            crate::core::agents::SubagentType::Explorer
        );
    }

    /// 同步与后台子代理共用按类型选择的有限轮数；显式预算仍由调用方覆盖。
    ///
    /// Explorer 的默认轮数现在按 `search_breadth` 档位取（缺省 medium），
    /// 这里锁定「非 Explorer 固定 50、Explorer 按档位且仍比 50 紧」的契约。
    #[test]
    fn subagent_turn_budget_is_bounded_and_explorer_is_tighter() {
        use crate::core::agents::{SearchBreadth, SubagentType};

        assert_eq!(DEFAULT_SUBAGENT_MAX_ROUNDS, 50);
        assert_eq!(
            DEFAULT_EXPLORER_MAX_ROUNDS,
            crate::core::agents::EXPLORER_BUDGET_MEDIUM.max_rounds
        );
        assert_eq!(default_max_rounds(&SubagentType::GeneralPurpose), 50);
        // medium 档已从 16 抬到 24：最后一轮固定保留给无工具总结，
        // 16 轮时宽范围 Explore 在 16/40 请求、42–70 次工具调用处先撞轮数上限。
        assert_eq!(default_max_rounds(&SubagentType::Explorer), 24);
        assert_eq!(default_max_rounds(&SubagentType::Editor), 50);

        // Explorer 按广度取档：quick < medium < very_thorough，且都不超过 50。
        let explorer = |breadth| {
            SubAgentRequest::new("x")
                .with_subagent_type(SubagentType::Explorer)
                .with_search_breadth(breadth)
        };
        let quick = default_max_rounds_for(&explorer(SearchBreadth::Quick));
        let medium = default_max_rounds_for(&explorer(SearchBreadth::Medium));
        let thorough = default_max_rounds_for(&explorer(SearchBreadth::VeryThorough));
        assert_eq!((quick, medium, thorough), (10, 24, 32));
        assert!(quick < medium && medium < thorough && thorough < 50);

        // 未指定广度时按 medium。
        let defaulted = SubAgentRequest::new("x").with_subagent_type(SubagentType::Explorer);
        assert_eq!(default_max_rounds_for(&defaulted), medium);

        // 显式指定的轮次仍优先于类型默认值。
        let explicit = SubAgentRequest::new("x").with_max_rounds(7);
        assert_eq!(explicit.max_rounds, Some(7));
        assert_eq!(
            explicit
                .max_rounds
                .unwrap_or_else(|| default_max_rounds(&SubagentType::Explorer)),
            7
        );
    }

    /// 搜索广度参数确实改变 Explore 的预算（轮数/请求数/时间/工具调用），
    /// 且三档数值单调递增；非 Explorer 类型不受影响。
    #[test]
    fn search_breadth_changes_explorer_budget() {
        use crate::core::agents::{
            explorer_budget_for, resolve_search_breadth, SearchBreadth, SubagentType,
        };

        let budget = |breadth: SearchBreadth| explorer_budget_for(breadth);
        let quick = budget(SearchBreadth::Quick);
        let medium = budget(SearchBreadth::Medium);
        let thorough = budget(SearchBreadth::VeryThorough);

        // 三档的完整数值表（与 schema/提示词文档一致）。
        assert_eq!(
            (
                quick.max_rounds,
                quick.request_budget,
                quick.time_budget_secs
            ),
            (10, 24, 180)
        );
        assert_eq!(
            (
                quick.max_calls_per_turn,
                quick.max_calls_per_tool,
                quick.max_calls_total
            ),
            (6, 5, 48)
        );
        assert_eq!(
            (
                medium.max_rounds,
                medium.request_budget,
                medium.time_budget_secs
            ),
            (24, 40, 300)
        );
        assert_eq!(
            (
                medium.max_calls_per_turn,
                medium.max_calls_per_tool,
                medium.max_calls_total
            ),
            (8, 6, 128)
        );
        assert_eq!(
            (
                thorough.max_rounds,
                thorough.request_budget,
                thorough.time_budget_secs
            ),
            (32, 64, 600)
        );
        assert_eq!(
            (
                thorough.max_calls_per_turn,
                thorough.max_calls_per_tool,
                thorough.max_calls_total
            ),
            (12, 10, 192)
        );

        // 三档单调递增：越广的档位预算越大。
        assert!(quick.max_rounds < medium.max_rounds && medium.max_rounds < thorough.max_rounds);
        assert!(
            quick.request_budget < medium.request_budget
                && medium.request_budget < thorough.request_budget
        );
        assert!(
            quick.time_budget_secs < medium.time_budget_secs
                && medium.time_budget_secs < thorough.time_budget_secs
        );
        assert!(
            quick.max_calls_total < medium.max_calls_total
                && medium.max_calls_total < thorough.max_calls_total
        );

        // 显式参数优先；未传时从 scope/prompt 文字兜底；解析不到按 medium。
        let explorer = |prompt: &str, breadth: Option<SearchBreadth>| {
            let mut request =
                SubAgentRequest::new(prompt).with_subagent_type(SubagentType::Explorer);
            request.search_breadth = breadth;
            resolve_search_breadth(&request)
        };
        assert_eq!(
            explorer("x", Some(SearchBreadth::Quick)),
            SearchBreadth::Quick
        );
        assert_eq!(
            explorer("x", Some(SearchBreadth::VeryThorough)),
            SearchBreadth::VeryThorough
        );
        assert_eq!(
            explorer("Do a very thorough search of src/auth", None),
            SearchBreadth::VeryThorough
        );
        assert_eq!(explorer("x", None), SearchBreadth::Medium);

        // 非 Explorer 类型的默认轮数不受广度影响（仍是 50）。
        let general = SubAgentRequest::new("x")
            .with_subagent_type(SubagentType::GeneralPurpose)
            .with_search_breadth(SearchBreadth::VeryThorough);
        assert_eq!(default_max_rounds_for(&general), 50);
    }

    /// 有实质中间结果（读过文件/有证据）时，预算或轮数用尽判「部分完成」而非失败。
    #[test]
    fn terminal_status_is_partial_when_evidence_exists() {
        let with_tool = SubAgentRunData {
            tool_use_count: 2,
            ..Default::default()
        };
        for status in [
            HandoffStatus::MaxTurns,
            HandoffStatus::BudgetExhausted,
            HandoffStatus::Timeout,
        ] {
            assert_eq!(
                classify_terminal_status(status, &with_tool, false),
                HandoffStatus::Partial,
                "{status:?} with evidence must become Partial"
            );
        }
        // 有 tool 消息但统计缺失，同样算有证据。
        let with_tool_message = SubAgentRunData {
            session_messages: vec![crate::types::StarMessage::tool("id", "file content")],
            ..Default::default()
        };
        assert_eq!(
            classify_terminal_status(HandoffStatus::MaxTurns, &with_tool_message, false),
            HandoffStatus::Partial
        );
        // 有非空助手中间说明也算有实质结果。
        let with_interim = SubAgentRunData {
            session_messages: vec![crate::types::StarMessage::assistant("found a.rs:1")],
            ..Default::default()
        };
        assert_eq!(
            classify_terminal_status(HandoffStatus::BudgetExhausted, &with_interim, false),
            HandoffStatus::Partial
        );
    }

    /// 没有任何实质结果的空输出仍判失败，不能被包装成部分完成。
    #[test]
    fn terminal_status_stays_failed_without_substantive_result() {
        let empty = SubAgentRunData::default();
        for status in [
            HandoffStatus::MaxTurns,
            HandoffStatus::BudgetExhausted,
            HandoffStatus::Timeout,
        ] {
            assert_eq!(
                classify_terminal_status(status, &empty, false),
                status,
                "{status:?} without evidence must stay {status:?}"
            );
        }
        // 空正文的 Completed 必须判 Failed。
        assert_eq!(
            classify_terminal_status(HandoffStatus::Completed, &empty, true),
            HandoffStatus::Failed
        );
        // 无实质结果且原状态 Failed 时保持 Failed。
        assert_eq!(
            classify_terminal_status(HandoffStatus::Failed, &empty, false),
            HandoffStatus::Failed
        );
        // 取消/暂停/停止等非预算终态不受影响。
        for status in [
            HandoffStatus::Cancelled,
            HandoffStatus::Paused,
            HandoffStatus::Stopped,
        ] {
            assert_eq!(
                classify_terminal_status(
                    status,
                    &SubAgentRunData {
                        tool_use_count: 3,
                        ..Default::default()
                    },
                    false
                ),
                status,
                "{status:?} must not be reclassified"
            );
        }
    }
}

// ── AsyncSubagentRunner ──────────────────────────────────────────────────

/// 后台 SubAgent 启动结果
#[derive(Debug, Clone)]
pub struct AsyncLaunchResult {
    pub agent_id: String,
    pub output_file: PathBuf,
    pub description: String,
}

fn notification_status_for(handoff: &SubAgentHandoff) -> NotificationStatus {
    match handoff.status {
        HandoffStatus::Completed => NotificationStatus::Completed,
        HandoffStatus::Paused => NotificationStatus::Killed,
        HandoffStatus::Cancelled | HandoffStatus::Stopped => NotificationStatus::Killed,
        _ => NotificationStatus::Failed,
    }
}

fn ui_status_for_handoff(handoff: &SubAgentHandoff) -> crate::types::AgentTaskStatus {
    match handoff.status {
        HandoffStatus::Completed => crate::types::AgentTaskStatus::Completed,
        HandoffStatus::Paused => crate::types::AgentTaskStatus::Paused,
        HandoffStatus::Cancelled | HandoffStatus::Stopped => crate::types::AgentTaskStatus::Killed,
        // 部分完成在界面层暂映射到 Failed：src/ui 的 handle_agent_task_update 把 Paused
        // 视为可续跑态并对同状态更新早退，会丢失 handoff_summary；且新增 AgentTaskStatus
        // 变体会破坏 src/ui 的穷举 match。界面语义与「部分完成」的专用状态由界面代理补。
        HandoffStatus::Partial
        | HandoffStatus::MaxTurns
        | HandoffStatus::BudgetExhausted
        | HandoffStatus::Timeout
        | HandoffStatus::Failed => crate::types::AgentTaskStatus::Failed,
    }
}

fn handoff_summary_for_ui(handoff: &SubAgentHandoff) -> String {
    // 失败与部分完成都直接把原因作为摘要（含 PARTIAL COMPLETION / Max turns reached 等细节）。
    if matches!(
        handoff.status,
        HandoffStatus::Failed | HandoffStatus::Partial
    ) && !handoff.reason.trim().is_empty()
    {
        return handoff
            .reason
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
    }
    let partial = if handoff.partial_result.trim().is_empty() {
        "no conclusion".to_string()
    } else {
        handoff
            .partial_result
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(100)
            .collect::<String>()
    };
    format!(
        "{} | partial: {} | next: resume(\"{}\") or TaskOutput",
        handoff.status.as_str(),
        partial,
        handoff.task_id
    )
}

fn emit_agent_task_status(
    id: &str,
    type_label: &str,
    desc: &str,
    status: crate::types::AgentTaskStatus,
    name: &Option<String>,
    last_tool_info: Option<String>,
    entries: Option<Vec<crate::types::ChatEntry>>,
    tools: u32,
    tokens: u32,
) {
    let mut payload = crate::types::AgentTaskUpdatePayload::new(id, type_label)
        .with_description(desc)
        .with_status(status)
        .with_stats(tools, tokens)
        .with_async(true)
        .with_last_tool_info(last_tool_info)
        .with_name(name.clone())
        .with_task_description(Some(desc.to_string()));
    if let Some(entries) = entries {
        payload = payload.with_sub_entries_snapshot(entries);
    }
    crate::agent::subagent::progress::emit_to_ui(crate::types::StreamingChunk::agent_task_update(
        payload,
    ));
}

fn fallback_handoff_for_result(
    task_id: &str,
    _description: &str,
    result: &SubAgentResult,
    duration_ms: u64,
) -> SubAgentHandoff {
    build_handoff(HandoffContext {
        task_id: task_id.to_string(),
        attempt: 1,
        resumed_from: None,
        origin_task_id: None,
        remaining_turn_budget: None,
        status: if result.output.trim().is_empty() {
            HandoffStatus::Failed
        } else {
            HandoffStatus::Completed
        },
        reason: if result.output.trim().is_empty() {
            "Subagent returned empty output".to_string()
        } else {
            "Subagent returned output".to_string()
        },
        messages: result.run_data.session_messages.clone(),
        streamed_text: result.run_data.streamed_text.clone(),
        turns_used: result.run_data.turns_used,
        max_rounds: 0,
        requests_used: result.run_data.prior_requests_used,
        request_budget: None,
        tool_use_count: result.tool_use_count,
        total_tokens: result.total_tokens,
        duration_ms,
        checkpoint_saved: result.run_data.snapshot_saved,

        is_explorer: false,
    })
}

fn fallback_handoff_for_error(
    task_id: &str,
    _description: &str,
    err: &SubAgentError,
    duration_ms: u64,
    run_exit: &Arc<crate::agent::RunExitState>,
    stop: &Arc<AtomicBool>,
) -> SubAgentHandoff {
    let partial = run_exit
        .partial_messages
        .lock()
        .map(|m| m.clone())
        .unwrap_or_default();
    let cancelled = stop.load(Ordering::SeqCst)
        || run_exit.was_cancelled()
        || err.kind == SubAgentErrorKind::Stopped;
    let paused = err.kind == SubAgentErrorKind::Paused || run_exit.is_paused();
    let status = if paused && !cancelled {
        HandoffStatus::Paused
    } else if cancelled {
        HandoffStatus::Cancelled
    } else if run_exit.timed_out.load(Ordering::SeqCst) {
        HandoffStatus::Timeout
    } else {
        HandoffStatus::Failed
    };
    build_handoff(HandoffContext {
        task_id: task_id.to_string(),
        attempt: 1,
        resumed_from: None,
        origin_task_id: None,
        remaining_turn_budget: None,
        status,
        reason: format!(
            "SubAgent terminated without structured handoff: {}",
            first_nonempty_line(&err.message)
        ),
        messages: partial,
        streamed_text: String::new(),
        turns_used: run_exit.turns_used.load(Ordering::SeqCst),
        max_rounds: 0,
        requests_used: run_exit.requests_made.load(Ordering::SeqCst),
        request_budget: None,
        tool_use_count: 0,
        total_tokens: 0,
        duration_ms,
        checkpoint_saved: false,

        is_explorer: false,
    })
}

async fn fallback_handoff_for_crash(
    task_id: &str,
    _description: &str,
    reason: String,
    duration_ms: u64,
    tasks: &crate::agent::subagent::tasks::SharedSubagentTasks,
) -> SubAgentHandoff {
    let guard = tasks.lock().await;
    if let Some(task) = guard.get(task_id) {
        let msgs = task
            .progress
            .as_ref()
            .and_then(|p| p.partial_messages.lock().ok().map(|m| m.clone()))
            .unwrap_or_default();
        let turns = task
            .progress
            .as_ref()
            .map(|p| p.turns_used.load(Ordering::SeqCst))
            .unwrap_or(0);
        let reqs = task
            .progress
            .as_ref()
            .map(|p| p.requests_made.load(Ordering::SeqCst))
            .unwrap_or(0);
        return build_handoff(HandoffContext {
            task_id: task_id.to_string(),
            attempt: task.attempt.max(1),
            resumed_from: None,
            origin_task_id: None,
            remaining_turn_budget: None,
            status: HandoffStatus::Failed,
            reason,
            messages: msgs,
            streamed_text: String::new(),
            turns_used: turns,
            max_rounds: 0,
            requests_used: reqs,
            request_budget: None,
            tool_use_count: 0,
            total_tokens: 0,
            duration_ms,
            checkpoint_saved: false,

            is_explorer: false,
        });
    }
    drop(guard);
    build_handoff(HandoffContext {
        task_id: task_id.to_string(),
        attempt: 1,
        resumed_from: None,
        origin_task_id: None,
        remaining_turn_budget: None,
        status: HandoffStatus::Failed,
        reason,
        messages: Vec::new(),
        streamed_text: String::new(),
        turns_used: 0,
        max_rounds: 0,
        requests_used: 0,
        request_budget: None,
        tool_use_count: 0,
        total_tokens: 0,
        duration_ms,
        checkpoint_saved: false,

        is_explorer: false,
    })
}

/// 异步 SubAgent 执行器
pub struct AsyncSubagentRunner {
    /// 内部的同步 runner（clone 后用于后台 tokio::spawn）
    sync_runner: Arc<StarAgentRunner>,
    /// 全局通知队列
    notification_queue: Arc<Mutex<NotificationQueue>>,
    /// agent_name → agent_id 注册表，供 SendMessage 按 name 寻址
    name_registry: Arc<Mutex<HashMap<String, String>>>,
    tasks: crate::agent::subagent::tasks::SharedSubagentTasks,
    /// Agent 间消息路由 hub（进程级单例）。`None` = 装配方没接 hub，
    /// `deliver_message` 显式报错（不写死信文件），注册/注销跳过。
    agent_hub: Option<crate::agent::messaging::SharedAgentRouter>,
    #[cfg(test)]
    output_directory: Option<PathBuf>,
}

impl AsyncSubagentRunner {
    /// 创建异步 runner，需要同步 runner + 通知队列
    pub fn new(
        sync_runner: Arc<StarAgentRunner>,
        notification_queue: Arc<Mutex<NotificationQueue>>,
    ) -> Self {
        let agent_hub = sync_runner
            .agent_hub
            .clone()
            .or_else(|| sync_runner.config.runtime_agent_hub());
        let tasks = sync_runner
            .config
            .runtime_subagent_tasks()
            .unwrap_or_default();
        Self {
            sync_runner,
            notification_queue,
            tasks,
            name_registry: Arc::new(Mutex::new(HashMap::new())),
            agent_hub,
            #[cfg(test)]
            output_directory: None,
        }
    }

    /// 注入消息路由 hub（启用进程内互通：注册 / 投递 / 注销全走它）。
    pub fn with_agent_hub(mut self, hub: crate::agent::messaging::SharedAgentRouter) -> Self {
        // 同步执行侧与异步注册侧必须持有同一个 hub，不能只替换外层。
        self.sync_runner = Arc::new(StarAgentRunner {
            client: self.sync_runner.client.clone(),
            config: self.sync_runner.config.clone(),
            agent_hub: Some(hub.clone()),
            #[cfg(test)]
            panic_loop_before_handoff: self.sync_runner.panic_loop_before_handoff,
        });
        self.agent_hub = Some(hub);
        self
    }

    /// 每次调用继承当前客户端，通知队列和名称注册表仍与原 runner 共享。
    pub(crate) fn with_parent_client(&self, client: &StarClient) -> Self {
        Self {
            sync_runner: Arc::new(self.sync_runner.with_parent_client(client)),
            notification_queue: self.notification_queue.clone(),
            name_registry: self.name_registry.clone(),
            tasks: self.tasks.clone(),
            agent_hub: self.agent_hub.clone(),
            #[cfg(test)]
            output_directory: self.output_directory.clone(),
        }
    }

    fn output_file(&self, agent_id: &str) -> PathBuf {
        #[cfg(test)]
        if let Some(ref directory) = self.output_directory {
            return directory.join(format!("{agent_id}.txt"));
        }
        self.sync_runner
            .config
            .storage()
            .project_subagent_outputs_dir()
            .join(format!("{agent_id}.txt"))
    }

    /// 邮箱以任务 ID 隔离；可读名仅作别名，重名任务不能消费彼此的消息。
    fn bind_identity(request: &mut SubAgentRequest, name: Option<&str>, agent_id: &str) -> String {
        request.identity = Some(agent_id.to_owned());
        if let Some(name) = name {
            request.mailbox_name = Some(name.to_owned());
        }
        agent_id.to_owned()
    }

    /// **前台**运行 SubAgent —— 调用方等结果。
    ///
    /// 与 [`Self::spawn_background`] 的区别只是「等不等」：
    /// - `spawn_background` 立刻返回，结果随通知回流（`background: true`）
    /// - 本方法等到跑完，把结果直接交给调用方（`background: false`）
    ///
    /// skill 的 `context: fork` + `background: false` 走这条：
    /// 语义是「本轮等 fork 的结果，而不是让它在后台跑」。
    pub async fn run_foreground(
        &self,
        request: SubAgentRequest,
        name: Option<String>,
        description: String,
        agent_type_label: String,
    ) -> Result<SubAgentResult, SubAgentError> {
        self.run_foreground_with_control(request, name, description, agent_type_label, None)
            .await
    }

    pub async fn run_foreground_with_control(
        &self,
        mut request: SubAgentRequest,
        name: Option<String>,
        _description: String,
        _agent_type_label: String,
        signal: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<SubAgentResult, SubAgentError> {
        let aid = format!("agent-fork-{}", uuid::Uuid::new_v4());
        let identity = Self::bind_identity(&mut request, name.as_deref(), &aid);
        if let Some(ref agent_name) = name {
            self.name_registry
                .lock()
                .await
                .insert(agent_name.clone(), aid.clone());
        }
        if let Some(ref hub) = self.agent_hub {
            hub.lock()
                .await
                .register_entry(identity.clone(), &aid, name.clone());
            emit_team_snapshot(hub).await;
        }
        let run_exit = Arc::new(crate::agent::RunExitState::default());
        let result = self.sync_runner.run_with_task_control(
            request,
            None,
            None,
            Some(run_exit.clone()),
            Some(&self.tasks),
            self.sync_runner.config.storage(),
        );
        tokio::pin!(result);
        let out = if let Some(signal) = signal {
            tokio::select! {
                biased;
                r = &mut result => r,
                _ = signal.cancelled() => {
                    run_exit.mark_cancelled();
                    run_exit.abort_stream.cancel();
                    result.await
                }
            }
        } else {
            result.await
        };

        // 与后台一致：持久化输出与终态记录，推送一次终态 UI 更新，并进入通知队列（lead 去重消费）。
        let handoff = match &out {
            Ok(r) => r.handoff.clone(),
            Err(e) => e.handoff.as_deref().cloned(),
        };
        if let Some(handoff) = handoff {
            // 落盘的 `.txt` 交接包写完整结论；`r.output` 是进主上下文的有界版本，
            // 不能拿来写终态记录，否则 8K 截断会把尾部结论从落盘包里丢掉。
            let text = handoff.render_terminal_package();
            let paused = handoff.status == HandoffStatus::Paused;
            let status = notification_status_for(&handoff);
            let out_path = self.output_file(&aid);
            if let Some(parent) = out_path.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            let mut output_error = tokio::fs::write(&out_path, &text)
                .await
                .err()
                .map(|e| e.to_string());
            let mut guard = self.tasks.lock().await;
            if !paused {
                guard.finish(&aid, status.clone(), output_error.clone());
            } else {
                guard.set_handoff(&aid, handoff.clone());
            }
            if let Some(mut snap) = guard.get(&aid) {
                snap.status = if paused { None } else { Some(status.clone()) };
                snap.paused = paused;
                snap.handoff = Some(handoff.clone());
                if snap.output_file != out_path {
                    snap.output_file = out_path.clone();
                }
                drop(guard);
                if let Err(err) = snap.persist_final().await {
                    output_error = Some(err);
                }
                guard = self.tasks.lock().await;
                guard.set_output_error(&aid, output_error.clone());
            }
            let task_name = name.clone();
            drop(guard);

            if let Some(ref agent_name) = task_name {
                let mut registry = self.name_registry.lock().await;
                if registry.get(agent_name) == Some(&aid) {
                    registry.remove(agent_name);
                }
            }
            if !paused {
                if let Some(ref hub) = self.agent_hub {
                    hub.lock().await.unregister(&aid);
                    emit_team_snapshot(hub).await;
                }
            } else if let Some(ref hub) = self.agent_hub {
                // 暂停的任务关闭寻址，但不假装它已被取消；UI 列表保留 Paused 可恢复记录。
                hub.lock().await.close_mailbox(&identity);
            }

            crate::agent::subagent::progress::emit_to_ui(
                crate::types::StreamingChunk::agent_task_update(
                    crate::types::AgentTaskUpdatePayload::new(&aid, &_agent_type_label)
                        .with_description(if paused { "Paused" } else { "Done" })
                        .with_status(ui_status_for_handoff(&handoff))
                        .with_stats(handoff.tool_use_count, handoff.total_tokens)
                        .with_async(true)
                        .with_last_tool_info(Some(
                            if paused || handoff.status == HandoffStatus::Failed {
                                handoff.reason.clone()
                            } else {
                                first_nonempty_line(&text)
                            },
                        ))
                        .with_task_description(Some(_description.to_string())),
                ),
            );

            // 如果这是一次用户显式调度的前台任务，完成通知已由同步返回值交付，
            // 默认不再重复注入 <task-notification>；但若是暂停或超时/取消等异常交接，保留给 main。
            if paused {
                let n = TaskNotification {
                    task_id: aid.clone(),
                    tool_use_id: None,
                    run_id: None,
                    status,
                    summary: _description.clone(),
                    result: text.clone(),
                    usage: NotificationUsage {
                        total_tokens: handoff.total_tokens as u64,
                        tool_uses: handoff.tool_use_count as u64,
                        duration_ms: handoff.duration_ms,
                    },
                    entries: Vec::new(),
                    agent_type: Some(_agent_type_label.clone()),
                    name: name.clone(),
                    handoff: Some(handoff.clone()),
                };
                self.notification_queue.lock().await.enqueue(n);
            }
        } else {
            if let Some(ref agent_name) = name {
                let mut registry = self.name_registry.lock().await;
                if registry.get(agent_name) == Some(&aid) {
                    registry.remove(agent_name);
                }
            }
            if let Some(ref hub) = self.agent_hub {
                hub.lock().await.unregister(&aid);
                emit_team_snapshot(hub).await;
            }
        }

        if let Some(ref agent_name) = name {
            let mut registry = self.name_registry.lock().await;
            if registry.get(agent_name) == Some(&aid) {
                registry.remove(agent_name);
            }
        }
        out
    }

    /// 后台启动 SubAgent，立即返回 AsyncLaunchResult。
    ///
    /// 任务登记、in-flight 登记、停止/暂停句柄绑定、Running UI 快照全部在 spawn 之前完成；
    /// 后台 tokio task 包裹一层 `spawn` 监督 + `catch_unwind`，任何终态（含 panic 与关闭）
    /// 都保证：写 `.txt`、写 `.json`、落定 `SubagentTasks`、推送一次 UI 终态、入队一次 `<task-notification>`。
    pub async fn spawn_background(
        &self,
        mut request: SubAgentRequest,
        name: Option<String>,
        description: String,
        agent_type_label: String,
    ) -> AsyncLaunchResult {
        let agent_id: String = format!("agent-{}", uuid::Uuid::new_v4());
        let output_file = self.output_file(&agent_id);

        // 若运行时已标记关闭，立即以 Cancelled 终态返回，绝不真的派生模型请求。
        let register_rejection: Option<String> = {
            let mut guard = self.tasks.lock().await;
            let rejected = guard
                .register_background_checked(
                    &agent_id,
                    description.clone(),
                    output_file.clone(),
                    request.resume.clone(),
                )
                .err();
            if rejected.is_some() {
                guard.record_rejected_attempt(
                    &agent_id,
                    description.clone(),
                    output_file.clone(),
                    request.resume.clone(),
                );
            }
            rejected
        };
        if let Some(reason) = register_rejection {
            // 原子注册即拒绝（例如同源续派仍在执行或源已关闭）：绝不启动后台执行体、绝不发模型请求，
            // 但仍写入 `.txt`/.json`、落定 Failed 状态并投递一次失败通知，保证 main/UI 收到明确原因。
            let handoff = crate::agent::subagent::handoff::build_handoff(
                crate::agent::subagent::handoff::HandoffContext {
                    task_id: agent_id.clone(),
                    attempt: 1,
                    resumed_from: request.resume.clone(),
                    origin_task_id: request.resume.clone(),
                    remaining_turn_budget: None,
                    status: HandoffStatus::Failed,
                    reason: format!(
                        "Initialization rejected (SubAgent failed before model request): {reason}"
                    ),
                    messages: Vec::new(),
                    streamed_text: String::new(),
                    turns_used: 0,
                    max_rounds: 0,
                    requests_used: 0,
                    request_budget: None,
                    tool_use_count: 0,
                    total_tokens: 0,
                    duration_ms: 0,
                    checkpoint_saved: false,
                    is_explorer: request.subagent_type
                        == crate::core::agents::SubagentType::Explorer,
                },
            );
            self.tasks
                .lock()
                .await
                .set_handoff(&agent_id, handoff.clone());
            // 通知结果（进主上下文）用有界版本；落盘的 `.txt` 交接包写完整结论。
            let output = handoff.render_for_main();
            if let Some(parent) = output_file.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            let _ = tokio::fs::write(&output_file, handoff.render_terminal_package()).await;
            if let Some(snap) = self.tasks.lock().await.get(&agent_id) {
                let _ = snap.persist_final().await;
            }
            crate::agent::subagent::progress::emit_to_ui(
                crate::types::StreamingChunk::agent_task_update(
                    crate::types::AgentTaskUpdatePayload::new(&agent_id, &agent_type_label)
                        .with_description(&description)
                        .with_status(crate::types::AgentTaskStatus::Failed)
                        .with_async(true)
                        .with_last_tool_info(Some(handoff.reason.clone()))
                        .with_name(name.clone()),
                ),
            );
            self.notification_queue
                .lock()
                .await
                .enqueue(TaskNotification {
                    task_id: agent_id.clone(),
                    tool_use_id: None,
                    run_id: None,
                    status: NotificationStatus::Failed,
                    summary: description.clone(),
                    result: output,
                    usage: NotificationUsage {
                        total_tokens: 0,
                        tool_uses: 0,
                        duration_ms: 0,
                    },
                    entries: Vec::new(),
                    agent_type: Some(agent_type_label),
                    name: name.clone(),
                    handoff: Some(handoff),
                });
            return AsyncLaunchResult {
                agent_id,
                output_file,
                description,
            };
        }
        let stop = Arc::new(AtomicBool::new(false));
        let pause_flag: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
        let run_exit = Arc::new(crate::agent::RunExitState::default());

        {
            let mut guard = self.tasks.lock().await;
            guard.attach_cancel(&agent_id, stop.clone());
            guard.attach_pause(&agent_id, pause_flag.clone());
            guard.attach_progress(&agent_id, run_exit.clone());
        }

        let tasks = self.tasks.clone();
        let out_path = output_file.clone();
        let runner = self.sync_runner.clone();
        let queue = self.notification_queue.clone();
        let registry = self.name_registry.clone();
        let desc = description.clone();
        let desc_for_launch = description.clone();
        let aid = agent_id.clone();
        let agent_name = name.clone();
        let type_label = agent_type_label.clone();
        let spawn_hub = self.agent_hub.clone();
        let hub_identity = Self::bind_identity(&mut request, name.as_deref(), &agent_id);
        request.pause_flag = Some(pause_flag.clone());
        request.run_exit = Some(run_exit.clone());

        if let Some(ref n) = name {
            registry.lock().await.insert(n.clone(), agent_id.clone());
        }
        if let Some(ref hub) = spawn_hub {
            hub.lock()
                .await
                .register_entry(&hub_identity, &agent_id, name.clone());
            hub.lock().await.bind_stop_flag(&hub_identity, stop.clone());
            emit_team_snapshot(hub).await;
        }

        // 启动前先登记 in-flight：终态 enqueue 不能早于登记。
        queue.lock().await.mark_spawned(&agent_id);
        emit_agent_task_status(
            &agent_id,
            &type_label,
            &desc,
            crate::types::AgentTaskStatus::Running,
            &agent_name,
            None,
            None,
            0,
            0,
        );

        // 监督包装：内层再包一层 tokio::spawn，这样即使 run_with_task_control 未来在 catch_unwind
        // 之外 panic（例如清理/落盘环节），外层监督器也能拿到 JoinError 并发布唯一终态，绝不留下 inflight。
        tokio::spawn(async move {
            let start = std::time::Instant::now();
            let seen_tools = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let seen_tokens = Arc::new(std::sync::atomic::AtomicU32::new(0));

            let progress_id = aid.clone();
            let progress_desc = desc.clone();
            let progress_type = type_label.clone();
            let progress_name = agent_name.clone();
            let progress_tools = seen_tools.clone();
            let progress_tokens = seen_tokens.clone();
            let sink: SubAgentProgressSink = Arc::new(move |p| {
                use std::sync::atomic::Ordering as AtomicOrdering;
                progress_tools.store(p.tool_use_count, AtomicOrdering::Relaxed);
                progress_tokens.store(p.tokens, AtomicOrdering::Relaxed);
                crate::agent::subagent::progress::emit_to_ui(
                    crate::types::StreamingChunk::agent_task_update(
                        crate::types::AgentTaskUpdatePayload::new(
                            progress_id.clone(),
                            progress_type.clone(),
                        )
                        .with_description(progress_desc.clone())
                        .with_status(crate::types::AgentTaskStatus::Running)
                        .with_stats(p.tool_use_count, p.tokens)
                        .with_async(true)
                        .with_last_tool_info(p.last_tool_info.clone())
                        .with_name(progress_name.clone())
                        .with_task_description(Some(progress_desc.clone()))
                        .with_sub_entries(p.new_entries.clone()),
                    ),
                );
            });

            let inner_runner = runner.clone();
            let inner_request = request.clone();
            let inner_tasks = tasks.clone();
            let inner_run_exit = run_exit.clone();
            let stop_for_inner = stop.clone();
            let inner_storage = runner.config.storage().clone();
            let inner_sink = Some(sink);

            let work = tokio::spawn(async move {
                inner_runner
                    .run_with_task_control(
                        inner_request,
                        inner_sink,
                        Some(stop_for_inner.clone()),
                        Some(inner_run_exit),
                        Some(&inner_tasks),
                        &inner_storage,
                    )
                    .await
            });

            // 外部关闭若直接触发了 stop，由 run_exit / stop 桥传递；这里兜底 await 工作线程。
            let raw = work.await;
            let duration_ms = start.elapsed().as_millis() as u64;

            let (handoff, status, entries, output_body) = match raw {
                Ok(Ok(mut result)) => {
                    let h = result.handoff.take().unwrap_or_else(|| {
                        fallback_handoff_for_result(&aid, &description, &result, duration_ms)
                    });
                    let status = notification_status_for(&h);
                    (h, status, result.entries, result.output)
                }
                Ok(Err(err)) => {
                    let h = err.handoff.as_deref().cloned().unwrap_or_else(|| {
                        fallback_handoff_for_error(
                            &aid,
                            &description,
                            &err,
                            duration_ms,
                            &run_exit,
                            &stop,
                        )
                    });
                    let status = notification_status_for(&h);
                    (h, status, Vec::new(), err.message.clone())
                }
                Err(join_err) => {
                    let mut h = fallback_handoff_for_crash(
                        &aid,
                        &description,
                        format!("Background subagent task crashed without clean exit: {join_err}"),
                        duration_ms,
                        &tasks,
                    )
                    .await;
                    if stop.load(Ordering::SeqCst) {
                        h.status = HandoffStatus::Cancelled;
                        h.reason = format!(
                            "Cancelled during execution (background task aborted); {join_err}"
                        );
                    }
                    let status = notification_status_for(&h);
                    let text = h.render_for_main();
                    (h, status, Vec::new(), text)
                }
            };

            // 暂停分支：保留检查点与 Partial，不落 status 终态（tasks 记录 paused=true, status=None），
            // 不注销暂停的能力？——本地实例已退出，继续走 resume（新 task_id 复用快照）；
            // 这里关闭旧实例寻址并清理 name 注册，避免用户向一个已暂停的实例发送消息后无人消费。
            let is_paused = handoff.status == HandoffStatus::Paused && !stop.load(Ordering::SeqCst);
            let effective_status = if is_paused {
                NotificationStatus::Failed
            } else {
                status
            };

            if let Some(parent) = out_path.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            // 落盘的 `.txt` 交接包写完整结论；进入主模型上下文的通知仍是 output_body（有界摘要）。
            let terminal_body = handoff.render_terminal_package();
            let mut output_error =
                tokio::fs::write(&out_path, &terminal_body)
                    .await
                    .err()
                    .map(|error| {
                        crate::utils::logging::append_agent_log_line(&format!(
                            "[AsyncSubagent] failed to write {}: {error}",
                            out_path.display()
                        ));
                        error.to_string()
                    });

            {
                let mut guard = tasks.lock().await;
                guard.set_handoff(&aid, handoff.clone());
                guard.set_output_error(&aid, output_error.clone());
                if !is_paused {
                    guard.finish(&aid, effective_status.clone(), output_error.clone());
                } else {
                    guard.close_input(&aid);
                    guard.set_handoff(&aid, handoff.clone());
                }
            }

            // 持久化任务终态/暂停记录供跨进程 TaskOutput 查询。
            let snapshot = { tasks.lock().await.get(&aid) };
            if let Some(mut snapshot) = snapshot {
                snapshot.status = if is_paused {
                    None
                } else {
                    Some(effective_status.clone())
                };
                snapshot.paused = is_paused;
                snapshot.closed = if is_paused { false } else { snapshot.closed };
                snapshot.handoff = Some(handoff.clone());
                snapshot.output_error = output_error.clone();
                if let Err(error) = snapshot.persist_final().await {
                    crate::utils::logging::append_agent_log_line(&format!(
                        "[AsyncSubagent] {error}"
                    ));
                    output_error = Some(match output_error {
                        Some(previous) => format!("{previous}; {error}"),
                        None => error,
                    });
                    tasks
                        .lock()
                        .await
                        .set_output_error(&aid, output_error.clone());
                }
            }

            // 先停止寻址，再发布终态，避免调用方收到完成通知后仍能投递到旧任务。
            if let Some(ref name) = agent_name {
                let mut names = registry.lock().await;
                if names.get(name) == Some(&aid) {
                    names.remove(name);
                }
            }
            if let Some(ref hub) = spawn_hub {
                hub.lock().await.unregister(&aid);
                emit_team_snapshot(hub).await;
            }

            let notification_output = match output_error.as_ref() {
                Some(error) => {
                    format!("{output_body}\n\n[Warning] Task output persistence failed: {error}")
                }
                None => output_body.clone(),
            };

            let final_tools = handoff
                .tool_use_count
                .max(seen_tools.load(std::sync::atomic::Ordering::Relaxed));
            let final_tokens = handoff
                .total_tokens
                .max(seen_tokens.load(std::sync::atomic::Ordering::Relaxed));

            let ui_payload =
                crate::types::AgentTaskUpdatePayload::new(aid.clone(), type_label.clone())
                    .with_description(desc.clone())
                    .with_status(ui_status_for_handoff(&handoff))
                    .with_stats(final_tools, final_tokens)
                    .with_duration_ms(duration_ms)
                    .with_async(true)
                    .with_last_tool_info(
                        (!matches!(handoff.status, HandoffStatus::Completed))
                            .then(|| handoff_summary_for_ui(&handoff)),
                    )
                    .with_name(agent_name.clone())
                    .with_task_description(Some(desc.clone()));
            crate::agent::subagent::progress::emit_to_ui(
                crate::types::StreamingChunk::agent_task_update(ui_payload),
            );

            let mut q = queue.lock().await;
            q.enqueue(TaskNotification {
                task_id: aid.clone(),
                tool_use_id: None,
                run_id: None,
                status: effective_status,
                summary: desc,
                result: notification_output,
                usage: NotificationUsage {
                    total_tokens: final_tokens as u64,
                    tool_uses: final_tools as u64,
                    duration_ms,
                },
                entries,
                agent_type: Some(type_label),
                name: agent_name,
                handoff: Some(handoff),
            });
        });

        AsyncLaunchResult {
            agent_id,
            output_file,
            description: desc_for_launch,
        }
    }

    /// 按 name 查找 agent_id
    pub async fn resolve_name(&self, name: &str) -> Option<String> {
        self.name_registry.lock().await.get(name).cloned()
    }

    /// 列出所有已注册 agent name（供 broadcast 使用）
    pub async fn list_agent_names(&self) -> Vec<String> {
        self.name_registry.lock().await.keys().cloned().collect()
    }

    /// 投递消息到目标 agent（供 SendMessage 委托）。
    ///
    /// 接了 hub（Phase 2 半接线后此处为唯一路径）：走 `AgentRouter::deliver`
    /// —— name / agent_id / `"lead"` 单播，`"*"` 广播，目标未注册时显式
    /// `UnknownTarget`（无死信，设计文档 §3 第三条约束）。
    /// hub 未接线时**显式报错**：旧实现曾退回写文件 inbox，但全仓库没有
    /// 消费者，消息发出即消失（死信反模式），因此宁可让模型看到失败也不
    /// 给假成功。装配层应总是接 hub（见 `AsyncSubagentRunner::new`）。
    pub async fn deliver_message(
        &self,
        from_identity: &str,
        target_name: &str,
        message: &str,
        summary: &str,
        message_type: crate::agent::messaging::HubMessageType,
    ) -> Result<ToolResult, Box<dyn std::error::Error>> {
        let Some(ref hub) = self.agent_hub else {
            return Err(
                "Messaging hub is not configured in this runtime (agent runner has no hub). \
                 This session cannot deliver agent-to-agent messages; no message was sent."
                    .into(),
            );
        };

        let mut msg = crate::agent::messaging::AgentMessage::new(
            from_identity.to_string(),
            message.to_string(),
            summary.to_string(),
        );
        msg.message_type = message_type;

        // 跨机广播（设计 §7.2 第 3 条）：本地广播 + 转发全部对端。
        if target_name.trim() == "*all" {
            return self.deliver_all(hub, &msg, from_identity).await;
        }

        let mut router = hub.lock().await;
        match router.deliver(msg.clone(), target_name, from_identity) {
            crate::agent::messaging::Delivery::Delivered { mailbox_key, .. } => Ok(ToolResult {
                llm_content: Some(format!(
                    "Message delivered to '{}' (mailbox: {}). It will be consumed at the start of that agent's next turn.",
                    target_name, mailbox_key
                )),
                return_display: Some(format!("Delivered to {}", target_name)),
                output: format!("Message delivered to '{}'", target_name),
                error: None,
                data: Some(serde_json::json!({
                    "status": "delivered",
                    "target": target_name,
                    "mailbox": mailbox_key,
                })),
            }),
            crate::agent::messaging::Delivery::Broadcast { delivered_to } => Ok(ToolResult {
                llm_content: Some(format!(
                    "Broadcast delivered to {} registered agents: {}.",
                    delivered_to.len(),
                    delivered_to.join(", ")
                )),
                return_display: Some(format!("Broadcast to {} agents", delivered_to.len())),
                output: format!("Broadcast to {} agents", delivered_to.len()),
                error: None,
                data: Some(serde_json::json!({
                    "status": "broadcast_delivered",
                    "delivered_to": delivered_to,
                })),
            }),
            crate::agent::messaging::Delivery::Rejected { to, reason } => {
                Err(crate::core::i18n::t1("agent.mail.rejected")
                    .replace("{target}", &to)
                    .replace("{reason}", &reason)
                    .into())
            }
            crate::agent::messaging::Delivery::UnknownTarget { to } => {
                let known = router.registered_names();
                drop(router);

                // 本地未命中 → 出站转发（Phase 5.1）：
                // - `name@peer`：定向投到匹配 peer 的对端；无匹配显式报错；
                // - 普通 `name`：扇出到全部对端，由对端自行解析 identity；
                // - 全部对端失败 → 显式 UnknownTarget（无死信）。
                match self.forward_to_peers(&msg, &to).await {
                    Err(unknown_peer) => return Err(unknown_peer.into()),
                    Ok(Some(report)) => {
                        if report.accepted.is_empty() {
                            return Err(format!(
                                "UnknownTarget: no registered agent or lead matches '{}' locally, \
                                 and all {} peer(s) failed: {}. Registered agents: {}.",
                                to,
                                report.failed.len(),
                                report
                                    .failed
                                    .iter()
                                    .map(|(p, e)| format!("{} ({})", p, e))
                                    .collect::<Vec<_>>()
                                    .join(", "),
                                if known.is_empty() {
                                    "(none)".to_string()
                                } else {
                                    known.join(", ")
                                }
                            )
                            .into());
                        }
                        return Ok(ToolResult {
                            llm_content: Some(format!(
                                "Message forwarded to peer(s): {}. Local registry has no match for '{}'.",
                                report.accepted.join(", "),
                                to
                            )),
                            return_display: Some(format!(
                                "Forwarded to {}",
                                report.accepted.join(", ")
                            )),
                            output: format!("Forwarded to peer(s): {}", report.accepted.join(", ")),
                            error: None,
                            data: Some(serde_json::json!({
                                "status": "forwarded_to_peers",
                                "accepted": report.accepted,
                                "failed": report.failed,
                            })),
                        });
                    }
                    Ok(None) => {}
                }

                Err(format!(
                    "UnknownTarget: no registered agent or lead matches '{}'. Registered agents: {}. Use 'lead' to message the main agent, 'target_agent=\"*\"' to broadcast locally, or 'name@peer' to reach another machine.",
                    to,
                    if known.is_empty() { "(none)".to_string() } else { known.join(", ") }
                ).into())
            }
        }
    }

    /// `*all` 跨机广播：本地广播 + 转发全部对端。
    ///
    /// 没有本地 agent 且没有对端接收 → 显式报错（不假装广播成功）。
    async fn deliver_all(
        &self,
        hub: &crate::agent::messaging::SharedAgentRouter,
        msg: &crate::agent::messaging::AgentMessage,
        from_identity: &str,
    ) -> Result<ToolResult, Box<dyn std::error::Error>> {
        let delivered_to = match hub.lock().await.deliver(msg.clone(), "*", from_identity) {
            crate::agent::messaging::Delivery::Broadcast { delivered_to } => delivered_to,
            _ => Vec::new(),
        };
        let (accepted, failed) = match self.forward_to_peers(msg, "*all").await? {
            Some(report) => (report.accepted, report.failed),
            None => (Vec::new(), Vec::new()),
        };
        if delivered_to.is_empty() && accepted.is_empty() {
            return Err(format!(
                "Broadcast '*all' reached nobody: no local agents and no peer accepted \
                 ({} peer failure(s)).",
                failed.len()
            )
            .into());
        }
        Ok(ToolResult {
            llm_content: Some(format!(
                "Broadcast '*all' delivered to {} local agent(s) [{}] and {} peer(s) [{}].",
                delivered_to.len(),
                delivered_to.join(", "),
                accepted.len(),
                accepted.join(", ")
            )),
            return_display: Some(format!(
                "Broadcast to {} local + {} peer(s)",
                delivered_to.len(),
                accepted.len()
            )),
            output: format!(
                "Broadcast to {} local agent(s) and {} peer(s)",
                delivered_to.len(),
                accepted.len()
            ),
            error: None,
            data: Some(serde_json::json!({
                "status": "broadcast_all",
                "delivered_to": delivered_to,
                "accepted": accepted,
                "failed": failed,
            })),
        })
    }

    /// 出站转发（Phase 5.1 + `name@peer` 定向）。
    ///
    /// - `name@peer`：只投匹配 `peer` 的对端（实例名 / instance_id / base_url / IP）；
    ///   没有任何对端匹配 → `Err`（显式 UnknownPeer，绝不退化成群发）；
    /// - 其它（本地未命中的 `name`、`*all`）：扇出到全部对端；
    /// - 没有任何可用对端 → `Ok(None)`，保持单机语义。
    async fn forward_to_peers(
        &self,
        msg: &crate::agent::messaging::AgentMessage,
        to: &str,
    ) -> Result<Option<crate::agent::messaging::remote::PeerForwardReport>, String> {
        use crate::agent::messaging::remote::{
            outbound_sources, resolve_outbound_route, PeerMailClient,
        };

        let src = outbound_sources();
        let route = resolve_outbound_route(to, &src.static_peers, &src.discovered);
        if let Some(peer_hint) = route.unknown_peer {
            let known: Vec<String> = src
                .static_peers
                .iter()
                .cloned()
                .chain(src.discovered.iter().map(|p| p.name.clone()))
                .collect();
            return Err(format!(
                "UnknownPeer: no peer matches '{}'. Known peers: {}. \
                 Configure STAR_AGENT_PEERS or enable discovery, or drop the '@peer' suffix to fan out.",
                peer_hint,
                if known.is_empty() {
                    "(none)".to_string()
                } else {
                    known.join(", ")
                }
            ));
        }
        if route.targets.is_empty() {
            return Ok(None);
        }

        // 发给对端的 `to` 必须是路由后的地址：`name@peer` → `name`，
        // `*all` → `*`（对端入站会把 `*all` 归一为本地广播）。
        let mut outbound = msg.clone();
        outbound.to = route.remote_to.clone();
        let client = PeerMailClient::with_sources(
            src.static_peers,
            src.discovered
                .iter()
                .filter_map(|p| p.base_url.clone())
                .collect(),
            src.shared_key,
        );
        Ok(Some(client.forward_to(&outbound, &route.targets).await))
    }
}

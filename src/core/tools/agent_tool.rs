use crate::agent::subagent::progress::{emit_to_ui, SubAgentProgressSink};
use crate::agent::subagent::router::{route_agent_call, AgentRoute};
use crate::agent::subagent::runner::AsyncSubagentRunner;
use crate::core::agents::{
    agent_type_label, AgentToolFullInput, SharedSubAgentRunner, SubAgentErrorKind, SubAgentRequest,
    SubagentType,
};
use crate::core::tools::tools::{BaseDeclarativeTool, ToolInvocation, ToolLocation, ToolResult};
use crate::types::{AgentTaskStatus, AgentTaskUpdatePayload, StreamingChunk};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;

fn deserialize_effort<'de, D>(
    deserializer: D,
) -> Result<Option<crate::types::ThinkingEffort>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<String>::deserialize(deserializer)? {
        Some(value) => crate::types::ThinkingEffort::parse_skill_effort(&value)
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("invalid thinking effort")),
        None => Ok(None),
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct AgentToolParams {
    pub description: String,
    pub prompt: String,
    /// 主代理显式交接的背景和证据，不隐式复制主会话。
    #[serde(default)]
    pub context: Option<String>,
    /// 本次子任务的范围、排除项及允许的操作。
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub subagent_type: Option<SubagentType>,
    #[serde(default)]
    pub isolation: Option<crate::core::agents::AgentIsolation>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub background: Option<bool>,
    #[serde(default)]
    pub max_rounds: Option<u32>,
    #[serde(default)]
    pub time_budget_secs: Option<u64>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub resume: Option<String>,
    /// 子代理本次调用的思考力度；省略时继承调用 Agent 的冻结档位。
    #[serde(default, deserialize_with = "deserialize_effort")]
    pub effort: Option<crate::types::ThinkingEffort>,
    /// 搜索广度档位（quick / medium / very_thorough）；省略时由 `scope` 文字兜底，
    /// 解析不到按 `Medium` 处理。
    #[serde(default)]
    pub search_breadth: Option<crate::core::agents::SearchBreadth>,
    /// **调用方**所处的递归深度 —— 本子代理落在 `depth + 1`。
    ///
    /// 由执行器（`ToolExecutor::normalize_agent_args`）覆盖写入，不在参数
    /// schema 里，模型看不到也伪造不了。它必须由**真正发起这次调用的
    /// 那个 agent** 提供：`AgentTool` 装在共享的 `ToolRegistry` 里，它自己
    /// 持有的 runner 是父级的，拿它算深度会永远停在父级那一层。
    #[serde(default, rename = "_parent_depth")]
    pub parent_depth: usize,
}

impl From<AgentToolParams> for AgentToolFullInput {
    fn from(p: AgentToolParams) -> Self {
        let mut prompt = p.prompt;
        for (heading, value) in [("Caller context", p.context), ("Task scope", p.scope)] {
            if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
                prompt.push_str(&format!("\n\n## {heading}\n{value}"));
            }
        }
        Self {
            description: p.description,
            prompt,
            subagent_type: p.subagent_type,
            isolation: p.isolation,
            name: p.name,
            model: p.model,
            resume: p.resume,
            effort: p.effort,
            search_breadth: p.search_breadth,
            background: p.background,
            max_rounds: p.max_rounds,
            parent_depth: p.parent_depth,
            time_budget_secs: p.time_budget_secs,
        }
    }
}

pub struct AgentTool {
    runner: SharedSubAgentRunner,
    async_runner: Option<Arc<AsyncSubagentRunner>>,
}

impl AgentTool {
    pub fn new(runner: SharedSubAgentRunner) -> Self {
        Self {
            runner,
            async_runner: None,
        }
    }

    /// 注入异步 runner（启用后台执行能力）
    pub fn with_async_runner(mut self, async_runner: Arc<AsyncSubagentRunner>) -> Self {
        self.async_runner = Some(async_runner);
        self
    }
}

impl BaseDeclarativeTool for AgentTool {
    fn name(&self) -> &str {
        "Agent"
    }

    fn display_name(&self) -> &str {
        "Agent"
    }

    fn description(&self) -> &str {
        "Launch a new agent (SubAgent) to perform a complex task. \
         Use subagent_type to select a specialized agent (explorer/analyzer/editor/code_reviewer). \
         Set background=true for long-running async tasks. \
         Set name to enable send_message communication."
    }

    fn kind(&self) -> crate::core::tools::tools::Kind {
        crate::core::tools::tools::Kind::Read
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn parameter_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "description": {
                    "type": "string",
                    "description": "A short 3-5 word description of the task (e.g. 'fix auth bug', 'review parser'). REQUIRED."
                },
                "prompt": {
                    "type": "string",
                    "description": "One core question and one checkable deliverable. Ordinary agents cannot see the main conversation. Include starting paths or symbols, acceptance criteria, stopping condition, and evidence requirements. Require verified facts, unverified candidates, blockers, and unfinished work in the handoff; do not require a bug to be found."
                },
                "context": {
                    "type": "string",
                    "description": "Background explicitly handed off by the caller: relevant user constraints, known evidence with file references, prior attempts, and paths ruled out. Appended to the child's task without copying parent conversation history. Omit only when prompt is already self-contained."
                },
                "scope": {
                    "type": "string",
                    "description": "Task boundaries: starting paths or symbols, included relationships, exclusions, search breadth, and allowed actions. Permit necessary direct dependencies, but require a handoff before expanding to an independent investigation. Explorer locates and traces code, not open-ended bug/security audits. This is a task instruction, not a filesystem sandbox or additional permission."
                },
                "subagent_type": {
                    "type": "string",
                    "description": "Built-in type (general_purpose, explorer, analyzer, editor, code_reviewer) or the name of a custom agent in .star/agents. Defaults to the source type when resuming, otherwise general_purpose."
                },
                "isolation": {
                    "type": "string",
                    "enum": ["none", "worktree"],
                    "description": "Run in a separate Git worktree; does not inherit parent conversation history."
                },
                "name": {
                    "type": "string",
                    "description": "Optional name for this agent instance (enables send_message targeting)."
                },
                "background": {
                    "type": "boolean",
                    "description": "Run in background; results arrive via <task-notification>. Explorer defaults to true (prefer foreground background=false when you cannot proceed without the answer). Other types default to false."
                },
                "model": {
                    "type": "string",
                    "description": "Model tier (light/balanced/powerful, only if configured) or real model ID on the current provider. In auto mode YOU choose per task: light for bounded lookups, balanced for implementation/review, powerful for difficult reasoning. Omit to use the custom agent's configured model, then the provider's subagent default policy. Use inherit explicitly to keep the parent model. Never guess an unconfigured role or model ID. This does not switch providers or trim context."
                },
                "resume": {
                    "type": "string",
                    "description": "Continue from an ended or paused agent ID in this project using its last saved native context. A new attempt task ID is created with the original origin_task_id in lineage; current permissions and provider apply. Resuming a PAUSED task preserves its remaining turn/request budget and prior partial evidence; pass only the remaining gap in prompt (do not restate the whole brief). Closed or still-running task IDs are rejected. Cannot combine with a different subagent type or fork."
                },
                "effort": {
                    "type": "string",
                    "enum": ["auto", "off", "low", "medium", "high", "xhigh", "max"],
                    "description": "Thinking effort for this agent call. Omit to inherit the caller's current turn setting."
                },
                "search_breadth": {
                    "type": "string",
                    "enum": ["quick", "medium", "very_thorough"],
                    "description": "Search breadth for an explorer agent. quick=10 turns/24 requests/180s with 6 tool calls per turn, 5 per tool, 48 total (a single file, symbol, or one lookup); medium=24/40/300s with 8/6/128 (a bounded question across a few files); very_thorough=32/64/600s with 12/10/192 (broad cross-subsystem, end-to-end flow, or whole-pipeline tracing). Defaults to medium. Also drives the explorer's budget; other agent types ignore it. If omitted, the scope text is checked for a breadth hint or broad-scope wording (trace/flow/pipeline/entire/whole/investigate/audit), otherwise medium is used. Pass very_thorough explicitly for wide surveys that span multiple subsystems."
                },
                "max_rounds": {
                    "type": "integer",
                    "description": "Maximum conversation turns for this agent. Explorer defaults follow search_breadth (quick 10 / medium 24 / very_thorough 32); other types default to 50. Hard cap 100. Do not increase automatically after failure."
                },
                "time_budget_secs": {
                    "type": "integer",
                    "description": "Wall-clock time budget in seconds for this attempt. Explorer defaults follow search_breadth (quick 180 / medium 300 / very_thorough 600); other types default to 600 (max 1500). On exhaustion the agent returns an incomplete handoff with partial evidence."
                }
            },
            "required": ["description", "prompt"]
        })
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let params: AgentToolParams = serde_json::from_value(params)?;
        if params
            .resume
            .as_deref()
            .is_some_and(|id| !crate::agent::subagent::session::valid_task_id(id))
        {
            return Err("Invalid agent session ID".into());
        }
        Ok(Box::new(AgentToolInvocation {
            full_input: params.into(),
            runner: self.runner.clone(),
            async_runner: self.async_runner.clone(),
            parent_context: Arc::new(Vec::new()),
            parent_thinking_effort: None,
            originating_tool_call: None,
            parent_config: None,
        }))
    }
}

/// 将调用方真实深度、父级工具范围与只读 Explore 范围应用到路由结果上。
/// 规则：
/// - 所有子代理都禁止再调用 `Agent` 派生孙任务（parent_tools 剔除 Agent，disallowed_tools 双保险）。
/// - Explorer 不扩大范围：只读检索工具集合，调用方给的排除项依然生效。
fn apply_caller_limits_to_route(
    route: &mut crate::agent::subagent::router::AgentRoute,
    parent_depth: usize,
    parent_config: &Option<Arc<crate::core::config::Config>>,
) {
    let requests: Vec<&mut SubAgentRequest> = match route {
        crate::agent::subagent::router::AgentRoute::SyncNamedAgent { request, .. }
        | crate::agent::subagent::router::AgentRoute::AsyncAgent { request, .. }
        | crate::agent::subagent::router::AgentRoute::CoordinatorWorker { request, .. } => {
            vec![request]
        }
        crate::agent::subagent::router::AgentRoute::ForkAgent { request, .. } => {
            vec![&mut request.base]
        }
    };
    for request in requests {
        request.parent_depth = parent_depth;
        request.read_only_explore = request.subagent_type == SubagentType::Explorer;
        // 仅在父级自身有显式 core_tools 白名单时继承交集；父级无白名单（默认 None）时保持
        // parent_tools=None，避免把子代理限制成硬编码小清单而丢失 MCP/长尾工具。
        request.parent_tools = parent_config
            .as_ref()
            .and_then(|c| c.core_tools())
            .map(|tools| {
                tools
                    .iter()
                    .filter(|t| !t.eq_ignore_ascii_case("Agent"))
                    .cloned()
                    .collect()
            });
        for disallowed in ["Agent", "AskUserQuestion"] {
            let name = disallowed.to_string();
            if !request
                .disallowed_tools
                .iter()
                .any(|d| d.eq_ignore_ascii_case(&name))
            {
                request.disallowed_tools.push(name);
            }
        }
    }
}

fn first_line_short(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("failed");
    line.chars().take(200).collect()
}

pub struct AgentToolInvocation {
    full_input: AgentToolFullInput,
    runner: SharedSubAgentRunner,
    async_runner: Option<Arc<AsyncSubagentRunner>>,
    parent_context: Arc<Vec<crate::types::StarMessage>>,
    parent_thinking_effort: Option<crate::types::ThinkingEffort>,
    originating_tool_call: Option<crate::types::StarToolCall>,
    parent_config: Option<Arc<crate::core::config::Config>>,
}

impl AgentToolInvocation {
    fn inherit_parent_effort(&self, input: &mut AgentToolFullInput) {
        if input.effort.is_none() {
            input.effort = self.parent_thinking_effort.clone();
        }
    }

    fn fork_request(&self, request: SubAgentRequest, name: &str) -> SubAgentRequest {
        request
            .with_parent_context(self.parent_context.as_ref().clone(), Vec::new())
            .with_identity(name)
    }
}

impl ToolInvocation for AgentToolInvocation {
    fn set_originating_tool_call(&mut self, call: &crate::types::StarToolCall) {
        self.originating_tool_call = Some(call.clone());
    }

    fn set_agent_parent_client(&mut self, client: &crate::llm::client::StarClient) {
        self.runner = Arc::new(self.runner.with_parent_client(client));
        self.async_runner = self
            .async_runner
            .as_ref()
            .map(|runner| Arc::new(runner.with_parent_client(client)));
    }

    fn set_agent_parent_context(&mut self, messages: Arc<Vec<crate::types::StarMessage>>) {
        self.parent_context = messages;
    }

    fn set_agent_parent_config(&mut self, config: &crate::core::config::Config) {
        self.parent_config = Some(Arc::new(config.clone()));
    }

    fn set_agent_parent_thinking_effort(&mut self, effort: crate::types::ThinkingEffort) {
        if self.full_input.effort.is_none() {
            self.parent_thinking_effort = Some(effort);
        }
    }

    fn get_description(&self) -> String {
        format!(
            "Agent [{}]: {}",
            self.full_input.description, self.full_input.prompt
        )
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        vec![]
    }

    fn execute(
        &self,
        signal: Option<&tokio_util::sync::CancellationToken>,
        _update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<ToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let mut input = self.full_input.clone();
        let signal = signal.cloned();
        let runner = self.runner.clone();
        let async_runner = self.async_runner.clone();

        Box::pin(async move {
            runner.resolve_resume_type(&mut input).await?;
            crate::agent::skills::custom::apply_definition_defaults(
                &mut input,
                &runner.project_root(),
            )?;
            self.inherit_parent_effort(&mut input);
            if let Some(parent_cfg) = &self.parent_config {
                input.parent_depth = input.parent_depth.max(parent_cfg.recursion_depth);
                if input.resume.is_some() && input.subagent_type.is_some() {
                    // 已有 resolve_resume_type 校验
                }
            }
            let parent_depth = input.parent_depth;
            let mut route = route_agent_call(&input, false, false);
            apply_caller_limits_to_route(&mut route, parent_depth, &self.parent_config);

            match route {
                // 同步路径：阻塞等待，但实时把进度回流到父级 UI
                AgentRoute::SyncNamedAgent {
                    agent_id,
                    subagent_type,
                    request,
                } => {
                    let type_label = subagent_type.user_facing_name().to_string();
                    let description = input.description.clone();
                    let name = input.name.clone();

                    // 建条目：让 UI 立即出现 "Initializing…" 的 AgentTask
                    let mut started = StreamingChunk::agent_task_update(
                        AgentTaskUpdatePayload::new(&agent_id, &type_label)
                            .with_description(&description)
                            .with_status(AgentTaskStatus::Running)
                            .with_name(name.clone()),
                    );
                    started.tool_call = self.originating_tool_call.clone();
                    emit_to_ui(started);

                    // 进度回调：每条子消息都刷新统计 + 最近工具摘要
                    let sink: SubAgentProgressSink = {
                        let agent_id = agent_id.clone();
                        let type_label = type_label.clone();
                        let description = description.clone();
                        let name = name.clone();
                        Arc::new(move |p| {
                            emit_to_ui(StreamingChunk::agent_task_update(
                                AgentTaskUpdatePayload::new(&agent_id, &type_label)
                                    .with_description(&description)
                                    .with_status(AgentTaskStatus::Running)
                                    .with_stats(p.tool_use_count, p.tokens)
                                    .with_last_tool_info(p.last_tool_info.clone())
                                    .with_name(name.clone())
                                    .with_sub_entries(p.new_entries.clone()),
                            ));
                        })
                    };

                    // 预算默认值由 runner 解析；恢复暂停任务时必须保留原始剩余额度。
                    let request = request.with_identity(agent_id.clone());

                    match runner
                        .run_with_progress_and_control(request, Some(sink), signal)
                        .await
                    {
                        Ok(result) => {
                            let handoff_json = result
                                .handoff
                                .as_ref()
                                .and_then(|h| serde_json::to_value(h).ok())
                                .unwrap_or(serde_json::Value::Null);
                            emit_to_ui(StreamingChunk::agent_task_update(
                                AgentTaskUpdatePayload::new(&agent_id, &type_label)
                                    .with_description(&description)
                                    .with_status(AgentTaskStatus::Completed)
                                    .with_duration_ms(
                                        result.handoff.as_ref().map(|h| h.duration_ms).unwrap_or(0),
                                    )
                                    .with_stats(result.tool_use_count, result.total_tokens)
                                    .with_last_tool_info(Some(
                                        "Completed — final report in result".to_string(),
                                    ))
                                    .with_name(name.clone()),
                            ));
                            Ok(ToolResult {
                                llm_content: Some(result.output.clone()),
                                return_display: Some(format!("Agent {} completed", agent_id)),
                                output: result.output,
                                error: None,
                                data: Some(serde_json::json!({
                                    "status": "sync_completed",
                                    "agent_id": agent_id,
                                    "attempt": result.handoff.as_ref().map(|h| h.attempt).unwrap_or(1),
                                    "agent_type": type_label,
                                    "name": name,
                                    "tool_use_count": result.tool_use_count,
                                    "total_tokens": result.total_tokens,
                                    "handoff": handoff_json,
                                })),
                            })
                        }
                        Err(err) => {
                            let (status, status_str, error_type) = match err.kind {
                                SubAgentErrorKind::Paused => (
                                    AgentTaskStatus::Paused,
                                    "paused",
                                    "SubAgentPaused".to_string(),
                                ),
                                SubAgentErrorKind::Stopped => (
                                    AgentTaskStatus::Killed,
                                    "cancelled",
                                    "SubAgentCancelled".to_string(),
                                ),
                                SubAgentErrorKind::RecursionLimitExceeded => (
                                    AgentTaskStatus::Rejected,
                                    "rejected",
                                    "RecursionLimitExceeded".to_string(),
                                ),
                                _ => {
                                    let st = err
                                        .handoff
                                        .as_ref()
                                        .map(|h| h.status.as_str())
                                        .unwrap_or("failed");
                                    (AgentTaskStatus::Failed, st, format!("SubAgent_{st}"))
                                }
                            };
                            let handoff_text = err
                                .handoff
                                .as_ref()
                                .map(|h| h.render_for_main())
                                .unwrap_or_else(|| err.message.clone());
                            let last_info = err
                                .handoff
                                .as_ref()
                                .map(|h| match h.status {
                                    crate::core::agents::HandoffStatus::Paused => {
                                        format!(
                                            "Paused: {} | resume with `/subagent resume {}`",
                                            h.reason, agent_id
                                        )
                                    }
                                    _ => {
                                        let head = h.reason.lines().next().unwrap_or("unfinished");
                                        format!("{head} — incomplete; see handoff for partial evidence & next step")
                                    }
                                })
                                .unwrap_or_else(|| first_line_short(&err.message));
                            emit_to_ui(StreamingChunk::agent_task_update(
                                AgentTaskUpdatePayload::new(&agent_id, &type_label)
                                    .with_description(&description)
                                    .with_status(status.clone())
                                    .with_duration_ms(
                                        err.handoff.as_ref().map(|h| h.duration_ms).unwrap_or(0),
                                    )
                                    .with_stats(
                                        err.handoff.as_ref().map(|h| h.tool_use_count).unwrap_or(0),
                                        err.handoff.as_ref().map(|h| h.total_tokens).unwrap_or(0),
                                    )
                                    .with_last_tool_info(Some(last_info))
                                    .with_name(name.clone()),
                            ));

                            // 统一交付完整状态包给 main：放在 llm_content（进模型上下文）与 output 中。
                            // 设置 error 让既有生命周期 hooks / UI 知道子任务本身未完成；
                            // main 的 LoopState 不会把 Agent 工具失败计入主代理失败预算（见 record_tool_outcome）。
                            let is_paused_ui = status == AgentTaskStatus::Paused;
                            let tool_error = if is_paused_ui {
                                None
                            } else {
                                Some(crate::core::tools::tools::ToolError {
                                    error_type: error_type.clone(),
                                    message: err
                                        .handoff
                                        .as_ref()
                                        .map(|h| format!("{}: {}", h.status.as_str(), h.reason))
                                        .unwrap_or_else(|| err.message.clone()),
                                })
                            };
                            let handoff_json = err
                                .handoff
                                .as_ref()
                                .and_then(|h| serde_json::to_value(h).ok())
                                .unwrap_or(serde_json::Value::Null);
                            Ok(ToolResult {
                                llm_content: Some(handoff_text.clone()),
                                return_display: Some(if is_paused_ui {
                                    format!("Agent paused: {agent_id} (resumable)")
                                } else {
                                    format!("Agent incomplete: {agent_id} ({status_str})")
                                }),
                                output: handoff_text,
                                error: tool_error,
                                data: Some(serde_json::json!({
                                    "status": status_str,
                                    "handoff_status": err.handoff.as_ref().map(|h| h.status.as_str()).unwrap_or(status_str),
                                    "agent_id": agent_id,
                                    "attempt": err.handoff.as_ref().map(|h| h.attempt).unwrap_or(1),
                                    "resumable": err.handoff.as_ref().map(|h| h.checkpoint_saved && h.status != crate::core::agents::HandoffStatus::Cancelled).unwrap_or(false),
                                    "agent_type": type_label,
                                    "name": name,
                                    "handoff": handoff_json,
                                })),
                            })
                        }
                    }
                }

                // 异步路径
                AgentRoute::AsyncAgent {
                    agent_id: _,
                    request,
                    name,
                } => {
                    let async_runner = async_runner
                        .ok_or_else(|| "AsyncSubagentRunner not configured".to_string())?;

                    let type_label = agent_type_label(input.subagent_type.as_ref()).to_string();

                    let request = request;

                    let launch = async_runner
                        .spawn_background(
                            request,
                            name.clone(),
                            input.description.clone(),
                            type_label.clone(),
                        )
                        .await;

                    Ok(ToolResult {
                        llm_content: Some(format!(
                            "Agent launched in background.\nagent_id: {}\n{}\nOutput file: {}\nCompletion, failure, Max-turns, timeout, cancellation and pause all deliver one <task-notification> with a structured handoff package to main. Do not poll; continue independent main work. Controls: TaskStop(task_id, pause=true) for safe-boundary pause, TaskStop(task_id) to cancel, TaskOutput(task_id) to read stored handoff.",
                            launch.agent_id,
                            name.as_ref().map(|n| format!("Addressable as '{}' via SendMessage (it can reply with SendMessage target_agent='lead').", n))
                                .unwrap_or_default(),
                            launch.output_file.display(),
                        )),
                        return_display: Some(format!("Agent {} started", launch.agent_id)),
                        output: String::new(),
                        error: None,
                        data: Some(serde_json::json!({
                            "status": "async_launched",
                            "agent_id": launch.agent_id,
                            "agent_type": type_label,
                            "name": name,
                            "description": input.description,
                            "output_file": launch.output_file.to_string_lossy(),
                        })),
                    })
                }

                // Coordinator Worker 路径
                AgentRoute::CoordinatorWorker { agent_id, request } => {
                    let async_runner = async_runner.ok_or_else(|| {
                        "AsyncSubagentRunner not configured for coordinator".to_string()
                    })?;

                    let type_label = "Worker".to_string();
                    // Coordinator worker 以 agent_id 为 mailbox 身份注册进 hub：
                    // SendMessage 可按 agent_id 单播，worker 可回话给 "lead"。
                    // （lead → worker 的任务指派正文已在 prompt 里，无需再发。）
                    let request = request.with_identity(agent_id.clone());
                    let launch = async_runner
                        .spawn_background(
                            request,
                            None,
                            input.description.clone(),
                            type_label.clone(),
                        )
                        .await;

                    Ok(ToolResult {
                        llm_content: Some(format!(
                            "Coordinator worker launched.\nagent_id: {}\nResults will arrive via <task-notification>.",
                            launch.agent_id,
                        )),
                        return_display: None,
                        output: String::new(),
                        error: None,
                        data: Some(serde_json::json!({
                            "status": "async_launched",
                            "agent_id": launch.agent_id,
                            "agent_type": type_label,
                            "description": input.description,
                            "coordinator_worker": true,
                        })),
                    })
                }

                AgentRoute::ForkAgent { agent_id, request } => {
                    let async_runner = async_runner
                        .ok_or_else(|| "AsyncSubagentRunner not configured for fork".to_string())?;

                    let inherited_messages = self.parent_context.len();
                    let fork_name = input
                        .name
                        .clone()
                        .unwrap_or_else(|| format!("fork-{}", agent_id));
                    // 与 /subtask 共用安装路径，保留消息角色、工具结果和完整文本。
                    let request_with_id = self.fork_request(request.base, &fork_name);
                    let launch = async_runner
                        .spawn_background(
                            request_with_id,
                            Some(fork_name.clone()),
                            request.description.clone(),
                            "Fork".to_string(),
                        )
                        .await;

                    Ok(ToolResult {
                        llm_content: Some(format!(
                            "Fork agent launched.\nagent_id: {}\nAddressable as '{}' via SendMessage.\nInherited {} parent messages.\nResults will arrive via <task-notification>.",
                            launch.agent_id,
                            fork_name,
                            inherited_messages,
                        )),
                        return_display: Some(format!("Fork {} started", agent_id)),
                        output: String::new(),
                        error: None,
                        data: Some(serde_json::json!({
                            "status": "fork_launched",
                            "agent_id": launch.agent_id,
                            "agent_type": "Fork",
                            "name": fork_name,
                            "description": request.description,
                            "inherited_messages": inherited_messages,
                            "output_file": launch.output_file.to_string_lossy(),
                        })),
                    })
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delegation_brief_reaches_sync_and_background_requests_without_parent_history() {
        let context = format!("Known evidence: {}", "x".repeat(9000));
        let scope = "Only inspect src/auth and its direct callers. Exclude UI. Do not edit.";
        for background in [false, true] {
            let params: AgentToolParams = serde_json::from_value(json!({
                "description": "trace auth registration",
                "prompt": "Locate the live registration and return file:line evidence.",
                "context": context,
                "scope": scope,
                "subagent_type": "explorer",
                "background": background,
            }))
            .expect("valid delegation brief");
            let input: AgentToolFullInput = params.into();
            let request = match route_agent_call(&input, false, false) {
                AgentRoute::SyncNamedAgent { request, .. }
                | AgentRoute::AsyncAgent { request, .. } => request,
                other => panic!("unexpected route: {other:?}"),
            };
            assert!(
                request.prompt.contains(&context),
                "context must not be truncated"
            );
            assert!(request.prompt.contains(scope), "scope must reach the child");
            assert!(request.prompt.contains("Locate the live registration"));
            assert!(
                request.parent_messages.is_empty(),
                "ordinary calls are not forks"
            );
        }
    }

    #[test]
    fn legacy_delegation_prompt_is_unchanged_without_a_brief() {
        for extra in [json!({}), json!({"context": "  ", "scope": "\n"})] {
            let mut value = json!({"description": "inspect", "prompt": "original task"});
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let params: AgentToolParams = serde_json::from_value(value).unwrap();
            assert_eq!(AgentToolFullInput::from(params).prompt, "original task");
        }
    }

    #[test]
    fn effort_parameters_accept_all_levels_and_reject_invalid_values() {
        for level in ["off", "low", "medium", "high", "xhigh", "max"] {
            for spelling in [level.to_string(), level.to_uppercase()] {
                let params: AgentToolParams = serde_json::from_value(json!({
                    "description": "inspect", "prompt": "inspect", "effort": spelling
                }))
                .expect("supported effort");
                assert_eq!(params.effort.expect("explicit effort").as_str(), level);
            }
        }
        let omitted: AgentToolParams = serde_json::from_value(json!({
            "description": "inspect", "prompt": "inspect"
        }))
        .expect("omitted effort inherits");
        assert!(omitted.effort.is_none());
        for invalid in [json!("bogus"), json!(42), json!(true)] {
            assert!(serde_json::from_value::<AgentToolParams>(json!({
                "description": "inspect", "prompt": "inspect", "effort": invalid
            }))
            .is_err());
        }
    }

    #[test]
    fn invocation_model_reaches_every_request_route() {
        let params: AgentToolParams = serde_json::from_value(json!({
            "description": "inspect code", "prompt": "find caller", "model": "child-model", "resume": "agent-old"
        }))
        .unwrap();
        let mut input: AgentToolFullInput = params.into();
        let mut invocation = AgentToolInvocation {
            full_input: input.clone(),
            runner: crate::agent::subagent::runner::StarAgentRunner::shared(
                crate::llm::client::StarClient::new("", None, None, None, None),
                Arc::new(crate::core::config::Config::new(
                    crate::core::config::ConfigParameters::default(),
                )),
            ),
            async_runner: None,
            parent_context: Arc::new(Vec::new()),
            parent_thinking_effort: None,
            originating_tool_call: None,
            parent_config: None,
        };
        invocation.set_agent_parent_thinking_effort(crate::types::ThinkingEffort::High);
        invocation.inherit_parent_effort(&mut input);
        assert_eq!(input.effort, Some(crate::types::ThinkingEffort::High));
        for background in [false, true] {
            input.background = Some(background);
            let request = match route_agent_call(&input, false, false) {
                AgentRoute::SyncNamedAgent { request, .. }
                | AgentRoute::AsyncAgent { request, .. } => request,
                other => panic!("unexpected route: {other:?}"),
            };
            assert_eq!(request.model.as_deref(), Some("child-model"));
            assert_eq!(request.effort, Some(crate::types::ThinkingEffort::High));
            assert_eq!(request.resume.as_deref(), Some("agent-old"));
        }
        let explicit = AgentToolFullInput {
            effort: Some(crate::types::ThinkingEffort::Off),
            background: Some(false),
            ..input
        };
        let request = match route_agent_call(&explicit, false, false) {
            AgentRoute::SyncNamedAgent { request, .. } => request,
            other => panic!("expected synchronous route, got {other:?}"),
        };
        assert_eq!(request.effort, Some(crate::types::ThinkingEffort::Off));
    }

    #[test]
    fn fork_invocation_preserves_structured_history_without_truncation() {
        let config = Arc::new(crate::core::config::Config::new(
            crate::core::config::ConfigParameters::default(),
        ));
        let runner = crate::agent::subagent::runner::StarAgentRunner::shared(
            crate::llm::client::StarClient::new("", None, None, None, None),
            config,
        );
        let params: AgentToolParams = serde_json::from_value(json!({
            "description": "fork auth investigation", "prompt": "check callers"
        }))
        .unwrap();
        let mut invocation = AgentToolInvocation {
            full_input: params.into(),
            runner,
            async_runner: None,
            parent_context: Arc::new(Vec::new()),
            parent_thinking_effort: None,
            originating_tool_call: None,
            parent_config: None,
        };
        let mut assistant = crate::types::StarMessage::assistant("x".repeat(1200));
        assistant.tool_calls = Some(vec![crate::types::StarToolCall {
            id: "read-auth".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "Read".into(),
                arguments: r#"{"file_path":"auth.rs"}"#.into(),
            },
        }]);
        let history = vec![
            crate::types::StarMessage::user("investigate auth"),
            assistant,
            crate::types::StarMessage::tool("read-auth", "auth source"),
        ];
        invocation.set_agent_parent_context(Arc::new(history.clone()));
        invocation.set_agent_parent_thinking_effort(crate::types::ThinkingEffort::High);
        let mut inherited = invocation.full_input.clone();
        invocation.inherit_parent_effort(&mut inherited);
        assert_eq!(inherited.effort, Some(crate::types::ThinkingEffort::High));
        let inherited_request = match route_agent_call(&inherited, false, false) {
            AgentRoute::SyncNamedAgent { request, .. } => request,
            other => panic!("expected synchronous route, got {other:?}"),
        };
        assert_eq!(
            inherited_request.effort,
            Some(crate::types::ThinkingEffort::High)
        );

        let mut explicit_off = invocation.full_input.clone();
        explicit_off.effort = Some(crate::types::ThinkingEffort::Off);
        invocation.inherit_parent_effort(&mut explicit_off);
        assert_eq!(explicit_off.effort, Some(crate::types::ThinkingEffort::Off));

        let request = invocation.fork_request(
            SubAgentRequest::new("check callers")
                .with_model("fork-model")
                .with_effort(crate::types::ThinkingEffort::High),
            "fork-auth",
        );
        assert_eq!(request.model.as_deref(), Some("fork-model"));
        assert_eq!(request.prompt, "check callers");
        assert_eq!(request.effort, Some(crate::types::ThinkingEffort::High));
        assert_eq!(request.identity.as_deref(), Some("fork-auth"));
        assert_eq!(
            serde_json::to_value(&request.parent_messages).unwrap(),
            serde_json::to_value(&history).unwrap()
        );
    }
}

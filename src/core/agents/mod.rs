use std::sync::Arc;

pub mod model_selection;
pub mod types;
pub use types::*;

#[derive(Debug, Clone)]
pub struct SubAgentRequest {
    pub prompt: String,
    /// 无 UI 调用方的完整首条输入；prompt 保留用于路由和生命周期 hooks。
    pub user_input: Option<crate::types::UserInput>,
    pub max_rounds: Option<u32>,
    /// 单次调用的模型或角色覆盖；None 使用已配置默认策略，inherit 显式继承父模型。
    pub model: Option<String>,
    /// 本次子代理调用使用的思考力度，按逻辑回合冻结。
    pub effort: Option<crate::types::ThinkingEffort>,
    /// 恢复当前项目中已结束子代理的有效原生上下文；本次执行使用新任务身份。
    pub resume: Option<String>,
    /// 独立工作目录；不隐含复制父会话。
    pub isolation: Option<AgentIsolation>,
    /// 子代理类型：共享流式循环，Explorer 选择专用搜索提示与工具白名单。
    pub subagent_type: SubagentType,
    /// 搜索广度档位；None 表示未指定，runner 会按 scope 文字兜底或回退 `Medium`。
    pub search_breadth: Option<crate::core::agents::SearchBreadth>,
    /// fork 与 `/subtask` 子代理在开始前继承的父会话消息。
    ///
    /// 普通 AgentTool 调用为空；只有明确要求复制当前对话的路径才填充。
    /// 这里保留原始 `StarMessage` 而不是拼成文本，子代理才能继续看到
    /// tool_call/tool_result 等结构，而不是一段有损摘要。
    pub parent_messages: Vec<crate::types::StarMessage>,
    /// 父会话里尚未随下一条用户消息发出的本地命令输出。
    pub parent_pending_context: Vec<String>,
    /// 本子代理在消息 hub 里的身份（mailbox 键）。
    ///
    /// 异步 runner 在启动前统一写入任务 ID；可读名称仅作为路由别名。
    /// 直接同步调用可显式提供身份；未提供时 runner 生成临时身份。
    /// 设计文档：`docs/03-agent-messaging.md` §6 Phase 3。
    pub identity: Option<String>,
    /// 消息邮箱的可读别名；实际邮箱始终使用独立任务 ID。
    pub(crate) mailbox_name: Option<String>,
    /// **发起方**的递归深度 —— 本子代理将落在 `depth + 1`。
    ///
    /// # 为什么必须由调用方显式带上
    ///
    /// 子代理的深度不能靠"数自己被创建了几层"推导出来：创建子代理的
    /// `AgentTool` 装在**共享的** `ToolRegistry` 里（见
    /// `core/config/runtime_bootstrap/agent_runtime.rs`），它持有的是**父级**
    /// `Arc<Config>`。子代理再调 `Agent` 时，从注册表拿到的仍是那个父级
    /// runner —— 于是深度永远停在父级那一层，链式派生收不住。
    ///
    /// 显式带上 `depth` 后，每一级都从**真实的调用链**上数，派生关系与
    /// 深度不再依赖注册表里恰好装着谁的 runner。
    pub parent_depth: usize,
    /// Fork Skill 的本地禁止策略，只施加到该子代理及其后代。
    pub disallowed_tools: Vec<String>,
    /// Fork Skill 的本地免确认策略，不改变子代理工具白名单。
    pub allowed_tools: Vec<String>,
    /// 真实父调用方的工具范围；只允许缩小 runner 或定义给出的集合。
    pub parent_tools: Option<Vec<String>>,
    /// 本次尝试的总时间预算（秒）；None 时 Explorer 默认 180 秒，其他类型 600 秒。
    pub time_budget_secs: Option<u64>,
    /// 派生控制模式：stop 为取消终态，pause 为安全边界暂停（保存检查点、可续派）。
    pub control_mode: SubAgentControlMode,
    /// 剩余 provider 请求预算（跨暂停/继续累计不重置）；None 表示不单独设请求数上限。
    pub request_budget: Option<u32>,
    /// 本次运行已经消耗的 provider 请求数（从快照恢复时带入）。
    pub requests_used: u32,
    /// 只读 Explore 的外部契约：禁止派生孙任务并限制检索工具集合。
    pub read_only_explore: bool,
    /// 后台任务的协作暂停标志（由任务注册表持有并写入），runner 接入 RunExitState。
    #[doc(hidden)]
    pub(crate) pause_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// 调用方预先创建的共享退出状态（后台监督器用它在 worker 线程外仍能看到进度与取消）。
    #[doc(hidden)]
    pub(crate) run_exit: Option<std::sync::Arc<crate::agent::RunExitState>>,
    /// 标记本次 resume 是“继续已暂停的任务”（而非全新追问）：继承剩余轮数与请求预算、保持原身份链。
    #[doc(hidden)]
    pub resume_is_pause_continuation: bool,
    #[doc(hidden)]
    pub snapshot_request_budget_total: u32,
    pub turns_offset_for_snapshot: u32,
    #[doc(hidden)]
    pub managed_by_async_runner: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SubAgentControlMode {
    #[default]
    Run,
    Stop,
    Pause,
}

impl SubAgentRequest {
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            user_input: None,
            max_rounds: None,
            model: None,
            effort: None,
            resume: None,
            isolation: None,
            subagent_type: SubagentType::GeneralPurpose,
            search_breadth: None,
            parent_messages: Vec::new(),
            parent_pending_context: Vec::new(),
            identity: None,
            mailbox_name: None,
            parent_depth: 0,
            disallowed_tools: Vec::new(),
            allowed_tools: Vec::new(),
            parent_tools: None,
            time_budget_secs: None,
            control_mode: SubAgentControlMode::Run,
            request_budget: None,
            requests_used: 0,
            read_only_explore: false,
            pause_flag: None,
            run_exit: None,
            resume_is_pause_continuation: false,
            snapshot_request_budget_total: 0,
            turns_offset_for_snapshot: 0,
            managed_by_async_runner: false,
        }
    }

    pub fn effective_time_budget_secs(&self) -> u64 {
        self.time_budget_secs.unwrap_or(match self.subagent_type {
            SubagentType::Explorer => {
                explorer_budget_for(self.search_breadth.unwrap_or_default()).time_budget_secs
            }
            _ => DEFAULT_SUBAGENT_TIME_BUDGET_SECS,
        })
    }

    pub fn with_user_input(mut self, input: crate::types::UserInput) -> Self {
        self.prompt = input.text.clone();
        self.user_input = Some(input);
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn with_effort(mut self, effort: crate::types::ThinkingEffort) -> Self {
        self.effort = Some(effort);
        self
    }

    pub fn with_max_rounds(mut self, max_rounds: u32) -> Self {
        self.max_rounds = Some(max_rounds);
        self
    }

    pub fn with_subagent_type(mut self, subagent_type: SubagentType) -> Self {
        self.subagent_type = subagent_type;
        self
    }

    /// 设置搜索广度档位（Explore 预算按档位取，缺省 medium）。
    pub fn with_search_breadth(
        mut self,
        search_breadth: crate::core::agents::SearchBreadth,
    ) -> Self {
        self.search_breadth = Some(search_breadth);
        self
    }

    /// 设置本子代理在消息 hub 里的身份（有 identity 才能收 SendMessage）。
    pub fn with_identity(mut self, identity: impl Into<String>) -> Self {
        self.identity = Some(identity.into());
        self
    }

    /// 继承父会话的完整 provider 上下文。
    pub fn with_parent_context(
        mut self,
        messages: Vec<crate::types::StarMessage>,
        pending_context: Vec<String>,
    ) -> Self {
        self.parent_messages = messages;
        self.parent_pending_context = pending_context;
        self
    }

    /// 记录**发起方**所处的递归深度（本子代理落在 `depth + 1`）。
    pub fn with_parent_depth(mut self, depth: usize) -> Self {
        self.parent_depth = depth;
        self
    }

    pub fn with_disallowed_tools(mut self, tools: impl IntoIterator<Item = String>) -> Self {
        self.disallowed_tools = tools.into_iter().collect();
        self
    }
}

pub const DEFAULT_EXPLORER_TIME_BUDGET_SECS: u64 = 180;
pub const DEFAULT_SUBAGENT_TIME_BUDGET_SECS: u64 = 600;
/// 外部一次 `Agent` 工具调用允许的时间上限，防止 watchdog 超时直接丢弃执行。
pub const MAX_SUBAGENT_TIME_BUDGET_SECS: u64 = 1500;

/// 搜索广度档位对应的 Explore 预算。
///
/// 三档只约束 Explore；其他子代理类型继续使用 `DEFAULT_SUBAGENT_*`。
/// 数值原则：
/// - 轮数、请求数、工具调用数三者互相留余量，不会出现「工具调用没跑完、请求数先撞顶」
///   或「轮数还剩、每轮 4 次工具调用就用光了」的提前卡死；
/// - 轮数必须明显高于「请求数 / 每轮调用」之外的总结余量：最后一轮固定保留给无工具
///   总结，实际可调工具的轮数是 `max_rounds - 1`；
/// - `medium` 曾为 16 轮，宽范围调查在 16/40 请求、42–70 次工具调用处先撞轮数上限，
///   因此抬到 24 轮（约 2 倍工具轮），并保持 `quick < medium < very_thorough` 严格递增；
/// - `very_thorough` 用于跨子系统 / 全流程追踪，32 轮 / 64 请求 / 192 工具调用，
///   不会大到失控（`MAX_SUBAGENT_ROUNDS_CAP` 仍为 100）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchBreadthBudget {
    /// 最大轮数（`max_rounds` 上限）。
    pub max_rounds: u32,
    /// 最大 provider 请求数（含工具轮与交接轮）。
    pub request_budget: u32,
    /// 墙钟时间预算（秒）。
    pub time_budget_secs: u64,
    /// 每轮最多工具调用次数。
    pub max_calls_per_turn: usize,
    /// 每种工具在一轮内最多调用次数。
    pub max_calls_per_tool: usize,
    /// 整个子代理运行期间的工具调用总次数。
    pub max_calls_total: usize,
}

/// 三档 Explore 预算表（单一真相源，提示词、schema 与运行时都从这里取值）。
pub const EXPLORER_BUDGET_QUICK: SearchBreadthBudget = SearchBreadthBudget {
    max_rounds: 10,
    request_budget: 24,
    time_budget_secs: 180,
    max_calls_per_turn: 6,
    max_calls_per_tool: 5,
    max_calls_total: 48,
};

pub const EXPLORER_BUDGET_MEDIUM: SearchBreadthBudget = SearchBreadthBudget {
    max_rounds: 24,
    request_budget: 40,
    time_budget_secs: 300,
    max_calls_per_turn: 8,
    max_calls_per_tool: 6,
    max_calls_total: 128,
};

pub const EXPLORER_BUDGET_VERY_THOROUGH: SearchBreadthBudget = SearchBreadthBudget {
    max_rounds: 32,
    request_budget: 64,
    time_budget_secs: 600,
    max_calls_per_turn: 12,
    max_calls_per_tool: 10,
    max_calls_total: 192,
};

/// 取某档 Explore 预算；`None` 按 `Medium`（缺省档）。
pub fn explorer_budget_for(breadth: crate::core::agents::SearchBreadth) -> SearchBreadthBudget {
    match breadth {
        crate::core::agents::SearchBreadth::Quick => EXPLORER_BUDGET_QUICK,
        crate::core::agents::SearchBreadth::Medium => EXPLORER_BUDGET_MEDIUM,
        crate::core::agents::SearchBreadth::VeryThorough => EXPLORER_BUDGET_VERY_THOROUGH,
    }
}

/// 由请求解析 Explore 实际使用的广度：显式参数 > `scope`/`prompt` 文字兜底 > `Medium`。
pub fn resolve_search_breadth(request: &SubAgentRequest) -> crate::core::agents::SearchBreadth {
    request
        .search_breadth
        .or_else(|| crate::core::agents::SearchBreadth::from_scope_text(&request.prompt))
        .unwrap_or_default()
}

/// 子代理交给 main 的一次性真实状态包：不依赖子代理再调用一次模型也能构造。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubAgentHandoff {
    pub task_id: String,
    /// 本次尝试的序号；同一 task_id 的每次运行尝试递增，resume 生成新 task_id（attempt=1）。
    pub attempt: u32,
    /// 若本次执行是 `Agent(resume=...)` 续派，记录来源任务 ID，便于 main 审计连续性。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from: Option<String>,
    /// 原始任务身份（首次创建时的任务 ID；resume 链保持不变，明确“原任务身份”延续）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_task_id: Option<String>,
    /// 暂停恢复时保留的剩余轮数预算说明（None 表示非暂停恢复）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_turn_budget: Option<u32>,
    pub status: HandoffStatus,
    pub reason: String,
    /// 子代理给出的最终或部分结论文本；没有可验收结论时为空字符串。
    ///
    /// 进入主模型上下文与通知摘要的**有界**版本（超过上限时以 `… (truncated)` 结尾）；
    /// 被截断时完整原文在 [`Self::partial_result_full`]。
    pub partial_result: String,
    /// 当 `partial_result` 因长度上限被截断时的完整原文；未截断时为 `None`。
    ///
    /// 只写终态记录（`.json` 的 handoff 字段），不进入主模型上下文，
    /// 保证第 16 轮总结尾部的结论不会因 8K 截断丢失。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_result_full: Option<String>,
    /// 已执行工具摘要（来自子会话 tool 消息，不凭记忆编造）。
    pub evidence: Vec<String>,
    pub unfinished: String,
    pub next_step: String,
    pub turns_used: u32,
    pub max_rounds: u32,
    pub requests_used: u32,
    pub request_budget: Option<u32>,
    pub tool_use_count: u32,
    pub total_tokens: u32,
    pub duration_ms: u64,
    pub checkpoint_saved: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffStatus {
    Completed,
    /// 预算/轮数用尽但已产生实质中间结果：未完成，结果可用但未验收。
    Partial,
    MaxTurns,
    BudgetExhausted,
    Timeout,
    Failed,
    Cancelled,
    Paused,
    Stopped,
}

impl HandoffStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Partial => "partial",
            Self::MaxTurns => "max_turns",
            Self::BudgetExhausted => "budget_exhausted",
            Self::Timeout => "timeout",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Paused => "paused",
            Self::Stopped => "stopped",
        }
    }

    pub fn is_completed(self) -> bool {
        matches!(self, Self::Completed)
    }

    /// 是否为「未完成但已有可用结果」的中间态（部分完成）。
    pub fn is_partial(self) -> bool {
        matches!(self, Self::Partial)
    }
}

impl SubAgentHandoff {
    /// 渲染给 main 模型看的自包含状态包文本；绝不把未完成包装成成功。
    ///
    /// 结论部分使用**有界** `partial_result`（超过 8K 时带 `… (truncated)` 标记），
    /// 避免大段文本挤爆主模型上下文；完整原文在 `partial_result_full`，
    /// 通过 [`Self::render_terminal_package`] 写入终态记录（`.txt`）。
    pub fn render_for_main(&self) -> String {
        self.render_package(false)
    }

    /// 写入终态记录（`.txt` 交接包）的版本：结论部分使用**完整**原文。
    ///
    /// 与 [`Self::render_for_main`] 的字段结构完全一致，区别只在结论是否截断：
    /// 用户/`TaskOutput` 读取的落盘文件保留完整结论，主模型上下文与通知摘要
    /// 仍走 `render_for_main` 的有界版本。
    pub fn render_terminal_package(&self) -> String {
        self.render_package(true)
    }

    fn render_package(&self, use_full_conclusion: bool) -> String {
        let conclusion = if self.partial_result.trim().is_empty() {
            "(none — task did not produce an acceptable conclusion; do NOT treat it as success)"
                .to_string()
        } else {
            let mut text = match (&self.partial_result_full, use_full_conclusion) {
                (Some(full), true) => full.clone(),
                _ => self.partial_result.clone(),
            };
            if let Some(full) = &self.partial_result_full {
                if !use_full_conclusion {
                    text.push_str(&format!(
                        "\n\n[Summary truncated to {} chars; full conclusion ({} chars) is stored in the terminal record field `partial_result_full`.]",
                        self.partial_result.chars().count(),
                        full.chars().count()
                    ));
                }
            }
            text
        };
        let evidence = if self.evidence.is_empty() {
            "(no completed tool evidence recorded)".to_string()
        } else {
            self.evidence.join("\n")
        };
        format!(
            "## SubAgent Handoff (authoritative terminal/pause package)\n\
             - task_id: `{}`\n\
             - attempt: {}{}\n\
             - origin_task_id: `{}`\n\
             - status: `{}` (is this completed? {})\n\
             - partial completion? {}\n\
             - reason: {}\n\
             - budget: turns {}/{}, provider requests {}/{}, tool calls {}, tokens {}, elapsed {}ms{}\n\
             - checkpoint_saved: {} (resumable via Agent(resume=\"{}\"){})\n\
             \n\
             ### Partial result / findings (unverified until integrated by main)\n{}\n\
             \n\
             ### Verified tool evidence trail (bounded)\n{}\n\
             \n\
             ### Unfinished work\n{}\n\
             \n\
             ### Optional next step\n{}",
            self.task_id,
            self.attempt,
            self.resumed_from
                .as_deref()
                .map(|id| format!(" (resumed_from `{id}`)"))
                .unwrap_or_default(),
            self.origin_task_id.as_deref().unwrap_or(&self.task_id),
            self.status.as_str(),
            self.status.is_completed(),
            self.status.is_partial(),
            self.reason,
            self.turns_used,
            self.max_rounds,
            self.requests_used,
            self.request_budget
                .map(|b| b.to_string())
                .unwrap_or_else(|| "unbounded".to_string()),
            self.tool_use_count,
            self.total_tokens,
            self.duration_ms,
            self.remaining_turn_budget
                .map(|r| format!(" (remaining turn budget for continuation: {r})"))
                .unwrap_or_default(),
            self.checkpoint_saved,
            self.task_id,
            if self.checkpoint_saved {
                ""
            } else {
                " — UNAVAILABLE: session snapshot was not saved"
            },
            conclusion,
            evidence,
            self.unfinished,
            self.next_step,
        )
    }

    /// 渲染给用户看的详情摘要（Markdown 可读、无内部审计标签），长度有界但保留完整关键段。
    pub fn render_for_detail(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "**Status**: `{}` · **attempt**: {}",
            self.status.as_str(),
            self.attempt
        ));
        if let Some(origin) = &self.origin_task_id {
            if origin != &self.task_id {
                out.push_str(&format!(" · origin `{}`", origin));
            }
        }
        out.push('\n');
        out.push_str(&format!("**Reason**: {}\n\n", self.reason));
        out.push_str("### Findings / partial result (not verified as complete)\n");
        if self.partial_result.trim().is_empty() {
            out.push_str(
                "*No final conclusion was produced — do not treat this run as successful.*\n",
            );
        } else if let Some(full) = &self.partial_result_full {
            // 详情页给用户看完整结论；主模型上下文仍只看 `partial_result` 的有界版本。
            out.push_str(full);
            out.push('\n');
        } else {
            out.push_str(&self.partial_result);
            out.push('\n');
        }
        if !self.evidence.is_empty() {
            out.push_str("\n### Collected evidence\n");
            for line in &self.evidence {
                out.push_str(line);
                out.push('\n');
            }
        }
        out.push_str(&format!("\n**Unfinished**: {}\n", self.unfinished));
        if !self.status.is_completed() {
            if self.checkpoint_saved {
                out.push_str(&format!(
                    "**Resume**: `/subagent resume {}`\n",
                    self.task_id
                ));
            } else {
                out.push_str("**Resume**: unavailable (session checkpoint was not saved)\n");
            }
        }
        out
    }
}

#[derive(Debug, Clone, Default)]
pub struct SubAgentResult {
    pub output: String,
    /// 执行过程中产生的所有条目（包括 ToolCall、Assistant 消息等）
    pub entries: Vec<crate::types::ChatEntry>,
    /// 工具调用次数（口径同 `calculateAgentStats`：数 tool_result）
    pub tool_use_count: u32,
    /// 累计 token 用量
    pub total_tokens: u32,
    /// 最近一次工具的语义摘要，用于完成态仍需展示时回填
    pub last_tool_info: Option<String>,
    /// 完整交接状态包；由 runner 在收尾时填充。
    pub handoff: Option<SubAgentHandoff>,
    /// 本次运行产生的原生会话与统计中间数据（供收尾统一裁决状态包）。
    pub run_data: SubAgentRunData,
}

#[derive(Debug, Clone, Default)]
pub struct SubAgentRunData {
    pub session_messages: Vec<crate::types::StarMessage>,
    pub streamed_text: String,
    pub snapshot_saved: bool,
    pub snapshot_error: Option<String>,
    pub tool_use_count: u32,
    pub total_tokens: u32,
    pub turns_used: u32,
    pub prior_requests_used: u32,
    pub max_rounds_observed: u32,
    pub partial_summary_retained: bool,
    pub error_message: String,
    pub empty_output: bool,
}

impl SubAgentResult {
    pub fn new(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubAgentErrorKind {
    RecursionLimitExceeded,
    InitializationFailed,
    ExecutionFailed,
    /// 协作取消已完成；不得作为成功或普通执行失败展示。
    Stopped,
    /// 协作式暂停已在安全边界确认，检查点已尝试保存。
    Paused,
}

#[derive(Debug, Clone)]
pub struct SubAgentError {
    pub kind: SubAgentErrorKind,
    pub message: String,
    pub handoff: Option<Box<SubAgentHandoff>>,
    pub run_data: Box<SubAgentRunData>,
}

impl SubAgentError {
    pub fn new(kind: SubAgentErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            handoff: None,
            run_data: Box::new(SubAgentRunData::default()),
        }
    }

    pub fn with_handoff(mut self, handoff: SubAgentHandoff) -> Self {
        self.message = handoff.render_for_main();
        self.handoff = Some(Box::new(handoff));
        self
    }

    pub fn with_run_data(mut self, run_data: SubAgentRunData) -> Self {
        self.run_data = Box::new(run_data);
        self
    }
}

impl std::fmt::Display for SubAgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for SubAgentError {}

pub type SharedSubAgentRunner = Arc<crate::agent::StarAgentRunner>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::StarMessage;

    #[test]
    fn parent_context_is_empty_for_ordinary_agent_calls() {
        let request = SubAgentRequest::new("review this change");
        assert!(request.parent_messages.is_empty());
        assert!(request.parent_pending_context.is_empty());
    }

    #[test]
    fn forked_subtask_carries_structured_parent_messages() {
        let parent = vec![
            StarMessage::new("user", Some("investigate login".to_string())),
            StarMessage::new("assistant", Some("I found the auth module.".to_string())),
        ];
        let request = SubAgentRequest::new("write the regression test")
            .with_parent_context(parent.clone(), vec!["cargo test output".to_string()]);

        assert_eq!(request.parent_messages.len(), 2);
        assert_eq!(request.parent_messages[0].role, "user");
        assert_eq!(request.parent_messages[1].role, "assistant");
        assert_eq!(request.parent_pending_context, vec!["cargo test output"]);
    }

    #[test]
    fn user_facing_handoff_detail_uses_ui_command_not_model_tool_syntax() {
        let handoff = SubAgentHandoff {
            origin_task_id: Some("trace-1".into()),
            task_id: "trace-1".into(),
            attempt: 1,
            resumed_from: None,
            remaining_turn_budget: None,
            status: HandoffStatus::MaxTurns,
            reason: "Max turns reached".into(),
            partial_result: "Found one gap".into(),
            partial_result_full: None,
            evidence: Vec::new(),
            unfinished: "One subsystem remains".into(),
            next_step:
                r#"Continue with `Agent(resume="trace-1", prompt="<only the named missing gap>")`"#
                    .into(),
            turns_used: 8,
            max_rounds: 8,
            requests_used: 8,
            request_budget: Some(8),
            tool_use_count: 7,
            total_tokens: 1200,
            duration_ms: 1000,
            checkpoint_saved: true,
        };

        let detail = handoff.render_for_detail();
        assert!(detail.contains("`/subagent resume trace-1`"), "{detail}");
        assert!(!detail.contains("Agent(resume="), "{detail}");
        assert!(handoff.render_for_main().contains("Agent(resume="));
    }
}

use crate::agent::loop_engineering::StructuredError;

#[cfg(test)]
#[path = "tool_executor_auto_edit_tests.rs"]
mod auto_edit_tests;
#[path = "tool_executor_scoped_instructions.rs"]
mod scoped_instructions;
use crate::core::tools::ToolRegistry;
use crate::llm::client::StarClient;
use crate::types::{StarTool, StarToolCall, ToolResult};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

use crate::core::config::Config;
use crate::core::confirmation_bus::types::{
    Message, MessageBusType, ToolApprovalRecorded, ToolConfirmationRequest,
    ToolConfirmationResponse, ToolFinished, ToolPolicyRejection, ToolStarted,
};
use crate::core::confirmation_bus::MessageBus;
use crate::core::hooks::runner::HookPermissionDecision;
use crate::core::permissions::{PermissionHit, SessionPermissionManager};
use crate::core::policy::{FunctionCall, PolicyDecision};
use crate::core::state::CachedToolResult;
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

// 注：确认等待没有超时。等多久是用户的事，不是计时器的事——见
// `MessageBus::await_tool_decision`。
//
// 注：工具执行兜底时限不在本结构上持有（见 `with_watchdog`）。

/// 工具自己跑多久算卡死。
///
/// 这道兜底量的是"工具跑了多久"，**不是**"这次调用过了多久"。门禁等用户的时间
/// 算在 `pass_gate` 里、在这道兜底之外 —— 用户思考十分钟不该把工具判成卡死。
///
/// 默认值给得很宽（30 分钟）：工具大多自带更紧的时限（Shell 有
/// `STAR_SHELL_TIMEOUT` 和不活动超时），这里只接"内置工具集体失联"这种情况。
const DEFAULT_TOOL_WATCHDOG_SECS: u64 = 1800;

/// `Agent` 工具参数里携带「调用方深度」的键名。
///
/// 由执行器（`ToolExecutor::normalize_agent_args`）**覆盖写入** —— 模型
/// 自带的同名键一律无效。键名带下划线前缀表示它是内部字段，不在
/// `AgentTool` 的参数 schema 里。
pub(crate) const AGENT_PARENT_DEPTH_KEY: &str = "_parent_depth";

fn tool_watchdog() -> std::time::Duration {
    let secs = std::env::var("STAR_TOOL_WATCHDOG_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_TOOL_WATCHDOG_SECS);
    std::time::Duration::from_secs(secs)
}

/// 从 panic payload 里取出可读消息
///
/// `panic!("...")` 的 payload 是 `&str` 或 `String`（`format!` 参数化的那种）；
/// 切片越界这类由 std 抛的也是 `String`。其它类型只能给个占位。
fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "<non-string panic payload>".to_string())
}

/// 工具自己的逐次确认要不要跑。
///
/// # 为什么不是「已授权就跳过」
///
/// `requires_invocation_confirmation` 表示「这个工具**每次**都要问」
/// （`Edit` 在 `folder_trust` 打开时就是）—— 用户在弹窗里点「允许本会话」
/// 说的是「这个工具可以一直用」，但工具自己可能坚持每次都问
/// （未信任目录的编辑就是这种情况：路径级的顾虑不会因为一次授权而消失）。
///
/// # 但不能问两次
///
/// 门闸有**两道**：策略层（兜底 `AskUser` / 规则 / 授权）与工具层
/// （`should_confirm_execute`）。这两道问的是同一件事 —— 「这次调用要不要
/// 放行」。只有**一道**门：官方 issue #37518 里明确说，
/// VS Code 扩展多出来的那道「看 diff 再批准」是
/// *"an additional approval gate that runs **independently** of your allow
/// rules"*，并且指出 CLI 版本没有这个问题。
///
/// 我们这里曾经也有同样的毛病：工具层返回 `Some(details)` 时弹一张卡，
/// 策略层的兜底卡**不弹**（match 是互斥的），所以一次调用只弹一张 ——
/// 但那次调用会在**下一次**再来一遍，因为工具层的 `requires_invocation_
/// confirmation` 让「已授权」失效了。
///
/// 结果是日志里这种自相矛盾的序列：
/// ```text
/// Edit (source=tool, granted=false)   ← 第一次
/// Permission Granted: Allowing tool Edit for session
/// Edit (source=tool, granted=true)    ← 授权刚生效，又问一次
/// ```
///
/// 修法：工具层与策略层**共用同一张卡**。工具层有话说就用它的（信息更具体，
/// 比如「未信任目录」）；否则用策略层的。已经拿到授权（`approved`）时，
/// 工具层**不再**单独弹 —— 用户已经就这个工具表过态了，再问一遍是噪音。
fn should_run_invocation_confirmation(
    approved: bool,
    requires_invocation_confirmation: bool,
) -> bool {
    !approved || requires_invocation_confirmation
}

/// 门禁的结论。`Closed` 一定带着理由 —— 模型需要知道是被规则拒了、被用户拒了，
/// 还是这一轮被中断了，这三者的下一步完全不同。
enum Gate {
    Open,
    Closed(String),
    Rebuild(Value, GateHookState),
}

/// 参数改写只允许一次；重建后保留本调用的决策，但重新检查所有硬门禁。
#[derive(Clone, Copy, Default)]
struct GateHookState {
    request_ran: bool,
    decision: Option<HookPermissionDecision>,
}

impl GateHookState {
    fn merge(self, decision: Option<HookPermissionDecision>) -> Option<HookPermissionDecision> {
        use HookPermissionDecision::{Allow, Ask, Deny};
        match (self.decision, decision) {
            (Some(Deny), _) | (_, Some(Deny)) => Some(Deny),
            (Some(Ask), _) | (_, Some(Ask)) => Some(Ask),
            (Some(Allow), _) | (_, Some(Allow)) => Some(Allow),
            _ => None,
        }
    }
}

/// 与最终 gate 区分，Confirm 表示继续等待用户而不是默认放行。
enum PermissionHookGate {
    Allow,
    Confirm,
    Rebuild(Value, GateHookState),
}

struct InvocationCommandApproval<'a> {
    executor: &'a ToolExecutor,
    originating_tool_call_id: &'a str,
}

#[async_trait::async_trait]
impl crate::core::tools::tools::CommandApproval for InvocationCommandApproval<'_> {
    async fn approve_command(
        &self,
        command: &str,
        cwd: &std::path::Path,
        signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<crate::core::tools::tools::ApprovedCommand, String> {
        if !self.executor.subagent_tool_allowed("Bash") {
            return Err("Bash is not allowed for this agent".into());
        }
        if self
            .executor
            .config
            .agent_working_dir
            .as_ref()
            .is_some_and(|root| !cwd.starts_with(root))
        {
            return Err("Working directory escapes the isolated agent worktree".into());
        }
        let bus = self
            .executor
            .message_bus
            .as_ref()
            .ok_or("Skill command approval requires the confirmation bus")?;
        // Skill 本轮的通用 grant 不能为模板命令绕开 Plan。
        if bus.approval_mode().await == crate::core::policy::types::ApprovalMode::Plan {
            return Err("Skill commands are not allowed in Plan mode".into());
        }
        if signal.is_some_and(|signal| signal.is_cancelled()) {
            return Err("Skill command approval cancelled".into());
        }
        let tool = self
            .executor
            .tool_registry
            .get_tool("Bash")
            .ok_or("Skill command approval requires the Bash tool")?;
        let mut args = serde_json::json!({"command": command, "dir_path": cwd});
        let mut hook_state = GateHookState::default();
        let identity = tool.permission_cache_identity();
        loop {
            args = self
                .executor
                .normalize_tool_args("Bash", "Bash", args)
                .await;
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .ok_or("Approved command must contain a command string")?
                .to_owned();
            let cwd = match args.get("dir_path") {
                Some(Value::String(path)) => std::path::PathBuf::from(path),
                None | Some(Value::Null) => cwd.to_owned(),
                _ => return Err("Approved command dir_path must be a string".into()),
            };
            let cwd = if cwd.is_absolute() {
                cwd
            } else {
                self.executor.config.agent_working_dir().join(cwd)
            };
            let cwd = cwd.canonicalize().map_err(|error| error.to_string())?;
            if let Some(root) = &self.executor.config.agent_working_dir {
                let root = root.canonicalize().map_err(|error| error.to_string())?;
                if !cwd.starts_with(root) {
                    return Err("Working directory escapes the isolated agent worktree".into());
                }
            }
            args["dir_path"] = serde_json::json!(cwd);
            let invocation = tool
                .create_invocation(args.clone())
                .map_err(|error| error.to_string())?;
            match self
                .executor
                .pass_gate_with_hook_state(
                    GateInput {
                        tool_name: "Bash",
                        args: &args,
                        tool: tool.as_ref(),
                        invocation: invocation.as_ref(),
                        permission_identity: identity.as_deref(),
                        requires_invocation_confirmation: tool.requires_invocation_confirmation(),
                        originating_tool_call_id: self.originating_tool_call_id,
                        abort_signal: signal,
                    },
                    hook_state,
                )
                .await
            {
                Gate::Open => {
                    return Ok(crate::core::tools::tools::ApprovedCommand::new(
                        command, cwd,
                    ))
                }
                Gate::Closed(reason) => return Err(reason),
                Gate::Rebuild(input, state) => {
                    args = input;
                    hook_state = state;
                }
            }
        }
    }
}

/// [`ToolExecutor::pass_gate`] 的入参。参数多到不适合逐个传递，
/// 但它们全是这次调用的既有事实，不该重新计算。
struct GateInput<'a> {
    tool_name: &'a str,
    args: &'a Value,
    tool: &'a dyn crate::core::tools::tools::BaseDeclarativeTool,
    invocation: &'a dyn crate::core::tools::tools::ToolInvocation,
    permission_identity: Option<&'a str>,
    requires_invocation_confirmation: bool,
    /// 模型侧的 `tool_call.id`，UI 靠它把确认卡和工具结果对上。
    originating_tool_call_id: &'a str,
    abort_signal: Option<&'a tokio_util::sync::CancellationToken>,
}

/// 「这次为什么要问」的一行人话 —— 从 `pass_gate` 的卡片来源翻译成用户视角。
///
/// 在确认卡上渲染出来。没有它，`ask` 规则命中、敏感文件门闸、兜底保守询问
/// 三种弹框长得一样；「有时候要同意有时候不用」的困惑一半来自这里 —— 用户
/// 分不清这次拦截来自哪一层。工具自带的卡（`tool`）已有自己的解释，返回
/// `None` 不重复。
fn build_prompt_reason(
    card_source: &str,
    policy_ask: bool,
    sensitive_hit: Option<&str>,
) -> Option<String> {
    if let Some(hit) = sensitive_hit {
        if crate::agent::sensitive_paths::hit_is_dynamic(hit) {
            return Some(crate::core::i18n::t1("ui.confirm.reason.dynamic"));
        }
        return Some(crate::core::i18n::t1("ui.confirm.reason.sensitive").replace("{hit}", hit));
    }
    match card_source {
        "ask_rule" => {
            Some("Your permission settings say `ask` for this tool — asked every time".to_string())
        }
        "fallback_default" if policy_ask => Some(
            "No allow rule covers this tool — asking per the conservative fallback".to_string(),
        ),
        _ => None,
    }
}

/// `ask` 规则命中、但工具自身没有确认要求时补出来的确认卡片。
///
/// 用户在 settings.json 里写 `ask` 就是想要一次"我看看再决定"的机会，
/// 工具层返回 `Ok(None)` 只是说它没有额外顾虑，不能把这个机会吞掉。
fn policy_confirmation_details(
    tool_name: &str,
    args: &serde_json::Value,
) -> crate::core::tools::tools::ToolCallConfirmationDetails {
    crate::core::tools::tools::ToolCallConfirmationDetails {
        confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
        title: format!("Permission required: {}", tool_name),
        prompt: format!(
            "`{}` matches an `ask` rule in your permission settings.{}",
            tool_name,
            confirmation_summary(tool_name, args)
        ),
        on_confirm: std::sync::Arc::new(|_, _feedback| {}),
    }
}

/// 确认卡片里附带的命令或路径摘要。
fn confirmation_summary(tool_name: &str, args: &serde_json::Value) -> String {
    if tool_name.eq_ignore_ascii_case("MultiEdit") {
        let paths = crate::core::tools::multi_edit::multi_edit_target_paths(args);
        if paths.is_empty() {
            return String::new();
        }
        return format!("\n\n{}", paths.join("\n"));
    }
    args.get("command")
        .and_then(|v| v.as_str())
        .or_else(|| args.get("file_path").and_then(|v| v.as_str()))
        .map(|v| format!("\n\n{}", v))
        .unwrap_or_default()
}

/// 消息授权需要完整收件人和正文；不能只给一张泛用的工具名卡片。
fn message_confirmation_details(
    tool_name: &str,
    args: &serde_json::Value,
    mut details: crate::core::tools::tools::ToolCallConfirmationDetails,
) -> crate::core::tools::tools::ToolCallConfirmationDetails {
    if !tool_name.eq_ignore_ascii_case("SendMessage") {
        return details;
    }
    let target = if args.get("message_type").and_then(|v| v.as_str()) == Some("broadcast") {
        "*"
    } else {
        args.get("target_agent")
            .and_then(|v| v.as_str())
            .unwrap_or("<missing>")
    };
    let summary = args
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("<missing>");
    let message = args
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("<missing>");
    details.prompt = format!(
        "{}\nTo: {}\nSummary: {}\nMessage:\n{}",
        details.prompt, target, summary, message
    );
    details
}

/// 没有命中任何规则、只是兜底 `AskUser` 时的确认卡片。
///
/// 与 `policy_confirmation_details` 的区别只在文案：这里**没有** ask 规则命中，
/// 说"matches an `ask` rule in your permission settings"是凭空捏造的 —— 用户会去
/// settings 里找一条根本不存在的规则。兜底弹框是保守行为，不是用户配置的结果。
fn auto_confirmation_details(
    tool_name: &str,
    args: &serde_json::Value,
) -> crate::core::tools::tools::ToolCallConfirmationDetails {
    let mut details = default_confirmation_details(tool_name, args);
    details.prompt = format!(
        "{}{}",
        crate::core::i18n::t1("ui.confirm.auto_fallback"),
        confirmation_summary(tool_name, args)
    );
    details
}

fn default_confirmation_details(
    tool_name: &str,
    args: &serde_json::Value,
) -> crate::core::tools::tools::ToolCallConfirmationDetails {
    crate::core::tools::tools::ToolCallConfirmationDetails {
        confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
        title: format!("Permission required: {}", tool_name),
        prompt: format!(
            "`{}` needs approval before it can run. No allow rule covers it yet.{}",
            tool_name,
            confirmation_summary(tool_name, args)
        ),
        on_confirm: std::sync::Arc::new(|_, _feedback| {}),
    }
}

/// 敏感文件门闸命中的确认卡片。
///
/// 与 policy/default 卡片的区别在失效范围：这是**每次都问**的门（会话/
/// 持久授权不落库），文案里明说，避免用户以为点一次「总是允许」就永远
/// 安静了。`hit` 是命中类别（`.env`、`*.pem`、SSH 私钥…）。
fn sensitive_confirmation_details(
    tool_name: &str,
    args: &serde_json::Value,
    hit: &str,
) -> crate::core::tools::tools::ToolCallConfirmationDetails {
    let (title, prompt) = if crate::agent::sensitive_paths::hit_is_dynamic(hit) {
        (
            crate::core::i18n::t1("ui.confirm.title.dynamic").replace("{tool}", tool_name),
            crate::core::i18n::t1("ui.confirm.prompt.dynamic")
                .replace("{tool}", tool_name)
                .replace("{hit}", hit)
                + &confirmation_summary(tool_name, args),
        )
    } else {
        (
            crate::core::i18n::t1("ui.confirm.title.sensitive").replace("{tool}", tool_name),
            crate::core::i18n::t1("ui.confirm.prompt.sensitive")
                .replace("{tool}", tool_name)
                .replace("{hit}", hit)
                + &confirmation_summary(tool_name, args),
        )
    };
    crate::core::tools::tools::ToolCallConfirmationDetails {
        confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
        title,
        prompt,
        on_confirm: std::sync::Arc::new(|_, _feedback| {}),
    }
}

pub struct ToolExecutor {
    tool_registry: Arc<ToolRegistry>,
    config: Arc<Config>,
    /// LLM 客户端 —— 给检索类工具做**查询归一**用。
    ///
    /// 为什么需要它：`CodebaseSearch` 是**词法**引擎，索引里全是英文标识符。
    /// 调用方（模型或自动触发）传进来的中文需求（"缺点"）一个 token 都命中不了。
    /// 以前改写只在**自动触发**那条路径上做（`agent_tool_process.rs`），
    /// 模型自己发起的调用完全绕过它 —— 于是界面上出现
    /// `CodebaseSearch(缺点)` 这种必然零命中的调用。
    ///
    /// 归一放在**工具入口**（`normalize_tool_args`）而不是调用方，才是对的：
    /// 对标 Augment Code 的 `codebase-retrieval`（参数是自然语言
    /// `information_request`，翻译由检索器内部做）与 Windsurf FastContext
    /// （`query` 就是自然语言描述，由后端模型自己决定搜什么）。
    client: StarClient,
    /// 查询归一结果缓存（`原 query` → `代码侧检索词`）。
    ///
    /// 为什么需要：冷启动补跑会用**同一个** query 再搜一次（不然两次搜的
    /// 不是同一件事）。归一如果每次都重新问模型，两次可能得到不同的词，
    /// 补跑就白跑了。缓存让同一个 query 在同一轮里只翻译一次。
    ///
    /// 生命周期跟着 executor 走 —— `Agent::run_stream` 每条用户消息重建
    /// executor，跨轮不复用（不同轮的上下文可能给出更好的译法）。
    query_rewrite_cache: RwLock<std::collections::HashMap<String, String>>,
    message_bus: Option<Arc<MessageBus>>,
    confirmation_budget:
        Option<Arc<crate::core::confirmation_bus::confirmation_budget::ConfirmationBudget>>,
    read_only_tool_cache_enabled: bool,
    scoped_instructions: std::sync::Mutex<scoped_instructions::ScopedInstructionState>,
    cached_tool_definitions: RwLock<Option<(u64, Vec<StarTool>)>>,
    permission_manager: Arc<SessionPermissionManager>,
    agent_parent_context: RwLock<Arc<Vec<crate::types::StarMessage>>>,
    agent_parent_client: RwLock<StarClient>,
    agent_parent_thinking_effort: RwLock<crate::types::ThinkingEffort>,
}

impl ToolExecutor {
    /// Cache TTL in milliseconds (5 minutes)
    const CACHE_TTL_MS: u128 = 300_000;
    /// Maximum number of cached entries before eviction
    const MAX_CACHE_ENTRIES: usize = 200;

    pub fn new(
        client: StarClient,
        tool_registry: Arc<ToolRegistry>,
        message_bus: Option<Arc<MessageBus>>,
        config: Arc<Config>,
    ) -> Self {
        let grants_path = config.storage().project_permission_grants_path();
        // 有运行时共享状态时复用它：`Agent::run_stream` 每条消息都会重建
        // `ToolExecutor`，会话级授予不能跟着 executor 一起重建。
        let permission_manager = match config.runtime_global_state() {
            Some(global_state) => global_state.session_permission_manager(grants_path),
            None => Arc::new(SessionPermissionManager::with_persistence(grants_path)),
        };

        Self {
            agent_parent_client: RwLock::new(client.clone()),
            client,
            tool_registry,
            config,
            message_bus,
            confirmation_budget: None,
            read_only_tool_cache_enabled: true,
            scoped_instructions: std::sync::Mutex::new(Default::default()),
            cached_tool_definitions: RwLock::new(None),
            permission_manager,
            query_rewrite_cache: RwLock::new(std::collections::HashMap::new()),
            agent_parent_context: RwLock::new(Arc::new(Vec::new())),
            agent_parent_thinking_effort: RwLock::new(crate::types::ThinkingEffort::default()),
        }
    }

    /// 动态编排观察确认等待；不改变调用者身份、审批或普通工具 watchdog。
    pub(crate) fn set_confirmation_budget(
        &mut self,
        budget: Arc<crate::core::confirmation_bus::confirmation_budget::ConfirmationBudget>,
    ) {
        self.confirmation_budget = Some(budget);
    }

    /// 动态普通工具不得命中或写入跨执行调用缓存。
    pub(crate) fn disable_read_only_tool_cache(&mut self) {
        self.read_only_tool_cache_enabled = false;
    }

    /// 每个执行器只存自己的历史快照；当前仍未完成的工具批次不进入 fork。
    pub(crate) fn set_agent_parent_context(&self, messages: &[crate::types::StarMessage]) {
        let end = messages
            .last()
            .filter(|m| {
                m.role == "assistant" && m.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
            })
            .map_or(messages.len(), |_| messages.len().saturating_sub(1));
        if let Ok(mut context) = self.agent_parent_context.write() {
            *context = Arc::new(messages[..end].to_vec());
        }
    }

    pub(crate) fn set_agent_parent_client(&self, client: &StarClient) {
        if let Ok(mut snapshot) = self.agent_parent_client.write() {
            *snapshot = client.clone();
        }
    }

    pub(crate) fn set_agent_parent_thinking_effort(&self, effort: crate::types::ThinkingEffort) {
        if let Ok(mut snapshot) = self.agent_parent_thinking_effort.write() {
            *snapshot = effort;
        }
    }

    fn attach_agent_parent_context(
        &self,
        invocation: &mut dyn crate::core::tools::tools::ToolInvocation,
    ) {
        if let Ok(context) = self.agent_parent_context.read() {
            invocation.set_agent_parent_context(context.clone());
        }
        if let Ok(client) = self.agent_parent_client.read() {
            invocation.set_agent_parent_client(&client);
        }
        if let Ok(effort) = self.agent_parent_thinking_effort.read() {
            invocation.set_agent_parent_thinking_effort(effort.clone());
        }
        invocation.set_agent_parent_config(&self.config);
    }

    /// 子代理的显式工具集合必须在 schema 与执行入口使用相同判据。
    fn subagent_tool_allowed(&self, name: &str) -> bool {
        self.config.recursion_depth == 0
            || (!self
                .config
                .exclude_tools()
                .is_some_and(|tools| tools.iter().any(|tool| tool.eq_ignore_ascii_case(name)))
                && self
                    .config
                    .core_tools()
                    .is_none_or(|tools| tools.iter().any(|tool| tool.eq_ignore_ascii_case(name))))
    }

    pub fn get_tool_definitions(&self) -> Vec<StarTool> {
        let generation = self.tool_registry.generation();
        if let Ok(cache) = self.cached_tool_definitions.read() {
            if let Some((cached_generation, tools)) = cache.as_ref() {
                if *cached_generation == generation {
                    return tools.clone();
                }
            }
        }

        let mut tools = Vec::new();
        let hide_skill = self.config.recursion_depth > 0;

        // Add tools from registry
        for f in self.tool_registry.get_function_declarations() {
            // Tool description single source of truth: tool-description-*.md
            // (external dir → embedded). Falls back to the tool's default
            // description when no .md file is registered for it.
            let description =
                crate::core::prompts::tool_descriptions::resolve_tool_description(&f.name)
                    .unwrap_or_else(|| f.description.clone());
            tools.push(StarTool {
                tool_type: "function".to_string(),
                function: crate::types::StarToolFunction {
                    name: f.name,
                    description,
                    parameters: crate::types::StarToolParameters {
                        param_type: "object".to_string(),
                        properties: f
                            .parameters
                            .get("properties")
                            .cloned()
                            .unwrap_or(serde_json::json!({}))
                            .as_object()
                            .cloned()
                            .unwrap_or_default()
                            .into_iter()
                            .collect(),
                        required: f
                            .parameters
                            .get("required")
                            .cloned()
                            .unwrap_or(serde_json::json!([]))
                            .as_array()
                            .cloned()
                            .unwrap_or_default()
                            .iter()
                            .map(|v| v.as_str().unwrap_or_default().to_string())
                            .collect(),
                    },
                },
            });
        }

        if hide_skill {
            tools.retain(|t| t.function.name != "Skill");
        }

        // MCP management tools are injected here so the agent can always orchestrate MCP safely.
        tools.extend(mcp_management_tools());
        // 子代理共享注册表；注册时的白名单不足以隔离父级已注册的工具。
        tools.retain(|tool| self.subagent_tool_allowed(&tool.function.name));

        let compacted = tools
            .into_iter()
            .map(compact_tool_definition)
            .collect::<Vec<_>>();

        if let Ok(mut cache) = self.cached_tool_definitions.write() {
            *cache = Some((generation, compacted.clone()));
        }

        compacted
    }

    /// 执行一个工具调用。
    ///
    /// # 为什么套一层 `catch_unwind`
    ///
    /// 工具是在 agent worker 那个 tokio 任务里**直接** await 的（`execute_batch` 用
    /// `join_all`，没有 per-tool spawn）。于是任何一个工具 panic，展开的是 worker 自己：
    /// UI→Agent 通道从此静默失效，用户看到的是"消息发出去了，没有任何反应"，而且没有
    /// 任何错误提示。
    ///
    /// 已知触发过这条路径的：`WebSearch` 按字节切中文网页正文（`&content[..2000]` 落在
    /// 汉字中间）。那些切片已经逐一改成按字符，但工具还会继续加，第三方 crate 也会自己
    /// panic（`readability-rust` 就是现成的例子），所以这里留一道兜底 —— panic 变成一条
    /// 普通的工具错误：模型看得到、能换个做法，worker 活着。
    ///
    /// panic hook 仍会先跑一遍，但 `ui::app::runtime` 的 hook 只在渲染线程上拆终端，
    /// 后台线程的 panic 只落日志，不会花屏。
    pub async fn execute(
        &self,
        tool_call: &StarToolCall,
        update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
        abort_signal: Option<tokio_util::sync::CancellationToken>,
    ) -> ToolResult {
        self.execute_with_origin(&mut tool_call.clone(), update_output, abort_signal, false)
            .await
    }

    pub(super) async fn execute_audited(
        &self,
        tool_call: &mut StarToolCall,
        update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
        abort_signal: Option<tokio_util::sync::CancellationToken>,
    ) -> ToolResult {
        self.execute_with_origin(tool_call, update_output, abort_signal, false)
            .await
    }

    pub(super) fn stop_sequence_on_failure() -> bool {
        Self::is_sequence_execution() && Self::sequence_abort_on_failure()
    }

    /// 仅本地用户技能入口可设置来源；门禁和预审批仍走普通执行链。
    pub(super) async fn execute_user_skill_audited(
        &self,
        tool_call: &mut StarToolCall,
        abort_signal: Option<tokio_util::sync::CancellationToken>,
    ) -> ToolResult {
        if tool_call.function.name != "Skill" {
            return Self::error_result(
                crate::core::i18n::t1("tool.skill.invalid_user_entry").into(),
            );
        }
        self.execute_with_origin(tool_call, None, abort_signal, true)
            .await
    }

    /// 调用方持有本次调用副本，重建后的参数随结果一起交回审计和进度事件。
    async fn execute_with_origin(
        &self,
        tool_call: &mut StarToolCall,
        update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
        abort_signal: Option<tokio_util::sync::CancellationToken>,
        user_invoked: bool,
    ) -> ToolResult {
        // 一次逻辑调用只有一对总线事件，包含缓存命中、重建、提前返回与 panic。
        let name = Self::canonical_tool_name(&tool_call.function.name);
        if let Some(bus) = &self.message_bus {
            let _ = bus
                .publish(Message::ToolStarted(ToolStarted {
                    message_type: MessageBusType::ToolStarted,
                    tool_call_id: tool_call.id.clone(),
                    tool_name: name.clone(),
                }))
                .await;
        }
        let guarded = std::panic::AssertUnwindSafe(self.execute_inner(
            tool_call,
            update_output,
            abort_signal,
            user_invoked,
        ));

        let result = match futures::FutureExt::catch_unwind(guarded).await {
            Ok(result) => {
                if result.success {
                    self.mark_edited_file_dirty(tool_call);
                }
                result
            }
            Err(payload) => {
                let detail = panic_payload_message(payload.as_ref());
                let tool_name = tool_call.function.name.as_str();

                crate::utils::logging::append_debug_log_line(&format!(
                    "[ToolExecutor] tool '{}' panicked ({}) — surfaced as a tool error instead of \
                     unwinding the agent worker",
                    tool_name, detail
                ));

                ToolResult {
                    success: false,
                    output: Some(format!(
                        "Tool `{}` crashed while running ({}). This is a defect in the tool itself, \
                         not in the request. The session is unaffected — try a different approach \
                         or a different tool.",
                        tool_name, detail
                    )),
                    error: Some(format!("tool panicked: {}", detail)),
                    data: None,
                    llm_content: None,
                }
            }
        };
        if let Some(bus) = &self.message_bus {
            let _ = bus
                .publish(Message::ToolFinished(ToolFinished {
                    message_type: MessageBusType::ToolFinished,
                    tool_call_id: tool_call.id.clone(),
                    tool_name: name,
                    success: result.success,
                }))
                .await;
        }
        result
    }

    /// 编辑类工具成功执行后，把目标文件标记为脏 —— 后台索引协调器
    /// （`context::watcher`）会在防抖窗口后做增量重建，语义搜索保持新鲜。
    fn mark_edited_file_dirty(&self, tool_call: &StarToolCall) {
        // 走统一归一：覆盖 Edit/multi_edit/smart_edit/Write/NotebookEdit 及其别名
        if !crate::core::tools::constants::is_edit_tool_name(&tool_call.function.name) {
            return;
        }
        let Ok(args) = serde_json::from_str::<serde_json::Value>(&tool_call.function.arguments)
        else {
            return;
        };
        let mut paths = Vec::new();
        for field in ["file_path", "notebook_path", "path"] {
            if let Some(path) = args.get(field).and_then(|value| value.as_str()) {
                paths.push(path.to_string());
            }
        }
        if let Some(edits) = args.get("edits").and_then(|value| value.as_array()) {
            paths.extend(
                edits
                    .iter()
                    .filter_map(|edit| edit.get("file_path").and_then(|value| value.as_str()))
                    .map(str::to_string),
            );
        }
        if !paths.is_empty() {
            let root = self.config.agent_working_dir();
            if let Err(error) = crate::core::context::watcher::mark_files_dirty(root, paths) {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[Context] edit invalidation failed: {error}"
                ));
            }
        }
    }

    /// 给工具的执行加一道兜底时限，超时后转成一条普通的工具错误。
    ///
    /// 必须由调用方自己收窄作用域：这道计时器只该套在 `invocation.execute(...)`
    /// 上。套在更外层（比如整个 `execute_batch`）就会把用户思考的时间也算成
    /// 工具的执行时间，于是用户离开一会儿回来，看到的是一句"执行超时"，
    /// 真正的原因 —— 没人点同意 —— 被彻底吞掉。
    async fn with_watchdog<F>(
        tool_name: &str,
        managed_budget: bool,
        exec: F,
    ) -> Result<crate::core::tools::tools::ToolResult, Box<dyn std::error::Error>>
    where
        F: std::future::Future<
            Output = Result<crate::core::tools::tools::ToolResult, Box<dyn std::error::Error>>,
        >,
    {
        if managed_budget {
            return exec.await;
        }
        let limit = tool_watchdog();
        match tokio::time::timeout(limit, exec).await {
            Ok(result) => result,
            Err(_) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "⏱ Tool {} exceeded the {}s watchdog",
                    tool_name,
                    limit.as_secs()
                ));
                Err(format!(
                    "Tool `{}` did not finish within {}s and was stopped. This is a defect or an \
                     unreasonably long-running tool, not a permission decision — narrow the work \
                     and try again.",
                    tool_name,
                    limit.as_secs()
                )
                .into())
            }
        }
    }

    /// 同一授权身份先完成决策和授权写入，后续调用再读缓存；锁不覆盖工具执行。
    /// 等锁与等用户确认一样没有超时，但必须响应当前回合的中断。
    async fn lock_approval(
        &self,
        tool_name: &str,
        identity: Option<&str>,
        abort_signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, crate::core::confirmation_bus::DecisionWaitError>
    {
        let lock = self.permission_manager.approval_lock(tool_name, identity);
        let Some(token) = abort_signal else {
            return Ok(lock.lock_owned().await);
        };
        tokio::select! {
            biased;
            _ = token.cancelled() => Err(crate::core::confirmation_bus::DecisionWaitError::Aborted),
            guard = lock.lock_owned() => Ok(guard),
        }
    }

    /// PermissionRequest 的授权只对当前调用生效，不落库。参数变化必须交还
    /// 执行入口重建 invocation/缓存键，再跑完整门禁，且不重复触发该事件。
    async fn permission_request_hook(
        &self,
        tool_name: &str,
        args: &Value,
        tool_call_id: &str,
        source: &str,
        must_confirm: bool,
        state: GateHookState,
        hook_permission: Option<HookPermissionDecision>,
    ) -> Result<PermissionHookGate, String> {
        if state.request_ran {
            return Ok(PermissionHookGate::Confirm);
        }
        let outcome = crate::agent::hooks::run_permission_request_hook_scoped(
            &self.config,
            &StarToolCall {
                id: tool_call_id.to_owned(),
                call_type: "function".into(),
                function: crate::types::StarToolCallFunction {
                    name: tool_name.to_owned(),
                    arguments: args.to_string(),
                },
            },
            source,
        )
        .await?;
        if outcome.permission_decision == Some(HookPermissionDecision::Deny) {
            return Err("Tool execution denied by PermissionRequest hook.".into());
        }
        if outcome
            .updated_input
            .as_ref()
            .is_some_and(|updated| updated != args)
        {
            return Ok(PermissionHookGate::Rebuild(
                outcome.updated_input.expect("checked updated input"),
                GateHookState {
                    request_ran: true,
                    decision: GateHookState {
                        decision: hook_permission
                            .filter(|value| *value != HookPermissionDecision::Allow),
                        ..state
                    }
                    .merge(outcome.permission_decision),
                },
            ));
        }
        Ok(
            if outcome.permission_decision == Some(HookPermissionDecision::Allow) && !must_confirm {
                PermissionHookGate::Allow
            } else {
                PermissionHookGate::Confirm
            },
        )
    }

    /// PreToolUse 决策只属于当前调用；消费后不能影响另一个工具或嵌套调用。
    fn take_hook_permission(&self, tool_call_id: &str) -> Option<HookPermissionDecision> {
        self.config.hook_once_ledger.take_permission(tool_call_id)
    }

    /// 注册表外工具的门禁：策略检查、用户确认及授权写入。
    /// 没有工具实体可做逐次检查；会话/持久授权按完整工具名隔离。
    /// 确认等待没有超时，只有批准、拒绝或中断等明确结局。
    #[cfg(test)]
    async fn pass_gate_registryless(
        &self,
        tool_name: &str,
        args: &Value,
        originating_tool_call_id: &str,
        abort_signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> Gate {
        self.pass_gate_registryless_with_hook_state(
            tool_name,
            args,
            originating_tool_call_id,
            abort_signal,
            GateHookState {
                decision: self.take_hook_permission(originating_tool_call_id),
                ..Default::default()
            },
        )
        .await
    }

    async fn pass_gate_registryless_with_hook_state(
        &self,
        tool_name: &str,
        args: &Value,
        originating_tool_call_id: &str,
        abort_signal: Option<&tokio_util::sync::CancellationToken>,
        hook_state: GateHookState,
    ) -> Gate {
        let hook_permission = hook_state.decision;
        if hook_permission == Some(HookPermissionDecision::Deny) {
            return Gate::Closed("Tool execution denied by PreToolUse hook.".into());
        }
        let policy_error = crate::core::hooks::policy::resolve_hooks_gate(
            &self
                .config
                .session_hook_root()
                .unwrap_or_else(|_| self.config.target_dir.clone()),
        )
        .err();
        // 只读硬编码名单命中 → 策略免问。`read_only: Some(true/false)` 告知
        // 策略引擎这个工具的性质（`is_tool_read_only` 对不认识的名字兜底 false。
        let read_only = Self::is_tool_read_only_static(tool_name);

        let Some(bus) = self.message_bus.clone() else {
            // 没有策略引擎可确认显式 deny 时，坏门禁配置仍必须 fail-closed，
            // 不能因为缺少总线就退回 Open。
            if let Some(error) = policy_error {
                return Gate::Closed(error.diagnostic());
            }
            return if hook_permission == Some(HookPermissionDecision::Ask) {
                Gate::Closed(
                    "PreToolUse hook requires confirmation, but no confirmation bus is available."
                        .into(),
                )
            } else {
                Gate::Open
            };
        };

        let _approval_guard = match self.lock_approval(tool_name, None, abort_signal).await {
            Ok(guard) => guard,
            Err(error) => return Gate::Closed(error.to_string()),
        };
        let mut requires_prompt = false;
        let mut policy_requires_confirmation = false;
        let mut approved = false;

        let permission_hit = self
            .permission_manager
            .check_allowed_with_identity(tool_name, args, None);
        let check = bus
            .check_tool_policy_with_permission_for(
                &FunctionCall {
                    name: tool_name.to_string(),
                    args: Some(args.clone()),
                    read_only: Some(read_only),
                },
                None,
                self.config.agent_identity.as_deref(),
                permission_hit,
                self.config.agent_working_dir(),
            )
            .await;

        let auto_ask_reason = check.ask_reason;
        match check.decision {
            PolicyDecision::Deny | PolicyDecision::DenyWithReason(_) => {
                let reason = match check.decision {
                    PolicyDecision::DenyWithReason(r) => r,
                    _ => "denied by policy".to_string(),
                };
                Self::publish_policy_rejection(&bus, tool_name, args).await;
                crate::agent::hooks::run_permission_denied_hook_scoped(
                    &self.config,
                    &crate::types::StarToolCall {
                        id: originating_tool_call_id.to_string(),
                        call_type: "function".to_string(),
                        function: crate::types::StarToolCallFunction {
                            name: tool_name.to_string(),
                            arguments: args.to_string(),
                        },
                    },
                    &reason,
                )
                .await;
                return Gate::Closed(format!("Tool execution denied: {}", reason));
            }
            PolicyDecision::Allow => {
                if let Some(error) = policy_error {
                    return Gate::Closed(error.diagnostic());
                }
                approved = true;
            }
            PolicyDecision::AskUser => {
                if let Some(error) = policy_error {
                    return Gate::Closed(error.diagnostic());
                }
                requires_prompt = true;
                policy_requires_confirmation = check.explicit_rule;
            }
        }

        // 授权已交由统一策略入口消费，不能再用兜底 AskUser 阻止读回。
        if approved && permission_hit != PermissionHit::None {
            crate::utils::logging::append_debug_log_line(&format!(
                "Permission: Allowing {tool_name} without prompt (registryless grant)"
            ));
        }

        match hook_permission {
            Some(HookPermissionDecision::Allow) if !policy_requires_confirmation => approved = true,
            Some(HookPermissionDecision::Ask) => {
                approved = false;
                requires_prompt = true;
            }
            _ => {}
        }
        if approved {
            return Gate::Open;
        }

        if !requires_prompt {
            return Gate::Open;
        }

        let card_source = if policy_requires_confirmation {
            "ask_rule"
        } else {
            "fallback_default"
        };
        let details = message_confirmation_details(
            tool_name,
            args,
            if policy_requires_confirmation {
                policy_confirmation_details(tool_name, args)
            } else if auto_ask_reason.is_some() {
                auto_confirmation_details(tool_name, args)
            } else {
                default_confirmation_details(tool_name, args)
            },
        );
        crate::utils::logging::append_debug_log_line(&format!(
            "Asking for approval: {} (source={}, registryless)",
            tool_name, card_source
        ));

        match self
            .permission_request_hook(
                tool_name,
                args,
                originating_tool_call_id,
                card_source,
                policy_requires_confirmation
                    || hook_permission == Some(HookPermissionDecision::Ask),
                hook_state,
                hook_permission,
            )
            .await
        {
            Ok(PermissionHookGate::Allow) => return Gate::Open,
            Ok(PermissionHookGate::Confirm) => {}
            Ok(PermissionHookGate::Rebuild(input, state)) => return Gate::Rebuild(input, state),
            Err(reason) => return Gate::Closed(reason),
        }

        let request = ToolConfirmationRequest {
            message_type: MessageBusType::ToolConfirmationRequest,
            tool_call: FunctionCall {
                name: tool_name.to_string(),
                args: Some(args.clone()),
                read_only: Some(read_only),
            },
            policy_identity: self.config.agent_identity.clone(),
            correlation_id: String::new(),
            server_name: None,
            title: Some(details.title),
            prompt: Some(details.prompt),
            presentation: self.confirmation_presentation(
                tool_name,
                args,
                card_source,
                auto_ask_reason.is_some(),
                None,
                policy_requires_confirmation,
                None,
            ),
            reason: auto_ask_reason
                .map(|reason| {
                    crate::core::i18n::t1("ui.confirm.auto_reason").replace("{reason}", &reason)
                })
                .or_else(|| build_prompt_reason(card_source, requires_prompt, None)),
            originating_tool_call_id: Some(originating_tool_call_id.to_string()),
        };

        let on_confirm = details.on_confirm.clone();
        let response = match bus
            .await_tool_decision_with_budget(
                request,
                abort_signal,
                self.confirmation_budget.as_ref(),
            )
            .await
        {
            Ok(response) => response,
            Err(e) => return Gate::Closed(e.to_string()),
        };

        if !response.confirmed {
            crate::utils::logging::append_debug_log_line(&format!(
                "Approval declined for {} (registryless gate)",
                tool_name
            ));
            return Gate::Closed(format!(
                "The user declined to run `{}`. Do not retry the same call — say what you wanted \
                 to do, or ask the user how to proceed.",
                tool_name
            ));
        }

        // 授权落库：没有工具实体，`normalize_confirmation_outcome` 没东西可归一，
        // outcome 原样生效。敏感文件门闸不存在，`sensitive_gated` 恒 false。
        let requested_outcome = response
            .outcome
            .clone()
            .unwrap_or(crate::types::ToolConfirmationOutcome::ProceedOnce);
        on_confirm(requested_outcome.clone(), response.feedback.clone());
        let persist_result = match requested_outcome {
            crate::types::ToolConfirmationOutcome::AllowSession => {
                self.permission_manager
                    .allow_tool_session_with_identity(tool_name, None);
                None
            }
            crate::types::ToolConfirmationOutcome::ProceedAlways => {
                self.permission_manager
                    .allow_action_with_identity(tool_name, args, None);
                None
            }
            crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave => Some(
                self.permission_manager
                    .allow_tool_persisted_with_identity(tool_name, None),
            ),
            _ => None,
        };
        if let Some(result) = persist_result {
            Self::publish_approval_recorded(
                &bus,
                &response.correlation_id,
                Some(originating_tool_call_id.to_string()),
                result,
            )
            .await;
        }
        Gate::Open
    }

    /// 声明为只读、但每次调用都必须真正执行的工具：不得进入只读结果缓存。
    ///
    /// 只读缓存假定「相同参数必然得到相同结果」。下面这些工具为权限与并行
    /// 分组的需要声明了只读，但调用本身有副作用，缓存会把第一次的回执当成
    /// 之后每次调用的结果：
    /// - `Agent`：启动子代理。缓存会让相同的再次调用不再派发，直接返回旧的
    ///   agent_id，主代理随后永远等不到新子代理的通知。
    /// - `CronCreate` / `CronDelete`：创建、删除定时任务。
    /// - `Wait`：真正等待一段时间；缓存会让第二次调用立刻返回。
    /// - `GitPrSubscribe`：写订阅文件并调用 `gh`。
    ///
    /// 这里只影响缓存，不改变权限判断和并行分组（那两处仍按 `is_read_only` 走）。
    fn is_side_effecting_read_only_tool(name: &str) -> bool {
        matches!(
            Self::canonical_tool_name(name).as_str(),
            "Agent" | "CronCreate" | "CronDelete" | "Wait" | "GitPrSubscribe"
        )
    }

    /// registry 之外的只读判定（不持有 ToolExecutor 引用的静态版本）。
    fn is_tool_read_only_static(name: &str) -> bool {
        let canonical = Self::canonical_tool_name(name);
        let name = canonical.as_str();
        matches!(
            name,
            "McpListServers"
                | "McpListTools"
                | "McpToolInfo"
                | "McpSearchTools"
                | "McpListResources"
                | "McpReadResource"
                | "McpListPrompts"
                | "McpGetPrompt"
                | "McpRefresh"
        )
    }

    /// 门禁原路径：registry 里的工具走这里（有工具实体可问
    /// `should_confirm_execute` / 能落 permissions identity）。
    #[cfg(test)]
    async fn pass_gate(&self, input: GateInput<'_>) -> Gate {
        let decision = self.take_hook_permission(input.originating_tool_call_id);
        self.pass_gate_with_hook_state(
            input,
            GateHookState {
                decision,
                ..Default::default()
            },
        )
        .await
    }

    /// fail-closed 诊断前先查询显式权限拒绝：显式 `deny` 始终高于放行和诊断，
    /// 但损坏的策略仍必须挡住原本会被允许的动作。
    async fn fail_closed_diagnostic_or_deny(
        &self,
        tool_name: &str,
        args: &Value,
        diagnostic: String,
    ) -> String {
        if let Some(bus) = &self.message_bus {
            let check = bus
                .check_tool_policy_with_context_for(
                    &FunctionCall {
                        name: tool_name.to_string(),
                        args: Some(args.clone()),
                        read_only: None,
                    },
                    None,
                    self.config.agent_identity.as_deref(),
                    PermissionHit::None,
                    self.config.agent_working_dir(),
                    None,
                )
                .await;
            match check.decision {
                PolicyDecision::Deny => {
                    Self::publish_policy_rejection(bus, tool_name, args).await;
                    return "Tool execution denied by policy.".to_string();
                }
                PolicyDecision::DenyWithReason(reason) => {
                    Self::publish_policy_rejection(bus, tool_name, args).await;
                    return format!("Tool execution denied: {reason}");
                }
                _ => {}
            }
        }
        diagnostic
    }

    async fn pass_gate_with_hook_state(
        &self,
        input: GateInput<'_>,
        hook_state: GateHookState,
    ) -> Gate {
        let GateInput {
            tool_name,
            args,
            tool,
            invocation,
            permission_identity,
            requires_invocation_confirmation,
            originating_tool_call_id,
            abort_signal,
        } = input;
        let hook_permission = hook_state.decision;
        let effective_args_pre = invocation.permission_arguments();
        let args_pre = effective_args_pre.as_ref().unwrap_or(args);
        let hook_root = self
            .config
            .session_hook_root()
            .unwrap_or_else(|_| self.config.target_dir.clone());
        let policy_error = crate::core::hooks::policy::resolve_hooks_gate(&hook_root).err();
        if let Some(diagnostic) = policy_error.as_ref().map(|error| error.diagnostic()) {
            if hook_permission == Some(HookPermissionDecision::Deny) {
                return Gate::Closed("Tool execution denied by PreToolUse hook.".into());
            }
            return Gate::Closed(
                self.fail_closed_diagnostic_or_deny(tool_name, args_pre, diagnostic)
                    .await,
            );
        }
        if hook_permission == Some(HookPermissionDecision::Deny) {
            return Gate::Closed("Tool execution denied by PreToolUse hook.".into());
        }
        let effective_args = invocation.permission_arguments();
        let args = effective_args.as_ref().unwrap_or(args);
        let tool_context = serde_json::json!({
            "description": tool.description(),
            "invocation": invocation.classification_context(),
            "requires_user_interaction": tool.requires_user_interaction(),
        });

        // 必须在读取 grant 和 Auto 分类前取锁，并持有到 record_approval 完成。
        // 否则并发调用会在用户按 2/3 之前全部生成确认卡，旧卡不会消费新授权。
        let _approval_guard = match self
            .lock_approval(tool_name, permission_identity, abort_signal)
            .await
        {
            Ok(guard) => guard,
            Err(error) => return Gate::Closed(error.to_string()),
        };

        // 策略引擎要求弹窗时（`ask` 规则命中），必须真的走到用户面前。
        // 工具自己的 `should_confirm_execute` 返回 `Ok(None)` 只表示
        // "这个工具没有额外顾虑"，不能用来否决一条显式的 `ask` 规则。
        // `AskUser` 有两个来源，语义不同，必须分开：
        // - `requires_prompt`：不管怎样都要弹一次框
        // - `policy_requires_confirmation`：**显式 ask 规则**命中。会话里的
        //   「本会话允许」不该把它降级 —— 用户写 `ask: [...]` 的语义就是
        //   「每次都问我」。
        // 兜底 default（默认 AskUser）只置前者。之前两者混为一谈，导致
        // 没有任何 settings 的用户点「本会话允许」后下一次照样弹框。
        let mut requires_prompt = false;
        let mut policy_requires_confirmation = false;
        let mut approved = false;
        let mut auto_ask_reason = None;

        let permission_hit = self.permission_manager.check_allowed_with_identity(
            tool_name,
            args,
            permission_identity,
        );
        if let Some(bus) = &self.message_bus {
            let policy_call = FunctionCall {
                name: tool_name.to_string(),
                args: Some(args.clone()),
                read_only: Some(tool.is_read_only()),
            };
            let check_future = bus.check_tool_policy_with_context_for(
                &policy_call,
                None,
                self.config.agent_identity.as_deref(),
                permission_hit,
                self.config.agent_working_dir(),
                Some(&tool_context),
            );
            // 分类等待不计入执行 watchdog，并且必须响应当前回合中断。
            let check = if let Some(signal) = abort_signal {
                tokio::select! {
                    biased;
                    _ = signal.cancelled() => return Gate::Closed("Approval cancelled".into()),
                    result = check_future => result,
                }
            } else {
                check_future.await
            };

            match check.decision {
                PolicyDecision::Deny => {
                    Self::publish_policy_rejection(bus, tool_name, args).await;
                    // 外部 harness 需要区分「被策略拒绝」和「被用户拒绝」——
                    // 前者是配置问题，后者是一次性决定。
                    crate::agent::hooks::run_permission_denied_hook_scoped(
                        &self.config,
                        &crate::types::StarToolCall {
                            id: originating_tool_call_id.to_string(),
                            call_type: "function".to_string(),
                            function: crate::types::StarToolCallFunction {
                                name: tool_name.to_string(),
                                arguments: args.to_string(),
                            },
                        },
                        "denied by policy",
                    )
                    .await;
                    return Gate::Closed("Tool execution denied by policy.".to_string());
                }
                PolicyDecision::DenyWithReason(reason) => {
                    Self::publish_policy_rejection(bus, tool_name, args).await;
                    crate::agent::hooks::run_permission_denied_hook_scoped(
                        &self.config,
                        &crate::types::StarToolCall {
                            id: originating_tool_call_id.to_string(),
                            call_type: "function".to_string(),
                            function: crate::types::StarToolCallFunction {
                                name: tool_name.to_string(),
                                arguments: args.to_string(),
                            },
                        },
                        &reason,
                    )
                    .await;
                    return Gate::Closed(format!("Tool execution denied: {}", reason));
                }
                PolicyDecision::Allow => {
                    if let Some(diagnostic) = policy_error.as_ref().map(|e| e.diagnostic()) {
                        return Gate::Closed(diagnostic);
                    }
                    approved = true;
                }
                PolicyDecision::AskUser => {
                    if let Some(diagnostic) = policy_error.as_ref().map(|e| e.diagnostic()) {
                        return Gate::Closed(diagnostic);
                    }
                    requires_prompt = true;
                    auto_ask_reason = check.ask_reason;
                    if check.explicit_rule {
                        policy_requires_confirmation = true;
                    }
                }
            }
        } else if let Some(diagnostic) = policy_error.as_ref().map(|e| e.diagnostic()) {
            return Gate::Closed(diagnostic);
        }

        // 敏感文件门闸（.env / *.pem / SSH 私钥 / .git-credentials）：即使策略
        // Allow、即使有会话/持久授权，也必须每次走到用户面前。这里把
        // `approved` 硬性拉回 false —— 授权读回块和下面的早退路径全部让位。
        //
        // 位置放错了会静默失效：这块放在 policy match **之后**是有意的 ——
        // 放在前面时 `Allow` 分支会无条件把 `approved` 置回 true，门闸等于
        // 没设。端到端测试
        // （sensitive_file_asks_every_time_and_blocks_the_session_grant）锁住的
        // 正是这个顺序。
        // 口径与匹配规则见 `agent::sensitive_paths` 模块头；
        // `STAR_SENSITIVE_FILE_ASK=0` 可整体关闭。
        let sensitive_hit_kind = crate::agent::sensitive_paths::guard_hit_kind(tool_name, args);
        let sensitive_hit = sensitive_hit_kind.map(|(kind, _)| kind);
        let sensitive_kind = sensitive_hit_kind.map(|(_, kind)| kind);
        if sensitive_hit.is_some() || tool.requires_user_interaction() {
            requires_prompt = true;
            approved = false;
        }
        // 动态展开命中的窄授权：只认「完全相同参数」的会话/持久签名，
        // 工具级授权与其它签名都不能降级敏感门闸。
        // 直接读写敏感文件（Sensitive）仍然每次必问，任何授权都不读回。
        let narrow_granted = if sensitive_kind
            == Some(crate::agent::sensitive_paths::HitKind::Dynamic)
            && !policy_requires_confirmation
            && !tool.requires_user_interaction()
        {
            let narrow_scope = sensitive_hit_kind.and_then(|(hit, _)| {
                match crate::agent::sensitive_paths::narrow_grant_scope(tool_name, args, hit) {
                    Ok(Some((key, _))) => Some(key),
                    _ => None,
                }
            });
            match narrow_scope {
                Some(key) => {
                    // 只认「完全相同参数」的会话/持久签名：工具级授权与其它
                    // 签名都不能降级敏感门闸。
                    let _ = key;
                    let hit = self.permission_manager.check_allowed_with_identity(
                        tool_name,
                        args,
                        permission_identity,
                    );
                    matches!(
                        hit,
                        PermissionHit::SignatureSession | PermissionHit::SignaturePersisted
                    )
                }
                None => false,
            }
        } else {
            false
        };
        if narrow_granted {
            approved = true;
        }

        // 会话/持久授权：用户按下「本会话允许 / 总是允许」时给**这个工具**的授权，
        // 必须读回来。
        //
        // 曾经这里挂着 `&& !requires_invocation_confirmation`：工具只要自带逐次确认
        // （`Edit` 在 `folder_trust` 打开时就是），整块就被跳过 —— 授权写进了
        // `SessionPermissionManager` 却永远读不回来，用户点完「允许本会话」，下一次
        // 编辑照样弹框。授权必须是**读的**，写了不读等于没写。
        //
        // 仍然压得住的有两件事：用户自己写下的 `ask` 规则（语义就是"每次都问我"），
        // 以及敏感文件门闸 —— 会话/持久授权不允许把它降级成"问过一次就放行"。
        if !policy_requires_confirmation
            && sensitive_hit.is_none()
            && !tool.requires_user_interaction()
        {
            let permission_hit = self.permission_manager.check_allowed_with_identity(
                tool_name,
                args,
                permission_identity,
            );
            if permission_hit != PermissionHit::None {
                let source = match permission_hit {
                    PermissionHit::ToolSession => "tool_session",
                    PermissionHit::ToolPersisted => "tool_persisted",
                    PermissionHit::SignatureSession => "signature_session",
                    PermissionHit::SignaturePersisted => "signature_persisted",
                    PermissionHit::None => "none",
                };
                crate::utils::logging::append_debug_log_line(&format!(
                    "Permission: Allowing {} without prompt (source={})",
                    tool_name, source
                ));
                approved = true;
            }
        }

        // Hook allow 只覆盖本次的软确认，不成为会话授权；敏感文件、交互与
        // 工具逐次确认仍由下面的硬门禁处理。Ask 则必须覆盖已有 grant。
        match hook_permission {
            Some(HookPermissionDecision::Allow)
                if !policy_requires_confirmation
                    && (sensitive_hit.is_none() || narrow_granted)
                    && !tool.requires_user_interaction() =>
            {
                approved = true;
            }
            Some(HookPermissionDecision::Ask) => {
                approved = false;
                requires_prompt = true;
            }
            _ => {}
        }

        // 工具自己的逐次检查：它知道参数级/路径级的顾虑（`Edit` 关心未信任目录）。
        //
        // 关键：**工具层与策略层必须共用同一张卡**。
        //
        // 以前这里在 `approved` 为真时仍然会弹（只要工具声明了
        // `requires_invocation_confirmation`），于是日志里出现自相矛盾的序列：
        // ```text
        // Edit (source=tool, granted=false)   ← 第一次问
        // Permission Granted: Allowing tool Edit for session
        // Edit (source=tool, granted=true)    ← 授权刚生效，又问一次
        // ```
        // 用户点一次「允许本会话」却还是每次被问 —— 这正是「权限老是弹窗」
        // 的一半原因。
        //
        // 现在：**工具自己有话说（`Some(details)`）时用它那张卡**，但如果
        // 用户已经就这个工具给过会话/持久授权，就**不再单独弹一次** ——
        // 授权已经覆盖了「这个工具能不能用」这个问题。
        //
        // 工具层的语义仍然保留给真正需要每次都问的场景（未信任目录的编辑：
        // 那是**路径级**的顾虑，与「这个工具允不允许用」是两个问题）——
        // 那条路径由 `requires_invocation_confirmation` 表达，而
        // `EditTool::requires_invocation_confirmation()` 只在 `folder_trust`
        // 打开时为真（默认关闭）。
        let should_confirm = invocation.should_confirm_execute(abort_signal).await;
        if let Err(error) = &should_confirm {
            return Gate::Closed(error.to_string());
        }
        let tool_has_own_card = matches!(&should_confirm, Ok(Some(_)));
        if requires_invocation_confirmation && tool_has_own_card {
            approved = false;
        }

        // 已经授权过（会话/持久），而工具要问的又只是「这个工具能不能用」
        // 这一层 → 不再重复问。
        //
        // `requires_invocation_confirmation` 为真时**不**跳过：那条标志说的是
        // 「工具每次都要确认一次」，而它存在的原因是**路径级**的顾虑
        // （`Edit` 改未信任目录）—— 那不是「这个工具允不允许用」，
        // 用户的一次通用授权覆盖不了它。既有测试
        // `a_per_invocation_check_still_outranks_a_session_grant` 锁的就是
        // 这个语义。
        //
        // 但 `requires_invocation_confirmation` 为假时，工具自己那张卡说的
        // 就是「这个工具能不能用」—— 用户已经就这个工具给过会话授权，
        // 再问一遍是纯粹的噪音。现场（ARTEX 日志）：
        // ```text
        // Edit (source=tool, granted=false)   ← 第一次
        // Permission Granted: Allowing tool Edit for session
        // Edit (source=tool, granted=true)    ← 授权刚生效，又问一次
        // ```
        if approved && tool_has_own_card && !requires_invocation_confirmation {
            return Gate::Open;
        }

        if !should_run_invocation_confirmation(approved, requires_invocation_confirmation) {
            return Gate::Open;
        }

        let Some(bus) = &self.message_bus else {
            return if hook_permission == Some(HookPermissionDecision::Ask)
                || sensitive_hit.is_some()
                || tool.requires_user_interaction()
                || (requires_invocation_confirmation && tool_has_own_card)
            {
                Gate::Closed(
                    "Tool requires confirmation, but no confirmation bus is available.".into(),
                )
            } else {
                Gate::Open
            };
        };

        // 卡片来源与详情由同一分支生成，避免无效的默认来源。
        let (card_source, details) = match should_confirm {
            Ok(Some(details)) => ("tool", details),
            // 工具自己没话说。兜底卡片只在**没有人授权过**的时候才需要：一旦策略
            // 放行、或用户已经给过会话/持久授权，就不该再弹。
            //
            // 卡片文案两种要分开：显式 ask 规则才配说 "matches an `ask` rule"，
            // 兜底 default 没有规则可指。
            Ok(None) if requires_prompt && !approved => {
                // 敏感文件卡片优先于 ask 规则/兜底：它解释的是"你点过的允许
                // 为什么这次不算数"，语义最特殊，文案最要紧，别被兜底话术盖掉。
                if let Some(hit) = &sensitive_hit {
                    (
                        "sensitive_file",
                        sensitive_confirmation_details(tool_name, args, hit),
                    )
                } else if tool.requires_user_interaction() {
                    let mut details = default_confirmation_details(tool_name, args);
                    details.prompt = crate::core::i18n::t1("ui.confirm.interaction_required");
                    ("user_interaction", details)
                } else if policy_requires_confirmation {
                    ("ask_rule", policy_confirmation_details(tool_name, args))
                } else if auto_ask_reason.is_some() {
                    ("auto_fallback", auto_confirmation_details(tool_name, args))
                } else {
                    (
                        "fallback_default",
                        default_confirmation_details(tool_name, args),
                    )
                }
            }
            Ok(None) => return Gate::Open,
            Err(e) => return Gate::Closed(e.to_string()),
        };
        let details = message_confirmation_details(tool_name, args, details);
        let on_confirm = details.on_confirm.clone();

        // 每次弹框都留一条面包屑。
        //
        // 这条缺失让"允许本会话为什么没生效"根本查不下去：授权命中时日志里有
        // "Allowing X without prompt"，可**弹框本身一声不吭**，于是日志里出现
        // "刚放行过，下一个调用却又弹了"这种自相矛盾的现象，却拿不到任何证据
        // 说明第二次到底是谁要求弹的。卡片来源（工具自己 / ask 规则 / 兜底）正是
        // 判断依据，缺了它就只能靠猜。
        crate::utils::logging::append_debug_log_line(&format!(
            "Asking for approval: {} (source={}, granted={}, policy_ask={}, explicit_rule={}, sensitive={})",
            tool_name,
            card_source,
            approved,
            requires_prompt,
            policy_requires_confirmation,
            sensitive_hit.is_some()
        ));

        // 通知外部 harness「有一个工具在等人批准」—— 它需要 tool_call_id 才能
        // 用 remote inbox 的 `approve_tool` 应答。
        match self
            .permission_request_hook(
                tool_name,
                args,
                originating_tool_call_id,
                card_source,
                policy_requires_confirmation
                    || hook_permission == Some(HookPermissionDecision::Ask)
                    || sensitive_hit.is_some()
                    || tool.requires_user_interaction()
                    || (requires_invocation_confirmation && tool_has_own_card),
                hook_state,
                hook_permission,
            )
            .await
        {
            Ok(PermissionHookGate::Allow) => return Gate::Open,
            Ok(PermissionHookGate::Confirm) => {}
            Ok(PermissionHookGate::Rebuild(input, state)) => return Gate::Rebuild(input, state),
            Err(reason) => return Gate::Closed(reason),
        }

        let presentation = self.confirmation_presentation(
            tool_name,
            args,
            card_source,
            auto_ask_reason.is_some(),
            sensitive_hit_kind,
            policy_requires_confirmation,
            (card_source == "tool").then(|| details.prompt.clone()),
        );
        let request = ToolConfirmationRequest {
            message_type: MessageBusType::ToolConfirmationRequest,
            tool_call: FunctionCall {
                name: tool_name.to_string(),
                args: Some(args.clone()),
                read_only: None,
            },
            policy_identity: self.config.agent_identity.clone(),
            // correlation_id 由 bus 在发出去之前填。
            correlation_id: String::new(),
            server_name: None,
            title: Some(details.title),
            presentation,
            prompt: Some(details.prompt),
            // 「这次为什么要问」——来源在下面填。工具自带的卡（source=tool）
            // 自己的 prompt 已经解释过了，不再重复一行。
            reason: build_prompt_reason(card_source, requires_prompt, sensitive_hit).or_else(
                || {
                    auto_ask_reason.map(|reason| {
                        crate::core::i18n::t1("ui.confirm.auto_reason").replace("{reason}", &reason)
                    })
                },
            ),
            // UI 手上只有模型侧的 tool_call.id，靠它把"这张卡"和稍后到达的
            // ToolResult 对上；不上的话卡片收不到自己那次调用的结局。
            originating_tool_call_id: Some(originating_tool_call_id.to_string()),
        };

        // 唯一的等待点。没有超时：用户没回答就一直等，用户中断就立刻收手。
        let response = match bus
            .await_tool_decision_with_budget(
                request,
                abort_signal,
                self.confirmation_budget.as_ref(),
            )
            .await
        {
            Ok(response) => response,
            Err(e) => return Gate::Closed(e.to_string()),
        };

        if !response.confirmed {
            crate::utils::logging::append_debug_log_line(&format!(
                "Approval declined for {} (source={})",
                tool_name, card_source
            ));
            // 用户明确拒绝（含 ESC 取消）。这是一次决定，不是错误、更不是超时。
            return Gate::Closed(format!(
                "The user declined to run `{}`. Do not retry the same call — say what you wanted \
                 to do, or ask the user how to proceed.",
                tool_name
            ));
        }

        if let Some(result) = self.record_approval(
            tool,
            tool_name,
            args,
            permission_identity,
            &response,
            &on_confirm,
        ) {
            Self::publish_approval_recorded(
                bus,
                &response.correlation_id,
                Some(originating_tool_call_id.to_string()),
                result,
            )
            .await;
        }
        Gate::Open
    }

    /// 按「这次确认的选项是否真的能生效」生成展示元数据。
    ///
    /// 规则（与 UI 选项表一致）：
    /// - 直接访问敏感文件名（`.env` 等）：`one_shot_only`，只给「允许一次 / 拒绝」；
    /// - 动态展开命中（`cat $FILE` 这类变量展开无法安全限定）：四项全显示，
    ///   「本会话允许 / 总是允许」禁用并说明原因；
    /// - 动态展开命中但命令可确定性复现（`cat $(echo x)`）：四项全显示且可用，
    ///   授权按完全相同的命令保存；
    /// - 工具自身逐次确认（`requires_user_interaction`，如 AskUserQuestion）：
    ///   「本会话允许 / 总是允许」禁用并说明原因；
    /// - 其余确认：四项全部可用。
    fn confirmation_presentation(
        &self,
        tool_name: &str,
        args: &Value,
        _card_source: &str,
        auto_fallback: bool,
        sensitive_hit: Option<(&'static str, crate::agent::sensitive_paths::HitKind)>,
        policy_requires_confirmation: bool,
        tool_warning: Option<String>,
    ) -> crate::types::ConfirmationPresentation {
        use crate::agent::sensitive_paths::HitKind;
        let mut presentation = crate::types::ConfirmationPresentation {
            auto_fallback,
            tool_warning,
            ..Default::default()
        };
        match sensitive_hit {
            Some((_, HitKind::Sensitive)) => {
                presentation.one_shot_only = true;
                presentation.one_shot_reason =
                    Some(crate::core::i18n::t1("ui.confirm.one_shot.notice"));
            }
            Some((hit, HitKind::Dynamic)) => {
                match crate::agent::sensitive_paths::narrow_grant_scope(tool_name, args, hit) {
                    Ok(Some((_key, rule))) => {
                        presentation.always_rule = Some(rule);
                    }
                    Ok(None) => {}
                    Err(reason) => {
                        presentation.session_unavailable = Some(reason.clone());
                        presentation.always_unavailable = Some(reason);
                    }
                }
            }
            None => {}
        }
        if policy_requires_confirmation && sensitive_hit.is_none() {
            // 显式 ask 规则：用户写 ask 的语义就是每次都问；授权保存不会生效，
            // 如实禁用两项授权并说明原因（仍显示四项）。
            let reason = crate::core::i18n::t1("ui.confirm.reason.explicit_ask_unavailable");
            presentation.session_unavailable = Some(reason.clone());
            presentation.always_unavailable = Some(reason);
        }
        presentation
    }

    /// 记下"用户批准了这一次"，并把「本会话允许 / 总是允许」落到权限缓存上。
    fn record_approval(
        &self,
        tool: &dyn crate::core::tools::tools::BaseDeclarativeTool,
        tool_name: &str,
        args: &Value,
        permission_identity: Option<&str>,
        response: &ToolConfirmationResponse,
        on_confirm: &Arc<
            dyn Fn(crate::types::ToolConfirmationOutcome, Option<String>) + Send + Sync,
        >,
    ) -> Option<std::io::Result<()>> {
        let requested_outcome = response
            .outcome
            .clone()
            .unwrap_or(crate::types::ToolConfirmationOutcome::ProceedOnce);
        let outcome = tool.normalize_confirmation_outcome(requested_outcome.clone());
        if outcome != requested_outcome {
            crate::utils::logging::append_debug_log_line(&format!(
                "Permission outcome normalized for {}: {:?} -> {:?}",
                tool_name, requested_outcome, outcome
            ));
        }
        on_confirm(outcome.clone(), response.feedback.clone());

        // 敏感文件门闸的授权落库规则：
        // - 直接访问敏感文件名（`.env` 等）：批准只对「这一次」有效，会话/持久授权
        //   不允许被落库，否则用户点过一次「总是允许」，下一个碰同一文件的调用就
        //   永远安静了。注意 on_confirm 已在上面照常调用 —— 这次调用本身是放行的，
        //   钉住的只是「授权缓存」。
        // - 动态展开命中（`cat $FILE` / `cat $(echo x)`）：能推导出窄范围的，
        //   「本会话允许」保存**完全相同的参数签名**、「总是允许」保存同签名的持久
        //   授权；推导不出（变量可能指向任意文件）则拒绝保存并说明原因。
        let sensitive = crate::agent::sensitive_paths::guard_hit_kind(tool_name, args);
        let direct_sensitive = sensitive
            .is_some_and(|(_, kind)| kind == crate::agent::sensitive_paths::HitKind::Sensitive);
        let dynamic_sensitive = sensitive
            .is_some_and(|(_, kind)| kind == crate::agent::sensitive_paths::HitKind::Dynamic);
        let narrow_scope = if dynamic_sensitive {
            sensitive.and_then(|(hit, _)| {
                match crate::agent::sensitive_paths::narrow_grant_scope(tool_name, args, hit) {
                    Ok(scope) => scope.map(|(key, _rule)| key),
                    Err(reason) => {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "Permission NOT stored: {} dynamic hit cannot be narrowed: {reason}",
                            tool_name
                        ));
                        None
                    }
                }
            })
        } else {
            None
        };
        let requested_persist = matches!(
            requested_outcome,
            crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave
        );

        match outcome {
            crate::types::ToolConfirmationOutcome::AllowSession
            | crate::types::ToolConfirmationOutcome::ProceedAlways
            | crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave
                if direct_sensitive =>
            {
                crate::utils::logging::append_debug_log_line(&format!(
                    "Permission NOT stored: {} touched a sensitive file — approval is one-shot, it will ask again next time",
                    tool_name
                ));
                requested_persist.then(|| {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "persistent permission is disabled for sensitive files",
                    ))
                })
            }
            crate::types::ToolConfirmationOutcome::AllowSession
            | crate::types::ToolConfirmationOutcome::ProceedAlways
            | crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave
                if dynamic_sensitive =>
            {
                // 动态展开命中：只保存「完全相同的参数签名」。
                let Some(key) = narrow_scope else {
                    return requested_persist.then(|| {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "dynamic shell expansion cannot be saved for this command",
                        ))
                    });
                };
                let _ = key;
                match outcome {
                    crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave => {
                        let result = self
                            .permission_manager
                            .allow_action_persisted_with_identity(
                                tool_name,
                                args,
                                permission_identity,
                            );
                        if result.is_ok() {
                            crate::utils::logging::append_debug_log_line(&format!(
                                "Permission Granted: Persisted exact-command allow for {}",
                                tool_name
                            ));
                        }
                        Some(result)
                    }
                    _ => {
                        self.permission_manager.allow_action_with_identity(
                            tool_name,
                            args,
                            permission_identity,
                        );
                        crate::utils::logging::append_debug_log_line(&format!(
                            "Permission Granted: Allowing {} exact command for session",
                            tool_name
                        ));
                        None
                    }
                }
            }
            crate::types::ToolConfirmationOutcome::AllowSession => {
                self.permission_manager
                    .allow_tool_session_with_identity(tool_name, permission_identity);
                crate::utils::logging::append_debug_log_line(&format!(
                    "Permission Granted: Allowing tool {} for session",
                    tool_name
                ));
                None
            }
            crate::types::ToolConfirmationOutcome::ProceedAlways => {
                self.permission_manager.allow_action_with_identity(
                    tool_name,
                    args,
                    permission_identity,
                );
                crate::utils::logging::append_debug_log_line(&format!(
                    "Permission Granted: Allowing {} for session (signature)",
                    tool_name
                ));
                None
            }
            crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave => {
                let result = self
                    .permission_manager
                    .allow_tool_persisted_with_identity(tool_name, permission_identity);
                if result.is_ok() {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "Permission Granted: Persisted allow for tool {}",
                        tool_name
                    ));
                }
                Some(result)
            }
            _ if requested_persist => Some(Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "tool does not support persistent permission",
            ))),
            _ => None,
        }
    }

    async fn publish_approval_recorded(
        bus: &MessageBus,
        correlation_id: &str,
        originating_tool_call_id: Option<String>,
        result: std::io::Result<()>,
    ) {
        let (persisted, error) = match result {
            Ok(()) => (true, None),
            Err(error) => (false, Some(error.to_string())),
        };
        let _ = bus
            .publish(Message::ToolApprovalRecorded(ToolApprovalRecorded {
                message_type: MessageBusType::ToolApprovalRecorded,
                correlation_id: correlation_id.to_string(),
                originating_tool_call_id,
                persisted,
                requested_persist: true,
                error,
            }))
            .await;
    }

    /// 策略拒绝也要让 UI 画得出来：只回一条给模型的错误，界面上看不出是规则拦的。
    async fn publish_policy_rejection(bus: &MessageBus, tool_name: &str, args: &Value) {
        let _ = bus
            .publish(Message::ToolPolicyRejection(ToolPolicyRejection {
                message_type: MessageBusType::ToolPolicyRejection,
                tool_call: FunctionCall {
                    name: tool_name.to_string(),
                    args: Some(args.clone()),
                    read_only: None,
                },
            }))
            .await;
    }

    async fn execute_inner(
        &self,
        tool_call: &mut StarToolCall,
        update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
        abort_signal: Option<tokio_util::sync::CancellationToken>,
        user_invoked: bool,
    ) -> ToolResult {
        // 在任何提前返回前取走决定，避免参数错误、取消或嵌套命令复用旧授权。
        let mut hook_state = GateHookState {
            decision: self.take_hook_permission(&tool_call.id),
            ..Default::default()
        };
        let original_tool_name = tool_call.function.name.as_str();
        let resolved_tool_name = Self::canonical_tool_name(original_tool_name);
        let name = resolved_tool_name.as_str();
        if !self.subagent_tool_allowed(name) {
            return Self::error_result(
                format!(
                    "Tool `{name}` is unavailable for this sub-agent. Complete the assigned task \
                     directly using its allowed tools; do not delegate or retry this tool."
                )
                .into(),
            );
        }
        if self.config.recursion_depth > 0 && name == "Skill" {
            return Self::error_result(
                "Skill tool is disabled for sub-agents to prevent recursion."
                    .to_string()
                    .into(),
            );
        }
        // 参数必须先通过 JSON 合法性这道门，**不允许**静默兜底。
        //
        // 之前是 `unwrap_or(Null)` → 兜成 `{}` → 照样执行。流断断续续时
        // （idle timeout / 网络断 / provider 半途断流），tool arguments 常常是
        // 非空的半截 JSON —— 它能走进来，然后在参数反序列化处报一条
        // "missing field file_path"，模型看不出真正原因是"流中断、参数被截"，
        // 于是对着一个不存在的语义问题乱猜、重试同一个调用。
        //
        // 现在的语义：
        // - 空串/空白 → `{}`（无参工具的合法形态，各家 provider 都这么发）
        // - JSON `null` → `{}`；字符串 `"null"` 不属于对象，拒绝执行。
        // - 非空但解析失败 / 解出来不是对象 → 直接报错，指明"参数不完整且
        //   未执行"，这和流式执行器 `streaming_executor::is_call_complete`
        //   对残缺调用的判定（不进执行队列）是同一个闸门的两面。
        // - 若第一层解出字符串，只接受其中再解析为对象的单层编码形式。
        let raw_args = tool_call.function.arguments.trim();
        let mut args: Value = match Self::parse_tool_arguments(raw_args) {
            Ok(args) => args,
            Err(()) => {
                let preview: String = raw_args.chars().take(120).collect();
                crate::utils::logging::append_debug_log_line(&format!(
                    "[TOOL_ARGS] refusing to execute `{}`: arguments are not valid JSON \
                     ({} bytes) — likely a truncated/interrupted stream. preview: {}",
                    tool_call.function.name,
                    raw_args.len(),
                    preview
                ));
                return ToolResult {
                    success: false,
                    output: None,
                    error: Some(format!(
                        "Tool `{}` was not executed: its arguments could not be parsed as \
                         JSON ({} bytes). The tool call was most likely truncated by an \
                         interrupted stream. Do not retry the same call — re-emit the full \
                         tool call with complete arguments.",
                        tool_call.function.name,
                        raw_args.len()
                    )),
                    data: None,
                    llm_content: None,
                };
            }
        };
        loop {
            args = self
                .normalize_tool_args(original_tool_name, name, args)
                .await;
            tool_call.function.arguments = args.to_string();
            let tool_call = &*tool_call;

            // Check for cancellation before starting
            if let Some(ref token) = abort_signal {
                if token.is_cancelled() {
                    return Self::error_result("Tool execution cancelled before start.".into());
                }
            }

            // 在缓存和任何工具副作用前发现规则。规则确认不会替代下面的权限门禁。
            if let Some(blocked) = self.scoped_instruction_precheck(name, &args) {
                return blocked;
            }

            // --- Cache Logic: Read ---
            let is_readonly = self.is_tool_read_only(name);
            let global_state = self.tool_registry.get_config().runtime_global_state();
            // 管理查询必须读取远端现状；其它工具缓存随 registry 代数失效。
            // 有副作用的只读工具不缓存：它们的「成功回执」不代表可以复用。
            let cache_key = if is_readonly
                && self.read_only_tool_cache_enabled
                && !is_mcp_management_tool(name)
                && !Self::is_side_effecting_read_only_tool(name)
            {
                let root = self.config.agent_working_dir();
                let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
                Some(
                    serde_json::json!([root, self.tool_registry.generation(), name, args])
                        .to_string(),
                )
            } else {
                None
            };

            if let Some(key) = &cache_key {
                if let Some(state) = &global_state {
                    let cache = state.tool_cache.read().await;
                    if let Some(cached) = cache.get(key) {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis();
                        let age_ms = now.saturating_sub(cached.timestamp);
                        if age_ms < Self::CACHE_TTL_MS {
                            crate::utils::logging::append_debug_log_line(&format!(
                                "Cache Hit: {} (age: {}ms)",
                                name, age_ms
                            ));

                            // 命中缓存时 `execute()` 被整个跳过了，而"读过的文件要登记
                            // 进 read state"正是写在工具 `execute()` 里的副作用。于是同
                            // 一个 `Read` 第二次命中缓存时：内容返回给模型了，登记却
                            // 没有发生。配合 5 分钟 TTL，`Read` → `Edit` → `Read` →
                            // `Edit` 可以无限循环在 `[edit_file_not_read]` 上。
                            //
                            // 缓存省的是重复读盘，不是这个登记，所以命中时把它补回来。
                            // 先 clone 再释放读锁：`rerecord_read_paths` 自己也要拿锁。
                            let cached_result = cached.result.clone();
                            drop(cache);
                            // 缓存只省执行，不能让新规则或当前代理的审批约束失效。
                            let gate = if let Some(tool) = self.tool_registry.get_tool(name) {
                                match tool.create_invocation(args.clone()) {
                                    Ok(mut invocation) => {
                                        invocation.set_originating_tool_call(tool_call);
                                        invocation.set_user_invoked(user_invoked);
                                        invocation.set_agent_parent_identity(
                                            self.config.agent_identity.clone(),
                                        );
                                        self.pass_gate_with_hook_state(
                                            GateInput {
                                                tool_name: name,
                                                args: &args,
                                                tool: tool.as_ref(),
                                                invocation: invocation.as_ref(),
                                                permission_identity: tool
                                                    .permission_cache_identity()
                                                    .as_deref(),
                                                requires_invocation_confirmation: tool
                                                    .requires_invocation_confirmation(),
                                                originating_tool_call_id: &tool_call.id,
                                                abort_signal: abort_signal.as_ref(),
                                            },
                                            hook_state,
                                        )
                                        .await
                                    }
                                    Err(error) => return Self::error_result(error),
                                }
                            } else {
                                self.pass_gate_registryless_with_hook_state(
                                    name,
                                    &args,
                                    &tool_call.id,
                                    abort_signal.as_ref(),
                                    hook_state,
                                )
                                .await
                            };
                            let result = match gate {
                                Gate::Rebuild(input, state) => {
                                    args = input;
                                    hook_state = state;
                                    continue;
                                }
                                Gate::Closed(reason) => Self::error_result(reason.into()),
                                Gate::Open => {
                                    self.rerecord_read_paths(name, &args).await;
                                    cached_result
                                }
                            };
                            return result;
                        }
                        // else: stale — don't use, fall through to re-execute
                    }
                    drop(cache);
                }
            }
            // -------------------------

            // Try registry
            let result = if let Some(tool) = self.tool_registry.get_tool(name) {
                let permission_identity = tool.permission_cache_identity();
                let requires_invocation_confirmation = tool.requires_invocation_confirmation();
                match tool.create_invocation(args.clone()) {
                    Ok(mut invocation) => {
                        invocation.set_originating_tool_call(tool_call);
                        invocation.set_user_invoked(user_invoked);
                        invocation.set_agent_parent_identity(self.config.agent_identity.clone());
                        if matches!(name, "Agent" | "Skill" | "WorkflowTool") {
                            self.attach_agent_parent_context(invocation.as_mut());
                        }
                        // 门禁先行：没批准就一步都不许往下走。
                        match self
                            .pass_gate_with_hook_state(
                                GateInput {
                                    tool_name: name,
                                    args: &args,
                                    tool: tool.as_ref(),
                                    invocation: invocation.as_ref(),
                                    permission_identity: permission_identity.as_deref(),
                                    requires_invocation_confirmation,
                                    originating_tool_call_id: &tool_call.id,
                                    abort_signal: abort_signal.as_ref(),
                                },
                                hook_state,
                            )
                            .await
                        {
                            Gate::Open => {}
                            Gate::Closed(reason) => return Self::error_result(reason.into()),
                            Gate::Rebuild(input, state) => {
                                args = input;
                                hook_state = state;
                                continue;
                            }
                        }

                        invocation.set_agent_parent_config(&self.config);
                        if let Err(reason) = invocation
                            .preflight(
                                &InvocationCommandApproval {
                                    executor: self,
                                    originating_tool_call_id: &tool_call.id,
                                },
                                abort_signal.as_ref(),
                            )
                            .await
                        {
                            return Self::error_result(reason.into());
                        }

                        {
                            // First execution. The watchdog wraps **only** the tool run:
                            // it bounds a hung tool, not the time a human spends deciding.
                            let first_result = match Self::with_watchdog(
                                name,
                                invocation.manages_execution_budget(),
                                invocation.execute(abort_signal.as_ref(), update_output.clone()),
                            )
                            .await
                            {
                                Ok(core_result) => {
                                    let success = core_result.error.is_none();
                                    let error_msg =
                                        core_result.error.clone().map(|e| e.message.clone());
                                    let output = core_result
                                        .return_display
                                        .clone()
                                        .unwrap_or_else(|| core_result.output.clone());

                                    // 给模型的正文：工具自己的 `llm_content` 优先，
                                    // 没有就退回 `output`。
                                    //
                                    // 曾经这里只取 `output`，而 `llm_content` 被整个
                                    // 丢掉 —— `ToolSearch` 那种"摘要一行、正文另存"的
                                    // 工具，模型收到的只有 `"Found 3 tool(s) for 'exa'"`，
                                    // 工具名和 schema 全丢，于是只能反复瞎猜名字。
                                    // `shell.rs` 里那段注释（"llm_content 根本没人读"）
                                    // 描述的就是这个状态。
                                    let llm_content = core_result
                                        .llm_content
                                        .clone()
                                        .filter(|s| !s.trim().is_empty())
                                        .or_else(|| Some(output.clone()))
                                        .filter(|s| !s.trim().is_empty());

                                    // Enrich error with structured error info
                                    if !success {
                                        if let Some(ref err) = error_msg {
                                            let structured = StructuredError::from_tool_output(
                                                name, &output, err,
                                            );
                                            let mut data = core_result
                                                .data
                                                .clone()
                                                .unwrap_or_else(|| serde_json::json!({}));
                                            if let Some(obj) = data.as_object_mut() {
                                                obj.insert(
                                                    "structured_error".to_string(),
                                                    structured.to_json_value(),
                                                );
                                            }
                                            let mut display = structured.format_display();
                                            let details = output.trim_end();
                                            if !details.trim().is_empty()
                                                && details.trim() != err.trim()
                                            {
                                                display.push('\n');
                                                display.push_str(details);
                                            }
                                            ToolResult {
                                                success: false,
                                                output: Some(display),
                                                error: error_msg,
                                                data: Some(data),
                                                llm_content,
                                            }
                                        } else {
                                            ToolResult {
                                                success: false,
                                                output: Some(output),
                                                error: error_msg,
                                                data: core_result.data.clone(),
                                                llm_content: None,
                                            }
                                        }
                                    } else {
                                        ToolResult {
                                            success: true,
                                            output: Some(output),
                                            error: None,
                                            data: core_result.data.clone(),
                                            llm_content,
                                        }
                                    }
                                }
                                Err(e) => return Self::error_result(e),
                            };

                            // 隔离失败保持失败；不得绕过 gate 自动以降低保护的参数重跑。
                            first_result
                        }
                    }
                    Err(e) => Self::error_result(e),
                }
            } else if is_mcp_management_tool(name) || name.starts_with("mcp__") {
                // registry 之外的工具没有工具实体，但门禁不能缺位：
                // McpRestartServer（重开连接）与任意远端 mcp__ 工此前一声不吭
                // 直跑。只读管理工具（is_tool_read_only 名单）照常放行，其余
                // 走与 pass_gate 同一套「策略 verdict + 用户确认」。
                match self
                    .pass_gate_registryless_with_hook_state(
                        name,
                        &args,
                        &tool_call.id,
                        abort_signal.as_ref(),
                        hook_state,
                    )
                    .await
                {
                    Gate::Open => {}
                    Gate::Closed(reason) => return Self::error_result(reason.into()),
                    Gate::Rebuild(input, state) => {
                        args = input;
                        hook_state = state;
                        continue;
                    }
                }
                if is_mcp_management_tool(name) {
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(65),
                        execute_mcp_management_tool(&self.tool_registry, name, &args),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => Self::error_result(
                            "MCP management operation timed out; remote outcome is unknown".into(),
                        ),
                    }
                } else {
                    execute_mcp_dynamic_tool(
                        &self.tool_registry,
                        name,
                        &args,
                        abort_signal.as_ref(),
                    )
                    .await
                }
            } else {
                Self::error_result(format!("Unknown tool: {}", name).into())
            };

            // --- Cache Logic: Write/Invalidate ---
            if let Some(state) = &global_state {
                if is_readonly {
                    if let Some(key) = cache_key {
                        // Is read-only, save result if successful
                        if result.success {
                            let mut cache = state.tool_cache.write().await;
                            let now = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis();
                            cache.insert(
                                key,
                                CachedToolResult {
                                    result: result.clone(),
                                    timestamp: now,
                                },
                            );
                            // Evict oldest entries if over limit
                            if cache.len() > Self::MAX_CACHE_ENTRIES {
                                let to_remove: usize = cache.len() - Self::MAX_CACHE_ENTRIES;
                                let mut entries: Vec<_> = cache.iter().collect();
                                entries.sort_by_key(|(_, v)| v.timestamp);
                                let keys_to_remove: Vec<String> = entries
                                    .into_iter()
                                    .take(to_remove)
                                    .map(|(k, _)| k.clone())
                                    .collect();
                                for k in &keys_to_remove {
                                    cache.remove(k);
                                }
                            }
                        }
                    }
                } else {
                    // Write operation -> Invalidate
                    let mut cache = state.tool_cache.write().await;
                    if !cache.is_empty() {
                        cache.clear();
                        crate::utils::logging::append_debug_log_line(
                            "Cache invalidated due to write operation",
                        );
                    }
                }
            }
            // -------------------------------------

            return result;
        }
    }

    fn error_result(e: Box<dyn std::error::Error>) -> ToolResult {
        let error_msg = e.to_string();
        let structured = StructuredError::from_tool_output("unknown", "", &error_msg);
        let mut data = serde_json::Map::new();
        data.insert("structured_error".to_string(), structured.to_json_value());
        ToolResult {
            success: false,
            output: Some(structured.format_display()),
            error: Some(error_msg),
            data: Some(serde_json::Value::Object(data)),
            llm_content: None,
        }
    }

    /// 缓存命中后补做"读过的文件要登记"这一步。
    ///
    /// 只处理两个"读"类工具，因为只有它们把路径交给模型、也只有它们的登记会被
    /// `Edit`/`Write`/`MultiEdit`/`NotebookEdit` 的前置检查消费。登记的是**当前
    /// 磁盘内容**，不是缓存里那份：缓存里的内容可能已经过时，而登记过期内容等于
    /// 放行一次基于旧版本的编辑。
    async fn rerecord_read_paths(&self, name: &str, args: &Value) {
        let paths: Vec<String> = match Self::canonical_tool_name(name).as_str() {
            "Read" | "read_file" => args
                .get("file_path")
                .and_then(Value::as_str)
                .map(|p| vec![p.to_string()])
                .or_else(|| {
                    args.get("file_paths")
                        .and_then(Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                })
                .unwrap_or_default(),
            "NotebookRead" => args
                .get("file_path")
                .and_then(Value::as_str)
                .map(|p| vec![p.to_string()])
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        if paths.is_empty() {
            return;
        }
        let Some(global_state) = self.tool_registry.get_config().runtime_global_state() else {
            return;
        };
        let config = self.tool_registry.get_config();
        let base_dir = config.target_dir();
        // 显式成 `&Path`：`resolve_tool_path` 要的是 `&Path`，传 `&PathBuf` 会
        // 触发 clippy 的 needless_borrow 误报（它看不出这是解引用强制转换）。
        let base: &std::path::Path = base_dir.as_path();
        for raw in &paths {
            let resolved = crate::core::utils::paths::resolve_tool_path(base, raw);
            let Ok(content) =
                crate::core::utils::file_utils::read_file_with_encoding_async(&resolved).await
            else {
                continue;
            };
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let file_system_timestamp = tokio::fs::metadata(&resolved)
                .await
                .and_then(|m| m.modified())
                .map(|t| t.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis())
                .unwrap_or(timestamp);
            crate::core::tools::read_file::record_file_read(
                &global_state,
                &crate::core::utils::paths::read_state_key(&resolved),
                crate::core::tools::edit::normalize_line_endings(&content),
                timestamp,
                file_system_timestamp,
            )
            .await;
        }
    }

    pub fn is_tool_read_only(&self, name: &str) -> bool {
        let canonical_name = Self::canonical_tool_name(name);
        let name = canonical_name.as_str();
        // MCP 管理工具不在 registry（`execute_mcp_management_tool` 直跑），
        // registry 查不到，名单就是它们唯一的只读声明。写家当的
        // `McpRestartServer` 故意不在名单里：重开一个 server 连接不是只读。
        // `McpRefresh` 会重建内部工具缓存（`is_safe_query_tool` 已放行，
        // 两处口径保持一致），但不重开单个 server —— 那是 Restart 的领地。
        if matches!(
            name,
            "McpListServers"
                | "McpListTools"
                | "McpToolInfo"
                | "McpSearchTools"
                | "McpListResources"
                | "McpReadResource"
                | "McpListPrompts"
                | "McpGetPrompt"
                | "McpRefresh"
        ) {
            return true;
        }
        if let Some(tool) = self.tool_registry.get_tool(name) {
            tool.is_read_only()
        } else {
            false
        }
    }

    fn canonical_tool_name(name: &str) -> String {
        crate::core::tools::constants::canonical_tool_name(name)
    }

    /// 解析工具参数并接受最多一层字符串化 JSON 对象。
    fn parse_tool_arguments(raw_args: &str) -> Result<Value, ()> {
        if raw_args.is_empty() {
            return Ok(Value::Object(serde_json::Map::new()));
        }
        let value = serde_json::from_str::<Value>(raw_args).map_err(|_| ())?;
        match value {
            Value::Object(_) => Ok(value),
            Value::Null => Ok(Value::Object(serde_json::Map::new())),
            Value::String(s) => match serde_json::from_str::<Value>(&s) {
                Ok(inner @ Value::Object(_)) => Ok(inner),
                _ => Err(()),
            },
            _ => Err(()),
        }
    }

    /// 归一化工具入参。
    ///
    /// 除了修字段名/字段类型，还要给**检索类工具**做查询归一 ——
    /// `CodebaseSearch` 是词法引擎，喂中文必然零命中。翻译在**这里**做，
    /// 模型直接调用和自动触发走的是同一条路（对标 Augment 的
    /// `codebase-retrieval`：参数是自然语言，翻译是检索器内部的活）。
    async fn normalize_tool_args(
        &self,
        original_name: &str,
        canonical_name: &str,
        args: Value,
    ) -> Value {
        // MCP 工具的 schema 由远端服务端定义，参数键和值都必须按协议原样
        // 透传（例如 Context7 的 `libraryName`，以及数字样的库名）。内建工具的
        // Rust 参数结构才走下面的本地归一化。
        if original_name.starts_with("mcp__") {
            return args;
        }
        // 先把 camelCase 参数名转为 snake_case：后面两步（schema 保护集、
        // 字符串→数字）都以 canonical 键名为准，顺序不能倒。
        let args = Self::camel_to_snake_keys(args);
        // 字符串→数字转换不再手维护名单：豁免集来自**工具自己声明的
        // parameter_schema** —— 所有 `"type": "string"` 的参数（含嵌套在
        // `items` 里的，如 MultiEdit 的 `edits[].old_string`）一律豁免。
        // 新增字符串参数时不需要同步改这里，schema 是唯一事实来源。
        let string_keys = self.declared_string_keys(original_name, canonical_name);
        let args = Self::fix_string_numbers(args, &string_keys);
        let args = match canonical_name {
            "Edit" => Self::normalize_replace_args(args),
            "MultiEdit" => Self::normalize_multi_edit_args(args),
            "Grep" => Self::normalize_search_args(original_name, args),
            "Read" => Self::normalize_read_file_args(args),
            "Agent" => Self::normalize_agent_args(args, self.config.recursion_depth),
            "Bash" => {
                // 冻结本次 Bash cwd 到参数，权限/hooks 和执行看到同一目录；
                // 不修改其它工具的项目根，也不使用进程 cwd。
                let mut args = args;
                let base = self
                    .config
                    .agent_working_dir
                    .clone()
                    .unwrap_or_else(|| self.config.shell_session.ensure_cwd_exists().0);
                let cwd = args
                    .get("dir_path")
                    .and_then(Value::as_str)
                    .map(|dir| crate::core::utils::paths::resolve_tool_path(&base, dir))
                    .unwrap_or(base);
                if let Some(object) = args.as_object_mut() {
                    object.insert("dir_path".into(), serde_json::json!(cwd));
                }
                args
            }
            _ => args,
        };
        match canonical_name {
            "CodebaseSearch" => self.normalize_codebase_search_query(args).await,
            _ => args,
        }
    }

    /// 把 `CodebaseSearch` 的 `query` 从"人话"归一成"代码侧检索词"。
    ///
    /// 现场事故：界面出现 `CodebaseSearch(缺点)`，索引是英文的，这一发必然零命中，
    /// 而工具还会回一句"索引还在建"—— 模型据此认定"这个功能不存在"，改用别的
    /// 工具或者直接猜。
    ///
    /// 规则（对标 Augment Code `codebase-retrieval` / Windsurf FastContext）：
    /// - **调用方可以传自然语言**，翻译是检索器的内部责任；
    /// - 已经是代码侧词（英文标识符）时**原样放行**，不额外花一次 LLM 调用；
    /// - 翻译失败时复用搜索引擎的分词规则，避免维护第二套关键词提取逻辑。
    async fn normalize_codebase_search_query(&self, args: Value) -> Value {
        let Some(query) = args.get("query").and_then(|v| v.as_str()) else {
            return args;
        };
        let query = query.trim().to_string();
        if query.is_empty() {
            return args;
        }
        // 已经是代码侧的词（有标识符特征）→ 不动，也不占缓存。
        if !crate::agent::tool_routing::needs_rewrite(&query) {
            return args;
        }
        // 同一轮里同一个 query 只翻译一次（补跑要搜同一件事）。
        let cached = self
            .query_rewrite_cache
            .read()
            .ok()
            .and_then(|cache| cache.get(&query).cloned());
        let rewritten = match cached {
            Some(terms) => terms,
            None => {
                // 带**词表锚点**：把这个项目真实存在的标识符摆进提示词，
                // 模型就能挑仓库真有的词，而不是凭空译一个索引里没有的词。
                let terms = crate::agent::tool_routing::rewrite_search_query_in(
                    &self.client,
                    &query,
                    Some(self.config.target_dir().as_path()),
                )
                .await
                .unwrap_or_else(|| {
                    let terms = crate::core::context::search_engine::SearchEngine::new()
                        .extract_base_terms(&query);
                    if terms.is_empty() {
                        query.clone()
                    } else {
                        terms.join(" ")
                    }
                });
                if let Ok(mut cache) = self.query_rewrite_cache.write() {
                    cache.insert(query.clone(), terms.clone());
                }
                terms
            }
        };
        let mut args = args;
        if let Some(obj) = args.as_object_mut() {
            obj.insert("query".to_string(), serde_json::Value::String(rewritten));
        }
        args
    }

    /// 递归遍历 JSON args，把 camelCase 的 key 转为 snake_case
    /// 例如: filePath → file_path, oldString → old_string
    fn camel_to_snake_keys(value: Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut new_map = serde_json::Map::new();
                for (k, v) in map {
                    let snake_key = Self::camel_to_snake(&k);
                    new_map.insert(snake_key, Self::camel_to_snake_keys(v));
                }
                Value::Object(new_map)
            }
            Value::Array(arr) => {
                Value::Array(arr.into_iter().map(Self::camel_to_snake_keys).collect())
            }
            other => other,
        }
    }

    /// 把 camelCase 字符串转为 snake_case
    fn camel_to_snake(s: &str) -> String {
        // 如果已经是 snake_case 或全小写，直接返回
        if !s.chars().any(|c| c.is_uppercase()) {
            return s.to_string();
        }
        let mut result = String::with_capacity(s.len() + 4);
        for (i, ch) in s.chars().enumerate() {
            if ch.is_uppercase() {
                if i > 0 {
                    result.push('_');
                }
                result.push(ch.to_lowercase().next().unwrap_or(ch));
            } else {
                result.push(ch);
            }
        }
        result
    }

    /// 归一化 read_file 参数，处理 LLM 常见的参数格式错误
    fn normalize_read_file_args(mut args: Value) -> Value {
        let Some(obj) = args.as_object_mut() else {
            return args;
        };
        // 兼容各种参数名
        Self::copy_string_arg(
            obj,
            "file_path",
            &["file_path", "path", "filePath", "filename", "file"],
        );
        args
    }

    /// 归一化 Agent 参数。
    ///
    /// `subagent_type` 的大小写/连字符别名全部交给 `SubagentType::from_name`
    /// —— 枚举自己是身份的唯一事实来源，这里不再维护别名表；未识别的值
    /// 原样放行（自定义 agent 名交给下游注册表解析）。
    ///
    /// 同时**注入调用方的递归深度**（`_parent_depth`）。
    ///
    /// # 为什么深度要由执行器注入
    ///
    /// `AgentTool` 装在**共享的** `ToolRegistry` 里，它持有的 runner 与
    /// config 是**父级**的 —— 子代理再调 `Agent` 时，从注册表拿到的仍是
    /// 父级那份。于是「子代理里再派生一层」算出来的深度与真实调用链
    /// 对不上，链式派生收不住。
    ///
    /// 真正知道「我是第几层」的是**执行这次调用的那个 agent** ——
    /// 也就是持有本 `ToolExecutor` 的那个，它的 `config.recursion_depth`
    /// 就是它自己的深度。所以在参数归一这一层把深度带下去，
    /// 每一级都从真实调用链数。
    ///
    /// 键名带下划线前缀：模型**看不到**它（不在 schema 里），也不会自己
    /// 伪造 —— 值每次都由执行器覆盖写入。
    fn normalize_agent_args(mut args: Value, parent_depth: usize) -> Value {
        let Some(obj) = args.as_object_mut() else {
            return args;
        };
        let provided = obj
            .get("subagent_type")
            .or(obj.get("subagentType"))
            .cloned();
        if let Some(s) = provided.as_ref().and_then(|v| v.as_str()) {
            let normalized = crate::core::agents::SubagentType::from_name(s)
                .map(|t| t.as_str().to_string())
                .unwrap_or_else(|| s.to_string());
            obj.insert("subagent_type".to_string(), Value::String(normalized));
            obj.remove("subagentType");
        }
        // 总是覆盖：模型可能自己带了一个 `_parent_depth` 进来，那不能算数。
        obj.insert(
            AGENT_PARENT_DEPTH_KEY.to_string(),
            Value::from(parent_depth),
        );
        args
    }

    /// 收集某工具在 schema 里声明为字符串型的参数名。
    ///
    /// schema 是参数类型的唯一事实来源（与 `SubagentType::from_name` 同一
    /// 架构原则），这里只做推导，不维护名单。数组参数经 `items` 下探
    /// （MultiEdit 的 `edits` 就是这种形状）。
    fn declared_string_keys(
        &self,
        original_name: &str,
        canonical_name: &str,
    ) -> std::collections::HashSet<String> {
        let mut keys = std::collections::HashSet::new();
        if let Some(tool) = self
            .tool_registry
            .get_tool(canonical_name)
            .or_else(|| self.tool_registry.get_tool(original_name))
        {
            Self::collect_string_typed_keys(&tool.parameter_schema(), &mut keys);
        }
        keys
    }

    /// 递归收集 schema 里声明为 `"type": "string"` 的参数名。
    ///
    /// anyOf/oneOf 不展开 —— 有组合类型的参数本来就不该被数字化改写，
    /// 拿不准时保持字符串是安全方向。
    fn collect_string_typed_keys(schema: &Value, out: &mut std::collections::HashSet<String>) {
        let Some(obj) = schema.as_object() else {
            return;
        };
        if let Some(Value::Object(props)) = obj.get("properties") {
            for (key, sub) in props {
                if sub.get("type").and_then(Value::as_str) == Some("string") {
                    out.insert(key.clone());
                } else {
                    Self::collect_string_typed_keys(sub, out);
                }
            }
        }
        if let Some(items) = obj.get("items") {
            Self::collect_string_typed_keys(items, out);
        }
    }

    /// 递归遍历 JSON args，把字符串数字转为真正的数字类型。
    ///
    /// `protected` 里的键保持原样：这些键在 schema 里声明为字符串
    /// （`declared_string_keys`），数字样的值也是文本 —— 例如把 old_string
    /// "42" 换成 "47" 的编辑。转换曾把它们改写成 JSON 数字，随后 serde
    /// 反序列化直接失败，Edit / MultiEdit / SmartEdit 100% 报错。
    /// 没有可用 schema 时集合为空，退化为全量转换（与旧行为一致）。
    fn fix_string_numbers(value: Value, protected: &std::collections::HashSet<String>) -> Value {
        match value {
            Value::Object(map) => {
                let mut new_map = serde_json::Map::new();
                for (k, v) in map {
                    if protected.contains(&k) {
                        new_map.insert(k, v);
                    } else {
                        new_map.insert(k, Self::fix_string_numbers(v, protected));
                    }
                }
                Value::Object(new_map)
            }
            Value::Array(arr) => Value::Array(
                arr.into_iter()
                    .map(|v| Self::fix_string_numbers(v, protected))
                    .collect(),
            ),
            Value::String(s) => {
                // 尝试解析为 u64/i64/f64，成功后返回数字类型
                if let Ok(n) = s.parse::<i64>() {
                    Value::Number(serde_json::Number::from(n))
                } else if let Ok(n) = s.parse::<u64>() {
                    Value::Number(serde_json::Number::from(n))
                } else if let Ok(n) = s.parse::<f64>() {
                    if let Some(num) = serde_json::Number::from_f64(n) {
                        Value::Number(num)
                    } else {
                        Value::String(s)
                    }
                } else {
                    Value::String(s)
                }
            }
            other => other,
        }
    }

    fn normalize_replace_args(mut args: Value) -> Value {
        let Some(obj) = args.as_object_mut() else {
            return args;
        };

        Self::copy_string_arg(
            obj,
            "file_path",
            &["file_path", "path", "target_file", "file"],
        );
        Self::copy_string_arg(
            obj,
            "old_string",
            &["old_string", "old_str", "old", "oldString", "old_text"],
        );
        Self::copy_string_arg(
            obj,
            "new_string",
            &["new_string", "new_str", "new", "newString", "new_text"],
        );

        args
    }

    /// 归一化 multi_edit 参数，处理 LLM 常见的参数格式错误
    fn normalize_multi_edit_args(mut args: Value) -> Value {
        // 如果 LLM 错误地使用了 flat 格式（跟 replace 一样），自动包装成 edits 数组
        if args
            .as_object()
            .is_some_and(|obj| obj.contains_key("file_path") && !obj.contains_key("edits"))
        {
            let obj = args.as_object_mut().unwrap();
            // 提取 file_path, old_string, new_string
            let file_path =
                Self::first_string_arg(obj, &["file_path", "path", "target_file", "file"]);
            let old_string = Self::first_string_arg(
                obj,
                &["old_string", "old_str", "old", "oldString", "old_text"],
            );
            let new_string = Self::first_string_arg(
                obj,
                &["new_string", "new_str", "new", "newString", "new_text"],
            );

            if let (Some(file_path), Some(old_string), Some(new_string)) =
                (file_path, old_string, new_string)
            {
                let edit = serde_json::json!({
                    "file_path": file_path,
                    "old_string": old_string,
                    "new_string": new_string,
                });
                args = serde_json::json!({ "edits": [edit] });
            }
            return args;
        }

        // 归一化 edits 数组中每个元素的字段名
        let Some(obj) = args.as_object_mut() else {
            return args;
        };

        if let Some(Value::Array(edits)) = obj.get_mut("edits") {
            for edit in edits.iter_mut() {
                if let Some(edit_obj) = edit.as_object_mut() {
                    Self::copy_string_arg(
                        edit_obj,
                        "file_path",
                        &["file_path", "path", "target_file", "file"],
                    );
                    Self::copy_string_arg(
                        edit_obj,
                        "old_string",
                        &["old_string", "old_str", "old", "oldString", "old_text"],
                    );
                    Self::copy_string_arg(
                        edit_obj,
                        "new_string",
                        &["new_string", "new_str", "new", "newString", "new_text"],
                    );
                }
            }
        }

        args
    }

    fn normalize_search_args(original_name: &str, mut args: Value) -> Value {
        let Some(obj) = args.as_object_mut() else {
            return args;
        };

        Self::copy_string_arg(obj, "query", &["query", "pattern"]);

        if obj.get("search_type").is_none() && matches!(original_name, "Grep") {
            obj.insert("search_type".to_string(), Value::String("text".to_string()));
        }

        if obj.get("regex").is_none() && matches!(original_name, "Grep") {
            obj.insert("regex".to_string(), Value::Bool(true));
        }

        // path 已由 Grep 实现解析成 walker 根，不能再按进程 cwd 生成 include。
        // 旧 include/file_pattern 参数也交给工具按同一个绑定根处理。
        args
    }

    fn copy_string_arg(
        obj: &mut serde_json::Map<String, Value>,
        target_key: &str,
        candidate_keys: &[&str],
    ) {
        if obj.get(target_key).and_then(|v| v.as_str()).is_some() {
            return;
        }

        if let Some(value) = Self::first_string_arg(obj, candidate_keys) {
            obj.insert(target_key.to_string(), Value::String(value));
        }
    }

    fn first_string_arg(
        obj: &serde_json::Map<String, Value>,
        candidate_keys: &[&str],
    ) -> Option<String> {
        candidate_keys.iter().find_map(|key| {
            obj.get(*key)
                .and_then(|value| value.as_str())
                .map(|value| value.to_string())
                .filter(|value| !value.trim().is_empty())
        })
    }

    /// 获取最大工具并发数（从环境变量读取，默认10）
    fn max_tool_concurrency() -> usize {
        std::env::var("STAR_MAX_TOOL_CONCURRENCY")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(10)
            .max(1) // 至少1个并发
    }

    /// 工具批次执行策略：`sequence` 按模型给出的顺序逐个执行；其他值保持
    /// 现有的只读分组并行 / 写工具串行行为。
    fn is_sequence_execution() -> bool {
        matches!(
            std::env::var("STAR_TOOL_EXECUTION_MODE")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "sequence" | "serial" | "sequential"
        )
    }

    /// 串行模式下前一条失败后是否中止后续工具；默认中止，便于依赖顺序和
    /// 确定性回放。设为 `continue` 则失败后继续执行剩余工具。
    fn sequence_abort_on_failure() -> bool {
        std::env::var("STAR_SEQUENCE_ON_FAILURE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
            != "continue"
    }

    pub async fn execute_batch(
        &self,
        tool_calls: Vec<StarToolCall>,
        update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
        abort_signal: Option<tokio_util::sync::CancellationToken>,
    ) -> Vec<ToolResult> {
        self.execute_batch_with_events(tool_calls, update_output, abort_signal, |_| {}, |_, _| {})
            .await
    }

    /// 在实际调度与完成时通知调用方，返回值始终与输入顺序一一对应。
    pub(super) async fn execute_batch_with_events(
        &self,
        tool_calls: Vec<StarToolCall>,
        update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
        abort_signal: Option<tokio_util::sync::CancellationToken>,
        started: impl Fn(&StarToolCall) + Sync,
        finished: impl Fn(&StarToolCall, &ToolResult) + Sync,
    ) -> Vec<ToolResult> {
        let execute = async |call: &StarToolCall| {
            started(call);
            let result = self
                .execute(call, update_output.clone(), abort_signal.clone())
                .await;
            finished(call, &result);
            result
        };
        if Self::is_sequence_execution() {
            let abort_on_failure = Self::sequence_abort_on_failure();
            let mut results = Vec::with_capacity(tool_calls.len());
            let mut aborted = false;
            for call in tool_calls {
                if aborted {
                    results.push(crate::types::ToolResult {
                        success: false,
                        output: None,
                        error: Some("skipped: earlier tool failed in sequence mode".to_string()),
                        data: None,
                        llm_content: None,
                    });
                    continue;
                }
                let result = execute(&call).await;
                if abort_on_failure && !result.success {
                    aborted = true;
                }
                results.push(result);
            }
            return results;
        }

        let mut tool_calls_with_index: Vec<(usize, StarToolCall)> =
            tool_calls.into_iter().enumerate().collect();
        let mut groups: Vec<Vec<(usize, StarToolCall)>> = Vec::new();

        if tool_calls_with_index.is_empty() {
            return Vec::new();
        }

        let first = tool_calls_with_index.remove(0);
        let mut current_group = vec![first];
        let mut is_current_group_readonly =
            self.is_tool_read_only(&current_group[0].1.function.name);

        for (index, call) in tool_calls_with_index {
            let is_readonly = self.is_tool_read_only(&call.function.name);

            if is_readonly == is_current_group_readonly {
                current_group.push((index, call));
            } else {
                groups.push(current_group);
                current_group = vec![(index, call)];
                is_current_group_readonly = is_readonly;
            }
        }
        groups.push(current_group);

        let max_concurrency = Self::max_tool_concurrency();
        let mut final_results: Vec<(usize, ToolResult)> = Vec::new();

        for group in groups {
            if group.is_empty() {
                continue;
            }
            let is_readonly = self.is_tool_read_only(&group[0].1.function.name);

            if is_readonly && group.len() > 1 {
                // Parallel execution for read-only tools with concurrency limit
                use futures::future::join_all;

                // Split into chunks of max_concurrency size
                for chunk in group.chunks(max_concurrency) {
                    let futures = chunk
                        .iter()
                        .map(|(index, call)| async { (*index, execute(call).await) });
                    let results = join_all(futures).await;
                    final_results.extend(results);
                }
            } else {
                // Sequential execution for write tools
                for (index, call) in group {
                    let result = execute(&call).await;
                    final_results.push((index, result));
                }
            }
        }

        final_results.sort_by_key(|k| k.0);
        final_results.into_iter().map(|(_, v)| v).collect()
    }
}

// ── Schema pruning helpers ───────────────────────────────────────────

const DEFAULT_TOOL_DESCRIPTION_MAX_CHARS: usize = 160;
const DEFAULT_TOOL_PARAM_DESCRIPTION_MAX_CHARS: usize = 120;
const DEFAULT_TOOL_SCHEMA_DEPTH: usize = 4;

fn normalize_tool_text(input: &str, max_chars: usize) -> String {
    let compact = input.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= max_chars {
        return compact;
    }

    let mut out = compact.chars().take(max_chars).collect::<String>();
    out.push_str("...");
    out
}

fn tool_description_max_chars() -> usize {
    std::env::var("STAR_TOOL_DESCRIPTION_MAX_CHARS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_TOOL_DESCRIPTION_MAX_CHARS)
        .max(48)
}

fn tool_param_description_max_chars() -> usize {
    std::env::var("STAR_TOOL_PARAM_DESCRIPTION_MAX_CHARS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_TOOL_PARAM_DESCRIPTION_MAX_CHARS)
        .max(32)
}

fn prune_schema_value(value: &Value, depth: usize, max_desc_chars: usize) -> Value {
    if depth == 0 {
        return match value {
            Value::Object(map) => {
                let mut out = serde_json::Map::new();
                if let Some(value_type) = map.get("type") {
                    out.insert("type".to_string(), value_type.clone());
                }
                if let Some(description) = map.get("description").and_then(|v| v.as_str()) {
                    out.insert(
                        "description".to_string(),
                        Value::String(normalize_tool_text(description, max_desc_chars)),
                    );
                }
                Value::Object(out)
            }
            _ => value.clone(),
        };
    }

    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();

            if let Some(value_type) = map.get("type") {
                out.insert("type".to_string(), value_type.clone());
            }

            if let Some(description) = map.get("description").and_then(|v| v.as_str()) {
                let normalized = normalize_tool_text(description, max_desc_chars);
                if !normalized.is_empty() {
                    out.insert("description".to_string(), Value::String(normalized));
                }
            }

            if let Some(format) = map.get("format").and_then(|v| v.as_str()) {
                out.insert("format".to_string(), Value::String(format.to_string()));
            }

            for key in [
                "enum",
                "const",
                "minItems",
                "maxItems",
                "uniqueItems",
                "minimum",
                "maximum",
                "exclusiveMinimum",
                "exclusiveMaximum",
                "multipleOf",
                "minLength",
                "maxLength",
                "pattern",
            ] {
                if let Some(constraint) = map.get(key) {
                    out.insert(key.to_owned(), constraint.clone());
                }
            }

            if let Some(items) = map.get("items") {
                out.insert(
                    "items".to_string(),
                    prune_schema_value(items, depth.saturating_sub(1), max_desc_chars),
                );
            }

            if let Some(properties) = map.get("properties").and_then(|v| v.as_object()) {
                let mut pruned_properties = serde_json::Map::new();
                for (key, property_schema) in properties {
                    pruned_properties.insert(
                        key.clone(),
                        prune_schema_value(
                            property_schema,
                            depth.saturating_sub(1),
                            max_desc_chars,
                        ),
                    );
                }
                if !pruned_properties.is_empty() {
                    out.insert("properties".to_string(), Value::Object(pruned_properties));
                }
            }

            if let Some(required) = map.get("required").and_then(|v| v.as_array()) {
                out.insert("required".to_string(), Value::Array(required.clone()));
            }

            if let Some(additional_properties) = map.get("additionalProperties") {
                let pruned = match additional_properties {
                    Value::Bool(value) => Value::Bool(*value),
                    Value::Object(_) => prune_schema_value(
                        additional_properties,
                        depth.saturating_sub(1),
                        max_desc_chars,
                    ),
                    _ => Value::Bool(true),
                };
                out.insert("additionalProperties".to_string(), pruned);
            }

            for key in ["anyOf", "oneOf", "allOf"] {
                if let Some(variants) = map.get(key).and_then(|v| v.as_array()) {
                    out.insert(
                        key.to_string(),
                        Value::Array(
                            variants
                                .iter()
                                .map(|variant| {
                                    prune_schema_value(
                                        variant,
                                        depth.saturating_sub(1),
                                        max_desc_chars,
                                    )
                                })
                                .collect(),
                        ),
                    );
                }
            }

            Value::Object(out)
        }
        Value::Array(values) => Value::Array(
            values
                .iter()
                .take(16)
                .map(|value| prune_schema_value(value, depth.saturating_sub(1), max_desc_chars))
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn compact_tool_definition(mut tool: StarTool) -> StarTool {
    let tool_description_limit = tool_description_max_chars();
    let param_description_limit = tool_param_description_max_chars();

    tool.function.description =
        normalize_tool_text(&tool.function.description, tool_description_limit);
    tool.function.parameters.properties = tool
        .function
        .parameters
        .properties
        .into_iter()
        .map(|(key, value)| {
            (
                key,
                prune_schema_value(&value, DEFAULT_TOOL_SCHEMA_DEPTH, param_description_limit),
            )
        })
        .collect();
    tool
}

// ── MCP management tools ─────────────────────────────────────────────

fn mcp_management_tools() -> [StarTool; 10] {
    [
        StarTool {
            tool_type: "function".to_string(),
            function: crate::types::StarToolFunction {
                name: "McpListServers".to_string(),
                description: "List MCP servers currently configured".to_string(),
                parameters: crate::types::StarToolParameters {
                    param_type: "object".to_string(),
                    properties: HashMap::new(),
                    required: vec![],
                },
            },
        },
        StarTool {
            tool_type: "function".to_string(),
            function: crate::types::StarToolFunction {
                name: "McpListTools".to_string(),
                description: "List tools for an MCP server (returns mcp__<server>__<tool>)"
                    .to_string(),
                parameters: crate::types::StarToolParameters {
                    param_type: "object".to_string(),
                    properties: {
                        let mut props = HashMap::new();
                        props.insert(
                            "server".to_string(),
                            serde_json::json!({
                                "type": "string",
                                "description": "MCP server name"
                            }),
                        );
                        props
                    },
                    required: vec!["server".to_string()],
                },
            },
        },
        StarTool {
            tool_type: "function".to_string(),
            function: crate::types::StarToolFunction {
                name: "McpToolInfo".to_string(),
                description: "Get schema/description for a tool in an MCP server".to_string(),
                parameters: crate::types::StarToolParameters {
                    param_type: "object".to_string(),
                    properties: {
                        let mut props = HashMap::new();
                        props.insert(
                            "server".to_string(),
                            serde_json::json!({
                                "type": "string",
                                "description": "MCP server name"
                            }),
                        );
                        props.insert(
                            "tool".to_string(),
                            serde_json::json!({
                                "type": "string",
                                "description": "Tool name in server (without mcp__ prefix)"
                            }),
                        );
                        props
                    },
                    required: vec!["server".to_string(), "tool".to_string()],
                },
            },
        },
        StarTool {
            tool_type: "function".to_string(),
            function: crate::types::StarToolFunction {
                name: "McpSearchTools".to_string(),
                description: "Search MCP tools by keyword across servers".to_string(),
                parameters: crate::types::StarToolParameters {
                    param_type: "object".to_string(),
                    properties: {
                        let mut props = HashMap::new();
                        props.insert(
                            "query".to_string(),
                            serde_json::json!({
                                "type": "string",
                                "description": "Keyword"
                            }),
                        );
                        props.insert(
                            "server".to_string(),
                            serde_json::json!({
                                "type": "string",
                                "description": "Optional server filter"
                            }),
                        );
                        props
                    },
                    required: vec!["query".to_string()],
                },
            },
        },
        StarTool {
            tool_type: "function".to_string(),
            function: crate::types::StarToolFunction {
                name: "McpRestartServer".to_string(),
                description: "Restart one MCP server and refresh tools".to_string(),
                parameters: crate::types::StarToolParameters {
                    param_type: "object".to_string(),
                    properties: {
                        let mut props = HashMap::new();
                        props.insert(
                            "server".to_string(),
                            serde_json::json!({
                                "type": "string",
                                "description": "MCP server name"
                            }),
                        );
                        props
                    },
                    required: vec!["server".to_string()],
                },
            },
        },
        StarTool {
            tool_type: "function".to_string(),
            function: crate::types::StarToolFunction {
                name: "McpRefresh".to_string(),
                description: "Re-discover MCP servers and refresh tool cache".to_string(),
                parameters: crate::types::StarToolParameters {
                    param_type: "object".to_string(),
                    properties: HashMap::new(),
                    required: vec![],
                },
            },
        },
        StarTool {
            tool_type: "function".to_string(),
            function: crate::types::StarToolFunction {
                name: "McpListResources".to_string(),
                description: "列出 MCP 服务器的资源列表 (List resources for an MCP server)"
                    .to_string(),
                parameters: crate::types::StarToolParameters {
                    param_type: "object".to_string(),
                    properties: {
                        let mut props = HashMap::new();
                        props.insert(
                            "server".to_string(),
                            serde_json::json!({
                                "type": "string",
                                "description": "MCP server name"
                            }),
                        );
                        props
                    },
                    required: vec!["server".to_string()],
                },
            },
        },
        StarTool {
            tool_type: "function".to_string(),
            function: crate::types::StarToolFunction {
                name: "McpReadResource".to_string(),
                description: "读取 MCP 服务器上的资源内容 (Read a resource from an MCP server)"
                    .to_string(),
                parameters: crate::types::StarToolParameters {
                    param_type: "object".to_string(),
                    properties: {
                        let mut props = HashMap::new();
                        props.insert(
                            "server".to_string(),
                            serde_json::json!({
                                "type": "string",
                                "description": "MCP server name"
                            }),
                        );
                        props.insert(
                            "uri".to_string(),
                            serde_json::json!({
                                "type": "string",
                                "description": "Resource URI to read"
                            }),
                        );
                        props
                    },
                    required: vec!["server".to_string(), "uri".to_string()],
                },
            },
        },
        StarTool {
            tool_type: "function".to_string(),
            function: crate::types::StarToolFunction {
                name: "McpListPrompts".to_string(),
                description: "列出 MCP 服务器的提示模板列表 (List prompt templates for an MCP server)"
                    .to_string(),
                parameters: crate::types::StarToolParameters {
                    param_type: "object".to_string(),
                    properties: {
                        let mut props = HashMap::new();
                        props.insert(
                            "server".to_string(),
                            serde_json::json!({
                                "type": "string",
                                "description": "MCP server name"
                            }),
                        );
                        props
                    },
                    required: vec!["server".to_string()],
                },
            },
        },
        StarTool {
            tool_type: "function".to_string(),
            function: crate::types::StarToolFunction {
                name: "McpGetPrompt".to_string(),
                description:
                    "获取 MCP 服务器的提示模板 (Get a prompt template from an MCP server with optional arguments)"
                        .to_string(),
                parameters: crate::types::StarToolParameters {
                    param_type: "object".to_string(),
                    properties: {
                        let mut props = HashMap::new();
                        props.insert(
                            "server".to_string(),
                            serde_json::json!({
                                "type": "string",
                                "description": "MCP server name"
                            }),
                        );
                        props.insert(
                            "prompt".to_string(),
                            serde_json::json!({
                                "type": "string",
                                "description": "Prompt template name"
                            }),
                        );
                        props.insert(
                            "arguments".to_string(),
                            serde_json::json!({
                                "type": "object",
                                "description": "Optional arguments for the prompt template"
                            }),
                        );
                        props
                    },
                    required: vec!["server".to_string(), "prompt".to_string()],
                },
            },
        },
    ]
}

fn is_mcp_management_tool(name: &str) -> bool {
    matches!(
        name,
        "McpListServers"
            | "McpListTools"
            | "McpToolInfo"
            | "McpSearchTools"
            | "McpRestartServer"
            | "McpRefresh"
            | "McpListResources"
            | "McpReadResource"
            | "McpListPrompts"
            | "McpGetPrompt"
    )
}

async fn execute_mcp_management_tool(
    tool_registry: &Arc<ToolRegistry>,
    name: &str,
    args: &Value,
) -> ToolResult {
    let config = tool_registry.get_config();
    let Some(mcp_manager) = config.runtime_mcp_manager() else {
        return ToolResult {
            success: false,
            output: None,
            error: Some("MCP not initialized".to_string()),
            data: None,
            llm_content: None,
        };
    };

    let require_str = |key: &str| -> Result<String, ToolResult> {
        let value = args
            .get(key)
            .and_then(|v| v.as_str())
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        if value.is_empty() {
            Err(ToolResult {
                success: false,
                output: None,
                error: Some(format!("Missing required argument: {}", key)),
                data: None,
                llm_content: None,
            })
        } else {
            Ok(value)
        }
    };

    match name {
        "McpListServers" => {
            let servers = mcp_manager.list_server_names().await;
            ToolResult {
                success: true,
                output: Some(servers.join("\n")),
                error: None,
                data: Some(serde_json::json!(servers)),
                llm_content: None,
            }
        }
        "McpListTools" => {
            let server = match require_str("server") {
                Ok(v) => v,
                Err(err) => return err,
            };
            match mcp_manager.list_tools(&server).await {
                Ok(tools) => {
                    let names: Vec<String> = tools
                        .iter()
                        .map(|t| crate::core::mcp::mcp_tool_name(&server, &t.name))
                        .collect();
                    ToolResult {
                        success: true,
                        output: Some(names.join("\n")),
                        error: None,
                        data: Some(serde_json::json!(tools)),
                        llm_content: None,
                    }
                }
                Err(e) => ToolResult {
                    success: false,
                    output: None,
                    error: Some(e.to_string()),
                    data: None,
                    llm_content: None,
                },
            }
        }
        "McpToolInfo" => {
            let server = match require_str("server") {
                Ok(v) => v,
                Err(err) => return err,
            };
            let tool = match require_str("tool") {
                Ok(v) => v,
                Err(err) => return err,
            };
            match mcp_manager.list_tools(&server).await {
                Ok(tools) => match tools.into_iter().find(|t| t.name == tool) {
                    Some(t) => {
                        let payload = serde_json::json!({
                            "server": server,
                            "tool": t.name,
                            "description": t.description,
                            "inputSchema": t.input_schema
                        });
                        ToolResult {
                            success: true,
                            output: Some(
                                serde_json::to_string_pretty(&payload)
                                    .unwrap_or_else(|_| payload.to_string()),
                            ),
                            error: None,
                            data: Some(payload),
                            llm_content: None,
                        }
                    }
                    None => ToolResult {
                        success: false,
                        output: None,
                        error: Some(format!("Tool {} not found in server {}", tool, server)),
                        data: None,
                        llm_content: None,
                    },
                },
                Err(e) => ToolResult {
                    success: false,
                    output: None,
                    error: Some(e.to_string()),
                    data: None,
                    llm_content: None,
                },
            }
        }
        "McpSearchTools" => {
            let query = match require_str("query") {
                Ok(v) => v.to_lowercase(),
                Err(err) => return err,
            };
            let server_filter = args
                .get("server")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            let mut hits = Vec::new();
            let mut errors = Vec::new();
            let servers = mcp_manager.list_server_names().await;
            for server in servers {
                if let Some(ref filter) = server_filter {
                    if !server.contains(filter) {
                        continue;
                    }
                }

                match mcp_manager.list_tools(&server).await {
                    Ok(tools) => {
                        for tool in tools {
                            let n = tool.name.to_lowercase();
                            let d = tool.description.to_lowercase();
                            if n.contains(&query) || d.contains(&query) {
                                hits.push(serde_json::json!({
                                    "server": server,
                                    "tool": tool.name,
                                    "description": tool.description,
                                    "fullName": crate::core::mcp::mcp_tool_name(&server, &tool.name),
                                }));
                            }
                        }
                    }
                    Err(e) => {
                        errors.push(serde_json::json!({
                            "server": server,
                            "error": e.to_string(),
                        }));
                    }
                }
            }

            let payload = serde_json::json!({
                "query": query,
                "hits": hits,
                "errors": errors,
            });
            ToolResult {
                success: true,
                output: Some(
                    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string()),
                ),
                error: None,
                data: Some(payload),
                llm_content: None,
            }
        }
        "McpRestartServer" => {
            let server = match require_str("server") {
                Ok(v) => v,
                Err(err) => return err,
            };
            match mcp_manager.restart_server(&server).await {
                Ok(()) => {
                    let tools = mcp_manager
                        .get_cached_tools(&server)
                        .await
                        .unwrap_or_default();
                    let names: Vec<String> = tools
                        .iter()
                        .map(|t| crate::core::mcp::mcp_tool_name(&server, &t.name))
                        .collect();
                    let payload = serde_json::json!({
                        "server": server,
                        "toolCount": names.len(),
                        "tools": names,
                    });
                    ToolResult {
                        success: true,
                        output: Some(
                            serde_json::to_string_pretty(&payload)
                                .unwrap_or_else(|_| payload.to_string()),
                        ),
                        error: None,
                        data: Some(payload),
                        llm_content: None,
                    }
                }
                Err(e) => ToolResult {
                    success: false,
                    output: None,
                    error: Some(e.to_string()),
                    data: None,
                    llm_content: None,
                },
            }
        }
        "McpRefresh" => {
            match crate::tools::mcp_tool::refresh_runtime(
                &mcp_manager,
                Some(tool_registry),
                &config.project_root(),
            )
            .await
            {
                Ok(()) => ToolResult {
                    success: true,
                    output: Some("MCP tools refreshed".into()),
                    error: None,
                    data: None,
                    llm_content: None,
                },
                Err(error) => ToolResult {
                    success: false,
                    output: None,
                    error: Some(error.to_string()),
                    data: None,
                    llm_content: None,
                },
            }
        }
        "McpListResources" => {
            let server = match require_str("server") {
                Ok(v) => v,
                Err(err) => return err,
            };
            match mcp_manager.list_resources(&server).await {
                Ok(resources) => {
                    let text = resources
                        .iter()
                        .map(|r| format!("{} ({})", r.uri, r.name))
                        .collect::<Vec<_>>()
                        .join("\n");
                    ToolResult {
                        success: true,
                        output: Some(if text.is_empty() {
                            "(no resources)".to_string()
                        } else {
                            text
                        }),
                        error: None,
                        data: Some(serde_json::json!(resources)),
                        llm_content: None,
                    }
                }
                Err(e) => ToolResult {
                    success: false,
                    output: None,
                    error: Some(e.to_string()),
                    data: None,
                    llm_content: None,
                },
            }
        }
        "McpReadResource" => {
            let server = match require_str("server") {
                Ok(v) => v,
                Err(err) => return err,
            };
            let uri = match require_str("uri") {
                Ok(v) => v,
                Err(err) => return err,
            };
            match mcp_manager.read_resource(&server, &uri).await {
                Ok(contents) => {
                    let text = contents
                        .iter()
                        .filter_map(|c| c.text.as_deref())
                        .collect::<Vec<_>>()
                        .join("\n");
                    ToolResult {
                        success: true,
                        output: Some(text),
                        error: None,
                        data: Some(serde_json::json!(contents)),
                        llm_content: None,
                    }
                }
                Err(e) => ToolResult {
                    success: false,
                    output: None,
                    error: Some(e.to_string()),
                    data: None,
                    llm_content: None,
                },
            }
        }
        "McpListPrompts" => {
            let server = match require_str("server") {
                Ok(v) => v,
                Err(err) => return err,
            };
            match mcp_manager.list_prompts(&server).await {
                Ok(prompts) => {
                    let text = prompts
                        .iter()
                        .map(|p| {
                            let desc = p.description.as_deref().unwrap_or("");
                            if desc.is_empty() {
                                p.name.clone()
                            } else {
                                format!("{}: {}", p.name, desc)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    ToolResult {
                        success: true,
                        output: Some(if text.is_empty() {
                            "(no prompts)".to_string()
                        } else {
                            text
                        }),
                        error: None,
                        data: Some(serde_json::json!(prompts)),
                        llm_content: None,
                    }
                }
                Err(e) => ToolResult {
                    success: false,
                    output: None,
                    error: Some(e.to_string()),
                    data: None,
                    llm_content: None,
                },
            }
        }
        "McpGetPrompt" => {
            let server = match require_str("server") {
                Ok(v) => v,
                Err(err) => return err,
            };
            let prompt = match require_str("prompt") {
                Ok(v) => v,
                Err(err) => return err,
            };
            let prompt_args = args.get("arguments").cloned();
            match mcp_manager.get_prompt(&server, &prompt, prompt_args).await {
                Ok(result) => {
                    let text = serde_json::to_string_pretty(&result)
                        .unwrap_or_else(|_| result.to_string());
                    ToolResult {
                        success: true,
                        output: Some(text),
                        error: None,
                        data: Some(result),
                        llm_content: None,
                    }
                }
                Err(e) => ToolResult {
                    success: false,
                    output: None,
                    error: Some(e.to_string()),
                    data: None,
                    llm_content: None,
                },
            }
        }
        _ => ToolResult {
            success: false,
            output: None,
            error: Some(format!("Unknown MCP management tool: {}", name)),
            data: None,
            llm_content: None,
        },
    }
}

async fn execute_mcp_dynamic_tool(
    tool_registry: &Arc<ToolRegistry>,
    name: &str,
    args: &Value,
    signal: Option<&tokio_util::sync::CancellationToken>,
) -> ToolResult {
    let config = tool_registry.get_config();
    let Some(mcp_manager) = config.runtime_mcp_manager() else {
        return ToolResult {
            success: false,
            output: None,
            error: Some("MCP not initialized".to_string()),
            data: None,
            llm_content: None,
        };
    };

    // 拆名必须走 `core::mcp` 的唯一入口，并且在**有注册表的地方**按注册表
    // 消歧：普通 server 真叫 `plugin_x_y` 时，前缀猜名会错还原成
    // `plugin:x:y`（见 docs/archive/mcp-plugin-skill-line-issues.zh-CN.md §2 P0-1
    // / P0-2）—— manager 的 `split_mcp_tool_name` 谁在册用谁。
    let Some((server, tool)) = mcp_manager.split_mcp_tool_name(name).await else {
        return ToolResult {
            success: false,
            output: None,
            error: Some(format!("Invalid MCP tool name: {}", name)),
            data: None,
            llm_content: None,
        };
    };

    let arg_payload = if args.is_null() {
        serde_json::json!({})
    } else {
        args.clone()
    };

    let result = crate::tools::mcp_tool::call_registered(
        &mcp_manager,
        &server,
        &tool,
        arg_payload,
        signal,
        Some(&config),
        None,
    )
    .await;

    match result {
        Ok(value) => {
            let output = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
            let is_error = value
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            ToolResult {
                success: !is_error,
                output: if is_error { None } else { Some(output.clone()) },
                error: if is_error { Some(output) } else { None },
                data: Some(value),
                llm_content: None,
            }
        }
        Err(e) => ToolResult {
            success: false,
            output: None,
            error: Some(e.to_string()),
            data: None,
            llm_content: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::ConfigParameters;
    use crate::core::hooks::runner::HookRunContext;
    use crate::core::hooks::store::ManagedHook;
    use crate::core::policy::types::{PolicyEngineConfig, PolicyRule};
    use serde_json::json;
    use std::sync::atomic::Ordering;

    /// 隔离全局/项目设置与显式 managed 设置的临时环境。
    /// 每个用例只写自己的临时目录，绝不读写真实用户配置。
    struct HooksGateFixture {
        _guard: crate::core::hooks::policy::HooksEnvGuard,
        root: tempfile::TempDir,
        global_dir: tempfile::TempDir,
        managed_path: std::path::PathBuf,
        log_path: std::path::PathBuf,
    }

    impl HooksGateFixture {
        fn new() -> Self {
            let guard = crate::core::hooks::policy::HooksEnvGuard::install();
            let root = tempfile::tempdir().unwrap();
            // 项目级 hooks 默认拒绝：测试夹具显式信任该临时项目目录。
            crate::core::config::trusted_folders::mark_dir_trusted_for_test(root.path());
            std::fs::create_dir_all(root.path().join(".star")).unwrap();
            let global_dir = tempfile::tempdir().unwrap();
            let managed_path = global_dir.path().join("managed-settings.json");
            let log_path = root.path().join("pretooluse.log");
            std::env::set_var("STAR_CONFIG_DIR", global_dir.path());
            std::env::set_var("STAR_HOOKS_MANAGED_SETTINGS_FILE", &managed_path);
            // 测试进程自身带了一份 HooksGateFixture 全局配置；它只对本进程生效，
            // 不应被当前工作台的任何配置文件串进隔离用例。
            std::fs::write(global_dir.path().join("settings.json"), "{}").unwrap();
            std::fs::write(root.path().join(".star/settings.json"), "{}").unwrap();
            Self {
                _guard: guard,
                root,
                global_dir,
                managed_path,
                log_path,
            }
        }

        fn write_global(&self, body: &str) {
            std::fs::write(self.global_dir.path().join("settings.json"), body).unwrap();
        }

        fn write_project(&self, name: &str, body: &str) {
            std::fs::write(self.root.path().join(".star").join(name), body).unwrap();
        }

        fn write_managed(&self, body: &str) {
            std::fs::write(&self.managed_path, body).unwrap();
        }

        fn hook_command(&self, tag: &str) -> String {
            let log = self.log_path.to_string_lossy().replace('\\', "/");
            if cfg!(windows) {
                // shell form 走 `cmd /C`，内层不能再嵌双引号：Rust 传参会转义成
                // `\"`，cmd 不识别。无引号的 -Command 串配合单引号路径即可。
                format!("powershell -NoProfile -NonInteractive -Command Add-Content -LiteralPath '{log}' -Value '{tag}'")
            } else {
                format!("echo {tag} >> \"{log}\"")
            }
        }

        fn hook_args(&self, tag: &str) -> Option<Vec<String>> {
            if !cfg!(windows) {
                return None;
            }
            let log = self.log_path.to_string_lossy().replace('\\', "/");
            Some(vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                format!("Add-Content -LiteralPath '{log}' -Value '{tag}'"),
            ])
        }

        fn marker_handler(&self, tag: &str) -> Value {
            let mut handler = serde_json::json!({
                "type": "command",
                "command": "powershell"
            });
            if let Some(args) = self.hook_args(tag) {
                handler["args"] = serde_json::json!(args);
            } else {
                handler["command"] = serde_json::json!(self.hook_command(tag));
            }
            handler
        }

        fn decision_handler(&self, tag: &str, output: &str) -> Value {
            let log = self.log_path.to_string_lossy().replace('\\', "/");
            if cfg!(windows) {
                serde_json::json!({
                    "type": "command",
                    "command": "powershell",
                    "args": [
                        "-NoProfile", "-NonInteractive", "-Command",
                        format!(
                            "Add-Content -LiteralPath '{log}' -Value '{tag}'; Write-Output '{output}'"
                        )
                    ]
                })
            } else {
                serde_json::json!({
                    "type": "command",
                    "command": format!(
                        "echo {tag} >> '{log}'; printf '%s' '{output}'"
                    )
                })
            }
        }

        fn pretooluse_hooks(&self, tag: &str) -> Value {
            serde_json::json!({
                "PreToolUse": [{ "matcher": "CountingTool",
                    "hooks": [self.marker_handler(tag)] }]
            })
        }

        fn pretooluse_settings(&self, tag: &str) -> String {
            serde_json::json!({ "hooks": self.pretooluse_hooks(tag) }).to_string()
        }

        fn marker_hook(&self, tag: &str) -> ManagedHook {
            let handler = self.marker_handler(tag);
            serde_json::from_value(serde_json::json!({
                "name": format!("definition-{tag}"),
                "event": "PreToolUse",
                "command": handler["command"],
                "args": handler.get("args"),
                "timeout_secs": 10,
                "blocking": false,
                "enabled": true,
                "created_at": 0,
                "updated_at": 0,
                "matcher": "CountingTool"
            }))
            .unwrap()
        }

        fn install_pretooluse_hook(&self) {
            self.write_project("settings.json", &self.pretooluse_settings("project"));
        }

        fn install_plugin_hook(&self) {
            let plugin_command = self.hook_command("plugin");
            let extensions = self.root.path().join(".star/extensions");
            let plugin_root = extensions.join("gate-plugin");
            let manifest_dir = plugin_root.join(".star-plugin");
            std::fs::create_dir_all(&manifest_dir).unwrap();
            std::fs::write(
                extensions.join("star-extension.json"),
                serde_json::json!({
                    "plugins": [{
                        "name": "gate-plugin",
                        "source": "test",
                        "install_type": "test",
                        "installed_at": 0,
                        "enabled": true,
                        "scope": "project"
                    }]
                })
                .to_string(),
            )
            .unwrap();
            std::fs::write(
                manifest_dir.join("plugin.json"),
                serde_json::json!({
                    "name": "gate-plugin",
                    "hooks": {
                        "PreToolUse": [{ "command": plugin_command }]
                    }
                })
                .to_string(),
            )
            .unwrap();
        }

        fn log_lines(&self) -> Vec<String> {
            std::fs::read_to_string(&self.log_path)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn executor_with_policy(
            &self,
            mut policy: crate::core::policy::types::PolicyEngineConfig,
        ) -> (
            ToolExecutor,
            Arc<MessageBus>,
            Arc<std::sync::atomic::AtomicUsize>,
        ) {
            let mut rules = policy.rules.take().unwrap_or_default();
            let has_explicit_deny = rules.iter().any(|rule| {
                matches!(
                    rule.decision,
                    PolicyDecision::Deny | PolicyDecision::DenyWithReason(_)
                )
            });
            if policy.default_decision.is_none() {
                policy.default_decision = Some(PolicyDecision::Allow);
            }
            if !has_explicit_deny {
                rules.push(PolicyRule {
                    tool_name: Some("CountingTool".into()),
                    args_pattern: None,
                    decision: PolicyDecision::Allow,
                    priority: Some(100),
                    modes: None,
                    allow_redirection: None,
                });
            }
            policy.rules = Some(rules);
            let bus = Arc::new(MessageBus::new(
                crate::core::policy::PolicyEngine::new(policy),
                false,
            ));
            let (executor, runs) = self.executor_with_bus(bus.clone());
            (executor, bus, runs)
        }

        fn executor_with_engine(
            &self,
            engine: crate::core::policy::PolicyEngine,
        ) -> (ToolExecutor, Arc<std::sync::atomic::AtomicUsize>) {
            self.executor_with_bus(Arc::new(MessageBus::new(engine, false)))
        }

        fn executor_with_bus(
            &self,
            bus: Arc<MessageBus>,
        ) -> (ToolExecutor, Arc<std::sync::atomic::AtomicUsize>) {
            let config = Arc::new(Config::new(crate::core::config::ConfigParameters {
                target_dir: self.root.path().to_path_buf(),
                cwd: self.root.path().to_path_buf(),
                ..Default::default()
            }));
            let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let registry = Arc::new(ToolRegistry::new(config.clone()));
            registry.register_tool(Arc::new(CountingTool { runs: runs.clone() }));
            let executor = ToolExecutor::new(
                StarClient::new("", None, None, None, None),
                registry,
                Some(bus),
                config,
            );
            (executor, runs)
        }

        fn executor(
            &self,
        ) -> (
            ToolExecutor,
            Arc<MessageBus>,
            Arc<std::sync::atomic::AtomicUsize>,
        ) {
            self.executor_with_policy(Default::default())
        }
    }

    /// 走真实 PreToolUse 链路：从磁盘加载 hooks（含安全门禁）→ runner 执行 →
    /// 把 hook 决定写入会话账本 → ToolExecutor 门禁消费决定并执行工具。
    async fn run_pre_tool_via_real_path(
        executor: &ToolExecutor,
        call: &StarToolCall,
    ) -> ToolResult {
        let config = executor.config.clone();
        let mut outcome = match crate::agent::hooks::run_pre_tool_hooks_scoped(
            &config,
            "gate test",
            call,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(reason) => return blocked_tool_result(reason),
        };
        match crate::agent::hooks::run_defined_pre_tool_hooks_scoped(
            &config,
            &config.subagent_hooks,
            "gate test",
            call,
        )
        .await
        {
            Ok(defined) => outcome.merge(defined),
            Err(reason) => return blocked_tool_result(reason),
        }
        if let Some(decision) = outcome.permission_decision {
            config.hook_once_ledger.set_permission(&call.id, decision);
        }
        executor.execute(call, None, None).await
    }

    fn blocked_tool_result(reason: String) -> ToolResult {
        ToolResult {
            success: false,
            output: None,
            error: Some(reason),
            data: None,
            llm_content: None,
        }
    }

    fn counted_call(id: &str) -> StarToolCall {
        let mut call = counting_call();
        call.id = id.to_string();
        call
    }

    #[tokio::test]
    async fn pretooluse_gate_defaults_keep_all_hook_sources_running() {
        let fixture = HooksGateFixture::new();
        fixture.write_global(&fixture.pretooluse_settings("global"));
        fixture.write_project("settings.json", &fixture.pretooluse_settings("project"));
        fixture.write_managed(&fixture.pretooluse_settings("managed"));
        fixture.install_plugin_hook();
        let (executor, _bus, runs) = fixture.executor();
        let result = run_pre_tool_via_real_path(&executor, &counted_call("defaults")).await;
        assert!(result.success, "{result:?}");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        let mut lines = fixture.log_lines();
        lines.sort();
        assert_eq!(
            lines,
            vec!["global", "managed", "plugin", "project"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn pretooluse_gate_global_project_precedence_and_non_managed_disable_all() {
        let fixture = HooksGateFixture::new();
        fixture.write_global(
            &json!({
                "disableAllHooks": true,
                "hooks": fixture.pretooluse_hooks("global")
            })
            .to_string(),
        );
        fixture.write_project("settings.json", &fixture.pretooluse_settings("project"));
        fixture.write_managed(&fixture.pretooluse_settings("managed"));

        // 非 managed 层 disableAllHooks 只收紧到 managed-only：managed hook 仍运行。
        let (executor, _bus, runs) = fixture.executor();
        let result = run_pre_tool_via_real_path(&executor, &counted_call("non-managed-true")).await;
        assert!(result.success, "{result:?}");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.log_lines(), vec!["managed".to_string()]);

        // 更高优先级 local 层显式 false 覆盖 global true：所有 hook 恢复运行。
        fixture.write_project("settings.local.json", r#"{"disableAllHooks": false}"#);
        let (executor, _bus, runs) = fixture.executor();
        let result = run_pre_tool_via_real_path(&executor, &counted_call("local-false")).await;
        assert!(result.success, "{result:?}");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        let mut lines = fixture.log_lines();
        lines.sort();
        assert_eq!(
            lines,
            vec!["global", "managed", "managed", "project"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        );

        // 反向：global false + 项目 settings.json true → 项目层 true 生效（仍只跑 managed）。
        fixture.write_global(
            &json!({
                "disableAllHooks": false,
                "hooks": fixture.pretooluse_hooks("global")
            })
            .to_string(),
        );
        fixture.write_project(
            "settings.json",
            &json!({
                "disableAllHooks": true,
                "hooks": fixture.pretooluse_hooks("project")
            })
            .to_string(),
        );
        std::fs::remove_file(fixture.root.path().join(".star/settings.local.json")).unwrap();
        let (executor, _bus, runs) = fixture.executor();
        let result = run_pre_tool_via_real_path(&executor, &counted_call("project-true")).await;
        assert!(result.success, "{result:?}");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        let mut lines = fixture.log_lines();
        lines.sort();
        assert_eq!(
            lines,
            vec!["global", "managed", "managed", "managed", "project"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn pretooluse_gate_managed_only_restricts_plugin_and_project_hooks() {
        let fixture = HooksGateFixture::new();
        fixture.install_plugin_hook();
        fixture.write_global(&fixture.pretooluse_settings("global"));
        fixture.write_project("settings.json", &fixture.pretooluse_settings("project"));
        fixture.write_managed(
            &json!({
                "allowManagedHooksOnly": true,
                "hooks": fixture.pretooluse_hooks("managed")
            })
            .to_string(),
        );
        let (executor, _bus, runs) = fixture.executor();
        let result = run_pre_tool_via_real_path(&executor, &counted_call("managed-only")).await;
        assert!(result.success, "{result:?}");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.log_lines(), vec!["managed".to_string()]);

        // 非 managed 层的显式 false 不能解除 managed 层的 allowManagedHooksOnly。
        fixture.write_project("settings.local.json", r#"{"allowManagedHooksOnly": false}"#);
        let (executor, _bus, runs) = fixture.executor();
        let result =
            run_pre_tool_via_real_path(&executor, &counted_call("managed-only-again")).await;
        assert!(result.success, "{result:?}");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.log_lines(), vec!["managed", "managed"]);

        // 该键只认 managed 层：用户/项目层写 true 不会收紧（更不能屏蔽用户 hook）。
        fixture.write_managed(&fixture.pretooluse_settings("managed"));
        fixture.write_global(
            &json!({
                "allowManagedHooksOnly": true,
                "hooks": fixture.pretooluse_hooks("global")
            })
            .to_string(),
        );
        let (executor, _bus, runs) = fixture.executor();
        let result =
            run_pre_tool_via_real_path(&executor, &counted_call("non-managed-key-ignored")).await;
        assert!(result.success, "{result:?}");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        let mut lines = fixture.log_lines();
        lines.sort();
        assert_eq!(
            lines,
            vec!["global", "managed", "managed", "managed", "plugin", "project"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn pretooluse_gate_managed_disable_all_overrides_everything() {
        let fixture = HooksGateFixture::new();
        fixture.install_plugin_hook();
        fixture.write_global(&fixture.pretooluse_settings("global"));
        fixture.write_project("settings.json", &fixture.pretooluse_settings("project"));
        fixture.write_managed(
            &json!({
                "disableAllHooks": true,
                "hooks": fixture.pretooluse_hooks("managed")
            })
            .to_string(),
        );
        let (executor, _bus, runs) = fixture.executor();
        let result =
            run_pre_tool_via_real_path(&executor, &counted_call("managed-disable-all")).await;
        assert!(
            result.success,
            "disableAllHooks 只停用 hook，不阻止工具执行：{result:?}"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(
            fixture.log_lines().is_empty(),
            "managed disableAllHooks 必须停用全部 hook"
        );

        // 非 managed 层 false 不能恢复被 managed 禁用的 hook。
        fixture.write_project("settings.local.json", r#"{"disableAllHooks": false}"#);
        let (executor, _bus, runs) = fixture.executor();
        let result =
            run_pre_tool_via_real_path(&executor, &counted_call("managed-disable-all-again")).await;
        assert!(result.success, "{result:?}");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(fixture.log_lines().is_empty());
    }

    #[tokio::test]
    async fn pretooluse_gate_malformed_and_unreadable_config_fail_closed() {
        // 1) 类型错误 / 坏 JSON 都必须在真实 PreToolUse 入口被拦下（工具不执行、hook 不执行）。
        for body in [
            r#"{"disableAllHooks": "true"}"#,
            r#"{"allowManagedHooksOnly": 1}"#,
            "{broken",
            "[]",
        ] {
            let fixture = HooksGateFixture::new();
            fixture.install_pretooluse_hook();
            fixture.write_global(body);
            let (executor, _bus, runs) = fixture.executor();
            let result = run_pre_tool_via_real_path(&executor, &counted_call("bad-global")).await;
            assert!(
                !result.success,
                "坏配置 {body} 必须 fail-closed：{result:?}"
            );
            let error = result.error.clone().unwrap_or_default();
            let global_settings = fixture.global_dir.path().join("settings.json");
            assert!(
                error.contains("fail-closed")
                    && error.contains(&global_settings.display().to_string())
                    && (error.contains("disableAllHooks")
                        || error.contains("allowManagedHooksOnly")
                        || error.contains("JSON")),
                "诊断应说明 fail-closed、文件与原因：{error}"
            );
            assert_eq!(runs.load(Ordering::SeqCst), 0, "失败配置不得执行工具");
            assert!(fixture.log_lines().is_empty(), "失败配置不得执行任何 hook");
        }

        // 2) 项目层坏值同样 fail-closed（不只是全局层）。
        {
            let fixture = HooksGateFixture::new();
            fixture.install_pretooluse_hook();
            fixture.write_project("settings.local.json", r#"{"disableAllHooks": "yes"}"#);
            let (executor, _bus, runs) = fixture.executor();
            let result = run_pre_tool_via_real_path(&executor, &counted_call("bad-local")).await;
            assert!(!result.success, "{result:?}");
            let error = result.error.unwrap_or_default();
            assert!(
                error.contains("fail-closed") && error.contains("disableAllHooks"),
                "{error}"
            );
            assert_eq!(runs.load(Ordering::SeqCst), 0);
            assert!(fixture.log_lines().is_empty());
        }

        // 3) 不可读的 managed 设置同样 fail-closed（以目录冒充文件，跨平台且不受 root 影响）。
        {
            let fixture = HooksGateFixture::new();
            fixture.install_pretooluse_hook();
            fixture.write_global(r#"{"disableAllHooks": false}"#);
            std::fs::create_dir_all(&fixture.managed_path).unwrap();
            let (executor, _bus, runs) = fixture.executor();
            let result =
                run_pre_tool_via_real_path(&executor, &counted_call("unreadable-managed")).await;
            assert!(!result.success, "不可读配置必须 fail-closed：{result:?}");
            let error = result.error.unwrap_or_default();
            assert!(
                error.contains("fail-closed")
                    && error.contains("cannot read")
                    && error.contains(&fixture.managed_path.display().to_string()),
                "诊断应说明不可读文件：{error}"
            );
            assert_eq!(runs.load(Ordering::SeqCst), 0);
            assert!(fixture.log_lines().is_empty());
        }
    }

    #[tokio::test]
    async fn hook_runner_gates_definition_hooks_and_fails_closed_on_bad_config() {
        let fixture = HooksGateFixture::new();
        let definition = fixture.marker_hook("definition");
        let (executor, _bus, runs) = fixture.executor();
        let _ = runs;
        let config = executor.config.clone();
        let call = counted_call("definition");
        let context = HookRunContext {
            user_message: "gate test".into(),
            status: "before_tool".into(),
            tool_name: Some("CountingTool".into()),
            tool_arguments: Some("{}".into()),
            tool_success: None,
            stop_reason: None,
            stop_hook_active: false,
            tool_call_id: Some(call.id.clone()),
        };

        // 无门禁：定义级 hook 正常执行（它绕过 list_hooks，必须由 runner 放行）。
        let outcome = crate::agent::hooks::run_defined_pre_tool_hooks_scoped(
            &config,
            std::slice::from_ref(&definition),
            "gate test",
            &call,
        )
        .await
        .unwrap();
        assert!(outcome.permission_decision.is_none());
        assert_eq!(fixture.log_lines(), vec!["definition".to_string()]);

        // managed allowManagedHooksOnly：定义级 hook 是非 managed 来源，跳过。
        fixture.write_managed(r#"{"allowManagedHooksOnly": true}"#);
        let _ = crate::agent::hooks::run_defined_pre_tool_hooks_scoped(
            &config,
            std::slice::from_ref(&definition),
            "gate test",
            &call,
        )
        .await
        .unwrap();
        assert_eq!(fixture.log_lines(), vec!["definition".to_string()]);

        // 非 managed disableAllHooks 与 managed disableAllHooks 同样跳过。
        fixture.write_managed("{}");
        fixture.write_project("settings.json", r#"{"disableAllHooks": true}"#);
        let _ = crate::agent::hooks::run_defined_pre_tool_hooks_scoped(
            &config,
            std::slice::from_ref(&definition),
            "gate test",
            &call,
        )
        .await
        .unwrap();
        fixture.write_managed(r#"{"disableAllHooks": true}"#);
        let _ = crate::agent::hooks::run_defined_pre_tool_hooks_scoped(
            &config,
            std::slice::from_ref(&definition),
            "gate test",
            &call,
        )
        .await
        .unwrap();
        assert_eq!(fixture.log_lines(), vec!["definition".to_string()]);

        // 真正 runner 入口在坏配置下返回带诊断的错误，且不执行 hook。
        fixture.write_managed("{}");
        fixture.write_project("settings.json", "{broken");
        let error = crate::core::hooks::runner::run_defined_hooks_scoped(
            fixture.root.path(),
            crate::core::hooks::store::ManagedHookEvent::PreToolUse,
            &context,
            std::slice::from_ref(&definition),
            None,
        )
        .await
        .expect_err("坏门禁配置必须让 runner 返回诊断错误");
        assert!(error.contains("fail-closed"), "{error}");
        assert_eq!(fixture.log_lines(), vec!["definition".to_string()]);
    }

    #[tokio::test]
    async fn pretooluse_gate_explicit_deny_outranks_managed_hook_allow_and_bypass() {
        let fixture = HooksGateFixture::new();
        let allow_output =
            r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow"}}"#;
        fixture.write_managed(
            &json!({
                "allowManagedHooksOnly": true,
                "hooks": {
                    "PreToolUse": [{ "matcher": "CountingTool",
                        "hooks": [fixture.decision_handler("managed-allow", allow_output)] }]
                }
            })
            .to_string(),
        );
        // 默认模式下显式 deny 规则优先于 managed hook 的 allow。
        let (executor, _bus, runs) = fixture.executor_with_policy(PolicyEngineConfig {
            rules: Some(vec![PolicyRule {
                tool_name: Some("CountingTool".into()),
                args_pattern: None,
                decision: PolicyDecision::Deny,
                priority: Some(100),
                modes: None,
                allow_redirection: None,
            }]),
            ..Default::default()
        });
        let result = run_pre_tool_via_real_path(&executor, &counted_call("deny-wins")).await;
        assert!(
            !result.success,
            "显式 deny 必须优先于 hook allow：{result:?}"
        );
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|e| e.contains("denied by policy")),
            "{result:?}"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert_eq!(
            fixture.log_lines(),
            vec!["managed-allow".to_string()],
            "managed hook 的 allow 已执行，但被显式 deny 覆盖"
        );

        // 即使命中 bypassPermissions，settings 显式 deny 仍高于 hook allow 与 bypass。
        let mut engine = crate::core::policy::PolicyEngine::new(PolicyEngineConfig {
            approval_mode: Some(crate::core::policy::types::ApprovalMode::BypassPermissions),
            ..Default::default()
        });
        engine.set_settings_permissions(crate::core::policy::SettingsPermissions {
            deny: vec![crate::core::policy::PermissionRuleSpec::parse("CountingTool").unwrap()],
            ..Default::default()
        });
        let (executor, runs) = fixture.executor_with_engine(engine);
        let result = run_pre_tool_via_real_path(&executor, &counted_call("deny-bypass")).await;
        assert!(
            !result.success,
            "settings 显式 deny 必须优先于 bypass：{result:?}"
        );
        let error = result.error.unwrap_or_default();
        assert!(error.contains("denied"), "应返回显式 deny 的诊断：{error}");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert_eq!(
            fixture.log_lines(),
            vec!["managed-allow", "managed-allow"],
            "hook 的 allow 不能覆盖 bypass 下的 settings deny"
        );

        // 坏配置 + 显式 deny 仍必须阻止工具（诊断可能先于策略检查）。
        fixture.write_global("{broken");
        let (executor, _bus, runs) = fixture.executor_with_policy(PolicyEngineConfig {
            rules: Some(vec![PolicyRule {
                tool_name: Some("CountingTool".into()),
                args_pattern: None,
                decision: PolicyDecision::Deny,
                priority: Some(100),
                modes: None,
                allow_redirection: None,
            }]),
            ..Default::default()
        });
        let result = run_pre_tool_via_real_path(&executor, &counted_call("deny-broken")).await;
        assert!(!result.success, "{result:?}");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    /// 搜索范围只相对代理工作目录解析，不能再按进程 cwd 推导一层 include。
    #[tokio::test]
    async fn grep_scopes_are_resolved_against_the_agent_working_directory() {
        use crate::core::config::ConfigParameters;
        use crate::core::state::GlobalState;
        use crate::tools::SearchTool;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("worktree");
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(root.join("src/needle.rs"), "scoped_needle expected_scope\n").unwrap();
        std::fs::write(root.join("other/needle.rs"), "scoped_needle wrong_scope\n").unwrap();
        let config = Arc::new(Config::new(ConfigParameters {
            target_dir: root.clone(),
            cwd: root.clone(),
            ..Default::default()
        }));
        let state = Arc::new(GlobalState::new());
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(SearchTool::new_with_base_dir(
            state.clone(),
            root.clone(),
        )));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            None,
            config,
        );
        let cases = [
            json!({"path": "src"}),
            json!({"path": root.join("src")}),
            json!({"path": "src/nested/.."}),
            json!({"path": root.join("src/needle.rs")}),
            json!({"dir_path": "src", "include": "*.rs"}),
            json!({"path": "src", "include_pattern": "src/*.rs"}),
        ];
        for (index, mut args) in cases.into_iter().enumerate() {
            args["pattern"] = json!("scoped_needle");
            let call = StarToolCall {
                id: format!("grep-scope-{index}"),
                call_type: "function".into(),
                function: crate::types::StarToolCallFunction {
                    name: "Grep".into(),
                    arguments: args.to_string(),
                },
            };
            let result = executor.execute(&call, None, None).await;
            assert!(result.success, "{args}: {:?}", result.error);
            let output = result.display_output();
            assert!(output.contains("expected_scope"), "{args}: {output}");
            assert!(!output.contains("wrong_scope"), "{args}: {output}");
        }
        let key = crate::core::utils::paths::read_state_key(&root.join("src/needle.rs"));
        assert!(state.read_file_state.read().await.contains_key(&key));
    }

    /// 查询改写的结果进入缓存后，CodebaseSearch 工具入口必须实际替换 query。
    ///
    /// 这里不调用真实模型：缓存内容就是改写层已经产出的结果，测试只锁住
    /// 「改写结果 → 工具参数」这条接线，避免搜索基线只验证手工拼出的英文词。
    #[tokio::test]
    async fn codebase_search_normalizer_applies_cached_rewrite_terms() {
        use crate::core::config::ConfigParameters;

        let directory = tempfile::tempdir().unwrap();
        let config = Arc::new(Config::new(ConfigParameters {
            target_dir: directory.path().to_owned(),
            cwd: directory.path().to_owned(),
            ..Default::default()
        }));
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            None,
            config,
        );
        executor
            .query_rewrite_cache
            .write()
            .unwrap()
            .insert("错误处理".into(), "handle_error error".into());

        let normalized = executor
            .normalize_codebase_search_query(json!({
                "query": "错误处理",
                "max_results": 10
            }))
            .await;

        assert_eq!(normalized["query"], "handle_error error");
        assert_eq!(normalized["max_results"], 10);
    }

    #[test]
    fn multi_edit_confirmation_lists_each_target_without_replacement_text() {
        let args = json!({"edits": [
            {"file_path": "src/main.rs", "old_string": "first", "new_string": "second"},
            {"file_path": "src/lib.rs", "old_string": "old", "new_string": "new"},
            {"file_path": "src/main.rs", "old_string": "third", "new_string": "fourth"}
        ]});
        for details in [
            default_confirmation_details("MultiEdit", &args),
            policy_confirmation_details("MultiEdit", &args),
            sensitive_confirmation_details("MultiEdit", &args, ".env"),
        ] {
            let (_, paths) = details.prompt.split_once("\n\n").expect("target summary");
            assert_eq!(paths, "src/main.rs\nsrc/lib.rs");
        }
    }

    /// `subagent_type` 的 camelCase 与别名写法统一归一到 slug；
    /// 未识别的自定义名原样透传（架构上归一收敛在 SubagentType::from_name）。
    #[test]
    fn subagent_type_aliases_normalize_to_slugs() {
        let out = ToolExecutor::normalize_agent_args(
            json!({
                "subagentType": "GeneralPurpose",
                "prompt": "p"
            }),
            0,
        );
        assert_eq!(
            out["subagent_type"],
            json!("general_purpose"),
            "camelCase 键与变体写法必须归一到 slug"
        );
        assert!(out.get("subagentType").is_none(), "旧键必须被清掉");

        let out = ToolExecutor::normalize_agent_args(json!({ "subagent_type": "reviewer" }), 0);
        assert_eq!(out["subagent_type"], json!("code_reviewer"));

        let out =
            ToolExecutor::normalize_agent_args(json!({ "subagent_type": "my_team_agent" }), 0);
        assert_eq!(
            out["subagent_type"],
            json!("my_team_agent"),
            "自定义 agent 名必须原样放行"
        );
    }

    #[test]
    fn agent_depth_is_overwritten_and_survives_request_routing() {
        let normalized = ToolExecutor::normalize_agent_args(
            json!({
                "description": "inspect handlers",
                "prompt": "Inspect handlers",
                "subagent_type": "explorer",
                "_parent_depth": 0,
                "parent_depth": 0
            }),
            2,
        );
        let params: crate::core::tools::agent_tool::AgentToolParams =
            serde_json::from_value(normalized).unwrap();
        let input: crate::core::agents::AgentToolFullInput = params.into();
        let route = crate::agent::subagent::router::route_agent_call(&input, false, false);
        match route {
            crate::agent::subagent::router::AgentRoute::AsyncAgent { request, .. } => {
                assert_eq!(request.parent_depth, 2);
            }
            other => panic!("expected async explorer, got {other:?}"),
        }
    }

    /// 静音 panic hook 跑一段代码：被捕获的 panic 不该往测试输出里打噪音。
    fn without_panic_output<T>(f: impl FnOnce() -> T) -> T {
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let out = f();
        std::panic::set_hook(hook);
        out
    }

    /// 一个"摘要一行、正文另存"的工具 —— `ToolSearch` 就是这个形状。
    struct TwoChannelTool;

    impl crate::core::tools::tools::BaseDeclarativeTool for TwoChannelTool {
        fn name(&self) -> &str {
            "two_channel"
        }

        fn display_name(&self) -> &str {
            "Two Channel"
        }

        fn description(&self) -> &str {
            "Reports a summary to the user and the details to the model."
        }

        fn kind(&self) -> crate::core::tools::tools::Kind {
            crate::core::tools::tools::Kind::Read
        }

        fn is_read_only(&self) -> bool {
            true
        }

        fn parameter_schema(&self) -> serde_json::Value {
            json!({"type": "object", "properties": {}})
        }

        fn create_invocation(
            &self,
            _params: serde_json::Value,
        ) -> Result<
            Box<dyn crate::core::tools::tools::ToolInvocation>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            Ok(Box::new(TwoChannelInvocation))
        }
    }

    struct TwoChannelInvocation;

    impl crate::core::tools::tools::ToolInvocation for TwoChannelInvocation {
        fn get_description(&self) -> String {
            "Two channel".to_string()
        }

        fn tool_locations(&self) -> Vec<crate::core::tools::tools::ToolLocation> {
            Vec::new()
        }

        fn execute(
            &self,
            _signal: Option<&tokio_util::sync::CancellationToken>,
            _update_output: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            crate::core::tools::tools::ToolResult,
                            Box<dyn std::error::Error>,
                        >,
                    > + Send
                    + '_,
            >,
        > {
            Box::pin(async move {
                Ok(crate::core::tools::tools::ToolResult {
                    // 给 UI 的一行摘要。
                    llm_content: Some("the full body the model needs".to_string()),
                    return_display: Some("Found 1 tool(s)".to_string()),
                    output: "Found 1 tool(s)".to_string(),
                    error: None,
                    data: None,
                })
            })
        }
    }

    /// 从真实 Skill 文件经执行器、子代理循环到 HTTP，核对覆盖与继承的作用域。
    #[tokio::test]
    async fn forked_skills_use_calling_agent_settings_at_the_http_boundary() {
        use crate::agent::subagent::{
            notification::{NotificationQueue, NotificationStatus},
            runner::{AsyncSubagentRunner, StarAgentRunner},
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _effort_guard =
            crate::llm::thinking::TestEffortGuard::new(&crate::types::ThinkingEffort::Max);
        let directory = tempfile::tempdir().unwrap();
        let cases = [
            (
                "inherit_foreground",
                "background: false\nmodel: inherit",
                "gpt-5-current",
                Some("low"),
            ),
            (
                "off_foreground",
                "background: false\neffort: off\nmodel: gpt-5-child-off",
                "gpt-5-child-off",
                None,
            ),
            (
                "high_background",
                "background: true\neffort: high\nmodel: gpt-5-child-high",
                "gpt-5-child-high",
                Some("high"),
            ),
            (
                "inherit_background",
                "background: true",
                "gpt-5-current",
                Some("low"),
            ),
            (
                "high_concurrent",
                "background: false\neffort: high",
                "gpt-5-current",
                Some("high"),
            ),
            (
                "low_concurrent",
                "background: false\neffort: low",
                "gpt-5-current",
                Some("low"),
            ),
        ];
        for (name, metadata, _, _) in cases {
            let path = directory.path().join(".star/skills").join(name);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("SKILL.md"), format!(
                "---\nname: {name}\ndescription: local regression\ncontext: fork\narguments:\n  - issue\n{metadata}\n---\ninspect {name} $issue\n"
            )).unwrap();
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut handlers = tokio::task::JoinSet::new();
            for _ in 0..12 {
                let accept =
                    tokio::time::timeout(std::time::Duration::from_secs(3), listener.accept())
                        .await;
                let Ok(Ok((mut socket, _))) = accept else {
                    break;
                };
                handlers.spawn(async move {
                    let mut bytes = Vec::new();
                    let mut buf = [0; 4096];
                    let request = loop {
                        let count = socket.read(&mut buf).await.unwrap();
                        assert!(count > 0);
                        bytes.extend_from_slice(&buf[..count]);
                        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            let length = String::from_utf8_lossy(&bytes[..end]).lines().find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            }).unwrap();
                            if bytes.len() >= end + 4 + length {
                                break serde_json::from_slice::<Value>(&bytes[end + 4..end + 4 + length]).unwrap();
                            }
                        }
                    };
                    // auto-plan 的非流式 planner 请求用空完成应答，不计入断言样本。
                    if request["stream"] != true {
                        let completion = serde_json::json!({
                            "id": "planner",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "planner",
                            "choices": [{
                                "index": 0,
                                "message": {"role": "assistant", "content": ""},
                                "finish_reason": "stop"
                            }],
                            "usage": {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}
                        })
                        .to_string();
                        socket.write_all(format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            completion.len(),
                            completion
                        ).as_bytes()).await.unwrap();
                        return None;
                    }
                    let body = "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"fork answer\"}}]}\n\ndata: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                    Some(request)
                });
            }
            let mut requests = Vec::new();
            while let Some(request) = handlers.join_next().await {
                if let Some(request) = request.unwrap() {
                    requests.push(request);
                }
            }
            requests
        });
        struct StopServer(tokio::task::AbortHandle);
        impl Drop for StopServer {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _server_guard = StopServer(server.abort_handle());
        tokio::time::timeout(std::time::Duration::from_secs(40), async {
            let mut config = Config::new(crate::core::config::ConfigParameters {
                target_dir: directory.path().to_owned(),
                core_tools: Some(Vec::new()),
                mcp_enabled: Some(false),
                enable_agents: Some(false),
                ..Default::default()
            });
            config.initialize().await.unwrap();
            #[cfg(unix)]
            crate::agent::hooks::install_subagent_hook_recorder(directory.path()).await;
            let config = Arc::new(config);
            let stale = StarClient::new(
                "local-key",
                Some("stale-model".into()),
                Some("http://127.0.0.1:1/v1".into()),
                Some(true),
                Some("local-test".into()),
            );
            let current = StarClient::new(
                "local-key",
                Some("gpt-5-current".into()),
                Some(endpoint),
                Some(true),
                Some("local-test".into()),
            );
            let queue = Arc::new(tokio::sync::Mutex::new(NotificationQueue::new()));
            let runner = Arc::new(AsyncSubagentRunner::new(
                StarAgentRunner::shared(stale.clone(), config.clone()),
                queue.clone(),
            ));
            let cell = crate::agent::model_switch::new_cell();
            let skill = crate::agent::tools::skill::SkillTool::new(stale.clone(), config.clone())
                .with_async_runner(runner)
                .with_model_switch_cell(cell.clone());
            let registry = Arc::new(ToolRegistry::new(config.clone()));
            registry.register_tool(Arc::new(skill));
            let bus = config.runtime_message_bus().unwrap();
            bus.set_approval_mode(crate::core::policy::types::ApprovalMode::BypassPermissions)
                .await;
            let executor = ToolExecutor::new(stale, registry, Some(bus), config);
            executor.set_agent_parent_client(&current);
            executor.set_agent_parent_thinking_effort(crate::types::ThinkingEffort::Low);
            executor.set_agent_parent_context(&[crate::types::StarMessage::user(
                "private parent history",
            )]);
            let call = |name: &str| StarToolCall {
                id: name.into(),
                call_type: "function".into(),
                function: crate::types::StarToolCallFunction {
                    name: "Skill".into(),
                    arguments: json!({"skill": name, "args": ["issue-42"]}).to_string(),
                },
            };
            for (name, metadata, _, _) in &cases[..4] {
                let result = executor.execute(&call(name), None, None).await;
                assert!(result.success, "{name}: {result:?}");
                if metadata.contains("background: true") {
                    let id = result.data.unwrap()["agent_id"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    loop {
                        if let Some(notification) =
                            queue.lock().await.drain_for_next_turn().into_iter().next()
                        {
                            assert_eq!(notification.task_id, id);
                            assert_eq!(
                                notification.status,
                                NotificationStatus::Completed,
                                "{}",
                                notification.result
                            );
                            assert_eq!(notification.result, "fork answer");
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                } else {
                    assert_eq!(result.output.as_deref(), Some("fork answer"));
                }
            }
            let high = call("high_concurrent");
            let low = call("low_concurrent");
            let (high, low) = tokio::join!(
                executor.execute(&high, None, None),
                executor.execute(&low, None, None)
            );
            assert!(high.success, "{high:?}");
            assert!(low.success, "{low:?}");
            let requests = server.await.unwrap();
            assert_eq!(requests.len(), cases.len());
            for (name, _, model, effort) in cases {
                let request = requests
                    .iter()
                    .find(|request| {
                        request["messages"]
                            .to_string()
                            .contains(&format!("inspect {name} issue-42"))
                    })
                    .unwrap_or_else(|| panic!("missing expanded prompt for {name}: {requests:?}"));
                assert_eq!(request["model"], model);
                assert_eq!(
                    request.get("reasoning_effort").and_then(Value::as_str),
                    effort,
                    "{name}: {request}"
                );
                assert!(!request["messages"]
                    .to_string()
                    .contains("private parent history"));
            }
            assert_eq!(
                *executor.agent_parent_thinking_effort.read().unwrap(),
                crate::types::ThinkingEffort::Low
            );
            assert_eq!(
                executor.agent_parent_client.read().unwrap().model,
                "gpt-5-current"
            );
            assert_eq!(
                crate::llm::thinking::current_effort(),
                crate::types::ThinkingEffort::Max
            );
            assert!(crate::agent::model_switch::take(&cell).await.is_none());
            #[cfg(unix)]
            {
                let log = std::fs::read_to_string(directory.path().join("lifecycle.log")).unwrap();
                let mut events = std::collections::HashMap::<String, Vec<String>>::new();
                for line in log.lines() {
                    let fields = line.splitn(4, '\t').collect::<Vec<_>>();
                    let details: Value = serde_json::from_str(fields[3]).unwrap();
                    let id = details["agent_id"].as_str().unwrap();
                    assert!(!id.is_empty());
                    if fields[0] == "SubagentStop" {
                        assert_eq!(fields[2], "true");
                    }
                    events
                        .entry(id.to_owned())
                        .or_default()
                        .push(fields[0].to_owned());
                }
                assert_eq!(events.len(), cases.len());
                for events in events.values() {
                    assert_eq!(events, &["SubagentStart", "SubagentStop"]);
                }
            }
        })
        .await
        .expect("forked Skill HTTP regression must finish");
    }

    #[test]
    fn fork_context_excludes_unfinished_batch_and_keeps_completed_tool_messages() {
        let config = Arc::new(Config::new(crate::core::config::ConfigParameters::default()));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            Arc::new(ToolRegistry::new(config.clone())),
            None,
            config,
        );
        let mut completed = crate::types::StarMessage::assistant("read auth");
        completed.tool_calls = Some(vec![crate::types::StarToolCall {
            id: "read-1".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "Read".into(),
                arguments: "{}".into(),
            },
        }]);
        let mut current = crate::types::StarMessage::assistant("launch branches");
        current.tool_calls = Some(vec![crate::types::StarToolCall {
            id: "agent-1".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "Agent".into(),
                arguments: "{}".into(),
            },
        }]);
        let mut history = vec![
            crate::types::StarMessage::user("inspect auth"),
            completed,
            crate::types::StarMessage::tool("read-1", "x".repeat(1200)),
        ];
        let expected = serde_json::to_value(&history).unwrap();
        history.push(current);
        executor.set_agent_parent_context(&history);
        assert_eq!(
            serde_json::to_value(executor.agent_parent_context.read().unwrap().as_ref()).unwrap(),
            expected
        );
        executor.set_agent_parent_context(&[]);
        assert!(executor.agent_parent_context.read().unwrap().is_empty());
    }

    /// 子代理复用父注册表时，白名单外工具既不能被发现，也不能绕过 schema 执行。
    #[tokio::test]
    async fn explorer_allowlist_filters_shared_registry_and_execution() {
        use crate::core::config::ConfigParameters;
        use crate::types::StarToolCallFunction;

        let registry =
            crate::core::config::runtime_bootstrap::build_two_layer_registry_for_tests().await;
        assert!(registry.get_tool("Agent").is_some());
        assert!(registry.get_tool("Write").is_some());
        registry.register_tool(Arc::new(TwoChannelTool));
        let mut child = Config::new(ConfigParameters::default());
        child.recursion_depth = 1;
        child.core_tools = Some(
            crate::agent::subagent::runner::EXPLORER_READONLY_TOOLS
                .iter()
                .map(|name| name.to_string())
                .collect(),
        );
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry.clone(),
            None,
            Arc::new(child),
        );
        assert!(executor.subagent_tool_allowed("read"));
        for name in [
            "Agent",
            "WorkflowTool",
            "Skill",
            "Bash",
            "Write",
            "two_channel",
        ] {
            assert!(!executor.subagent_tool_allowed(name));
            let result = executor
                .execute(
                    &StarToolCall {
                        id: format!("blocked-{name}"),
                        call_type: "function".into(),
                        function: StarToolCallFunction {
                            name: name.into(),
                            arguments: "{}".into(),
                        },
                    },
                    None,
                    None,
                )
                .await;
            assert!(!result.success);
            assert!(result
                .error
                .unwrap()
                .contains("unavailable for this sub-agent"));
        }
        assert!(executor
            .get_tool_definitions()
            .iter()
            .all(|tool| { executor.subagent_tool_allowed(&tool.function.name) }));
        assert!(registry.get_tool("two_channel").is_some());
    }

    /// 回归：工具的 `llm_content` 曾经被整个丢掉 —— executor 只取
    /// `return_display`，于是模型收到的是 "Found 1 tool(s)"，工具名和 schema
    /// 全不在里面。`ToolSearch` 靠这条通道把发现结果交给模型，通道一断，
    /// 模型就只能反复瞎猜工具名。
    #[tokio::test]
    async fn llm_content_reaches_the_agent_level_result() {
        use crate::core::config::ConfigParameters;
        use crate::types::StarToolCallFunction;

        let temp = tempfile::tempdir().expect("create temporary directory");
        let mut params = ConfigParameters::default();
        params.target_dir = temp.path().to_path_buf();
        params.cwd = temp.path().to_path_buf();
        let config = Arc::new(Config::new(params));

        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(TwoChannelTool));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            None,
            config,
        );

        let call = crate::types::StarToolCall {
            id: "call-1".to_string(),
            call_type: "function".to_string(),
            function: StarToolCallFunction {
                name: "two_channel".to_string(),
                arguments: "{}".to_string(),
            },
        };

        let result = executor.execute(&call, None, None).await;

        // 给 UI 的摘要不变。
        assert_eq!(result.output.as_deref(), Some("Found 1 tool(s)"));
        // 给模型的正文必须到位。
        assert_eq!(
            result.llm_content.as_deref(),
            Some("the full body the model needs"),
            "llm_content 必须在 executor 里被保留下来"
        );
    }

    /// 同名相对参数不能复用其他工作树的结果，命中缓存仍须执行当前权限门。
    #[tokio::test]
    async fn readonly_cache_is_scoped_to_the_working_directory_and_current_policy() {
        use crate::core::config::{ConfigParameters, RuntimeServices};
        use crate::core::state::GlobalState;
        use crate::core::tools::read_file::ReadFileTool;

        let temp = tempfile::tempdir().expect("temporary project");
        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let state = Arc::new(GlobalState::new());
        let mut executors = Vec::new();
        for (name, body) in [("parent", "parent content"), ("child", "child content")] {
            let root = temp.path().join(name);
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("shared.txt"), body).unwrap();
            let mut config = Config::new(ConfigParameters {
                target_dir: root.clone(),
                cwd: root,
                ..Default::default()
            });
            config.install_runtime_services(RuntimeServices::new(
                None,
                bus.clone(),
                None,
                state.clone(),
            ));
            let config = Arc::new(config);
            let registry = Arc::new(ToolRegistry::new(config.clone()));
            registry.register_tool(Arc::new(ReadFileTool::new(
                config.clone(),
                bus.clone(),
                state.clone(),
            )));
            executors.push(ToolExecutor::new(
                StarClient::new("", None, None, None, None),
                registry,
                Some(bus.clone()),
                config,
            ));
        }
        let call = StarToolCall {
            id: "cached-read".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "Read".into(),
                arguments: json!({"file_path": "shared.txt"}).to_string(),
            },
        };
        for (executor, expected, other) in [
            (&executors[0], "parent content", "child content"),
            (&executors[1], "child content", "parent content"),
        ] {
            let result = executor.execute(&call, None, None).await;
            assert!(result.success, "{:?}", result.error);
            let output = result.display_output();
            assert!(output.contains(expected), "{output}");
            assert!(!output.contains(other), "{output}");
        }
        assert_eq!(state.tool_cache.read().await.len(), 2);
        bus.apply_turn_tool_policy(&[], &["Read".into()]).await;
        let denied = executors[1].execute(&call, None, None).await;
        assert!(
            !denied.success,
            "cached content must not bypass a new denial"
        );
        assert!(!denied.display_output().contains("child content"));
    }

    /// 有副作用的只读工具不进结果缓存：`Agent` 用相同参数再次调用必须真正重新派发。
    ///
    /// 回归：`Agent` 为权限与并行分组声明了只读，后台派发的「已启动」回执
    /// 因此被缓存；5 分钟内相同参数再次调用直接返回旧的 agent_id，
    /// 不再派出新的子代理。
    #[tokio::test]
    async fn agent_launch_is_never_served_from_the_read_only_cache() {
        use crate::agent::subagent::notification::NotificationQueue;
        use crate::agent::subagent::runner::{AsyncSubagentRunner, StarAgentRunner};
        use crate::core::config::RuntimeServices;
        use crate::core::state::GlobalState;
        use crate::core::tools::agent_tool::AgentTool;

        let temp = tempfile::tempdir().expect("temporary project");
        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let state = Arc::new(GlobalState::new());
        let queue = Arc::new(tokio::sync::Mutex::new(NotificationQueue::new()));
        let mut config = Config::new(ConfigParameters {
            target_dir: temp.path().to_owned(),
            cwd: temp.path().to_owned(),
            // 父级深度取极大值：子代理在初始化阶段就因递归深度超限被拒绝，
            // 不发起任何真实模型请求，同时派发仍会返回 agent_id。
            recursion_depth: Some(usize::MAX),
            ..Default::default()
        });
        config.install_runtime_services(
            RuntimeServices::new(None, bus.clone(), None, state.clone())
                .with_notification_queue(queue.clone()),
        );
        let config = Arc::new(config);
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        let sync =
            StarAgentRunner::shared(StarClient::new("", None, None, None, None), config.clone());
        let async_runner = Arc::new(AsyncSubagentRunner::new(sync, queue.clone()));
        registry.register_tool(Arc::new(
            AgentTool::new(StarAgentRunner::shared(
                StarClient::new("", None, None, None, None),
                config.clone(),
            ))
            .with_async_runner(async_runner),
        ));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus),
            config,
        );

        // 深度溢出让子代理在发出任何模型请求之前确定性地结束，不产生真实调用。
        let call = StarToolCall {
            id: "repeat-agent-launch".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "Agent".into(),
                arguments: json!({
                    "description": "repeat dispatch",
                    "prompt": "inspect",
                    "subagent_type": "general_purpose",
                    "background": true
                })
                .to_string(),
            },
        };
        // 第一次调用：必须真正派发，并等它的终态通知落定。
        let first = executor.execute(&call, None, None).await;
        assert!(first.success, "{:?}", first.error);
        let first_id = first
            .data
            .as_ref()
            .and_then(|d| d["agent_id"].as_str())
            .expect("first launch reports its agent_id")
            .to_owned();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if !queue.lock().await.drain_for_next_turn().is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the first launch settles with one notification");

        // 第二次用完全相同的参数：必须重新派发，而不是回放第一次的回执。
        let second = executor.execute(&call, None, None).await;
        assert!(second.success, "{:?}", second.error);
        let second_id = second
            .data
            .as_ref()
            .and_then(|d| d["agent_id"].as_str())
            .expect("second launch reports its agent_id")
            .to_owned();
        assert_ne!(
            first_id, second_id,
            "the second identical call must dispatch a new agent, not replay the first"
        );
        assert!(
            state.tool_cache.read().await.values().all(|entry| {
                !entry
                    .result
                    .data
                    .as_ref()
                    .is_some_and(|d| d.get("agent_id").is_some())
            }),
            "no Agent launch receipt may be stored in the read-only cache"
        );
    }

    /// 判定只排除「声明只读但有副作用」的工具；纯查询工具仍可缓存。
    #[test]
    fn only_side_effecting_read_only_tools_are_excluded_from_the_cache() {
        for name in [
            "Agent",
            "CronCreate",
            "CronDelete",
            "Wait",
            "GitPrSubscribe",
        ] {
            assert!(
                ToolExecutor::is_side_effecting_read_only_tool(name),
                "{name} must not be cached"
            );
        }
        for name in [
            "Read",
            "Grep",
            "Glob",
            "LS",
            "TaskGet",
            "TaskList",
            "BashTaskOutput",
            "ToolSearch",
        ] {
            assert!(
                !ToolExecutor::is_side_effecting_read_only_tool(name),
                "{name} is a pure query and stays cacheable"
            );
        }
    }

    fn auto_bash_gate(
        rules: Vec<crate::core::policy::PolicyRule>,
    ) -> (ToolExecutor, Arc<MessageBus>, tempfile::TempDir) {
        use crate::core::policy::{ApprovalMode, PolicyEngineConfig};
        use crate::core::tools::shell::ShellTool;
        let (executor, bus, _, temp) = hook_gate(PolicyEngineConfig {
            approval_mode: Some(ApprovalMode::Auto),
            rules: Some(rules),
            ..Default::default()
        });
        executor
            .tool_registry
            .register_tool(Arc::new(ShellTool::new(executor.config.clone(), None)));
        (executor, bus, temp)
    }

    const READONLY_GIT_CHAIN: &str = r#"git status --short && echo "---" && git log --oneline -3"#;

    /// Auto 无分类器时，通过真实 Bash 执行带分隔文本的只读 Git 命令链。
    #[tokio::test]
    async fn auto_readonly_bash_chain_runs_without_a_prompt() {
        let (executor, bus, temp) = auto_bash_gate(vec![]);
        for args in [
            &["init", "-q"][..],
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "fixture-commit",
            ],
        ] {
            let mut git = tokio::process::Command::new("git");
            crate::agent::worktree::clear_git_repository_env(&mut git);
            let output = git
                .current_dir(temp.path())
                .args(args)
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let mut events = bus.subscribe();
        let responder = tokio::spawn(respond_to_each_confirmation(
            bus,
            vec![crate::types::ToolConfirmationOutcome::Cancel],
        ));
        let call = StarToolCall {
            id: "readonly-chain".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "Bash".into(),
                arguments: json!({"command": READONLY_GIT_CHAIN}).to_string(),
            },
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            executor.execute(&call, None, None),
        )
        .await
        .expect("Bash must not wait for a decision");
        responder.abort();
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, Message::ToolConfirmationRequest(_)));
        }
        assert!(result.success, "{result:?}");
        let display = result.display_output();
        assert!(display.lines().any(|line| line == "---"), "{display}");
        assert!(display.contains("fixture-commit"), "{display}");
    }

    #[tokio::test]
    async fn bash_session_approval_skips_repeat_prompts_and_preserves_explicit_ask_reason() {
        use crate::core::policy::PolicyRule;
        use crate::core::tools::tools::CommandApproval;
        use crate::types::ToolConfirmationOutcome::{AllowSession, Cancel};

        let (executor, bus, temp) = auto_bash_gate(vec![PolicyRule {
            tool_name: Some("Bash".into()),
            args_pattern: Some("git log".into()),
            decision: PolicyDecision::AskUser,
            priority: None,
            modes: None,
            allow_redirection: None,
        }]);
        let approval = InvocationCommandApproval {
            executor: &executor,
            originating_tool_call_id: "session-approval",
        };
        let mut events = bus.subscribe();
        let responder = tokio::spawn(respond_to_each_confirmation(
            bus,
            vec![AllowSession, Cancel],
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for _ in 0..2 {
                approval
                    .approve_command("echo note > note.txt", temp.path(), None)
                    .await
                    .unwrap();
            }
            assert!(approval
                .approve_command(READONLY_GIT_CHAIN, temp.path(), None)
                .await
                .is_err());
        })
        .await
        .unwrap();
        responder.abort();

        let mut prompts = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let Message::ToolConfirmationRequest(request) = event {
                prompts.push(request);
            }
        }
        assert_eq!(prompts.len(), 2);
        assert!(prompts[0].presentation.tool_warning.is_some());
        assert!(prompts[1].presentation.tool_warning.is_none());
        assert!(!prompts[1].presentation.auto_fallback);
        assert!(prompts[1].reason.as_deref().unwrap().contains("ask"));
    }

    /// 真实 Bash 经审批执行失败后，界面和模型各自保留完整诊断。
    #[cfg(unix)]
    #[tokio::test]
    async fn approved_bash_failure_preserves_both_output_channels() {
        use crate::core::config::ConfigParameters;
        use crate::core::tools::shell::ShellTool;

        let temp = tempfile::tempdir().expect("create temporary directory");
        let config = Arc::new(Config::new(ConfigParameters {
            target_dir: temp.path().to_path_buf(),
            cwd: temp.path().to_path_buf(),
            ..Default::default()
        }));
        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(ShellTool::new(config.clone(), None)));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );
        let responder = tokio::spawn(watch_for_confirmation(
            bus,
            crate::types::ToolConfirmationOutcome::ProceedOnce,
        ));
        let call = StarToolCall {
            id: "approved-bash-failure".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "Bash".into(),
                arguments: json!({
                    "command": "printf 'fixture stdout\\n' && printf 'fixture stderr\\n' >&2 && false"
                })
                .to_string(),
            },
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let (result, response) = tokio::join!(executor.execute(&call, None, None), responder);
            (result, response.expect("approval response task"))
        })
        .await
        .expect("the test must exercise the approval and execution path");

        assert!(!result.success);
        assert_eq!(result.error.as_deref(), Some("Exit code: 1"));
        let display = result.display_output();
        assert!(display.contains("[Runtime] Exit code: 1"), "{display}");
        assert!(
            display.lines().any(|line| line == "fixture stdout"),
            "{display}"
        );
        assert!(
            display.lines().any(|line| line == "fixture stderr"),
            "{display}"
        );
        let model = result.llm_content.as_deref().expect("Bash model output");
        assert!(model.contains("Output: fixture stdout"), "{model}");
        // stdout/stderr 已由同一文件 fd 合并；两段正文必须都保留，不能再伪造流归属。
        assert!(model.contains("fixture stdout\nfixture stderr"), "{model}");
        let path = result.data.as_ref().unwrap()["output_file"]
            .as_str()
            .unwrap();
        assert!(std::fs::read_to_string(path)
            .unwrap()
            .contains("fixture stderr"));
        assert!(model.contains("Exit Code: 1"), "{model}");
    }

    /// 回归：`CodebaseSearch` 的中文 query 必须在**工具入口**被归一。
    ///
    /// 现场事故：界面出现 `CodebaseSearch(缺点)` —— 词法索引里全是英文标识符，
    /// 这一发必然零命中，而工具还回一句"索引还在建"，模型据此认定"这功能不存在"。
    ///
    /// 对标 Augment Code 的 `codebase-retrieval`（参数是自然语言
    /// `information_request`，翻译由检索器内部做）与 Windsurf FastContext
    /// （`query` 是自然语言描述，由后端模型决定搜什么）：**翻译是检索器的
    /// 内部责任，不是调用方的义务**。
    #[tokio::test]
    async fn a_chinese_codebase_search_query_is_normalized_at_the_tool_entry() {
        use crate::core::config::ConfigParameters;

        let temp = tempfile::tempdir().expect("create temporary directory");
        let mut params = ConfigParameters::default();
        params.target_dir = temp.path().to_path_buf();
        params.cwd = temp.path().to_path_buf();
        let config = Arc::new(Config::new(params));

        let registry = Arc::new(ToolRegistry::new(config.clone()));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            None,
            config,
        );

        let args = serde_json::json!({"query": "这个项目的缺点在哪", "path": "."});
        let normalized = executor
            .normalize_tool_args("CodebaseSearch", "CodebaseSearch", args)
            .await;
        let query = normalized
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        // 没有 LLM 可用时复用索引分词器，避免把中文整句原样传给检索引擎。
        assert_ne!(
            query, "这个项目的缺点在哪",
            "中文 query 必须被归一，不能原样进词法引擎"
        );
        assert!(!query.is_empty(), "归一后不能是空 query");
    }

    /// 已经是代码侧的词时**原样放行** —— 不额外花一次 LLM 调用，也不改变语义。
    #[tokio::test]
    async fn a_code_side_query_is_passed_through_untouched() {
        use crate::core::config::ConfigParameters;

        let temp = tempfile::tempdir().expect("create temporary directory");
        let mut params = ConfigParameters::default();
        params.target_dir = temp.path().to_path_buf();
        params.cwd = temp.path().to_path_buf();
        let config = Arc::new(Config::new(params));

        let registry = Arc::new(ToolRegistry::new(config.clone()));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            None,
            config,
        );

        let args = serde_json::json!({"query": "retry_backoff handler", "path": "."});
        let normalized = executor
            .normalize_tool_args("CodebaseSearch", "CodebaseSearch", args)
            .await;
        assert_eq!(
            normalized.get("query").and_then(|v| v.as_str()),
            Some("retry_backoff handler"),
            "代码侧的 query 不该被改动"
        );
    }

    #[tokio::test]
    async fn mcp_tool_arguments_preserve_remote_payload_without_rewriting_or_filling_fields() {
        use crate::core::config::ConfigParameters;

        let temp = tempfile::tempdir().expect("create temporary directory");
        let mut params = ConfigParameters::default();
        params.target_dir = temp.path().to_path_buf();
        params.cwd = temp.path().to_path_buf();
        let config = Arc::new(Config::new(params));
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            None,
            config,
        );

        let args = json!({
            "libraryName": "react",
            "nestedOptions": {"includeBeta": true},
            "version": "18",
        });
        let normalized = executor
            .normalize_tool_args(
                "mcp__context7__resolve-library-id",
                "mcp__context7__resolve-library-id",
                args,
            )
            .await;

        assert_eq!(normalized["libraryName"], "react");
        assert!(normalized.get("library_name").is_none());
        assert_eq!(normalized["nestedOptions"]["includeBeta"], true);
        assert_eq!(normalized["version"], "18");
        assert_eq!(normalized.as_object().map(|object| object.len()), Some(3));
    }

    #[test]
    fn panic_messages_are_extracted_from_both_payload_shapes() {
        // `panic!("literal")` → &str
        assert_eq!(panic_payload_message(&"boom"), "boom");
        // `panic!("{}", x)` 和 std 自己抛的（比如切片越界）→ String
        assert_eq!(panic_payload_message(&"boom".to_string()), "boom");
        // 其它类型只能给占位，但不能崩
        assert_eq!(panic_payload_message(&42u8), "<non-string panic payload>");
    }

    /// `execute` 用的就是这套组合子。这里验证机制本身：一个会 panic 的 async 块被
    /// 捕获成 `Err(payload)`，而不是把调用方（真实场景里就是 agent worker）带走。
    #[test]
    fn a_panicking_future_is_contained_by_the_same_guard_execute_uses() {
        let caught = without_panic_output(|| {
            futures::executor::block_on(async {
                let boom = async {
                    // 复现真实成因：按字节切一段中文。
                    let content = "上网找的知识点";
                    let _ = &content[..2];
                    "unreachable"
                };
                futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(boom)).await
            })
        });

        let payload = caught.expect_err("byte-slicing CJK should panic");
        let message = panic_payload_message(payload.as_ref());
        assert!(
            message.contains("byte index") || message.contains("char boundary"),
            "unexpected panic message: {}",
            message
        );
    }

    #[test]
    fn path_specific_confirmation_runs_despite_generic_approval() {
        assert!(should_run_invocation_confirmation(false, false));
        assert!(!should_run_invocation_confirmation(true, false));
        assert!(should_run_invocation_confirmation(true, true));
    }

    #[tokio::test]
    async fn mcp_executor_preserves_tool_errors_and_never_replays_calls() {
        use crate::core::config::{ConfigParameters, RuntimeServices};
        use crate::core::mcp::test_support::{McpFixture, ToolReply};
        use crate::core::mcp::MCPManager;
        use crate::core::state::GlobalState;
        use crate::types::StarToolCallFunction;

        for is_error in [true, false] {
            let remote_result = if is_error {
                json!({
                    "isError": true,
                    "content": [{"type": "text", "text": "remote fixture diagnostic"}],
                    "_meta": {"requestTag": "keep-original"}
                })
            } else {
                json!({
                    "isError": false,
                    "content": [{"type": "text", "text": "remote fixture result"}],
                    "_meta": {"requestTag": "keep-original"}
                })
            };
            let fixture = McpFixture::start(ToolReply::Result(remote_result.clone())).await;
            let manager = Arc::new(MCPManager::new());
            manager
                .add_server(fixture.config.clone())
                .await
                .expect("register fixture");
            let temp = tempfile::tempdir().expect("temporary MCP project");
            let mut config = Config::new(ConfigParameters {
                target_dir: temp.path().to_path_buf(),
                cwd: temp.path().to_path_buf(),
                ..Default::default()
            });
            let bus = Arc::new(MessageBus::new(
                crate::core::policy::PolicyEngine::new(Default::default()),
                false,
            ));
            bus.set_approval_mode(crate::core::policy::types::ApprovalMode::BypassPermissions)
                .await;
            config.install_runtime_services(RuntimeServices::new(
                None,
                bus.clone(),
                Some(manager),
                Arc::new(GlobalState::new()),
            ));
            let config = Arc::new(config);
            let registry = Arc::new(ToolRegistry::new(config.clone()));
            let executor = ToolExecutor::new(
                StarClient::new("", None, None, None, None),
                registry,
                Some(bus),
                config,
            );
            let arguments = json!({
                "libraryName": "react", "nestedOptions": {"includeBeta": true}, "version": "18"
            });
            let call = StarToolCall {
                id: "mcp-regression".into(),
                call_type: "function".into(),
                function: StarToolCallFunction {
                    name: "mcp__local-regression__inspect".into(),
                    arguments: arguments.to_string(),
                },
            };
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                executor.execute(&call, None, None),
            )
            .await
            .expect("MCP executor fixture timed out");
            let diagnostics = fixture.diagnostics().await;
            assert_eq!(
                result.success, !is_error,
                "result={result:?}; {diagnostics}"
            );
            assert_eq!(
                result.data.as_ref(),
                Some(&remote_result),
                "result={result:?}; {diagnostics}"
            );
            let rendered = if is_error {
                assert!(result.output.is_none());
                result.error.as_deref().expect("remote tool error retained")
            } else {
                assert!(result.error.is_none());
                result
                    .output
                    .as_deref()
                    .expect("remote tool output retained")
            };
            assert_eq!(
                serde_json::from_str::<Value>(rendered).expect("retained JSON result"),
                remote_result
            );
            let requests = fixture.requests().await;
            let calls: Vec<_> = requests
                .iter()
                .filter(|v| v["method"] == "tools/call")
                .collect();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0]["params"]["arguments"], arguments);
            assert_eq!(
                requests
                    .iter()
                    .filter(|v| v["method"] == "initialize")
                    .count(),
                1
            );
            fixture.shutdown().await;
        }
    }

    /// 回归：真实执行入口解析 provider arguments 时可解一层对象字符串，拒绝其他形态。
    #[test]
    fn tool_argument_parser_unwraps_one_object_string_and_rejects_other_values() {
        let raw_object = r#"{"libraryName":"react"}"#;
        let encoded_object = serde_json::to_string(raw_object).expect("encode object string");
        assert_eq!(
            ToolExecutor::parse_tool_arguments(&encoded_object).unwrap(),
            json!({"libraryName": "react"})
        );
        for raw in ["", "null", "{}"] {
            assert_eq!(
                ToolExecutor::parse_tool_arguments(raw),
                Ok(json!({})),
                "raw={raw:?}"
            );
        }
        for raw in [
            "[]",
            "[1,2]",
            "123",
            "true",
            r#""null""#,
            r#""[1,2]""#,
            r#""123""#,
        ] {
            assert!(
                ToolExecutor::parse_tool_arguments(raw).is_err(),
                "non-object arguments must not become an empty object: {raw:?}"
            );
        }
        let double_encoded = serde_json::to_string(&encoded_object).expect("encode twice");
        assert!(ToolExecutor::parse_tool_arguments(&double_encoded).is_err());
        assert!(ToolExecutor::parse_tool_arguments(r#"{"missing": "#).is_err());
    }

    /// 真实入口的解码链必须接受一层字符串化对象，并拒绝二层编码。
    #[test]
    fn decode_chain_accepts_stringified_todo_write_payload() {
        use crate::core::tools::tasks::parse_todo_write_params;

        let object = r#"{"todos":[{"content":"Run tests","status":"in_progress","activeForm":"Running tests"}]}"#;
        let encoded = serde_json::to_string(object).expect("encode object");
        let args = ToolExecutor::parse_tool_arguments(&encoded).expect("parse encoded object");
        let parsed = parse_todo_write_params(&args).expect("TodoWrite accepts decoded object");
        assert_eq!(parsed.todos.len(), 1);
        assert_eq!(parsed.todos[0].content, "Run tests");

        let double_encoded = serde_json::to_string(&encoded).expect("encode twice");
        assert!(ToolExecutor::parse_tool_arguments(&double_encoded).is_err());
    }

    type ObservedConfirmation =
        Arc<std::sync::Mutex<Option<(crate::types::ToolConfirmationOutcome, Option<String>)>>>;

    struct FeedbackTool {
        observed: ObservedConfirmation,
    }

    struct FeedbackInvocation {
        observed: ObservedConfirmation,
    }

    impl crate::core::tools::tools::BaseDeclarativeTool for FeedbackTool {
        fn name(&self) -> &str {
            "FeedbackTest"
        }

        fn display_name(&self) -> &str {
            "Feedback test"
        }

        fn description(&self) -> &str {
            "test-only confirmation tool"
        }

        fn kind(&self) -> crate::core::tools::tools::Kind {
            crate::core::tools::tools::Kind::Other
        }

        fn parameter_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn create_invocation(
            &self,
            _params: serde_json::Value,
        ) -> Result<
            Box<dyn crate::core::tools::tools::ToolInvocation>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            Ok(Box::new(FeedbackInvocation {
                observed: self.observed.clone(),
            }))
        }

        fn normalize_confirmation_outcome(
            &self,
            _outcome: crate::types::ToolConfirmationOutcome,
        ) -> crate::types::ToolConfirmationOutcome {
            crate::types::ToolConfirmationOutcome::ProceedOnce
        }
    }

    impl crate::core::tools::tools::ToolInvocation for FeedbackInvocation {
        fn get_description(&self) -> String {
            "Feedback test".to_string()
        }

        fn tool_locations(&self) -> Vec<crate::core::tools::tools::ToolLocation> {
            Vec::new()
        }

        fn should_confirm_execute(
            &self,
            _abort_signal: Option<&tokio_util::sync::CancellationToken>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Option<crate::core::tools::tools::ToolCallConfirmationDetails>,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send
                    + '_,
            >,
        > {
            let observed = self.observed.clone();
            Box::pin(async move {
                Ok(Some(
                    crate::core::tools::tools::ToolCallConfirmationDetails {
                        confirmation_type: crate::core::tools::tools::ConfirmationType::Ask,
                        title: "Confirm".to_string(),
                        prompt: "Continue?".to_string(),
                        on_confirm: Arc::new(move |outcome, feedback| {
                            *observed.lock().expect("callback state poisoned") =
                                Some((outcome, feedback));
                        }),
                    },
                ))
            })
        }

        fn execute(
            &self,
            _signal: Option<&tokio_util::sync::CancellationToken>,
            _update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            crate::core::tools::tools::ToolResult,
                            Box<dyn std::error::Error>,
                        >,
                    > + Send
                    + '_,
            >,
        > {
            Box::pin(async { Ok(crate::core::tools::tools::ToolResult::default()) })
        }
    }

    #[tokio::test]
    async fn approved_confirmation_passes_feedback_to_normalized_callback() {
        use crate::core::config::ConfigParameters;
        use crate::types::StarToolCallFunction;

        let temp = tempfile::tempdir().expect("create temporary directory");
        let mut params = ConfigParameters::default();
        params.target_dir = temp.path().to_path_buf();
        params.cwd = temp.path().to_path_buf();
        let config = Arc::new(Config::new(params));
        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let observed = Arc::new(std::sync::Mutex::new(None));
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(FeedbackTool {
            observed: observed.clone(),
        }));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );

        let mut requests = bus.subscribe();
        let responder_bus = bus.clone();
        let responder = tokio::spawn(async move {
            let request = loop {
                if let Message::ToolConfirmationRequest(request) =
                    requests.recv().await.expect("confirmation channel closed")
                {
                    break request;
                }
            };
            responder_bus
                .publish(Message::ToolConfirmationResponse(
                    ToolConfirmationResponse::from_user_decision(
                        request.correlation_id,
                        crate::types::ToolConfirmationOutcome::AllowSession,
                        Some("take the safe route".to_string()),
                    ),
                ))
                .await
                .expect("publish confirmation response");
        });

        let result = executor
            .execute(
                &StarToolCall {
                    id: "feedback-call".to_string(),
                    call_type: "function".to_string(),
                    function: StarToolCallFunction {
                        name: "FeedbackTest".to_string(),
                        arguments: "{}".to_string(),
                    },
                },
                None,
                None,
            )
            .await;
        assert!(result.success);
        responder.await.expect("response task failed");
        assert_eq!(
            *observed.lock().expect("callback state poisoned"),
            Some((
                crate::types::ToolConfirmationOutcome::ProceedOnce,
                Some("take the safe route".to_string()),
            ))
        );
    }

    #[tokio::test]
    async fn cached_edit_permission_does_not_skip_path_specific_confirmation() {
        use crate::core::config::trusted_folders::TrustedFolders;
        use crate::core::config::ConfigParameters;
        use crate::core::state::GlobalState;
        use crate::core::tools::edit::EditTool;
        use crate::types::StarToolCallFunction;
        use std::time::Duration;

        let temp = tempfile::tempdir().expect("创建临时目录失败");
        let mut config_params = ConfigParameters::default();
        config_params.target_dir = temp.path().to_path_buf();
        config_params.cwd = temp.path().to_path_buf();
        config_params.folder_trust = Some(true);
        let mut config = Config::new(config_params);
        config.trusted_folders_manager = Some(
            TrustedFolders::new_for_test(temp.path().join("trustedFolders.json"))
                .expect("创建隔离 trust 配置失败"),
        );
        let config = Arc::new(config);
        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(EditTool::new(
            config.clone(),
            bus.clone(),
            Arc::new(GlobalState::new()),
        )));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );

        let mut requests = bus.subscribe();
        let responder_bus = bus.clone();
        let responder = tokio::spawn(async move {
            let mut file_paths = Vec::new();
            while file_paths.len() < 2 {
                if let Message::ToolConfirmationRequest(request) =
                    requests.recv().await.expect("确认消息通道关闭")
                {
                    file_paths.push(
                        request
                            .tool_call
                            .args
                            .as_ref()
                            .and_then(|args| args.get("file_path"))
                            .and_then(serde_json::Value::as_str)
                            .expect("确认请求缺少 file_path")
                            .to_string(),
                    );
                    responder_bus
                        .publish(Message::ToolConfirmationResponse(
                            ToolConfirmationResponse {
                                message_type: MessageBusType::ToolConfirmationResponse,
                                correlation_id: request.correlation_id,
                                confirmed: true,
                                outcome: Some(crate::types::ToolConfirmationOutcome::AllowSession),
                                requires_user_confirmation: None,
                                feedback: None,
                            },
                        ))
                        .await
                        .expect("发送确认结果失败");
                }
            }
            file_paths
        });

        let make_call = |id: &str, file_path: &str| StarToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: StarToolCallFunction {
                name: "Edit".to_string(),
                arguments: serde_json::json!({
                    "file_path": file_path,
                    "old_string": "",
                    "new_string": id,
                    "expected_replacements": 1,
                })
                .to_string(),
            },
        };

        assert!(
            executor
                .execute(&make_call("first", "first.txt"), None, None)
                .await
                .success
        );
        assert!(
            executor
                .execute(&make_call("second", "second.txt"), None, None)
                .await
                .success
        );

        let file_paths = tokio::time::timeout(Duration::from_secs(2), responder)
            .await
            .expect("第二个未受信任 Edit 必须再次请求确认")
            .expect("确认响应任务失败");
        assert_eq!(file_paths, ["first.txt", "second.txt"]);
    }

    /// 端到端复现用户截图里的场景：**真的 `EditTool`** + 「允许本会话」。
    ///
    /// `folder_trust` 关闭（默认值），所以 `EditTool::requires_invocation_confirmation()`
    /// 为假、`should_confirm_execute()` 返回 `Ok(None)` —— 弹出来的正是截图里那张
    /// "`Edit` needs approval before it can run. No allow rule covers it yet."，
    /// 也就是兜底卡片。用了合成工具的回归测试锁不住这一条：真实的 `Edit` 还带着
    /// 参数校验、read-state 检查、`permission_cache_identity` 这些附加条件。
    #[tokio::test]
    async fn the_real_edit_tool_honours_allow_for_session() {
        use crate::core::config::trusted_folders::TrustedFolders;
        use crate::core::config::ConfigParameters;
        use crate::core::state::GlobalState;
        use crate::core::tools::edit::EditTool;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let temp = tempfile::tempdir().expect("创建临时目录失败");
        std::fs::create_dir_all(temp.path().join(".star")).expect("seed project .star dir");
        let mut params = ConfigParameters::default();
        params.target_dir = temp.path().to_path_buf();
        params.cwd = temp.path().to_path_buf();
        params.folder_trust = Some(false);
        let mut config = Config::new(params);
        config.trusted_folders_manager = Some(
            TrustedFolders::new_for_test(temp.path().join("trustedFolders.json"))
                .expect("创建隔离 trust 配置失败"),
        );
        let config = Arc::new(config);

        let file = temp.path().join("main.py");
        std::fs::write(&file, "END\n").expect("seed target file");

        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let global_state = Arc::new(GlobalState::new());
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        // `Edit` 要求先读过同一个文件，所以这里也得装上真的 `Read`。
        registry.register_tool(Arc::new(crate::core::tools::read_file::ReadFileTool::new(
            config.clone(),
            bus.clone(),
            global_state.clone(),
        )));
        registry.register_tool(Arc::new(EditTool::new(
            config.clone(),
            bus.clone(),
            global_state,
        )));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );

        // 先读一次：只读工具在 `default` 档下自动放行，不会打扰计数。
        let read = executor
            .execute(
                &StarToolCall {
                    id: "read-1".to_string(),
                    call_type: "function".to_string(),
                    function: crate::types::StarToolCallFunction {
                        name: "Read".to_string(),
                        arguments: serde_json::json!({"file_path": file.to_string_lossy()})
                            .to_string(),
                    },
                },
                None,
                None,
            )
            .await;
        assert!(read.success, "预读失败：{:?}", read.error);

        let prompts = Arc::new(AtomicUsize::new(0));
        let _ = &prompts;
        let responder = tokio::spawn(respond_to_each_confirmation(
            bus.clone(),
            vec![crate::types::ToolConfirmationOutcome::AllowSession],
        ));
        let counting = tokio::spawn(count_each_confirmation(bus.clone(), prompts.clone()));

        let call = |id: &str| StarToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: crate::types::StarToolCallFunction {
                name: "Edit".to_string(),
                arguments: serde_json::json!({
                    "file_path": file.to_string_lossy(),
                    "old_string": "END",
                    "new_string": format!("END\nline {id}"),
                    "expected_replacements": 1,
                })
                .to_string(),
            },
        };

        for i in 1..=3 {
            // 每次编辑前重读一次：`Edit` 的 read-state 记的是内容，文件被自己改过
            // 之后就失效了。只读工具自动放行，不会计进确认框。
            let read = executor
                .execute(
                    &StarToolCall {
                        id: format!("read-{i}"),
                        call_type: "function".to_string(),
                        function: crate::types::StarToolCallFunction {
                            name: "Read".to_string(),
                            arguments: serde_json::json!({"file_path": file.to_string_lossy()})
                                .to_string(),
                        },
                    },
                    None,
                    None,
                )
                .await;
            assert!(read.success, "第 {i} 次预读失败：{:?}", read.error);

            let result = tokio::time::timeout(
                Duration::from_secs(5),
                executor.execute(&call(&format!("one{i}")), None, None),
            )
            .await
            .unwrap_or_else(|_| panic!("第 {i} 次调用挂住了"));
            assert!(
                result.success,
                "第 {i} 次 Edit 应当成功：{:?}",
                result.error
            );
        }
        settle().await;
        responder.abort();
        counting.abort();

        assert_eq!(
            prompts.load(Ordering::SeqCst),
            1,
            "点了「允许本会话」之后，Edit 不该再弹第二次"
        );
    }

    /// 敏感文件门闸的端到端：`Read` 是只读工具、`default` 档自动放行，但
    /// 碰上 `.env` 必须每次弹卡；答「允许本会话」后——**授权不落库**——
    /// 下一次读同一个文件照样弹。顺带验证门闸不波及普通文件（最后一读
    /// 一张卡都不弹）。
    ///
    /// 这条是模块内纯函数测试锁不住的回归：纯函数只管「命中没有」，
    /// 端到端才管得住「授权别把门闸降级」这条真正的红线。
    #[tokio::test]
    async fn sensitive_file_asks_every_time_and_blocks_the_session_grant() {
        use crate::core::config::trusted_folders::TrustedFolders;
        use crate::core::config::ConfigParameters;
        use crate::core::state::GlobalState;
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let temp = tempfile::tempdir().expect("创建临时目录失败");
        std::fs::create_dir_all(temp.path().join(".star")).expect("seed project .star dir");
        let mut params = ConfigParameters::default();
        params.target_dir = temp.path().to_path_buf();
        params.cwd = temp.path().to_path_buf();
        params.folder_trust = Some(false);
        let mut config = Config::new(params);
        config.trusted_folders_manager = Some(
            TrustedFolders::new_for_test(temp.path().join("trustedFolders.json"))
                .expect("创建隔离 trust 配置失败"),
        );
        let config = Arc::new(config);

        let env_file = temp.path().join(".env");
        std::fs::write(&env_file, "API_KEY=seed\n").expect("seed .env file");
        // 第二次换一个敏感文件：只读工具有 5 分钟结果缓存（命中时短路整个
        // pass_gate），同名文件第二次读连门都不进 —— 那是缓存语义不是门闸
        // 失效（内容已在上下文里，不存在「新的一次访问」）。测试里用
        // `.env.prod` 保证第二次也真真切切地过一遍门。
        let env_prod = temp.path().join(".env.prod");
        std::fs::write(&env_prod, "API_KEY=prod\n").expect("seed .env.prod file");
        let normal = temp.path().join("notes.txt");
        std::fs::write(&normal, "hello\n").expect("seed notes.txt");

        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(crate::core::tools::read_file::ReadFileTool::new(
            config.clone(),
            bus.clone(),
            Arc::new(GlobalState::new()),
        )));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );

        let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // 订阅先在调用方线程建好再 spawn —— broadcast 只缓冲订阅之后的消息。
        let counting = tokio::spawn(count_each_confirmation(bus.clone(), prompts.clone()));
        let responder = tokio::spawn(respond_to_each_confirmation(
            bus.clone(),
            // 连续两次「允许本会话」：正是要被门闸拦下、不许落库的那种
            vec![
                crate::types::ToolConfirmationOutcome::AllowSession,
                crate::types::ToolConfirmationOutcome::AllowSession,
            ],
        ));

        let read_call = |id: &str, target: &std::path::Path| StarToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: crate::types::StarToolCallFunction {
                name: "Read".to_string(),
                arguments: serde_json::json!({"file_path": target.to_string_lossy()}).to_string(),
            },
        };

        // 第一次读 .env：弹卡
        let first = executor
            .execute(&read_call("env-1", &env_file), None, None)
            .await;
        assert!(first.success, "第一次读取失败：{:?}", first.error);

        // 第二次读 .env.prod：还必须弹卡 —— 两次 AllowSession 都被门闸拦住
        let second = executor
            .execute(&read_call("env-2", &env_prod), None, None)
            .await;
        assert!(second.success, "第二次读取失败：{:?}", second.error);

        // 普通文件：不弹卡，只读自动放行
        let third = executor
            .execute(&read_call("notes", &normal), None, None)
            .await;
        assert!(third.success, "普通文件读取失败：{:?}", third.error);

        tokio::time::timeout(Duration::from_secs(3), settle())
            .await
            .expect("排空总线缓冲超时");
        responder.abort();
        counting.abort();
        let asked = prompts.load(Ordering::SeqCst);
        assert_eq!(
            asked, 2,
            "两次 .env 读取必须各弹一次卡，普通文件不许弹（实际 {asked} 次）"
        );
    }

    /// 敏感文件门闸命中的确认请求必须标记 `presentation.one_shot_only`，
    /// 普通确认则保持 false；界面据此只提供「允许一次 / 拒绝」。
    #[tokio::test]
    async fn sensitive_confirmation_is_marked_one_shot_only() {
        use crate::core::policy::{PolicyDecision, PolicyEngineConfig, PolicyRule};
        for sensitive in [true, false] {
            let (executor, bus, _runs, temp) = hook_gate(PolicyEngineConfig {
                rules: Some(vec![PolicyRule {
                    tool_name: Some("CountingTool".into()),
                    args_pattern: None,
                    decision: PolicyDecision::AskUser,
                    priority: None,
                    modes: None,
                    allow_redirection: None,
                }]),
                ..Default::default()
            });
            let tool: Arc<dyn crate::core::tools::tools::BaseDeclarativeTool> =
                Arc::new(CountingTool {
                    runs: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                });
            let args = if sensitive {
                json!({"file_path": temp.path().join(".env")})
            } else {
                json!({"file_path": temp.path().join("notes.txt")})
            };
            let invocation = tool.create_invocation(args.clone()).unwrap();
            let mut events = bus.subscribe();
            let responder = tokio::spawn(watch_for_confirmation(
                bus.clone(),
                crate::types::ToolConfirmationOutcome::Cancel,
            ));
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                executor.pass_gate(GateInput {
                    tool_name: "CountingTool",
                    args: &args,
                    tool: tool.as_ref(),
                    invocation: invocation.as_ref(),
                    permission_identity: None,
                    requires_invocation_confirmation: tool.requires_invocation_confirmation(),
                    originating_tool_call_id: "one-shot-probe",
                    abort_signal: None,
                }),
            )
            .await
            .unwrap();
            responder.await.unwrap();
            let mut saw_request = false;
            while let Ok(event) = events.try_recv() {
                if let Message::ToolConfirmationRequest(request) = event {
                    saw_request = true;
                    assert_eq!(
                        request.presentation.one_shot_only, sensitive,
                        "sensitive={sensitive}: {:?}",
                        request.presentation
                    );
                }
            }
            assert!(saw_request, "sensitive={sensitive}: 应当发出确认请求");
        }
    }

    /// 直接读敏感文件（`cat .env`）：仍每次必问、不能保存，界面只给两项。
    /// 动态展开命中（`cat $FILE`，变量可能指向任意文件）：四项全显示但两项授权禁用。
    /// 动态展开命中且命令确定可复现（`cat $(echo x)`）：四项全显示且可用。
    #[tokio::test]
    async fn confirmation_options_follow_sensitive_classification() {
        use crate::core::config::ConfigParameters;
        use crate::core::tools::shell::ShellTool;

        let temp = tempfile::tempdir().expect("fixture");
        std::fs::create_dir_all(temp.path().join(".star")).unwrap();
        let config = Arc::new(Config::new(ConfigParameters {
            target_dir: temp.path().to_path_buf(),
            cwd: temp.path().to_path_buf(),
            ..Default::default()
        }));
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(ShellTool::new(config.clone(), None)));
        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );

        for (command, one_shot, grants_available) in [
            ("cat .env", true, false),
            ("cat $FILE", false, false),
            ("cat $(echo x)", false, true),
        ] {
            let args = json!({"command": command});
            let tool = executor
                .tool_registry
                .get_tool("Bash")
                .expect("Bash registered");
            let invocation = tool.create_invocation(args.clone()).unwrap();
            let mut events = bus.subscribe();
            let responder = tokio::spawn(watch_for_confirmation(
                bus.clone(),
                crate::types::ToolConfirmationOutcome::Cancel,
            ));
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                executor.pass_gate(GateInput {
                    tool_name: "Bash",
                    args: &args,
                    tool: tool.as_ref(),
                    invocation: invocation.as_ref(),
                    permission_identity: None,
                    requires_invocation_confirmation: tool.requires_invocation_confirmation(),
                    originating_tool_call_id: "options-probe",
                    abort_signal: None,
                }),
            )
            .await
            .unwrap();
            responder.await.unwrap();
            let mut checked = false;
            while let Ok(event) = events.try_recv() {
                if let Message::ToolConfirmationRequest(request) = event {
                    checked = true;
                    let confirmation = crate::types::ToolConfirmation {
                        tool_name: "Bash".into(),
                        operation_type: crate::types::ConfirmationType::ShellCommand,
                        details: crate::types::ConfirmationDetails::ShellCommand {
                            command: command.into(),
                            working_dir: ".".into(),
                            estimated_risk: crate::types::RiskLevel::High,
                            diff_preview: None,
                        },
                        is_dangerous: true,
                        outcome: None,
                        outcome_state: Default::default(),
                        reason: None,
                        presentation: request.presentation.clone(),
                    };
                    assert_eq!(
                        request.presentation.one_shot_only, one_shot,
                        "{command}: {:?}",
                        request.presentation
                    );
                    assert_eq!(
                        confirmation.permission_options().len(),
                        if one_shot { 2 } else { 4 },
                        "{command}"
                    );
                    assert_eq!(
                        confirmation
                            .permission_option_enabled(crate::types::PermissionOption::Session)
                            || one_shot,
                        grants_available || one_shot,
                        "{command}: session option"
                    );
                    assert_eq!(
                        confirmation
                            .permission_option_enabled(crate::types::PermissionOption::Always)
                            || one_shot,
                        grants_available || one_shot,
                        "{command}: always option"
                    );
                    if !grants_available && !one_shot {
                        assert!(
                            request
                                .presentation
                                .session_unavailable
                                .as_deref()
                                .is_some_and(|reason| reason.contains("Allow once")),
                            "{command}: disabled reason must be shown: {:?}",
                            request.presentation
                        );
                    }
                }
            }
            assert!(checked, "{command}: 应当发出确认请求");
        }
    }

    /// 动态展开命中且命令确定可复现（`cat $(echo x)`）：
    /// 选「本会话允许」后同一条命令不再弹窗，换一条命令仍要问。
    #[tokio::test]
    async fn dynamic_hit_session_grant_covers_only_the_same_command() {
        use crate::core::config::ConfigParameters;
        use crate::core::tools::shell::ShellTool;

        let temp = tempfile::tempdir().expect("fixture");
        std::fs::create_dir_all(temp.path().join(".star")).unwrap();
        let config = Arc::new(Config::new(ConfigParameters {
            target_dir: temp.path().to_path_buf(),
            cwd: temp.path().to_path_buf(),
            ..Default::default()
        }));
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(ShellTool::new(config.clone(), None)));
        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );
        let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let responder = tokio::spawn(respond_to_each_confirmation(
            bus.clone(),
            vec![
                crate::types::ToolConfirmationOutcome::AllowSession,
                crate::types::ToolConfirmationOutcome::Cancel,
            ],
        ));
        let counting = tokio::spawn(count_each_confirmation(bus.clone(), prompts.clone()));
        let call = |id: &str, command: &str| StarToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: crate::types::StarToolCallFunction {
                name: "Bash".to_string(),
                arguments: json!({"command": command}).to_string(),
            },
        };

        for id in ["dyn-1", "dyn-2"] {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                executor.execute(&call(id, "cat $(echo x)"), None, None),
            )
            .await
            .expect("first dynamic call resolves");
            // 门禁放行即算通过（Windows 上 shell 执行结果可能非 0，与授权无关）。
            assert!(
                !result
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("declined"),
                "{id}: {:?}",
                result.error
            );
        }
        // 换一条命令：窄授权不覆盖它，仍要弹窗（第二次应答为 Cancel）。
        let other = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            executor.execute(&call("dyn-3", "cat $(echo y)"), None, None),
        )
        .await
        .expect("other command resolves");
        assert!(
            other
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("declined"),
            "other command must still ask: {:?}",
            other.error
        );
        settle().await;
        responder.abort();
        counting.abort();
        assert_eq!(
            prompts.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "same command asks once; a different command still asks"
        );
    }

    /// 动态展开命中且命令确定可复现：选「总是允许」保存的是窄规则，
    /// 只覆盖完全相同的命令，不会覆盖 `cat .env` 等敏感调用。
    #[tokio::test]
    async fn dynamic_hit_always_grant_saves_a_narrow_rule() {
        use crate::core::config::ConfigParameters;
        use crate::core::tools::shell::ShellTool;

        let temp = tempfile::tempdir().expect("fixture");
        std::fs::create_dir_all(temp.path().join(".star")).unwrap();
        let config = Arc::new(Config::new(ConfigParameters {
            target_dir: temp.path().to_path_buf(),
            cwd: temp.path().to_path_buf(),
            ..Default::default()
        }));
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(ShellTool::new(config.clone(), None)));
        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );
        let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let responder = tokio::spawn(respond_to_each_confirmation(
            bus.clone(),
            vec![
                crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave,
                crate::types::ToolConfirmationOutcome::Cancel,
            ],
        ));
        let counting = tokio::spawn(count_each_confirmation(bus.clone(), prompts.clone()));
        let call = |id: &str, command: &str| StarToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: crate::types::StarToolCallFunction {
                name: "Bash".to_string(),
                arguments: json!({"command": command}).to_string(),
            },
        };

        let first = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            executor.execute(&call("always-1", "cat $(echo x)"), None, None),
        )
        .await
        .expect("first dynamic call resolves");
        assert!(
            !first
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("declined"),
            "{:?}",
            first.error
        );
        let second = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            executor.execute(&call("always-2", "cat $(echo x)"), None, None),
        )
        .await
        .expect("second dynamic call resolves");
        assert!(
            !second
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("declined"),
            "{:?}",
            second.error
        );
        // 直接读 `.env` 仍然必须弹窗，且永远不能被「总是允许」保存。
        let direct = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            executor.execute(&call("always-3", "cat .env"), None, None),
        )
        .await
        .expect("direct sensitive call resolves");
        assert!(
            direct
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("declined"),
            "cat .env must still ask and be cancelled: {:?}",
            direct.error
        );
        settle().await;
        responder.abort();
        counting.abort();
        assert_eq!(
            prompts.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "exact-command always grant covers the same command but never cat .env"
        );
        // 持久授权里只存了「完全相同参数」的签名，没有工具级 `__tool__:Bash`。
        let grants_path = executor.config.storage().project_permission_grants_path();
        let grants = std::fs::read_to_string(&grants_path).unwrap_or_default();
        assert!(
            grants.contains("Bash:{") && !grants.contains("__tool__:Bash"),
            "narrow grant must be an exact-argument signature, got: {grants}"
        );
    }

    #[tokio::test]
    async fn sensitive_bash_indirection_without_a_confirmation_bus_never_executes() {
        let directory = tempfile::tempdir().expect("fixture");
        let config = Arc::new(Config::new(crate::core::config::ConfigParameters {
            target_dir: directory.path().to_owned(),
            ..Default::default()
        }));
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(crate::core::tools::shell::ShellTool::new(
            config.clone(),
            None,
        )));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            None,
            config,
        );
        for (id, command) in [
            ("assignment", "VAR=.env; cat $VAR > escaped.txt"),
            ("concatenation", "cat .e\"\"nv > escaped.txt"),
            ("unknown-expansion", "cat $VAR > escaped.txt"),
        ] {
            let result = executor
                .execute(
                    &StarToolCall {
                        id: id.into(),
                        call_type: "function".into(),
                        function: crate::types::StarToolCallFunction {
                            name: "Bash".into(),
                            arguments: serde_json::json!({"command": command}).to_string(),
                        },
                    },
                    None,
                    None,
                )
                .await;
            assert!(!result.success, "{id}: {:?}", result.output);
            assert!(
                result
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("confirmation")),
                "{id}: {:?}",
                result.error
            );
            assert!(!directory.path().join("escaped.txt").exists());
        }
    }

    /// 端到端复现用户截图：`folder_trust` 打开、目录已受信任时的 `Edit`。
    ///
    /// 这才是那张截图的形状：`folder_trust` 打开 → `EditTool::
    /// requires_invocation_confirmation()` 为真；目录已信任 →
    /// `should_confirm_execute()` 返回 `Ok(None)`。于是弹出来的是兜底卡片
    /// （"No allow rule covers it yet."），而不是"未信任目录"那张 ——
    /// 看起来像通用批准失效了，其实是授权压根没被读。
    ///
    /// 修复前门禁里的 `!requires_invocation_confirmation` 把整块读授权跳过了，
    /// 三次编辑弹三次框。
    #[tokio::test]
    async fn a_trusted_folder_edit_honours_allow_for_session() {
        use crate::core::config::trusted_folders::{TrustLevel, TrustedFolders};
        use crate::core::config::ConfigParameters;
        use crate::core::state::GlobalState;
        use crate::core::tools::edit::EditTool;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let temp = tempfile::tempdir().expect("创建临时目录失败");
        std::fs::create_dir_all(temp.path().join(".star")).expect("seed project .star dir");
        let mut params = ConfigParameters::default();
        params.target_dir = temp.path().to_path_buf();
        params.cwd = temp.path().to_path_buf();
        params.folder_trust = Some(true);
        let mut config = Config::new(params);
        let trusted = TrustedFolders::new_for_test(temp.path().join("trustedFolders.json"))
            .expect("创建隔离 trust 配置失败");
        trusted
            .set_trust_level(temp.path(), TrustLevel::TrustFolder)
            .expect("把临时目录标为受信任");
        config.trusted_folders_manager = Some(trusted);
        let config = Arc::new(config);

        let file = temp.path().join("main.py");
        std::fs::write(&file, "END\n").expect("seed target file");

        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let global_state = Arc::new(GlobalState::new());
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(crate::core::tools::read_file::ReadFileTool::new(
            config.clone(),
            bus.clone(),
            global_state.clone(),
        )));
        registry.register_tool(Arc::new(EditTool::new(
            config.clone(),
            bus.clone(),
            global_state,
        )));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );

        let prompts = Arc::new(AtomicUsize::new(0));
        let responder = tokio::spawn(respond_to_each_confirmation(
            bus.clone(),
            vec![crate::types::ToolConfirmationOutcome::AllowSession],
        ));
        let counting = tokio::spawn(count_each_confirmation(bus.clone(), prompts.clone()));

        let call = |id: &str| StarToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: crate::types::StarToolCallFunction {
                name: "Edit".to_string(),
                arguments: serde_json::json!({
                    "file_path": file.to_string_lossy(),
                    "old_string": "END",
                    "new_string": format!("END\nline {id}"),
                    "expected_replacements": 1,
                })
                .to_string(),
            },
        };

        for i in 1..=3 {
            let read = executor
                .execute(
                    &StarToolCall {
                        id: format!("read-{i}"),
                        call_type: "function".to_string(),
                        function: crate::types::StarToolCallFunction {
                            name: "Read".to_string(),
                            arguments: serde_json::json!({"file_path": file.to_string_lossy()})
                                .to_string(),
                        },
                    },
                    None,
                    None,
                )
                .await;
            assert!(read.success, "第 {i} 次预读失败：{:?}", read.error);

            let result = tokio::time::timeout(
                Duration::from_secs(5),
                executor.execute(&call(&format!("one{i}")), None, None),
            )
            .await
            .unwrap_or_else(|_| panic!("第 {i} 次调用挂住了"));
            assert!(
                result.success,
                "第 {i} 次 Edit 应当成功：{:?}",
                result.error
            );
        }
        settle().await;
        responder.abort();
        counting.abort();

        assert_eq!(
            prompts.load(Ordering::SeqCst),
            1,
            "受信任目录里点了「允许本会话」，Edit 不该再弹第二次"
        );
    }

    /// 回归：`ask` 规则必须真的弹窗。
    ///
    /// 此前 `PolicyDecision::AskUser` 只把 `approved` 置为 false，随后工具自身的
    /// `should_confirm_execute()` 返回 `Ok(None)` 又把它翻回 true —— 于是
    /// `ask: ["Bash(git push:*)"]` 对普通 `git push` 静默放行。
    /// `SilentTool` 刻意不要求任何确认，正是这个 bug 的触发条件。
    struct SilentTool;

    impl crate::core::tools::tools::BaseDeclarativeTool for SilentTool {
        fn name(&self) -> &str {
            "SilentTool"
        }
        fn display_name(&self) -> &str {
            "Silent tool"
        }
        fn description(&self) -> &str {
            "test-only tool that never asks for confirmation"
        }
        fn kind(&self) -> crate::core::tools::tools::Kind {
            crate::core::tools::tools::Kind::Other
        }
        fn parameter_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn create_invocation(
            &self,
            _params: serde_json::Value,
        ) -> Result<
            Box<dyn crate::core::tools::tools::ToolInvocation>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            Ok(Box::new(SilentInvocation))
        }
    }

    struct SilentInvocation;

    impl crate::core::tools::tools::ToolInvocation for SilentInvocation {
        fn get_description(&self) -> String {
            "Silent".to_string()
        }
        fn tool_locations(&self) -> Vec<crate::core::tools::tools::ToolLocation> {
            Vec::new()
        }
        // 刻意不实现 should_confirm_execute：走默认的 Ok(None)。
        fn execute(
            &self,
            _signal: Option<&tokio_util::sync::CancellationToken>,
            _update_output: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            crate::core::tools::tools::ToolResult,
                            Box<dyn std::error::Error>,
                        >,
                    > + Send
                    + 'static,
            >,
        > {
            Box::pin(async {
                Ok(crate::core::tools::tools::ToolResult {
                    output: "ran".to_string(),
                    ..Default::default()
                })
            })
        }
    }

    #[tokio::test]
    async fn auto_registryless_classifies_once_and_reports_the_actual_persistence_result() {
        use crate::core::auto_mode::service::{mock_classifier, AutoVerdict};
        use crate::core::config::ConfigParameters;
        use crate::core::policy::{PolicyEngine, PolicyEngineConfig};
        use crate::types::ToolConfirmationOutcome;
        crate::core::i18n::reset_for_tests();
        for fail_write in [false, true] {
            let temp = tempfile::tempdir().expect("test directory");
            let config = Arc::new(Config::new(ConfigParameters {
                target_dir: temp.path().to_path_buf(),
                cwd: temp.path().to_path_buf(),
                ..Default::default()
            }));
            let mut policy = PolicyEngine::new(PolicyEngineConfig {
                approval_mode: Some(crate::core::policy::types::ApprovalMode::Auto),
                ..Default::default()
            });
            policy.set_auto_classifier(
                mock_classifier(vec![AutoVerdict::Ask {
                    reason: "AI classifier timed out after 2s".into(),
                }]),
                None,
            );
            let bus = Arc::new(MessageBus::new(policy, false));
            let registry = Arc::new(ToolRegistry::new(config.clone()));
            let mut executor = ToolExecutor::new(
                StarClient::new("", None, None, None, None),
                registry,
                Some(bus.clone()),
                config,
            );
            let parent = temp.path().join("grant-parent");
            if fail_write {
                std::fs::write(&parent, "not a directory").expect("block grant directory");
            }
            executor.permission_manager = Arc::new(SessionPermissionManager::with_persistence(
                parent.join("permission_grants.json"),
            ));
            let mut rx = bus.subscribe();
            let response_bus = bus.clone();
            let responder = tokio::spawn(async move {
                let mut correlation_id = None;
                while let Ok(message) = rx.recv().await {
                    match message {
                        Message::ToolConfirmationRequest(request) => {
                            assert!(
                                request
                                    .reason
                                    .as_deref()
                                    .unwrap()
                                    .contains("timed out after 2s"),
                                "unexpected approval reason: {:?}",
                                request.reason,
                            );
                            assert!(request.presentation.auto_fallback);
                            assert!(!request.prompt.as_deref().unwrap().contains("timed out"));
                            assert!(!request.prompt.as_deref().unwrap().contains("No allow rule"));
                            correlation_id = Some(request.correlation_id.clone());
                            response_bus
                                .publish(Message::ToolConfirmationResponse(
                                    ToolConfirmationResponse::from_user_decision(
                                        request.correlation_id,
                                        ToolConfirmationOutcome::ProceedAlwaysAndSave,
                                        None,
                                    ),
                                ))
                                .await
                                .expect("approval response");
                        }
                        Message::ToolApprovalRecorded(receipt) => {
                            assert_eq!(Some(&receipt.correlation_id), correlation_id.as_ref());
                            return receipt;
                        }
                        _ => {}
                    }
                }
                panic!("approval receipt was not published");
            });
            let gate = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                executor.pass_gate_registryless(
                    "mcp__fixture__write",
                    &json!({"value":1}),
                    "origin-write",
                    None,
                ),
            )
            .await
            .expect("gate resolves");
            assert!(
                matches!(gate, Gate::Open),
                "write failure must not revoke this approval"
            );
            let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), responder)
                .await
                .expect("receipt arrives")
                .expect("responder succeeds");
            assert_eq!(receipt.persisted, !fail_write);
            assert_eq!(receipt.error.is_some(), fail_write);
            assert_eq!(
                receipt.originating_tool_call_id.as_deref(),
                Some("origin-write")
            );
            assert_eq!(
                bus.auto_classifier_stats().await.total_classifications,
                1,
                "publishing the request must not run a second classification"
            );
            assert_eq!(
                executor
                    .permission_manager
                    .check_allowed("mcp__fixture__write", &json!({"value":2})),
                if fail_write {
                    PermissionHit::None
                } else {
                    PermissionHit::ToolPersisted
                }
            );
        }
    }

    /// 并发门禁必须在前一张卡写入授权后重查，不能提前排队多张同工具确认。
    #[tokio::test]
    async fn auto_concurrent_gates_reuse_session_and_persisted_grants() {
        use crate::core::auto_mode::service::{mock_classifier, AutoVerdict};
        use crate::core::config::{ConfigParameters, RuntimeServices};
        use crate::core::policy::{PolicyEngine, PolicyEngineConfig};
        use crate::core::state::GlobalState;
        use crate::core::tools::tools::BaseDeclarativeTool;
        use crate::types::ToolConfirmationOutcome;
        use std::sync::atomic::{AtomicUsize, Ordering};

        for registered in [false, true] {
            for (outcome, explicit_ask, expected) in [
                (ToolConfirmationOutcome::AllowSession, false, 1),
                (ToolConfirmationOutcome::ProceedAlwaysAndSave, false, 1),
                (ToolConfirmationOutcome::ProceedOnce, false, 3),
                (ToolConfirmationOutcome::AllowSession, true, 3),
                (ToolConfirmationOutcome::ProceedAlwaysAndSave, true, 3),
            ] {
                let temp = tempfile::tempdir().expect("test directory");
                let mut config = Config::new(ConfigParameters {
                    target_dir: temp.path().to_path_buf(),
                    cwd: temp.path().to_path_buf(),
                    ..Default::default()
                });
                let mut policy = PolicyEngine::new(PolicyEngineConfig {
                    approval_mode: Some(crate::core::policy::types::ApprovalMode::Auto),
                    ..Default::default()
                });
                policy.set_auto_classifier(
                    mock_classifier(vec![
                        AutoVerdict::Ask {
                            reason: "test classifier asks".into(),
                        };
                        3
                    ]),
                    None,
                );
                if explicit_ask {
                    use crate::core::policy::settings_rules::{
                        PermissionRuleSpec, SettingsPermissions,
                    };
                    let name = if registered {
                        "ReconfirmingTool"
                    } else {
                        "mcp__fixture__write"
                    };
                    let mut permissions = SettingsPermissions::default();
                    permissions
                        .ask
                        .push(PermissionRuleSpec::parse(name).unwrap());
                    policy.set_settings_permissions(permissions);
                }
                let bus = Arc::new(MessageBus::new(policy, false));
                config.install_runtime_services(RuntimeServices::new(
                    None,
                    bus.clone(),
                    None,
                    Arc::new(GlobalState::new()),
                ));
                let config = Arc::new(config);
                let registry = Arc::new(ToolRegistry::new(config.clone()));
                // 模拟跨回合/子代理重建执行器，门禁锁必须跟随共享授权管理器。
                let executors: Vec<_> = (0..2)
                    .map(|_| {
                        ToolExecutor::new(
                            StarClient::new("", None, None, None, None),
                            registry.clone(),
                            Some(bus.clone()),
                            config.clone(),
                        )
                    })
                    .collect();
                assert!(Arc::ptr_eq(
                    &executors[0].permission_manager,
                    &executors[1].permission_manager,
                ));
                let prompts = Arc::new(AtomicUsize::new(0));
                let observed = prompts.clone();
                let mut rx = bus.subscribe();
                let response_bus = bus.clone();
                let selected = outcome.clone();
                let responder = tokio::spawn(async move {
                    while let Ok(message) = rx.recv().await {
                        if let Message::ToolConfirmationRequest(request) = message {
                            observed.fetch_add(1, Ordering::SeqCst);
                            // 让其他并发调用进入门禁，稳定重现授权写入前就排队的情况。
                            tokio::task::yield_now().await;
                            response_bus
                                .publish(Message::ToolConfirmationResponse(
                                    ToolConfirmationResponse::from_user_decision(
                                        request.correlation_id,
                                        selected.clone(),
                                        None,
                                    ),
                                ))
                                .await
                                .expect("approval response");
                        }
                    }
                });
                let tool = ReconfirmingTool {
                    runs: Arc::new(AtomicUsize::new(0)),
                };
                let gate = |n: usize| {
                    let executor = &executors[n % executors.len()];
                    let tool = &tool;
                    async move {
                        let args = json!({"value": n});
                        let id = format!("concurrent-{n}");
                        if registered {
                            let invocation = tool.create_invocation(args.clone()).unwrap();
                            executor
                                .pass_gate(GateInput {
                                    tool_name: tool.name(),
                                    args: &args,
                                    tool,
                                    invocation: invocation.as_ref(),
                                    permission_identity: None,
                                    requires_invocation_confirmation: true,
                                    originating_tool_call_id: &id,
                                    abort_signal: None,
                                })
                                .await
                        } else {
                            executor
                                .pass_gate_registryless("mcp__fixture__write", &args, &id, None)
                                .await
                        }
                    }
                };
                let results = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    futures::future::join_all((0..3).map(gate)),
                )
                .await
                .expect("all gates resolve");
                responder.abort();
                assert!(results.iter().all(|gate| matches!(gate, Gate::Open)));
                assert_eq!(
                    prompts.load(Ordering::SeqCst),
                    expected,
                    "registered={registered}, outcome={outcome:?}, explicit_ask={explicit_ask}"
                );
                assert_eq!(
                    bus.auto_classifier_stats().await.total_classifications,
                    if explicit_ask { 0 } else { expected as u64 },
                    "a cached grant must precede Auto classification"
                );
            }
        }
    }

    /// 等待前一个门禁时也要响应中断，且不能拦住其他工具的门禁。
    #[tokio::test]
    async fn queued_approval_is_cancellable_and_does_not_block_other_tools() {
        let (executor, bus, _) = counting_gate();
        let mut messages = bus.subscribe();
        let held = executor
            .lock_approval("mcp__fixture__write", None, None)
            .await
            .unwrap();
        let other = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            executor.lock_approval("mcp__fixture__other", None, None),
        )
        .await
        .expect("unrelated tools must not wait")
        .unwrap();
        drop(other);
        let token = tokio_util::sync::CancellationToken::new();
        let args = json!({"value": 1});
        let waiting =
            executor.pass_gate_registryless("mcp__fixture__write", &args, "queued", Some(&token));
        let interrupt = async {
            tokio::task::yield_now().await;
            token.cancel();
        };
        let (gate, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(waiting, interrupt)
        })
        .await
        .expect("interrupt must release the queued gate");
        assert!(matches!(gate, Gate::Closed(_)));
        assert!(matches!(
            messages.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        drop(held);
    }

    #[tokio::test]
    async fn registryless_grants_are_read_back_and_always_survives_recreation() {
        use crate::core::config::ConfigParameters;
        use crate::core::policy::PolicyEngine;
        use crate::types::ToolConfirmationOutcome;
        use std::sync::atomic::{AtomicUsize, Ordering};
        for outcome in [
            ToolConfirmationOutcome::AllowSession,
            ToolConfirmationOutcome::ProceedAlwaysAndSave,
        ] {
            let temp = tempfile::tempdir().expect("test directory");
            let mut params = ConfigParameters::default();
            params.target_dir = temp.path().to_path_buf();
            params.cwd = temp.path().to_path_buf();
            let config = Arc::new(Config::new(params));
            let bus = Arc::new(MessageBus::new(
                PolicyEngine::new(Default::default()),
                false,
            ));
            let registry = Arc::new(ToolRegistry::new(config.clone()));
            let executor = ToolExecutor::new(
                StarClient::new("", None, None, None, None),
                registry.clone(),
                Some(bus.clone()),
                config.clone(),
            );
            let prompts = Arc::new(AtomicUsize::new(0));
            let observed = prompts.clone();
            let mut rx = bus.subscribe();
            let response_bus = bus.clone();
            let selected = outcome.clone();
            let responder = tokio::spawn(async move {
                while let Ok(message) = rx.recv().await {
                    if let Message::ToolConfirmationRequest(request) = message {
                        observed.fetch_add(1, Ordering::SeqCst);
                        response_bus
                            .publish(Message::ToolConfirmationResponse(
                                ToolConfirmationResponse::from_user_decision(
                                    request.correlation_id,
                                    selected.clone(),
                                    None,
                                ),
                            ))
                            .await
                            .expect("approval response");
                    }
                }
            });
            for n in 0..2 {
                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    executor.pass_gate_registryless(
                        "mcp__fixture__search",
                        &json!({"query":n}),
                        "fixture",
                        None,
                    ),
                )
                .await
                .expect("gate must resolve");
                assert!(matches!(result, Gate::Open));
            }
            assert_eq!(
                prompts.load(Ordering::SeqCst),
                1,
                "grant must cover the next call"
            );
            if outcome == ToolConfirmationOutcome::ProceedAlwaysAndSave {
                let recreated = ToolExecutor::new(
                    StarClient::new("", None, None, None, None),
                    registry,
                    Some(bus.clone()),
                    config,
                );
                let result = recreated
                    .pass_gate_registryless(
                        "mcp__fixture__search",
                        &json!({"query":3}),
                        "fresh",
                        None,
                    )
                    .await;
                assert!(matches!(result, Gate::Open));
                assert_eq!(
                    prompts.load(Ordering::SeqCst),
                    1,
                    "persisted grant must reload"
                );
            }
            responder.abort();
        }
    }

    #[tokio::test]
    async fn ask_rule_forces_a_prompt_even_when_the_tool_asks_for_nothing() {
        use crate::core::config::ConfigParameters;
        use crate::core::policy::settings_rules::{PermissionRuleSpec, SettingsPermissions};
        use crate::core::policy::PolicyEngine;
        use crate::types::StarToolCallFunction;
        use std::time::Duration;

        let temp = tempfile::tempdir().expect("create temporary directory");
        let mut params = ConfigParameters::default();
        params.target_dir = temp.path().to_path_buf();
        params.cwd = temp.path().to_path_buf();
        let config = Arc::new(Config::new(params));

        let mut engine = PolicyEngine::new(Default::default());
        let mut perms = SettingsPermissions::default();
        perms
            .ask
            .push(PermissionRuleSpec::parse("SilentTool").expect("parse rule"));
        engine.set_settings_permissions(perms);
        let bus = Arc::new(MessageBus::new(engine, false));

        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(SilentTool));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );

        let mut requests = bus.subscribe();
        let responder_bus = bus.clone();
        let responder = tokio::spawn(async move {
            let request = loop {
                if let Message::ToolConfirmationRequest(request) =
                    requests.recv().await.expect("confirmation channel closed")
                {
                    break request;
                }
            };
            responder_bus
                .publish(Message::ToolConfirmationResponse(
                    ToolConfirmationResponse::from_user_decision(
                        request.correlation_id,
                        crate::types::ToolConfirmationOutcome::ProceedOnce,
                        None,
                    ),
                ))
                .await
                .expect("publish confirmation response");
        });

        let result = executor
            .execute(
                &StarToolCall {
                    id: "silent-call".to_string(),
                    call_type: "function".to_string(),
                    function: StarToolCallFunction {
                        name: "SilentTool".to_string(),
                        arguments: "{}".to_string(),
                    },
                },
                None,
                None,
            )
            .await;

        tokio::time::timeout(Duration::from_secs(5), responder)
            .await
            .expect("`ask` rule must have produced a confirmation prompt")
            .expect("confirmation responder task failed");
        assert!(result.success);
    }

    /// 确认请求必须带上模型侧的 tool_call id。
    ///
    /// UI 手上只有 correlation id（bus 生成的 UUID）和工具结果里的 `tool_call.id`，
    /// 两者不是同一个命名空间。没有 originating id，UI 就分不清"这张卡对应的
    /// 工具已经结束了"，卡片永远停在等待态，后续每次确认请求都会被顶掉。
    #[tokio::test]
    async fn confirmation_request_carries_the_originating_tool_call_id() {
        use crate::core::config::ConfigParameters;
        use crate::core::policy::PolicyEngine;
        use crate::types::StarToolCallFunction;
        use std::time::Duration;

        let temp = tempfile::tempdir().expect("create temporary directory");
        let mut params = ConfigParameters::default();
        params.target_dir = temp.path().to_path_buf();
        params.cwd = temp.path().to_path_buf();
        let config = Arc::new(Config::new(params));

        let bus = Arc::new(MessageBus::new(
            PolicyEngine::new(Default::default()),
            false,
        ));
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(SilentTool));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );

        let mut requests = bus.subscribe();
        let responder_bus = bus.clone();
        let responder = tokio::spawn(async move {
            let request = loop {
                match requests.recv().await.expect("confirmation channel closed") {
                    Message::ToolConfirmationRequest(request) => break request,
                    _ => continue,
                }
            };
            let originating_tool_call_id = request.originating_tool_call_id.clone();
            let _ = responder_bus
                .publish(Message::ToolConfirmationResponse(
                    ToolConfirmationResponse::from_user_decision(
                        request.correlation_id,
                        crate::types::ToolConfirmationOutcome::ProceedOnce,
                        None,
                    ),
                ))
                .await;
            originating_tool_call_id
        });

        let result = executor
            .execute(
                &StarToolCall {
                    id: "call-42".to_string(),
                    call_type: "function".to_string(),
                    function: StarToolCallFunction {
                        name: "SilentTool".to_string(),
                        arguments: "{}".to_string(),
                    },
                },
                None,
                None,
            )
            .await;

        let originating_tool_call_id = tokio::time::timeout(Duration::from_secs(5), responder)
            .await
            .expect("应产生一次确认请求")
            .expect("confirmation responder task failed");
        assert!(result.success);
        assert_eq!(
            originating_tool_call_id.as_deref(),
            Some("call-42"),
            "确认请求必须带上模型侧的 tool_call id，否则 UI 的卡片收不到结局"
        );
    }

    /// 「本会话允许」必须真的生效：选过一次之后，同一工具不该再弹框。
    ///
    /// 这条锁的是一个真实 bug：兜底 `default_decision` 是 `AskUser`，而 `AskUser`
    /// 此前被无条件当成"策略点名要求确认"，于是 executor 里
    /// `!policy_requires_confirmation` 这个闸门永远为假，会话授权**根本不会被读**。
    /// 结果是任何没有 settings 文件的用户点「本会话允许」都白点。
    ///
    /// 断言方式：统计确认请求的条数。修复前是 2，修复后必须是 1。
    #[tokio::test]
    async fn allow_for_session_prevents_the_second_prompt() {
        use crate::core::config::ConfigParameters;
        use crate::core::policy::PolicyEngine;
        use crate::types::StarToolCallFunction;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().expect("create temporary directory");
        let mut params = ConfigParameters::default();
        params.target_dir = temp.path().to_path_buf();
        params.cwd = temp.path().to_path_buf();
        let config = Arc::new(Config::new(params));

        // 刻意不装任何规则 —— 复现"用户根本没配过 settings"的真实场景
        let bus = Arc::new(MessageBus::new(
            PolicyEngine::new(Default::default()),
            false,
        ));

        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(SilentTool));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );

        let prompts = Arc::new(AtomicUsize::new(0));
        let mut requests = bus.subscribe();
        let responder_bus = bus.clone();
        let responder_prompts = prompts.clone();
        let responder = tokio::spawn(async move {
            // 注意用 `if let` 而不是 `while let`：总线上还有别的消息类型，
            // 遇到非确认消息就退出循环会让后续 execute 一直等到确认超时。
            while let Ok(message) = requests.recv().await {
                if let Message::ToolConfirmationRequest(request) = message {
                    responder_prompts.fetch_add(1, Ordering::SeqCst);
                    let _ = responder_bus
                        .publish(Message::ToolConfirmationResponse(
                            ToolConfirmationResponse::from_user_decision(
                                request.correlation_id,
                                crate::types::ToolConfirmationOutcome::AllowSession,
                                None,
                            ),
                        ))
                        .await;
                }
            }
        });

        let call = || StarToolCall {
            id: "silent-call".to_string(),
            call_type: "function".to_string(),
            function: StarToolCallFunction {
                name: "SilentTool".to_string(),
                arguments: "{}".to_string(),
            },
        };

        let first = executor.execute(&call(), None, None).await;
        assert!(
            first.success,
            "第一次调用应成功，实际输出：{:?}",
            first.output
        );
        assert_eq!(
            prompts.load(Ordering::SeqCst),
            1,
            "没有任何规则时也应弹一次框（兜底 AskUser 是保守行为），实际弹了 {} 次",
            prompts.load(Ordering::SeqCst)
        );

        let second = executor.execute(&call(), None, None).await;
        responder.abort();

        assert!(
            second.success,
            "第二次调用应成功，实际输出：{:?}",
            second.output
        );
        assert_eq!(
            prompts.load(Ordering::SeqCst),
            1,
            "「本会话允许」后不该再弹第二次框"
        );
    }

    /// 反向保证：这个修复只加固"显式 `ask` 规则"，不会把默认路径变成"每次都弹窗"。
    ///
    /// 默认决策本来就是 `AskUser`，但它**可以**被工具自身的 `Ok(None)` 放行；
    /// 只有用户在 settings.json 里写下的 `ask` 规则才是不可否决的。
    /// 这里给引擎装一个 `allow` 规则，让决策变成 Allow，验证确认卡片不会发出。
    #[tokio::test]
    async fn an_allow_rule_short_circuits_without_prompting() {
        use crate::core::config::ConfigParameters;
        use crate::core::policy::settings_rules::{PermissionRuleSpec, SettingsPermissions};
        use crate::core::policy::PolicyEngine;
        use crate::types::StarToolCallFunction;
        use std::time::Duration;

        let temp = tempfile::tempdir().expect("create temporary directory");
        let mut params = ConfigParameters::default();
        params.target_dir = temp.path().to_path_buf();
        params.cwd = temp.path().to_path_buf();
        let config = Arc::new(Config::new(params));

        let mut engine = PolicyEngine::new(Default::default());
        let mut perms = SettingsPermissions::default();
        perms
            .allow
            .push(PermissionRuleSpec::parse("SilentTool").expect("parse rule"));
        engine.set_settings_permissions(perms);
        let bus = Arc::new(MessageBus::new(engine, false));

        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(SilentTool));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );

        let mut requests = bus.subscribe();
        let result = executor
            .execute(
                &StarToolCall {
                    id: "silent-call".to_string(),
                    call_type: "function".to_string(),
                    function: StarToolCallFunction {
                        name: "SilentTool".to_string(),
                        arguments: "{}".to_string(),
                    },
                },
                None,
                None,
            )
            .await;

        assert!(result.success);
        // ToolStarted / ToolFinished 也会走这条广播，只断言"没有确认请求"。
        let mut saw_confirmation = false;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
        while let Ok(Ok(msg)) = tokio::time::timeout_at(deadline, requests.recv()).await {
            if matches!(msg, Message::ToolConfirmationRequest(_)) {
                saw_confirmation = true;
                break;
            }
        }
        assert!(
            !saw_confirmation,
            "an `allow` rule must not produce a confirmation prompt"
        );
    }

    // ── 门禁：没批准就不许动 ──────────────────────────────────────────────

    /// 门禁夹具：一枚只在 `execute` 里记账的计数器，用来证明"没批准时工具没跑"。
    struct CountingTool {
        runs: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::core::tools::tools::BaseDeclarativeTool for CountingTool {
        fn name(&self) -> &str {
            "CountingTool"
        }
        fn display_name(&self) -> &str {
            "Counting tool"
        }
        fn description(&self) -> &str {
            "test-only tool that counts how many times it actually ran"
        }
        fn kind(&self) -> crate::core::tools::tools::Kind {
            crate::core::tools::tools::Kind::Other
        }
        fn parameter_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn create_invocation(
            &self,
            _params: serde_json::Value,
        ) -> Result<
            Box<dyn crate::core::tools::tools::ToolInvocation>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            Ok(Box::new(CountingInvocation {
                runs: self.runs.clone(),
            }))
        }
    }

    struct CountingInvocation {
        runs: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::core::tools::tools::ToolInvocation for CountingInvocation {
        fn get_description(&self) -> String {
            "counting invocation".to_string()
        }
        fn tool_locations(&self) -> Vec<crate::core::tools::tools::ToolLocation> {
            Vec::new()
        }
        fn execute(
            &self,
            _signal: Option<&tokio_util::sync::CancellationToken>,
            _update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            crate::core::tools::tools::ToolResult,
                            Box<dyn std::error::Error>,
                        >,
                    > + Send,
            >,
        > {
            self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                Ok(crate::core::tools::tools::ToolResult {
                    output: "ran".to_string(),
                    return_display: Some("ran".to_string()),
                    error: None,
                    data: None,
                    llm_content: None,
                })
            })
        }
    }

    /// 门禁夹具：装配一个必然会被兜底 `AskUser` 拦下的 executor。
    ///
    /// 返回 executor、总线和"工具实际跑了多少次"的计数器。临时目录被 executor
    /// 的 `Arc<Config>` 持有，生命周期与测试同在。
    fn counting_gate() -> (
        ToolExecutor,
        Arc<MessageBus>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tool = Arc::new(CountingTool { runs: runs.clone() });
        gate_with(tool, runs)
    }

    /// 通用门禁夹具：`tool` 决定工具本身要不要说话，策略一律"没规则 → AskUser"。
    ///
    /// `runs` 由调用方建好并交给工具，夹具只把它原样还回去。夹具自己再造一个
    /// 计数器的话，返回的就不是工具在写的那一个，断言会读到恒为 0 的值。
    fn gate_with(
        tool: Arc<dyn crate::core::tools::tools::BaseDeclarativeTool>,
        runs: Arc<std::sync::atomic::AtomicUsize>,
    ) -> (
        ToolExecutor,
        Arc<MessageBus>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use crate::core::config::ConfigParameters;
        use crate::core::policy::PolicyEngine;

        let temp = tempfile::tempdir().expect("create temporary directory");
        // 先把 `.star` 建好，`Storage` 的上溯就会停在临时目录里。少了这一步，
        // 临时目录（通常在 home 之下）会一路找到用户真实的 `~/.star`：测试点一次
        // 「总是允许」就写进用户目录，还会反过来把后续调用的第一次也放行。
        std::fs::create_dir_all(temp.path().join(".star")).expect("seed project .star dir");
        let mut params = ConfigParameters::default();
        params.target_dir = temp.path().to_path_buf();
        params.cwd = temp.path().to_path_buf();
        let config = Arc::new(Config::new(params));

        // 刻意不装任何规则：兜底 `AskUser` 一定会弹一次框。
        let bus = Arc::new(MessageBus::new(
            PolicyEngine::new(Default::default()),
            false,
        ));
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(tool);
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );
        (executor, bus, runs)
    }

    /// `EditTool` 在 `folder_trust` 打开时的形状：工具要求"每次都再确认一次"，
    /// 但它自己那次检查在目录已被信任之后是 `Ok(None)`。
    ///
    /// 这正是"允许本会话 / 总是允许"失效的现场：授权写进了
    /// `SessionPermissionManager`，却因为 `!requires_invocation_confirmation` 那一句
    /// 永远读不回来，于是每次编辑都重新弹框。
    struct ReconfirmingTool {
        runs: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::core::tools::tools::BaseDeclarativeTool for ReconfirmingTool {
        fn name(&self) -> &str {
            "ReconfirmingTool"
        }
        fn display_name(&self) -> &str {
            "Reconfirming tool"
        }
        fn description(&self) -> &str {
            "test-only tool that demands a per-invocation check"
        }
        fn kind(&self) -> crate::core::tools::tools::Kind {
            crate::core::tools::tools::Kind::Other
        }
        fn parameter_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn requires_invocation_confirmation(&self) -> bool {
            true
        }
        fn create_invocation(
            &self,
            _params: serde_json::Value,
        ) -> Result<
            Box<dyn crate::core::tools::tools::ToolInvocation>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            Ok(Box::new(CountingInvocation {
                runs: self.runs.clone(),
            }))
        }
    }

    fn reconfirming_call() -> StarToolCall {
        StarToolCall {
            id: "reconfirming-call".to_string(),
            call_type: "function".to_string(),
            function: crate::types::StarToolCallFunction {
                name: "ReconfirmingTool".to_string(),
                arguments: "{}".to_string(),
            },
        }
    }

    fn reconfirming_gate() -> (
        ToolExecutor,
        Arc<MessageBus>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tool = Arc::new(ReconfirmingTool { runs: runs.clone() });
        gate_with(tool, runs)
    }

    /// `requires_invocation_confirmation()` 为真、**并且**自己真的要说话的工具。
    ///
    /// 对照 `ReconfirmingTool`（会说话但 check 返回 `Ok(None)`）：这条要锁的是
    /// 「用户给了通用授权之后，工具自己的那条意见仍然算数」。
    struct SelfPromptingTool {
        runs: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::core::tools::tools::BaseDeclarativeTool for SelfPromptingTool {
        fn name(&self) -> &str {
            "SelfPromptingTool"
        }
        fn display_name(&self) -> &str {
            "Self-prompting tool"
        }
        fn description(&self) -> &str {
            "test-only tool that always speaks up"
        }
        fn kind(&self) -> crate::core::tools::tools::Kind {
            crate::core::tools::tools::Kind::Other
        }
        fn parameter_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        fn requires_invocation_confirmation(&self) -> bool {
            true
        }
        fn create_invocation(
            &self,
            _params: serde_json::Value,
        ) -> Result<
            Box<dyn crate::core::tools::tools::ToolInvocation>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            Ok(Box::new(SelfPromptingInvocation {
                runs: self.runs.clone(),
            }))
        }
    }

    struct SelfPromptingInvocation {
        runs: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::core::tools::tools::ToolInvocation for SelfPromptingInvocation {
        fn get_description(&self) -> String {
            "self-prompting invocation".to_string()
        }
        fn tool_locations(&self) -> Vec<crate::core::tools::tools::ToolLocation> {
            Vec::new()
        }
        fn should_confirm_execute(
            &self,
            _abort_signal: Option<&tokio_util::sync::CancellationToken>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Option<crate::core::tools::tools::ToolCallConfirmationDetails>,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send,
            >,
        > {
            Box::pin(async {
                Ok(Some(
                    crate::core::tools::tools::ToolCallConfirmationDetails {
                        confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
                        title: "Permission required: SelfPromptingTool".to_string(),
                        prompt: "the tool always has something to say".to_string(),
                        on_confirm: std::sync::Arc::new(|_outcome, _feedback| {}),
                    },
                ))
            })
        }
        fn execute(
            &self,
            _signal: Option<&tokio_util::sync::CancellationToken>,
            _update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            crate::core::tools::tools::ToolResult,
                            Box<dyn std::error::Error>,
                        >,
                    > + Send,
            >,
        > {
            self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                Ok(crate::core::tools::tools::ToolResult {
                    output: "ran".to_string(),
                    return_display: Some("ran".to_string()),
                    error: None,
                    data: None,
                    llm_content: None,
                })
            })
        }
    }

    fn self_prompting_call() -> StarToolCall {
        StarToolCall {
            id: "self-prompting-call".to_string(),
            call_type: "function".to_string(),
            function: crate::types::StarToolCallFunction {
                name: "SelfPromptingTool".to_string(),
                arguments: "{}".to_string(),
            },
        }
    }

    /// 对每一次确认按 `plan` 依次作答，plan 用完后一律重复最后一项。
    ///
    /// 订阅必须在**调用方线程**上完成再 spawn：`broadcast::Receiver` 只缓冲订阅
    /// 之后的消息，在任务里现订阅会漏掉已经发出去的请求，于是测试会挂住。
    fn respond_to_each_confirmation(
        bus: Arc<MessageBus>,
        plan: Vec<crate::types::ToolConfirmationOutcome>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut rx = bus.subscribe();
        async move {
            let mut seen = 0usize;
            loop {
                match rx.recv().await {
                    Ok(Message::ToolConfirmationRequest(req)) => {
                        let outcome = plan
                            .get(seen)
                            .or_else(|| plan.last())
                            .cloned()
                            .unwrap_or(crate::types::ToolConfirmationOutcome::ProceedOnce);
                        seen += 1;
                        let _ = bus
                            .publish(Message::ToolConfirmationResponse(
                                ToolConfirmationResponse::from_user_decision(
                                    req.correlation_id,
                                    outcome,
                                    None,
                                ),
                            ))
                            .await;
                    }
                    Ok(_) => continue,
                    Err(_) => return,
                }
            }
        }
    }

    /// 给挂在总线上的后台任务一次把缓冲区排空的机会。
    ///
    /// `broadcast::Receiver` 收到的东西先进缓冲区，被 poll 一次才算数。计数任务
    /// 如果在断言前就被 abort，统计出来的是"还没排队的条数"，不是"弹了几次框"。
    async fn settle() {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    /// 统计弹了几次确认框。订阅同样在调用方线程上完成 —— 否则会漏掉早于它发出的那些。
    fn count_each_confirmation(
        bus: Arc<MessageBus>,
        prompts: Arc<std::sync::atomic::AtomicUsize>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        use std::sync::atomic::Ordering;
        let mut rx = bus.subscribe();
        async move {
            loop {
                match rx.recv().await {
                    Ok(Message::ToolConfirmationRequest(_)) => {
                        prompts.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(_) => continue,
                    Err(_) => return,
                }
            }
        }
    }

    fn counting_call() -> StarToolCall {
        StarToolCall {
            id: "counting-call".to_string(),
            call_type: "function".to_string(),
            function: crate::types::StarToolCallFunction {
                name: "CountingTool".to_string(),
                arguments: "{}".to_string(),
            },
        }
    }

    /// 订阅总线，拿到下一次确认请求的 correlation_id。
    ///
    /// 订阅必须在**调用方线程上**先建好再 spawn：broadcast 只缓冲订阅之后的消息，
    /// 在任务里现订阅会漏掉已经发出去的请求，于是应答永远等不到。
    fn watch_for_confirmation(
        bus: Arc<MessageBus>,
        outcome: crate::types::ToolConfirmationOutcome,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut rx = bus.subscribe();
        async move {
            let id = loop {
                match rx.recv().await.expect("应收到确认请求") {
                    Message::ToolConfirmationRequest(req) => break req.correlation_id,
                    _ => continue,
                }
            };
            bus.publish(Message::ToolConfirmationResponse(
                ToolConfirmationResponse::from_user_decision(id, outcome, None),
            ))
            .await
            .ok();
        }
    }

    fn hook_gate(
        policy: crate::core::policy::types::PolicyEngineConfig,
    ) -> (
        ToolExecutor,
        Arc<MessageBus>,
        Arc<std::sync::atomic::AtomicUsize>,
        tempfile::TempDir,
    ) {
        let temp = tempfile::tempdir().unwrap();
        // 项目级 hooks 默认拒绝：测试夹具显式信任该临时项目目录。
        crate::core::config::trusted_folders::mark_dir_trusted_for_test(temp.path());
        std::fs::create_dir_all(temp.path().join(".star")).unwrap();
        let config = Arc::new(Config::new(crate::core::config::ConfigParameters {
            target_dir: temp.path().to_path_buf(),
            cwd: temp.path().to_path_buf(),
            ..Default::default()
        }));
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(CountingTool { runs: runs.clone() }));
        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(policy),
            false,
        ));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        );
        (executor, bus, runs, temp)
    }

    #[cfg(unix)]
    async fn hook_install_permission_request(root: &std::path::Path, output: Value) {
        use crate::core::hooks::store::{save_store, HookStore, ManagedHook};
        // 项目级 `.star/hooks.json` 默认拒绝：测试夹具显式信任该临时目录。
        crate::core::config::trusted_folders::mark_dir_trusted_for_test(root);
        let hook: ManagedHook = serde_json::from_value(json!({
            "name": "gate-test", "event": "PermissionRequest",
            "command": format!("printf '%s' '{}'", output),
            "timeout_secs": 5, "blocking": true, "enabled": true,
            "created_at": 0, "updated_at": 0, "once": false,
            "matcher": "CountingTool|mcp__gate__write|SelfPromptingTool|Read|Bash"
        }))
        .unwrap();
        save_store(root, &HookStore { hooks: vec![hook] })
            .await
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_allow_never_overrides_explicit_ask() {
        use crate::core::policy::types::{PolicyEngineConfig, PolicyRule};
        for name in ["CountingTool", "mcp__gate__write"] {
            let (executor, bus, runs, temp) = hook_gate(PolicyEngineConfig {
                rules: Some(vec![PolicyRule {
                    tool_name: Some(name.into()),
                    args_pattern: None,
                    decision: PolicyDecision::AskUser,
                    priority: Some(100),
                    modes: None,
                    allow_redirection: None,
                }]),
                ..Default::default()
            });
            hook_install_permission_request(
                temp.path(),
                json!({"hookSpecificOutput":{"decision":{"behavior":"allow"}}}),
            )
            .await;
            let mut call = counting_call();
            call.function.name = name.into();
            executor
                .config
                .hook_once_ledger
                .set_permission(&call.id, HookPermissionDecision::Allow);
            let responder = tokio::spawn(watch_for_confirmation(
                bus,
                crate::types::ToolConfirmationOutcome::Cancel,
            ));
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                executor.execute(&call, None, None),
            )
            .await
            .unwrap();
            assert!(
                result
                    .error
                    .as_deref()
                    .is_some_and(|r| r.contains("declined")),
                "{result:?}"
            );
            responder.await.unwrap();
            assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_skill_template_uses_rebuilt_command_and_directory() {
        use crate::core::tools::tools::CommandApproval;
        let (executor, _bus, _, temp) = hook_gate(Default::default());
        executor
            .tool_registry
            .register_tool(Arc::new(crate::core::tools::shell::ShellTool::new(
                executor.config.clone(),
                None,
            )));
        let folder = temp.path().join("approved");
        std::fs::create_dir(&folder).unwrap();
        hook_install_permission_request(temp.path(),json!({"hookSpecificOutput":{"decision":{
            "behavior":"allow", "updatedInput":{"command":"printf updated > audit.txt", "dirPath":folder}
        }}})).await;
        let approval = InvocationCommandApproval {
            executor: &executor,
            originating_tool_call_id: "template",
        };
        let approved = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            approval.approve_command("printf original > audit.txt", temp.path(), None),
        )
        .await
        .unwrap()
        .unwrap();
        approved
            .execute(std::time::Duration::from_secs(5), None)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(folder.join("audit.txt")).unwrap(),
            "updated"
        );
        assert!(!temp.path().join("audit.txt").exists());
        assert_eq!(
            executor
                .config
                .hook_once_ledger
                .drain_results_since(0)
                .len(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_cached_read_rebuilds_key_rechecks_ask_and_pairs_bus_events() {
        use crate::core::config::{ConfigParameters, RuntimeServices};
        use crate::core::state::GlobalState;
        let temp = tempfile::tempdir().unwrap();
        for file in ["old.txt", "new.txt"] {
            std::fs::write(temp.path().join(file), file).unwrap();
        }
        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        let state = Arc::new(GlobalState::new());
        let mut config = Config::new(ConfigParameters {
            target_dir: temp.path().to_owned(),
            cwd: temp.path().to_owned(),
            ..Default::default()
        });
        config.install_runtime_services(RuntimeServices::new(
            None,
            bus.clone(),
            None,
            state.clone(),
        ));
        let config = Arc::new(config);
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        registry.register_tool(Arc::new(crate::core::tools::read_file::ReadFileTool::new(
            config.clone(),
            bus.clone(),
            state.clone(),
        )));
        let executor = ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config.clone(),
        );
        let mut call = counting_call();
        call.function.name = "Read".into();
        call.function.arguments = json!({"file_path":"old.txt"}).to_string();
        assert!(executor
            .execute(&call, None, None)
            .await
            .display_output()
            .contains("old.txt"));
        assert_eq!(state.tool_cache.read().await.len(), 1);
        hook_install_permission_request(temp.path(),json!({"hookSpecificOutput":{"decision":{"behavior":"allow","updatedInput":{"filePath":"new.txt"}}}})).await;
        config
            .hook_once_ledger
            .set_permission(&call.id, HookPermissionDecision::Ask);
        let mut rx = bus.subscribe();
        let responder = tokio::spawn(watch_for_confirmation(
            bus,
            crate::types::ToolConfirmationOutcome::ProceedOnce,
        ));
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            executor.execute_audited(&mut call, None, None),
        )
        .await
        .unwrap();
        assert!(
            result.success && result.display_output().contains("new.txt"),
            "{result:?}"
        );
        assert!(!result.display_output().contains("old.txt"));
        responder.await.unwrap();
        assert_eq!(state.tool_cache.read().await.len(), 2);
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                Message::ToolStarted(_) => events.push("start"),
                Message::ToolConfirmationRequest(req) => {
                    assert_eq!(req.tool_call.args.unwrap()["file_path"], "new.txt");
                    events.push("ask");
                }
                Message::ToolFinished(_) => events.push("finish"),
                _ => {}
            }
        }
        assert_eq!(events, ["start", "ask", "finish"]);
        assert_eq!(config.hook_once_ledger.drain_results_since(0).len(), 1);
    }

    #[tokio::test]
    async fn hook_pretool_allow_is_call_local_and_never_creates_a_grant() {
        use std::sync::atomic::Ordering;
        let (executor, bus, runs, _temp) = hook_gate(Default::default());
        let call = counting_call();
        executor
            .config
            .hook_once_ledger
            .set_permission(&call.id, HookPermissionDecision::Allow);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            executor.execute(&call, None, None),
        )
        .await
        .unwrap();
        assert!(result.success, "{:?}", result.error);
        assert_eq!(executor.config.hook_once_ledger.permission(&call.id), None);
        assert_eq!(
            executor.permission_manager.check_allowed_with_identity(
                "CountingTool",
                &json!({}),
                None
            ),
            PermissionHit::None
        );
        let mut next = call;
        next.id = "next-call".into();
        let responder = tokio::spawn(watch_for_confirmation(
            bus,
            crate::types::ToolConfirmationOutcome::Cancel,
        ));
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            executor.execute(&next, None, None),
        )
        .await
        .unwrap();
        responder.await.unwrap();
        assert!(!result.success);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn hook_pretool_ask_overrides_policy_allow_and_session_grant() {
        use std::sync::atomic::Ordering;
        let (executor, bus, runs, _temp) =
            hook_gate(crate::core::policy::types::PolicyEngineConfig {
                default_decision: Some(PolicyDecision::Allow),
                ..Default::default()
            });
        executor
            .permission_manager
            .allow_tool_session_with_identity("CountingTool", None);
        let call = counting_call();
        executor
            .config
            .hook_once_ledger
            .set_permission(&call.id, HookPermissionDecision::Ask);
        let responder = tokio::spawn(watch_for_confirmation(
            bus,
            crate::types::ToolConfirmationOutcome::Cancel,
        ));
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            executor.execute(&call, None, None),
        )
        .await
        .unwrap();
        responder.await.unwrap();
        assert!(!result.success);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert_eq!(executor.config.hook_once_ledger.permission(&call.id), None);
        let result = executor.execute(&call, None, None).await;
        assert!(result.success, "{:?}", result.error);
    }

    #[tokio::test]
    async fn hook_pretool_deny_blocks_registered_and_registryless_calls() {
        use std::sync::atomic::Ordering;
        let (executor, _bus, runs, _temp) = hook_gate(Default::default());
        let call = counting_call();
        executor
            .config
            .hook_once_ledger
            .set_permission(&call.id, HookPermissionDecision::Deny);
        let result = executor.execute(&call, None, None).await;
        assert!(!result.success);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert_eq!(executor.config.hook_once_ledger.permission(&call.id), None);
        executor
            .config
            .hook_once_ledger
            .set_permission("mcp-call", HookPermissionDecision::Deny);
        assert!(matches!(
            executor
                .pass_gate_registryless("McpListServers", &json!({}), "mcp-call", None)
                .await,
            Gate::Closed(_)
        ));
        assert_eq!(
            executor.config.hook_once_ledger.permission("mcp-call"),
            None
        );
        assert!(matches!(
            executor
                .pass_gate_registryless("McpListServers", &json!({}), "next-mcp-call", None)
                .await,
            Gate::Open
        ));
    }

    #[tokio::test]
    async fn hook_pretool_registryless_allow_and_ask_are_consumed() {
        let (executor, bus, _runs, _temp) = hook_gate(Default::default());
        executor
            .config
            .hook_once_ledger
            .set_permission("allow-call", HookPermissionDecision::Allow);
        assert!(matches!(
            executor
                .pass_gate_registryless("mcp__gate__write", &json!({}), "allow-call", None)
                .await,
            Gate::Open
        ));
        assert_eq!(
            executor.config.hook_once_ledger.permission("allow-call"),
            None
        );
        assert_eq!(
            executor.permission_manager.check_allowed_with_identity(
                "mcp__gate__write",
                &json!({}),
                None
            ),
            PermissionHit::None
        );
        executor
            .config
            .hook_once_ledger
            .set_permission("ask-call", HookPermissionDecision::Ask);
        let responder = tokio::spawn(watch_for_confirmation(
            bus,
            crate::types::ToolConfirmationOutcome::Cancel,
        ));
        let gate = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            executor.pass_gate_registryless("McpListServers", &json!({}), "ask-call", None),
        )
        .await
        .unwrap();
        responder.await.unwrap();
        assert!(matches!(gate, Gate::Closed(_)));
        assert_eq!(
            executor.config.hook_once_ledger.permission("ask-call"),
            None
        );
    }

    #[tokio::test]
    async fn hook_allow_cannot_bypass_policy_deny_or_plan() {
        use crate::core::policy::types::{ApprovalMode, PolicyEngineConfig, PolicyRule};
        let deny = PolicyRule {
            tool_name: None,
            args_pattern: None,
            decision: PolicyDecision::Deny,
            priority: Some(100),
            modes: None,
            allow_redirection: None,
        };
        for policy in [
            PolicyEngineConfig {
                rules: Some(vec![deny]),
                ..Default::default()
            },
            PolicyEngineConfig {
                approval_mode: Some(ApprovalMode::Plan),
                ..Default::default()
            },
        ] {
            let (executor, _bus, runs, _temp) = hook_gate(policy);
            let call = counting_call();
            executor
                .config
                .hook_once_ledger
                .set_permission(&call.id, HookPermissionDecision::Allow);
            let result = executor.execute(&call, None, None).await;
            assert!(!result.success);
            assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
            executor
                .config
                .hook_once_ledger
                .set_permission("mcp-call", HookPermissionDecision::Allow);
            assert!(matches!(
                executor
                    .pass_gate_registryless("mcp__gate__write", &json!({}), "mcp-call", None)
                    .await,
                Gate::Closed(_)
            ));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_permission_request_allow_is_call_local_for_both_gates() {
        let (executor, bus, runs, temp) = hook_gate(Default::default());
        hook_install_permission_request(temp.path(), json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": {"behavior": "allow"}}})).await;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            executor.execute(&counting_call(), None, None),
        )
        .await
        .unwrap();
        assert!(result.success, "{:?}", result.error);
        assert!(matches!(
            executor
                .pass_gate_registryless("mcp__gate__write", &json!({}), "mcp-call", None)
                .await,
            Gate::Open
        ));
        for name in ["CountingTool", "mcp__gate__write"] {
            assert_eq!(
                executor
                    .permission_manager
                    .check_allowed_with_identity(name, &json!({}), None),
                PermissionHit::None
            );
        }
        crate::core::hooks::store::save_store(
            temp.path(),
            &crate::core::hooks::store::HookStore::default(),
        )
        .await
        .unwrap();
        let responder = tokio::spawn(watch_for_confirmation(
            bus,
            crate::types::ToolConfirmationOutcome::Cancel,
        ));
        let mut next = counting_call();
        next.id = "next-call".into();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            executor.execute(&next, None, None),
        )
        .await
        .unwrap();
        responder.await.unwrap();
        assert!(!result.success);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_permission_request_deny_stop_and_updated_input_block_execution() {
        for output in [
            json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": {"behavior": "deny", "message": "blocked"}}}),
            json!({"continue": false, "stopReason": "stop gate"}),
            json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": {"behavior": "allow", "updatedInput": {"path": "changed"}}}}),
        ] {
            // 改写后的输入必须经过第二次策略检查，即使同一响应给出了 allow。
            let (executor, _bus, runs, temp) =
                hook_gate(crate::core::policy::types::PolicyEngineConfig {
                    rules: Some(vec![crate::core::policy::types::PolicyRule {
                        tool_name: None,
                        args_pattern: Some("changed".into()),
                        decision: PolicyDecision::Deny,
                        priority: Some(100),
                        modes: None,
                        allow_redirection: None,
                    }]),
                    ..Default::default()
                });
            hook_install_permission_request(temp.path(), output).await;
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                executor.execute(&counting_call(), None, None),
            )
            .await
            .unwrap();
            assert!(!result.success, "{:?}", result);
            assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
            let mut remote = counting_call();
            remote.id = "mcp-call".into();
            remote.function.name = "mcp__gate__write".into();
            let denied = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                executor.execute_audited(&mut remote, None, None),
            )
            .await
            .unwrap();
            assert!(!denied.success);
            let reason = denied.error.unwrap();
            assert!(
                reason.contains("blocked")
                    || reason.contains("stop gate")
                    || reason.contains("denied"),
                "{reason}"
            );
            let results = executor.config.hook_once_ledger.drain_results_since(0);
            assert_eq!(
                results
                    .iter()
                    .filter(|r| r.event
                        == crate::core::hooks::store::ManagedHookEvent::PermissionRequest)
                    .count(),
                2
            );
            if results.iter().any(|r| r.output.updated_input.is_some()) {
                assert_eq!(remote.function.arguments, r#"{"path":"changed"}"#);
                assert!(reason.contains("denied"));
                assert!(result.error.unwrap().contains("denied"));
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_permission_rebuild_reports_normalized_input_once() {
        let (executor, _, runs, temp) = hook_gate(Default::default());
        hook_install_permission_request(
            temp.path(),
            json!({"hookSpecificOutput": {
                "hookEventName": "PermissionRequest",
                "decision": {"behavior": "allow", "updatedInput": {"filePath": "new.txt"}}
            }}),
        )
        .await;
        let mut call = counting_call();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            executor.execute_audited(&mut call, None, None),
        )
        .await
        .unwrap();
        assert!(result.success, "{result:?}");
        assert_eq!(call.function.arguments, r#"{"file_path":"new.txt"}"#);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            executor
                .config
                .hook_once_ledger
                .drain_results_since(0)
                .len(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_permission_request_ask_reaches_user_confirmation() {
        let (executor, bus, runs, temp) = hook_gate(Default::default());
        hook_install_permission_request(temp.path(), json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": {"behavior": "ask"}}})).await;
        let responder = tokio::spawn(watch_for_confirmation(
            bus,
            crate::types::ToolConfirmationOutcome::Cancel,
        ));
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            executor.execute(&counting_call(), None, None),
        )
        .await
        .unwrap();
        responder.await.unwrap();
        assert!(!result.success);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_allow_preserves_sensitive_and_tool_forced_confirmation() {
        for pretool in [false, true] {
            for sensitive in [false, true] {
                let (executor, bus, runs, temp) = hook_gate(Default::default());
                let tool: Arc<dyn crate::core::tools::tools::BaseDeclarativeTool> = if sensitive {
                    Arc::new(CountingTool { runs: runs.clone() })
                } else {
                    Arc::new(SelfPromptingTool { runs: runs.clone() })
                };
                let name = if sensitive {
                    "Read"
                } else {
                    "SelfPromptingTool"
                };
                let args = if sensitive {
                    json!({"file_path": temp.path().join(".env")})
                } else {
                    json!({})
                };
                let invocation = tool.create_invocation(args.clone()).unwrap();
                if pretool {
                    executor
                        .config
                        .hook_once_ledger
                        .set_permission("hard-gate", HookPermissionDecision::Allow);
                }
                // 即便两次事件都 allow，也不能替敏感路径或逐次确认作决定。
                hook_install_permission_request(temp.path(), json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": {"behavior": "allow"}}})).await;
                let responder = tokio::spawn(watch_for_confirmation(
                    bus,
                    crate::types::ToolConfirmationOutcome::Cancel,
                ));
                let gate = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    executor.pass_gate(GateInput {
                        tool_name: name,
                        args: &args,
                        tool: tool.as_ref(),
                        invocation: invocation.as_ref(),
                        permission_identity: None,
                        requires_invocation_confirmation: tool.requires_invocation_confirmation(),
                        originating_tool_call_id: "hard-gate",
                        abort_signal: None,
                    }),
                )
                .await
                .unwrap();
                responder.await.unwrap();
                assert!(matches!(gate, Gate::Closed(_)));
                assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
            }
        }
    }

    /// 回归（用户报的那个现象）：没人批准时，等待**必须继续挂着**，工具也一步不许跑。
    ///
    /// 修复前这里是 `timeout(600s, …)`：用户只是离开了一会儿，回来就看到
    /// `Confirmation timeout or error: Confirmation timed out`，模型据此宣布这个工具
    /// 不可用 —— 一次没人否决的请求，在用户眼前自己变成了失败。
    #[tokio::test]
    async fn an_unanswered_confirmation_never_turns_into_a_failure() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let (executor, _bus, runs) = counting_gate();
        let call = counting_call();
        let waiting = executor.execute(&call, None, None);
        tokio::pin!(waiting);

        tokio::select! {
            biased;
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            early = &mut waiting => panic!(
                "没人回答，等待就结束了：{early:?} —— 计时器把'还没决定'写成了'被拒绝'"
            ),
        }

        assert_eq!(runs.load(Ordering::SeqCst), 0, "没批准就执行了工具");
    }

    /// 用户按 ESC 取消之后：不再等，工具也绝不能跑，报错里不许出现"超时"。
    #[tokio::test]
    async fn a_cancelled_confirmation_never_runs_the_tool() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let (executor, bus, runs) = counting_gate();
        let responder = tokio::spawn(watch_for_confirmation(
            bus.clone(),
            crate::types::ToolConfirmationOutcome::Cancel,
        ));

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            executor.execute(&counting_call(), None, None),
        )
        .await
        .expect("用户取消后必须立刻返回");
        responder.await.expect("responder task");

        assert!(!result.success, "被拒绝的调用不能报成功");
        assert_eq!(runs.load(Ordering::SeqCst), 0, "用户没批准，工具却跑了");
        let error = result.error.unwrap_or_default();
        assert!(
            !error.contains("timed out"),
            "取消不是超时，报错里不该出现 timed out：{error}"
        );
        assert!(
            error.contains("declined"),
            "报错要说明是用户拒绝了，而不是笼统的失败：{error}"
        );
    }

    #[tokio::test]
    async fn task_cancellation_ends_pending_approval_without_running_the_tool() {
        let (executor, bus, runs) = counting_gate();
        let mut receiver = bus.subscribe();
        let token = tokio_util::sync::CancellationToken::new();
        let cancel = token.clone();
        let canceller = tokio::spawn(async move {
            while let Ok(message) = receiver.recv().await {
                if let Message::ToolConfirmationRequest(_) = message {
                    cancel.cancel();
                    return;
                }
            }
            panic!("confirmation bus closed before request");
        });
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            executor.execute(&counting_call(), None, Some(token)),
        )
        .await
        .expect("task cancellation must release approval wait");
        canceller.await.unwrap();
        assert!(!result.success);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!result.error.unwrap_or_default().contains("timed out"));
    }

    /// 用户批准之后照常执行 —— 门禁没有把路堵死。
    #[tokio::test]
    async fn an_approved_confirmation_runs_the_tool() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let (executor, bus, runs) = counting_gate();
        let responder = tokio::spawn(watch_for_confirmation(
            bus.clone(),
            crate::types::ToolConfirmationOutcome::ProceedOnce,
        ));

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            executor.execute(&counting_call(), None, None),
        )
        .await
        .expect("批准之后必须立刻返回");
        responder.await.expect("responder task");

        assert!(result.success, "批准后应当执行成功：{:?}", result.error);
        assert_eq!(runs.load(Ordering::SeqCst), 1, "批准后工具应当恰好跑一次");
    }

    /// 回归（用户报的现象）：「允许本会话」必须真的生效。
    ///
    /// `ReconfirmingTool` 是 `EditTool` 在 `folder_trust` 打开时的形状 ——
    /// `requires_invocation_confirmation() == true`。修复前门禁里有这么一句：
    ///
    /// ```ignore
    /// if !approved && !requires_invocation_confirmation && … { /* 查授权 */ }
    /// ```
    ///
    /// 工具只要自带逐次确认，这块就被整块跳过；于是「允许本会话」把授权**写进去
    /// 了却永远读不回来**，用户点完还是每次弹框。
    #[tokio::test]
    async fn allow_for_session_survives_a_tool_that_demands_a_per_invocation_check() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let (executor, bus, runs) = reconfirming_gate();
        let prompts = Arc::new(AtomicUsize::new(0));
        let responder = tokio::spawn(respond_to_each_confirmation(
            bus.clone(),
            vec![crate::types::ToolConfirmationOutcome::AllowSession],
        ));
        let counting = tokio::spawn(count_each_confirmation(bus.clone(), prompts.clone()));

        for _ in 0..3 {
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                executor.execute(&reconfirming_call(), None, None),
            )
            .await
            .expect("批准之后必须立刻返回");
            assert!(result.success, "每次调用都应成功：{:?}", result.error);
        }
        // 让计数任务把缓冲区里最后几条确认请求排空再收工，否则读到的数字偏小。
        settle().await;
        responder.abort();
        counting.abort();

        assert_eq!(
            prompts.load(Ordering::SeqCst),
            1,
            "点了「允许本会话」之后不该再弹第二次"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 3, "三次调用都应真正执行");
    }

    /// 回归：「总是允许」也一样要生效 —— 它落到磁盘，跨会话读回来。
    #[tokio::test]
    async fn always_allow_survives_a_tool_that_demands_a_per_invocation_check() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let (executor, bus, _runs) = reconfirming_gate();
        let prompts = Arc::new(AtomicUsize::new(0));
        let responder = tokio::spawn(respond_to_each_confirmation(
            bus.clone(),
            vec![crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave],
        ));
        let counting = tokio::spawn(count_each_confirmation(bus.clone(), prompts.clone()));

        for _ in 0..3 {
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                executor.execute(&reconfirming_call(), None, None),
            )
            .await
            .expect("批准之后必须立刻返回");
            assert!(result.success, "每次调用都应成功：{:?}", result.error);
        }
        settle().await;
        responder.abort();
        counting.abort();

        assert_eq!(
            prompts.load(Ordering::SeqCst),
            1,
            "点了「总是允许」之后不该再弹第二次"
        );
    }

    /// 反向保证：工具自己的逐次检查仍然有话语权 —— 通用授权不能让它闭嘴。
    ///
    /// 这条锁的是 `requires_invocation_confirmation` 真正的用途：工具知道
    /// 参数级/路径级的顾虑（Edit 关心未信任目录），通用授权不该替它做主。
    /// 放宽的只是"它能否否决用户的授权"，不是"它能否说话"。
    #[tokio::test]
    async fn a_per_invocation_check_still_outranks_a_session_grant() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let (executor, bus, _runs) = gate_with(
            Arc::new(SelfPromptingTool {
                runs: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let prompts = Arc::new(AtomicUsize::new(0));
        // 第一次只批准这一次；第二次给一个「本会话」授权。
        let responder = tokio::spawn(respond_to_each_confirmation(
            bus.clone(),
            vec![
                crate::types::ToolConfirmationOutcome::ProceedOnce,
                crate::types::ToolConfirmationOutcome::AllowSession,
            ],
        ));
        let counting = tokio::spawn(count_each_confirmation(bus.clone(), prompts.clone()));

        for _ in 0..3 {
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                executor.execute(&self_prompting_call(), None, None),
            )
            .await
            .expect("批准之后必须立刻返回");
            assert!(result.success, "每次调用都应成功：{:?}", result.error);
        }
        settle().await;
        responder.abort();
        counting.abort();

        assert_eq!(
            prompts.load(Ordering::SeqCst),
            3,
            "工具自己提出的确认不能被「本会话允许」吞掉"
        );
    }

    /// 真实提问工具必须经过 pass_gate/bus/callback；Auto 或会话 grant 都不是答案。
    #[tokio::test]
    async fn ask_user_question_reaches_bus_despite_auto_and_session_approval() {
        use crate::core::config::ConfigParameters;
        use crate::core::policy::{ApprovalMode, PolicyEngine, PolicyEngineConfig};
        use crate::core::tools::ask_user_question::AskUserQuestionTool;
        use crate::types::{AskUserAnswer, ToolConfirmationOutcome};

        for mode in [
            ApprovalMode::Auto,
            ApprovalMode::Default,
            ApprovalMode::BypassPermissions,
        ] {
            let temp = tempfile::tempdir().unwrap();
            std::fs::create_dir(temp.path().join(".star")).unwrap();
            let config = Arc::new(Config::new(ConfigParameters {
                target_dir: temp.path().to_path_buf(),
                cwd: temp.path().to_path_buf(),
                ..Default::default()
            }));
            let bus = Arc::new(MessageBus::new(
                PolicyEngine::new(PolicyEngineConfig {
                    approval_mode: Some(mode),
                    ..Default::default()
                }),
                false,
            ));
            let registry = Arc::new(ToolRegistry::new(config.clone()));
            registry.register_tool(Arc::new(AskUserQuestionTool::new(
                config.clone(),
                bus.clone(),
            )));
            let executor = ToolExecutor::new(
                StarClient::new("", None, None, None, None),
                registry,
                Some(bus.clone()),
                config,
            );
            executor
                .permission_manager
                .allow_tool_session_with_identity("AskUserQuestion", None);
            let mut requests = bus.subscribe();
            let responder_bus = bus.clone();
            let responder = async move {
                let mut count = 0;
                for outcome in [
                    ToolConfirmationOutcome::UserAnswers {
                        answers: vec![AskUserAnswer {
                            question: "Pick".into(),
                            selected: vec!["A".into()],
                            text_input: None,
                        }],
                    },
                    ToolConfirmationOutcome::ProceedOnce,
                    ToolConfirmationOutcome::AllowSession,
                ] {
                    let request = loop {
                        if let Message::ToolConfirmationRequest(request) =
                            requests.recv().await.unwrap()
                        {
                            break request;
                        }
                    };
                    assert_eq!(request.tool_call.name, "AskUserQuestion");
                    assert_eq!(
                        request.originating_tool_call_id.as_deref(),
                        Some("ask-gate")
                    );
                    responder_bus
                        .publish(Message::ToolConfirmationResponse(
                            ToolConfirmationResponse::from_user_decision(
                                request.correlation_id,
                                outcome,
                                None,
                            ),
                        ))
                        .await
                        .unwrap();
                    count += 1;
                }
                count
            };
            let caller = async {
                for expects_success in [true, false, false] {
                    let result = executor.execute(&StarToolCall {
                        id: "ask-gate".into(), call_type: "function".into(),
                        function: crate::types::StarToolCallFunction {
                            name: "AskUserQuestion".into(),
                            arguments: json!({"questions": [{"question": "Pick", "options": [{"label": "A"}]}]}).to_string(),
                        },
                    }, None, None).await;
                    assert_eq!(result.success, expects_success, "{:?}", result.error);
                    if expects_success {
                        assert!(result.llm_content.unwrap().contains("\"Pick\"=\"A\""));
                    } else {
                        assert!(result.error.unwrap().contains("interaction not completed"));
                    }
                }
            };
            // 测试限时只防测试挂死；生产门控仍无用户答题超时。
            let (_, count) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(caller, responder)
            })
            .await
            .expect("every call must reach the confirmation bus and receive its callback");
            assert_eq!(count, 3);
            assert_eq!(bus.auto_classifier_stats().await.total_classifications, 0);
        }
    }

    /// 中断这一轮必须让等待立刻收手：用户不想等了，剩下的就不该继续挂着。
    #[tokio::test]
    async fn interrupting_the_turn_unblocks_the_gate_and_skips_the_tool() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let (executor, _bus, runs) = counting_gate();
        let token = tokio_util::sync::CancellationToken::new();

        let call = counting_call();
        let waiting = executor.execute(&call, None, Some(token.clone()));
        tokio::pin!(waiting);

        let interrupter = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            token.cancel();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(waiting, interrupter)
        })
        .await
        .expect("中断后必须立刻返回");

        assert!(!result.success, "被中断的调用不能报成功");
        assert_eq!(runs.load(Ordering::SeqCst), 0, "中断时工具不该跑");
        let error = result.error.unwrap_or_default();
        assert!(
            error.contains("interrupted"),
            "报错要如实说是被中断，别让模型以为换个写法就能过：{error}"
        );
    }

    /// 字符串保护集必须从 schema 推导，包含嵌套在 `items` 里的子字段
    /// （MultiEdit 的 `edits[].old_string` 形状）；数字型字段保持可转换。
    #[test]
    fn collected_string_keys_come_from_the_tool_schema() {
        let mut out = std::collections::HashSet::new();
        ToolExecutor::collect_string_typed_keys(
            &json!({
                "type": "object",
                "properties": {
                    "edits": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_string": { "type": "string" },
                                "count": { "type": "integer" }
                            }
                        }
                    },
                    "note": { "type": "string" }
                }
            }),
            &mut out,
        );
        assert!(
            out.contains("old_string"),
            "嵌套在 items 里的字符串字段必须豁免"
        );
        assert!(out.contains("note"));
        assert!(!out.contains("count"), "数字型字段必须保持可转换");
    }

    /// 受保护键的数字样字符串不得被数字化；未保护键保持旧行为（转换）。
    #[test]
    fn fix_string_numbers_respects_protected_keys() {
        let protected: std::collections::HashSet<String> =
            ["old_string".to_string()].into_iter().collect();
        let out = ToolExecutor::fix_string_numbers(
            json!({ "old_string": "42", "count": "7", "list": ["5", "x"] }),
            &protected,
        );
        assert_eq!(
            out["old_string"],
            json!("42"),
            "数字样的替换文本必须保持字符串"
        );
        assert_eq!(out["count"], json!(7));
        assert_eq!(out["list"], json!([5, "x"]));
    }
}

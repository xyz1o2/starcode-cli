use super::store::{condition_matches, list_hooks, matcher_matches, ManagedHookEvent};
use std::process::Stdio;

#[derive(Debug, Clone)]
pub struct HookRunContext {
    pub user_message: String,
    pub status: String,
    pub tool_name: Option<String>,
    pub tool_arguments: Option<String>,
    pub tool_success: Option<bool>,
    pub stop_reason: Option<String>,
    pub stop_hook_active: bool,
    /// 确认请求的 id —— 外部 harness 用它应答 remote inbox 的 `approve_tool`。
    ///
    /// 工具前置、确认和完成审计共用调用 ID。
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HookRunResult {
    /// 已交接到后台的结果只提供反馈，不代表同步门禁已拒绝调用。
    pub background: bool,
    pub name: String,
    pub event: ManagedHookEvent,
    pub blocking: bool,
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub error: Option<String>,
    /// 来自 hook 定义的 `statusMessage`；展示面优先于 `name`。
    pub status_message: Option<String>,
    /// 解析后的结构化输出（exit 0 的 stdout JSON）。无效/非 JSON 时为默认值。
    pub output: HookOutput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPermissionDecision {
    Allow,
    Ask,
    Deny,
}

/// 只有成功退出且事件匹配的 JSON 才能影响参数和权限。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookOutput {
    /// stdout 是否被成功解析为 JSON 对象。
    pub parsed_json: bool,
    /// 顶层 `decision`（原样小写保存，如 "block" / "approve"）。
    pub decision: Option<String>,
    /// 顶层 `reason`，或 `hookSpecificOutput.permissionDecisionReason`。
    pub reason: Option<String>,
    /// `hookSpecificOutput.additionalContext`。
    pub additional_context: Option<String>,
    /// 顶层 `systemMessage`。
    pub system_message: Option<String>,
    /// 顶层 `suppressOutput`。
    pub suppress_output: bool,
    /// 本次结果是否因 JSON 决策（而非 exit 2）被转为阻断。
    pub requested_block: bool,
    pub permission_decision: Option<HookPermissionDecision>,
    pub updated_input: Option<serde_json::Value>,
    pub continue_execution: bool,
    pub stop_reason: Option<String>,
}

impl Default for HookOutput {
    fn default() -> Self {
        Self {
            parsed_json: false,
            decision: None,
            reason: None,
            additional_context: None,
            system_message: None,
            suppress_output: false,
            requested_block: false,
            permission_decision: None,
            updated_input: None,
            continue_execution: true,
            stop_reason: None,
        }
    }
}

/// 可阻断事件：exit 2 / JSON block/deny 只对这些事件生效；其余为通知类，
/// 阻断请求被忽略（只记录在 output.requested_block）。
fn event_can_block(event: &ManagedHookEvent) -> bool {
    matches!(
        event,
        ManagedHookEvent::PreToolUse
            | ManagedHookEvent::UserPromptSubmit
            | ManagedHookEvent::Stop
            | ManagedHookEvent::SubagentStop
            | ManagedHookEvent::PermissionRequest
            | ManagedHookEvent::BeforeAgent
            | ManagedHookEvent::BeforeModel
            | ManagedHookEvent::BeforeToolSelection
    )
}

fn non_empty(v: Option<&serde_json::Value>) -> Option<String> {
    v.and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 解析 stdout 为 [`HookOutput`]。无效 JSON、非对象、空串都返回默认值。
fn parse_hook_output(stdout: &str, event: &ManagedHookEvent) -> HookOutput {
    let text = stdout.trim();
    if !text.starts_with('{') {
        return HookOutput::default();
    }
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(text) else {
        return HookOutput::default();
    };
    let specific = map
        .get("hookSpecificOutput")
        .and_then(|v| v.as_object())
        // 只接受与当前事件匹配（或未声明事件名）的 hookSpecificOutput。
        .filter(|o| match o.get("hookEventName").and_then(|v| v.as_str()) {
            Some(name) => name == event.as_str(),
            None => true,
        });
    let decision = non_empty(map.get("decision")).map(|s| s.to_lowercase());
    let mut reason = non_empty(map.get("reason"));
    let mut requested_block = decision.as_deref() == Some("block");
    let mut permission_decision = None;
    let mut updated_input = None;
    if let Some(spec) = specific {
        let permission = match event {
            ManagedHookEvent::PreToolUse => spec.get("permissionDecision"),
            ManagedHookEvent::PermissionRequest => {
                spec.get("decision").and_then(|v| v.get("behavior"))
            }
            _ => None,
        }
        .and_then(|v| v.as_str());
        permission_decision = match permission {
            Some("allow") => Some(HookPermissionDecision::Allow),
            Some("ask") => Some(HookPermissionDecision::Ask),
            Some("deny") => Some(HookPermissionDecision::Deny),
            _ => None,
        };
        if matches!(
            event,
            ManagedHookEvent::PreToolUse | ManagedHookEvent::PermissionRequest
        ) {
            let fields = if matches!(event, ManagedHookEvent::PermissionRequest) {
                spec.get("decision")
                    .and_then(|v| v.as_object())
                    .unwrap_or(spec)
            } else {
                spec
            };
            reason = non_empty(spec.get("permissionDecisionReason"))
                .or_else(|| non_empty(fields.get("message")))
                .or(reason);
            if let Some(input) = fields.get("updatedInput") {
                if input.is_object() {
                    updated_input = Some(input.clone());
                } else {
                    // 不能把无效改写静默降级成对原参数的 allow。
                    permission_decision = Some(HookPermissionDecision::Deny);
                    reason = Some(crate::core::i18n::t1("hook.invalid_updated_input"));
                }
            }
        }
        requested_block |= permission_decision == Some(HookPermissionDecision::Deny);
    }
    let continue_execution = map
        .get("continue")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let stop_reason = non_empty(map.get("stopReason"));
    HookOutput {
        parsed_json: true,
        decision,
        reason,
        additional_context: specific.and_then(|o| non_empty(o.get("additionalContext"))),
        system_message: non_empty(map.get("systemMessage")),
        suppress_output: map
            .get("suppressOutput")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        requested_block,
        permission_decision,
        updated_input,
        continue_execution,
        stop_reason,
    }
}

/// 纯判定：由退出信息得到 (success, blocking, error, output)。
///
/// - exit 2：可阻断事件 → success=false、blocking=true，原因取 stderr（回落 stdout）；
///   不可阻断事件 → 视为普通失败（success=false），blocking 保持 hook 配置值，
///   不自动升级。
/// - exit 0 + JSON block/deny：可阻断事件 → success=false、blocking=true，
///   error=reason；不可阻断事件忽略。
/// - 其它非零：success=false，blocking 保持配置值（原生 `blocking:true` 语义不变）。
/// - 非零退出码上的 JSON 不解析（视为无效），避免非零 + JSON 误放行/误阻断。
fn finalize_outcome(
    configured_blocking: bool,
    event: &ManagedHookEvent,
    exit_ok: bool,
    code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> (bool, bool, Option<String>, HookOutput) {
    let can_block = event_can_block(event);
    if exit_ok {
        let mut output = parse_hook_output(stdout, event);
        if !output.continue_execution {
            let reason = output
                .stop_reason
                .clone()
                .or_else(|| output.reason.clone())
                .unwrap_or_else(|| "Execution stopped by hook".to_string());
            return (false, true, Some(reason), output);
        }
        if output.requested_block && can_block {
            let reason = output
                .reason
                .clone()
                .unwrap_or_else(|| "hook requested block".to_string());
            return (false, true, Some(reason), output);
        }
        if output.requested_block {
            // 不可阻断事件：保留诉求但不生效。
            output.requested_block = false;
        }
        return (true, configured_blocking, None, output);
    }
    if code == Some(2) && can_block {
        let reason = [stderr, stdout]
            .iter()
            .map(|s| s.trim())
            .find(|s| !s.is_empty())
            .map(|s| s.to_string());
        return (false, true, reason, HookOutput::default());
    }
    (false, configured_blocking, None, HookOutput::default())
}

impl HookRunResult {
    /// 用户可见的 hook 标签：有 `statusMessage` 用它，否则回落到 hook 名。
    pub fn display_label(&self) -> &str {
        self.status_message
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.name)
    }
}

/// `once` 的会话级账本：由会话所有者显式持有并传入，不同会话各持一份，
/// 不存在进程全局状态。克隆共享同一份（同会话内多处调用共用）。
#[derive(Debug, Clone, Default)]
pub struct OnceLedger(std::sync::Arc<HookSession>);

#[derive(Debug, Default)]
struct HookSession {
    claimed: std::sync::Mutex<std::collections::HashSet<(std::path::PathBuf, String)>>,
    results: std::sync::Mutex<Vec<HookRunResult>>,
    permissions: std::sync::Mutex<std::collections::HashMap<String, HookPermissionDecision>>,
    background: std::sync::atomic::AtomicUsize,
    rewake_background: std::sync::atomic::AtomicUsize,
    changed: tokio::sync::Notify,
    notes: std::sync::Mutex<Vec<String>>,
    shell_session:
        std::sync::RwLock<Option<std::sync::Arc<crate::core::tools::shell_env::ShellSessionState>>>,
    cancel: std::sync::Mutex<tokio_util::sync::CancellationToken>,
}

impl OnceLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// 环境脚本归属当前会话，不从 hook 的 working_dir 推导共享目录。
    pub(crate) fn bind_shell_session(
        &self,
        shell: std::sync::Arc<crate::core::tools::shell_env::ShellSessionState>,
    ) {
        *self
            .0
            .shell_session
            .write()
            .unwrap_or_else(|p| p.into_inner()) = Some(shell);
    }

    fn record_background(&self, result: HookRunResult, rewake: bool, manual_compact: bool) {
        // 手动操作可能已经结束；只保留可见备注，不把迟到的反馈当成下轮输入。
        if manual_compact {
            if !result.output.suppress_output {
                if let Some(note) = result.output.system_message {
                    self.defer_note(note);
                }
            }
        } else {
            self.record_results(&[background_result(result, rewake)]);
        }
    }

    pub(crate) fn record_results(&self, results: &[HookRunResult]) {
        self.0
            .results
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend_from_slice(results);
        self.0.changed.notify_waiters();
    }

    pub(crate) fn drain_results_since(&self, start: usize) -> Vec<HookRunResult> {
        let mut results = self.0.results.lock().unwrap_or_else(|p| p.into_inner());
        let start = start.min(results.len());
        results.drain(start..).collect()
    }

    /// 批内只观察停止请求，等所有工具消息配对后由主循环统一消费输出。
    pub(crate) fn pending_stop(&self) -> Option<String> {
        let results = self.0.results.lock().unwrap_or_else(|p| p.into_inner());
        results.iter().find_map(|result| {
            (!result.output.continue_execution).then(|| {
                result
                    .output
                    .stop_reason
                    .clone()
                    .or_else(|| result.error.clone())
                    .unwrap_or_else(|| result.display_label().to_owned())
            })
        })
    }

    pub(crate) fn set_permission(&self, id: &str, decision: HookPermissionDecision) {
        self.0
            .permissions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_owned(), decision);
    }

    #[cfg(test)]
    pub(crate) fn permission(&self, id: &str) -> Option<HookPermissionDecision> {
        self.0
            .permissions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .copied()
    }

    pub(crate) fn has_background(&self) -> bool {
        self.0.background.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    pub(crate) async fn wait_for_background(&self) {
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.has_background() {
                return;
            }
            changed.await;
        }
    }

    pub(crate) fn has_rewake_background(&self) -> bool {
        self.0
            .rewake_background
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
    }

    pub(crate) async fn wait_for_rewake_background(&self) {
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.has_rewake_background() {
                return;
            }
            changed.await;
        }
    }

    pub(crate) fn cancel_background(&self) {
        self.0
            .cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cancel();
    }

    /// 取消当前代并等待所有后台收集器退出。保留 once 记录，下一回合使用新令牌。
    pub(crate) async fn cancel_pending(&self) {
        self.cancel_background();
        self.wait_for_background().await;
        self.drain_results_since(0);
        self.0
            .permissions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        *self.0.cancel.lock().unwrap_or_else(|p| p.into_inner()) = Default::default();
    }

    pub(crate) async fn reset_session(&self) {
        self.cancel_pending().await;
        self.0
            .claimed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.take_notes();
    }

    /// 没有 UI direct channel 的 headless 调用由 CLI 边界统一投递。
    pub(crate) fn defer_note(&self, note: String) {
        self.0
            .notes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(note);
    }

    pub(crate) fn take_notes(&self) -> Vec<String> {
        let mut notes =
            std::mem::take(&mut *self.0.notes.lock().unwrap_or_else(|p| p.into_inner()));
        for result in self
            .0
            .results
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter_mut()
        {
            if !result.output.suppress_output {
                notes.extend(result.output.system_message.take());
            }
        }
        notes
    }

    pub(crate) fn discard_terminal_results(&self) {
        self.0
            .results
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|r| {
                !matches!(
                    r.event,
                    ManagedHookEvent::AfterAgent
                        | ManagedHookEvent::Notification
                        | ManagedHookEvent::StopFailure
                )
            });
    }

    pub(crate) fn take_permission(&self, id: &str) -> Option<HookPermissionDecision> {
        self.0
            .permissions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id)
    }

    fn key(event: &ManagedHookEvent, hook: &super::store::ManagedHook) -> String {
        format!(
            "{}\0{}\0{}\0{:?}",
            event.as_str(),
            hook.name,
            hook.command,
            hook.args
        )
    }

    /// 首次登记返回 true（应执行）；已登记返回 false（本会话跳过）。
    fn claim_at(
        &self,
        root: &std::path::Path,
        event: &ManagedHookEvent,
        hook: &super::store::ManagedHook,
    ) -> bool {
        let mut set = self.0.claimed.lock().unwrap_or_else(|p| p.into_inner());
        set.insert((root.to_owned(), Self::key(event, hook)))
    }
}

pub async fn run_hooks(
    project_root: &std::path::Path,
    event: ManagedHookEvent,
    context: &HookRunContext,
) -> Result<Vec<HookRunResult>, String> {
    let hooks = list_hooks(project_root).await?;
    run_defined_hooks(project_root, event, context, &hooks).await
}

/// 加载项目 hooks，并复用调用方持有的会话账本。
pub(crate) async fn run_hooks_scoped(
    project_root: &std::path::Path,
    event: ManagedHookEvent,
    context: &HookRunContext,
    once_ledger: &OnceLedger,
) -> Result<Vec<HookRunResult>, String> {
    let hooks = list_hooks(project_root).await?;
    run_defined_hooks_scoped(project_root, event, context, &hooks, Some(once_ledger)).await
}

/// 运行显式传入的定义级 hooks，不写入或修改项目配置。
pub(crate) async fn run_defined_hooks(
    project_root: &std::path::Path,
    event: ManagedHookEvent,
    context: &HookRunContext,
    hooks: &[super::store::ManagedHook],
) -> Result<Vec<HookRunResult>, String> {
    run_defined_hooks_scoped(project_root, event, context, hooks, None).await
}

/// 带会话 `once` 账本的版本。`once_ledger` 为 `None` 时没有会话作用域，
/// `once` hook 退化为每次执行（不伪造跨会话的去重）。
pub(crate) async fn run_defined_hooks_scoped(
    project_root: &std::path::Path,
    event: ManagedHookEvent,
    context: &HookRunContext,
    hooks: &[super::store::ManagedHook],
    once_ledger: Option<&OnceLedger>,
) -> Result<Vec<HookRunResult>, String> {
    run_with_owner(
        project_root,
        event,
        context,
        hooks,
        once_ledger,
        once_ledger,
    )
    .await
}

/// 子代理生命周期用父会话的 once 去重，但结果和子进程只属于执行中的子会话。
pub(crate) async fn run_with_owner(
    project_root: &std::path::Path,
    event: ManagedHookEvent,
    context: &HookRunContext,
    hooks: &[super::store::ManagedHook],
    once_ledger: Option<&OnceLedger>,
    owner: Option<&OnceLedger>,
) -> Result<Vec<HookRunResult>, String> {
    // 安全门禁在真正执行前统一判定：显式传入的定义级 hook 也走这里，不能只
    // 依赖 list_hooks 的过滤。配置不可读/不可解析时返回诊断，由受保护动作
    // （PreToolUse）fail-closed。
    let decision =
        super::policy::resolve_hooks_gate(project_root).map_err(|error| error.diagnostic())?;
    // 压缩事件按触发方式匹配，不要把 manual/auto 伪装成工具名传给脚本。
    let compact_args = match event {
        ManagedHookEvent::PreCompact | ManagedHookEvent::PostCompact => context
            .tool_arguments
            .as_deref()
            .and_then(|args| serde_json::from_str::<serde_json::Value>(args).ok()),
        _ => None,
    };
    let match_query = match event {
        ManagedHookEvent::PreCompact | ManagedHookEvent::PostCompact => compact_args
            .as_ref()
            .and_then(|args| args.get("trigger")?.as_str()),
        _ => context.tool_name.as_deref(),
    };
    let manual_compact = compact_args.is_some() && match_query == Some("manual");
    let selected: Vec<_> = hooks
        .iter()
        .filter(|h| super::policy::hook_allowed(decision, h))
        .filter(|h| h.enabled && h.event == event)
        // matcher 是外部工具配置带来的过滤条件。`/hooks add` 建的 hook
        // matcher 为 None，即不过滤 —— 保持既有行为不变。
        .filter(|h| {
            if matches!(
                &event,
                ManagedHookEvent::SubagentStart | ManagedHookEvent::SubagentStop
            ) {
                subagent_matcher_matches(h.matcher.as_deref(), context.tool_name.as_deref())
            } else {
                matcher_matches(h.matcher.as_deref(), match_query)
            }
        })
        .collect();

    let mut out = Vec::new();
    let mut current_context = context.clone();
    for hook in selected {
        // `if` 是 matcher 之上的第二层条件，按**当前**上下文判定：链式 handler
        // 改写过 tool_arguments 之后，后面的 handler 看到的就是改写后的参数。
        // 不命中就跳过，而且不消耗 `once` —— 条件没满足不算「执行过一次」。
        if !condition_matches(
            hook.if_condition.as_deref(),
            match_query,
            current_context.tool_arguments.as_deref(),
        ) {
            continue;
        }
        if hook.once {
            if let Some(ledger) = owner {
                if !ledger.claim_at(project_root, &event, hook) {
                    continue;
                }
            }
        }
        let result = run_configured_hook(
            hook,
            project_root,
            &event,
            &current_context,
            once_ledger,
            owner,
            manual_compact,
        )
        .await;
        if let Some(result) = result {
            // 后续同步 handler 看到前一个 handler 改写后的参数。
            if result.success {
                if let Some(input) = &result.output.updated_input {
                    current_context.tool_arguments = Some(input.to_string());
                }
            }
            let stopped = !result.output.continue_execution;
            out.push(result);
            if stopped {
                break;
            }
        }
    }

    // 手动压缩的同步结果由本次操作消费，不把停止指令或上下文交给下一轮。
    if let Some(ledger) = once_ledger.filter(|_| !manual_compact) {
        ledger.record_results(&out);
    }
    Ok(out)
}

/// 类型别名只在生命周期事件中归一；正则仍只匹配原始名称。
fn subagent_matcher_matches(matcher: Option<&str>, name: Option<&str>) -> bool {
    if matcher_matches(matcher, name) {
        return true;
    }
    let (Some(pattern), Some(name)) = (matcher, name) else {
        return false;
    };
    if !pattern
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_- ,|".contains(c))
    {
        return false;
    }
    let normalize = |value: &str| {
        value
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect::<String>()
    };
    let Some(kind) = [
        crate::core::agents::SubagentType::GeneralPurpose,
        crate::core::agents::SubagentType::Explorer,
        crate::core::agents::SubagentType::Analyzer,
        crate::core::agents::SubagentType::Editor,
        crate::core::agents::SubagentType::CodeReviewer,
    ]
    .into_iter()
    .find(|kind| {
        [kind.as_str(), kind.user_facing_name()]
            .iter()
            .any(|alias| normalize(alias) == normalize(name))
    }) else {
        return false;
    };
    pattern.split(['|', ',']).any(|part| {
        let part = normalize(part);
        !part.is_empty()
            && [kind.as_str(), kind.user_facing_name()]
                .iter()
                .any(|alias| normalize(alias) == part)
    })
}

#[cfg(test)]
mod matcher_tests {
    use super::*;

    #[test]
    fn subagent_matchers_accept_display_and_slug_aliases_only_for_lifecycle() {
        assert!(subagent_matcher_matches(
            Some("general-purpose"),
            Some("general_purpose")
        ));
        assert!(subagent_matcher_matches(
            Some("Explore|Analyze"),
            Some("explorer")
        ));
        assert!(!matcher_matches(
            Some("general-purpose"),
            Some("general_purpose")
        ));
        assert!(subagent_matcher_matches(
            Some("custom-agent"),
            Some("custom-agent")
        ));
        assert!(!subagent_matcher_matches(
            Some("custom-agent"),
            Some("other-agent")
        ));
    }
}

/// 独立进程组确保超时、取消或 future 被丢弃时不会留下脚本子进程。
struct HookProcessGroup {
    #[cfg(unix)]
    id: u32,
    armed: bool,
}

impl Drop for HookProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.armed && self.id > 0 && self.id <= i32::MAX as u32 {
            // 仅操作本 hook 在 spawn 时创建的进程组。
            unsafe { libc::kill(-(self.id as i32), libc::SIGKILL) };
        }
    }
}

/// 等待方被取消时中止子任务；后台交接时由结果收集器接管所有权。
struct HookTaskGuard(tokio::task::AbortHandle);

impl Drop for HookTaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct BackgroundHookGuard {
    session: std::sync::Weak<HookSession>,
    rewake: bool,
}

impl Drop for BackgroundHookGuard {
    fn drop(&mut self) {
        if let Some(session) = self.session.upgrade() {
            session
                .background
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            if self.rewake {
                session
                    .rewake_background
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
            session.changed.notify_waiters();
        }
    }
}

impl Drop for HookSession {
    fn drop(&mut self) {
        self.cancel
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .cancel();
    }
}

/// 后台输出不能影响已经通过的工具门禁；rewake 只把 exit 2 转成反馈。
fn background_result(mut result: HookRunResult, rewake: bool) -> HookRunResult {
    result.background = true;
    result.output.permission_decision = None;
    result.output.updated_input = None;
    result.output.continue_execution = true;
    result.output.stop_reason = None;
    result.output.requested_block = rewake && result.exit_code == Some(2);
    result.blocking = result.output.requested_block;
    if result.blocking {
        result.success = false;
        result.error = [result.stderr.as_str(), result.stdout.as_str()]
            .iter()
            .map(|text| text.trim())
            .find(|text| !text.is_empty())
            .map(str::to_owned)
            .or_else(|| Some("Background hook requested attention".into()));
    }
    result
}

async fn run_configured_hook(
    hook: &super::store::ManagedHook,
    project_root: &std::path::Path,
    event: &ManagedHookEvent,
    context: &HookRunContext,
    ledger: Option<&OnceLedger>,
    // 环境文件与会话 shell 状态的所有者；不根据 hook working_dir 推断。
    env_owner: Option<&OnceLedger>,
    manual_compact: bool,
) -> Option<HookRunResult> {
    // /hooks run 没有会话所有者：强制同步，避免结果成为无人消费的后台任务。
    let configured_async = ledger.is_some() && (hook.run_async || hook.async_rewake);
    let rewake = hook.async_rewake;
    let (handoff_tx, mut handoff_rx) = tokio::sync::oneshot::channel();
    let hook = hook.clone();
    let root = project_root.to_owned();
    let event = event.clone();
    let context = context.clone();
    let shell_session = env_owner.and_then(|owner| {
        owner
            .0
            .shell_session
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    });
    let cancel = ledger
        .map(|ledger| {
            ledger
                .0
                .cancel
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        })
        .unwrap_or_default();
    let weak = ledger.map(|ledger| std::sync::Arc::downgrade(&ledger.0));
    let mut task = tokio::spawn(async move {
        let execute = run_one_hook_inner(
            &hook.name,
            &hook.command,
            hook.args.as_deref(),
            hook.timeout_secs,
            hook.blocking,
            hook.working_dir.as_deref().or(Some(root.as_path())),
            hook.source.as_deref(),
            &event,
            &context,
            shell_session.clone(),
            weak.is_some().then_some(handoff_tx),
            configured_async,
        );
        tokio::pin!(execute);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            result = &mut execute => Some(result),
        }
        .map(|mut result| {
            result.status_message = hook.status_message;
            result
        })
    });
    let task_guard = HookTaskGuard(task.abort_handle());
    if let Some(ledger) = ledger {
        // 同一 poll 中两边都已就绪时必须优先交接，避免快速 async 结果进入门禁。
        tokio::select! {
            biased;
            transfer = &mut handoff_rx => {
                if transfer.is_err() { return task.await.ok().flatten(); }
            }
            result = &mut task => {
                let result = result.ok().flatten();
                // handoff 在检查接收端后、检查任务前也可能完成，必须再次确认。
                if handoff_rx.try_recv().is_ok() {
                    if let Some(result) = result {
                        ledger.record_background(result, rewake, manual_compact);
                    }
                    return None;
                }
                return result;
            }
        }
        ledger
            .0
            .background
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if rewake {
            ledger
                .0
                .rewake_background
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let guard = BackgroundHookGuard {
            session: std::sync::Arc::downgrade(&ledger.0),
            rewake,
        };
        let session = std::sync::Arc::downgrade(&ledger.0);
        tokio::spawn(async move {
            let _guard = guard;
            let _task_guard = task_guard;
            if let Ok(Some(result)) = task.await {
                if let Some(session) = session.upgrade() {
                    OnceLedger(session).record_background(result, rewake, manual_compact);
                }
            }
        });
        None
    } else {
        task.await.ok().flatten()
    }
}

#[cfg(test)]
async fn run_one_hook(
    name: &str,
    command: &str,
    args: Option<&[String]>,
    timeout_secs: u64,
    blocking: bool,
    working_dir: Option<&std::path::Path>,
    source: Option<&str>,
    event: &ManagedHookEvent,
    context: &HookRunContext,
) -> HookRunResult {
    run_one_hook_inner(
        name,
        command,
        args,
        timeout_secs,
        blocking,
        working_dir,
        source,
        event,
        context,
        None,
        None,
        false,
    )
    .await
}

async fn run_one_hook_inner(
    name: &str,
    command: &str,
    args: Option<&[String]>,
    timeout_secs: u64,
    blocking: bool,
    working_dir: Option<&std::path::Path>,
    source: Option<&str>,
    event: &ManagedHookEvent,
    context: &HookRunContext,
    shell_session: Option<std::sync::Arc<crate::core::tools::shell_env::ShellSessionState>>,
    mut handoff: Option<tokio::sync::oneshot::Sender<()>>,
    configured_async: bool,
) -> HookRunResult {
    // exec form：直接 exec，argv 不经 shell 解释；shell form 保持旧行为。
    let mut cmd = if let Some(argv) = args {
        let mut c = tokio::process::Command::new(command);
        c.args(argv);
        c
    } else if cfg!(target_os = "windows") {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(command);
        c
    } else {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-lc").arg(command);
        c
    };

    cmd.env("STAR_HOOK_EVENT", event.as_str());
    cmd.env("STAR_HOOK_STATUS", &context.status);
    cmd.env("STAR_HOOK_MESSAGE", &context.user_message);
    cmd.env_remove("STAR_HOOK_TOOL_NAME");
    cmd.env_remove("STAR_HOOK_TOOL_ARGUMENTS");
    if let Some(tool_name) = context.tool_name.as_ref() {
        cmd.env("STAR_HOOK_TOOL_NAME", tool_name);
    }
    if let Some(tool_arguments) = context.tool_arguments.as_ref() {
        cmd.env("STAR_HOOK_TOOL_ARGUMENTS", tool_arguments);
    }
    // 确认请求的 id —— 外部 harness 拿到它才能用 remote inbox 的
    // `approve_tool` 应答（`message` 字段填的就是这个 id）。
    //
    // 可选字段不能从启动 CLI 的外层 hook 继承。
    cmd.env_remove("STAR_HOOK_TOOL_CALL_ID");
    cmd.env_remove("STAR_HOOK_TOOL_SUCCESS");
    cmd.env_remove("STAR_HOOK_STOP_REASON");
    if let Some(tool_call_id) = context.tool_call_id.as_ref() {
        cmd.env("STAR_HOOK_TOOL_CALL_ID", tool_call_id);
    }
    if let Some(tool_success) = context.tool_success {
        cmd.env(
            "STAR_HOOK_TOOL_SUCCESS",
            if tool_success { "true" } else { "false" },
        );
    }
    if let Some(stop_reason) = context.stop_reason.as_ref() {
        cmd.env("STAR_HOOK_STOP_REASON", stop_reason);
    }
    cmd.env(
        "STAR_HOOK_STOP_HOOK_ACTIVE",
        if context.stop_hook_active {
            "true"
        } else {
            "false"
        },
    );
    if let Some(working_dir) = working_dir {
        cmd.current_dir(working_dir);
        cmd.env("STAR_HOOK_WORKING_DIR", working_dir);
    }
    // 环境文件由 Config 绑定到的 OnceLedger/ShellSessionState 归属，不能按 hook working_dir
    // 重新推导。否则不同 session、外部 hook working_dir 和子代理 hook 会读写不同目录。
    if let Some(shell_session) = shell_session {
        if let Err(error) = shell_session.ensure_session_env_dir() {
            crate::utils::logging::append_debug_log_line(&format!(
                "[Hook] cannot create session environment directory: {error}"
            ));
        } else {
            let env_file = shell_session.hook_env_file_path(event.as_str(), name);
            #[cfg(unix)]
            let opened = {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .mode(0o600)
                    .open(&env_file)
            };
            #[cfg(not(unix))]
            let opened = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&env_file);
            match opened {
                Ok(_file) => {
                    cmd.env("STAR_ENV_FILE", &env_file);
                    cmd.env("CLAUDE_ENV_FILE", &env_file);
                }
                Err(error) => crate::utils::logging::append_debug_log_line(&format!(
                    "[Hook] cannot prepare STAR_ENV_FILE {}: {error}",
                    env_file.display()
                )),
            }
        }
    }
    if let Some(source) = source {
        cmd.env("STAR_HOOK_SOURCE", source);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let input = serde_json::json!({
        "hook_event_name": event.as_str(),
        "cwd": working_dir,
        "prompt": context.user_message,
        "tool_name": context.tool_name,
        "tool_input": context.tool_arguments.as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok()),
        "tool_use_id": context.tool_call_id,
        "tool_success": context.tool_success,
        "stop_reason": context.stop_reason,
        "stop_hook_active": context.stop_hook_active,
    });
    let mut input = input;
    if matches!(
        event,
        ManagedHookEvent::SubagentStart | ManagedHookEvent::SubagentStop
    ) {
        input["agent_id"] = input["tool_input"]["agent_id"].clone();
        input["agent_type"] = input["tool_input"]["subagent_type"].clone();
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            return HookRunResult {
                background: false,
                name: name.to_owned(),
                event: event.clone(),
                blocking,
                success: false,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                error: Some(format!("failed to execute hook command: {error}")),
                status_message: None,
                output: HookOutput::default(),
            }
        }
    };
    let group = HookProcessGroup {
        #[cfg(unix)]
        id: child.id().unwrap_or(0),
        armed: true,
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    if configured_async {
        if let Some(handoff) = handoff.take() {
            let _ = handoff.send(());
        }
    }
    let output = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs.max(1)), async {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        let write_input = async {
            if let Some(mut stdin) = stdin {
                // 不读 stdin 的老脚本仍可用：BrokenPipe 不覆盖真正的退出结果。
                let _ = stdin.write_all(format!("{input}\n").as_bytes()).await;
            }
            Ok::<_, std::io::Error>(())
        };
        let read_stdout = async {
            let mut reader = tokio::io::BufReader::new(stdout);
            let mut bytes = Vec::new();
            reader.read_until(b'\n', &mut bytes).await?;
            let handshake = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .is_some_and(|value| {
                    value.get("async").and_then(|value| value.as_bool()) == Some(true)
                });
            if handshake {
                if let Some(handoff) = handoff.take() {
                    let _ = handoff.send(());
                }
                // 无会话时仍同步等待；首行始终是控制协议，而非最终输出。
                bytes.clear();
            }
            reader.read_to_end(&mut bytes).await?;
            Ok::<_, std::io::Error>(bytes)
        };
        let read_stderr = async {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).await?;
            Ok::<_, std::io::Error>(bytes)
        };
        let (_, stdout, stderr) = tokio::try_join!(write_input, read_stdout, read_stderr)?;
        let status = child.wait().await?;
        Ok::<_, std::io::Error>(std::process::Output {
            status,
            stdout,
            stderr,
        })
    })
    .await;
    if !matches!(&output, Ok(Ok(_))) {
        drop(group);
        let _ = child.kill().await;
    }

    match output {
        Ok(Ok(out)) => {
            let code = out.status.code();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let (success, final_blocking, error, parsed) = finalize_outcome(
                blocking,
                event,
                out.status.success(),
                code,
                &stdout,
                &stderr,
            );
            HookRunResult {
                background: false,
                name: name.to_string(),
                event: event.clone(),
                blocking: final_blocking,
                success,
                exit_code: code,
                stdout,
                stderr,
                error,
                status_message: None,
                output: parsed,
            }
        }
        Ok(Err(err)) => HookRunResult {
            background: false,
            name: name.to_string(),
            event: event.clone(),
            blocking,
            success: false,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            error: Some(format!("failed to execute hook command: {}", err)),
            status_message: None,
            output: HookOutput::default(),
        },
        Err(_) => HookRunResult {
            background: false,
            name: name.to_string(),
            event: event.clone(),
            blocking,
            success: false,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            error: Some(format!("hook timed out after {}s", timeout_secs.max(1))),
            status_message: None,
            output: HookOutput::default(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::hooks::store::{ManagedHook, ManagedHookEvent};

    /// 外部 harness 要用 remote inbox 的 `approve_tool` 应答工具确认，
    /// 靠的就是这个环境变量 —— 它必须真的传出去。
    #[tokio::test]
    async fn the_tool_call_id_reaches_the_hook_script() {
        let dir = std::env::temp_dir().join(format!("star-hook-cid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        // 项目级 hooks 默认拒绝：测试夹具显式信任该临时目录。
        crate::core::config::trusted_folders::mark_dir_trusted_for_test(&dir);
        let out = dir.join("captured.txt");

        // 脚本把关键环境变量写进文件。
        let script = if cfg!(windows) {
            format!(
                "(echo %STAR_HOOK_EVENT%& echo %STAR_HOOK_TOOL_CALL_ID%) > {}",
                out.display().to_string().replace('\\', "/")
            )
        } else {
            format!(
                "printf '%s\\n%s\\n' \"$STAR_HOOK_EVENT\" \"$STAR_HOOK_TOOL_CALL_ID\" > {}",
                out.display()
            )
        };
        let now = chrono::Utc::now().timestamp();
        let hook = ManagedHook {
            name: "capture".to_string(),
            event: ManagedHookEvent::PermissionRequest,
            command: script,
            timeout_secs: 10,
            enabled: true,
            blocking: false,
            created_at: now,
            updated_at: now,
            source: None,
            source_kind: None,
            working_dir: None,
            matcher: None,
            if_condition: None,
            once: false,
            status_message: None,
            args: None,
            run_async: false,
            async_rewake: false,
        };

        let store = crate::core::hooks::store::HookStore { hooks: vec![hook] };
        crate::core::hooks::store::save_store(&dir, &store)
            .await
            .expect("store saved");

        let results = run_hooks(
            &dir,
            ManagedHookEvent::PermissionRequest,
            &HookRunContext {
                user_message: String::new(),
                status: "permission_request".to_string(),
                tool_name: Some("Write".to_string()),
                tool_arguments: Some("{}".to_string()),
                tool_success: None,
                stop_reason: None,
                stop_hook_active: false,
                tool_call_id: Some("call-abc123".to_string()),
            },
        )
        .await
        .expect("hooks ran");

        assert!(results.iter().any(|r| r.success), "{results:?}");
        let captured = std::fs::read_to_string(&out).expect("captured file");
        let mut lines = captured.lines();
        assert_eq!(lines.next(), Some("PermissionRequest"));
        assert_eq!(
            lines.next(),
            Some("call-abc123"),
            "tool_call_id 必须传到脚本：{captured}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 输出语义测试：真正执行受控脚本（仅 Unix）──

    #[cfg(unix)]
    async fn run_script(event: ManagedHookEvent, script: &str, blocking: bool) -> HookRunResult {
        let ctx = HookRunContext {
            user_message: String::new(),
            status: "test".to_string(),
            tool_name: Some("Write".to_string()),
            tool_arguments: Some("{}".to_string()),
            tool_success: None,
            stop_reason: None,
            stop_hook_active: false,
            tool_call_id: None,
        };
        run_one_hook("t", script, None, 10, blocking, None, None, &event, &ctx).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit2_blocks_blockable_event_even_when_settings_nonblocking() {
        let r = run_script(
            ManagedHookEvent::PreToolUse,
            "echo 'nope' >&2; exit 2",
            false,
        )
        .await;
        assert!(!r.success);
        assert!(r.blocking, "{r:?}");
        assert_eq!(r.exit_code, Some(2));
        assert_eq!(r.error.as_deref(), Some("nope"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit2_on_non_blockable_event_does_not_upgrade_blocking() {
        let r = run_script(ManagedHookEvent::Notification, "echo x >&2; exit 2", false).await;
        assert!(!r.success);
        assert!(!r.blocking, "{r:?}");
        assert!(r.error.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_blocking_true_nonzero_is_preserved() {
        let r = run_script(ManagedHookEvent::Notification, "exit 1", true).await;
        assert!(!r.success);
        assert!(r.blocking);
        let r = run_script(ManagedHookEvent::PreToolUse, "exit 1", true).await;
        assert!(!r.success && r.blocking);
        let r = run_script(ManagedHookEvent::PreToolUse, "exit 1", false).await;
        assert!(!r.success && !r.blocking);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit0_json_decision_block_becomes_blocking_with_reason() {
        let r = run_script(
            ManagedHookEvent::UserPromptSubmit,
            r#"printf '%s' '{"decision":"block","reason":"policy"}'"#,
            false,
        )
        .await;
        assert!(!r.success);
        assert!(r.blocking);
        assert_eq!(r.error.as_deref(), Some("policy"));
        assert!(r.output.requested_block);
        assert_eq!(r.output.decision.as_deref(), Some("block"));
    }

    #[test]
    fn invalid_rewrite_never_authorizes_original_arguments() {
        for (event, specific) in [
            (
                ManagedHookEvent::PreToolUse,
                serde_json::json!({"permissionDecision":"allow","updatedInput":[]}),
            ),
            (
                ManagedHookEvent::PermissionRequest,
                serde_json::json!({"decision":{"behavior":"allow","updatedInput":"invalid"}}),
            ),
        ] {
            let text = serde_json::json!({"hookSpecificOutput":specific}).to_string();
            let (success, blocking, error, output) =
                finalize_outcome(false, &event, true, Some(0), &text, "");
            assert!(!success && blocking);
            assert_eq!(
                output.permission_decision,
                Some(HookPermissionDecision::Deny)
            );
            assert!(output.updated_input.is_none());
            assert!(error.unwrap().contains("updatedInput"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit0_pretooluse_permission_deny_blocks_but_allow_does_not() {
        let deny = run_script(
            ManagedHookEvent::PreToolUse,
            r#"printf '%s' '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"no writes"}}'"#,
            false,
        )
        .await;
        assert!(!deny.success && deny.blocking);
        assert_eq!(deny.error.as_deref(), Some("no writes"));

        let allow = run_script(
            ManagedHookEvent::PreToolUse,
            r#"printf '%s' '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow","updatedInput":{"x":1}}}'"#,
            false,
        )
        .await;
        assert!(allow.success && !allow.blocking, "{allow:?}");
        assert!(allow.error.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn plain_stdout_and_context_fields_parse() {
        let plain = run_script(ManagedHookEvent::PreToolUse, "echo hello", false).await;
        assert!(plain.success && !plain.blocking);
        assert_eq!(plain.stdout, "hello");
        assert_eq!(plain.output, HookOutput::default());

        let ctx = run_script(
            ManagedHookEvent::UserPromptSubmit,
            r#"printf '%s' '{"systemMessage":"warn","hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":"extra"}}'"#,
            false,
        )
        .await;
        assert!(ctx.success && !ctx.blocking);
        assert_eq!(ctx.output.system_message.as_deref(), Some("warn"));
        assert_eq!(ctx.output.additional_context.as_deref(), Some("extra"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_blockable_json_and_nonzero_json_are_ignored() {
        let n = run_script(
            ManagedHookEvent::Notification,
            r#"printf '%s' '{"decision":"block","reason":"x"}'"#,
            false,
        )
        .await;
        assert!(n.success && !n.blocking, "{n:?}");
        assert!(!n.output.requested_block);

        let z = run_script(
            ManagedHookEvent::PreToolUse,
            r#"printf '%s' '{"decision":"block","reason":"x"}'; exit 1"#,
            false,
        )
        .await;
        assert!(!z.success && !z.blocking, "{z:?}");
        assert!(!z.output.parsed_json);
    }

    #[cfg(unix)]
    fn command_hook(script: &str) -> ManagedHook {
        serde_json::from_value(serde_json::json!({
            "name": "controlled-shell", "event": "PreToolUse", "command": "sh",
            "args": ["-c", script], "timeout_secs": 5, "blocking": false,
            "enabled": true, "created_at": 0, "updated_at": 0
        }))
        .unwrap()
    }

    #[cfg(unix)]
    fn command_context() -> HookRunContext {
        HookRunContext {
            user_message: String::new(),
            status: "test".into(),
            tool_name: Some("Write".into()),
            tool_arguments: Some("{\"original\":true}".into()),
            tool_success: None,
            stop_reason: None,
            stop_hook_active: false,
            tool_call_id: None,
        }
    }

    #[cfg(unix)]
    async fn wait_background(ledger: &OnceLedger) {
        tokio::time::timeout(
            std::time::Duration::from_secs(4),
            ledger.wait_for_background(),
        )
        .await
        .expect("background hook did not settle");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn manual_compact_background_hook_only_defers_visible_notes() {
        let root = tempfile::tempdir().unwrap();
        let ledger = OnceLedger::new();
        let mut hook = command_hook(
            r#"printf '%s' '{"systemMessage":"finished","hookSpecificOutput":{"additionalContext":"private"}}'"#,
        );
        hook.event = ManagedHookEvent::PostCompact;
        hook.matcher = Some("manual".into());
        hook.run_async = true;
        let mut context = command_context();
        context.tool_arguments = Some(r#"{"trigger":"manual"}"#.into());
        let sync = run_defined_hooks_scoped(
            root.path(),
            hook.event.clone(),
            &context,
            &[hook],
            Some(&ledger),
        )
        .await
        .unwrap();
        assert!(sync.is_empty());
        wait_background(&ledger).await;
        assert_eq!(ledger.take_notes(), ["finished"]);
        assert!(ledger.drain_results_since(0).is_empty());
    }

    /// `if` 不命中就跳过，而且不消耗 `once` —— 条件没满足不算「执行过一次」。
    #[cfg(unix)]
    #[tokio::test]
    async fn if_condition_skips_the_hook_without_consuming_once() {
        let root = tempfile::tempdir().unwrap();
        let ledger = OnceLedger::new();
        let mut hook = command_hook("printf hit >> marker.log");
        hook.name = "if-guarded".into();
        hook.if_condition = Some("Bash(git *)".into());
        hook.once = true;
        let mut context = command_context();
        context.tool_name = Some("Bash".into());

        // 命令不是 git：跳过，不写标记文件，也不认领 once。
        context.tool_arguments = Some(r#"{"command":"cargo test"}"#.into());
        let out = run_with_owner(
            root.path(),
            hook.event.clone(),
            &context,
            std::slice::from_ref(&hook),
            Some(&ledger),
            Some(&ledger),
        )
        .await
        .unwrap();
        assert!(out.is_empty(), "条件不命中不该执行：{out:?}");
        assert!(
            !root.path().join("marker.log").exists(),
            "条件不命中时 hook 脚本不该跑起来"
        );

        // 命令是 git：条件命中，执行一次。
        context.tool_arguments = Some(r#"{"command":"git status"}"#.into());
        let out = run_with_owner(
            root.path(),
            hook.event.clone(),
            &context,
            std::slice::from_ref(&hook),
            Some(&ledger),
            Some(&ledger),
        )
        .await
        .unwrap();
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].success, "{out:?}");
        assert!(root.path().join("marker.log").exists());

        // 同一会话再触发：once 已被上一次执行认领，跳过。
        let out = run_with_owner(
            root.path(),
            hook.event.clone(),
            &context,
            std::slice::from_ref(&hook),
            Some(&ledger),
            Some(&ledger),
        )
        .await
        .unwrap();
        assert!(out.is_empty(), "once 应挡住第二次执行：{out:?}");
    }

    #[cfg(unix)]
    async fn wait_for_pid(path: &std::path::Path) -> i32 {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Ok(text) = tokio::fs::read_to_string(path).await {
                    if let Ok(pid) = text.trim().parse() {
                        return pid;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("script did not record its child pid")
    }

    #[cfg(unix)]
    async fn assert_process_stopped(pid: i32) {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if unsafe { libc::kill(pid, 0) } == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                {
                    return;
                }
                // Linux 的容器 init 可能不立即回收孤儿僵尸；僵尸已不再执行脚本。
                #[cfg(target_os = "linux")]
                if let Ok(status) = tokio::fs::read_to_string(format!("/proc/{pid}/stat")).await {
                    if status
                        .rsplit_once(')')
                        .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
                    {
                        return;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("hook descendant survived cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn async_flags_and_stdout_handshake_return_before_completion_and_record_results() {
        for mode in 0..3 {
            let directory = tempfile::tempdir().unwrap();
            let ledger = OnceLedger::new();
            let handshake = if mode == 2 {
                "printf '%s\\n' '{\"async\":true}'; "
            } else {
                ""
            };
            let mut hook = command_hook(&format!(
                "{handshake}while [ ! -f release ]; do sleep 0.01; done; printf '%s' '{{\"hookSpecificOutput\":{{\"additionalContext\":\"finished\"}}}}'"
            ));
            hook.run_async = mode == 0;
            hook.async_rewake = mode == 1;
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                run_defined_hooks_scoped(
                    directory.path(),
                    ManagedHookEvent::PreToolUse,
                    &command_context(),
                    &[hook],
                    Some(&ledger),
                ),
            )
            .await
            .expect("async hook waited for completion")
            .unwrap();
            assert!(result.is_empty());
            assert!(ledger.has_background());
            assert!(ledger.drain_results_since(0).is_empty());
            tokio::fs::write(directory.path().join("release"), b"")
                .await
                .unwrap();
            wait_background(&ledger).await;
            let results = ledger.drain_results_since(0);
            assert_eq!(results.len(), 1, "mode {mode}: {results:?}");
            assert!(results[0].success, "{results:?}");
            assert_eq!(
                results[0].output.additional_context.as_deref(),
                Some("finished")
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn handshake_is_stripped_for_configured_async_and_unscoped_sync() {
        for scoped in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = OnceLedger::new();
            let mut hook = command_hook(
                r#"printf '%s\n' '{"async":true}'; printf '%s' '{"hookSpecificOutput":{"permissionDecision":"deny","additionalContext":"payload"}}'"#,
            );
            hook.run_async = true;
            let results = run_defined_hooks_scoped(
                directory.path(),
                ManagedHookEvent::PreToolUse,
                &command_context(),
                &[hook],
                scoped.then_some(&ledger),
            )
            .await
            .unwrap();
            let results = if scoped {
                assert!(results.is_empty());
                wait_background(&ledger).await;
                ledger.drain_results_since(0)
            } else {
                results
            };
            assert_eq!(results.len(), 1);
            assert_eq!(
                results[0].output.additional_context.as_deref(),
                Some("payload")
            );
            assert!(!results[0].stdout.contains("async"));
            assert_eq!(
                results[0].output.permission_decision,
                (!scoped).then_some(HookPermissionDecision::Deny)
            );
        }
        let directory = tempfile::tempdir().unwrap();
        let hook = command_hook("printf '%s\\n' '{\"async\":true}'; sleep 0.1; printf finished");
        let started = std::time::Instant::now();
        let results = run_defined_hooks(
            directory.path(),
            ManagedHookEvent::PreToolUse,
            &command_context(),
            &[hook],
        )
        .await
        .unwrap();
        assert!(started.elapsed() >= std::time::Duration::from_millis(80));
        assert_eq!(results[0].stdout, "finished");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fast_async_results_never_change_permission_arguments_or_continue() {
        for handshake in [false, true] {
            for _ in 0..12 {
                let directory = tempfile::tempdir().unwrap();
                let ledger = OnceLedger::new();
                let prefix = if handshake {
                    "printf '%s\\n' '{\"async\":true}'; "
                } else {
                    ""
                };
                let mut hook = command_hook(&format!(
                    r#"{prefix}printf '%s' '{{"continue":false,"stopReason":"stop","decision":"block","hookSpecificOutput":{{"permissionDecision":"deny","updatedInput":{{"changed":true}}}}}}'"#
                ));
                hook.run_async = !handshake;
                hook.blocking = true;
                let probe = command_hook("printf '%s' \"$STAR_HOOK_TOOL_ARGUMENTS\"");
                let results = run_defined_hooks_scoped(
                    directory.path(),
                    ManagedHookEvent::PreToolUse,
                    &command_context(),
                    &[hook, probe],
                    Some(&ledger),
                )
                .await
                .unwrap();
                assert_eq!(
                    results.len(),
                    1,
                    "background result entered sync gate: {results:?}"
                );
                assert_eq!(results[0].stdout, "{\"original\":true}");
                wait_background(&ledger).await;
                let results = ledger.drain_results_since(0);
                let result = results
                    .iter()
                    .find(|result| result.stdout.contains("stopReason"))
                    .unwrap();
                assert!(!result.blocking, "{result:?}");
                assert!(result.output.continue_execution);
                assert!(result.output.permission_decision.is_none());
                assert!(result.output.updated_input.is_none());
                assert!(result.output.stop_reason.is_none());
                assert!(!result.output.requested_block);
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_async_rewake_exit2_requests_background_attention() {
        for rewake in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = OnceLedger::new();
            let mut hook = command_hook("printf attention >&2; exit 2");
            hook.run_async = true;
            hook.async_rewake = rewake;
            let result = run_defined_hooks_scoped(
                directory.path(),
                ManagedHookEvent::PreToolUse,
                &command_context(),
                &[hook],
                Some(&ledger),
            )
            .await
            .unwrap();
            assert!(result.is_empty());
            wait_background(&ledger).await;
            assert!(!ledger.has_rewake_background());
            let result = ledger.drain_results_since(0).pop().unwrap();
            assert_eq!(result.exit_code, Some(2));
            assert_eq!(result.blocking, rewake);
            assert_eq!(result.output.requested_block, rewake);
            if rewake {
                assert_eq!(result.error.as_deref(), Some("attention"));
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_and_session_cancel_kill_the_hook_process_group() {
        for cancel in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = OnceLedger::new();
            let mut hook = command_hook("sleep 30 & printf '%s' \"$!\" > child.pid; wait");
            hook.timeout_secs = 1;
            hook.run_async = true;
            run_defined_hooks_scoped(
                directory.path(),
                ManagedHookEvent::PreToolUse,
                &command_context(),
                &[hook],
                Some(&ledger),
            )
            .await
            .unwrap();
            let pid = wait_for_pid(&directory.path().join("child.pid")).await;
            if cancel {
                ledger.cancel_background();
            }
            wait_background(&ledger).await;
            assert_process_stopped(pid).await;
            let results = ledger.drain_results_since(0);
            if cancel {
                assert!(results.is_empty());
            } else {
                assert!(results[0].error.as_deref().unwrap().contains("timed out"));
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_waiting_future_aborts_spawned_hook_and_descendants() {
        let directory = tempfile::tempdir().unwrap();
        for scoped in [false, true] {
            let ledger = OnceLedger::new();
            let hook = command_hook("sleep 30 & printf '%s' \"$!\" > child.pid; wait");
            let context = command_context();
            let mut future = Box::pin(run_configured_hook(
                &hook,
                directory.path(),
                &ManagedHookEvent::PreToolUse,
                &context,
                scoped.then_some(&ledger),
                scoped.then_some(&ledger),
                false,
            ));
            let pid_path = directory.path().join("child.pid");
            let pid = tokio::select! {
                result = &mut future => panic!("hook completed before cancellation: {result:?}"),
                pid = wait_for_pid(&pid_path) => pid,
            };
            drop(future);
            assert_process_stopped(pid).await;
            tokio::fs::remove_file(directory.path().join("child.pid"))
                .await
                .unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn once_is_scoped_to_session_and_worktree() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let parent = OnceLedger::new();
        let mut hook = command_hook("printf ran");
        hook.once = true;
        for (root, ledger, count) in [
            (first.path(), parent.clone(), 1),
            (first.path(), parent.clone(), 0),
            (second.path(), parent.clone(), 1),
            (first.path(), parent.clone(), 0),
            (first.path(), OnceLedger::new(), 1),
        ] {
            let results = run_defined_hooks_scoped(
                root,
                ManagedHookEvent::PreToolUse,
                &command_context(),
                std::slice::from_ref(&hook),
                Some(&ledger),
            )
            .await
            .unwrap();
            assert_eq!(results.len(), count);
            assert!(results.iter().all(|r| r.success && r.stdout == "ran"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_ownership_and_cancellation_are_session_local() {
        let directory = tempfile::tempdir().unwrap();
        let first = OnceLedger::new();
        let second = OnceLedger::new();
        let mut blocked = command_hook("sleep 30 & printf '%s' \"$!\" > child.pid; wait");
        blocked.run_async = true;
        let mut completed =
            command_hook("while [ ! -f release ]; do sleep 0.01; done; printf second");
        completed.run_async = true;
        for (hook, ledger) in [(blocked, &first), (completed, &second)] {
            run_defined_hooks_scoped(
                directory.path(),
                ManagedHookEvent::PreToolUse,
                &command_context(),
                &[hook],
                Some(ledger),
            )
            .await
            .unwrap();
        }
        let pid = wait_for_pid(&directory.path().join("child.pid")).await;
        first.cancel_background();
        wait_background(&first).await;
        assert_process_stopped(pid).await;
        assert!(second.has_background());
        tokio::fs::write(directory.path().join("release"), b"")
            .await
            .unwrap();
        wait_background(&second).await;
        assert!(first.drain_results_since(0).is_empty());
        assert_eq!(second.drain_results_since(0)[0].stdout, "second");

        let ledger = OnceLedger::new();
        let mut hook = command_hook("sleep 30 & printf '%s' \"$!\" > last.pid; wait");
        hook.run_async = true;
        run_defined_hooks_scoped(
            directory.path(),
            ManagedHookEvent::PreToolUse,
            &command_context(),
            &[hook],
            Some(&ledger),
        )
        .await
        .unwrap();
        let pid = wait_for_pid(&directory.path().join("last.pid")).await;
        drop(ledger);
        assert_process_stopped(pid).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_json_stays_compatible() {
        let r = run_script(ManagedHookEvent::PreToolUse, "printf '{not json'", false).await;
        assert!(r.success && !r.blocking);
        assert_eq!(r.output, HookOutput::default());
        let r = run_script(ManagedHookEvent::PreToolUse, "printf '[1,2]'", false).await;
        assert!(r.success && !r.output.parsed_json);
    }
}

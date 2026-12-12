use crate::types::{StarToolCall, ToolResult};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::OnceLock;

#[cfg(all(test, unix))]
mod scoped_tests {
    use super::*;
    use crate::core::config::{Config, ConfigParameters};
    use crate::core::hooks::store::{save_store, HookStore, ManagedHook, ManagedHookEvent};

    /// 权限/失败事件必须带顶层工具字段，matcher 和确认 ID 才能真正生效。
    #[tokio::test]
    async fn scoped_hooks_match_tool_and_share_once_until_child_reset() {
        let directory = tempfile::tempdir().unwrap();
        let config = Config::new(ConfigParameters {
            target_dir: directory.path().to_owned(),
            cwd: directory.path().to_owned(),
            ..Default::default()
        });
        let hooks = [
            ManagedHookEvent::PermissionRequest,
            ManagedHookEvent::PermissionDenied,
            ManagedHookEvent::PostToolUseFailure,
        ].iter().map(|event| {
            serde_json::from_value::<ManagedHook>(serde_json::json!({
                "name": format!("once-{}", event.as_str()), "event": event,
                "command": "printf '%s|%s|%s|%s\\n' \"$STAR_HOOK_EVENT\" \"$STAR_HOOK_TOOL_NAME\" \"$STAR_HOOK_TOOL_ARGUMENTS\" \"$STAR_HOOK_TOOL_CALL_ID\" >> tool-hooks.log",
                "timeout_secs": 5, "blocking": false, "enabled": true,
                "created_at": 0, "updated_at": 0, "once": true, "matcher": "Bash"
            })).unwrap()
        }).collect();
        save_store(directory.path(), &HookStore { hooks })
            .await
            .unwrap();
        let call = StarToolCall {
            id: "call-scoped".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "Bash".into(),
                arguments: r#"{"command":"true"}"#.into(),
            },
        };
        for current in [&config, &config.clone()] {
            run_permission_request_hook_scoped(current, &call, "test").await;
            run_permission_denied_hook_scoped(current, &call, "denied").await;
            run_post_tool_failure_hooks_scoped(current, &call, "failed").await;
        }
        let read_log = || std::fs::read_to_string(directory.path().join("tool-hooks.log")).unwrap();
        let log = read_log();
        assert_eq!(log.lines().count(), 3, "{log}");
        assert!(
            log.lines()
                .all(|line| line.ends_with(r#"|Bash|{"command":"true"}|call-scoped"#)),
            "{log}"
        );
        let mut child = config.clone();
        child.reset_hook_once_ledger();
        run_permission_request_hook_scoped(&child, &call, "child").await;
        run_permission_request_hook_scoped(&config, &call, "parent").await;
        assert_eq!(read_log().lines().count(), 4);
    }
}

fn hook_result_reason(result: &crate::core::hooks::runner::HookRunResult) -> String {
    if let Some(err) = &result.error {
        if !err.trim().is_empty() {
            return err.clone();
        }
    }
    if !result.stderr.trim().is_empty() {
        return result.stderr.clone();
    }
    format!("exit {:?}", result.exit_code)
}

/// 项目根目录（进程级缓存，可被会话切换清理）。
///
/// 注意：这是一个进程级全局，默认取启动时的 cwd。多项目/eval 场景下会通过
/// [`clear_project_root_override`] 在会话移动后回到进程 cwd。
pub(crate) fn cached_project_root() -> Option<PathBuf> {
    let cached = project_root_override()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    cached.or_else(|| std::env::current_dir().ok())
}

fn project_root_override() -> &'static std::sync::Mutex<Option<PathBuf>> {
    static ROOT: OnceLock<std::sync::Mutex<Option<PathBuf>>> = OnceLock::new();
    ROOT.get_or_init(|| std::sync::Mutex::new(None))
}

/// Drop an explicit project-root override after the session moves to a new
/// working directory, so hooks resolve against the new process cwd again.
pub(crate) fn clear_project_root_override() {
    *project_root_override()
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = None;
}

async fn hooks_maybe_enabled_for_event(
    cwd: &std::path::Path,
    event: crate::core::hooks::store::ManagedHookEvent,
) -> bool {
    crate::core::hooks::store::has_enabled_hooks_for_events(cwd, &[event])
        .await
        .unwrap_or(true)
}

/// 会话作用域入口：从 `config.session_hook_root()`（worktree 正确）加载 hooks，
/// 并用 `config.hook_once_ledger` 做 `once` 去重。主生产路径统一走这里。
pub(crate) async fn run_session_hooks(
    config: &crate::core::config::Config,
    event: crate::core::hooks::store::ManagedHookEvent,
    context: &crate::core::hooks::runner::HookRunContext,
) -> Result<Vec<crate::core::hooks::runner::HookRunResult>, String> {
    let root = config.session_hook_root()?;
    let hooks = crate::core::hooks::store::list_hooks(&root).await?;
    crate::core::hooks::runner::run_defined_hooks_scoped(
        &root,
        event,
        context,
        &hooks,
        Some(&config.hook_once_ledger),
    )
    .await
}

pub(crate) async fn run_stage_hooks_scoped(
    config: &crate::core::config::Config,
    user_input: &str,
    event: crate::core::hooks::store::ManagedHookEvent,
    status: &str,
    details: Option<Value>,
) -> Result<(), String> {
    run_stage_hooks_with_call_id_scoped(config, user_input, event, status, details, None).await
}

/// 带会话账本的阶段 hooks；`tool_name`/`tool_arguments` 由调用方显式给出。
pub(crate) async fn run_stage_hooks_with_call_id_scoped(
    config: &crate::core::config::Config,
    user_input: &str,
    event: crate::core::hooks::store::ManagedHookEvent,
    status: &str,
    details: Option<Value>,
    tool_call_id: Option<String>,
) -> Result<(), String> {
    let tool_arguments = details.map(|v| v.to_string());
    run_stage_context_scoped(
        config,
        event,
        crate::core::hooks::runner::HookRunContext {
            user_message: user_input.to_string(),
            status: status.to_string(),
            tool_name: None,
            tool_arguments,
            tool_success: None,
            stop_reason: None,
            stop_hook_active: false,
            tool_call_id,
        },
    )
    .await
}

/// 统一的“运行 + 阻断判定”：失败且 blocking 的结果聚合为 Err，其余仅记日志。
async fn run_stage_context_scoped(
    config: &crate::core::config::Config,
    event: crate::core::hooks::store::ManagedHookEvent,
    context: crate::core::hooks::runner::HookRunContext,
) -> Result<(), String> {
    let root = match config.session_hook_root() {
        Ok(root) => root,
        Err(error) => {
            crate::utils::logging::append_debug_log_line(&format!(
                "[WARN] {} hook root error: {error}",
                event.as_str()
            ));
            return Ok(());
        }
    };
    if !hooks_maybe_enabled_for_event(&root, event.clone()).await {
        return Ok(());
    }
    let event_name = event.as_str().to_string();
    let status = context.status.clone();
    match run_session_hooks(config, event, &context).await {
        Ok(results) => {
            let mut blocking_errors = Vec::new();
            for result in results {
                if result.success {
                    continue;
                }
                let reason = hook_result_reason(&result);
                if result.blocking {
                    blocking_errors.push(format!("{} ({})", result.display_label(), reason));
                } else {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[WARN] {} hook [{}] failed: {}",
                        event_name,
                        result.display_label(),
                        reason
                    ));
                }
            }
            if blocking_errors.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "{} blocked by {} hook: {}",
                    status,
                    event_name,
                    blocking_errors.join(", ")
                ))
            }
        }
        Err(err) => {
            crate::utils::logging::append_debug_log_line(&format!(
                "[WARN] {} hook engine error: {}",
                event_name, err
            ));
            Ok(())
        }
    }
}

pub(crate) async fn run_stage_hooks(
    user_input: &str,
    event: crate::core::hooks::store::ManagedHookEvent,
    status: &str,
    details: Option<Value>,
) -> Result<(), String> {
    run_stage_hooks_with_call_id(user_input, event, status, details, None).await
}

/// 同上，但能带上确认请求的 id —— 外部 harness 靠它应答 `approve_tool`。
pub(crate) async fn run_stage_hooks_with_call_id(
    user_input: &str,
    event: crate::core::hooks::store::ManagedHookEvent,
    status: &str,
    details: Option<Value>,
    tool_call_id: Option<String>,
) -> Result<(), String> {
    let Some(cwd_owned) = cached_project_root() else {
        return Ok(());
    };
    let cwd = &cwd_owned;

    if !hooks_maybe_enabled_for_event(cwd, event.clone()).await {
        return Ok(());
    }

    let event_name = event.as_str().to_string();
    let tool_arguments = details.map(|v| v.to_string());

    match crate::core::hooks::runner::run_hooks(
        cwd,
        event,
        &crate::core::hooks::runner::HookRunContext {
            user_message: user_input.to_string(),
            status: status.to_string(),
            tool_name: None,
            tool_arguments,
            tool_success: None,
            stop_reason: None,
            stop_hook_active: false,
            tool_call_id,
        },
    )
    .await
    {
        Ok(results) => {
            let mut blocking_errors = Vec::new();
            for result in results {
                if result.success {
                    continue;
                }
                let reason = hook_result_reason(&result);
                if result.blocking {
                    blocking_errors.push(format!("{} ({})", result.display_label(), reason));
                } else {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[WARN] {} hook [{}] failed: {}",
                        event_name,
                        result.display_label(),
                        reason
                    ));
                }
            }
            if blocking_errors.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "{} blocked by {} hook: {}",
                    status,
                    event_name,
                    blocking_errors.join(", ")
                ))
            }
        }
        Err(err) => {
            crate::utils::logging::append_debug_log_line(&format!(
                "[WARN] {} hook engine error: {}",
                event_name, err
            ));
            Ok(())
        }
    }
}

/// 工具确认请求**发出**时触发 `PermissionRequest`。
///
/// 外部 harness 靠这个事件知道「有一个工具在等人批准」—— 拿到 tool_call_id 之后
/// 才能用 remote inbox 的 `approve_tool` 动作应答。
pub(crate) async fn run_permission_request_hook_scoped(
    config: &crate::core::config::Config,
    tool_call: &StarToolCall,
    source: &str,
) {
    // tool_name / tool_arguments 必须在顶层，matcher 才能按真实工具名生效。
    let _ = run_stage_context_scoped(
        config,
        crate::core::hooks::store::ManagedHookEvent::PermissionRequest,
        crate::core::hooks::runner::HookRunContext {
            user_message: String::new(),
            status: "permission_request".to_owned(),
            tool_name: Some(tool_call.function.name.clone()),
            tool_arguments: Some(tool_call.function.arguments.clone()),
            tool_success: None,
            stop_reason: Some(source.to_owned()),
            stop_hook_active: false,
            tool_call_id: Some(tool_call.id.clone()),
        },
    )
    .await;
}

/// 旧签名（无会话账本），仅保留给兼容/测试。
pub(crate) async fn run_permission_request_hook(tool_call: &StarToolCall, source: &str) {
    let details = Some(serde_json::json!({
        "tool_name": tool_call.function.name,
        "tool_arguments": tool_call.function.arguments,
        "source": source,
    }));
    // 通知型事件：不阻塞 —— 它只是告诉外部"来人了"。
    let _ = run_stage_hooks_with_call_id(
        "",
        crate::core::hooks::store::ManagedHookEvent::PermissionRequest,
        "permission_request",
        details,
        Some(tool_call.id.clone()),
    )
    .await;
}

/// 工具确认被**拒绝**时触发 `PermissionDenied`。
pub(crate) async fn run_permission_denied_hook_scoped(
    config: &crate::core::config::Config,
    tool_call: &StarToolCall,
    reason: &str,
) {
    let _ = run_stage_context_scoped(
        config,
        crate::core::hooks::store::ManagedHookEvent::PermissionDenied,
        crate::core::hooks::runner::HookRunContext {
            user_message: String::new(),
            status: "permission_denied".to_owned(),
            tool_name: Some(tool_call.function.name.clone()),
            tool_arguments: Some(tool_call.function.arguments.clone()),
            tool_success: None,
            stop_reason: Some(reason.to_owned()),
            stop_hook_active: false,
            tool_call_id: Some(tool_call.id.clone()),
        },
    )
    .await;
}

/// 旧签名（无会话账本），仅保留给兼容/测试。
pub(crate) async fn run_permission_denied_hook(tool_call: &StarToolCall, reason: &str) {
    let details = Some(serde_json::json!({
        "tool_name": tool_call.function.name,
        "tool_arguments": tool_call.function.arguments,
        "reason": reason,
    }));
    let _ = run_stage_hooks(
        "",
        crate::core::hooks::store::ManagedHookEvent::PermissionDenied,
        "permission_denied",
        details,
    )
    .await;
}

/// 工具执行**失败**时触发 `PostToolUseFailure`。
///
/// 之前有个 `run_post_tool_use_failure_hooks` 是空壳（循环体只填 `success: true`，
/// 从不执行命令），而且没有调用方。这里给它一个真的实现和真的调用点。
pub(crate) async fn run_post_tool_failure_hooks_scoped(
    config: &crate::core::config::Config,
    tool_call: &StarToolCall,
    error: &str,
) {
    let _ = run_stage_context_scoped(
        config,
        crate::core::hooks::store::ManagedHookEvent::PostToolUseFailure,
        crate::core::hooks::runner::HookRunContext {
            user_message: String::new(),
            status: "post_tool_use_failure".to_owned(),
            tool_name: Some(tool_call.function.name.clone()),
            tool_arguments: Some(tool_call.function.arguments.clone()),
            tool_success: Some(false),
            stop_reason: Some(error.to_owned()),
            stop_hook_active: false,
            tool_call_id: Some(tool_call.id.clone()),
        },
    )
    .await;
}

/// 旧签名（无会话账本），仅保留给兼容/测试。
pub(crate) async fn run_post_tool_failure_hooks(tool_call: &StarToolCall, error: &str) {
    let details = Some(serde_json::json!({
        "tool_name": tool_call.function.name,
        "tool_arguments": tool_call.function.arguments,
        "error": error,
    }));
    let _ = run_stage_hooks(
        "",
        crate::core::hooks::store::ManagedHookEvent::PostToolUseFailure,
        "post_tool_use_failure",
        details,
    )
    .await;
}

/// 子代理生命周期使用调用方目录和任务 ID，不读取进程级项目目录。
pub(crate) async fn run_subagent_lifecycle_hook(
    project_root: &std::path::Path,
    event: crate::core::hooks::store::ManagedHookEvent,
    agent_id: &str,
    prompt: &str,
    subagent_type: &str,
    status: &str,
    success: Option<bool>,
    reason: Option<String>,
) {
    let details = serde_json::json!({
        "agent_id": agent_id,
        "description": prompt,
        "subagent_type": subagent_type,
    });
    let result = crate::core::hooks::runner::run_hooks(
        project_root,
        event,
        &crate::core::hooks::runner::HookRunContext {
            user_message: prompt.to_owned(),
            status: status.to_owned(),
            tool_name: Some(
                crate::core::agents::SubagentType::from_name(subagent_type)
                    .map(|kind| kind.user_facing_name().to_owned())
                    .unwrap_or_else(|| subagent_type.to_owned()),
            ),
            tool_arguments: Some(details.to_string()),
            tool_success: success,
            stop_reason: reason,
            stop_hook_active: false,
            tool_call_id: None,
        },
    )
    .await;
    // 生命周期通知沿用原先的非阻断行为，失败仍记录可诊断原因。
    match result {
        Ok(results) => {
            for result in results.into_iter().filter(|result| !result.success) {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[WARN] {status} hook [{}] failed: {}",
                    result.display_label(),
                    hook_result_reason(&result)
                ));
            }
        }
        Err(error) => crate::utils::logging::append_debug_log_line(&format!(
            "[WARN] {status} hook engine error: {error}"
        )),
    }
}

/// 会话账本版子代理生命周期 hook（项目/用户级）。
/// `ledger_config` 为生命周期所有者（父会话）的 Config：Start/Stop 都用父账本，
/// 子代理派生 Config 的账本只服务子代理自己会话内的 hooks。
pub(crate) async fn run_subagent_lifecycle_hook_for_owner(
    ledger_config: &crate::core::config::Config,
    project_root: &std::path::Path,
    event: crate::core::hooks::store::ManagedHookEvent,
    agent_id: &str,
    prompt: &str,
    subagent_type: &str,
    status: &str,
    success: Option<bool>,
    reason: Option<String>,
) {
    let details = serde_json::json!({
        "agent_id": agent_id,
        "description": prompt,
        "subagent_type": subagent_type,
    });
    let context = crate::core::hooks::runner::HookRunContext {
        user_message: prompt.to_owned(),
        status: status.to_owned(),
        tool_name: Some(
            crate::core::agents::SubagentType::from_name(subagent_type)
                .map(|kind| kind.user_facing_name().to_owned())
                .unwrap_or_else(|| subagent_type.to_owned()),
        ),
        tool_arguments: Some(details.to_string()),
        tool_success: success,
        stop_reason: reason,
        stop_hook_active: false,
        tool_call_id: None,
    };
    let result = match crate::core::hooks::store::list_hooks(project_root).await {
        Ok(hooks) => {
            crate::core::hooks::runner::run_defined_hooks_scoped(
                project_root,
                event,
                &context,
                &hooks,
                Some(&ledger_config.hook_once_ledger),
            )
            .await
        }
        Err(error) => Err(error),
    };
    match result {
        Ok(results) => {
            for result in results.into_iter().filter(|result| !result.success) {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[WARN] {status} hook [{}] failed: {}",
                    result.display_label(),
                    hook_result_reason(&result)
                ));
            }
        }
        Err(error) => crate::utils::logging::append_debug_log_line(&format!(
            "[WARN] {status} hook engine error: {error}"
        )),
    }
}

pub(crate) async fn run_defined_subagent_lifecycle_hook(
    project_root: &std::path::Path,
    event: crate::core::hooks::store::ManagedHookEvent,
    agent_id: &str,
    prompt: &str,
    subagent_type: &str,
    status: &str,
    success: Option<bool>,
    reason: Option<String>,
    hooks: &[crate::core::hooks::store::ManagedHook],
) {
    let details = serde_json::json!({
        "agent_id": agent_id,
        "description": prompt,
        "subagent_type": subagent_type,
    });
    let context = crate::core::hooks::runner::HookRunContext {
        user_message: prompt.to_owned(),
        status: status.to_owned(),
        tool_name: Some(subagent_type.to_owned()),
        tool_arguments: Some(details.to_string()),
        tool_success: success,
        stop_reason: reason,
        stop_hook_active: false,
        tool_call_id: None,
    };
    if let Err(error) =
        crate::core::hooks::runner::run_defined_hooks(project_root, event, &context, hooks).await
    {
        crate::utils::logging::append_debug_log_line(&format!(
            "[WARN] {status} definition hook failed: {error}"
        ));
    }
}

/// 临时项目中的受控生命周期记录器，不修改用户配置或进程环境。
#[cfg(all(test, unix))]
pub(crate) async fn install_subagent_hook_recorder(project_root: &std::path::Path) {
    use crate::core::hooks::store::{save_store, HookStore, ManagedHook, ManagedHookEvent};
    let hooks = [ManagedHookEvent::SubagentStart, ManagedHookEvent::SubagentStop]
        .into_iter()
        .map(|event| ManagedHook {
            name: event.as_str().to_owned(), event,
            command: "printf '%s\\t%s\\t%s\\t%s\\n' \"$STAR_HOOK_EVENT\" \"$STAR_HOOK_STATUS\" \"$STAR_HOOK_TOOL_SUCCESS\" \"$STAR_HOOK_TOOL_ARGUMENTS\" >> lifecycle.log".to_owned(),
            timeout_secs: 5, blocking: false, enabled: true, created_at: 0, updated_at: 0,
            source: None, working_dir: None,
            matcher: Some("general-purpose".to_owned()), once: false, status_message: None,
            args: None,
        }).collect();
    save_store(project_root, &HookStore { hooks })
        .await
        .unwrap();
}

pub(crate) async fn run_post_compact_hook_scoped(
    config: &crate::core::config::Config,
    before_tokens: usize,
    after_tokens: usize,
) {
    let details = Some(serde_json::json!({
        "before_tokens": before_tokens,
        "after_tokens": after_tokens,
    }));
    let _ = run_stage_hooks_scoped(
        config,
        "",
        crate::core::hooks::store::ManagedHookEvent::PostCompact,
        "post_compact",
        details,
    )
    .await;
}

/// 上下文压缩**完成**后触发 `PostCompact`（旧签名，无会话账本）。
pub(crate) async fn run_post_compact_hook(before_tokens: usize, after_tokens: usize) {
    let details = Some(serde_json::json!({
        "before_tokens": before_tokens,
        "after_tokens": after_tokens,
    }));
    let _ = run_stage_hooks(
        "",
        crate::core::hooks::store::ManagedHookEvent::PostCompact,
        "post_compact",
        details,
    )
    .await;
}

/// 会话账本版 PreToolUse：全局 + 定义级 hooks 一并走 `config.hook_once_ledger`。
/// 用 `run_session_hooks` 加载 `config.session_hook_root()`（worktree 正确）。
pub(crate) async fn run_pre_tool_hooks_scoped(
    config: &crate::core::config::Config,
    user_input: &str,
    tool_call: &StarToolCall,
) -> Result<(), String> {
    let context = crate::core::hooks::runner::HookRunContext {
        user_message: user_input.to_string(),
        status: "before_tool".to_string(),
        tool_name: Some(tool_call.function.name.clone()),
        tool_arguments: Some(tool_call.function.arguments.clone()),
        tool_success: None,
        stop_reason: None,
        stop_hook_active: false,
        tool_call_id: Some(tool_call.id.clone()),
    };
    let event = crate::core::hooks::store::ManagedHookEvent::PreToolUse;
    let root = config.session_hook_root()?;
    if !hooks_maybe_enabled_for_event(&root, event.clone()).await {
        return Ok(());
    }
    let results = match run_session_hooks(config, event, &context).await {
        Ok(results) => results,
        Err(err) => {
            crate::utils::logging::append_debug_log_line(&format!(
                "[WARN] PreToolUse hook engine error for `{}`: {}",
                tool_call.function.name, err
            ));
            return Ok(());
        }
    };
    let mut blocking_errors = Vec::new();
    for result in results {
        if result.success {
            continue;
        }
        let reason = hook_result_reason(&result);
        if result.blocking {
            blocking_errors.push(format!("{} ({})", result.display_label(), reason));
        } else {
            crate::utils::logging::append_debug_log_line(&format!(
                "[WARN] PreToolUse hook [{}] failed: {}",
                result.display_label(),
                reason
            ));
        }
    }
    if blocking_errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "tool `{}` blocked by PreToolUse hook: {}",
            tool_call.function.name,
            blocking_errors.join(", ")
        ))
    }
}

/// 会话账本版 PostToolUse（失败仅记日志）。
pub(crate) async fn run_post_tool_hooks_scoped(
    config: &crate::core::config::Config,
    user_input: &str,
    tool_call: &StarToolCall,
    result: &ToolResult,
) {
    let event = crate::core::hooks::store::ManagedHookEvent::PostToolUse;
    let Ok(root) = config.session_hook_root() else {
        return;
    };
    if !hooks_maybe_enabled_for_event(&root, event.clone()).await {
        return;
    }
    let context = crate::core::hooks::runner::HookRunContext {
        user_message: user_input.to_string(),
        status: "after_tool".to_string(),
        tool_name: Some(tool_call.function.name.clone()),
        tool_arguments: Some(tool_call.function.arguments.clone()),
        tool_success: Some(result.success),
        stop_reason: result.error.clone(),
        stop_hook_active: false,
        tool_call_id: Some(tool_call.id.clone()),
    };
    match run_session_hooks(config, event, &context).await {
        Ok(results) => {
            for hook in results {
                if !hook.success {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[WARN] PostToolUse hook [{}] failed: {}",
                        hook.name,
                        hook_result_reason(&hook)
                    ));
                }
            }
        }
        Err(err) => {
            crate::utils::logging::append_debug_log_line(&format!(
                "[WARN] PostToolUse hook engine error for `{}`: {}",
                tool_call.function.name, err
            ));
        }
    }
}

/// 会话账本版子代理生命周期 hook；`ledger_config` 为生命周期所有者的 Config。
pub(crate) async fn run_subagent_lifecycle_hook_scoped(
    ledger_config: &crate::core::config::Config,
    project_root: &std::path::Path,
    event: crate::core::hooks::store::ManagedHookEvent,
    agent_id: &str,
    prompt: &str,
    subagent_type: &str,
    status: &str,
    success: Option<bool>,
    reason: Option<String>,
    hooks: &[crate::core::hooks::store::ManagedHook],
) {
    let details = serde_json::json!({
        "agent_id": agent_id,
        "description": prompt,
        "subagent_type": subagent_type,
    });
    let context = crate::core::hooks::runner::HookRunContext {
        user_message: prompt.to_owned(),
        status: status.to_owned(),
        tool_name: Some(subagent_type.to_owned()),
        tool_arguments: Some(details.to_string()),
        tool_success: success,
        stop_reason: reason,
        stop_hook_active: false,
        tool_call_id: None,
    };
    if let Err(error) = crate::core::hooks::runner::run_defined_hooks_scoped(
        project_root,
        event,
        &context,
        hooks,
        Some(&ledger_config.hook_once_ledger),
    )
    .await
    {
        crate::utils::logging::append_debug_log_line(&format!(
            "[WARN] {status} definition hook failed: {error}"
        ));
    }
}

/// 会话账本版定义级 PreToolUse：同一 hook 在同会话内 `once` 只跑一次。
pub(crate) async fn run_defined_pre_tool_hooks_scoped(
    config: &crate::core::config::Config,
    definitions: &[crate::core::hooks::store::ManagedHook],
    user_input: &str,
    tool_call: &StarToolCall,
) -> Result<(), String> {
    if definitions.is_empty() {
        return Ok(());
    }
    let root = config.session_hook_root()?;
    let results = crate::core::hooks::runner::run_defined_hooks_scoped(
        &root,
        crate::core::hooks::store::ManagedHookEvent::PreToolUse,
        &crate::core::hooks::runner::HookRunContext {
            user_message: user_input.to_owned(),
            status: "before_tool".to_owned(),
            tool_name: Some(tool_call.function.name.clone()),
            tool_arguments: Some(tool_call.function.arguments.clone()),
            tool_success: None,
            stop_reason: None,
            stop_hook_active: false,
            tool_call_id: Some(tool_call.id.clone()),
        },
        definitions,
        Some(&config.hook_once_ledger),
    )
    .await?;
    let blocking_errors = results
        .into_iter()
        .filter(|result| result.blocking && !result.success)
        .map(|result| {
            format!(
                "{} ({})",
                result.display_label(),
                hook_result_reason(&result)
            )
        })
        .collect::<Vec<_>>();
    if blocking_errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "tool `{}` blocked by PreToolUse hook: {}",
            tool_call.function.name,
            blocking_errors.join(", ")
        ))
    }
}

/// 会话账本版定义级 PostToolUse（失败仅记日志）。
pub(crate) async fn run_defined_post_tool_hooks_scoped(
    config: &crate::core::config::Config,
    definitions: &[crate::core::hooks::store::ManagedHook],
    user_input: &str,
    tool_call: &StarToolCall,
    result: &ToolResult,
) {
    if definitions.is_empty() {
        return;
    }
    let Ok(root) = config.session_hook_root() else {
        return;
    };
    let context = crate::core::hooks::runner::HookRunContext {
        user_message: user_input.to_owned(),
        status: "after_tool".to_owned(),
        tool_name: Some(tool_call.function.name.clone()),
        tool_arguments: Some(tool_call.function.arguments.clone()),
        tool_success: Some(result.success),
        stop_reason: result.error.clone(),
        stop_hook_active: false,
        tool_call_id: Some(tool_call.id.clone()),
    };
    if let Err(error) = crate::core::hooks::runner::run_defined_hooks_scoped(
        &root,
        crate::core::hooks::store::ManagedHookEvent::PostToolUse,
        &context,
        definitions,
        Some(&config.hook_once_ledger),
    )
    .await
    {
        crate::utils::logging::append_debug_log_line(&format!(
            "[WARN] custom PostToolUse hook failed: {error}"
        ));
    }
}

pub(crate) async fn run_defined_pre_tool_hooks(
    project_root: &std::path::Path,
    definitions: &[crate::core::hooks::store::ManagedHook],
    user_input: &str,
    tool_call: &StarToolCall,
) -> Result<(), String> {
    let results = crate::core::hooks::runner::run_defined_hooks(
        project_root,
        crate::core::hooks::store::ManagedHookEvent::PreToolUse,
        &crate::core::hooks::runner::HookRunContext {
            user_message: user_input.to_owned(),
            status: "before_tool".to_owned(),
            tool_name: Some(tool_call.function.name.clone()),
            tool_arguments: Some(tool_call.function.arguments.clone()),
            tool_success: None,
            stop_reason: None,
            stop_hook_active: false,
            tool_call_id: Some(tool_call.id.clone()),
        },
        definitions,
    )
    .await?;
    let blocking_errors = results
        .into_iter()
        .filter(|result| result.blocking && !result.success)
        .map(|result| {
            format!(
                "{} ({})",
                result.display_label(),
                hook_result_reason(&result)
            )
        })
        .collect::<Vec<_>>();
    if blocking_errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "tool `{}` blocked by PreToolUse hook: {}",
            tool_call.function.name,
            blocking_errors.join(", ")
        ))
    }
}

pub(crate) async fn run_defined_post_tool_hooks(
    project_root: &std::path::Path,
    definitions: &[crate::core::hooks::store::ManagedHook],
    user_input: &str,
    tool_call: &StarToolCall,
    result: &ToolResult,
) {
    let context = crate::core::hooks::runner::HookRunContext {
        user_message: user_input.to_owned(),
        status: "after_tool".to_owned(),
        tool_name: Some(tool_call.function.name.clone()),
        tool_arguments: Some(tool_call.function.arguments.clone()),
        tool_success: Some(result.success),
        stop_reason: result.error.clone(),
        stop_hook_active: false,
        tool_call_id: None,
    };
    if let Err(error) = crate::core::hooks::runner::run_defined_hooks(
        project_root,
        crate::core::hooks::store::ManagedHookEvent::PostToolUse,
        &context,
        definitions,
    )
    .await
    {
        crate::utils::logging::append_debug_log_line(&format!(
            "[WARN] custom PostToolUse hook failed: {error}"
        ));
    }
}

/// 在明确的会话目录执行全局 PreToolUse hooks。
///
/// 子代理不能使用进程级 cwd：worktree 子代理的安全 hook 必须从它自己的
/// 项目根加载，否则会把父项目 hooks 错当成当前策略。
pub(crate) async fn run_pre_tool_hooks_at(
    cwd: &std::path::Path,
    user_input: &str,
    tool_call: &StarToolCall,
) -> Result<(), String> {
    if !hooks_maybe_enabled_for_event(cwd, crate::core::hooks::store::ManagedHookEvent::PreToolUse)
        .await
    {
        return Ok(());
    }

    match crate::core::hooks::runner::run_hooks(
        cwd,
        crate::core::hooks::store::ManagedHookEvent::PreToolUse,
        &crate::core::hooks::runner::HookRunContext {
            user_message: user_input.to_string(),
            status: "before_tool".to_string(),
            tool_name: Some(tool_call.function.name.clone()),
            tool_arguments: Some(tool_call.function.arguments.clone()),
            tool_success: None,
            stop_reason: None,
            stop_hook_active: false,
            tool_call_id: Some(tool_call.id.clone()),
        },
    )
    .await
    {
        Ok(results) => {
            let mut blocking_errors = Vec::new();
            for result in results {
                if result.success {
                    continue;
                }
                let reason = hook_result_reason(&result);
                if result.blocking {
                    blocking_errors.push(format!("{} ({})", result.display_label(), reason));
                } else {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[WARN] PreToolUse hook [{}] failed: {}",
                        result.display_label(),
                        reason
                    ));
                }
            }
            if blocking_errors.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "tool `{}` blocked by PreToolUse hook: {}",
                    tool_call.function.name,
                    blocking_errors.join(", ")
                ))
            }
        }
        Err(err) => {
            crate::utils::logging::append_debug_log_line(&format!(
                "[WARN] PreToolUse hook engine error for `{}`: {}",
                tool_call.function.name, err
            ));
            Ok(())
        }
    }
}

/// 在明确的会话目录执行全局 PostToolUse hooks；与 `run_pre_tool_hooks_at`
/// 配对，保证 worktree 子代理不回到父项目查 hooks。
pub(crate) async fn run_post_tool_hooks_at(
    cwd: &std::path::Path,
    user_input: &str,
    tool_call: &StarToolCall,
    result: &ToolResult,
) {
    if !hooks_maybe_enabled_for_event(
        cwd,
        crate::core::hooks::store::ManagedHookEvent::PostToolUse,
    )
    .await
    {
        return;
    }

    match crate::core::hooks::runner::run_hooks(
        cwd,
        crate::core::hooks::store::ManagedHookEvent::PostToolUse,
        &crate::core::hooks::runner::HookRunContext {
            user_message: user_input.to_string(),
            status: "after_tool".to_string(),
            tool_name: Some(tool_call.function.name.clone()),
            tool_arguments: Some(tool_call.function.arguments.clone()),
            tool_success: Some(result.success),
            stop_reason: result.error.clone(),
            stop_hook_active: false,
            tool_call_id: None,
        },
    )
    .await
    {
        Ok(results) => {
            for hook in results {
                if !hook.success {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[WARN] PostToolUse hook [{}] failed: {}",
                        hook.name,
                        hook_result_reason(&hook)
                    ));
                }
            }
        }
        Err(err) => {
            crate::utils::logging::append_debug_log_line(&format!(
                "[WARN] PostToolUse hook engine error for `{}`: {}",
                tool_call.function.name, err
            ));
        }
    }
}

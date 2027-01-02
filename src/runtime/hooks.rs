use crate::core::hooks::runner::{
    run_hooks_scoped as run_hooks, HookRunContext, HookRunResult, OnceLedger,
};
use crate::core::hooks::store::{has_enabled_hooks_for_events, ManagedHookEvent};
use crate::core::plugins::{run_plugin_lifecycle, PluginLifecycleExecution, PluginLifecycleStage};
use crate::utils::logging::append_debug_log_line;
use std::path::Path;

#[derive(Debug, Default)]
pub struct HookExecutionSummary {
    pub assistant_notes: Vec<String>,
    pub blocking_failures: Vec<String>,
}

pub async fn run_session_start(project_root: Option<&Path>, once_ledger: &OnceLedger) {
    let Some(project_root) = project_root else {
        return;
    };

    log_plugin_lifecycle_results(
        run_plugin_lifecycle(project_root, PluginLifecycleStage::Init).await,
    );
    let _ = run_hooks(
        project_root,
        ManagedHookEvent::SessionStart,
        &HookRunContext {
            user_message: String::new(),
            status: "session_start".to_string(),
            tool_name: None,
            tool_arguments: None,
            tool_success: None,
            stop_reason: None,
            stop_hook_active: false,
            tool_call_id: None,
        },
        once_ledger,
    )
    .await;
}

pub async fn run_session_end(
    project_root: Option<&Path>,
    stop_reason: &str,
    once_ledger: &OnceLedger,
) -> Vec<String> {
    let Some(project_root) = project_root else {
        once_ledger.cancel_background();
        once_ledger.wait_for_background().await;
        let notes = once_ledger.take_notes();
        once_ledger.drain_results_since(0);
        return notes;
    };

    let _ = run_hooks(
        project_root,
        ManagedHookEvent::SessionEnd,
        &HookRunContext {
            user_message: String::new(),
            status: "session_end".to_string(),
            tool_name: None,
            tool_arguments: None,
            tool_success: None,
            stop_reason: Some(stop_reason.to_string()),
            stop_hook_active: false,
            tool_call_id: None,
        },
        once_ledger,
    )
    .await;
    once_ledger.cancel_background();
    once_ledger.wait_for_background().await;
    // SessionEnd 和取消中的后台 hook 仍会记账；等待结束后统一排空。
    let notes = once_ledger.take_notes();
    once_ledger.drain_results_since(0);
    log_plugin_lifecycle_results(
        run_plugin_lifecycle(project_root, PluginLifecycleStage::Shutdown).await,
    );
    notes
}

pub async fn has_preflight_hooks(project_root: Option<&Path>) -> bool {
    let Some(project_root) = project_root else {
        return false;
    };

    has_enabled_hooks_for_events(
        project_root,
        &[
            ManagedHookEvent::UserPromptSubmit,
            ManagedHookEvent::BeforeAgent,
        ],
    )
    .await
    .unwrap_or(false)
}

pub async fn run_preflight_hooks(
    project_root: Option<&Path>,
    user_message: &str,
    once_ledger: &OnceLedger,
) -> HookExecutionSummary {
    let Some(project_root) = project_root else {
        return HookExecutionSummary::default();
    };

    let mut summary = HookExecutionSummary::default();
    for (event, status) in [
        (ManagedHookEvent::UserPromptSubmit, "submitted"),
        (ManagedHookEvent::BeforeAgent, "before"),
    ] {
        if let Some(reason) = once_ledger.pending_stop() {
            summary.blocking_failures.push(reason);
            break;
        }
        match run_hooks(
            project_root,
            event.clone(),
            &HookRunContext {
                user_message: user_message.to_string(),
                status: status.to_string(),
                tool_name: None,
                tool_arguments: None,
                tool_success: None,
                stop_reason: None,
                stop_hook_active: false,
                tool_call_id: None,
            },
            once_ledger,
        )
        .await
        {
            Ok(results) => {
                for result in results {
                    if result.success {
                        continue;
                    }

                    let reason = hook_failure_reason(&result);
                    if result.blocking {
                        summary.blocking_failures.push(format!(
                            "{}:{} ({})",
                            event.as_str(),
                            result.display_label(),
                            reason
                        ));
                        continue;
                    }

                    let note = format!(
                        "[WARN] Hook [{}:{}] failed: {}",
                        event.as_str(),
                        result.display_label(),
                        reason
                    );
                    summary.assistant_notes.push(note.clone());
                    emit_notification_hook(Some(project_root), &note, "hook_failure", once_ledger)
                        .await;
                }
            }
            Err(err) => {
                let note = format!("[WARN] Hook engine failed for {}: {}", event.as_str(), err);
                summary.assistant_notes.push(note.clone());
                emit_notification_hook(
                    Some(project_root),
                    &note,
                    "hook_engine_failure",
                    once_ledger,
                )
                .await;
            }
        }
        if !summary.blocking_failures.is_empty() {
            break;
        }
    }
    if !summary.blocking_failures.is_empty() {
        summary.assistant_notes.extend(once_ledger.take_notes());
    }
    summary
}

/// 正常结束运行一次 Stop。协议阻断是续跑请求，不是脚本故障。
pub async fn run_stop_hooks(
    project_root: Option<&Path>,
    user_message: &str,
    stop_reason: &str,
    once_ledger: &OnceLedger,
    active: bool,
) -> Vec<String> {
    let Some(project_root) = project_root else {
        return Vec::new();
    };

    let outcome = run_hooks(
        project_root,
        ManagedHookEvent::Stop,
        &HookRunContext {
            user_message: user_message.to_string(),
            status: "stopped".to_string(),
            tool_name: None,
            tool_arguments: None,
            tool_success: None,
            stop_reason: Some(stop_reason.to_string()),
            stop_hook_active: active,
            tool_call_id: None,
        },
        once_ledger,
    )
    .await;

    // 停不下来 —— 单独发一个事件。
    let failures: Vec<String> = match &outcome {
        Ok(results) => results
            .iter()
            .filter(|r| {
                !r.success
                    && r.exit_code != Some(2)
                    && !r.output.requested_block
                    && r.output.continue_execution
            })
            .map(|r| format!("{}: {}", r.name, hook_failure_reason(r)))
            .collect(),
        Err(err) => vec![format!("hook engine failed: {err}")],
    };
    if !failures.is_empty() {
        let details = serde_json::json!({
            "stop_reason": stop_reason,
            "failures": failures,
        });
        let _ = run_hooks(
            project_root,
            ManagedHookEvent::StopFailure,
            &HookRunContext {
                user_message: user_message.to_string(),
                status: "stop_failure".to_string(),
                tool_name: None,
                tool_arguments: Some(details.to_string()),
                tool_success: Some(false),
                stop_reason: Some(stop_reason.to_string()),
                stop_hook_active: active,
                tool_call_id: None,
            },
            once_ledger,
        )
        .await;
    }

    failures
}

pub async fn run_after_agent_hooks(
    project_root: Option<&Path>,
    user_message: &str,
    once_ledger: &OnceLedger,
) -> Vec<String> {
    let Some(project_root) = project_root else {
        return Vec::new();
    };

    let mut assistant_notes = Vec::new();
    if let Ok(results) = run_hooks(
        project_root,
        ManagedHookEvent::AfterAgent,
        &HookRunContext {
            user_message: user_message.to_string(),
            status: "after".to_string(),
            tool_name: None,
            tool_arguments: None,
            tool_success: None,
            stop_reason: None,
            stop_hook_active: false,
            tool_call_id: None,
        },
        once_ledger,
    )
    .await
    {
        for result in results {
            if result.success {
                continue;
            }

            let note = format!(
                "[WARN] Hook [{}] failed after agent{}: {}",
                result.display_label(),
                if result.blocking {
                    " (blocking=true)"
                } else {
                    ""
                },
                hook_failure_reason(&result)
            );
            assistant_notes.push(note.clone());
            emit_notification_hook(
                Some(project_root),
                &note,
                "after_agent_hook_failure",
                once_ledger,
            )
            .await;
        }
    }

    // 终态通知只展示，不允许停止指令或上下文流入下一条用户消息。
    assistant_notes.extend(once_ledger.take_notes());
    once_ledger.discard_terminal_results();
    assistant_notes
}

pub(crate) async fn run_manual_compact_hooks(
    project_root: Option<&Path>,
    once_ledger: &OnceLedger,
    instructions: Option<&str>,
    completed: Option<(usize, usize)>,
) -> HookExecutionSummary {
    let Some(project_root) = project_root else {
        return HookExecutionSummary::default();
    };

    let (event, status, details) = match completed {
        None => (
            ManagedHookEvent::PreCompact,
            "before_compress",
            serde_json::json!({
                "trigger": "manual", "custom_instructions": instructions,
            }),
        ),
        Some((before, after)) => (
            ManagedHookEvent::PostCompact,
            "post_compact",
            serde_json::json!({
                "trigger": "manual", "before_tokens": before, "after_tokens": after,
            }),
        ),
    };
    let event_name = event.as_str();
    let mut summary = HookExecutionSummary::default();
    match run_hooks(
        project_root,
        event.clone(),
        &HookRunContext {
            user_message: "manual_compress".to_string(),
            status: status.to_string(),
            tool_name: None,
            tool_arguments: Some(details.to_string()),
            tool_success: None,
            stop_reason: None,
            stop_hook_active: false,
            tool_call_id: None,
        },
        once_ledger,
    )
    .await
    {
        Ok(results) => {
            for result in results {
                if !result.output.suppress_output {
                    summary
                        .assistant_notes
                        .extend(result.output.system_message.clone());
                }
                if result.success {
                    continue;
                }

                let reason = hook_failure_reason(&result);
                if result.blocking && completed.is_none() {
                    summary.blocking_failures.push(format!(
                        "{} ({})",
                        result.display_label(),
                        reason
                    ));
                    continue;
                }

                let note = format!(
                    "[WARN] Hook [{event_name}:{}] failed: {}",
                    result.display_label(),
                    reason
                );
                summary.assistant_notes.push(note.clone());
                emit_notification_hook(
                    Some(project_root),
                    &note,
                    if completed.is_none() {
                        "pre_compact_hook_failure"
                    } else {
                        "post_compact_hook_failure"
                    },
                    once_ledger,
                )
                .await;
            }
        }
        Err(err) => {
            let note = format!("[WARN] Hook engine failed for {event_name}: {}", err);
            summary.assistant_notes.push(note.clone());
            emit_notification_hook(
                Some(project_root),
                &note,
                if completed.is_none() {
                    "pre_compact_hook_engine_failure"
                } else {
                    "post_compact_hook_engine_failure"
                },
                once_ledger,
            )
            .await;
        }
    }

    summary
}

pub async fn emit_notification_hook(
    project_root: Option<&Path>,
    message: &str,
    status: &str,
    once_ledger: &OnceLedger,
) {
    let Some(project_root) = project_root else {
        return;
    };
    let _ = run_hooks(
        project_root,
        ManagedHookEvent::Notification,
        &HookRunContext {
            user_message: message.to_string(),
            status: status.to_string(),
            tool_name: None,
            tool_arguments: None,
            tool_success: None,
            stop_reason: None,
            stop_hook_active: false,
            tool_call_id: None,
        },
        once_ledger,
    )
    .await;
}

/// 发射一个生命周期事件：一批工具跑完、配置/指令/工作目录变化、文件被改动、
/// 向用户提问、创建工作树、模型切换前后。
///
/// 这些事件只带语义上下文，**不参与权限决策** —— 阻断仍由 PreToolUse /
/// PermissionRequest 负责；这里返回的错误只记日志，不影响原操作。
pub async fn emit_lifecycle_hook(
    project_root: Option<&Path>,
    event: ManagedHookEvent,
    message: &str,
    status: &str,
    tool_name: Option<&str>,
    tool_arguments: Option<&str>,
    once_ledger: &OnceLedger,
) {
    let Some(project_root) = project_root else {
        return;
    };
    let _ = run_hooks(
        project_root,
        event,
        &HookRunContext {
            user_message: message.to_string(),
            status: status.to_string(),
            tool_name: tool_name.map(str::to_string),
            tool_arguments: tool_arguments.map(str::to_string),
            tool_success: None,
            stop_reason: None,
            stop_hook_active: false,
            tool_call_id: None,
        },
        once_ledger,
    )
    .await;
}

fn hook_failure_reason(result: &HookRunResult) -> String {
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::core::hooks::store::{save_store, HookStore, ManagedHook};

    /// 两轮 UI 生命周期共用同一账本；新会话不能沿用旧会话的 once 状态。
    #[tokio::test]
    async fn runtime_hooks_once_is_shared_across_turns_but_not_sessions() {
        let directory = tempfile::tempdir().unwrap();
        crate::core::config::trusted_folders::mark_dir_trusted_for_test(directory.path());
        let events = [
            ManagedHookEvent::SessionStart,
            ManagedHookEvent::SessionEnd,
            ManagedHookEvent::UserPromptSubmit,
            ManagedHookEvent::BeforeAgent,
            ManagedHookEvent::AfterAgent,
            ManagedHookEvent::PreCompact,
            ManagedHookEvent::Stop,
            ManagedHookEvent::Notification,
        ];
        let hooks = events
            .iter()
            .map(|event| {
                serde_json::from_value::<ManagedHook>(serde_json::json!({
                    "name": format!("once-{}", event.as_str()),
                    "event": event,
                    "command": "printf '%s\\n' \"$STAR_HOOK_EVENT\" >> runtime-hooks.log",
                    "timeout_secs": 5, "blocking": false, "enabled": true,
                    "created_at": 0, "updated_at": 0, "once": true
                }))
                .unwrap()
            })
            .collect();
        save_store(directory.path(), &HookStore { hooks })
            .await
            .unwrap();
        let root = Some(directory.path());
        let ledger = OnceLedger::new();
        for _ in 0..2 {
            let turn_ledger = ledger.clone();
            run_session_start(root, &turn_ledger).await;
            assert!(run_preflight_hooks(root, "turn", &turn_ledger)
                .await
                .blocking_failures
                .is_empty());
            assert!(run_after_agent_hooks(root, "turn", &turn_ledger)
                .await
                .is_empty());
            assert!(run_manual_compact_hooks(root, &turn_ledger, None, None)
                .await
                .blocking_failures
                .is_empty());
            assert!(
                run_stop_hooks(root, "turn", "completed", &turn_ledger, false)
                    .await
                    .is_empty()
            );
            emit_notification_hook(root, "notice", "test", &turn_ledger).await;
            run_session_end(root, "test", &turn_ledger).await;
        }
        let log = std::fs::read_to_string(directory.path().join("runtime-hooks.log")).unwrap();
        for event in events {
            assert_eq!(
                log.lines().filter(|line| *line == event.as_str()).count(),
                1,
                "{log}"
            );
        }
        let next_session = OnceLedger::new();
        run_preflight_hooks(root, "new session", &next_session).await;
        let log = std::fs::read_to_string(directory.path().join("runtime-hooks.log")).unwrap();
        assert_eq!(
            log.lines()
                .filter(|line| *line == "UserPromptSubmit")
                .count(),
            2
        );
        assert_eq!(log.lines().filter(|line| *line == "BeforeAgent").count(), 2);
    }

    #[tokio::test]
    async fn session_end_cancels_background_hooks_even_without_project_root() {
        for with_root in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            crate::core::config::trusted_folders::mark_dir_trusted_for_test(directory.path());
            let hook = serde_json::from_value::<ManagedHook>(serde_json::json!({
                "name": "session-background", "event": "SessionStart", "command": "sh",
                "args": ["-c", "sleep 30 & printf '%s' \"$!\" > child.pid; wait"],
                "timeout_secs": 30, "blocking": false, "async": true,
                "enabled": true, "created_at": 0, "updated_at": 0
            }))
            .unwrap();
            save_store(directory.path(), &HookStore { hooks: vec![hook] })
                .await
                .unwrap();
            let ledger = OnceLedger::new();
            run_session_start(Some(directory.path()), &ledger).await;
            let pid: i32 = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    if let Ok(text) =
                        tokio::fs::read_to_string(directory.path().join("child.pid")).await
                    {
                        if let Ok(pid) = text.trim().parse() {
                            return pid;
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert!(ledger.has_background());
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                run_session_end(with_root.then_some(directory.path()), "test", &ledger),
            )
            .await
            .expect("session end did not clean up hooks");
            assert!(!ledger.has_background());
            assert!(ledger.drain_results_since(0).is_empty());
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    if unsafe { libc::kill(pid, 0) } == -1
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                    {
                        return;
                    }
                    #[cfg(target_os = "linux")]
                    if let Ok(status) = tokio::fs::read_to_string(format!("/proc/{pid}/stat")).await
                    {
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
            .expect("session end left an active descendant");
        }
    }

    /// exit 2 和 JSON block 不能只停留在 runner，必须到达 UI 请求阻断摘要。
    #[tokio::test]
    async fn preflight_hooks_consume_exit2_and_json_block_decisions() {
        for command in [
            "printf 'denied' >&2; exit 2",
            r#"printf '%s' '{"decision":"block","reason":"denied"}'"#,
        ] {
            let directory = tempfile::tempdir().unwrap();
            crate::core::config::trusted_folders::mark_dir_trusted_for_test(directory.path());
            let hook = serde_json::from_value::<ManagedHook>(serde_json::json!({
                "name": "preflight-policy", "event": "UserPromptSubmit",
                "command": command, "timeout_secs": 5, "blocking": false,
                "enabled": true, "created_at": 0, "updated_at": 0
            }))
            .unwrap();
            save_store(directory.path(), &HookStore { hooks: vec![hook] })
                .await
                .unwrap();
            let summary =
                run_preflight_hooks(Some(directory.path()), "request", &OnceLedger::new()).await;
            assert_eq!(summary.blocking_failures.len(), 1, "{summary:?}");
            assert!(
                summary.blocking_failures[0].contains("denied"),
                "{summary:?}"
            );
        }
    }
}

fn log_plugin_lifecycle_results(result: Result<Vec<PluginLifecycleExecution>, String>) {
    match result {
        Ok(results) => {
            for entry in results.into_iter().filter(|entry| !entry.success) {
                append_debug_log_line(&format!(
                    "[PluginLifecycle] {}:{} failed (plugin={}, source={}): {}",
                    entry.stage.as_str(),
                    entry.name,
                    entry.plugin_name,
                    entry.source,
                    entry
                        .error
                        .as_deref()
                        .or(if entry.stderr.is_empty() {
                            None
                        } else {
                            Some(entry.stderr.as_str())
                        })
                        .unwrap_or("unknown error")
                ));
            }
        }
        Err(error) => {
            append_debug_log_line(&format!(
                "[PluginLifecycle] failed to enumerate lifecycle commands: {}",
                error
            ));
        }
    }
}

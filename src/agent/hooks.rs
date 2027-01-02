use crate::core::hooks::runner::{
    HookPermissionDecision, HookRunContext, HookRunResult, OnceLedger,
};
use crate::core::hooks::store::{ManagedHook, ManagedHookEvent};
/// Agent hooks 统一使用显式会话目录和 once 账本，避免父子会话共享进程级状态。
/// 异步执行由调用方等待；阻断型失败向上传播，通知型失败仅写文件日志。
use crate::types::{StarToolCall, ToolResult};
use serde_json::Value;

/// 当前调用的局部决策，不生成会话授权；拒绝优先于询问，询问优先于允许。
#[derive(Debug, Default, Clone)]
pub(crate) struct ToolHookOutcome {
    pub permission_decision: Option<HookPermissionDecision>,
    pub updated_input: Option<Value>,
}

impl ToolHookOutcome {
    pub(crate) fn merge(&mut self, other: Self) {
        use HookPermissionDecision::{Allow, Ask, Deny};
        self.permission_decision = match (self.permission_decision, other.permission_decision) {
            (Some(Deny), _) | (_, Some(Deny)) => Some(Deny),
            (Some(Ask), _) | (_, Some(Ask)) => Some(Ask),
            (Some(Allow), _) | (_, Some(Allow)) => Some(Allow),
            _ => None,
        };
        if let Some(input) = other.updated_input {
            // 后续 handler 换了输入时，旧 allow 不自动授权新参数。限制性决策仍保留。
            if self.permission_decision == Some(Allow) && other.permission_decision.is_none() {
                self.permission_decision = None;
            }
            self.updated_input = Some(input);
        }
    }
}

fn tool_hook_outcome(results: &[HookRunResult], label: &str) -> Result<ToolHookOutcome, String> {
    let mut outcome = ToolHookOutcome::default();
    let mut errors = Vec::new();
    for result in results {
        if !result.output.continue_execution {
            return Err(hook_result_reason(result));
        }
        if !result.success && result.blocking {
            errors.push(format!(
                "{} ({})",
                result.display_label(),
                hook_result_reason(result)
            ));
        }
        if result.success {
            outcome.merge(ToolHookOutcome {
                permission_decision: result.output.permission_decision,
                updated_input: result.output.updated_input.clone(),
            });
        }
    }
    if errors.is_empty() {
        Ok(outcome)
    } else {
        Err(format!("{label} hook blocked: {}", errors.join(", ")))
    }
}

/// 将协议输出转成模型上下文；成功 reason 只是说明，不应无条件成为新指令。
fn consume_results(
    results: Vec<HookRunResult>,
    messages: &mut Vec<crate::types::StarMessage>,
    mut emit_note: impl FnMut(String),
) -> Result<bool, String> {
    use crate::core::hooks::store::ManagedHookEvent;
    let mut injected = false;
    let mut stopped = None;
    for result in results {
        let output = &result.output;
        if !output.suppress_output {
            if let Some(note) = &output.system_message {
                emit_note(note.clone());
            }
        }
        let blocked = !result.success && result.blocking;
        // additionalContext 即使 suppressOutput 也必须进模型；阻断原因只追加一次。
        let context = output.additional_context.clone().or_else(|| {
            (result.success
                && !output.parsed_json
                && !result.stdout.trim().is_empty()
                && matches!(
                    result.event,
                    ManagedHookEvent::SessionStart | ManagedHookEvent::UserPromptSubmit
                ))
            .then(|| result.stdout.clone())
        });
        // 门禁拒绝已经写入对应 tool_result，不再合成一条重复的用户指令。
        // asyncRewake 的 exit 2 没有参与门禁，必须保留它的反馈。
        let reported_by_tool = matches!(
            result.event,
            ManagedHookEvent::PreToolUse | ManagedHookEvent::PermissionRequest
        ) && !result.background;
        let reason = (blocked && output.continue_execution && !reported_by_tool)
            .then(|| hook_result_reason(&result));
        let context = match (context, reason) {
            (Some(context), Some(reason)) if context.trim() != reason.trim() => {
                Some(format!("{context}\n{reason}"))
            }
            (Some(context), _) => Some(context),
            (None, reason) => reason,
        };
        if let Some(context) = context.filter(|context| !context.trim().is_empty()) {
            messages.push(crate::types::StarMessage::user(format!(
                "[Hook {}:{}]\n{}",
                result.event.as_str(),
                result.display_label(),
                context
            )));
            injected = true;
        }
        if !output.continue_execution {
            stopped = Some(
                output
                    .stop_reason
                    .clone()
                    .unwrap_or_else(|| hook_result_reason(&result)),
            );
        }
    }
    match stopped {
        Some(reason) => Err(reason),
        None => Ok(injected),
    }
}

impl crate::agent::agent_core::Agent {
    /// 在 provider 边界消费一次；不把 JSON 协议本身当作模型指令。
    pub(crate) fn consume_hook_results(
        &self,
        messages: &mut Vec<crate::types::StarMessage>,
    ) -> Result<bool, String> {
        self.consume_hook_results_since(messages, 0)
    }

    pub(crate) fn consume_hook_results_since(
        &self,
        messages: &mut Vec<crate::types::StarMessage>,
        start: usize,
    ) -> Result<bool, String> {
        consume_results(
            self.config.hook_once_ledger.drain_results_since(start),
            messages,
            |note| {
                if self.stream_tx.is_some() {
                    self.emit_direct_chunk(crate::types::StreamingChunk::assistant_note(note));
                } else {
                    self.config.hook_once_ledger.defer_note(note);
                }
            },
        )
    }

    /// 即使阶段返回阻断也排空结果，优先保留 continue:false 的 stopReason。
    pub(crate) async fn run_stage_hooks_and_consume(
        &self,
        messages: &mut Vec<crate::types::StarMessage>,
        user_input: &str,
        event: crate::core::hooks::store::ManagedHookEvent,
        status: &str,
        details: Option<Value>,
    ) -> Result<bool, String> {
        let outcome =
            run_stage_hooks_scoped(&self.config, user_input, event, status, details).await;
        let injected = self.consume_hook_results(messages)?;
        outcome.map(|()| injected)
    }

    /// 在实际请求快照之前运行并消费 BeforeModel，同轮与历史使用同一份上下文。
    pub(crate) async fn prepare_model_messages_with_hooks(
        &self,
        messages: &mut Vec<crate::types::StarMessage>,
        user_input: &str,
        details: Option<Value>,
    ) -> Result<Vec<crate::types::StarMessage>, String> {
        self.run_stage_hooks_and_consume(
            messages,
            user_input,
            crate::core::hooks::store::ManagedHookEvent::BeforeModel,
            "before_model",
            details,
        )
        .await?;
        Ok(messages.clone())
    }

    /// 正常 Done 的 Stop 可要求继续；用户中断永远优先，不运行/等待 Stop。
    pub(crate) async fn run_completion_hooks(
        &self,
        user_input: &str,
        messages: &mut Vec<crate::types::StarMessage>,
        stop_hook_active: &mut bool,
    ) -> Result<bool, crate::agent::messaging::AgentEvent> {
        use crate::agent::messaging::AgentEvent;
        if self.is_aborted() {
            self.config.hook_once_ledger.cancel_pending().await;
            return Err(AgentEvent::Done);
        }
        let mut injected = self
            .consume_hook_results(messages)
            .map_err(AgentEvent::Error)?;
        if !injected {
            if let Err(event) = self.wait_for_hook_rewake().await {
                self.config.hook_once_ledger.cancel_pending().await;
                return Err(event);
            }
            injected = self
                .consume_hook_results(messages)
                .map_err(AgentEvent::Error)?;
        }
        if injected {
            return Ok(true);
        }
        // 子代理仍处于原来的预算和上下文内；退出后的 runner 只补发未曾到达此处的终态。
        let stop = async {
            if let Some(child) = &self.config.subagent_lifecycle {
                child
                    .run(
                        ManagedHookEvent::SubagentStop,
                        "subagent_stop",
                        Some(true),
                        None,
                        *stop_hook_active,
                    )
                    .await;
            } else {
                let root = self.config.session_hook_root().ok();
                crate::runtime::hooks::run_stop_hooks(
                    root.as_deref(),
                    user_input,
                    "completed",
                    &self.config.hook_once_ledger,
                    *stop_hook_active,
                )
                .await;
            }
        };
        if let Some(token) = &self.abort_token {
            tokio::select! {
                biased;
                _ = token.cancelled() => {self.config.hook_once_ledger.cancel_pending().await; return Err(AgentEvent::Done);},
                _ = stop => {}
            }
        } else {
            stop.await;
        }
        let before_stop = messages.len();
        if self.is_aborted() {
            // 排空本次同步结果，避免 continue:false 污染下一条用户请求。
            self.config.hook_once_ledger.cancel_pending().await;
            return Err(AgentEvent::Done);
        }
        injected = self
            .consume_hook_results(messages)
            .map_err(AgentEvent::Error)?;
        if !injected {
            if let Err(event) = self.wait_for_hook_rewake().await {
                self.config.hook_once_ledger.cancel_pending().await;
                return Err(event);
            }
            injected = self
                .consume_hook_results(messages)
                .map_err(AgentEvent::Error)?;
        }
        // 脚本即使忽略 stop_hook_active，也不能反复唤醒同一条用户请求。
        if injected && *stop_hook_active {
            messages.truncate(before_stop);
            return Ok(false);
        }
        *stop_hook_active |= injected;
        Ok(injected)
    }

    async fn wait_for_hook_rewake(&self) -> Result<(), crate::agent::messaging::AgentEvent> {
        if self.is_aborted() {
            return Err(crate::agent::messaging::AgentEvent::Done);
        }
        if self.config.hook_once_ledger.has_rewake_background() {
            tokio::select! {
                biased;
                _ = async {
                    if let Some(token) = &self.abort_token { token.cancelled().await; }
                    else { std::future::pending::<()>().await; }
                } => return Err(crate::agent::messaging::AgentEvent::Done),
                _ = self.config.hook_once_ledger.wait_for_rewake_background() => {}
            }
        }
        if self.is_aborted() {
            Err(crate::agent::messaging::AgentEvent::Done)
        } else {
            Ok(())
        }
    }
}

#[cfg(all(test, unix))]
mod scoped_tests {
    use super::*;
    use crate::core::config::{Config, ConfigParameters};
    use crate::core::hooks::store::{save_store, HookStore, ManagedHook, ManagedHookEvent};

    async fn fixture() -> (tempfile::TempDir, crate::agent::agent_core::Agent) {
        let directory = tempfile::tempdir().unwrap();
        // 项目级 `.star/hooks.json` 默认拒绝：测试夹具显式信任该临时目录。
        crate::core::config::trusted_folders::mark_dir_trusted_for_test(directory.path());
        let mut config = Config::new(ConfigParameters {
            target_dir: directory.path().to_owned(),
            cwd: directory.path().to_owned(),
            core_tools: Some(Vec::new()),
            mcp_enabled: Some(false),
            enable_agents: Some(false),
            ..Default::default()
        });
        config.initialize().await.unwrap();
        let client = crate::llm::client::StarClient::new("", None, None, None, None);
        let agent = crate::agent::agent_core::Agent::new(client, std::sync::Arc::new(config));
        (directory, agent)
    }

    fn hook(event: ManagedHookEvent, command: &str) -> ManagedHook {
        serde_json::from_value(serde_json::json!({
            "name": event.as_str(), "event": event, "command": command,
            "timeout_secs": 5, "blocking": false, "enabled": true,
            "created_at": 0, "updated_at": 0
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn compact_hooks_skip_small_turns_and_match_auto_only_on_summary() {
        use crate::agent::compact::{CompactConfig, CompactManager};
        use crate::types::StarMessage;
        let (root, mut agent) = fixture().await;
        let mut hooks = Vec::new();
        for event in [ManagedHookEvent::PreCompact, ManagedHookEvent::PostCompact] {
            let mut manual = hook(event.clone(), "exit 1");
            manual.matcher = Some("manual".into());
            let mut auto = hook(event, "printf '%s' \"$STAR_HOOK_TOOL_ARGUMENTS\"");
            auto.matcher = Some("^auto$".into());
            auto.once = true;
            hooks.extend([manual, auto]);
        }
        save_store(root.path(), &HookStore { hooks }).await.unwrap();
        let ledger = agent.config.hook_once_ledger.clone();
        let mut messages = vec![StarMessage::user("short")];
        agent
            .run_compression_check("test", &mut messages, 1)
            .await
            .unwrap();
        assert!(ledger.drain_results_since(0).is_empty());

        agent.compact_manager = CompactManager::new(CompactConfig {
            max_tokens: 500,
            target_tokens: 300,
            ..Default::default()
        });
        // 摘要策略保留全部用户消息，需有可被摘要替换的助手回复。
        let history = vec![StarMessage::assistant("old context ".repeat(200)); 20];
        for turn in [2, 3] {
            let mut messages = history.clone();
            agent
                .run_compression_check("test", &mut messages, turn)
                .await
                .unwrap();
            assert!(messages.len() < history.len());
            let results = ledger.drain_results_since(0);
            if turn == 3 {
                assert!(results.is_empty());
                continue;
            }
            assert_eq!(results.len(), 2);
            assert_eq!(results[0].event, ManagedHookEvent::PreCompact);
            assert_eq!(results[1].event, ManagedHookEvent::PostCompact);
            for result in results {
                let args: Value = serde_json::from_str(&result.stdout).unwrap();
                assert_eq!(args["trigger"], "auto");
            }
        }
    }

    fn result(event: ManagedHookEvent) -> HookRunResult {
        HookRunResult {
            background: false,
            name: "test".into(),
            event,
            blocking: false,
            success: true,
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            error: None,
            status_message: None,
            output: Default::default(),
        }
    }

    #[test]
    fn successful_reason_is_not_context_and_block_reason_is_not_duplicated() {
        let mut messages = Vec::new();
        let mut success = result(ManagedHookEvent::PreToolUse);
        success.output.reason = Some("allowed".into());
        assert!(!consume_results(vec![success], &mut messages, |_| {}).unwrap());
        let mut blocked = result(ManagedHookEvent::Stop);
        blocked.success = false;
        blocked.blocking = true;
        blocked.error = Some("must verify".into());
        blocked.output.reason = Some("must verify".into());
        blocked.output.additional_context = Some("must verify".into());
        assert!(consume_results(vec![blocked], &mut messages, |_| {}).unwrap());
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0]
                .content
                .as_ref()
                .unwrap()
                .matches("must verify")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn hook_context_is_consumed_once_and_suppression_only_hides_notes() {
        let (_directory, agent) = fixture().await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut agent = agent;
        agent.stream_tx = Some(tx);
        let mut visible = result(ManagedHookEvent::PostToolUse);
        visible.output.system_message = Some("visible note".into());
        visible.output.additional_context = Some("visible context".into());
        let mut hidden = result(ManagedHookEvent::PostToolUseFailure);
        hidden.output.system_message = Some("hidden note".into());
        hidden.output.additional_context = Some("hidden context".into());
        hidden.output.suppress_output = true;
        agent
            .config
            .hook_once_ledger
            .record_results(&[visible, hidden]);
        let mut messages = Vec::new();
        assert!(agent.consume_hook_results(&mut messages).unwrap());
        assert_eq!(messages.len(), 2);
        assert!(messages[1]
            .content
            .as_ref()
            .unwrap()
            .contains("hidden context"));
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
        assert!(!agent.consume_hook_results(&mut messages).unwrap());
        assert_eq!(messages.len(), 2);
    }

    #[tokio::test]
    async fn before_model_context_is_visible_in_the_same_request() {
        let (directory, agent) = fixture().await;
        save_store(
            directory.path(),
            &HookStore {
                hooks: vec![hook(
                    ManagedHookEvent::BeforeModel,
                    r#"printf '%s' '{"hookSpecificOutput":{"additionalContext":"same request"}}'"#,
                )],
            },
        )
        .await
        .unwrap();
        let mut messages = vec![crate::types::StarMessage::user("task")];
        let request = agent
            .prepare_model_messages_with_hooks(&mut messages, "task", None)
            .await
            .unwrap();
        assert_eq!(messages.len(), 2);
        assert!(request
            .last()
            .unwrap()
            .content
            .as_ref()
            .unwrap()
            .contains("same request"));
        assert!(!agent.consume_hook_results(&mut messages).unwrap());
    }

    #[tokio::test]
    async fn stop_block_continues_with_active_guard_and_abort_bypasses_stop() {
        for block in [
            r#"printf '%s' '{"decision":"block","reason":"finish verification"}'"#,
            "printf 'finish verification' >&2; exit 2",
        ] {
            let (directory, mut agent) = fixture().await;
            let command = format!(
                "printf '%s\\n' \"$STAR_HOOK_STOP_HOOK_ACTIVE\" >> stop-active.log; if [ \"$STAR_HOOK_STOP_HOOK_ACTIVE\" != true ]; then {block}; fi"
            );
            save_store(
                directory.path(),
                &HookStore {
                    hooks: vec![hook(ManagedHookEvent::Stop, &command)],
                },
            )
            .await
            .unwrap();
            let mut messages = Vec::new();
            let mut active = false;
            assert!(agent
                .run_completion_hooks("task", &mut messages, &mut active)
                .await
                .unwrap());
            assert!(active);
            assert_eq!(messages.len(), 1);
            assert!(messages[0]
                .content
                .as_ref()
                .unwrap()
                .contains("finish verification"));
            assert!(!agent
                .run_completion_hooks("task", &mut messages, &mut active)
                .await
                .unwrap());
            assert_eq!(
                std::fs::read_to_string(directory.path().join("stop-active.log")).unwrap(),
                "false\ntrue\n"
            );
            let token = tokio_util::sync::CancellationToken::new();
            token.cancel();
            agent.abort_token = Some(token);
            assert!(matches!(
                agent
                    .run_completion_hooks("task", &mut messages, &mut active)
                    .await,
                Err(crate::agent::messaging::AgentEvent::Done)
            ));
            assert_eq!(
                std::fs::read_to_string(directory.path().join("stop-active.log")).unwrap(),
                "false\ntrue\n"
            );
        }
    }

    #[tokio::test]
    async fn stop_hook_ignoring_active_cannot_loop() {
        let (directory, agent) = fixture().await;
        save_store(
            directory.path(),
            &HookStore {
                hooks: vec![hook(ManagedHookEvent::Stop, "printf verify >&2; exit 2")],
            },
        )
        .await
        .unwrap();
        let mut active = false;
        let mut messages = Vec::new();
        for expected in [true, false] {
            let restart = agent
                .run_completion_hooks("task", &mut messages, &mut active)
                .await;
            assert_eq!(restart.unwrap(), expected);
            assert!(active);
            assert_eq!(messages.len(), 1);
        }
        assert!(!agent.consume_hook_results(&mut messages).unwrap());
    }

    #[tokio::test]
    async fn continue_false_stops_before_caller_execution_and_does_not_leak() {
        for event in [ManagedHookEvent::BeforeModel, ManagedHookEvent::AfterModel] {
            let (directory, agent) = fixture().await;
            save_store(
                directory.path(),
                &HookStore {
                    hooks: vec![hook(
                        event.clone(),
                        r#"printf '%s' '{"continue":false,"stopReason":"stop this turn"}'"#,
                    )],
                },
            )
            .await
            .unwrap();
            let mut messages = Vec::new();
            let mut executed = false;
            let outcome = agent
                .run_stage_hooks_and_consume(&mut messages, "task", event, "test", None)
                .await;
            if outcome.is_ok() {
                executed = true;
            }
            assert_eq!(outcome, Err("stop this turn".into()));
            assert!(!executed);
            assert!(!agent.consume_hook_results(&mut messages).unwrap());
        }
    }

    #[tokio::test]
    async fn async_rewake_wait_is_cancellable_and_only_context_restarts() {
        for exit_two in [false, true] {
            let (directory, mut agent) = fixture().await;
            let mut background = hook(
                ManagedHookEvent::PostToolUse,
                if exit_two {
                    "printf 'background verify' >&2; exit 2"
                } else {
                    "true"
                },
            );
            background.async_rewake = true;
            save_store(
                directory.path(),
                &HookStore {
                    hooks: vec![background],
                },
            )
            .await
            .unwrap();
            run_stage_hooks_scoped(
                &agent.config,
                "task",
                ManagedHookEvent::PostToolUse,
                "test",
                None,
            )
            .await
            .unwrap();
            let mut messages = Vec::new();
            let mut active = false;
            assert_eq!(
                agent
                    .run_completion_hooks("task", &mut messages, &mut active)
                    .await
                    .unwrap(),
                exit_two
            );
            assert_eq!(messages.len(), usize::from(exit_two));

            let mut slow = hook(ManagedHookEvent::PostToolUse, "sleep 1");
            slow.async_rewake = true;
            save_store(directory.path(), &HookStore { hooks: vec![slow] })
                .await
                .unwrap();
            run_stage_hooks_scoped(
                &agent.config,
                "task",
                ManagedHookEvent::PostToolUse,
                "test",
                None,
            )
            .await
            .unwrap();
            let token = tokio_util::sync::CancellationToken::new();
            agent.abort_token = Some(token.clone());
            let cancel = async {
                tokio::task::yield_now().await;
                token.cancel();
            };
            let (outcome, ()) =
                tokio::time::timeout(std::time::Duration::from_millis(500), async {
                    tokio::join!(
                        agent.run_completion_hooks("task", &mut messages, &mut active),
                        cancel
                    )
                })
                .await
                .expect("rewake wait must observe abort");
            assert!(matches!(
                outcome,
                Err(crate::agent::messaging::AgentEvent::Done)
            ));
            assert!(!agent.config.hook_once_ledger.has_background());
        }
    }

    /// 权限/失败事件必须带顶层工具字段，matcher 和确认 ID 才能真正生效。
    #[tokio::test]
    async fn scoped_hooks_match_tool_and_share_once_until_child_reset() {
        let directory = tempfile::tempdir().unwrap();
        crate::core::config::trusted_folders::mark_dir_trusted_for_test(directory.path());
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
            run_permission_request_hook_scoped(current, &call, "test")
                .await
                .unwrap();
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
        run_permission_request_hook_scoped(&child, &call, "child")
            .await
            .unwrap();
        run_permission_request_hook_scoped(&config, &call, "parent")
            .await
            .unwrap();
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

/// 仅做「该事件有没有启用的 hook」短路优化，错误时 fail-open 放行到真实执行
/// 路径；`disableAllHooks` / `allowManagedHooksOnly` 是安全门禁，由
/// `core::hooks::policy` 在真实加载/执行路径上判定并在坏配置时 fail-closed。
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
    let mut hooks = crate::core::hooks::store::list_hooks(&root).await?;
    // 工具的前、后置事件已有独立的定义级分发，不能在这里再次执行。
    if matches!(
        event,
        ManagedHookEvent::PermissionRequest | ManagedHookEvent::PermissionDenied
    ) {
        // 定义级 hook 一律非 managed；是否执行由 runner 按门禁统一过滤。
        hooks.extend(
            config
                .subagent_hooks
                .iter()
                .filter(|h| h.event == event)
                .cloned(),
        );
    }
    let results = crate::core::hooks::runner::run_defined_hooks_scoped(
        &root,
        event,
        context,
        &hooks,
        Some(&config.hook_once_ledger),
    )
    .await?;
    Ok(results)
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
    if !(event == ManagedHookEvent::PermissionDenied
        && config
            .subagent_hooks
            .iter()
            .any(|h| h.enabled && h.event == event))
        && !hooks_maybe_enabled_for_event(&root, event.clone()).await
    {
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

/// 工具确认请求**发出**时触发 `PermissionRequest`。
///
/// 外部 harness 靠这个事件知道「有一个工具在等人批准」—— 拿到 tool_call_id 之后
/// 才能用 remote inbox 的 `approve_tool` 动作应答。
pub(crate) async fn run_permission_request_hook_scoped(
    config: &crate::core::config::Config,
    tool_call: &StarToolCall,
    source: &str,
) -> Result<ToolHookOutcome, String> {
    // tool_name / tool_arguments 必须在顶层，matcher 才能按真实工具名生效。
    let results = run_session_hooks(
        config,
        crate::core::hooks::store::ManagedHookEvent::PermissionRequest,
        &crate::core::hooks::runner::HookRunContext {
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
    .await?;
    tool_hook_outcome(&results, "PermissionRequest")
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

/// 启动时冻结发起目录。父级只负责生命周期 once，输出、异步任务和续跑均归子会话。
pub(crate) struct SubagentLifecycle {
    pub root: std::path::PathBuf,
    pub parent: OnceLedger,
    pub child: OnceLedger,
    pub id: String,
    pub prompt: String,
    pub kind: String,
    pub definitions: Vec<ManagedHook>,
    pub stop_seen: std::sync::atomic::AtomicBool,
}

impl SubagentLifecycle {
    pub(crate) async fn run(
        &self,
        event: ManagedHookEvent,
        status: &str,
        success: Option<bool>,
        reason: Option<String>,
        active: bool,
    ) {
        let context = HookRunContext {
            user_message: self.prompt.clone(),
            status: status.to_owned(),
            tool_name: Some(
                crate::core::agents::SubagentType::from_name(&self.kind)
                    .map(|kind| kind.user_facing_name().to_owned())
                    .unwrap_or_else(|| self.kind.clone()),
            ),
            tool_arguments: Some(
                serde_json::json!({
                    "agent_id": self.id, "description": self.prompt, "subagent_type": self.kind,
                })
                .to_string(),
            ),
            tool_success: success,
            stop_reason: reason,
            stop_hook_active: active,
            tool_call_id: None,
        };
        let mut hooks = match crate::core::hooks::store::list_hooks(&self.root).await {
            Ok(hooks) => hooks,
            Err(error) => {
                crate::utils::logging::append_debug_log_line(&format!("[WARN] {status}: {error}"));
                Vec::new()
            }
        };
        hooks.extend(self.definitions.iter().cloned());
        if event == ManagedHookEvent::SubagentStop {
            self.stop_seen
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if let Err(error) = crate::core::hooks::runner::run_with_owner(
            &self.root,
            event,
            &context,
            &hooks,
            Some(&self.child),
            Some(&self.parent),
        )
        .await
        {
            crate::utils::logging::append_debug_log_line(&format!("[WARN] {status}: {error}"));
        }
    }
}

/// 临时项目中的受控生命周期记录器，不修改用户配置或进程环境。
#[cfg(all(test, unix))]
pub(crate) async fn install_subagent_hook_recorder(project_root: &std::path::Path) {
    use crate::core::hooks::store::{save_store, HookStore, ManagedHook, ManagedHookEvent};
    // 项目级 `.star/hooks.json` 默认拒绝：测试夹具显式信任该临时目录。
    crate::core::config::trusted_folders::mark_dir_trusted_for_test(project_root);
    let hooks = [ManagedHookEvent::SubagentStart, ManagedHookEvent::SubagentStop]
        .into_iter()
        .map(|event| ManagedHook {
            name: event.as_str().to_owned(), event,
            command: "printf '%s\\t%s\\t%s\\t%s\\n' \"$STAR_HOOK_EVENT\" \"$STAR_HOOK_STATUS\" \"$STAR_HOOK_TOOL_SUCCESS\" \"$STAR_HOOK_TOOL_ARGUMENTS\" >> lifecycle.log".to_owned(),
            timeout_secs: 5, blocking: false, enabled: true, created_at: 0, updated_at: 0,
            source: None, source_kind: None, working_dir: None,
            matcher: Some("general-purpose".to_owned()), if_condition: None,
            once: false, status_message: None,
            args: None, run_async: false, async_rewake: false,
        }).collect();
    save_store(project_root, &HookStore { hooks })
        .await
        .unwrap();
}

pub(crate) async fn run_pre_auto_compact(
    config: &crate::core::config::Config,
    user_input: &str,
    current_turn: i32,
    message_count: usize,
) -> Result<(), String> {
    run_stage_hooks_scoped(
        config,
        user_input,
        ManagedHookEvent::PreCompact,
        "before_auto_compact",
        Some(serde_json::json!({
            "trigger": "auto", "turn": current_turn, "message_count": message_count,
        })),
    )
    .await
}

/// 本地策略只生成候选；在替换会话或请求快照前运行门禁。例行裁剪不属于摘要压缩。
pub(crate) async fn apply_compact_candidate(
    config: &crate::core::config::Config,
    user_input: &str,
    current_turn: i32,
    messages: &mut Vec<crate::types::StarMessage>,
    candidate: &mut crate::agent::compact::CompactResult,
) -> Result<(), String> {
    let summary = candidate.strategy_name == "auto_compact";
    if summary {
        run_pre_auto_compact(config, user_input, current_turn, messages.len()).await?;
    }
    *messages = std::mem::take(&mut candidate.messages);
    if summary {
        run_post_compact_hook_scoped(
            config,
            candidate.original_token_count,
            candidate.new_token_count,
        )
        .await;
    }
    Ok(())
}

pub(crate) async fn run_post_compact_hook_scoped(
    config: &crate::core::config::Config,
    before_tokens: usize,
    after_tokens: usize,
) {
    let details = Some(serde_json::json!({
        "trigger": "auto",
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

/// 会话账本版 PreToolUse：全局 + 定义级 hooks 一并走 `config.hook_once_ledger`。
/// 用 `run_session_hooks` 加载 `config.session_hook_root()`（worktree 正确）。
pub(crate) async fn run_pre_tool_hooks_scoped(
    config: &crate::core::config::Config,
    user_input: &str,
    tool_call: &StarToolCall,
) -> Result<ToolHookOutcome, String> {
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
        return Ok(ToolHookOutcome::default());
    }
    let results = match run_session_hooks(config, event, &context).await {
        Ok(results) => results,
        Err(err) => {
            crate::utils::logging::append_debug_log_line(&format!(
                "[WARN] PreToolUse hook engine error for `{}`: {}",
                tool_call.function.name, err
            ));
            return Err(err);
        }
    };
    tool_hook_outcome(&results, "PreToolUse")
}

pub(super) fn tool_failure_reason(result: &ToolResult) -> Option<String> {
    (!result.success).then(|| {
        result
            .error
            .as_ref()
            .or(result.output.as_ref())
            .cloned()
            .unwrap_or_else(|| "tool failed".to_owned())
    })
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
        stop_reason: tool_failure_reason(result),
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

    // 工具成功之后再补发一个语义更细的生命周期事件（文件被改动、向用户提问、
    // 创建工作树）。失败不发 —— "FileChanged" 要求文件真的改成了。
    if result.success {
        if let Some(lifecycle) = tool_lifecycle_event(&tool_call.function.name) {
            if hooks_maybe_enabled_for_event(&root, lifecycle.clone()).await {
                crate::runtime::hooks::emit_lifecycle_hook(
                    Some(root.as_path()),
                    lifecycle,
                    user_input,
                    "after_tool",
                    Some(&tool_call.function.name),
                    Some(&tool_call.function.arguments),
                    &config.hook_once_ledger,
                )
                .await;
            }
        }
    }
}

/// 一次工具调用最多补发一个生命周期事件：把工具名翻译成语义事件。
///
/// 只覆盖「确实有对应语义」的工具；其余工具不发，避免事件泛滥。
fn tool_lifecycle_event(tool_name: &str) -> Option<crate::core::hooks::store::ManagedHookEvent> {
    use crate::core::hooks::store::ManagedHookEvent;
    match tool_name {
        "Write" | "Edit" | "MultiEdit" | "SmartEdit" | "NotebookEdit" => {
            Some(ManagedHookEvent::FileChanged)
        }
        "AskUserQuestion" => Some(ManagedHookEvent::Elicitation),
        "EnterWorktree" => Some(ManagedHookEvent::WorktreeCreate),
        _ => None,
    }
}

/// 会话账本版定义级 PreToolUse：同一 hook 在同会话内 `once` 只跑一次。
pub(crate) async fn run_defined_pre_tool_hooks_scoped(
    config: &crate::core::config::Config,
    definitions: &[crate::core::hooks::store::ManagedHook],
    user_input: &str,
    tool_call: &StarToolCall,
) -> Result<ToolHookOutcome, String> {
    if definitions.is_empty() {
        return Ok(ToolHookOutcome::default());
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
    tool_hook_outcome(&results, "PreToolUse")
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
        stop_reason: tool_failure_reason(result),
        stop_hook_active: false,
        tool_call_id: Some(tool_call.id.clone()),
    };
    use crate::core::hooks::store::ManagedHookEvent::{PostToolUse, PostToolUseFailure};
    // 完成审计覆盖所有已执行调用，失败时再用同一份调用信息发出失败事件。
    let mut context = context;
    for event in std::iter::once(PostToolUse).chain((!result.success).then_some(PostToolUseFailure))
    {
        if event == PostToolUseFailure {
            context.status = "post_tool_use_failure".to_owned();
        }
        if let Err(error) = crate::core::hooks::runner::run_defined_hooks_scoped(
            &root,
            event,
            &context,
            definitions,
            Some(&config.hook_once_ledger),
        )
        .await
        {
            crate::utils::logging::append_debug_log_line(&format!(
                "[WARN] custom post tool hook failed: {error}"
            ));
        }
    }
}

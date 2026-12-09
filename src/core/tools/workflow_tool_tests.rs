//! 普通工具工作流的真实执行链回归；所有执行体、目录和权限规则均为本地 fixture。

use super::*;
use crate::agent::tool_executor::ToolExecutor;
use crate::core::{
    config::{Config, ConfigParameters, RuntimeServices},
    confirmation_bus::{
        types::{Message, MessageBusType, ToolConfirmationResponse},
        MessageBus,
    },
    policy::{
        settings_rules::{PermissionRuleSpec, SettingsPermissions},
        PolicyDecision, PolicyEngine, PolicyEngineConfig,
    },
    state::GlobalState,
    tools::{
        tools::{BaseDeclarativeTool, Kind, ToolInvocation, ToolLocation},
        ToolRegistry,
    },
};
use crate::llm::client::StarClient;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Mutex,
};
use std::time::Duration;

#[derive(Default)]
struct Probe {
    created: AtomicUsize,
    entered: AtomicUsize,
    active: AtomicUsize,
    writers: AtomicUsize,
    maximum: AtomicUsize,
    overlap: AtomicBool,
    cleaned: AtomicBool,
    started: tokio::sync::Notify,
    finished: Mutex<Vec<String>>,
}

struct ActiveCall<'a> {
    probe: &'a Probe,
    write: bool,
}

impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        if self.write {
            self.probe.writers.fetch_sub(1, Ordering::SeqCst);
        }
        self.probe.active.fetch_sub(1, Ordering::SeqCst);
    }
}

struct FixtureTool {
    name: &'static str,
    read_only: bool,
    probe: Arc<Probe>,
}

impl BaseDeclarativeTool for FixtureTool {
    fn name(&self) -> &str {
        self.name
    }
    fn display_name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "Local workflow regression fixture"
    }
    // 故意把写工具的 Kind 也设为 Read，确保调度不信任展示分类。
    fn kind(&self) -> Kind {
        Kind::Read
    }
    fn is_read_only(&self) -> bool {
        self.read_only
    }
    fn max_result_size_chars(&self) -> Option<usize> {
        Some(usize::MAX)
    }
    fn parameter_schema(&self) -> Value {
        json!({"type":"object", "required":["text"], "additionalProperties":false,
        "properties":{
            "text":{"type":"string"},
            "delay_ms":{"type":"integer","minimum":0,"maximum":3000},
            "wait_cancel":{"type":"boolean"},
            "fail":{"type":"boolean"},
            "bytes":{"type":"integer","minimum":0,"maximum":2097152}
        }})
    }
    fn create_invocation(
        &self,
        params: Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        self.probe.created.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FixtureInvocation {
            params,
            read_only: self.read_only,
            probe: self.probe.clone(),
            config: None,
            identity: None,
            call_id: String::new(),
        }))
    }
}

struct Fixture {
    directory: tempfile::TempDir,
    config: Arc<Config>,
    executor: ToolExecutor,
    bus: Arc<MessageBus>,
    probe: Arc<Probe>,
}

impl Fixture {
    fn new(decision: PolicyDecision, depth: usize, excluded: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::new(ConfigParameters {
            target_dir: directory.path().to_owned(),
            cwd: directory.path().to_owned(),
            core_tools: Some(vec![
                "WorkflowTool".into(),
                "FixtureRead".into(),
                "FixtureWrite".into(),
                "FixtureUnknown".into(),
            ]),
            exclude_tools: excluded.then(|| vec!["FixtureRead".into()]),
            mcp_enabled: Some(false),
            enable_agents: Some(false),
            enable_hooks: Some(false),
            headless: Some(true),
            ..Default::default()
        });
        config.agent_identity = Some("workflow-fixture-caller".into());
        config.recursion_depth = depth;
        let mut permissions = SettingsPermissions::default();
        for name in [
            "WorkflowTool",
            "FixtureRead",
            "FixtureWrite",
            "FixtureUnknown",
        ] {
            let rule = PermissionRuleSpec::parse(name).unwrap();
            match if name == "FixtureRead" {
                decision.clone()
            } else {
                PolicyDecision::Allow
            } {
                PolicyDecision::Allow => permissions.allow.push(rule),
                PolicyDecision::Deny | PolicyDecision::DenyWithReason(_) => {
                    permissions.deny.push(rule)
                }
                PolicyDecision::AskUser => permissions.ask.push(rule),
            }
        }
        let mut policy = PolicyEngine::new(PolicyEngineConfig {
            non_interactive: Some(false),
            ..Default::default()
        });
        policy.set_settings_permissions(permissions);
        let bus = Arc::new(MessageBus::new(policy, false));
        let global = Arc::new(GlobalState::new());
        let registry = Arc::new(ToolRegistry::new(Arc::new(config.clone())));
        config.install_runtime_services(RuntimeServices::new(
            Some(registry.clone()),
            bus.clone(),
            None,
            global,
        ));
        let config = Arc::new(config);
        let probe = Arc::new(Probe::default());
        for (name, read_only) in [
            ("FixtureRead", true),
            ("FixtureWrite", false),
            ("FixtureUnknown", false),
        ] {
            registry.register_tool(Arc::new(FixtureTool {
                name,
                read_only,
                probe: probe.clone(),
            }));
        }
        // 旧注册配置故意不包含运行期服务；只有注入真实父配置后才能执行。
        let stale = Arc::new(Config::new(ConfigParameters {
            target_dir: directory.path().join("stale"),
            cwd: directory.path().join("stale"),
            mcp_enabled: Some(false),
            enable_hooks: Some(false),
            ..Default::default()
        }));
        registry.register_tool(Arc::new(super::super::WorkflowTool::new(stale)));
        let client = StarClient::new(
            "",
            Some("local-fixture".into()),
            Some("http://127.0.0.1:1/v1".into()),
            Some(true),
            Some("local-test".into()),
        );
        let executor =
            ToolExecutor::new(client.clone(), registry, Some(bus.clone()), config.clone());
        executor.set_agent_parent_client(&client);
        Self {
            directory,
            config,
            executor,
            bus,
            probe,
        }
    }

    async fn execute(
        &self,
        arguments: Value,
        signal: Option<tokio_util::sync::CancellationToken>,
    ) -> crate::types::ToolResult {
        let call = crate::types::StarToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "WorkflowTool".into(),
                arguments: arguments.to_string(),
            },
        };
        tokio::time::timeout(
            Duration::from_secs(12),
            self.executor.execute(&call, None, signal),
        )
        .await
        .expect("local workflow must finish")
    }
}

#[tokio::test]
async fn ordinary_dependencies_inherit_caller_and_isolate_intermediate_results() {
    let fixture = Fixture::new(PolicyDecision::Allow, 2, false);
    let result = fixture
        .execute(
            json!({"script":r#"
const first = await tool('FixtureRead', {text:'private-intermediate-marker'}, {label:'first'});
const next = await tool('FixtureRead', {text:first.data.text + '-next'}, {label:'next'});
return {ok:next.output.endsWith('-next'), caller:first.data};
"#}),
            None,
        )
        .await;
    assert!(result.success, "{result:?}");
    let data = result.data.unwrap();
    assert_eq!(data["result"]["ok"], true);
    assert_eq!(
        data["result"]["caller"]["cwd"],
        json!(fixture.directory.path())
    );
    assert_eq!(data["result"]["caller"]["depth"], 2);
    assert_eq!(
        data["result"]["caller"]["identity"],
        "workflow-fixture-caller"
    );
    assert!(data["result"]["caller"]["call_id"]
        .as_str()
        .unwrap()
        .starts_with("workflow-call-"));
    assert_eq!(fixture.probe.entered.load(Ordering::SeqCst), 2);
    let journal = tokio::fs::read_to_string(data["journal"].as_str().unwrap())
        .await
        .unwrap();
    assert!(!journal.contains("private-intermediate-marker"));
    assert!(serde_json::from_str::<Value>(&journal).unwrap()["calls"]
        .as_object()
        .unwrap()
        .is_empty());
    let isolated = fixture
        .execute(
            json!({"script":r#"
await tool('FixtureRead', {text:'never-include-this-intermediate'}, {label:'hidden'});
return {summary:'only explicit final output'};
"#}),
            None,
        )
        .await;
    assert!(isolated.success, "{isolated:?}");
    assert!(!isolated
        .llm_content
        .unwrap()
        .contains("never-include-this-intermediate"));
}

#[tokio::test]
async fn ordinary_read_concurrency_preserves_ids_and_writes_are_exclusive() {
    let fixture = Fixture::new(PolicyDecision::Allow, 0, false);
    let result = fixture
        .execute(
            json!({"max_concurrency":2,"script":r#"
return await parallel([
 () => tool('FixtureRead', {text:'slow',delay_ms:140}, {label:'slow'}),
 () => tool('FixtureRead', {text:'fast',delay_ms:15}, {label:'fast'}),
 () => tool('FixtureRead', {text:'third',delay_ms:30}, {label:'third'}),
 () => tool('FixtureWrite', {text:'write',delay_ms:20}, {label:'write'}),
 () => tool('FixtureUnknown', {text:'unknown',delay_ms:20}, {label:'unknown'}),
 () => tool('FixtureRead', {text:'last',delay_ms:10}, {label:'last'}),
]);
"#}),
            None,
        )
        .await;
    assert!(result.success, "{result:?}");
    let data = result.data.unwrap();
    let outputs: Vec<_> = data["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["output"].as_str().unwrap())
        .collect();
    assert_eq!(
        outputs,
        ["slow", "fast", "third", "write", "unknown", "last"]
    );
    assert_eq!(fixture.probe.maximum.load(Ordering::SeqCst), 2);
    assert!(!fixture.probe.overlap.load(Ordering::SeqCst));
    let finished = fixture.probe.finished.lock().unwrap();
    assert_eq!(finished.first().unwrap(), "fast");
    assert_eq!(fixture.probe.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ordinary_validation_and_root_scope_fail_before_invocation_creation() {
    let fixture = Fixture::new(PolicyDecision::Allow, 0, false);
    for expression in [
        "tool('fixtureread', {text:'x'}, {label:'bad'})",
        "tool('MissingTool', {}, {label:'bad'})",
        "tool('FixtureRead', {text:42}, {label:'bad'})",
        "tool('FixtureRead', {text:'x',unexpected:true}, {label:'bad'})",
        "tool('FixtureRead', {text:'x'}, {label:'bad',read_only:true})",
        "tool('FixtureRead', {text:'x'}, {label:' '})",
        "tool('FixtureRead', {text:'x'}, {})",
        "tool('FixtureRead', [], {label:'bad'})",
        "tool('Bash', {command:'unused'}, {label:'bad'})",
        "tool('Agent', {prompt:'unused'}, {label:'bad'})",
    ] {
        let result = fixture
            .execute(
                json!({"script":format!("return await {expression};")}),
                None,
            )
            .await;
        assert!(
            !result.success,
            "invalid expression unexpectedly dispatched: {expression}"
        );
    }
    assert_eq!(fixture.probe.created.load(Ordering::SeqCst), 0);
    let excluded = Fixture::new(PolicyDecision::Allow, 0, true);
    let result = excluded
        .execute(
            json!({"script":
        "return await tool('FixtureRead', {text:'x'}, {label:'excluded'});"}),
            None,
        )
        .await;
    assert!(
        !result.success,
        "depth-zero exclusion must hold: {result:?}"
    );
    assert_eq!(excluded.probe.created.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ordinary_deny_and_user_refusal_never_enter_execution() {
    let denied = Fixture::new(PolicyDecision::Deny, 0, false);
    let arguments = json!({"script":
        "return await tool('FixtureRead', {text:'forbidden'}, {label:'denied'});"});
    let result = denied.execute(arguments.clone(), None).await;
    assert!(!result.success, "{result:?}");
    assert_eq!(denied.probe.entered.load(Ordering::SeqCst), 0);

    let ask = Fixture::new(PolicyDecision::AskUser, 0, false);
    let mut requests = ask.bus.subscribe();
    let bus = ask.bus.clone();
    let responder = tokio::spawn(async move {
        while let Ok(message) = requests.recv().await {
            if let Message::ToolConfirmationRequest(request) = message {
                assert_eq!(request.tool_call.name, "FixtureRead");
                assert_eq!(
                    request.policy_identity.as_deref(),
                    Some("workflow-fixture-caller")
                );
                bus.respond_external(Message::ToolConfirmationResponse(
                    ToolConfirmationResponse {
                        message_type: MessageBusType::ToolConfirmationResponse,
                        correlation_id: request.correlation_id,
                        confirmed: false,
                        outcome: Some(crate::types::ToolConfirmationOutcome::Cancel),
                        requires_user_confirmation: None,
                        feedback: None,
                    },
                ))
                .await;
                return;
            }
        }
        panic!("confirmation channel closed");
    });
    let result = ask.execute(arguments, None).await;
    assert!(!result.success, "{result:?}");
    assert_eq!(ask.probe.entered.load(Ordering::SeqCst), 0);
    responder.await.unwrap();
}

#[tokio::test]
async fn ordinary_confirmation_wait_exceeds_active_budget_without_timing_out() {
    let fixture = Fixture::new(PolicyDecision::AskUser, 0, false);
    let mut requests = fixture.bus.subscribe();
    let bus = fixture.bus.clone();
    let responder = tokio::spawn(async move {
        while let Ok(message) = requests.recv().await {
            if let Message::ToolConfirmationRequest(request) = message {
                tokio::time::sleep(Duration::from_millis(1250)).await;
                bus.respond_external(Message::ToolConfirmationResponse(
                    ToolConfirmationResponse {
                        message_type: MessageBusType::ToolConfirmationResponse,
                        correlation_id: request.correlation_id,
                        confirmed: true,
                        outcome: Some(crate::types::ToolConfirmationOutcome::ProceedOnce),
                        requires_user_confirmation: None,
                        feedback: None,
                    },
                ))
                .await;
                return;
            }
        }
        panic!("confirmation channel closed");
    });
    let result = fixture
        .execute(
            json!({"timeout_secs":1,"script":
        "return await tool('FixtureRead', {text:'approved'}, {label:'approval'});"}),
            None,
        )
        .await;
    assert!(
        result.success,
        "confirmation wait must not consume budget: {result:?}"
    );
    assert_eq!(fixture.probe.entered.load(Ordering::SeqCst), 1);
    responder.await.unwrap();
}

#[tokio::test]
async fn ordinary_cancel_stops_queued_writes_and_waits_for_started_cleanup() {
    let fixture = Fixture::new(PolicyDecision::Allow, 0, false);
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_on_start = async {
        fixture.probe.started.notified().await;
        // 给 Node 发出第二次请求的机会；写锁保证第二个执行体尚未开始。
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(
        fixture.execute(
            json!({"script":r#"
return await parallel([
 () => tool('FixtureWrite', {text:'cancelled-write',wait_cancel:true}, {label:'running'}),
 () => tool('FixtureWrite', {text:'must-never-start'}, {label:'queued'}),
]);
"#}),
            Some(cancel.clone())
        ),
        cancel_on_start
    );
    assert!(!result.success, "{result:?}");
    assert_eq!(result.data.unwrap()["status"], "cancelled");
    assert_eq!(fixture.probe.entered.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.probe.active.load(Ordering::SeqCst), 0);
    assert!(
        fixture.probe.cleaned.load(Ordering::SeqCst),
        "cleanup must finish before return"
    );
    assert_eq!(*fixture.probe.finished.lock().unwrap(), ["cancelled-write"]);
}

#[tokio::test]
async fn ordinary_reads_rerun_on_resume_but_potential_effects_always_stop_resume() {
    let fixture = Fixture::new(PolicyDecision::Allow, 0, false);
    let script = "return await tool('FixtureRead', {text:'fresh'}, {label:'read'});";
    let first = fixture.execute(json!({"script":script}), None).await;
    assert!(first.success, "{first:?}");
    let id = first.data.unwrap()["run_id"].as_str().unwrap().to_owned();
    let resumed = fixture
        .execute(json!({"script":script,"resume_from_run_id":id}), None)
        .await;
    assert!(resumed.success, "{resumed:?}");
    assert_eq!(
        fixture.probe.entered.load(Ordering::SeqCst),
        2,
        "ordinary reads must execute again"
    );
    for fail in [false, true] {
        let written = fixture.execute(json!({"script":format!(
            "return await tool('FixtureWrite', {{text:'effect',fail:{fail}}}, {{label:'write'}});")}), None).await;
        assert_eq!(written.success, !fail, "{written:?}");
        let data = written.data.unwrap();
        let before = tokio::fs::read(data["journal"].as_str().unwrap())
            .await
            .unwrap();
        let entered = fixture.probe.entered.load(Ordering::SeqCst);
        let resumed = fixture
            .execute(
                json!({"script":"return 'changed script';",
            "resume_from_run_id":data["run_id"]}),
                None,
            )
            .await;
        assert!(
            !resumed.success,
            "context changes cannot bypass effect protection: {resumed:?}"
        );
        assert_eq!(fixture.probe.entered.load(Ordering::SeqCst), entered);
        assert_eq!(
            tokio::fs::read(data["journal"].as_str().unwrap())
                .await
                .unwrap(),
            before
        );
    }
}

#[tokio::test]
async fn ordinary_large_intermediates_and_final_results_keep_readable_private_artifacts() {
    let fixture = Fixture::new(PolicyDecision::Allow, 0, false);
    let result = fixture.execute(json!({"script":r#"
const value = await tool('FixtureRead', {text:'private-large-marker',bytes:1048576}, {label:'large'});
return {marker:value};
"#}), None).await;
    assert!(result.success, "{result:?}");
    let data = result.data.unwrap();
    let marker = &data["result"]["marker"];
    assert_eq!(marker["truncated"], true);
    let artifact = std::path::Path::new(marker["artifact"].as_str().unwrap());
    let bytes = tokio::fs::read(artifact).await.unwrap();
    assert_eq!(marker["original_bytes"], bytes.len());
    let original: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(original["output"].as_str().unwrap().len(), 1048576);
    assert_eq!(original["data"]["text"], "private-large-marker");
    assert!(!result.llm_content.unwrap().contains("private-large-marker"));
    let root = std::path::Path::new(data["journal"].as_str().unwrap())
        .parent()
        .unwrap();
    assert_eq!(artifact.parent(), Some(root));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            tokio::fs::metadata(root)
                .await
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        for name in ["script.js", "args.json", "journal.json"] {
            assert_eq!(
                tokio::fs::metadata(root.join(name))
                    .await
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    let final_result = fixture
        .execute(json!({"script":"return '中'.repeat(180000);"}), None)
        .await;
    assert!(final_result.success, "{final_result:?}");
    let marker = &final_result.data.as_ref().unwrap()["result"];
    assert_eq!(marker["truncated"], true);
    let bytes = tokio::fs::read(marker["artifact"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(marker["original_bytes"], bytes.len());
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!("中".repeat(180000))
    );
}

#[tokio::test]
async fn oversized_initial_protocol_is_rejected_and_saved_before_target_dispatch() {
    i18n::reset_for_tests();
    let fixture = Fixture::new(PolicyDecision::Allow, 0, false);
    let result = fixture
        .execute(
            json!({"script":"return args.length;","args":"x".repeat(4 * 1024 * 1024)}),
            None,
        )
        .await;
    assert!(!result.success, "{result:?}");
    assert_eq!(fixture.probe.entered.load(Ordering::SeqCst), 0);
    let data = result.data.unwrap();
    let journal: Value = serde_json::from_slice(
        &tokio::fs::read(data["journal"].as_str().unwrap())
            .await
            .unwrap(),
    )
    .unwrap();
    let error = journal["error"].as_str().unwrap();
    assert!(error.contains("original_bytes="), "{error}");
    let artifact = error
        .split("artifact=")
        .nth(1)
        .expect("protocol error should return a private artifact path");
    let bytes = tokio::fs::read(artifact).await.unwrap();
    assert_eq!(
        error
            .split("original_bytes=")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .parse::<usize>()
            .unwrap(),
        bytes.len()
    );
    let frame: Value = serde_json::from_slice(&bytes[..bytes.len() - 1]).unwrap();
    assert_eq!(frame["args"].as_str().unwrap().len(), 4 * 1024 * 1024);
}

#[tokio::test]
async fn ordinary_script_failure_keeps_successful_intermediate_private_and_bounds_error() {
    let fixture = Fixture::new(PolicyDecision::Allow, 0, false);
    let result = fixture
        .execute(
            json!({"script":r#"
await tool('FixtureRead', {text:'hidden-before-failure'}, {label:'first'});
throw new Error('错'.repeat(2000));
"#}),
            None,
        )
        .await;
    assert!(!result.success, "{result:?}");
    assert!(!result
        .llm_content
        .as_ref()
        .unwrap()
        .contains("hidden-before-failure"));
    let data = result.data.as_ref().unwrap();
    let journal: Value = serde_json::from_slice(
        &tokio::fs::read(data["journal"].as_str().unwrap())
            .await
            .unwrap(),
    )
    .unwrap();
    let marker: Value = serde_json::from_str(journal["error"].as_str().unwrap()).unwrap();
    assert_eq!(marker["truncated"], true);
    let bytes = tokio::fs::read(marker["artifact"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(marker["original_bytes"], bytes.len());
    assert!(String::from_utf8(bytes)
        .unwrap()
        .contains(&"错".repeat(2000)));
}

#[tokio::test]
async fn ordinary_active_budget_expiry_waits_for_cleanup_and_pending_effect_blocks_resume() {
    let fixture = Fixture::new(PolicyDecision::Allow, 0, false);
    let result = fixture.execute(json!({"timeout_secs":1,"script":
        "return await tool('FixtureWrite', {text:'timed-out',wait_cancel:true}, {label:'effect'});"}), None).await;
    assert!(!result.success, "{result:?}");
    assert_eq!(fixture.probe.entered.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.probe.active.load(Ordering::SeqCst), 0);
    assert!(fixture.probe.cleaned.load(Ordering::SeqCst));
    let data = result.data.unwrap();
    assert_eq!(data["status"], "failed");
    let journal_path = data["journal"].as_str().unwrap();
    let mut journal: Value =
        serde_json::from_slice(&tokio::fs::read(journal_path).await.unwrap()).unwrap();
    // 模拟宿主在派发意图落盘后崩溃，pending 不能当作未执行而自动恢复。
    journal["tool_steps"]["effect"]["state"] = json!("pending");
    tokio::fs::write(journal_path, serde_json::to_vec(&journal).unwrap())
        .await
        .unwrap();
    let resumed = fixture
        .execute(
            json!({"script":"return 42;","resume_from_run_id":data["run_id"]}),
            None,
        )
        .await;
    assert!(!resumed.success, "{resumed:?}");
    assert_eq!(fixture.probe.entered.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn ordinary_cancel_during_confirmation_never_enters_target() {
    let fixture = Fixture::new(PolicyDecision::AskUser, 0, false);
    let mut requests = fixture.bus.subscribe();
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_wait = async {
        while let Ok(message) = requests.recv().await {
            if let Message::ToolConfirmationRequest(_) = message {
                cancel.cancel();
                return;
            }
        }
        panic!("confirmation channel closed");
    };
    let (result, ()) = tokio::join!(
        fixture.execute(
            json!({"script":
            "return await tool('FixtureRead', {text:'never-start'}, {label:'approval'});"}),
            Some(cancel.clone())
        ),
        cancel_wait
    );
    assert!(!result.success, "{result:?}");
    assert_eq!(result.data.unwrap()["status"], "cancelled");
    assert_eq!(fixture.probe.entered.load(Ordering::SeqCst), 0);
}

struct FixtureInvocation {
    params: Value,
    read_only: bool,
    probe: Arc<Probe>,
    config: Option<Config>,
    identity: Option<String>,
    call_id: String,
}

impl ToolInvocation for FixtureInvocation {
    fn set_agent_parent_config(&mut self, config: &Config) {
        self.config = Some(config.clone());
    }
    fn set_agent_parent_identity(&mut self, identity: Option<String>) {
        self.identity = identity;
    }
    fn set_originating_tool_call(&mut self, call: &crate::types::StarToolCall) {
        self.call_id = call.id.clone();
    }
    fn get_description(&self) -> String {
        "Local fixture".into()
    }
    fn tool_locations(&self) -> Vec<ToolLocation> {
        vec![]
    }
    fn execute(
        &self,
        signal: Option<&tokio_util::sync::CancellationToken>,
        _update: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<ToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let signal = signal.cloned();
        Box::pin(async move {
            let active = self.probe.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.probe.maximum.fetch_max(active, Ordering::SeqCst);
            let writers = self.probe.writers.load(Ordering::SeqCst);
            if writers > 0 || (!self.read_only && active > 1) {
                self.probe.overlap.store(true, Ordering::SeqCst);
            }
            if !self.read_only {
                self.probe.writers.fetch_add(1, Ordering::SeqCst);
            }
            let _active = ActiveCall {
                probe: &self.probe,
                write: !self.read_only,
            };
            self.probe.entered.fetch_add(1, Ordering::SeqCst);
            self.probe.started.notify_one();
            if self.params["wait_cancel"] == true {
                signal
                    .expect("workflow must propagate cancellation")
                    .cancelled()
                    .await;
                // 取消返回后仍需异步收尾，宿主必须等待，而不是丢弃此 future。
                tokio::time::sleep(Duration::from_millis(60)).await;
                self.probe.cleaned.store(true, Ordering::SeqCst);
            } else {
                tokio::time::sleep(Duration::from_millis(
                    self.params["delay_ms"].as_u64().unwrap_or(0),
                ))
                .await;
            }
            let text = self.params["text"].as_str().unwrap().to_owned();
            self.probe.finished.lock().unwrap().push(text.clone());
            let config = self
                .config
                .as_ref()
                .expect("actual caller config must be injected");
            let output = self.params["bytes"]
                .as_u64()
                .map_or(text.clone(), |bytes| "x".repeat(bytes as usize));
            Ok(ToolResult {
                output,
                data: Some(json!({"text":text,"cwd":config.target_dir(),
                    "depth":config.recursion_depth,"identity":self.identity,"call_id":self.call_id})),
                error: (self.params["fail"] == true).then(|| ToolError {
                    error_type: "fixture_failure".into(),
                    message: "fixture failure".into(),
                }),
                ..Default::default()
            })
        })
    }
}

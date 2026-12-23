//! 经公开 Agent 入口验证真实 Skill → ToolExecutor → PolicyEngine → Write 链路。
//! 不复制权限判断 helper，不调用 provider，也不依赖 Skill 默认启用的环境开关。

use serde_json::{json, Value};
use starcode_cli::agent::tools::skill::SkillTool;
use starcode_cli::agent::Agent;
use starcode_cli::core::config::{Config, ConfigParameters, RuntimeServices};
use starcode_cli::core::confirmation_bus::MessageBus;
use starcode_cli::core::policy::settings_rules::{PermissionRuleSpec, SettingsPermissions};
use starcode_cli::core::policy::{ApprovalMode, PolicyDecision, PolicyEngine, PolicyEngineConfig};
use starcode_cli::core::state::GlobalState;
use starcode_cli::core::tools::{ToolRegistry, WriteFileTool};
use starcode_cli::llm::client::StarClient;
use starcode_cli::types::{StarToolCall, StarToolCallFunction, ToolResult};
use std::sync::Arc;
use std::time::Duration;

struct Fixture {
    project: tempfile::TempDir,
    agent: Agent,
    bus: Arc<MessageBus>,
}

fn fixture(deny: &[&str], ask: &[&str]) -> Fixture {
    let project = tempfile::tempdir().expect("project");
    let skill_dir = project.path().join(".star/skills/fixture");
    std::fs::create_dir_all(&skill_dir).expect("skill directory");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: fixture\ndescription: permission integration fixture\nallowed-tools: [Write]\n---\nUse Write for the requested fixture file.\n",
    )
    .expect("skill definition");
    let mut config = Config::new(ConfigParameters {
        target_dir: project.path().to_path_buf(),
        cwd: project.path().to_path_buf(),
        approval_mode: Some(ApprovalMode::Default),
        ..Default::default()
    });
    let registry = Arc::new(ToolRegistry::new(Arc::new(config.clone())));
    let mut engine = PolicyEngine::with_project_rules(
        PolicyEngineConfig {
            approval_mode: Some(ApprovalMode::Default),
            non_interactive: Some(true),
            default_decision: Some(PolicyDecision::AskUser),
            ..Default::default()
        },
        project.path(),
    );
    let parse = |rule: &&str| PermissionRuleSpec::parse(rule).expect("permission rule");
    engine.set_settings_permissions(SettingsPermissions {
        allow: vec![PermissionRuleSpec::parse("Skill").expect("allow Skill")],
        deny: deny.iter().map(parse).collect(),
        ask: ask.iter().map(parse).collect(),
        ..Default::default()
    });
    let bus = Arc::new(MessageBus::new(engine, false));
    let state = Arc::new(GlobalState::new());
    config.install_runtime_services(RuntimeServices::new(
        Some(Arc::clone(&registry)),
        Arc::clone(&bus),
        None,
        Arc::clone(&state),
    ));
    let config = Arc::new(config);
    // 即使回归意外触发请求，也只能落到本机未监听端口，不会调用真实付费模型。
    let client = StarClient::new(
        "integration-only",
        Some("fixture-model".into()),
        Some("http://127.0.0.1:9/v1".into()),
        Some(true),
        None,
    );
    let agent = Agent::new(client.clone(), Arc::clone(&config));
    registry.register_tool(Arc::new(WriteFileTool::new(
        Arc::clone(&config),
        Arc::clone(&bus),
        state,
    )));
    registry.register_tool(Arc::new(
        SkillTool::new(client, config).with_message_bus(Arc::clone(&bus)),
    ));
    Fixture {
        project,
        agent,
        bus,
    }
}

async fn execute(agent: &mut Agent, name: &str, args: Value) -> ToolResult {
    let calls = vec![StarToolCall {
        id: format!("fixture-{name}"),
        call_type: "function".into(),
        function: StarToolCallFunction {
            name: name.into(),
            arguments: args.to_string(),
        },
    }];
    let mut results =
        tokio::time::timeout(Duration::from_secs(15), agent.execute_tool_calls(calls))
            .await
            .expect("tool execution deadline");
    assert_eq!(results.len(), 1);
    results.remove(0)
}

async fn load_skill(fixture: &mut Fixture) {
    let result = execute(&mut fixture.agent, "Skill", json!({"skill": "fixture"})).await;
    assert!(result.success, "{result:?}");
    assert_eq!(
        result.data.as_ref().expect("skill data")["loaded_skill"],
        "fixture"
    );
}

async fn write(fixture: &mut Fixture, name: &str) -> ToolResult {
    let path = fixture.project.path().join(name);
    execute(
        &mut fixture.agent,
        "Write",
        json!({"file_path": path, "content": "fixture content"}),
    )
    .await
}

#[tokio::test]
async fn deny_rule_blocks_the_real_executor_even_after_skill_grant() {
    let mut fixture = fixture(&["Write(secret.txt)"], &[]);
    load_skill(&mut fixture).await;
    let result = write(&mut fixture, "secret.txt").await;

    assert!(!result.success, "{result:?}");
    assert!(result.error.is_some(), "{result:?}");
    assert!(!fixture.project.path().join("secret.txt").exists());
}

#[tokio::test]
async fn skill_grant_permits_the_real_write_path() {
    let mut fixture = fixture(&[], &[]);
    load_skill(&mut fixture).await;
    let result = write(&mut fixture, "notes.txt").await;

    assert!(result.success, "{result:?}");
    assert!(result.error.is_none(), "{result:?}");
    assert_eq!(
        std::fs::read_to_string(fixture.project.path().join("notes.txt")).unwrap(),
        "fixture content"
    );
}

#[tokio::test]
async fn explicit_ask_cannot_be_downgraded_by_the_skill_grant() {
    let mut fixture = fixture(&[], &["Write"]);
    load_skill(&mut fixture).await;
    let result = write(&mut fixture, "needs-approval.txt").await;

    assert!(!result.success, "{result:?}");
    assert!(!fixture.project.path().join("needs-approval.txt").exists());
}

#[tokio::test]
async fn clearing_the_turn_revokes_the_loaded_skills_write_grant() {
    let mut fixture = fixture(&[], &[]);
    load_skill(&mut fixture).await;
    fixture.bus.clear_turn_tool_policy().await;
    let result = write(&mut fixture, "next-turn.txt").await;

    assert!(!result.success, "{result:?}");
    assert!(!fixture.project.path().join("next-turn.txt").exists());
}

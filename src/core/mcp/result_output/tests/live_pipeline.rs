/// 真实 Agent → MCP → 返回层 → Read 契约；只访问回环 mock，不调用付费模型。
/// 每个用例持有独立服务与调用方，失败时由测试报告原始错误，不修改父进程环境。
use crate::agent::Agent;
use crate::core::config::{Config, ConfigParameters, RuntimeServices};
use crate::core::confirmation_bus::MessageBus;
use crate::core::mcp::test_support::{McpFixture, ToolReply};
use crate::core::mcp::MCPManager;
use crate::core::policy::settings_rules::{PermissionRuleSpec, SettingsPermissions};
use crate::core::policy::{ApprovalMode, PolicyEngine, PolicyEngineConfig};
use crate::core::state::GlobalState;
use crate::core::tools::{ReadFileTool, ToolRegistry};
use crate::llm::client::StarClient;
use crate::types::{StarToolCall, StarToolCallFunction, ToolResult};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const TOOL: &str = "mcp__local-regression__inspect";
const END_MARKER: &str = "MCP_COMPLETE_RESULT_END_MARKER";
const TAIL_MARKER: &str = "MCP_LAST_CONTENT_MUST_NOT_BE_INLINE";

struct ActualAgent {
    _root: tempfile::TempDir,
    caller: PathBuf,
    parent: PathBuf,
    agent: Agent,
    remote: McpFixture,
}

async fn actual_agent(reply: ToolReply, registered: bool, deny_tool: Option<&str>) -> ActualAgent {
    crate::core::i18n::reset_for_tests();
    let remote = McpFixture::start(reply).await;
    let manager = Arc::new(MCPManager::new());
    manager.add_server(remote.config.clone()).await.unwrap();
    let root = tempfile::tempdir().expect("MCP caller fixture");
    let caller = root.path().join("caller");
    let parent = root.path().join("parent");
    for path in [&caller, &parent] {
        std::fs::create_dir_all(path.join(".git")).unwrap();
    }
    let mut config = Config::new(ConfigParameters {
        target_dir: caller.clone(),
        cwd: caller.clone(),
        approval_mode: Some(ApprovalMode::BypassPermissions),
        folder_trust: Some(false),
        ..Default::default()
    });
    // 故意让注册表保存旧父配置，证明输出不能从共享注册表取调用方目录或 manager。
    let old_config = Config::new(ConfigParameters {
        target_dir: parent.clone(),
        cwd: parent.clone(),
        ..Default::default()
    });
    let registry = Arc::new(ToolRegistry::new(Arc::new(old_config)));
    let mut policy = PolicyEngine::with_project_rules(
        PolicyEngineConfig {
            approval_mode: Some(ApprovalMode::BypassPermissions),
            ..Default::default()
        },
        &caller,
    );
    if let Some(tool) = deny_tool {
        policy.set_settings_permissions(SettingsPermissions {
            deny: vec![PermissionRuleSpec::parse(tool).unwrap()],
            ..Default::default()
        });
    }
    let bus = Arc::new(MessageBus::new(policy, false));
    let state = Arc::new(GlobalState::new());
    config.install_runtime_services(RuntimeServices::new(
        Some(registry.clone()),
        bus.clone(),
        Some(manager),
        state.clone(),
    ));
    let config = Arc::new(config);
    let mut agent = Agent::new(
        StarClient::new(
            "local-fixture-only",
            Some("fixture-model".into()),
            Some("http://127.0.0.1:9/v1".into()),
            Some(true),
            None,
        ),
        config.clone(),
    );
    registry.register_tool(Arc::new(ReadFileTool::new(config, bus, state)));
    if registered {
        agent.refresh_mcp_tools().await;
    }
    assert_eq!(registry.get_tool(TOOL).is_some(), registered);
    agent.abort_token = None;
    ActualAgent {
        _root: root,
        caller,
        parent,
        agent,
        remote,
    }
}

fn large_result(is_error: bool) -> Value {
    let mut content = (0..48).map(|index| {
        json!({"type":"text", "text": format!("chunk-{index}: {}", "payload ".repeat(120).trim_end())})
    }).collect::<Vec<_>>();
    content.push(json!({"type":"text", "text":TAIL_MARKER}));
    json!({"isError":is_error, "content":content, "z_marker":END_MARKER,
           "structuredContent":{"keep":"native structured payload"}})
}

fn arguments() -> Value {
    json!({"libraryName":"react", "nested":{"space":"a b", "empty":null}, "array":["x",2]})
}

async fn execute(agent: &mut Agent, name: &str, args: Value) -> ToolResult {
    let mut results = tokio::time::timeout(
        Duration::from_secs(20),
        agent.execute_tool_calls(vec![StarToolCall {
            id: format!("output-test-{}", uuid::Uuid::new_v4()),
            call_type: "function".into(),
            function: StarToolCallFunction {
                name: name.into(),
                arguments: args.to_string(),
            },
        }]),
    )
    .await
    .expect("MCP/Read execution deadline");
    assert_eq!(results.len(), 1);
    results.remove(0)
}

fn published_path(result: &ToolResult) -> PathBuf {
    PathBuf::from(
        result.data.as_ref().expect("MCP output receipt")["mcp_output"]["file_path"]
            .as_str()
            .expect("published path"),
    )
}

async fn assert_one_remote_call(fixture: &ActualAgent) {
    let requests = fixture.remote.requests().await;
    let calls = requests
        .iter()
        .filter(|request| request["method"] == "tools/call")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 1, "{}", fixture.remote.diagnostics().await);
    assert_eq!(calls[0]["params"]["arguments"], arguments());
}

#[tokio::test]
async fn both_actual_paths_spill_full_json_and_read_back_under_the_caller_root() {
    for registered in [false, true] {
        for is_error in [false, true] {
            let value = large_result(is_error);
            let mut fixture =
                actual_agent(ToolReply::Result(value.clone()), registered, None).await;
            let result = execute(&mut fixture.agent, TOOL, arguments()).await;
            assert_eq!(result.success, !is_error, "{result:?}");
            let path = published_path(&result);
            assert!(
                path.starts_with(fixture.caller.join(".star/tool-outputs")),
                "{path:?}"
            );
            assert!(!fixture.parent.join(".star/tool-outputs").exists());
            let full = tokio::fs::read_to_string(&path).await.unwrap();
            assert_eq!(serde_json::from_str::<Value>(&full).unwrap(), value);
            let limit = crate::core::tools::result_budget::default_max_result_size(TOOL);
            for body in [result.error.as_deref(), result.llm_content.as_deref()]
                .into_iter()
                .flatten()
            {
                assert!(body.chars().count() <= limit);
            }
            let event = serde_json::to_string(&crate::agent::messaging::AgentEvent::ToolFinished {
                tool_call: StarToolCall {
                    id: "mcp-output-event".into(),
                    call_type: "function".into(),
                    function: StarToolCallFunction {
                        name: TOOL.into(),
                        arguments: arguments().to_string(),
                    },
                },
                result: result.clone(),
            })
            .unwrap();
            assert!(
                !event.contains(END_MARKER),
                "raw data must not leak into tool events"
            );
            assert!(
                !event.contains(TAIL_MARKER),
                "the last raw content must only live in the artifact"
            );
            assert!(event.len() < limit.saturating_mul(4).saturating_add(8192));
            let line = full
                .lines()
                .position(|text| text.contains(END_MARKER))
                .unwrap()
                + 1;
            let read = execute(
                &mut fixture.agent,
                "Read",
                json!({
                    "file_path":path, "offset":line.saturating_sub(2).max(1), "limit":8
                }),
            )
            .await;
            assert!(read.success, "{read:?}");
            assert!(read
                .llm_content
                .as_deref()
                .or(read.output.as_deref())
                .unwrap()
                .contains(END_MARKER));
            let text_path = PathBuf::from(
                result.data.as_ref().unwrap()["mcp_output"]["text_file_path"]
                    .as_str()
                    .unwrap(),
            );
            assert!(text_path.starts_with(fixture.caller.join(".star/tool-outputs")));
            let model_message = crate::agent::llm_facing_content_for_tests(&result);
            assert!(
                model_message.contains(&text_path.display().to_string()),
                "{model_message}"
            );
            let expected_text = value["content"]
                .as_array()
                .unwrap()
                .iter()
                .map(|part| part["text"].as_str().unwrap())
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                tokio::fs::read_to_string(&text_path).await.unwrap(),
                expected_text
            );
            let lines = expected_text.lines().collect::<Vec<_>>();
            for (index, chunk) in lines.chunks(12).enumerate() {
                let read = execute(
                    &mut fixture.agent,
                    "Read",
                    json!({
                        "file_path":text_path, "offset":index * 12, "limit":12
                    }),
                )
                .await;
                assert!(read.success, "{read:?}");
                let body = read
                    .llm_content
                    .as_deref()
                    .or(read.output.as_deref())
                    .unwrap();
                for line in chunk {
                    assert!(
                        body.contains(line),
                        "complete text line was not recovered: {body}"
                    );
                }
            }
            assert_one_remote_call(&fixture).await;
            fixture.remote.shutdown().await;
        }
    }
}

#[tokio::test]
async fn small_actual_results_keep_their_original_text_and_json_contracts() {
    let value = json!({"isError":false, "content":[{"type":"text","text":"short result"}], "_meta":{"tag":"original"}});
    for registered in [false, true] {
        let mut fixture = actual_agent(ToolReply::Result(value.clone()), registered, None).await;
        let result = execute(&mut fixture.agent, TOOL, arguments()).await;
        assert!(result.success, "{result:?}");
        if registered {
            assert_eq!(result.output.as_deref(), Some("short result"));
            assert!(result.data.is_none());
        } else {
            assert_eq!(result.data.as_ref(), Some(&value));
            assert_eq!(
                serde_json::from_str::<Value>(result.output.as_deref().unwrap()).unwrap(),
                value
            );
        }
        assert!(!fixture.caller.join(".star/tool-outputs").exists());
        assert_one_remote_call(&fixture).await;
        fixture.remote.shutdown().await;
    }
}

#[tokio::test]
async fn large_protocol_error_data_is_preserved_without_replaying_the_operation() {
    let error = json!({"code":-32000, "message":"RPC fixture failure", "data":{"diagnostic":"detail ".repeat(6000)}});
    for registered in [false, true] {
        let mut fixture =
            actual_agent(ToolReply::ProtocolError(error.clone()), registered, None).await;
        let result = execute(&mut fixture.agent, TOOL, arguments()).await;
        assert!(!result.success, "{result:?}");
        let path = published_path(&result);
        let saved: Value = serde_json::from_slice(&tokio::fs::read(path).await.unwrap()).unwrap();
        assert_eq!(saved["error"], error);
        assert_eq!(
            result.data.as_ref().unwrap()["mcp_output"]["remote_result_received"],
            false
        );
        assert!(result.data.as_ref().unwrap()["mcp_output"]["remote_is_error"].is_null());
        assert_one_remote_call(&fixture).await;
        fixture.remote.shutdown().await;
    }
}

#[tokio::test]
async fn actual_persistence_failure_never_publishes_a_fake_path_or_repeats_mcp() {
    for registered in [false, true] {
        let mut fixture =
            actual_agent(ToolReply::Result(large_result(false)), registered, None).await;
        std::fs::create_dir_all(fixture.caller.join(".star")).unwrap();
        std::fs::write(
            fixture.caller.join(".star/tool-outputs"),
            "blocked directory",
        )
        .unwrap();
        let result = execute(&mut fixture.agent, TOOL, arguments()).await;
        assert!(!result.success, "{result:?}");
        assert!(result.data.as_ref().unwrap()["mcp_output"]["file_path"].is_null());
        assert_eq!(
            result.data.as_ref().unwrap()["mcp_output"]["remote_result_received"],
            true
        );
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains(TAIL_MARKER));
        assert_one_remote_call(&fixture).await;
        fixture.remote.shutdown().await;
    }
}

#[tokio::test]
async fn actual_cancellation_after_remote_return_does_not_publish_or_claim_remote_cancellation() {
    for registered in [false, true] {
        let signal = CancellationToken::new();
        let mut fixture = actual_agent(
            ToolReply::ResultThenCancel(large_result(false), signal.clone()),
            registered,
            None,
        )
        .await;
        fixture.agent.abort_token = Some(signal.clone());
        let result = execute(&mut fixture.agent, TOOL, arguments()).await;
        assert!(signal.is_cancelled());
        assert!(!result.success, "{result:?}");
        let receipt = &result.data.as_ref().unwrap()["mcp_output"];
        assert!(receipt["file_path"].is_null());
        assert_eq!(receipt["remote_result_received"], true);
        assert_eq!(receipt["output_error"], "cancelled");
        assert!(!fixture.caller.join(".star/tool-outputs").exists());
        assert_one_remote_call(&fixture).await;
        fixture.remote.shutdown().await;
    }
}

#[tokio::test]
async fn tiny_budget_never_claims_recoverable_success_in_model_messages() {
    const CHILD: &str = "MCP_OUTPUT_BUDGET_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().expect("child profile");
        let output = tokio::time::timeout(Duration::from_secs(90), tokio::process::Command::new(
            std::env::current_exe().expect("test executable"),
        ).args([
            "--exact",
            "core::mcp::result_output::tests::live_pipeline::tiny_budget_never_claims_recoverable_success_in_model_messages",
            "--test-threads=1",
        ]).env(CHILD, "1").env("STAR_MAX_TOOL_RESULT_SIZE", "32")
          .env("STAR_CONFIG_DIR", root.path().join("global"))
          .env("CLAUDE_CONFIG_DIR", root.path().join("claude"))
          .kill_on_drop(true).output()).await.expect("child verification deadline").unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    assert_eq!(
        crate::core::tools::result_budget::default_max_result_size(TOOL),
        32
    );
    for registered in [false, true] {
        let mut fixture =
            actual_agent(ToolReply::Result(large_result(false)), registered, None).await;
        let result = execute(&mut fixture.agent, TOOL, arguments()).await;
        assert!(
            !result.success,
            "a lost model reference must not be reported as success: {result:?}"
        );
        let receipt = &result.data.as_ref().unwrap()["mcp_output"];
        assert_eq!(receipt["output_error"], "reference_budget_too_small");
        assert!(published_path(&result).exists());
        let model_message = crate::agent::llm_facing_content_for_tests(&result);
        assert!(model_message.chars().count() <= 32);
        assert!(model_message.contains("budget"), "{model_message}");
        assert_one_remote_call(&fixture).await;
        fixture.remote.shutdown().await;
    }
    // 无需读取凭据的小结果仍然沿用原行为，不因为路径预算较小而禁止远端调用。
    let mut fixture = actual_agent(ToolReply::Result(json!("ok")), true, None).await;
    let result = execute(&mut fixture.agent, TOOL, arguments()).await;
    assert!(result.success, "{result:?}");
    assert_eq!(result.output.as_deref(), Some("\"ok\""));
    assert!(!fixture.caller.join(".star/tool-outputs").exists());
    assert_one_remote_call(&fixture).await;
    fixture.remote.shutdown().await;
}

#[tokio::test]
async fn published_receipts_do_not_grant_read_permission() {
    for registered in [false, true] {
        let mut fixture = actual_agent(
            ToolReply::Result(large_result(false)),
            registered,
            Some("Read"),
        )
        .await;
        let result = execute(&mut fixture.agent, TOOL, arguments()).await;
        assert!(result.success, "{result:?}");
        let path = published_path(&result);
        assert!(path.exists());
        let read = execute(&mut fixture.agent, "Read", json!({"file_path":path})).await;
        assert!(
            !read.success,
            "an output receipt is not a permission grant: {read:?}"
        );
        assert_one_remote_call(&fixture).await;
        fixture.remote.shutdown().await;
    }
}

#[tokio::test]
async fn explicit_deny_blocks_both_mcp_paths_before_remote_execution_and_storage() {
    for registered in [false, true] {
        let mut fixture = actual_agent(
            ToolReply::Result(large_result(false)),
            registered,
            Some(TOOL),
        )
        .await;
        let result = execute(&mut fixture.agent, TOOL, arguments()).await;
        assert!(!result.success, "{result:?}");
        assert!(!fixture.caller.join(".star/tool-outputs").exists());
        assert!(!fixture
            .remote
            .requests()
            .await
            .iter()
            .any(|request| request["method"] == "tools/call"));
        fixture.remote.shutdown().await;
    }
}

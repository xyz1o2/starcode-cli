use super::*;
use crate::core::config::{ConfigParameters, RuntimeServices};
use crate::core::policy::{ApprovalMode, PolicyEngine, PolicyEngineConfig};
use crate::core::state::GlobalState;
use serde_json::json;

fn fixture(root: &std::path::Path) -> (ToolExecutor, Arc<GlobalState>, Arc<MessageBus>) {
    let state = Arc::new(GlobalState::new());
    let bus = Arc::new(MessageBus::new(
        PolicyEngine::new(PolicyEngineConfig {
            approval_mode: Some(ApprovalMode::BypassPermissions),
            non_interactive: Some(true),
            ..Default::default()
        }),
        false,
    ));
    let mut config = Config::new(ConfigParameters {
        target_dir: root.to_path_buf(),
        cwd: root.to_path_buf(),
        ..Default::default()
    });
    config.install_runtime_services(RuntimeServices::new(None, bus.clone(), None, state.clone()));
    let config = Arc::new(config);
    let registry = Arc::new(ToolRegistry::new(config.clone()));
    registry.register_tool(Arc::new(crate::core::tools::read_file::ReadFileTool::new(
        config.clone(),
        bus.clone(),
        state.clone(),
    )));
    registry.register_tool(Arc::new(
        crate::core::tools::write_file::WriteFileTool::new(
            config.clone(),
            bus.clone(),
            state.clone(),
        ),
    ));
    registry.register_tool(Arc::new(crate::core::tools::edit::EditTool::new(
        config.clone(),
        bus.clone(),
        state.clone(),
    )));
    registry.register_tool(Arc::new(
        crate::core::tools::multi_edit::MultiEditTool::new(config.clone(), state.clone()),
    ));
    (
        ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry,
            Some(bus.clone()),
            config,
        ),
        state,
        bus,
    )
}

fn call(name: &str, args: Value) -> StarToolCall {
    StarToolCall {
        id: uuid::Uuid::new_v4().to_string(),
        call_type: "function".into(),
        function: crate::types::StarToolCallFunction {
            name: name.into(),
            arguments: args.to_string(),
        },
    }
}

fn deliver(executor: &ToolExecutor, result: &ToolResult) {
    // 与 consume_tool_result 一样，只有真正创建模型工具消息后才登记。
    let mut messages = Vec::new();
    messages.push(crate::types::StarMessage::tool(
        "fixture",
        crate::agent::tool_helpers::llm_facing_content(result),
    ));
    executor.record_scoped_instruction_delivery(result);
    assert_eq!(messages.len(), 1);
}

#[tokio::test]
async fn scoped_same_batch_writes_and_read_then_write_require_next_model_batch() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("B/.git")).unwrap();
    std::fs::write(dir.path().join("B/CLAUDE.md"), "FOLLOW_B").unwrap();
    let (executor, _, _) = fixture(dir.path());
    executor.configure_scoped_instructions(true);
    executor.begin_scoped_instruction_batch();
    let writes = vec![
        call("Write", json!({"file_path":"B/a", "content":"a"})),
        call("Write", json!({"file_path":"B/b", "content":"b"})),
    ];
    let blocked = executor.execute_batch(writes.clone(), None, None).await;
    assert_eq!(blocked.len(), 2);
    for result in &blocked {
        assert!(!result.success);
        assert!(result.llm_content.as_deref().unwrap().contains("FOLLOW_B"));
        deliver(&executor, result);
    }
    assert!(!dir.path().join("B/a").exists());
    // 投递不是确认：同批即使串行后续调用，也必须继续拦。
    assert!(!executor.execute(&writes[0], None, None).await.success);
    executor.begin_scoped_instruction_batch();
    assert!(executor.execute(&writes[0], None, None).await.success);
    executor.configure_scoped_instructions(true);
    executor.begin_scoped_instruction_batch();
    let read = call("Read", json!({"file_path":"B/a"}));
    let blocked_read = executor.execute(&read, None, None).await;
    deliver(&executor, &blocked_read);
    assert!(!executor.execute(&writes[1], None, None).await.success);
    executor.begin_scoped_instruction_batch();
    assert!(executor.execute(&writes[1], None, None).await.success);
}

#[tokio::test]
async fn scoped_stringified_multiedit_checks_every_target_and_read_array_wins() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("B/.git")).unwrap();
    std::fs::create_dir_all(dir.path().join("C/.git")).unwrap();
    std::fs::write(dir.path().join("C/CLAUDE.md"), "C_ONLY").unwrap();
    std::fs::write(dir.path().join("B/a"), "old").unwrap();
    std::fs::write(dir.path().join("C/c"), "old").unwrap();
    let (executor, _, _) = fixture(dir.path());
    executor.configure_scoped_instructions(true);
    let mut multi = call(
        "MultiEdit",
        json!({"edits":[{"filePath":"B/a","oldString":"old","newString":"new"},{"filePath":"C/c","oldString":"old","newString":"new"}]}),
    );
    multi.function.arguments = serde_json::to_string(&multi.function.arguments).unwrap();
    let result = executor.execute(&multi, None, None).await;
    assert!(!result.success);
    assert!(result.llm_content.as_deref().unwrap().contains("C_ONLY"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("B/a")).unwrap(),
        "old"
    );
    let result = executor
        .execute(
            &call("Read", json!({"file_path":"C/c","file_paths":["B/a"]})),
            None,
            None,
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let result = executor
        .execute(
            &call("Read", json!({"filePaths":["B/a","C/c"]})),
            None,
            None,
        )
        .await;
    assert!(!result.success);
    assert!(result.llm_content.as_deref().unwrap().contains("C_ONLY"));
}

#[tokio::test]
async fn scoped_new_rule_preempts_hot_read_cache_and_changes_reblock() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("B")).unwrap();
    std::fs::write(dir.path().join("B/a"), "file body").unwrap();
    let (executor, state, _) = fixture(dir.path());
    executor.configure_scoped_instructions(true);
    let read = call("Read", json!({"path":"B/a"}));
    assert!(executor.execute(&read, None, None).await.success);
    assert_eq!(state.tool_cache.read().await.len(), 1);
    std::fs::write(dir.path().join("B/CLAUDE.md"), "first").unwrap();
    let result = executor.execute(&read, None, None).await;
    assert!(!result.success);
    deliver(&executor, &result);
    executor.begin_scoped_instruction_batch();
    assert!(executor.execute(&read, None, None).await.success);
    std::fs::write(dir.path().join("B/CLAUDE.md"), "other").unwrap();
    let result = executor.execute(&read, None, None).await;
    assert!(!result.success);
    assert!(result.llm_content.as_deref().unwrap().contains("other"));
    deliver(&executor, &result);
    executor.begin_scoped_instruction_batch();
    std::fs::remove_file(dir.path().join("B/CLAUDE.md")).unwrap();
    let deleted = executor.execute(&read, None, None).await;
    assert!(!deleted.success);
    assert!(deleted
        .llm_content
        .as_deref()
        .unwrap()
        .contains("now absent"));
}

#[tokio::test]
async fn scoped_delivery_isolated_per_executor_request_and_permissions_still_apply() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("B")).unwrap();
    std::fs::write(dir.path().join("B/CLAUDE.md"), "RULE").unwrap();
    let (first, _, bus) = fixture(dir.path());
    let (second, _, _) = fixture(dir.path());
    first.configure_scoped_instructions(true);
    second.configure_scoped_instructions(true);
    let write = call("Write", json!({"file_path":"B/new", "content":"safe"}));
    let blocked = first.execute(&write, None, None).await;
    // 未投递的结果在下一批也不能算确认。
    first.begin_scoped_instruction_batch();
    assert!(!first.execute(&write, None, None).await.success);
    deliver(&second, &blocked);
    second.begin_scoped_instruction_batch();
    assert!(!second.execute(&write, None, None).await.success);
    let result = first.execute(&write, None, None).await;
    deliver(&first, &result);
    first.begin_scoped_instruction_batch();
    bus.apply_turn_tool_policy(&[], &["Write".into()]).await;
    assert!(!first.execute(&write, None, None).await.success);
    assert!(!dir.path().join("B/new").exists());
    // 每用户请求 setter 重置；旧 token 不能跨请求确认。
    first.configure_scoped_instructions(true);
    deliver(&first, &result);
    first.begin_scoped_instruction_batch();
    let blocked_again = first.execute(&write, None, None).await;
    assert!(blocked_again
        .data
        .as_ref()
        .unwrap()
        .get(DELIVERY_MARKER)
        .is_some());
    first.configure_scoped_instructions(false);
    assert!(first
        .scoped_instruction_precheck("Write", &json!({"file_path":"B/new"}))
        .is_none());
}

#[tokio::test]
async fn scoped_unreadable_rules_and_missing_imports_degrade_without_acknowledging() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("B/CLAUDE.md")).unwrap();
    std::fs::write(dir.path().join("B/a"), "ordinary content").unwrap();
    let (executor, _, _) = fixture(dir.path());
    executor.configure_scoped_instructions(true);
    let read = call("Read", json!({"file_path":"B/a"}));
    assert!(executor.execute(&read, None, None).await.success);
    executor.begin_scoped_instruction_batch();
    assert!(executor.execute(&read, None, None).await.success);
    assert!(executor
        .scoped_instructions
        .lock()
        .unwrap()
        .acknowledged
        .is_empty());
    std::fs::remove_dir(dir.path().join("B/CLAUDE.md")).unwrap();
    std::fs::write(dir.path().join("B/CLAUDE.md"), "readable\n@missing.md").unwrap();
    assert!(executor.execute(&read, None, None).await.success);
    assert!(executor
        .scoped_instructions
        .lock()
        .unwrap()
        .acknowledged
        .is_empty());
    std::fs::write(dir.path().join("B/missing.md"), "import is now present").unwrap();
    let result = executor.execute(&read, None, None).await;
    assert!(!result.success);
    assert!(result
        .llm_content
        .unwrap()
        .contains("import is now present"));
}

#[test]
fn scoped_truncated_delivery_requires_full_rules_again_before_acknowledging() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("B")).unwrap();
    std::fs::write(dir.path().join("B/CLAUDE.md"), "COMPLETE_RULE_BODY").unwrap();
    let (executor, _, _) = fixture(dir.path());
    executor.configure_scoped_instructions(true);
    let args = json!({"file_path":"B/new", "content":"new"});
    let blocked = executor
        .scoped_instruction_precheck("Write", &args)
        .unwrap();
    let content = crate::agent::tool_helpers::llm_facing_content(&blocked);
    executor.record_scoped_instruction_delivery(&blocked);
    let prefix = content.lines().take(2).collect::<Vec<_>>().join("\n");
    assert!(prefix.contains("scoped-instruction-version"));
    assert!(!prefix.contains("COMPLETE_RULE_BODY"));
    let mut messages = vec![crate::types::StarMessage::tool("fixture", prefix.clone())];
    executor.retain_visible_scoped_instructions(&messages);
    executor.begin_scoped_instruction_batch();
    assert!(executor
        .scoped_instruction_precheck("Write", &args)
        .is_some());

    let blocked = executor
        .scoped_instruction_precheck("Write", &args)
        .unwrap();
    executor.record_scoped_instruction_delivery(&blocked);
    messages[0].content = Some(content);
    executor.retain_visible_scoped_instructions(&messages);
    executor.begin_scoped_instruction_batch();
    assert!(executor
        .scoped_instruction_precheck("Write", &args)
        .is_none());
    // 已经确认过的正文被截断后也必须重新加载，不能仅凭内存版本放行。
    messages[0].content = Some(prefix);
    executor.retain_visible_scoped_instructions(&messages);
    executor.begin_scoped_instruction_batch();
    assert!(executor
        .scoped_instruction_precheck("Write", &args)
        .is_some());
}

#[test]
fn scoped_bash_uses_only_real_dir_path_and_never_shell_text_or_ignored_cwd() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("B")).unwrap();
    std::fs::create_dir(dir.path().join("C")).unwrap();
    std::fs::write(dir.path().join("B/CLAUDE.md"), "B_RULE").unwrap();
    std::fs::write(dir.path().join("C/CLAUDE.md"), "C_RULE").unwrap();
    let (executor, _, _) = fixture(dir.path());
    executor.configure_scoped_instructions(true);
    let result = executor
        .scoped_instruction_precheck(
            "Bash",
            &json!({"command":"cd C && arbitrary", "dir_path":"B", "cwd":"C"}),
        )
        .unwrap();
    let text = result.llm_content.unwrap();
    assert!(text.contains("B_RULE"));
    assert!(!text.contains("C_RULE"));
    assert!(executor
        .scoped_instruction_precheck("Bash", &json!({"command":"cd B", "cwd":"B"}))
        .is_none());
}

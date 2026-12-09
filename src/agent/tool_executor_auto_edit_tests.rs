use super::*;
use crate::core::config::ConfigParameters;
use crate::core::policy::{ApprovalMode, PolicyEngine, PolicyEngineConfig};
use crate::core::state::GlobalState;
use serde_json::json;

/// 无分类器、无授权响应者时，真实 Write → Read → Edit 仍应成功且不发布确认卡。
#[tokio::test]
async fn auto_project_write_read_edit_runs_without_classifier_or_prompt() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".star")).unwrap();
    let config = Arc::new(Config::new(ConfigParameters {
        target_dir: dir.path().to_path_buf(),
        cwd: dir.path().to_path_buf(),
        folder_trust: Some(false),
        ..Default::default()
    }));
    let bus = Arc::new(MessageBus::new(
        PolicyEngine::new(PolicyEngineConfig {
            approval_mode: Some(ApprovalMode::Auto),
            non_interactive: Some(true),
            ..Default::default()
        }),
        false,
    ));
    let mut events = bus.subscribe();
    let state = Arc::new(GlobalState::new());
    let registry = Arc::new(ToolRegistry::new(config.clone()));
    registry.register_tool(Arc::new(
        crate::core::tools::write_file::WriteFileTool::new(
            config.clone(),
            bus.clone(),
            state.clone(),
        ),
    ));
    registry.register_tool(Arc::new(crate::core::tools::read_file::ReadFileTool::new(
        config.clone(),
        bus.clone(),
        state.clone(),
    )));
    registry.register_tool(Arc::new(crate::core::tools::edit::EditTool::new(
        config.clone(),
        bus.clone(),
        state,
    )));
    let executor = ToolExecutor::new(
        StarClient::new("", None, None, None, None),
        registry,
        Some(bus.clone()),
        config,
    );
    for (index, (name, args)) in [
        (
            "Write",
            json!({"file_path":"sample.rs", "content":"before\n"}),
        ),
        ("Read", json!({"file_path":"sample.rs"})),
        (
            "Edit",
            json!({"file_path":"sample.rs", "old_string":"before", "new_string":"after"}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let call = StarToolCall {
            id: format!("auto-edit-{index}"),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: name.into(),
                arguments: args.to_string(),
            },
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            executor.execute(&call, None, None),
        )
        .await
        .expect("ordinary edit must not wait for approval");
        assert!(result.success, "{name}: {:?}", result.error);
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("sample.rs")).unwrap(),
        "after\n"
    );
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, Message::ToolConfirmationRequest(_)));
    }
    assert_eq!(bus.auto_classifier_stats().await.total_classifications, 0);
}

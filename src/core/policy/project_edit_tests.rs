use super::*;

/// 执行器提供的子代理目录不能被主代理根覆盖。
#[tokio::test]
async fn invocation_working_dir_overrides_main_root() {
    use crate::core::permissions::PermissionHit;
    let main = tempfile::tempdir().unwrap();
    let child = tempfile::tempdir().unwrap();
    let engine = engine(main.path());
    for (path, expected) in [
        (child.path().join("new.rs"), PolicyDecision::Allow),
        (main.path().join("new.rs"), PolicyDecision::AskUser),
    ] {
        let result = engine
            .check_with_permission_in_dir_for(
                &call("Write", json!({"file_path":path})),
                None,
                Some("child"),
                PermissionHit::None,
                Some(child.path()),
            )
            .await;
        assert_eq!(result.decision, expected);
    }
}

/// 快路径以外的动作继续咨询分类器，而非静默放行。
#[tokio::test]
async fn protected_and_outside_targets_still_consult_classifier() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = engine(dir.path());
    engine.set_auto_classifier(
        mock_classifier(vec![AutoVerdict::Deny {
            reason: "blocked".into(),
        }]),
        None,
    );
    let result = engine
        .check(
            &call("Write", json!({"file_path":".star/settings.json"})),
            None,
        )
        .await;
    assert!(matches!(result.decision, PolicyDecision::DenyWithReason(_)));
    assert_eq!(engine.auto_classifier_stats().total_classifications, 1);
    engine.auto_classifier = None;
    for path in ["../outside", ".cargo/config.toml", ".env", ".git/config"] {
        assert_eq!(
            engine
                .check(&call("Write", json!({"file_path":path})), None)
                .await
                .decision,
            PolicyDecision::AskUser
        );
    }
}

/// 单文件与批次里的路径规则都必须先于本地快路径。
#[tokio::test]
async fn explicit_rules_outrank_fast_path() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = engine(dir.path());
    for (tool, args) in [
        ("Edit", json!({"file_path":"src/guarded.rs"})),
        (
            "MultiEdit",
            json!({"edits":[{"file_path":"src/a.rs"},{"file_path":"src/guarded.rs"}]}),
        ),
    ] {
        engine.allow_tool_for_session(tool.into());
        for deny in [false, true] {
            let rule = PermissionRuleSpec::parse("Edit(src/guarded.rs)").unwrap();
            engine.set_settings_permissions(if deny {
                SettingsPermissions {
                    deny: vec![rule],
                    ..Default::default()
                }
            } else {
                SettingsPermissions {
                    ask: vec![rule],
                    ..Default::default()
                }
            });
            engine.set_auto_classifier(
                mock_classifier(vec![AutoVerdict::Allow {
                    reason: "classifier should not override ask or deny".into(),
                }]),
                None,
            );
            let result = engine.check(&call(tool, args.clone()), None).await;
            assert!(result.explicit_rule);
            if deny {
                assert!(matches!(result.decision, PolicyDecision::DenyWithReason(_)));
            } else {
                assert_eq!(result.decision, PolicyDecision::AskUser);
            }
        }
    }
    assert_eq!(engine.auto_classifier_stats().total_classifications, 0);
}

use crate::core::auto_mode::service::{mock_classifier, AutoVerdict};
use crate::core::policy::settings_rules::PermissionRuleSpec;
use serde_json::json;

fn engine(dir: &std::path::Path) -> PolicyEngine {
    let mut engine = PolicyEngine::new(PolicyEngineConfig {
        approval_mode: Some(ApprovalMode::Auto),
        ..Default::default()
    });
    engine.project_dir = Some(dir.to_path_buf());
    engine
}

fn call(name: &str, args: serde_json::Value) -> FunctionCall {
    FunctionCall {
        name: name.into(),
        args: Some(args),
        read_only: Some(false),
    }
}

/// 普通项目编辑不能依赖分类器可用性，也不消耗分类器请求。
#[tokio::test]
async fn ordinary_edits_skip_classifier_even_headlessly() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = engine(dir.path());
    engine.set_auto_classifier(
        mock_classifier(vec![AutoVerdict::Deny {
            reason: "must not run".into(),
        }]),
        None,
    );
    for name in ["Edit", "Write", "SmartEdit", "NotebookEdit"] {
        let result = engine
            .check(&call(name, json!({"file_path":"src/new.rs"})), None)
            .await;
        assert_eq!(result.decision, PolicyDecision::Allow, "{name}");
        assert!(!result.explicit_rule);
    }
    engine.auto_classifier = None;
    engine.non_interactive = true;
    let batch = call(
        "MultiEdit",
        json!({"edits":[{"file_path":"src/a.rs"},{"file_path":"src/b.rs"}]}),
    );
    assert_eq!(
        engine.check(&batch, None).await.decision,
        PolicyDecision::Allow
    );
    assert_eq!(engine.auto_classifier_stats().total_classifications, 0);
}

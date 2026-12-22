//! 从真实 invocation 入口验证隔离失败与模型越权参数，不启动危险命令。

use super::*;
use crate::core::config::{Config, ConfigParameters};

fn invocation(directory: &Path, override_sandbox: bool) -> ShellToolInvocation {
    ShellToolInvocation::new(
        Arc::new(Config::new(ConfigParameters {
            target_dir: directory.to_owned(),
            ..Default::default()
        })),
        ShellToolParams {
            command: "echo should-not-run > escaped.txt".into(),
            description: None,
            dir_path: None,
            dangerously_disable_sandbox: override_sandbox,
            run_in_background: Some(true),
        },
        None,
        None,
        None,
    )
}

#[tokio::test]
async fn model_override_never_spawns_a_process_even_in_background() {
    let directory = tempfile::tempdir().expect("fixture");
    let invocation = invocation(directory.path(), true);
    let result = invocation
        .execute(None, None)
        .await
        .expect("structured rejection");
    assert_eq!(
        result.error.expect("override rejection").error_type,
        "sandbox_override_denied"
    );
    assert!(!directory.path().join("escaped.txt").exists());
}

#[cfg(windows)]
#[tokio::test]
async fn required_sandbox_without_native_backend_never_spawns_or_falls_back() {
    let directory = tempfile::tempdir().expect("fixture");
    let invocation = invocation(directory.path(), false);
    invocation.config.session_sandbox.require_enabled();
    let result = invocation
        .execute(None, None)
        .await
        .expect("structured failure");
    assert_eq!(
        result.error.expect("sandbox failure").error_type,
        "sandbox_error"
    );
    assert!(!directory.path().join("escaped.txt").exists());
}

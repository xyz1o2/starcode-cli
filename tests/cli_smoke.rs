//! 真实二进制的离线路径测试；子进程 CWD 隔离，不修改测试进程环境。

use std::path::Path;
use std::process::{Command, Output};

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_starcode-cli"))
        .args(args)
        .current_dir(root)
        .env("STAR_LOG_ENABLED", "0")
        .env_remove("STAR_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .expect("CLI process")
}

#[test]
fn version_and_help_work_without_provider_credentials() {
    let project = tempfile::tempdir().expect("project");
    let version = run(project.path(), &["--version"]);
    assert!(version.status.success(), "{version:?}");
    assert!(String::from_utf8_lossy(&version.stdout).contains(env!("CARGO_PKG_VERSION")));

    let help = run(project.path(), &["--help"]);
    assert!(help.status.success(), "{help:?}");
    let text = String::from_utf8_lossy(&help.stdout);
    for option in [
        "--prompt",
        "--output-format",
        "--resume",
        "--permission-mode",
    ] {
        assert!(text.contains(option), "missing {option}: {text}");
    }
    assert!(!project.path().join("AGENTS.md").exists());
}

#[test]
fn invalid_output_format_is_rejected_before_initialization() {
    let project = tempfile::tempdir().expect("project");
    let output = run(
        project.path(),
        &["--prompt", "unused", "--output-format", "not-a-format"],
    );

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("not-a-format"));
    assert!(output.stdout.is_empty());
    assert!(!project.path().join(".star").exists());
}

#[test]
fn offline_init_targets_the_requested_directory_and_preserves_existing_guidance() {
    let project = tempfile::tempdir().expect("project");
    let child = project.path().join("nested");
    std::fs::create_dir(&child).expect("nested project");
    std::fs::write(project.path().join("AGENTS.md"), "parent instructions")
        .expect("parent guidance");

    let output = run(project.path(), &["--directory", "nested", "init"]);
    assert!(output.status.success(), "{output:?}");
    let target = child.join("AGENTS.md");
    assert!(std::fs::read_to_string(&target)
        .expect("created guidance")
        .starts_with("# AGENTS.md\n"));
    assert_eq!(
        std::fs::read_to_string(project.path().join("AGENTS.md")).unwrap(),
        "parent instructions"
    );

    std::fs::write(&target, "custom instructions to preserve").expect("custom guidance");
    let second = run(project.path(), &["--directory", "nested", "init"]);
    assert!(second.status.success(), "{second:?}");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "custom instructions to preserve"
    );
    assert!(!child.join(".star").exists());
}

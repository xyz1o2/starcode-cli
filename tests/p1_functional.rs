//! P1 独立进程回归：只操作 TEMP 项目，不修改调用者环境或真实配置。
use serde_json::{json, Value};

#[test]
fn p1_cli_resume_cannot_overwrite_tui_owned_session_and_reopens_after_release() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let global = temp.path().join("config");
    let directory = project.join(".star/sessions");
    std::fs::create_dir_all(&directory).unwrap();
    write(
        directory.join("saved.json"),
        json!({"id":"saved","created_at":42,"chat_history":[],"agent_messages":[]}),
    );
    let before = std::fs::read(directory.join("saved.json")).unwrap();
    let owner = starcode_cli::utils::session_manager::acquire_session_lease_in(&directory, "saved")
        .unwrap();
    let output = cli(&project, &global)
        .args([
            "--resume",
            "saved",
            "-p",
            "fixture",
            "-k",
            "fixture",
            "-u",
            "http://127.0.0.1:1/v1",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("already open in another process"),
        "{stderr}"
    );
    assert_eq!(std::fs::read(directory.join("saved.json")).unwrap(), before);
    assert!(
        starcode_cli::utils::session_manager::acquire_session_lease_in(&directory, "saved")
            .is_err()
    );
    drop(owner);
    assert!(
        starcode_cli::utils::session_manager::acquire_session_lease_in(&directory, "saved").is_ok()
    );
}

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn cli(root: &Path, global: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_starcode-cli"));
    command
        .current_dir(root)
        .env("STAR_CONFIG_DIR", global)
        .env("STAR_LOG_ENABLED", "0")
        .env("STAR_REMOTE_DRAIN_SECS", "0")
        .env("STAR_AUTO_COMPACT", "0");
    command
}
fn write(path: PathBuf, value: Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}
fn assert_ok(output: &Output) {
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
#[test]
fn p1_cli_directory_export_relative_invalid_and_doctor_use_selected_project() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("a");
    let b = temp.path().join("b");
    let global = temp.path().join("config");
    for (root, name) in [(&a, "fixture_A"), (&b, "fixture_B")] {
        write(
            root.join(".star/mcp.json"),
            json!({"mcpServers":{name:{"command":"must-not-run","disabled":true}}}),
        );
        std::fs::write(root.join("AGENTS.md"), name).unwrap();
    }
    for (directory, expected) in [(None, "fixture_A"), (Some("../b"), "fixture_B")] {
        let path = temp.path().join(format!("{expected}.json"));
        let mut command = cli(&a, &global);
        if let Some(dir) = directory {
            command.args(["-d", dir]);
        }
        let output = command.args(["mcp", "export"]).arg(&path).output().unwrap();
        assert_ok(&output);
        let exported: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(exported["mcpServers"].get(expected).is_some());
    }
    let output = cli(&a, &global)
        .arg("-d")
        .arg(&b)
        .arg("doctor")
        .output()
        .unwrap();
    assert_ok(&output);
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains(&b.join("AGENTS.md").display().to_string()));
    let output = cli(&a, &global)
        .args(["-d", "missing-directory", "mcp", "list"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    // Git CLI 只有写操作子命令；用 Doctor 的真实只读 Git 检查证明目标目录。
    assert!(Command::new("git")
        .arg("init")
        .arg(&b)
        .output()
        .unwrap()
        .status
        .success());
    let output = cli(&a, &global)
        .arg("-d")
        .arg(&b)
        .arg("doctor")
        .output()
        .unwrap();
    assert_ok(&output);
    let status = Command::new("git")
        .args(["-C"])
        .arg(&b)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert_ok(&status);
}

/// 子进程内探测真实用户级入口；父进程不 set_var，不污染其它测试。
#[test]
fn p1_global_root_child() {
    let Some(root) = std::env::var_os("STAR_P1_ROOT_CHILD") else {
        return;
    };
    let root = PathBuf::from(root);
    use starcode_cli::core::config::{
        provider_store::ProviderStore, settings_manager::SettingsManager, storage::Storage,
    };
    assert_eq!(Storage::global_star_dir(), root);
    assert_eq!(
        starcode_cli::core::plugins::plugins_dir_scoped(Path::new("."), "user"),
        root.join("extensions")
    );
    assert_eq!(Storage::user_skills_dir(), root.join("skills"));
    assert_eq!(Storage::model_cache_path(), root.join("model-cache.json"));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let manager = SettingsManager::new().unwrap();
        let mut settings = manager.load_user_settings().await.unwrap();
        assert_eq!(settings.default_model.as_deref(), Some("isolated-model"));
        settings.output_style = Some("concise".into());
        manager.save_user_settings(&settings).await.unwrap();
        let providers = ProviderStore::new().load().await.unwrap();
        assert!(providers.providers.is_empty());
        let plugins = starcode_cli::core::plugins::resolve_installed_plugins(Path::new("."))
            .await
            .unwrap();
        assert!(plugins.is_empty());
    });
}
#[test]
fn p1_global_root_isolated_subprocess_reads_and_writes_only_custom_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("isolated");
    let project = temp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    write(
        root.join("user-settings.json"),
        json!({"settings_version":2,"default_model":"isolated-model","models":[],"providers":{}}),
    );
    write(
        root.join("extensions/star-extension.json"),
        json!({"plugins":[]}),
    );
    // 记录默认用户文件原字节，只比较而不输出其中内容。
    let default = starcode_cli::core::config::storage::Storage::default_global_star_dir();
    let files = [
        "user-settings.json",
        "extensions/star-extension.json",
        "providers.json",
    ];
    let before: Vec<_> = files
        .iter()
        .map(|name| std::fs::read(default.join(name)).ok())
        .collect();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "p1_global_root_child", "--test-threads=1"])
        .current_dir(&project)
        .env("STAR_P1_ROOT_CHILD", &root)
        .env("STAR_CONFIG_DIR", &root)
        .env("STAR_LOG_ENABLED", "0")
        .output()
        .unwrap();
    assert_ok(&output);
    for (name, expected) in files.iter().zip(before) {
        assert_eq!(
            std::fs::read(default.join(name)).ok(),
            expected,
            "default file changed: {name}"
        );
    }
    let after: Value =
        serde_json::from_slice(&std::fs::read(root.join("user-settings.json")).unwrap()).unwrap();
    assert_eq!(after["output_style"], "concise");
}

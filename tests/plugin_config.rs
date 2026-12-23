//! 用户插件/扩展路径的进程级隔离回归；不修改测试进程的环境变量。

use starcode_cli::core::config::storage::Storage;
use starcode_cli::core::extensions::ExtensionRegistryManager;
use starcode_cli::core::plugins::{manifest_path_scoped, plugins_dir_scoped};
use std::path::PathBuf;
use std::process::{Command, Stdio};

const CHILD_MARKER: &str = "STARCODE_PLUGIN_CONFIG_TEST_CHILD";

#[test]
fn user_scoped_plugins_respect_redirected_configuration() {
    if std::env::var_os(CHILD_MARKER).is_some() {
        let root =
            PathBuf::from(std::env::var_os("STAR_CONFIG_DIR").expect("redirected configuration"));
        std::fs::create_dir_all(&root).expect("global configuration directory");
        let nested = root
            .parent()
            .expect("project parent")
            .join("nested-project");
        std::fs::create_dir_all(&nested).expect("independent project directory");
        let canonical = nested.canonicalize().expect("canonical project path");
        assert!(
            starcode_cli::core::utils::paths::find_nearest_project_star_dir(&canonical).is_none()
        );
        assert_eq!(
            starcode_cli::core::utils::paths::resolve_project_root(&canonical),
            canonical
        );
        let project = root.parent().expect("project parent").join("project");
        std::fs::create_dir_all(project.join(".star")).expect("project state directory");

        assert_eq!(Storage::global_star_dir(), root);
        assert_eq!(
            plugins_dir_scoped(&project, "user"),
            root.join("extensions")
        );
        assert_eq!(
            manifest_path_scoped(&project, "user"),
            root.join("extensions/star-extension.json")
        );
        assert_eq!(
            ExtensionRegistryManager::global_extensions_dir(),
            root.join("extensions")
        );
        assert_eq!(
            ExtensionRegistryManager::new().extensions_dir(),
            root.join("extensions")
        );
        assert_eq!(
            ExtensionRegistryManager::marketplace_dir(),
            root.join("marketplace")
        );
        assert_eq!(
            plugins_dir_scoped(&project, "project"),
            project.join(".star/extensions")
        );
        assert!(
            !root.join("extensions").exists(),
            "resolving paths must not create configuration"
        );
        return;
    }

    let directory = tempfile::tempdir().expect("isolated configuration");
    let root = directory.path().join("custom profile with spaces/.star");
    let output = Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "user_scoped_plugins_respect_redirected_configuration",
            "--test-threads=1",
        ])
        .env(CHILD_MARKER, "1")
        .env("STAR_CONFIG_DIR", &root)
        .env("STAR_LOG_ENABLED", "0")
        .stdin(Stdio::null())
        .output()
        .expect("isolated test process");
    assert!(
        output.status.success(),
        "child stdout: {}\nchild stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!root.join("extensions").exists());
}

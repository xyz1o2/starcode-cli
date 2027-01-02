use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

pub const TRUSTED_FOLDERS_FILENAME: &str = "trustedFolders.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum TrustLevel {
    #[serde(rename = "TRUST_FOLDER")]
    TrustFolder,
    #[serde(rename = "TRUST_PARENT")]
    TrustParent,
    #[serde(rename = "DO_NOT_TRUST")]
    DoNotTrust,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TrustedFoldersConfig {
    pub config: HashMap<String, TrustLevel>,
}

#[derive(Clone)]
pub struct TrustedFolders {
    config: Arc<RwLock<TrustedFoldersConfig>>,
    file_path: PathBuf,
}

impl TrustedFolders {
    pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
        Self::from_file_path(
            crate::core::config::storage::Storage::global_star_dir().join(TRUSTED_FOLDERS_FILENAME),
        )
    }

    fn from_file_path(file_path: PathBuf) -> Result<Self, Box<dyn std::error::Error>> {
        let config = if file_path.exists() {
            match std::fs::read_to_string(&file_path) {
                Ok(content) => {
                    // Handle potential comments if JSON allows it (standard JSON doesn't, but star-cli stripped comments)
                    // For now, assume standard JSON
                    serde_json::from_str(&content).unwrap_or_default()
                }
                Err(_) => TrustedFoldersConfig::default(),
            }
        } else {
            TrustedFoldersConfig::default()
        };

        Ok(Self {
            config: Arc::new(RwLock::new(config)),
            file_path,
        })
    }

    /// 允许工具测试使用隔离的 trust 配置，避免触碰用户的 `~/.star`。
    #[cfg(test)]
    pub(crate) fn new_for_test(file_path: PathBuf) -> Result<Self, Box<dyn std::error::Error>> {
        Self::from_file_path(file_path)
    }

    #[cfg(test)]
    pub(crate) fn config_for_test(&self) -> TrustedFoldersConfig {
        self.config
            .read()
            .expect("trusted folders test lock poisoned")
            .clone()
    }

    pub fn is_path_trusted(&self, location: &Path) -> Option<bool> {
        let config = self.config.read().ok()?;
        let mut trusted_paths = Vec::new();
        let mut untrusted_paths = Vec::new();

        for (path_str, trust_level) in &config.config {
            let path = Self::normalize_absolute_path(&PathBuf::from(path_str)).ok()?;
            match trust_level {
                TrustLevel::TrustFolder => trusted_paths.push(path),
                TrustLevel::TrustParent => {
                    if let Some(parent) = path.parent() {
                        trusted_paths.push(parent.to_path_buf());
                    }
                }
                TrustLevel::DoNotTrust => untrusted_paths.push(path),
            }
        }

        let normalized_location = Self::normalize_absolute_path(location).ok()?;

        for trusted_path in &trusted_paths {
            if normalized_location.starts_with(trusted_path) {
                return Some(true);
            }
        }

        for untrusted_path in &untrusted_paths {
            if normalized_location == *untrusted_path {
                return Some(false);
            }
        }

        None
    }

    fn normalize_absolute_path(path: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        Ok(crate::core::utils::paths::normalize_path(&absolute))
    }

    pub fn set_trust_level(
        &self,
        path: &Path,
        trust_level: TrustLevel,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let normalized_path = Self::normalize_absolute_path(path)?;
        let path_str = normalized_path.to_string_lossy().to_string();

        let mut config = self
            .config
            .write()
            .map_err(|_| "Failed to acquire write lock")?;
        let mut updated_config = config.clone();
        updated_config.config.insert(path_str, trust_level);
        self.save_config(&updated_config)?;
        *config = updated_config;
        Ok(())
    }

    fn save_config(&self, config: &TrustedFoldersConfig) -> Result<(), Box<dyn std::error::Error>> {
        let content = serde_json::to_string_pretty(config)?;

        if let Some(parent) = self.file_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        std::fs::write(&self.file_path, content)?;
        Ok(())
    }
}

/// 项目级配置（`.star/settings.json`、`.star/hooks.json`、`.star/extensions`、
/// `.mcp.json`、`.star/mcp.json`）是否允许自动执行其命令。
///
/// 默认拒绝：只有用户明确信任该工作区（`TrustedFolders::is_path_trusted(cwd)`
/// 返回 `Some(true)`），或该来源本身是用户级（`~/.star/settings.json`、
/// `~/.star/hooks.json`、`~/.star/mcp.json`、`~/.claude.json` 等用户自己的文件）
/// / 管理级（`STAR_HOOKS_MANAGED_SETTINGS_FILE` 指向的文件）才允许。
///
/// 判定本身不写日志：调用方在知道具体被拒绝的条目时调用
/// [`log_untrusted_project_source`]，才能把 hook 名 / server 名写进日志。
///
/// `TrustedFolders::new()` 每次按 `STAR_CONFIG_DIR`/`~/.star` 下的
/// `trustedFolders.json` 读取；读取失败（不存在、格式坏、锁中毒）一律按未信任处理。
pub fn project_source_allowed(cwd: &Path, is_user_level: bool, is_managed: bool) -> bool {
    if is_managed || is_user_level {
        return true;
    }
    #[cfg(test)]
    if test_trust_contains(cwd) {
        return true;
    }
    TrustedFolders::new()
        .ok()
        .and_then(|folders| folders.is_path_trusted(cwd))
        .unwrap_or(false)
}

/// 未受信时记录被拒绝的条目；日志只记条目名与来源，不记完整命令。
pub fn log_untrusted_project_source(cwd: &Path, source: &str, entry: &str) {
    crate::utils::logging::append_debug_log_line(&format!(
        "[Trust] 项目级 {source} 条目 `{entry}` 未执行：工作区未受信（cwd={}）",
        cwd.display()
    ));
}

/// 测试专用进程内信任集合：让测试夹具把临时项目目录标为受信，
/// 不写磁盘、不触碰真实 `~/.star/trustedFolders.json`，也不依赖 `STAR_CONFIG_DIR`。
/// 生产构建不包含。
#[cfg(test)]
fn test_trusted_dirs() -> &'static std::sync::Mutex<std::collections::HashSet<PathBuf>> {
    static SET: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    SET.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

#[cfg(test)]
fn test_trust_key(dir: &Path) -> PathBuf {
    let absolute = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(dir))
            .unwrap_or_else(|_| dir.to_path_buf())
    };
    crate::core::utils::paths::normalize_path(&absolute)
}

#[cfg(test)]
fn test_trust_contains(dir: &Path) -> bool {
    let key = test_trust_key(dir);
    test_trusted_dirs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|trusted| key.starts_with(trusted))
}

/// 测试辅助：把指定目录登记为已信任（进程内，不写磁盘）。
#[cfg(test)]
pub(crate) fn mark_dir_trusted_for_test(dir: &Path) {
    test_trusted_dirs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(test_trust_key(dir));
}

/// 测试辅助：撤销指定目录的测试信任（用于同一测试内验证拒绝→信任→再拒绝）。
#[cfg(test)]
pub(crate) fn clear_dir_trusted_for_test(dir: &Path) {
    test_trusted_dirs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&test_trust_key(dir));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 统一判定：管理级与用户级来源始终放行，不受工作区信任影响。
    #[test]
    fn managed_and_user_sources_are_allowed_without_workspace_trust() {
        let temp = tempfile::tempdir().expect("创建临时目录失败");
        let isolated = temp.path().join("config");
        std::fs::create_dir_all(&isolated).unwrap();
        let previous = std::env::var_os("STAR_CONFIG_DIR");
        std::env::set_var("STAR_CONFIG_DIR", &isolated);

        assert!(project_source_allowed(temp.path(), false, true));
        assert!(project_source_allowed(temp.path(), true, false));

        match previous {
            Some(value) => std::env::set_var("STAR_CONFIG_DIR", value),
            None => std::env::remove_var("STAR_CONFIG_DIR"),
        }
    }

    /// 项目级来源默认拒绝；只有工作区被明确信任后才放行。
    #[test]
    fn project_sources_are_denied_by_default_and_allowed_once_trusted() {
        let temp = tempfile::tempdir().expect("创建临时目录失败");
        let project = temp.path().join("project");
        let isolated = temp.path().join("config");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&isolated).unwrap();
        let previous = std::env::var_os("STAR_CONFIG_DIR");
        std::env::set_var("STAR_CONFIG_DIR", &isolated);

        assert!(
            !project_source_allowed(&project, false, false),
            "未设置信任配置时项目级来源必须拒绝"
        );
        mark_dir_trusted_for_test(&project);
        assert!(
            project_source_allowed(&project, false, false),
            "工作区被信任后项目级来源应放行"
        );
        // 未受信的兄弟目录仍然拒绝
        let sibling = temp.path().join("sibling");
        std::fs::create_dir_all(&sibling).unwrap();
        assert!(!project_source_allowed(&sibling, false, false));

        match previous {
            Some(value) => std::env::set_var("STAR_CONFIG_DIR", value),
            None => std::env::remove_var("STAR_CONFIG_DIR"),
        }
    }

    #[test]
    fn persisted_roots_and_lookup_paths_share_a_normalized_identity() {
        let temp = tempfile::tempdir().expect("创建临时目录失败");
        let trusted_folders = TrustedFolders::new_for_test(temp.path().join("trusted.json"))
            .expect("创建隔离 trust 配置失败");
        let stored_root = temp.path().join("workspace/nested/..");
        let location = temp.path().join("workspace/src/../src/file.rs");

        trusted_folders
            .set_trust_level(&stored_root, TrustLevel::TrustFolder)
            .expect("保存 trust 配置失败");

        assert_eq!(trusted_folders.is_path_trusted(&location), Some(true));
        let expected_root =
            crate::core::utils::paths::normalize_path(&temp.path().join("workspace"));
        assert!(trusted_folders
            .config_for_test()
            .config
            .contains_key(expected_root.to_string_lossy().as_ref()));
    }

    #[test]
    fn failed_save_does_not_grant_in_memory_trust() {
        let temp = tempfile::tempdir().expect("创建临时目录失败");
        let blocked_parent = temp.path().join("not-a-directory");
        std::fs::write(&blocked_parent, "file").expect("创建阻塞文件失败");
        let trusted_folders = TrustedFolders::new_for_test(blocked_parent.join("trusted.json"))
            .expect("创建隔离 trust 配置失败");
        let target = temp.path().join("workspace/file.rs");

        assert!(trusted_folders
            .set_trust_level(&temp.path().join("workspace"), TrustLevel::TrustFolder)
            .is_err());
        assert_ne!(trusted_folders.is_path_trusted(&target), Some(true));
        assert!(trusted_folders.config_for_test().config.is_empty());
    }
}

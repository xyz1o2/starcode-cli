/// 安全存储系统
///
/// 提供安全的凭证存储功能
pub mod fallback;
pub mod keychain;
pub mod plaintext;
pub mod types;

pub use fallback::FallbackStorage;
pub use keychain::KeychainStorage;
pub use plaintext::PlainTextStorage;
pub use types::{SecureStorage, StorageEntry, StorageError};

use serde::{Deserialize, Serialize};

/// 存储后端类型
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum StorageBackend {
    /// 系统钥匙串
    Keychain,
    /// 纯文本文件
    PlainText,
    /// 自动选择
    Auto,
}

/// 安全存储配置
#[derive(Debug, Clone)]
pub struct SecureStorageConfig {
    /// 存储后端
    pub backend: StorageBackend,
    /// 存储路径（用于PlainText后端）
    pub storage_path: Option<String>,
    /// 是否启用加密（加密尚未实现，仅作占位；`true` 时仍回退到明文，并写入 agent 日志）
    pub encryption_enabled: bool,
    /// 加密密钥（加密尚未实现，仅作占位）
    pub encryption_key: Option<String>,
}

impl Default for SecureStorageConfig {
    fn default() -> Self {
        Self {
            backend: StorageBackend::Auto,
            storage_path: None,
            encryption_enabled: false,
            encryption_key: None,
        }
    }
}

impl SecureStorageConfig {
    /// 从环境变量加载配置
    pub fn from_env() -> Self {
        let backend = std::env::var("STAR_SECURE_STORAGE_BACKEND")
            .ok()
            .map(|v| match v.to_lowercase().as_str() {
                "keychain" => StorageBackend::Keychain,
                "plaintext" => StorageBackend::PlainText,
                _ => StorageBackend::Auto,
            })
            .unwrap_or(StorageBackend::Auto);

        let storage_path = std::env::var("STAR_SECURE_STORAGE_PATH").ok();

        let encryption_enabled = std::env::var("STAR_SECURE_STORAGE_ENCRYPTION")
            .ok()
            .map(|v| v.to_lowercase() == "true" || v == "1")
            .unwrap_or(false);

        let encryption_key = std::env::var("STAR_SECURE_STORAGE_KEY").ok();

        Self {
            backend,
            storage_path,
            encryption_enabled,
            encryption_key,
        }
    }
}

/// 安全存储管理器
pub struct SecureStorageManager {
    /// 存储后端
    storage: Box<dyn SecureStorage>,
    /// 实际使用的后端（`Keychain` 或 `PlainText`），用于 `backend_type()` 返回真实值
    actual_backend: StorageBackend,
}

impl SecureStorageManager {
    /// 创建新的安全存储管理器
    pub fn new(config: SecureStorageConfig) -> Self {
        // 加密尚未实现：`encryption_enabled=true` 不能静默当明文用，
        // 记录一条 agent 日志提示调用方回退到了明文存储。
        if config.encryption_enabled {
            crate::utils::logging::append_agent_log_line(
                "[SecureStorage] encryption not implemented, falling back to plaintext",
            );
        }

        let (storage, actual_backend): (Box<dyn SecureStorage>, StorageBackend) =
            match config.backend {
                StorageBackend::Keychain => {
                    (Box::new(KeychainStorage::new()), StorageBackend::Keychain)
                }
                StorageBackend::PlainText => {
                    let path = config.storage_path.clone().unwrap_or_else(|| {
                        crate::core::config::storage::Storage::global_star_dir()
                            .join("secure_storage.json")
                            .to_string_lossy()
                            .into_owned()
                    });
                    (
                        Box::new(PlainTextStorage::new(&path)),
                        StorageBackend::PlainText,
                    )
                }
                StorageBackend::Auto => {
                    // 尝试使用钥匙串，失败则回退到纯文本
                    let keychain = KeychainStorage::new();
                    if keychain.is_available() {
                        (Box::new(keychain), StorageBackend::Keychain)
                    } else {
                        let path = config.storage_path.clone().unwrap_or_else(|| {
                            crate::core::config::storage::Storage::global_star_dir()
                                .join("secure_storage.json")
                                .to_string_lossy()
                                .into_owned()
                        });
                        (
                            Box::new(PlainTextStorage::new(&path)),
                            StorageBackend::PlainText,
                        )
                    }
                }
            };

        Self {
            storage,
            actual_backend,
        }
    }

    /// 从环境变量创建
    pub fn from_env() -> Self {
        Self::new(SecureStorageConfig::from_env())
    }

    /// 存储凭证
    pub fn store(&self, key: &str, value: &str) -> Result<(), StorageError> {
        self.storage.store(key, value)
    }

    /// 获取凭证
    pub fn get(&self, key: &str) -> Result<Option<String>, StorageError> {
        self.storage.get(key)
    }

    /// 删除凭证
    pub fn delete(&self, key: &str) -> Result<(), StorageError> {
        self.storage.delete(key)
    }

    /// 列出所有凭证
    pub fn list(&self) -> Result<Vec<String>, StorageError> {
        self.storage.list()
    }

    /// 检查凭证是否存在
    pub fn exists(&self, key: &str) -> Result<bool, StorageError> {
        self.storage.exists(key)
    }

    /// 获取存储后端类型
    ///
    /// 返回实际使用的后端（`Keychain` 或 `PlainText`），而不是配置里的 `Auto`。
    pub fn backend_type(&self) -> StorageBackend {
        self.actual_backend.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_type_reports_plaintext_when_configured_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secure_storage.json");
        let mgr = SecureStorageManager::new(SecureStorageConfig {
            backend: StorageBackend::PlainText,
            storage_path: Some(path.to_string_lossy().into_owned()),
            encryption_enabled: false,
            encryption_key: None,
        });
        assert_eq!(mgr.backend_type(), StorageBackend::PlainText);
    }

    #[test]
    fn backend_type_reports_auto_resolved_backend() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secure_storage.json");
        let mgr = SecureStorageManager::new(SecureStorageConfig {
            backend: StorageBackend::Auto,
            storage_path: Some(path.to_string_lossy().into_owned()),
            encryption_enabled: false,
            encryption_key: None,
        });
        let expected = if KeychainStorage::new().is_available() {
            StorageBackend::Keychain
        } else {
            StorageBackend::PlainText
        };
        assert_eq!(mgr.backend_type(), expected);
        #[cfg(not(target_os = "macos"))]
        assert_eq!(mgr.backend_type(), StorageBackend::PlainText);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn backend_type_reports_keychain_on_macos_when_available() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secure_storage.json");
        let mgr = SecureStorageManager::new(SecureStorageConfig {
            backend: StorageBackend::Auto,
            storage_path: Some(path.to_string_lossy().into_owned()),
            encryption_enabled: false,
            encryption_key: None,
        });
        if KeychainStorage::new().is_available() {
            assert_eq!(mgr.backend_type(), StorageBackend::Keychain);
        } else {
            assert_eq!(mgr.backend_type(), StorageBackend::PlainText);
        }
    }

    #[test]
    fn encryption_enabled_does_not_panic_and_reports_actual_backend() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secure_storage.json");
        let mgr = SecureStorageManager::new(SecureStorageConfig {
            backend: StorageBackend::PlainText,
            storage_path: Some(path.to_string_lossy().into_owned()),
            encryption_enabled: true,
            encryption_key: Some("test-key".to_string()),
        });
        assert_eq!(mgr.backend_type(), StorageBackend::PlainText);
        // 回退明文的行为保持不变：可以正常读写
        mgr.store("k", "v").unwrap();
        assert_eq!(mgr.get("k").unwrap().as_deref(), Some("v"));
    }
}

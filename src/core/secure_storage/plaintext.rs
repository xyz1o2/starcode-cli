/// 纯文本存储
///
/// 写入时在 Unix 上把文件权限收紧到 0600（仅属主可读写），避免同机其他
/// 用户读取凭据；Windows 保持普通文件写入行为。
use super::types::{SecureStorage, StorageEntry, StorageError};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 解析存储路径中的 `~` 前缀。
///
/// 规则：
/// - 单独的 `"~"` 解析为 `home`；
/// - `"~/..."` 或 `"~\\..."` 解析为 `home.join(剩余部分)`；
/// - 其他以 `~` 开头的字符串（如 `"~中"`、`"~user/x"`）按字面量路径处理，
///   不做 home 展开，也绝不会因字节切片越界而 panic。
pub(crate) fn resolve_storage_path(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// 纯文本存储
pub struct PlainTextStorage {
    /// 存储路径
    storage_path: PathBuf,
}

impl PlainTextStorage {
    /// 创建新的纯文本存储
    pub fn new(storage_path: &str) -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let path = resolve_storage_path(storage_path, &home);

        Self { storage_path: path }
    }

    /// 加载存储
    fn load_storage(&self) -> Result<HashMap<String, StorageEntry>, StorageError> {
        if !self.storage_path.exists() {
            return Ok(HashMap::new());
        }

        let content = std::fs::read_to_string(&self.storage_path)
            .map_err(|e| StorageError::IoError(e.to_string()))?;

        serde_json::from_str(&content).map_err(|e| StorageError::SerializationError(e.to_string()))
    }

    /// 保存存储
    fn save_storage(&self, storage: &HashMap<String, StorageEntry>) -> Result<(), StorageError> {
        // 确保目录存在
        if let Some(parent) = self.storage_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| StorageError::IoError(e.to_string()))?;
        }

        let content = serde_json::to_string_pretty(storage)
            .map_err(|e| StorageError::SerializationError(e.to_string()))?;

        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

            // 新建文件由 mode 保证 0600；已存在的旧文件 mode 不生效，
            // 写入后再通过句柄 set_permissions 收紧，避免落盘瞬间可被他人读取。
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&self.storage_path)
                .map_err(|e| StorageError::IoError(e.to_string()))?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|e| StorageError::IoError(e.to_string()))?;
            file.write_all(content.as_bytes())
                .map_err(|e| StorageError::IoError(e.to_string()))?;
        }

        #[cfg(not(unix))]
        {
            std::fs::write(&self.storage_path, content)
                .map_err(|e| StorageError::IoError(e.to_string()))?;
        }

        Ok(())
    }
}

impl SecureStorage for PlainTextStorage {
    fn store(&self, key: &str, value: &str) -> Result<(), StorageError> {
        let mut storage = self.load_storage()?;
        let now = chrono::Utc::now().timestamp();

        let entry = StorageEntry {
            key: key.to_string(),
            value: value.to_string(),
            created_at: now,
            updated_at: now,
            metadata: HashMap::new(),
        };

        storage.insert(key.to_string(), entry);
        self.save_storage(&storage)
    }

    fn get(&self, key: &str) -> Result<Option<String>, StorageError> {
        let storage = self.load_storage()?;
        Ok(storage.get(key).map(|entry| entry.value.clone()))
    }

    fn delete(&self, key: &str) -> Result<(), StorageError> {
        let mut storage = self.load_storage()?;
        storage.remove(key);
        self.save_storage(&storage)
    }

    fn list(&self) -> Result<Vec<String>, StorageError> {
        let storage = self.load_storage()?;
        Ok(storage.keys().cloned().collect())
    }

    fn exists(&self, key: &str) -> Result<bool, StorageError> {
        let storage = self.load_storage()?;
        Ok(storage.contains_key(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_storage_path_handles_tilde_forms() {
        let home = Path::new("/home/tester");
        assert_eq!(resolve_storage_path("~", home), home.to_path_buf());
        assert_eq!(
            resolve_storage_path("~/.star/x.json", home),
            home.join(".star/x.json")
        );
        assert_eq!(
            resolve_storage_path("~\\secure_storage.json", home),
            home.join("secure_storage.json")
        );
        // `~/` 后为空同样落到 home 本身
        assert_eq!(resolve_storage_path("~/", home), home.to_path_buf());
        // 非分隔符跟随的 `~...` 按字面量路径处理，不得 panic
        assert_eq!(resolve_storage_path("~中", home), PathBuf::from("~中"));
        assert_eq!(
            resolve_storage_path("~user/x.json", home),
            PathBuf::from("~user/x.json")
        );
        // 绝对路径原样返回
        assert_eq!(
            resolve_storage_path("/abs/path", home),
            PathBuf::from("/abs/path")
        );
    }

    #[test]
    fn plaintext_new_does_not_panic_on_short_or_multibyte_tilde_paths() {
        let _ = PlainTextStorage::new("~");
        let _ = PlainTextStorage::new("~中");
        let _ = PlainTextStorage::new("~/.star/secure_storage.json");
    }

    #[cfg(unix)]
    #[test]
    fn plaintext_store_writes_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secure_storage.json");
        let storage = PlainTextStorage::new(path.to_string_lossy().as_ref());
        storage.store("api_key", "secret-value").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(
            storage.get("api_key").unwrap().as_deref(),
            Some("secret-value")
        );
    }

    #[cfg(unix)]
    #[test]
    fn plaintext_store_tightens_existing_loose_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secure_storage.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let storage = PlainTextStorage::new(path.to_string_lossy().as_ref());
        storage.store("api_key", "secret-value").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

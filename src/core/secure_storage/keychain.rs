/// 钥匙串存储
///
use super::types::{SecureStorage, StorageError};

/// `errSecItemNotFound` 的 OSStatus 值。
///
/// `security` 用它表示"钥匙串里没有这一条"。
#[cfg(any(target_os = "macos", test))]
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

#[cfg(any(target_os = "macos", test))]
fn interpret_native_get(result: Result<Vec<u8>, i32>) -> Result<Option<String>, StorageError> {
    match result {
        Ok(value) => String::from_utf8(value).map(Some).map_err(|_| {
            StorageError::KeychainError("Keychain value is not valid UTF-8".to_string())
        }),
        Err(ERR_SEC_ITEM_NOT_FOUND) => Ok(None),
        Err(code) => Err(StorageError::KeychainError(format!(
            "Keychain get failed (OSStatus {code})"
        ))),
    }
}

#[cfg(any(target_os = "macos", test))]
fn interpret_native_delete(result: Result<(), i32>) -> Result<(), StorageError> {
    match result {
        Ok(()) => Ok(()),
        Err(ERR_SEC_ITEM_NOT_FOUND) => Err(StorageError::NotFound),
        Err(code) => Err(StorageError::KeychainError(format!(
            "Keychain delete failed (OSStatus {code})"
        ))),
    }
}

/// 钥匙串存储
pub struct KeychainStorage {
    /// 服务名称（macOS 原生 API 使用；其他平台构造后不读）
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    service_name: String,
}

impl KeychainStorage {
    /// 创建新的钥匙串存储
    pub fn new() -> Self {
        let service_name = if crate::core::config::storage::Storage::has_custom_global_root() {
            let root = crate::core::config::storage::Storage::global_star_dir();
            format!(
                "starcode-{}",
                crate::core::utils::paths::sha256_hex(root.to_string_lossy().as_bytes())
            )
        } else {
            "starcode".to_string()
        };
        Self { service_name }
    }
}

impl SecureStorage for KeychainStorage {
    fn store(&self, key: &str, value: &str) -> Result<(), StorageError> {
        #[cfg(target_os = "macos")]
        {
            // 与查询/删除保持相同 service/account；库在条目存在时原位更新。
            security_framework::passwords::set_generic_password(
                &self.service_name,
                key,
                value.as_bytes(),
            )
            .map_err(|error| {
                StorageError::KeychainError(format!(
                    "Keychain store failed (OSStatus {})",
                    error.code()
                ))
            })
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = (key, value);
            Err(StorageError::Unsupported)
        }
    }

    fn get(&self, key: &str) -> Result<Option<String>, StorageError> {
        #[cfg(target_os = "macos")]
        {
            interpret_native_get(
                security_framework::passwords::get_generic_password(&self.service_name, key)
                    .map_err(|error| error.code()),
            )
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = key;
            Err(StorageError::Unsupported)
        }
    }

    fn delete(&self, key: &str) -> Result<(), StorageError> {
        #[cfg(target_os = "macos")]
        {
            interpret_native_delete(
                security_framework::passwords::delete_generic_password(&self.service_name, key)
                    .map_err(|error| error.code()),
            )
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = key;
            Err(StorageError::Unsupported)
        }
    }

    fn list(&self) -> Result<Vec<String>, StorageError> {
        // 列出所有凭证比较复杂，这里返回空列表
        Ok(Vec::new())
    }

    fn exists(&self, key: &str) -> Result<bool, StorageError> {
        let result = self.get(key)?;
        Ok(result.is_some())
    }

    fn is_available(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            // 检查security命令是否可用
            std::process::Command::new("security")
                .arg("--version")
                .output()
                .is_ok()
        }

        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 新增或更新秘密不得退回子进程参数，纯源码门可在非 macOS 平台运行。
    #[test]
    fn keychain_store_uses_the_native_api_without_a_subprocess() {
        let source = include_str!("keychain.rs");
        let implementation = source.split("#[cfg(test)]").next().unwrap();
        let store = implementation
            .split("fn store(")
            .nth(1)
            .unwrap()
            .split("fn get(")
            .next()
            .unwrap();
        assert!(store.contains("security_framework::passwords::set_generic_password"));
        assert!(!store.contains("std::process::Command"));
        assert!(!store.contains("add-generic-password"));
        let read_delete = implementation
            .split("fn get(")
            .nth(1)
            .unwrap()
            .split("fn list(")
            .next()
            .unwrap();
        assert!(read_delete.contains("security_framework::passwords::get_generic_password"));
        assert!(read_delete.contains("security_framework::passwords::delete_generic_password"));
        assert!(!read_delete.contains("std::process::Command"));
    }

    /// 仅由隔离 CI 脚本显式运行，未提供临时钥匙串时直接失败。
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "run scripts/test-keychain-macos.sh on a disposable GitHub-hosted macOS runner"]
    fn native_store_updates_and_remains_readable_by_existing_commands() {
        let keychain = std::env::var("STARCODE_TEST_KEYCHAIN")
            .expect("a disposable test keychain is required");
        assert_eq!(
            std::env::var("RUNNER_ENVIRONMENT").as_deref(),
            Ok("github-hosted")
        );
        let default = std::process::Command::new("security")
            .args(["default-keychain", "-d", "user"])
            .output()
            .expect("read default keychain");
        assert!(default.status.success());
        assert_eq!(
            String::from_utf8_lossy(&default.stdout)
                .trim()
                .trim_matches('"'),
            keychain
        );
        let search = std::process::Command::new("security")
            .args(["list-keychains", "-d", "user"])
            .output()
            .expect("read keychain search list");
        assert!(search.status.success());
        let search = String::from_utf8_lossy(&search.stdout);
        let paths: Vec<_> = search
            .lines()
            .map(|line| line.trim().trim_matches('"'))
            .collect();
        assert_eq!(
            paths,
            vec![keychain.as_str()],
            "only the disposable keychain may be searched"
        );
        let storage = KeychainStorage::new();
        let account = format!("starcode-native-store-test-{}", uuid::Uuid::new_v4());
        // 外层脚本始终删除整个临时库，panic 路径也不访问用户钥匙串。
        storage.store(&account, "local test value").unwrap();
        assert_eq!(
            storage.get(&account).unwrap().as_deref(),
            Some("local test value")
        );
        storage.store(&account, "updated local test value").unwrap();
        assert_eq!(
            storage.get(&account).unwrap().as_deref(),
            Some("updated local test value")
        );
        storage.delete(&account).unwrap();
        assert!(storage.get(&account).unwrap().is_none());
        assert!(matches!(
            storage.delete(&account),
            Err(StorageError::NotFound)
        ));

        // 旧版 security 写入的条目明确授权当前测试程序和 security 读取。
        // 参数里的值为公开测试夹具，不是用户秘密。
        let executable = std::env::current_exe().unwrap();
        let legacy = std::process::Command::new("security")
            .args([
                "add-generic-password",
                "-s",
                &storage.service_name,
                "-a",
                &account,
                "-w",
                "public legacy fixture",
                "-T",
                "/usr/bin/security",
                "-T",
            ])
            .arg(&executable)
            .arg(&keychain)
            .output()
            .unwrap();
        assert!(
            legacy.status.success(),
            "{}",
            String::from_utf8_lossy(&legacy.stderr)
        );
        storage
            .store(&account, "native updated legacy fixture")
            .unwrap();
        assert_eq!(
            storage.get(&account).unwrap().as_deref(),
            Some("native updated legacy fixture")
        );
        storage.delete(&account).unwrap();

        // 锁定临时库并禁止本进程弹窗，验证真实系统拒绝不会被吞成成功。
        storage.store(&account, "public locked fixture").unwrap();
        let interaction =
            security_framework::os::macos::keychain::SecKeychain::disable_user_interaction()
                .unwrap();
        let locked = std::process::Command::new("security")
            .arg("lock-keychain")
            .arg(&keychain)
            .output()
            .unwrap();
        assert!(locked.status.success());
        let failure = storage
            .store(&account, "must not be stored")
            .expect_err("locked keychain must reject writes");
        assert!(reason(&failure).contains("OSStatus"));
        let failure = storage
            .get(&account)
            .expect_err("locked item must not look missing");
        assert!(reason(&failure).contains("OSStatus"));
        let failure = storage
            .delete(&account)
            .expect_err("locked item deletion must report the system error");
        assert!(reason(&failure).contains("OSStatus"));
        // 清理不走用户钥匙串；外层脚本删除整个临时库。
        drop(interaction);
    }

    #[test]
    fn native_results_preserve_values_and_distinguish_errors() {
        let value = "  value with whitespace\n";
        assert_eq!(
            interpret_native_get(Ok(value.as_bytes().to_vec()))
                .unwrap()
                .as_deref(),
            Some(value)
        );
        assert!(interpret_native_get(Err(ERR_SEC_ITEM_NOT_FOUND))
            .unwrap()
            .is_none());
        assert!(matches!(
            interpret_native_delete(Err(ERR_SEC_ITEM_NOT_FOUND)),
            Err(StorageError::NotFound)
        ));
        for code in [-25293, -25308, -25291] {
            assert!(
                reason(&interpret_native_get(Err(code)).unwrap_err()).contains(&code.to_string())
            );
            assert!(reason(&interpret_native_delete(Err(code)).unwrap_err())
                .contains(&code.to_string()));
        }
        assert!(interpret_native_get(Ok(vec![0xff])).is_err());
        assert!(interpret_native_delete(Ok(())).is_ok());
    }

    /// 取出 `KeychainError` 里的原因文本。
    fn reason(err: &StorageError) -> String {
        match err {
            StorageError::KeychainError(msg) => msg.clone(),
            other => panic!("期望 KeychainError，实际是 {other:?}"),
        }
    }
}

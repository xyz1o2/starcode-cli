//! `disableAllHooks` / `allowManagedHooksOnly` 的显式安全策略。
//!
//! 与 `agent::hooks::hooks_maybe_enabled_for_event` 的短路优化分开：后者只判断
//! 「该事件有没有启用的 hook」，读不到配置时仍 fail-open 放行到真实执行路径；
//! 这里负责在真实执行路径上做门控，并在配置不可读/不可解析时对受保护动作
//! 明确 fail-closed，同时给出带文件与原因的诊断。
//!
//! 作用域与优先级沿用现有 settings 读取顺序（低 → 高）：
//! global（`STAR_CONFIG_DIR`/`~/.star`）→ 项目 `.star/settings.json` →
//! 项目 `.star/settings.local.json` → 显式 managed 文件
//! （`STAR_HOOKS_MANAGED_SETTINGS_FILE`）。只有 managed 文件里的 hook 属于
//! managed 来源；`.star/hooks.json`、plugin、子代理/技能定义里的 hook 都算
//! 非 managed。
//!
//! 语义对齐 Claude Code：
//! - managed 层 `disableAllHooks: true` 关闭全部 hook；
//! - managed 层 `allowManagedHooksOnly: true` 只允许 managed 来源的 hook；
//! - 非 managed 层 `disableAllHooks: true` 不能关闭 managed hook，效果是只
//!   保留 managed 来源（等价于 managed-only）；若没有 managed hook 则全部停用；
//! - 非 managed 层的 `allowManagedHooksOnly` 不生效（该键只认 managed 层），
//!   以免项目配置反向收紧/放宽用户 hook；
//! - scalar 按层覆盖：更高层的显式布尔值覆盖低层，managed 显式值最高；
//! - 任一支持的设置文件不可读、根不是对象、JSON 无法解析，或门禁键不是
//!   布尔值 / null，都返回错误，由调用方对受保护动作 fail-closed。

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::store::{ManagedHook, SettingsSource};

/// 测试隔离全局/项目设置与显式 managed 设置的进程环境锁。
/// 仅供 `#[cfg(test)]`：串行 lib 测试下保证同一时刻只有一组临时值生效。
#[cfg(test)]
pub struct HooksEnvGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

#[cfg(test)]
impl HooksEnvGuard {
    pub fn install() -> Self {
        let keys = ["STAR_CONFIG_DIR", "STAR_HOOKS_MANAGED_SETTINGS_FILE"];
        let saved = keys
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        Self { saved }
    }
}

#[cfg(test)]
impl Drop for HooksEnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            if let Some(value) = value {
                std::env::set_var(key, value);
            } else {
                std::env::remove_var(key);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HooksGateDecision {
    /// 未配置门禁且配置可读：保持既有 hook 执行行为。
    Unrestricted,
    /// managed 层的 `disableAllHooks: true`：所有 hook 均不得执行。
    DisableAll,
    /// managed 层 `allowManagedHooksOnly: true` 或非 managed 层
    /// `disableAllHooks: true`：只允许 managed 来源的 hook。
    ManagedOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HooksGateError {
    /// 设置文件存在但无法读取（权限、IO 错误、目录等）。
    Unreadable { path: PathBuf, detail: String },
    /// 设置文件存在但 JSON 无法解析，或根不是对象。
    Malformed { path: PathBuf, detail: String },
    /// 门禁键的值不是布尔值（null 视为未设置）。
    InvalidValue {
        path: PathBuf,
        key: String,
        detail: String,
    },
}

impl HooksGateError {
    /// 用户可见诊断：点明文件、键和原因，并说明这是 fail-closed。
    pub fn diagnostic(&self) -> String {
        match self {
            Self::Unreadable { path, detail } => format!(
                "Hooks gate configuration is fail-closed: cannot read {}: {detail}",
                path.display()
            ),
            Self::Malformed { path, detail } => format!(
                "Hooks gate configuration is fail-closed: invalid settings JSON in {}: {detail}",
                path.display()
            ),
            Self::InvalidValue { path, key, detail } => format!(
                "Hooks gate configuration is fail-closed: invalid `{key}` in {}: {detail}",
                path.display()
            ),
        }
    }
}

/// 按 `settings_files` 的顺序读取并解析一个设置文件；不存在返回 `Ok(None)`。
fn read_settings_file(path: &Path) -> Result<Option<Value>, HooksGateError> {
    match std::fs::metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(HooksGateError::Unreadable {
                path: path.to_path_buf(),
                detail: error.to_string(),
            })
        }
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(HooksGateError::Unreadable {
                path: path.to_path_buf(),
                detail: error.to_string(),
            })
        }
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    let root = crate::core::config::json_with_comments::parse_json_with_comments::<Value>(&text)
        .map_err(|error| HooksGateError::Malformed {
            path: path.to_path_buf(),
            detail: error.to_string(),
        })?;
    if !root.is_object() {
        return Err(HooksGateError::Malformed {
            path: path.to_path_buf(),
            detail: "settings root must be a JSON object".to_string(),
        });
    }
    Ok(Some(root))
}

fn parse_bool_key(root: &Value, path: &Path, key: &str) -> Result<Option<bool>, HooksGateError> {
    match root.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(other) => Err(HooksGateError::InvalidValue {
            path: path.to_path_buf(),
            key: key.to_string(),
            detail: format!("expected boolean, got `{other}`"),
        }),
    }
}

/// 解析生效的门禁决策。
///
/// `disableAllHooks` 在所有层按 scalar 覆盖（低 → 高，managed 显式值最高）；
/// `allowManagedHooksOnly` 只认 managed 文件。任一受支持设置文件坏掉时整体
/// 返回 `Err`，避免在不知道门禁值的情况下继续执行 hook。
pub fn resolve_hooks_gate(cwd: &Path) -> Result<HooksGateDecision, HooksGateError> {
    let managed_path = super::settings_hooks::managed_settings_path();
    let mut merged_disable_all: Option<bool> = None;
    let mut managed_disable_all: Option<bool> = None;
    let mut managed_allow_only: Option<bool> = None;

    for path in super::settings_hooks::settings_files(cwd) {
        let Some(root) = read_settings_file(&path)? else {
            continue;
        };
        let is_managed = managed_path.as_deref() == Some(path.as_path());
        if let Some(value) = parse_bool_key(&root, &path, "disableAllHooks")? {
            merged_disable_all = Some(value);
            if is_managed {
                managed_disable_all = Some(value);
            }
        }
        // 键的类型始终校验：非 managed 层的非法值同样属于坏门禁配置，fail-closed。
        let allow_only = parse_bool_key(&root, &path, "allowManagedHooksOnly")?;
        if is_managed {
            managed_allow_only = allow_only;
        }
    }

    if managed_disable_all == Some(true) {
        return Ok(HooksGateDecision::DisableAll);
    }
    if managed_allow_only == Some(true) {
        return Ok(HooksGateDecision::ManagedOnly);
    }
    if merged_disable_all == Some(true) {
        // 非 managed 层的 disableAllHooks 不能关闭 managed hook，只能收紧到
        // managed-only；没有 managed hook 时自然是一条也不跑。
        return Ok(HooksGateDecision::ManagedOnly);
    }
    Ok(HooksGateDecision::Unrestricted)
}

/// 策略对具体 hook 的判定。只有加载时明确标记为 managed 设置文件来源的 hook
/// 才受 managed-only 放行；其余来源（hooks.json、plugin、定义级 hook）都不算。
pub fn hook_allowed(decision: HooksGateDecision, hook: &ManagedHook) -> bool {
    match decision {
        HooksGateDecision::Unrestricted => true,
        HooksGateDecision::DisableAll => false,
        HooksGateDecision::ManagedOnly => hook.source_kind == Some(SettingsSource::Managed),
    }
}

/// 把门禁应用到一组已加载的 hook；返回被拒绝的条数。
pub fn apply_hooks_gate(hooks: &mut Vec<ManagedHook>, decision: HooksGateDecision) -> usize {
    let before = hooks.len();
    hooks.retain(|hook| hook_allowed(decision, hook));
    before - hooks.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_diagnostics_name_the_file_and_reason() {
        let error = HooksGateError::Malformed {
            path: PathBuf::from(r"tmp\settings.json"),
            detail: "expected value".to_string(),
        };
        assert!(error.diagnostic().contains("fail-closed"));
        assert!(error.diagnostic().contains("tmp\\settings.json"));
        assert!(error.diagnostic().contains("expected value"));
    }

    #[test]
    fn missing_and_empty_settings_are_unrestricted() {
        let _env = HooksEnvGuard::install();
        let project = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        std::env::set_var("STAR_CONFIG_DIR", global.path());
        std::env::remove_var("STAR_HOOKS_MANAGED_SETTINGS_FILE");
        std::fs::create_dir_all(project.path().join(".star")).unwrap();
        std::fs::write(project.path().join(".star/settings.json"), "   \n").unwrap();
        assert_eq!(
            resolve_hooks_gate(project.path()).unwrap(),
            HooksGateDecision::Unrestricted
        );
    }
}

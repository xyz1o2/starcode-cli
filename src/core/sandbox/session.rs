//! 会话级沙箱开关。UI 与工具共享同一句柄；每次启动冻结状态，失败不降级。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Clone, Debug, Default)]
pub struct SessionSandbox(Arc<AtomicBool>);

impl SessionSandbox {
    /// 仅支持已经实现的固定原生策略；不静默忽略自定义安全规则。
    pub fn from_settings(
        settings: Option<&crate::core::config::settings_manager::SandboxSettings>,
    ) -> Result<Self, super::SandboxError> {
        let session = Self::default();
        if let Some(settings) = settings.filter(|settings| settings.enabled) {
            let mode_supported = settings.mode.as_deref().is_none_or(|mode| {
                mode == "native"
                    || (cfg!(target_os = "linux") && mode == "bubblewrap")
                    || (cfg!(target_os = "macos") && mode == "seatbelt")
            });
            if !mode_supported
                || settings.network.is_some()
                || settings.filesystem.is_some()
                || settings.auto_allow_bash_if_sandboxed.is_some()
                || settings.opensandbox.is_some()
            {
                return Err(super::SandboxError::ConfigError(crate::core::i18n::t1(
                    "sandbox.legacy_unsupported",
                )));
            }
            session.require_enabled();
        }
        Ok(session)
    }

    pub fn enabled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// 启用只接受当前宿主 shell 的原生隔离，不把 WSL 可用当作 PowerShell 隔离。
    pub fn set_enabled(&self, enabled: bool) -> Result<(), super::SandboxError> {
        if enabled && !super::SandboxManager::native_available() {
            return Err(super::SandboxError::NotAvailable(crate::core::i18n::t1(
                "sandbox.unavailable",
            )));
        }
        self.0.store(enabled, Ordering::Release);
        Ok(())
    }

    /// 启动配置先保留请求；依赖缺失时执行端拒绝，不静默忽略启用要求。
    pub(crate) fn require_enabled(&self) {
        self.0.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_state_and_sessions_do_not() {
        let session = SessionSandbox::default();
        let clone = session.clone();
        session.require_enabled();
        assert!(clone.enabled());
        assert!(!SessionSandbox::default().enabled());
        clone.set_enabled(false).expect("disable");
        assert!(!session.enabled());
    }

    #[test]
    fn startup_settings_do_not_silently_ignore_custom_security_rules() {
        use crate::core::config::settings_manager::{SandboxNetworkSettings, SandboxSettings};
        let settings = SandboxSettings {
            enabled: true,
            ..Default::default()
        };
        assert!(SessionSandbox::from_settings(Some(&settings))
            .expect("native request")
            .enabled());
        let settings = SandboxSettings {
            network: Some(SandboxNetworkSettings::default()),
            ..settings
        };
        assert!(SessionSandbox::from_settings(Some(&settings)).is_err());
        assert!(!SessionSandbox::from_settings(None)
            .expect("default")
            .enabled());
    }

    #[cfg(windows)]
    #[test]
    fn wsl_does_not_enable_native_powershell_isolation() {
        let session = SessionSandbox::default();
        assert!(session.set_enabled(true).is_err());
        assert!(!session.enabled());
    }
}

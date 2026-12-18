use crate::types::StarUsage;

/// 缓存警告配置
#[derive(Debug, Clone)]
pub(crate) struct CacheWarningConfig {
    /// 是否启用缓存警告
    pub enabled: bool,
    /// 缓存创建token阈值（高于此值会警告）
    pub creation_token_threshold: u64,
}

impl Default for CacheWarningConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            creation_token_threshold: 10000,
        }
    }
}

impl CacheWarningConfig {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn from_env() -> Self {
        let enabled = std::env::var("STAR_CACHE_WARNING_ENABLED")
            .ok()
            .map(|v| v.to_lowercase() != "false" && v != "0")
            .unwrap_or(true);

        let creation_token_threshold = std::env::var("STAR_CACHE_CREATION_TOKEN_THRESHOLD")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10000);

        Self {
            enabled,
            creation_token_threshold,
        }
    }
}

/// 缓存警告信息
#[derive(Debug, Clone)]
pub(crate) struct CacheWarningInfo {
    /// 警告类型
    pub warning_type: CacheWarningType,
    /// 警告消息
    pub message: String,
}

/// 缓存警告类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CacheWarningType {
    /// 高创建成本
    HighCreationCost,
}

/// 缓存警告检测器
pub(crate) struct CacheWarningDetector {
    config: CacheWarningConfig,
}

impl CacheWarningDetector {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new() -> Self {
        let config = CacheWarningConfig::from_env();
        Self { config }
    }

    /// 仅在提供商明确上报缓存遥测时评估创建成本。缓存计数和提示 token 不共享可靠的分母，
    /// 因此不推导所谓“命中率”。
    pub(crate) fn warning_for_usage(&self, usage: &StarUsage) -> Option<CacheWarningInfo> {
        if !usage.cache_telemetry_reported {
            return None;
        }

        self.should_show_warning(usage.cache_creation_tokens as u64)
    }

    /// 检查是否需要显示缓存创建成本警告
    pub(crate) fn should_show_warning(&self, creation_tokens: u64) -> Option<CacheWarningInfo> {
        if !self.config.enabled || creation_tokens <= self.config.creation_token_threshold {
            return None;
        }

        Some(CacheWarningInfo {
            warning_type: CacheWarningType::HighCreationCost,
            message: format!(
                "High cache creation cost: {} tokens. This may impact performance on subsequent turns.",
                creation_tokens
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_warning_requires_reported_telemetry_and_never_warns_for_zeroes() {
        let detector = CacheWarningDetector {
            config: CacheWarningConfig::default(),
        };
        let base_usage = StarUsage {
            prompt_tokens: 1_000,
            completion_tokens: 100,
            total_tokens: 1_100,
            ..Default::default()
        };

        assert!(detector.warning_for_usage(&base_usage).is_none());
        assert!(detector
            .warning_for_usage(&StarUsage {
                cache_telemetry_reported: true,
                ..base_usage.clone()
            })
            .is_none());
    }

    #[test]
    fn cache_warning_respects_thresholds_and_enabled_flag() {
        let usage = StarUsage {
            prompt_tokens: 900,
            completion_tokens: 100,
            total_tokens: 1_000,
            cache_read_tokens: 100,
            cache_creation_tokens: 20_000,
            cache_telemetry_reported: true,
        };
        let detector = CacheWarningDetector {
            config: CacheWarningConfig {
                enabled: true,
                creation_token_threshold: 10_000,
            },
        };
        let warning = detector
            .warning_for_usage(&usage)
            .expect("high creation cost warning");
        assert_eq!(warning.warning_type, CacheWarningType::HighCreationCost);
        assert!(warning.message.contains("20,000") || warning.message.contains("20000"));

        let disabled = CacheWarningDetector {
            config: CacheWarningConfig {
                enabled: false,
                ..CacheWarningConfig::default()
            },
        };
        assert!(disabled.warning_for_usage(&usage).is_none());
    }
}

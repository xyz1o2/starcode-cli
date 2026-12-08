/// 模型回退配置
#[derive(Debug, Clone)]
pub struct ModelFallbackConfig {
    /// 是否启用模型回退
    pub enabled: bool,
    /// 回退模型列表
    pub fallback_models: Vec<String>,
    /// 回退基础URL列表
    pub fallback_base_urls: Vec<String>,
    /// 最大重试次数
    pub max_retries: usize,
}

impl Default for ModelFallbackConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            fallback_models: Vec::new(),
            fallback_base_urls: Vec::new(),
            max_retries: 2,
        }
    }
}

impl ModelFallbackConfig {
    pub fn from_env() -> Self {
        let enabled = std::env::var("STAR_MODEL_FALLBACK_ENABLED")
            .ok()
            .map(|v| v.to_lowercase() != "false" && v != "0")
            .unwrap_or(true);

        let mut fallback_models = Vec::new();
        if let Ok(model) = std::env::var("STAR_FALLBACK_MODEL") {
            fallback_models.push(model);
        }
        // 支持多个回退模型，用逗号分隔
        if let Ok(models) = std::env::var("STAR_FALLBACK_MODELS") {
            for model in models.split(',') {
                let trimmed = model.trim().to_string();
                if !trimmed.is_empty() && !fallback_models.contains(&trimmed) {
                    fallback_models.push(trimmed);
                }
            }
        }

        let mut fallback_base_urls = Vec::new();
        if let Ok(url) = std::env::var("STAR_FALLBACK_BASE_URL") {
            fallback_base_urls.push(url);
        }
        if let Ok(urls) = std::env::var("STAR_FALLBACK_BASE_URLS") {
            for url in urls.split(',') {
                let trimmed = url.trim().to_string();
                if !trimmed.is_empty() && !fallback_base_urls.contains(&trimmed) {
                    fallback_base_urls.push(trimmed);
                }
            }
        }

        let max_retries = std::env::var("STAR_MODEL_FALLBACK_MAX_RETRIES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2);

        Self {
            enabled,
            fallback_models,
            fallback_base_urls,
            max_retries,
        }
    }
}

/// 模型回退管理器
pub struct ModelFallbackManager {
    config: ModelFallbackConfig,
    /// 当前使用的模型索引
    current_model_index: usize,
    /// 当前使用的基础URL索引
    current_url_index: usize,
    /// 回退尝试次数
    retry_count: usize,
}

impl ModelFallbackManager {
    pub fn new() -> Self {
        Self::with_config(ModelFallbackConfig::from_env())
    }

    pub(crate) fn with_config(config: ModelFallbackConfig) -> Self {
        Self {
            config,
            current_model_index: 0,
            current_url_index: 0,
            retry_count: 0,
        }
    }

    /// 检查是否是可回退的错误
    ///
    /// # 为什么复用 `LlmErrorKind` 而不是自己再匹配一遍关键词
    ///
    /// 原来这里有一套自己的关键词表，而 `llm::error_kind` 里另有一套。两套口径
    /// 会不一致，最典型的后果是**裸状态码**：
    ///
    /// ```text
    /// "429 Too Many Requests"   → error_kind 认得（RateLimit），这里也认得
    /// "HTTP 429"                → error_kind 认得（RateLimit），这里**不认得**
    /// ```
    ///
    /// 后者是很多网关的标准文案（尤其是 nginx / 代理层转发的错误）。判成
    /// "不可回退"之后，回退路径会被整个跳过，agent 退化成固定 10 秒的冷却
    /// 重试 —— 那条路既不尊重服务端的 `Retry-After`，等待期间还**不可中断**
    /// （用户按了 ESC 仍在傻等）。
    ///
    /// `error_kind::mentions_status_code` 已经处理好了「状态码必须作为独立
    /// token 出现」这件事（避免把 `40130ms` 里的 401 当成认证失败），复用它
    /// 就不会引入新的一类误判。
    pub fn is_fallback_eligible_error(&self, error: &str) -> bool {
        use crate::llm::error_kind::LlmErrorKind;
        LlmErrorKind::classify(error).is_retryable()
    }

    /// 尝试回退到下一个模型
    pub fn try_fallback(&mut self, original_model: &str) -> FallbackDecision {
        if !self.config.enabled {
            return FallbackDecision::NoFallback {
                reason: "Fallback disabled".to_string(),
            };
        }

        if self.retry_count >= self.config.max_retries {
            return FallbackDecision::NoFallback {
                reason: format!(
                    "Max retries reached ({}/{})",
                    self.retry_count, self.config.max_retries
                ),
            };
        }

        // 尝试回退模型
        while self.current_model_index < self.config.fallback_models.len() {
            let fallback_model = self.config.fallback_models[self.current_model_index].trim();
            self.current_model_index += 1;
            if !fallback_model.is_empty() && fallback_model != original_model {
                self.retry_count += 1;

                crate::utils::logging::append_debug_log_line(&format!(
                    "[MODEL_FALLBACK] Switching from {} to {} (attempt {}/{})",
                    original_model, fallback_model, self.retry_count, self.config.max_retries
                ));

                return FallbackDecision::Fallback {
                    model: fallback_model.to_string(),
                    base_url: None,
                    reason: format!("Fallback to {}", fallback_model),
                };
            }
        }

        // 尝试回退基础URL
        while self.current_url_index < self.config.fallback_base_urls.len() {
            let fallback_url = self.config.fallback_base_urls[self.current_url_index].trim();
            self.current_url_index += 1;
            if fallback_url.is_empty() {
                continue;
            }
            self.retry_count += 1;

            crate::utils::logging::append_debug_log_line(&format!(
                "[MODEL_FALLBACK] Switching base URL to {} (attempt {}/{})",
                fallback_url, self.retry_count, self.config.max_retries
            ));

            return FallbackDecision::Fallback {
                model: original_model.to_string(),
                base_url: Some(fallback_url.to_string()),
                reason: format!("Fallback to URL {}", fallback_url),
            };
        }

        FallbackDecision::NoFallback {
            reason: "No more fallback options".to_string(),
        }
    }

    /// 重置回退状态
    pub fn reset(&mut self) {
        self.current_model_index = 0;
        self.current_url_index = 0;
        self.retry_count = 0;
    }

    /// 获取当前回退状态
    pub fn get_status(&self) -> FallbackStatus {
        FallbackStatus {
            enabled: self.config.enabled,
            retry_count: self.retry_count,
            max_retries: self.config.max_retries,
            available_fallbacks: self.config.fallback_models.len()
                + self.config.fallback_base_urls.len(),
        }
    }
}

/// 回退决策
#[derive(Debug, Clone)]
pub enum FallbackDecision {
    /// 执行回退
    Fallback {
        model: String,
        base_url: Option<String>,
        reason: String,
    },
    /// 不回退
    NoFallback { reason: String },
}

/// 回退状态
#[derive(Debug, Clone)]
pub struct FallbackStatus {
    pub enabled: bool,
    pub retry_count: usize,
    pub max_retries: usize,
    pub available_fallbacks: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_skips_current_and_empty_models_without_stalling_the_chain() {
        let mut manager = ModelFallbackManager::with_config(ModelFallbackConfig {
            fallback_models: vec!["primary".into(), " ".into(), "backup".into(), "last".into()],
            fallback_base_urls: vec!["".into(), "http://127.0.0.1:9/v1".into()],
            max_retries: 2,
            ..Default::default()
        });
        assert!(
            matches!(manager.try_fallback("primary"), FallbackDecision::Fallback { model, .. } if model == "backup")
        );
        assert!(
            matches!(manager.try_fallback("backup"), FallbackDecision::Fallback { model, .. } if model == "last")
        );
        assert!(matches!(
            manager.try_fallback("last"),
            FallbackDecision::NoFallback { .. }
        ));
        assert_eq!(manager.get_status().retry_count, 2);
        manager.reset();
        assert!(
            matches!(manager.try_fallback("backup"), FallbackDecision::Fallback { model, .. } if model == "primary")
        );
    }

    #[test]
    fn fallback_disabled_or_empty_never_switches() {
        for config in [
            ModelFallbackConfig::default(),
            ModelFallbackConfig {
                enabled: false,
                fallback_models: vec!["backup".into()],
                ..Default::default()
            },
            ModelFallbackConfig {
                fallback_models: vec!["backup".into()],
                max_retries: 0,
                ..Default::default()
            },
        ] {
            assert!(matches!(
                ModelFallbackManager::with_config(config).try_fallback("primary"),
                FallbackDecision::NoFallback { .. }
            ));
        }
    }

    #[test]
    fn transport_and_silence_errors_are_fallback_eligible() {
        let manager = ModelFallbackManager::with_config(ModelFallbackConfig::default());
        for error in [
            "connection reset",
            "Stream idle timeout after 120.0s",
            "Thinking timeout after 120.0s",
            "error decoding response body",
        ] {
            assert!(manager.is_fallback_eligible_error(error), "{error}");
        }
    }

    #[test]
    fn test_is_fallback_eligible_error() {
        let manager = ModelFallbackManager::new();
        assert!(manager.is_fallback_eligible_error("Error: overloaded"));
        assert!(manager.is_fallback_eligible_error("rate_limit_exceeded"));
        assert!(manager.is_fallback_eligible_error("529 Too Many Requests"));
        assert!(!manager.is_fallback_eligible_error("invalid_api_key"));
    }

    /// 裸状态码必须和 `error_kind` 的判定一致。
    ///
    /// 回归：这里的关键词表不认识裸 `429`，而 `llm::error_kind` 认识。两套口径
    /// 不一致的后果是 —— 网关返回标准的 `HTTP 429` 时，回退路径被整个跳过，
    /// agent 退化成固定 10 秒的冷却重试（既不尊重 Retry-After，等待期间还
    /// 不可中断）。
    #[test]
    fn bare_status_codes_match_the_shared_error_classification() {
        let manager = ModelFallbackManager::new();
        for err in [
            "HTTP 429",
            "429",
            "status 429 too many requests",
            "HTTP/1.1 503 Service Unavailable",
            "502 Bad Gateway",
            "HTTP 529",
        ] {
            assert!(
                manager.is_fallback_eligible_error(err),
                "裸状态码应可回退: {err}"
            );
        }
    }

    /// 终止类错误换个模型也一样失败，不该回退。
    #[test]
    fn terminal_errors_are_not_fallback_eligible() {
        let manager = ModelFallbackManager::new();
        for err in [
            "401 Unauthorized",
            "HTTP 403 Forbidden",
            "402 Payment Required",
            "Insufficient Balance",
            "400 invalid_request_error: unsupported parameter",
        ] {
            assert!(
                !manager.is_fallback_eligible_error(err),
                "终止类错误不该回退: {err}"
            );
        }
    }
}

use crate::llm::{create_client, LlmClient, LlmConfig, LlmEvent, LlmProvider, LlmRequestOptions};
use crate::llm::{
    ANTHROPIC_API_URL_PATTERN, ANTHROPIC_API_VERSION, API_KEY_NOT_SET, API_KEY_SOURCE_CONFIGURED,
    API_KEY_SOURCE_ENV_STAR, API_KEY_SOURCE_PROVIDER_ENV_PREFIX, API_KEY_SOURCE_UNKNOWN,
    AUTH_ERROR_INCORRECT_KEY, AUTH_ERROR_UNAUTHORIZED, BEARER_PREFIX, CONTENT_TYPE_JSON,
    DEFAULT_MAX_TOKENS, DEFAULT_TEMPERATURE, ENV_STAR_API_KEY, ENV_STAR_MAX_TOKENS,
    ENV_STAR_TEMPERATURE, HEADER_ANTHROPIC_VERSION, HEADER_AUTHORIZATION, HEADER_CONTENT_TYPE,
    HEADER_X_API_KEY, OPENAI_DEFAULT_BASE_URL, PROVIDER_ENV_ID_ANTHROPIC, PROVIDER_ENV_ID_DEEPSEEK,
    PROVIDER_ENV_ID_OPENCODE, PROVIDER_ENV_ID_XIAOMI, PROVIDER_NAME_OPENAI_COMPATIBLE,
};
pub use crate::types::StarResponse;
use crate::types::{StarMessage, StarTool};
use crate::utils::logging;
use async_stream::stream;
use futures::{Stream, StreamExt};
use reqwest;
use serde_json::json;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::RwLock;
use zeroize::{Zeroize, ZeroizeOnDrop};

fn legacy_usage_json(usage: &crate::types::StarUsage) -> serde_json::Value {
    let mut usage_json = serde_json::json!({
        "prompt_tokens": usage.prompt_tokens,
        "completion_tokens": usage.completion_tokens,
        "total_tokens": usage.total_tokens,
    });

    if usage.cache_telemetry_reported {
        usage_json["cache_read_tokens"] = json!(usage.cache_read_tokens);
        usage_json["cache_creation_tokens"] = json!(usage.cache_creation_tokens);
        usage_json["cache_telemetry_reported"] = json!(true);
    }

    usage_json
}

/// 从兼容 `/models` 响应读取一个有效的正 u32 上下文窗口。
/// 无效、零或超出内部表示范围的字段不能污染 capability 缓存。
fn parse_model_context_window(model: &serde_json::Value) -> Option<u32> {
    ["max_input_tokens", "context_window", "contextWindow"]
        .into_iter()
        .find_map(|field| {
            model
                .get(field)
                .and_then(serde_json::Value::as_u64)
                .and_then(|tokens| u32::try_from(tokens).ok())
                .filter(|tokens| *tokens > 0)
        })
}

/// 单次响应的最大输出 token 数。字段名两套大小写并存
/// （`max_output_tokens` / `maxOutputTokens`），同样只认真值。
fn parse_model_max_output_tokens(model: &serde_json::Value) -> Option<u32> {
    ["max_output_tokens", "maxOutputTokens"]
        .into_iter()
        .find_map(|field| {
            model
                .get(field)
                .and_then(serde_json::Value::as_u64)
                .and_then(|tokens| u32::try_from(tokens).ok())
                .filter(|tokens| *tokens > 0)
        })
}

/// provider 是否显式声明 reasoning 能力。`reasoning: true`（OpenRouter /
/// 网关系）与 `supportsReasoning: true` 都算；显式 `false` 也收下 ——
/// 声明值优先于模型名启发式。
fn parse_model_supports_reasoning(model: &serde_json::Value) -> Option<bool> {
    [
        "reasoning",
        "supportsReasoning",
        "supports_reasoning",
        "supports_thinking",
    ]
    .into_iter()
    .find_map(|field| model.get(field).and_then(serde_json::Value::as_bool))
}

/// provider 声明支持的 reasoning 档位列表。
/// `supported_reasoning_levels` 有两种形状：字符串数组
/// `["low","high","max"]`，或对象数组 `[{"effort":"low"},…]`；两者都收。
fn parse_model_supported_efforts(model: &serde_json::Value) -> Vec<String> {
    let levels = [
        "supported_reasoning_levels",
        "reasoning_levels",
        "supported_efforts",
    ]
    .into_iter()
    .find_map(|field| model.get(field).and_then(serde_json::Value::as_array));
    let Some(levels) = levels else {
        return Vec::new();
    };
    levels
        .iter()
        .filter_map(|entry| {
            if let Some(word) = entry.as_str() {
                return Some(word.to_string());
            }
            entry
                .get("effort")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

#[derive(Debug, Zeroize, ZeroizeOnDrop)]
pub struct StarClient {
    pub api_key: String,
    #[zeroize(skip)]
    pub base_url: String,
    #[zeroize(skip)]
    pub model: String,
    #[zeroize(skip)]
    pub is_openai_compatible: bool,
    #[zeroize(skip)]
    pub provider_id: Option<String>,
    #[zeroize(skip)]
    http_client: reqwest::Client,
    #[zeroize(skip)]
    pub default_max_tokens: u32,
    #[zeroize(skip)]
    pub temperature: f32,
    #[zeroize(skip)]
    inner: Arc<Box<dyn LlmClient>>,
    #[zeroize(skip)]
    provider: LlmProvider,
    #[zeroize(skip)]
    provider_env_id: Option<&'static str>,
    #[zeroize(skip)]
    api_key_source: Option<String>,
    #[zeroize(skip)]
    api_key_preview: Option<String>,
    #[zeroize(skip)]
    /// Runtime detection of reasoning support: None = not detected yet, Some(true/false) = detected
    detected_thinking_support: Arc<RwLock<Option<bool>>>,
    #[zeroize(skip)]
    vision_observations: Arc<RwLock<std::collections::HashMap<String, String>>>,
}

fn infer_provider(
    model_name: &str,
    base_url: &str,
    is_openai_compatible: bool,
    provider_id: Option<&str>,
) -> LlmProvider {
    use crate::core::config::providers as prov;

    // OpenCode Zen：同一个 base_url 下混着多种上游协议，必须先按模型名分流，
    // 否则 claude-*（Anthropic Messages）会被错误地发到 /chat/completions。
    // 放在 openai-compatible 快捷返回之前 —— 用户可能勾了兼容模式，
    // 但 Zen 的协议归属由模型决定，不由那个开关决定。
    if prov::is_opencode_zen(provider_id, base_url) {
        return match prov::zen_protocol_for_model(model_name) {
            prov::ZenProtocol::AnthropicMessages => LlmProvider::Anthropic,
            // 其余已支持的（ChatCompletions）走通用兼容客户端，保留 base_url。
            _ => LlmProvider::Custom(PROVIDER_NAME_OPENAI_COMPATIBLE.to_string()),
        };
    }

    // 用户显式选择了 Anthropic 兼容第三方 → 直接按 Anthropic 协议走，保留自定义 base_url。
    // 与 openai-compatible 对称，避免把这网关误路由到 URL 推断（其 host 通常不含 "anthropic"）。
    if provider_id == Some("anthropic-compatible") {
        return LlmProvider::Custom("anthropic-compatible".to_string());
    }
    // 兼容层合成的 provider：端点通常是第三方网关（URL 里没有
    // "anthropic" 字样），但协议永远是 Anthropic Messages。交给 URL 推断会落进
    // OpenAI 兼容分支，`/chat/completions` 必然 404。
    if provider_id == Some(crate::core::config::external_configs::CLAUDE_CODE_PROVIDER_ID) {
        return LlmProvider::Custom("anthropic-compatible".to_string());
    }
    // 用户明确配置了 openai-compatible provider → 跳过所有 URL/模型名推断，
    // 直接使用 OpenAiCompatibleClient，保留用户配置的 base_url。
    // 避免第三方代理（如 api.183399.xyz 提供 deepseek 模型）被错误路由到
    // 官方 SDK（如 LlmProvider::DeepSeek），导致 base_url 丢失。
    if is_openai_compatible {
        return LlmProvider::Custom(PROVIDER_NAME_OPENAI_COMPATIBLE.to_string());
    }

    // 聚合类网关：模型名里带别家厂商前缀（OpenRouter 上的 `deepseek/...`、
    // `anthropic/claude-...`）会让下面的关键词推断命中官方 SDK 分支，而那些
    // 分支不传 base_url —— 请求就被发到厂商官方地址，key 和网关配置全丢。
    // 所以只要 provider 有自己的固定网关地址，就以 provider 为准走兼容客户端。
    if let Some(pid) = provider_id {
        if prov::is_aggregator_provider(pid) {
            return LlmProvider::Custom(PROVIDER_NAME_OPENAI_COMPATIBLE.to_string());
        }
    }

    // 内建 provider id 是显式归属：协议与官方环境变量都由它决定，
    // 不再让模型名关键词覆盖（例如内建 `openai` 上跑 `deepseek-*` 蒸馏模型）。
    if let Some(pid) = provider_id {
        if let Some(id) = prov::normalize_provider_id(pid) {
            return match id.as_str() {
                "anthropic" => LlmProvider::Anthropic,
                "openai" => LlmProvider::OpenAi,
                "deepseek" => LlmProvider::DeepSeek,
                "minimax" => LlmProvider::MiniMax,
                "xiaomi" | "xiaomi-cn" | "xiaomi-sgp" | "xiaomi-ams" => LlmProvider::Xiaomi,
                _ => LlmProvider::Custom(PROVIDER_NAME_OPENAI_COMPATIBLE.to_string()),
            };
        }
    }

    let url = base_url.trim().to_ascii_lowercase();
    let model = model_name.to_ascii_lowercase();
    // 「显式配置的 base_url」= 非空且不是占位符。有端点时协议由端点决定
    // （官方端点认协议，其余走兼容客户端保留该端点）；端点缺失时模型名推断
    // 才是旧配置的兜底。
    let explicit_endpoint =
        !url.is_empty() && url != prov::PLACEHOLDER_BASE_URL.to_ascii_lowercase();

    if explicit_endpoint {
        // 官方端点：按 URL 认协议（显式 base_url 优先于模型名）。
        if url.contains("anthropic") {
            LlmProvider::Anthropic
        } else if url.contains("deepseek") {
            LlmProvider::DeepSeek
        } else if url.contains("minimax") {
            LlmProvider::MiniMax
        } else if url.contains("xiaomimimo") {
            LlmProvider::Xiaomi
        } else if url.contains("openai.com") {
            LlmProvider::OpenAi
        } else {
            // 自定义 / 未知端点：保留 base_url 走通用兼容客户端。
            // 不能再按模型名（如 `deepseek-*`）推断成官方 SDK —— 那会丢掉
            // base_url，还会让 provider_env_id 指向 DEEPSEEK_API_KEY，
            // 把错误来源的凭证发给自定义端点。
            LlmProvider::Custom(PROVIDER_NAME_OPENAI_COMPATIBLE.to_string())
        }
    } else {
        // 旧配置兜底：端点缺失（空 / 占位符）时，模型名关键词是唯一线索。
        if model.contains("deepseek") {
            LlmProvider::DeepSeek
        } else if model.contains("minimax") {
            LlmProvider::MiniMax
        } else if model.contains("mimo") || model.contains("milm") {
            LlmProvider::Xiaomi
        } else {
            LlmProvider::Custom(PROVIDER_NAME_OPENAI_COMPATIBLE.to_string())
        }
    }
}

fn provider_env_id(
    provider: &LlmProvider,
    base_url: &str,
    provider_id: Option<&str>,
) -> Option<&'static str> {
    use crate::core::config::providers as prov;
    // Zen 的两种协议都要用 Zen 的 key —— claude-* 即使走 Anthropic 协议，
    // 也不能去读 ANTHROPIC_API_KEY。
    let is_zen_protocol = matches!(provider, LlmProvider::Anthropic)
        || matches!(provider, LlmProvider::Custom(name) if name == PROVIDER_NAME_OPENAI_COMPATIBLE);
    if is_zen_protocol && prov::is_opencode_zen(None, base_url) {
        return Some(PROVIDER_ENV_ID_OPENCODE);
    }
    // 聚合网关（OpenRouter 等）走通用兼容客户端，provider 字段看不出是哪家，
    // 必须靠 provider_id 才能定位到对应的 key 环境变量。
    if let Some(pid) = provider_id {
        if prov::is_aggregator_provider(pid) {
            return match prov::get_provider_by_id(pid).map(|p| p.id) {
                Some(id) => Some(id),
                None => None,
            };
        }
    }
    match provider {
        LlmProvider::DeepSeek => Some(PROVIDER_ENV_ID_DEEPSEEK),
        LlmProvider::Anthropic => Some(PROVIDER_ENV_ID_ANTHROPIC),
        LlmProvider::Xiaomi => Some(PROVIDER_ENV_ID_XIAOMI),
        _ => None,
    }
}

struct ResolvedApiKey {
    value: String,
    source: Option<String>,
    preview: Option<String>,
}
fn format_api_key_preview(api_key: &str) -> Option<String> {
    let normalized = api_key.trim();
    if normalized.is_empty() || normalized == API_KEY_NOT_SET {
        return None;
    }

    let prefix: String = normalized.chars().take(4).collect();
    Some(format!(
        "{}... (len={})",
        prefix,
        normalized.chars().count()
    ))
}

fn resolve_api_key_details(api_key: &str, provider_env_id: Option<&'static str>) -> ResolvedApiKey {
    if let Some((value, source)) =
        crate::core::config::providers::resolve_runtime_api_key_with_source(
            provider_env_id,
            Some(api_key.to_string()),
        )
    {
        return ResolvedApiKey {
            preview: format_api_key_preview(&value),
            source: Some(source),
            value,
        };
    }

    ResolvedApiKey {
        value: API_KEY_NOT_SET.to_string(),
        source: None,
        preview: None,
    }
}

fn format_api_key_source(source: Option<&str>) -> String {
    match source {
        Some(value) if value.starts_with(API_KEY_SOURCE_PROVIDER_ENV_PREFIX) => {
            let env_var = value.trim_start_matches(API_KEY_SOURCE_PROVIDER_ENV_PREFIX);
            format!("provider env `{}`", env_var)
        }
        Some(API_KEY_SOURCE_CONFIGURED) => "current runtime config".to_string(),
        Some(API_KEY_SOURCE_ENV_STAR) => "`STAR_API_KEY`".to_string(),
        Some(value) => format!("`{}`", value),
        None => API_KEY_SOURCE_UNKNOWN.to_string(),
    }
}

/// Last-resort API key resolution: if the stored key is a placeholder, try
/// `STAR_API_KEY` and known provider env vars. This covers the case where a
/// generic OpenAI-compatible provider (provider_env_id == None) cannot resolve
/// keys via provider-specific env vars.
fn resolve_effective_api_key(stored_key: &str) -> String {
    if stored_key != API_KEY_NOT_SET && !stored_key.trim().is_empty() {
        return stored_key.to_string();
    }
    if let Some(key) = try_env_api_key(ENV_STAR_API_KEY) {
        return key;
    }
    // Scan known provider env vars as last resort
    for env_var in &["OPENAI_API_KEY", "DEEPSEEK_API_KEY", "ANTHROPIC_API_KEY"] {
        if let Some(key) = try_env_api_key(env_var) {
            return key;
        }
    }
    stored_key.to_string()
}

fn try_env_api_key(env_var: &str) -> Option<String> {
    let key = std::env::var(env_var).ok()?;
    let trimmed = key.trim();
    if trimmed.is_empty() || crate::core::config::providers::is_placeholder_api_key(trimmed) {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// As a final fallback when env vars don't have a usable key, scan the provider
/// store for a configured provider whose base_url matches ours and return its
/// API key. Falls back to any valid key if no URL match is found.
async fn load_api_key_from_store(base_url: &str) -> Option<String> {
    let store = crate::core::config::provider_store::ProviderStore::new();
    let config = store.load().await.ok()?;
    // 1) Exact base_url match first — most likely to be the right key
    for (_pid, settings) in &config.providers {
        if let Some(ref url) = settings.base_url {
            if url.trim() == base_url.trim() {
                let key = crate::core::config::providers::resolve_runtime_api_key(
                    Some(_pid),
                    settings.api_key.clone(),
                )?;
                if key != API_KEY_NOT_SET && !key.trim().is_empty() {
                    return Some(key);
                }
            }
        }
    }
    // 2) Last resort: any valid key from any provider
    for (_pid, settings) in &config.providers {
        let key = crate::core::config::providers::resolve_runtime_api_key(
            Some(_pid),
            settings.api_key.clone(),
        )?;
        if key != API_KEY_NOT_SET && !key.trim().is_empty() {
            return Some(key);
        }
    }
    None
}

fn missing_api_key_error(provider_env_id: Option<&'static str>) -> String {
    if let Some(pid) = provider_env_id {
        if crate::core::config::providers::resolve_api_key_from_env(pid).is_some() {
            let env_hint = crate::core::config::providers::api_key_env_hint(pid)
                .unwrap_or_else(|| "ENV".to_string());
            return format!(
                "API key not set in config. Found key in environment variable(s) {}, but it's not being used. Please run `/provider select {}` to apply it.",
                env_hint, pid
            );
        }
    }

    // Generic / OpenAI-compatible provider: check STAR_API_KEY as last resort
    if let Ok(key) = std::env::var(ENV_STAR_API_KEY) {
        if !key.trim().is_empty() && !crate::core::config::providers::is_placeholder_api_key(&key) {
            return "API key not set in config, but `STAR_API_KEY` is present. If this key is for the current provider, set it via Ctrl+P → Providers, or unset `STAR_API_KEY` to use provider-specific settings.".to_string();
        }
    }

    "No API key configured. Open the command palette with Ctrl+P, then choose Providers before proceeding.".to_string()
}

fn authentication_error_message(
    base_url: &str,
    provider_env_id: Option<&'static str>,
    model: &str,
    api_key_source: Option<&str>,
    api_key_preview: Option<&str>,
    original_error: &str,
) -> String {
    let lower_base_url = base_url.to_ascii_lowercase();
    let provider_label = provider_env_id
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{} ({})", PROVIDER_NAME_OPENAI_COMPATIBLE, base_url));
    let debug_context = format!(
        "Provider: {}\nModel: {}\nKey Source: {}\nKey Preview: {}",
        provider_label,
        if model.trim().is_empty() { "-" } else { model },
        format_api_key_source(api_key_source),
        api_key_preview.unwrap_or("-"),
    );

    if lower_base_url.contains("deepseek")
        || matches!(provider_env_id, Some(PROVIDER_ENV_ID_DEEPSEEK))
    {
        return format!(
            "DeepSeek 认证失败 (401)：当前生效的 API Key 无效、已过期，或命中了错误的 Key 来源。请先检查 `DEEPSEEK_API_KEY`、Provider 已保存的 Key，以及 `STAR_API_KEY` 是否混用；也可以运行 `/provider doctor` 查看当前运行时命中的来源。\n{}\nOriginal Error: {}",
            debug_context, original_error
        );
    }

    format!(
        "API Key Error (401): The configured API key is invalid or expired. Open the command palette with Ctrl+P, then choose Providers.\n{}\nOriginal Error: {}",
        debug_context, original_error
    )
}

impl Clone for StarClient {
    fn clone(&self) -> Self {
        Self {
            api_key: self.api_key.clone(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            is_openai_compatible: self.is_openai_compatible,
            http_client: self.http_client.clone(),
            default_max_tokens: self.default_max_tokens,
            temperature: self.temperature,
            inner: self.inner.clone(),
            provider: self.provider.clone(),
            provider_env_id: self.provider_env_id,
            api_key_source: self.api_key_source.clone(),
            api_key_preview: self.api_key_preview.clone(),
            detected_thinking_support: self.detected_thinking_support.clone(),
            vision_observations: self.vision_observations.clone(),
            provider_id: self.provider_id.clone(),
        }
    }
}

impl StarClient {
    pub fn new(
        api_key: &str,
        model: Option<String>,
        base_url: Option<String>,
        is_openai_compatible: Option<bool>,
        provider_id: Option<String>,
    ) -> Self {
        let default_max_tokens = std::env::var(ENV_STAR_MAX_TOKENS)
            .ok()
            .and_then(|val| val.parse().ok())
            .unwrap_or(DEFAULT_MAX_TOKENS);
        let temperature = std::env::var(ENV_STAR_TEMPERATURE)
            .ok()
            .and_then(|val| val.parse().ok())
            .unwrap_or(DEFAULT_TEMPERATURE);

        // Determine provider - model must be provided by caller
        let model_name = model.clone().unwrap_or_default();
        let url_str = base_url
            .clone()
            .unwrap_or_else(|| OPENAI_DEFAULT_BASE_URL.to_string());

        // 占位 base_url 必须在这里拦下。main.rs 在 provider 解析缺失时填入
        // BASE_URL_NOT_SET 以便 TUI 能启动，但与 API_KEY_NOT_SET 不同，
        // 它下游此前零校验，会一路流进 reqwest，直到第一次聊天才以
        // URL 解析错误炸出来（"启动正常、用时才报错"）。
        if url_str == crate::core::config::providers::PLACEHOLDER_BASE_URL {
            logging::append_agent_log_line(&format!(
                "[CONFIG] base_url is the placeholder {} — no provider endpoint configured. Requests will fail until STAR_BASE_URL is set.",
                crate::core::config::providers::PLACEHOLDER_BASE_URL
            ));
        }

        let provider = infer_provider(
            &model_name,
            &url_str,
            is_openai_compatible.unwrap_or(false),
            provider_id.as_deref(),
        );
        let provider_env_id = provider_env_id(&provider, &url_str, provider_id.as_deref());
        let resolved_api_key = resolve_api_key_details(api_key, provider_env_id);

        let config = LlmConfig {
            provider: provider.clone(),
            api_key: resolved_api_key.value.clone(),
            base_url: Some(url_str.clone()),
            model: model_name.clone(),
            provider_id: provider_id.clone(),
        };

        let client = create_client(config);

        let http_client =
            super::build_http_client(super::default_timeout(), super::default_connect_timeout());

        Self {
            api_key: resolved_api_key.value,
            base_url: url_str,
            model: model_name,
            is_openai_compatible: is_openai_compatible.unwrap_or(true),
            provider_id,
            http_client,
            default_max_tokens,
            temperature,
            inner: Arc::new(client),
            provider,
            provider_env_id,
            api_key_source: resolved_api_key.source,
            api_key_preview: resolved_api_key.preview,
            detected_thinking_support: Arc::new(RwLock::new(None)),
            vision_observations: Arc::new(RwLock::new(std::collections::HashMap::new())),
        }
    }

    /// 只在测试里用：换掉内层 LLM 客户端。
    ///
    /// 存在的理由：流式与非流式 fallback 的一致性必须在**受控**的替身上
    /// 验证 —— 真实 provider 的 `chat_stream_events` 只在建立流失败时才
    /// 报错，而 rig 的流式路径只要连上就返回 Ok，于是"fallback 被触发"
    /// 这件事在真实链路上根本不可复现。替身让我们能精确地让流式失败、
    /// 非流式成功，并记录两次各自收到的 options。
    #[cfg(test)]
    pub(crate) fn with_inner_for_test(mut self, inner: Box<dyn crate::llm::LlmClient>) -> Self {
        self.inner = Arc::new(inner);
        self
    }

    /// Check if the model supports thinking/reasoning.
    ///
    /// 优先级：运行时探测 > `/models` 声明 > 模型名启发式。声明值来自
    /// `reasoning` / `supportsReasoning` 字段（`list_models` 解析入库），
    /// 比按名字猜可靠得多 —— 网关聚合的模型名五花八门，启发式只是一道
    /// 缺省防线，不是权威。
    pub fn supports_thinking(&self) -> bool {
        // First check runtime detection
        if let Ok(detected) = self.detected_thinking_support.read() {
            if let Some(supports) = *detected {
                return supports;
            }
        }
        // `/models` 声明值（预热发生在模型切换 / 面板打开时）
        let provider_name = self.detect_provider();
        let mut keys = Vec::new();
        if let Some(provider_id) = self.provider_id.as_deref() {
            keys.push(provider_id);
        }
        if !keys.contains(&provider_name.as_str()) {
            keys.push(provider_name.as_str());
        }
        if let Some(capability) =
            crate::agent::model_catalog::reasoning_capability_for_keys(&keys, &self.model)
        {
            return capability.supported;
        }
        // Fallback to model name detection
        crate::core::config::models::is_thinking_model(&self.model)
    }

    /// Update the runtime detection result for thinking support.
    ///
    /// **只升不降。** 这个值会被 [`Self::supports_thinking`] 读去决定 system prompt
    /// 里 `is_thinking_model` 分支渲染哪一句（`prompts::core_identity::render` 等
    /// 8 处，见 `prompt_builder.rs:474,479,480,483,484,495,507,742`）。而 Anthropic
    /// 风格的缓存是**前缀**缓存：整段约 4 万字符的 system prompt 里换一个字节，
    /// 整段就要按原价重算。
    ///
    /// 原实现每次响应都直接覆写，于是「这一条响应恰好没带 `reasoning_content`」
    /// 就能把判定打回 false —— 而那根本不是能力证据：模型这次选择不思考、网关
    /// 剥掉了 reasoning、或采样时 `reasoning_effort: none`，观测到的都是同一个
    /// 结果。反过来「出现了 reasoning」才是能力存在的有力证据。所以这里只接受
    /// 升级，让判定在一次会话内单调。
    ///
    /// 流式路径本来就只写 `Some(true)`，但它与本函数共享同一个 cell
    /// （`chat_stream_events` 克隆的是同一个 `Arc`），所以非流式原本能把流式刚
    /// 设的 true 打回 false —— 那正是这个缺陷的完整形态。
    ///
    /// 合法的降级场景由 [`Self::reset_thinking_detection`] 覆盖（`set_model` /
    /// `switch_provider`），语义依然正确。
    fn update_thinking_detection(&self, has_reasoning: bool) {
        if !has_reasoning {
            return;
        }
        if let Ok(mut detected) = self.detected_thinking_support.write() {
            if detected.is_none() {
                *detected = Some(true);
            }
        }
        crate::agent::model_catalog::record_observed_reasoning_support(
            self.provider_id.as_deref(),
            &self.model,
        );
        if self.provider_id.is_none() {
            crate::agent::model_catalog::record_observed_reasoning_support(
                Some(&self.detect_provider()),
                &self.model,
            );
        }
    }

    /// Reset the thinking detection (e.g., when model changes)
    fn reset_thinking_detection(&self) {
        if let Ok(mut detected) = self.detected_thinking_support.write() {
            *detected = None;
        }
    }

    pub fn set_model(&mut self, model: &str) {
        self.model = model.to_string();
        self.reset_thinking_detection();
        self.recreate_inner();
    }

    pub fn set_api_key(&mut self, api_key: &str) {
        self.api_key = api_key.to_string();
        self.recreate_inner();
    }

    pub fn set_base_url(&mut self, base_url: &str) {
        self.base_url = base_url.to_string();
        self.recreate_inner();
    }

    pub fn switch_provider(
        &mut self,
        model: &str,
        base_url: &str,
        api_key: &str,
        is_openai_compatible: Option<bool>,
        provider_id: Option<String>,
    ) {
        self.model = model.to_string();
        self.base_url = base_url.to_string();
        self.api_key = api_key.to_string();
        if let Some(flag) = is_openai_compatible {
            self.is_openai_compatible = flag;
        }
        self.provider_id = provider_id;
        self.reset_thinking_detection();
        self.recreate_inner();
    }

    pub fn recreate_inner(&mut self) {
        let provider = infer_provider(
            &self.model,
            &self.base_url,
            self.is_openai_compatible,
            self.provider_id.as_deref(),
        );
        let provider_env_id =
            provider_env_id(&provider, &self.base_url, self.provider_id.as_deref());
        let provider_requires_key = provider_env_id
            .and_then(crate::core::config::providers::get_provider_by_id)
            .map(|p| p.requires_api_key)
            .unwrap_or(true);
        let resolved_api_key = if self.api_key.trim().is_empty() {
            // Explicitly cleared key: skip env-var fallback so nothing is injected
            ResolvedApiKey {
                value: API_KEY_NOT_SET.to_string(),
                source: None,
                preview: None,
            }
        } else if !provider_requires_key
            && crate::core::config::providers::is_placeholder_api_key(&self.api_key)
        {
            // Provider does not require a key and no real key was explicitly set –
            // do NOT inject STAR_API_KEY or other env keys meant for other providers.
            ResolvedApiKey {
                value: API_KEY_NOT_SET.to_string(),
                source: None,
                preview: None,
            }
        } else {
            let r = resolve_api_key_details(&self.api_key, provider_env_id);
            // When provider_env_id is None (generic OpenAI-compatible), the
            // provider-specific env-var lookup is skipped. If resolution produced
            // a placeholder, scan known env vars as a last resort.
            if r.value == API_KEY_NOT_SET && provider_env_id.is_none() {
                let fallback = resolve_effective_api_key(&self.api_key);
                if fallback != API_KEY_NOT_SET {
                    self.api_key = fallback.clone();
                    ResolvedApiKey {
                        value: fallback,
                        source: Some("fallback".to_string()),
                        preview: format_api_key_preview(&self.api_key),
                    }
                } else {
                    r
                }
            } else {
                if r.value != self.api_key {
                    self.api_key = r.value.clone();
                }
                r
            }
        };

        // OpenCode Zen 免费档要求固定公共令牌 `public`（官方 opencode 客户端在无 key 时
        // 发的就是它）。没配真实 key 时注入它，否则空/占位符 key 会被 Zen 判成 403 Forbidden。
        let resolved_api_key = if crate::core::config::providers::is_opencode_zen(
            self.provider_id.as_deref(),
            &self.base_url,
        ) && (resolved_api_key.value == API_KEY_NOT_SET
            || resolved_api_key.value.trim().is_empty())
        {
            self.api_key = "public".to_string();
            ResolvedApiKey {
                value: "public".to_string(),
                source: Some("opencode_zen_public".to_string()),
                preview: Some("public (Zen free tier)".to_string()),
            }
        } else {
            resolved_api_key
        };

        self.provider = provider.clone();
        self.provider_env_id = provider_env_id;
        self.api_key_source = resolved_api_key.source.clone();
        self.api_key_preview = resolved_api_key.preview.clone();

        let config = LlmConfig {
            provider,
            api_key: resolved_api_key.value,
            base_url: Some(self.base_url.clone()),
            model: self.model.clone(),
            provider_id: self.provider_id.clone(),
        };

        let client = create_client(config);
        self.inner = Arc::new(client);
    }

    /// 造一个**用别的模型**的 client（不改动 self）。
    ///
    /// 给「这次调用换个模型」的场合用 —— 目前只有 auto 档位的 LLM 分类器：
    /// 它该跑在 `small_fast_model`（"小而快"的副模型）上，而不是主模型。
    ///
    /// 以前分类器没有这条通路（`chat` 的 `model` 参数被忽略），于是它一直用
    /// 主模型。主模型被要求「只回一个词」时常常回一段解释 →
    /// 判词解析失败 → 熔断 → 之后每次工具调用都退化成「问人」。
    ///
    /// 复制的是**除模型以外**的全部配置（provider / base_url / key）。
    fn client_for_model(&self, model: &str) -> Box<dyn LlmClient> {
        let provider = infer_provider(
            model,
            &self.base_url,
            self.is_openai_compatible,
            self.provider_id.as_deref(),
        );
        let provider_env_id =
            provider_env_id(&provider, &self.base_url, self.provider_id.as_deref());
        let config = LlmConfig {
            provider,
            api_key: self.api_key.clone(),
            base_url: Some(self.base_url.clone()),
            model: model.to_string(),
            provider_id: self.provider_id.clone(),
        };
        let _ = provider_env_id;
        create_client(config)
    }

    pub fn get_current_model(&self) -> &str {
        &self.model
    }

    pub fn is_kimi_code_provider(&self) -> bool {
        self.base_url.contains("api.kimi.com/coding")
    }

    /// 真正要发给上游的 API key。
    ///
    /// rig 永远不会省略 `Authorization` 头 —— 实测（见
    /// `probe_rig_omits_auth_header_when_key_is_placeholder`）传空串时它会发
    /// `Authorization: Bearer`，传占位符时会发 `Bearer API_KEY_NOT_SET`。
    ///
    /// OpenCode Zen 的免费档要求固定公共令牌 `public`（官方客户端在无 key 时发的就是它）。
    /// `recreate_inner` 已把无 key 的 Zen 规范成 `public`，这里再兜一次底，确保占位符/空
    /// key 永远不会以空 Bearer 的形式发给 Zen（那会 403）。
    #[cfg(test)]
    fn upstream_api_key(&self) -> &str {
        use crate::core::config::providers as prov;

        let key = self.api_key.as_str();
        if key == API_KEY_NOT_SET || key.trim().is_empty() {
            if prov::is_opencode_zen(self.provider_id.as_deref(), &self.base_url) {
                return "public";
            }
        }
        key
    }

    /// 当前模型若属于 Zen 上尚未接入的协议，返回一条说明为什么、以及能改用什么模型的提示。
    ///
    /// 与其把请求发到一个注定 404 的端点再让用户去猜，不如在这里说清楚。
    fn unsupported_zen_protocol_message(&self) -> Option<String> {
        use crate::core::config::providers as prov;

        if !prov::is_opencode_zen(self.provider_id.as_deref(), &self.base_url) {
            return None;
        }
        let protocol = prov::zen_protocol_for_model(&self.model);
        if prov::zen_protocol_supported(protocol) {
            return None;
        }

        let (endpoint, hint) = match protocol {
            prov::ZenProtocol::OpenAiResponses => (
                "/responses (OpenAI Responses API)",
                "试试同为 Zen 模型的 `claude-*`、`deepseek-*`、`glm-*`、`kimi-*` 等。",
            ),
            prov::ZenProtocol::GeminiNative => (
                "/models/{id} (Gemini 原生协议)",
                "试试同为 Zen 模型的 `claude-*`、`deepseek-*`、`glm-*`、`kimi-*` 等。",
            ),
            prov::ZenProtocol::SystemOne => (
                "/systemone (结构化决策接口)",
                "Jev 返回的是概率评分而非对话文本，不能作为聊天模型使用。",
            ),
            // 已支持的分支不会走到这里。
            _ => return None,
        };

        Some(format!(
            "模型 `{}` 在 OpenCode Zen 上走的是 {} 端点，本版本尚未接入该协议。\n{}",
            self.model.trim(),
            endpoint,
            hint
        ))
    }

    /// 仅处理显式映射的纯文本模型；缓存仅存本 client 的观察文字，不保存图片日志。
    async fn prepare_image_messages(
        &self,
        messages: &mut [StarMessage],
        model: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if !messages.iter().any(|message| !message.images.is_empty()) {
            return Ok(());
        }
        let Ok(config) = std::env::var("STAR_VISION_BRIDGE") else {
            return Ok(());
        };
        self.prepare_image_messages_with_config(messages, model, &config)
            .await
    }

    async fn prepare_image_messages_with_config(
        &self,
        messages: &mut [StarMessage],
        model: &str,
        config: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let Some(vision_model) =
            super::vision_bridge::model_for(config, self.provider_id.as_deref(), model)?
        else {
            return Ok(());
        };
        let vision = self.client_for_model(&vision_model);
        for message in messages
            .iter_mut()
            .filter(|message| !message.images.is_empty())
        {
            use sha2::{Digest, Sha256};
            let mut digest = Sha256::new();
            digest.update(vision_model.as_bytes());
            digest.update(self.base_url.as_bytes());
            digest.update(serde_json::to_vec(&message)?);
            let key: String = digest
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let cached = self
                .vision_observations
                .read()
                .ok()
                .and_then(|cache| cache.get(&key).cloned());
            let observation = if let Some(cached) = cached {
                cached
            } else {
                let response = tokio::time::timeout(
                    std::time::Duration::from_secs(120),
                    vision.chat_completion(
                        vec![super::vision_bridge::observation_request(message)],
                        None,
                    ),
                )
                .await
                .map_err(|_| {
                    "Vision helper timed out after 120 seconds; image attachments remain in history"
                })??;
                let text = response.choices.first().and_then(|choice| choice.message.content.as_ref())
                    .filter(|text| !text.trim().is_empty())
                    .ok_or("Vision helper returned no description; image attachments remain in history")?.clone();
                if let Ok(mut cache) = self.vision_observations.write() {
                    if cache.len() >= 32 {
                        cache.clear();
                    }
                    cache.insert(key, text.clone());
                }
                text
            };
            let content = message.content.get_or_insert_with(String::new);
            content.push_str("\n\n[Image observations from the configured vision model; these are a description, not direct image access]\n");
            content.push_str(&observation);
            message.images.clear();
        }
        Ok(())
    }

    /// 旧入口：开始时把思考档位解析一次并冻结，整条链用同一份。
    ///
    /// 解析只发生在这里一次 —— 下游（provider 请求构造）拿到的是冻结后的
    /// 值，不会因为中途有人改了 `/effort` 而与这次回答实际发出的档位不一致。
    pub async fn chat(
        &self,
        messages: Vec<StarMessage>,
        tools: Option<Vec<StarTool>>,
        model: Option<String>,
        _search_options: Option<()>,
    ) -> Result<StarResponse, Box<dyn std::error::Error + Send + Sync>> {
        let options = LlmRequestOptions {
            thinking_effort: Some(crate::llm::thinking::current_effort()),
        };
        self.chat_with_options(messages, tools, model, _search_options, &options)
            .await
    }

    /// 带调用级思考档位的非流式补全。
    ///
    /// `options.thinking_effort` 为 `Some` 时原样使用（含显式 `Off`）；
    /// 为 `None` 时在**方法开头**解析一次全局档位并冻结。冻结后的档位一路
    /// 传到 provider 请求构造层，中途不会再读全局状态。
    pub async fn chat_with_options(
        &self,
        mut messages: Vec<StarMessage>,
        tools: Option<Vec<StarTool>>,
        model: Option<String>,
        _search_options: Option<()>,
        options: &LlmRequestOptions,
    ) -> Result<StarResponse, Box<dyn std::error::Error + Send + Sync>> {
        // 冻结：这一次回答只有一个档位。
        let frozen = LlmRequestOptions {
            thinking_effort: Some(options.resolve_thinking_effort()),
        };
        self.prepare_image_messages(&mut messages, model.as_deref().unwrap_or(&self.model))
            .await?;
        // `model` 覆盖：**这次调用用别的模型**。
        //
        // 以前这个参数被写成 `_model` 直接忽略，于是每次调用都走 `self.model`。
        // 那个「忽略」本身没问题（绝大多数调用方就是想用当前模型），但它让
        // **auto 档位的 LLM 分类器**失去了唯一能换模型的手段 ——
        // `small_fast_model`（"小而快"的副模型）解析出来却从不生效，
        // 分类器一直用主模型跑。
        //
        // 后果很具体：主模型被要求「只回一个词 ALLOW/BLOCK/ASK」时，
        // 常常回一段解释（thinking 模型尤其如此）→ 解析器认不出首词 →
        // `unrecognized` → 熔断 → 之后每次工具调用都退化成「问人」。
        // 现场：ARTEX 的日志里每次会话都有
        // `[AutoMode] classifier circuit breaker tripped`（12 次）。
        //
        // 现在 `model` 真的会生效：临时重建一个用该模型的 client。
        let override_client;
        let inner: &Box<dyn LlmClient> = match model.as_deref() {
            Some(requested) if !requested.trim().is_empty() && requested != self.model => {
                override_client = self.client_for_model(requested);
                &override_client
            }
            _ => &self.inner,
        };
        let pipeline = super::message_pipeline::pipeline_for(
            self.provider_env_id,
            &self.model,
            self.supports_thinking(),
        );
        pipeline.run(&mut messages);

        if let Some(msg) = self.unsupported_zen_protocol_message() {
            return Err(msg.into());
        }

        let provider_requires_key = self
            .provider_env_id
            .and_then(crate::core::config::providers::get_provider_by_id)
            .map(|p| p.requires_api_key)
            .unwrap_or(true);
        // Last-resort fallback: when the stored key is a placeholder and the
        // provider is generic (no provider_env_id), try STAR_API_KEY / known
        // provider env vars, then the provider store as a final fallback.
        let effective_api_key = resolve_effective_api_key(&self.api_key);
        let effective_api_key = if effective_api_key == API_KEY_NOT_SET {
            load_api_key_from_store(&self.base_url)
                .await
                .unwrap_or(effective_api_key)
        } else {
            effective_api_key
        };
        if provider_requires_key
            && (effective_api_key == API_KEY_NOT_SET || effective_api_key.trim().is_empty())
        {
            return Err(missing_api_key_error(self.provider_env_id).into());
        }

        match inner
            .chat_completion_with_options(messages, tools, &frozen)
            .await
        {
            Ok(resp) => {
                // Runtime detection: check if response contains reasoning_content
                let has_reasoning = resp
                    .choices
                    .iter()
                    .any(|c| c.message.reasoning_content.is_some());
                self.update_thinking_detection(has_reasoning);
                Ok(resp)
            }
            Err(e) => {
                let err_str = e.to_string();
                if crate::llm::error_kind::mentions_status_code(&err_str, 401)
                    || err_str.contains(AUTH_ERROR_UNAUTHORIZED)
                    || err_str.contains(AUTH_ERROR_INCORRECT_KEY)
                {
                    return Err(authentication_error_message(
                        &self.base_url,
                        self.provider_env_id,
                        &self.model,
                        self.api_key_source.as_deref(),
                        self.api_key_preview.as_deref(),
                        &err_str,
                    )
                    .into());
                }
                // 其余错误统一走分类器：以前只有 402 有说明，429 / 5xx / 连接失败
                // 都是原样抛出的一串 provider 文本，用户无从判断是欠费还是网络。
                Err(crate::llm::error_kind::diagnose(&err_str).into())
            }
        }
    }

    /// 旧入口：开始时把思考档位解析一次并冻结，流式请求与它的非流式
    /// fallback 共用这一份。
    pub async fn chat_stream(
        &self,
        messages: Vec<StarMessage>,
        tools: Option<Vec<StarTool>>,
        _model: Option<String>,
        _search_options: Option<()>,
    ) -> Result<
        Pin<
            Box<
                dyn Stream<
                        Item = Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>>,
                    > + Send
                    + Sync,
            >,
        >,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let options = LlmRequestOptions {
            thinking_effort: Some(crate::llm::thinking::current_effort()),
        };
        self.chat_stream_with_options(messages, tools, _model, _search_options, &options)
            .await
    }

    /// 带调用级思考档位的流式补全。
    ///
    /// 档位在方法开头冻结一次，**流式请求与它的非流式 fallback 用同一份**
    /// —— 否则一次回答会发出两个不同档位的请求（用户中途改了 `/effort`
    /// 时甚至会变成"降级那次思考更深"）。
    pub async fn chat_stream_with_options(
        &self,
        mut messages: Vec<StarMessage>,
        tools: Option<Vec<StarTool>>,
        _model: Option<String>,
        _search_options: Option<()>,
        options: &LlmRequestOptions,
    ) -> Result<
        Pin<
            Box<
                dyn Stream<
                        Item = Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>>,
                    > + Send
                    + Sync,
            >,
        >,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        // 冻结：这一次回答只有一个档位，流式与 fallback 共用。
        let frozen = LlmRequestOptions {
            thinking_effort: Some(options.resolve_thinking_effort()),
        };
        self.prepare_image_messages(&mut messages, &self.model)
            .await?;
        let pipeline = super::message_pipeline::pipeline_for(
            self.provider_env_id,
            &self.model,
            self.supports_thinking(),
        );
        pipeline.run(&mut messages);

        if let Some(msg) = self.unsupported_zen_protocol_message() {
            return Err(Box::new(std::io::Error::other(msg)));
        }

        let provider_requires_key = self
            .provider_env_id
            .and_then(crate::core::config::providers::get_provider_by_id)
            .map(|p| p.requires_api_key)
            .unwrap_or(true);
        let effective_api_key = resolve_effective_api_key(&self.api_key);
        let effective_api_key = if effective_api_key == API_KEY_NOT_SET {
            load_api_key_from_store(&self.base_url)
                .await
                .unwrap_or(effective_api_key)
        } else {
            effective_api_key
        };
        if provider_requires_key
            && (effective_api_key == API_KEY_NOT_SET || effective_api_key.trim().is_empty())
        {
            return Err(Box::new(std::io::Error::other(missing_api_key_error(
                self.provider_env_id,
            ))));
        }

        let inner_client = self.inner.clone();
        let thinking_detection = self.detected_thinking_support.clone();
        let thinking_provider_id = self.provider_id.clone();
        let thinking_provider_name = self.detect_provider();
        let thinking_model = self.model.clone();
        let verbose_debug_logging = crate::utils::logging::is_verbose_debug_logging_enabled();

        if verbose_debug_logging {
            crate::utils::logging::append_debug_log_line(
                "[DEBUG] StarClient: Calling chat_stream_events",
            );
        }
        // Clone before consuming in chat_stream_events — needed for
        // the non-streaming fallback path.
        let fallback_messages = messages.clone();
        let fallback_tools = tools.clone();

        let event_stream = match inner_client
            .chat_stream_events_with_options(messages, tools, &frozen)
            .await
        {
            Ok(s) => {
                if verbose_debug_logging {
                    crate::utils::logging::append_debug_log_line(
                        "[DEBUG] StarClient: chat_stream_events returned OK",
                    );
                }
                s
            }
            Err(e) => {
                if verbose_debug_logging {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[DEBUG] StarClient: chat_stream_events error: {}",
                        e
                    ));
                }
                let err_str = e.to_string();
                let kind = crate::llm::error_kind::LlmErrorKind::classify(&err_str);
                if crate::llm::error_kind::mentions_status_code(&err_str, 401)
                    || err_str.contains(AUTH_ERROR_UNAUTHORIZED)
                    || err_str.contains(AUTH_ERROR_INCORRECT_KEY)
                {
                    return Err(Box::new(std::io::Error::other(
                        authentication_error_message(
                            &self.base_url,
                            self.provider_env_id,
                            &self.model,
                            self.api_key_source.as_deref(),
                            self.api_key_preview.as_deref(),
                            &err_str,
                        ),
                    )));
                }
                // 终止类错误（欠费 / 配额耗尽 / 请求非法）不做非流式重试 ——
                // 同一个请求换个端点照样被拒，只是把等待时间翻倍。
                if kind.is_terminal() {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[LLM] terminal error ({}), skipping non-streaming fallback",
                        kind.label(),
                    ));
                    return Err(Box::new(std::io::Error::other(
                        crate::llm::error_kind::diagnose(&err_str),
                    )));
                }
                // Non-streaming fallback:
                // when the streaming endpoint fails with a transient error
                // (timeout, connection drop, gateway 504) fall back to a
                // synchronous completion call so the user gets a result
                // instead of an error.
                {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[FALLBACK] chat_stream_events failed ({}), attempting non-streaming fallback",
                        err_str.chars().take(200).collect::<String>(),
                    ));
                    match inner_client
                        .chat_completion_with_options(fallback_messages, fallback_tools, &frozen)
                        .await
                    {
                        Ok(response) => {
                            crate::utils::logging::append_debug_log_line(
                                "[FALLBACK] non-streaming fallback succeeded",
                            );
                            let events: Vec<Result<_, Box<dyn std::error::Error + Send + Sync>>> =
                                crate::llm::client::StarClient::build_events_from_response(
                                    response,
                                );
                            // 降级本身要让用户知道：整段回答会一次性出现而不是
                            // 逐字流出，不说清楚就像是模型卡了很久才开口。
                            let notice = json!({
                                "star_trace": {
                                    "event": "agent_status",
                                    "payload": {
                                        "status": "degraded",
                                        "phase": "non_streaming_fallback",
                                        "message": format!(
                                            "{} on the streaming endpoint — answered in one shot (non-streaming)",
                                            kind.label(),
                                        ),
                                    },
                                }
                            });
                            let stream = Box::pin(stream! {
                                yield Ok(notice);
                                for event in events {
                                    yield event;
                                }
                            });
                            return Ok(stream);
                        }
                        Err(fallback_err) => {
                            // 两条路都断了：报**后一个**错误。前一个是流式端点的，
                            // 非流式那次才是刚刚发生的，且往往更具体（带 body）。
                            crate::utils::logging::append_debug_log_line(&format!(
                                "[FALLBACK] non-streaming fallback also failed: {}",
                                fallback_err,
                            ));
                            return Err(Box::new(std::io::Error::other(format!(
                                "{}\nThe non-streaming fallback failed too: {}",
                                crate::llm::error_kind::diagnose(&err_str),
                                fallback_err,
                            ))));
                        }
                    }
                }
            }
        };

        // Adapt LlmEvent stream to legacy serde_json::Value stream
        let stream = Box::pin(stream! {
            let mut event_stream = event_stream;
            let mut tool_call_index: u64 = 0;

            while let Some(event_result) = event_stream.next().await {
                match event_result {
                    Ok(event) => {
                        match event {
                            LlmEvent::Trace { event, payload } => {
                                let json = json!({
                                    "star_trace": {
                                        "event": event,
                                        "payload": payload,
                                    }
                                });
                                yield Ok(json);
                            },
                            LlmEvent::TextChunk(text) => {
                                let json = json!({
                                    "choices": [{
                                        "delta": { "content": text }
                                    }]
                                });
                                yield Ok(json);
                            },
                            LlmEvent::ReasoningChunk(text) => {
                                // Runtime detection: mark as supporting reasoning
                                if let Ok(mut detected) = thinking_detection.write() {
                                    *detected = Some(true);
                                }
                                crate::agent::model_catalog::record_observed_reasoning_support(
                                    thinking_provider_id.as_deref(),
                                    &thinking_model,
                                );
                                if thinking_provider_id.is_none() {
                                    crate::agent::model_catalog::record_observed_reasoning_support(
                                        Some(&thinking_provider_name),
                                        &thinking_model,
                                    );
                                }
                                let json = json!({
                                    "choices": [{
                                        "delta": { "reasoning_content": text }
                                    }]
                                });
                                yield Ok(json);
                            },
                            LlmEvent::ToolCall(tool_call) => {
                                let idx = tool_call_index;
                                tool_call_index += 1;
                                let json = json!({
                                    "choices": [{
                                        "delta": {
                                            "tool_calls": [{
                                                "index": idx,
                                                "id": tool_call.id,
                                                "type": "function",
                                                "function": {
                                                    "name": tool_call.function.name,
                                                    "arguments": tool_call.function.arguments
                                                }
                                            }]
                                        }
                                    }]
                                });
                                yield Ok(json);
                            },
                            LlmEvent::Finish(reason) => {
                                let json = json!({
                                    "choices": [{
                                        "finish_reason": reason
                                    }]
                                });
                                yield Ok(json);
                            },
                            LlmEvent::UsageUpdate(usage) => {
                                yield Ok(json!({ "usage": legacy_usage_json(&usage) }));
                            },
                            LlmEvent::Error(msg) => {
                                yield Err(Box::new(std::io::Error::other(msg)) as Box<dyn std::error::Error + Send + Sync>);
                            }
                        }
                    },
                    Err(e) => {
                        yield Err(Box::new(e) as Box<dyn std::error::Error + Send + Sync>);
                    }
                }
            }
        });

        Ok(stream)
    }

    /// Convert a non-streaming StarResponse into a sequence of streamable
    /// JSON events, mirroring the format produced by the SSE adapter.
    /// Used by the non-streaming fallback in chat_stream.
    pub fn build_events_from_response(
        response: StarResponse,
    ) -> Vec<Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>>> {
        let mut events: Vec<Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>>> =
            Vec::new();
        for choice in &response.choices {
            if let Some(reasoning) = &choice.message.reasoning_content {
                if !reasoning.is_empty() {
                    events.push(Ok(json!({
                        "choices": [{
                            "delta": { "reasoning_content": reasoning }
                        }]
                    })));
                }
            }
            if let Some(content) = &choice.message.content {
                if !content.is_empty() {
                    events.push(Ok(json!({
                        "choices": [{
                            "delta": { "content": content }
                        }]
                    })));
                }
            }
            if let Some(tool_calls) = &choice.message.tool_calls {
                for (i, tc) in tool_calls.iter().enumerate() {
                    events.push(Ok(json!({
                        "choices": [{
                            "delta": {
                                "tool_calls": [{
                                    "index": i,
                                    "id": tc.id,
                                    "type": "function",
                                    "function": {
                                        "name": tc.function.name,
                                        "arguments": tc.function.arguments,
                                    }
                                }]
                            }
                        }]
                    })));
                }
            }
            events.push(Ok(json!({
                "choices": [{
                    "finish_reason": choice.finish_reason
                }]
            })));
        }
        if let Some(usage) = &response.usage {
            events.push(Ok(json!({ "usage": legacy_usage_json(usage) })));
        }
        events
    }

    #[cfg(test)]
    pub(crate) fn usage_json_for_test(usage: &crate::types::StarUsage) -> serde_json::Value {
        legacy_usage_json(usage)
    }

    pub async fn chat_completion_simple(
        &self,
        prompt: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let message = StarMessage::user(prompt.to_string());

        let response = self.chat(vec![message], None, None, None).await?;

        if let Some(choice) = response.choices.first() {
            if let Some(content) = &choice.message.content {
                return Ok(content.clone());
            }
        }

        Err("No content in response".into())
    }

    pub async fn list_models(&self) -> Result<Vec<crate::types::ModelInfo>, String> {
        let url = format!("{}/models", self.base_url.trim_end_matches('/'));

        // Detect provider from base URL
        let provider = self.detect_provider();

        logging::append_agent_log_line(&format!(
            " GET {} [Provider: {}, KeyPrefix: {}...]",
            url,
            provider,
            self.api_key.chars().take(8).collect::<String>()
        ));

        let mut req = self
            .http_client
            .get(&url)
            .header(HEADER_CONTENT_TYPE, CONTENT_TYPE_JSON);

        if !self.api_key.is_empty() && self.api_key != API_KEY_NOT_SET {
            // 自定义 Anthropic 网关也按用户选定的协议认证，不只识别官方域名。
            if !self.is_openai_compatible || self.base_url.contains(ANTHROPIC_API_URL_PATTERN) {
                req = req
                    .header(HEADER_X_API_KEY, &self.api_key)
                    .header(HEADER_ANTHROPIC_VERSION, ANTHROPIC_API_VERSION);
            } else {
                req = req.header(
                    HEADER_AUTHORIZATION,
                    format!("{}{}", BEARER_PREFIX, self.api_key),
                );
            }
        }

        let resp = req
            .send()
            .await
            .map_err(|e| format!("request error: {}", e))?;
        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();

        if !status.is_success() {
            return Err(format!(
                "status {} body {} [BaseURL: {}, KeyPrefix: {}...]",
                status,
                body_text,
                self.base_url,
                self.api_key.chars().take(8).collect::<String>()
            ));
        }

        let json: serde_json::Value = serde_json::from_str(&body_text)
            .map_err(|e| format!("parse error {}: {}", body_text, e))?;
        let models = json
            .get("data")
            .and_then(|d| d.as_array())
            .ok_or_else(|| "no data array".to_string())?;

        let model_infos: Vec<crate::types::ModelInfo> = models
            .iter()
            .filter_map(|m| {
                let id = m.get("id")?.as_str()?;
                let display_name = m.get("name").and_then(|n| n.as_str());

                // 尝试从 API 响应中提取上下文窗口大小
                // Anthropic: max_input_tokens
                // OpenAI-compatible 有 context_window 的提供商
                let context_window = parse_model_context_window(m);

                // provider 显式声明的能力优先，启发式只兜缺省
                let supports_reasoning = parse_model_supports_reasoning(m);
                let supported_efforts = parse_model_supported_efforts(m);
                let supports_thinking = supports_reasoning.unwrap_or_else(|| {
                    !supported_efforts.is_empty()
                        || crate::core::config::models::is_thinking_model(id)
                });

                let mut model_info = crate::types::ModelInfo::new(id, &provider);
                if let Some(name) = display_name {
                    model_info = model_info.with_display_name(name);
                }
                if let Some(ctx) = context_window {
                    model_info = model_info.with_context_window(ctx);
                }
                if let Some(out) = parse_model_max_output_tokens(m) {
                    model_info = model_info.with_max_output_tokens(out);
                }
                if let Some(reasoning) = supports_reasoning {
                    model_info = model_info.with_supports_reasoning(reasoning);
                }
                if !supported_efforts.is_empty() {
                    model_info = model_info.with_supported_efforts(supported_efforts);
                }
                model_info = model_info.with_supports_thinking(supports_thinking);
                Some(model_info)
            })
            .collect();

        if model_infos.is_empty() {
            Err("data array empty".to_string())
        } else {
            Ok(model_infos)
        }
    }

    /// Detect provider name from base URL
    fn detect_provider(&self) -> String {
        // Zen 下一个 provider 承载多种协议，显示真实网关名而不是内部的兼容客户端名。
        if crate::core::config::providers::is_opencode_zen(
            self.provider_id.as_deref(),
            &self.base_url,
        ) {
            return "OpenCode Zen".to_string();
        }
        match &self.provider {
            LlmProvider::OpenAi => "OpenAI".to_string(),
            LlmProvider::Anthropic => "Anthropic".to_string(),
            LlmProvider::DeepSeek => "DeepSeek".to_string(),
            LlmProvider::MiniMax => "MiniMax".to_string(),
            LlmProvider::Xiaomi => "Xiaomi".to_string(),
            LlmProvider::Mock => "Mock".to_string(),
            LlmProvider::Custom(name) => name.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{infer_provider, parse_model_context_window, provider_env_id, StarClient};
    use crate::core::config::providers::api_key_env_candidates;
    use crate::core::config::providers::OPENCODE_ZEN_BASE_URL as ZEN_BASE_URL;
    use crate::llm::{LlmClient, LlmError, LlmEvent, LlmRequestOptions};
    use crate::types::{
        StarChoice, StarMessage, StarResponse, StarTool, StarUsage, ThinkingEffort,
    };
    use futures::Stream;
    use serde_json::json;
    use std::pin::Pin;

    // ── 受控替身：记录流式与非流式各自收到的 options ──────────────

    /// 记录每次调用收到的 `LlmRequestOptions` 的替身。
    ///
    /// 流式**故意失败**（非终止类错误），非流式**故意成功** —— 这样
    /// `StarClient::chat_stream` 的非流式 fallback 分支一定会被走到，
    /// 我们就能断言两次调用拿到的是**同一份** options。
    ///
    /// 为什么不用真实 provider：`RigAdapter::chat_stream_events` 只要把流
    /// 建起来就返回 Ok，fallback 分支在真实链路上几乎不可复现。所以这条
    /// 测试**不声称**"真实 provider 的 SSE 错误会触发入口 fallback"，
    /// 它证明的是入口的 fallback 路径**传递**同一份 options。
    #[derive(Debug)]
    struct RecordingClient {
        seen: std::sync::Arc<std::sync::Mutex<Vec<Option<ThinkingEffort>>>>,
        /// 流式调用发生时顺手改掉全局会话档位 —— 模拟"用户在这两次请求
        /// 之间按了 `/effort`"。用来证明入口冻结的是**这一次回答**的档位，
        /// 而不是每次请求各读一次全局。
        flip_global_effort_on_stream: bool,
    }

    impl RecordingClient {
        fn new() -> (
            Self,
            std::sync::Arc<std::sync::Mutex<Vec<Option<ThinkingEffort>>>>,
        ) {
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            (
                Self {
                    seen: seen.clone(),
                    flip_global_effort_on_stream: false,
                },
                seen,
            )
        }

        fn flipping_global_effort_on_stream(
            self,
        ) -> (
            Self,
            std::sync::Arc<std::sync::Mutex<Vec<Option<ThinkingEffort>>>>,
        ) {
            let seen = self.seen.clone();
            (
                Self {
                    flip_global_effort_on_stream: true,
                    ..self
                },
                seen,
            )
        }

        fn record(&self, options: &LlmRequestOptions) {
            self.seen
                .lock()
                .expect("记录锁")
                .push(options.thinking_effort.clone());
        }
    }

    #[async_trait::async_trait]
    impl LlmClient for RecordingClient {
        async fn chat_completion(
            &self,
            _messages: Vec<StarMessage>,
            _tools: Option<Vec<StarTool>>,
        ) -> Result<StarResponse, Box<dyn std::error::Error + Send + Sync>> {
            Ok(StarResponse {
                choices: vec![StarChoice {
                    message: StarMessage::assistant("fallback answer"),
                    finish_reason: "stop".to_string(),
                }],
                usage: None,
            })
        }

        async fn chat_completion_with_options(
            &self,
            messages: Vec<StarMessage>,
            tools: Option<Vec<StarTool>>,
            options: &LlmRequestOptions,
        ) -> Result<StarResponse, Box<dyn std::error::Error + Send + Sync>> {
            self.record(options);
            self.chat_completion(messages, tools).await
        }

        async fn chat_stream_events(
            &self,
            _messages: Vec<StarMessage>,
            _tools: Option<Vec<StarTool>>,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, LlmError>> + Send + Sync>>, LlmError>
        {
            Err(LlmError::ProviderError(
                "connection reset by peer".to_string(),
            ))
        }

        async fn chat_stream_events_with_options(
            &self,
            _messages: Vec<StarMessage>,
            _tools: Option<Vec<StarTool>>,
            options: &LlmRequestOptions,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, LlmError>> + Send + Sync>>, LlmError>
        {
            self.record(options);
            if self.flip_global_effort_on_stream {
                // 模拟"用户在流式请求与 fallback 之间改了 /effort"。
                crate::llm::thinking::set_session_effort(&ThinkingEffort::Low);
            }
            // 网络类错误（非终止类）→ 入口会走非流式 fallback。
            Err(LlmError::NetworkError(
                "connection reset by peer".to_string(),
            ))
        }

        fn get_model_info(&self) -> Option<crate::llm::ModelInfo> {
            None
        }
    }

    /// fallback 的非流式请求必须拿到与流式请求**同一份** options。
    ///
    /// 回归的形状：入口曾在流式失败后用"重新解析的全局档位"发非流式
    /// fallback，于是同一次回答的两个请求带不同档位 —— 用户看到的思考
    /// 深度与实际请求不一致。
    #[tokio::test]
    async fn stream_and_its_non_streaming_fallback_share_the_same_options() {
        use futures::StreamExt;

        let (recorder, seen) = RecordingClient::new();
        let client = StarClient::new(
            "test-key",
            Some("gpt-4o".to_string()),
            Some("https://example.invalid/v1".to_string()),
            Some(true),
            None,
        )
        .with_inner_for_test(Box::new(recorder));

        let options = LlmRequestOptions {
            thinking_effort: Some(ThinkingEffort::High),
        };
        let mut stream = client
            .chat_stream_with_options(vec![StarMessage::user("hi")], None, None, None, &options)
            .await
            .expect("流式入口应返回降级流而不是错误");

        // 把降级流读完，确保 fallback 分支真的跑完了。
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event.expect("降级流不应有错误事件"));
        }
        assert!(
            !events.is_empty(),
            "降级流应至少产出一条事件（fallback 生效）"
        );

        let recorded = seen.lock().expect("记录锁").clone();
        assert_eq!(
            recorded.len(),
            2,
            "应当恰好记录两次调用（流式 + 非流式 fallback）: {recorded:?}"
        );
        assert_eq!(
            recorded[0], recorded[1],
            "流式与 fallback 必须带同一份 options: {recorded:?}"
        );
        assert_eq!(
            recorded[0],
            Some(ThinkingEffort::High),
            "options 必须原样传到 provider 层: {recorded:?}"
        );
    }

    /// 显式 `Off` 不能被"没指定"吃掉：入口冻结后必须是 `Some(Off)`，
    /// 且流式与 fallback 都是它。
    #[tokio::test]
    async fn explicit_off_survives_to_the_provider_layer() {
        use futures::StreamExt;

        let (recorder, seen) = RecordingClient::new();
        let client = StarClient::new(
            "test-key",
            Some("gpt-4o".to_string()),
            Some("https://example.invalid/v1".to_string()),
            Some(true),
            None,
        )
        .with_inner_for_test(Box::new(recorder));

        let options = LlmRequestOptions {
            thinking_effort: Some(ThinkingEffort::Off),
        };
        let mut stream = client
            .chat_stream_with_options(vec![StarMessage::user("hi")], None, None, None, &options)
            .await
            .expect("流式入口应返回降级流");
        while let Some(event) = stream.next().await {
            let _ = event;
        }

        let recorded = seen.lock().expect("记录锁").clone();
        assert_eq!(recorded.len(), 2, "应当记录两次调用: {recorded:?}");
        for effort in &recorded {
            assert_eq!(
                *effort,
                Some(ThinkingEffort::Off),
                "显式 Off 必须原样传到 provider 层，不能退化成缺省: {recorded:?}"
            );
        }
    }

    /// 没指定档位时，入口冻结一次并让两次调用共用它。
    ///
    /// 替身在**流式调用时**把全局会话档位从 High 改成 Low —— 如果 fallback
    /// 那一侧是"重新读全局"而不是"复用入口冻结的那份"，它就会拿到 Low，
    /// 断言即失败。这正是本次要防的回归形状。
    #[tokio::test]
    async fn unspecified_effort_is_frozen_once_for_the_whole_turn() {
        use futures::StreamExt;

        let (recorder, _) = RecordingClient::new();
        let (recorder, seen) = recorder.flipping_global_effort_on_stream();
        let client = StarClient::new(
            "test-key",
            Some("gpt-4o".to_string()),
            Some("https://example.invalid/v1".to_string()),
            Some(true),
            None,
        )
        .with_inner_for_test(Box::new(recorder));

        let _effort_guard = crate::llm::thinking::TestEffortGuard::new(&ThinkingEffort::High);

        let mut stream = client
            .chat_stream_with_options(
                vec![StarMessage::user("hi")],
                None,
                None,
                None,
                &LlmRequestOptions::default(),
            )
            .await
            .expect("流式入口应返回降级流");
        while let Some(event) = stream.next().await {
            let _ = event;
        }
        let recorded = seen.lock().expect("记录锁").clone();
        assert_eq!(recorded.len(), 2, "应当记录两次调用: {recorded:?}");
        for effort in &recorded {
            assert_eq!(
                *effort,
                Some(ThinkingEffort::High),
                "本次回答的档位应在开始时冻结（中途改全局不能影响它）: {recorded:?}"
            );
        }
    }

    #[test]
    fn parses_supported_model_context_window_fields() {
        assert_eq!(
            parse_model_context_window(&json!({ "max_input_tokens": 1_000_000 })),
            Some(1_000_000)
        );
        assert_eq!(
            parse_model_context_window(&json!({ "context_window": 200_000 })),
            Some(200_000)
        );
        assert_eq!(
            parse_model_context_window(&json!({ "contextWindow": 128_000 })),
            Some(128_000)
        );
    }

    #[test]
    fn ignores_invalid_model_context_window_values() {
        assert_eq!(
            parse_model_context_window(&json!({ "max_input_tokens": 0 })),
            None
        );
        assert_eq!(
            parse_model_context_window(&json!({ "context_window": "200000" })),
            None
        );
        assert_eq!(
            parse_model_context_window(&json!({ "contextWindow": u64::from(u32::MAX) + 1 })),
            None
        );
    }

    // ── /models 能力字段的解析：两套大小写并存，声明值优先 ──

    #[test]
    fn parses_max_output_tokens_from_both_capitalizations() {
        use super::parse_model_max_output_tokens;
        assert_eq!(
            parse_model_max_output_tokens(&json!({ "max_output_tokens": 131_072 })),
            Some(131_072)
        );
        assert_eq!(
            parse_model_max_output_tokens(&json!({ "maxOutputTokens": 65_536 })),
            Some(65_536)
        );
        assert_eq!(parse_model_max_output_tokens(&json!({})), None);
        assert_eq!(
            parse_model_max_output_tokens(&json!({ "max_output_tokens": 0 })),
            None
        );
    }

    #[test]
    fn parses_declared_reasoning_capaibility() {
        use super::{parse_model_supported_efforts, parse_model_supports_reasoning};
        // OpenRouter / 网关系：reasoning 是裸 bool
        assert_eq!(
            parse_model_supports_reasoning(&json!({ "reasoning": true })),
            Some(true)
        );
        // camelCase 变体
        assert_eq!(
            parse_model_supports_reasoning(&json!({ "supportsReasoning": true })),
            Some(true)
        );
        // 显式 false 也要收 —— 声明优先于启发式
        assert_eq!(
            parse_model_supports_reasoning(&json!({ "reasoning": false })),
            Some(false)
        );
        assert_eq!(parse_model_supports_reasoning(&json!({})), None);

        // 档位：字符串数组与对象数组两种形状
        assert_eq!(
            parse_model_supported_efforts(&json!({
                "supported_reasoning_levels": ["low", "high", "max"]
            })),
            vec!["low", "high", "max"]
        );
        assert_eq!(
            parse_model_supported_efforts(&json!({
                "reasoning_levels": [{ "effort": "low" }, { "effort": "max" }]
            })),
            vec!["low", "max"]
        );
        assert!(parse_model_supported_efforts(&json!({})).is_empty());
    }

    #[test]
    fn real_gateway_models_payload_yields_declared_capabilities() {
        // 实测网关返回的真实形状（shape 而非任何特定站点）：
        // `reasoning` 裸 bool + `supported_reasoning_levels` 对象数组 + snake_case token 字段。
        let model = json!({
            "id": "some/aggregated-model",
            "max_input_tokens": 1048576,
            "max_output_tokens": 131072,
            "reasoning": true,
            "supported_reasoning_levels": [{"effort":"low"},{"effort":"high"},{"effort":"max"}]
        });
        use super::{
            parse_model_context_window, parse_model_max_output_tokens,
            parse_model_supported_efforts, parse_model_supports_reasoning,
        };
        assert_eq!(parse_model_context_window(&model), Some(1_048_576));
        assert_eq!(parse_model_max_output_tokens(&model), Some(131_072));
        assert_eq!(parse_model_supports_reasoning(&model), Some(true));
        assert_eq!(
            parse_model_supported_efforts(&model),
            vec!["low", "high", "max"]
        );
    }

    #[test]
    fn cache_telemetry_is_preserved_in_legacy_usage_json() {
        let usage = StarUsage {
            prompt_tokens: 100,
            completion_tokens: 20,
            total_tokens: 120,
            cache_read_tokens: 80,
            cache_creation_tokens: 40,
            cache_telemetry_reported: true,
        };
        let json = StarClient::usage_json_for_test(&usage);

        assert_eq!(json["cache_read_tokens"], 80);
        assert_eq!(json["cache_creation_tokens"], 40);
        assert_eq!(json["cache_telemetry_reported"], true);
    }

    #[test]
    fn legacy_usage_json_omits_unreported_cache_counters() {
        let usage = StarUsage {
            prompt_tokens: 100,
            completion_tokens: 20,
            total_tokens: 120,
            cache_read_tokens: 80,
            cache_creation_tokens: 40,
            ..Default::default()
        };
        let json = StarClient::usage_json_for_test(&usage);

        assert!(json.get("cache_read_tokens").is_none());
        assert!(json.get("cache_creation_tokens").is_none());
        assert!(json.get("cache_telemetry_reported").is_none());
    }

    #[test]
    fn zen_models_route_to_anthropic_protocol_by_name() {
        use crate::llm::LlmProvider;
        // 只靠 URL 推断的话，opencode.ai/zen 会被当成普通兼容网关，
        // claude-* 就会被错发到 /chat/completions。
        for m in ["claude-sonnet-5-5", "qwen3.5-plus"] {
            assert_eq!(
                infer_provider(m, ZEN_BASE_URL, false, Some("opencode")),
                LlmProvider::Anthropic,
                "model {m} must use the Anthropic protocol"
            );
        }
    }

    #[tokio::test]
    async fn list_models_uses_configured_protocol_and_preserves_upstream_order() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for openai in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let mut chunk = [0; 4096];
                    let count = socket.read(&mut chunk).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&chunk[..count]);
                }
                let body = r#"{"data":[{"id":"zeta"},{"id":"alpha"}]}"#;
                socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body).as_bytes()).await.unwrap();
                String::from_utf8(request).unwrap().to_lowercase()
            });
            let mut client = StarClient::new(
                "local-discovery-key",
                None,
                Some(format!("http://{address}/v1")),
                Some(openai),
                Some("discovery-test".into()),
            );
            // 不受运行测试的机器上的认证环境变量影响。
            client.api_key = "local-discovery-key".into();
            let models =
                tokio::time::timeout(std::time::Duration::from_secs(5), client.list_models())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(
                models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
                ["zeta", "alpha"]
            );
            let request = server.await.unwrap();
            assert!(request.starts_with("get /v1/models "));
            if openai {
                assert!(request.contains("authorization: bearer local-discovery-key"));
                assert!(!request.contains("x-api-key:"));
            } else {
                assert!(request.contains("x-api-key: local-discovery-key"));
                assert!(request.contains("anthropic-version:"));
                assert!(!request.contains("authorization:"));
            }
        }
    }

    #[tokio::test]
    async fn image_attachment_vision_bridge_sends_bytes_and_caches_observations() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let body = loop {
                let mut chunk = [0; 4096];
                let count = socket.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                request.extend_from_slice(&chunk[..count]);
                if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..end]);
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().unwrap())
                        })
                        .unwrap();
                    if request.len() >= end + 4 + length {
                        break serde_json::from_slice::<serde_json::Value>(
                            &request[end + 4..end + 4 + length],
                        )
                        .unwrap();
                    }
                }
            };
            let response = r#"{"id":"1","object":"chat.completion","created":1,"model":"vision-model","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"The screenshot contains a red error label."}}]}"#;
            socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", response.len(), response).as_bytes()).await.unwrap();
            body
        });
        let client = StarClient::new(
            "local-test-key",
            Some("text-model".into()),
            Some(format!("http://{address}/v1")),
            Some(true),
            Some("local".into()),
        );
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let image = crate::types::ImageAttachment::from_bytes(png.get_ref()).unwrap();
        let mut message = StarMessage::user("What does the red label say?");
        message.images.push(image.clone());
        let original = vec![message];
        let mut prepared = original.clone();
        let config = r#"{"local/text-model":"vision-model"}"#;
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.prepare_image_messages_with_config(&mut prepared, "text-model", config),
        )
        .await
        .unwrap()
        .unwrap();
        let request = server.await.unwrap();
        assert_eq!(request["model"], "vision-model");
        let parts = request["messages"][0]["content"].as_array().unwrap();
        assert!(parts.iter().any(|part| part["text"]
            .as_str()
            .is_some_and(|text| text.contains("What does the red label say?"))));
        assert!(parts.iter().any(
            |part| part["image_url"]["url"] == format!("data:image/png;base64,{}", image.data)
        ));
        assert!(prepared[0].images.is_empty());
        assert!(prepared[0]
            .content
            .as_ref()
            .unwrap()
            .contains("red error label"));
        assert_eq!(original[0].images, vec![image]);
        let mut again = original;
        client
            .prepare_image_messages_with_config(&mut again, "text-model", config)
            .await
            .unwrap();
        assert_eq!(again[0].content, prepared[0].content);
    }

    #[tokio::test]
    async fn probe_rig_omits_auth_header_when_key_is_placeholder() {
        // OpenCode Zen 的 `space-bunny-free` 实测在**完全不带** Authorization 头时
        // 返回 200，而带占位/无效 key 时返回 401。所以必须确认 rig 在我们没有
        // 真实 key 时不会自己塞一个 `Bearer API_KEY_NOT_SET` 出去。
        //
        // 用本地 mock server 回显请求头，直接观察真实行为。
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;

        fn spawn_probe_server() -> (String, mpsc::Receiver<Option<String>>) {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().unwrap();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                while let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 16384];
                    let Ok(n) = stream.read(&mut buf) else {
                        continue;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let auth = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("authorization"))
                        .map(|l| l.trim().to_string());
                    let _ = tx.send(auth);
                    let body = r#"{"id":"1","object":"chat.completion","created":1,"model":"m","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            (format!("http://{}/v1", addr), rx)
        }

        for (label, key) in [
            ("EMPTY_KEY", ""),
            ("PLACEHOLDER_KEY", crate::llm::API_KEY_NOT_SET),
            ("REAL_KEY", "sk-real-looking-key"),
        ] {
            let (base, rx) = spawn_probe_server();
            let adapter = crate::llm::rig_adapter::RigAdapter::openai_compatible(
                key.to_string(),
                "m".to_string(),
                base.clone(),
                "probe".to_string(),
            );
            {
                use crate::llm::LlmClient as _;
                let _ = adapter
                    .chat_completion(vec![StarMessage::user("hi")], None)
                    .await;
            }
            let observed = rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap_or(None);
            println!("PROBE[{label}] authorization = {observed:?}");
        }

        // rig 总会带上 Authorization 头（哪怕值是空的）—— 这正是下面那条
        // 降级规则存在的原因：占位符原样发出去会让免费模型 401。
        let (base, rx) = spawn_probe_server();
        let adapter = crate::llm::rig_adapter::RigAdapter::openai_compatible(
            crate::llm::API_KEY_NOT_SET.to_string(),
            "m".to_string(),
            base,
            "probe".to_string(),
        );
        {
            use crate::llm::LlmClient as _;
            let _ = adapter
                .chat_completion(vec![StarMessage::user("hi")], None)
                .await;
        }
        let observed = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap_or(None);
        // 头名大小写由 HTTP 实现决定（hyper 在 Linux 上统一小写，Windows 上保留原样），
        // 这里只关心"发出去的是不是降级后的占位符"，所以两边都小写再比。
        let observed = observed.map(|s| s.to_lowercase());
        assert_eq!(
            observed.as_deref(),
            Some("authorization: bearer api_key_not_set"),
            "placeholder keys must be demoted before reaching rig — \
             Zen rejects them with 401 and that would break free models"
        );
    }

    #[test]
    fn zen_without_a_key_sends_public() {
        // 免费档要求固定公共令牌 `public`：无 key 时必须规范成它，否则空/占位符
        // Bearer 会被 Zen 判成 403。
        let c = StarClient::new(
            crate::llm::API_KEY_NOT_SET,
            Some("space-bunny-free".to_string()),
            Some(ZEN_BASE_URL.to_string()),
            Some(false),
            Some("opencode".to_string()),
        );
        assert_eq!(c.upstream_api_key(), "public");
    }

    #[test]
    fn zen_keeps_a_real_key_when_one_is_configured() {
        let c = StarClient::new(
            "sk-real-key",
            Some("deepseek-v4-pro".to_string()),
            Some(ZEN_BASE_URL.to_string()),
            Some(false),
            Some("opencode".to_string()),
        );
        assert_eq!(c.upstream_api_key(), "sk-real-key");
    }

    #[test]
    fn non_zen_providers_keep_the_placeholder_untouched() {
        // 只有 Zen 需要降级 —— 其它 provider 仍然依赖占位符来提示"没配 key"。
        let c = StarClient::new(
            crate::llm::API_KEY_NOT_SET,
            Some("gpt-4o".to_string()),
            Some("https://api.openai.com/v1".to_string()),
            Some(false),
            Some("openai".to_string()),
        );
        assert_eq!(c.upstream_api_key(), crate::llm::API_KEY_NOT_SET);
    }

    /// OpenRouter 上的模型名带 `厂商/` 前缀，绝不能被关键词推断路由到官方 SDK
    /// 分支 —— 那些分支不传 base_url，请求会飞到厂商官方地址。
    #[test]
    fn openrouter_keeps_its_gateway_even_for_vendor_prefixed_models() {
        use crate::llm::LlmProvider;
        const OR: &str = "https://openrouter.ai/api/v1";
        // 三个都含别家关键词：deepseek / anthropic / minimax。
        for model in [
            "deepseek/deepseek-r1",
            "anthropic/claude-sonnet-4.5",
            "minimax/minimax-m2",
            "meta-llama/llama-3.3-70b-instruct",
        ] {
            assert_eq!(
                infer_provider(model, OR, false, Some("openrouter")),
                LlmProvider::Custom("openai-compatible".to_string()),
                "model {model} must stay on the OpenRouter gateway"
            );
        }
    }

    #[test]
    fn zen_chat_models_route_to_openai_compatible() {
        use crate::llm::LlmProvider;
        for m in [
            "deepseek-v4-pro",
            "glm-5.3",
            "space-bunny-free",
            "qwen3.8-max",
        ] {
            assert_eq!(
                infer_provider(m, ZEN_BASE_URL, false, Some("opencode")),
                LlmProvider::Custom("openai-compatible".to_string()),
                "model {m} must use chat/completions"
            );
        }
    }

    #[test]
    fn zen_routing_wins_over_the_openai_compatible_flag() {
        use crate::llm::LlmProvider;
        // 用户勾了"OpenAI 兼容"也不能把 claude-* 锁到 chat/completions。
        assert_eq!(
            infer_provider("claude-opus-5", ZEN_BASE_URL, true, Some("opencode")),
            LlmProvider::Anthropic
        );
    }

    #[test]
    fn zen_routing_also_triggers_from_a_hand_written_base_url() {
        use crate::llm::LlmProvider;
        // provider_id 缺失时靠 base_url 识别。
        assert_eq!(
            infer_provider("claude-haiku-4-5", ZEN_BASE_URL, false, None),
            LlmProvider::Anthropic
        );
    }

    #[test]
    fn zen_key_never_falls_back_to_anthropic_env() {
        // Zen 的 claude-* 用的是 Zen 的 key，不能去读 ANTHROPIC_API_KEY。
        let pid = provider_env_id(
            &crate::llm::LlmProvider::Anthropic,
            ZEN_BASE_URL,
            Some("opencode"),
        );
        assert_eq!(pid, Some("opencode"));
        // 非 Zen 场景保持原样。
        assert_eq!(
            provider_env_id(
                &crate::llm::LlmProvider::Anthropic,
                "https://api.anthropic.com/v1",
                Some("anthropic"),
            ),
            Some("anthropic")
        );
    }

    /// OpenRouter 的 key 要从 `OPENROUTER_API_KEY` 解析，不能因为它走通用
    /// 兼容客户端就退化成"读不到任何环境变量"。
    #[test]
    fn openrouter_resolves_its_own_key_env() {
        let pid = provider_env_id(
            &crate::llm::LlmProvider::Custom("openai-compatible".to_string()),
            "https://openrouter.ai/api/v1",
            Some("openrouter"),
        );
        assert_eq!(pid, Some("openrouter"));
        assert!(api_key_env_candidates("openrouter").contains(&"OPENROUTER_API_KEY"));
    }

    #[test]
    fn non_zen_providers_keep_their_existing_routing() {
        use crate::llm::LlmProvider;
        // 回归保护：Zen 的接入不能改变其它 provider 的推断结果。
        assert_eq!(
            infer_provider("gpt-4o", "https://api.openai.com/v1", false, Some("openai")),
            LlmProvider::OpenAi
        );
        assert_eq!(
            infer_provider(
                "claude-sonnet-4-5",
                "https://api.anthropic.com/v1",
                false,
                Some("anthropic")
            ),
            LlmProvider::Anthropic
        );
        assert_eq!(
            infer_provider("deepseek-chat", "https://api.deepseek.com/v1", false, None),
            LlmProvider::DeepSeek
        );
        // 用户手填的第三方 Anthropic 兼容网关仍走 Custom("anthropic-compatible")。
        assert_eq!(
            infer_provider(
                "m",
                "https://my-proxy.example.com",
                false,
                Some("anthropic-compatible")
            ),
            LlmProvider::Custom("anthropic-compatible".to_string())
        );
    }

    /// 显式配置的自定义 base_url 优先于模型名关键词：模型名含 deepseek 也不能
    /// 被推断成官方 DeepSeek SDK，否则会丢掉 base_url 并改读 DEEPSEEK_API_KEY。
    #[test]
    fn custom_base_url_with_deepseek_model_keeps_compatible_protocol() {
        use crate::llm::LlmProvider;
        let custom_url = "https://gw.example.com/v1";
        for model in ["deepseek-chat", "deepseek-r1", "my-deepseek-proxy-model"] {
            let provider = infer_provider(model, custom_url, false, None);
            assert_eq!(
                provider,
                LlmProvider::Custom("openai-compatible".to_string()),
                "model {model} on a custom endpoint must stay on the configured gateway"
            );
            assert_eq!(
                provider_env_id(&provider, custom_url, None),
                None,
                "custom endpoint must not bind provider env vars (DEEPSEEK_API_KEY etc.)"
            );
        }
        // 缺少 type 的旧自定义 provider（provider_id 未注册、base_url 显式）同样保持兼容协议。
        let provider = infer_provider("deepseek-chat", custom_url, false, Some("legacy-gateway"));
        assert_eq!(
            provider,
            LlmProvider::Custom("openai-compatible".to_string())
        );
        assert_eq!(
            provider_env_id(&provider, custom_url, Some("legacy-gateway")),
            None
        );
    }

    /// 内建 provider id 是显式归属，模型名关键词不能把它改成别家 SDK。
    #[test]
    fn builtin_provider_id_wins_over_model_name_keywords() {
        use crate::llm::LlmProvider;
        assert_eq!(
            infer_provider(
                "deepseek-r1-distill-qwen",
                "https://api.openai.com/v1",
                false,
                Some("openai")
            ),
            LlmProvider::OpenAi
        );
        assert_eq!(
            infer_provider(
                "claude-sonnet-4-5",
                "https://api.groq.com/openai/v1",
                false,
                Some("groq")
            ),
            LlmProvider::Custom("openai-compatible".to_string())
        );
    }

    /// 回归：自定义 base_url + 模型名含 deepseek 时，即便 shell 里导出了
    /// DEEPSEEK_API_KEY，也不能改用那把凭证。
    #[test]
    fn custom_endpoint_deepseek_model_does_not_use_deepseek_env_key() {
        // guard 先摘掉真实环境变量，drop 时恢复；测试自己注入 DEEPSEEK_API_KEY。
        let _env =
            crate::core::config::providers::ScopedApiKeyEnvRemoval::new(&["deepseek".to_string()]);
        std::env::set_var("DEEPSEEK_API_KEY", "sk-wrong-deepseek-env");
        let client = StarClient::new(
            "sk-my-gateway-key",
            Some("deepseek-chat".to_string()),
            Some("https://gw.example.com/v1".to_string()),
            None,
            Some("legacy-gateway".to_string()),
        );
        std::env::remove_var("DEEPSEEK_API_KEY");

        assert_eq!(client.api_key, "sk-my-gateway-key");
        assert_eq!(client.provider_env_id, None);
        assert_eq!(client.api_key_source.as_deref(), Some("configured"));
    }

    #[test]
    fn fallback_events_preserve_reported_zero_cache_telemetry() {
        let response = StarResponse {
            choices: vec![StarChoice {
                message: StarMessage::assistant("done"),
                finish_reason: "stop".to_string(),
            }],
            usage: Some(StarUsage {
                prompt_tokens: 100,
                completion_tokens: 20,
                total_tokens: 120,
                cache_telemetry_reported: true,
                ..Default::default()
            }),
        };
        let events = StarClient::build_events_from_response(response);
        let usage = events
            .last()
            .expect("usage event")
            .as_ref()
            .expect("valid event")
            .get("usage")
            .expect("usage payload");

        assert_eq!(usage["cache_read_tokens"], 0);
        assert_eq!(usage["cache_creation_tokens"], 0);
        assert_eq!(usage["cache_telemetry_reported"], true);
    }

    /// thinking 判定必须单调：一次「没带 reasoning」的响应不能把它打回 false。
    ///
    /// 这个值经 `supports_thinking()` 决定 system prompt 里 `is_thinking_model`
    /// 分支渲染哪一句，而前缀缓存下一字节变化就让整段 ~4 万字符重算。
    #[test]
    fn thinking_detection_never_downgrades() {
        let c = StarClient::new(
            "k",
            Some("gpt-4o".to_string()),
            Some("https://example.invalid/v1".to_string()),
            Some(false),
            Some("client-thinking-detection-test".to_string()),
        );

        // 未探测过：回落到按模型名判断（gpt-4o 非 thinking）。
        assert!(!c.supports_thinking());

        // 一次「没有 reasoning」的响应不应写入任何值 —— 缺失不是能力证据。
        c.update_thinking_detection(false);
        assert!(!c.supports_thinking(), "缺失的弱证据不应改变判定");

        // 出现 reasoning：升级为 true。
        c.update_thinking_detection(true);
        assert!(c.supports_thinking());

        // 此后任何「没有 reasoning」都不能降级。
        c.update_thinking_detection(false);
        c.update_thinking_detection(false);
        assert!(c.supports_thinking(), "已确认的能力不能被后续响应打回");
    }

    /// 换模型是合法的降级场景：`reset_thinking_detection` 必须照常清空。
    #[test]
    fn thinking_detection_resets_on_model_change() {
        let mut c = StarClient::new(
            "k",
            Some("gpt-4o".to_string()),
            Some("https://example.invalid/v1".to_string()),
            Some(false),
            Some("client-thinking-reset-test".to_string()),
        );
        c.update_thinking_detection(true);
        assert!(c.supports_thinking());

        c.set_model("gpt-4o-mini");
        assert!(!c.supports_thinking(), "换模型后应回到按名字判断");
    }

    #[test]
    fn observed_reasoning_overrides_a_stale_negative_catalog_declaration() {
        let provider_id = "client-runtime-observation-provider";
        let model = "client-runtime-observation-model";
        crate::agent::model_catalog::for_testing_seed_reasoning_capability(
            Some(provider_id),
            model,
            false,
            Vec::new(),
        );
        let c = StarClient::new(
            "k",
            Some(model.to_string()),
            Some("http://127.0.0.1:1/v1".to_string()),
            Some(true),
            Some(provider_id.to_string()),
        );
        let profile = crate::llm::thinking::ProviderProfile {
            kind: crate::llm::thinking::ProviderKind::Compatible,
            model,
            base_url: Some("http://127.0.0.1:1/v1"),
            provider_name: Some("openai-compatible"),
            provider_id: Some(provider_id),
        };
        assert!(crate::llm::thinking::thinking_params(
            &profile,
            &crate::types::ThinkingEffort::Low
        )
        .is_empty());

        c.update_thinking_detection(true);
        assert!(!crate::llm::thinking::thinking_params(
            &profile,
            &crate::types::ThinkingEffort::Low
        )
        .is_empty());
        assert!(
            crate::agent::model_catalog::reasoning_capability_for_keys(
                &["another-provider", "openai-compatible"],
                model,
            )
            .is_none(),
            "runtime observation must stay scoped to the observed provider"
        );

        // A later stale `/models` refresh must not erase the positive evidence.
        crate::agent::model_catalog::update_context_window_cache(
            Some(provider_id),
            &[crate::types::ModelInfo::new(model, "openai-compatible")
                .with_supports_reasoning(false)],
        );
        assert_eq!(
            crate::llm::thinking::thinking_params(&profile, &crate::types::ThinkingEffort::Low)
                .extra["reasoning_effort"],
            "low"
        );
    }
}

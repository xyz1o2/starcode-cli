//! 思考力度（thinking effort）→ 各家 provider 的请求参数。
//!
//! ## 为什么需要这个模块
//!
//! UI 侧的档位（`ChatState::thinking_effort`，来自 Alt+T / `/effort` /
//! 命令面板）以前只是个显示项：改完写进 `~/.star/settings.json`，欢迎抬头
//! 和状态栏也跟着变，但没有任何路径把它送进请求 —— 唯一读它的地方是
//! `rig_adapter::build_request` 里的 `STAR_THINKING_EFFORT` 环境变量，而
//! 全仓没有代码设置这个变量。本模块补上会话级存放点
//! （[`set_session_effort`] / [`current_effort`]），并把档位翻译成各家
//! provider 真正认识的字段。
//!
//! ## 为什么要分方言（dialect）
//!
//! rig 的 `CompletionRequest::additional_params` 是 `#[serde(flatten)]`，
//! 里面的 key 会原样出现在请求体顶层。所以"把 reasoning_effort、thinking、
//! reasoning 三个字段一起发出去，谁认识谁生效"是错的：严格的服务端
//! （Anthropic 官方、NVIDIA NIM 等）看到不认识的字段直接 400。这里按
//! provider + 模型名只挑**一种**方言发。
//!
//! ## `Off` 的语义
//!
//! `Off` 一律不发字段（= 用服务端默认），只有字段名明确的国内厂商方言
//! （Qwen / 智谱 / 火山）才发显式关闭 —— 对未知的兼容端点来说，多发一个
//! 字段导致整轮 400 比"思考没关掉"更糟。
//!
//! 自动判断猜错时用 `STAR_THINKING_DIALECT` 强制指定方言，
//! `STAR_THINKING_EFFORT` 仍然作为没设过会话档位时的默认值。

mod auto_effort;
pub use auto_effort::resolve_effort_for_request;

use crate::types::ThinkingEffort;
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicU8, Ordering};

/// 手动指定思考参数方言，取值见 [`parse_dialect`]。
pub const ENV_STAR_THINKING_DIALECT: &str = "STAR_THINKING_DIALECT";

/// 会话级思考力度。`UNSET` 表示本进程没设过，回落到
/// `STAR_THINKING_EFFORT`。写入方是 `runtime::control_requests`
/// 处理 `AgentRequest::SetThinkingEffort` 时，读取方是构造请求时。
static SESSION_EFFORT: AtomicU8 = AtomicU8::new(UNSET);

/// **本轮**思考力度（skill 的 `effort` frontmatter 字段）。
///
/// 与 `SESSION_EFFORT` 的区别是**生命周期**：
/// - `SESSION_EFFORT` = 整个会话（用户 `/effort` 选的）
/// - `TURN_EFFORT` = 只到下一条用户消息为止
///
/// 语义：作用范围是当前回合的剩余部分，
/// "Effort level for the rest of the current turn. Overrides the session
/// 覆盖会话级力度，但不覆盖进程级的环境变量设置。
///
/// 写方是 skill 执行；清空在下一条用户消息开始时（与 `allowed-tools`
/// 的 per-turn 表同一个时机）。
static TURN_EFFORT: AtomicU8 = AtomicU8::new(UNSET);

const UNSET: u8 = 0;

fn encode(effort: &ThinkingEffort) -> u8 {
    match effort {
        ThinkingEffort::Off => 1,
        ThinkingEffort::Auto => 7,
        ThinkingEffort::Low => 2,
        ThinkingEffort::Medium => 3,
        ThinkingEffort::High => 4,
        ThinkingEffort::Xhigh => 5,
        ThinkingEffort::Max => 6,
    }
}

fn decode(raw: u8) -> Option<ThinkingEffort> {
    match raw {
        1 => Some(ThinkingEffort::Off),
        7 => Some(ThinkingEffort::Auto),
        2 => Some(ThinkingEffort::Low),
        3 => Some(ThinkingEffort::Medium),
        4 => Some(ThinkingEffort::High),
        5 => Some(ThinkingEffort::Xhigh),
        6 => Some(ThinkingEffort::Max),
        _ => None,
    }
}

/// 记录用户新选的档位，之后每一次请求都按它构造。
pub fn set_session_effort(effort: &ThinkingEffort) {
    SESSION_EFFORT.store(encode(effort), Ordering::Relaxed);
}

/// 解析档位字符串，覆盖各处命令/环境变量里出现过的写法。
pub fn parse_effort(raw: &str) -> Option<ThinkingEffort> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "disable" | "disabled" | "false" | "0" => Some(ThinkingEffort::Off),
        "low" | "minimal" | "think" => Some(ThinkingEffort::Low),
        "auto" => Some(ThinkingEffort::Auto),
        "medium" | "mid" | "on" | "true" => Some(ThinkingEffort::Medium),
        "high" => Some(ThinkingEffort::High),
        // xhigh / ultrathink 归扩展档；max 是独立档（`max`），
        // 仅在 provider 声明白名单里原词下发，否则 clamp 降档。
        "xhigh" | "ultra" | "ultrathink" => Some(ThinkingEffort::Xhigh),
        "max" => Some(ThinkingEffort::Max),
        _ => None,
    }
}

/// 设置**本轮**档位（skill 的 `effort` 字段）。
pub fn set_turn_effort(effort: &ThinkingEffort) {
    TURN_EFFORT.store(encode(effort), Ordering::Relaxed);
}

/// 清空本轮档位（下一条用户消息开始时调用）。
pub fn clear_turn_effort() {
    TURN_EFFORT.store(UNSET, Ordering::Relaxed);
}

/// 当前生效档位：本轮 > 会话设置 > `STAR_THINKING_EFFORT` > `Off`。
///
/// 本轮优先级最高 —— skill 是在**当前**这次任务里显式要求的，
/// 应当压过用户之前的会话级选择（但压不过环境变量之外的东西：
/// 环境变量是全局默认值，会话设置本来就压它）。
pub fn current_effort() -> ThinkingEffort {
    if let Some(effort) = decode(TURN_EFFORT.load(Ordering::Relaxed)) {
        return effort;
    }
    if let Some(effort) = decode(SESSION_EFFORT.load(Ordering::Relaxed)) {
        return effort;
    }
    std::env::var(super::ENV_STAR_THINKING_EFFORT)
        .ok()
        .and_then(|raw| parse_effort(&raw))
        .unwrap_or_default()
}

/// 测试临时覆盖全局档位，退出作用域（含 panic）时还原原始未设置状态。
/// 库测试仍需串行运行，避免其他读者观察到临时值。
#[cfg(test)]
pub(crate) struct TestEffortGuard {
    session: u8,
    turn: u8,
}

#[cfg(test)]
impl TestEffortGuard {
    pub(crate) fn new(effort: &ThinkingEffort) -> Self {
        let guard = Self {
            session: SESSION_EFFORT.swap(encode(effort), Ordering::Relaxed),
            turn: TURN_EFFORT.swap(UNSET, Ordering::Relaxed),
        };
        guard
    }
}

#[cfg(test)]
impl Drop for TestEffortGuard {
    fn drop(&mut self) {
        SESSION_EFFORT.store(self.session, Ordering::Relaxed);
        TURN_EFFORT.store(self.turn, Ordering::Relaxed);
    }
}

// ── provider 画像与方言 ────────────────────────────────────────────

/// `RigAdapter` 的四种取向，决定思考参数往哪种方言翻。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Anthropic,
    OpenAi,
    DeepSeek,
    /// 任意 OpenAI 兼容端点（聚合器、国内厂商、自建推理服务）
    Compatible,
}

/// 判断方言需要的最少信息，由 `RigAdapter::thinking_profile` 现算。
#[derive(Debug, Clone, Copy)]
pub struct ProviderProfile<'a> {
    pub kind: ProviderKind,
    pub model: &'a str,
    pub base_url: Option<&'a str>,
    pub provider_name: Option<&'a str>,
    /// provider store 里的 id（`local` / `opencode`…）。能力缓存
    /// （`/models` 声明的 max_output_tokens、reasoning 档位）按
    /// provider + model 查询，缺这个键就查不到声明值。
    pub provider_id: Option<&'a str>,
}

/// 各家开思考的字段长得完全不一样，只能挑一种发。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ThinkingDialect {
    /// 不发任何思考字段
    #[default]
    None,
    /// Anthropic 新一代：`thinking:{type:"adaptive"}` + `output_config:{effort}`
    AnthropicEffort,
    /// Anthropic 老一代：`thinking:{type:"enabled",budget_tokens:N}`，要求 `max_tokens > N`
    AnthropicBudget,
    /// OpenAI / Groq / xAI：`reasoning_effort:"low"|"medium"|"high"`
    OpenAiEffort,
    /// OpenRouter：`reasoning:{effort}`
    OpenRouterReasoning,
    /// 阿里云百炼兼容模式：`enable_thinking` + `thinking_budget`
    QwenEnableThinking,
    /// 智谱 / 火山方舟：`thinking:{type:"enabled"|"disabled"}`（只有开关，没有档位）
    ThinkingToggle,
}

/// `STAR_THINKING_DIALECT` 的取值。自动判断认错服务端时用它兜底。
pub fn parse_dialect(raw: &str) -> Option<ThinkingDialect> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "disabled" => Some(ThinkingDialect::None),
        "anthropic" | "anthropic-effort" | "adaptive" | "output_config" => {
            Some(ThinkingDialect::AnthropicEffort)
        }
        "anthropic-budget" | "budget" | "budget_tokens" => Some(ThinkingDialect::AnthropicBudget),
        "openai" | "reasoning_effort" | "groq" | "xai" => Some(ThinkingDialect::OpenAiEffort),
        "openrouter" | "reasoning" => Some(ThinkingDialect::OpenRouterReasoning),
        "qwen" | "dashscope" | "enable_thinking" => Some(ThinkingDialect::QwenEnableThinking),
        "thinking" | "toggle" | "glm" | "zhipu" | "doubao" => Some(ThinkingDialect::ThinkingToggle),
        _ => None,
    }
}

/// 取模型名的最后一段并小写：聚合器会带 `anthropic/` 这类前缀。
fn canonical_model(model: &str) -> String {
    model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .trim()
        .to_ascii_lowercase()
}

/// 取 `claude-opus-4-7-20260101` 里 `claude-opus-4` 之后的小版本号。
/// 只认 1~2 位数字，否则 `claude-opus-4-20250514` 的日期会被当成版本号。
fn family_minor(model: &str, prefix: &str) -> Option<u32> {
    let rest = model.strip_prefix(prefix)?.strip_prefix('-')?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || digits.len() > 2 {
        return None;
    }
    digits.parse().ok()
}

/// `output_config.effort` 的支持范围：Fable 系列、Opus 4.5+、Sonnet 4.6+、
/// Opus 5 / Sonnet 5 系列。Sonnet 4.5 / Haiku 4.5 收到这个字段会报错，
/// 所以只能白名单。
fn anthropic_effort_capable(model: &str) -> bool {
    if model.contains("fable") {
        return true;
    }
    if model.starts_with("claude-opus-5") || model.starts_with("claude-sonnet-5") {
        return true;
    }
    if let Some(minor) = family_minor(model, "claude-opus-4") {
        return minor >= 5;
    }
    if let Some(minor) = family_minor(model, "claude-sonnet-4") {
        return minor >= 6;
    }
    false
}

/// 老一代 extended thinking（`budget_tokens`）的支持范围。
/// Claude 3.5 及更早不支持思考，发了会 400。
fn anthropic_budget_capable(model: &str) -> bool {
    model.starts_with("claude-3-7")
        || model.starts_with("claude-sonnet-4")
        || model.starts_with("claude-opus-4")
        || model.starts_with("claude-haiku-4-5")
}

fn anthropic_dialect(model: &str) -> ThinkingDialect {
    if anthropic_effort_capable(model) {
        ThinkingDialect::AnthropicEffort
    } else if anthropic_budget_capable(model) {
        ThinkingDialect::AnthropicBudget
    } else {
        ThinkingDialect::None
    }
}

/// OpenAI 兼容端点：先按服务端认，认不出来再看模型名。
fn compatible_dialect(profile: &ProviderProfile<'_>, model: &str) -> ThinkingDialect {
    let host = format!(
        "{} {}",
        profile.base_url.unwrap_or_default(),
        profile.provider_name.unwrap_or_default()
    )
    .to_ascii_lowercase();
    let has = |needle: &str| host.contains(needle);

    if has("openrouter") {
        return ThinkingDialect::OpenRouterReasoning;
    }
    if has("dashscope") || has("aliyuncs") || has("bailian") {
        return ThinkingDialect::QwenEnableThinking;
    }
    if has("bigmodel") || has("zhipu") || has("glm") || has("volces") || has("volcengine") {
        return ThinkingDialect::ThinkingToggle;
    }
    if has("anthropic") {
        return anthropic_dialect(model);
    }
    // DeepSeek、Moonshot 都是按模型名区分思不思考，没有请求参数可调。
    if has("deepseek") || has("moonshot") || has("kimi") {
        return ThinkingDialect::None;
    }
    openai_dialect(profile, model)
}

fn provider_reasoning_capability(
    profile: &ProviderProfile<'_>,
    model: &str,
) -> Option<crate::agent::model_catalog::ReasoningCapability> {
    let mut keys = Vec::with_capacity(2);
    if let Some(provider_id) = profile.provider_id {
        keys.push(provider_id);
    }
    if let Some(provider_name) = profile.provider_name {
        if !keys.contains(&provider_name) {
            keys.push(provider_name);
        }
    }
    crate::agent::model_catalog::reasoning_capability_for_keys(&keys, model)
}

fn openai_dialect(profile: &ProviderProfile<'_>, model: &str) -> ThinkingDialect {
    let supported = provider_reasoning_capability(profile, profile.model)
        .map(|capability| capability.supported)
        .unwrap_or_else(|| crate::core::config::models::is_thinking_model(model));
    if supported {
        ThinkingDialect::OpenAiEffort
    } else {
        ThinkingDialect::None
    }
}

/// 选定这次请求该用的方言。`STAR_THINKING_DIALECT` 优先。
pub fn resolve_dialect(profile: &ProviderProfile<'_>) -> ThinkingDialect {
    if let Some(forced) = std::env::var(ENV_STAR_THINKING_DIALECT)
        .ok()
        .and_then(|raw| parse_dialect(&raw))
    {
        return forced;
    }
    let model = canonical_model(profile.model);
    match profile.kind {
        ProviderKind::Anthropic => anthropic_dialect(&model),
        ProviderKind::OpenAi => openai_dialect(profile, &model),
        // DeepSeek 官方用模型名区分（deepseek-chat / deepseek-reasoner），
        // 档位在这里天然无效 —— 要换思考深度得换模型。
        ProviderKind::DeepSeek => ThinkingDialect::None,
        ProviderKind::Compatible => compatible_dialect(profile, &model),
    }
}

// ── 档位 → 参数 ───────────────────────────────────────────────────

/// 五档词表。`Off` 不会走到这里（调用点已判空）。
fn effort_word(effort: &ThinkingEffort) -> &'static str {
    match effort {
        ThinkingEffort::Off | ThinkingEffort::Low => "low",
        // Auto 在请求入口解析；直接调用方言编码时保留 Medium 降级。
        ThinkingEffort::Auto | ThinkingEffort::Medium => "medium",
        ThinkingEffort::High => "high",
        ThinkingEffort::Xhigh => "xhigh",
        ThinkingEffort::Max => "max",
    }
}

/// `xhigh` 只有旗舰模型认（对标市面做法：扩展档不支持的模型一律 clamp 回
/// `high`，宁可降档也不要整轮 400）：
/// - OpenAI 系：`gpt-5.1-codex-max` 及之后（`gpt-6` 系按同规则放行）
/// - Anthropic：Fable、Opus 4.7+、Opus 5、Sonnet 5+
/// - 其余兼容端点：无从判断，一律 clamp
fn supports_xhigh(kind: ProviderKind, model: &str) -> bool {
    let m = canonical_model(model);
    if m.contains("codex-max") || m.contains("gpt-6") {
        return true;
    }
    match kind {
        ProviderKind::Anthropic => {
            if m.contains("fable") {
                return true;
            }
            if let Some(minor) = family_minor(&m, "claude-opus-4") {
                return minor >= 7;
            }
            if m.starts_with("claude-opus-5") || m.starts_with("claude-sonnet-5") {
                return true;
            }
            false
        }
        _ => false,
    }
}

/// 有白名单时优先选择不超过请求的最高档，只有更高档时取最低可用档。
fn effective_word(profile: &ProviderProfile<'_>, effort: &ThinkingEffort) -> &'static str {
    let requested = effort_word(effort);
    let declared =
        provider_reasoning_capability(profile, profile.model).map(|capability| capability.efforts);
    if let Some(declared) = declared.filter(|efforts| !efforts.is_empty()) {
        let mut lowest = None;
        let mut selected = None;
        let mut above_request = false;
        for word in ["low", "medium", "high", "xhigh", "max"] {
            if declared.iter().any(|s| s.eq_ignore_ascii_case(word)) {
                lowest.get_or_insert(word);
                if !above_request {
                    selected = Some(word);
                }
            }
            above_request |= word == requested;
        }
        if let Some(word) = selected.or(lowest) {
            return word;
        }
    }
    match effort {
        // `max` is an opt-in provider extension. When metadata does not
        // declare it, clamp down to the highest level this model can actually
        // take — `xhigh` on flagship models, `high` everywhere else — so the
        // top effort never lands below `Xhigh` (no ladder inversion).
        ThinkingEffort::Max if !supports_xhigh(profile.kind, profile.model) => "high",
        ThinkingEffort::Max => "xhigh",
        ThinkingEffort::Xhigh if !supports_xhigh(profile.kind, profile.model) => "high",
        _ => requested,
    }
}

/// budget_tokens 必须小于 max_tokens，给回答留出余量。
fn budget_ladder(effort: &ThinkingEffort) -> (u64, u64) {
    match effort {
        ThinkingEffort::Off | ThinkingEffort::Low => (4_096, 16_384),
        ThinkingEffort::Auto | ThinkingEffort::Medium => (10_000, 24_576),
        ThinkingEffort::High => (24_576, 32_000),
        ThinkingEffort::Xhigh => (30_720, 32_000),
        // Max 档：预算顶格。这里的 (budget, max_tokens) 只在 AnthropicBudget
        // 方言消费 —— 32000 上限是老一代模型的握手线；声明 max_output_tokens
        // 更大的模型由 request 构造层（declared > budget 的 raise 分支）放大。
        ThinkingEffort::Max => (30_720, 32_000),
    }
}

/// 一次请求要带的思考参数。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThinkingParams {
    /// 合并进 rig 的 `additional_params`（`#[serde(flatten)]`，等于请求体顶层）
    pub extra: Map<String, Value>,
    /// budget 方言下必须显式给的 `max_tokens`；其余方言为 `None`
    pub max_tokens: Option<u64>,
    /// 实际选中的方言，写日志用
    pub dialect: ThinkingDialect,
}

impl ThinkingParams {
    /// 没有任何字段要发（`Off` 或方言为 `None`）。
    pub fn is_empty(&self) -> bool {
        self.extra.is_empty() && self.max_tokens.is_none()
    }
}

/// 把档位翻成这个 provider 认识的字段。
pub fn thinking_params(profile: &ProviderProfile<'_>, effort: &ThinkingEffort) -> ThinkingParams {
    let dialect = resolve_dialect(profile);
    let mut params = ThinkingParams {
        dialect,
        ..Default::default()
    };
    let on = !matches!(effort, ThinkingEffort::Off);

    match dialect {
        ThinkingDialect::None => {}
        ThinkingDialect::AnthropicEffort => {
            if on {
                params
                    .extra
                    .insert("thinking".to_string(), json!({ "type": "adaptive" }));
                params.extra.insert(
                    "output_config".to_string(),
                    json!({ "effort": effective_word(profile, effort) }),
                );
            }
        }
        ThinkingDialect::AnthropicBudget => {
            if on {
                let (budget, max_tokens) = budget_ladder(effort);
                params.extra.insert(
                    "thinking".to_string(),
                    json!({ "type": "enabled", "budget_tokens": budget }),
                );
                params.max_tokens = Some(max_tokens);
            }
        }
        ThinkingDialect::OpenAiEffort => {
            if on {
                params.extra.insert(
                    "reasoning_effort".to_string(),
                    json!(effective_word(profile, effort)),
                );
            }
        }
        ThinkingDialect::OpenRouterReasoning => {
            if on {
                params.extra.insert(
                    "reasoning".to_string(),
                    json!({ "effort": effective_word(profile, effort) }),
                );
            }
        }
        ThinkingDialect::QwenEnableThinking => {
            params
                .extra
                .insert("enable_thinking".to_string(), json!(on));
            if on {
                params.extra.insert(
                    "thinking_budget".to_string(),
                    json!(budget_ladder(effort).0),
                );
            }
        }
        ThinkingDialect::ThinkingToggle => {
            let mode = if on { "enabled" } else { "disabled" };
            params
                .extra
                .insert("thinking".to_string(), json!({ "type": mode }));
        }
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 会话档位是进程级的，改它的用例必须串行跑。
    static SERIAL: Mutex<()> = Mutex::new(());

    fn profile<'a>(kind: ProviderKind, model: &'a str, host: &'a str) -> ProviderProfile<'a> {
        ProviderProfile {
            kind,
            model,
            base_url: if host.is_empty() { None } else { Some(host) },
            provider_name: None,
            provider_id: None,
        }
    }

    fn params(kind: ProviderKind, model: &str, host: &str, effort: ThinkingEffort) -> Value {
        let p = profile(kind, model, host);
        Value::Object(thinking_params(&p, &effort).extra)
    }

    /// 带 provider_id 的画像：声明白名单按 provider + model 入库，
    /// 测试要能命中缓存键。名字带前缀避免撞上其它测试的入库条目。
    fn seed_declared(model: &str, efforts: &[&str]) -> String {
        let provider_id = format!("thinking-test-{model}");
        crate::agent::model_catalog::for_testing_seed_reasoning_capability(
            Some(&provider_id),
            model,
            true,
            efforts.iter().map(|e| e.to_string()).collect(),
        );
        provider_id
    }

    fn declared_profile<'a>(kind: ProviderKind, model: &'a str) -> ProviderProfile<'a> {
        ProviderProfile {
            kind,
            model,
            base_url: None,
            provider_name: None,
            // 测试里 provider_id 与 model 一一对应（seed_declared 命名规则）
            provider_id: Some(Box::leak(format!("thinking-test-{model}").into_boxed_str())),
        }
    }

    #[test]
    fn max_is_sent_verbatim_only_when_the_provider_declares_it() {
        let _guard = SERIAL.lock().unwrap();
        let _pid = seed_declared("decl-max-model", &["low", "high", "max"]);
        let p = declared_profile(ProviderKind::Compatible, "decl-max-model");
        // 声明了 max：原词下发
        assert_eq!(
            effective_word(&p, &ThinkingEffort::Max),
            "max",
            "declared max must be sent verbatim"
        );
        // 同一 provider 声明细表里没有 xhigh：clamp 到 high
        assert_eq!(
            effective_word(&p, &ThinkingEffort::Xhigh),
            "high",
            "undeclared xhigh must clamp per the ladder"
        );
        assert_eq!(effective_word(&p, &ThinkingEffort::Medium), "low");
    }

    #[test]
    fn refreshed_capabilities_replace_an_initial_miss_and_stay_provider_scoped() {
        let model = "opaque-catalog-refresh-model";
        let profile = declared_profile(ProviderKind::Compatible, model);
        assert!(thinking_params(&profile, &ThinkingEffort::Low).is_empty());

        let info = crate::types::ModelInfo::new(model, profile.provider_id.unwrap())
            .with_supports_reasoning(true)
            .with_supported_efforts(vec!["high".into()]);
        crate::agent::model_catalog::update_context_window_cache(profile.provider_id, &[info]);
        assert_eq!(
            thinking_params(&profile, &ThinkingEffort::Low).extra["reasoning_effort"],
            "high"
        );
        let other = ProviderProfile {
            provider_id: Some("other-refresh-provider"),
            ..profile
        };
        assert!(thinking_params(&other, &ThinkingEffort::Low).is_empty());

        let info = crate::types::ModelInfo::new(model, profile.provider_id.unwrap())
            .with_supports_reasoning(false);
        crate::agent::model_catalog::update_context_window_cache(profile.provider_id, &[info]);
        assert!(thinking_params(&profile, &ThinkingEffort::High).is_empty());
    }

    #[test]
    fn gateway_effort_only_metadata_selects_the_declared_level() {
        let model = "auto/hy4.1-flash";
        let p = declared_profile(ProviderKind::Compatible, model);
        let info = crate::types::ModelInfo::new(model, p.provider_id.unwrap())
            .with_supports_thinking(true)
            .with_supported_efforts(vec!["high".into()]);
        crate::agent::model_catalog::update_context_window_cache(p.provider_id, &[info]);
        for effort in [
            ThinkingEffort::Auto,
            ThinkingEffort::Low,
            ThinkingEffort::Max,
        ] {
            assert_eq!(
                thinking_params(&p, &effort).extra["reasoning_effort"],
                "high"
            );
        }
        assert!(thinking_params(&p, &ThinkingEffort::Off).is_empty());
    }

    #[test]
    fn an_undeclared_max_clamps_to_high() {
        let _guard = SERIAL.lock().unwrap();
        // 无声明列表（启发式）：扩展档不能凭模型名猜。
        let p = profile(ProviderKind::Compatible, "some-普通的-model", "");
        assert_eq!(effective_word(&p, &ThinkingEffort::Max), "high");
        assert_eq!(effective_word(&p, &ThinkingEffort::Xhigh), "high");
    }

    #[test]
    fn declared_bool_without_levels_treats_low_medium_high_as_legal() {
        let _guard = SERIAL.lock().unwrap();
        let _pid = seed_declared("decl-bool-model", &[]);
        let p = declared_profile(ProviderKind::Compatible, "decl-bool-model");
        // 声明了 reasoning 但没给档位表：低中高档可用，扩展档保守回退。
        assert_eq!(effective_word(&p, &ThinkingEffort::Low), "low");
        assert_eq!(effective_word(&p, &ThinkingEffort::High), "high");
        assert_eq!(effective_word(&p, &ThinkingEffort::Max), "high");
    }

    #[test]
    fn max_without_a_declared_level_never_emits_xhigh() {
        let model = "duanyan/Sage-S2.1-Flash-no-levels";
        let _remote = seed_declared(model, &[]);
        let p = declared_profile(ProviderKind::Compatible, model);
        assert_eq!(
            thinking_params(&p, &ThinkingEffort::Max).extra["reasoning_effort"],
            "high"
        );
    }

    #[test]
    fn session_effort_wins_over_the_env_default() {
        let _guard = SERIAL.lock().unwrap();
        set_session_effort(&ThinkingEffort::High);
        assert_eq!(current_effort(), ThinkingEffort::High);
        set_session_effort(&ThinkingEffort::Off);
        assert_eq!(current_effort(), ThinkingEffort::Off);
    }

    #[test]
    fn every_effort_survives_encoding_including_max() {
        for effort in [
            ThinkingEffort::Off,
            ThinkingEffort::Auto,
            ThinkingEffort::Low,
            ThinkingEffort::Medium,
            ThinkingEffort::High,
            ThinkingEffort::Xhigh,
            ThinkingEffort::Max,
        ] {
            assert_eq!(decode(encode(&effort)), Some(effort));
        }
        assert_eq!(decode(UNSET), None);
        assert_eq!(decode(u8::MAX), None);
    }

    #[test]
    fn effort_strings_parse_the_way_the_commands_spell_them() {
        assert_eq!(parse_effort("OFF"), Some(ThinkingEffort::Off));
        assert_eq!(parse_effort(" none "), Some(ThinkingEffort::Off));
        assert_eq!(parse_effort("AUTO"), Some(ThinkingEffort::Auto));
        assert_eq!(parse_effort("medium"), Some(ThinkingEffort::Medium));
        assert_eq!(parse_effort("high"), Some(ThinkingEffort::High));
        assert_eq!(parse_effort("xhigh"), Some(ThinkingEffort::Xhigh));
        assert_eq!(parse_effort("ultrathink"), Some(ThinkingEffort::Xhigh));
        assert_eq!(parse_effort("banana"), None);
    }

    /// `xhigh` 只有旗舰模型真正下发；其余一律 clamp 回 `high`，避免 400。
    #[test]
    fn xhigh_is_clamped_to_high_on_models_that_do_not_support_it() {
        // OpenAI：codex-max 系放行，o3/gpt-5 clamp
        assert_eq!(
            params(
                ProviderKind::OpenAi,
                "gpt-5.1-codex-max",
                "",
                ThinkingEffort::Xhigh
            )["reasoning_effort"],
            "xhigh"
        );
        assert_eq!(
            params(ProviderKind::OpenAi, "o3-mini", "", ThinkingEffort::Xhigh)["reasoning_effort"],
            "high"
        );
        // Anthropic：Opus 4.7+ / Sonnet 5 放行，4.5/4.6 clamp
        assert_eq!(
            params(
                ProviderKind::Anthropic,
                "claude-opus-4-7",
                "",
                ThinkingEffort::Xhigh
            )["output_config"]["effort"],
            "xhigh"
        );
        assert_eq!(
            params(
                ProviderKind::Anthropic,
                "claude-sonnet-5",
                "",
                ThinkingEffort::Xhigh
            )["output_config"]["effort"],
            "xhigh"
        );
        assert_eq!(
            params(
                ProviderKind::Anthropic,
                "claude-opus-4-6",
                "",
                ThinkingEffort::Xhigh
            )["output_config"]["effort"],
            "high"
        );
        // 兼容端点无从判断 → clamp
        assert_eq!(
            params(
                ProviderKind::Compatible,
                "deepseek-r1",
                "http://localhost:8000/v1",
                ThinkingEffort::Xhigh
            )["reasoning_effort"],
            "high"
        );
    }

    /// `Max` 未声明时 clamp 降档，但绝不能比次高档 `Xhigh` 还低（档位倒挂）。
    #[test]
    fn max_never_clamps_below_xhigh() {
        // 旗舰模型（supports_xhigh 命中）：Xhigh 发 xhigh，Max 也至少 xhigh。
        assert_eq!(
            params(
                ProviderKind::OpenAi,
                "gpt-5.1-codex-max",
                "",
                ThinkingEffort::Xhigh
            )["reasoning_effort"],
            "xhigh"
        );
        assert_eq!(
            params(
                ProviderKind::OpenAi,
                "gpt-5.1-codex-max",
                "",
                ThinkingEffort::Max
            )["reasoning_effort"],
            "xhigh"
        );
        // 非旗舰模型：两者都 clamp 到 high，无倒挂。
        assert_eq!(
            params(ProviderKind::OpenAi, "o3-mini", "", ThinkingEffort::Max)["reasoning_effort"],
            "high"
        );
        assert_eq!(
            params(ProviderKind::OpenAi, "o3-mini", "", ThinkingEffort::Xhigh)["reasoning_effort"],
            "high"
        );
    }

    #[test]
    fn newer_claude_takes_adaptive_thinking_plus_output_config_effort() {
        let body = params(
            ProviderKind::Anthropic,
            "claude-opus-4-6",
            "",
            ThinkingEffort::High,
        );
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "high");
        assert!(body.get("budget_tokens").is_none());
    }

    #[test]
    fn older_claude_takes_a_budget_that_stays_under_max_tokens() {
        let p = profile(ProviderKind::Anthropic, "claude-sonnet-4-5-20250929", "");
        let got = thinking_params(&p, &ThinkingEffort::High);
        assert_eq!(got.dialect, ThinkingDialect::AnthropicBudget);
        let budget = got.extra["thinking"]["budget_tokens"].as_u64().unwrap();
        let max_tokens = got.max_tokens.expect("budget 方言必须显式给 max_tokens");
        assert!(budget >= 1024, "Anthropic 要求 budget_tokens 至少 1024");
        assert!(budget < max_tokens, "budget_tokens 必须小于 max_tokens");
        assert!(max_tokens <= 32_000, "老一代 Opus 4 的输出上限是 32000");
    }

    #[test]
    fn a_date_suffix_is_not_mistaken_for_a_minor_version() {
        // claude-opus-4-20250514 是 Opus 4 + 日期，不是 "Opus 4.20250514"，
        // 认成新模型就会发 output_config 然后 400。
        let p = profile(ProviderKind::Anthropic, "claude-opus-4-20250514", "");
        assert_eq!(resolve_dialect(&p), ThinkingDialect::AnthropicBudget);
        let newer = profile(ProviderKind::Anthropic, "claude-opus-4-5-20251101", "");
        assert_eq!(resolve_dialect(&newer), ThinkingDialect::AnthropicEffort);
    }

    #[test]
    fn claude_without_thinking_support_gets_no_parameters() {
        let p = profile(ProviderKind::Anthropic, "claude-3-5-sonnet-20241022", "");
        assert!(thinking_params(&p, &ThinkingEffort::High).is_empty());
    }

    #[test]
    fn openai_uses_snake_case_reasoning_effort_only_on_reasoning_models() {
        let body = params(ProviderKind::OpenAi, "o3-mini", "", ThinkingEffort::Medium);
        assert_eq!(body["reasoning_effort"], "medium");
        // 之前发的是 camelCase 的 reasoningEffort，OpenAI 根本不认。
        assert!(body.get("reasoningEffort").is_none());

        let plain = profile(ProviderKind::OpenAi, "gpt-4o", "");
        assert!(thinking_params(&plain, &ThinkingEffort::High).is_empty());
    }

    #[test]
    fn openrouter_gets_its_own_reasoning_object() {
        let body = params(
            ProviderKind::Compatible,
            "anthropic/claude-sonnet-4.6",
            "https://openrouter.ai/api/v1",
            ThinkingEffort::Low,
        );
        assert_eq!(body["reasoning"]["effort"], "low");
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn only_one_dialect_is_ever_sent() {
        // 回归点：老实现把 reasoningEffort + thinking + reasoning 三个字段
        // 一起塞进请求体，严格的服务端直接 400。
        let cases = [
            (ProviderKind::Anthropic, "claude-opus-4-6", ""),
            (ProviderKind::Anthropic, "claude-sonnet-4-20250514", ""),
            (ProviderKind::OpenAi, "gpt-5", ""),
            (ProviderKind::Compatible, "grok-4", "https://openrouter.ai"),
            (
                ProviderKind::Compatible,
                "qwen3-max",
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
            ),
            (
                ProviderKind::Compatible,
                "glm-4.6",
                "https://open.bigmodel.cn/api/paas/v4",
            ),
            (
                ProviderKind::Compatible,
                "qwq-32b",
                "http://localhost:8000/v1",
            ),
        ];
        let knobs = [
            "thinking",
            "reasoning",
            "reasoning_effort",
            "enable_thinking",
        ];
        for (kind, model, host) in cases {
            let body = params(kind, model, host, ThinkingEffort::High);
            let hits = knobs.iter().filter(|k| body.get(**k).is_some()).count();
            assert_eq!(hits, 1, "{model} @ {host} 应当只发一种思考字段：{body}");
        }
    }

    #[test]
    fn off_stays_silent_on_endpoints_we_cannot_be_sure_about() {
        for (kind, model, host) in [
            (ProviderKind::Anthropic, "claude-opus-4-6", ""),
            (ProviderKind::Anthropic, "claude-sonnet-4-20250514", ""),
            (ProviderKind::OpenAi, "o3", ""),
            (ProviderKind::Compatible, "grok-4", "https://openrouter.ai"),
            (
                ProviderKind::Compatible,
                "qwq-32b",
                "http://localhost:8000/v1",
            ),
        ] {
            let p = profile(kind, model, host);
            assert!(
                thinking_params(&p, &ThinkingEffort::Off).is_empty(),
                "{model} @ {host}：Off 应当什么都不发"
            );
        }
    }

    #[test]
    fn vendors_with_a_documented_switch_can_actually_be_turned_off() {
        let qwen = params(
            ProviderKind::Compatible,
            "qwen3-max",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            ThinkingEffort::Off,
        );
        assert_eq!(qwen["enable_thinking"], false);
        assert!(qwen.get("thinking_budget").is_none());

        let glm = params(
            ProviderKind::Compatible,
            "glm-4.6",
            "https://open.bigmodel.cn/api/paas/v4",
            ThinkingEffort::Off,
        );
        assert_eq!(glm["thinking"]["type"], "disabled");
    }

    #[test]
    fn deepseek_official_has_no_knob_to_turn() {
        // 思不思考由模型名决定（deepseek-chat / deepseek-reasoner），
        // 多发字段只会 400。
        let p = profile(ProviderKind::DeepSeek, "deepseek-reasoner", "");
        assert!(thinking_params(&p, &ThinkingEffort::High).is_empty());
    }
}

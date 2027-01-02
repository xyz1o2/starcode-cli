/// Cost computation utilities for per-response cost display.
///
/// 单价来源分两层：用户可选的本地覆盖文件（`core::config::model_pricing`，
/// `<global_star_dir>/model-pricing.json`，按 mtime 热加载）优先，未命中时
/// 回落到本文件内置的静态表。覆盖文件里没有的模型仍按静态表计价，两者都
/// 没有时返回 `None`，由调用方显示"未知"。
use crate::core::config::model_pricing::{load_pricing_overrides, ModelPriceOverride};
use crate::types::StarUsage;

/// 模型价格（$ / 1M tokens）与对应 usage 口径。
#[derive(Debug, Clone, Copy, PartialEq)]
struct ModelPricing {
    input_rate: f64,
    output_rate: f64,
    /// `prompt_tokens` 是否已包含缓存读/写 token。
    ///
    /// 当前 rig 0.46 与 OpenAI / DeepSeek / Anthropic 路径统一为 `true`：
    /// `prompt_tokens` 是全部输入，缓存 token 是其子集，普通输入要减掉缓存。
    /// 保留字段是为了未来接入不把缓存计入 prompt 的 provider 时不必再改公式。
    prompt_tokens_include_cache: bool,
    /// 覆盖文件显式给出的缓存单价；`None` 表示按模型名走 `get_cache_pricing`。
    cache_override: Option<CachePricing>,
}

/// Cache-specific pricing ($ per 1M tokens)
#[derive(Debug, Clone, Copy, PartialEq)]
struct CachePricing {
    /// Cache read (hit) rate — typically much cheaper than input
    read_rate: f64,
    /// Cache write (creation) rate — typically more expensive than input
    write_rate: f64,
}

/// 静态表条目：usage 口径统一按"prompt_tokens 已含缓存"计，无缓存覆盖。
fn static_pricing(input_rate: f64, output_rate: f64) -> ModelPricing {
    ModelPricing {
        input_rate,
        output_rate,
        prompt_tokens_include_cache: true,
        cache_override: None,
    }
}

/// 把覆盖文件的一条单价转成 `ModelPricing`。
///
/// 覆盖的 `input`/`output` 必填；`cache_read`/`cache_write` 缺省时留空，由
/// `compute_response_cost` 按模型名的内置缓存规则推算。
fn override_pricing(price: ModelPriceOverride) -> ModelPricing {
    let cache_override = match (price.cache_read, price.cache_write) {
        (None, None) => None,
        (read, write) => Some(CachePricing {
            read_rate: read.unwrap_or(price.input),
            write_rate: write.unwrap_or(price.input),
        }),
    };
    ModelPricing {
        input_rate: price.input,
        output_rate: price.output,
        prompt_tokens_include_cache: true,
        cache_override,
    }
}

/// 在覆盖表里按 精确名 → 去 provider 前缀 → 别名 查找单价。
fn lookup_pricing_override(model: &str) -> Option<ModelPricing> {
    let overrides = load_pricing_overrides();
    if overrides.is_empty() {
        return None;
    }
    if let Some(price) = overrides.lookup_model(model) {
        return Some(override_pricing(price));
    }
    // 别名只解析一跳；目标名仍按完整名 → 去前缀名查表。
    let target = overrides.lookup_alias_target(model)?;
    overrides
        .lookup_model(&target)
        .map(override_pricing)
        .or_else(|| get_static_model_pricing(&target))
}

/// Get pricing for a model. `None` = 没有可靠单价，调用方应显示"未知"。
///
/// 查找顺序：覆盖文件的精确模型名 → 去 provider 前缀的模型名 → 别名 →
/// 内置静态表 → `None`。覆盖文件不存在或损坏时 `load_pricing_overrides`
/// 返回空表，等价于只用静态表。
///
/// 不再回落 `$1/$3`：未知模型、本地模型和聚合网关上的模型名无法对应到
/// 真实单价，编一个默认价会让界面显示非零但错误的金额。
fn get_model_pricing(model: &str) -> Option<ModelPricing> {
    if let Some(pricing) = lookup_pricing_override(model) {
        return Some(pricing);
    }
    get_static_model_pricing(model)
}

/// 内置静态单价表（按模型名子串匹配）。
fn get_static_model_pricing(model: &str) -> Option<ModelPricing> {
    let lower = model.to_lowercase();

    // 本地模型没有单价可言（Ollama / LM Studio / vLLM 等本地服务）。
    if lower.starts_with("ollama/") || lower.contains(":latest") {
        return None;
    }

    // ── Claude models ──（Anthropic 原生 usage：prompt_tokens 不含缓存）
    if lower.contains("claude-opus") || lower.contains("claude-4-opus") {
        return Some(static_pricing(15.0, 75.0));
    }
    if lower.contains("claude-sonnet")
        || lower.contains("claude-4-sonnet")
        || lower.contains("claude-3.5-sonnet")
        || lower.contains("claude-3-6-sonnet")
        || lower.contains("claude-3.7-sonnet")
    {
        return Some(static_pricing(3.0, 15.0));
    }
    if lower.contains("claude-haiku")
        || lower.contains("claude-3.5-haiku")
        || lower.contains("claude-3-haiku")
        || lower.contains("claude-4-haiku")
    {
        return Some(static_pricing(0.80, 4.0));
    }

    // ── GPT / OpenAI models ──
    if lower.contains("gpt-4.1-nano") {
        return Some(static_pricing(0.10, 0.40));
    }
    if lower.contains("gpt-4.1-mini") {
        return Some(static_pricing(0.40, 1.60));
    }
    if lower.contains("gpt-4.1") {
        return Some(static_pricing(2.0, 8.0));
    }
    if lower.contains("gpt-4o-mini") {
        return Some(static_pricing(0.15, 0.60));
    }
    if lower.contains("gpt-4o") {
        return Some(static_pricing(2.50, 10.0));
    }
    if lower.contains("gpt-4-turbo") {
        return Some(static_pricing(10.0, 30.0));
    }
    if lower.contains("o4-mini") {
        return Some(static_pricing(1.10, 4.40));
    }
    if lower.contains("o3-mini") {
        return Some(static_pricing(1.10, 4.40));
    }
    if lower.contains("o3") {
        return Some(static_pricing(10.0, 40.0));
    }
    if lower.contains("o1-mini") {
        return Some(static_pricing(3.0, 12.0));
    }
    if lower.contains("o1") {
        return Some(static_pricing(15.0, 60.0));
    }

    // ── DeepSeek ──
    if lower.contains("deepseek") {
        return Some(static_pricing(0.27, 1.10));
    }

    // ── Gemini ──
    if lower.contains("gemini-2.5-pro") {
        return Some(static_pricing(1.25, 10.0));
    }
    if lower.contains("gemini-2.5-flash") {
        return Some(static_pricing(0.15, 0.60));
    }
    if lower.contains("gemini-2.0-flash") {
        return Some(static_pricing(0.10, 0.40));
    }
    if lower.contains("gemini-pro") || lower.contains("gemini-1.5-pro") {
        return Some(static_pricing(1.25, 5.0));
    }
    if lower.contains("gemini-flash") || lower.contains("gemini-1.5-flash") {
        return Some(static_pricing(0.075, 0.30));
    }

    // ── Qwen ──
    if lower.contains("qwen-max") {
        return Some(static_pricing(2.40, 9.60));
    }
    if lower.contains("qwen-plus") {
        return Some(static_pricing(0.30, 1.20));
    }
    if lower.contains("qwen-turbo") {
        return Some(static_pricing(0.05, 0.20));
    }
    if lower.contains("qwen") {
        return Some(static_pricing(0.30, 1.20));
    }

    // ── Llama / Meta ──
    if lower.contains("llama-4") {
        return Some(static_pricing(0.25, 1.0));
    }
    if lower.contains("llama-3.3") || lower.contains("llama-3.1") {
        return Some(static_pricing(0.20, 0.60));
    }
    if lower.contains("llama") {
        return Some(static_pricing(0.20, 0.60));
    }

    // ── Mistral ──
    if lower.contains("mistral-large") {
        return Some(static_pricing(2.0, 6.0));
    }
    if lower.contains("mistral-small") || lower.contains("mistral-medium") {
        return Some(static_pricing(0.20, 0.60));
    }
    if lower.contains("mistral") {
        return Some(static_pricing(0.25, 1.0));
    }

    // ── Grok ──
    if lower.contains("grok-3") {
        return Some(static_pricing(3.0, 15.0));
    }
    if lower.contains("grok") {
        return Some(static_pricing(0.50, 1.50));
    }

    // 未知模型 / 聚合网关上的模型名：没有可靠单价，返回 None 让调用方显示"未知"，
    // 而不是静默编一个 $1/$3 默认价。
    None
}

/// Get cache-specific pricing for a model.
/// Different providers have very different cache pricing.
fn get_cache_pricing(model: &str, base_input_rate: f64) -> CachePricing {
    let lower = model.to_lowercase();

    // Anthropic: cache read = 90% off input, cache write = 25% more than input
    if lower.contains("claude") {
        return CachePricing {
            read_rate: base_input_rate * 0.1,
            write_rate: base_input_rate * 1.25,
        };
    }

    // DeepSeek: cache read = ~1% of input (extremely cheap), cache write = same as input
    if lower.contains("deepseek") {
        return CachePricing {
            read_rate: 0.07, // $0.07/1M fixed
            write_rate: base_input_rate,
        };
    }

    // OpenAI (GPT-4o, etc.): cache read = 50% off input, cache write = same as input
    if lower.contains("gpt-4o") || lower.contains("gpt-4.1") {
        return CachePricing {
            read_rate: base_input_rate * 0.5,
            write_rate: base_input_rate,
        };
    }

    // Gemini: cache read = 75% off, cache write = same as input
    if lower.contains("gemini") {
        return CachePricing {
            read_rate: base_input_rate * 0.25,
            write_rate: base_input_rate,
        };
    }

    // Default: no cache discount
    CachePricing {
        read_rate: base_input_rate,
        write_rate: base_input_rate,
    }
}

/// Compute the cost of a single response given token usage and model name.
///
/// 返回 `None` 表示该模型没有可靠单价（未知模型、本地模型），调用方应显示
/// "未知 / 估算不可用"，不要当成 0 或编造金额。
///
/// # usage 口径
///
/// rig 0.46 的 `Usage` 契约是跨 provider 统一的：`input_tokens` 是**全部输入**，
/// 缓存读/写 token 是它的子集（Anthropic 解码器会把 `input + cache_read +
/// cache_creation` 折算进 `input_tokens`）。`StarUsage.prompt_tokens` 直接来自
/// 它，所以普通输入 = `prompt_tokens - cache_read - cache_creation`，用
/// saturating_sub 保证缓存数大于 prompt 的异常数据不会倒扣。
pub fn compute_response_cost(usage: &StarUsage, model: &str) -> Option<f64> {
    let pricing = get_model_pricing(model)?;
    // 覆盖文件显式给出的缓存单价优先；没给时按模型名的内置缓存规则推算。
    let cache_pricing = pricing
        .cache_override
        .unwrap_or_else(|| get_cache_pricing(model, pricing.input_rate));

    let cache_total = usage
        .cache_read_tokens
        .saturating_add(usage.cache_creation_tokens);
    let regular_input = if pricing.prompt_tokens_include_cache {
        usage.prompt_tokens.saturating_sub(cache_total)
    } else {
        usage.prompt_tokens
    };

    let input_cost = (regular_input as f64) * pricing.input_rate / 1_000_000.0
        + (usage.cache_read_tokens as f64) * cache_pricing.read_rate / 1_000_000.0
        + (usage.cache_creation_tokens as f64) * cache_pricing.write_rate / 1_000_000.0;
    let output_cost = (usage.completion_tokens as f64) * pricing.output_rate / 1_000_000.0;

    Some(input_cost + output_cost)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(
        prompt_tokens: u32,
        completion_tokens: u32,
        cache_read_tokens: u32,
        cache_creation_tokens: u32,
    ) -> StarUsage {
        StarUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens + completion_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            cache_telemetry_reported: true,
        }
    }

    #[test]
    fn mixed_regular_and_cached_input_is_priced_without_double_counting() {
        // gpt-4o：输入 $2.50/1M、输出 $10/1M、缓存读 50% 折扣。
        // prompt_tokens=1000 含 600 缓存读、100 缓存写 → 普通输入 300。
        let u = usage(1000, 200, 600, 100);
        let cost = compute_response_cost(&u, "gpt-4o").expect("known model has pricing");
        let expected = (300.0 * 2.50 + 600.0 * 1.25 + 100.0 * 2.50 + 200.0 * 10.0) / 1_000_000.0;
        assert!(
            (cost - expected).abs() < 1e-12,
            "cost={cost} expected={expected}"
        );
    }

    #[test]
    fn claude_cache_read_and_write_use_anthropic_rates() {
        // claude-sonnet：输入 $3/1M、输出 $15/1M、缓存读 10%、缓存写 125%。
        let u = usage(1000, 100, 400, 200);
        let cost = compute_response_cost(&u, "claude-sonnet-4-5").expect("known model");
        let expected = (400.0 * 3.0 + 400.0 * 0.3 + 200.0 * 3.75 + 100.0 * 15.0) / 1_000_000.0;
        assert!(
            (cost - expected).abs() < 1e-12,
            "cost={cost} expected={expected}"
        );
    }

    #[test]
    fn cache_tokens_larger_than_prompt_do_not_produce_negative_input() {
        // 异常数据：缓存数大于 prompt_tokens 时普通输入归零，不能倒扣。
        let u = usage(100, 10, 500, 50);
        let cost = compute_response_cost(&u, "gpt-4o").expect("known model");
        let expected = (500.0 * 1.25 + 50.0 * 2.50 + 10.0 * 10.0) / 1_000_000.0;
        assert!(
            (cost - expected).abs() < 1e-12,
            "cost={cost} expected={expected}"
        );
    }

    #[test]
    fn unknown_and_local_models_have_no_estimated_cost() {
        for model in [
            "my-custom-model",
            "ollama/llama3",
            "llama3:latest",
            "vendor/unknown-model-x",
        ] {
            assert!(
                compute_response_cost(&usage(100, 10, 0, 0), model).is_none(),
                "{model} should not have a made-up price"
            );
        }
    }

    // ── 本地单价覆盖文件 ───────────────────────────────────────
    //
    // 这些用例改 `STAR_CONFIG_DIR`，依赖 `--test-threads=1` 串行运行；Drop 时恢复。

    struct PricingConfigDir {
        _dir: tempfile::TempDir,
        previous: Option<std::ffi::OsString>,
    }

    impl PricingConfigDir {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("temp config dir");
            let previous = std::env::var_os("STAR_CONFIG_DIR");
            std::env::set_var("STAR_CONFIG_DIR", dir.path());
            Self {
                _dir: dir,
                previous,
            }
        }

        fn write(&self, content: &str) {
            std::fs::write(
                crate::core::config::storage::Storage::model_pricing_path(),
                content,
            )
            .expect("write model-pricing.json");
        }
    }

    impl Drop for PricingConfigDir {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("STAR_CONFIG_DIR", value),
                None => std::env::remove_var("STAR_CONFIG_DIR"),
            }
        }
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-12,
            "actual={actual} expected={expected}"
        );
    }

    #[test]
    fn pricing_file_overrides_custom_model_with_explicit_cache_rates() {
        let config = PricingConfigDir::new();
        config.write(
            r#"{
                "models": {
                    "openrouter/anthropic/claude-3.5-sonnet": {
                        "input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75
                    },
                    "my-custom-model": {
                        "input": 10.0, "output": 20.0, "cache_read": 1.0, "cache_write": 5.0
                    }
                }
            }"#,
        );

        // 自定义模型原本不在静态表里，现在按覆盖文件计价：
        // prompt=1000（含 400 缓存读、200 缓存写）→ 普通输入 400，输出 100。
        let u = usage(1000, 100, 400, 200);
        let cost = compute_response_cost(&u, "my-custom-model").expect("override pricing");
        let expected = (400.0 * 10.0 + 400.0 * 1.0 + 200.0 * 5.0 + 100.0 * 20.0) / 1_000_000.0;
        assert_close(cost, expected);

        // 带 provider 前缀的完整名也精确命中覆盖条目，覆盖静态的 sonnet 单价。
        let cost = compute_response_cost(&u, "openrouter/anthropic/claude-3.5-sonnet")
            .expect("override pricing");
        let expected = (400.0 * 3.0 + 400.0 * 0.3 + 200.0 * 3.75 + 100.0 * 15.0) / 1_000_000.0;
        assert_close(cost, expected);
    }

    #[test]
    fn pricing_file_override_without_cache_rates_falls_back_to_builtin_cache_rules() {
        let config = PricingConfigDir::new();
        // 只给 input/output：claude 名称仍按 读 10% / 写 125% 推算缓存单价。
        config.write(r#"{ "models": { "claude-3.5-sonnet": { "input": 4.0, "output": 20.0 } } }"#);

        let u = usage(1000, 100, 400, 200);
        let cost = compute_response_cost(&u, "claude-3.5-sonnet").expect("override pricing");
        let expected = (400.0 * 4.0 + 400.0 * 0.4 + 200.0 * 5.0 + 100.0 * 20.0) / 1_000_000.0;
        assert_close(cost, expected);
    }

    #[test]
    fn pricing_file_lookup_prefers_exact_then_stripped_prefix_then_alias() {
        let config = PricingConfigDir::new();
        config.write(
            r#"{
                "models": {
                    "claude-3.5-sonnet": { "input": 1.0, "output": 2.0 },
                    "openrouter/claude-3.5-sonnet": { "input": 4.0, "output": 8.0 }
                },
                "aliases": { "my-gateway/claude": "claude-3.5-sonnet" }
            }"#,
        );

        let u = usage(1_000_000, 0, 0, 0);
        // 精确名命中，优先于去前缀后的条目。
        let cost = compute_response_cost(&u, "openrouter/claude-3.5-sonnet").expect("exact");
        assert_close(cost, 4.0);
        // 两级前缀：去第一个前缀后没有条目，只剩最后一段命中。
        let cost = compute_response_cost(&u, "openrouter/anthropic/claude-3.5-sonnet")
            .expect("stripped prefix");
        assert_close(cost, 1.0);
        // 别名解析到 claude-3.5-sonnet 的覆盖单价。
        let cost = compute_response_cost(&u, "my-gateway/claude").expect("alias");
        assert_close(cost, 1.0);
    }

    #[test]
    fn pricing_file_alias_target_can_resolve_through_static_table() {
        let config = PricingConfigDir::new();
        // 目标模型只在静态表里：别名指向 gpt-4o，按 gpt-4o 的 $2.5/1M 计价。
        config.write(r#"{ "aliases": { "my-gateway/gpt": "gpt-4o" } }"#);

        let u = usage(1_000_000, 0, 0, 0);
        let cost = compute_response_cost(&u, "my-gateway/gpt").expect("alias to static");
        assert_close(cost, 2.5);
    }

    #[test]
    fn pricing_file_does_not_invent_prices_for_unlisted_models() {
        let config = PricingConfigDir::new();
        config.write(r#"{ "models": { "my-custom-model": { "input": 1.0, "output": 2.0 } } }"#);

        assert!(compute_response_cost(&usage(100, 10, 0, 0), "another-unknown-model").is_none());
        // 本地模型没有被覆盖时仍不编造价。
        assert!(compute_response_cost(&usage(100, 10, 0, 0), "ollama/llama3").is_none());
    }

    #[test]
    fn missing_or_broken_pricing_file_falls_back_to_static_table() {
        let config = PricingConfigDir::new();
        // 文件不存在：静态表照常工作。
        let u = usage(1000, 200, 600, 100);
        let cost = compute_response_cost(&u, "gpt-4o").expect("static pricing");
        let expected = (300.0 * 2.50 + 600.0 * 1.25 + 100.0 * 2.50 + 200.0 * 10.0) / 1_000_000.0;
        assert_close(cost, expected);

        // 坏 JSON：不 panic，仍回退静态表。
        config.write("{ definitely not json");
        let cost = compute_response_cost(&u, "gpt-4o").expect("static fallback");
        assert_close(cost, expected);
        assert!(compute_response_cost(&u, "vendor/unknown-model-x").is_none());
    }
}

/// Cost computation utilities for per-response cost display.
use crate::types::StarUsage;

/// 模型价格（$ / 1M tokens）与对应 usage 口径。
struct ModelPricing {
    input_rate: f64,
    output_rate: f64,
    /// `prompt_tokens` 是否已包含缓存读/写 token。
    ///
    /// 当前 rig 0.46 与 OpenAI / DeepSeek / Anthropic 路径统一为 `true`：
    /// `prompt_tokens` 是全部输入，缓存 token 是其子集，普通输入要减掉缓存。
    /// 保留字段是为了未来接入不把缓存计入 prompt 的 provider 时不必再改公式。
    prompt_tokens_include_cache: bool,
}

/// Cache-specific pricing ($ per 1M tokens)
struct CachePricing {
    /// Cache read (hit) rate — typically much cheaper than input
    read_rate: f64,
    /// Cache write (creation) rate — typically more expensive than input
    write_rate: f64,
}

/// Get pricing for a model. `None` = 没有可靠单价，调用方应显示"未知"。
///
/// 不再回落 `$1/$3`：未知模型、本地模型和聚合网关上的模型名无法对应到
/// 真实单价，编一个默认价会让界面显示非零但错误的金额。
fn get_model_pricing(model: &str) -> Option<ModelPricing> {
    let lower = model.to_lowercase();

    // 本地模型没有单价可言（Ollama / LM Studio / vLLM 等本地服务）。
    if lower.starts_with("ollama/") || lower.contains(":latest") {
        return None;
    }

    // ── Claude models ──（Anthropic 原生 usage：prompt_tokens 不含缓存）
    if lower.contains("claude-opus") || lower.contains("claude-4-opus") {
        return Some(ModelPricing {
            input_rate: 15.0,
            output_rate: 75.0,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("claude-sonnet")
        || lower.contains("claude-4-sonnet")
        || lower.contains("claude-3.5-sonnet")
        || lower.contains("claude-3-6-sonnet")
        || lower.contains("claude-3.7-sonnet")
    {
        return Some(ModelPricing {
            input_rate: 3.0,
            output_rate: 15.0,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("claude-haiku")
        || lower.contains("claude-3.5-haiku")
        || lower.contains("claude-3-haiku")
        || lower.contains("claude-4-haiku")
    {
        return Some(ModelPricing {
            input_rate: 0.80,
            output_rate: 4.0,
            prompt_tokens_include_cache: true,
        });
    }

    // ── GPT / OpenAI models ──
    if lower.contains("gpt-4.1-nano") {
        return Some(ModelPricing {
            input_rate: 0.10,
            output_rate: 0.40,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("gpt-4.1-mini") {
        return Some(ModelPricing {
            input_rate: 0.40,
            output_rate: 1.60,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("gpt-4.1") {
        return Some(ModelPricing {
            input_rate: 2.0,
            output_rate: 8.0,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("gpt-4o-mini") {
        return Some(ModelPricing {
            input_rate: 0.15,
            output_rate: 0.60,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("gpt-4o") {
        return Some(ModelPricing {
            input_rate: 2.50,
            output_rate: 10.0,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("gpt-4-turbo") {
        return Some(ModelPricing {
            input_rate: 10.0,
            output_rate: 30.0,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("o4-mini") {
        return Some(ModelPricing {
            input_rate: 1.10,
            output_rate: 4.40,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("o3-mini") {
        return Some(ModelPricing {
            input_rate: 1.10,
            output_rate: 4.40,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("o3") {
        return Some(ModelPricing {
            input_rate: 10.0,
            output_rate: 40.0,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("o1-mini") {
        return Some(ModelPricing {
            input_rate: 3.0,
            output_rate: 12.0,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("o1") {
        return Some(ModelPricing {
            input_rate: 15.0,
            output_rate: 60.0,
            prompt_tokens_include_cache: true,
        });
    }

    // ── DeepSeek ──
    if lower.contains("deepseek") {
        return Some(ModelPricing {
            input_rate: 0.27,
            output_rate: 1.10,
            prompt_tokens_include_cache: true,
        });
    }

    // ── Gemini ──
    if lower.contains("gemini-2.5-pro") {
        return Some(ModelPricing {
            input_rate: 1.25,
            output_rate: 10.0,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("gemini-2.5-flash") {
        return Some(ModelPricing {
            input_rate: 0.15,
            output_rate: 0.60,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("gemini-2.0-flash") {
        return Some(ModelPricing {
            input_rate: 0.10,
            output_rate: 0.40,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("gemini-pro") || lower.contains("gemini-1.5-pro") {
        return Some(ModelPricing {
            input_rate: 1.25,
            output_rate: 5.0,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("gemini-flash") || lower.contains("gemini-1.5-flash") {
        return Some(ModelPricing {
            input_rate: 0.075,
            output_rate: 0.30,
            prompt_tokens_include_cache: true,
        });
    }

    // ── Qwen ──
    if lower.contains("qwen-max") {
        return Some(ModelPricing {
            input_rate: 2.40,
            output_rate: 9.60,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("qwen-plus") {
        return Some(ModelPricing {
            input_rate: 0.30,
            output_rate: 1.20,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("qwen-turbo") {
        return Some(ModelPricing {
            input_rate: 0.05,
            output_rate: 0.20,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("qwen") {
        return Some(ModelPricing {
            input_rate: 0.30,
            output_rate: 1.20,
            prompt_tokens_include_cache: true,
        });
    }

    // ── Llama / Meta ──
    if lower.contains("llama-4") {
        return Some(ModelPricing {
            input_rate: 0.25,
            output_rate: 1.0,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("llama-3.3") || lower.contains("llama-3.1") {
        return Some(ModelPricing {
            input_rate: 0.20,
            output_rate: 0.60,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("llama") {
        return Some(ModelPricing {
            input_rate: 0.20,
            output_rate: 0.60,
            prompt_tokens_include_cache: true,
        });
    }

    // ── Mistral ──
    if lower.contains("mistral-large") {
        return Some(ModelPricing {
            input_rate: 2.0,
            output_rate: 6.0,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("mistral-small") || lower.contains("mistral-medium") {
        return Some(ModelPricing {
            input_rate: 0.20,
            output_rate: 0.60,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("mistral") {
        return Some(ModelPricing {
            input_rate: 0.25,
            output_rate: 1.0,
            prompt_tokens_include_cache: true,
        });
    }

    // ── Grok ──
    if lower.contains("grok-3") {
        return Some(ModelPricing {
            input_rate: 3.0,
            output_rate: 15.0,
            prompt_tokens_include_cache: true,
        });
    }
    if lower.contains("grok") {
        return Some(ModelPricing {
            input_rate: 0.50,
            output_rate: 1.50,
            prompt_tokens_include_cache: true,
        });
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
    let cache_pricing = get_cache_pricing(model, pricing.input_rate);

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
}

//! 提示词缓存命中率的统计口径（方案 D）。
//!
//! `[TOKEN-API]` 每轮一行，但「每个用户回合的首轮」`cache_read` 天然是 0
//! （前缀第一次见），把它计入加权平均会系统性拉低命中率。这里提供与
//! [`crate::types::cache_hit_rate`] 同分母（输入侧 token）的加权口径，
//! 并剔除每个用户回合的首轮。
//!
//! 分母沿用 `types::cache_hit_rate` 的表达式（`total - completion`，OpenAI 侧
//! 退回 `prompt_tokens`），保证状态栏和日志统计是同一套口径。

use crate::types::StarUsage;

/// 一轮 provider 响应的缓存样本。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CacheTurnSample {
    /// 是否用户回合首轮（该用户回合的第一次请求）。
    pub first_turn: bool,
    /// 输入侧 token 分母（与 `types::cache_hit_rate` 同口径）。
    pub input_side_tokens: u64,
    /// 缓存读取 token。
    pub cache_read_tokens: u64,
    /// provider 是否上报了缓存遥测。
    pub telemetry_reported: bool,
}

impl CacheTurnSample {
    /// 由一轮 `StarUsage` 构造样本。
    ///
    /// 与 `types::cache_hit_rate` 完全相同的分母推导：优先 `total - completion`，
    /// 为 0 时退回 `prompt_tokens`，再退回 `total_tokens`。
    pub fn from_usage(usage: &StarUsage, first_turn: bool) -> Self {
        let input_side = usage.total_tokens.saturating_sub(usage.completion_tokens);
        let denominator = if input_side > 0 {
            input_side
        } else if usage.prompt_tokens > 0 {
            usage.prompt_tokens
        } else {
            usage.total_tokens
        };
        Self {
            first_turn,
            input_side_tokens: denominator as u64,
            cache_read_tokens: usage.cache_read_tokens as u64,
            telemetry_reported: usage.cache_telemetry_reported,
        }
    }
}

/// 会话内（一个 Agent / 一个用户回合）的样本累计器。
#[derive(Debug, Default, Clone)]
pub struct CacheHitStats {
    samples: Vec<CacheTurnSample>,
}

impl CacheHitStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, sample: CacheTurnSample) {
        self.samples.push(sample);
    }

    pub fn samples(&self) -> &[CacheTurnSample] {
        &self.samples
    }

    /// 已计入统计的轮次数（上报了遥测、且非首轮的样本）。
    pub fn counted_turns(&self) -> usize {
        self.samples
            .iter()
            .filter(|sample| sample.telemetry_reported && !sample.first_turn)
            .count()
    }

    /// 被剔除的首轮数（上报了遥测的首轮样本）。
    pub fn excluded_first_turns(&self) -> usize {
        self.samples
            .iter()
            .filter(|sample| sample.telemetry_reported && sample.first_turn)
            .count()
    }

    /// 加权命中率，剔除每个用户回合首轮；没有可用样本时返回 `None`。
    pub fn weighted_hit_rate_excluding_first_turn(&self) -> Option<f64> {
        weighted_hit_rate_excluding_first_turn(&self.samples)
    }
}

/// 计算加权命中率（0-100）：`Σcache_read / Σ输入侧`，剔除每个用户回合的首轮。
///
/// 与 `types::cache_hit_rate` 的区别只有两点：按 token 加权（不是逐轮平均），
/// 且不把「每个用户回合首轮」算进分母。没有遥测或没有非首轮样本时返回 `None`。
pub fn weighted_hit_rate_excluding_first_turn(samples: &[CacheTurnSample]) -> Option<f64> {
    let mut denominator = 0u64;
    let mut cache_read = 0u64;
    for sample in samples {
        if !sample.telemetry_reported || sample.first_turn {
            continue;
        }
        denominator += sample.input_side_tokens;
        cache_read += sample.cache_read_tokens;
    }
    if denominator == 0 {
        return None;
    }
    Some((cache_read as f64 / denominator as f64) * 100.0)
}

/// 生成一行 `[TOKEN-API]` 日志。
///
/// 字段顺序与旧格式完全一致（`prompt/completion/total/cache_read/cache_write`
/// 加命中率括号），`first` 与 `after_compact` 追加在末尾，方便既有解析脚本
/// 按原顺序取字段。
pub fn format_token_api_line(
    current_turn: i32,
    usage: &StarUsage,
    first_turn: bool,
    after_compact: bool,
) -> String {
    let hit = crate::types::cache_hit_rate(usage)
        .map(|p| format!(" ({p:.1}%)"))
        .unwrap_or_default();
    format!(
        "[TOKEN-API] Turn {} actual: prompt={}, completion={}, total={}, cache_read={}, cache_write={}{hit} first={} after_compact={}",
        current_turn,
        usage.prompt_tokens,
        usage.completion_tokens,
        usage.total_tokens,
        usage.cache_read_tokens,
        usage.cache_creation_tokens,
        if first_turn { 1 } else { 0 },
        if after_compact { 1 } else { 0 },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(prompt: u32, completion: u32, cache_read: u32) -> StarUsage {
        StarUsage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt + completion,
            cache_read_tokens: cache_read,
            cache_creation_tokens: 0,
            cache_telemetry_reported: true,
        }
    }

    #[test]
    fn weighted_hit_rate_excludes_each_first_turn() {
        // 两个用户回合：首轮 0%，后续轮 80% / 100%。
        let samples = vec![
            CacheTurnSample::from_usage(&usage(1000, 100, 0), true),
            CacheTurnSample::from_usage(&usage(2000, 100, 1600), false),
            CacheTurnSample::from_usage(&usage(1000, 100, 0), true),
            CacheTurnSample::from_usage(&usage(4000, 100, 4000), false),
        ];
        let rate = weighted_hit_rate_excluding_first_turn(&samples).expect("rate");
        // (1600 + 4000) / (2000 + 4000) = 93.33%
        assert!((rate - 93.333_333).abs() < 0.01, "rate was {rate}");

        let mut stats = CacheHitStats::new();
        for sample in &samples {
            stats.record(*sample);
        }
        assert_eq!(stats.counted_turns(), 2);
        assert_eq!(stats.excluded_first_turns(), 2);
        assert_eq!(stats.weighted_hit_rate_excluding_first_turn(), Some(rate));
    }

    #[test]
    fn weighted_hit_rate_uses_token_weights_not_turn_average() {
        // 一轮 100% 命中（1000 token）+ 一轮 0% 命中（9000 token）→ 加权 10%。
        let samples = vec![
            CacheTurnSample::from_usage(&usage(1000, 0, 1000), false),
            CacheTurnSample::from_usage(&usage(9000, 0, 0), false),
        ];
        let rate = weighted_hit_rate_excluding_first_turn(&samples).expect("rate");
        assert!((rate - 10.0).abs() < 0.01, "rate was {rate}");
    }

    #[test]
    fn weighted_hit_rate_is_none_without_non_first_or_telemetry_samples() {
        assert_eq!(weighted_hit_rate_excluding_first_turn(&[]), None);
        // 只有首轮 → 剔除后没有样本。
        let only_first = vec![CacheTurnSample::from_usage(&usage(1000, 100, 0), true)];
        assert_eq!(weighted_hit_rate_excluding_first_turn(&only_first), None);
        // 没有遥测 → 不编造命中率。
        let mut unreported = usage(1000, 100, 0);
        unreported.cache_telemetry_reported = false;
        assert_eq!(
            weighted_hit_rate_excluding_first_turn(&[CacheTurnSample::from_usage(
                &unreported,
                false
            )]),
            None
        );
    }

    #[test]
    fn sample_denominator_matches_cache_hit_rate_contract() {
        // OpenAI 语义：prompt_tokens 已含命中；total - completion == prompt。
        let sample = CacheTurnSample::from_usage(&usage(2000, 100, 1600), false);
        assert_eq!(sample.input_side_tokens, 2000);
        assert_eq!(sample.cache_read_tokens, 1600);

        // Anthropic 语义：total - completion = input + cache_read + cache_creation。
        let anthropic = StarUsage {
            prompt_tokens: 100,
            completion_tokens: 50,
            total_tokens: 1050,
            cache_read_tokens: 800,
            cache_creation_tokens: 100,
            cache_telemetry_reported: true,
        };
        let sample = CacheTurnSample::from_usage(&anthropic, false);
        assert_eq!(sample.input_side_tokens, 1000);
        let rate = weighted_hit_rate_excluding_first_turn(&[sample]).unwrap();
        assert!((rate - 80.0).abs() < 0.01, "rate was {rate}");
    }

    #[test]
    fn token_api_line_keeps_original_fields_and_appends_annotations() {
        let line = format_token_api_line(7, &usage(32821, 183, 13312), false, true);
        assert_eq!(
            line,
            "[TOKEN-API] Turn 7 actual: prompt=32821, completion=183, total=33004, \
             cache_read=13312, cache_write=0 (40.6%) first=0 after_compact=1"
        );
        let first = format_token_api_line(1, &usage(18906, 87, 0), true, false);
        assert!(first.ends_with(" first=1 after_compact=0"), "{first}");
        assert!(first.contains("cache_write=0"), "{first}");
    }

    #[test]
    fn token_api_line_without_telemetry_has_no_rate_but_keeps_annotations() {
        let mut unreported = usage(1000, 100, 0);
        unreported.cache_telemetry_reported = false;
        let line = format_token_api_line(3, &unreported, false, false);
        assert!(
            line.contains("cache_write=0 first=0 after_compact=0"),
            "{line}"
        );
        assert!(!line.contains('%'), "{line}");
    }
}

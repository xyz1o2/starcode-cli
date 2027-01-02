//! 模型单价表的本地覆盖文件（`<global_star_dir>/model-pricing.json`）。
//!
//! 内置单价表（`ui::utils::cost`）写死在代码里，聚合网关、自建代理或新发布模型的
//! 真实价格无法对应到内置规则。本模块读取一个可选的覆盖文件，让用户覆盖或补充
//! 单价，**无需重启即可生效**；文件不存在、读取失败或解析失败时静默回退为空覆盖
//! 表（调用方继续用内置静态表）。
//!
//! # 文件格式
//!
//! ```json
//! {
//!   "models": {
//!     "openrouter/anthropic/claude-3.5-sonnet": {
//!       "input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75
//!     }
//!   },
//!   "aliases": { "my-gateway/claude": "claude-3.5-sonnet" }
//! }
//! ```
//!
//! - 单价单位是 `$ / 1M tokens`。`input` 与 `output` 必填，`cache_read` /
//!   `cache_write` 可选：省略时由调用方按模型名的内置缓存规则推算（如 claude
//!   读 10%、写 125%；未知名称按与 `input` 相同）。
//! - 模型键与别名键按小写比较。解析与 `settings.json` 一致，允许 `//` 与
//!   `/* */` 注释以及 UTF-8 BOM。
//! - 单条非法条目（缺 `input`/`output`、负数、非有限数）被跳过，不影响其它条目；
//!   整体不是合法 JSON 时整份文件回退，只写一行 debug 日志。
//!
//! # 缓存
//!
//! 每次查询只 `stat` 一次文件，只有路径、mtime 或文件长度变化时才重新读取。
//! 因此运行中改文件会在下一次计价时生效，又不会每个 token 事件都读盘。

use crate::core::config::json_with_comments::parse_json_with_comments;
use crate::core::config::storage::Storage;
use parking_lot::Mutex;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// 一条覆盖单价（`$ / 1M tokens`）。缓存单价为 `None` 时由调用方按内置规则推算。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPriceOverride {
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

/// 解析后的覆盖文件内容。
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PricingOverrides {
    /// 键为小写模型名。
    models: HashMap<String, ModelPriceOverride>,
    /// 键为小写别名，值为目标模型名（原样保留大小写）。
    aliases: HashMap<String, String>,
}

#[derive(Deserialize)]
struct RawPricingFile {
    /// 先收成 `Value` 再逐条解析：单条类型错误只跳过该条，不让整份文件回退。
    #[serde(default)]
    models: HashMap<String, serde_json::Value>,
    #[serde(default)]
    aliases: HashMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct RawPrice {
    #[serde(default)]
    input: Option<f64>,
    #[serde(default)]
    output: Option<f64>,
    #[serde(default, alias = "cacheRead")]
    cache_read: Option<f64>,
    #[serde(default, alias = "cacheWrite")]
    cache_write: Option<f64>,
}

fn is_valid_rate(rate: f64) -> bool {
    rate.is_finite() && rate >= 0.0
}

/// 解析覆盖文件内容。`Err` 表示整体 JSON 不合法，调用方应回退静态表。
pub fn parse_pricing_overrides(content: &str) -> Result<PricingOverrides, String> {
    let raw: RawPricingFile = parse_json_with_comments(content).map_err(|e| e.to_string())?;

    let models = raw
        .models
        .into_iter()
        .filter_map(|(name, raw)| {
            let name = name.trim().to_lowercase();
            if name.is_empty() {
                return None;
            }
            let raw: RawPrice = serde_json::from_value(raw).ok()?;
            let input = raw.input.filter(|v| is_valid_rate(*v))?;
            let output = raw.output.filter(|v| is_valid_rate(*v))?;
            let cache_read = raw.cache_read.filter(|v| is_valid_rate(*v));
            let cache_write = raw.cache_write.filter(|v| is_valid_rate(*v));
            Some((
                name,
                ModelPriceOverride {
                    input,
                    output,
                    cache_read,
                    cache_write,
                },
            ))
        })
        .collect();

    let aliases = raw
        .aliases
        .into_iter()
        .filter_map(|(alias, target_value)| {
            let alias = alias.trim().to_lowercase();
            let target = target_value
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())?
                .to_string();
            if alias.is_empty() {
                return None;
            }
            Some((alias, target))
        })
        .collect();

    Ok(PricingOverrides { models, aliases })
}

/// 模型名的候选匹配序列：完整名 → 去掉第一个 provider 前缀 → 只剩最后一段。
///
/// 例如 `openrouter/anthropic/claude-3.5-sonnet` 依次得到
/// `openrouter/anthropic/claude-3.5-sonnet`、`anthropic/claude-3.5-sonnet`、
/// `claude-3.5-sonnet`。全部小写。
fn model_name_candidates(model: &str) -> Vec<String> {
    let lower = model.trim().to_lowercase();
    let mut candidates = vec![lower.clone()];
    if let Some((_, rest)) = lower.split_once('/') {
        if !rest.is_empty() {
            candidates.push(rest.to_string());
        }
        if let Some((_, last)) = rest.rsplit_once('/') {
            if !last.is_empty() && last != rest {
                candidates.push(last.to_string());
            }
        }
    }
    candidates
}

impl PricingOverrides {
    /// 精确模型名 → 去 provider 前缀的模型名。
    pub fn lookup_model(&self, model: &str) -> Option<ModelPriceOverride> {
        model_name_candidates(model)
            .into_iter()
            .find_map(|name| self.models.get(&name).copied())
    }

    /// 别名查找：别名键按完整名 → 去前缀名的顺序匹配，返回目标模型名。
    ///
    /// 只解析一跳，不递归跟随别名链，避免循环别名。
    pub fn lookup_alias_target(&self, model: &str) -> Option<String> {
        model_name_candidates(model)
            .into_iter()
            .find_map(|name| self.aliases.get(&name).cloned())
    }

    pub fn is_empty(&self) -> bool {
        self.models.is_empty() && self.aliases.is_empty()
    }

    /// 覆盖表中登记的模型条数（测试与诊断用）。
    pub fn model_count(&self) -> usize {
        self.models.len()
    }
}

struct CachedOverrides {
    path: PathBuf,
    stamp: Option<(SystemTime, u64)>,
    overrides: Arc<PricingOverrides>,
}

static CACHE: Mutex<Option<CachedOverrides>> = Mutex::new(None);

/// 读取 `<global_star_dir>/model-pricing.json` 的覆盖表（带 mtime 缓存）。
pub fn load_pricing_overrides() -> Arc<PricingOverrides> {
    load_pricing_overrides_at(&Storage::model_pricing_path())
}

/// 读取指定路径的覆盖表（带 mtime 缓存）。路径变化或文件变化都会重新加载。
pub fn load_pricing_overrides_at(path: &Path) -> Arc<PricingOverrides> {
    let stamp = file_stamp(path);
    let mut cache = CACHE.lock();
    if let Some(cached) = cache.as_ref() {
        if cached.path == path && cached.stamp == stamp {
            return Arc::clone(&cached.overrides);
        }
    }
    let overrides = Arc::new(read_pricing_overrides(path));
    *cache = Some(CachedOverrides {
        path: path.to_path_buf(),
        stamp,
        overrides: Arc::clone(&overrides),
    });
    overrides
}

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
    Some((modified, metadata.len()))
}

fn read_pricing_overrides(path: &Path) -> PricingOverrides {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return PricingOverrides::default()
        }
        Err(err) => {
            log_failure(path, &format!("read failed: {err}"));
            return PricingOverrides::default();
        }
    };
    match parse_pricing_overrides(&content) {
        Ok(overrides) => overrides,
        Err(err) => {
            log_failure(path, &format!("parse failed: {err}"));
            PricingOverrides::default()
        }
    }
}

fn log_failure(path: &Path, reason: &str) {
    crate::utils::logging::append_debug_log_line(&format!(
        "[COST] Ignoring model pricing overrides at {}: {reason}",
        path.display()
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reads_models_and_aliases_case_insensitively() {
        let parsed = parse_pricing_overrides(
            r#"{
                "models": {
                    "OpenRouter/Anthropic/Claude-3.5-Sonnet": {
                        "input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75
                    }
                },
                "aliases": { "My-Gateway/Claude": "claude-3.5-sonnet" }
            }"#,
        )
        .expect("valid override file");
        assert_eq!(parsed.model_count(), 1);

        let price = parsed
            .lookup_model("openrouter/anthropic/claude-3.5-sonnet")
            .expect("exact match ignores case");
        assert_eq!(price.input, 3.0);
        assert_eq!(price.output, 15.0);
        assert_eq!(price.cache_read, Some(0.3));
        assert_eq!(price.cache_write, Some(3.75));

        assert_eq!(
            parsed.lookup_alias_target("my-gateway/claude").as_deref(),
            Some("claude-3.5-sonnet")
        );
    }

    #[test]
    fn lookup_prefers_exact_then_strips_provider_prefix() {
        let parsed = parse_pricing_overrides(
            r#"{
                "models": {
                    "claude-3.5-sonnet": { "input": 1.0, "output": 2.0 },
                    "openrouter/claude-3.5-sonnet": { "input": 4.0, "output": 8.0 }
                }
            }"#,
        )
        .expect("valid");

        // 完整名命中时不再去前缀。
        assert_eq!(
            parsed
                .lookup_model("openrouter/claude-3.5-sonnet")
                .map(|p| p.input),
            Some(4.0)
        );
        // 两级前缀：先去掉第一个前缀，再看最后一段。
        assert_eq!(
            parsed
                .lookup_model("openrouter/anthropic/claude-3.5-sonnet")
                .map(|p| p.input),
            Some(1.0)
        );
        assert!(parsed.lookup_model("vendor/unknown-model").is_none());
    }

    #[test]
    fn invalid_entries_are_skipped_without_dropping_valid_ones() {
        let parsed = parse_pricing_overrides(
            r#"{
                "models": {
                    "negative": { "input": -1.0, "output": 2.0 },
                    "missing-output": { "input": 1.0 },
                    "wrong-type": { "input": "cheap", "output": 2.0 },
                    "valid": { "input": 0.0, "output": 0.0 }
                },
                "aliases": { "": "valid", "empty-target": "  " }
            }"#,
        )
        .expect("object shape is valid even if some entries are not");
        assert_eq!(parsed.model_count(), 1);
        assert!(parsed.lookup_model("valid").is_some());
        assert!(parsed.lookup_model("negative").is_none());
        assert!(parsed.lookup_alias_target("").is_none());
    }

    #[test]
    fn malformed_json_is_an_error() {
        assert!(parse_pricing_overrides("{ not json").is_err());
        assert!(parse_pricing_overrides(r#"{ "models": [] }"#).is_err());
    }

    #[test]
    fn missing_file_loads_empty_overrides() {
        let dir = tempfile::tempdir().expect("temp dir");
        let overrides = load_pricing_overrides_at(&dir.path().join("absent.json"));
        assert!(overrides.is_empty());
        assert!(overrides.lookup_model("gpt-4o").is_none());
    }

    #[test]
    fn bad_json_file_falls_back_to_empty_overrides() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("broken.json");
        std::fs::write(&path, "{ this is not json").expect("write broken file");
        let overrides = load_pricing_overrides_at(&path);
        assert!(overrides.is_empty());
    }

    #[test]
    fn file_changes_are_picked_up_without_restart() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("pricing.json");
        std::fs::write(
            &path,
            r#"{ "models": { "my-model": { "input": 1.0, "output": 2.0 } } }"#,
        )
        .expect("write first version");
        assert_eq!(
            load_pricing_overrides_at(&path)
                .lookup_model("my-model")
                .map(|p| p.input),
            Some(1.0)
        );

        // 长度不同保证 stamp 变化，不依赖 mtime 分辨率。
        std::fs::write(
            &path,
            r#"{ "models": { "my-model": { "input": 10.5, "output": 20.5, "cache_read": 0.5 } } }"#,
        )
        .expect("write second version");
        let price = load_pricing_overrides_at(&path)
            .lookup_model("my-model")
            .expect("updated model");
        assert_eq!(price.input, 10.5);
        assert_eq!(price.cache_read, Some(0.5));
    }
}

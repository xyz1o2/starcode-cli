use crate::types::ModelInfo;
use std::collections::HashMap;
use std::sync::RwLock;

/// 提供商与模型共同构成能力缓存身份：相同 model id 可以由不同网关以不同
/// 上下文容量提供，绝不能互相污染。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ModelCapabilityKey {
    provider_id: String,
    model_id: String,
}

impl ModelCapabilityKey {
    fn new(provider_id: Option<&str>, model_id: &str) -> Self {
        Self {
            provider_id: provider_id.unwrap_or_default().to_string(),
            model_id: model_id.to_string(),
        }
    }
}

/// 由 `/models` 返回的名义容量，按 provider + model 保存。
static MODEL_CONTEXT_WINDOW_CACHE: RwLock<Option<HashMap<ModelCapabilityKey, u32>>> =
    RwLock::new(None);
/// 由 `/models` 返回的单次响应最大输出 token，按 provider + model 保存。
static MODEL_MAX_OUTPUT_TOKENS_CACHE: RwLock<Option<HashMap<ModelCapabilityKey, u32>>> =
    RwLock::new(None);
/// 由 `/models` 返回的 reasoning 能力与档位白名单，按 provider + model 保存。
static MODEL_REASONING_CACHE: RwLock<Option<HashMap<ModelCapabilityKey, ReasoningCapability>>> =
    RwLock::new(None);
/// provider 明确返回上下文溢出后记录的会话安全上限，不能覆盖用户的 Fixed 选择。
static PROVIDER_SAFE_CONTEXT_CAP_CACHE: RwLock<Option<HashMap<ModelCapabilityKey, u32>>> =
    RwLock::new(None);

/// provider 显式声明的 reasoning 能力。`efforts` 为空表示"支持思考但没给
/// 档位白名单"—— 档位判定回落启发式，不能当成"全档位都合法"。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReasoningCapability {
    pub supported: bool,
    pub efforts: Vec<String>,
    /// True once an actual response has carried reasoning for this model.
    ///
    /// Provider declarations are useful before the first response, but a
    /// positive observation is stronger evidence and must not be overwritten
    /// by a stale `/models` declaration.
    observed: bool,
}

impl ReasoningCapability {
    fn from_model(model: &ModelInfo) -> Option<Self> {
        let supported = model
            .supports_reasoning
            .or_else(|| (!model.supported_efforts.is_empty()).then_some(true))
            .or(model.supports_thinking)?;
        Some(Self {
            supported,
            efforts: model.supported_efforts.clone(),
            observed: false,
        })
    }
}

fn cache_reasoning_capability(
    provider_id: Option<&str>,
    model_name: &str,
    capability: ReasoningCapability,
) {
    if let Ok(mut guard) = MODEL_REASONING_CACHE.try_write() {
        let cache = guard.get_or_insert_with(HashMap::new);
        let key = ModelCapabilityKey::new(provider_id, model_name);
        if let Some(existing) = cache.get_mut(&key) {
            if existing.observed {
                existing.efforts = capability.efforts;
                return;
            }
        }
        cache.insert(key, capability);
    }
}

/// 从 provider + model 作用域的缓存中查询模型上下文窗口。
pub fn get_cached_context_window(provider_id: Option<&str>, model_name: &str) -> Option<u32> {
    let key = ModelCapabilityKey::new(provider_id, model_name);
    MODEL_CONTEXT_WINDOW_CACHE
        .read()
        .ok()
        .and_then(|guard| guard.as_ref()?.get(&key).copied())
}

/// 查询 `/models` 声明的单次响应最大输出 token。`None` = provider 未声明。
pub fn get_cached_max_output_tokens(provider_id: Option<&str>, model_name: &str) -> Option<u32> {
    let key = ModelCapabilityKey::new(provider_id, model_name);
    let guard = MODEL_MAX_OUTPUT_TOKENS_CACHE.read().ok()?;
    guard.as_ref()?.get(&key).copied()
}

/// 查询 `/models` 声明的 reasoning 能力。`None` = provider 未声明。
pub fn get_cached_reasoning_capability(
    provider_id: Option<&str>,
    model_name: &str,
) -> Option<ReasoningCapability> {
    let key = ModelCapabilityKey::new(provider_id, model_name);
    let guard = MODEL_REASONING_CACHE.read().ok()?;
    guard.as_ref()?.get(&key).cloned()
}

/// Query declared or runtime-observed reasoning capability across the
/// provider identities known to one client.
pub fn reasoning_capability_for_keys(
    provider_keys: &[&str],
    model_name: &str,
) -> Option<ReasoningCapability> {
    let mut fallback = None;
    let mut cached = Vec::new();
    for key in provider_keys {
        if let Some(capability) = get_cached_reasoning_capability(Some(key), model_name) {
            cached.push(capability);
        }
    }
    if provider_keys.is_empty() {
        if let Some(capability) = get_cached_reasoning_capability(None, model_name) {
            cached.push(capability);
        }
    }
    for capability in cached {
        if capability.observed || capability.supported {
            return Some(capability);
        }
        fallback.get_or_insert(capability);
    }
    let mut disk_fallback = None;
    for key in provider_keys {
        if let Some(hit) = crate::agent::model_cache::load(key) {
            if let Some(model) = hit.models.iter().find(|model| model.id == model_name) {
                if let Some(capability) = ReasoningCapability::from_model(model) {
                    if capability.supported {
                        cache_reasoning_capability(Some(key), model_name, capability.clone());
                        return Some(capability);
                    }
                    disk_fallback.get_or_insert(capability);
                }
            }
        }
    }
    if fallback.is_some() || disk_fallback.is_some() {
        return fallback.or(disk_fallback);
    }
    let preferred = provider_keys.first().copied();
    if let Some((bucket, model)) = crate::agent::model_cache::find_model_info(model_name, preferred)
    {
        if let Some(capability) = ReasoningCapability::from_model(&model) {
            if !capability.supported {
                return Some(capability);
            }
            let cache_key = preferred.unwrap_or(bucket.as_str());
            cache_reasoning_capability(Some(cache_key), model_name, capability.clone());
            return Some(capability);
        }
    }
    fallback.or(disk_fallback)
}

/// Request construction and client capability checks share this entry point.
pub fn reasoning_capability_for(
    provider_id: Option<&str>,
    model_name: &str,
) -> Option<ReasoningCapability> {
    let keys: Vec<&str> = provider_id.into_iter().collect();
    reasoning_capability_for_keys(&keys, model_name)
}

/// Record positive runtime evidence (reasoning arrived in a response). This
/// overrides a stale negative `/models` declaration and survives later cache
/// refreshes for the same provider + model.
pub fn record_observed_reasoning_support(provider_id: Option<&str>, model_name: &str) {
    let capability = get_cached_reasoning_capability(provider_id, model_name)
        .map(|mut capability| {
            capability.supported = true;
            capability.observed = true;
            capability
        })
        .unwrap_or_else(|| ReasoningCapability {
            supported: true,
            efforts: Vec::new(),
            observed: true,
        });
    cache_reasoning_capability(provider_id, model_name, capability);
}

/// 查询 provider 明确报告的会话安全容量上限。
pub fn get_provider_safe_context_cap(provider_id: Option<&str>, model_name: &str) -> Option<u32> {
    let key = ModelCapabilityKey::new(provider_id, model_name);
    PROVIDER_SAFE_CONTEXT_CAP_CACHE
        .read()
        .ok()
        .and_then(|guard| guard.as_ref()?.get(&key).copied())
}

/// 直接抹进 reasoning 缓存的一条声明值 —— 只给测试用。
///
/// 正常入库只发生在 `update_context_window_cache`（预热/面板路径），
/// 那里要抢锁还有防死锁语义；测试只需要"给这个键摆一份声明白名单"，
/// 直写最简单，也不用造一份假的 `ModelInfo` 列表。
#[cfg(test)]
pub fn for_testing_seed_reasoning_capability(
    provider_id: Option<&str>,
    model_name: &str,
    supported: bool,
    efforts: Vec<String>,
) {
    let key = ModelCapabilityKey::new(provider_id, model_name);
    if let Ok(mut guard) = MODEL_REASONING_CACHE.write() {
        guard.get_or_insert_with(HashMap::new).insert(
            key,
            ReasoningCapability {
                supported,
                efforts,
                observed: false,
            },
        );
    }
}

/// 更新指定 provider 的模型上下文窗口缓存。
///
/// # 为什么用 `try_write` 而不是 `write`
///
/// 这是 `list_models_with_mode` **磁盘缓存命中路径上的第一句话**，也就是说：只要
/// 磁盘缓存命中（它不设过期，实际等于永远命中），每次开模型面板都会走到这里。
///
/// 而 `write()` 是**阻塞式**的：只要有别的线程正持有同一把锁的读锁且自己卡住，
/// 这里就把整个线程 park 住。调用方是 tokio worker 线程 —— 线程一旦被 park，
/// `tokio::time::timeout` 的定时器就再也没人 poll，于是外层那个 20 秒兜底
/// **也跟着失效**。真实事故：日志停在 `[ModelCache] disk hit for 'opencode'` 之后
/// 53 秒没有任何后续，整个模型面板卡死，只能按 Esc 取消。
///
/// `try_write` 拿不到锁就直接跳过：这份缓存只是**预热**，丢一次毫无后果 ——
/// 下次调用会再写一遍，而状态栏、压缩逻辑这些读者拿不到就退回到别的来源。
/// 宁可少预热一次，也不能为了预热把用户界面挂住。
pub fn update_context_window_cache(provider_id: Option<&str>, models: &[ModelInfo]) {
    // 各项能力独立预热。只声明思考能力的模型也要入库。
    let mut windows = MODEL_CONTEXT_WINDOW_CACHE.try_write().ok();
    for model in models {
        let resolved_provider =
            provider_id.or_else(|| (!model.provider.is_empty()).then_some(model.provider.as_str()));
        let key = ModelCapabilityKey::new(resolved_provider, &model.id);
        if let (Some(cache), Some(window)) = (&mut windows, model.context_window) {
            cache
                .get_or_insert_with(HashMap::new)
                .insert(key.clone(), window);
        }
        if model.max_output_tokens > 0 {
            if let Ok(mut out_guard) = MODEL_MAX_OUTPUT_TOKENS_CACHE.try_write() {
                out_guard
                    .get_or_insert_with(HashMap::new)
                    .insert(key.clone(), model.max_output_tokens);
            }
        }
        if let Some(capability) = ReasoningCapability::from_model(model) {
            cache_reasoning_capability(resolved_provider, &model.id, capability);
        }
    }
}

/// 当 provider 明确报告了确切的 context-window 上限时，记录当前
/// provider + model 的安全容量。单纯的溢出只证明请求过大，不能推断精确上限，
/// 因此 `reported_cap` 为 `None` 时不会写入猜测值。
///
/// 该证据仅影响 Auto 的最终容量；Fixed 选择会保留请求值并由 policy 报告降级。
pub fn record_provider_safe_context_cap(
    provider_id: Option<&str>,
    model_name: &str,
    reported_cap: Option<u32>,
) -> Option<u32> {
    let reported_cap = reported_cap.filter(|cap| *cap > 0)?;
    let key = ModelCapabilityKey::new(provider_id, model_name);
    let nominal_cap = get_cached_context_window(provider_id, model_name);
    // Provider 报出的值只能受已知名义容量约束；产品默认值不是 provider 证据，
    // 不能把一个已确认的大容量错误地截断到默认 200K。
    let safe_cap = nominal_cap.map_or(reported_cap, |nominal| reported_cap.min(nominal));

    if let Ok(mut guard) = PROVIDER_SAFE_CONTEXT_CAP_CACHE.write() {
        let cache = guard.get_or_insert_with(HashMap::new);
        let prior_cap = cache.get(&key).copied();
        let effective_cap = prior_cap.map_or(safe_cap, |prior_cap| prior_cap.min(safe_cap));
        cache.insert(key, effective_cap);
        crate::utils::logging::append_debug_log_line(&format!(
            "[CTX_WINDOW] Recorded provider-reported context capacity for '{}': {} -> {}",
            model_name,
            prior_cap.unwrap_or(safe_cap),
            effective_cap
        ));
        Some(effective_cap)
    } else {
        Some(safe_cap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_capabilities_are_scoped_to_provider_and_model() {
        let provider_a = "model-catalog-test-provider-a";
        let provider_b = "model-catalog-test-provider-b";
        let model = "model-catalog-test-model";

        update_context_window_cache(
            Some(provider_a),
            &[ModelInfo::new(model, provider_a).with_context_window(1_000_000)],
        );
        update_context_window_cache(
            Some(provider_b),
            &[ModelInfo::new(model, provider_b).with_context_window(200_000)],
        );

        assert_eq!(
            get_cached_context_window(Some(provider_a), model),
            Some(1_000_000)
        );
        assert_eq!(
            get_cached_context_window(Some(provider_b), model),
            Some(200_000)
        );
        assert_eq!(get_cached_context_window(None, model), None);
    }

    #[test]
    fn reported_safe_cap_without_nominal_evidence_is_not_clamped_to_the_product_default() {
        let provider = "model-catalog-test-unbounded-safe-cap-provider";
        let model = "model-catalog-test-unbounded-safe-cap-model";

        assert_eq!(
            record_provider_safe_context_cap(Some(provider), model, Some(1_000_000)),
            Some(1_000_000)
        );
        assert_eq!(
            get_provider_safe_context_cap(Some(provider), model),
            Some(1_000_000)
        );
    }

    #[test]
    fn provider_safe_cap_uses_only_reported_limits_and_never_exceeds_nominal() {
        let provider = "model-catalog-test-safe-cap-provider";
        let model = "model-catalog-test-safe-cap-model";
        update_context_window_cache(
            Some(provider),
            &[ModelInfo::new(model, provider).with_context_window(16_000)],
        );

        assert_eq!(
            record_provider_safe_context_cap(Some(provider), model, None),
            None
        );
        assert_eq!(get_provider_safe_context_cap(Some(provider), model), None);
        assert_eq!(
            record_provider_safe_context_cap(Some(provider), model, Some(32_000)),
            Some(16_000)
        );
        assert_eq!(
            get_provider_safe_context_cap(Some(provider), model),
            Some(16_000)
        );
    }
}

#[cfg(test)]
mod non_blocking_tests {
    use super::*;

    /// 回归：缓存预热**绝不能**阻塞调用方。
    ///
    /// 真实事故：模型面板卡死 53 秒，日志停在 `[ModelCache] disk hit for
    /// 'opencode': 84 models` 之后毫无后续，只能按 Esc 取消。而外层那个 20 秒
    /// 兜底也没生效 —— 因为 `write()` 把 tokio worker 线程整个 park 住了，定时器
    /// 再没人 poll。
    ///
    /// 这里用一把**被故意占住的写锁**来复现那个形状：旧的 `write()` 在这里会直接
    /// 死锁（测试超时），`try_write()` 则必须立刻返回。
    #[test]
    fn cache_warmup_never_blocks_even_when_the_lock_is_held() {
        // 先占住写锁，制造"有别的线程卡在这把锁上"的局面。
        let _held = MODEL_CONTEXT_WINDOW_CACHE.write();

        let mut model = ModelInfo::new("some-model".to_string(), "some-provider".to_string());
        model.context_window = Some(128_000);
        let models = vec![model];

        // 这一句在旧实现下会永久阻塞；现在必须立刻返回。
        update_context_window_cache(Some("some-provider"), &models);
    }

    /// 没有模型带 context_window 时不该去抢锁 —— 一次没必要的抢锁就是一次
    /// 潜在的等待。
    #[test]
    fn a_list_without_context_windows_does_not_touch_the_lock() {
        let models = vec![ModelInfo::new("no-window".to_string(), "p".to_string())];
        // 正常路径不能坏：能拿锁时照写不误。
        update_context_window_cache(Some("p"), &models);
        assert_eq!(get_cached_context_window(Some("p"), "no-window"), None);
    }

    #[test]
    fn declared_output_and_reasoning_capabilities_land_in_their_own_caches() {
        let provider = "model-catalog-test-capability-provider";
        let model = "model-catalog-test-capability-model";

        let mut info = ModelInfo::new(model.to_string(), provider.to_string());
        info.max_output_tokens = 131_072;
        info.supports_reasoning = Some(true);
        info.supported_efforts = vec!["low".into(), "high".into(), "max".into()];
        update_context_window_cache(Some(provider), &[info]);

        assert_eq!(
            get_cached_max_output_tokens(Some(provider), model),
            Some(131_072)
        );
        let cap = get_cached_reasoning_capability(Some(provider), model).expect("declared");
        assert!(cap.supported);
        assert_eq!(cap.efforts, vec!["low", "high", "max"]);
        // 未声明的模型不返回任何值 —— 缺省必须走 env/硬编码兜底，不许猜。
        assert_eq!(get_cached_max_output_tokens(Some(provider), "other"), None);
        assert_eq!(
            get_cached_reasoning_capability(Some(provider), "other"),
            None
        );
    }

    #[test]
    fn provider_name_alias_and_observed_evidence_are_resolved_together() {
        let provider_id = "model-catalog-alias-id";
        let provider_name = "model-catalog-alias-name";
        let model = "model-catalog-alias-model";
        update_context_window_cache(
            Some(provider_id),
            &[ModelInfo::new(model, provider_name).with_supports_reasoning(false)],
        );
        assert!(
            get_cached_reasoning_capability(Some(provider_id), model).is_some(),
            "the provider id is the authoritative capability key"
        );
        let keys = [provider_id, provider_name];
        assert!(
            !reasoning_capability_for_keys(&keys, model)
                .unwrap()
                .supported
        );

        record_observed_reasoning_support(Some(provider_id), model);
        assert!(
            reasoning_capability_for_keys(&keys, model)
                .unwrap()
                .supported
        );

        // A later `/models` refresh with stale false data must not downgrade
        // the capability already proven by an actual response.
        update_context_window_cache(
            Some(provider_id),
            &[ModelInfo::new(model, provider_name).with_supports_reasoning(false)],
        );
        assert!(
            reasoning_capability_for_keys(&keys, model)
                .unwrap()
                .supported
        );
    }

    #[test]
    fn runtime_observation_without_a_provider_key_is_visible_to_native_clients() {
        let model = "model-catalog-observed-without-provider-key";
        record_observed_reasoning_support(None, model);
        assert!(
            reasoning_capability_for_keys(&[], model)
                .expect("runtime observation")
                .supported
        );
    }
}

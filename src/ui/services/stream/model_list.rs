//! 模型列表状态、缓存预填充与声明候选集合并。
//!
//! 在 UI 更新线程同步修改状态，缓存未命中时沿用原有回退语义，不产生新的错误
//! 或后台任务。父模块通过显式重导出保留现有调用路径。

use crate::ui::state::store::ChatState;

/// 进入 Models 时保留已有列表，并在后台强制刷新；进行中的请求不重复发送。
pub(crate) async fn refresh_models_on_entry(
    state: &mut ChatState,
    agent_tx: &tokio::sync::mpsc::Sender<crate::runtime::messages::AgentRequest>,
) -> bool {
    if state.models_loading() {
        return false;
    }
    let provider_id = state
        .current_provider_id
        .clone()
        .unwrap_or_else(|| crate::agent::model_cache::DEFAULT_BUCKET.to_string());
    seed_models_from_disk_cache(state, &provider_id);
    state.awaiting_models = true;
    state.awaiting_models_since = Some(std::time::Instant::now());
    if agent_tx
        .send(crate::runtime::messages::AgentRequest::ListModels { force: true })
        .await
        .is_err()
    {
        state.awaiting_models = false;
        state.awaiting_models_since = None;
        return false;
    }
    true
}

/// 把一份模型列表灌进 UI state。
///
/// `StreamMessage::ModelsList` 和"打开面板前先读磁盘缓存"两条路径共用，
/// 避免缓存命中时和网络返回时渲染出不一致的状态。
pub(crate) fn apply_models_to_state(
    state: &mut ChatState,
    models: &[crate::types::ModelInfo],
    cache_age_secs: Option<u64>,
) {
    // 刷新请求可能经过多个 provider，期间会收到空的中间列表。不要把当前
    // 面板瞬间清空：那会让 Ctrl+P 的内容闪没，再在下一条响应到达时跳回来。
    // 初次加载时本来就是空列表，仍由 awaiting_models 渲染 Loading。
    if models.is_empty() && !state.available_models.is_empty() {
        state.awaiting_models = true;
        state
            .awaiting_models_since
            .get_or_insert_with(std::time::Instant::now);
        return;
    }
    state.available_models = models.iter().map(|m| m.id.clone()).collect();
    state.available_models_info = models.to_vec(); // 保存完整的模型信息
    state.set_models_list_age(cache_age_secs);
    state.model_provider_map.clear();
    for m in models {
        if !m.provider.is_empty() {
            state
                .model_provider_map
                .insert(m.id.clone(), m.provider.clone());
        }
    }
    // 如果当前有模型，更新其 thinking 支持状态
    if !state.current_model.is_empty() {
        state.current_model_supports_thinking = models
            .iter()
            .find(|m| m.id == state.current_model)
            .and_then(|m| m.supports_thinking);
    }
}

/// 打开模型面板前，先用磁盘缓存把列表填上，让面板立刻有内容可显示。
///
/// 之前列表为空时 UI 先画 "Loading models..."，再等 `ListModels` 回来 ——
/// 可这条请求走的是便宜路径（`force = false`），命中磁盘缓存时几乎立刻返回，
/// 于是用户每次开面板都被闪一下假 loading，明明不需要任何网络等待。
///
/// 这里在发请求之前同步读一次磁盘缓存（纯文件读，不阻塞），面板打开即有真实
/// 列表；随后那条 `ListModels` 仍照发，拿到新数据再覆盖。
///
/// 返回是否命中。已有列表时不做任何事（用户刚拉过的新列表比旧缓存新）。
pub(crate) fn seed_models_from_disk_cache(state: &mut ChatState, provider_id: &str) -> bool {
    if !state.available_models.is_empty() {
        return false;
    }
    let Some(hit) = crate::agent::model_cache::load(provider_id) else {
        return false;
    };
    apply_models_to_state(state, &hit.models, Some(hit.age_secs));
    true
}

/// 把「磁盘缓存里这个 provider 的模型」与「用户声明的候选集」**合并**成面板列表。
///
/// # 为什么要合而不是取一个
///
/// 用户只配了 url + apikey（没配模型），provider 的候选集是空的，一切靠 API
/// 自动发现 —— 这条路上模型面板显示的是完整列表，没问题。
///
/// 但只要用户在表单里写了哪怕一个模型名，之前那段代码就把 `available_models`
/// 整个**替换**成了声明的那几个：API 明明还返回了另外十几个模型，面板上却只看得到
/// 用户写的那一个，得再点一次刷新才补得回来。用户描述的"下次再选时候它会只有
/// 这一个模型"就是这个。
///
/// 声明的候选集是「用户钦定要用这些」，API 的列表是「这家实际提供这些」——
/// 两者是**并集**，不是二选一。声明的排在前面（用户的优先级），API 发现的补在后面。
pub(crate) fn merge_declared_and_discovered_models(
    state: &mut ChatState,
    provider_id: &str,
    declared: &[String],
) {
    let cached = crate::agent::model_cache::load(provider_id);
    merge_declared_and_discovered_models_with(state, provider_id, declared, cached);
}

/// 合并逻辑本体，缓存由调用方给。
///
/// 生产路径走 [`merge_declared_and_discovered_models`]（从磁盘缓存读）；测试直接
/// 传 `load_from_path` 的结果，**不碰 `STAR_MODEL_CACHE_PATH`** —— 那是进程级
/// 环境变量，并行跑的两个用例会互相覆盖对方的缓存文件（一个用例单跑也失败）。
fn merge_declared_and_discovered_models_with(
    state: &mut ChatState,
    provider_id: &str,
    declared: &[String],
    cached: Option<crate::agent::model_cache::CachedModels>,
) {
    let mut merged: Vec<String> = declared.to_vec();
    let mut seen: std::collections::HashSet<String> = merged.iter().cloned().collect();

    // 磁盘缓存里这个 provider 曾经拉到的模型 —— 大多数情况下不用等网络。
    if let Some(hit) = cached {
        for model in &hit.models {
            if model.provider == provider_id && seen.insert(model.id.clone()) {
                merged.push(model.id.clone());
            }
        }
    }

    state.available_models = merged.clone();
    state.model_provider_map = merged
        .iter()
        .map(|model| (model.clone(), provider_id.to_string()))
        .collect();
    state.awaiting_models = false;
    state.awaiting_models_since = None;
}

#[cfg(test)]
mod tests {
    use super::{merge_declared_and_discovered_models_with, refresh_models_on_entry};
    use crate::runtime::messages::AgentRequest;
    use crate::ui::state::store::ChatState;

    #[tokio::test]
    async fn entering_models_refreshes_cached_models_and_deduplicates_requests() {
        let mut state = ChatState::test_fixture();
        state.available_models = vec!["cached-model".to_string()];
        state
            .model_provider_map
            .insert("cached-model".into(), "example".into());
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);

        assert!(refresh_models_on_entry(&mut state, &tx).await);
        assert!(matches!(
            rx.try_recv(),
            Ok(AgentRequest::ListModels { force: true })
        ));
        assert!(state.models_loading());
        assert!(state.awaiting_models_since.is_some());
        assert_eq!(state.available_models, ["cached-model"]);
        assert_eq!(
            state
                .model_provider_map
                .get("cached-model")
                .map(String::as_str),
            Some("example")
        );
        assert!(!refresh_models_on_entry(&mut state, &tx).await);
        assert!(rx.try_recv().is_err());

        // 上次刷新结束后再次进入，即使有列表也必须重新刷新。
        state.awaiting_models = false;
        state.awaiting_models_since = None;
        assert!(refresh_models_on_entry(&mut state, &tx).await);
        assert!(matches!(
            rx.try_recv(),
            Ok(AgentRequest::ListModels { force: true })
        ));
    }

    #[tokio::test]
    async fn failed_model_refresh_send_clears_loading_and_keeps_cached_models() {
        let mut state = ChatState::test_fixture();
        state.available_models = vec!["cached-model".to_string()];
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        drop(rx);
        assert!(!refresh_models_on_entry(&mut state, &tx).await);
        assert!(!state.awaiting_models);
        assert!(state.awaiting_models_since.is_none());
        assert_eq!(state.available_models, ["cached-model"]);
    }

    #[tokio::test]
    async fn entering_models_retries_an_expired_refresh() {
        let mut state = ChatState::test_fixture();
        state.available_models = vec!["cached-model".to_string()];
        state.awaiting_models = true;
        state.awaiting_models_since =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(60));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        assert!(refresh_models_on_entry(&mut state, &tx).await);
        assert!(state.models_loading());
        assert!(matches!(
            rx.try_recv(),
            Ok(AgentRequest::ListModels { force: true })
        ));
    }

    /// 面板列表必须是「声明的候选」与「API 发现的」的**并集**。
    ///
    /// 用户只配了 url + apikey 时候选集是空的，一切靠 API 自动发现；但只要
    /// 他在表单里写了哪怕一个模型名，之前那段代码就把整个列表**替换**成了声明
    /// 的那几个 —— API 明明还返回了另外十几个模型，面板上却只看得到一个，
    /// 得再点一次刷新才补得回来。
    ///
    /// 缓存从临时文件**直接读进函数**，不碰 `STAR_MODEL_CACHE_PATH`：那是进程级
    /// 环境变量，并行跑的两个用例会互相覆盖对方的缓存文件（单跑第二个也失败）。
    #[test]
    fn the_panel_lists_declared_and_discovered_models_together() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = dir.path().join("model-cache.json");
        crate::agent::model_cache::save_to_path(
            &cache,
            "e2e",
            &[
                crate::types::ModelInfo::new("discovered-a", "e2e"),
                crate::types::ModelInfo::new("discovered-b", "e2e"),
            ],
        );
        let cached = crate::agent::model_cache::load_from_path(&cache, "e2e");

        let mut state = ChatState::test_fixture();
        merge_declared_and_discovered_models_with(
            &mut state,
            "e2e",
            &["declared".to_string()],
            cached,
        );

        assert!(
            state.available_models.contains(&"declared".to_string()),
            "声明的候选必须在列表里: {:?}",
            state.available_models
        );
        assert!(
            state.available_models.contains(&"discovered-a".to_string()),
            "API 发现的模型也必须在列表里: {:?}",
            state.available_models
        );
        assert!(
            state.available_models.contains(&"discovered-b".to_string()),
            "API 发现的模型也必须在列表里: {:?}",
            state.available_models
        );
        // 声明的排前面 —— 那是用户钦定的优先级。
        assert_eq!(
            state.available_models.first().map(String::as_str),
            Some("declared"),
            "声明的候选必须排在最前"
        );
    }

    /// 别家 provider 的模型不能混进来 —— 缓存是按 provider 分桶的。
    #[test]
    fn only_this_providers_discovered_models_are_merged_in() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = dir.path().join("model-cache.json");
        crate::agent::model_cache::save_to_path(
            &cache,
            "other",
            &[crate::types::ModelInfo::new("someone-elses-model", "other")],
        );
        let cached = crate::agent::model_cache::load_from_path(&cache, "e2e");

        let mut state = ChatState::test_fixture();
        merge_declared_and_discovered_models_with(&mut state, "e2e", &[], cached);

        assert!(
            !state
                .available_models
                .contains(&"someone-elses-model".to_string()),
            "别家 provider 的模型不该进来: {:?}",
            state.available_models
        );
    }
}

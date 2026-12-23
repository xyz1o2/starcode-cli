/// 模型发现通道保留未完成状态与原始错误，不改变更新时机。
pub type ProviderModelReceiver = tokio::sync::watch::Receiver<Option<Result<Vec<String>, String>>>;

/// Provider 模型多选状态。
///
/// 上游列表保留原始顺序，过滤和名称排序只生成索引，不改变已选模型的优先级。
/// 网络结果由 service 在事件循环中接收，绘制只读取状态。
#[derive(Debug, Clone, Default)]
pub struct ProviderModelPicker {
    pub open: bool,
    pub models: Vec<String>,
    pub query: String,
    pub cursor: usize,
    /// 绘制记忆的可见行数，供 PageUp/PageDown 使用。
    pub page_size: usize,
    /// 上次绘制的列表区域，供鼠标命中测试使用。
    pub list_area: Option<ratatui::layout::Rect>,
    pub sort_by_name: bool,
    pub loaded: bool,
    pub error: Option<String>,
    pub pending: Option<ProviderModelReceiver>,
}

impl ProviderModelPicker {
    /// 索引指向原始列表；大小写折叠只用于显示排序和搜索，不改写模型 ID。
    pub fn visible_indices(&self) -> Vec<usize> {
        let query = self.query.to_lowercase();
        let mut indices: Vec<_> = self
            .models
            .iter()
            .enumerate()
            .filter(|(_, model)| model.to_lowercase().contains(&query))
            .map(|(index, _)| index)
            .collect();
        if self.sort_by_name {
            indices.sort_by_cached_key(|&index| {
                (
                    self.models[index].to_lowercase(),
                    self.models[index].clone(),
                )
            });
        }
        indices
    }

    /// 保留首次出现的顺序，忽略空 ID；刷新时补回已选但上游暂未返回的模型。
    pub fn set_models(&mut self, models: Vec<String>, selected: &[String]) {
        let mut seen = std::collections::HashSet::new();
        self.models = models
            .into_iter()
            .chain(selected.iter().cloned())
            .filter(|model| !model.trim().is_empty() && seen.insert(model.clone()))
            .collect();
        self.cursor = 0;
    }

    pub fn move_cursor(&mut self, delta: isize) {
        let max = self.visible_indices().len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(delta).min(max);
    }

    /// URL、认证或协议变化后，不允许沿用旧 endpoint 的发现列表或异步结果。
    pub fn invalidate(&mut self, selected: &[String]) {
        *self = Self::default();
        self.set_models(Vec::new(), selected);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_preserves_order_deduplicates_and_keeps_saved_models() {
        let mut picker = ProviderModelPicker::default();
        picker.set_models(
            vec!["zeta".into(), "Alpha".into(), "zeta".into(), "".into()],
            &["offline-model".into(), "Alpha".into()],
        );
        assert_eq!(picker.models, ["zeta", "Alpha", "offline-model"]);
        assert_eq!(picker.visible_indices(), [0, 1, 2]);
        picker.sort_by_name = true;
        assert_eq!(picker.visible_indices(), [1, 2, 0]);
        assert_eq!(picker.models[0], "zeta");
        picker.query = "ALP".into();
        assert_eq!(picker.visible_indices(), [1]);
    }

    #[test]
    fn cursor_is_bounded_for_large_and_empty_lists() {
        let mut picker = ProviderModelPicker::default();
        picker.set_models((0..2000).map(|i| format!("model-{i}")).collect(), &[]);
        picker.move_cursor(10000);
        assert_eq!(picker.cursor, 1999);
        picker.move_cursor(-10);
        assert_eq!(picker.cursor, 1989);
        picker.query = "no-match".into();
        picker.move_cursor(1);
        assert_eq!(picker.cursor, 0);
    }
}

use crate::types::StarMessage;
use async_trait::async_trait;

pub mod auto_compact;
pub mod cached_micro_compact;
pub mod compact_warning_hook;
pub mod context_collapse;
pub mod grouping;
pub mod micro_compact;
pub mod post_compact_cleanup;
pub mod reactive_compact;
pub mod session_memory_compact;
pub mod snip_compact;
pub mod time_based_config;
pub mod token_counter;
pub mod tool_output_compact;

/// 会**原地改写**旧 `role="tool"` 消息 `content` 的例行策略。
///
/// 它们不删消息、只在原位置把旧工具结果正文替换成「头 + 省略标记 + 尾」，
/// 服务端前缀缓存会从被改写的那条消息处断开。回合内（`compact_mid_turn` /
/// `predictive_compact_mid_turn`）跳过，延后到用户回合边界执行。
pub(crate) const IN_PLACE_REWRITE_STRATEGIES: &[&str] = &["tool_output_compact", "micro_compact"];

/// 压缩策略配置
#[derive(Debug, Clone)]
pub struct CompactConfig {
    /// 触发压缩的最大 token 数
    pub max_tokens: usize,
    /// 压缩目标 token 数
    pub target_tokens: usize,
    /// 是否启用自动压缩
    pub auto_compact_enabled: bool,
    /// 微压缩触发阈值（行数）
    pub micro_compact_threshold: usize,
    /// 是否启用语义相关性评分
    pub semantic_relevance_enabled: bool,
    /// 最近消息的权重（0.0-1.0）
    pub recency_weight: f64,
    /// 相关性权重（0.0-1.0）
    pub relevance_weight: f64,
    /// 工具结果的权重（0.0-1.0）
    pub tool_result_weight: f64,
}

impl Default for CompactConfig {
    fn default() -> Self {
        Self {
            max_tokens: 150_000,
            target_tokens: 100_000,
            auto_compact_enabled: true,
            micro_compact_threshold: 100,
            semantic_relevance_enabled: true,
            recency_weight: 0.4,
            relevance_weight: 0.4,
            tool_result_weight: 0.2,
        }
    }
}

impl CompactConfig {
    /// 从环境变量与自调覆盖层加载配置。
    ///
    /// 走 `core::self_tuning` 而不是直接读 env，是为了让模型能在运行中改这些值：
    /// 本函数由 `apply_runtime_snapshot` 每轮调用一次，所以覆盖层的写入会在
    /// 当前进程的下一次迭代生效，不需要重启。解析语义与改造前逐项保持一致
    /// （正整数过滤、"false"/"0" 为假、权重不设区间），因此用户既有的
    /// `STAR_*` 配置行为不变。
    pub fn from_env() -> Self {
        use crate::core::self_tuning as tuning;

        Self {
            max_tokens: tuning::positive_usize("compact.max_tokens").unwrap_or(150_000),
            target_tokens: tuning::positive_usize("compact.target_tokens").unwrap_or(100_000),
            auto_compact_enabled: tuning::bool_value("compact.auto_enabled").unwrap_or(true),
            micro_compact_threshold: tuning::usize_value("compact.micro_threshold").unwrap_or(100),
            semantic_relevance_enabled: tuning::bool_value("compact.semantic_relevance")
                .unwrap_or(true),
            recency_weight: tuning::f64_value("compact.weight.recency").unwrap_or(0.4),
            relevance_weight: tuning::f64_value("compact.weight.relevance").unwrap_or(0.4),
            tool_result_weight: tuning::f64_value("compact.weight.tool_result").unwrap_or(0.2),
        }
    }

    /// 以会话上下文策略为默认值构造压缩配置。显式设置（自调覆盖或环境变量）
    /// 依然优先，这样运维调优不会被一次 UI 选择悄悄覆盖。
    pub fn from_context_policy(
        policy: &crate::core::context_policy::ResolvedContextPolicy,
    ) -> Self {
        use crate::core::self_tuning as tuning;

        let mut config = Self::from_env();
        config.max_tokens = tuning::positive_usize("compact.max_tokens")
            .unwrap_or(policy.compact_max_tokens as usize);
        config.target_tokens = tuning::positive_usize("compact.target_tokens")
            .unwrap_or(policy.compact_target_tokens as usize);
        config
    }
}

/// 压缩策略 trait
#[async_trait]
pub trait CompactStrategy: Send + Sync {
    /// 策略名称
    fn name(&self) -> &str;

    /// 检查是否可以应用此策略
    fn can_apply(&self, messages: &[StarMessage], token_count: usize) -> bool;

    /// 应用压缩策略
    fn apply(&self, messages: &[StarMessage]) -> Vec<StarMessage>;

    /// 策略优先级（数值越小优先级越高）
    fn priority(&self) -> u32;
}

/// 压缩结果
#[derive(Debug, Clone)]
pub struct CompactResult {
    /// 压缩后的消息
    pub messages: Vec<StarMessage>,
    /// 是否执行了压缩
    pub was_compacted: bool,
    /// 原始 token 数量
    pub original_token_count: usize,
    /// 压缩后 token 数量
    pub new_token_count: usize,
    /// 使用的策略名称
    pub strategy_name: String,
    /// 压缩详情
    pub details: String,
}

/// 消息相关性评分
#[derive(Debug, Clone)]
pub struct MessageRelevanceScore {
    /// 消息索引
    pub index: usize,
    /// 时间相关性分数（0.0-1.0）
    pub recency_score: f64,
    /// 语义相关性分数（0.0-1.0）
    pub relevance_score: f64,
    /// 工具结果重要性分数（0.0-1.0）
    pub tool_result_score: f64,
    /// 综合分数（0.0-1.0）
    pub combined_score: f64,
}

/// 语义相关性分析器
pub struct RelevanceAnalyzer {
    /// 当前用户查询
    current_query: String,
    /// 当前上下文关键词
    context_keywords: Vec<String>,
    /// 权重配置
    weights: RelevanceWeights,
}

/// 相关性权重配置
#[derive(Debug, Clone)]
pub struct RelevanceWeights {
    pub recency: f64,
    pub relevance: f64,
    pub tool_result: f64,
}

impl RelevanceWeights {
    pub fn from_config(config: &CompactConfig) -> Self {
        Self {
            recency: config.recency_weight,
            relevance: config.relevance_weight,
            tool_result: config.tool_result_weight,
        }
    }
}

impl RelevanceAnalyzer {
    /// 创建新的相关性分析器
    pub fn new(current_query: &str, config: &CompactConfig) -> Self {
        let context_keywords = extract_keywords(current_query);
        Self {
            current_query: current_query.to_string(),
            context_keywords,
            weights: RelevanceWeights::from_config(config),
        }
    }

    /// 计算消息列表中每条消息的相关性分数
    pub fn score_messages(&self, messages: &[StarMessage]) -> Vec<MessageRelevanceScore> {
        let total_messages = messages.len();
        if total_messages == 0 {
            return Vec::new();
        }

        let mut scores = Vec::with_capacity(total_messages);

        for (index, message) in messages.iter().enumerate() {
            let recency_score = self.calculate_recency_score(index, total_messages);
            let relevance_score = self.calculate_relevance_score(message);
            let tool_result_score = self.calculate_tool_result_score(message);

            let combined_score = (recency_score * self.weights.recency)
                + (relevance_score * self.weights.relevance)
                + (tool_result_score * self.weights.tool_result);

            scores.push(MessageRelevanceScore {
                index,
                recency_score,
                relevance_score,
                tool_result_score,
                combined_score,
            });
        }

        scores
    }

    /// 计算时间相关性分数（越新越高）
    fn calculate_recency_score(&self, index: usize, total: usize) -> f64 {
        if total <= 1 {
            return 1.0;
        }
        // 线性衰减：最新的消息得分最高
        index as f64 / (total - 1) as f64
    }

    /// 计算语义相关性分数
    fn calculate_relevance_score(&self, message: &StarMessage) -> f64 {
        let content = match &message.content {
            Some(c) => c.to_lowercase(),
            None => return 0.0,
        };

        if self.context_keywords.is_empty() {
            return 0.5; // 默认中等相关性
        }

        // 计算关键词匹配比例
        let matches = self
            .context_keywords
            .iter()
            .filter(|keyword| content.contains(keyword.as_str()))
            .count();

        if self.context_keywords.is_empty() {
            return 0.5;
        }

        let match_ratio = matches as f64 / self.context_keywords.len() as f64;

        // 检查是否包含当前查询的直接引用
        let query_lower = self.current_query.to_lowercase();
        let has_direct_reference = content.contains(&query_lower);

        let base_score = match_ratio * 0.7;
        if has_direct_reference {
            (base_score + 0.3).min(1.0)
        } else {
            base_score
        }
    }

    /// 计算工具结果重要性分数
    fn calculate_tool_result_score(&self, message: &StarMessage) -> f64 {
        // 系统消息通常重要
        if message.role == "system" {
            return 0.9;
        }

        // 工具消息
        if message.role == "tool" {
            let content = match &message.content {
                Some(c) => c.to_lowercase(),
                None => return 0.3,
            };

            // 错误信息通常重要
            if content.contains("error")
                || content.contains("failed")
                || content.contains("failure")
            {
                return 0.8;
            }

            // 文件内容通常重要
            if content.contains("file") || content.contains("path") {
                return 0.6;
            }

            // 搜索结果可能重要
            if content.contains("found") || content.contains("match") || content.contains("result")
            {
                return 0.5;
            }

            return 0.4;
        }

        // 用户消息
        if message.role == "user" {
            return 0.7;
        }

        // 助手消息
        if message.role == "assistant" {
            return 0.5;
        }

        0.3
    }

    /// 根据相关性分数过滤和排序消息
    pub fn filter_messages_by_relevance(
        &self,
        messages: &[StarMessage],
        min_score: f64,
        max_messages: usize,
    ) -> Vec<StarMessage> {
        let scores = self.score_messages(messages);

        // 按综合分数排序
        let mut indexed_scores: Vec<(usize, f64)> =
            scores.iter().map(|s| (s.index, s.combined_score)).collect();

        indexed_scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        // 过滤低分消息并限制数量
        let mut result = Vec::new();
        for (index, score) in indexed_scores {
            if score >= min_score && result.len() < max_messages {
                result.push(messages[index].clone());
            }
        }

        // 按原始顺序排序
        result.sort_by(|a, b| {
            let a_idx = messages
                .iter()
                .position(|m| std::ptr::eq(m, a))
                .unwrap_or(0);
            let b_idx = messages
                .iter()
                .position(|m| std::ptr::eq(m, b))
                .unwrap_or(0);
            a_idx.cmp(&b_idx)
        });

        result
    }
}

/// 从文本中提取关键词
fn extract_keywords(text: &str) -> Vec<String> {
    let stop_words: std::collections::HashSet<&str> = [
        "the", "a", "an", "is", "are", "was", "were", "be", "been", "being", "have", "has", "had",
        "do", "does", "did", "will", "would", "could", "should", "may", "might", "can", "shall",
        "to", "of", "in", "for", "on", "with", "at", "by", "from", "as", "into", "through",
        "during", "before", "after", "above", "below", "between", "out", "off", "over", "under",
        "again", "further", "then", "once", "here", "there", "when", "where", "why", "how", "all",
        "both", "each", "few", "more", "most", "other", "some", "such", "no", "nor", "not", "only",
        "own", "same", "so", "than", "too", "very", "just", "because", "but", "and", "or", "if",
        "while", "this", "that", "these", "those", "it", "its",
    ]
    .iter()
    .cloned()
    .collect();

    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| word.len() >= 3 && !stop_words.contains(word))
        .map(|word| word.to_string())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect()
}

/// 预测性压缩配置
#[derive(Debug, Clone)]
pub struct PredictiveCompactConfig {
    /// 是否启用预测性压缩
    pub enabled: bool,
    /// 预估每轮次工具结果增长的token数（保守估计）
    pub estimated_tool_result_growth: usize,
    /// 预估每轮次模型输出的token数
    pub estimated_model_output: usize,
    /// 预测性压缩的安全边际（0.0-1.0）
    pub safety_margin: f64,
}

impl Default for PredictiveCompactConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            estimated_tool_result_growth: 15_000, // 保守估计15K tokens
            estimated_model_output: 8_000,        // 估计8K tokens
            safety_margin: 0.1,                   // 10%安全边际
        }
    }
}

impl PredictiveCompactConfig {
    pub fn from_env() -> Self {
        let enabled = std::env::var("STAR_PREDICTIVE_COMPACT_ENABLED")
            .ok()
            .map(|v| v.to_lowercase() != "false" && v != "0")
            .unwrap_or(true);

        let estimated_tool_result_growth = std::env::var("STAR_PREDICTED_TOOL_GROWTH")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(15_000);

        let estimated_model_output = std::env::var("STAR_PREDICTED_MODEL_OUTPUT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8_000);

        let safety_margin = std::env::var("STAR_PREDICTIVE_SAFETY_MARGIN")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.1);

        Self {
            enabled,
            estimated_tool_result_growth,
            estimated_model_output,
            safety_margin,
        }
    }

    /// 估算当前轮次的总增长
    pub fn estimate_turn_growth(&self) -> usize {
        let base_growth = self
            .estimated_tool_result_growth
            .saturating_add(self.estimated_model_output);

        (base_growth as f64 * (1.0 + self.safety_margin)) as usize
    }
}

/// 压缩管理器
///
/// 管理多个压缩策略，按优先级顺序尝试应用
pub struct CompactManager {
    strategies: Vec<Box<dyn CompactStrategy>>,
    config: CompactConfig,
    predictive_config: PredictiveCompactConfig,
}

impl CompactManager {
    /// 创建新的压缩管理器
    pub fn new(config: CompactConfig) -> Self {
        let mut strategies: Vec<Box<dyn CompactStrategy>> = vec![
            // 工具输出压缩策略（优先级最高）
            Box::new(tool_output_compact::ToolOutputCompactStrategy::new()),
            // 微压缩策略
            Box::new(
                micro_compact::MicroCompactStrategy::new()
                    .with_tool_output_threshold(config.micro_compact_threshold),
            ),
            // 自动压缩策略
            Box::new(auto_compact::AutoCompactStrategy::new(config.clone())),
            // 激进压缩策略（优先级最低）
            Box::new(
                snip_compact::SnipCompactStrategy::new().with_token_threshold(config.max_tokens),
            ),
        ];

        // 按优先级排序
        strategies.sort_by_key(|s| s.priority());

        let predictive_config = PredictiveCompactConfig::from_env();

        Self {
            strategies,
            config,
            predictive_config,
        }
    }

    /// 从环境变量创建压缩管理器
    pub fn from_env() -> Self {
        Self::new(CompactConfig::from_env())
    }

    /// 预测性压缩检查
    ///
    /// 估算当前轮次增长是否会超过上下文窗口，如果是则提前压缩
    pub fn predictive_compact(&self, messages: &[StarMessage]) -> Option<CompactResult> {
        self.predictive_compact_with(messages, false)
    }

    /// 回合内的预测性压缩：跳过会原地改写旧工具结果的例行策略。
    pub fn predictive_compact_mid_turn(&self, messages: &[StarMessage]) -> Option<CompactResult> {
        self.predictive_compact_with(messages, true)
    }

    fn predictive_compact_with(
        &self,
        messages: &[StarMessage],
        defer_in_place_rewrites: bool,
    ) -> Option<CompactResult> {
        if !self.predictive_config.enabled {
            return None;
        }

        let current_tokens = token_counter::count_tokens(messages);
        let estimated_growth = self.predictive_config.estimate_turn_growth();
        let projected_tokens = current_tokens.saturating_add(estimated_growth);

        // 如果预测的token数超过阈值，触发压缩
        if projected_tokens > self.config.max_tokens {
            crate::utils::logging::append_debug_log_line(
                &format!(
                    "[COMPACT] Predictive compaction triggered: current={}, estimated_growth={}, projected={}, threshold={}",
                    current_tokens, estimated_growth, projected_tokens, self.config.max_tokens
                )
            );

            let compact_result = self.compact_internal_with(
                messages,
                Some(estimated_growth),
                defer_in_place_rewrites,
            );

            if compact_result.was_compacted {
                return Some(compact_result);
            }
        }

        None
    }

    /// 获取预测性压缩配置
    pub fn predictive_config(&self) -> &PredictiveCompactConfig {
        &self.predictive_config
    }

    /// 获取配置
    pub fn config(&self) -> &CompactConfig {
        &self.config
    }

    /// 获取所有策略名称
    pub fn strategy_names(&self) -> Vec<&str> {
        self.strategies.iter().map(|s| s.name()).collect()
    }

    /// 检查是否需要压缩
    pub fn needs_compaction(&self, token_count: usize) -> bool {
        self.config.auto_compact_enabled && token_count > self.config.max_tokens
    }

    /// 执行压缩
    ///
    /// Preserves the system message prefix to maintain cache hit rates.
    /// Only compresses non-system messages (user/assistant/tool).
    pub fn compact(&self, messages: &[StarMessage]) -> CompactResult {
        self.compact_internal_with(messages, None, false)
    }

    /// 回合内的常规压缩：跳过会原地改写旧工具结果的例行策略。
    ///
    /// 例行策略（[`IN_PLACE_REWRITE_STRATEGIES`]）会原地改写旧 `role="tool"` 消息的
    /// `content`，让服务端前缀缓存从被改写的那条消息处断开。压缩延后到
    /// 用户回合边界（`message_processing::is_user_turn_boundary`）执行：
    /// 回合内不再改写中段历史，回合间仍能清理旧工具结果。
    ///
    /// 紧急兜底不受影响：`agent_llm::prepare_llm_call` 的 80% 预压缩、
    /// `force_compact_before_send`、90% 预算提示都仍然照跑。
    pub fn compact_mid_turn(&self, messages: &[StarMessage]) -> CompactResult {
        self.compact_internal_with(messages, None, true)
    }

    fn compact_internal_with(
        &self,
        messages: &[StarMessage],
        predicted_growth: Option<usize>,
        defer_in_place_rewrites: bool,
    ) -> CompactResult {
        let original_token_count = token_counter::count_tokens(messages);

        // Split messages into system prefix and non-system suffix.
        // The system prefix is preserved unchanged for cache stability.
        // Note: cached_system messages have role="system" with cache_control set.
        let mut system_prefix: Vec<StarMessage> = Vec::new();
        let mut non_system_start = 0usize;
        for (i, msg) in messages.iter().enumerate() {
            if msg.role == "system" {
                system_prefix.push(msg.clone());
                non_system_start = i + 1;
            } else {
                break;
            }
        }

        let non_system_msgs = &messages[non_system_start..];

        // If there are no non-system messages, nothing to compress
        if non_system_msgs.is_empty() {
            return CompactResult {
                messages: messages.to_vec(),
                was_compacted: false,
                original_token_count,
                new_token_count: original_token_count,
                strategy_name: "none".to_string(),
                details: "No non-system messages to compress".to_string(),
            };
        }

        // 按优先级顺序尝试策略（只压缩非系统消息）
        let mut best_predictive_result: Option<CompactResult> = None;
        for strategy in &self.strategies {
            // 回合内跳过会原地改写中段历史的例行策略（见 compact_mid_turn）。
            if defer_in_place_rewrites && IN_PLACE_REWRITE_STRATEGIES.contains(&strategy.name()) {
                continue;
            }
            let forced_for_prediction = predicted_growth.is_some()
                && matches!(strategy.name(), "auto_compact" | "snip_compact");
            if strategy.can_apply(non_system_msgs, original_token_count) || forced_for_prediction {
                let compressed_non_system = strategy.apply(non_system_msgs);
                let new_token_count = token_counter::count_tokens(&compressed_non_system)
                    + token_counter::count_tokens(&system_prefix);

                // 检查压缩是否有效
                if new_token_count < original_token_count {
                    // Reassemble: system prefix + compressed non-system messages
                    let mut new_messages = system_prefix.clone();
                    new_messages.extend(compressed_non_system);

                    let result = CompactResult {
                        messages: new_messages,
                        was_compacted: true,
                        original_token_count,
                        new_token_count,
                        strategy_name: strategy.name().to_string(),
                        details: format!(
                            "Applied {} compression: {} -> {} tokens (preserved {} system messages)",
                            strategy.name(),
                            original_token_count,
                            new_token_count,
                            system_prefix.len()
                        ),
                    };
                    let predicted_total =
                        predicted_growth.map(|growth| new_token_count.saturating_add(growth));
                    if predicted_total.is_none_or(|total| total <= self.config.max_tokens) {
                        return result;
                    }
                    if best_predictive_result
                        .as_ref()
                        .is_none_or(|best| new_token_count < best.new_token_count)
                    {
                        best_predictive_result = Some(result);
                    }
                }
            }
        }
        if let Some(result) = best_predictive_result {
            return result;
        }

        // 没有策略被应用
        CompactResult {
            messages: messages.to_vec(),
            was_compacted: false,
            original_token_count,
            new_token_count: original_token_count,
            strategy_name: "none".to_string(),
            details: "No compression needed".to_string(),
        }
    }

    /// 强制执行压缩（使用指定策略）
    pub fn compact_with_strategy(
        &self,
        messages: &[StarMessage],
        strategy_name: &str,
    ) -> Option<CompactResult> {
        let original_token_count = token_counter::count_tokens(messages);

        for strategy in &self.strategies {
            if strategy.name() == strategy_name {
                let new_messages = strategy.apply(messages);
                let new_token_count = token_counter::count_tokens(&new_messages);

                return Some(CompactResult {
                    messages: new_messages,
                    was_compacted: true,
                    original_token_count,
                    new_token_count,
                    strategy_name: strategy.name().to_string(),
                    details: format!(
                        "Applied {} compression: {} -> {} tokens",
                        strategy.name(),
                        original_token_count,
                        new_token_count
                    ),
                });
            }
        }

        None
    }

    /// 添加自定义策略
    pub fn add_strategy(&mut self, strategy: Box<dyn CompactStrategy>) {
        self.strategies.push(strategy);
        // 重新排序
        self.strategies.sort_by_key(|s| s.priority());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predictive_compaction_runs_before_the_current_limit_is_exceeded() {
        let config = CompactConfig {
            max_tokens: 5_500,
            target_tokens: 3_000,
            ..CompactConfig::default()
        };
        let mut manager = CompactManager::new(config);
        manager.predictive_config = PredictiveCompactConfig {
            enabled: true,
            estimated_tool_result_growth: 1_000,
            estimated_model_output: 0,
            safety_margin: 0.0,
        };

        let mut messages = vec![StarMessage::user("original task")];
        messages.extend(
            (0..8).map(|index| {
                StarMessage::assistant(format!("reply {index}: {}", "a".repeat(2_500)))
            }),
        );
        let current_tokens = token_counter::count_tokens(&messages);
        assert!(current_tokens < manager.config.max_tokens);
        assert!(
            current_tokens + manager.predictive_config.estimate_turn_growth()
                > manager.config.max_tokens
        );

        let result = manager
            .predictive_compact(&messages)
            .expect("projected growth should run compression");
        assert!(result.was_compacted);
        assert!(result.new_token_count < result.original_token_count);
        assert!(
            result.new_token_count + manager.predictive_config.estimate_turn_growth()
                <= manager.config.max_tokens
        );
        assert!(result
            .messages
            .iter()
            .any(|message| message.is_compact_summary));
    }
}

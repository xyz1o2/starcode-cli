use crate::core::token_limits::estimate_tokens;
use crate::llm::client::StarClient;
use crate::types::StarMessage;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 触发压缩的阈值比例（默认 95%）
const COMPRESSION_THRESHOLD_RATIO: f64 = 0.95;
/// 默认 Context Window 大小（由会话 context policy 统一派生）。
const DEFAULT_CONTEXT_WINDOW: usize = crate::core::context_policy::DEFAULT_CONTEXT_WINDOW as usize;
/// 压缩检查冷却时间 (秒) - 避免频繁检查
const DEFAULT_CHECK_COOLDOWN_SECS: u64 = 60;
/// Level 1 压缩保留的最近消息数
const LEVEL1_KEEP_RECENT: usize = 8;

/// Level 2 压缩保留的最近消息数
const LEVEL2_KEEP_RECENT: usize = 6;

/// 保留完整的系统前缀。切点落在并行工具结果中时，连同发起调用的
/// assistant 一起保留，避免刚返回的工具结果在模型读取前就被摘要。
fn summary_range(messages: &[StarMessage], keep_recent: usize) -> Option<std::ops::Range<usize>> {
    let prefix = crate::agent::message_processing::leading_system_count(messages);
    let end = crate::agent::message_processing::tool_group_start(
        messages,
        messages.len().saturating_sub(keep_recent),
    );
    // Re-summarize the earlier handoff only when there is new history to fold into it.
    (end > prefix && messages[prefix..end].iter().any(|m| m.role != "system"))
        .then_some(prefix..end)
}

/// 手动压缩与发送前的强制压缩共用此门槛，跳过时不消耗 once。
pub(crate) fn can_force_compress(messages: &[StarMessage]) -> bool {
    summary_range(messages, LEVEL1_KEEP_RECENT).is_some()
}

/// `formatCompactSummary`：剥掉 `<analysis>` 草稿块
/// （它只用于提升摘要质量，写完后没有信息价值），把 `<summary>` 块替换为
/// 可读的 `Summary:` 标题，并清理多余空行。
pub(crate) fn format_compact_summary(summary: &str) -> String {
    let mut formatted = strip_tag_block(summary, "analysis");

    if let Some(content) = extract_tag_block(&formatted, "summary") {
        formatted = formatted.replace(
            &format!("<summary>{}</summary>", content),
            &format!("Summary:\n{}", content.trim()),
        );
    }

    // 清理段落之间的多余空行
    while formatted.contains("\n\n\n") {
        formatted = formatted.replace("\n\n\n", "\n\n");
    }

    formatted.trim().to_string()
}

/// 删除成对 tag 包裹的整块内容（含 tag 本身）。没有闭合 tag 时不动原文。
fn strip_tag_block(text: &str, tag: &str) -> String {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    match (text.find(&open), text.find(&close)) {
        (Some(start), Some(close_pos)) => {
            let end = close_pos + close.len();
            let mut out = String::with_capacity(text.len());
            out.push_str(&text[..start]);
            out.push_str(&text[end..]);
            out
        }
        _ => text.to_string(),
    }
}

/// 提取成对 tag 内的内容。没有成对 tag 时返回 `None`。
fn extract_tag_block(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(text[start..end].to_string())
}

/// `getCompactUserSummaryMessage`：压缩后的延续消息。
///
/// `recent_messages_preserved` 对应同名参数——保留了最近消息时告诉模型
/// "Recent messages are preserved verbatim"，让它知道细节在后面而不是全在摘要里。
pub(crate) fn compact_continuation_message(
    summary: &str,
    recent_messages_preserved: bool,
) -> String {
    let formatted = format_compact_summary(summary);
    let mut message = format!(
        "This session is being continued from a previous conversation that ran out of context. \
         The summary below covers the earlier portion of the conversation.\n\n{}",
        formatted
    );

    if recent_messages_preserved {
        message.push_str("\n\nRecent messages are preserved verbatim.");
    }

    message.push_str(
        "\nContinue the conversation from where it left off without asking the user any further \
         questions. Resume directly — do not acknowledge the summary, do not recap what was \
         happening, do not preface with \"I'll continue\" or similar. Pick up the last task as \
         if the break never happened.",
    );

    message
}

/// 压缩注入消息的**直接续跑指令**部分，供已有 "Context was compressed…" 格式
/// 的注入点复用（那些消息自带压缩元信息，只需要补上续跑指令）。
pub(crate) fn compact_continuation_message_suffix() -> &'static str {
    "Continue the conversation from where it left off without asking the user any further \
     questions. Resume directly — do not acknowledge the summary, do not recap what was \
     happening, do not preface with \"I'll continue\" or similar. Pick up the last task as \
     if the break never happened."
}

/// 摘要将取代原文，不能用截断内容、只有草稿的回复或空标签覆盖历史。
fn validated_summary(response: crate::types::StarResponse) -> Result<String, String> {
    let invalid = || crate::core::i18n::t1("agent.compact.invalid_summary");
    let choice = response.choices.into_iter().next().ok_or_else(invalid)?;
    if matches!(
        choice.finish_reason.as_str(),
        "length" | "max_tokens" | "content_filter" | "refusal" | "tool_calls" | "tool_use"
    ) {
        return Err(invalid());
    }
    let content = choice.message.content.ok_or_else(invalid)?;
    let formatted = format_compact_summary(&content);
    if formatted.is_empty()
        || formatted == "Summary:"
        || formatted.contains("<analysis>")
        || formatted.contains("<summary>")
    {
        return Err(invalid());
    }
    Ok(content)
}

/// 根据上下文窗口大小动态计算压缩参数
fn dynamic_compression_params(context_window: usize) -> (usize, usize, u64) {
    // 返回 (min_tokens, buffer_tokens, cooldown_secs)
    match context_window {
        // 超大上下文 (1M+): 更宽松
        1_000_000.. => (100_000, 50_000, 120),
        // 大上下文 (200k-1M): 标准
        200_000.. => (50_000, 20_000, 90),
        // 中等上下文 (128k-200k): 稍紧凑
        128_000.. => (30_000, 15_000, 60),
        // 小上下文 (<128k): 更激进
        _ => (20_000, 10_000, 45),
    }
}

#[derive(Debug)]
pub struct CompressionResult {
    pub messages: Vec<StarMessage>,
    pub was_compacted: bool,
    pub original_token_count: usize,
    pub new_token_count: usize,
    pub threshold_tokens: usize,
    pub decision: &'static str,
}

#[derive(Debug, Clone)]
pub struct ContextCompressor {
    context_window: usize,
    /// 上次检查时间 (用于冷却)
    last_check_time: Arc<Mutex<Option<Instant>>>,
    /// 检查冷却时间 (秒)
    check_cooldown_secs: u64,
    /// 动态最小 token 阈值
    min_tokens: usize,
    /// 动态 buffer tokens
    buffer_tokens: usize,
}

/// Build the summarization prompt. `/compact <instructions>` asks the model to
/// keep specific details (for example "focus on the API changes"); automatic
/// compaction passes `None` and gets exactly the old prompt.
fn build_summary_prompt(
    au2_prompt: &str,
    history_text: &str,
    instructions: Option<&str>,
) -> String {
    let focus = instructions
        .map(str::trim)
        .filter(|instructions| !instructions.is_empty())
        .map(|instructions| {
            format!(
                "\n\n## Focus for This Compression:\n{}\nPreserve all details relevant to this focus.",
                instructions
            )
        })
        .unwrap_or_default();
    format!(
        "{}{}\n\n## Conversation History:\n{}",
        au2_prompt, focus, history_text
    )
}

impl ContextCompressor {
    /// 直接使用已解析的会话策略；调用方负责选择 Auto / Fixed 和 capability 证据。
    pub fn from_context_policy(
        policy: &crate::core::context_policy::ResolvedContextPolicy,
    ) -> Self {
        Self::new(Some(policy.effective_tokens as usize))
    }

    pub fn new(context_window: Option<usize>) -> Self {
        let env_window = std::env::var("STAR_CONTEXT_WINDOW")
            .ok()
            .and_then(|v| v.parse::<usize>().ok());

        // 1. 优先使用传入的 context_window
        // 2. 其次使用环境变量
        // 3. 尝试从模型缓存中获取
        // 4. 最后使用默认值
        let effective_window = context_window
            .or(env_window)
            .unwrap_or(DEFAULT_CONTEXT_WINDOW);

        let check_cooldown_secs = std::env::var("STAR_COMPRESS_CHECK_COOLDOWN")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_CHECK_COOLDOWN_SECS);

        // 根据上下文窗口大小动态计算参数
        let (min_tokens, buffer_tokens, dynamic_cooldown) =
            dynamic_compression_params(effective_window);

        // 使用环境变量覆盖冷却时间（如果设置了）
        let final_cooldown = if std::env::var("STAR_COMPRESS_CHECK_COOLDOWN").is_ok() {
            check_cooldown_secs
        } else {
            dynamic_cooldown
        };

        Self {
            context_window: effective_window,
            last_check_time: Arc::new(Mutex::new(None)),
            check_cooldown_secs: final_cooldown,
            min_tokens,
            buffer_tokens,
        }
    }

    /// 检查是否在冷却期内 (跳过压缩检查)
    fn is_in_cooldown(&self) -> bool {
        if let Ok(guard) = self.last_check_time.lock() {
            if let Some(last) = *guard {
                return last.elapsed() < Duration::from_secs(self.check_cooldown_secs);
            }
        }
        false
    }

    /// 更新检查时间
    fn update_check_time(&self) {
        if let Ok(mut guard) = self.last_check_time.lock() {
            *guard = Some(Instant::now());
        }
    }

    pub fn context_window(&self) -> usize {
        self.context_window
    }

    fn calculate_tokens(&self, messages: &[StarMessage]) -> usize {
        messages
            .iter()
            .map(|m| {
                let content_len = m.content.as_ref().map(|c| estimate_tokens(c)).unwrap_or(0);
                let tool_len = if let Some(calls) = &m.tool_calls {
                    calls.len() * 50
                } else {
                    0
                };
                content_len + tool_len
            })
            .sum()
    }

    fn perform_level_1_compression(
        &self,
        messages: Vec<StarMessage>,
        keep_recent: usize,
    ) -> (Vec<StarMessage>, bool) {
        let Some(range) = summary_range(&messages, keep_recent) else {
            return (messages, false);
        };
        let mut messages = messages;
        let mut changed = false;

        // Level 1 截断长度：工具输出保留前 N 字符
        let truncate_len = std::env::var("STAR_COMPRESS_TRUNCATE_CHARS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(300);

        for msg in &mut messages[range] {
            if msg.role != "tool" {
                continue;
            }
            let Some(content) = &msg.content else {
                continue;
            };
            let Some((end, _)) = content.char_indices().nth(truncate_len) else {
                continue;
            };
            let truncated = format!(
                "{}...\n[Truncated by ContextCompressor L1]",
                &content[..end]
            );
            if estimate_tokens(&truncated) < estimate_tokens(content) {
                msg.content = Some(truncated);
                changed = true;
            }
        }

        (messages, changed)
    }

    async fn generate_au2_summary(
        &self,
        messages: &[StarMessage],
        client: Option<&StarClient>,
        instructions: Option<&str>,
    ) -> Result<String, String> {
        let client = client.ok_or_else(|| crate::core::i18n::t1("agent.compact.no_client"))?;
        let au2_prompt = crate::core::prompts::summary::summary_prompt();
        let history_text = crate::core::prompts::summary::render_summary_history(messages);
        let prompt_message = StarMessage::user(build_summary_prompt(
            &au2_prompt,
            &history_text,
            instructions,
        ));

        let response = client
            .chat(vec![prompt_message], None, None, None)
            .await
            .map_err(|error| {
                // 上游错误可能包含请求正文，只向日志和界面传递错误类别。
                let kind = crate::llm::error_kind::LlmErrorKind::classify(&error.to_string());
                crate::core::i18n::t1("agent.compact.request_failed")
                    .replace("{reason}", &kind.label())
            })?;
        validated_summary(response)
    }

    /// 只替换确实节省 token 的区间。前缀与保留段原地不动，失败时也不必回滚。
    fn apply_summary(
        &self,
        messages: &mut Vec<StarMessage>,
        range: std::ops::Range<usize>,
        summary: &str,
    ) -> bool {
        let replacement = StarMessage::compact_summary(compact_continuation_message(
            summary,
            range.end < messages.len(),
        ));
        if self.calculate_tokens(std::slice::from_ref(&replacement))
            >= self.calculate_tokens(&messages[range.clone()])
        {
            return false;
        }
        messages.splice(range, [replacement]);
        true
    }

    /// 强制执行压缩逻辑
    pub async fn force_compress(
        &self,
        messages: Vec<StarMessage>,
        client: Option<&StarClient>,
        instructions: Option<&str>,
    ) -> Result<CompressionResult, Box<dyn std::error::Error + Send + Sync + 'static>> {
        let total_tokens = self.calculate_tokens(&messages);

        let mut result = CompressionResult {
            messages,
            was_compacted: false,
            original_token_count: total_tokens,
            new_token_count: total_tokens,
            threshold_tokens: 0,
            decision: "force_skipped_insufficient_messages",
        };
        let Some(range) = summary_range(&result.messages, LEVEL1_KEEP_RECENT) else {
            return Ok(result);
        };
        let summary = self
            .generate_au2_summary(&result.messages[range.clone()], client, instructions)
            .await
            .inspect_err(|error| {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[COMPACT] Forced summary failed: {error}"
                ));
            })?;
        if !self.apply_summary(&mut result.messages, range, &summary) {
            result.decision = "force_skipped_ineffective";
            return Ok(result);
        }
        result.was_compacted = true;
        result.new_token_count = self.calculate_tokens(&result.messages);
        result.decision = "force_au2_summary";
        Ok(result)
    }

    /// 只有跨过冷却、阈值、消息数和一级裁剪后，才真正进入摘要阶段。
    pub(crate) async fn compress_if_needed(
        &self,
        messages: Vec<StarMessage>,
        client: Option<&StarClient>,
        before_summary: impl std::future::Future<Output = Result<(), String>>,
    ) -> Result<CompressionResult, Box<dyn std::error::Error + Send + Sync>> {
        // 冷却检查: 如果在冷却期内，跳过压缩检查
        if self.is_in_cooldown() {
            let total_tokens = self.calculate_tokens(&messages);
            return Ok(CompressionResult {
                messages,
                was_compacted: false,
                original_token_count: total_tokens,
                new_token_count: total_tokens,
                threshold_tokens: 0,
                decision: "cooldown_skip",
            });
        }

        let total_tokens = self.calculate_tokens(&messages);

        // 更新检查时间
        self.update_check_time();

        let ratio = std::env::var("STAR_COMPRESSION_THRESHOLD")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(COMPRESSION_THRESHOLD_RATIO);

        // 使用动态参数（根据上下文窗口大小自动调整）
        let min_tokens = std::env::var("STAR_COMPRESSION_MIN_TOKENS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(self.min_tokens);

        // threshold = window − autocompact buffer（是固定的
        // 13_000）。这里 buffer 按窗口大小分档（10K–50K），同时保留比例下限作为
        // 大窗口时的保守地板。buffer 可用 STAR_COMPRESSION_BUFFER_TOKENS 覆盖。
        let buffer_tokens = std::env::var("STAR_COMPRESSION_BUFFER_TOKENS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(self.buffer_tokens);
        let ratio_threshold = (self.context_window as f64 * ratio) as usize;
        let ratio_threshold =
            ratio_threshold.max(self.context_window.saturating_sub(buffer_tokens));
        let threshold = ratio_threshold.max(min_tokens);

        if total_tokens < threshold {
            return Ok(CompressionResult {
                messages,
                was_compacted: false,
                original_token_count: total_tokens,
                new_token_count: total_tokens,
                threshold_tokens: threshold,
                decision: "below_threshold",
            });
        }

        // ============ 执行压缩逻辑 ============
        crate::utils::logging::append_debug_log_line(&format!(
            "Context token usage {} exceeds threshold {}. Triggering compression.",
            total_tokens, threshold
        ));

        // 二级摘要失败或没有收益时，只保留有效的一级裁剪。只有真正替换了
        // 摘要区间才允许上层触发 PostCompact。
        let (messages, changed_l1) = self.perform_level_1_compression(messages, LEVEL1_KEEP_RECENT);
        let mut result = CompressionResult {
            new_token_count: if changed_l1 {
                self.calculate_tokens(&messages)
            } else {
                total_tokens
            },
            messages,
            was_compacted: changed_l1,
            original_token_count: total_tokens,
            threshold_tokens: threshold,
            decision: if changed_l1 {
                "level1_truncation"
            } else {
                "insufficient_messages"
            },
        };
        if result.new_token_count < threshold {
            return Ok(result);
        }
        let Some(range) = summary_range(&result.messages, LEVEL2_KEEP_RECENT) else {
            return Ok(result);
        };
        before_summary.await?;
        let summary = match self
            .generate_au2_summary(&result.messages[range.clone()], client, None)
            .await
        {
            Ok(summary) => summary,
            Err(error) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[COMPACT] Automatic summary failed: {error}"
                ));
                if !changed_l1 {
                    result.decision = "level2_failed";
                }
                return Ok(result);
            }
        };
        if !self.apply_summary(&mut result.messages, range, &summary) {
            result.decision = "level1_fallback_from_ineffective_l2";
            return Ok(result);
        }
        result.was_compacted = true;
        result.new_token_count = self.calculate_tokens(&result.messages);
        result.decision = "level2_summary";
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUMMARY_PROMPT: &str = "Summarize this conversation.";
    const HISTORY: &str = "user: hello\nassistant: hi";

    fn mock_client(text: &str) -> StarClient {
        StarClient::new(
            "test-key",
            Some("test-model".into()),
            Some("http://127.0.0.1:9/v1".into()),
            Some(true),
            None,
        )
        .with_inner_for_test(Box::new(crate::llm::MockClient::new(Some(text.into()))))
    }

    fn parallel_history() -> Vec<StarMessage> {
        let call = |id: &str| crate::types::StarToolCall {
            id: id.into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "Read".into(),
                arguments: "{}".into(),
            },
        };
        vec![
            StarMessage::cached_system("static"),
            StarMessage::system("project"),
            StarMessage::user("old request ".repeat(1000)),
            StarMessage::assistant("old response"),
            StarMessage::user("inspect files"),
            StarMessage::assistant_with_tool_calls(vec![call("a"), call("b"), call("c")]),
            StarMessage::tool("a", "first file ".repeat(100)),
            StarMessage::tool("b", "second file"),
            StarMessage::tool("c", "third file"),
            StarMessage::assistant("done"),
            StarMessage::user("next"),
            StarMessage::assistant("answer"),
            StarMessage::user("continue"),
        ]
    }

    #[tokio::test]
    async fn compact_keeps_the_entire_parallel_group_at_every_result_boundary() {
        let compressor = ContextCompressor::new(None);
        let client = mock_client("old request and response");
        for trailing in 0..3 {
            let mut history = parallel_history();
            history.extend(vec![StarMessage::assistant("extra"); trailing]);
            // 原始切点分别落在第一、第二、第三条结果。
            history.push(StarMessage::user("latest"));
            let result = compressor
                .force_compress(history.clone(), Some(&client), None)
                .await
                .unwrap();
            assert!(result.was_compacted);
            assert_eq!(result.decision, "force_au2_summary");
            assert!(result.new_token_count < result.original_token_count);
            assert_eq!(result.messages[2].role, "system");
            let encoded = serde_json::to_value(&result.messages).unwrap();
            assert_eq!(encoded[0], serde_json::json!(history[0]));
            assert_eq!(encoded[1], serde_json::json!(history[1]));
            assert_eq!(
                serde_json::to_value(&result.messages[3..]).unwrap(),
                serde_json::to_value(&history[5..]).unwrap()
            );
        }
    }

    #[test]
    fn compact_boundary_preserves_legacy_results_and_skips_a_group_only_history() {
        let mut history = parallel_history();
        history[7].tool_call_id = None;
        assert_eq!(summary_range(&history, LEVEL2_KEEP_RECENT), Some(2..5));
        history.drain(2..5);
        history.push(StarMessage::user("latest"));
        assert!(!can_force_compress(&history));
        assert_eq!(summary_range(&history, LEVEL2_KEEP_RECENT), None);
    }

    #[tokio::test]
    async fn compact_skips_empty_ranges_and_rejects_missing_clients() {
        let compressor = ContextCompressor::new(None);
        let mut history = vec![StarMessage::system("prefix"); 2];
        history.extend(vec![StarMessage::user("recent"); 8]);
        assert!(!can_force_compress(&history));
        let skipped = compressor
            .force_compress(history, None, None)
            .await
            .unwrap();
        assert!(!skipped.was_compacted);
        assert_eq!(skipped.messages.len(), 10);
        assert!(compressor
            .force_compress(parallel_history(), None, None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn compact_rejects_empty_and_incomplete_summaries() {
        let compressor = ContextCompressor::new(None);
        for text in [" \n", "<analysis>draft</analysis>", "<summary> </summary>"] {
            let client = mock_client(text);
            assert!(compressor
                .force_compress(parallel_history(), Some(&client), None)
                .await
                .is_err());
        }
        let response = crate::types::StarResponse {
            choices: vec![crate::types::StarChoice {
                message: StarMessage::assistant("partial answer"),
                finish_reason: "length".into(),
            }],
            usage: None,
        };
        assert!(validated_summary(response).is_err());
    }

    #[tokio::test]
    async fn compact_counts_continuation_overhead_before_replacing_history() {
        let history = vec![StarMessage::user("tiny"); 10];
        let client = mock_client("x");
        let result = ContextCompressor::new(None)
            .force_compress(history.clone(), Some(&client), None)
            .await
            .unwrap();
        assert!(!result.was_compacted);
        assert_eq!(result.decision, "force_skipped_ineffective");
        assert_eq!(result.new_token_count, result.original_token_count);
        assert_eq!(
            serde_json::json!(result.messages),
            serde_json::json!(history)
        );
    }

    #[tokio::test]
    async fn automatic_compact_keeps_parallel_results_across_both_levels() {
        let compressor = ContextCompressor::new(Some(1000));
        let mut history = parallel_history();
        history[2] = StarMessage::user("history ".repeat(20_000));
        // 一级切点在第一条结果，二级切点在第三条，整组都应原样保留。
        history.push(StarMessage::user("latest"));
        let client = mock_client("<analysis>draft</analysis><summary>prior work</summary>");
        let result = compressor
            .compress_if_needed(history.clone(), Some(&client), async { Ok(()) })
            .await
            .unwrap();
        assert!(result.was_compacted);
        assert_eq!(result.decision, "level2_summary");
        let summary = result.messages[2].content.as_deref().unwrap();
        assert!(summary.contains("prior work"));
        assert!(!summary.contains("draft"));
        assert_eq!(
            serde_json::to_value(&result.messages[3..]).unwrap(),
            serde_json::to_value(&history[5..]).unwrap()
        );
    }

    #[tokio::test]
    async fn automatic_compact_failure_preserves_history_or_only_applies_level_one() {
        for trim_old_tool in [false, true] {
            let compressor = ContextCompressor::new(Some(1000));
            let mut history = parallel_history();
            history[2] = StarMessage::user("history ".repeat(20_000));
            if trim_old_tool {
                history.extend(vec![StarMessage::user("recent"); 8]);
            }
            let client = mock_client(" ");
            let result = compressor
                .compress_if_needed(history.clone(), Some(&client), async { Ok(()) })
                .await
                .unwrap();
            assert_eq!(result.was_compacted, trim_old_tool);
            assert_eq!(result.messages.len(), history.len());
            if trim_old_tool {
                assert_eq!(result.decision, "level1_truncation");
                assert!(result.new_token_count < result.original_token_count);
                history[6] = result.messages[6].clone();
            } else {
                assert_eq!(result.decision, "level2_failed");
            }
            assert_eq!(
                serde_json::json!(result.messages),
                serde_json::json!(history)
            );
        }
    }

    #[test]
    fn automatic_compaction_uses_the_original_prompt() {
        let prompt = build_summary_prompt(SUMMARY_PROMPT, HISTORY, None);
        assert_eq!(
            prompt,
            "Summarize this conversation.\n\n## Conversation History:\nuser: hello\nassistant: hi"
        );
        assert!(!prompt.contains("Focus"));
    }

    #[test]
    fn manual_compaction_carries_the_focus_instructions() {
        let prompt = build_summary_prompt(
            SUMMARY_PROMPT,
            HISTORY,
            Some("  keep the database migration details  "),
        );
        assert!(prompt.contains("## Focus for This Compression:"));
        assert!(prompt.contains("keep the database migration details"));
        assert!(prompt.contains(HISTORY));
        assert!(
            prompt.find("Focus for This Compression").unwrap()
                < prompt.find("Conversation History").unwrap(),
            "focus must be stated before the transcript"
        );
    }

    #[test]
    fn whitespace_only_instructions_do_not_add_an_empty_section() {
        let prompt = build_summary_prompt(SUMMARY_PROMPT, HISTORY, Some("   \n\t"));
        assert_eq!(prompt, build_summary_prompt(SUMMARY_PROMPT, HISTORY, None));
    }

    // ---- formatCompactSummary / 延续消息 ----

    #[test]
    fn format_compact_summary_strips_analysis_and_promotes_summary_tag() {
        let raw = "<analysis>\nstep 1, step 2\n</analysis>\n<summary>\n1. Primary Request: fix the bug\n</summary>\ntrailing";
        let formatted = format_compact_summary(raw);
        assert!(!formatted.contains("analysis"), "{formatted}");
        assert!(!formatted.contains("step 1"), "{formatted}");
        assert!(
            formatted.contains("Summary:\n1. Primary Request: fix the bug"),
            "{formatted}"
        );
    }

    #[test]
    fn format_compact_summary_passes_through_untagged_text() {
        assert_eq!(format_compact_summary("plain summary"), "plain summary");
    }

    #[test]
    fn continuation_message_matches_claude_code_shape() {
        let message = compact_continuation_message("1. Primary Request: x", false);
        assert!(message.starts_with(
            "This session is being continued from a previous conversation that ran out of context."
        ));
        assert!(message.contains("1. Primary Request: x"));
        assert!(message.contains("Resume directly"));
        assert!(!message.contains("Recent messages are preserved"));
    }

    #[test]
    fn continuation_message_reports_preserved_recent_messages() {
        let message = compact_continuation_message("s", true);
        assert!(message.contains("Recent messages are preserved verbatim."));
        // 保留提示在摘要之后、续跑指令之前
        let preserved = message.find("Recent messages are preserved").unwrap();
        let resume = message.find("Resume directly").unwrap();
        assert!(preserved < resume);
    }

    #[test]
    fn continuation_suffix_is_the_resume_instruction() {
        assert!(compact_continuation_message_suffix().starts_with("Continue the conversation"));
        assert!(compact_continuation_message_suffix().contains("Resume directly"));
    }
}

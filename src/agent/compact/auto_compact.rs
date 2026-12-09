use super::{CompactConfig, CompactStrategy};
use crate::llm::client::StarClient;
use crate::types::StarMessage;
use async_trait::async_trait;
use std::time::{Duration, Instant};

/// 熔断器
///
/// 用于防止自动压缩在连续失败时反复触发
/// 当连续失败次数达到阈值时，进入冷却状态
pub struct CircuitBreaker {
    pub failure_count: u32,
    pub threshold: u32,
    pub cooldown_duration: Duration,
    pub last_failure: Option<Instant>,
    pub is_open: bool,
}

impl CircuitBreaker {
    pub fn new() -> Self {
        Self {
            failure_count: 0,
            threshold: 3,
            cooldown_duration: Duration::from_secs(300),
            last_failure: None,
            is_open: false,
        }
    }

    pub fn record_success(&mut self) {
        self.failure_count = 0;
        self.is_open = false;
    }

    pub fn record_failure(&mut self) {
        self.failure_count += 1;
        self.last_failure = Some(Instant::now());
        if self.failure_count >= self.threshold {
            self.is_open = true;
        }
    }

    pub fn should_allow(&mut self) -> bool {
        if !self.is_open {
            return true;
        }
        if let Some(last) = self.last_failure {
            if last.elapsed() >= self.cooldown_duration {
                self.is_open = false;
                self.failure_count = 0;
                return true;
            }
        }
        false
    }
}

/// 自动压缩策略
///
/// 当 token 数量超过 max_tokens 时触发
/// 保留：系统提示、最近 N 条消息、包含重要数据的工具结果
/// 压缩：旧助手消息（摘要）、旧工具结果（仅保留摘要）
pub struct AutoCompactStrategy {
    config: CompactConfig,
}

impl AutoCompactStrategy {
    pub fn new(config: CompactConfig) -> Self {
        Self { config }
    }

    /// 生成对话摘要
    async fn generate_summary(
        &self,
        messages: &[StarMessage],
        client: &StarClient,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let summary_prompt = crate::core::prompts::summary::summary_prompt();

        let mut history_text = String::new();
        for msg in messages {
            let role = &msg.role;
            let content = msg.content.as_deref().unwrap_or("[No Content]");
            let tool_info = if let Some(calls) = &msg.tool_calls {
                format!(" [Tool Calls: {}]", calls.len())
            } else {
                String::new()
            };
            history_text.push_str(&format!("\n{}: {}{}\n", role, content, tool_info));
        }

        let prompt_message = StarMessage::user(format!(
            "{}\n\n## Conversation History:\n{}",
            summary_prompt, history_text
        ));

        let response = client.chat(vec![prompt_message], None, None, None).await?;

        if let Some(choice) = response.choices.first() {
            if let Some(content) = &choice.message.content {
                return Ok(content.clone());
            }
        }

        Err("LLM returned empty response".into())
    }

    /// 确定需要保留的最近消息数
    fn get_keep_recent_count(&self) -> usize {
        // 保留最近的 6 条消息（3 轮对话）
        6
    }

    /// 检查消息是否包含重要数据（不应被压缩）
    fn has_important_data(&self, msg: &StarMessage) -> bool {
        // 系统消息通常重要
        if msg.role == "system" {
            return true;
        }

        // 包含错误信息的工具结果
        if msg.role == "tool" {
            if let Some(content) = &msg.content {
                let lower = content.to_lowercase();
                if lower.contains("error") || lower.contains("failed") || lower.contains("failure")
                {
                    return true;
                }
            }
        }

        false
    }

    /// 从被压缩的旧消息中提取关键信息，生成压缩摘要。
    /// 保留涉及文件、关键操作/决策与使用工具，避免压缩后信息丢失。
    fn extract_key_summary(omitted: &[StarMessage]) -> String {
        if omitted.is_empty() {
            return String::new();
        }

        let mut key_files: Vec<String> = Vec::new();
        let mut key_actions: Vec<String> = Vec::new();
        let mut tools: Vec<String> = Vec::new();

        for m in omitted {
            if let Some(c) = m.content.as_deref() {
                for line in c.lines() {
                    let trimmed = line.trim();
                    // 涉及文件路径
                    let is_code_ext = trimmed.ends_with(".rs")
                        || trimmed.ends_with(".ts")
                        || trimmed.ends_with(".js")
                        || trimmed.ends_with(".py")
                        || trimmed.ends_with(".md")
                        || trimmed.ends_with(".toml")
                        || trimmed.ends_with(".json")
                        || trimmed.ends_with(".go")
                        || trimmed.ends_with(".c")
                        || trimmed.ends_with(".cpp")
                        || trimmed.ends_with(".h")
                        || trimmed.ends_with(".java");
                    if (trimmed.contains("src/")
                        || trimmed.contains("path/")
                        || trimmed.starts_with("./")
                        || trimmed.contains(":/"))
                        && is_code_ext
                    {
                        let file = trimmed
                            .split_whitespace()
                            .next()
                            .unwrap_or(trimmed)
                            .trim_matches(|ch: char| {
                                ch == '`' || ch == '"' || ch == '\'' || ch == ','
                            });
                        if !key_files.contains(&file.to_string()) && key_files.len() < 20 {
                            key_files.push(file.to_string());
                        }
                    }
                    // 关键操作/决策：以动词开头或含决策性关键词的中等长度行
                    if (trimmed.starts_with("修复")
                        || trimmed.starts_with("决定")
                        || trimmed.starts_with("选择")
                        || trimmed.starts_with("方案")
                        || trimmed.starts_with("修改")
                        || trimmed.starts_with("新增")
                        || trimmed.starts_with("添加")
                        || trimmed.starts_with("删除")
                        || trimmed.starts_with("重构")
                        || trimmed.starts_with("实现")
                        || trimmed.starts_with("创建"))
                        && trimmed.len() > 6
                        && trimmed.len() < 160
                    {
                        if !key_actions.contains(&trimmed.to_string()) && key_actions.len() < 12 {
                            key_actions.push(trimmed.to_string());
                        }
                    }
                }
            }
            // 使用工具
            if let Some(tcs) = &m.tool_calls {
                for tc in tcs {
                    if !tools.contains(&tc.function.name) {
                        tools.push(tc.function.name.clone());
                    }
                }
            }
        }

        let mut lines: Vec<String> = Vec::new();
        if !key_files.is_empty() {
            lines.push("涉及文件：".to_string());
            for f in key_files.iter().take(15) {
                lines.push(format!("- {}", f));
            }
        }
        if !key_actions.is_empty() {
            lines.push("关键操作/决策：".to_string());
            for a in key_actions.iter().take(10) {
                lines.push(format!("- {}", a));
            }
        }
        if !tools.is_empty() {
            lines.push(format!("使用工具：{}", tools.join(", ")));
        }

        if lines.is_empty() {
            String::new()
        } else {
            format!("\n[SUMMARY]\n{}", lines.join("\n"))
        }
    }
}

#[async_trait]
impl CompactStrategy for AutoCompactStrategy {
    fn name(&self) -> &str {
        "auto_compact"
    }

    fn can_apply(&self, _messages: &[StarMessage], token_count: usize) -> bool {
        // 检查是否超过最大 token 数
        token_count > self.config.max_tokens
    }

    fn apply(&self, messages: &[StarMessage]) -> Vec<StarMessage> {
        // 注意：这个方法不使用 LLM，只进行简单的截断
        // 实际的 LLM 摘要需要通过 AutoCompactManager 处理
        let keep_recent = self.get_keep_recent_count();

        if messages.len() <= keep_recent {
            return messages.to_vec();
        }

        let mut result = Vec::with_capacity(messages.len());

        // CompactManager::compact() 会先剥离连续的 system 前缀再调用本策略，
        // 此时 index 0 不再是 system prompt，而是第一条 user 消息（用户的原始
        // 任务）。写死 1.. 会把原始任务整体丢弃，且它既不在保留的 user 消息里、
        // 也不在最近窗口里。这里用动态起点：system 前缀整段跳过
        // （未剥离时静态块 + 准静态块都保留，见 message_processing::leading_system_count）。
        let start_idx = crate::agent::message_processing::leading_system_count(messages);

        // 最近窗口的起点必须落在 assistant↔tool 配对的边界上。
        //
        // 窗口若从一条 tool 结果开始，发起它的 assistant（连同 tool_calls）就被
        // 切进了被省略区间 —— 结果里出现没有前置 tool_calls 的孤立 tool 消息，
        // 多家 provider 会直接拒单。反向也成立：窗口首条若是 assistant，它声明
        // 的 tool 结果必须全部留在窗口内，否则是悬空 tool_call。
        // 所以把起点往回挪过连续的 tool 消息，直到落在 assistant（或其它非 tool
        // 消息）上。`start_idx` 是下限：退到这里等于本轮不压缩，优于产出坏请求。
        let mut split_idx = messages.len() - keep_recent;
        while split_idx > start_idx && messages[split_idx].role == "tool" {
            split_idx -= 1;
        }

        // 保留 system 前缀整段（剥离后为 0 条，push 不变，行为不变）
        crate::agent::message_processing::push_leading_system_messages(&mut result, messages);

        // 添加压缩提示（含关键信息提取摘要，避免压缩后丢失项目分析/文件路径/决策）
        let omitted_msgs = &messages[start_idx..split_idx];
        let key_summary = Self::extract_key_summary(omitted_msgs);
        result.push(StarMessage::system(format!(
            "[COMPACT] Context compressed. Omitted {} messages. Kept recent {} messages.\n{}",
            split_idx - start_idx,
            keep_recent,
            key_summary
        )));

        // Preserve ALL user messages from the omitted portion
        // This ensures user requests are not lost after compression
        for msg in &messages[start_idx..split_idx] {
            if msg.role == "user" {
                result.push(msg.clone());
            }
        }

        // 保留被省略区间里【最近】的几条 tool 消息（工具输出内容）。
        // 之前 tool 消息被全部丢弃，导致 agent 在压缩后拿到"[COMPACT]"提示却
        // 误以为已读的文件/搜索结果仍在 —— 内容其实已被清空。
        // 这里只保留最近 MAX 条，避免完全抵消压缩的 token 收益。
        // 同时必须保留发起这些 tool 调用的 assistant 消息（及其全部 tool_calls），
        // 否则会出现没有前置 assistant tool_calls 的孤立 tool 消息，多家 provider
        // 会直接拒绝。为此先把保留集合闭包到完整的 assistant↔tool 配对。
        const MAX_KEEP_TOOL_MSGS: usize = 4;
        let omitted_slice = &messages[start_idx..split_idx];
        let mut keep_tool_ids: std::collections::HashSet<String> = omitted_slice
            .iter()
            .filter(|m| m.role == "tool")
            .rev()
            .take(MAX_KEEP_TOOL_MSGS)
            .filter_map(|m| m.tool_call_id.clone())
            .collect();
        // 闭包：从待保留的 tool 结果反查发起它的 assistant 消息，再把该 assistant
        // 声明的其它 tool_calls 对应的结果一并保留。这样 assistant 的 tool_calls
        // 与 tool 结果成对出现，不会出现孤立 tool 消息或悬空 tool_call。
        if !keep_tool_ids.is_empty() {
            let mut tool_to_assistant: std::collections::HashMap<String, Vec<String>> =
                std::collections::HashMap::new();
            for m in omitted_slice.iter().filter(|m| m.role == "assistant") {
                if let Some(calls) = &m.tool_calls {
                    let ids: Vec<String> = calls.iter().map(|tc| tc.id.clone()).collect();
                    for id in &ids {
                        tool_to_assistant.insert(id.clone(), ids.clone());
                    }
                }
            }
            let companion: Vec<String> = keep_tool_ids
                .iter()
                .flat_map(|id| tool_to_assistant.get(id).cloned().unwrap_or_default())
                .collect();
            keep_tool_ids.extend(companion);
        }
        let omitted_tools: Vec<StarMessage> = omitted_slice
            .iter()
            .filter(|m| {
                if m.role == "tool" {
                    m.tool_call_id
                        .as_ref()
                        .is_some_and(|id| keep_tool_ids.contains(id))
                } else if m.role == "assistant" {
                    m.tool_calls
                        .as_ref()
                        .is_some_and(|calls| calls.iter().any(|tc| keep_tool_ids.contains(&tc.id)))
                } else {
                    false
                }
            })
            .cloned()
            .collect();
        if !omitted_tools.is_empty() {
            result.push(StarMessage::system(format!(
                "## Recent Tool Calls and Output (retained)\nRetained the latest tool call/result pairs from the compressed portion because their content may still be needed (file contents / search results)."
            )));
            result.extend(omitted_tools);
        }

        // 保留最近的消息
        result.extend_from_slice(&messages[split_idx..]);

        crate::utils::logging::append_debug_log_line(&format!(
            "[COMPACT] Applied auto compression: {} → {} messages (preserved {} user messages)",
            messages.len(),
            result.len(),
            messages[1..split_idx]
                .iter()
                .filter(|m| m.role == "user")
                .count()
        ));

        result
    }

    fn priority(&self) -> u32 {
        300 // 较低优先级，作为后备
    }
}

/// 自动压缩管理器
///
/// 使用 LLM 生成摘要的完整自动压缩
pub struct AutoCompactManager {
    strategy: AutoCompactStrategy,
}

impl AutoCompactManager {
    pub fn new(config: CompactConfig) -> Self {
        Self {
            strategy: AutoCompactStrategy::new(config),
        }
    }

    /// 执行自动压缩（使用 LLM 生成摘要）
    pub async fn compact_with_llm(
        &self,
        messages: &[StarMessage],
        client: &StarClient,
    ) -> Result<Vec<StarMessage>, Box<dyn std::error::Error + Send + Sync>> {
        let keep_recent = self.strategy.get_keep_recent_count();

        if messages.len() <= keep_recent {
            return Ok(messages.to_vec());
        }

        let split_idx = messages.len() - keep_recent;

        // 确定要压缩的消息（排除 system 前缀的整段——静态块 + 准静态块都不能动）
        let start_idx = crate::agent::message_processing::leading_system_count(messages);

        let messages_to_summarize = &messages[start_idx..split_idx];

        if messages_to_summarize.is_empty() {
            return Ok(messages.to_vec());
        }

        // 生成摘要
        let summary = self
            .strategy
            .generate_summary(messages_to_summarize, client)
            .await?;

        // 构建新消息列表
        let mut result = Vec::with_capacity(messages.len());

        // 保留 system 前缀整段（静态块 + 准静态块都不能动）
        crate::agent::message_processing::push_leading_system_messages(&mut result, messages);

        // 添加摘要消息。摘要后的 user 消息原文会被保留在后面，所以
        // recent_messages_preserved = true（对齐 CC：细节在后面而不是全在摘要里）。
        let recent_preserved = messages[split_idx..]
            .iter()
            .any(|m| m.role == "user" || m.role == "assistant");
        result.push(StarMessage::system(
            crate::agent::workflows::context_compression::compact_continuation_message(
                &summary,
                recent_preserved,
            ),
        ));

        // Preserve ALL user messages from the summarized portion
        for msg in &messages[start_idx..split_idx] {
            if msg.role == "user" {
                result.push(msg.clone());
            }
        }

        // 保留最近的消息
        result.extend_from_slice(&messages[split_idx..]);

        crate::utils::logging::append_debug_log_line(&format!(
            "[COMPACT] Applied auto compression with LLM summary: {} → {} messages",
            messages.len(),
            result.len()
        ));

        Ok(result)
    }

    /// 检查是否需要压缩
    pub fn needs_compaction(&self, token_count: usize) -> bool {
        self.strategy.can_apply(&[], token_count)
    }

    /// 获取配置
    pub fn config(&self) -> &CompactConfig {
        &self.strategy.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strategy() -> AutoCompactStrategy {
        AutoCompactStrategy::new(CompactConfig::default())
    }

    /// compact() 调用策略前会剥离连续的 system 前缀，所以 apply() 看到的
    /// index 0 是第一条 user 消息（原始任务）。回归用例：原先写死 `1..`
    /// 会把原始任务整体丢弃——它既不在保留的 user 消息里，也不在最近窗口里。
    #[test]
    fn apply_preserves_original_task_when_system_prefix_stripped() {
        let strategy = strategy();
        let keep = strategy.get_keep_recent_count();

        // 前缀已被剥离：0 号是 user 的原始任务，不是 system prompt
        let mut messages = vec![StarMessage::user("original task: rename foo to bar")];
        for i in 0..(keep + 4) {
            messages.push(StarMessage::user(format!("turn {}", i)));
        }

        let result = strategy.apply(&messages);
        let preserved_user: Vec<_> = result
            .iter()
            .filter(|m| m.role == "user")
            .map(|m| m.content.clone().unwrap_or_default())
            .collect();

        assert!(
            preserved_user.iter().any(|c| c.contains("original task")),
            "original task message was dropped by compaction: {:?}",
            preserved_user
        );
        // 最近窗口必须完整保留
        assert!(
            preserved_user.iter().any(|c| c.contains("turn 9")),
            "recent window was dropped by compaction: {:?}",
            preserved_user
        );
    }

    /// 未剥离前缀的调用路径（index 0 仍是 system）行为不变。
    #[test]
    fn apply_preserves_recent_window_with_system_prefix() {
        let strategy = strategy();
        let keep = strategy.get_keep_recent_count();

        let mut messages = vec![StarMessage::system("system prompt")];
        for i in 0..(keep + 4) {
            messages.push(StarMessage::user(format!("turn {}", i)));
        }

        let result = strategy.apply(&messages);
        assert_eq!(result[0].role, "system");
        let last_user = result
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .and_then(|m| m.content.as_deref());
        assert_eq!(last_user, Some("turn 9"));
    }

    /// 回归：system 前缀可能不止一条（静态块 + 准静态块，见
    /// PromptBuilder::build_cached_system_messages）。裁剪不得只保留 index 0，
    /// 准静态块（项目指令 / final rules）必须原样留在前缀里。
    #[test]
    fn apply_preserves_the_whole_system_prefix() {
        let strategy = strategy();
        let keep = strategy.get_keep_recent_count();

        let mut messages = vec![
            StarMessage::system("static block A"),
            StarMessage::system("dynamic block B"),
        ];
        for i in 0..(keep + 4) {
            messages.push(StarMessage::user(format!("turn {}", i)));
        }

        let result = strategy.apply(&messages);
        assert_eq!(
            result.first().and_then(|m| m.content.as_deref()),
            Some("static block A"),
            "静态块丢失"
        );
        assert_eq!(
            result.get(1).and_then(|m| m.content.as_deref()),
            Some("dynamic block B"),
            "准静态块丢失"
        );
    }

    /// 被省略的消息条数要按实际起点算，不是写死的 split_idx - 1。
    #[test]
    fn compact_summary_reports_correct_omitted_count() {
        let strategy = strategy();
        let keep = strategy.get_keep_recent_count();

        let messages: Vec<_> = (0..(keep + 5))
            .map(|i| StarMessage::user(format!("msg {}", i)))
            .collect();

        let result = strategy.apply(&messages);
        let summary = result
            .iter()
            .find(|m| m.role == "system")
            .and_then(|m| m.content.as_deref())
            .expect("compaction summary missing");

        assert!(
            summary.contains(&format!("Omitted {} messages", 5)),
            "summary: {}",
            summary
        );
    }

    /// 回归：最近窗口的起点不能落在 assistant↔tool 配对中间。
    ///
    /// 构造一个「省略区间尾部是 assistant+tool 配对」的对话，让
    /// `len - keep_recent` 恰好落在 tool 结果上。此时若直接切，发起这些
    /// tool 调用的 assistant 会被切进省略区间，结果里留下没有前置
    /// tool_calls 的孤立 tool 消息 —— 多家 provider 会直接拒单。
    #[test]
    fn recent_window_never_starts_with_an_orphan_tool_message() {
        let strategy = strategy();
        let keep = strategy.get_keep_recent_count();

        // 0: 原始任务（user）。随后补齐 keep-1 条 user，让切点落在 tool 结果上。
        let mut messages = vec![StarMessage::user("original task")];
        for i in 0..(keep - 1) {
            messages.push(StarMessage::user(format!("filler {}", i)));
        }
        // 省略区间的尾部：一组完整的 assistant(tool_calls) + tool 结果。
        messages.push(StarMessage::assistant_with_tool_calls(vec![
            crate::types::StarToolCall {
                id: "call_a".to_string(),
                call_type: "function".to_string(),
                function: crate::types::StarToolCallFunction {
                    name: "Read".to_string(),
                    arguments: "{}".to_string(),
                },
            },
        ]));
        messages.push(StarMessage::tool("call_a", "file contents"));
        // 最近窗口剩余部分，保证 len - keep 正好等于上面那条 tool 结果的下标。
        for i in 0..(keep - 1) {
            messages.push(StarMessage::user(format!("recent {}", i)));
        }

        let raw_split = messages.len() - keep;
        assert_eq!(
            messages[raw_split].role, "tool",
            "用例前提：未对齐的切点必须落在 tool 结果上"
        );

        let result = strategy.apply(&messages);

        // 结果里任何一条 tool 消息都必须能在它之前找到声明该 tool_call_id 的
        // assistant 消息，否则就是 provider 会拒单的孤立 tool 消息。
        for (idx, msg) in result.iter().enumerate() {
            if msg.role != "tool" {
                continue;
            }
            let call_id = msg.tool_call_id.as_deref().expect("tool msg needs id");
            let has_declaring_assistant = result[..idx].iter().any(|m| {
                m.role == "assistant"
                    && m.tool_calls
                        .as_ref()
                        .is_some_and(|calls| calls.iter().any(|tc| tc.id == call_id))
            });
            assert!(
                has_declaring_assistant,
                "孤立 tool 消息（tool_call_id={call_id}）出现在结果第 {idx} 条：{:?}",
                result.iter().map(|m| m.role.as_str()).collect::<Vec<_>>()
            );
        }

        // 反向也不能有悬空 tool_call：assistant 声明的每个 id 都要有对应结果。
        for msg in result.iter().filter(|m| m.role == "assistant") {
            let Some(calls) = msg.tool_calls.as_ref() else {
                continue;
            };
            for tc in calls {
                let answered = result
                    .iter()
                    .any(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some(&tc.id));
                assert!(answered, "悬空 tool_call：{} 没有对应的 tool 结果", tc.id);
            }
        }
    }
}

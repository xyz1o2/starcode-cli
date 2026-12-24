use super::CompactStrategy;
use crate::types::StarMessage;
use async_trait::async_trait;

/// 不应被截断的工具列表
/// 这些工具的输出需要完整保留，因为模型需要完整内容来理解文件
/// 注意：使用starcode-cli中的实际工具名称
pub const EXEMPT_TOOLS: &[&str] = &[
    "ToolSearch",     // Discovery returns complete JSON schemas needed for the next call.
    "Agent",          // 子代理交接状态包有界且关键，不能被旧结果释放砍成 2K 字符。
    "Read",           // 主要的文件读取工具
    "ReadManyFiles",  // 批量读取文件
    "NotebookRead",   // Notebook读取
    "Grep",           // 搜索结果需要完整显示
    "Glob",           // 文件查找结果
    "LS",             // 目录列表
    "CodebaseSearch", // 语义搜索结果
    "ProjectMap",     // 项目地图
    "GitInsight",     // Git洞察
    "git_branch",     // Git分支信息
];

/// 工具结果预算
///
/// 用于限制单个工具结果的大小
pub struct ToolResultBudget {
    pub max_chars_per_result: usize,
    pub max_lines_per_result: usize,
    /// 豁免工具列表（不会被截断）
    pub exempt_tools: Vec<String>,
}

impl Default for ToolResultBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolResultBudget {
    pub fn new() -> Self {
        Self {
            max_chars_per_result: 50000,
            max_lines_per_result: 1000,
            exempt_tools: EXEMPT_TOOLS.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// 检查工具是否豁免
    pub fn is_exempt(&self, tool_name: &str) -> bool {
        self.exempt_tools.iter().any(|t| t == tool_name)
    }

    /// 对工具结果执行预算限制，必要时截断
    /// 如果工具在豁免列表中，则不截断
    pub fn enforce(&self, result: &str, tool_name: Option<&str>) -> String {
        // 检查工具是否豁免
        if let Some(name) = tool_name {
            if self.is_exempt(name) {
                return result.to_string();
            }
        }

        let mut output = result.to_string();
        let line_count = output.lines().count();
        if line_count > self.max_lines_per_result {
            output = Self::truncate_lines(&output, self.max_lines_per_result, line_count);
        }

        if output.chars().count() > self.max_chars_per_result {
            output = Self::truncate_chars(&output, self.max_chars_per_result);
        }

        output
    }

    /// 以头尾预览替代只保留开头，避免丢掉命令结论和错误摘要。
    fn truncate_lines(result: &str, max_lines: usize, line_count: usize) -> String {
        let omitted = line_count.saturating_sub(max_lines);
        let marker = format!("... ({} lines omitted) ...", omitted);
        let available = max_lines.saturating_sub(1);
        if available == 0 {
            return marker;
        }

        let lines: Vec<&str> = result.lines().collect();
        let head_count = available.div_ceil(2);
        let tail_count = available.saturating_sub(head_count);
        let mut output = lines[..head_count].join("\n");
        output.push('\n');
        output.push_str(&marker);
        if tail_count > 0 {
            output.push('\n');
            output.push_str(&lines[lines.len() - tail_count..].join("\n"));
        }
        output
    }

    /// 按 Unicode 字符头尾截断，避免 UTF-8 字节边界 panic 并保留尾部信息。
    fn truncate_chars(result: &str, max_chars: usize) -> String {
        let total_chars = result.chars().count();
        let omitted = total_chars.saturating_sub(max_chars);
        let marker = format!("... ({} chars omitted) ...", omitted);
        let marker_chars = marker.chars().count();
        if max_chars <= marker_chars {
            return marker.chars().take(max_chars).collect();
        }

        let available = max_chars - marker_chars;
        let head_count = available.div_ceil(2);
        let tail_count = available.saturating_sub(head_count);
        let head: String = result.chars().take(head_count).collect();
        let tail: String = result
            .chars()
            .skip(total_chars.saturating_sub(tail_count))
            .collect();
        format!("{}{}{}", head, marker, tail)
    }

    /// 兼容旧接口（不指定工具名称）
    pub fn enforce_legacy(&self, result: &str) -> String {
        self.enforce(result, None)
    }
}

/// 工具输出压缩策略
///
/// 专门用于压缩大型工具输出，保留前 20 行 + 后 10 行 + "... (N more lines)"
/// 注意：Read等文件查看工具不会被压缩
pub struct ToolOutputCompactStrategy {
    /// 保留的头部行数
    head_lines: usize,
    /// 保留的尾部行数
    tail_lines: usize,
    /// 触发压缩的最小行数
    min_lines_to_compress: usize,
    /// 豁免工具列表
    exempt_tools: Vec<String>,
}

impl Default for ToolOutputCompactStrategy {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolOutputCompactStrategy {
    pub fn new() -> Self {
        Self {
            head_lines: 20,
            tail_lines: 10,
            min_lines_to_compress: 50,
            exempt_tools: EXEMPT_TOOLS.iter().map(|s| s.to_string()).collect(),
        }
    }

    pub fn with_head_lines(mut self, lines: usize) -> Self {
        self.head_lines = lines;
        self
    }

    pub fn with_tail_lines(mut self, lines: usize) -> Self {
        self.tail_lines = lines;
        self
    }

    pub fn with_min_lines(mut self, lines: usize) -> Self {
        self.min_lines_to_compress = lines;
        self
    }

    /// 检查工具是否豁免
    pub fn is_exempt(&self, tool_name: &str) -> bool {
        self.exempt_tools.iter().any(|t| t == tool_name)
    }

    /// 压缩单个工具输出
    fn compress_tool_output(&self, content: &str) -> Option<String> {
        let lines: Vec<&str> = content.lines().collect();
        let total_lines = lines.len();

        if total_lines <= self.min_lines_to_compress {
            return None;
        }

        let mut result = String::new();

        // 添加头部行
        for line in lines.iter().take(self.head_lines) {
            result.push_str(line);
            result.push('\n');
        }

        // 添加省略提示
        let omitted_lines = total_lines - self.head_lines - self.tail_lines;
        result.push_str(&format!("\n... ({} more lines) ...\n\n", omitted_lines));

        // 添加尾部行
        for line in lines.iter().skip(total_lines - self.tail_lines) {
            result.push_str(line);
            result.push('\n');
        }

        Some(result)
    }

    /// 检查消息是否为工具输出
    fn is_tool_output(&self, msg: &StarMessage) -> bool {
        msg.role == "tool" && msg.content.is_some()
    }

    /// 从消息中提取工具名称（通过tool_call_id关联）
    fn get_tool_name_for_message(
        &self,
        msg: &StarMessage,
        messages: &[StarMessage],
    ) -> Option<String> {
        // 查找对应的tool_call消息
        if let Some(tool_call_id) = &msg.tool_call_id {
            for m in messages.iter() {
                if m.role == "assistant" {
                    if let Some(tool_calls) = &m.tool_calls {
                        for tc in tool_calls {
                            if &tc.id == tool_call_id {
                                return Some(tc.function.name.clone());
                            }
                        }
                    }
                }
            }
        }
        None
    }
}

#[async_trait]
impl CompactStrategy for ToolOutputCompactStrategy {
    fn name(&self) -> &str {
        "tool_output_compact"
    }

    fn can_apply(&self, messages: &[StarMessage], _token_count: usize) -> bool {
        // 检查是否有大型工具输出（排除豁免工具）
        let boundary = crate::agent::message_processing::recent_tool_boundary(messages);
        messages[..boundary].iter().any(|msg| {
            if self.is_tool_output(msg) {
                // 检查工具是否豁免
                if let Some(tool_name) = self.get_tool_name_for_message(msg, messages) {
                    if self.is_exempt(&tool_name) {
                        return false;
                    }
                }
                if let Some(content) = &msg.content {
                    let line_count = content.lines().count();
                    line_count > self.min_lines_to_compress
                } else {
                    false
                }
            } else {
                false
            }
        })
    }

    fn apply(&self, messages: &[StarMessage]) -> Vec<StarMessage> {
        let mut result = Vec::with_capacity(messages.len());
        let mut changed = false;

        let boundary = crate::agent::message_processing::recent_tool_boundary(messages);
        for (index, msg) in messages.iter().enumerate() {
            if index < boundary && self.is_tool_output(msg) {
                // 检查工具是否豁免
                if let Some(tool_name) = self.get_tool_name_for_message(msg, messages) {
                    if self.is_exempt(&tool_name) {
                        // 豁免工具不压缩
                        result.push(msg.clone());
                        continue;
                    }
                }

                if let Some(content) = &msg.content {
                    if let Some(compressed) = self.compress_tool_output(content) {
                        let mut new_msg = msg.clone();
                        new_msg.content = Some(compressed);
                        result.push(new_msg);
                        changed = true;
                        continue;
                    }
                }
            }
            result.push(msg.clone());
        }

        if changed {
            crate::utils::logging::append_debug_log_line(
                "[COMPACT] Applied tool output compression",
            );
        }

        result
    }

    fn priority(&self) -> u32 {
        100 // 高优先级，首先应用
    }
}

#[cfg(test)]
mod tests {
    use super::ToolResultBudget;

    #[test]
    fn line_budget_keeps_the_tail_of_command_output() {
        let mut output = String::new();
        for index in 0..1_001 {
            output.push_str(&format!("line-{index}\n"));
        }
        output.push_str("FINAL-ERROR-SUMMARY");

        let enforced = ToolResultBudget::new().enforce(&output, Some("Bash"));

        assert!(enforced.starts_with("line-0"));
        assert!(enforced.contains("FINAL-ERROR-SUMMARY"));
        assert!(enforced.contains("lines omitted"));
        assert!(enforced.lines().count() <= 1_000);
    }

    #[test]
    fn character_budget_is_utf8_safe_and_keeps_both_edges() {
        let output = format!("开头{}结尾", "内容".repeat(100));
        let budget = ToolResultBudget {
            max_chars_per_result: 64,
            max_lines_per_result: 1_000,
            exempt_tools: Vec::new(),
        };

        let enforced = budget.enforce(&output, Some("Bash"));

        assert!(enforced.starts_with("开头"));
        assert!(enforced.contains("结尾"));
        assert!(enforced.contains("chars omitted"));
        assert!(enforced.chars().count() <= 64);
    }
}

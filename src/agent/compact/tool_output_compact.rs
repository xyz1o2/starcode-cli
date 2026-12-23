use super::CompactStrategy;
use crate::types::StarMessage;
use async_trait::async_trait;
use std::borrow::Cow;

/// 不应被截断的工具列表
/// 这些工具的输出需要完整保留，因为模型需要完整内容来理解文件
/// 注意：使用starcode-cli中的实际工具名称
pub const EXEMPT_TOOLS: &[&str] = &[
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

    /// 清洗模型工具文本中的 NUL，同时满足字符与行数预算，标记也计入预算。
    /// Read 等豁免工具只清洗，不截断；原始文件和用户消息不在本函数中修改。
    pub fn enforce(&self, result: &str, tool_name: Option<&str>) -> String {
        let result = if result.contains('\0') {
            Cow::Owned(result.replace('\0', ""))
        } else {
            Cow::Borrowed(result)
        };
        if tool_name.is_some_and(|name| self.is_exempt(name)) {
            return result.into_owned();
        }

        let total_chars = result.chars().count();
        if total_chars <= self.max_chars_per_result
            && result.lines().count() <= self.max_lines_per_result
        {
            return result.into_owned();
        }
        if self.max_chars_per_result == 0 || self.max_lines_per_result == 0 {
            return String::new();
        }

        let marker = |count: usize| {
            crate::core::i18n::t1("agent.tool_output.omitted_chars")
                .replace("{count}", &count.to_string())
                .replace('\0', "")
                .replace(['\r', '\n'], " ")
        };
        // 总字符数的位数不会少于实际省略数，预留后保证最终标记也不越界。
        let reserved_marker = marker(total_chars);
        let content_limit = self
            .max_chars_per_result
            .saturating_sub(reserved_marker.chars().count());
        if content_limit == 0 {
            return reserved_marker
                .chars()
                .take(self.max_chars_per_result)
                .collect();
        }

        let mut end = 0;
        let mut kept_chars = 0;
        let mut lines = 1;
        for (position, (offset, ch)) in result.char_indices().enumerate() {
            if position == content_limit || (ch == '\n' && lines == self.max_lines_per_result) {
                break;
            }
            if ch == '\n' {
                lines += 1;
            }
            end = offset + ch.len_utf8();
            kept_chars = position + 1;
        }
        format!("{}{}", &result[..end], marker(total_chars - kept_chars))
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
        messages.iter().any(|msg| {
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

        for msg in messages {
            if self.is_tool_output(msg) {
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
    use super::*;

    #[test]
    fn mcp_result_obeys_character_and_line_limits_together() {
        let budget = ToolResultBudget {
            max_chars_per_result: 80,
            max_lines_per_result: 3,
            ..ToolResultBudget::new()
        };
        let input = format!("{}\n", "x".repeat(100)).repeat(5);
        let output = budget.enforce(&input, Some("mcp__fixture__search"));

        assert!(output.chars().count() <= 80, "{output}");
        assert!(output.lines().count() <= 3, "{output}");
        assert_ne!(output, input);
    }

    #[test]
    fn multibyte_text_under_the_character_limit_is_preserved() {
        let budget = ToolResultBudget {
            max_chars_per_result: 20,
            ..ToolResultBudget::new()
        };
        let input = "中".repeat(12);

        assert_eq!(budget.enforce(&input, Some("mcp__fixture__search")), input);
    }

    #[test]
    fn oversized_multibyte_text_includes_its_marker_within_the_budget() {
        let budget = ToolResultBudget {
            max_chars_per_result: 40,
            ..ToolResultBudget::new()
        };
        let input = "中".repeat(100);
        let output = budget.enforce(&input, Some("mcp__fixture__search"));

        assert!(output.chars().count() <= 40, "{output}");
        assert_ne!(output, input);
    }

    #[test]
    fn nul_is_removed_even_when_the_read_tool_is_exempt_from_truncation() {
        let budget = ToolResultBudget {
            max_chars_per_result: 1,
            ..ToolResultBudget::new()
        };

        assert_eq!(budget.enforce("a\0b\0", Some("Read")), "ab");
        assert!(!budget
            .enforce("\0text\0", Some("mcp__fixture__search"))
            .contains('\0'));
    }

    #[test]
    fn zero_budget_returns_no_text() {
        for (max_chars_per_result, max_lines_per_result) in [(0, 3), (3, 0)] {
            let budget = ToolResultBudget {
                max_chars_per_result,
                max_lines_per_result,
                ..ToolResultBudget::new()
            };
            assert_eq!(budget.enforce("must be omitted", None), "");
        }
    }
}

// ============================================================================
// 弹性缩进策略
// ============================================================================
//
// 忽略缩进和空白差异的匹配策略
//
// 原理：
// 1. 将搜索字符串和文件内容都去除缩进（trim）
// 2. 使用滑动窗口逐行匹配
// 3. 匹配成功后，保留原文件的缩进风格
//
// 适用场景：
// - 用户复制代码时丢失了缩进
// - 代码缩进风格不一致（2空格 vs 4空格）
// - Tab 与空格混用

use super::{EditContext, EditResult, EditStrategy};
use async_trait::async_trait;

pub struct FlexibleIndentStrategy;

/// Strategy 2 的行映射：`trimmed_content` 中的一行 ↔ 原内容中的一行。
///
/// 每一行只记录字节偏移，映射时按「trim 后偏移 → 原行内偏移」做加法，
/// 保证结果始终落在原内容的字符边界上（行首缩进可能含多字节空白）。
struct TrimmedLineMap {
    /// 该行在 `trimmed_content` 中的起始字节偏移
    trimmed_start: usize,
    /// 该行 trim 后内容的字节长度
    trimmed_len: usize,
    /// 该行在 `normalized_content` 中的起始字节偏移
    orig_start: usize,
    /// 行首被 trim 掉的字节长度（缩进）
    leading_len: usize,
}

impl TrimmedLineMap {
    /// 把 `trimmed_content` 中的字节偏移映射回 `normalized_content`。
    ///
    /// 只有落在该行 trim 区间 `[trimmed_start, trimmed_start + trimmed_len]` 内的
    /// 偏移才可映射；区间外的偏移返回 `None`，由调用方放弃本次匹配。
    fn map_offset(&self, trimmed_offset: usize) -> Option<usize> {
        if trimmed_offset < self.trimmed_start
            || trimmed_offset > self.trimmed_start + self.trimmed_len
        {
            return None;
        }
        Some(self.orig_start + self.leading_len + (trimmed_offset - self.trimmed_start))
    }
}

impl FlexibleIndentStrategy {
    /// 提取行首的缩进
    fn extract_indentation(line: &str) -> &str {
        let trimmed_start = line.len() - line.trim_start().len();
        &line[..trimmed_start]
    }

    /// 对多行字符串的每一行应用缩进
    fn apply_indentation(content: &str, indentation: &str) -> String {
        content
            .lines()
            .map(|line| {
                if line.trim().is_empty() {
                    line.to_string() // 空行保持原样
                } else {
                    format!("{}{}", indentation, line.trim())
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 构建 Strategy 2 的 trim 后视图，并记录每行到原内容的偏移映射。
    ///
    /// `trimmed_content` 与原先的 `lines().map(trim).join("\n")` 完全一致；
    /// `lines()` 只在 `\n` 处断行，因此行间固定隔 1 个字节，行起始偏移可以直接累加。
    fn build_trimmed_view(content: &str) -> (String, Vec<TrimmedLineMap>) {
        let mut trimmed_content = String::new();
        let mut line_maps = Vec::new();
        let mut orig_line_start = 0usize;

        for (line_idx, line) in content.lines().enumerate() {
            if line_idx > 0 {
                trimmed_content.push('\n');
            }
            let trimmed_start = line.trim_start();
            let leading_len = line.len() - trimmed_start.len();
            let trimmed_line = trimmed_start.trim_end();

            line_maps.push(TrimmedLineMap {
                trimmed_start: trimmed_content.len(),
                trimmed_len: trimmed_line.len(),
                orig_start: orig_line_start,
                leading_len,
            });
            trimmed_content.push_str(trimmed_line);
            // 行尾换行固定为 1 字节；最后一行的 +1 不会被任何后续行使用。
            orig_line_start += line.len() + 1;
        }

        (trimmed_content, line_maps)
    }

    /// 把 `trimmed_content` 中的字节偏移映射回原内容偏移；映射不到时返回 `None`。
    fn map_trimmed_offset(line_maps: &[TrimmedLineMap], trimmed_offset: usize) -> Option<usize> {
        line_maps
            .iter()
            .find_map(|line_map| line_map.map_offset(trimmed_offset))
    }
}

#[async_trait]
impl EditStrategy for FlexibleIndentStrategy {
    fn name(&self) -> &'static str {
        "flexible_indent"
    }

    fn priority(&self) -> u32 {
        10 // 次高优先级
    }

    async fn try_edit(
        &self,
        context: &EditContext,
    ) -> Result<Option<EditResult>, Box<dyn std::error::Error + Send + Sync>> {
        // Normalize CRLF -> LF for consistent matching
        let normalized_content = crate::core::tools::edit::normalize_line_endings(&context.content);
        let normalized_old = crate::core::tools::edit::normalize_line_endings(&context.old_string);
        let normalized_new = crate::core::tools::edit::normalize_line_endings(&context.new_string);

        // Strategy 1: Try line-by-line sliding window match (original behavior)
        let search_lines: Vec<String> = normalized_old
            .lines()
            .map(|line| line.trim().to_string())
            .collect();

        if search_lines.is_empty() {
            return Ok(None);
        }

        let mut result_lines: Vec<String> =
            normalized_content.lines().map(|s| s.to_string()).collect();

        let mut matches_found = 0;
        let mut i = 0;

        while i <= result_lines.len().saturating_sub(search_lines.len()) {
            let window_trimmed: Vec<String> = result_lines[i..i + search_lines.len()]
                .iter()
                .map(|line| line.trim().to_string())
                .collect();

            let is_match = window_trimmed
                .iter()
                .zip(search_lines.iter())
                .all(|(a, b)| a == b);

            if is_match {
                matches_found += 1;

                let original_indentation = Self::extract_indentation(&result_lines[i]);

                let indented_new_content =
                    Self::apply_indentation(&normalized_new, original_indentation);

                let mut new_result = Vec::new();
                new_result.extend_from_slice(&result_lines[..i]);
                new_result.extend(indented_new_content.lines().map(|s| s.to_string()));
                new_result.extend_from_slice(&result_lines[i + search_lines.len()..]);

                result_lines = new_result;

                i += indented_new_content.lines().count();
            } else {
                i += 1;
            }
        }

        if matches_found > 0 {
            let mut new_content = result_lines.join("\n");
            // `lines()` 会吞掉末尾换行；原内容以换行结尾时补回，避免写回后丢掉结尾换行。
            if normalized_content.ends_with('\n') && !new_content.ends_with('\n') {
                new_content.push('\n');
            }
            return Ok(Some(
                EditResult::success(new_content, matches_found, self.name()).with_details(format!(
                    "flexible indent match replaced {} occurrences (preserved original indentation)",
                    matches_found
                )),
            ));
        }

        // Strategy 2: If line-by-line match failed, try trimmed substring match
        // This handles cases where old_string spans partial lines
        let (trimmed_content, line_maps) = Self::build_trimmed_view(&normalized_content);
        let trimmed_old: String = normalized_old
            .lines()
            .map(|line| line.trim())
            .collect::<Vec<_>>()
            .join("\n");

        if !trimmed_old.is_empty() {
            if let Some(idx) = trimmed_content.find(&trimmed_old) {
                // 按行映射回原文偏移：start 取 trim 后匹配起点，end 取 trim 后匹配终点。
                // 映射不到（偏移不在任何行的 trim 区间、或结果不在字符边界）时放弃本次
                // 弹性匹配，交给后续策略处理，绝不按字节切片。
                let start = Self::map_trimmed_offset(&line_maps, idx);
                let end = Self::map_trimmed_offset(&line_maps, idx + trimmed_old.len());
                if let (Some(start), Some(end)) = (start, end) {
                    let is_valid_span = start <= end
                        && end <= normalized_content.len()
                        && normalized_content.is_char_boundary(start)
                        && normalized_content.is_char_boundary(end);
                    if is_valid_span {
                        let mut new_content = String::with_capacity(
                            normalized_content.len() - (end - start) + normalized_new.len(),
                        );
                        new_content.push_str(&normalized_content[..start]);
                        new_content.push_str(&normalized_new);
                        new_content.push_str(&normalized_content[end..]);

                        return Ok(Some(
                            EditResult::success(new_content, 1, self.name()).with_details(
                                "flexible indent match replaced 1 occurrence (trimmed substring match)"
                                    .to_string(),
                            ),
                        ));
                    }
                }
            }
        }

        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    /// 隔离全局配置/日志路径的测试守卫：测试结束恢复原值，避免污染后续串行测试。
    struct TestEnvGuard {
        _config_dir: tempfile::TempDir,
        previous_config_dir: Option<OsString>,
        previous_log_enabled: Option<OsString>,
    }

    impl TestEnvGuard {
        fn new() -> Self {
            let config_dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))
                .expect("在仓库目录下创建临时配置目录");
            let previous_config_dir = std::env::var_os("STAR_CONFIG_DIR");
            let previous_log_enabled = std::env::var_os("STAR_LOG_ENABLED");
            std::env::set_var("STAR_CONFIG_DIR", config_dir.path());
            std::env::set_var("STAR_LOG_ENABLED", "0");
            Self {
                _config_dir: config_dir,
                previous_config_dir,
                previous_log_enabled,
            }
        }
    }

    impl Drop for TestEnvGuard {
        fn drop(&mut self) {
            match self.previous_config_dir.take() {
                Some(value) => std::env::set_var("STAR_CONFIG_DIR", value),
                None => std::env::remove_var("STAR_CONFIG_DIR"),
            }
            match self.previous_log_enabled.take() {
                Some(value) => std::env::set_var("STAR_LOG_ENABLED", value),
                None => std::env::remove_var("STAR_LOG_ENABLED"),
            }
        }
    }

    fn context(content: &str, old: &str, new: &str) -> EditContext {
        EditContext::new(
            "test.rs".to_string(),
            content.to_string(),
            old.to_string(),
            new.to_string(),
        )
    }

    async fn try_edit(content: &str, old: &str, new: &str) -> Option<EditResult> {
        FlexibleIndentStrategy
            .try_edit(&context(content, old, new))
            .await
            .expect("flexible indent strategy must not return an error")
    }

    /// 复现用例：行首为多字节空白（全角空格），old_string 是行内片段。
    /// 修复前 Strategy 2 会按字节偏移切片并 panic。
    #[tokio::test]
    async fn strategy2_multibyte_indent_inline_fragment_is_replaced() {
        let _guard = TestEnvGuard::new();
        let result = try_edit("　　ab\n", "b", "X").await;
        let result = result.expect("strategy 2 should map the trimmed match back to the original");
        assert_eq!(result.new_content, "　　aX\n");
        assert_eq!(result.strategy, "flexible_indent");
        assert_eq!(result.occurrences, 1);
    }

    /// 复现用例二：trim 后的匹配片段位于多字节缩进之后的行内区域。
    #[tokio::test]
    async fn strategy2_multibyte_indent_hello_world_fragment_is_replaced() {
        let _guard = TestEnvGuard::new();
        let result = try_edit("　　hello world", "lo wo", "XX").await;
        let result = result.expect("strategy 2 should locate the fragment inside the line");
        assert_eq!(result.new_content, "　　helXXrld");
    }

    /// 复现用例三：CRLF 内容经归一化后同样不能 panic。
    #[tokio::test]
    async fn strategy2_crlf_content_with_multibyte_indent_is_replaced() {
        let _guard = TestEnvGuard::new();
        let result = try_edit("　　a\r\n", "a", "X").await;
        let result = result.expect("strategy 2 should handle CRLF content");
        assert_eq!(result.new_content, "　　X\n");
    }

    /// ASCII 回归：整行匹配由 Strategy 1 处理，保留原有缩进。
    #[tokio::test]
    async fn strategy1_ascii_indented_line_keeps_indentation() {
        let _guard = TestEnvGuard::new();
        let result = try_edit("    fn main() {}\n", "fn main() {}", "X").await;
        let result = result.expect("strategy 1 should match the trimmed line");
        assert_eq!(result.new_content, "    X\n");
        assert_eq!(result.occurrences, 1);
    }

    /// ASCII 回归：Strategy 2 的行内片段替换位置应与原行内字符对齐，
    /// 而不是从行首（缩进之前）开始替换。
    #[tokio::test]
    async fn strategy2_ascii_inline_fragment_maps_to_line_position() {
        let _guard = TestEnvGuard::new();
        let result = try_edit("    fn main() {}\n", "n main", "X").await;
        let result = result.expect("strategy 2 should match the inline fragment");
        assert_eq!(result.new_content, "    fX() {}\n");
    }

    /// 跨行 old_string 的 trim 后匹配需要按行推进映射，替换区间覆盖原文缩进。
    #[tokio::test]
    async fn strategy2_multiline_old_string_maps_across_lines() {
        let _guard = TestEnvGuard::new();
        let content = "    fn a() {\n        let x = 1;\n    }\n";
        let old = "a() {\n        let x = 1;\n    }";
        let result = try_edit(content, old, "X").await;
        let result = result.expect("strategy 2 should map a multi-line match");
        assert_eq!(result.new_content, "    fn X\n");
    }

    /// 跨行且缩进不一致的 old_string：结束位置按原文行尾计算，不按 old_string 字节长。
    #[tokio::test]
    async fn strategy2_multiline_old_string_with_different_indent() {
        let _guard = TestEnvGuard::new();
        let result = try_edit("  foo\n  bar\n", "foo\n  bar", "X").await;
        let result = result.expect("strategy 2 should match lines with different indentation");
        assert_eq!(result.new_content, "  X\n");
    }

    /// 完全不匹配时返回 None，交给后续策略处理。
    #[tokio::test]
    async fn strategy2_unmatched_old_string_returns_none() {
        let _guard = TestEnvGuard::new();
        assert!(try_edit("　　ab\n", "zzz", "X").await.is_none());
    }

    /// Strategy 2 跨行片段匹配：起点与终点分别落在两行内，按行映射到原内容。
    #[tokio::test]
    async fn strategy2_partial_multiline_fragment_maps_per_line() {
        let _guard = TestEnvGuard::new();
        let result = try_edit("    foo\n    bar\n", "oo\n    ba", "X").await;
        let result = result.expect("strategy 2 should match a fragment spanning two lines");
        assert_eq!(result.new_content, "    fXr\n");
    }

    /// 行内含 4 字节 emoji 时，行内偏移映射仍需落在字符边界上。
    #[tokio::test]
    async fn strategy2_emoji_before_fragment_stays_on_char_boundary() {
        let _guard = TestEnvGuard::new();
        let result = try_edit("😀ab", "b", "X").await;
        let result = result.expect("strategy 2 should replace after a 4-byte emoji");
        assert_eq!(result.new_content, "😀aX");
    }

    /// 映射表的边界：trim 区间端点按行内字符位置映射，越界偏移返回 None。
    #[test]
    fn trimmed_offset_mapping_respects_line_spans() {
        // 原文：全角空格缩进 6 字节 + "ab"（8 字节）+ "\n" + 空行 + "\n" + "cd"
        let (trimmed_content, line_maps) =
            FlexibleIndentStrategy::build_trimmed_view("　　ab\n\ncd");
        assert_eq!(trimmed_content, "ab\n\ncd");
        // 行首偏移映射到缩进之后，行尾偏移映射到行尾换行符之前。
        assert_eq!(
            FlexibleIndentStrategy::map_trimmed_offset(&line_maps, 0),
            Some(6)
        );
        assert_eq!(
            FlexibleIndentStrategy::map_trimmed_offset(&line_maps, 2),
            Some(8)
        );
        // 空行的空区间映射到该行起始字节。
        assert_eq!(
            FlexibleIndentStrategy::map_trimmed_offset(&line_maps, 3),
            Some(9)
        );
        assert_eq!(
            FlexibleIndentStrategy::map_trimmed_offset(&line_maps, 6),
            Some(12)
        );
        // 超出 trimmed_content 的偏移无法映射，调用方会放弃本次匹配。
        assert_eq!(
            FlexibleIndentStrategy::map_trimmed_offset(&line_maps, 7),
            None
        );
    }
}

/// 兼容旧 Grep 参数的纯后置过滤；不负责扫描、路径解析或运行时状态。
use crate::core::tools::ripgrep::{empty_result_tail, ScanStats};
use crate::core::tools::tools::SearchResult;

#[derive(Default)]
pub(super) struct PostFilters {
    pub exclude_patterns: Vec<String>,
    pub exclude_comments: bool,
}

impl PostFilters {
    pub fn is_active(&self) -> bool {
        self.exclude_comments || !self.exclude_patterns.is_empty()
    }

    pub fn apply(&self, matches: &mut Vec<SearchResult>) {
        matches.retain(|hit| {
            !self
                .exclude_patterns
                .iter()
                .any(|pattern| matches_glob_pattern(&hit.file, pattern))
                && !(self.exclude_comments && hit.text.as_deref().is_some_and(is_comment_line))
        });
    }
}

/// 区分未命中与被兼容过滤器移除的结果，保留原 Grep 的诊断信息。
pub(super) fn empty_matches_message(
    pattern: &str,
    scan_stats: &ScanStats,
    search_dir: &std::path::Path,
    include: Option<&str>,
    case_sensitive: bool,
) -> String {
    let mut message = format!("No matches found for pattern \"{}\"", pattern);
    if scan_stats.matches == 0 {
        message.push_str("\n\n");
        message.push_str(&empty_result_tail(
            scan_stats,
            pattern,
            search_dir,
            include,
            None,
            case_sensitive,
        ));
    } else {
        message.push_str(&format!(
            "\n\n[hints]\n  - the pattern matched {} lines before post-filtering; all were \
             removed by exclude_comments / exclude_patterns. Recheck those flags if this \
             looks wrong.",
            scan_stats.matches
        ));
    }
    message
}

/// 保留旧参数对常见单行注释和块注释起始行的判定。
fn is_comment_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.starts_with("//")
        || trimmed.starts_with("#")
        || trimmed.starts_with("--")
        || trimmed.starts_with(";")
    {
        return true;
    }
    if trimmed.starts_with("/*")
        || trimmed.starts_with("<!--")
        || trimmed.starts_with("'''")
        || trimmed.starts_with("\"\"\"")
    {
        return true;
    }
    if trimmed.starts_with("\"\"\"") || trimmed.starts_with("'''") {
        return true;
    }
    false
}

/// 保留旧 exclude_patterns 的匹配规则，不在合并工具时扩大其排除范围。
fn matches_glob_pattern(file_path: &str, pattern: &str) -> bool {
    if pattern.starts_with("*.") {
        let ext = &pattern[2..];
        return file_path.ends_with(ext);
    }
    if pattern.contains('*') {
        let parts: Vec<&str> = pattern.split('*').collect();
        if parts.len() == 2 {
            let prefix = parts[0];
            let suffix = parts[1];
            return file_path.starts_with(prefix) && file_path.ends_with(suffix);
        }
    }
    file_path == pattern
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一次“确实搜过但没中”的扫描统计（2 文件、0 命中）。
    fn searched_empty_stats() -> ScanStats {
        ScanStats {
            files_enumerated: 2,
            files_searched: 2,
            matches: 0,
            ..Default::default()
        }
    }

    /// 从原 Grep 模块保留的回归：空结果必须给出作用域和提示。
    #[test]
    fn an_empty_scan_gets_the_scope_and_hints_tail() {
        let dir = std::path::Path::new("/proj");
        let message = empty_matches_message("needle", &searched_empty_stats(), dir, None, false);

        assert!(
            message.starts_with("No matches found for pattern \"needle\""),
            "实际：{message}"
        );
        assert!(message.contains("[scope]"), "实际：{message}");
        assert!(message.contains("[hints]"), "实际：{message}");
        assert!(
            message.contains("matched nothing"),
            "搜过但没中要给 pattern 层面的建议：{message}"
        );
    }

    /// 从原 Grep 模块保留的回归：后置过滤导致的空结果不能误报作用域问题。
    #[test]
    fn post_filter_depletion_points_at_the_filters() {
        let dir = std::path::Path::new("/proj");
        let stats = ScanStats {
            files_enumerated: 2,
            files_searched: 2,
            matches: 7,
            ..Default::default()
        };
        let message = empty_matches_message("fn ", &stats, dir, None, false);

        assert!(
            message.contains("matched 7 lines before post-filtering"),
            "要点出搜索阶段命中过：{message}"
        );
        assert!(
            message.contains("exclude_comments / exclude_patterns"),
            "要点名过滤器：{message}"
        );
        assert!(
            !message.contains("[scope]"),
            "过滤器问题没有作用域诊断：{message}"
        );
    }

    #[test]
    fn legacy_filters_keep_non_comment_source_matches() {
        let mut matches = vec![
            SearchResult {
                file: "/project/lib.rs".into(),
                line: Some(1),
                column: None,
                text: Some("// needle".into()),
                match_content: None,
            },
            SearchResult {
                file: "/project/lib.rs".into(),
                line: Some(2),
                column: None,
                text: Some("let needle = 1;".into()),
                match_content: None,
            },
            SearchResult {
                file: "/project/notes.txt".into(),
                line: Some(1),
                column: None,
                text: Some("needle".into()),
                match_content: None,
            },
        ];
        PostFilters {
            exclude_patterns: vec!["*.txt".into()],
            exclude_comments: true,
        }
        .apply(&mut matches);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].line, Some(2));
        assert_eq!(matches[0].file, "/project/lib.rs");
    }
}

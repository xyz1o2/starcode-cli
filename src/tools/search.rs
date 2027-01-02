/// Grep 的唯一执行实现：绑定代理工作目录，共享扫描、兼容过滤及 read-state 登记。
mod filters;

use self::filters::{empty_matches_message, PostFilters};
use crate::core::config::{trusted_folders::TrustedFolders, Config};
use crate::core::state::{GlobalState, ReadFileState};
use crate::core::tools::ripgrep::{
    display_path, empty_result_tail, format_grep_hits, plural_count, GrepHit, ScanStats,
    DEFAULT_MAX_RESULTS,
};
use crate::core::tools::tools::{FileSearchResult, SearchResult, UnifiedSearchResult};
use crate::core::tools::{
    BaseDeclarativeTool, Kind, ToolCallConfirmationDetails, ToolError, ToolInvocation,
    ToolLocation, ToolResult as CoreToolResult,
};
use crate::types::ToolResult;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct SearchTool {
    current_directory: PathBuf,
    global_state: Arc<GlobalState>,
    trusted_folders: Option<TrustedFolders>,
}

impl SearchTool {
    pub fn new(global_state: Arc<GlobalState>) -> Self {
        Self::new_with_base_dir(global_state, std::env::current_dir().unwrap_or_default())
    }

    /// 显式绑定工作目录，避免 WSL、IDE 或工作树中的搜索退回进程 cwd。
    pub fn new_with_base_dir(global_state: Arc<GlobalState>, base_dir: PathBuf) -> Self {
        Self {
            current_directory: base_dir,
            global_state,
            trusted_folders: None,
        }
    }

    /// 正常装配与缺名兜底共用此入口，路径和目录信任配置不能分叉。
    pub(crate) fn new_with_config(global_state: Arc<GlobalState>, config: &Config) -> Self {
        let mut tool =
            Self::new_with_base_dir(global_state, config.agent_working_dir().to_path_buf());
        if config.folder_trust() {
            tool.trusted_folders = config.trusted_folders().cloned();
        }
        tool
    }

    fn base_dir(&self) -> String {
        normalize_existing_search_dir(&self.current_directory.to_string_lossy())
    }

    pub async fn search(
        &self,
        query: &str,
        search_type: Option<String>,
        path: Option<String>,
        output_mode: Option<String>,
        include_pattern: Option<String>,
        exclude_pattern: Option<String>,
        case_sensitive: Option<bool>,
        whole_word: Option<bool>,
        regex: Option<bool>,
        max_results: Option<u32>,
        file_types: Option<Vec<String>>,
        exclude_files: Option<Vec<String>>,
        include_hidden: Option<bool>,
    ) -> Result<ToolResult, Box<dyn std::error::Error>> {
        self.search_with_filters(
            query,
            search_type,
            path,
            output_mode,
            include_pattern,
            exclude_pattern,
            case_sensitive,
            whole_word,
            regex,
            max_results,
            file_types,
            exclude_files,
            include_hidden,
            &PostFilters::default(),
        )
        .await
    }

    async fn search_with_filters(
        &self,
        query: &str,
        search_type: Option<String>,
        path: Option<String>,
        output_mode: Option<String>,
        include_pattern: Option<String>,
        exclude_pattern: Option<String>,
        case_sensitive: Option<bool>,
        whole_word: Option<bool>,
        regex: Option<bool>,
        max_results: Option<u32>,
        file_types: Option<Vec<String>>,
        exclude_files: Option<Vec<String>>,
        include_hidden: Option<bool>,
        filters: &PostFilters,
    ) -> Result<ToolResult, Box<dyn std::error::Error>> {
        let output_mode = output_mode.unwrap_or_else(|| "content".to_string());
        // 默认只做一件事：`@` 开头明显是在找文件，否则只搜内容。
        //
        // 以前默认 `"both"` —— 一次纯内容搜索也会顺带跑一遍文件名搜索，再把最多
        // 20 行文件路径贴进上下文（"Matched Files" 那一节）。对"这个词在哪
        // 用过"这类问题，那一节基本没有信息量，纯粹烧 token。要文件名列表就显式
        // 传 `search_type` 或 `output_mode: "files_with_matches"`。
        let search_type = search_type.unwrap_or_else(|| {
            if query.starts_with('@') {
                "files".to_string()
            } else {
                "text".to_string()
            }
        });
        let base_dir = self.resolve_search_base_dir(path.as_deref());
        // walker 本身支持单文件根；不要扩成父目录再用文件名过滤，否则会误搜同名文件。
        if !Path::new(&base_dir).is_dir() && !Path::new(&base_dir).is_file() {
            return Ok(ToolResult {
                success: false,
                output: None,
                error: Some(format!(
                    "Search path is not a file or directory: {}",
                    base_dir
                )),
                data: None,
                llm_content: None,
            });
        }
        let mut results = Vec::new();
        // 文本通道的扫描统计 —— 空结果时诊断“为什么空”用。纯文件名搜索
        // （`@query`）不走 ripgrep，就没有这套统计。
        let mut text_scan_stats: Option<ScanStats> = None;
        // 模式被“窄修复”过时的说明（见下面的 try_repair_pattern）。
        let mut pattern_note: Option<String> = None;
        // dotfile 默认可见。以前只有 `@` 开头的查询才
        // 看得到 `.github/`、`.env.example` 这类真正需要搜的文件。
        let include_hidden_default = true;
        let include_hidden_flag = include_hidden.unwrap_or_else(|| {
            std::env::var("STAR_SEARCH_INCLUDE_HIDDEN")
                .map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
                .unwrap_or(include_hidden_default)
        });
        let should_search_files =
            search_type == "files" || search_type == "both" || query.starts_with('@');

        if search_type == "text" || search_type == "both" {
            let file_types_ref = file_types.as_ref();
            let exclude_files_ref = exclude_files.as_ref();

            // 正则模式下先做一次**窄修复**：模型想搜字面量左括号时打成 `\(`，
            // 而 `\(` 在 JSON 里是非法转义、反斜杠会被丢掉，发过来就成了
            // `func Relay(c|relay.Relay` —— 第 12 列的 `(` 没配对，整个正则编译
            // 失败，一次搜索颗粒无收。修法只动没配对的括号，其余原样。
            let mut effective_query = query.to_string();
            if regex.unwrap_or(false) {
                if let Some(repaired) = crate::core::tools::ripgrep::try_repair_pattern(query) {
                    pattern_note = Some(format!(
                        "Unbalanced parenthesis in pattern, escaped as a literal and retried: {}",
                        repaired
                    ));
                    effective_query = repaired;
                }
            }

            // 错误必须冒出来。以前这里是 `if let Ok(...)` —— 正则编译失败
            // （`RegexMatcherBuilder::build` 对非法 pattern 返回 `Err`）被整个
            // 吞掉，然后落到下面的 `"No results found"`。于是一个写错的正则和
            // "确实没有匹配"在界面上完全一样，模型只会一遍遍换个写法重试。
            let text_results = self
                .execute_ripgrep(
                    &effective_query,
                    &base_dir,
                    include_pattern.as_deref(),
                    exclude_pattern.as_deref(),
                    case_sensitive,
                    whole_word,
                    regex,
                    max_results,
                    file_types_ref,
                    exclude_files_ref,
                    include_hidden_flag,
                )
                .await;

            let text_results = match text_results {
                Ok((mut hits, scan_stats)) => {
                    filters.apply(&mut hits);
                    text_scan_stats = Some(scan_stats);
                    hits
                }
                Err(error) => {
                    let message = describe_pattern_error(query, &error.to_string());
                    return Ok(ToolResult {
                        success: false,
                        output: Some(message.clone()),
                        error: Some(message),
                        data: None,
                        llm_content: None,
                    });
                }
            };

            results.extend(text_results.into_iter().map(|r| UnifiedSearchResult {
                result_type: "text".to_string(),
                file: r.file,
                line: r.line,
                column: r.column,
                text: r.text,
                match_content: r.match_content,
                score: None,
            }));
        }

        if should_search_files {
            let file_query = {
                let trimmed = query.trim_start_matches('@');
                if trimmed.is_empty() {
                    ""
                } else {
                    trimmed
                }
            };

            let file_max_depth = std::env::var("STAR_SEARCH_MAX_DEPTH")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(256usize);

            if let Ok(file_results) = self
                .find_files_by_pattern(
                    file_query,
                    max_results,
                    Some(include_hidden_flag),
                    exclude_pattern.as_deref(),
                    &base_dir,
                    file_max_depth,
                )
                .await
            {
                let file_results_formatted: Vec<UnifiedSearchResult> = file_results
                    .into_iter()
                    .map(|r| UnifiedSearchResult {
                        result_type: "file".to_string(),
                        file: r.path,
                        line: None,
                        column: None,
                        text: None,
                        match_content: None,
                        score: Some(r.score),
                    })
                    .collect();
                results.extend(file_results_formatted);
            }
        }

        if results.is_empty() {
            let mut output = format!("No results found for \"{}\"", query);
            // 文本通道真跑过才接统计口径尾串 —— 纯文件名搜索没有这套统计。
            if let Some(stats) = &text_scan_stats {
                if filters.is_active() {
                    output = empty_matches_message(
                        query,
                        stats,
                        Path::new(&base_dir),
                        include_pattern.as_deref(),
                        case_sensitive.unwrap_or(false),
                    );
                } else {
                    output.push_str("\n\n");
                    output.push_str(&empty_result_tail(
                        stats,
                        query,
                        Path::new(&base_dir),
                        include_pattern.as_deref(),
                        file_types.as_deref(),
                        case_sensitive.unwrap_or(false),
                    ));
                }
            }
            if let Some(note) = &pattern_note {
                output = format!("{}\n{}", note, output);
            }
            return Ok(ToolResult {
                success: true,
                output: Some(output),
                error: None,
                data: None,
                llm_content: None,
            });
        }

        let formatted_output = match output_mode.as_str() {
            "files_with_matches" => self.format_files_with_matches(&results, query),
            "count" => self.format_counts(&results, query),
            _ => self.format_unified_results(&results, query, &search_type),
        };
        let formatted_output = match &pattern_note {
            Some(note) => format!("{}\n{}", note, formatted_output),
            None => formatted_output,
        };

        Ok(ToolResult {
            success: true,
            output: Some(formatted_output),
            error: None,
            data: Some(serde_json::to_value(&results)?),
            llm_content: None,
        })
    }

    async fn execute_ripgrep(
        &self,
        query: &str,
        base_dir: &str,
        include_pattern: Option<&str>,
        exclude_pattern: Option<&str>,
        case_sensitive: Option<bool>,
        whole_word: Option<bool>,
        regex: Option<bool>,
        max_results: Option<u32>,
        file_types: Option<&Vec<String>>,
        exclude_files: Option<&Vec<String>>,
        include_hidden: bool,
    ) -> Result<(Vec<SearchResult>, ScanStats), Box<dyn std::error::Error>> {
        let mut config = crate::core::tools::ripgrep::RipgrepConfig {
            case_sensitive: case_sensitive.unwrap_or(false),
            whole_word: whole_word.unwrap_or(false),
            regex: regex.unwrap_or(false),
            // 必须有上限。以前这里直接传 `None`，而 ripgrep 把 `None` 当
            // `u32::MAX` —— 一次宽泛的 pattern 就能把上千条匹配灌进上下文。
            max_results: Some(max_results.unwrap_or(DEFAULT_MAX_RESULTS)),
            file_types: file_types.cloned(),
            exclude_patterns: None,
            include_patterns: include_pattern.map(|p| vec![p.to_string()]),
            // 项目内的 include 相对绑定根；显式搜索项目外路径时相对该搜索根。
            // path 只决定 walker 范围，不再由执行器重复折成 include。
            include_base: Some(self.include_base(Path::new(base_dir))),
            include_hidden,
            max_file_size: Some(2 * 1024 * 1024),
        };

        let mut excludes = Vec::new();
        // Agent runtime state is never source code and can contain prior tool
        // outputs with the exact words being searched. Keep it out by default;
        // callers can still opt into a narrower explicit scope when needed.
        excludes.push(crate::core::utils::paths::STAR_DIR_PREFIX.to_string());
        if let Some(pattern) = exclude_pattern {
            excludes.push(pattern.to_string());
        }
        if let Some(files) = exclude_files {
            excludes.extend(files.iter().cloned());
        }
        if !excludes.is_empty() {
            config.exclude_patterns = Some(excludes);
        }

        let results =
            crate::core::tools::ripgrep::search_with_ripgrep_stats(query, base_dir, config)?;

        Ok(results)
    }

    fn resolve_search_base_dir(&self, path: Option<&str>) -> String {
        let Some(raw_path) = path.map(str::trim).filter(|p| !p.is_empty()) else {
            return self.base_dir();
        };

        crate::core::utils::paths::resolve_tool_path(Path::new(&self.base_dir()), raw_path)
            .to_string_lossy()
            .to_string()
    }

    fn include_base(&self, search_path: &Path) -> PathBuf {
        let root = PathBuf::from(self.base_dir());
        if search_path.starts_with(&root) {
            root
        } else if search_path.is_file() {
            search_path.parent().unwrap_or(search_path).to_path_buf()
        } else {
            search_path.to_path_buf()
        }
    }

    /// 旧 include/file_pattern 相对显式搜索目录；标准 include_pattern 仍相对绑定根。
    fn resolve_include_pattern(&self, params: &serde_json::Value) -> Option<String> {
        if let Some(pattern) = params.get("include_pattern") {
            return pattern.as_str().map(str::to_string);
        }
        let pattern = ["file_pattern", "include", "Glob", "glob"]
            .into_iter()
            .find_map(|key| {
                params[key]
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            })?
            .replace('\\', "/");
        let path = self.resolve_search_base_dir(search_path_arg(params));
        let path = Path::new(&path);
        let include_base = self.include_base(path);
        let directory = if path.is_file() {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        let prefix = directory
            .strip_prefix(&include_base)
            .unwrap_or(directory)
            .to_string_lossy()
            .replace('\\', "/");
        if prefix.is_empty() || pattern.starts_with(&format!("{prefix}/")) {
            Some(pattern)
        } else if pattern.contains('/') {
            Some(format!("{prefix}/{}", pattern.trim_start_matches('/')))
        } else {
            Some(format!("{prefix}/**/{pattern}"))
        }
    }

    async fn find_files_by_pattern(
        &self,
        pattern: &str,
        max_results: Option<u32>,
        include_hidden: Option<bool>,
        exclude_pattern: Option<&str>,
        base_dir: &str,
        max_depth: usize,
    ) -> Result<Vec<FileSearchResult>, Box<dyn std::error::Error>> {
        let max_results = max_results.unwrap_or(300) as usize;
        let mut files = Vec::new();
        let search_pattern = pattern.to_lowercase();

        // 以前这里是 `WalkDir` + `should_skip_walk_entry`，后者拿**绝对路径**
        // 逐个组件比对硬编码黑名单：仓库放在 `/mnt/h/test/starcode` 这种路径下
        // 时，路径里的 `build`/`dist`/`target` 一命中，整个仓库就被跳过了。
        // 现在走统一 walker：`.gitignore` 生效，判断只针对 root 以下的相对路径。
        let root = Path::new(base_dir);
        let mut opts = crate::utils::file_walk::WalkOptions::new()
            .hidden(include_hidden.unwrap_or(true))
            .max_depth(max_depth);
        if let Some(exclude) = exclude_pattern.map(str::trim).filter(|p| !p.is_empty()) {
            opts = opts.exclude([exclude]);
        }

        for entry in crate::utils::file_walk::walk(root, &opts).flatten() {
            let file_path = entry.path();
            if file_path == root && !root.is_file() {
                continue;
            }
            let file_name = entry.file_name().to_string_lossy().to_string();

            let relative_path = file_path
                .strip_prefix(root)
                .unwrap_or(file_path)
                .to_string_lossy()
                .to_string();
            let relative_path = if relative_path.is_empty() {
                file_path.to_string_lossy().to_string()
            } else {
                relative_path
            };

            let _score = calculate_file_score(&file_name, &relative_path, &search_pattern);
            files.push((relative_path, file_name));

            if files.len() >= max_results {
                break;
            }
        }

        let mut file_results: Vec<FileSearchResult> = files
            .into_iter()
            .map(|(path, name)| {
                let score = calculate_file_score(&name, &path, &pattern.to_lowercase());
                FileSearchResult { path, name, score }
            })
            .collect();

        file_results.sort_by(|a, b| b.score.cmp(&a.score));
        file_results.truncate(max_results);

        Ok(file_results)
    }

    /// 文本匹配 + 命中的文件名，压成紧凑文本。
    ///
    /// 三条硬约束（都是 token 账）：
    /// 1. 路径相对 cwd，不再每个文件重复一遍绝对路径前缀；
    /// 2. 一行一条，行内容截断，每文件最多几行，其余折成 `+N more`；
    /// 3. 整体有字符预算，超了就截断并提示收窄搜索范围。
    fn format_unified_results(
        &self,
        results: &[UnifiedSearchResult],
        query: &str,
        _search_type: &str,
    ) -> String {
        if results.is_empty() {
            return format!("No results found for \"{}\"", query);
        }

        let base_dir = PathBuf::from(self.base_dir());
        let mut output = String::new();

        let file_results: Vec<&UnifiedSearchResult> =
            results.iter().filter(|r| r.result_type == "file").collect();
        if !file_results.is_empty() {
            output.push_str(&format!(
                "{} matching by name:\n",
                plural_count(file_results.len(), "file")
            ));
            for result in file_results.iter().take(20) {
                output.push_str(&format!("  {}\n", display_path(&result.file, &base_dir)));
            }
            if file_results.len() > 20 {
                output.push_str(&format!("  +{} more\n", file_results.len() - 20));
            }
        }

        let text_hits: Vec<GrepHit<'_>> = results
            .iter()
            .filter(|r| r.result_type == "text")
            .map(|r| GrepHit {
                file: &r.file,
                line: r.line,
                // 注意：取 `text`（命中行的原文），不是 `match_content`
                // —— 后者存的是 pattern 本身，取错会让每一行都把正则重复一遍。
                text: r.text.as_deref(),
            })
            .collect();
        if !text_hits.is_empty() {
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(&format_grep_hits(&text_hits, &base_dir, query));
        }

        output.trim_end().to_string()
    }

    /// 只回"每个文件命中几处"：判断改动面时用，最省的一种输出。
    fn format_counts(&self, results: &[UnifiedSearchResult], query: &str) -> String {
        let text_results: Vec<&UnifiedSearchResult> =
            results.iter().filter(|r| r.result_type == "text").collect();
        if text_results.is_empty() {
            return format!("No matches found for \"{}\"", query);
        }

        let base_dir = PathBuf::from(self.base_dir());
        let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for r in &text_results {
            *counts.entry(r.file.as_str()).or_default() += 1;
        }

        let mut output = format!(
            "{} in {} for \"{}\"\n",
            plural_count(text_results.len(), "match"),
            plural_count(counts.len(), "file"),
            query
        );
        for (file, count) in counts {
            output.push_str(&format!("{}: {}\n", display_path(file, &base_dir), count));
        }
        output.trim_end().to_string()
    }

    fn format_files_with_matches(&self, results: &[UnifiedSearchResult], query: &str) -> String {
        let mut files: Vec<String> = results
            .iter()
            .filter(|r| r.result_type == "text")
            .map(|r| r.file.clone())
            .collect();
        files.sort();
        files.dedup();

        if files.is_empty() {
            return format!("No files with matches found for \"{}\"", query);
        }

        let base_dir = PathBuf::from(self.base_dir());
        let mut output = format!("{} with matches:\n", plural_count(files.len(), "file"));
        for file in files {
            output.push_str(&format!("{}\n", display_path(&file, &base_dir)));
        }
        output.trim_end().to_string()
    }
}

/// 把正则编译错误说成一句**能照做**的话。
///
/// 以前只有一句 "Check the pattern's regex syntax, or set `regex: false`" ——
/// 模型看到之后多半只是把同一个 pattern 换个写法再发一次。真正有用的信息有两条：
/// **哪一列**出的问题，以及**大概率是哪种笔误**。
fn describe_pattern_error(pattern: &str, error: &str) -> String {
    let mut message = format!("Grep could not run pattern \"{}\": {}", pattern, error);

    // 大概率是"想搜字面量括号但转义丢了"——JSON 里 `\(` 是非法转义。
    let has_paren = pattern.contains('(') || pattern.contains(')');
    let has_escaped_paren = pattern.contains("\\(") || pattern.contains("\\)");

    if let Some(pos) = crate::core::tools::ripgrep::first_unbalanced_paren(pattern) {
        let ch = pattern.chars().nth(pos).unwrap_or('?');
        message.push_str(&format!("\n  Position: column {} {:?}", pos + 1, ch));
    }

    if has_paren && !has_escaped_paren {
        message.push_str(
            "\n  Hint: the pattern has an unescaped parenthesis. To match a literal one write \
             `\\(` (in JSON the backslash must be written `\\\\(`), or switch the whole pattern to \
             a literal search (`regex: false`).",
        );
    } else {
        message
            .push_str("\n  Fix the regex syntax, or switch to a literal search (`regex: false`).");
    }
    message
}

/// 归一化工具参数里的 `max_results`。
///
/// 以前直接 `n as u32`：`4294967297` 会被截断成 `1`，模型要 10000 条却只拿到 1 条。
/// 这里饱和到 `u32::MAX`，再钳到 `[1, 10000]`；`None` 保持 `None`，下游仍用默认值。
/// 上界与 ripgrep 结果上限、`next_edit` 的 10_000 一致。
const MAX_RESULTS_CAP: u32 = 10_000;

fn normalize_max_results(raw: Option<u64>) -> Option<u32> {
    raw.map(|n| {
        u32::try_from(n)
            .unwrap_or(u32::MAX)
            .clamp(1, MAX_RESULTS_CAP)
    })
}

/// 位置展示、目录信任检查与实际搜索必须使用相同的参数优先级。
fn search_path_arg(params: &serde_json::Value) -> Option<&str> {
    params
        .get("path")
        .or_else(|| params.get("dir_path"))
        .and_then(|value| value.as_str())
}

fn normalize_input_path(raw_path: &str) -> PathBuf {
    crate::core::utils::paths::normalize_cross_platform_path(raw_path)
}

fn normalize_existing_search_dir(raw_path: &str) -> String {
    let normalized = normalize_input_path(raw_path);
    if normalized.is_dir() {
        return normalized.to_string_lossy().to_string();
    }

    raw_path.to_string()
}

fn calculate_file_score(file_name: &str, file_path: &str, pattern: &str) -> u32 {
    let lower_file_name = file_name.to_lowercase();
    let lower_file_path = file_path.to_lowercase();
    let lower_pattern = pattern.to_lowercase();

    if lower_file_name == lower_pattern {
        return 100;
    }
    if lower_file_name.contains(&lower_pattern) {
        return 80;
    }

    if lower_file_path.contains(&lower_pattern) {
        return 60;
    }

    let mut pattern_index = 0;
    for i in 0..lower_file_name.len() {
        if pattern_index >= lower_pattern.len() {
            break;
        }
        if lower_file_name.chars().nth(i) == lower_pattern.chars().nth(pattern_index) {
            pattern_index += 1;
        }
    }

    if pattern_index == lower_pattern.len() {
        let diff = (file_name.len() as i32 - pattern.len() as i32).max(0) as u32;
        return std::cmp::max(10, 40u32.saturating_sub(diff));
    }

    1
}

/// 把匹配结果压成上下文友好文本时的几条硬约束。
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::state::GlobalState;

    fn text_hit(file: &str, line: u32, text: &str) -> UnifiedSearchResult {
        UnifiedSearchResult {
            result_type: "text".to_string(),
            file: file.to_string(),
            line: Some(line),
            column: None,
            text: Some(text.to_string()),
            // ripgrep 把 pattern 本身塞在 `match_content` 里 —— 格式化时必须用
            // `text`，否则每行都在重复正则。
            match_content: Some("model\\.DB".to_string()),
            score: None,
        }
    }

    fn tool() -> SearchTool {
        SearchTool::new(Arc::new(GlobalState::new()))
    }

    #[test]
    fn explicit_base_dir_is_used_when_no_search_path_is_given() {
        let tool = SearchTool::new_with_base_dir(
            Arc::new(GlobalState::new()),
            PathBuf::from("/tmp/subagent-worktree"),
        );

        assert_eq!(tool.base_dir(), "/tmp/subagent-worktree");
        assert_eq!(tool.resolve_search_base_dir(None), "/tmp/subagent-worktree");
    }

    /// 单文件范围不能退化成文件名 glob，否则同名的后代文件也会被搜索。
    #[tokio::test]
    async fn an_explicit_file_does_not_search_same_named_descendants() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src/nested")).unwrap();
        let source = temp.path().join("src/needle.rs");
        std::fs::write(&source, "needle exact_file\n").unwrap();
        std::fs::write(
            temp.path().join("src/nested/needle.rs"),
            "needle wrong_file\n",
        )
        .unwrap();
        let state = Arc::new(GlobalState::new());
        let tool = SearchTool::new_with_base_dir(state.clone(), temp.path().to_path_buf());
        let invocation = tool
            .create_invocation(serde_json::json!({
                "pattern": "needle",
                "path": "src/needle.rs",
                "regex": false
            }))
            .unwrap();
        let result = invocation.execute(None, None).await.unwrap();
        assert!(result.output.contains("exact_file"), "{}", result.output);
        assert!(!result.output.contains("wrong_file"), "{}", result.output);
        let read_state = state.read_file_state.read().await;
        assert_eq!(read_state.len(), 1);
        assert!(read_state.contains_key(&crate::core::utils::paths::read_state_key(&source)));
    }

    /// 单文件的相对、绝对路径共用输出语义，不能扩大扫描范围或错误登记 read state。
    #[tokio::test]
    async fn explicit_file_paths_support_all_output_modes() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src/nested")).unwrap();
        let source = temp.path().join("src/needle.rs");
        std::fs::write(&source, "needle first\nother\nneedle needle second\n").unwrap();
        std::fs::write(temp.path().join("src/sibling.rs"), "needle sibling\n").unwrap();
        std::fs::write(temp.path().join("src/nested/needle.rs"), "needle nested\n").unwrap();

        for path in [
            "src/needle.rs".to_string(),
            source.to_string_lossy().to_string(),
        ] {
            for (mode, expected) in [
                (
                    "content",
                    "2 matches in 1 file for \"needle\"\nsrc/needle.rs\n  1: needle first\n  3: needle needle second",
                ),
                ("files_with_matches", "1 file with matches:\nsrc/needle.rs"),
                ("count", "2 matches in 1 file for \"needle\"\nsrc/needle.rs: 2"),
            ] {
                let state = Arc::new(GlobalState::new());
                let tool = SearchTool::new_with_base_dir(state.clone(), temp.path().to_path_buf());
                let invocation = tool
                    .create_invocation(serde_json::json!({
                        "pattern": "needle",
                        "path": path,
                        "include_pattern": "src/*.rs",
                        "output_mode": mode,
                        "regex": false
                    }))
                    .unwrap();
                assert_eq!(invocation.tool_locations()[0].path, source);
                let result = invocation.execute(None, None).await.unwrap();
                assert!(result.error.is_none(), "{path} {mode}: {:?}", result.error);
                assert_eq!(result.output, expected, "{path} {mode}");
                let read_state = state.read_file_state.read().await;
                assert_eq!(read_state.len(), 1);
                assert!(read_state.contains_key(&crate::core::utils::paths::read_state_key(&source)));
            }
        }
    }

    /// 缺失路径必须报执行错误，不能退回工作目录搜索或写入 read state。
    #[tokio::test]
    async fn missing_search_paths_fail_without_searching_the_working_directory() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("existing.rs"), "needle\n").unwrap();
        let state = Arc::new(GlobalState::new());
        let tool = SearchTool::new_with_base_dir(state.clone(), temp.path().to_path_buf());
        for path in ["missing.rs", "missing/directory"] {
            for mode in ["content", "files_with_matches", "count"] {
                let invocation = tool
                    .create_invocation(serde_json::json!({
                        "pattern": "needle",
                        "path": path,
                        "output_mode": mode
                    }))
                    .unwrap();
                let result = invocation.execute(None, None).await.unwrap();
                let error = result.error.expect("missing search path must fail");
                assert_eq!(error.error_type, "execution_error");
                assert_eq!(
                    error.message,
                    format!(
                        "Search path is not a file or directory: {}",
                        temp.path().join(path).display()
                    )
                );
                assert!(result.output.is_empty());
                assert!(state.read_file_state.read().await.is_empty());
            }
        }
    }

    /// 显式目录和默认工作目录仍递归搜索，文件列表去重，count 按匹配行计数。
    #[tokio::test]
    async fn directory_paths_keep_all_output_modes_and_default_scope() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src/nested")).unwrap();
        std::fs::write(
            temp.path().join("src/a.rs"),
            "needle first\nneedle second\n",
        )
        .unwrap();
        std::fs::write(temp.path().join("src/nested/b.rs"), "needle third\n").unwrap();
        std::fs::write(temp.path().join("outside.rs"), "needle outside\n").unwrap();
        for (root, path) in [
            (temp.path().to_path_buf(), Some("src")),
            (temp.path().join("src"), None),
        ] {
            let state = Arc::new(GlobalState::new());
            let tool = SearchTool::new_with_base_dir(state.clone(), root.clone());
            for mode in ["content", "files_with_matches", "count"] {
                let invocation = tool
                    .create_invocation(serde_json::json!({
                        "pattern": "needle",
                        "path": path,
                        "output_mode": mode
                    }))
                    .unwrap();
                assert_eq!(invocation.tool_locations()[0].path, temp.path().join("src"));
                let result = invocation.execute(None, None).await.unwrap();
                assert!(result.error.is_none(), "{:?}", result.error);
                let prefix = if path.is_some() { "src/" } else { "" };
                let a = format!("{prefix}a.rs");
                let b = format!("{prefix}nested/b.rs");
                let expected = match mode {
                    "content" => format!(
                        "3 matches in 2 files for \"needle\"\n{a}\n  1: needle first\n  2: needle second\n{b}\n  1: needle third"
                    ),
                    "files_with_matches" => format!("2 files with matches:\n{a}\n{b}"),
                    "count" => format!("3 matches in 2 files for \"needle\"\n{a}: 2\n{b}: 1"),
                    _ => unreachable!(),
                };
                assert_eq!(result.output, expected, "{root:?} {mode}");
                assert_eq!(state.read_file_state.read().await.len(), 2);
            }
        }
    }

    /// 兼容别名与项目外范围也必须以显式搜索目录为基准，而非进程 cwd。
    #[tokio::test]
    async fn legacy_includes_and_external_scopes_use_the_bound_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::create_dir_all(temp.path().join("external/nested")).unwrap();
        std::fs::write(
            root.join("src/nested/needle.rs"),
            "needle expected_source\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/nested/notes.txt"),
            "needle wrong_extension\n",
        )
        .unwrap();
        std::fs::write(
            temp.path().join("external/nested/needle.rs"),
            "needle external_source\n",
        )
        .unwrap();
        let tool = SearchTool::new_with_base_dir(Arc::new(GlobalState::new()), root);
        for params in [
            serde_json::json!({"dir_path": "src", "include": "nested/*.rs"}),
            serde_json::json!({"path": "src", "file_pattern": "*.rs"}),
            serde_json::json!({"path": "src", "Glob": "src/nested/*.rs"}),
            serde_json::json!({"path": "src/./nested/..", "include": "nested/*.rs"}),
            serde_json::json!({"path": "../external", "include_pattern": "nested/*.rs"}),
            serde_json::json!({"path": temp.path().join("external"), "include": "nested/*.rs"}),
        ] {
            let mut params = params;
            params["query"] = serde_json::json!("needle");
            let invocation = tool.create_invocation(params.clone()).unwrap();
            let result = invocation.execute(None, None).await.unwrap();
            assert!(result.error.is_none(), "{params}: {:?}", result.error);
            assert!(
                result.output.contains("_source"),
                "{params}: {}",
                result.output
            );
            assert!(
                !result.output.contains("wrong_extension"),
                "{params}: {}",
                result.output
            );
        }
    }

    #[tokio::test]
    async fn legacy_post_filters_keep_their_empty_result_diagnostics() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("lib.rs"), "// needle\nlet needle = 1;\n").unwrap();
        std::fs::write(temp.path().join("notes.txt"), "needle\n").unwrap();
        let tool =
            SearchTool::new_with_base_dir(Arc::new(GlobalState::new()), temp.path().to_path_buf());
        let invocation = tool
            .create_invocation(serde_json::json!({
                "pattern": "needle",
                "exclude_comments": true,
                "exclude_patterns": ["*.txt"],
                "output_mode": "count"
            }))
            .unwrap();
        let result = invocation.execute(None, None).await.unwrap();
        assert!(result.output.contains("1 match"), "{}", result.output);
        assert!(result.output.contains("lib.rs: 1"), "{}", result.output);
        assert!(!result.output.contains("notes.txt"), "{}", result.output);

        let invocation = tool
            .create_invocation(serde_json::json!({
                "pattern": "needle",
                "exclude_patterns": ["*.rs", "*.txt"]
            }))
            .unwrap();
        let result = invocation.execute(None, None).await.unwrap();
        assert!(
            result
                .output
                .contains("matched 3 lines before post-filtering"),
            "{}",
            result.output
        );
        assert!(!result.output.contains("[scope]"), "{}", result.output);
    }

    /// 目录信任确认使用与搜索相同的已解析路径，保存时只信任目标目录。
    #[tokio::test]
    async fn folder_trust_uses_the_resolved_search_scope() {
        use crate::core::config::trusted_folders::TrustLevel;
        use crate::core::config::ConfigParameters;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let source = root.join("src/needle.rs");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "needle\n").unwrap();
        let trusted_folders = TrustedFolders::new_for_test(temp.path().join("trust.json")).unwrap();
        let mut config = Config::new(ConfigParameters {
            target_dir: root,
            folder_trust: Some(true),
            ..Default::default()
        });
        config.trusted_folders_manager = Some(trusted_folders.clone());
        let tool = SearchTool::new_with_config(Arc::new(GlobalState::new()), &config);
        let invocation = tool
            .create_invocation(serde_json::json!({
                "pattern": "needle",
                "dir_path": "src/nested/../needle.rs"
            }))
            .unwrap();
        let locations = invocation.tool_locations();
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].path, source);
        let confirmation = invocation
            .should_confirm_execute(None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(confirmation.title, "Untrusted Folder");
        let expected_source = crate::core::utils::paths::normalize_path(&source)
            .to_string_lossy()
            .to_string();
        assert!(confirmation.prompt.contains(&expected_source));
        (confirmation.on_confirm)(
            crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave,
            None,
        );
        assert!(invocation
            .should_confirm_execute(None)
            .await
            .unwrap()
            .is_none());
        let expected = crate::core::utils::paths::normalize_path(source.parent().unwrap());
        assert_eq!(trusted_folders.config_for_test().config.len(), 1);
        assert_eq!(
            trusted_folders
                .config_for_test()
                .config
                .get(expected.to_str().unwrap()),
            Some(&TrustLevel::TrustFolder)
        );
    }

    /// 取消的调用不能执行扫描或登记 read state。
    #[tokio::test]
    async fn cancelled_search_does_not_mark_files_as_read() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("lib.rs"), "needle\n").unwrap();
        let state = Arc::new(GlobalState::new());
        let tool = SearchTool::new_with_base_dir(state.clone(), temp.path().to_path_buf());
        let invocation = tool
            .create_invocation(serde_json::json!({"pattern": "needle"}))
            .unwrap();
        let signal = tokio_util::sync::CancellationToken::new();
        signal.cancel();
        let result = invocation.execute(Some(&signal), None).await.unwrap();
        assert!(result.output.contains("cancelled"), "{}", result.output);
        assert!(state.read_file_state.read().await.is_empty());
    }

    /// 回归：每行显示的是**命中行的原文**，不是 pattern。
    ///
    /// 事故实况：`format_unified_results` 取的是 `match_content`，于是
    /// `Grep("model\.DB|DB\.Where|...")` 的每一行输出都是那个正则本身 —— 5 条
    /// 结果把同一串 40 字符的 pattern 抄了 5 遍，还一个字都没告诉模型。
    #[test]
    fn a_match_line_shows_the_line_not_the_pattern() {
        let results = vec![text_hit(
            "src/models/gorm.go",
            36,
            "model.DB, err = gorm.Open(dsn)",
        )];
        let out = tool().format_unified_results(&results, "model\\.DB", "text");

        assert!(
            out.contains("model.DB, err = gorm.Open(dsn)"),
            "实际输出：{out}"
        );
        assert!(
            !out.contains("36: model\\.DB"),
            "行内容里出现了 pattern 本身，说明又取错了字段：{out}"
        );
    }

    /// 路径相对 cwd：绝对路径前缀在每个文件上重复一遍，文件一多就是纯浪费。
    #[test]
    fn paths_are_relative_to_the_working_directory() {
        let cwd = crate::core::utils::paths::current_dir_cached().clone();
        let abs = cwd.join("src").join("models").join("gorm.go");
        let results = vec![text_hit(&abs.to_string_lossy(), 36, "model.DB = nil")];
        let out = tool().format_unified_results(&results, "model\\.DB", "text");

        assert!(
            out.contains("src/models/gorm.go"),
            "应当输出相对路径，实际：{out}"
        );
        assert!(
            !out.contains(&cwd.to_string_lossy().to_string()),
            "实际：{out}"
        );
    }

    /// 同文件超过 MAX_LINES_PER_FILE 条时折叠成 `+N more`，而不是全量铺开。
    #[test]
    fn a_file_with_many_hits_is_folded() {
        let results: Vec<_> = (1..=25)
            .map(|i| text_hit("src/a.rs", i, &format!("let x{i} = 1;")))
            .collect();
        let out = tool().format_unified_results(&results, "let x", "text");

        assert!(out.contains("+15 more"), "应当折叠多余命中，实际：{out}");
        assert!(out.contains("25 matches"), "总数仍要可见，实际：{out}");
    }

    /// `count` 模式只回"每个文件几处"，给判断改动面用。
    #[test]
    fn count_mode_returns_matches_per_file_only() {
        let results = vec![
            text_hit("src/a.rs", 1, "let x = 1;"),
            text_hit("src/a.rs", 2, "let y = 2;"),
            text_hit("src/b.rs", 9, "let z = 3;"),
        ];
        let out = tool().format_counts(&results, "let ");

        assert!(out.contains("3 matches in 2 files"), "实际：{out}");
        assert!(out.contains("src/a.rs: 2"), "实际：{out}");
        assert!(!out.contains("let x"), "count 模式不该带行内容：{out}");
    }

    /// 空结果必须接上 `[scope]`/`[hints]` 诊断尾串 —— 文本通道真跑过才有。
    #[test]
    fn an_empty_text_search_appends_the_scan_tail() {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let result = rt.block_on(tool().search(
            "totally_absent_token",
            Some("text".to_string()),
            Some(dir.path().to_string_lossy().to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ));

        let output = result.unwrap().output.unwrap();
        assert!(
            output.starts_with("No results found for \"totally_absent_token\""),
            "实际：{output}"
        );
        assert!(output.contains("[scope]"), "实际：{output}");
        assert!(output.contains("[hints]"), "实际：{output}");
    }

    /// 回归：`u64 as u32` 截断会把大值变成小值（4294967297 → 1），必须饱和到上界。
    #[test]
    fn max_results_saturates_instead_of_truncating() {
        assert_eq!(normalize_max_results(None), None);
        assert_eq!(normalize_max_results(Some(10)), Some(10));
        assert_eq!(normalize_max_results(Some(1)), Some(1));
        assert_eq!(normalize_max_results(Some(0)), Some(1));
        assert_eq!(
            normalize_max_results(Some(MAX_RESULTS_CAP as u64)),
            Some(10_000)
        );
        assert_eq!(normalize_max_results(Some(10_001)), Some(10_000));
        // 饱和到 u32::MAX 后再钳到 10000；关键是绝不能截断成 1。
        assert_eq!(
            normalize_max_results(Some(u32::MAX as u64 + 2)),
            Some(10_000)
        );
        assert_eq!(normalize_max_results(Some(u64::MAX)), Some(10_000));
        assert_ne!(normalize_max_results(Some(4_294_967_297)), Some(1));
        assert_eq!(normalize_max_results(Some(4_294_967_297)), Some(10_000));
    }

    /// 参数路径也要走同一套归一化：通过 create_invocation 传入 u64::MAX 不能变成 1。
    #[test]
    fn invocation_params_route_through_normalize_max_results() {
        let params = serde_json::json!({ "max_results": u64::MAX });
        assert_eq!(
            normalize_max_results(params["max_results"].as_u64()),
            Some(10_000)
        );
        let params = serde_json::json!({});
        assert_eq!(normalize_max_results(params["max_results"].as_u64()), None);
    }
}

impl BaseDeclarativeTool for SearchTool {
    fn name(&self) -> &str {
        "Grep"
    }

    fn display_name(&self) -> &str {
        "Search Tool"
    }

    fn description(&self) -> &str {
        "Search file contents (or file names, when the query starts with '@') with ripgrep. \
         output_mode: 'content' (default, matching lines), 'files_with_matches' (paths only, cheapest), \
         'count' (matches per file). Output is bounded: relative paths, at most 100 matches, \
         at most 10 lines per file, long lines truncated — raise `max_results` or narrow \
         `path`/`include_pattern` if you need more."
    }

    fn kind(&self) -> Kind {
        Kind::Search
    }

    fn parameter_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "The search query (text or file pattern). Use either query or pattern. Treated as a regular expression; unbalanced parentheses are repaired automatically and searched literally (to search for a string as-is, set regex: false)." },
                "pattern": { "type": "string", "description": "Alias for query, accepted for grep-compatible calls." },
                "path": { "type": "string", "description": "File or directory to search. Supports relative paths, absolute paths, and Windows drive paths such as G:\\\\project when running under WSL." },
                "dir_path": { "type": "string", "description": "Alias for path, accepted for compatibility with older grep tools." },
                "output_mode": { "type": "string", "enum": ["content", "files_with_matches", "count"], "description": "Output mode. 'content' returns matching lines (bounded: max_results matches, 10 per file, long lines truncated); 'files_with_matches' returns unique file paths only; 'count' returns the number of matches per file." },
                "search_type": { "type": "string", "enum": ["text", "files", "both"], "description": "Type of search: 'text' for content, 'files' for filenames, 'both' for combined" },
                "include_pattern": { "type": "string", "description": "Glob pattern to include files" },
                "exclude_pattern": { "type": "string", "description": "Glob pattern to exclude files" },
                "case_sensitive": { "type": "boolean", "description": "Case sensitive search" },
                "whole_word": { "type": "boolean", "description": "Match whole words only" },
                "regex": { "type": "boolean", "description": "Treat query as regex" },
                "max_results": { "type": "integer", "description": "Maximum number of matches to return (default 100). Raise it only when you really need more — every extra match costs context." },
                "file_types": { "type": "array", "items": { "type": "string" }, "description": "Filter by file types (e.g., ['rs', 'toml'])" },
                "exclude_files": { "type": "array", "items": { "type": "string" }, "description": "List of files to exclude" },
                "include_hidden": { "type": "boolean", "description": "Include hidden files" }
            },
            "required": []
        })
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let query = params
            .get("query")
            .or_else(|| params.get("pattern"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| Box::<dyn std::error::Error + Send + Sync>::from("Missing query"))?
            .to_string();
        Ok(Box::new(SearchToolInvocation {
            tool: self.clone(),
            query,
            params,
            global_state: self.global_state.clone(),
        }))
    }

    // ripgrep 检索，纯读。
    fn is_read_only(&self) -> bool {
        true
    }
}

struct SearchToolInvocation {
    tool: SearchTool,
    query: String,
    params: serde_json::Value,
    global_state: Arc<GlobalState>,
}

impl ToolInvocation for SearchToolInvocation {
    fn get_description(&self) -> String {
        format!("Search: {}", self.query)
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        vec![ToolLocation {
            path: PathBuf::from(
                self.tool
                    .resolve_search_base_dir(search_path_arg(&self.params)),
            ),
            location_type: crate::core::tools::tools::LocationType::Read,
        }]
    }

    fn should_confirm_execute(
        &self,
        _abort_signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        Option<ToolCallConfirmationDetails>,
                        Box<dyn std::error::Error + Send + Sync>,
                    >,
                > + Send
                + '_,
        >,
    > {
        let trusted_folders = self.tool.trusted_folders.clone();
        let path = PathBuf::from(
            self.tool
                .resolve_search_base_dir(search_path_arg(&self.params)),
        );
        Box::pin(async move {
            let Some(trusted_folders) = trusted_folders else {
                return Ok(None);
            };
            if trusted_folders.is_path_trusted(&path).unwrap_or(false) {
                return Ok(None);
            }
            Ok(Some(ToolCallConfirmationDetails {
                confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
                title: "Untrusted Folder".to_string(),
                prompt: format!(
                    "Security: Path {} is not in a trusted folder. Do you want to proceed?",
                    path.display()
                ),
                on_confirm: Arc::new(move |outcome, _feedback| {
                    if let crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave = outcome {
                        let directory = if path.is_file() {
                            path.parent().unwrap_or(&path)
                        } else {
                            &path
                        };
                        let _ = trusted_folders.set_trust_level(
                            directory,
                            crate::core::config::trusted_folders::TrustLevel::TrustFolder,
                        );
                    }
                }),
            }))
        })
    }

    fn execute(
        &self,
        signal: Option<&tokio_util::sync::CancellationToken>,
        _update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> Pin<Box<dyn Future<Output = Result<CoreToolResult, Box<dyn std::error::Error>>> + Send + '_>>
    {
        let tool = self.tool.clone();
        let query = self.query.clone();
        let params = self.params.clone();
        let global_state = self.global_state.clone();
        let signal = signal.cloned();

        Box::pin(async move {
            if signal.as_ref().is_some_and(|signal| signal.is_cancelled()) {
                let message = "Command was cancelled by user before it could start.".to_string();
                return Ok(CoreToolResult {
                    llm_content: Some(message.clone()),
                    return_display: Some(message.clone()),
                    output: message,
                    error: None,
                    data: None,
                });
            }
            let search_type = params["search_type"].as_str().map(|s| s.to_string());
            let path = search_path_arg(&params).map(str::to_string);
            let output_mode = params["output_mode"].as_str().map(|s| s.to_string());
            let include_pattern = tool.resolve_include_pattern(&params);
            let exclude_pattern = params["exclude_pattern"].as_str().map(|s| s.to_string());
            let case_sensitive = params["case_sensitive"].as_bool();
            let whole_word = params["whole_word"].as_bool();
            let regex = params["regex"].as_bool();
            let max_results = normalize_max_results(params["max_results"].as_u64());
            let file_types = params["file_types"].as_array().map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            });
            let exclude_files = params["exclude_files"].as_array().map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            });
            let include_hidden = params["include_hidden"].as_bool();

            // 搜索根：结果路径以它为基准，下面补全相对结果时要用同一个根。
            let search_base_dir = tool.resolve_search_base_dir(path.as_deref());

            let filters = PostFilters {
                exclude_patterns: params["exclude_patterns"]
                    .as_array()
                    .map(|patterns| {
                        patterns
                            .iter()
                            .filter_map(|value| value.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
                exclude_comments: params["exclude_comments"].as_bool().unwrap_or(false),
            };
            let result = tool
                .search_with_filters(
                    &query,
                    search_type,
                    path,
                    output_mode,
                    include_pattern,
                    exclude_pattern,
                    case_sensitive,
                    whole_word,
                    regex,
                    max_results,
                    file_types,
                    exclude_files,
                    include_hidden,
                    &filters,
                )
                .await?;

            // ── 更新 read_file_state：从搜索结果中提取文件路径 ──
            if let Some(ref data) = result.data {
                if let Ok(results) =
                    serde_json::from_value::<Vec<UnifiedSearchResult>>(data.clone())
                {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis();
                    let mut state = global_state.read_file_state.write().await;
                    let base_dir = Path::new(&search_base_dir);
                    for r in &results {
                        // 键必须和 Edit 查表时一致（read_state_key），否则搜索
                        // 命中过的文件仍会被 [edit_file_not_read] 拦下。
                        let resolved =
                            crate::core::utils::paths::resolve_tool_path(base_dir, &r.file);
                        let key = crate::core::utils::paths::read_state_key(&resolved);
                        state.entry(key).or_insert(ReadFileState {
                            content: String::new(),
                            timestamp: now,
                            file_system_timestamp: now,
                        });
                    }
                }
            }

            Ok(CoreToolResult {
                llm_content: None,
                return_display: None,
                output: result.output.unwrap_or_default(),
                error: result.error.map(|e| ToolError {
                    error_type: "execution_error".to_string(),
                    message: e,
                }),
                data: None,
            })
        })
    }
}

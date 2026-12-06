/// 批量读取已知路径的小型文本文件，减少相关文件之间的工具往返。
///
/// 按输入顺序异步读取并保留每个文件的独立结果；单个文件失败不阻止其余读取。
/// 原文留给模型和手动展开态，结构化计数供默认折叠摘要使用。
/// 不展开目录或 glob；大文件的局部读取使用带 offset/limit 的 Read。
use crate::core::state::{GlobalState, ReadFileState};
use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, LocationType, ToolInvocation, ToolLocation,
    ToolResult as CoreToolResult,
};
use crate::core::utils::file_utils::{detect_encoding_simple, format_file_size, is_binary_file};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::fs;

#[derive(Clone)]
pub struct ReadManyFilesTool {
    config: Arc<crate::core::config::Config>,
    global_state: Arc<GlobalState>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ReadManyParams {
    pub file_paths: Vec<String>,
    pub skip_binary: Option<bool>,
    pub max_size_per_file: Option<u64>,
    pub truncate_lines: Option<usize>,
}

pub struct ReadManyToolInvocation {
    config: Arc<crate::core::config::Config>,
    params: ReadManyParams,
    global_state: Arc<GlobalState>,
}

impl ReadManyToolInvocation {
    pub fn new(
        config: Arc<crate::core::config::Config>,
        params: ReadManyParams,
        global_state: Arc<GlobalState>,
    ) -> Self {
        Self {
            config,
            params,
            global_state,
        }
    }
}

/// 文件操作结果
#[derive(Debug, Clone)]
pub struct FileOpResult {
    pub success: bool,
    pub file_path: String,
    pub content: Option<String>,
    pub error: Option<String>,
    pub metadata: Option<FileMetadata>,
}

/// 文件元数据
#[derive(Debug, Clone)]
pub struct FileMetadata {
    pub size: u64,
    pub lines: usize,
    pub is_binary: bool,
    pub encoding: String,
}

impl FileOpResult {
    pub fn success(file_path: String, content: String, metadata: FileMetadata) -> Self {
        Self {
            success: true,
            file_path,
            content: Some(content),
            error: None,
            metadata: Some(metadata),
        }
    }

    pub fn error(file_path: String, error: String) -> Self {
        Self {
            success: false,
            file_path,
            content: None,
            error: Some(error),
            metadata: None,
        }
    }
}

impl ReadManyFilesTool {
    pub fn new(config: Arc<crate::core::config::Config>, global_state: Arc<GlobalState>) -> Self {
        Self {
            config,
            global_state,
        }
    }

    pub async fn read_many(
        &self,
        paths: Vec<String>,
        skip_binary: Option<bool>,
        max_size: Option<u64>,
        truncate_lines: Option<usize>,
    ) -> Result<CoreToolResult, String> {
        self.read_many_with_paths(paths, skip_binary, max_size, truncate_lines)
            .await
            .map(|(result, _)| result)
    }

    async fn read_many_with_paths(
        &self,
        paths: Vec<String>,
        skip_binary: Option<bool>,
        max_size: Option<u64>,
        truncate_lines: Option<usize>,
    ) -> Result<(CoreToolResult, Vec<PathBuf>), String> {
        if paths.is_empty() || paths.iter().any(|path| path.trim().is_empty()) {
            return Err(crate::core::i18n::t1("tool.read_many.invalid_paths"));
        }
        if max_size == Some(0) || truncate_lines == Some(0) {
            return Err(crate::core::i18n::t1("tool.read_many.invalid_limits"));
        }
        let mut results = Vec::new();
        let mut successful_paths = Vec::new();

        for path_str in paths {
            let path_result = crate::core::utils::paths::resolve_tool_path(
                self.config.agent_working_dir(),
                &path_str,
            );

            let res = self
                .read_single_file(
                    &path_result,
                    &path_str,
                    skip_binary,
                    max_size,
                    truncate_lines,
                )
                .await;
            if res.success {
                successful_paths.push(path_result);
            }
            results.push(res);
        }

        let succeeded = results.iter().filter(|result| result.success).count();
        let failed = results.len() - succeeded;
        let files: Vec<_> = results
            .iter()
            .map(|result| {
                let total_lines = result.metadata.as_ref().map_or(0, |meta| meta.lines);
                let shown_lines =
                    truncate_lines.map_or(total_lines, |limit| total_lines.min(limit));
                serde_json::json!({
                    "path": result.file_path,
                    "success": result.success,
                    "total_lines": total_lines,
                    "shown_lines": shown_lines,
                    "truncated": shown_lines < total_lines,
                    "error": result.error,
                })
            })
            .collect();
        let metadata = || results.iter().filter_map(|result| result.metadata.as_ref());
        let shown_lines: usize = metadata()
            .map(|meta| truncate_lines.map_or(meta.lines, |limit| meta.lines.min(limit)))
            .sum();
        let truncated_files = metadata()
            .filter(|meta| truncate_lines.is_some_and(|limit| meta.lines > limit))
            .count();
        let result = CoreToolResult {
            llm_content: None,
            return_display: None,
            output: format_batch_results(&results),
            error: (failed > 0).then(|| crate::core::tools::tools::ToolError {
                error_type: "batch_read_error".to_string(),
                message: crate::core::i18n::t1("tool.read_many.failed")
                    .replace("{count}", &failed.to_string()),
            }),
            data: Some(serde_json::json!({
                "total_files": results.len(),
                "succeeded": succeeded,
                "failed": failed,
                "shown_lines": shown_lines,
                "truncated_files": truncated_files,
                "files": files,
            })),
        };
        Ok((result, successful_paths))
    }

    async fn read_single_file(
        &self,
        path: &PathBuf,
        original_path: &str,
        skip_binary: Option<bool>,
        max_size: Option<u64>,
        truncate_lines: Option<usize>,
    ) -> FileOpResult {
        // 1. Check existence
        if !path.exists() {
            return FileOpResult::error(original_path.to_string(), "File not found".to_string());
        }

        // 2. Check metadata
        let metadata = match fs::metadata(path).await {
            Ok(m) => m,
            Err(e) => return FileOpResult::error(original_path.to_string(), e.to_string()),
        };

        if metadata.is_dir() {
            return FileOpResult::error(
                original_path.to_string(),
                "Path is a directory".to_string(),
            );
        }

        let size = metadata.len();
        if let Some(max) = max_size {
            if size > max {
                return FileOpResult::error(
                    original_path.to_string(),
                    format!(
                        "File too large: {} (max: {})",
                        format_file_size(size),
                        format_file_size(max)
                    ),
                );
            }
        }

        // 3. Read content
        // Use read to get bytes first to check binary
        match fs::read(path).await {
            Ok(bytes) => {
                let is_binary = is_binary_file(&bytes);
                let encoding = detect_encoding_simple(&bytes);

                if is_binary && skip_binary.unwrap_or(true) {
                    return FileOpResult::error(
                        original_path.to_string(),
                        "Binary file skipped".to_string(),
                    );
                }

                // Try to convert to string
                match String::from_utf8(bytes) {
                    Ok(content) => {
                        // Normalize CRLF -> LF for consistent tool behaviour
                        let content = super::edit::normalize_line_endings(&content);
                        let line_count = content.lines().count();

                        let final_content = if let Some(limit) = truncate_lines {
                            if line_count > limit {
                                let lines: Vec<&str> = content.lines().take(limit).collect();
                                let mut s = lines.join("\n");
                                s.push_str(&format!(
                                    "\n... (truncated, {} lines total)",
                                    line_count
                                ));
                                s
                            } else {
                                content
                            }
                        } else {
                            content
                        };

                        FileOpResult::success(
                            original_path.to_string(),
                            final_content,
                            FileMetadata {
                                size,
                                lines: line_count,
                                is_binary,
                                encoding,
                            },
                        )
                    }
                    Err(_) => {
                        // Binary or non-UTF8
                        FileOpResult::error(
                            original_path.to_string(),
                            "Could not decode as UTF-8".to_string(),
                        )
                    }
                }
            }
            Err(e) => FileOpResult::error(original_path.to_string(), e.to_string()),
        }
    }
}

/// 为 AI 生成友好的批量结果摘要
pub fn format_batch_results(results: &[FileOpResult]) -> String {
    let total = results.len();
    let success_count = results.iter().filter(|r| r.success).count();
    let failed_count = total - success_count;

    let mut output = String::new();

    // Summary
    if failed_count == 0 {
        output.push_str(&format!("Read {} files\n\n", total));
    } else {
        output.push_str(&format!(
            "Read {} files: {} succeeded, {} failed\n\n",
            total, success_count, failed_count
        ));
    }

    // Successful files
    let successful: Vec<_> = results.iter().filter(|r| r.success).collect();
    if !successful.is_empty() {
        output.push_str("Successful:\n");
        for result in &successful {
            if let Some(ref metadata) = result.metadata {
                output.push_str(&format!(
                    "  - {} ({}, {} lines)\n",
                    result.file_path,
                    format_file_size(metadata.size),
                    metadata.lines
                ));
            } else {
                output.push_str(&format!("  - {}\n", result.file_path));
            }
        }
        output.push('\n');
    }

    // Failed files
    let failed: Vec<_> = results.iter().filter(|r| !r.success).collect();
    if !failed.is_empty() {
        output.push_str("Failed:\n");
        for result in failed {
            output.push_str(&format!(
                "  - {}\n    Reason: {}\n",
                result.file_path,
                result
                    .error
                    .as_ref()
                    .unwrap_or(&"Unknown error".to_string())
            ));
        }
        output.push('\n');
    }

    // File contents
    if !successful.is_empty() {
        output.push_str("--- File contents ---\n\n");
        for result in successful {
            output.push_str(&format!("File: {}\n", result.file_path));
            output.push_str("```\n");
            output.push_str(result.content.as_deref().unwrap_or(""));
            output.push_str("\n```\n\n");
        }
    }

    output.trim_end().to_string()
}

impl ToolInvocation for ReadManyToolInvocation {
    fn get_description(&self) -> String {
        format!("Read {} files", self.params.file_paths.len())
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        self.params
            .file_paths
            .iter()
            .map(|path| ToolLocation {
                path: crate::core::utils::paths::resolve_tool_path(
                    self.config.agent_working_dir(),
                    path,
                ),
                location_type: LocationType::Read,
            })
            .collect()
    }

    fn execute(
        &self,
        _signal: Option<&tokio_util::sync::CancellationToken>,
        _update_output: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<CoreToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let tool = ReadManyFilesTool::new(self.config.clone(), self.global_state.clone());
        let paths = self.params.file_paths.clone();
        let skip = self.params.skip_binary;
        let max = self.params.max_size_per_file;
        let trunc = self.params.truncate_lines;
        let global_state = self.global_state.clone();

        Box::pin(async move {
            let (result, successful_paths) = tool
                .read_many_with_paths(paths, skip, max, trunc)
                .await
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;

            // ── 更新 read_file_state：只登记实际成功读取的文件 ──
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            {
                let mut state = global_state.read_file_state.write().await;
                for resolved in successful_paths {
                    // 读取和登记共用已解析的绝对路径，避免工作目录与进程目录不一致。
                    let abs_str = crate::core::utils::paths::read_state_key(&resolved);
                    // 只用当前时间作为占位时间戳（read_many 不返回文件元数据）
                    state.entry(abs_str).or_insert(ReadFileState {
                        content: String::new(), // read_many 批量内容，单独缓存意义不大
                        timestamp: now,
                        file_system_timestamp: now,
                    });
                }
            }

            Ok(result)
        })
    }
}

impl BaseDeclarativeTool for ReadManyFilesTool {
    fn name(&self) -> &str {
        "ReadManyFiles"
    }

    fn display_name(&self) -> &str {
        "Read Many Files"
    }

    fn description(&self) -> &str {
        "Read several known small text files in one call with file_paths. Use Read with offset/limit for large files or targeted ranges; use Glob/Grep to discover paths first."
    }

    fn kind(&self) -> Kind {
        Kind::Read
    }

    fn parameter_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "file_paths": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "minItems": 1,
                    "description": "Known text file paths, resolved against the agent working directory. No directories or glob expansion."
                },
                "skip_binary": {
                    "type": "boolean",
                    "description": "Skip binary files (default: true)"
                },
                "max_size_per_file": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Skip files larger than this byte limit; omitted means no size limit."
                },
                "truncate_lines": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Return at most N lines per file with an explicit truncation notice. Omitted means full contents; prefer Read for targeted ranges."
                }
            },
            "required": ["file_paths"]
        })
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let params: ReadManyParams = serde_json::from_value(params)
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;

        Ok(Box::new(ReadManyToolInvocation::new(
            self.config.clone(),
            params,
            self.global_state.clone(),
        )))
    }

    fn is_read_only(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    async fn config_for(root: &Path) -> crate::core::config::Config {
        let mut params = crate::core::config::ConfigParameters::default();
        params.model = "test-model".to_string();
        params.core_tools = Some(Vec::new());
        params.mcp_enabled = Some(false);
        params.enable_agents = Some(false);
        params.target_dir = root.to_path_buf();
        let mut config = crate::core::config::Config::new(params);
        config.initialize().await.expect("initialize test config");
        config
    }

    async fn invoke(tool: &ReadManyFilesTool, params: serde_json::Value) -> CoreToolResult {
        tool.create_invocation(params)
            .expect("create ReadManyFiles invocation")
            .execute(None, None)
            .await
            .expect("execute ReadManyFiles invocation")
    }

    #[tokio::test]
    async fn batch_read_keeps_contents_and_reports_real_counts_and_failures() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "first\nsecond\nthird\n").unwrap();
        std::fs::write(root.path().join("b.txt"), "other\n").unwrap();
        let tool = ReadManyFilesTool::new(
            Arc::new(config_for(root.path()).await),
            Arc::new(GlobalState::new()),
        );
        let result = invoke(&tool, serde_json::json!({"file_paths": ["a.txt", "b.txt"]})).await;
        assert!(result.error.is_none());
        assert!(result.output.contains("third"));
        let data = result.data.unwrap();
        assert_eq!(data["total_files"], 2);
        assert_eq!(data["succeeded"], 2);
        assert_eq!(data["shown_lines"], 4);
        assert_eq!(data["truncated_files"], 0);
        assert!(data["files"][0].get("content").is_none());

        let result = invoke(
            &tool,
            serde_json::json!({"file_paths": ["a.txt", "missing.txt"], "truncate_lines": 2}),
        )
        .await;
        assert_eq!(
            result.error.as_ref().unwrap().error_type,
            "batch_read_error"
        );
        assert!(result.output.contains("first\nsecond"));
        assert!(!result.output.contains("third"));
        assert!(result.output.contains("truncated, 3 lines total"));
        assert!(result.output.contains("missing.txt"));
        let data = result.data.unwrap();
        assert_eq!(data["succeeded"], 1);
        assert_eq!(data["failed"], 1);
        assert_eq!(data["shown_lines"], 2);
        assert_eq!(data["truncated_files"], 1);
        assert_eq!(data["files"][0]["total_lines"], 3);
        assert_eq!(data["files"][1]["success"], false);

        let result = invoke(&tool, serde_json::json!({"file_paths": ["missing.txt"]})).await;
        assert!(result.error.is_some());
        assert_eq!(result.data.unwrap()["succeeded"], 0);
    }

    #[tokio::test]
    async fn batch_read_rejects_empty_paths_and_zero_limits() {
        let root = tempfile::tempdir().unwrap();
        let tool = ReadManyFilesTool::new(
            Arc::new(config_for(root.path()).await),
            Arc::new(GlobalState::new()),
        );
        for (paths, max_size, lines) in [
            (vec![], None, None),
            (vec![" "], None, None),
            (vec!["a.txt"], Some(0), None),
            (vec!["a.txt"], None, Some(0)),
        ] {
            assert!(tool
                .read_many(
                    paths.into_iter().map(String::from).collect(),
                    None,
                    max_size,
                    lines
                )
                .await
                .is_err());
        }
        let result = invoke(
            &tool,
            serde_json::json!({"file_paths": ["missing.txt"], "max_size_per_file": 1}),
        )
        .await;
        assert!(result.error.is_some());
    }

    #[tokio::test]
    async fn invocation_reads_and_marks_only_successful_files_from_agent_worktree() {
        let process_cwd = std::env::current_dir().expect("read process cwd");
        let parent = tempfile::tempdir().expect("create parent directory");
        let worktree = tempfile::tempdir().expect("create agent worktree");
        let parent_same = parent.path().join("same.txt");
        let child_same = worktree.path().join("same.txt");
        std::fs::write(&parent_same, "parent contents").expect("write parent file");
        std::fs::write(&child_same, "child contents").expect("write worktree file");
        let mut config = config_for(parent.path()).await;
        config.agent_working_dir = Some(worktree.path().to_path_buf());
        let config = Arc::new(config);
        let global_state = Arc::new(GlobalState::new());
        let tool = ReadManyFilesTool::new(config.clone(), global_state.clone());
        let invocation = tool
            .create_invocation(serde_json::json!({
                "file_paths": ["same.txt", "missing.txt"]
            }))
            .expect("create invocation");
        let locations = invocation.tool_locations();
        assert_eq!(locations[0].path, child_same);
        assert_eq!(locations[1].path, worktree.path().join("missing.txt"));
        let result = invocation
            .execute(None, None)
            .await
            .expect("read invocation");

        assert!(
            result.output.contains("child contents"),
            "{}",
            result.output
        );
        assert!(
            !result.output.contains("parent contents"),
            "{}",
            result.output
        );
        assert!(result.output.contains("missing.txt"), "{}", result.output);
        let state = global_state.read_file_state.read().await;
        assert!(
            state.contains_key(&crate::core::utils::paths::read_state_key(&child_same)),
            "successfully read worktree file should be registered"
        );
        assert!(
            !state.contains_key(&crate::core::utils::paths::read_state_key(&parent_same)),
            "same-named parent file must not be read or registered"
        );
        assert!(
            !state.contains_key(&crate::core::utils::paths::read_state_key(
                &worktree.path().join("missing.txt")
            )),
            "failed read must not be registered"
        );
        assert_eq!(
            std::env::current_dir().expect("read process cwd"),
            process_cwd
        );
    }
}

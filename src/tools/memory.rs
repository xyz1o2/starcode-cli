use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, ToolError, ToolInvocation, ToolLocation,
    ToolResult as CoreToolResult,
};
use serde::Deserialize;
use std::path::PathBuf;
use tokio::fs;

#[derive(Clone)]
pub struct MemoryTool {
    base_dir: PathBuf,
}

#[derive(Debug, Deserialize)]
pub struct MemoryParams {
    pub action: String,          // "save" | "read"
    pub content: Option<String>, // Required for save
    pub query: Option<String>,   // Optional for read, simple filter
}

pub struct MemoryToolInvocation {
    tool: MemoryTool,
    params: MemoryParams,
}

impl Default for MemoryTool {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryTool {
    pub fn new() -> Self {
        Self::with_base_dir(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    /// 将记忆文件绑定到代理工作目录，避免执行时读取进程 cwd。
    pub fn with_base_dir(base_dir: PathBuf) -> Self {
        Self { base_dir }
    }

    fn memory_file_path(&self) -> PathBuf {
        let root = crate::core::utils::paths::resolve_project_root(&self.base_dir);
        crate::core::utils::paths::star_path(&root, "memory.md")
    }

    async fn get_memory_file_path(&self) -> Result<PathBuf, String> {
        let path = crate::core::utils::paths::star_dir_at(
            &crate::core::utils::paths::resolve_project_root(&self.base_dir),
        );
        if !path.exists() {
            fs::create_dir_all(&path).await.map_err(|e| e.to_string())?;
        }
        Ok(self.memory_file_path())
    }

    pub async fn execute_memory_op(
        &self,
        params: &MemoryParams,
    ) -> Result<CoreToolResult, Box<dyn std::error::Error>> {
        let path = self.get_memory_file_path().await?;

        match params.action.as_str() {
            "save" => {
                let fact = params
                    .content
                    .as_ref()
                    .ok_or("Content required for save action")?;
                let _guard = crate::core::memory::memory_markdown_io_lock().lock().await;
                // 读失败不能当成空文件：随后原子写会用仅含新条目的内容覆盖，静默丢掉
                // 原有记忆。只有「确实不存在」才走首次创建路径；其余错误原样返回。
                let mut current_content = match fs::read_to_string(&path).await {
                    Ok(content) => content,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        // 读到 NotFound 有两种可能：文件不存在（首次创建），或路径是
                        // 悬空符号链接（原子写会把链接替换成普通文件）。后者不能静默覆盖。
                        match fs::symlink_metadata(&path).await {
                            Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => {
                                String::new()
                            }
                            _ => {
                                return Err(
                                    format!("Failed to read existing memory file: {}", err).into()
                                )
                            }
                        }
                    }
                    Err(err) => {
                        return Err(format!("Failed to read existing memory file: {}", err).into())
                    }
                };

                if !current_content.is_empty() && !current_content.ends_with('\n') {
                    current_content.push('\n');
                }

                let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
                let new_line = format!("- [{}] {}\n", now, fact);
                current_content.push_str(&new_line);

                crate::core::utils::atomic_file::atomic_write_async(
                    &path,
                    current_content.as_bytes(),
                )
                .await?;

                Ok(CoreToolResult {
                    llm_content: None,
                    return_display: None,
                    output: format!("Memory saved to {}", path.display()),
                    error: None,
                    data: None,
                })
            }
            "read" => {
                if !path.exists() {
                    return Ok(CoreToolResult {
                        llm_content: None,
                        return_display: None,
                        output: "No memory file found yet.".to_string(),
                        error: None,
                        data: None,
                    });
                }
                let content = fs::read_to_string(&path).await?;
                let output = if let Some(q) = &params.query {
                    content
                        .lines()
                        .filter(|line| line.contains(q))
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    content
                };

                Ok(CoreToolResult {
                    llm_content: None,
                    return_display: None,
                    output: if output.is_empty() {
                        "No matching memories found.".to_string()
                    } else {
                        output
                    },
                    error: None,
                    data: None,
                })
            }
            _ => Ok(CoreToolResult {
                llm_content: None,
                return_display: None,
                output: String::new(),
                error: Some(ToolError {
                    error_type: "invalid_action".to_string(),
                    message: format!("Unknown action: {}. Use 'save' or 'read'.", params.action),
                }),
                data: None,
            }),
        }
    }
}

impl ToolInvocation for MemoryToolInvocation {
    fn get_description(&self) -> String {
        format!("Memory operation: {}", self.params.action)
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        vec![]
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
        let tool = self.tool.clone();
        let params = MemoryParams {
            action: self.params.action.clone(),
            content: self.params.content.clone(),
            query: self.params.query.clone(),
        };

        Box::pin(async move { tool.execute_memory_op(&params).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn memory_file_path_uses_the_bound_working_directory() {
        let tool = MemoryTool::with_base_dir(PathBuf::from("/tmp/subagent-worktree"));
        assert_eq!(
            tool.memory_file_path(),
            PathBuf::from("/tmp/subagent-worktree/.star/memory.md")
        );
    }

    /// 进程级环境变量的 RAII 恢复，保证 panic 时也不会污染后续测试。
    struct EnvGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: Option<&std::ffi::OsStr>) -> Self {
            let previous = std::env::var_os(key);
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    /// 工作树内的临时目录（`target/` 已被 gitignore），不落到系统临时目录。
    /// 自带 `.git` 标记，保证 `resolve_project_root` 停在该目录而不是上溯到工作树根。
    fn test_temp_dir(tag: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("memory-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        dir
    }

    /// 绑定到独立目录的 MemoryTool：`resolve_project_root` 若找不到 `.git`/`.star`
    /// 会返回传入目录本身，因此 memory.md 落在 `<dir>/.star/memory.md`。
    fn isolated_tool(dir: &Path) -> (MemoryTool, PathBuf) {
        let tool = MemoryTool::with_base_dir(dir.to_path_buf());
        let path = tool.memory_file_path();
        (tool, path)
    }

    /// 回归：memory.md 不存在时 save 仍正常创建文件并写入条目。
    ///
    /// 以前读失败走 `unwrap_or_default()` 会把既有内容当空文件覆盖；现在只有
    /// NotFound 才走创建路径，这条测试守住「首次创建」行为不回归。
    #[tokio::test]
    async fn save_creates_memory_file_when_missing() {
        let _log_guard = EnvGuard::set("STAR_LOG_ENABLED", Some(std::ffi::OsStr::new("0")));
        let dir = test_temp_dir("create");
        let (tool, path) = isolated_tool(&dir);
        assert!(!path.exists());

        let params = MemoryParams {
            action: "save".to_string(),
            content: Some("first fact".to_string()),
            query: None,
        };
        let result = tool.execute_memory_op(&params).await.unwrap();
        assert!(result.error.is_none());
        assert!(result.output.contains("Memory saved to"));

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("- "));
        assert!(content.ends_with("first fact\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 既有文件内容必须保留，新条目追加在末尾。
    #[tokio::test]
    async fn save_appends_to_existing_memory_file() {
        let _log_guard = EnvGuard::set("STAR_LOG_ENABLED", Some(std::ffi::OsStr::new("0")));
        let dir = test_temp_dir("append");
        let (tool, path) = isolated_tool(&dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "- [2024-01-01 00:00:00] old fact\n").unwrap();

        let params = MemoryParams {
            action: "save".to_string(),
            content: Some("new fact".to_string()),
            query: None,
        };
        let result = tool.execute_memory_op(&params).await.unwrap();
        assert!(result.error.is_none());

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.starts_with("- [2024-01-01 00:00:00] old fact\n"));
        assert!(content.ends_with("new fact\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回归：memory.md 存在但读失败时必须报错且不能覆盖原文件。
    ///
    /// 用「memory.md 是目录」在 Windows 与 Unix 上都能稳定触发非 NotFound 的读失败
    /// （EISDIR / ERROR_ACCESS_DENIED），不依赖权限位（Windows 上 chmod 000 仍可读）。
    #[tokio::test]
    async fn save_refuses_to_overwrite_unreadable_memory_file() {
        let _log_guard = EnvGuard::set("STAR_LOG_ENABLED", Some(std::ffi::OsStr::new("0")));
        let dir = test_temp_dir("unreadable");
        let (tool, path) = isolated_tool(&dir);
        // 让 memory.md 成为目录：read_to_string 失败，且不是 NotFound。
        std::fs::create_dir_all(&path).unwrap();

        let params = MemoryParams {
            action: "save".to_string(),
            content: Some("should not overwrite".to_string()),
            query: None,
        };
        let err = tool.execute_memory_op(&params).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("Failed to read existing memory file"),
            "unexpected error: {err}"
        );
        // 目录必须原样保留，没有被替换成文件。
        assert!(path.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

impl BaseDeclarativeTool for MemoryTool {
    fn name(&self) -> &str {
        "Memory"
    }

    fn display_name(&self) -> &str {
        "Memory Management"
    }

    fn description(&self) -> &str {
        "Manage long-term memory. Use 'save' to store facts, user preferences, or project decisions. Use 'read' to recall information."
    }

    fn parameter_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["save", "read"],
                    "description": "The action to perform."
                },
                "content": {
                    "type": "string",
                    "description": "The fact to save (required for 'save' action)."
                },
                "query": {
                    "type": "string",
                    "description": "Filter for reading memories (optional for 'read' action)."
                }
            },
            "required": ["action"]
        })
    }

    fn kind(&self) -> Kind {
        Kind::Execute // or Kind::Read/Write depending on action, but Execute is safe generic
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let params: MemoryParams = serde_json::from_value(params.clone())?;
        Ok(Box::new(MemoryToolInvocation {
            tool: self.clone(),
            params,
        }))
    }
}

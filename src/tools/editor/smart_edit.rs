// ============================================================================
// Smart Edit 工具
// ============================================================================
//
// 智能代码编辑工具，使用多策略自动回退机制
//
// 核心特性：
// 1. 策略链：精确 → 弹性 → 正则 → LLM（自动回退）
// 2. 遥测：记录策略使用情况
// 3. 可配置：通过环境变量控制策略启用/禁用

use super::strategies::{EditStrategy, StrategyFactory};
use super::{EditContext, EditResult};
use crate::core::tools::tools::{BaseDeclarativeTool, Kind, ToolInvocation, ToolLocation};
use crate::core::tools::tools::{ToolError, ToolResult as CoreToolResult};
use crate::llm::client::StarClient;
use crate::types::ToolResult;
use serde::Deserialize;
use similar::TextDiff;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone)]
pub struct SmartEditTool {
    strategies: Arc<Vec<Box<dyn EditStrategy>>>,
    working_dir: PathBuf,
}

#[derive(Debug, Deserialize)]
pub struct SmartEditParams {
    pub file_path: String,
    pub old_string: String,
    pub new_string: String,
    pub dry_run: Option<bool>,
}

pub struct SmartEditToolInvocation {
    tool: SmartEditTool,
    params: SmartEditParams,
}

impl ToolInvocation for SmartEditToolInvocation {
    fn get_description(&self) -> String {
        format!("Smart edit: {}", self.params.file_path)
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        vec![ToolLocation {
            path: self.tool.resolve_path(&self.params.file_path),
            location_type: crate::core::tools::tools::LocationType::Write,
        }]
    }

    fn should_confirm_execute(
        &self,
        _abort_signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Option<crate::core::tools::tools::ToolCallConfirmationDetails>,
                        Box<dyn std::error::Error + Send + Sync>,
                    >,
                > + Send,
        >,
    > {
        let tool = self.tool.clone();
        let raw_path = self.params.file_path.clone();
        let path = self.tool.resolve_path(&self.params.file_path);
        let old = self.params.old_string.clone();
        let new = self.params.new_string.clone();

        Box::pin(async move {
            // 越界路径在门禁阶段直接拒绝（`pass_gate` 把这里的 Err 转成
            // `Gate::Closed`），避免先弹出一张指向工作区外的确认卡。
            tool.resolve_contained_path(&raw_path)?;
            let old_preview = old.lines().next().unwrap_or("").trim();
            let new_preview = new.lines().next().unwrap_or("").trim();
            Ok(Some(
                crate::core::tools::tools::ToolCallConfirmationDetails {
                    confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
                    title: "Edit Confirmation".to_string(),
                    prompt: format!(
                        "Editing file: {}\n- old: {}\n- new: {}\n(full diff will be shown after execution)",
                        path.display(), old_preview, new_preview
                    ),
                    on_confirm: std::sync::Arc::new(|_, _feedback| {}),
                },
            ))
        })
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
        let path = self.params.file_path.clone();
        let old = self.params.old_string.clone();
        let new = self.params.new_string.clone();
        let dry_run = self.params.dry_run.unwrap_or(false);

        Box::pin(async move {
            let result = tool.edit(&path, &old, &new, dry_run).await?;
            Ok(CoreToolResult {
                llm_content: None,
                return_display: None,
                output: result.output.unwrap_or_default(),
                error: result.error.map(|msg| ToolError {
                    error_type: "execution_error".to_string(),
                    message: msg,
                }),
                data: result.data,
            })
        })
    }
}

impl BaseDeclarativeTool for SmartEditTool {
    fn name(&self) -> &str {
        "SmartEdit"
    }

    fn display_name(&self) -> &str {
        "SmartEdit"
    }

    fn description(&self) -> &str {
        "Smartly edit a file using multiple strategies (Exact -> Flexible -> Regex -> LLM)"
    }

    fn kind(&self) -> Kind {
        Kind::Edit
    }

    fn parameter_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "file_path": { "type": "string" },
                "old_string": { "type": "string" },
                "new_string": { "type": "string" },
                "dry_run": { "type": "boolean", "description": "If true, only returns the diff without modifying the file" }
            },
            "required": ["file_path", "old_string", "new_string"]
        })
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let params: SmartEditParams = serde_json::from_value(params)?;
        Ok(Box::new(SmartEditToolInvocation {
            tool: self.clone(),
            params,
        }))
    }
}

impl SmartEditTool {
    /// 创建 Smart Edit 工具（包含 LLM 策略）
    pub fn new(llm_client: StarClient) -> Self {
        Self::new_with_working_dir(
            llm_client,
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        )
    }

    /// 将读写与文件位置报告绑定到所属代理的工作目录。
    pub fn new_with_working_dir(llm_client: StarClient, working_dir: PathBuf) -> Self {
        Self {
            strategies: Arc::new(StrategyFactory::create_all_strategies(Some(llm_client))),
            working_dir,
        }
    }

    /// 创建 Smart Edit 工具（不包含 LLM 策略）
    pub fn new_basic() -> Self {
        Self::new_basic_with_working_dir(
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        )
    }

    /// 在指定工作目录使用本地编辑策略，不发起模型请求。
    pub fn new_basic_with_working_dir(working_dir: PathBuf) -> Self {
        Self {
            strategies: Arc::new(StrategyFactory::create_basic_strategies()),
            working_dir,
        }
    }

    /// 用于展示/确认卡/`tool_locations` 的词法路径。
    ///
    /// 不承担安全边界：实际读写前必须走 [`Self::resolve_contained_path`]，
    /// 它会拒绝绝对路径、`..` 穿越以及符号链接越界。
    fn resolve_path(&self, file_path: &str) -> PathBuf {
        self.working_dir.join(Path::new(file_path))
    }

    /// 解析并校验 `file_path` 必须落在工作区内，返回用于实际读写的规范路径。
    ///
    /// 口径与 `core::policy::project_edit::allowed` 一致（Auto 快路径）：
    /// - 拒绝绝对路径、带前缀/根目录的路径（`/etc/...`、`C:\...`、`\foo`）与
    ///   任何含 `Component::ParentDir` 的路径（即使归一后仍在工作区内）；
    /// - 以 `resolve_tool_path` 折叠 `.` 与 `..` 后，对工作区根与目标做
    ///   `canonicalize` 比较，目标不存在时逐级对已有祖先做 `canonicalize`；
    /// - 悬空符号链接、权限错误、循环与解析失败一律 fail-closed。
    ///
    /// 失败时返回 `Err` 而不是依赖确认卡：BypassPermissions 或会话授权后
    /// 门禁可能直接放行，边界必须由工具自身守住。
    fn resolve_contained_path(&self, file_path: &str) -> Result<PathBuf, String> {
        if file_path.trim().is_empty() {
            return Err(
                "SmartEdit: invalid file_path: path must be relative to the working directory \
                 (empty path is not allowed)"
                    .to_string(),
            );
        }
        let raw = Path::new(file_path);
        // 先按原始路径形态拒绝绝对/带根路径，与 project_edit::allowed 同口径。
        // 注意 Windows 上 `\foo`、`C:foo` 的 is_absolute() 为 false，但 join 会
        // 替换根或前缀，因此这里按组件拒绝 RootDir / Prefix。
        if raw.is_absolute()
            || raw.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::RootDir | std::path::Component::Prefix(_)
                )
            })
        {
            return Err(format!(
                "SmartEdit: invalid file_path: absolute paths are not allowed, file_path must be \
                 relative to the working directory: {file_path}"
            ));
        }
        if raw
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!(
                "SmartEdit: invalid file_path: parent directory traversal ('..') is not allowed, \
                 file_path must stay inside the working directory: {file_path}"
            ));
        }

        // 工作区根必须可解析；解析失败说明边界本身未知，fail-closed。
        let working_root = self.working_dir.canonicalize().map_err(|error| {
            format!(
                "SmartEdit: cannot resolve working directory {}: {error}",
                self.working_dir.display()
            )
        })?;
        // 以规范化后的工作区根为基准 join：避免 relative working_dir 或符号链接
        // 导致词法前缀比较失真。
        let resolved = crate::core::utils::paths::resolve_tool_path(&working_root, file_path);
        if !resolved.starts_with(&working_root) {
            return Err(format!(
                "SmartEdit: file path is outside the working directory: {file_path} \
                 (working directory: {})",
                working_root.display()
            ));
        }
        let Some(real) = resolve_existing_or_new_path(&resolved) else {
            return Err(format!(
                "SmartEdit: cannot resolve file_path safely inside the working directory: \
                 {file_path}"
            ));
        };
        if !real.starts_with(&working_root) {
            return Err(format!(
                "SmartEdit: file path is outside the working directory: {file_path} \
                 (working directory: {})",
                working_root.display()
            ));
        }
        Ok(real)
    }

    /// 执行智能编辑
    ///
    /// # Arguments
    /// * `file_path` - 文件路径
    /// * `old_string` - 要替换的旧字符串
    /// * `new_string` - 新字符串
    ///
    /// # Returns
    /// * `ToolResult` - 包含编辑结果和详细信息
    pub async fn edit(
        &self,
        file_path: &str,
        old_string: &str,
        new_string: &str,
        dry_run: bool,
    ) -> Result<ToolResult, Box<dyn std::error::Error>> {
        // 先做工作区边界校验再读取：越界路径不会触碰工作区外文件。
        // `io_path` 是规范化后的真实路径，用于实际读写；`resolved_path` 保留
        // 工作目录下的词法形式，供 diff 头、结果 data 与 tool_locations 使用，
        // 与既有调用方/测试的预期一致。
        let io_path = self.resolve_contained_path(file_path)?;
        let resolved_path = self.resolve_path(file_path);
        let file_path = resolved_path.to_string_lossy();
        let file_path = file_path.as_ref();

        // 读取与保存共用同一个解析结果，避免相对路径落回进程目录。
        let content =
            crate::core::utils::file_utils::read_file_with_encoding_async(&io_path).await?;

        // 构建编辑上下文
        let context = EditContext::new(
            file_path.to_string(),
            content.clone(),
            old_string.to_string(),
            new_string.to_string(),
        );

        // 依次尝试每个策略
        for strategy in self.strategies.iter() {
            crate::utils::logging::append_debug_log_line(&format!(
                "[SmartEdit] trying strategy: {} (priority: {})",
                strategy.name(),
                strategy.priority()
            ));

            match strategy.try_edit(&context).await {
                Ok(Some(result)) => {
                    if result.success {
                        if dry_run {
                            // Generate Diff
                            let diff = TextDiff::from_lines(&context.content, &result.new_content);
                            let diff_output =
                                format!("{}", diff.unified_diff().header(file_path, file_path));

                            return Ok(ToolResult {
                                success: true,
                                output: Some("(dry run)".to_string()),
                                error: None,
                                data: Some(serde_json::json!({
                                    "diff": diff_output,
                                    "strategy": result.strategy,
                                    "file_path": file_path
                                })),
                                llm_content: None,
                            });
                        }

                        // 策略成功，保存文件。用原子写入避免半截内容落盘；
                        // 目标路径已在进入 edit() 时通过工作区边界校验。
                        crate::core::utils::atomic_file::atomic_write_async(
                            &io_path,
                            result.new_content.as_bytes(),
                        )
                        .await?;

                        return Ok(self.format_success_result(
                            &result,
                            file_path,
                            &context.content,
                        ));
                    } else {
                        // 策略返回了失败结果（例如 LLM 处理失败）
                        return Ok(self.format_failure_result(&result));
                    }
                }
                Ok(None) => {
                    // 此策略不适用，尝试下一个
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[SmartEdit] strategy {} not applicable, trying next",
                        strategy.name()
                    ));
                    continue;
                }
                Err(e) => {
                    // 策略执行出错，记录并尝试下一个
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[SmartEdit] strategy {} failed: {}",
                        strategy.name(),
                        e
                    ));
                    continue;
                }
            }
        }

        // 所有策略都失败
        Ok(ToolResult {
            success: false,
            output: None,
            error: Some("Edit failed: no strategy matched the target content".to_string()),
            data: None,
            llm_content: None,
        })
    }

    /// 格式化成功结果
    fn format_success_result(
        &self,
        result: &EditResult,
        file_path: &str,
        original_content: &str,
    ) -> ToolResult {
        // Generate Diff
        let diff = TextDiff::from_lines(original_content, &result.new_content);
        let diff_output = format!("{}", diff.unified_diff().header(file_path, file_path));

        // output 只保留 diff 摘要，冗余状态信息（策略、替换次数等）不传给 UI
        let mut added = 0usize;
        let mut removed = 0usize;
        for line in diff_output.lines() {
            if line.starts_with('+') && !line.starts_with("+++") {
                added += 1;
            } else if line.starts_with('-') && !line.starts_with("---") {
                removed += 1;
            }
        }
        let brief = format!("+{} -{}", added, removed);

        ToolResult {
            success: true,
            output: Some(brief),
            error: None,
            data: Some(serde_json::json!({
                "strategy": result.strategy,
                "occurrences": result.occurrences,
                "file_path": file_path,
                "diff": diff_output
            })),
            llm_content: None,
        }
    }

    /// 格式化失败结果
    fn format_failure_result(&self, result: &EditResult) -> ToolResult {
        ToolResult {
            success: false,
            output: None,
            error: Some(
                result
                    .details
                    .as_deref()
                    .unwrap_or("edit failed")
                    .to_string(),
            ),
            data: None,
            llm_content: None,
        }
    }

    /// 获取启用的策略列表（用于调试）
    pub fn get_enabled_strategies(&self) -> Vec<String> {
        self.strategies
            .iter()
            .map(|s| s.name().to_string())
            .collect()
    }
}

/// 解析目标路径的真实位置：目标已存在则直接 `canonicalize`；不存在时只对
/// 已有的最近祖先做 `canonicalize` 再拼回缺失的文件名组件。
///
/// 与 `core::policy::project_edit::resolve_new_path` 同口径（该函数为私有，
/// 这里按相同规则在本文件实现等价逻辑，未改动权限族模块）：
/// - 仅对 `NotFound` 追溯父目录；悬空符号链接、权限错误与循环视为解析失败；
/// - 缺失组件包含 `..`/根等非普通组件时直接放弃，避免绕过。
fn resolve_existing_or_new_path(path: &Path) -> Option<PathBuf> {
    let mut ancestor = path;
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match ancestor.canonicalize() {
            Ok(mut real) => {
                for part in missing.iter().rev() {
                    real.push(part);
                }
                return Some(real);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // 悬空符号链接：symlink_metadata 能成功但 canonicalize 报 NotFound。
                match ancestor.symlink_metadata() {
                    Ok(_) => return None,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
                // 只接受普通文件名组件；根/前缀等组件没有父目录意义。
                missing.push(ancestor.file_name()?.to_os_string());
                ancestor = ancestor.parent()?;
            }
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn relative_edit_and_dry_run_use_agent_worktree_and_keep_parent_unchanged() {
        let process_cwd = std::env::current_dir().expect("read process cwd");
        let parent = tempfile::tempdir().expect("create parent project");
        let worktree = parent.path().join("worktree");
        std::fs::create_dir(&worktree).expect("create worktree");
        let relative_path = "shared.rs";
        let original = "fn child_before() {}\n";
        let replacement = "fn child_after() {}\n";
        std::fs::write(parent.path().join(relative_path), "fn parent_only() {}\n")
            .expect("write parent file");
        std::fs::write(worktree.join(relative_path), original).expect("write worktree file");
        let tool = SmartEditTool::new_basic_with_working_dir(worktree.clone());
        let params = serde_json::json!({
            "file_path": relative_path,
            "old_string": "child_before",
            "new_string": "child_after"
        });
        let mut preview_params = params.clone();
        preview_params["dry_run"] = serde_json::json!(true);
        let preview = tool
            .create_invocation(preview_params)
            .expect("create preview");
        assert_eq!(
            preview.tool_locations()[0].path,
            worktree.join(relative_path)
        );
        let confirmation = preview
            .should_confirm_execute(None)
            .await
            .expect("build confirmation")
            .expect("edit needs confirmation");
        assert!(confirmation
            .prompt
            .contains(&worktree.join(relative_path).display().to_string()));
        let result = preview
            .execute(None, None)
            .await
            .expect("preview relative edit");
        assert!(result.error.is_none(), "preview failed: {:?}", result.error);
        assert!(result.data.as_ref().expect("preview data")["diff"]
            .as_str()
            .expect("preview diff")
            .contains("child_after"));
        assert_eq!(
            std::fs::read_to_string(worktree.join(relative_path)).expect("read preview file"),
            original
        );

        let invocation = tool
            .create_invocation(params)
            .expect("create relative edit");
        let result = invocation
            .execute(None, None)
            .await
            .expect("execute relative edit");
        assert!(result.error.is_none(), "edit failed: {:?}", result.error);
        assert_eq!(
            result.data.as_ref().expect("edit data")["file_path"],
            serde_json::json!(worktree.join(relative_path))
        );
        assert_eq!(
            std::fs::read_to_string(worktree.join(relative_path)).expect("read edited file"),
            replacement
        );
        assert_eq!(
            std::fs::read_to_string(parent.path().join(relative_path)).expect("read parent file"),
            "fn parent_only() {}\n"
        );
        assert_eq!(
            std::env::current_dir().expect("read process cwd"),
            process_cwd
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

    /// 隔离配置目录与日志（`STAR_CONFIG_DIR` 指向工作树内临时目录，
    /// `STAR_LOG_ENABLED=0`）；返回的 guard 需持有到测试结束。
    fn isolate_smart_edit_env(test_name: &str) -> (EnvGuard, EnvGuard) {
        let config_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!(
                "smart-edit-{}-{}-{}",
                test_name,
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
        std::fs::create_dir_all(&config_dir).expect("create temp config dir");
        let config_guard = EnvGuard::set("STAR_CONFIG_DIR", Some(config_dir.as_os_str()));
        let log_guard = EnvGuard::set("STAR_LOG_ENABLED", Some(std::ffi::OsStr::new("0")));
        (config_guard, log_guard)
    }

    #[tokio::test]
    async fn relative_path_inside_working_dir_edits_atomically_without_leftovers() {
        let (_config, _log) = isolate_smart_edit_env("relative_inside");
        let dir = tempfile::tempdir().expect("create working dir");
        std::fs::write(dir.path().join("a.txt"), "before\n").expect("seed file");
        let tool = SmartEditTool::new_basic_with_working_dir(dir.path().to_path_buf());

        let result = tool
            .edit("a.txt", "before", "after", false)
            .await
            .expect("relative edit inside working dir should succeed");
        assert!(result.success, "edit failed: {:?}", result.error);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).expect("read edited file"),
            "after\n"
        );
        // 原子写不应残留临时文件。
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read working dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            names,
            vec!["a.txt".to_string()],
            "unexpected files: {names:?}"
        );
    }

    #[tokio::test]
    async fn parent_traversal_is_rejected_and_outside_file_is_untouched() {
        let (_config, _log) = isolate_smart_edit_env("parent_traversal");
        let parent = tempfile::tempdir().expect("create parent dir");
        let worktree = parent.path().join("worktree");
        std::fs::create_dir(&worktree).expect("create worktree");
        let outside = parent.path().join("outside.txt");
        std::fs::write(&outside, "keep\n").expect("seed outside file");
        let tool = SmartEditTool::new_basic_with_working_dir(worktree.clone());

        let error = tool
            .edit("../outside.txt", "keep", "changed", false)
            .await
            .expect_err("parent traversal must be rejected");
        let message = error.to_string();
        assert!(
            message.contains("working directory") && message.contains("outside"),
            "unexpected error: {message}"
        );
        assert_eq!(
            std::fs::read_to_string(&outside).expect("read outside file"),
            "keep\n"
        );

        // 工作区外的文件也不应被创建。
        let error = tool
            .edit("../never_created.txt", "x", "y", false)
            .await
            .expect_err("parent traversal to missing file must be rejected");
        assert!(
            error.to_string().contains("working directory"),
            "unexpected error: {error}"
        );
        assert!(!parent.path().join("never_created.txt").exists());
    }

    #[tokio::test]
    async fn absolute_paths_are_rejected() {
        let (_config, _log) = isolate_smart_edit_env("absolute_paths");
        let dir = tempfile::tempdir().expect("create working dir");
        let tool = SmartEditTool::new_basic_with_working_dir(dir.path().to_path_buf());

        // 工作区内的绝对路径同样拒绝（与 project_edit::allowed 的 ParentDir/绝对路径口径一致）。
        let inside_abs = dir.path().join("abs.txt");
        std::fs::write(&inside_abs, "x\n").expect("seed abs file");
        let error = tool
            .edit(&inside_abs.to_string_lossy(), "x", "y", false)
            .await
            .expect_err("absolute path must be rejected");
        assert!(
            error.to_string().contains("working directory"),
            "unexpected error: {error}"
        );
        assert_eq!(
            std::fs::read_to_string(&inside_abs).expect("read abs file"),
            "x\n"
        );

        for absolute in ["/etc/passwd", r"C:\Windows\win.ini"] {
            let error = tool
                .edit(absolute, "x", "y", false)
                .await
                .expect_err("absolute path must be rejected");
            assert!(
                error.to_string().contains("working directory"),
                "unexpected error for {absolute}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn dotdot_that_normalizes_inside_working_dir_is_still_rejected() {
        // 与 project_edit::allowed 同口径：含 `..` 组件一律拒绝，即使归一后仍在
        // 工作区内。最保守，避免符号链接/规范化差异被 `..` 放大。
        let (_config, _log) = isolate_smart_edit_env("dotdot_inside");
        let dir = tempfile::tempdir().expect("create working dir");
        std::fs::create_dir(dir.path().join("sub")).expect("create sub dir");
        std::fs::write(dir.path().join("a.txt"), "before\n").expect("seed a.txt");
        let tool = SmartEditTool::new_basic_with_working_dir(dir.path().to_path_buf());

        let error = tool
            .edit("sub/../a.txt", "before", "after", false)
            .await
            .expect_err("paths containing '..' must be rejected");
        assert!(
            error.to_string().contains("working directory"),
            "unexpected error: {error}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).expect("read a.txt"),
            "before\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_escape_is_rejected() {
        use std::os::unix::fs::symlink;
        let (_config, _log) = isolate_smart_edit_env("symlink_escape");
        let dir = tempfile::tempdir().expect("create working dir");
        let outside = tempfile::tempdir().expect("create outside dir");
        std::fs::write(outside.path().join("secret.txt"), "before\n").expect("seed outside");
        symlink(outside.path(), dir.path().join("escape")).expect("create symlink");
        let tool = SmartEditTool::new_basic_with_working_dir(dir.path().to_path_buf());

        let error = tool
            .edit("escape/secret.txt", "before", "after", false)
            .await
            .expect_err("symlink escape must be rejected");
        assert!(
            error.to_string().contains("working directory"),
            "unexpected error: {error}"
        );
        assert_eq!(
            std::fs::read_to_string(outside.path().join("secret.txt")).expect("read outside"),
            "before\n"
        );
    }

    #[tokio::test]
    async fn invocation_rejects_outside_path_at_confirmation_and_execute() {
        let (_config, _log) = isolate_smart_edit_env("invocation_rejects");
        let parent = tempfile::tempdir().expect("create parent dir");
        let worktree = parent.path().join("worktree");
        std::fs::create_dir(&worktree).expect("create worktree");
        let outside = parent.path().join("outside.txt");
        std::fs::write(&outside, "keep\n").expect("seed outside file");
        let tool = SmartEditTool::new_basic_with_working_dir(worktree.clone());

        let invocation = tool
            .create_invocation(serde_json::json!({
                "file_path": "../outside.txt",
                "old_string": "keep",
                "new_string": "changed"
            }))
            .expect("create invocation");
        let confirm = invocation
            .should_confirm_execute(None)
            .await
            .expect_err("confirmation must reject outside path");
        assert!(
            confirm.to_string().contains("working directory"),
            "unexpected error: {confirm}"
        );
        let error = invocation
            .execute(None, None)
            .await
            .expect_err("execute must reject outside path");
        assert!(
            error.to_string().contains("working directory"),
            "unexpected error: {error}"
        );
        assert_eq!(
            std::fs::read_to_string(&outside).expect("read outside file"),
            "keep\n"
        );
    }
}

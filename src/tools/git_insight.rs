use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, ToolError, ToolInvocation, ToolLocation,
    ToolResult as CoreToolResult,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// git/gh 子进程的统一超时时间，避免 git 卡住时永久挂起。
const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct GitInsightTool {
    working_dir: PathBuf,
}

impl Default for GitInsightTool {
    fn default() -> Self {
        Self::new()
    }
}

impl GitInsightTool {
    pub fn new() -> Self {
        Self::with_working_dir(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    /// 所有 Git 与 gh 子命令都使用所属代理的工作目录。
    pub fn with_working_dir(working_dir: PathBuf) -> Self {
        Self { working_dir }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GitInsightParams {
    pub command: String, // "log", "diff", "status", "blame", "churn", "related"
    pub max_count: Option<usize>, // limit for log
    pub file_path: Option<String>, // filter by file
    pub branch: Option<String>, // for diff/log
    pub author: Option<String>, // filter log by author
    pub since: Option<String>, // filter log by time
    pub message: Option<String>, // for commit message
    pub title: Option<String>, // for pr_create
    pub body: Option<String>, // for pr_create
}

pub struct GitInsightInvocation {
    params: GitInsightParams,
    working_dir: PathBuf,
}

impl ToolInvocation for GitInsightInvocation {
    fn get_description(&self) -> String {
        format!(
            "Git Insight: {} {}",
            self.params.command,
            self.params.file_path.as_deref().unwrap_or("")
        )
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
        let params = self.params.command.clone();
        let max_count = self.params.max_count;
        let file_path = self.params.file_path.clone();
        let branch = self.params.branch.clone();
        let author = self.params.author.clone();
        let since = self.params.since.clone();
        let message = self.params.message.clone();
        let title = self.params.title.clone();
        let body = self.params.body.clone();

        Box::pin(async move {
            let result = execute_git_command(
                &self.working_dir,
                &params,
                max_count,
                file_path.as_deref(),
                branch.as_deref(),
                author.as_deref(),
                since.as_deref(),
                message.as_deref(),
                title.as_deref(),
                body.as_deref(),
            )
            .await;

            match result {
                Ok(output) => {
                    // Truncate large git output to prevent UI freeze
                    const MAX_GIT_OUTPUT: usize = 100 * 1024; // 100KB
                    let truncated_output = if output.len() > MAX_GIT_OUTPUT {
                        let safe: String = output.chars().take(MAX_GIT_OUTPUT).collect();
                        format!(
                            "{}...\n(output truncated to 100KB, total: {})",
                            safe,
                            output.len()
                        )
                    } else {
                        output
                    };

                    let mut data = None;
                    let final_output = if params == "diff" {
                        data = Some(serde_json::json!({
                            "diff": truncated_output
                        }));
                        "Git Diff Result:".to_string()
                    } else {
                        truncated_output
                    };

                    Ok(CoreToolResult {
                        llm_content: None,
                        return_display: None,
                        output: final_output,
                        error: None,
                        data,
                    })
                }
                Err(e) => Ok(CoreToolResult {
                    llm_content: None,
                    return_display: None,
                    output: String::new(),
                    error: Some(ToolError {
                        error_type: "execution_error".to_string(),
                        message: e.to_string(),
                    }),
                    data: None,
                }),
            }
        })
    }
}

impl BaseDeclarativeTool for GitInsightTool {
    fn name(&self) -> &str {
        "GitInsight"
    }

    fn display_name(&self) -> &str {
        "Git Insight"
    }

    fn description(&self) -> &str {
        "Retrieve git history, diffs, and status to understand code evolution."
    }

    fn kind(&self) -> Kind {
        Kind::Execute // Using Execute kind as it runs commands
    }

    fn parameter_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "enum": ["log", "diff", "status", "blame", "churn", "related", "add", "commit", "push", "pull", "checkout", "branch", "merge", "reset", "pr_create"],
                    "description": "Git operation to perform. 'churn' analyzes file modification frequency. 'pr_create' creates a GitHub PR."
                },
                "max_count": {
                    "type": "integer",
                    "description": "Max number of commits for log (default 10)"
                },
                "file_path": {
                    "type": "string",
                    "description": "Optional file path to filter log, diff, or blame. Required for 'add'. Must not start with '-'."
                },
                "branch": {
                    "type": "string",
                    "description": "Optional branch or commit reference. Must not start with '-'."
                },
                "author": {
                    "type": "string",
                    "description": "Optional author filter for log. Must not start with '-'."
                },
                "since": {
                    "type": "string",
                    "description": "Optional time filter for log (e.g. '2 weeks ago'). Must not start with '-'."
                },
                "message": {
                    "type": "string",
                    "description": "Commit message (required for 'commit' command). Must not start with '-'."
                },
                "title": {
                    "type": "string",
                    "description": "PR title (required for 'pr_create'). Must not start with '-'."
                },
                "body": {
                    "type": "string",
                    "description": "PR body (required for 'pr_create'). Must not start with '-'."
                }
            },
            "required": ["command"]
        })
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let params: GitInsightParams = serde_json::from_value(params)?;
        Ok(Box::new(GitInsightInvocation {
            params,
            working_dir: self.working_dir.clone(),
        }))
    }
}

/// 构造 git/gh 子进程命令，返回 tokio 异步命令以便在 worker 线程上 `.await`，
/// 不再阻塞 tokio 运行时线程。
fn repository_command(program: &str, working_dir: &Path) -> tokio::process::Command {
    // 复用工作树管理的清理规则，防止父进程环境把 Git 重定向到主仓库。
    let mut command = tokio::process::Command::new(program);
    crate::agent::worktree::clear_git_repository_env(&mut command);
    command.current_dir(working_dir);
    command
}

/// 以异步方式执行子进程并附带超时；超时后子进程会被杀掉（`kill_on_drop`）。
async fn output_with_timeout(
    mut cmd: tokio::process::Command,
    timeout: Duration,
) -> Result<std::process::Output, Box<dyn std::error::Error>> {
    let program = cmd.as_std().get_program().to_string_lossy().into_owned();
    // 超时丢弃 future 时杀掉子进程，避免残留孤儿进程。
    cmd.kill_on_drop(true);
    match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err(format!("git command timed out: {program}").into()),
    }
}

/// 模型提供的自由文本参数不得以 `-` 开头，避免被 git/gh 当成选项解析
/// （例如 `branch="--output=..."`、`branch="--hard"`、`branch="--force"`）。
fn reject_leading_dash(name: &str, value: Option<&str>) -> Result<(), String> {
    if let Some(v) = value {
        if v.starts_with('-') {
            return Err(format!("{name} must not start with '-'"));
        }
    }
    Ok(())
}

/// 在 `execute_git_command` 入口统一校验全部来自模型的 `Option<&str>` 参数，
/// 避免某个子命令分支漏掉校验。
fn validate_model_args(
    file_path: Option<&str>,
    branch: Option<&str>,
    author: Option<&str>,
    since: Option<&str>,
    message: Option<&str>,
    title: Option<&str>,
    body: Option<&str>,
) -> Result<(), String> {
    reject_leading_dash("file_path", file_path)?;
    reject_leading_dash("branch", branch)?;
    reject_leading_dash("author", author)?;
    reject_leading_dash("since", since)?;
    reject_leading_dash("message", message)?;
    reject_leading_dash("title", title)?;
    reject_leading_dash("body", body)?;
    Ok(())
}

/// 校验 `reset` 的 `branch` 必须是可解析为提交的 ref（`HEAD`、`HEAD~1`、
/// commit hash、分支名、`origin/main` 等），拒绝 `--hard` 之类的选项串。
/// `--end-of-options` 让 `--hard^{commit}` 也被当作普通字符串并解析失败。
async fn ensure_reset_ref_is_commit(
    working_dir: &Path,
    reference: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut rev_cmd = repository_command("git", working_dir);
    rev_cmd
        .arg("rev-parse")
        .arg("--verify")
        .arg("--quiet")
        .arg("--end-of-options")
        .arg(format!("{reference}^{{commit}}"));
    let output = output_with_timeout(rev_cmd, GIT_COMMAND_TIMEOUT).await?;
    if !output.status.success() {
        return Err(format!("reset branch must resolve to a commit: '{reference}'").into());
    }
    Ok(())
}

async fn execute_git_command(
    working_dir: &Path,
    command: &str,
    max_count: Option<usize>,
    file_path: Option<&str>,
    branch: Option<&str>,
    author: Option<&str>,
    since: Option<&str>,
    message: Option<&str>,
    title: Option<&str>,
    body: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    validate_model_args(file_path, branch, author, since, message, title, body)?;

    if command == "pr_create" {
        let title = title.ok_or("Title is required for pr_create")?;
        let body = body.ok_or("Body is required for pr_create")?;

        let mut cmd = repository_command("gh", working_dir);
        cmd.arg("pr");
        cmd.arg("create");
        cmd.arg("--title");
        cmd.arg(title);
        cmd.arg("--body");
        cmd.arg(body);

        if let Some(b) = branch {
            // 用 `=` 绑定取值，避免 `--head` 把后续以 `-` 开头的字符串当选项。
            cmd.arg(format!("--head={}", b));
        }

        let output = output_with_timeout(cmd, GIT_COMMAND_TIMEOUT).await?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr).to_string();
            return Err(format!("gh pr create failed: {}", err).into());
        }
        return Ok(String::from_utf8_lossy(&output.stdout).to_string());
    }

    let mut cmd = repository_command("git", working_dir);
    cmd.arg("--no-pager"); // Ensure no pager is used

    match command {
        "add" => {
            let path = file_path.ok_or("File path is required for add")?;
            cmd.arg("add");
            cmd.arg("--");
            cmd.arg(path);
        }
        "commit" => {
            let msg = message.ok_or("Commit message is required")?;
            cmd.arg("commit");
            cmd.arg("-m");
            cmd.arg(msg);
        }
        "push" => {
            cmd.arg("push");
            if let Some(b) = branch {
                // `--end-of-options` 之后的 `origin` 与 refspec 都按位置参数解析。
                cmd.arg("--end-of-options");
                cmd.arg("origin");
                cmd.arg(b);
            }
        }
        "pull" => {
            cmd.arg("pull");
            if let Some(b) = branch {
                cmd.arg("--end-of-options");
                cmd.arg("origin");
                cmd.arg(b);
            }
        }
        "checkout" => {
            cmd.arg("checkout");
            if let Some(b) = branch {
                // 分支/提交引用必须用 `--end-of-options`；`--` 会把引用当路径。
                cmd.arg("--end-of-options");
                cmd.arg(b);
            } else if let Some(path) = file_path {
                // Checkout file (restore)
                cmd.arg("--");
                cmd.arg(path);
            } else {
                return Err("Branch or file path is required for checkout".into());
            }
        }
        "branch" => {
            cmd.arg("branch");
            if let Some(b) = branch {
                // Create branch if message is provided as "create" or default, delete if "delete"
                if let Some(action) = message {
                    if action == "delete" {
                        cmd.arg("-d");
                    } else if action == "create" {
                        // Default behavior for `git branch <name>` is create
                    }
                }
                cmd.arg("--end-of-options");
                cmd.arg(b);
            } else {
                // List branches
                cmd.arg("-a");
            }
        }
        "merge" => {
            cmd.arg("merge");
            if let Some(b) = branch {
                cmd.arg("--end-of-options");
                cmd.arg(b);
            } else {
                return Err("Branch name is required for merge".into());
            }
        }
        "reset" => {
            cmd.arg("reset");
            // reset 只允许 --soft 语义：branch 必须解析为提交，且不允许
            // --hard/--mixed/--keep/--merge 之类的选项串。
            match (branch, file_path) {
                (Some(b), None) => {
                    ensure_reset_ref_is_commit(working_dir, b).await?;
                    cmd.arg("--soft");
                    cmd.arg("--end-of-options");
                    cmd.arg(b);
                }
                (Some(b), Some(path)) => {
                    ensure_reset_ref_is_commit(working_dir, b).await?;
                    // 带路径的 reset 只更新索引，不移动 HEAD。
                    cmd.arg("--end-of-options");
                    cmd.arg(b);
                    cmd.arg("--");
                    cmd.arg(path);
                }
                (None, Some(path)) => {
                    // 只给文件路径时等价于 `git reset -- <path>`。
                    cmd.arg("--");
                    cmd.arg(path);
                }
                (None, None) => {
                    // 保持原有行为：不带参数的 reset。
                }
            }
        }
        "log" => {
            cmd.arg("log");
            if let Some(n) = max_count {
                cmd.arg(format!("-n{}", n));
            } else {
                cmd.arg("-n10");
            }
            cmd.arg("--pretty=format:Commit: %h%nAuthor: %an%nDate: %ad%nSummary: %s%n");

            // 选项必须排在 `--end-of-options` 之前，否则会被当作位置参数。
            if let Some(a) = author {
                cmd.arg(format!("--author={}", a));
            }

            if let Some(s) = since {
                cmd.arg(format!("--since={}", s));
            }

            if let Some(b) = branch {
                cmd.arg("--end-of-options");
                cmd.arg(b);
            }

            if let Some(path) = file_path {
                cmd.arg("--");
                cmd.arg(path);
            }
        }
        "diff" => {
            cmd.arg("diff");
            if let Some(b) = branch {
                cmd.arg("--end-of-options");
                cmd.arg(b);
            }
            if let Some(path) = file_path {
                cmd.arg("--");
                cmd.arg(path);
            }
        }
        "status" => {
            cmd.arg("status");
            cmd.arg("-s"); // Short format
        }
        "blame" => {
            cmd.arg("blame");
            if let Some(path) = file_path {
                cmd.arg("--");
                cmd.arg(path);
            } else {
                return Err("File path is required for blame".into());
            }
        }
        "churn" => {
            // Complex command: git log --name-only --format= | sort | uniq -c | sort -nr | head -n 20
            // We implement this by running git log and processing in Rust
            cmd.arg("log");
            cmd.arg("--name-only");
            cmd.arg("--format="); // Empty format to only get file names

            if let Some(s) = since {
                cmd.arg(format!("--since={}", s));
            } else {
                // Default to last 3 months for churn analysis if not specified
                cmd.arg("--since=3.months.ago");
            }

            let output = output_with_timeout(cmd, GIT_COMMAND_TIMEOUT).await?;
            if !output.status.success() {
                let err = String::from_utf8_lossy(&output.stderr).to_string();
                return Err(format!("Git command failed: {}", err).into());
            }

            let output_str = String::from_utf8_lossy(&output.stdout);
            let mut counts: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();

            for line in output_str.lines() {
                let line = line.trim();
                if !line.is_empty() {
                    *counts.entry(line.to_string()).or_insert(0) += 1;
                }
            }

            let mut sorted: Vec<_> = counts.into_iter().collect();
            sorted.sort_by(|a, b| b.1.cmp(&a.1));

            let limit = max_count.unwrap_or(20);
            let mut result = String::from("File Modification Frequency (Churn):\n");
            for (file, count) in sorted.into_iter().take(limit) {
                result.push_str(&format!("{}: {}\n", count, file));
            }
            return Ok(result);
        }
        "related" => {
            // Find files frequently committed together with the target file
            let target_path =
                file_path.ok_or("File path is required for related files analysis")?;

            // 1. Get all commit hashes that touched this file
            let mut hash_cmd = repository_command("git", working_dir);
            hash_cmd.arg("log").arg("--format=%H");
            if let Some(s) = since {
                // 选项必须排在路径分隔符之前。
                hash_cmd.arg(format!("--since={}", s));
            }
            hash_cmd.arg("--").arg(target_path);

            let hash_output = output_with_timeout(hash_cmd, GIT_COMMAND_TIMEOUT).await?;
            if !hash_output.status.success() {
                return Err("Failed to get commit history for file".into());
            }

            let hashes = String::from_utf8_lossy(&hash_output.stdout);

            let mut counts: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();

            // 2. For each commit, list all files
            // To be efficient, we can do: git show --name-only --format= <hash1> <hash2> ...
            // But command line length limit might be an issue.
            // Better: git log --name-only --format=COMMIT_BOUNDARY <hashes> is tricky because we need to group by commit.
            // Actually, we can just run: git log --name-only --format= <path>
            // Wait, that only lists the file itself (and others in the same commit? No, it filters commits, but lists all files in those commits? No, `git log <path>` filters diffs to only that path).
            // We need: Find commits touching <path>, then list ALL files in those commits.

            // Approach:
            // git log --format=%H <path> -> list of hashes
            // then: git show --name-only --format= %H

            // Optimization: Process in chunks or just iterate if not too many.
            // Let's take latest 50 commits to avoid performance issues.

            let hash_list: Vec<&str> = hashes.lines().take(50).collect();

            if hash_list.is_empty() {
                return Ok("No history found for this file.".to_string());
            }

            // We can pass multiple hashes to `git show`
            let mut show_cmd = repository_command("git", working_dir);
            show_cmd.arg("show").arg("--name-only").arg("--format=");
            show_cmd.args(&hash_list);

            let show_output = output_with_timeout(show_cmd, GIT_COMMAND_TIMEOUT).await?;
            let show_content = String::from_utf8_lossy(&show_output.stdout);

            for line in show_content.lines() {
                let line = line.trim();
                if !line.is_empty() && line != target_path {
                    *counts.entry(line.to_string()).or_insert(0) += 1;
                }
            }

            let mut sorted: Vec<_> = counts.into_iter().collect();
            sorted.sort_by(|a, b| b.1.cmp(&a.1));

            let limit = max_count.unwrap_or(10);
            let mut result = format!("Files frequently co-changed with '{}':\n", target_path);
            if sorted.is_empty() {
                result.push_str("None found.");
            } else {
                for (file, count) in sorted.into_iter().take(limit) {
                    result.push_str(&format!("{}: {}\n", count, file));
                }
            }
            return Ok(result);
        }
        _ => return Err("Invalid command".into()),
    }

    let output = output_with_timeout(cmd, GIT_COMMAND_TIMEOUT).await?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let err = String::from_utf8_lossy(&output.stderr).to_string();
        Err(format!("Git command failed: {}", err).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试夹具用的同步 git 辅助：`repository_command` 现在返回 tokio 命令，
    /// 这里转换回 `std::process::Command` 以保留同步调用方式。
    fn git(root: &Path, args: &[&str]) -> String {
        let output = repository_command("git", root)
            .into_std()
            .args(args)
            .output()
            .expect("run fixture git command");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    async fn invoke(tool: &GitInsightTool, params: serde_json::Value) -> CoreToolResult {
        let invocation = tool
            .create_invocation(params)
            .expect("create GitInsight invocation");
        let result = invocation
            .execute(None, None)
            .await
            .expect("execute GitInsight invocation");
        assert!(
            result.error.is_none(),
            "GitInsight failed: {:?}",
            result.error
        );
        result
    }

    #[tokio::test]
    async fn relative_git_reads_and_add_use_agent_worktree_and_keep_parent_unchanged() {
        let process_cwd = std::env::current_dir().expect("read process cwd");
        let parent = tempfile::tempdir().expect("create parent repository");
        let worktree = tempfile::tempdir().expect("create worktree directory");
        git(parent.path(), &["init"]);
        std::fs::write(parent.path().join("shared.rs"), "fn original() {}\n")
            .expect("write shared fixture");
        std::fs::write(parent.path().join("co_changed.rs"), "fn companion() {}\n")
            .expect("write companion fixture");
        git(parent.path(), &["add", "shared.rs", "co_changed.rs"]);
        let hooks = parent.path().join("empty-hooks");
        std::fs::create_dir(&hooks).expect("create empty hook directory");
        let hooks_config = format!("core.hooksPath={}", hooks.display());
        git(
            parent.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                &hooks_config,
                "commit",
                "-m",
                "fixture history",
            ],
        );
        git(
            parent.path(),
            &[
                "-c",
                &hooks_config,
                "worktree",
                "add",
                "-b",
                "isolated",
                worktree.path().to_str().expect("worktree path is UTF-8"),
            ],
        );
        std::fs::write(parent.path().join("shared.rs"), "fn parent_only() {}\n")
            .expect("modify parent fixture");
        std::fs::write(worktree.path().join("shared.rs"), "fn child_only() {}\n")
            .expect("modify worktree fixture");
        let parent_status = git(parent.path(), &["status", "--porcelain"]);
        let parent_index =
            std::fs::read(parent.path().join(".git/index")).expect("read parent index");
        let tool = GitInsightTool::with_working_dir(worktree.path().to_path_buf());

        let diff = invoke(
            &tool,
            serde_json::json!({"command": "diff", "file_path": "shared.rs"}),
        )
        .await;
        let diff_data = diff.data.expect("diff data");
        let diff_text = diff_data["diff"].as_str().expect("diff text");
        assert!(diff_text.contains("child_only"), "{diff_text}");
        assert!(!diff_text.contains("parent_only"), "{diff_text}");
        let related = invoke(
            &tool,
            serde_json::json!({"command": "related", "file_path": "shared.rs"}),
        )
        .await;
        assert!(
            related.output.contains("co_changed.rs"),
            "{}",
            related.output
        );
        let churn = invoke(&tool, serde_json::json!({"command": "churn"})).await;
        assert!(churn.output.contains("shared.rs"), "{}", churn.output);
        let log = invoke(
            &tool,
            serde_json::json!({"command": "log", "file_path": "shared.rs"}),
        )
        .await;
        assert!(log.output.contains("fixture history"), "{}", log.output);
        let blame = invoke(
            &tool,
            serde_json::json!({"command": "blame", "file_path": "shared.rs"}),
        )
        .await;
        assert!(blame.output.contains("child_only"), "{}", blame.output);
        invoke(
            &tool,
            serde_json::json!({"command": "add", "file_path": "shared.rs"}),
        )
        .await;
        let status = invoke(&tool, serde_json::json!({"command": "status"})).await;
        assert_eq!(status.output, "M  shared.rs\n");
        assert!(
            git(worktree.path(), &["diff", "--cached", "--", "shared.rs"]).contains("child_only")
        );
        assert_eq!(
            git(parent.path(), &["status", "--porcelain"]),
            parent_status
        );
        assert_eq!(
            std::fs::read(parent.path().join(".git/index")).expect("read parent index"),
            parent_index
        );
        assert_eq!(
            std::fs::read_to_string(parent.path().join("shared.rs")).expect("read parent file"),
            "fn parent_only() {}\n"
        );
        assert_eq!(
            std::env::current_dir().expect("read process cwd"),
            process_cwd
        );
    }

    #[test]
    fn git_and_gh_commands_clear_repository_environment_and_bind_working_dir() {
        let worktree = tempfile::tempdir().expect("create worktree directory");
        for program in ["git", "gh"] {
            // tokio::process::Command 不暴露 get_current_dir/get_envs，转回 std 读取检查。
            let command = repository_command(program, worktree.path()).into_std();
            assert_eq!(command.get_current_dir(), Some(worktree.path()));
            for key in [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_COMMON_DIR",
                "GIT_OBJECT_DIRECTORY",
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                "GIT_PREFIX",
                "GIT_SHALLOW_FILE",
                "GIT_QUARANTINE_PATH",
            ] {
                assert!(
                    command
                        .get_envs()
                        .any(|(name, value)| name == key && value.is_none()),
                    "{program} must remove inherited {key}"
                );
            }
        }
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

    /// 隔离配置目录与日志：返回的 guard 需持有到测试结束。
    fn isolate_test_env(test_name: &str) -> (EnvGuard, EnvGuard, PathBuf) {
        let config_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!(
                "git-insight-{}-{}-{}",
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
        (config_guard, log_guard, config_dir)
    }

    /// 创建带两个提交的临时 git 仓库：`file.txt` 与 `sub dir/文件.txt`。
    fn fixture_repo_with_two_commits() -> tempfile::TempDir {
        let repo = tempfile::tempdir().expect("create fixture repository");
        git(repo.path(), &["init"]);
        git(repo.path(), &["config", "user.email", "test@example.com"]);
        git(repo.path(), &["config", "user.name", "Test"]);
        git(repo.path(), &["config", "commit.gpgsign", "false"]);
        let hooks = repo.path().join("empty-hooks");
        std::fs::create_dir(&hooks).expect("create empty hook directory");
        let hooks_path = hooks.to_str().expect("hooks path is UTF-8");
        git(repo.path(), &["config", "core.hooksPath", hooks_path]);

        std::fs::create_dir_all(repo.path().join("sub dir")).expect("create sub dir");
        std::fs::write(repo.path().join("file.txt"), "hello\n").expect("write file.txt");
        std::fs::write(repo.path().join("sub dir/文件.txt"), "你好\n").expect("write 文件.txt");
        git(repo.path(), &["add", "--", "file.txt", "sub dir/文件.txt"]);
        git(repo.path(), &["commit", "-m", "initial commit"]);

        std::fs::write(repo.path().join("file.txt"), "hello again\n").expect("modify file.txt");
        git(repo.path(), &["add", "--", "file.txt"]);
        git(repo.path(), &["commit", "-m", "second commit"]);
        repo
    }

    #[tokio::test]
    async fn log_branch_with_dash_is_rejected_and_does_not_write_output_file() {
        let (_config_guard, _log_guard, config_dir) = isolate_test_env("log-dash");
        let repo = fixture_repo_with_two_commits();
        let out_path = repo.path().join("out.txt");
        let branch_arg = format!("--output={}", out_path.display());

        let err = execute_git_command(
            repo.path(),
            "log",
            Some(1),
            None,
            Some(&branch_arg),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("dash-prefixed branch must be rejected");
        let message = err.to_string();
        assert!(message.contains("branch"), "{message}");
        assert!(message.contains('-'), "{message}");
        assert!(
            !out_path.exists(),
            "git log --output must not create the file"
        );
        let _ = std::fs::remove_dir_all(&config_dir);
    }

    #[tokio::test]
    async fn dash_prefixed_branch_is_rejected_for_all_commands() {
        let (_config_guard, _log_guard, config_dir) = isolate_test_env("dash-all");
        let repo = fixture_repo_with_two_commits();
        let head_before = git(repo.path(), &["rev-parse", "HEAD"]);
        let status_before = git(repo.path(), &["status", "--porcelain"]);

        let cases = [
            ("reset", "--hard"),
            ("reset", "--mixed"),
            ("reset", "--keep"),
            ("push", "--force"),
            ("pull", "--rebase"),
            ("checkout", "--force"),
            ("merge", "--abort"),
            ("branch", "--delete"),
            ("diff", "--output=x"),
            ("log", "--output=x"),
            ("blame", "--help"),
            ("add", "--dry-run"),
            ("commit", "--no-verify"),
            ("status", "--ignored"),
        ];
        for (command, branch) in cases {
            let result = execute_git_command(
                repo.path(),
                command,
                None,
                None,
                Some(branch),
                None,
                None,
                None,
                None,
                None,
            )
            .await;
            let err = result
                .err()
                .unwrap_or_else(|| panic!("{command} with branch '{branch}' must be rejected"));
            let message = err.to_string();
            assert!(
                message.contains("branch") && message.contains('-'),
                "{command} error must name branch and '-' restriction: {message}"
            );
        }

        assert_eq!(
            git(repo.path(), &["rev-parse", "HEAD"]),
            head_before,
            "rejected commands must not move HEAD"
        );
        assert_eq!(
            git(repo.path(), &["status", "--porcelain"]),
            status_before,
            "rejected commands must not change the worktree"
        );
        let _ = std::fs::remove_dir_all(&config_dir);
    }

    #[tokio::test]
    async fn reset_branch_must_resolve_to_a_commit() {
        let (_config_guard, _log_guard, config_dir) = isolate_test_env("reset-ref");
        let repo = fixture_repo_with_two_commits();
        let head_before = git(repo.path(), &["rev-parse", "HEAD"]).trim().to_string();

        // 非提交引用（不存在的分支）会被 rev-parse 拒绝，避免 `reset` 静默成功。
        let err = execute_git_command(
            repo.path(),
            "reset",
            None,
            None,
            Some("no-such-ref"),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("unresolvable reset branch must be rejected");
        assert!(
            err.to_string()
                .contains("reset branch must resolve to a commit"),
            "{err}"
        );
        assert_eq!(
            git(repo.path(), &["rev-parse", "HEAD"]).trim(),
            head_before,
            "rejected reset must not move HEAD"
        );

        // 正例：合法 ref 与 ref 表达式仍可用。
        for reference in ["HEAD", "HEAD~1"] {
            execute_git_command(
                repo.path(),
                "reset",
                None,
                None,
                Some(reference),
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("reset with branch '{reference}' failed: {e}"));
            // 恢复工作树到初始 HEAD，避免影响后续断言。
            git(repo.path(), &["reset", "--hard", &head_before]);
        }
        let _ = std::fs::remove_dir_all(&config_dir);
    }

    #[tokio::test]
    async fn log_accepts_head_and_head_tilde_revision() {
        let (_config_guard, _log_guard, config_dir) = isolate_test_env("log-positive");
        let repo = fixture_repo_with_two_commits();

        for branch in ["HEAD", "HEAD~1"] {
            let output = execute_git_command(
                repo.path(),
                "log",
                Some(5),
                None,
                Some(branch),
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("log with branch '{branch}' failed: {e}"));
            assert!(
                !output.is_empty(),
                "log output for '{branch}' must be non-empty"
            );
            assert!(output.contains("Commit:"), "{output}");
        }

        // author / since 的合法值仍可用（选项排在 --end-of-options 之前）。
        let output = execute_git_command(
            repo.path(),
            "log",
            Some(5),
            None,
            Some("HEAD"),
            Some("Test"),
            Some("2 weeks ago"),
            None,
            None,
            None,
        )
        .await
        .expect("log with author/since must succeed");
        assert!(output.contains("second commit"), "{output}");
        let _ = std::fs::remove_dir_all(&config_dir);
    }

    #[tokio::test]
    async fn dash_prefixed_file_path_author_since_and_message_are_rejected() {
        let (_config_guard, _log_guard, config_dir) = isolate_test_env("dash-fields");
        let repo = fixture_repo_with_two_commits();

        let err = execute_git_command(
            repo.path(),
            "log",
            Some(1),
            None,
            Some("HEAD"),
            Some("--author=evil"),
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("dash-prefixed author must be rejected");
        assert!(err.to_string().contains("author"), "{err}");

        let err = execute_git_command(
            repo.path(),
            "log",
            Some(1),
            None,
            Some("HEAD"),
            None,
            Some("--since=x"),
            None,
            None,
            None,
        )
        .await
        .expect_err("dash-prefixed since must be rejected");
        assert!(err.to_string().contains("since"), "{err}");

        let err = execute_git_command(
            repo.path(),
            "add",
            None,
            Some("--dry-run"),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("dash-prefixed file_path must be rejected");
        assert!(err.to_string().contains("file_path"), "{err}");

        let err = execute_git_command(
            repo.path(),
            "commit",
            None,
            None,
            None,
            None,
            None,
            Some("--amend"),
            None,
            None,
        )
        .await
        .expect_err("dash-prefixed message must be rejected");
        assert!(err.to_string().contains("message"), "{err}");

        let err = execute_git_command(
            repo.path(),
            "pr_create",
            None,
            None,
            Some("--base=x"),
            None,
            None,
            None,
            Some("t"),
            Some("b"),
        )
        .await
        .expect_err("dash-prefixed pr head must be rejected");
        assert!(err.to_string().contains("branch"), "{err}");

        let _ = std::fs::remove_dir_all(&config_dir);
    }

    #[tokio::test]
    async fn add_and_utf8_file_path_are_accepted() {
        let (_config_guard, _log_guard, config_dir) = isolate_test_env("utf8-path");
        let repo = fixture_repo_with_two_commits();
        std::fs::write(repo.path().join("sub dir/文件.txt"), "更新\n").expect("modify 文件.txt");

        execute_git_command(
            repo.path(),
            "add",
            None,
            Some("sub dir/文件.txt"),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("add with UTF-8 path containing spaces must succeed");

        let staged = git(repo.path(), &["diff", "--cached", "--name-only"]);
        // git 默认对非 ASCII 路径做八进制转义；用 -c core.quotepath=false 校验真实路径。
        let staged_unescaped = git(
            repo.path(),
            &[
                "-c",
                "core.quotepath=false",
                "diff",
                "--cached",
                "--name-only",
            ],
        );
        assert!(
            staged_unescaped.contains("sub dir/文件.txt"),
            "UTF-8 path must be staged, got: {staged} / {staged_unescaped}"
        );

        // 正例：log 带合法 file_path 仍能过滤。
        let log = execute_git_command(
            repo.path(),
            "log",
            Some(5),
            Some("file.txt"),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("log with file_path must succeed");
        assert!(log.contains("second commit"), "{log}");
        let _ = std::fs::remove_dir_all(&config_dir);
    }

    #[test]
    fn parameter_schema_notes_dash_restriction() {
        let schema = GitInsightTool::new().parameter_schema();
        for field in [
            "file_path",
            "branch",
            "author",
            "since",
            "message",
            "title",
            "body",
        ] {
            let description = schema["properties"][field]["description"]
                .as_str()
                .expect("field description");
            assert!(
                description.contains("Must not start with '-'"),
                "{field}: {description}"
            );
        }
    }

    /// 子进程超过超时时间必须返回错误，且错误信息含 `timed out` 与命令名。
    #[tokio::test]
    async fn output_with_timeout_returns_error_when_command_hangs() {
        let (_config_guard, _log_guard, config_dir) = isolate_test_env("timeout");
        #[cfg(unix)]
        let mut cmd = {
            let mut c = tokio::process::Command::new("sh");
            c.arg("-c").arg("sleep 2");
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", "ping -n 4 127.0.0.1 > nul"]);
            c
        };
        cmd.kill_on_drop(true);

        let err = output_with_timeout(cmd, Duration::from_millis(100))
            .await
            .expect_err("hanging command must time out");
        let message = err.to_string();
        assert!(message.contains("timed out"), "{message}");
        assert!(
            message.contains("sh") || message.contains("cmd"),
            "timeout message should name the command: {message}"
        );
        let _ = std::fs::remove_dir_all(&config_dir);
    }

    /// 正常结束的子进程在超时内应返回输出。
    #[tokio::test]
    async fn output_with_timeout_returns_output_for_fast_command() {
        let (_config_guard, _log_guard, config_dir) = isolate_test_env("timeout-ok");
        let mut cmd = tokio::process::Command::new("git");
        cmd.arg("--version");
        let output = output_with_timeout(cmd, Duration::from_secs(10))
            .await
            .expect("git --version must finish in time");
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("git version"));
        let _ = std::fs::remove_dir_all(&config_dir);
    }
}

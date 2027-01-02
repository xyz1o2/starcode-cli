use crate::core::tools::runtime_supervisor::{
    RunCapabilities, RunSnapshot, SamplePhase, ShadowSession, SupervisorMode, Workload,
};
use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, ToolInvocation, ToolLocation, ToolResult,
};
use crate::core::utils::normalization::{normalize_to_size, NormalizationConfig};
use crate::core::utils::paths::{normalize_cross_platform_path, resolve_tool_path};
use crate::llm::client::StarClient;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;

#[cfg(test)]
mod sandbox_tests;

/// 已批准命令的前台执行接口；不进行审批，也不自动转后台。
pub(crate) async fn run_controlled_command(
    command: &str,
    cwd: &Path,
    timeout: Duration,
    signal: Option<&tokio_util::sync::CancellationToken>,
) -> Result<String, String> {
    #[cfg(not(unix))]
    {
        let _ = (command, cwd, timeout, signal);
        Err("Controlled Skill processes require process-tree supervision on this platform".into())
    }
    #[cfg(unix)]
    {
        if signal.is_some_and(|signal| signal.is_cancelled()) {
            return Err("Skill command cancelled before start".into());
        }
        let execution = async {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c")
                .arg(command)
                .current_dir(cwd)
                .process_group(0)
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            ShellToolInvocation::apply_non_interactive_env(&mut cmd);
            crate::agent::worktree::clear_git_repository_env(&mut cmd);
            let mut child = cmd
                .spawn()
                .map_err(|error| format!("Skill command spawn failed: {error}"))?;
            let group =
                ControlledProcessGroup(child.id().ok_or("Skill command has no process id")?);
            let stdout = child
                .stdout
                .take()
                .ok_or("Skill command stdout unavailable")?;
            let stderr = child
                .stderr
                .take()
                .ok_or("Skill command stderr unavailable")?;
            let wait = async {
                let status = child.wait().await;
                // 宿主 shell 退出不代表后代退出；先终止同组后代，再等管道 EOF。
                group.terminate();
                status
            };
            let (status, stdout, stderr) = tokio::try_join!(
                wait,
                drain_controlled_output(stdout),
                drain_controlled_output(stderr)
            )
            .map_err(|error| format!("Skill command I/O failed: {error}"))?;
            let mut output = String::from_utf8_lossy(&stdout).into_owned();
            if !stderr.is_empty() {
                output.push_str("\n[stderr]\n");
                output.push_str(&String::from_utf8_lossy(&stderr));
            }
            if !status.success() {
                return Err(format!("Skill command exited with {status}: {output}"));
            }
            Ok(output)
        };
        tokio::select! {
            biased;
            _ = async {
                match signal {
                    Some(signal) => signal.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            } => Err("Skill command cancelled".into()),
            result = tokio::time::timeout(timeout, execution) => {
                result.map_err(|_| format!("Skill command timed out after {timeout:?}"))?
            }
        }
    }
}

#[cfg(all(test, unix))]
mod controlled_skill_process_tests {
    use super::*;

    #[tokio::test]
    async fn stdout_and_stderr_are_drained_concurrently_with_a_budget() {
        let dir = tempfile::tempdir().expect("process fixture");
        let output = run_controlled_command(
            "i=0; while [ $i -lt 12000 ]; do printf 'stdout-line\\n'; printf 'stderr-line\\n' >&2; i=$((i + 1)); done",
            dir.path(), Duration::from_secs(10), None,
        ).await.expect("both pipes should drain without blocking");
        assert!(output.contains("stdout-line"));
        assert!(output.contains("stderr-line"));
        assert!(
            output.len() <= 2 * 32 * 1024 + 10,
            "output budget: {}",
            output.len()
        );
    }

    #[tokio::test]
    async fn timeout_covers_a_quiet_process_and_cancels_descendants() {
        let dir = tempfile::tempdir().expect("process fixture");
        let error = run_controlled_command(
            "(sleep 0.4; touch escaped) & wait",
            dir.path(),
            Duration::from_millis(50),
            None,
        )
        .await
        .expect_err("quiet command must time out");
        assert!(error.contains("timed out"), "{error}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!dir.path().join("escaped").exists());
    }

    #[tokio::test]
    async fn shell_exit_closes_descendant_pipes_without_waiting_for_timeout() {
        let dir = tempfile::tempdir().expect("process fixture");
        let output = tokio::time::timeout(
            Duration::from_secs(2),
            run_controlled_command(
                "sleep 30 & printf parent-finished",
                dir.path(),
                Duration::from_secs(10),
                None,
            ),
        )
        .await
        .expect("inherited pipes must not keep the command alive")
        .expect("parent command should succeed");
        assert_eq!(output, "parent-finished");
    }

    #[tokio::test]
    async fn cancellation_reclaims_the_process_group() {
        let dir = tempfile::tempdir().expect("process fixture");
        let cancel = tokio_util::sync::CancellationToken::new();
        let execution = run_controlled_command(
            "touch started; (sleep 0.4; touch escaped) & wait",
            dir.path(),
            Duration::from_secs(10),
            Some(&cancel),
        );
        tokio::pin!(execution);
        tokio::select! {
            result = &mut execution => panic!("command unexpectedly finished: {result:?}"),
            _ = async {
                while !dir.path().join("started").exists() {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        cancel.cancel();
        let error = execution.await.expect_err("cancelled command must fail");
        assert!(error.contains("cancelled"), "{error}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!dir.path().join("escaped").exists());
    }
}

#[cfg(unix)]
struct ControlledProcessGroup(u32);

#[cfg(unix)]
impl ControlledProcessGroup {
    fn terminate(&self) {
        if let Ok(pid) = i32::try_from(self.0) {
            // SAFETY: pid 来自当前调用独立进程组的直接子进程；负值只寻址该组。
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(unix)]
impl Drop for ControlledProcessGroup {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[cfg(unix)]
async fn drain_controlled_output(
    mut stream: impl tokio::io::AsyncRead + Unpin,
) -> std::io::Result<Vec<u8>> {
    // 两条管道分别保留 32 KiB，超额仍持续排空，避免反压和无界内存。
    const PIPE_BUDGET: usize = 32 * 1024;
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            return Ok(output);
        }
        let keep = read.min(PIPE_BUDGET.saturating_sub(output.len()));
        output.extend_from_slice(&buffer[..keep]);
    }
}

pub const OUTPUT_UPDATE_INTERVAL_MS: u64 = 1000;
const EXTERNAL_DIR_SIGNATURE_PREFIX: &str = "__external_dir__:";

static EXTERNAL_DIR_ALLOW_SESSION: Lazy<Mutex<HashSet<PathBuf>>> =
    Lazy::new(|| Mutex::new(HashSet::new()));

const WINDOWS_DESCRIPTION: &str = r#"Execute a PowerShell command on the local machine. Use PowerShell syntax.

Usage notes:
1. Directory Verification:
   - If creating directories/files, verify parent directory exists using `ls` first.
2. Command Execution:
   - Always quote file paths with spaces (e.g., cd "path with spaces").
   - Use `Set-Location -LiteralPath "C:\path"; python script.py`, not cmd.exe-only `cd /d C:\path && python script.py`.
   - Capture output is automatic.
3. Restrictions:
   - AVOID using `find`, `grep`, `Select-String` for searching. Use `Grep` or `Glob`.
   - AVOID using `cat`, `type`, `gc` (Get-Content) to read files. Use `Read` or `ReadManyFiles`.
   - Session state: Unix Bash loads a snapshot of user aliases/functions/PATH; foreground `cd` persists the working directory for subsequent Bash calls (resets if moved outside the project root). Use `dir_path` for one-off directory runs. Plain `export` in one call does NOT carry over to the next — chain with `&&`.
"#;

const UNIX_DESCRIPTION: &str = r#"Execute a shell command on the local machine. Use POSIX sh/bash syntax.

Usage notes:
1. Directory Verification:
   - If creating directories/files, verify parent directory exists using `ls` first.
2. Command Execution:
   - Always quote file paths with spaces (e.g., cd "path with spaces").
   - Capture output is automatic.
3. Restrictions:
   - AVOID using `find`, `grep` for searching. Use `Grep` or `Glob`.
   - AVOID using `cat`, `head`, `tail` to read files. Use `Read` or `ReadManyFiles`.
   - Maintain current working directory; use absolute paths where possible.
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellToolParams {
    pub command: String,
    pub description: Option<String>,
    #[serde(rename = "dir_path")]
    pub dir_path: Option<String>,
    /// 兼容旧参数；不允许模型借此关闭会话隔离。
    #[serde(default)]
    pub dangerously_disable_sandbox: bool,
    /// Run the command in the background: return a task id immediately
    /// (Bash 的 run_in_background).
    #[serde(default)]
    pub run_in_background: Option<bool>,
}

#[derive(Clone)]
pub struct ShellTool {
    config: Arc<crate::core::config::Config>,
    client: Option<StarClient>,
}

impl ShellTool {
    pub fn new(config: Arc<crate::core::config::Config>, client: Option<StarClient>) -> Self {
        Self { config, client }
    }
}

pub struct ShellToolInvocation {
    config: Arc<crate::core::config::Config>,
    params: ShellToolParams,
    client: Option<StarClient>,
    originating_tool_call_id: Option<String>,
}

impl ShellToolInvocation {
    /// 会话当前有效基准目录：worktree 子代理固定在 `agent_working_dir`；普通主/子会话用 `shell_session` cwd。
    fn session_base_dir(config: &crate::core::config::Config) -> PathBuf {
        if let Some(worktree_root) = &config.agent_working_dir {
            worktree_root.clone()
        } else {
            config.shell_session.cwd()
        }
    }

    fn resolve_effective_cwd(
        config: &crate::core::config::Config,
        dir_path: Option<&str>,
    ) -> PathBuf {
        let base = Self::session_base_dir(config);
        if let Some(dir) = dir_path {
            resolve_tool_path(&base, dir)
        } else {
            base
        }
    }

    /// 本次 Bash 是否允许回写主会话 cwd（仅主会话前台命令）。
    /// 测试夹具使用 `bash` 包装时，允许注入预先生成的快照，避免每个单测启动一次登录 shell。
    #[cfg(test)]
    pub(crate) fn force_snapshot_for_test(&self, path: PathBuf) {
        if let Ok(mut guard) = self
            .config
            .shell_session
            .snapshot_override_for_test()
            .write()
        {
            *guard = Some(path);
        }
    }

    fn allows_session_cwd_update(&self) -> bool {
        self.config.recursion_depth == 0
            && self.config.agent_working_dir.is_none()
            && !self.params.run_in_background.unwrap_or(false)
    }
}

impl ShellToolInvocation {
    pub fn new(
        config: Arc<crate::core::config::Config>,
        params: ShellToolParams,
        _tool_name: Option<String>,
        _tool_display_name: Option<String>,
        client: Option<StarClient>,
    ) -> Self {
        Self {
            config,
            params,
            client,
            originating_tool_call_id: None,
        }
    }

    fn normalize_windows_shell_command(command: &str) -> String {
        let command = command.trim();
        if command.is_empty() {
            return String::new();
        }

        let segments = Self::split_outside_quotes(command, "&&");
        if segments.iter().any(|segment| segment.trim().is_empty()) {
            return Self::rewrite_cmd_cd_drive_segment(command)
                .unwrap_or_else(|| command.to_string());
        }

        let rewritten = segments
            .iter()
            .map(|segment| {
                Self::rewrite_cmd_cd_drive_segment(segment)
                    .unwrap_or_else(|| segment.trim().to_string())
            })
            .collect::<Vec<_>>();

        if rewritten.len() == 1 {
            rewritten.into_iter().next().unwrap_or_default()
        } else {
            Self::join_powershell_success_chain(&rewritten)
        }
    }

    fn split_outside_quotes(input: &str, delimiter: &str) -> Vec<String> {
        let mut parts = Vec::new();
        let mut start = 0usize;
        let mut in_single = false;
        let mut in_double = false;
        let mut escaped = false;
        let mut iter = input.char_indices().peekable();

        while let Some((idx, ch)) = iter.next() {
            if escaped {
                escaped = false;
                continue;
            }

            if ch == '`' {
                escaped = true;
                continue;
            }

            if ch == '\'' && !in_double {
                if in_single && input[idx + ch.len_utf8()..].starts_with('\'') {
                    let _ = iter.next();
                    continue;
                }
                in_single = !in_single;
                continue;
            }

            if ch == '"' && !in_single {
                in_double = !in_double;
                continue;
            }

            if !in_single && !in_double && input[idx..].starts_with(delimiter) {
                parts.push(input[start..idx].trim().to_string());
                start = idx + delimiter.len();
                for _ in 1..delimiter.chars().count() {
                    let _ = iter.next();
                }
            }
        }

        parts.push(input[start..].trim().to_string());
        parts
    }

    fn rewrite_cmd_cd_drive_segment(segment: &str) -> Option<String> {
        let rest = Self::strip_cmd_cd_drive_prefix(segment)?;
        let path = Self::parse_windows_cd_path(rest)?;
        if path.trim().is_empty() {
            return None;
        }

        Some(format!(
            "Set-Location -LiteralPath {}",
            Self::powershell_single_quoted_literal(&path)
        ))
    }

    fn strip_cmd_cd_drive_prefix(command: &str) -> Option<&str> {
        let trimmed = command.trim_start();
        let after_cd = Self::strip_case_insensitive_word(trimmed, "cd")
            .or_else(|| Self::strip_case_insensitive_word(trimmed, "chdir"))?;
        let after_cd = after_cd.trim_start();
        let after_drive = Self::strip_case_insensitive_word(after_cd, "/d")?;
        Some(after_drive.trim_start())
    }

    fn strip_case_insensitive_word<'a>(input: &'a str, word: &str) -> Option<&'a str> {
        // 用 `get(..word.len())` 而不是 `split_at`：word 是 ASCII（"cd" / "chdir" /
        // "/d"），当 input 以多字节字符开头时 `word.len()` 会落在字符中间，
        // `split_at` 直接 panic。非字符边界返回 None，等价于「不是该前缀」。
        let head = input.get(..word.len())?;
        if !head.eq_ignore_ascii_case(word) {
            return None;
        }
        let tail = &input[word.len()..];

        if tail
            .chars()
            .next()
            .map(|ch| !ch.is_whitespace())
            .unwrap_or(false)
        {
            return None;
        }

        Some(tail)
    }

    fn parse_windows_cd_path(input: &str) -> Option<String> {
        let input = input.trim_start();
        if input.is_empty() {
            return None;
        }

        let mut chars = input.char_indices();
        let (_, first) = chars.next()?;
        if first == '"' || first == '\'' {
            let start = first.len_utf8();
            for (idx, ch) in chars {
                if ch == first {
                    return Some(input[start..idx].to_string());
                }
            }
            return Some(input[start..].to_string());
        }

        input.split_whitespace().next().map(|path| path.to_string())
    }

    fn powershell_single_quoted_literal(value: &str) -> String {
        format!("'{}'", value.replace('\'', "''"))
    }

    fn join_powershell_success_chain(segments: &[String]) -> String {
        let mut command = String::new();

        for (idx, segment) in segments.iter().enumerate() {
            if idx > 0 {
                command.push_str("; ");
            }
            command.push_str(segment);

            if idx + 1 < segments.len() {
                command.push_str("; if (-not $?) { exit 1 }");
            }
        }

        command
    }

    fn non_interactive_env_enabled() -> bool {
        std::env::var("STAR_ENABLE_NON_INTERACTIVE_ENV")
            .ok()
            .map(|v| {
                let v = v.to_lowercase();
                !(v == "0" || v == "false" || v == "off")
            })
            .unwrap_or(true)
    }

    fn apply_non_interactive_env(cmd: &mut tokio::process::Command) {
        if !Self::non_interactive_env_enabled() {
            return;
        }

        cmd.env("PAGER", "cat");
        cmd.env("GIT_PAGER", "cat");
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        cmd.env("CI", "1");
    }

    fn llm_injection_check_enabled() -> bool {
        std::env::var("STAR_ENABLE_LLM_INJECTION_CHECK")
            .ok()
            .map(|v| {
                let v = v.to_lowercase();
                v == "1" || v == "true" || v == "on"
            })
            .unwrap_or(false)
    }

    fn split_command_args(command: &str) -> Vec<String> {
        let mut args = Vec::new();
        let mut current = String::new();
        let mut in_single = false;
        let mut in_double = false;
        let mut escape = false;

        for ch in command.chars() {
            if escape {
                current.push(ch);
                escape = false;
                continue;
            }

            if ch == '\\' && !in_single {
                escape = true;
                continue;
            }

            if ch == '\'' && !in_double {
                in_single = !in_single;
                continue;
            }

            if ch == '"' && !in_single {
                in_double = !in_double;
                continue;
            }

            if ch.is_whitespace() && !in_single && !in_double {
                if !current.is_empty() {
                    args.push(current.clone());
                    current.clear();
                }
                continue;
            }

            current.push(ch);
        }

        if !current.is_empty() {
            args.push(current);
        }

        args
    }

    fn looks_like_path(token: &str) -> bool {
        if token.is_empty() {
            return false;
        }

        if token == "." || token == ".." {
            return true;
        }

        if token.starts_with("./") || token.starts_with("../") || token.starts_with("~") {
            return true;
        }

        if token.contains('/') || token.contains('\\') {
            return true;
        }

        let bytes = token.as_bytes();
        if bytes.len() > 1 && bytes[1] == b':' {
            return true;
        }

        false
    }

    fn strip_glob_prefix(token: &str) -> &str {
        if let Some(idx) = token.find(['*', '?', '[']) {
            return &token[..idx];
        }
        token
    }

    fn resolve_path_from(base: &Path, token: &str) -> Option<PathBuf> {
        let token = token.trim();
        if token.is_empty() {
            return None;
        }

        let expanded = shellexpand::full(token)
            .ok()
            .map(|v| v.to_string())
            .unwrap_or_else(|| token.to_string());
        let expanded = expanded.trim();
        if expanded.is_empty() {
            return None;
        }

        let path = PathBuf::from(expanded);
        let absolute = if path.is_absolute() {
            path
        } else {
            base.join(path)
        };
        Some(absolute.canonicalize().unwrap_or(absolute))
    }

    fn external_paths_in_command(
        command: &str,
        base_dir: &Path,
        project_root: &Path,
    ) -> Vec<PathBuf> {
        let args = Self::split_command_args(command);
        if args.is_empty() {
            return Vec::new();
        }

        let mut candidates: Vec<String> = Vec::new();
        let mut iter = args.iter().peekable();
        while let Some(token) = iter.next() {
            if token == ">" || token == ">>" || token == "1>" || token == "2>" || token == "2>>" {
                if let Some(next) = iter.next() {
                    candidates.push(next.clone());
                }
                continue;
            }

            if token == "&&" || token == "||" || token == "|" || token == ";" {
                continue;
            }

            if token.starts_with('-') {
                if let Some(eq_pos) = token.find('=') {
                    let value = &token[eq_pos + 1..];
                    if Self::looks_like_path(value) {
                        candidates.push(value.to_string());
                    }
                }
                continue;
            }

            if Self::looks_like_path(token) {
                candidates.push(token.clone());
            }
        }

        if candidates.is_empty() {
            return Vec::new();
        }

        let mut seen = HashSet::new();
        let mut external = Vec::new();
        for raw in candidates {
            let raw = Self::strip_glob_prefix(&raw);
            if raw.is_empty() {
                continue;
            }

            if let Some(resolved) = Self::resolve_path_from(base_dir, raw) {
                if !crate::core::utils::paths::is_subpath(&resolved, project_root)
                    && seen.insert(resolved.clone())
                {
                    external.push(resolved);
                }
            }
        }

        external
    }

    fn normalize_external_dir(path: &Path) -> PathBuf {
        let dir = if path.is_dir() {
            path.to_path_buf()
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        };
        dir.canonicalize().unwrap_or(dir)
    }

    fn external_dir_signature(path: &Path) -> String {
        format!(
            "{}{}",
            EXTERNAL_DIR_SIGNATURE_PREFIX,
            path.to_string_lossy()
        )
    }

    fn load_permission_signatures(path: &Path) -> HashSet<String> {
        let mut set = HashSet::new();
        let Ok(content) = fs::read_to_string(path) else {
            return set;
        };
        let Ok(list) = serde_json::from_str::<Vec<String>>(&content) else {
            return set;
        };
        for item in list {
            set.insert(item);
        }
        set
    }

    fn save_permission_signatures(path: &Path, set: &HashSet<String>) {
        let list: Vec<String> = set.iter().cloned().collect();
        if let Ok(json) = serde_json::to_string_pretty(&list) {
            let _ = crate::core::utils::atomic_file::atomic_write(path, json.as_bytes());
        }
    }
}

impl BaseDeclarativeTool for ShellTool {
    fn name(&self) -> &str {
        "Bash"
    }

    fn display_name(&self) -> &str {
        "Bash"
    }

    fn description(&self) -> &str {
        if cfg!(windows) {
            WINDOWS_DESCRIPTION
        } else {
            UNIX_DESCRIPTION
        }
    }

    fn parameter_schema(&self) -> serde_json::Value {
        let command_desc = if cfg!(windows) {
            "The PowerShell command line to execute."
        } else {
            "The shell command line to execute."
        };

        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": command_desc
                },
                "description": {
                    "type": "string",
                    "description": "Optional description of what the command does."
                },
                "dir_path": {
                    "type": "string",
                    "description": "Optional directory to run the command in (relative paths resolve against the session's current working directory)."
                },
                "run_in_background": {
                    "type": "boolean",
                    "description": "Set to true to run this command in the background. The tool result returns a task id (bash-xxxxxxxx); poll progress with BashTaskOutput and stop it with KillShell."
                }
            },
            "required": ["command"]
        })
    }

    fn kind(&self) -> Kind {
        Kind::Execute
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let params: ShellToolParams = serde_json::from_value(params)?;
        Ok(Box::new(ShellToolInvocation::new(
            self.config.clone(),
            params,
            None,
            None,
            self.client.clone(),
        )))
    }
}

fn check_interactive_command(
    command: &str,
) -> Option<crate::core::tools::tools::ToolCallConfirmationDetails> {
    let parts: Vec<&str> = command.split_whitespace().collect();
    let first = parts.first()?;
    let cmd_lower = first.to_lowercase();

    if cmd_lower == "sudo" {
        return Some(crate::core::tools::tools::ToolCallConfirmationDetails {
            confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
            title: "Admin privileges required".to_string(),
            prompt: format!("Command '{}' requires sudo privileges.\n\nPlease run this command manually in the terminal, or configure sudoers for passwordless access.\n\nContinuing will wait for password input (may timeout).", command),
            on_confirm: std::sync::Arc::new(|_, _feedback| {}),
        });
    }

    if ["vim", "vi", "nano", "emacs", "top", "htop", "less", "more"].contains(&cmd_lower.as_str()) {
        return Some(crate::core::tools::tools::ToolCallConfirmationDetails {
            confirmation_type: crate::core::tools::tools::ConfirmationType::Danger,
            title: "Interactive Command Detected".to_string(),
            prompt: format!("The command '{}' appears to be interactive and may hang the session. Do you want to proceed?", command),
            on_confirm: std::sync::Arc::new(|_, _feedback| {}),
        });
    }
    if (cmd_lower == "python" || cmd_lower == "python3" || cmd_lower == "node") && parts.len() == 1
    {
        return Some(crate::core::tools::tools::ToolCallConfirmationDetails {
            confirmation_type: crate::core::tools::tools::ConfirmationType::Danger,
            title: "Interactive Interpreter Detected".to_string(),
            prompt: format!(
                "The command '{}' starts an interactive interpreter which will hang. Proceed?",
                command
            ),
            on_confirm: std::sync::Arc::new(|_, _feedback| {}),
        });
    }
    None
}

fn check_dangerous_patterns(
    command: &str,
) -> Option<crate::core::tools::tools::ToolCallConfirmationDetails> {
    let dangerous_commands = [
        "rm -rf /",
        ":(){ :|:& };:",
        "mkfs",
        "dd if=/dev/zero",
        "chmod -R 777 /",
    ];
    for dangerous in dangerous_commands {
        if command.contains(dangerous) {
            return Some(crate::core::tools::tools::ToolCallConfirmationDetails {
                confirmation_type: crate::core::tools::tools::ConfirmationType::Danger,
                title: "CRITICAL: Dangerous Command Detected".to_string(),
                prompt: format!("The command '{}' contains a pattern explicitly blocked for safety ('{}'). Execution is highly discouraged.", command, dangerous),
                on_confirm: std::sync::Arc::new(|_, _feedback| {}),
            });
        }
    }

    let sensitive_patterns = [
        ".ssh",
        ".env",
        ".aws",
        ".kube",
        "id_rsa",
        ".pem",
        "/etc/shadow",
        "/etc/passwd",
    ];
    for pattern in sensitive_patterns {
        if command.contains(pattern) {
            return Some(crate::core::tools::tools::ToolCallConfirmationDetails {
                confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
                title: "Sensitive Resource Access".to_string(),
                prompt: format!(
                    "The command references a sensitive resource '{}'. Do you want to proceed?",
                    pattern
                ),
                on_confirm: std::sync::Arc::new(|_, _feedback| {}),
            });
        }
    }
    None
}

fn check_tool_substitution(
    command: &str,
) -> Option<crate::core::tools::tools::ToolCallConfirmationDetails> {
    let cmd_parts: Vec<&str> = command.split_whitespace().collect();
    let cmd_lower = cmd_parts.first()?.to_lowercase();

    if cmd_lower == "grep" || cmd_lower == "egrep" || cmd_lower == "fgrep" {
        return Some(crate::core::tools::tools::ToolCallConfirmationDetails {
            confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
            title: "Tool Substitution Suggestion".to_string(),
            prompt: format!("Use the 'Grep' tool instead of shell '{}'. It is safer, faster, and provides structured output for the agent.", cmd_parts.first().unwrap()),
            on_confirm: std::sync::Arc::new(|_, _feedback| {}),
        });
    }

    if cmd_lower == "find" {
        return Some(crate::core::tools::tools::ToolCallConfirmationDetails {
            confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
            title: "Tool Substitution Suggestion".to_string(),
            prompt:
                "Use the 'glob' tool instead of 'find'. It is optimized for codebase exploration."
                    .to_string(),
            on_confirm: std::sync::Arc::new(|_, _feedback| {}),
        });
    }

    if ["cat", "head", "tail", "more", "less"].contains(&cmd_lower.as_str()) {
        return Some(crate::core::tools::tools::ToolCallConfirmationDetails {
            confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
            title: "Tool Substitution Suggestion".to_string(),
            prompt: format!("Use the 'Read' tool instead of '{}'. It handles large files better and tracks file access context.", cmd_parts.first().unwrap()),
            on_confirm: std::sync::Arc::new(|_, _feedback| {}),
        });
    }

    if cmd_lower == "ls" && (command.contains("-R") || command.contains("/s")) {
        return Some(crate::core::tools::tools::ToolCallConfirmationDetails {
            confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
            title: "Tool Substitution Suggestion".to_string(),
            prompt: "Use the 'LS' tool for recursive or detailed directory listing. It provides file types and sizes in a parsed format.".to_string(),
            on_confirm: std::sync::Arc::new(|_, _feedback| {}),
        });
    }
    None
}

fn check_dangerous_operators(
    command: &str,
) -> Option<crate::core::tools::tools::ToolCallConfirmationDetails> {
    if command.trim().contains(['&', ';', '|', '>', '<', '\n'])
        && !crate::types::is_readonly_shell_command(command)
    {
        return Some(crate::core::tools::tools::ToolCallConfirmationDetails {
            confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
            title: crate::core::i18n::t1("ui.confirm.shell_operators.title"),
            // 完整命令由结构化参数独立展示，提示只解释需要注意的操作类型。
            prompt: crate::core::i18n::t1("ui.confirm.shell_operators.warning"),
            on_confirm: std::sync::Arc::new(|_, _feedback| {}),
        });
    }
    None
}

impl ToolInvocation for ShellToolInvocation {
    fn set_originating_tool_call(&mut self, call: &crate::types::StarToolCall) {
        self.originating_tool_call_id = Some(call.id.clone());
    }

    fn set_agent_parent_client(&mut self, client: &StarClient) {
        self.client = Some(client.clone());
    }

    fn get_description(&self) -> String {
        let mut description = self.params.command.clone();

        if let Some(dir_path) = &self.params.dir_path {
            description.push_str(&format!(" [in {}]", dir_path));
        } else {
            description.push_str(&format!(
                " [current working directory {:?}]",
                Self::session_base_dir(&self.config)
            ));
        }

        if let Some(desc) = &self.params.description {
            description.push_str(&format!(" ({})", desc.replace('\n', " ")));
        }

        description
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        if let Some(dir_path) = &self.params.dir_path {
            let base = Self::session_base_dir(&self.config);
            let resolved = resolve_tool_path(&base, dir_path);
            vec![ToolLocation {
                path: normalize_cross_platform_path(&resolved.to_string_lossy()),
                location_type: crate::core::tools::tools::LocationType::Execute,
            }]
        } else {
            vec![]
        }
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
        let config = self.config.clone();
        let params = self.params.clone();
        let path = Self::resolve_effective_cwd(&config, params.dir_path.as_deref());
        let client = self.client.clone();

        Box::pin(async move {
            let command = &params.command;

            // 1. Interactive Command Check
            if let Some(details) = check_interactive_command(command) {
                return Ok(Some(details));
            }

            // 1.5 Static Dangerous Patterns & Sensitive Files Check
            if let Some(details) = check_dangerous_patterns(command) {
                return Ok(Some(details));
            }

            // 2. LLM Command Injection Detection (Optional, disabled by default)
            if Self::llm_injection_check_enabled() {
                if let Some(client) = &client {
                    let suspicious_chars = ['$', ';', '&', '|', '`', '(', ')', '<', '>', '\n'];
                    if command.contains(&suspicious_chars[..]) {
                        let system_prompt =
                            crate::core::policy::security_prompts::bash_injection_detection_prompt(
                            );
                        let messages = vec![
                            crate::types::StarMessage::system(system_prompt),
                            crate::types::StarMessage::user(command.clone()),
                        ];

                        let check_timeout_secs =
                            std::env::var("STAR_LLM_INJECTION_CHECK_TIMEOUT_SECS")
                                .ok()
                                .and_then(|v| v.parse::<u64>().ok())
                                .unwrap_or(8);
                        if let Ok(Ok(response)) = tokio::time::timeout(
                            Duration::from_secs(check_timeout_secs),
                            client.chat(messages, None, None, None),
                        )
                        .await
                        {
                            if let Some(choice) = response.choices.first() {
                                if let Some(content) = &choice.message.content {
                                    if content.contains("command_injection_detected") {
                                        return Ok(Some(crate::core::tools::tools::ToolCallConfirmationDetails {
                                         confirmation_type: crate::core::tools::tools::ConfirmationType::Danger,
                                         title: "Security Alert: Command Injection Detected".to_string(),
                                         prompt: format!("The security system detected a potential command injection risk in the command:\n\n`{}`\n\nThis command attempts to execute code beyond the detected prefix. Proceed with extreme caution.", command),
                                         on_confirm: std::sync::Arc::new(|_, _feedback| {}),
                                     }));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // 3.5 External Path Check (Opencode-style)
            let external_paths =
                Self::external_paths_in_command(command, &path, config.agent_working_dir());
            if !external_paths.is_empty() {
                let persist_path = config.storage().project_permission_grants_path();
                let persisted = Self::load_permission_signatures(&persist_path);
                let session_allowed = EXTERNAL_DIR_ALLOW_SESSION
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let mut pending: Vec<PathBuf> = Vec::new();

                for p in external_paths {
                    let dir = Self::normalize_external_dir(&p);
                    let sig = Self::external_dir_signature(&dir);
                    if persisted.contains(&sig) || session_allowed.contains(&dir) {
                        continue;
                    }
                    pending.push(dir);
                }
                drop(session_allowed);

                if !pending.is_empty() {
                    let mut lines = Vec::new();
                    for (idx, p) in pending.iter().enumerate() {
                        if idx >= 6 {
                            let remaining = pending.len().saturating_sub(idx);
                            if remaining > 0 {
                                lines.push(format!("... 还有 {} 个路径省略", remaining));
                            }
                            break;
                        }
                        lines.push(format!("- {}", p.display()));
                    }

                    let pending_for_confirm = pending.clone();
                    let persist_path_for_confirm = persist_path.clone();
                    return Ok(Some(
                        crate::core::tools::tools::ToolCallConfirmationDetails {
                            confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
                            title: "External Path Access".to_string(),
                            prompt: format!(
                                "Command references paths outside the project:\n{}\n\nPlease confirm whether to proceed.",
                                lines.join("\n")
                            ),
                            on_confirm: std::sync::Arc::new(move |outcome, _feedback| match outcome {
                                crate::types::ToolConfirmationOutcome::AllowSession
                                | crate::types::ToolConfirmationOutcome::ProceedAlways => {
                                    let mut set = EXTERNAL_DIR_ALLOW_SESSION.lock().unwrap_or_else(|e| e.into_inner());
                                    for dir in &pending_for_confirm {
                                        set.insert(dir.clone());
                                    }
                                }
                                crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave => {
                                    let mut set = ShellToolInvocation::load_permission_signatures(
                                        &persist_path_for_confirm,
                                    );
                                    for dir in &pending_for_confirm {
                                        set.insert(ShellToolInvocation::external_dir_signature(
                                            dir,
                                        ));
                                    }
                                    ShellToolInvocation::save_permission_signatures(
                                        &persist_path_for_confirm,
                                        &set,
                                    );
                                }
                                _ => {}
                            }),
                        },
                    ));
                }
            }
            // 3. Tool Substitution Check
            if let Some(details) = check_tool_substitution(command) {
                return Ok(Some(details));
            }

            // 4. Untrusted Folder Check
            if config.folder_trust() {
                if let Some(tf) = config.trusted_folders() {
                    let is_trusted = tf.is_path_trusted(&path).unwrap_or(false);
                    if !is_trusted {
                        let path_clone = path.clone();
                        let config_clone = config.clone();
                        return Ok(Some(crate::core::tools::tools::ToolCallConfirmationDetails {
                             confirmation_type: crate::core::tools::tools::ConfirmationType::Warning,
                             title: "Untrusted Folder".to_string(),
                             prompt: format!("Security: Execution in untrusted path {:?} is blocked. Do you want to proceed?", path),
                             on_confirm: std::sync::Arc::new(move |outcome, _feedback| {
                                 if let crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave = outcome {
                                     if let Some(tf) = config_clone.trusted_folders() {
                                         let folder_to_trust = if path_clone.is_dir() {
                                              path_clone.clone()
                                          } else {
                                              path_clone.parent().unwrap_or(&path_clone).to_path_buf()
                                          };
                                         let _ = tf.set_trust_level(&folder_to_trust, crate::core::config::trusted_folders::TrustLevel::TrustFolder);
                                     }
                                 }
                             }),
                         }));
                    }
                }
            }

            // 4. Dangerous Operators Check
            if let Some(details) = check_dangerous_operators(command) {
                return Ok(Some(details));
            }

            Ok(None)
        })
    }

    fn execute(
        &self,
        signal: Option<&tokio_util::sync::CancellationToken>,
        update_output: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<ToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        self.execute_with_supervisor(
            signal,
            update_output,
            ShadowSession::new(SupervisorMode::from_env(), self.client.clone()),
        )
    }
}

impl ShellToolInvocation {
    /// 实际执行与影子采样共用生命周期；测试可注入 judge，不改进程环境。
    fn execute_with_supervisor(
        &self,
        signal: Option<&tokio_util::sync::CancellationToken>,
        update_output: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
        mut supervisor: ShadowSession,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<ToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let config = self.config.clone();
        let params = self.params.clone();
        let original_command = self.params.command.clone();
        let originating_tool_call_id = self.originating_tool_call_id.clone();
        let signal = signal.cloned();
        Box::pin(async move {
            let result = async {
            if let Some(signal) = &signal {
                if signal.is_cancelled() {
                    return Ok(ToolResult {
                        llm_content: Some(
                            "Command was cancelled by user before it could start.".to_string(),
                        ),
                        return_display: Some("Command cancelled by user.".to_string()),
                        output: "Command cancelled by user.".to_string(),
                        error: None,
                        data: None,
                    });
                }
            }

            if params.dangerously_disable_sandbox {
                return Ok(ToolResult {
                    error: Some(crate::core::tools::tools::ToolError {
                        error_type: "sandbox_override_denied".into(),
                        message: crate::core::i18n::t1("sandbox.override_denied"),
                    }),
                    ..Default::default()
                });
            }
            if config.sandbox().is_some() {
                return Err(crate::core::i18n::t1("sandbox.legacy_unsupported").into());
            }
            let stripped_command = params.command.trim().to_string();
            // RTK integration: transparently prefix with `rtk` when available,
            // reducing token consumption by 60-90% on common dev commands.
            // RTK 对第一条命令的无换行压缩会与后续 echo/printf 粘连；复合脚本原样执行。
            let compound = stripped_command.contains(['&', '|', ';', '\n']);
            let stripped_command = if compound {
                stripped_command
            } else {
                crate::core::tools::rtk::maybe_rtk_wrap(&stripped_command)
                    .unwrap_or(stripped_command)
            };
            let execution_command = if cfg!(windows) {
                Self::normalize_windows_shell_command(&stripped_command)
            } else {
                stripped_command.clone()
            };

            let (session_cwd, cwd_recovered) = config.shell_session.ensure_cwd_exists();
            let base_dir = config
                .agent_working_dir
                .clone()
                .unwrap_or_else(|| session_cwd.clone());
            let cwd = if let Some(dir_path) = &params.dir_path {
                resolve_tool_path(&base_dir, dir_path)
            } else if config.agent_working_dir.is_some() {
                base_dir.clone()
            } else {
                session_cwd.clone()
            };
            if config.agent_working_dir.is_some() && !cwd.starts_with(&base_dir) {
                return Err("Working directory escapes the isolated agent worktree".into());
            }

            // 权限根保持项目/工作树不变；运行 cwd 可以位于其子目录。
            let sandbox_root = config.agent_working_dir.as_deref()
                .unwrap_or_else(|| config.shell_session.origin_dir());
            let mut command_directory = None;
            let mut cwd_writeback_file = None;
            let mut unix_shell_path = None;
            let mut unix_login_fallback = false;
            let execution_command_unix = if cfg!(unix) {
                let (snapshot_path, shell_path) = config.shell_session
                    .ensure_snapshot(signal.as_ref()).await?;
                unix_login_fallback = snapshot_path.is_none();
                unix_shell_path = Some(shell_path);
                let directory = config.shell_session.command_directory()?;
                let cwd_file = directory.path().join("cwd");
                let env_script = config.shell_session.session_env_script()?;
                let wrapped = crate::core::tools::shell_env::build_wrapped_unix_command(
                    &execution_command, snapshot_path.as_deref(), &env_script, &cwd_file,
                );
                cwd_writeback_file = Some(cwd_file);
                command_directory = Some(directory);
                wrapped
            } else { execution_command.clone() };

            let mut cmd = if params.dangerously_disable_sandbox {
                return Ok(ToolResult {
                    output: String::new(),
                    error: Some(crate::core::tools::tools::ToolError {
                        error_type: "sandbox_override_denied".into(),
                        message: crate::core::i18n::t1("sandbox.override_denied"),
                    }),
                    ..Default::default()
                });
            } else if config.sandbox().is_some() {
                return Err(crate::core::i18n::t1("sandbox.legacy_unsupported").into());
            } else if config.session_sandbox.enabled() {
                // 沙箱运行时内部用 `/bin/sh -c <command>` 执行；外层包一层 `bash -c '<wrapper>'`
                // 既让沙箱隔离整条命令，又保留 bash 快照/别名/函数能力。
                let sandbox_inner = if !cfg!(windows) {
                    let shell_bin = unix_shell_path
                        .as_ref()
                        .map(|p| crate::core::tools::shell_env::shell_quote(&p.to_string_lossy()))
                        .unwrap_or_else(|| "'bash'".to_string());
                    let login_flag = if unix_login_fallback { " -l" } else { "" };
                    format!("{shell_bin} -c{login_flag} {}", crate::core::tools::shell_env::shell_quote(&execution_command_unix))
                } else {
                    execution_command.clone()
                };
                match crate::core::sandbox::SandboxManager::project_command(sandbox_root, &cwd, &sandbox_inner) {
                    Err(error) => {
                        return Ok(ToolResult {
                            output: String::new(),
                            error: Some(crate::core::tools::tools::ToolError {
                                error_type: "sandbox_error".into(),
                                message: error.to_string(),
                            }),
                            ..Default::default()
                        });
                    }
                    Ok(cmd) => cmd,
                }
            } else if cfg!(windows) {
                let mut c = tokio::process::Command::new("powershell.exe");
                // Use UTF-8 for PowerShell output to avoid encoding issues
                // We wrap the command in a block that sets the encoding first
                c.arg("-NoProfile")
                .arg("-Command")
                .arg(format!(
                    "$OutputEncoding = [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; {}", 
                    execution_command
                ));
                c
            } else if let Some(shell_path) = &unix_shell_path {
                let mut c = tokio::process::Command::new(shell_path);
                if unix_login_fallback {
                    c.arg("-l");
                }
                c.arg("-c").arg(&execution_command_unix);
                c
            } else {
                let mut c = tokio::process::Command::new("sh");
                c.arg("-c").arg(&execution_command);
                c
            };

            cmd.current_dir(&cwd);
            if config.agent_working_dir.is_some() {
                crate::agent::worktree::clear_git_repository_env(&mut cmd);
            }
            cmd.kill_on_drop(true);
            // Unix 下让每条命令独立成组：超时转后台 / KillShell 时可以整组发信
            // 号（pgid == child pid），命令自己起的子进程一起收掉。
            #[cfg(unix)]
            cmd.process_group(0);
            Self::apply_non_interactive_env(&mut cmd);
            cmd.stdin(Stdio::null());
            // stdout/stderr 直接写同一个追加 fd，先落盘再按偏移读取；不以管道堆积全量输出。
            let output_parent = config.storage().star_dir().join("bash_outputs");
            tokio::fs::create_dir_all(&output_parent).await?;
            let output_file = tokio::task::spawn_blocking(move || {
                crate::core::tools::shell_output::ShellOutputFile::create(&output_parent)
            }).await??;
            output_file.configure(&mut cmd)?;
            let output_path = output_file.output_path().to_path_buf();

            let started_at = Instant::now();
            let child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) => {
                    return Ok(ToolResult {
                        llm_content: None,
                        return_display: None,
                        output: String::new(),
                        error: Some(crate::core::tools::tools::ToolError {
                            error_type: "execution_error".to_string(),
                            message: format!("Failed to spawn command: {}", e),
                        }),
                        data: None,
                    });
                }
            };

            let child_slot = Arc::new(tokio::sync::Mutex::new(Some(child)));
            let mut output_session = output_file.start_reader().await?;
            let rx = output_session.rx.clone();
            let output_bytes = output_session.bytes.clone();
            let mut stdout_output = String::new();
            let stderr_output = String::new();

            // run_in_background：立即返回任务 id，进程继续跑。
            if params.run_in_background.unwrap_or(false) {
                let handle = crate::core::tools::bash_tasks::attach_file_running(
                    &config, original_command.clone(), params.description.clone(), cwd.clone(),
                    child_slot, output_session, output_path, String::new(), started_at,
                    originating_tool_call_id.clone(),
                );
                let msg = format!(
                    "Command running in background (task id: {}). Full output will be written to {}. Poll progress with BashTaskOutput (task_id: '{}') and stop it with KillShell.",
                    handle.id,
                    handle.output_path.display(),
                    handle.id
                );
                return Ok(ToolResult {
                    llm_content: Some(msg.clone()),
                    return_display: Some(format!("Background task {}", handle.id)),
                    output: msg,
                    error: None,
                    data: Some(serde_json::json!({ "task_id": handle.id })),
                });
            }

            let shell_timeout_secs = std::env::var("STAR_SHELL_TIMEOUT")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(120);
            let inactivity_timeout_ms = std::env::var("STAR_SHELL_INACTIVITY_TIMEOUT_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or_else(|| config.shell_tool_inactivity_timeout());
            let mut last_output_at = Instant::now();
            let mut output_channel_closed = false;
            let mut status: Option<std::process::ExitStatus> = None;
            let mut poll = tokio::time::interval(Duration::from_millis(200));
            poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let _ = poll.tick().await;

            let workload = Workload::from_shell(&original_command);
            let snapshot = |phase, idle_ms| RunSnapshot {
                phase,
                workload,
                capabilities: RunCapabilities {
                    background: true,
                    may_have_side_effects: true,
                },
                elapsed_ms: started_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
                idle_ms,
                output_bytes: output_bytes.load(std::sync::atomic::Ordering::Relaxed),
            };
            supervisor.sample(snapshot(SamplePhase::Started, 0));

            loop {
                if status.is_none() {
                    supervisor.sample(snapshot(
                        SamplePhase::Running,
                        last_output_at.elapsed().as_millis().min(u64::MAX as u128) as u64,
                    ));
                }
                let judge_pending = supervisor.has_pending();
                tokio::select! {
                    assessment = supervisor.next(), if judge_pending => {
                        supervisor.record(assessment);
                    }
                    chunk = async { rx.lock().await.recv().await }, if !output_channel_closed => {
                        match chunk {
                            Some((is_stdout, s)) => {
                                last_output_at = Instant::now();
                                let _ = is_stdout; // 合并文件不能伪造 stderr 的独立归属。
                                let remaining = 30_000usize.saturating_sub(stdout_output.chars().count());
                                stdout_output.extend(s.chars().take(remaining));

                                if let Some(ref cb) = update_output {
                                    cb(s);
                                }
                            }
                            None => {
                                output_channel_closed = true;
                            }
                        }
                    }
                    _ = poll.tick() => {
                        if let Some(signal) = &signal {
                            if signal.is_cancelled() {
                                if let Some(c) = child_slot.lock().await.as_mut() {
                                    crate::core::tools::bash_tasks::terminate_process_tree(c).await;
                                }
                                if let Some(ref cf) = cwd_writeback_file {
                                    let _ = tokio::fs::remove_file(cf).await;
                                }
                                output_session.reader.abort();
                                return Ok(ToolResult {
                                    llm_content: Some(format!("Command was cancelled by user. Partial output: {}", output_path.display())),
                                    return_display: Some("Command cancelled by user.".to_string()),
                                    output: "Command cancelled by user.".to_string(),
                                    error: None,
                                    data: None,
                                });
                            }
                        }

                        if status.is_none() {
                            status = child_slot
                                .lock()
                                .await
                                .as_mut()
                                .expect("foreground owns child in slot")
                                .try_wait()?;
                            if status.is_some() { output_session.reader.finish(); }
                        }
                        if output_session.reader.limit_exceeded()
                            || matches!(output_session.reader.status(), crate::core::tools::shell_output::ReaderStatus::Failed(_)) {
                            if let Some(child) = child_slot.lock().await.as_mut() {
                                crate::core::tools::bash_tasks::terminate_process_tree(child).await;
                            }
                            output_session.reader.abort();
                            return Ok(ToolResult {
                                output: stdout_output.clone(),
                                error: Some(crate::core::tools::tools::ToolError {
                                    error_type: "output_error".into(),
                                    message: format!("Bash output reader failed: {:?}; full output: {}", output_session.reader.status(), output_path.display()),
                                }),
                                ..Default::default()
                            });
                        }

                        if shell_timeout_secs > 0
                            && started_at.elapsed() >= Duration::from_secs(shell_timeout_secs)
                            && status.is_none()
                        {
                            // 总时长超时不杀进程，转后台让出主线程，
                            // 由 bash_tasks watcher 继续治理并回报完成通知。
                            let handle = crate::core::tools::bash_tasks::attach_file_running(
                                &config, original_command.clone(), params.description.clone(), cwd.clone(),
                                child_slot.clone(), output_session, output_path, stdout_output.clone(),
                                started_at, originating_tool_call_id.clone(),
                            );
                            let msg = format!(
                                "Command timed out after {}s and was moved to the background instead of being killed.\nTask id: {}\nFull output file: {}\nIt keeps running and will report back when done; poll with BashTaskOutput (task_id: '{}'), stop it with KillShell.",
                                shell_timeout_secs,
                                handle.id,
                                handle.output_path.display(),
                                handle.id
                            );
                            return Ok(ToolResult {
                                llm_content: Some(msg.clone()),
                                return_display: Some(format!(
                                    "Moved to background after {}s timeout",
                                    shell_timeout_secs
                                )),
                                output: msg,
                                error: None,
                                data: Some(serde_json::json!({ "task_id": handle.id })),
                            });
                        }

                        if inactivity_timeout_ms > 0
                            && last_output_at.elapsed() >= Duration::from_millis(inactivity_timeout_ms)
                            && status.is_none()
                        {
                            if let Some(c) = child_slot.lock().await.as_mut() {
                                crate::core::tools::bash_tasks::terminate_process_tree(c).await;
                            }
                            if let Some(ref cf) = cwd_writeback_file {
                                let _ = tokio::fs::remove_file(cf).await;
                            }
                            output_session.reader.abort();
                            return Ok(ToolResult {
                                llm_content: Some(format!(
                                    "Command inactive for {}ms and was terminated: {}\nPartial stdout: {}\nPartial stderr: {}",
                                    inactivity_timeout_ms, original_command,
                                    if stdout_output.is_empty() { "(empty)" } else { &stdout_output },
                                    if stderr_output.is_empty() { "(none)" } else { &stderr_output },
                                )),
                                return_display: Some(format!("Command stopped after inactivity ({}ms)", inactivity_timeout_ms)),
                                output: format!("Command stopped after inactivity ({}ms).\nPartial output: {}", inactivity_timeout_ms, stdout_output),
                                error: Some(crate::core::tools::ToolError {
                                    error_type: "inactivity_timeout".to_string(),
                                    message: format!("Command inactive for {}ms", inactivity_timeout_ms),
                                }),
                                data: None,
                            });
                        }
                    }
                }

                if status.is_some() && output_channel_closed {
                    break;
                }
            }

            let status = if let Some(status) = status {
                status
            } else {
                let mut slot_guard = child_slot.lock().await;
                let Some(c) = slot_guard.as_mut() else {
                    return Ok(ToolResult {
                        llm_content: Some(
                            "Command state lost (already moved or stopped).".to_string(),
                        ),
                        return_display: None,
                        output: String::new(),
                        error: Some(crate::core::tools::tools::ToolError {
                            error_type: "internal".to_string(),
                            message: "shell child is no longer owned by the foreground loop"
                                .to_string(),
                        }),
                        data: None,
                    });
                };
                c.wait().await?
            };

            output_session.reader.wait().await.map_err(|error| error.to_string())?;
            let mut extra_notes = Vec::new();
            if cwd_recovered {
                extra_notes.push(format!(
                    "Previous working directory was removed; recovered to {}",
                    config.shell_session.origin_dir().display()
                ));
            }
            if let Some(ref cf) = cwd_writeback_file {
                if self.allows_session_cwd_update() {
                    let (note, _new_cwd) = config.shell_session.apply_cwd_file(cf);
                    if let Some(n) = note {
                        extra_notes.push(n);
                    }
                } else {
                    let _ = tokio::fs::remove_file(cf).await;
                }
            }
            let mut result = Self::format_command_result(
                &original_command,
                &cwd,
                &stdout_output,
                &stderr_output,
                status,
            )
            .await;
            result.data = Some(serde_json::json!({
                "output_file": output_path,
                "output_bytes": output_bytes.load(std::sync::atomic::Ordering::Relaxed),
            }));
            if output_bytes.load(std::sync::atomic::Ordering::Relaxed) > 30_000 {
                let pointer = format!("Full command output saved to `{}`. Use Read to inspect it.", output_path.display());
                if let Some(ref mut llm) = result.llm_content { llm.push_str(&format!("\n\n{pointer}")); }
                if let Some(ref mut display) = result.return_display { display.push_str(&format!("\n\n{pointer}")); }
            }
            drop(command_directory);
            if !extra_notes.is_empty() {
                let joined = extra_notes.join("\n");
                if let Some(ref mut llm) = result.llm_content {
                    llm.push_str(&format!("\n\n{joined}"));
                }
                if let Some(ref mut disp) = result.return_display {
                    disp.push_str(&format!("\n\n{joined}"));
                }
            }
            Ok(result)
            }.await;
            result.map(|mut result| {
                supervisor.annotate(&mut result);
                result
            })
        })
    }
}

impl ShellToolInvocation {
    async fn format_command_result(
        original_command: &str,
        cwd: &Path,
        stdout_output: &str,
        stderr_output: &str,
        status: std::process::ExitStatus,
    ) -> ToolResult {
        let mut llm_content = format!(
            "Command: {}\n\
             Directory: {}\n\
             Output: {}\n\
             Error: {}\n\
             Exit Code: {}",
            original_command,
            cwd.display(),
            if stdout_output.is_empty() {
                "(empty)"
            } else {
                stdout_output
            },
            if stderr_output.is_empty() {
                "(none)"
            } else {
                stderr_output
            },
            status.code().unwrap_or(-1)
        );

        let normalized_value = normalize_to_size(
            json!(llm_content),
            Some(NormalizationConfig {
                target_size: if status.success() { 30_000 } else { 10_000 },
                ..Default::default()
            }),
        );
        if let Some(s) = normalized_value.as_str() {
            llm_content = s.to_string();
        }

        // 失败时把 stderr 和退出码一起带上。
        //
        // `return_display` 面向 UI，`llm_content` 面向模型，失败时两条通道都必须保留
        // stdout、stderr 和退出码。只放 stdout 的话，一个同时写了两个流的失败命令，
        // 模型看到的是"输出正常"，只能靠重跑去猜哪里错了。
        let return_display = if !stdout_output.is_empty() {
            if status.success() {
                stdout_output.to_string()
            } else {
                let mut combined = stdout_output.to_string();
                if !stderr_output.is_empty() {
                    combined.push_str(&format!("\n\nstderr:\n{}", stderr_output));
                }
                combined.push_str(&format!(
                    "\n\nCommand exited with code: {}",
                    status.code().unwrap_or(-1)
                ));
                combined
            }
        } else if !stderr_output.is_empty() {
            format!("Command failed: {}", stderr_output)
        } else if status.success() {
            String::new()
        } else {
            format!("Command exited with code: {}", status.code().unwrap_or(-1))
        };

        // 按字符截断：命令输出里有中文时，`&return_display[..100 * 1024]` 会切在
        // 汉字中间直接 panic，而工具执行没有 catch_unwind，一崩整个 agent 就停。
        const INLINE_CAP_CHARS: usize = 30_000;
        const SPILL_THRESHOLD_CHARS: usize = INLINE_CAP_CHARS;
        let output_for_display = if return_display.chars().count() > SPILL_THRESHOLD_CHARS {
            let output_dir =
                crate::core::utils::paths::current_project_star_dir().join("tool-output");
            let output_path = output_dir.join(format!("{}.txt", uuid::Uuid::new_v4()));
            let saved = tokio::fs::create_dir_all(&output_dir).await.is_ok()
                && crate::core::utils::atomic_file::atomic_write_async(
                    &output_path,
                    return_display.as_bytes(),
                )
                .await
                .is_ok();
            if saved {
                llm_content.push_str(&format!(
                    "\n\nComplete command output saved to `{}`. Use Read to inspect it.",
                    output_path.display()
                ));
                format!(
                    "{}\n\nFull command output saved to `{}`. Use Read to inspect the complete output ({} characters).",
                    crate::utils::string_utils::truncate(&return_display, INLINE_CAP_CHARS),
                    output_path.display(),
                    return_display.chars().count()
                )
            } else {
                log::warn!("Bash output spill failed; returning a truncated preview");
                crate::utils::string_utils::truncate(&return_display, INLINE_CAP_CHARS).to_string()
            }
        } else if return_display.chars().count() > INLINE_CAP_CHARS {
            format!(
                "{}\n[output truncated at {} characters]",
                crate::utils::string_utils::truncate(&return_display, INLINE_CAP_CHARS),
                INLINE_CAP_CHARS
            )
        } else {
            return_display.clone()
        };

        let max_raw_output = if status.success() {
            INLINE_CAP_CHARS
        } else {
            10_000
        };
        let raw_output = if stdout_output.is_empty() && !stderr_output.is_empty() {
            stderr_output
        } else {
            stdout_output
        };
        let display_output = if raw_output.len() > max_raw_output {
            let truncated: String = raw_output.chars().take(max_raw_output).collect();
            format!(
                "{}...\n(output truncated to {} characters, total length: {})",
                truncated,
                max_raw_output,
                raw_output.len()
            )
        } else {
            raw_output.to_string()
        };

        ToolResult {
            llm_content: Some(llm_content),
            return_display: Some(output_for_display),
            output: display_output,
            error: if !status.success() {
                Some(crate::core::tools::tools::ToolError {
                    error_type: "execution_error".to_string(),
                    message: format!("Exit code: {}", status.code().unwrap_or(-1)),
                })
            } else {
                None
            },
            data: None,
        }
    }
}

#[cfg(all(test, unix))]
mod runtime_shadow_tests {
    use super::*;
    use crate::agent::subagent::notification::{NotificationQueue, NotificationStatus};
    use crate::core::config::{Config, ConfigParameters, RuntimeServices};
    use crate::core::tools::runtime_supervisor::{JudgeFailure, Recommendation, RuntimeJudge};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture {
        _directory: tempfile::TempDir,
        invocation: ShellToolInvocation,
        queue: Arc<tokio::sync::Mutex<NotificationQueue>>,
    }

    impl Fixture {
        fn new(command: &str, background: bool) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let mut config = Config::new(ConfigParameters {
                target_dir: directory.path().to_owned(),
                ..Default::default()
            });
            let queue = Arc::new(tokio::sync::Mutex::new(NotificationQueue::new()));
            let bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
                crate::core::policy::policy_engine::PolicyEngine::new(Default::default()),
                false,
            ));
            config.install_runtime_services(
                RuntimeServices::new(
                    None,
                    bus,
                    None,
                    Arc::new(crate::core::state::GlobalState::new()),
                )
                .with_notification_queue(queue.clone()),
            );
            let snap = directory.path().join(".star/shell-snapshots/test-empty.sh");
            std::fs::create_dir_all(snap.parent().unwrap()).unwrap();
            std::fs::write(&snap, "# test snapshot\n").unwrap();
            let invocation = ShellToolInvocation::new(
                Arc::new(config),
                ShellToolParams {
                    command: command.into(),
                    description: None,
                    dir_path: None,
                    dangerously_disable_sandbox: false,
                    run_in_background: Some(background),
                },
                None,
                None,
                None,
            );
            invocation.force_snapshot_for_test(snap);
            Self {
                _directory: directory,
                invocation,
                queue,
            }
        }
    }

    #[derive(Default)]
    struct Probe {
        calls: AtomicUsize,
        drops: AtomicUsize,
    }

    struct Judge {
        probe: Arc<Probe>,
        hang: bool,
    }

    struct AssessmentGuard(Arc<Probe>);

    impl Drop for AssessmentGuard {
        fn drop(&mut self) {
            self.0.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl RuntimeJudge for Judge {
        async fn assess(&self, _: &RunSnapshot) -> Result<Recommendation, JudgeFailure> {
            self.probe.calls.fetch_add(1, Ordering::SeqCst);
            let _guard = AssessmentGuard(self.probe.clone());
            if self.hang {
                std::future::pending().await
            } else {
                Ok(Recommendation::Background)
            }
        }
    }

    fn session(mode: SupervisorMode, hang: bool, prime: bool) -> (ShadowSession, Arc<Probe>) {
        let probe = Arc::new(Probe::default());
        let judge = Arc::new(Judge {
            probe: probe.clone(),
            hang,
        });
        let mut session = ShadowSession::with_judge(mode, Some(judge));
        if prime {
            // 预置采样仅用于验证真实 Bash 循环的生命周期，不执行真正的构建或安装。
            session.sample(RunSnapshot {
                phase: SamplePhase::Started,
                workload: Workload::Build,
                capabilities: RunCapabilities {
                    background: true,
                    may_have_side_effects: true,
                },
                elapsed_ms: 0,
                idle_ms: 0,
                output_bytes: 0,
            });
        }
        (session, probe)
    }

    #[tokio::test]
    async fn silent_failure_is_not_reported_as_success() {
        let fixture = Fixture::new("exit 7", false);
        let result = fixture
            .invocation
            .execute_with_supervisor(None, None, ShadowSession::new(SupervisorMode::Off, None))
            .await
            .unwrap();
        assert!(result.output.is_empty());
        assert_eq!(result.error.as_ref().unwrap().message, "Exit code: 7");
        assert!(result
            .llm_content
            .as_deref()
            .unwrap()
            .contains("Exit Code: 7"));
        assert!(result
            .return_display
            .as_deref()
            .unwrap()
            .contains("Command exited with code: 7"));
    }

    #[tokio::test]
    async fn background_advice_preserves_foreground_output_and_failure() {
        let fixture = Fixture::new(
            "printf 'stdout-marker'; printf 'stderr-marker' >&2; exit 7",
            false,
        );
        let (session, probe) = session(SupervisorMode::Shadow, false, true);
        let result = fixture
            .invocation
            .execute_with_supervisor(None, None, session)
            .await
            .unwrap();
        assert_eq!(result.output, "stdout-markerstderr-marker");
        let output_path = result.data.as_ref().unwrap()["output_file"]
            .as_str()
            .unwrap();
        assert_eq!(std::fs::read_to_string(output_path).unwrap(), result.output);
        let content = result.llm_content.as_deref().unwrap();
        for expected in ["stdout-marker", "stderr-marker", "Exit Code: 7"] {
            assert!(content.contains(expected));
        }
        let display = result.return_display.as_deref().unwrap();
        assert!(display.contains("stdout-marker"));
        assert!(display.contains("stderr-marker"));
        let error = result.error.as_ref().unwrap();
        assert_eq!(error.error_type, "execution_error");
        assert_eq!(error.message, "Exit code: 7");
        let data = result.data.unwrap();
        assert!(data.get("task_id").is_none());
        let metadata = &data["runtime_supervisor"];
        assert_eq!(metadata["applied"], false);
        assert_eq!(metadata["assessments"][0]["recommendation"], "background");
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        assert_eq!(probe.drops.load(Ordering::SeqCst), 1);
        assert!(fixture.queue.lock().await.drain_for_next_turn().is_empty());
    }

    #[tokio::test]
    async fn short_command_drops_a_pending_judge_without_waiting_for_its_budget() {
        let fixture = Fixture::new("printf 'short-command'", false);
        let (session, probe) = session(SupervisorMode::Shadow, true, true);
        let result = tokio::time::timeout(
            Duration::from_millis(1500),
            fixture
                .invocation
                .execute_with_supervisor(None, None, session),
        )
        .await
        .expect("short command must not wait for the two-second judge budget")
        .unwrap();
        assert_eq!(result.output, "short-command");
        assert!(result.error.is_none());
        let metadata = &result.data.as_ref().unwrap()["runtime_supervisor"];
        assert_eq!(metadata["unfinished"], true);
        assert_eq!(metadata["assessments"], serde_json::json!([]));
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        assert_eq!(probe.drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn off_and_missing_client_preserve_results_without_judge_requests() {
        let fixture = Fixture::new("printf 'unchanged'", false);
        let (off, probe) = session(SupervisorMode::Off, false, false);
        let baseline = fixture
            .invocation
            .execute_with_supervisor(None, None, off)
            .await
            .unwrap();
        assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
        assert!(baseline
            .data
            .as_ref()
            .unwrap()
            .get("runtime_supervisor")
            .is_none());
        assert!(baseline.data.as_ref().unwrap().get("output_file").is_some());
        let result = fixture
            .invocation
            .execute_with_supervisor(None, None, ShadowSession::new(SupervisorMode::Shadow, None))
            .await
            .unwrap();
        assert_eq!(result.output, baseline.output);
        assert_eq!(result.llm_content, baseline.llm_content);
        assert_eq!(result.return_display, baseline.return_display);
        assert!(result.error.is_none());
        let metadata = &result.data.as_ref().unwrap()["runtime_supervisor"];
        assert_eq!(metadata["available"], false);
        assert_eq!(metadata["attempts"], 0);
    }

    #[tokio::test]
    async fn cancellation_is_not_blocked_by_a_pending_judge() {
        // exec 替换 shell，取消 fixture 不产生需要额外回收的后代进程。
        let fixture = Fixture::new("printf 'ready'; exec sleep 30", false);
        let signal = tokio_util::sync::CancellationToken::new();
        let cancel = signal.clone();
        let callback = Arc::new(move |_: String| cancel.cancel());
        let (session, probe) = session(SupervisorMode::Shadow, true, true);
        let result = tokio::time::timeout(
            Duration::from_millis(1500),
            fixture
                .invocation
                .execute_with_supervisor(Some(&signal), Some(callback), session),
        )
        .await
        .expect("cancellation must not wait for the judge budget")
        .unwrap();
        assert!(signal.is_cancelled());
        assert_eq!(result.output, "Command cancelled by user.");
        assert!(result.error.is_none());
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        assert_eq!(probe.drops.load(Ordering::SeqCst), 1);
        assert!(result.data.as_ref().unwrap().get("task_id").is_none());
    }

    #[tokio::test]
    async fn explicit_background_skips_judge_and_keeps_origin_in_completion() {
        let mut fixture = Fixture::new("printf 'background-output'; exit 7", true);
        let call = crate::types::StarToolCall {
            id: "shadow-bash-origin".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "Bash".into(),
                arguments: "{}".into(),
            },
        };
        fixture.invocation.set_originating_tool_call(&call);
        let (session, probe) = session(SupervisorMode::Shadow, false, false);
        let result = fixture
            .invocation
            .execute_with_supervisor(None, None, session)
            .await
            .unwrap();
        let data = result.data.as_ref().unwrap();
        assert_eq!(data["runtime_supervisor"]["attempts"], 0);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
        let task_id = data["task_id"].as_str().unwrap();
        let handle = crate::core::tools::bash_tasks::lookup_bash_task(task_id).unwrap();
        assert_eq!(
            handle.originating_tool_call_id.as_deref(),
            Some(call.id.as_str())
        );
        let notifications = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notifications = fixture.queue.lock().await.drain_for_next_turn();
                if !notifications.is_empty() {
                    break notifications;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background task must finish and enqueue its notification");
        assert!(!handle.is_running());
        assert_eq!(handle.exit_code(), Some(7));
        assert_eq!(notifications.len(), 1);
        assert_eq!(notifications[0].task_id, task_id);
        assert_eq!(
            notifications[0].tool_use_id.as_deref(),
            Some(call.id.as_str())
        );
        assert_eq!(notifications[0].status, NotificationStatus::Failed);
        assert!(notifications[0].result.contains("background-output"));
        assert!(notifications[0].result.contains("Exit code: 7"));
    }

    async fn execute_fixture_command(fixture: &Fixture, command: &str) -> ToolResult {
        let invocation = ShellToolInvocation::new(
            fixture.invocation.config.clone(),
            ShellToolParams {
                command: command.into(),
                description: None,
                dir_path: None,
                dangerously_disable_sandbox: false,
                run_in_background: Some(false),
            },
            None,
            None,
            None,
        );
        invocation
            .execute_with_supervisor(None, None, ShadowSession::new(SupervisorMode::Off, None))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn real_invocation_preserves_cwd_on_exit_and_file_tools_keep_project_root() {
        let fixture = Fixture::new("true", false);
        let root = fixture._directory.path();
        std::fs::create_dir(root.join("sub")).unwrap();
        let first = execute_fixture_command(&fixture, "cd sub; exit 7").await;
        assert_eq!(first.error.unwrap().message, "Exit code: 7");
        assert!(first
            .llm_content
            .unwrap()
            .contains("Working directory is now:"));
        let next = execute_fixture_command(&fixture, "pwd").await;
        assert_eq!(
            next.output.trim(),
            root.join("sub").canonicalize().unwrap().to_str().unwrap()
        );
        assert_eq!(fixture.invocation.config.agent_working_dir(), root);
        let reset = execute_fixture_command(&fixture, "cd /").await;
        assert!(reset
            .llm_content
            .unwrap()
            .contains("Shell cwd was reset to"));
        assert_eq!(
            fixture.invocation.config.shell_session.cwd(),
            root.canonicalize().unwrap()
        );
    }

    #[tokio::test]
    async fn subagent_and_background_cannot_change_parent_bash_cwd() {
        let fixture = Fixture::new("true", false);
        std::fs::create_dir(fixture._directory.path().join("sub")).unwrap();
        let mut child = (*fixture.invocation.config).clone();
        child.recursion_depth = 1;
        let invocation = ShellToolInvocation::new(
            Arc::new(child),
            ShellToolParams {
                command: "cd sub".into(),
                description: None,
                dir_path: None,
                dangerously_disable_sandbox: false,
                run_in_background: Some(false),
            },
            None,
            None,
            None,
        );
        let result = invocation.execute(None, None).await.unwrap();
        assert!(result.error.is_none());
        assert_eq!(
            fixture.invocation.config.shell_session.cwd(),
            fixture._directory.path().canonicalize().unwrap()
        );
        let mut params = invocation.params.clone();
        params.run_in_background = Some(true);
        let background =
            ShellToolInvocation::new(fixture.invocation.config.clone(), params, None, None, None);
        let result = background.execute(None, None).await.unwrap();
        let id = result.data.unwrap()["task_id"].as_str().unwrap().to_owned();
        let handle = crate::core::tools::bash_tasks::lookup_bash_task(&id).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while handle.is_running() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(handle.exit_code(), Some(0));
        assert_eq!(
            fixture.invocation.config.shell_session.cwd(),
            fixture._directory.path().canonicalize().unwrap()
        );
        assert!(handle.output_path.is_file());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sandbox_root_stays_project_root_after_cd_and_snapshot_is_visible() {
        let fixture = Fixture::new("true", false);
        let root = fixture._directory.path();
        std::fs::create_dir(root.join("sub")).unwrap();
        let snapshot = root.join(".star/shell-snapshots/test-empty.sh");
        std::fs::write(
            &snapshot,
            "alias fixture_sandbox_alias='printf snapshot-visible'\n",
        )
        .unwrap();
        execute_fixture_command(&fixture, "cd sub").await;
        // 无 namespace 权限的宿主显式标记未验证，而不是让环境问题成为产品失败。
        let probe =
            crate::core::sandbox::SandboxManager::project_command(root, &root.join("sub"), "true");
        let Ok(mut probe) = probe else {
            eprintln!("SKIPPED native sandbox: bwrap unavailable");
            return;
        };
        let status = probe.output().await.unwrap();
        if !status.status.success() {
            eprintln!(
                "SKIPPED native sandbox: {}",
                String::from_utf8_lossy(&status.stderr)
            );
            return;
        }
        fixture.invocation.config.session_sandbox.require_enabled();
        let result = execute_fixture_command(&fixture, "fixture_sandbox_alias; pwd").await;
        assert!(result.error.is_none(), "{:?}", result);
        assert!(result.output.contains("snapshot-visible"));
        assert!(result.output.contains(root.join("sub").to_str().unwrap()));
    }

    #[tokio::test]
    async fn real_invocation_large_output_keeps_complete_file_and_bounded_preview() {
        let fixture = Fixture::new("true", false);
        let result = execute_fixture_command(
            &fixture,
            "head -c 100000 /dev/zero | tr '\\0' x; printf FINAL-MARKER",
        )
        .await;
        assert!(result.error.is_none(), "{:?}", result.error);
        assert!(result.output.len() <= 31_000);
        let path = result.data.as_ref().unwrap()["output_file"]
            .as_str()
            .unwrap();
        let full = std::fs::read_to_string(path).unwrap();
        assert_eq!(full.len(), 100_012);
        assert!(full.ends_with("FINAL-MARKER"));
        assert!(result.llm_content.unwrap().contains(path));
    }

    #[tokio::test]
    async fn real_invocation_hook_exports_use_same_owner_and_do_not_leak_to_another_session() {
        use crate::core::hooks::runner::{run_defined_hooks_scoped, HookRunContext};
        use crate::core::hooks::store::{ManagedHook, ManagedHookEvent};
        let fixture = Fixture::new("true", false);
        let root = fixture._directory.path();
        let mut hook: ManagedHook = serde_json::from_value(serde_json::json!({
            "name": "fixture-env", "event": "SessionStart", "command": "printf 'export FIXTURE_HOOK_ENV=owner-only\\n' >> \"$STAR_ENV_FILE\"",
            "timeout_secs": 3, "blocking": false, "enabled": true, "created_at": 0, "updated_at": 0,
        })).unwrap();
        // 自定义 cwd 不得改变环境文件的会话归属。
        let external = tempfile::tempdir().unwrap();
        hook.working_dir = Some(external.path().to_path_buf());
        let results = run_defined_hooks_scoped(
            root,
            ManagedHookEvent::SessionStart,
            &HookRunContext {
                user_message: String::new(),
                status: "start".into(),
                tool_name: None,
                tool_arguments: None,
                tool_success: None,
                stop_reason: None,
                stop_hook_active: false,
                tool_call_id: None,
            },
            &[hook],
            Some(&fixture.invocation.config.hook_once_ledger),
        )
        .await
        .unwrap();
        assert!(results[0].success, "{:?}", results);
        let same = execute_fixture_command(&fixture, "printf '%s' \"$FIXTURE_HOOK_ENV\"").await;
        assert_eq!(same.output, "owner-only");
        let other = Fixture::new("true", false);
        let separate =
            execute_fixture_command(&other, "printf '%s' \"${FIXTURE_HOOK_ENV:-empty}\"").await;
        assert_eq!(separate.output, "empty");
    }
}

#[cfg(test)]
mod windows_command_normalizer_tests {
    use super::ShellToolInvocation;

    #[test]
    fn strip_word_rejects_multibyte_prefix_without_panicking() {
        // 回归：命令以多字节字符开头时 `split_at(word.len())` 会切在字符中间 panic。
        for input in [
            "中文命令",
            "c中文",
            "😀x",
            "测 cd D:\\x",
            "日本語コマンド",
            "é",
        ] {
            assert!(
                ShellToolInvocation::strip_case_insensitive_word(input, "cd").is_none(),
                "{input:?}"
            );
            assert!(
                ShellToolInvocation::strip_case_insensitive_word(input, "chdir").is_none(),
                "{input:?}"
            );
            assert!(
                ShellToolInvocation::strip_case_insensitive_word(input, "/d").is_none(),
                "{input:?}"
            );
        }
    }

    #[test]
    fn strip_word_still_removes_ascii_prefixes() {
        assert_eq!(
            ShellToolInvocation::strip_case_insensitive_word("cd D:\\x", "cd"),
            Some(" D:\\x")
        );
        assert_eq!(
            ShellToolInvocation::strip_case_insensitive_word("CD /d", "cd"),
            Some(" /d")
        );
        assert_eq!(
            ShellToolInvocation::strip_case_insensitive_word("cd", "cd"),
            Some("")
        );
        // 前缀后紧跟非空白字符（例如 "cde"）不是词边界。
        assert_eq!(
            ShellToolInvocation::strip_case_insensitive_word("cde", "cd"),
            None
        );
        assert_eq!(
            ShellToolInvocation::strip_case_insensitive_word("cd命令", "cd"),
            None
        );
    }

    #[test]
    fn normalize_windows_command_handles_multibyte_commands() {
        // 端到端：Windows 规范化入口对中文命令不得 panic，且原样返回。
        assert_eq!(
            ShellToolInvocation::normalize_windows_shell_command("中文命令"),
            "中文命令"
        );
        assert_eq!(
            ShellToolInvocation::normalize_windows_shell_command("😀x"),
            "😀x"
        );
        // 正常的 cd 盘符改写仍然生效。
        assert_eq!(
            ShellToolInvocation::normalize_windows_shell_command("cd /d D:\\proj"),
            "Set-Location -LiteralPath 'D:\\proj'"
        );
    }
}

use crate::agent;
use crate::commands::prompt::command_prompt;
use crate::core;
use clap::{FromArgMatches, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;

use crate::types;

#[derive(Subcommand)]
pub enum GitCommand {
    /// Generate AI commit message and push to remote
    CommitAndPush {
        /// Set working directory
        #[arg(short = 'd', long = "directory", default_value = ".")]
        directory: String,

        /// STAR API key (or set STAR_API_KEY env var)
        #[arg(short = 'k', long = "api-key")]
        api_key: Option<String>,

        /// STAR API base URL (or set STAR_BASE_URL env var)
        #[arg(short = 'u', long = "base-url")]
        base_url: Option<String>,

        /// AI model to use
        #[arg(short = 'm', long = "model")]
        model: Option<String>,

        /// Maximum number of tool execution rounds (default: 400)
        #[arg(long = "max-tool-rounds", default_value = "400")]
        max_tool_rounds: u32,
    },
}

/// `-d/--directory` 会临时切换进程级 cwd；守卫在离开作用域（含 `?` 提前返回）时恢复原目录。
///
/// 局限：cwd 是进程级状态，切换期间并发运行的其它线程（如 TUI 的 `.star`/`Storage` 解析）
/// 会看到被改过的目录。`/commit-and-push` 是单命令同步 await，风险低；彻底方案是让
/// `handle_commit_and_push` 接受工作目录参数而不改进程 cwd。
struct CwdGuard {
    original: Option<PathBuf>,
}

impl CwdGuard {
    fn capture() -> Result<Self, std::io::Error> {
        Ok(Self {
            original: Some(std::env::current_dir()?),
        })
    }
}

impl Drop for CwdGuard {
    fn drop(&mut self) {
        if let Some(original) = self.original.take() {
            if let Err(error) = std::env::set_current_dir(&original) {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[COMMANDS] failed to restore cwd to {}: {}",
                    original.display(),
                    error
                ));
            }
        }
    }
}

/// 解析 `/commit-and-push` 后面的参数。
///
/// clap 要求 argv[0] 是程序名、argv[1] 是子命令名，而子命令本身就叫
/// `commit-and-push`，所以前缀必须出现两次。这里用字面量数组一次写清楚，
/// 不要再写成两次 `once(...).chain(...)` —— 旧代码看起来像重复拼接。
pub fn parse_commit_and_push_args(args: Vec<String>) -> Result<GitCommand, String> {
    let cmd = clap::Command::new("commit-and-push");
    let cmd = GitCommand::augment_subcommands(cmd);

    let cli_args = ["commit-and-push", "commit-and-push"]
        .into_iter()
        .map(String::from)
        .chain(args);

    match cmd.try_get_matches_from(cli_args) {
        Ok(matches) => GitCommand::from_arg_matches(&matches).map_err(|e| e.to_string()),
        Err(e) => Err(e.render().to_string()),
    }
}

pub async fn execute_git_command(command: GitCommand) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        GitCommand::CommitAndPush {
            directory,
            api_key,
            base_url,
            model,
            max_tool_rounds,
        } => {
            let _cwd_guard = if directory != "." {
                let guard = CwdGuard::capture()?;
                std::env::set_current_dir(&directory)?;
                Some(guard)
            } else {
                None
            };
            handle_commit_and_push(api_key, base_url, model, max_tool_rounds).await
        }
    }
}

async fn handle_commit_and_push(
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    max_tool_rounds: u32,
) -> Result<(), Box<dyn std::error::Error>> {
    let settings_manager = core::config::settings_manager::get_settings_manager()
        .await
        .map_err(|e| e as Box<dyn std::error::Error>)?;
    let settings = settings_manager
        .load_user_settings()
        .await
        .map_err(|e| e as Box<dyn std::error::Error>)?;
    let provider_store = crate::core::config::provider_store::ProviderStore::new();
    let provider_config = provider_store.load().await.ok();
    let effective_provider_id = provider_config
        .as_ref()
        .and_then(|config| config.active_provider_id.clone())
        .filter(|pid| !pid.trim().is_empty())
        .map(|pid| crate::core::config::providers::normalize_provider_id(&pid).unwrap_or(pid));

    // Get API key from args, environment, or settings
    let api_key_env = crate::core::config::providers::normalize_api_key_value(api_key);
    let provider_api_key = provider_config.as_ref().and_then(|config| {
        config.active_provider_id.as_ref().and_then(|active_pid| {
            config.providers.get(active_pid).and_then(|provider| {
                crate::core::config::providers::resolve_runtime_api_key(
                    Some(active_pid),
                    provider.api_key.clone(),
                )
            })
        })
    });
    let api_key = if let Some(key) = api_key_env {
        key
    } else if let Some(key) = provider_api_key {
        key
    } else if let Some(key) =
        crate::core::config::providers::normalize_api_key_value(settings.api_key)
    {
        key
    } else {
        // 不再 `process::exit`：TUI 里退出会跳过 raw mode 清理与会话收尾。
        // 由调用方决定收尾方式（CLI 子命令在 entry.rs 里打印并 exit，TUI 走失败卡片）。
        return Err(
            "API key required. Set STAR_API_KEY environment variable, use --api-key flag, or set \"apiKey\" field in ~/.star/user-settings.json"
                .into(),
        );
    };
    let api_key = if api_key.trim().is_empty() {
        if let Some(provider_id) = effective_provider_id.as_deref() {
            crate::core::config::providers::resolve_runtime_api_key(Some(provider_id), None)
                .unwrap_or(api_key)
        } else {
            crate::core::config::providers::normalize_api_key_value(
                std::env::var("STAR_API_KEY").ok(),
            )
            .unwrap_or(api_key)
        }
    } else {
        api_key
    };

    let mut resolved_base_url = base_url.or_else(|| std::env::var("STAR_BASE_URL").ok());
    if resolved_base_url.is_none() {
        if let Some(ref config) = provider_config {
            if let Some(active_pid) = &config.active_provider_id {
                resolved_base_url = config
                    .providers
                    .get(active_pid)
                    .and_then(|provider| provider.base_url.clone())
                    .filter(|value| !value.trim().is_empty());

                if resolved_base_url.is_none() {
                    resolved_base_url =
                        crate::core::config::providers::get_provider_by_id(active_pid)
                            .and_then(|meta| meta.default_base_url.map(|value| value.to_string()));
                }
            }
        }
    }
    if resolved_base_url.is_none() {
        resolved_base_url = settings.base_url.filter(|value| !value.is_empty());
    }
    if resolved_base_url.is_none() {
        if let Some(provider_id) = effective_provider_id.as_deref() {
            resolved_base_url = crate::core::config::providers::get_provider_by_id(provider_id)
                .and_then(|meta| meta.default_base_url.map(|value| value.to_string()));
        }
    }

    let base_url = match resolved_base_url {
        Some(url) => url,
        None => {
            return Err(
                "Base URL required. Set STAR_BASE_URL environment variable, use --base-url flag, or set \"baseUrl\" field in ~/.star/user-settings.json"
                    .into(),
            );
        }
    };

    let model = model
        .or_else(|| std::env::var("STAR_MODEL").ok())
        .or_else(|| {
            provider_config.as_ref().and_then(|config| {
                config
                    .active_provider_id
                    .as_ref()
                    .and_then(|provider_id| {
                        config
                            .providers
                            .get(provider_id)
                            .and_then(|provider| provider.selected_model.clone())
                    })
                    .or_else(|| config.active_model.clone())
            })
        })
        .or(settings.default_model);

    let is_openai_compatible = effective_provider_id
        .as_deref()
        .and_then(crate::core::config::providers::provider_openai_compatible_mode)
        .or(settings.is_openai_compatible);

    // Create Config for agent
    let cwd = std::env::current_dir()?;
    let config_params = core::config::ConfigParameters {
        session_id: uuid::Uuid::new_v4().to_string(),
        resume_session: false,
        sandbox: None,
        target_dir: cwd.clone(),
        debug_mode: false,
        question: None,
        core_tools: None,
        allowed_tools: None,
        exclude_tools: None,
        tool_discovery_command: None,
        tool_call_command: None,
        mcp_server_command: None,
        mcp_servers: None,
        user_memory: None,
        star_md_file_count: None,
        star_md_file_paths: None,
        approval_mode: None,
        show_memory_usage: None,
        context_file_name: None,
        accessibility: None,
        telemetry: None,
        usage_statistics_enabled: None,
        file_filtering: None,
        checkpointing: None,
        proxy: None,
        disable_model_router_for_auth: None,
        cwd,
        bug_command: None,
        model: model
            .clone()
            .unwrap_or_else(|| "star-code-fast-1".to_string()),
        max_session_turns: None,
        list_sessions: None,
        delete_session: None,
        list_extensions: None,
        enabled_extensions: None,
        enable_extension_reloading: None,
        allowed_mcp_servers: None,
        blocked_mcp_servers: None,
        allowed_environment_variables: None,
        blocked_environment_variables: None,
        enable_environment_variable_redaction: None,
        no_browser: None,
        summarize_tool_output: None,
        folder_trust: None,
        ide_mode: None,
        load_memory_from_include_directories: None,
        import_format: None,
        discovery_max_dirs: None,
        compression_threshold: None,
        context_window: None,
        interactive: None,
        pty_info: None,
        trusted_folder: None,
        use_ripgrep: None,
        enable_interactive_shell: None,
        skip_next_speaker_check: None,
        extension_management: None,
        enable_prompt_completion: None,
        truncate_tool_output_threshold: None,
        truncate_tool_output_lines: None,
        enable_tool_output_truncation: None,
        use_write_todos: None,
        output: None,
        codebase_investigator_settings: None,
        introspection_agent_settings: None,
        continue_on_failed_api_call: None,
        retry_fetch_errors: None,
        enable_shell_output_efficiency: None,
        shell_tool_inactivity_timeout: None,
        fake_responses: None,
        record_responses: None,
        disable_bypass_mode: None,
        mcp_enabled: None,
        enable_hooks: None,
        hooks: None,
        project_hooks: None,
        preview_features: None,
        enable_agents: None,
        skills_support: None,
        disabled_skills: None,
        experimental_jit_context: None,
        recursion_depth: None,
        headless: None,
    };

    let mut config = core::config::Config::new(config_params);
    config.initialize().await?;
    let config = Arc::new(config);

    let mut agent = agent::StarAgent::new_with_provider(
        &api_key,
        model,
        base_url,
        Some(max_tool_rounds),
        is_openai_compatible,
        Some(config),
        effective_provider_id,
    )
    .await
    .map_err(|e| e as Box<dyn std::error::Error>)?;

    println!("Processing commit and push...\n");
    println!("> /commit-and-push\n");

    // Use agent to check git status
    let status_prompt = command_prompt("commit-and-push-status", &[]);
    let status_entries = agent
        .process_user_message(status_prompt.as_str())
        .await
        .map_err(|e| e as Box<dyn std::error::Error>)?;

    let mut has_changes = false;
    for entry in &status_entries {
        if entry.entry_type == types::ChatEntryType::ToolResult
            && !entry.content.trim().is_empty()
            && entry.content.contains(|c: char| !c.is_whitespace())
        {
            has_changes = true;
        }
    }

    if !has_changes {
        return Err("No changes to commit. Working directory is clean.".into());
    }

    println!("git status: Changes detected");

    // Stage all changes
    let add_prompt = command_prompt("commit-and-push-add", &[]);
    let _add_entries = agent
        .process_user_message(add_prompt.as_str())
        .await
        .map_err(|e| e as Box<dyn std::error::Error>)?;
    println!("git add: Changes staged");

    // Get diff for commit message generation
    let diff_prompt = command_prompt("commit-and-push-diff", &[]);
    let diff_entries = agent
        .process_user_message(diff_prompt.as_str())
        .await
        .map_err(|e| e as Box<dyn std::error::Error>)?;

    let mut diff_content = String::new();
    for entry in &diff_entries {
        if entry.entry_type == types::ChatEntryType::ToolResult {
            diff_content = entry.content.clone();
            break;
        }
    }

    // Generate commit message using AI
    let commit_prompt = command_prompt(
        "commit-and-push-message",
        &[("diff", diff_content.as_str())],
    );

    println!("Generating commit message...");

    let chat_entries = agent
        .process_user_message(&commit_prompt)
        .await
        .map_err(|e| e as Box<dyn std::error::Error>)?;
    let mut commit_message = String::new();

    // Extract the commit message from the AI response
    for entry in chat_entries {
        if entry.entry_type == types::ChatEntryType::Assistant && !entry.content.trim().is_empty() {
            commit_message = entry.content.trim().to_string();
            break;
        }
    }

    if commit_message.is_empty() {
        return Err("Failed to generate commit message".into());
    }

    // Clean the commit message
    let clean_commit_message = commit_message.trim_matches(|c| c == '"' || c == '\'');
    println!("Generated commit message: \"{}\"", clean_commit_message);

    // Execute the commit
    let commit_command = format!("git commit -m {}", shell_single_quote(clean_commit_message));
    let commit_prompt = command_prompt(
        "commit-and-push-execute",
        &[("command", commit_command.as_str())],
    );
    let commit_entries = agent
        .process_user_message(&commit_prompt)
        .await
        .map_err(|e| e as Box<dyn std::error::Error>)?;

    let mut commit_success = false;
    for entry in &commit_entries {
        if entry.entry_type == types::ChatEntryType::ToolResult
            && !tool_result_failed(&entry.content)
        {
            commit_success = true;
            println!("git commit: Commit created successfully");
            break;
        }
    }

    if !commit_success {
        return Err("git commit: Failed to create commit".into());
    }

    // Try to push
    let push_prompt = command_prompt("commit-and-push-push", &[]);
    let push_entries = agent
        .process_user_message(push_prompt.as_str())
        .await
        .map_err(|e| e as Box<dyn std::error::Error>)?;

    let mut push_success = false;
    for entry in &push_entries {
        if entry.entry_type == types::ChatEntryType::ToolResult
            && !tool_result_failed(&entry.content)
        {
            push_success = true;
            println!("git push: Push successful");
            break;
        }
    }

    if !push_success {
        return Err("git push: Push failed".into());
    }

    Ok(())
}

/// 工具结果是否意味着命令失败了。
///
/// 旧判据是 `!content.contains("error")`，两头都错：一条正常输出里只要出现
/// "0 errors" 就被判成失败；而 `fatal: not a git repository` 里没有 "error"，
/// 反倒被判成成功，于是流程会继续去 push 一个不存在的仓库。这里认 git 自己
/// 的失败写法（`fatal:` / `error:` 前缀、`Command failed` 之类），不吃统计行。
fn tool_result_failed(content: &str) -> bool {
    content.lines().any(|line| {
        let lower = line.trim_start().to_ascii_lowercase();
        lower.starts_with("fatal:")
            || lower.starts_with("error:")
            || lower.starts_with("error ")
            || lower.starts_with("failed ")
            || lower.contains("command failed")
    })
}

/// 提交信息来自模型，必须按数据而不是按 shell 代码对待。
///
/// 用单引号整体包住（单引号里 `$`、反引号、反斜杠都不展开），内部的 `'`
/// 用 `'\''` 断开再接回去。
fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_outputs_are_not_mistaken_for_failures() {
        assert!(!tool_result_failed(""));
        assert!(!tool_result_failed(
            "[dev-m 1a2b3c4] fix: thing\n 1 file changed"
        ));
        // 统计行里的 "errors" 不是失败
        assert!(!tool_result_failed("Build succeeded: 0 errors, 2 warnings"));
        assert!(!tool_result_failed(
            "Everything up-to-date\nTo github.com:org/repo.git"
        ));
    }

    /// `fatal:` 是 git 表达失败的方式，必须被认出来 —— 旧判据在
    /// `fatal: not a git repository` 上会报告"提交成功"。
    #[test]
    fn git_failures_are_detected_by_their_own_phrasing() {
        assert!(tool_result_failed("fatal: not a git repository"));
        assert!(tool_result_failed("  fatal: unable to access remote"));
        assert!(tool_result_failed("error: pathspec 'x' did not match"));
        assert!(tool_result_failed("error: failed to push some refs"));
        assert!(tool_result_failed("Failed to execute command"));
        assert!(tool_result_failed("exit code 1\nCommand failed"));
        // 只有其中一行失败也算失败
        assert!(tool_result_failed(
            "pushing...\nfatal: repository not found"
        ));
    }

    #[test]
    fn commit_messages_are_quoted_as_data() {
        assert_eq!(shell_single_quote("feat: add thing"), "'feat: add thing'");
        // 双引号无需转义，单引号按 POSIX 规则断开
        assert_eq!(shell_single_quote("it's fine"), "'it'\\''s fine'");
        assert_eq!(shell_single_quote("fix: say \"hi\""), "'fix: say \"hi\"'");
    }

    /// 真正执行一次 shell，确认模型写进提交信息的命令替换不会被展开。
    #[cfg(unix)]
    #[test]
    fn a_hostile_commit_message_is_not_executed() {
        use std::process::Command;

        let message = "chore: test $(touch /tmp/starcode-pwned) `id` $HOME";
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!("printf '%s' {}", shell_single_quote(message)))
            .output()
            .unwrap();

        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), message);
        assert!(
            !std::path::Path::new("/tmp/starcode-pwned").exists(),
            "the message must never be evaluated by the shell"
        );
    }

    // ── 参数解析（旧 `git_wrapper` 里重复 chain 的等价行为）────────────────

    #[test]
    fn parse_args_accepts_directory_and_other_flags() {
        let parsed = parse_commit_and_push_args(vec![
            "-d".to_string(),
            "sub".to_string(),
            "-m".to_string(),
            "star-4".to_string(),
            "--max-tool-rounds".to_string(),
            "7".to_string(),
        ])
        .expect("parse");
        match parsed {
            GitCommand::CommitAndPush {
                directory,
                api_key,
                base_url,
                model,
                max_tool_rounds,
            } => {
                assert_eq!(directory, "sub");
                assert_eq!(api_key, None);
                assert_eq!(base_url, None);
                assert_eq!(model.as_deref(), Some("star-4"));
                assert_eq!(max_tool_rounds, 7);
            }
        }
    }

    #[test]
    fn parse_args_defaults_directory_to_dot() {
        let parsed = parse_commit_and_push_args(Vec::new()).expect("parse");
        match parsed {
            GitCommand::CommitAndPush {
                directory,
                max_tool_rounds,
                ..
            } => {
                assert_eq!(directory, ".");
                assert_eq!(max_tool_rounds, 400);
            }
        }
    }

    #[test]
    fn parse_args_rejects_unknown_flags() {
        assert!(parse_commit_and_push_args(vec!["--nope".to_string()]).is_err());
    }

    // ── CwdGuard ──────────────────────────────────────────────────────────

    /// 守卫离开作用域必须恢复原 cwd，包括 `?` 提前返回的路径。
    #[test]
    fn cwd_guard_restores_original_directory_on_drop() {
        let original = std::env::current_dir().expect("cwd");
        let nested = tempfile::tempdir().expect("tempdir");
        // 切到另一个目录，模拟 `-d <目录>`。
        {
            let _guard = CwdGuard::capture().expect("capture");
            std::env::set_current_dir(nested.path()).expect("chdir");
            assert_ne!(std::env::current_dir().expect("cwd"), original);
        }
        assert_eq!(std::env::current_dir().expect("cwd"), original);
    }

    #[test]
    fn cwd_guard_restores_on_early_return_path() {
        let original = std::env::current_dir().expect("cwd");
        let nested = tempfile::tempdir().expect("tempdir");
        let result: Result<(), Box<dyn std::error::Error>> = (|| {
            let _guard = CwdGuard::capture()?;
            std::env::set_current_dir(nested.path())?;
            // 模拟 `?` 提前返回
            Err("boom".into())
        })();
        assert!(result.is_err());
        assert_eq!(std::env::current_dir().expect("cwd"), original);
    }

    // ── 无 API key 返回 Err，不退出进程 ───────────────────────────────────

    /// 旧实现在这里 `process::exit(1)`；TUI 调用会被直接杀死。
    #[tokio::test]
    async fn missing_api_key_returns_error_instead_of_exiting() {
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

        // 隔离配置目录：避免读本机 `~/.star/user-settings.json`，也避免写它。
        // 放在工作树的 target 下（已被 gitignore），不污染仓库也不落到系统临时目录。
        let config_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("git-commit-and-push-config-{}", std::process::id()));
        std::fs::create_dir_all(&config_dir).expect("temp config dir");
        let _config_guard = EnvGuard::set("STAR_CONFIG_DIR", Some(config_dir.as_os_str()));
        let _api_key_guard = EnvGuard::set("STAR_API_KEY", None);

        let err = handle_commit_and_push(None, None, None, 1)
            .await
            .expect_err("missing API key must be an error, not a process exit");
        let message = err.to_string();
        assert!(
            message.contains("API key required"),
            "unexpected error: {message}"
        );
        // 清理本次的临时目录；失败不影响断言。
        let _ = std::fs::remove_dir_all(&config_dir);
    }
}

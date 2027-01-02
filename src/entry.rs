#![allow(
    dead_code,
    unused_imports,
    unused_variables,
    unused_mut,
    unused_assignments,
    unused_must_use
)]

use clap::{Parser, Subcommand, ValueEnum};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::types::{ChatEntry, StarUsage};

#[cfg(test)]
mod p1_persistence_tests {
    use super::*;
    /// 未知模型的 headless 结果不能编造 `cost_usd`：字段存在但为 null。
    #[test]
    fn headless_report_emits_null_cost_for_unknown_model() {
        let mut report = HeadlessReport {
            model: "vendor/unknown-model-x".to_string(),
            ..HeadlessReport::default()
        };
        report.observe(&crate::agent::messaging::AgentEvent::StatsUpdate {
            token_usage: Some(StarUsage {
                prompt_tokens: 100,
                completion_tokens: 20,
                total_tokens: 120,
                ..Default::default()
            }),
        });
        let mut lines = Vec::new();
        report.finish(&HeadlessOutputFormat::StreamJson, &Ok(()), |line| {
            lines.push(line)
        });
        assert_eq!(lines.len(), 1);
        assert!(lines[0]["cost_usd"].is_null(), "{:?}", lines[0]["cost_usd"]);
    }

    #[test]
    fn p1_headless_identity_and_save_failure_are_observable_for_each_format() {
        assert_eq!(headless_persistent_id(None, "unique-a", None), None);
        assert_eq!(
            headless_persistent_id(Some("old-compatible"), "unused", Some("0")),
            Some("old-compatible".into())
        );
        let a = headless_persistent_id(None, "unique-a", Some("1")).unwrap();
        let b = headless_persistent_id(None, "unique-b", Some("1")).unwrap();
        assert_ne!(a, b, "concurrent runs cannot share a second-based ID");
        for format in [
            HeadlessOutputFormat::StreamJson,
            HeadlessOutputFormat::Text,
            HeadlessOutputFormat::Jsonl,
        ] {
            for cancelled in [false, true] {
                let mut report = HeadlessReport {
                    persistence_requested: true,
                    task_is_error: Some(cancelled),
                    ..Default::default()
                };
                let task = if cancelled {
                    Err("task cancelled".into())
                } else {
                    Ok(())
                };
                let result = finish_headless_persistence(
                    &mut report,
                    &a,
                    Err("deterministic target failure".into()),
                    task,
                );
                assert!(result.is_err());
                assert!(report.session_id.is_none());
                assert!(report.persistence_error.is_some());
                let mut events = Vec::new();
                report.finish(&format, &result, |value| events.push(value));
                if matches!(format, HeadlessOutputFormat::StreamJson) {
                    let last = events.last().unwrap();
                    assert_eq!(last["type"], "result");
                    assert_eq!(last["is_error"], true);
                    assert_eq!(last["task_is_error"], cancelled);
                    assert_eq!(last["persistence"]["saved"], false);
                    assert!(last["session_id"].is_null());
                } else {
                    assert!(events.is_empty());
                }
            }
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Manage MCP (Model Context Protocol) servers
    Mcp {
        #[command(subcommand)]
        command: crate::commands::mcp::McpCommand,
    },
    /// Git operations with AI assistance
    Git {
        #[command(subcommand)]
        command: crate::commands::git::GitCommand,
    },
    /// 离线创建最小 AGENTS.md；完整项目分析使用交互式 /init。
    #[command(about = "Create minimal AGENTS.md guidance without AI analysis")]
    Init,
    /// Diagnose environment: config files, provider credentials, toolchain, logs
    ///
    /// 不启动 TUI 也能跑——环境类失败恰恰发生在配置坏掉、TUI 起不来的时候。
    /// 报告内容与 `/doctor` 完全一致（共用 build_report）。
    Doctor,
}

#[derive(Debug, Clone, ValueEnum)]
enum HeadlessOutputFormat {
    /// 每行一条最终对话条目（`ChatEntry` 的 JSON）。信息量有限：只有助手正文。
    Jsonl,
    /// 纯文本，只有助手正文。
    Text,
    /// 每行一条**事件**（agent 的完整过程：工具轨迹、增量文本、token 用量、
    /// 错误），最后跟一条 `result` 终态事件（带 usage / cost / is_error）。
    ///
    /// 这是给外部 harness 用的格式 —— `jsonl` 只有最终答案，没法知道 agent
    /// 中间做了什么。
    StreamJson,
}

#[derive(Parser)]
// name/bin_name 在 main() 里按 argv[0] 覆盖（见 utils::invocation）；这里给的是兜底值。
#[command(name = crate::utils::invocation::CANONICAL_PROGRAM_NAME)]
#[command(version)] // 没有这行 clap 不认 --version，`sc --version` 会以退出码 2 失败
#[command(
    about = "A conversational AI CLI tool powered by star (OpenAI-compatible) with text editor capabilities"
)]
struct CliArgs {
    /// Initial message to send to star
    #[arg(value_parser)]
    message: Vec<String>,

    /// Set working directory
    #[arg(short = 'd', long = "directory", default_value = ".")]
    directory: String,

    /// API key (or set STAR_API_KEY env var)
    #[arg(short = 'k', long = "api-key")]
    api_key: Option<String>,

    /// API base URL (or set STAR_BASE_URL env var)
    #[arg(short = 'u', long = "base-url")]
    base_url: Option<String>,

    /// AI model to use
    #[arg(short = 'm', long = "model")]
    model: Option<String>,

    /// Process a single prompt and exit (headless mode)
    #[arg(short = 'p', long = "prompt", visible_alias = "print")]
    prompt: Option<String>,

    /// Output format for headless mode
    ///
    /// - `jsonl`（默认）：每行一条最终对话条目。只有助手正文，工具轨迹和
    ///   token 用量都拿不到。
    /// - `text`：纯文本，只有助手正文。
    /// - `stream-json`：每行一条**事件**（工具轨迹、逐字增量、token 用量、错误），
    ///   最后跟一条 `result` 终态行（带 usage / cost / is_error / session_id）。
    ///   这是给外部 harness（CI、编排器、IDE 插件）用的格式。
    #[arg(long = "output-format", default_value = "jsonl", value_enum)]
    output_format: HeadlessOutputFormat,

    /// Maximum number of tool execution rounds (default: 400)
    #[arg(long = "max-tool-rounds", default_value = "400")]
    max_tool_rounds: u32,

    /// Maximum number of agent turns (default: 200)
    #[arg(long = "max-turns", default_value = "200")]
    max_turns: i32,

    /// Skip all permission prompts (dangerous!)
    #[arg(long = "dangerously-skip-permissions")]
    dangerously_skip_permissions: bool,

    /// Approval mode: auto | default | acceptEdits | plan | bypassPermissions (alias: yolo)
    #[arg(long = "permission-mode", visible_alias = "approval-mode")]
    permission_mode: Option<String>,

    /// Resume a previous session by ID, or latest session if no ID provided
    #[arg(long = "resume", short = 'r', num_args = 0..=1, default_missing_value = "latest")]
    resume: Option<String>,

    /// Continue the most recent session (shortcut for `--resume latest`)
    #[arg(long = "continue", short = 'c', conflicts_with = "resume")]
    continue_session: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

struct ResolvedResumeSession {
    id: String,
    session: crate::utils::session_manager::Session,
    _lease: crate::utils::session_manager::SessionLease,
}

/// 把早期子命令的结果映射为进程退出码：成功 0，失败 1。
///
/// 抽成纯函数是为了让测试能断言「失败必为非 0」而不真的调用 `process::exit`。
fn early_subcommand_exit_code(result: &Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// 按 `early_subcommand_exit_code` 的判定在失败时退出进程。
///
/// `std::process::exit` 不走栈上析构，异步日志队列不会自动落盘，所以退出前
/// 先 flush。成功路径原样返回，交给调用方继续走正常启动流程。
fn finish_early_subcommand(result: Result<(), String>) {
    let code = early_subcommand_exit_code(&result);
    if code != 0 {
        crate::utils::logging::flush();
        std::process::exit(code);
    }
}

/// Resolve CLI resume input to the one canonical JSON snapshot that will own the session.
/// Exact IDs win; only explicit non-auto IDs may use the historical `auto-` fallback.
/// 处理不需要初始化 Config/StarAgent 的 CLI 子命令。
async fn run_early_subcommand(
    command: Option<Commands>,
    directory: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    match command {
        Some(Commands::Mcp { command }) => {
            // 输出通道保持原样（成功走 stdout，错误走 stderr）；只补退出码。
            let result = match crate::commands::mcp::execute_mcp_command(command).await {
                Ok(msg) => {
                    println!("{}", msg);
                    Ok(())
                }
                Err(e) => {
                    eprintln!("Error: {}", e);
                    Err(e.to_string())
                }
            };
            finish_early_subcommand(result);
            Ok(true)
        }
        Some(Commands::Git { command }) => {
            match crate::commands::git::execute_git_command(command).await {
                Ok(_) => Ok(true),
                Err(e) => {
                    eprintln!("Error: {}", e);
                    // 日志已改为异步写：process::exit 不走析构，退出前先落盘。
                    crate::utils::logging::flush();
                    std::process::exit(1);
                }
            }
        }
        Some(Commands::Init) => {
            let cwd = std::env::current_dir()?.join(directory);
            let (_, context_exists) = crate::commands::init::resolve_context_target(&cwd);
            match crate::commands::init::generate_initial_context(&cwd) {
                Ok(path) => {
                    println!(
                        "{}",
                        crate::core::i18n::t1("cmd.init.created")
                            .replace("{path}", &path.display().to_string())
                    );
                }
                Err(e) => {
                    eprintln!("{e}");
                    if !context_exists {
                        crate::utils::logging::flush();
                        std::process::exit(1);
                    }
                }
            }
            Ok(true)
        }
        Some(Commands::Doctor) => {
            println!("{}", crate::commands::doctor::run_cli().await);
            Ok(true)
        }
        None => Ok(false),
    }
}

async fn resolve_resume_session(requested_id: &str) -> Result<ResolvedResumeSession, String> {
    let exact_id = if requested_id == "latest" {
        crate::utils::session_manager::read_latest_session_id()
            .await
            .map_err(|error| format!("Failed to read latest session: {}", error))?
            .ok_or_else(|| "No sessions found. Start a new session first.".to_string())?
    } else {
        requested_id.to_string()
    };

    let resolve = async |id: String| -> Result<ResolvedResumeSession, String> {
        let lease = crate::utils::session_manager::acquire_session_lease(&id)
            .map_err(|error| error.to_string())?;
        let session = crate::utils::session_manager::load_session(&id)
            .await
            .map_err(|error| error.to_string())?;
        Ok(ResolvedResumeSession {
            id,
            session,
            _lease: lease,
        })
    };
    // 只有目标文件不存在时才允许历史 auto- 别名回退。
    if requested_id != "latest"
        && !exact_id.starts_with("auto-")
        && !crate::core::utils::paths::current_project_star_dir()
            .join("sessions")
            .join(format!("{exact_id}.json"))
            .exists()
    {
        return resolve(format!("auto-{exact_id}")).await;
    }
    resolve(exact_id).await
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    // On Windows, set console output code page to UTF-8 so Chinese/non-ASCII
    // characters render correctly in cmd.exe (which defaults to CP936/GBK).
    // This must be done before any println!/eprintln! output.
    #[cfg(windows)]
    let _saved_output_cp = crate::ui::win32::set_console_output_utf8();

    // Load environment variables
    dotenvy::dotenv().ok();

    // sc / starcode / starcode-cli 是同一个二进制的三个入口，usage 和报错要回显
    // 本次实际敲的那个名字，所以 name 在这里按 argv[0] 覆盖掉派生宏里的兜底值。
    let mut args = {
        use clap::{CommandFactory, FromArgMatches};
        let prog = crate::utils::invocation::program_name();
        let matches = CliArgs::command()
            .name(prog.clone())
            .bin_name(prog)
            .get_matches();
        CliArgs::from_arg_matches(&matches).unwrap_or_else(|e| e.exit())
    };

    // 所有依赖项目的入口共用一次目录解析；后续相对路径均相对该目录。
    if args.directory != "." {
        std::env::set_current_dir(&args.directory)?;
    }
    args.directory = ".".to_string();
    if run_early_subcommand(args.command.take(), &args.directory).await? {
        return Ok(());
    }

    let headless = args.prompt.is_some();
    let output_format = args.output_format.clone();
    let mut report = HeadlessReport::default();
    let session = std::sync::OnceLock::<tokio::sync::Notify>::new();
    let outcome = {
        let run = run_cli(args, &mut report, &session);
        tokio::pin!(run);
        tokio::select! {
            biased;
            Ok(()) = tokio::signal::ctrl_c(), if headless => {
                // 初始化阶段尚未启动会话；进入生命周期后必须由会话所有者收尾，
                // 不能直接丢弃持有 agent 流的 future。
                if let Some(interrupt) = session.get() {
                    interrupt.notify_one();
                    run.await
                } else {
                    Err(headless_cancelled())
                }
            }
            outcome = &mut run => outcome,
        }
    };
    if headless {
        report.finish(&output_format, &outcome, |event| println!("{event}"));
    }
    // 进程正常结束前把异步日志队列落盘，避免最后几条诊断信息丢失。
    crate::utils::logging::flush();
    outcome
}

async fn run_cli(
    args: CliArgs,
    report: &mut HeadlessReport,
    session: &std::sync::OnceLock<tokio::sync::Notify>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Change directory if specified
    if args.directory != "." {
        std::env::set_current_dir(&args.directory)?;
    }

    // 并行加载配置：settings_manager, provider_store 可以同时进行
    let (settings_manager_result, provider_store_result, cwd) = tokio::join!(
        crate::core::config::settings_manager::get_settings_manager(),
        async {
            let store = crate::core::config::provider_store::ProviderStore::new();
            (store.load().await, store)
        },
        async { std::env::current_dir() }
    );

    let settings_manager = settings_manager_result.map_err(|e| e as Box<dyn std::error::Error>)?;
    let cwd = cwd?;
    let cwd_clone = cwd.clone(); // 克隆一份用于后台初始化
    let (provider_config, _provider_store) = provider_store_result;
    let provider_config = provider_config.map_err(std::io::Error::other)?;

    // settings 依赖 settings_manager，但可以在加载后立即初始化 i18n
    let settings = settings_manager
        .load_user_settings()
        .await
        .map_err(|e| e as Box<dyn std::error::Error>)?;

    // settings.json `env` block 注入。时机：此处在 tokio
    // worker 铺开之前，set_var 无并发读者；后续所有 `std::env::var("STAR_…")`
    // 的启动期读取（provider 解析、日志、上下文窗口……）都能看到它。运行中
    // 不再二次注入 —— 也是启动读 + 文件改动写回的语义，本仓库的运行中
    // 覆盖走 self_tuning 的 RwLock 表。
    let env_applied = settings_manager.apply_env_block().await;
    if env_applied > 0 {
        crate::utils::logging::append_agent_log_line(&format!(
            "[INIT] settings env block applied {} variable(s)",
            env_applied
        ));
    }

    crate::core::i18n::init(settings.ui_language.as_deref(), &cwd);

    // `/poor` 与主动建议的启动状态：项目层覆盖用户层（与 env block 同序）。
    // 这里读一次就够 —— 命令改的是**用户层**，运行中不再重读磁盘。
    let project_settings = settings_manager
        .load_project_settings()
        .await
        .map_err(|error| error as Box<dyn std::error::Error>)?;
    let poor_startup = crate::core::poor::resolve(&settings, &project_settings);
    let startup_sandbox = crate::core::sandbox::session::SessionSandbox::from_settings(
        project_settings
            .sandbox
            .as_ref()
            .or(settings.sandbox.as_ref()),
    )?;

    // 持久化的思考力度档位在这里就落到会话状态里：TUI 和 headless 都要经过
    // 这一段，构造请求时由 `llm::thinking` 按 provider 方言翻成对应字段。
    if let Some(effort) = settings
        .thinking_effort
        .as_deref()
        .and_then(crate::llm::thinking::parse_effort)
    {
        crate::llm::thinking::set_session_effort(&effort);
    }
    let provider_resolution =
        crate::core::config::provider_resolution::resolve_effective_provider_settings(
            crate::core::config::provider_resolution::ProviderResolutionInputs {
                cli_model: args.model.clone(),
                cli_base_url: args.base_url.clone(),
                cli_api_key: args.api_key.clone(),
                ..Default::default()
            },
            &provider_config,
            &settings,
        );

    let effective_provider_id = provider_resolution.provider_id.clone();
    let model = provider_resolution.model.value.clone();

    let api_key = if let Some(key) = provider_resolution.api_key.value.clone() {
        if let Some(provider_id) = effective_provider_id.as_deref() {
            crate::utils::logging::append_agent_log_line(&format!(
                "API key loaded from provider '{}': {}",
                provider_id, "yes"
            ));
        }
        key
    } else {
        // No API key provided - if in headless mode, exit with error; if interactive, allow to continue but warn
        if args.prompt.is_some() {
            return Err("Error: API key required. Set STAR_API_KEY environment variable, use --api-key flag, or set \"apiKey\" field in ~/.star/user-settings.json".into());
        } else {
            // No API key but in interactive mode - set to a placeholder to allow UI to start
            "API_KEY_NOT_SET".to_string()
        }
    };

    let base_url = match provider_resolution.base_url.value.clone() {
        Some(url) => url,
        None => "BASE_URL_NOT_SET".to_string(),
    };

    let is_openai_compatible = if provider_resolution.openai_compatible_source.kind
        == crate::core::config::provider_resolution::SRC_RUNTIME_DEFAULT_OPENAI_COMPATIBLE
    {
        None
    } else {
        Some(provider_resolution.openai_compatible)
    };

    let cli_approval_mode = if args.dangerously_skip_permissions {
        Some(crate::core::policy::types::ApprovalMode::BypassPermissions)
    } else if let Some(mode) = args.permission_mode.as_deref() {
        Some(parse_cli_approval_mode(mode).map_err(|e| {
            let err: Box<dyn std::error::Error> = e.into();
            err
        })?)
    } else {
        // settings.json 里的 `permissions.defaultMode`。
        // 优先级低于 CLI flag，高于内置默认值。
        crate::core::policy::SettingsPermissions::from_project(&cwd)
            .default_mode
            .as_deref()
            .and_then(crate::core::policy::approval_mode_from_str)
    };

    // `--continue` 是 `--resume latest` 的别名（`-c`）。
    // 之前只有 `-r`，而"接着上次继续"恰恰是最常用的那条路径 —— 用户被迫先知道
    // 自己的 session id 才能续上。
    let requested_resume = if args.continue_session {
        Some("latest")
    } else {
        args.resume.as_deref()
    };
    let resumed_session = match requested_resume {
        Some(requested_id) => Some(resolve_resume_session(requested_id).await.map_err(
            |error| {
                eprintln!("{}", error);
                let boxed: Box<dyn std::error::Error> = error.into();
                boxed
            },
        )?),
        None => None,
    };

    // 创建 Config：成功解析的 canonical 文件名是整个运行期的会话身份。
    let session_id = resumed_session
        .as_ref()
        .map(|resolved| resolved.id.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let config_params = crate::core::config::ConfigParameters {
        session_id,
        resume_session: resumed_session.is_some(),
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
        approval_mode: cli_approval_mode,
        show_memory_usage: None,
        context_file_name: None,
        accessibility: None,
        telemetry: None,
        usage_statistics_enabled: None,
        // settings.json 的 `fileFiltering` —— 之前这里恒为 None，
        // `Config::file_filtering()` 拿到的永远是硬编码默认值。
        file_filtering: settings.file_filtering.clone(),
        checkpointing: None,
        proxy: None,
        disable_model_router_for_auth: None,
        cwd,
        bug_command: None,
        model: model.clone().unwrap_or_default(),
        max_session_turns: Some(args.max_turns),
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
        context_window: settings.context_window.map(|v| v as usize),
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
        // `-p` 没有 UI 订阅确认总线，策略引擎据此把 AskUser 直接判成拒绝。
        headless: args.prompt.is_some().then_some(true),
    };

    // 在任何工具注册或 TaskPanel 构造前绑定身份；headless 没有 UI tick。
    let task_session_id = if config_params.resume_session {
        config_params.session_id.clone()
    } else {
        format!("auto-{}", config_params.session_id)
    };
    crate::core::tasks::manager::TaskManager::set_current_session_id(Some(&task_session_id));

    if let Some(prompt) = args.prompt {
        // Headless mode: initialize config synchronously, then process prompt.
        // 与交互模式同样有初始化超时：否则网络/文件系统卡住时 -p 会永久挂起，
        // CI 里只能靠外层 timeout 强杀，拿不到任何错误信息。
        let mut config = crate::core::config::Config::new(config_params);
        config.session_sandbox = startup_sandbox.clone();
        match tokio::time::timeout(init_timeout_duration(), config.initialize()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                crate::utils::logging::append_agent_log_line(&format!("Config 初始化失败: {}", e));
                return Err(format!("Config 初始化失败: {}", e).into());
            }
            Err(_) => {
                let secs = init_timeout_duration().as_secs();
                crate::utils::logging::append_agent_log_line(&format!(
                    "[INIT] Config::initialize timed out ({} seconds)",
                    secs
                ));
                return Err(format!("Config 初始化超时（{} 秒）", secs).into());
            }
        }
        let config = Arc::new(config);

        if api_key == "API_KEY_NOT_SET" {
            crate::utils::logging::append_agent_log_line(
                "Error: API key required for headless mode.",
            );
            return Err("Error: API key required for headless mode.".into());
        }

        process_prompt_headless(
            &api_key,
            base_url,
            model,
            args.max_tool_rounds,
            is_openai_compatible,
            effective_provider_id.clone(),
            config.clone(),
            resumed_session,
            args.output_format,
            prompt,
            report,
            session,
        )
        .await?;
    } else {
        // Interactive mode: initialize terminal first, then agent in background
        let initial_message = args.message.join(" ");
        let initial_session_id = resumed_session.as_ref().map(|resolved| resolved.id.clone());
        let mut initial_lease = None;
        let initial_session = resumed_session.map(|resolved| {
            eprintln!("Resumed session: {}", resolved.id);
            initial_lease = Some(resolved._lease);
            resolved.session
        });
        let initial_history = initial_session
            .as_ref()
            .map(|session| session.chat_history.clone())
            .unwrap_or_default();
        let initial_usage = initial_session
            .as_ref()
            .and_then(|session| session.last_usage.clone());
        let restored_context = initial_session.as_ref().map(|session| {
            (
                crate::utils::session_manager::agent_messages_for_restore(session),
                session.pending_local_context.clone().unwrap_or_default(),
            )
        });

        // Spawn heavy init as a background task with timeout
        let (init_tx, init_rx) = tokio::sync::oneshot::channel::<
            Result<(crate::agent::StarAgent, Arc<crate::core::config::Config>), String>,
        >();
        let api_key2 = api_key.clone();
        let model2 = model.clone();
        let base_url2 = base_url.clone();
        let config_params2 = config_params.clone();
        let restored_context2 = restored_context.clone();
        let _cwd2 = cwd_clone;
        let effective_provider_id2 = effective_provider_id.clone();
        tokio::spawn(async move {
            // Overall timeout for initialization (30 seconds - reduced from 60)
            let init_timeout = init_timeout_duration();

            let result = tokio::time::timeout(init_timeout, async {
                crate::utils::logging::append_agent_log_line("[INIT] Starting Config::new...");
                let mut config = crate::core::config::Config::new(config_params2);
                config.session_sandbox = startup_sandbox;

                crate::utils::logging::append_agent_log_line(
                    "[INIT] Starting Config::initialize...",
                );
                let config = match config.initialize().await {
                    Ok(_) => {
                        crate::utils::logging::append_agent_log_line(
                            "[INIT] Config::initialize completed",
                        );
                        Ok(Arc::new(config))
                    }
                    Err(e) => {
                        crate::utils::logging::append_agent_log_line(&format!(
                            "[INIT] Config::initialize failed: {}",
                            e
                        ));
                        Err(format!("Config 初始化失败: {}", e))
                    }
                }?;

                crate::utils::logging::append_agent_log_line("[INIT] Starting StarAgent::new...");
                let mut agent = crate::agent::StarAgent::new_with_provider(
                    &api_key2,
                    model2,
                    base_url2,
                    Some(args.max_tool_rounds),
                    is_openai_compatible,
                    Some(config.clone()),
                    // provider id 必须一起进 client：Settings 面板靠它显示供应商，
                    // 协议推断和 key 环境变量解析也都靠它，缺了会静默走错网关。
                    effective_provider_id2,
                )
                .await
                .map_err(|e| {
                    crate::utils::logging::append_agent_log_line(&format!(
                        "[INIT] StarAgent::new failed: {}",
                        e
                    ));
                    format!("Agent 初始化失败: {}", e)
                })?;

                if let Some((messages, pending_local_context)) = restored_context2 {
                    agent.replace_session_context(messages, pending_local_context);
                }
                if let Some(lease) = initial_lease {
                    agent.adopt_session_lease(lease);
                }

                crate::utils::logging::append_agent_log_line("[INIT] StarAgent::new completed");
                // 显式标注：oneshot 通道收的是 String 错误，下游只 format! 它，
                // 不再能靠 Err(e) 的传递反推出类型。
                Ok::<_, String>((agent, config))
            })
            .await;

            match result {
                Ok(Ok(pair)) => {
                    crate::utils::logging::append_agent_log_line(
                        "[INIT] Initialization completed successfully",
                    );
                    let _ = init_tx.send(Ok(pair));
                }
                Ok(Err(e)) => {
                    crate::utils::logging::append_agent_log_line(&format!(
                        "[INIT] Initialization failed: {}",
                        e
                    ));
                    // 同超时分支：错误本身往往只是表象（"API key required" 之类），
                    // 真正的来源链记在 agent.log 里，给用户一个可查的位置。
                    let log_hint = init_log_hint();
                    let _ = init_tx.send(Err(format!("{}。{}", e, log_hint)));
                }
                Err(_) => {
                    let secs = init_timeout_duration().as_secs();
                    crate::utils::logging::append_agent_log_line(&format!(
                        "[INIT] Initialization timed out ({} seconds)",
                        secs
                    ));
                    // 超时消息必须指向日志位置：否则用户只看到一句无信息的报错，
                    // 不知道 [INIT] 面包屑记在哪里，而那里才有具体卡在哪一步。
                    let log_hint = init_log_hint();
                    let _ = init_tx.send(Err(format!("初始化超时（{} 秒）。{}", secs, log_hint)));
                }
            }
        });

        // Enter UI immediately with loading screen, then receive init result
        crate::ui::app::runtime::run_app(
            init_rx,
            initial_message,
            initial_history,
            initial_usage,
            initial_session_id,
            poor_startup,
        )
        .await
        .map_err(|e| e as Box<dyn std::error::Error>)?;
    }

    Ok(())
}

/// 初始化超时：交互模式与 headless 模式共用，保证两条入口的容错口径一致。
/// 默认 30 秒；排查慢启动时可设 `STAR_INIT_TIMEOUT_SECS` 临时放宽。
fn init_timeout_duration() -> tokio::time::Duration {
    const DEFAULT_SECS: u64 = 30;
    let secs = std::env::var("STAR_INIT_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v >= 5)
        .unwrap_or(DEFAULT_SECS);
    tokio::time::Duration::from_secs(secs)
}

/// 给用户的日志位置提示。日志被 STAR_LOG_ENABLED=0 关掉时不能指过去——
/// 文件里什么都没有，指了也查不到东西。
fn init_log_hint() -> String {
    if crate::utils::logging::is_log_enabled() {
        format!("详见 {}", crate::utils::logging::agent_log_path_display())
    } else {
        "日志已被 STAR_LOG_ENABLED=0 关闭，设置 STAR_LOG_ENABLED=1 后重试可获取详细信息".to_string()
    }
}

fn parse_cli_approval_mode(
    input: &str,
) -> Result<crate::core::policy::types::ApprovalMode, String> {
    // 别名口径和 `permissions.defaultMode`、`/permissions <mode>` 共用一份。
    crate::core::policy::approval_mode_from_str(input).ok_or_else(|| {
        format!(
            "invalid --permission-mode `{}` (expected: auto|default|acceptEdits|plan|bypassPermissions|dontAsk)",
            input
        )
    })
}

/// 终态归 CLI 所有，初始化失败、阻断和中断也共用一个出口。每次收到
/// 有效用量就更新，不能等 agent 正常返回才保存，也不能用空更新覆盖它。
struct HeadlessReport {
    started: std::time::Instant,
    session_id: Option<String>,
    model: String,
    usage: Option<StarUsage>,
    emitted_error: Option<String>,
    persistence_requested: bool,
    persistence_error: Option<String>,
    task_is_error: Option<bool>,
}

impl Default for HeadlessReport {
    fn default() -> Self {
        Self {
            started: std::time::Instant::now(),
            session_id: None,
            model: String::new(),
            usage: None,
            emitted_error: None,
            persistence_requested: false,
            persistence_error: None,
            task_is_error: None,
        }
    }
}

impl HeadlessReport {
    fn observe(&mut self, event: &crate::agent::messaging::AgentEvent) {
        use crate::agent::messaging::AgentEvent;
        match event {
            AgentEvent::StatsUpdate {
                token_usage: Some(usage),
            } => self.usage = Some(usage.clone()),
            AgentEvent::Error(error) => self.emitted_error = Some(error.clone()),
            _ => {}
        }
    }

    fn finish(
        self,
        format: &HeadlessOutputFormat,
        outcome: &Result<(), Box<dyn std::error::Error>>,
        mut emit: impl FnMut(serde_json::Value),
    ) {
        if !matches!(format, HeadlessOutputFormat::StreamJson) {
            return;
        }
        let cost = self
            .usage
            .as_ref()
            .and_then(|usage| crate::ui::utils::cost::compute_response_cost(usage, &self.model));
        let mut result = serde_json::json!({
            "type": "result", "is_error": outcome.is_err(),
            "duration_ms": self.started.elapsed().as_millis() as u64,
            "usage": self.usage, "cost_usd": cost, "session_id": self.session_id,
            "task_is_error": self.task_is_error.unwrap_or(outcome.is_err()),
            "persistence": {"requested": self.persistence_requested,
                "saved": self.session_id.is_some(), "error": self.persistence_error},
        });
        if let Err(error) = outcome {
            let detail = error.to_string();
            if self.emitted_error.as_deref() != Some(detail.as_str()) {
                emit(serde_json::json!({"type": "error", "content": detail}));
            }
            result["error"] = detail.into();
        }
        emit(result);
    }
}

fn headless_cancelled() -> Box<dyn std::error::Error> {
    crate::core::i18n::t1("ui.confirm.cancelled_interrupt").into()
}

/// headless 的 `--output-format stream-json` 执行路径。
///
/// # 输出契约
///
/// 每行一个 JSON 对象：
///
/// - **事件行** —— agent 的完整过程。`type` 取值见
///   `agent::messaging::events::AgentEvent` 的手写序列化器：`text_delta` /
///   `reasoning_delta` / `trace` / `tool_started` / `tool_finished` /
///   `tool_progress` / `message` / `error` / `turn_finished` / `done` /
///   `stats_update`。
/// - **`result` 行** —— 终态，**总是最后一行**。带 `usage`（token 用量）、
///   `cost_usd`（估算费用）、`is_error`、`duration_ms`、`session_id`。
///   外部 harness 靠这一行判断"跑完了没有"——它不需要猜"最后一个事件是不是
///   结束"。
///
/// # 为什么要有 `result` 行
///
/// `jsonl` 格式只输出最终助手正文，外部拿不到 token 数、成本，也分不清
/// "正常结束"和"跑一半崩了"。终态行把这三件事一次说清。
///
/// # 为什么事件要**流式**输出
///
/// agent 的工具调用可能持续几十秒。等整轮跑完再一次性吐出来，外部 harness
/// 就没法实时展示进度 —— 那和没有事件流没区别。
async fn run_headless_stream_json(
    agent: &mut crate::agent::StarAgent,
    prompt: &str,
    resumed_session_id: Option<&str>,
    snapshot_history: &mut Vec<ChatEntry>,
    report: &mut HeadlessReport,
) -> Result<(), Box<dyn std::error::Error>> {
    use futures::StreamExt;

    // headless 没有 UI direct channel，文本增量也走 AgentEvent。
    // 顺带把总线标成"有人能回答"：没有它，等待层会认为没有订阅者而直接
    // 拒绝工具确认，外部 harness 的批准就永远送不到。
    let abort_flag = agent.abort_handle();
    let bus = agent.runtime_message_bus();
    if let Some(bus) = bus.as_ref() {
        bus.set_external_responder(true);
    }
    let remote_session_id = resumed_session_id.map(str::to_string);
    // 消费器**不后台跑** —— headless 是一次性执行的，后台任务活不过主流程
    // （主流程 5 秒就结束，任务随之被取消，外部消息永远等不到响应）。
    //
    // 所以改成：主流程跑完后，**同步**再收几轮 inbox。外部 harness 的
    // 「发消息 / 批准工具 / 取消」在这个窗口里生效。
    let remote_ctx = HeadlessRemoteContext {
        cwd: std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        abort_flag,
        bus,
        session_id: remote_session_id,
    };

    let unchecked_before = remote_ctx
        .bus
        .as_ref()
        .map(|bus| bus.unchecked_action_count())
        .unwrap_or(0);
    let mut stream = agent.process_user_message_streaming(prompt);
    let mut final_response = String::new();
    let mut entries: Vec<ChatEntry> = Vec::new();
    let mut error_detail: Option<String> = None;
    // 从增量累积的助手正文（纯文本回答没有 `Message` 事件）。
    let mut streamed_text = String::new();

    while let Some(chunk_result) = stream.next().await {
        match chunk_result {
            Ok(event) => {
                match &event {
                    crate::agent::messaging::AgentEvent::Message(content) => {
                        final_response = content.clone();
                    }
                    // 纯文本回答没有 `Message` 事件 —— 那个只在有工具调用时发。
                    // 正文要从 `TextDelta` 累积。
                    crate::agent::messaging::AgentEvent::TextDelta(content) => {
                        streamed_text.push_str(content);
                    }
                    _ => {}
                }
                println!("{}", serde_json::to_string(&event)?);
                report.observe(&event);
            }
            Err(err) => {
                error_detail = Some(err.to_string());
                break;
            }
        }
    }

    // 流已经跑完，显式放掉它对 `agent` 的可变借用。
    drop(stream);

    // `Message` 事件（有工具调用时）优先；否则用增量累积出来的正文。
    if final_response.trim().is_empty() {
        final_response = streamed_text.clone();
    }
    if !final_response.trim().is_empty() {
        entries.push(ChatEntry::assistant(final_response.clone()));
    }

    snapshot_history.push(ChatEntry::user(prompt));
    snapshot_history.extend(entries);

    // 主流程跑完后再收几轮 inbox —— 外部 harness 批准工具 / 追加消息的窗口。
    // 必须**在** result 行之前：result 是终态信号，harness 看到它就知道
    // "跑完了"，之后的响应就没意义了。
    // 远程消息的用量要**替换**掉主流程的用量 —— result 是终态信号，
    // 它必须反映"这一整次 headless 运行"的真实消耗，而不是主 prompt 那一轮。
    let remote_usage = drain_headless_remote_window(&remote_ctx, agent).await;
    if let Some(remote) = remote_usage {
        report.usage = Some(remote);
    }

    let unchecked = remote_ctx
        .bus
        .as_ref()
        .map(|bus| {
            bus.unchecked_action_count()
                .saturating_sub(unchecked_before)
        })
        .unwrap_or(0);
    if unchecked > 0 {
        return Err(crate::core::i18n::t1("ui.confirm.headless_unchecked")
            .replace("{count}", &unchecked.to_string())
            .into());
    }
    if let Some(error) = error_detail.or_else(|| report.emitted_error.clone()) {
        return Err(error.into());
    }
    Ok(())
}

/// headless 模式下的远程 inbox 消费上下文。
struct HeadlessRemoteContext {
    cwd: std::path::PathBuf,
    abort_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    bus: Option<std::sync::Arc<crate::core::confirmation_bus::MessageBus>>,
    session_id: Option<String>,
}

/// headless 模式下的远程 inbox 消费。
///
/// # 为什么 headless 需要自己处理
///
/// TUI 那边有 `runtime::background::spawn_schedule_pollers` 在轮询 inbox，
/// 但它只在**UI 事件循环**里启动（`ui/app/runtime.rs:653`）。headless 走
/// 的是另一条路，压根没有那个循环 —— 所以外部 harness 往 inbox 写消息，
/// headless 永远看不见。
///
/// # 为什么是**同步**收尾而不是后台任务
///
/// headless 是一次性执行的：主流程跑完进程就退出。后台任务活不过主流程
/// （主流程 5 秒结束，任务随之被取消，外部消息永远等不到响应）。
///
/// 所以改成：主流程跑完后，**同步**再收几轮 inbox。外部 harness 的
/// 「发消息 / 批准工具 / 取消」在这个窗口里生效。
///
/// # 四个动作
///
/// - `send_message` —— 用独立 agent 跑一轮，结果写进 session。
/// - `approve_tool` —— 往消息总线发 `ToolConfirmationResponse`（主 agent
///   正在等的那个确认）。
/// - `cancel` —— 置位主 agent 的 abort 标志。
/// - `ping` —— 回一条 `pong`。
async fn drain_headless_remote_once(
    ctx: &HeadlessRemoteContext,
    agent: &mut crate::agent::StarAgent,
) -> (usize, Option<crate::types::StarUsage>) {
    use crate::core::remote::{
        RemoteResponse, ACTION_APPROVE_TOOL, ACTION_CANCEL, ACTION_PING, ACTION_SEND_MESSAGE,
    };
    use std::sync::atomic::Ordering;

    let drained = match crate::core::remote::drain_requests(&ctx.cwd).await {
        Ok(drained) => drained,
        Err(err) => {
            crate::utils::logging::append_debug_log_line(&format!(
                "[REMOTE] headless poll failed: {err}"
            ));
            return (0, None);
        }
    };

    let count = drained.accepted.len();
    let mut usage: Option<crate::types::StarUsage> = None;
    if count > 0 || !drained.rejected.is_empty() {
        crate::utils::logging::append_debug_log_line(&format!(
            "[REMOTE] headless poll: {count} accepted, {} rejected",
            drained.rejected.len()
        ));
    }

    for req in drained.accepted {
        let response = match req.action.as_str() {
            ACTION_PING => {
                RemoteResponse::ok(&req.protocol, req.request_id.clone(), ACTION_PING, "pong")
            }
            ACTION_CANCEL => {
                ctx.abort_flag.store(true, Ordering::SeqCst);
                RemoteResponse::ok(
                    &req.protocol,
                    req.request_id.clone(),
                    ACTION_CANCEL,
                    "已请求中止",
                )
            }
            ACTION_APPROVE_TOOL => {
                let tool_call_id = req.message.trim().to_string();
                let approved = req.approved.unwrap_or(true);
                match approve_via_bus(ctx.bus.as_ref(), &tool_call_id, approved).await {
                    Ok(detail) => RemoteResponse::ok(
                        &req.protocol,
                        req.request_id.clone(),
                        ACTION_APPROVE_TOOL,
                        detail,
                    ),
                    Err(detail) => RemoteResponse::error(
                        &req.protocol,
                        req.request_id.clone(),
                        ACTION_APPROVE_TOOL,
                        detail,
                    ),
                }
            }
            ACTION_SEND_MESSAGE if ctx.abort_flag.load(Ordering::SeqCst) => RemoteResponse::error(
                &req.protocol,
                req.request_id.clone(),
                ACTION_SEND_MESSAGE,
                headless_cancelled().to_string(),
            ),
            ACTION_SEND_MESSAGE => {
                let (detail, turn_usage) =
                    run_remote_message(agent, ctx.session_id.as_deref(), &req.message).await;
                if turn_usage.is_some() {
                    usage = turn_usage;
                }
                RemoteResponse::ok(
                    &req.protocol,
                    req.request_id.clone(),
                    ACTION_SEND_MESSAGE,
                    detail,
                )
            }
            other => RemoteResponse::error(
                &req.protocol,
                req.request_id.clone(),
                other,
                "headless 执行层不认识这个动作",
            ),
        };
        let _ = crate::core::remote::append_response(&ctx.cwd, &response).await;
    }

    (count, usage)
}

/// 主流程结束后，同步收几轮 inbox。
///
/// 窗口默认 3 秒（3 轮 × 1 秒）。想更长就设 `STAR_REMOTE_DRAIN_SECS`。
///
/// # 为什么要留这个窗口
///
/// 外部 harness 的典型用法是：启动 headless → 往 inbox 写「批准这个工具」
/// → 等 agent 继续。如果 headless 跑完就退出，批准永远送不到。
///
/// 窗口是**尽力而为**的：agent 跑得快时它已经结束了，批准就没有意义了
/// （工具已经执行或已被拒）。要真正等批准，应该用 `--dangerously-skip-permissions`
/// 或者在 TUI 里跑。
async fn drain_headless_remote_window(
    ctx: &HeadlessRemoteContext,
    agent: &mut crate::agent::StarAgent,
) -> Option<crate::types::StarUsage> {
    let rounds = std::env::var("STAR_REMOTE_DRAIN_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(3)
        .min(120);

    if rounds == 0 {
        return None;
    }
    let mut latest_usage: Option<crate::types::StarUsage> = None;
    for _ in 0..rounds {
        if ctx.abort_flag.load(Ordering::SeqCst) {
            break;
        }
        let (count, usage) = drain_headless_remote_once(ctx, agent).await;
        if usage.is_some() {
            latest_usage = usage;
        }
        if count == 0 {
            // inbox 空了再等一轮就收工 —— 没有消息时不必耗满整个窗口。
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
    latest_usage
}

/// 通过消息总线应答一次挂起的工具确认。
async fn approve_via_bus(
    bus: Option<&std::sync::Arc<crate::core::confirmation_bus::MessageBus>>,
    correlation_id: &str,
    approved: bool,
) -> Result<String, String> {
    use crate::core::confirmation_bus::types::{Message, MessageBusType, ToolConfirmationResponse};
    use crate::types::ToolConfirmationOutcome;

    let Some(bus) = bus else {
        return Err("没有消息总线 —— 工具确认无法应答".to_string());
    };
    if correlation_id.is_empty() {
        return Err("缺少 correlation_id".to_string());
    }

    bus.respond_external(Message::ToolConfirmationResponse(
        ToolConfirmationResponse {
            message_type: MessageBusType::ToolConfirmationResponse,
            correlation_id: correlation_id.to_string(),
            confirmed: approved,
            requires_user_confirmation: None,
            outcome: Some(if approved {
                ToolConfirmationOutcome::ProceedOnce
            } else {
                ToolConfirmationOutcome::Cancel
            }),
            feedback: None,
        },
    ))
    .await;

    Ok(if approved { "已批准" } else { "已拒绝" }.to_string())
}

/// 用**主 agent** 跑一轮远程消息，结果写进 session。
///
/// # 为什么复用主 agent 而不是新造一个
///
/// 早先这里新造一个 `StarAgent` —— 但它的 `build_agent_runtime_artifacts` 会
/// 重新注册整套工具（含 MCP 工具），既慢又容易在工具注册阶段卡住。
///
/// 复用主 agent 没有这个问题：`Agent::session_messages` 是持久的，`run_stream`
/// 每次调用都会把 system 消息重建好、把上一轮的历史接上，所以连续调用就是
/// 连续的多轮对话。而且远程消息**本来就应该**接在当前会话后面 ——
/// 外部 harness 发的消息是对话的一部分，不是另起一段。
async fn run_remote_message(
    agent: &mut crate::agent::StarAgent,
    _session_id: Option<&str>,
    message: &str,
) -> (String, Option<crate::types::StarUsage>) {
    use futures::StreamExt;

    crate::utils::logging::append_debug_log_line(
        "[REMOTE] running remote message on the main agent",
    );

    let mut stream = agent.process_user_message_streaming(message);
    let mut final_response = String::new();
    let mut streamed_text = String::new();
    let mut entries: Vec<ChatEntry> = Vec::new();
    let mut failed: Option<String> = None;
    let mut usage: Option<crate::types::StarUsage> = None;

    while let Some(event_result) = stream.next().await {
        match event_result {
            Ok(event) => {
                match &event {
                    crate::agent::messaging::AgentEvent::Message(content) => {
                        final_response = content.clone();
                    }
                    crate::agent::messaging::AgentEvent::StatsUpdate { token_usage } => {
                        if token_usage.is_some() {
                            usage = token_usage.clone();
                        }
                    }
                    crate::agent::messaging::AgentEvent::TextDelta(content) => {
                        streamed_text.push_str(content);
                    }
                    crate::agent::messaging::AgentEvent::Error(err) => {
                        failed = Some(err.clone());
                    }
                    _ => {}
                }
                match serde_json::to_string(&event) {
                    Ok(line) => println!("{line}"),
                    // 序列化失败不该让远程消息整条失败 —— 事件本身已经拿到了。
                    Err(err) => {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[REMOTE] failed to serialize event: {err}"
                        ));
                    }
                }
            }
            Err(err) => {
                failed = Some(err.to_string());
                break;
            }
        }
    }

    if let Some(err) = failed {
        return (format!("处理失败: {err}"), usage);
    }

    if final_response.trim().is_empty() {
        final_response = streamed_text.clone();
    }
    if !final_response.trim().is_empty() {
        entries.push(ChatEntry::assistant(final_response.clone()));
    }

    let detail = if final_response.trim().is_empty() {
        "已处理（无输出）".to_string()
    } else {
        final_response
    };
    (detail, usage)
}

async fn process_prompt_headless(
    api_key: &str,
    base_url: String,
    model: Option<String>,
    max_tool_rounds: u32,
    is_openai_compatible: Option<bool>,
    provider_id: Option<String>,
    config: Arc<crate::core::config::Config>,
    resumed_session: Option<ResolvedResumeSession>,
    output_format: HeadlessOutputFormat,
    prompt: String,
    report: &mut HeadlessReport,
    session: &std::sync::OnceLock<tokio::sync::Notify>,
) -> Result<(), Box<dyn std::error::Error>> {
    let prompt = prompt.trim();
    let resumed_session_id = resumed_session.as_ref().map(|resolved| resolved.id.clone());
    let mut snapshot_history = resumed_session
        .as_ref()
        .map(|resolved| resolved.session.chat_history.clone())
        .unwrap_or_default();
    let restored_usage = resumed_session
        .as_ref()
        .and_then(|resolved| resolved.session.last_usage.clone());

    let persistent_id = headless_persistent_id(
        resumed_session_id.as_deref(),
        config.session_id(),
        std::env::var("STAR_HEADLESS_SESSION").ok().as_deref(),
    );
    report.persistence_requested = persistent_id.is_some();
    let lease = match &resumed_session {
        Some(resolved) => Some(resolved._lease.clone()),
        None => persistent_id
            .as_deref()
            .map(crate::utils::session_manager::acquire_session_lease)
            .transpose()
            .map_err(|error| -> Box<dyn std::error::Error> { error })?,
    };
    let project_root = config.target_dir().clone();
    let mut agent = crate::agent::StarAgent::new_with_provider(
        api_key,
        model,
        base_url,
        Some(max_tool_rounds),
        is_openai_compatible,
        Some(config),
        provider_id,
    )
    .await
    .map_err(|e| e as Box<dyn std::error::Error>)?;

    if let Some(resolved) = resumed_session.as_ref() {
        let messages = crate::utils::session_manager::agent_messages_for_restore(&resolved.session);
        let pending_local_context = resolved
            .session
            .pending_local_context
            .clone()
            .unwrap_or_default();
        agent.replace_session_context(messages, pending_local_context);
    }

    if let Some(lease) = lease {
        agent.adopt_session_lease(lease);
    }
    let interrupt = session.get_or_init(tokio::sync::Notify::new);
    // MCP 挂了不该让整个 headless 运行失败（用户可能根本没配 MCP），但完全
    // 吞掉会让"工具突然不可用"无法排查——把失败记进 agent.log 并在输出里提示。
    let init = tokio::select! {
        biased;
        _ = interrupt.notified() => {
            agent.abort();
            return Err(headless_cancelled());
        }
        init = agent.initialize_mcp() => init,
    };
    if let Err(e) = init {
        let msg = format!(
            "[MCP] headless 初始化失败（继续运行，MCP 工具将不可用）: {}",
            e
        );
        crate::utils::logging::append_agent_log_line(&msg);
        eprintln!("MCP 初始化失败（已忽略，MCP 工具不可用）: {}", e);
    }

    let hook_once_ledger = agent.hook_once_ledger();
    let abort = agent.abort_handle();
    report.model = agent.get_client().model.clone();
    report.usage = restored_usage.clone();
    let outcome = run_headless_with_hooks(
        &project_root,
        prompt,
        &hook_once_ledger,
        &abort,
        interrupt,
        |note| eprintln!("{note}"),
        async {
            // `stream-json` 走自己的路径：边跑边把事件吐出去，而不是等整轮跑完。
            //
            // 这条路径必须**先于**下面的非流式分支分流 —— 非流式那条会把除最终
            // 助手正文以外的事件全丢掉（`Agent::run` 的 `_ => {}`），正是 stream-json
            // 要提供的东西。
            if matches!(output_format, HeadlessOutputFormat::StreamJson) {
                return run_headless_stream_json(
                    &mut agent,
                    prompt,
                    resumed_session_id.as_deref(),
                    &mut snapshot_history,
                    report,
                )
                .await;
            }

            let approval_bus = agent.runtime_message_bus();
            let unchecked_before = approval_bus
                .as_ref()
                .map(|bus| bus.unchecked_action_count())
                .unwrap_or(0);
            snapshot_history.push(ChatEntry::user(prompt));
            let (chat_entries, latest_usage) = agent
                .process_user_message_with_usage(prompt)
                .await
                .map_err(|e| e as Box<dyn std::error::Error>)?;
            snapshot_history.extend(chat_entries.iter().cloned());
            report.usage = latest_usage.or(restored_usage);
            if abort.load(Ordering::SeqCst) {
                return Err(headless_cancelled());
            }

            match output_format {
                HeadlessOutputFormat::Jsonl => {
                    for entry in &chat_entries {
                        println!("{}", serde_json::to_string(entry)?);
                    }
                }
                // `StreamJson` 在上面就分流走了 —— 到这里说明控制流出错了。
                HeadlessOutputFormat::StreamJson => {
                    eprintln!("internal error: stream-json should have been handled earlier");
                }
                HeadlessOutputFormat::Text => {
                    let mut has_assistant = false;
                    for entry in &chat_entries {
                        if entry.entry_type == crate::types::ChatEntryType::Assistant
                            && !entry.content.trim().is_empty()
                        {
                            if has_assistant {
                                println!();
                            }
                            println!("{}", entry.content);
                            has_assistant = true;
                        }
                    }

                    if !has_assistant {
                        for entry in &chat_entries {
                            if !entry.content.trim().is_empty() {
                                println!("{}", entry.content);
                            }
                        }
                    }
                }
            }

            let unchecked = approval_bus
                .as_ref()
                .map(|bus| {
                    bus.unchecked_action_count()
                        .saturating_sub(unchecked_before)
                })
                .unwrap_or(0);
            if unchecked > 0 {
                return Err(crate::core::i18n::t1("ui.confirm.headless_unchecked")
                    .replace("{count}", &unchecked.to_string())
                    .into());
            }
            Ok(())
        },
    )
    .await;
    // headless 退出前取消仍在运行的后台子代理并做短暂清理，避免无主后台任务与残留请求。
    agent.shutdown_background_subagents(2000).await;
    // 该 agent 不再复用，唤醒最后一轮仍在轮询共享标志的 watcher。
    agent.abort();
    report.task_is_error = Some(outcome.is_err());
    if let Some(id) = persistent_id.as_deref() {
        let saved = agent
            .save_owned_session(id, &snapshot_history, report.usage.clone())
            .await;
        return finish_headless_persistence(report, id, saved, outcome);
    }
    outcome
}

/// 所有输出格式共用唯一会话身份；不再以秒级时间戳生成文件名。
fn headless_persistent_id(
    resumed: Option<&str>,
    unique_id: &str,
    setting: Option<&str>,
) -> Option<String> {
    resumed.map(str::to_owned).or_else(|| {
        setting
            .filter(|value| {
                !matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "off"
                )
            })
            .map(|_| format!("headless-{unique_id}"))
    })
}

fn finish_headless_persistence(
    report: &mut HeadlessReport,
    id: &str,
    saved: Result<(), String>,
    outcome: Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    match saved {
        Ok(()) => {
            report.session_id = Some(id.to_owned());
            outcome
        }
        Err(error) => {
            report.session_id = None;
            report.persistence_error = Some(error.clone());
            let detail = match outcome {
                Ok(()) => format!("Session persistence failed: {error}"),
                Err(task) => format!("{task}; session persistence failed: {error}"),
            };
            Err(detail.into())
        }
    }
}

/// 已启动的 agent 流背后有独立任务；中断时仍须驱动它交还上下文和用量。
/// 预检阶段则尚无 agent 任务，可以直接中断并跳过 AfterAgent。
async fn run_headless_with_hooks<F>(
    project_root: &std::path::Path,
    prompt: &str,
    ledger: &crate::core::hooks::runner::OnceLedger,
    abort: &AtomicBool,
    interrupt: &tokio::sync::Notify,
    mut note: impl FnMut(String),
    run: F,
) -> Result<(), Box<dyn std::error::Error>>
where
    F: std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>,
{
    use crate::runtime::hooks;
    let root = Some(project_root);
    let preflight = tokio::select! {
        biased;
        _ = interrupt.notified() => None,
        summary = async {
            hooks::run_session_start(root, ledger).await;
            hooks::run_preflight_hooks(root, prompt, ledger).await
        } => Some(summary),
    };
    let mut entered = false;
    let mut outcome = if let Some(summary) = preflight {
        summary.assistant_notes.into_iter().for_each(&mut note);
        if summary.blocking_failures.is_empty() {
            entered = true;
            tokio::pin!(run);
            tokio::select! {
                biased;
                _ = interrupt.notified() => {
                    abort.store(true, Ordering::SeqCst);
                    ledger.cancel_background();
                    run.await
                }
                result = &mut run => result,
            }
        } else {
            Err(format!(
                "Request blocked due to failing blocking hooks:\n- {}",
                summary.blocking_failures.join("\n- ")
            )
            .into())
        }
    } else {
        abort.store(true, Ordering::SeqCst);
        Err(headless_cancelled())
    };

    if !entered || abort.load(Ordering::SeqCst) {
        ledger.take_notes().into_iter().for_each(&mut note);
        ledger.cancel_pending().await;
    }
    if entered {
        tokio::select! {
            biased;
            _ = interrupt.notified() => {
                abort.store(true, Ordering::SeqCst);
                ledger.take_notes().into_iter().for_each(&mut note);
                ledger.cancel_pending().await;
            }
            notes = hooks::run_after_agent_hooks(root, prompt, ledger) => {
                notes.into_iter().for_each(&mut note);
            }
        }
    }
    let reason = if abort.load(Ordering::SeqCst) {
        outcome = Err(headless_cancelled());
        "cancelled"
    } else if !entered {
        "hook_blocking_failure"
    } else if outcome.is_err() {
        "error"
    } else {
        "completed"
    };
    hooks::run_session_end(root, reason, ledger)
        .await
        .into_iter()
        .for_each(note);
    outcome
}

#[cfg(all(test, unix))]
mod headless_hook_tests {
    use super::*;
    use crate::core::hooks::runner::OnceLedger;
    use crate::core::hooks::store::{save_store, HookStore, ManagedHook, ManagedHookEvent};

    async fn install_lifecycle_hooks(root: &std::path::Path, blocked: bool) {
        // 项目级 `.star/hooks.json` 默认拒绝：测试夹具显式信任该临时目录。
        crate::core::config::trusted_folders::mark_dir_trusted_for_test(root);
        let mut hooks: Vec<ManagedHook> = [
            ManagedHookEvent::SessionStart,
            ManagedHookEvent::UserPromptSubmit,
            ManagedHookEvent::BeforeAgent,
            ManagedHookEvent::AfterAgent,
            ManagedHookEvent::SessionEnd,
        ]
        .into_iter()
        .map(|event| {
            let stop = blocked && event == ManagedHookEvent::UserPromptSubmit;
            serde_json::from_value::<ManagedHook>(serde_json::json!({
                "name": event.as_str(), "event": event,
                "command": if stop {
                    "printf '%s\\n' \"$STAR_HOOK_EVENT\" >> lifecycle.log; printf '%s' '{\"continue\":false,\"stopReason\":\"denied\"}'"
                } else if event == ManagedHookEvent::SessionEnd {
                    r#"printf '%s\n' "$STAR_HOOK_EVENT" >> lifecycle.log; printf '%s' "$STAR_HOOK_STOP_REASON" > reason; printf '%s' '{"systemMessage":"end"}'"#
                } else if event == ManagedHookEvent::AfterAgent {
                    r#"printf '%s\n' "$STAR_HOOK_EVENT" >> lifecycle.log; printf '%s' '{"systemMessage":"after"}'"#
                } else {
                    "printf '%s\\n' \"$STAR_HOOK_EVENT\" >> lifecycle.log"
                },
                "timeout_secs": 5, "blocking": false, "enabled": true,
                "created_at": 0, "updated_at": 0
            }))
            .unwrap()
        })
        .collect();
        hooks.push(
            serde_json::from_value(serde_json::json!({
                "name": "background", "event": "SessionStart", "command": "sleep 30",
                "timeout_secs": 30, "blocking": false, "async": true, "enabled": true,
                "created_at": 0, "updated_at": 0
            }))
            .unwrap(),
        );
        save_store(root, &HookStore { hooks }).await.unwrap();
    }

    #[tokio::test]
    async fn headless_lifecycle_runs_once_for_each_format_and_cleans_up_on_error() {
        for output_format in [
            HeadlessOutputFormat::Jsonl,
            HeadlessOutputFormat::Text,
            HeadlessOutputFormat::StreamJson,
        ] {
            for fail in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                install_lifecycle_hooks(directory.path(), false).await;
                let ledger = OnceLedger::new();
                let mut notes = Vec::new();
                let mut report = HeadlessReport {
                    model: "gpt-4o".to_string(),
                    ..HeadlessReport::default()
                };
                let result = run_headless_with_hooks(
                    directory.path(),
                    "prompt",
                    &ledger,
                    &AtomicBool::new(false),
                    &tokio::sync::Notify::new(),
                    |note| notes.push(note),
                    async {
                        assert!(ledger.has_background());
                        ledger.defer_note("model".into());
                        report.observe(&crate::agent::messaging::AgentEvent::StatsUpdate {
                            token_usage: Some(StarUsage {
                                total_tokens: 42,
                                ..Default::default()
                            }),
                        });
                        report.observe(&crate::agent::messaging::AgentEvent::StatsUpdate {
                            token_usage: None,
                        });
                        let events =
                            std::fs::read_to_string(directory.path().join("lifecycle.log"))
                                .unwrap();
                        assert_eq!(
                            events.lines().collect::<Vec<_>>(),
                            ["SessionStart", "UserPromptSubmit", "BeforeAgent"]
                        );
                        if fail {
                            Err("provider failed".into())
                        } else {
                            Ok(())
                        }
                    },
                )
                .await;
                assert_eq!(result.is_err(), fail);
                assert_eq!(notes, ["model", "after", "end"]);
                assert_eq!(
                    std::fs::read_to_string(directory.path().join("reason")).unwrap(),
                    if fail { "error" } else { "completed" }
                );
                let mut lines = Vec::new();
                report.finish(&output_format, &result, |line| lines.push(line));
                if matches!(output_format, HeadlessOutputFormat::StreamJson) {
                    assert_eq!(lines.len(), if fail { 2 } else { 1 });
                    if fail {
                        assert_eq!(lines[0]["type"], "error");
                        assert_eq!(lines[0]["content"], "provider failed");
                    }
                    let last = lines.last().unwrap();
                    assert_eq!(last["type"], "result");
                    assert_eq!(last["is_error"], fail);
                    assert_eq!(last["usage"]["total_tokens"], 42);
                    assert!(last["cost_usd"].is_number());
                } else {
                    assert!(lines.is_empty());
                }
                let events =
                    std::fs::read_to_string(directory.path().join("lifecycle.log")).unwrap();
                assert_eq!(
                    events.lines().collect::<Vec<_>>(),
                    [
                        "SessionStart",
                        "UserPromptSubmit",
                        "BeforeAgent",
                        "AfterAgent",
                        "SessionEnd"
                    ]
                );
                assert!(!ledger.has_background());
                assert!(ledger.drain_results_since(0).is_empty());
            }
        }
    }

    #[test]
    fn headless_report_does_not_repeat_a_streamed_error() {
        let mut report = HeadlessReport::default();
        report.observe(&crate::agent::messaging::AgentEvent::Error("failed".into()));
        let mut lines = Vec::new();
        report.finish(
            &HeadlessOutputFormat::StreamJson,
            &Err("failed".into()),
            |line| lines.push(line),
        );
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["type"], "result");
        assert_eq!(lines[0]["error"], "failed");
        assert_eq!(lines[0]["is_error"], true);
    }

    #[tokio::test]
    async fn headless_interrupt_drains_agent_and_keeps_usage_before_session_end() {
        let directory = tempfile::tempdir().unwrap();
        install_lifecycle_hooks(directory.path(), false).await;
        let ledger = OnceLedger::new();
        let abort = AtomicBool::new(false);
        let interrupt = tokio::sync::Notify::new();
        let mut report = HeadlessReport::default();
        let mut notes = Vec::new();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_headless_with_hooks(
                directory.path(),
                "prompt",
                &ledger,
                &abort,
                &interrupt,
                |note| notes.push(note),
                async {
                    assert!(ledger.has_background());
                    interrupt.notify_one();
                    while !abort.load(Ordering::SeqCst) {
                        tokio::task::yield_now().await;
                    }
                    ledger.wait_for_background().await;
                    ledger.defer_note("drained".into());
                    report.observe(&crate::agent::messaging::AgentEvent::StatsUpdate {
                        token_usage: Some(StarUsage {
                            total_tokens: 17,
                            ..Default::default()
                        }),
                    });
                    Ok(())
                },
            ),
        )
        .await
        .expect("interrupt did not drain the agent");
        assert!(result.is_err());
        assert_eq!(notes, ["drained", "after", "end"]);
        assert_eq!(
            std::fs::read_to_string(directory.path().join("reason")).unwrap(),
            "cancelled"
        );
        let events = std::fs::read_to_string(directory.path().join("lifecycle.log")).unwrap();
        assert_eq!(
            events.lines().collect::<Vec<_>>(),
            [
                "SessionStart",
                "UserPromptSubmit",
                "BeforeAgent",
                "AfterAgent",
                "SessionEnd"
            ]
        );
        assert!(!ledger.has_background());
        assert!(ledger.drain_results_since(0).is_empty());
        let mut lines = Vec::new();
        report.finish(&HeadlessOutputFormat::StreamJson, &result, |line| {
            lines.push(line)
        });
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["type"], "error");
        assert_eq!(lines[1]["type"], "result");
        assert_eq!(lines[1]["is_error"], true);
        assert_eq!(lines[1]["usage"]["total_tokens"], 17);
    }

    #[tokio::test]
    async fn headless_blocked_preflight_skips_agent_and_drains_stop_results() {
        let directory = tempfile::tempdir().unwrap();
        install_lifecycle_hooks(directory.path(), true).await;
        let ledger = OnceLedger::new();
        let result = run_headless_with_hooks(
            directory.path(),
            "blocked",
            &ledger,
            &AtomicBool::new(false),
            &tokio::sync::Notify::new(),
            |_| {},
            async { panic!("blocked request reached agent") },
        )
        .await;
        assert!(result.as_ref().unwrap_err().to_string().contains("denied"));
        assert_eq!(
            std::fs::read_to_string(directory.path().join("reason")).unwrap(),
            "hook_blocking_failure"
        );
        let mut lines = Vec::new();
        HeadlessReport::default().finish(&HeadlessOutputFormat::StreamJson, &result, |line| {
            lines.push(line)
        });
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["type"], "error");
        assert_eq!(lines[1]["type"], "result");
        assert_eq!(lines[1]["error"], lines[0]["content"]);
        assert!(lines[1]["error"].as_str().unwrap().contains("denied"));
        let events = std::fs::read_to_string(directory.path().join("lifecycle.log")).unwrap();
        assert_eq!(
            events.lines().collect::<Vec<_>>(),
            ["SessionStart", "UserPromptSubmit", "SessionEnd"]
        );
        assert!(ledger.drain_results_since(0).is_empty());
        assert!(!ledger.has_background());
    }
}

#[cfg(test)]
mod early_subcommand_exit_tests {
    use super::*;
    use crate::commands::mcp::McpCommand;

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

    struct RestoreCwd(std::path::PathBuf);

    impl Drop for RestoreCwd {
        fn drop(&mut self) {
            let _ = crate::core::utils::paths::set_current_dir(&self.0);
        }
    }

    /// 隔离配置目录到工作树 target 下，避免读写本机 ~/.star。
    fn isolated_config_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("entry-{}-{}", tag, std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp config dir");
        dir
    }

    #[test]
    fn early_subcommand_exit_code_is_zero_on_success() {
        assert_eq!(early_subcommand_exit_code(&Ok(())), 0);
    }

    #[test]
    fn early_subcommand_exit_code_is_nonzero_on_failure() {
        let code = early_subcommand_exit_code(&Err("mcp failed".to_string()));
        assert_ne!(code, 0);
        assert_eq!(code, 1);
    }

    /// MCP 子命令失败必须映射为非 0 退出码；用真实命令执行路径验证。
    #[tokio::test]
    async fn failing_mcp_command_maps_to_nonzero_exit_code() {
        let config_dir = isolated_config_dir("mcp-exit-fail");
        let _config_guard = EnvGuard::set("STAR_CONFIG_DIR", Some(config_dir.as_os_str()));
        let _log_guard = EnvGuard::set("STAR_LOG_ENABLED", Some(std::ffi::OsStr::new("0")));

        let result = crate::commands::mcp::execute_mcp_command(McpCommand::Add {
            name: "bad".to_string(),
            transport: "stdio".to_string(),
            command: None,
            args: None,
            url: None,
            env: Vec::new(),
            disabled: false,
        })
        .await;

        let err = result.expect_err("stdio without --command must fail");
        let mapped: Result<(), String> = Err(err.to_string());
        assert_ne!(early_subcommand_exit_code(&mapped), 0);
        let _ = std::fs::remove_dir_all(&config_dir);
    }

    /// MCP 子命令成功必须映射为 0 退出码；在空项目目录里 `list` 是成功的。
    #[tokio::test]
    async fn succeeding_mcp_command_maps_to_zero_exit_code() {
        let project = tempfile::tempdir().expect("temp project");
        let config_dir = isolated_config_dir("mcp-exit-ok");
        let _restore = RestoreCwd(std::env::current_dir().expect("cwd"));
        crate::core::utils::paths::set_current_dir(project.path()).expect("enter project");
        let _config_guard = EnvGuard::set("STAR_CONFIG_DIR", Some(config_dir.as_os_str()));
        let _log_guard = EnvGuard::set("STAR_LOG_ENABLED", Some(std::ffi::OsStr::new("0")));

        let result = crate::commands::mcp::execute_mcp_command(McpCommand::List).await;
        let mapped: Result<(), String> = result.map(|_| ()).map_err(|e| e.to_string());
        assert_eq!(early_subcommand_exit_code(&mapped), 0);
        let _ = std::fs::remove_dir_all(&config_dir);
    }
}

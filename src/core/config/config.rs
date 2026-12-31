use crate::core::config::config_types::*;
use crate::core::config::runtime_services::RuntimeServices;
use crate::core::config::storage::Storage;
use crate::core::config::trusted_folders::TrustedFolders;
use crate::core::policy::ApprovalMode;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const DEFAULT_TRUNCATE_TOOL_OUTPUT_THRESHOLD: usize = 4_000_000;
pub const DEFAULT_TRUNCATE_TOOL_OUTPUT_LINES: usize = 1000;

#[derive(Clone)]
pub struct Config {
    pub(crate) session_id: String,
    pub(crate) resume_session: bool,
    pub(crate) sandbox: Option<SandboxConfig>,
    /// 克隆配置、UI 与 Bash 共享；不是进程级全局开关。
    pub session_sandbox: crate::core::sandbox::session::SessionSandbox,
    pub(crate) target_dir: PathBuf,
    /// 会话切目录后的 hook 根；共享 runner 读取同一值，每次任务启动时冻结。
    session_hook_root: Arc<std::sync::RwLock<PathBuf>>,
    /// hooks `once` 的会话账本。`Config::clone` 共享同一份（同会话内只跑一次）；
    /// 子代理派生配置必须调用 `reset_hook_once_ledger` 换成独立账本。
    pub(crate) hook_once_ledger: crate::core::hooks::runner::OnceLedger,
    pub(crate) debug_mode: bool,
    pub(crate) question: Option<String>,
    pub(crate) core_tools: Option<Vec<String>>,
    pub(crate) subagent_lifecycle: Option<Arc<crate::agent::hooks::SubagentLifecycle>>,
    pub(crate) subagent_hooks: Vec<crate::core::hooks::store::ManagedHook>,
    /// 子代理真实运行目录；仅 worktree 隔离时设置。
    pub(crate) agent_working_dir: Option<PathBuf>,
    /// 会话级 Bash 环境快照、跨命令 cwd 与 hook 持久化环境变量状态。
    pub(crate) shell_session: Arc<crate::core::tools::shell_env::ShellSessionState>,
    pub(crate) allowed_tools: Option<Vec<String>>,
    pub(crate) exclude_tools: Option<Vec<String>>,
    pub(crate) tool_discovery_command: Option<String>,
    pub(crate) tool_call_command: Option<String>,
    pub(crate) mcp_server_command: Option<String>,
    pub(crate) mcp_servers: Option<HashMap<String, MCPServerConfig>>,
    pub(crate) mcp_enabled: bool,
    pub(crate) allowed_mcp_servers: Vec<String>,
    pub(crate) blocked_mcp_servers: Vec<String>,
    pub(crate) allowed_environment_variables: Vec<String>,
    pub(crate) blocked_environment_variables: Vec<String>,
    pub(crate) enable_environment_variable_redaction: bool,
    pub(crate) user_memory: String,
    pub star_md_file_count: usize,
    pub star_md_file_paths: Vec<String>,
    pub(crate) show_memory_usage: bool,
    pub(crate) accessibility: AccessibilitySettings,
    pub(crate) telemetry_settings: TelemetrySettings,
    pub(crate) usage_statistics_enabled: bool,
    pub(crate) checkpointing: bool,
    pub(crate) proxy: Option<String>,
    pub(crate) cwd: PathBuf,
    pub(crate) bug_command: Option<BugCommandSettings>,
    pub(crate) model: String,
    pub(crate) active_model: String,
    pub(crate) max_session_turns: i32,
    pub(crate) list_sessions: bool,
    pub(crate) delete_session: Option<String>,
    pub(crate) list_extensions: bool,
    pub(crate) enabled_extensions: Vec<String>,
    pub(crate) enable_extension_reloading: bool,
    pub(crate) no_browser: bool,
    pub(crate) summarize_tool_output: Option<HashMap<String, SummarizeToolOutputSettings>>,
    pub(crate) folder_trust: bool,
    pub(crate) ide_mode: bool,
    pub(crate) load_memory_from_include_directories: bool,
    pub(crate) import_format: ImportFormat,
    pub(crate) discovery_max_dirs: usize,
    pub(crate) compression_threshold: Option<f64>,
    /// 用户明确配置的容量；`None` 表示保留 Auto 语义。
    pub(crate) configured_context_window: Option<u32>,
    /// 为尚未迁移的旧调用点保留的数值回退，不是会话策略的权威来源。
    pub(crate) context_window: usize,
    pub(crate) interactive: bool,
    pub(crate) pty_info: String,
    pub(crate) trusted_folder: Option<bool>,
    pub(crate) use_ripgrep: bool,
    pub(crate) enable_interactive_shell: bool,
    pub(crate) skip_next_speaker_check: bool,
    pub(crate) extension_management: bool,
    pub(crate) enable_prompt_completion: bool,
    pub(crate) truncate_tool_output_threshold: usize,
    pub(crate) truncate_tool_output_lines: usize,
    pub(crate) enable_tool_output_truncation: bool,
    pub(crate) initialized: bool,
    pub(crate) storage: Storage,
    pub(crate) use_write_todos: bool,
    pub(crate) output_settings: OutputSettings,
    pub(crate) codebase_investigator_settings: CodebaseInvestigatorSettings,
    pub(crate) introspection_agent_settings: IntrospectionAgentSettings,
    pub(crate) continue_on_failed_api_call: bool,
    pub(crate) retry_fetch_errors: bool,
    pub(crate) enable_shell_output_efficiency: bool,
    pub(crate) shell_tool_inactivity_timeout: u64,
    pub(crate) fake_responses: Option<String>,
    pub(crate) record_responses: Option<String>,
    pub(crate) disable_bypass_mode: bool,
    pub(crate) pending_include_directories: Vec<String>,
    pub(crate) enable_hooks: bool,
    pub(crate) hooks: Option<HashMap<String, Vec<HookDefinition>>>,
    pub(crate) project_hooks: Option<HashMap<String, Vec<HookDefinition>>>,
    pub(crate) disabled_hooks: Vec<String>,
    pub(crate) preview_features: Option<bool>,
    pub(crate) enable_agents: bool,
    pub(crate) skills_support: bool,
    pub(crate) disabled_skills: Vec<String>,
    pub(crate) experimental_jit_context: bool,
    pub(crate) file_filtering: FileFiltering,
    pub recursion_depth: usize,
    /// 子代理运行类型；用于选择专用提示，不随共享注册表串到其他代理。
    pub(crate) subagent_type: Option<crate::core::agents::SubagentType>,
    /// 子代理搜索广度；Explorer 的工具预算按档位配置，其他类型忽略。
    pub(crate) subagent_search_breadth: Option<crate::core::agents::SearchBreadth>,
    /// 本 agent 在消息 hub 里的身份（mailbox 键）。
    ///
    /// `None` = lead（主 agent，hub 侧固定身份 `"lead"`）。runner 派生
    /// 子 agent 时在这里填子 agent 的身份（`agent-xxxx` / name），
    /// `SendMessage` 工具据此确认发件人，worker 才不用老老实实自报家门。
    /// 设计文档：`docs/03-agent-messaging.md` §4/§6 Phase 3/4。
    pub agent_identity: Option<String>,
    /// 当前子代理回合由 fork Skill 注入的免确认工具集合。
    ///
    /// 这是 child-local 的配置快照；不能放进共享 PolicyEngine 的普通回合
    /// grant，否则 agent_run 清理下一条消息时会误清或串到父/兄弟代理。
    pub(crate) child_skill_allowed_tools: Vec<String>,
    /// `-p` 单次执行（headless）：没有 UI 订阅确认总线。
    pub headless: bool,
    pub policy_engine_approval_mode: ApprovalMode,
    pub runtime_services: Option<Arc<RuntimeServices>>,
    pub trusted_folders_manager: Option<TrustedFolders>,
}

impl Config {
    pub fn new(params: ConfigParameters) -> Self {
        let storage = Storage::new(params.target_dir.clone());
        let trusted_folders_manager = TrustedFolders::new().ok();
        // `permissions` 段的托管开关（`disableBypassPermissionsMode`）。
        // 这里只取这一个布尔 —— defaultMode 的解析在 main.rs 的启动路径，
        // 两处各读各的，合流点在下面的 `policy_engine_approval_mode`。
        let settings_permissions =
            crate::core::policy::SettingsPermissions::from_project(storage.project_root_ref());
        let shell_session = crate::core::tools::shell_env::ShellSessionState::new(
            &params.target_dir,
            if params.session_id.trim().is_empty() {
                "default"
            } else {
                &params.session_id
            },
        );
        let hook_once_ledger = crate::core::hooks::runner::OnceLedger::new();
        hook_once_ledger.bind_shell_session(shell_session.clone());

        Self {
            trusted_folders_manager,
            session_id: params.session_id,
            resume_session: params.resume_session,
            sandbox: params.sandbox,
            session_sandbox: Default::default(),
            session_hook_root: Arc::new(std::sync::RwLock::new(params.target_dir.clone())),
            target_dir: params.target_dir,
            debug_mode: params.debug_mode,
            question: params.question,
            core_tools: params.core_tools,
            subagent_lifecycle: None,
            subagent_hooks: Vec::new(),
            agent_working_dir: None,
            shell_session,
            allowed_tools: params.allowed_tools,
            exclude_tools: params.exclude_tools,
            tool_discovery_command: params.tool_discovery_command,
            tool_call_command: params.tool_call_command,
            mcp_server_command: params.mcp_server_command,
            mcp_servers: params.mcp_servers,
            mcp_enabled: params.mcp_enabled.unwrap_or(true),
            allowed_mcp_servers: params.allowed_mcp_servers.unwrap_or_default(),
            blocked_mcp_servers: params.blocked_mcp_servers.unwrap_or_default(),
            allowed_environment_variables: params.allowed_environment_variables.unwrap_or_default(),
            blocked_environment_variables: params.blocked_environment_variables.unwrap_or_default(),
            enable_environment_variable_redaction: params
                .enable_environment_variable_redaction
                .unwrap_or(false),
            user_memory: params.user_memory.unwrap_or_default(),
            star_md_file_count: params.star_md_file_count.unwrap_or(0),
            star_md_file_paths: params.star_md_file_paths.unwrap_or_default(),
            show_memory_usage: params.show_memory_usage.unwrap_or(false),
            accessibility: params.accessibility.unwrap_or_default(),
            telemetry_settings: params.telemetry.unwrap_or_default(),
            usage_statistics_enabled: params.usage_statistics_enabled.unwrap_or(true),
            checkpointing: params.checkpointing.unwrap_or(false),
            proxy: params.proxy,
            cwd: params.cwd,
            bug_command: params.bug_command,
            model: params.model.clone(),
            active_model: params.model,
            max_session_turns: params.max_session_turns.unwrap_or(-1),
            list_sessions: params.list_sessions.unwrap_or(false),
            delete_session: params.delete_session,
            list_extensions: params.list_extensions.unwrap_or(false),
            enabled_extensions: params.enabled_extensions.unwrap_or_default(),
            enable_extension_reloading: params.enable_extension_reloading.unwrap_or(false),
            no_browser: params.no_browser.unwrap_or(false),
            summarize_tool_output: params.summarize_tool_output,
            folder_trust: params.folder_trust.unwrap_or(false),
            ide_mode: params.ide_mode.unwrap_or(false),
            load_memory_from_include_directories: params
                .load_memory_from_include_directories
                .unwrap_or(false),
            import_format: params.import_format.unwrap_or(ImportFormat::Tree),
            discovery_max_dirs: params.discovery_max_dirs.unwrap_or(200),
            compression_threshold: params.compression_threshold,
            configured_context_window: params
                .context_window
                .and_then(|tokens| u32::try_from(tokens).ok())
                .filter(|tokens| *tokens > 0),
            context_window: params.context_window.unwrap_or(
                std::env::var("STAR_CONTEXT_WINDOW")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(200_000),
            ),
            interactive: params.interactive.unwrap_or(false),
            pty_info: params
                .pty_info
                .unwrap_or_else(|| "child_process".to_string()),
            trusted_folder: params.trusted_folder,
            use_ripgrep: params.use_ripgrep.unwrap_or(true),
            enable_interactive_shell: params.enable_interactive_shell.unwrap_or(false),
            skip_next_speaker_check: params.skip_next_speaker_check.unwrap_or(true),
            extension_management: params.extension_management.unwrap_or(true),
            enable_prompt_completion: params.enable_prompt_completion.unwrap_or(false),
            truncate_tool_output_threshold: params
                .truncate_tool_output_threshold
                .unwrap_or(DEFAULT_TRUNCATE_TOOL_OUTPUT_THRESHOLD),
            truncate_tool_output_lines: params
                .truncate_tool_output_lines
                .unwrap_or(DEFAULT_TRUNCATE_TOOL_OUTPUT_LINES),
            enable_tool_output_truncation: params.enable_tool_output_truncation.unwrap_or(true),
            initialized: false,
            storage,
            use_write_todos: params.use_write_todos.unwrap_or(true),
            output_settings: params.output.unwrap_or_default(),
            codebase_investigator_settings: params.codebase_investigator_settings.unwrap_or(
                CodebaseInvestigatorSettings {
                    enabled: Some(true),
                    max_num_turns: Some(10),
                    max_time_minutes: Some(3),
                    thinking_budget: None,
                    model: None,
                },
            ),
            introspection_agent_settings: params.introspection_agent_settings.unwrap_or(
                IntrospectionAgentSettings {
                    enabled: Some(false),
                },
            ),
            continue_on_failed_api_call: params.continue_on_failed_api_call.unwrap_or(true),
            retry_fetch_errors: params.retry_fetch_errors.unwrap_or(false),
            enable_shell_output_efficiency: params.enable_shell_output_efficiency.unwrap_or(true),
            shell_tool_inactivity_timeout: params.shell_tool_inactivity_timeout.unwrap_or(120)
                * 1000,
            fake_responses: params.fake_responses,
            record_responses: params.record_responses,
            disable_bypass_mode: params.disable_bypass_mode.unwrap_or(false),
            pending_include_directories: vec![],
            enable_hooks: params.enable_hooks.unwrap_or(false),
            hooks: params.hooks,
            project_hooks: params.project_hooks,
            disabled_hooks: vec![],
            preview_features: params.preview_features,
            enable_agents: params.enable_agents.unwrap_or(false),
            skills_support: params.skills_support.unwrap_or(true),
            disabled_skills: params.disabled_skills.unwrap_or_default(),
            experimental_jit_context: params.experimental_jit_context.unwrap_or(false),
            file_filtering: params.file_filtering.unwrap_or(FileFiltering {
                respect_git_ignore: Some(true),
                respect_star_ignore: Some(true),
                enable_recursive_file_search: Some(true),
                disable_fuzzy_search: Some(false),
            }),
            recursion_depth: params.recursion_depth.unwrap_or(0),
            subagent_type: None,
            subagent_search_breadth: None,
            agent_identity: None,
            child_skill_allowed_tools: Vec::new(),
            headless: params.headless.unwrap_or(false),
            // 默认档位是 auto（auto 模式）。但 auto 免确认写操作，
            // 受信任检查约束：不受信任的目录退回 default，否则"文件夹信任"这道闸门
            // 会被默认档位从后门绕过。
            policy_engine_approval_mode: {
                let mut mode = params.approval_mode.unwrap_or(ApprovalMode::Auto);
                let folder_trust = params.folder_trust.unwrap_or(false);
                let trusted = params.trusted_folder.unwrap_or(false);
                if folder_trust && !trusted {
                    mode = ApprovalMode::Default;
                }
                // `permissions.disableBypassPermissionsMode: "disable"`：
                // 设置写了就压过 CLI flag 和 `defaultMode` —— 这是托管的硬锁，
                // 能被启动 flag 绕过的话就等于没锁。
                if (params.disable_bypass_mode.unwrap_or(false)
                    || settings_permissions.disable_bypass_permissions_mode)
                    && mode == ApprovalMode::BypassPermissions
                {
                    mode = ApprovalMode::Default;
                }
                mode
            },
            runtime_services: None,
            hook_once_ledger,
        }
    }

    /// 子代理派生配置专用：换一份全新的 `once` 账本，使子代理会话独立计数，
    /// 且不污染（也不被）父会话账本影响。
    pub(crate) fn reset_hook_once_ledger(&mut self) {
        self.subagent_lifecycle = None;
        self.session_hook_root = Arc::new(std::sync::RwLock::new(
            self.session_hook_root()
                .unwrap_or_else(|_| self.target_dir.clone()),
        ));
        let shell_root = self
            .agent_working_dir
            .as_deref()
            .unwrap_or(&self.target_dir)
            .to_path_buf();
        let shell_session = crate::core::tools::shell_env::ShellSessionState::new(
            &shell_root,
            &format!("{}-subagent", self.session_id),
        );
        let ledger = crate::core::hooks::runner::OnceLedger::new();
        ledger.bind_shell_session(shell_session.clone());
        self.hook_once_ledger = ledger;
        self.shell_session = shell_session;
    }

    // Getters
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// 当前运行 owner 的 agent 部分：子代理取自身身份，lead 使用 hub 侧固定身份。
    /// 与 `RunId::same_owner` 的 session+agent 语义保持一致。
    pub fn agent_identity_or_lead(&self) -> &str {
        self.agent_identity.as_deref().unwrap_or("lead")
    }

    /// 构造当前配置的统一运行身份。
    pub(crate) fn run_identity(
        &self,
        run_id: impl Into<String>,
        originating_tool_call_id: Option<String>,
    ) -> crate::core::run_identity::RunId {
        crate::core::run_identity::RunId::root(
            run_id,
            self.session_id(),
            self.agent_identity_or_lead(),
            originating_tool_call_id,
        )
    }
    /// 是否通过 `--resume` 选择了已有会话；canonical 上下文由启动器显式安装。
    pub fn is_resume_session(&self) -> bool {
        self.resume_session
    }
    pub fn sandbox(&self) -> Option<&SandboxConfig> {
        self.sandbox.as_ref()
    }
    pub(crate) fn session_hook_root(&self) -> Result<PathBuf, String> {
        self.session_hook_root
            .read()
            .map(|root| root.clone())
            .map_err(|_| "Session hook directory lock poisoned".to_owned())
    }

    pub(crate) fn set_session_hook_root(&self, root: PathBuf) -> Result<(), String> {
        let mut current = self
            .session_hook_root
            .write()
            .map_err(|_| "Session hook directory lock poisoned".to_owned())?;
        *current = root;
        Ok(())
    }

    /// 子代理目录独立于进程 cwd；工具必须重新绑定到这个配置快照。
    pub(crate) async fn rebind_subagent_directory(&mut self, root: PathBuf) -> Result<(), String> {
        self.agent_working_dir = Some(root.clone());
        self.target_dir = root.clone();
        self.cwd = root.clone();
        self.shell_session = crate::core::tools::shell_env::ShellSessionState::new(
            &root,
            &format!("{}-worktree", self.session_id),
        );
        self.hook_once_ledger
            .bind_shell_session(self.shell_session.clone());
        self.storage = Storage::for_worktree(root.clone());
        self.session_hook_root = Arc::new(std::sync::RwLock::new(root));
        // runner 在 SubagentStart 前已换账本；重绑定不能丢失启动上下文。
        let existing = self.runtime_services.clone();
        let bootstrap =
            crate::core::config::runtime_bootstrap::build_runtime_services(self, existing.as_ref())
                .await
                .map_err(|error| {
                    format!("Failed to bind subagent tools to working directory: {error}")
                })?;
        // 工具读取工作树的状态；任务会话快照由 runner 显式写回发起项目。
        self.install_runtime_services(bootstrap.services);
        Ok(())
    }

    pub(crate) fn agent_working_dir(&self) -> &Path {
        self.agent_working_dir
            .as_deref()
            .unwrap_or(&self.target_dir)
    }

    pub fn target_dir(&self) -> &PathBuf {
        &self.target_dir
    }
    pub fn project_root(&self) -> &PathBuf {
        self.storage.project_root_ref()
    }
    pub fn debug_mode(&self) -> bool {
        self.debug_mode
    }
    pub fn question(&self) -> Option<&String> {
        self.question.as_ref()
    }
    pub fn model(&self) -> &str {
        &self.model
    }
    pub fn active_model(&self) -> &str {
        &self.active_model
    }
    pub fn set_model(&mut self, new_model: String) {
        self.model = new_model.clone();
        self.active_model = new_model;
    }
    pub fn set_active_model(&mut self, model: String) {
        if self.active_model != model {
            self.active_model = model;
        }
    }
    pub fn working_dir(&self) -> &PathBuf {
        &self.cwd
    }
    pub fn storage(&self) -> &Storage {
        &self.storage
    }
    pub fn user_memory(&self) -> &str {
        &self.user_memory
    }
    pub fn set_user_memory(&mut self, memory: String) {
        self.user_memory = memory;
    }
    pub fn star_md_file_count(&self) -> usize {
        self.star_md_file_count
    }
    pub fn star_md_file_paths(&self) -> &[String] {
        &self.star_md_file_paths
    }
    pub fn show_memory_usage(&self) -> bool {
        self.show_memory_usage
    }
    pub fn accessibility(&self) -> &AccessibilitySettings {
        &self.accessibility
    }
    pub fn telemetry_enabled(&self) -> bool {
        self.telemetry_settings.enabled.unwrap_or(false)
    }
    pub fn telemetry_log_prompts_enabled(&self) -> bool {
        self.telemetry_settings.log_prompts.unwrap_or(true)
    }
    pub fn usage_statistics_enabled(&self) -> bool {
        self.usage_statistics_enabled
    }
    pub fn checkpointing_enabled(&self) -> bool {
        self.checkpointing
    }
    pub fn proxy(&self) -> Option<&String> {
        self.proxy.as_ref()
    }
    pub fn bug_command(&self) -> Option<&BugCommandSettings> {
        self.bug_command.as_ref()
    }
    pub fn max_session_turns(&self) -> i32 {
        self.max_session_turns
    }
    /// 覆盖循环轮次上限（供 AgentTool 的 `max_rounds` 参数作用于子 Agent）
    pub fn set_max_session_turns(&mut self, turns: i32) {
        self.max_session_turns = turns;
    }
    pub fn list_sessions(&self) -> bool {
        self.list_sessions
    }
    pub fn delete_session(&self) -> Option<&String> {
        self.delete_session.as_ref()
    }
    pub fn list_extensions(&self) -> bool {
        self.list_extensions
    }
    pub fn enabled_extensions(&self) -> &[String] {
        &self.enabled_extensions
    }
    pub fn enable_extension_reloading(&self) -> bool {
        self.enable_extension_reloading
    }
    pub fn no_browser(&self) -> bool {
        self.no_browser
    }
    pub fn summarize_tool_output(&self) -> Option<&HashMap<String, SummarizeToolOutputSettings>> {
        self.summarize_tool_output.as_ref()
    }
    pub fn folder_trust(&self) -> bool {
        self.folder_trust
    }
    pub fn trusted_folder(&self) -> Option<bool> {
        self.trusted_folder
    }
    pub fn ide_mode(&self) -> bool {
        self.ide_mode
    }
    pub fn set_ide_mode(&mut self, value: bool) {
        self.ide_mode = value;
    }
    pub fn load_memory_from_include_directories(&self) -> bool {
        self.load_memory_from_include_directories
    }
    pub fn import_format(&self) -> &ImportFormat {
        &self.import_format
    }
    pub fn discovery_max_dirs(&self) -> usize {
        self.discovery_max_dirs
    }
    pub fn compression_threshold(&self) -> Option<f64> {
        self.compression_threshold
    }
    /// 读取显式配置而不混入模型目录缓存。`None` 保留用户尚未固定容量的 Auto 语义。
    pub fn configured_context_window_selection(
        &self,
    ) -> crate::core::context_policy::ContextWindowSelection {
        self.configured_context_window
            .map(crate::core::context_policy::ContextWindowSelection::Fixed)
            .unwrap_or_default()
    }

    /// 旧调用点的数值配置回退；新会话策略必须使用
    /// [`Self::configured_context_window_selection`]。
    pub fn configured_context_window(&self) -> usize {
        self.context_window
    }

    pub fn context_window(&self) -> usize {
        // 兼容尚未迁移到会话策略的调用点：模型专用上下文窗口仍优先。
        // `Config` 不保存 provider identity，不能在这里模糊匹配别的 gateway 的同名模型。
        if let Some(ctx) =
            crate::agent::model_catalog::get_cached_context_window(None, self.active_model())
        {
            return ctx as usize;
        }
        self.configured_context_window()
    }
    pub fn interactive(&self) -> bool {
        self.interactive
    }
    pub fn use_ripgrep(&self) -> bool {
        self.use_ripgrep
    }
    pub fn enable_interactive_shell(&self) -> bool {
        self.enable_interactive_shell
    }
    pub fn skip_next_speaker_check(&self) -> bool {
        self.skip_next_speaker_check
    }
    pub fn continue_on_failed_api_call(&self) -> bool {
        self.continue_on_failed_api_call
    }
    pub fn retry_fetch_errors(&self) -> bool {
        self.retry_fetch_errors
    }
    pub fn enable_shell_output_efficiency(&self) -> bool {
        self.enable_shell_output_efficiency
    }
    pub fn shell_tool_inactivity_timeout(&self) -> u64 {
        self.shell_tool_inactivity_timeout
    }
    pub fn fake_responses(&self) -> Option<&String> {
        self.fake_responses.as_ref()
    }
    pub fn record_responses(&self) -> Option<&String> {
        self.record_responses.as_ref()
    }
    pub fn enable_hooks(&self) -> bool {
        self.enable_hooks
    }
    pub fn hooks(&self) -> Option<&HashMap<String, Vec<HookDefinition>>> {
        self.hooks.as_ref()
    }
    pub fn project_hooks(&self) -> Option<&HashMap<String, Vec<HookDefinition>>> {
        self.project_hooks.as_ref()
    }
    pub fn disabled_hooks(&self) -> &[String] {
        &self.disabled_hooks
    }
    pub fn preview_features(&self) -> Option<bool> {
        self.preview_features
    }
    pub fn set_preview_features(&mut self, preview_features: bool) {
        if self.preview_features == Some(preview_features) {
            return;
        }
        self.preview_features = Some(preview_features);
        let current_model = self.model.clone();

        if !preview_features && is_preview_model(&current_model) {
            self.set_model(String::new());
        }
    }
    pub fn enable_agents(&self) -> bool {
        self.enable_agents
    }
    pub fn skills_support(&self) -> bool {
        self.skills_support
    }
    pub fn disabled_skills(&self) -> &[String] {
        &self.disabled_skills
    }
    pub fn experimental_jit_context(&self) -> bool {
        self.experimental_jit_context
    }
    pub fn file_filtering(&self) -> &FileFiltering {
        &self.file_filtering
    }
    pub fn approval_mode(&self) -> &ApprovalMode {
        &self.policy_engine_approval_mode
    }
    pub fn set_approval_mode(
        &mut self,
        mode: ApprovalMode,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // 不受信任的目录只允许 default —— auto 免确认写操作，bypassPermissions 连护栏都没有。
        if !self.is_trusted_folder() && mode != ApprovalMode::Default {
            return Err("Cannot enable privileged approval modes in an untrusted folder.".into());
        }
        self.policy_engine_approval_mode = mode;
        Ok(())
    }
    pub fn is_trusted_folder(&self) -> bool {
        if self.folder_trust {
            self.trusted_folder.unwrap_or(false)
        } else {
            true
        }
    }
    pub fn is_bypass_mode_disabled(&self) -> bool {
        self.disable_bypass_mode || !self.is_trusted_folder()
    }

    /// headless（`-p`）下没有 UI 订阅消息总线：需要确认的工具没人应答。
    /// 引擎据此把 `AskUser` 直接判成拒绝，而不是让调用方空等确认超时。
    pub fn is_headless(&self) -> bool {
        self.headless
    }
    pub fn output_format(&self) -> &OutputFormat {
        self.output_settings
            .format
            .as_ref()
            .unwrap_or(&OutputFormat::Text)
    }
    pub fn use_write_todos(&self) -> bool {
        self.use_write_todos
    }
    pub fn enable_tool_output_truncation(&self) -> bool {
        self.enable_tool_output_truncation
    }
    pub fn truncate_tool_output_threshold(&self) -> usize {
        self.truncate_tool_output_threshold
    }
    pub fn truncate_tool_output_lines(&self) -> usize {
        self.truncate_tool_output_lines
    }
    pub fn codebase_investigator_settings(&self) -> &CodebaseInvestigatorSettings {
        &self.codebase_investigator_settings
    }
    pub fn introspection_agent_settings(&self) -> &IntrospectionAgentSettings {
        &self.introspection_agent_settings
    }
    pub fn enable_prompt_completion(&self) -> bool {
        self.enable_prompt_completion
    }
    pub fn is_interactive_shell_enabled(&self) -> bool {
        self.interactive && self.pty_info != "child_process" && self.enable_interactive_shell
    }
    pub fn is_browser_launch_suppressed(&self) -> bool {
        self.no_browser
    }
    pub fn mcp_enabled(&self) -> bool {
        self.mcp_enabled
    }
    pub fn mcp_servers(&self) -> Option<&HashMap<String, MCPServerConfig>> {
        self.mcp_servers.as_ref()
    }
    pub fn allowed_mcp_servers(&self) -> &[String] {
        &self.allowed_mcp_servers
    }
    pub fn blocked_mcp_servers(&self) -> &[String] {
        &self.blocked_mcp_servers
    }
    pub fn allowed_environment_variables(&self) -> &[String] {
        &self.allowed_environment_variables
    }
    pub fn blocked_environment_variables(&self) -> &[String] {
        &self.blocked_environment_variables
    }
    pub fn enable_environment_variable_redaction(&self) -> bool {
        self.enable_environment_variable_redaction
    }
    pub fn core_tools(&self) -> Option<&[String]> {
        self.core_tools.as_deref()
    }
    pub fn allowed_tools(&self) -> Option<&[String]> {
        self.allowed_tools.as_deref()
    }
    pub fn exclude_tools(&self) -> Option<&[String]> {
        self.exclude_tools.as_deref()
    }
    pub fn tool_discovery_command(&self) -> Option<&String> {
        self.tool_discovery_command.as_ref()
    }
    pub fn tool_call_command(&self) -> Option<&String> {
        self.tool_call_command.as_ref()
    }
    pub fn mcp_server_command(&self) -> Option<&String> {
        self.mcp_server_command.as_ref()
    }
    pub fn pending_include_directories(&self) -> &[String] {
        &self.pending_include_directories
    }
    pub fn clear_pending_include_directories(&mut self) {
        self.pending_include_directories.clear();
    }
    pub fn extension_management(&self) -> bool {
        self.extension_management
    }
    pub fn trusted_folders(&self) -> Option<&TrustedFolders> {
        self.trusted_folders_manager.as_ref()
    }
    pub(crate) fn runtime_tool_registry(&self) -> Option<Arc<crate::core::tools::ToolRegistry>> {
        self.runtime_services
            .as_ref()
            .and_then(|services| services.tool_registry())
    }
    pub(crate) fn runtime_message_bus(
        &self,
    ) -> Option<Arc<crate::core::confirmation_bus::MessageBus>> {
        self.runtime_services
            .as_ref()
            .map(|services| services.message_bus())
    }
    pub(crate) fn runtime_mcp_manager(&self) -> Option<Arc<crate::core::mcp::MCPManager>> {
        self.runtime_services
            .as_ref()
            .and_then(|services| services.mcp_manager())
    }
    pub(crate) fn runtime_global_state(&self) -> Option<Arc<crate::core::state::GlobalState>> {
        self.runtime_services
            .as_ref()
            .map(|services| services.global_state())
    }
    /// 运行中切模型的 lead 共享槽（Agent 与 SkillTool 共用）。
    pub(crate) fn runtime_model_switch_cell(
        &self,
    ) -> Option<crate::agent::model_switch::ModelSwitchCell> {
        self.runtime_services
            .as_ref()
            .and_then(|services| services.model_switch_cell())
    }
    pub(crate) fn runtime_notification_queue(
        &self,
    ) -> Option<Arc<tokio::sync::Mutex<crate::agent::subagent::notification::NotificationQueue>>>
    {
        self.runtime_services
            .as_ref()
            .and_then(|services| services.notification_queue())
    }
    /// Agent 间消息路由 hub（进程级单例，lead 与 worker 共享）。
    pub(crate) fn runtime_agent_hub(&self) -> Option<crate::agent::messaging::SharedAgentRouter> {
        self.runtime_services
            .as_ref()
            .and_then(|services| services.agent_hub())
    }
    pub(crate) fn runtime_subagent_tasks(
        &self,
    ) -> Option<crate::agent::subagent::tasks::SharedSubagentTasks> {
        self.runtime_services
            .as_ref()
            .map(|services| services.subagent_tasks())
    }

    /// 统一运行注册表；所有长运行工作共用身份与停止语义。
    pub(crate) fn runtime_run_registry(&self) -> Option<crate::core::run_identity::RunRegistry> {
        self.runtime_services
            .as_ref()
            .map(|services| services.run_registry())
    }

    /// 项目本地 Runtime Journal；只有经过 `Config::initialize` / `build_runtime_services`
    /// 的配置才挂载。未初始化配置返回 None，避免测试在仓库根意外写日志。
    pub(crate) fn runtime_journal(&self) -> Option<crate::core::observability::RuntimeJournal> {
        self.runtime_services
            .as_ref()
            .and_then(|services| services.runtime_journal())
    }

    pub(crate) fn runtime_mcp_requests(
        &self,
    ) -> Option<
        Arc<
            std::sync::Mutex<
                std::collections::HashMap<String, (String, crate::core::mcp::request::RequestId)>,
            >,
        >,
    > {
        self.runtime_services
            .as_ref()
            .map(|services| services.mcp_requests())
    }

    pub fn install_runtime_services(&mut self, runtime_services: RuntimeServices) {
        self.runtime_services = Some(Arc::new(runtime_services));
    }
}

fn is_preview_model(model: &str) -> bool {
    model.contains("preview")
}

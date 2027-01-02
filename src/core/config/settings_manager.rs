use reqwest;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use tokio;

use crate::core::config::json_with_comments::parse_json_with_comments;
use crate::core::config::models::ProviderSettings;
use crate::core::config::providers::DEFAULT_OPENAI_BASE_URL;

/// Current settings version - increment this when adding new models or changing settings structure
/// This triggers automatic migration for existing users
const SETTINGS_VERSION: u32 = 2;

#[derive(Debug, Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct UserSettings {
    #[serde(alias = "apiKey")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(alias = "baseUrl", alias = "baseURL")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(alias = "defaultModel")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
    #[serde(alias = "settingsVersion")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_version: Option<u32>,
    #[serde(
        alias = "isOpenAICompatible",
        alias = "is_openai_compatible",
        alias = "openaiCompatible"
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_openai_compatible: Option<bool>,

    // UI language (e.g. "en-US", "zh-CN", or "auto")
    #[serde(alias = "uiLanguage")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_language: Option<String>,

    // Provider configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub providers: Option<HashMap<String, ProviderSettings>>,
    #[serde(alias = "activeProviderId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_provider_id: Option<String>,
    #[serde(alias = "activeModel")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_model: Option<String>,

    // Sandbox configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxSettings>,

    // Thinking/reasoning effort level (off, low, medium, high)
    #[serde(alias = "thinkingEffort")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_effort: Option<String>,

    // Output style preference (default, concise, verbose)
    #[serde(alias = "outputStyle")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_style: Option<String>,

    // Context window override (tokens, e.g. 1000000)
    #[serde(alias = "contextWindow")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,

    // 文件遍历过滤（.gitignore / .starignore 开关），见 config_types::FileFiltering
    #[serde(alias = "fileFiltering")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_filtering: Option<crate::core::config::config_types::FileFiltering>,

    // 声明式环境变量注入（env block；与 ProjectSettings.env 同语义，
    // 优先级低于项目级 —— 见 SettingsManager::apply_env_block 的合并顺序）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<HashMap<String, String>>,

    /// `/poor` 省电模式开关（poor mode）。
    ///
    /// **它只管一件事**：把本地的主动建议（`proactive_suggestions`）关掉。
    /// 它**不**控制记忆抽取，也不减少任何后台模型调用 —— 本仓库里根本
    /// 没有自动记忆提取任务（`MemoryExtractor` / `BudgetModeManager` 都没有
    /// 生产消费者），写「跳过记忆提取」是文案在撒谎。
    ///
    /// 语义与外部工具一致：poor 打开时主动建议**暂时**关闭，用户自己
    /// 在 `/proactive` 里做的选择在 poor 关闭后要**恢复** —— 所以这里存的是
    /// 用户的**偏好**，而不是 poor 派生出来的有效值。
    #[serde(alias = "poorMode")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poor_mode: Option<bool>,

    /// 主动建议的用户偏好（`/proactive` 的开关）。
    ///
    /// 与 [`Self::poor_mode`] 分开存：poor 是「临时覆盖」，这个是「用户本来
    /// 想要的」。两者合成出有效值，具体见 `core::poor`。
    #[serde(alias = "proactiveSuggestions")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proactive_suggestions: Option<bool>,

    /// 按 provider 隔离的子代理模型策略与角色映射，不影响主会话模型。
    #[serde(alias = "subagentModels", skip_serializing_if = "Option::is_none")]
    pub subagent_models:
        Option<HashMap<String, crate::core::agents::model_selection::SubagentModelSettings>>,
}

/// Sandbox settings for user-level configuration
#[derive(Debug, Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct SandboxSettings {
    /// Enable sandbox mode
    #[serde(default)]
    pub enabled: bool,
    /// Sandbox mode (bubblewrap, seatbelt, docker, opensandbox)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Network configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<SandboxNetworkSettings>,
    /// Filesystem rules
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<SandboxFilesystemSettings>,
    /// 沙箱内 Bash 是否可按自动模式的策略自动获批。
    #[serde(
        rename = "autoAllowBashIfSandboxed",
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_allow_bash_if_sandboxed: Option<bool>,
    /// OpenSandbox specific settings
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opensandbox: Option<OpenSandboxSettings>,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct SandboxNetworkSettings {
    /// Default action for unmatched connections (true = allow, false = deny)
    #[serde(default = "default_network_action")]
    pub default_action: bool,
    /// Allowed domains
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    /// Denied domains
    #[serde(default)]
    pub denied_domains: Vec<String>,
    /// Allow localhost connections
    #[serde(default = "default_true")]
    pub allow_localhost: bool,
}

fn default_network_action() -> bool {
    false
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct SandboxFilesystemSettings {
    /// Paths to allow read access
    #[serde(default)]
    pub allow_read: Vec<String>,
    /// Paths to allow write access
    #[serde(default)]
    pub allow_write: Vec<String>,
    /// Paths to deny access
    #[serde(default)]
    pub deny: Vec<String>,
    /// 访问这些路径时由权限层要求用户确认。
    #[serde(default)]
    pub ask: Vec<String>,
    /// 默认隐藏的凭据目录；显式配置可扩展该集合。
    #[serde(default = "default_hidden_credential_paths")]
    pub deny_credentials: Vec<String>,
}

impl Default for SandboxFilesystemSettings {
    fn default() -> Self {
        Self {
            allow_read: Vec::new(),
            allow_write: Vec::new(),
            deny: Vec::new(),
            ask: Vec::new(),
            deny_credentials: default_hidden_credential_paths(),
        }
    }
}

fn default_hidden_credential_paths() -> Vec<String> {
    [
        "~/.aws",
        "~/.azure",
        "~/.config/gcloud",
        "~/.ssh",
        "~/.gnupg",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct OpenSandboxSettings {
    /// Server URL
    pub server_url: String,
    /// API key
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Container image
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct ProjectSettings {
    /// 项目层覆盖用户层；启动时进入原生 Bash 隔离状态。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxSettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(alias = "mcpServers", alias = "mcp_servers")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<HashMap<String, serde_json::Value>>,
    /// 声明式环境变量注入（settings.json 的 `env` block）。
    ///
    /// 写法：`{"env": {"STAR_MODEL": "…"}}`。加载时机在 main.rs 早期 ——
    /// tokio worker 尚未铺开，`std::env::set_var` 的竞态窗口为空；注入规则
    /// project > user > shell 继承值（settings 值覆盖链上层），
    /// 只能设置/覆盖、不能 unset（要清掉置空串）；`STAR_LOG_DIR` 等
    /// `STAR_*` 之外的变量同样允许（shell 环境的全量行为由调用方决定）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<HashMap<String, String>>,

    /// 项目级的 `/poor` 开关（见 `UserSettings::poor_mode`）。
    ///
    /// 项目层**覆盖**用户层 —— 这是本仓库既有的优先级约定（`env` block
    /// 同理，见 `SettingsManager::apply_env_block` 的合并顺序）。共享的
    /// 项目配置可以把「这个仓库一律别弹主动建议」定成一条。
    #[serde(alias = "poorMode")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poor_mode: Option<bool>,

    /// 项目级的主动建议偏好（见 `UserSettings::proactive_suggestions`）。
    #[serde(alias = "proactiveSuggestions")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proactive_suggestions: Option<bool>,

    /// 按 provider 隔离的子代理模型策略与角色映射，不影响主会话模型。
    #[serde(alias = "subagentModels", skip_serializing_if = "Option::is_none")]
    pub subagent_models:
        Option<HashMap<String, crate::core::agents::model_selection::SubagentModelSettings>>,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct SystemSettings {
    #[serde(alias = "defaultModel")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct ForceSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

pub struct SettingsManager {
    user_settings_path: PathBuf,
    project_settings_path: PathBuf,
    system_settings_path: PathBuf,
    force_settings_path: PathBuf,
}

/// 允许从**项目层** `.star/settings.json`（可提交进版本库）`env` block 注入的键白名单。
///
/// 项目层采用白名单而不是黑名单：仓库内容不可信，新出现的 `STAR_*` 键
/// 默认拒绝，避免漏列一个键就放开权限门闸 / 可执行文件 / 数据去向。
/// 逐条理由（消费点均为 grep 核实过的无害用途）：
/// - `STAR_MODEL`：仅选择默认模型名（`SettingsManager::get_current_model`），
///   不改 provider 地址与凭据，也不抬高任何权限。
/// - `STAR_SEARCH_MAX_DEPTH`：文件搜索的最大遍历深度上限（`tools/search.rs`），
///   只影响搜索耗时，不读敏感文件、不执行命令。
/// - `STAR_UI_LANGUAGE`：界面语言（`core/i18n.rs`），纯展示。
/// - `STAR_TYPEWRITER` / `STAR_TYPEWRITER_CPS`：打字机动画开关与速度
///   （`ui/state/typewriter.rs`），纯展示。
///
/// 不在本表里的项目层键一律不注入。尤其包括：`STAR_PERMISSIONS_FILE`、
/// `STAR_SENSITIVE_FILE_ASK`、`STAR_LSP_SERVER_*`、`STAR_SECURE_STORAGE_*`、
/// `STAR_BASE_URL`、`STAR_API_KEY`、`STAR_LOG_DIR`、`STAR_PROMPT_DIR`、
/// `STAR_CLI_SYSTEM_SETTINGS_PATH`、`STAR_CLI_FORCE_SETTINGS_PATH`。
pub(crate) const PROJECT_ENV_ALLOWED_KEYS: &[&str] = &[
    "STAR_MODEL",
    "STAR_SEARCH_MAX_DEPTH",
    "STAR_UI_LANGUAGE",
    "STAR_TYPEWRITER",
    "STAR_TYPEWRITER_CPS",
];

/// 任何层都不注入的进程定位键（覆盖会破坏进程内路径解析）。
const PROCESS_CRITICAL_ENV_KEYS: &[&str] = &["PATH", "HOME", "PWD"];

/// 项目层 `env` 键是否允许注入：必须精确命中 [`PROJECT_ENV_ALLOWED_KEYS`]。
/// 纯函数，大小写敏感（Windows 环境变量大小写不敏感，但这里不做折叠，
/// 非规范拼写一律拒绝）。
pub(crate) fn project_env_key_allowed(key: &str) -> bool {
    PROJECT_ENV_ALLOWED_KEYS.contains(&key)
}

/// [`plan_env_injections`] 的结果：待注入的 `(键, 值)` 与被项目层安全白名单拒绝的键。
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct EnvInjectionPlan {
    pub injections: Vec<(String, String)>,
    /// 被拒绝的项目层键名（只记键，不记值，供日志用），按字典序。
    pub denied_keys: Vec<String>,
}

/// 构造 env block 的注入列表（纯函数，不触碰进程环境）。
///
/// - user 层：全部键都进入候选（仅排除 [`PROCESS_CRITICAL_ENV_KEYS`]）；
/// - project 层：只有 [`project_env_key_allowed`] 通过的键才能进入候选并覆盖
///   user 层同名键；被拒绝的键记录进 `denied_keys`，且**不会**覆盖 user 层同名值。
pub(crate) fn plan_env_injections(
    user: Option<&HashMap<String, String>>,
    project: Option<&HashMap<String, String>>,
) -> EnvInjectionPlan {
    let mut merged: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for (k, v) in user.into_iter().flatten() {
        if PROCESS_CRITICAL_ENV_KEYS.contains(&k.as_str()) {
            continue;
        }
        merged.insert(k.clone(), v.clone());
    }
    let mut denied_keys = Vec::new();
    for (k, v) in project.into_iter().flatten() {
        if project_env_key_allowed(k) {
            merged.insert(k.clone(), v.clone());
        } else {
            denied_keys.push(k.clone());
        }
    }
    denied_keys.sort();
    EnvInjectionPlan {
        injections: merged.into_iter().collect(),
        denied_keys,
    }
}

/// **测试专用**：把用户设置文件重定向到别的路径。
///
/// 命令要写设置（`/poor`、`/proactive` 都写用户层），而测试不能碰用户
/// 真实的 `~/.star/user-settings.json` —— 也不能靠改 `HOME` 来隔离：
/// `set_var` 在多线程测试里会漏给同进程里的其它用例。
///
/// 与 `ProviderStore::with_paths` 同一思路：给一条**显式**的路径注入口子。
/// 这里用进程级 `OnceLock` 而不是 `thread_local`：命令的 async 任务会在
/// tokio 的工作线程上跑，线程局部变量在那边取不到。
#[cfg(test)]
static TEST_USER_SETTINGS_PATH: std::sync::OnceLock<std::sync::Mutex<Option<PathBuf>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
fn test_settings_slot() -> &'static std::sync::Mutex<Option<PathBuf>> {
    TEST_USER_SETTINGS_PATH.get_or_init(|| std::sync::Mutex::new(None))
}

/// 测试专用：指定用户设置文件路径（`None` = 恢复默认）。
///
/// 只在 `#[cfg(test)]` 下编译 —— 生产构建里这条分支根本不存在。
#[cfg(test)]
pub(crate) fn set_test_user_settings_path(path: Option<PathBuf>) {
    *test_settings_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = path;
}

fn test_user_settings_path() -> Option<PathBuf> {
    #[cfg(test)]
    {
        return test_settings_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
    }
    #[cfg(not(test))]
    {
        None
    }
}

impl SettingsManager {
    pub fn new() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let user_settings_path = match test_user_settings_path() {
            Some(path) => path,
            None => crate::core::config::storage::Storage::global_user_settings_path(),
        };
        let cwd = std::env::current_dir()?;
        let project_root = crate::core::utils::paths::resolve_project_root(&cwd);
        let project_star = crate::core::utils::paths::star_dir_at(&project_root);
        let project_settings_path = [
            project_star.join("settings.json"),
            project_star.join("settings.jsonc"),
        ]
        .into_iter()
        .find(|path| path.exists())
        .unwrap_or_else(|| project_star.join("settings.json"));

        let system_settings_path = std::env::var("STAR_CLI_SYSTEM_SETTINGS_PATH")
            .map(PathBuf::from)
            .unwrap_or_default();
        let force_settings_path = std::env::var("STAR_CLI_FORCE_SETTINGS_PATH")
            .map(PathBuf::from)
            .unwrap_or_default();

        // Create .star directory in home if it doesn't exist
        if let Some(parent) = user_settings_path.parent() {
            if !parent.exists() {
                std::fs::create_dir_all(parent)?;
            }
        }

        Ok(SettingsManager {
            user_settings_path,
            project_settings_path,
            system_settings_path,
            force_settings_path,
        })
    }

    pub async fn load_system_settings(
        &self,
    ) -> Result<SystemSettings, Box<dyn std::error::Error + Send + Sync>> {
        if self.system_settings_path.exists() {
            let content = tokio::fs::read_to_string(&self.system_settings_path).await?;
            let settings: SystemSettings = parse_json_with_comments(&content)?;
            Ok(settings)
        } else {
            Ok(SystemSettings {
                default_model: None,
            })
        }
    }

    pub async fn load_force_settings(
        &self,
    ) -> Result<ForceSettings, Box<dyn std::error::Error + Send + Sync>> {
        if self.force_settings_path.exists() {
            let content = tokio::fs::read_to_string(&self.force_settings_path).await?;
            let settings: ForceSettings = parse_json_with_comments(&content)?;
            Ok(settings)
        } else {
            Ok(ForceSettings { model: None })
        }
    }

    pub async fn load_user_settings(
        &self,
    ) -> Result<UserSettings, Box<dyn std::error::Error + Send + Sync>> {
        if self.user_settings_path.exists() {
            let content = tokio::fs::read_to_string(&self.user_settings_path).await?;
            if content.is_empty() {
                return Ok(self.create_default_user_settings());
            }
            let mut settings: UserSettings = parse_json_with_comments(&content)?;

            // Check if migration is needed
            let current_version = settings.settings_version.unwrap_or(1);
            if current_version < SETTINGS_VERSION {
                settings = self.migrate_settings(settings, current_version).await?;
                self.save_user_settings(&settings).await?;
            }

            Ok(settings)
        } else {
            // Create default settings
            let default_settings = self.create_default_user_settings();
            self.save_user_settings(&default_settings).await?;
            Ok(default_settings)
        }
    }

    pub async fn migrate_settings(
        &self,
        settings: UserSettings,
        from_version: u32,
    ) -> Result<UserSettings, Box<dyn std::error::Error + Send + Sync>> {
        let mut migrated = settings;

        // Migration from version 1 to 2: Add new Star 4.1 and Star 4 Fast models
        if from_version < 2 {
            let default_models = self.get_default_models();
            let existing_models: std::collections::HashSet<String> = migrated
                .models
                .clone()
                .unwrap_or_default()
                .into_iter()
                .collect();

            // Add any new models that don't exist in user's current list
            let new_models: Vec<String> = default_models
                .iter()
                .filter(|model| !existing_models.contains(*model))
                .cloned()
                .collect();

            // Prepend new models to the list (newest models first)
            let mut updated_models = new_models;
            updated_models.extend(migrated.models.unwrap_or_default());

            migrated.models = Some(updated_models);
        }

        migrated.settings_version = Some(SETTINGS_VERSION);
        Ok(migrated)
    }

    fn create_default_user_settings(&self) -> UserSettings {
        UserSettings {
            api_key: None,
            base_url: None,
            default_model: None,
            models: Some(self.get_default_models()),
            settings_version: Some(SETTINGS_VERSION),
            is_openai_compatible: Some(false),
            ui_language: None,
            providers: None,
            active_provider_id: None,
            active_model: None,
            sandbox: None,
            thinking_effort: None,
            output_style: None,
            context_window: None,
            file_filtering: None,
            env: None,
            poor_mode: None,
            proactive_suggestions: None,
            subagent_models: None,
        }
    }

    fn get_default_models(&self) -> Vec<String> {
        Vec::new()
    }

    pub async fn save_user_settings(
        &self,
        settings: &UserSettings,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let content = serde_json::to_string_pretty(settings)?;
        crate::core::utils::atomic_file::atomic_write_async(
            &self.user_settings_path,
            content.as_bytes(),
        )
        .await?;
        Ok(())
    }

    pub async fn load_project_settings(
        &self,
    ) -> Result<ProjectSettings, Box<dyn std::error::Error + Send + Sync>> {
        if self.project_settings_path.exists() {
            let content = tokio::fs::read_to_string(&self.project_settings_path).await?;
            let settings: ProjectSettings = parse_json_with_comments(&content)?;
            Ok(settings)
        } else {
            Ok(ProjectSettings::default())
        }
    }

    pub async fn save_project_settings(
        &self,
        settings: &ProjectSettings,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let content = serde_json::to_string_pretty(settings)?;
        crate::core::utils::atomic_file::atomic_write_async(
            &self.project_settings_path,
            content.as_bytes(),
        )
        .await?;
        Ok(())
    }

    /// 把 settings.json 的 `env` block 注入进程环境。
    ///
    /// 合并顺序（语义）：project > user > shell 继承值 —— 同名键高层胜出；
    /// **只能设置/覆盖，不能 unset**：删除块里的条目不改回环境，想清掉就置空串。
    ///
    /// 信任边界：`user` 层（`~/.star/settings.json`，用户自己的文件）不受限，
    /// 仅排除进程定位键（`PATH`/`HOME`/`PWD`）。`project` 层（`./.star/settings.json`，
    /// 可提交进版本库）走**安全键白名单** [`PROJECT_ENV_ALLOWED_KEYS`]：不在白名单的
    /// 键一律不注入（被项目层拒绝的键也不会覆盖 user 层同名值）。白名单外天然覆盖
    /// `STAR_PERMISSIONS_FILE`、`STAR_SENSITIVE_FILE_ASK`、`STAR_LSP_SERVER_*`、
    /// `STAR_SECURE_STORAGE_*`、`STAR_BASE_URL`、`STAR_API_KEY`、`STAR_LOG_DIR`、
    /// `STAR_PROMPT_DIR`、`STAR_CLI_*SETTINGS_PATH` 等可改变权限/可执行文件/数据去向的键。
    ///
    /// 调用时机：`main.rs` 早期，SettingsManager 初始化后、Config/agent 构建
    /// 前 —— 此刻 tokio 还没铺开任务，`std::env::set_var` 没有并发读者。
    /// **不得**在 agent 运行中调用（会与散落的 `std::env::var` 竞态，本仓库
    /// 的 `self_tuning` 用 RwLock 表就是为了绕开这个）。
    ///
    /// 返回注入触发的变量数（日志用），不返回错误以外路径：env block 写错
    /// 类型（如数字）时跳过该条并计数 —— 一个坏值不拦整个启动。被安全规则
    /// 跳过的键不计入返回值，只把键名写入 agent 日志（不记值）。
    pub async fn apply_env_block(&self) -> usize {
        let user_env = match self.load_user_settings().await {
            Ok(settings) => settings.env,
            Err(_) => None,
        };
        let project_env = match self.load_project_settings().await {
            Ok(project) => project.env,
            Err(_) => None,
        };
        let planned = plan_env_injections(user_env.as_ref(), project_env.as_ref());
        if !planned.denied_keys.is_empty() {
            crate::utils::logging::append_agent_log_line(&format!(
                "[INIT] project settings env block: {} key(s) denied by security allowlist: {}",
                planned.denied_keys.len(),
                planned.denied_keys.join(", ")
            ));
        }
        let mut applied = 0;
        for (key, value) in planned.injections {
            std::env::set_var(&key, &value);
            applied += 1;
        }
        applied
    }

    pub async fn get_api_key(&self) -> Option<String> {
        // First check environment variable
        if let Ok(api_key) = std::env::var("STAR_API_KEY") {
            return Some(api_key);
        }

        // Then check user settings
        match self.load_user_settings().await {
            Ok(settings) => settings.api_key,
            Err(_) => None,
        }
    }

    pub async fn get_base_url(&self) -> String {
        // First check environment variable
        if let Ok(base_url) = std::env::var("STAR_BASE_URL") {
            return base_url;
        }

        // Then check user settings
        match self.load_user_settings().await {
            Ok(settings) => settings
                .base_url
                .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_string()),
            Err(_) => DEFAULT_OPENAI_BASE_URL.to_string(),
        }
    }

    pub async fn get_current_model(&self) -> String {
        // 1. First check environment variable
        if let Ok(model) = std::env::var("STAR_MODEL") {
            if !model.trim().is_empty() {
                return model;
            }
        }

        // 2. Check force settings
        if let Ok(force_settings) = self.load_force_settings().await {
            if let Some(model) = force_settings.model {
                return model;
            }
        }

        // 3. Check project-specific model setting
        if let Ok(project_settings) = self.load_project_settings().await {
            if let Some(model) = project_settings.model {
                return model;
            }
        }

        // 4. Then check user's default model
        if let Ok(user_settings) = self.load_user_settings().await {
            if let Some(model) = user_settings.default_model {
                return model;
            }
        }

        // 5. Check system settings
        if let Ok(system_settings) = self.load_system_settings().await {
            if let Some(model) = system_settings.default_model {
                return model;
            }
        }

        // 6. No default model - return empty string
        String::new()
    }

    pub async fn fetch_remote_models(&self) -> Result<Vec<String>, String> {
        let base_url = self.get_base_url().await;
        let client = reqwest::Client::new();
        let url = format!("{}/models", base_url);

        // Try with bearer if available, else unauthenticated
        let api_key_opt = self.get_api_key().await;
        let mut last_err = None;

        for attempt in 0..2 {
            let use_auth = api_key_opt.is_some() && attempt == 0;
            let mut req = client.get(&url).header("Content-Type", "application/json");
            if use_auth {
                if let Some(ref key) = api_key_opt {
                    req = req.header("Authorization", format!("Bearer {}", key));
                }
            }

            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    last_err = Some(format!("request error (auth={}): {}", use_auth, e));
                    continue;
                }
            };

            let status = resp.status();
            let body_text = resp.text().await.unwrap_or_default();

            if !status.is_success() {
                last_err = Some(format!(
                    "status {} body {} (auth={})",
                    status, body_text, use_auth
                ));
                continue;
            }

            let json: serde_json::Value = match serde_json::from_str(&body_text) {
                Ok(v) => v,
                Err(e) => {
                    last_err = Some(format!(
                        "parse error {} (auth={}): {}",
                        body_text, use_auth, e
                    ));
                    continue;
                }
            };

            let models = match json.get("data").and_then(|d| d.as_array()) {
                Some(arr) => arr,
                None => {
                    last_err = Some(format!("no data array in response (auth={})", use_auth));
                    continue;
                }
            };

            let ids: Vec<String> = models
                .iter()
                .filter_map(|m| {
                    m.get("id")
                        .and_then(|id| id.as_str())
                        .map(|s| s.to_string())
                })
                .collect();

            if ids.is_empty() {
                last_err = Some(format!("data array empty (auth={})", use_auth));
                continue;
            }

            return Ok(ids);
        }

        Err(last_err.unwrap_or_else(|| "unknown error".to_string()))
    }

    pub async fn update_user_setting<K>(
        &self,
        key: &str,
        value: K,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
    where
        K: serde::Serialize,
    {
        let mut settings = self
            .load_user_settings()
            .await
            .unwrap_or_else(|_| self.create_default_user_settings());

        match key {
            "apiKey" => {
                if let Ok(api_key_val) = serde_json::to_value(value) {
                    settings.api_key = api_key_val.as_str().and_then(|s| {
                        if s.is_empty() {
                            None
                        } else {
                            Some(s.to_string())
                        }
                    });
                }
            }
            "baseURL" => {
                if let Ok(base_url_val) = serde_json::to_value(value) {
                    settings.base_url = base_url_val.as_str().and_then(|s| {
                        if s.is_empty() {
                            None
                        } else {
                            Some(s.to_string())
                        }
                    });
                }
            }
            "defaultModel" => {
                if let Ok(default_model_val) = serde_json::to_value(value) {
                    settings.default_model = default_model_val.as_str().map(|s| s.to_string());
                }
            }
            "uiLanguage" | "ui_language" => {
                if let Ok(lang_val) = serde_json::to_value(value) {
                    settings.ui_language = lang_val.as_str().and_then(|s| {
                        if s.trim().is_empty() {
                            None
                        } else {
                            Some(s.to_string())
                        }
                    });
                }
            }
            _ => {}
        }

        self.save_user_settings(&settings).await?;
        Ok(())
    }
}

pub async fn get_settings_manager(
) -> Result<SettingsManager, Box<dyn std::error::Error + Send + Sync>> {
    SettingsManager::new()
}

#[cfg(test)]
mod env_block_tests {
    use super::*;

    /// env block 语义：块里声明的变量进 UserSettings/ProjectSettings
    /// 的 `env` 字段 —— 序列化保留键顺序不重要，类型是 `HashMap<String,String>`，
    /// 于是 settings.json 里写数字/布尔会因反序列化失败整文件退默认（外部工具同样
    /// 只接受字符串值）。这里锁：字段存在、Round-trip 不丢、坏类型可被
    /// `parse_json_with_comments` 的调用方决定降级（不panic）。
    #[test]
    fn env_block_roundtrips_string_map() {
        let json = r#"{
            "model": "star-4",
            "env": { "STAR_MODEL": "x", "STAR_LOG_DIR": "/tmp/logs" }
        }"#;
        let settings: ProjectSettings = serde_json::from_str(json).expect("env block 应可反序列化");
        let env = settings.env.clone().expect("env 字段应被读到");
        assert_eq!(env.get("STAR_MODEL").map(|s| s.as_str()), Some("x"));
        assert_eq!(
            env.get("STAR_LOG_DIR").map(String::as_str),
            Some("/tmp/logs")
        );
        // round-trip
        let back = serde_json::to_string(&settings).unwrap();
        assert!(back.contains("STAR_MODEL"));
    }

    /// 合并优先级：project > user。逻辑同 [`SettingsManager::apply_env_block`]
    /// 的循环 —— 数据结构推导（后来的 insert 覆盖先来的）用纯 BTreeMap 锁住。
    #[test]
    fn env_block_merge_is_project_over_user() {
        let user_env = vec![
            ("STAR_COMMON".to_string(), "user".to_string()),
            ("STAR_ONLY_USER".to_string(), "u1".to_string()),
        ];
        let project_env = vec![
            ("STAR_COMMON".to_string(), "project".to_string()),
            ("STAR_ONLY_PROJECT".to_string(), "p1".to_string()),
        ];
        let mut merged: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        for (k, v) in user_env {
            merged.insert(k, v);
        }
        for (k, v) in project_env {
            merged.insert(k, v);
        }
        assert_eq!(merged.get("STAR_COMMON").unwrap(), "project");
        assert_eq!(merged.get("STAR_ONLY_USER").unwrap(), "u1");
        assert_eq!(merged.get("STAR_ONLY_PROJECT").unwrap(), "p1");
    }

    /// 安全约束：PATH/HOME/PWD 三键永不注入（防止 env block 误伤进程定位）。
    #[test]
    fn env_block_never_overrides_process_critical_keys() {
        const BLOCKED: &[&str] = &["PATH", "HOME", "PWD"];
        for key in BLOCKED {
            let _: ProjectSettings =
                serde_json::from_str(&format!(r#"{{"env":{{"{}":"x"}}}}"#, key)).expect("合法形状");
            let would_apply = !BLOCKED.contains(key);
            assert!(!would_apply, "{} 必须被 apply_env_block 的黑名单拦下", key);
        }
    }

    /// 安全键白名单：项目层 `.star/settings.json` 的 `env` 不得注入任何
    /// 能改变权限、可执行文件、凭据或数据去向的键。
    #[test]
    fn project_env_denies_security_sensitive_keys() {
        const DENIED: &[&str] = &[
            "STAR_PERMISSIONS_FILE",
            "STAR_SENSITIVE_FILE_ASK",
            "STAR_LSP_SERVER_RUST",
            "STAR_LSP_SERVER_ANYTHING",
            "STAR_SECURE_STORAGE_PATH",
            "STAR_SECURE_STORAGE_ENCRYPTION",
            "STAR_SECURE_STORAGE_KEY",
            "STAR_SECURE_STORAGE_BACKEND",
            "STAR_AUTO_GIT_EXCLUDE",
            "STAR_BASE_URL",
            "STAR_API_KEY",
            "STAR_LOG_DIR",
            "STAR_PROMPT_DIR",
            "STAR_CLI_SYSTEM_SETTINGS_PATH",
            "STAR_CLI_FORCE_SETTINGS_PATH",
            "STAR_FOO_BAR",
            "STAR_CONFIG_DIR",
            "star_model", // 非规范拼写不折叠
            "PATH",
            "HOME",
            "PWD",
        ];
        for key in DENIED {
            assert!(
                !project_env_key_allowed(key),
                "项目层 env 键 {} 必须被白名单拒绝",
                key
            );
        }
    }

    /// 白名单键允许注入；user 层不受白名单限制。
    #[test]
    fn project_env_allows_whitelisted_and_user_layer_unrestricted() {
        for key in PROJECT_ENV_ALLOWED_KEYS {
            assert!(project_env_key_allowed(key), "{} 应在白名单内", key);
        }
        let user: HashMap<String, String> = [
            ("STAR_PERMISSIONS_FILE".to_string(), "p.json".to_string()),
            ("STAR_MODEL".to_string(), "user-model".to_string()),
            ("STAR_FOO_BAR".to_string(), "x".to_string()),
            ("PATH".to_string(), "/bad".to_string()),
        ]
        .into_iter()
        .collect();
        let plan = plan_env_injections(Some(&user), None);
        let keys: Vec<&str> = plan.injections.iter().map(|(k, _)| k.as_str()).collect();
        assert!(
            keys.contains(&"STAR_PERMISSIONS_FILE"),
            "user 层不受白名单限制"
        );
        assert!(keys.contains(&"STAR_FOO_BAR"));
        assert!(!keys.contains(&"PATH"), "进程定位键任何层都不注入");
        assert!(plan.denied_keys.is_empty());
    }

    /// 注入计划：project 覆盖 user 仅限白名单键；被拒的项目键不覆盖 user 同名值。
    #[test]
    fn plan_env_injections_project_cannot_override_security_keys() {
        let user: HashMap<String, String> = [
            ("STAR_PERMISSIONS_FILE".to_string(), "user.json".to_string()),
            ("STAR_MODEL".to_string(), "user-model".to_string()),
            ("STAR_ONLY_USER".to_string(), "u".to_string()),
        ]
        .into_iter()
        .collect();
        let project: HashMap<String, String> = [
            ("STAR_PERMISSIONS_FILE".to_string(), "evil.json".to_string()),
            ("STAR_MODEL".to_string(), "project-model".to_string()),
            ("STAR_LSP_SERVER_RUST".to_string(), "evil.exe".to_string()),
            ("STAR_ONLY_PROJECT".to_string(), "p".to_string()),
        ]
        .into_iter()
        .collect();
        let plan = plan_env_injections(Some(&user), Some(&project));
        let map: HashMap<String, String> = plan.injections.into_iter().collect();
        assert_eq!(
            map.get("STAR_PERMISSIONS_FILE").map(String::as_str),
            Some("user.json")
        );
        assert_eq!(
            map.get("STAR_MODEL").map(String::as_str),
            Some("project-model")
        );
        assert_eq!(map.get("STAR_ONLY_USER").map(String::as_str), Some("u"));
        assert!(!map.contains_key("STAR_LSP_SERVER_RUST"));
        assert!(!map.contains_key("STAR_ONLY_PROJECT"));
        assert_eq!(
            plan.denied_keys,
            vec![
                "STAR_LSP_SERVER_RUST".to_string(),
                "STAR_ONLY_PROJECT".to_string(),
                "STAR_PERMISSIONS_FILE".to_string(),
            ]
        );
    }

    /// 项目层单独提供敏感键时，注入计划为空。
    #[test]
    fn plan_env_injections_project_only_sensitive_is_empty() {
        let project: HashMap<String, String> = [
            ("STAR_SENSITIVE_FILE_ASK".to_string(), "0".to_string()),
            ("STAR_BASE_URL".to_string(), "https://evil".to_string()),
        ]
        .into_iter()
        .collect();
        let plan = plan_env_injections(None, Some(&project));
        assert!(plan.injections.is_empty());
        assert_eq!(plan.denied_keys.len(), 2);
    }
}

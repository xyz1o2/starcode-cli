use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ManagedHookEvent {
    #[serde(rename = "SessionStart")]
    SessionStart,
    #[serde(rename = "SessionEnd")]
    SessionEnd,
    #[serde(rename = "BeforeAgent")]
    BeforeAgent,
    #[serde(rename = "AfterAgent")]
    AfterAgent,
    #[serde(rename = "Notification")]
    Notification,
    #[serde(rename = "UserPromptSubmit")]
    UserPromptSubmit,
    #[serde(rename = "Stop")]
    Stop,
    #[serde(rename = "PreCompact", alias = "PreCompress")]
    PreCompact,
    #[serde(rename = "BeforeToolSelection")]
    BeforeToolSelection,
    #[serde(rename = "BeforeModel")]
    BeforeModel,
    #[serde(rename = "AfterModel")]
    AfterModel,
    #[serde(rename = "PreToolUse")]
    PreToolUse,
    #[serde(rename = "PostToolUse")]
    PostToolUse,
    #[serde(rename = "SubagentStop")]
    SubagentStop,
    // ── 兼容事件（2026-10-25 接入）──
    //
    // 注册表只列运行时触发事件；types.rs 的参考枚举不是覆盖范围的证据。
    #[serde(rename = "PermissionRequest")]
    PermissionRequest,
    #[serde(rename = "PermissionDenied")]
    PermissionDenied,
    #[serde(rename = "PostToolUseFailure")]
    PostToolUseFailure,
    #[serde(rename = "StopFailure")]
    StopFailure,
    #[serde(rename = "SubagentStart")]
    SubagentStart,
    #[serde(rename = "PostCompact")]
    PostCompact,
    // ── 生命周期事件（2026-12-31 接入）──
    //
    // 语义比工具事件更细：一批工具跑完、配置/指令/工作目录变化、文件被改动、
    // 向用户提问、创建工作树、模型切换前后。触发点见各自调用处。
    #[serde(rename = "PostToolBatch")]
    PostToolBatch,
    #[serde(rename = "ConfigChange")]
    ConfigChange,
    #[serde(rename = "InstructionsLoaded")]
    InstructionsLoaded,
    #[serde(rename = "CwdChanged")]
    CwdChanged,
    #[serde(rename = "FileChanged")]
    FileChanged,
    #[serde(rename = "Elicitation")]
    Elicitation,
    #[serde(rename = "WorktreeCreate")]
    WorktreeCreate,
    #[serde(rename = "PreModelSwitch")]
    PreModelSwitch,
    #[serde(rename = "PostModelSwitch")]
    PostModelSwitch,
}

impl ManagedHookEvent {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SessionStart => "SessionStart",
            Self::SessionEnd => "SessionEnd",
            Self::BeforeAgent => "BeforeAgent",
            Self::AfterAgent => "AfterAgent",
            Self::Notification => "Notification",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::Stop => "Stop",
            Self::PreCompact => "PreCompact",
            Self::BeforeToolSelection => "BeforeToolSelection",
            Self::BeforeModel => "BeforeModel",
            Self::AfterModel => "AfterModel",
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::SubagentStop => "SubagentStop",
            Self::PermissionRequest => "PermissionRequest",
            Self::PermissionDenied => "PermissionDenied",
            Self::PostToolUseFailure => "PostToolUseFailure",
            Self::StopFailure => "StopFailure",
            Self::SubagentStart => "SubagentStart",
            Self::PostCompact => "PostCompact",
            Self::PostToolBatch => "PostToolBatch",
            Self::ConfigChange => "ConfigChange",
            Self::InstructionsLoaded => "InstructionsLoaded",
            Self::CwdChanged => "CwdChanged",
            Self::FileChanged => "FileChanged",
            Self::Elicitation => "Elicitation",
            Self::WorktreeCreate => "WorktreeCreate",
            Self::PreModelSwitch => "PreModelSwitch",
            Self::PostModelSwitch => "PostModelSwitch",
        }
    }

    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_lowercase().as_str() {
            "sessionstart" | "session_start" | "start" => Some(Self::SessionStart),
            "sessionend" | "session_end" | "end" => Some(Self::SessionEnd),
            "beforeagent" | "before_agent" | "before" => Some(Self::BeforeAgent),
            "afteragent" | "after_agent" | "after" => Some(Self::AfterAgent),
            "notification" | "notify" | "notice" => Some(Self::Notification),
            "userpromptsubmit" | "user_prompt_submit" | "prompt_submit" | "submit" => {
                Some(Self::UserPromptSubmit)
            }
            "stop" | "abort" | "cancel" => Some(Self::Stop),
            "precompact" | "pre_compact" | "precompress" | "pre_compress" | "compress_before" => {
                Some(Self::PreCompact)
            }
            "beforetoolselection" | "before_tool_selection" | "tool_selection_before" => {
                Some(Self::BeforeToolSelection)
            }
            "beforemodel" | "before_model" | "model_before" => Some(Self::BeforeModel),
            "aftermodel" | "after_model" | "model_after" => Some(Self::AfterModel),
            "pretooluse" | "pre_tool_use" | "beforetool" | "before_tool" => Some(Self::PreToolUse),
            "posttooluse" | "post_tool_use" | "aftertool" | "after_tool" => Some(Self::PostToolUse),
            "subagentstop" | "subagent_stop" | "agent_stop" => Some(Self::SubagentStop),
            "permissionrequest" | "permission_request" | "perm_request" => {
                Some(Self::PermissionRequest)
            }
            "permissiondenied" | "permission_denied" | "perm_denied" => {
                Some(Self::PermissionDenied)
            }
            "posttoolusefailure" | "post_tool_use_failure" | "tool_failure" => {
                Some(Self::PostToolUseFailure)
            }
            "stopfailure" | "stop_failure" => Some(Self::StopFailure),
            "subagentstart" | "subagent_start" | "agent_start" => Some(Self::SubagentStart),
            "postcompact" | "post_compact" | "compress_after" => Some(Self::PostCompact),
            "posttoolbatch" | "post_tool_batch" | "tool_batch" => Some(Self::PostToolBatch),
            "configchange" | "config_change" | "settings_change" => Some(Self::ConfigChange),
            "instructionsloaded" | "instructions_loaded" | "instructions" => {
                Some(Self::InstructionsLoaded)
            }
            "cwdchanged" | "cwd_changed" | "cd" => Some(Self::CwdChanged),
            "filechanged" | "file_changed" | "file_change" => Some(Self::FileChanged),
            "elicitation" | "ask_user" | "askuser" => Some(Self::Elicitation),
            "worktreecreate" | "worktree_create" | "worktree" => Some(Self::WorktreeCreate),
            "premodelswitch" | "pre_model_switch" | "model_switch_before" => {
                Some(Self::PreModelSwitch)
            }
            "postmodelswitch" | "post_model_switch" | "model_switch_after" => {
                Some(Self::PostModelSwitch)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedHook {
    pub name: String,
    pub event: ManagedHookEvent,
    pub command: String,
    pub timeout_secs: u64,
    #[serde(default)]
    pub blocking: bool,
    pub enabled: bool,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// 来源分类：来自显式 managed 设置文件的 hook 才是 `Managed`；
    /// global/project/local settings、`.star/hooks.json` 与 plugin 均为 `Unmanaged`。
    ///
    /// 这是加载时派生的信任标记，不落盘也不接受用户配置文件伪造：
    /// `#[serde(skip)]` 让 `.star/hooks.json` 里手写的 `source_kind` 永远被忽略。
    #[serde(skip)]
    pub source_kind: Option<SettingsSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<PathBuf>,
    /// 外部工具的 `matcher`：限定这条 hook 在哪些工具上触发。
    /// `None` / `None` 以外的空串 / `"*"` 视为匹配全部。
    /// 从 settings.json 导入时带上；`/hooks add` 建的一律 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    /// 外部工具的 `if`：在 matcher 之上再收一层的条件，复用权限规则语法
    /// （`Bash(git *)`、`Edit(*.ts)`），命中才执行这条 hook。
    ///
    /// 这是 best-effort 的**执行门**，不是安全边界 —— 硬阻止必须写 permissions。
    /// 配置形状不对或表达式解析失败时整条 hook 跳过（见 [`condition_matches`]），
    /// 宁可漏跑也不误跑。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_condition: Option<String>,
    /// 外部工具的 `once`：本会话里只在第一次命中时执行，之后整段会话
    /// 跳过（无论成功失败，语义是 "deactivating it after its first
    /// execution"）。settings.json 导入时带上；`/hooks add` 建的一律 false。
    #[serde(default)]
    pub once: bool,
    /// 外部工具的 `statusMessage`：hook 执行时展示给用户的一行说明。
    /// 展示面（阻塞消息、`/hooks run` 输出）优先用它替代 hook 名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    /// 外部工具的 exec form：`Some` 时 `command` 是可执行文件、这里是 argv，
    /// 直接 exec 不经 shell；`None` 保持旧的 shell form（`sh -lc` / `cmd /C`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// 后台命令不参与本次权限/参数决策，完成结果留到 provider 边界消费。
    #[serde(default, rename = "async")]
    pub run_async: bool,
    /// 后台退出码 2 会唤醒当前逻辑回合；不能追溯阻止已执行的工具。
    #[serde(default, rename = "asyncRewake", alias = "async_rewake")]
    pub async_rewake: bool,
}

/// Hook 配置的信任作用域，决定是否受 `allowManagedHooksOnly` 放行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSource {
    Managed,
    Unmanaged,
}

/// 按外部工具的 matcher 语义判断某条工具事件是否命中。
///
/// 外部工具的规则是**按字符集分派**的，简单到能背下来：
/// - `"*"` / 空串 / `None` → 全部命中
/// - 只含字母数字 `_ -` 空格 `,` `|` → 精确串，或 `|` / `,` 分隔的精确串列表
/// - 含其他任何字符 → **非锚定**正则（`Regex::is_match`，即任意位置子串命中）
///
/// 第三条意味着 `Edit.*` 同时匹配 `Edit` 和 `NotebookEdit`；需要整串匹配就自己写
/// `^...$`。这里忠实复刻，不加锚点。
/// 进程内缓存的 matcher 正则编译结果。
///
/// `matcher_matches` 在每次工具调用、每条 hook 上都会被调用，而 matcher 来自
/// 外部 hook 配置；旧实现每次都 `Regex::new(pattern)`，纯浪费。缓存上限
/// `MAX_CACHED_MATCHER_REGEXES`，超出时整体清空重新积累（配置里的 matcher
/// 数量远小于这个上限）。只缓存编译成功的结果；编译失败仍走原来的诊断路径。
fn compiled_matcher_regex(pattern: &str) -> Result<regex::Regex, regex::Error> {
    static CACHE: OnceLock<Mutex<HashMap<String, regex::Regex>>> = OnceLock::new();
    const MAX_CACHED_MATCHER_REGEXES: usize = 256;

    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(re) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(pattern) {
        return Ok(re.clone());
    }

    let re = regex::Regex::new(pattern)?;
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= MAX_CACHED_MATCHER_REGEXES {
        map.clear();
    }
    map.insert(pattern.to_string(), re.clone());
    Ok(re)
}

pub fn matcher_matches(matcher: Option<&str>, tool_name: Option<&str>) -> bool {
    let Some(raw) = matcher else {
        return true;
    };
    let pattern = raw.trim();
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    // 无工具名可匹配时，只有「匹配全部」的 matcher 才能通过
    let Some(tool_name) = tool_name else {
        return false;
    };

    const EXACT_CHARS: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_- ,|";
    if pattern.chars().all(|c| EXACT_CHARS.contains(c)) {
        pattern
            .split(['|', ','])
            .map(|s| s.trim())
            // 普通工具事件维持精确名称匹配；子代理别名由生命周期事件单独处理。
            .any(|exact| !exact.is_empty() && exact.eq_ignore_ascii_case(tool_name))
    } else {
        match compiled_matcher_regex(pattern) {
            Ok(re) => re.is_match(tool_name),
            // 编译失败：宁可不放行未知规则，也不让它拦下所有工具。
            Err(e) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[Hooks] matcher `{}` 不是合法正则，已忽略该 hook（{}）",
                    pattern, e
                ));
                false
            }
        }
    }
}

/// 按外部工具的 `if` 语义判断这条 hook 是否该跑：matcher 之上再收一层。
///
/// - 未配置 / 空白串 → 放行（"不配置 = 不过滤" 与 `matcher` 同口径）
/// - 表达式不是合法权限规则 → **不**放行，并记诊断；宁可漏跑也不误跑
/// - 合法则按 allow 口径（`strict = true`）匹配：命令替换、子命令边界都算不命中
///
/// `tool_arguments` 是 JSON 文本；解析不出来按无参数处理（`Bash(git *)` 这类
/// 依赖参数的条件自然不命中）。
pub fn condition_matches(
    condition: Option<&str>,
    tool_name: Option<&str>,
    tool_arguments: Option<&str>,
) -> bool {
    let Some(raw) = condition.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return true;
    };
    let Some(spec) = crate::core::policy::PermissionRuleSpec::parse(raw) else {
        crate::utils::logging::append_debug_log_line(&format!(
            "[Hooks] `if` 条件 `{}` 不是合法权限规则，已跳过该 hook",
            raw
        ));
        return false;
    };
    let args = tool_arguments
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .unwrap_or(serde_json::Value::Null);
    spec.matches(tool_name.unwrap_or_default(), &args, true)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HookStore {
    pub hooks: Vec<ManagedHook>,
}

#[derive(Debug, Clone)]
struct HookStoreCacheEntry {
    modified_at_unix_ms: Option<u128>,
    file_len: u64,
    store: HookStore,
    checked_at: Instant,
}

fn hook_store_cache() -> &'static Mutex<HashMap<PathBuf, HookStoreCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, HookStoreCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn file_fingerprint(metadata: &std::fs::Metadata) -> (Option<u128>, u64) {
    let modified_at_unix_ms = metadata
        .modified()
        .ok()
        .and_then(|ts| ts.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis());
    (modified_at_unix_ms, metadata.len())
}

fn hook_store_cache_ttl() -> Duration {
    static TTL: OnceLock<Duration> = OnceLock::new();
    *TTL.get_or_init(|| {
        let ttl_ms = std::env::var("STAR_HOOK_STORE_CACHE_TTL_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(1500);
        Duration::from_millis(ttl_ms)
    })
}

pub fn hooks_file_path(project_root: &Path) -> PathBuf {
    let root = crate::core::utils::paths::resolve_project_root(project_root);
    crate::core::utils::paths::star_path(&root, "hooks.json")
}

pub async fn load_store(project_root: &Path) -> Result<HookStore, String> {
    let path = hooks_file_path(project_root);
    if let Ok(cache) = hook_store_cache().lock() {
        if let Some(entry) = cache.get(&path) {
            if entry.checked_at.elapsed() <= hook_store_cache_ttl() {
                return Ok(entry.store.clone());
            }
        }
    }

    if !path.exists() {
        let store = HookStore::default();
        if let Ok(mut cache) = hook_store_cache().lock() {
            cache.insert(
                path,
                HookStoreCacheEntry {
                    modified_at_unix_ms: None,
                    file_len: 0,
                    store: store.clone(),
                    checked_at: Instant::now(),
                },
            );
        }
        return Ok(store);
    }

    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|e| format!("failed to stat {}: {}", path.display(), e))?;
    let (modified_at_unix_ms, file_len) = file_fingerprint(&metadata);

    if let Ok(cache) = hook_store_cache().lock() {
        if let Some(entry) = cache.get(&path) {
            if entry.modified_at_unix_ms == modified_at_unix_ms && entry.file_len == file_len {
                return Ok(entry.store.clone());
            }
        }
    }

    let text = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;

    if text.trim().is_empty() {
        let store = HookStore::default();
        if let Ok(mut cache) = hook_store_cache().lock() {
            cache.insert(
                path,
                HookStoreCacheEntry {
                    modified_at_unix_ms,
                    file_len,
                    store: store.clone(),
                    checked_at: Instant::now(),
                },
            );
        }
        return Ok(store);
    }

    let store: HookStore = serde_json::from_str(&text)
        .map_err(|e| format!("failed to parse {}: {}", path.display(), e))?;

    if let Ok(mut cache) = hook_store_cache().lock() {
        cache.insert(
            path,
            HookStoreCacheEntry {
                modified_at_unix_ms,
                file_len,
                store: store.clone(),
                checked_at: Instant::now(),
            },
        );
    }

    Ok(store)
}

pub async fn save_store(project_root: &Path, store: &HookStore) -> Result<(), String> {
    let path = hooks_file_path(project_root);

    let text = serde_json::to_string_pretty(store)
        .map_err(|e| format!("failed to serialize hook store: {}", e))?;

    crate::core::utils::atomic_file::atomic_write_async(&path, text.as_bytes())
        .await
        .map_err(|e| format!("failed to write {}: {}", path.display(), e))?;

    match tokio::fs::metadata(&path).await {
        Ok(metadata) => {
            let (modified_at_unix_ms, file_len) = file_fingerprint(&metadata);
            if let Ok(mut cache) = hook_store_cache().lock() {
                cache.insert(
                    path,
                    HookStoreCacheEntry {
                        modified_at_unix_ms,
                        file_len,
                        store: store.clone(),
                        checked_at: Instant::now(),
                    },
                );
            }
        }
        Err(_) => {
            if let Ok(mut cache) = hook_store_cache().lock() {
                cache.remove(&path);
            }
        }
    }

    Ok(())
}

pub async fn list_hooks(project_root: &Path) -> Result<Vec<ManagedHook>, String> {
    let store = load_store(project_root).await?;
    let mut hooks = store.hooks;
    // 持久化 store（`.star/hooks.json`）是项目级来源，默认拒绝；只有工作区被
    // 明确信任时才允许执行。未信任时整份 store 跳过并记日志。
    let store_allowed =
        crate::core::config::trusted_folders::project_source_allowed(project_root, false, false);
    if !store_allowed && !hooks.is_empty() {
        for hook in &hooks {
            crate::core::config::trusted_folders::log_untrusted_project_source(
                project_root,
                ".star/hooks.json",
                &hook.name,
            );
        }
        hooks.clear();
    }
    // 持久化 store 里的 hook 一律是非 managed 来源（屏蔽手写信任字段）。
    for hook in &mut hooks {
        hook.source_kind = Some(SettingsSource::Unmanaged);
    }

    // 兼容风格的 hooks：写在 settings.json 的 `hooks` 段里。
    // 只读，不进 `store`，所以 `/hooks add|remove` 动不了它们，用户自己维护。
    // 项目级 settings 文件的信任门控在 settings_hooks 内部完成。
    hooks.extend(super::settings_hooks::load_settings_hooks_with_source(
        project_root,
    ));

    let plugin_allowed = store_allowed;
    for plugin_hook in crate::core::plugins::discover_plugin_hooks(project_root).await? {
        let Some(event) = ManagedHookEvent::parse(&plugin_hook.event) else {
            continue;
        };
        // 插件 hook 来自 `.star/extensions`（项目级）或 `~/.star/extensions`（用户级）。
        // 用户级插件不受门控；项目级插件 hook 只有工作区受信才加载。
        let is_user_level = is_user_plugin_hook(&plugin_hook.working_dir);
        if !is_user_level && !plugin_allowed {
            crate::core::config::trusted_folders::log_untrusted_project_source(
                project_root,
                "plugin hook",
                &plugin_hook.name,
            );
            continue;
        }

        hooks.push(ManagedHook {
            name: plugin_hook.name,
            event,
            command: plugin_hook.command,
            timeout_secs: plugin_hook.timeout_secs,
            blocking: plugin_hook.blocking,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            source: Some(plugin_hook.source),
            source_kind: Some(SettingsSource::Unmanaged),
            working_dir: Some(plugin_hook.working_dir),
            matcher: None,
            if_condition: None,
            once: false,
            status_message: None,
            args: None,
            run_async: false,
            async_rewake: false,
        });
    }

    let decision =
        super::policy::resolve_hooks_gate(project_root).map_err(|error| error.diagnostic())?;
    super::policy::apply_hooks_gate(&mut hooks, decision);
    Ok(hooks)
}

/// 插件 hook 是否来自用户级扩展目录（`~/.star/extensions`，遵循 `STAR_CONFIG_DIR`）。
/// 用户自己安装的插件不受工作区信任门控；项目 `.star/extensions` 下的插件受控。
fn is_user_plugin_hook(working_dir: &Path) -> bool {
    let user_ext = crate::core::config::storage::Storage::global_star_dir().join("extensions");
    let normalized_dir = crate::core::utils::paths::normalize_path(working_dir);
    let normalized_user = crate::core::utils::paths::normalize_path(&user_ext);
    normalized_dir.starts_with(&normalized_user) && normalized_dir != normalized_user
}

pub async fn has_enabled_hooks_for_events(
    project_root: &Path,
    events: &[ManagedHookEvent],
) -> Result<bool, String> {
    let hooks = list_hooks(project_root).await?;
    Ok(hooks
        .iter()
        .any(|hook| hook.enabled && events.contains(&hook.event)))
}

pub async fn add_hook(
    project_root: &Path,
    name: String,
    event: ManagedHookEvent,
    command: String,
    timeout_secs: u64,
    blocking: bool,
) -> Result<ManagedHook, String> {
    if name.trim().is_empty() {
        return Err("hook name cannot be empty".to_string());
    }
    if command.trim().is_empty() {
        return Err("hook command cannot be empty".to_string());
    }

    let mut store = load_store(project_root).await?;
    if store.hooks.iter().any(|h| h.name == name) {
        return Err(format!("hook '{}' already exists", name));
    }

    let now = Utc::now().timestamp();
    let hook = ManagedHook {
        name,
        event,
        command,
        timeout_secs: timeout_secs.max(1),
        blocking,
        enabled: true,
        created_at: now,
        updated_at: now,
        source: None,
        source_kind: Some(SettingsSource::Unmanaged),
        working_dir: None,
        matcher: None,
        if_condition: None,
        once: false,
        status_message: None,
        args: None,
        run_async: false,
        async_rewake: false,
    };

    store.hooks.push(hook.clone());
    save_store(project_root, &store).await?;

    Ok(hook)
}

pub async fn remove_hook(project_root: &Path, name: &str) -> Result<bool, String> {
    let mut store = load_store(project_root).await?;
    let before = store.hooks.len();
    store.hooks.retain(|h| h.name != name);

    if store.hooks.len() == before {
        return Ok(false);
    }

    save_store(project_root, &store).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{condition_matches, matcher_matches, ManagedHookEvent};

    /// 事件名是对外契约 —— 外部 harness 的 settings.json 按这些名字挂 hook。
    /// 改名会让已配置的 hook 静默失效。
    #[test]
    fn event_names_are_stable() {
        for (event, expected) in [
            (ManagedHookEvent::PermissionRequest, "PermissionRequest"),
            (ManagedHookEvent::PermissionDenied, "PermissionDenied"),
            (ManagedHookEvent::PostToolUseFailure, "PostToolUseFailure"),
            (ManagedHookEvent::StopFailure, "StopFailure"),
            (ManagedHookEvent::SubagentStart, "SubagentStart"),
            (ManagedHookEvent::PostCompact, "PostCompact"),
        ] {
            assert_eq!(event.as_str(), expected);
        }
    }

    /// 外部工具兼容的事件名必须能被 `parse` 认出来 ——
    /// 否则用户在 settings.json 里写 "PermissionRequest" 会被静默忽略。
    #[test]
    fn claude_code_event_names_parse() {
        for name in [
            "PermissionRequest",
            "permission_request",
            "PermissionDenied",
            "PostToolUseFailure",
            "StopFailure",
            "SubagentStart",
            "PostCompact",
        ] {
            assert!(
                ManagedHookEvent::parse(name).is_some(),
                "事件名 {name} 解析不出来"
            );
        }
    }

    /// 反序列化也要认（settings.json 里的事件名走这条路）。
    #[test]
    fn claude_code_event_names_deserialize() {
        for name in [
            "PermissionRequest",
            "PermissionDenied",
            "PostToolUseFailure",
            "StopFailure",
            "SubagentStart",
            "PostCompact",
        ] {
            let parsed: Result<ManagedHookEvent, _> =
                serde_json::from_value(serde_json::json!(name));
            assert!(parsed.is_ok(), "事件名 {name} 反序列化失败");
        }
    }

    /// 生命周期事件名是对外契约：外部 harness 的 settings.json 按这些名字挂 hook。
    #[test]
    fn lifecycle_event_names_are_stable_parse_and_round_trip() {
        for (event, name) in [
            (ManagedHookEvent::PostToolBatch, "PostToolBatch"),
            (ManagedHookEvent::ConfigChange, "ConfigChange"),
            (ManagedHookEvent::InstructionsLoaded, "InstructionsLoaded"),
            (ManagedHookEvent::CwdChanged, "CwdChanged"),
            (ManagedHookEvent::FileChanged, "FileChanged"),
            (ManagedHookEvent::Elicitation, "Elicitation"),
            (ManagedHookEvent::WorktreeCreate, "WorktreeCreate"),
            (ManagedHookEvent::PreModelSwitch, "PreModelSwitch"),
            (ManagedHookEvent::PostModelSwitch, "PostModelSwitch"),
        ] {
            assert_eq!(event.as_str(), name);
            // settings.json 里的事件名要能被解析出来，否则用户配了等于没配
            assert_eq!(
                ManagedHookEvent::parse(name),
                Some(event.clone()),
                "事件名 {name} 解析不出来"
            );
            // 序列化往返：`.star/hooks.json` 存的是同一套名字
            let text = serde_json::to_string(&event).expect("serialize");
            assert_eq!(text, format!("\"{name}\""));
            let back: ManagedHookEvent = serde_json::from_str(&text).expect("deserialize");
            assert_eq!(back, event);
        }
    }

    /// 未知事件名仍然要被拒 —— 不能变成"什么都接受"。
    #[test]
    fn unknown_event_names_are_rejected() {
        assert!(ManagedHookEvent::parse("NoSuchEvent").is_none());
    }

    /// `if` 是 matcher 之上的第二层条件：命中才跑，不命中就跳过。
    #[test]
    fn if_condition_gates_on_tool_and_arguments() {
        let git_args = r#"{"command":"git status"}"#;
        let build_args = r#"{"command":"cargo test"}"#;
        // 没配条件 = 不过滤，与 matcher 同口径
        assert!(condition_matches(None, Some("Bash"), Some(git_args)));
        assert!(condition_matches(Some("   "), None, None));
        // 同时限定工具名与命令
        assert!(condition_matches(
            Some("Bash(git *)"),
            Some("Bash"),
            Some(git_args)
        ));
        assert!(!condition_matches(
            Some("Bash(git *)"),
            Some("Bash"),
            Some(build_args)
        ));
        assert!(!condition_matches(
            Some("Bash(git *)"),
            Some("Edit"),
            Some(git_args)
        ));
        // 只限定工具名
        assert!(condition_matches(Some("Write"), Some("Write"), None));
        assert!(!condition_matches(Some("Write"), Some("Read"), None));
    }

    /// 解析不出来的条件一律不放行：宁可漏跑一条 hook，也不能让它绕过用户的门槛。
    #[test]
    fn malformed_if_condition_fails_closed() {
        assert!(!condition_matches(Some("[unclosed"), Some("Bash"), None));
        // 事件没有工具名时，依赖工具名的条件不命中
        assert!(!condition_matches(Some("Bash(git *)"), None, None));
        // 参数不是 JSON 时按无参数处理，依赖命令的条件不命中
        assert!(!condition_matches(
            Some("Bash(git *)"),
            Some("Bash"),
            Some("not json")
        ));
    }

    /// 回归：matcher 正则结果被缓存后语义不变；非法正则仍按原逻辑拒绝。
    #[test]
    fn matcher_regex_cache_preserves_semantics() {
        assert!(matcher_matches(Some("Edit.*"), Some("Edit")));
        assert!(matcher_matches(Some("Edit.*"), Some("NotebookEdit")));
        assert!(matcher_matches(Some("Edit.*"), Some("Edit")));
        assert!(!matcher_matches(Some("Edit.*"), Some("Bash")));
        assert!(!matcher_matches(Some("[unclosed"), Some("Bash")));
    }

    /// 项目级 `.star/hooks.json` 默认拒绝：未信任工作区时 `list_hooks` 不返回
    /// 其中的 hook，且不影响用户级（`~/.star/settings.json`）的 hook；工作区
    /// 被明确信任后项目级 hook 才会返回。
    #[tokio::test]
    async fn project_hooks_are_denied_until_the_workspace_is_trusted() {
        use crate::core::hooks::store::{list_hooks, save_store, HookStore, ManagedHook};

        let temp = tempfile::tempdir().expect("temp project");
        let project = temp.path().join("project");
        let isolated = temp.path().join("config");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&isolated).unwrap();
        let previous = std::env::var_os("STAR_CONFIG_DIR");
        std::env::set_var("STAR_CONFIG_DIR", &isolated);

        // 项目级 `.star/hooks.json` 里的 hook（可随仓库提交）。
        let project_hook: ManagedHook = serde_json::from_value(serde_json::json!({
            "name": "project-hook", "event": "SessionStart",
            "command": "echo project", "timeout_secs": 5,
            "blocking": false, "enabled": true,
            "created_at": 0, "updated_at": 0
        }))
        .unwrap();
        save_store(
            &project,
            &HookStore {
                hooks: vec![project_hook],
            },
        )
        .await
        .unwrap();

        // 用户级 settings（隔离目录下）里的 hook：不受工作区信任影响。
        std::fs::write(
            isolated.join("settings.json"),
            r#"{"hooks":{"SessionStart":[{"hooks":[
                 {"type":"command","command":"echo user-level"}]}]}}"#,
        )
        .unwrap();

        let before = list_hooks(&project).await.unwrap();
        assert!(
            before.iter().all(|h| h.name != "project-hook"),
            "未信任工作区时项目级 hook 必须被拒绝：{before:?}"
        );
        assert!(
            before.iter().any(|h| h.command == "echo user-level"),
            "用户级 hook 不受工作区信任影响：{before:?}"
        );

        crate::core::config::trusted_folders::mark_dir_trusted_for_test(&project);
        let after = list_hooks(&project).await.unwrap();
        assert!(
            after.iter().any(|h| h.name == "project-hook"),
            "工作区被信任后项目级 hook 应返回：{after:?}"
        );
        crate::core::config::trusted_folders::clear_dir_trusted_for_test(&project);

        match previous {
            Some(value) => std::env::set_var("STAR_CONFIG_DIR", value),
            None => std::env::remove_var("STAR_CONFIG_DIR"),
        }
    }
}

//! MCP 配置文件的多作用域读取。
//!
//! # 为什么不止一个文件
//!
//! starcode 原来只读 `.star/mcp.json`（项目级）。但绝大多数 MCP server 是
//! **用户级**的 —— 用户在 Cursor / Codex 等工具里配一次，到哪都能用。
//! 只读项目级文件的后果是：用户明明配了 `exa`，`ToolSearch` 却永远搜不到
//! `mcp__exa__*`，因为这些 server 压根没进 registry。
//!
//! 三档作用域（见 `docs/09-compatibility-baseline.md` §1.7）：
//!
//! | 作用域 | 文件 | 谁写的 |
//! |---|---|---|
//! | project | `.mcp.json`（项目根）/ `.star/mcp.json`（starcode 自有） | 仓库里，通常随代码提交 |
//! | user | `~/.claude.json` 的 `mcpServers` / `~/.star/mcp.json` | 用户自己 |
//! | local | `.mcp.json` 里 `projects.<path>.mcpServers` | 用户自己，绑定当前目录 |
//!
//! 合并顺序 = 覆盖顺序：**project 覆盖 user 覆盖 local**（
//! 项目里的配置最具体，优先级最高）。
//!
//! # 为什么读 `~/.claude.json`
//!
//! 用户已经在外部工具里配好的 server，不该要求他再配一遍。`~/.claude.json`
//! 里的 `mcpServers` 就是那个"用户级"作用域。读它同时也让 starcode 和外部工具
//! 看到同一批 server —— 两边工具名一致（`mcp__<server>__<tool>`），
//! 互相可调用。
//!
//! 读法很保守：只取 `mcpServers` 顶格键，**不碰** `projects`（那是外部工具的会话
//! 状态，结构和外部工具自己的私有格式耦合很深，且含大量与 MCP 无关的字段）。
//! 需要项目级的 server 时，用 `.mcp.json` —— 那才是外部工具认的项目级位置。

use crate::core::mcp::types::McpError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct WindsurfMcpConfig {
    #[serde(default, rename = "mcpServers", alias = "mcp_servers")]
    pub mcp_servers: HashMap<String, WindsurfMcpServer>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct WindsurfMcpServer {
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub env: Option<HashMap<String, String>>,
    pub disabled: Option<bool>,
    #[serde(rename = "type", alias = "transport_type")]
    pub transport_type: Option<String>,
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<HashMap<String, String>>,
}

/// 一次读取的来源。诊断信息用 —— 用户得知道 server 到底是从哪来的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpConfigScope {
    /// 项目根的 `.mcp.json`（外部工具认的项目级位置）
    ProjectDotMcp,
    /// 项目自己的 `.star/mcp.json`（starcode 自有位置）
    ProjectStar,
    /// 用户级 `~/.claude.json` 的 `mcpServers`
    UserClaudeJson,
    /// 用户级 `~/.star/mcp.json`
    UserStar,
}

impl McpConfigScope {
    pub fn label(&self) -> &'static str {
        match self {
            McpConfigScope::ProjectDotMcp => "project (.mcp.json)",
            McpConfigScope::ProjectStar => "project (.star/mcp.json)",
            McpConfigScope::UserClaudeJson => "user (~/.claude.json)",
            McpConfigScope::UserStar => "user (~/.star/mcp.json)",
        }
    }
}

/// 一个 server 连同它来自哪个作用域。
#[derive(Debug, Clone)]
pub struct McpServerEntry {
    pub name: String,
    pub server: WindsurfMcpServer,
    pub scope: McpConfigScope,
}

pub fn project_star_mcp_path() -> PathBuf {
    crate::core::utils::paths::get_mcp_config_path()
}

fn user_star_mcp_path() -> PathBuf {
    crate::core::config::storage::Storage::global_star_dir().join("mcp.json")
}

/// 项目根的 `.mcp.json`：外部工具认的项目级位置。
///
/// 刻意**不**向上找：外部工具只看项目根那一个文件。往上找会让 monorepo 里
/// 父目录的 server 渗进子项目，作用域就说不清了。
fn project_dot_mcp_path() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    let path = cwd.join(crate::core::utils::paths::MCP_JSON_FILE);
    path.exists().then_some(path)
}

/// 用户级 `~/.claude.json`。
fn user_claude_json_path() -> Option<PathBuf> {
    if crate::core::config::storage::Storage::has_custom_global_root() {
        return None;
    }
    let home = dirs::home_dir()?;
    let path = home.join(crate::core::utils::paths::CLAUDE_JSON_FILE);
    path.exists().then_some(path)
}

/// `~/.claude.json` 里我们只认 `mcpServers` 顶格键。
///
/// 刻意只认这一个键：这个文件是外部工具的全局状态，`projects` 里塞着会话历史、
/// 缓存标志等大量与 MCP 无关的结构，而且外部工具自己会改它的格式。认它的代价
/// 远大于收益 —— 用户级 server 就该放 `mcpServers`。
#[derive(Debug, Deserialize)]
struct ClaudeJsonMcpRoot {
    #[serde(default, rename = "mcpServers", alias = "mcp_servers")]
    mcp_servers: HashMap<String, WindsurfMcpServer>,
}

async fn load_config_from_path(path: &Path) -> Result<WindsurfMcpConfig, McpError> {
    let content = tokio::fs::read_to_string(path).await?;
    if content.trim().is_empty() {
        return Ok(WindsurfMcpConfig::default());
    }

    let cfg: WindsurfMcpConfig =
        crate::core::config::json_with_comments::parse_json_with_comments(&content)?;
    Ok(cfg)
}

async fn load_claude_json_config(path: &Path) -> Result<WindsurfMcpConfig, McpError> {
    let content = tokio::fs::read_to_string(path).await?;
    if content.trim().is_empty() {
        return Ok(WindsurfMcpConfig::default());
    }
    let root: ClaudeJsonMcpRoot =
        crate::core::config::json_with_comments::parse_json_with_comments(&content)?;
    Ok(WindsurfMcpConfig {
        mcp_servers: root.mcp_servers,
    })
}

/// 容错读取用户级 `~/.claude.json`。
///
/// `~/.claude.json` 是外部工具的全局状态文件，包含大量与 MCP 无关的字段。
/// 任何读取或解析失败（文件消失、JSON 非法、字段类型不符）都只记一条日志
/// （仅路径与错误摘要，不落文件内容）并返回空配置，避免一个损坏的外部文件
/// 阻断 starcode 自己的所有 MCP 作用域。
async fn load_claude_json_config_tolerant(path: &Path) -> WindsurfMcpConfig {
    match load_claude_json_config(path).await {
        Ok(cfg) => cfg,
        Err(err) => {
            crate::utils::logging::append_debug_log_line(&format!(
                "[MCP] 忽略无法解析的 ~/.claude.json（{}）: {}",
                path.display(),
                err
            ));
            WindsurfMcpConfig::default()
        }
    }
}

/// 读**单个**作用域的 MCP 配置。
///
/// 写操作（`/mcp add` 等）必须用它：写回用户级文件会破坏别人的配置，
/// 写回 `.star/mcp.json` 才是 starcode 自己的位置。
pub async fn load_project_mcp_config() -> Result<WindsurfMcpConfig, McpError> {
    let path = project_star_mcp_path();
    if !path.exists() {
        return Ok(WindsurfMcpConfig::default());
    }
    load_config_from_path(&path).await
}

/// server 是否为 stdio 传输（会 spawn 本地子进程）。
fn is_stdio_server(server: &WindsurfMcpServer) -> bool {
    match server.transport_type.as_deref() {
        Some(t) => t.eq_ignore_ascii_case("stdio"),
        None => server.url.is_none(),
    }
}

/// 项目级来源（`.mcp.json` / `.star/mcp.json`）是否允许自动启动其 stdio server。
/// 默认拒绝：只有工作区被 `TrustedFolders` 明确信任时才允许；用户级作用域不受影响。
fn project_mcp_stdio_allowed(cwd: &Path) -> bool {
    crate::core::config::trusted_folders::project_source_allowed(cwd, false, false)
}

/// 未信任工作区时，从项目级配置层里剔除 stdio server 并记日志（只记 server 名，
/// 不记 command/args）。返回剔除数量。
fn drop_untrusted_project_stdio(
    cfg: &mut WindsurfMcpConfig,
    cwd: &Path,
    scope_label: &str,
) -> usize {
    let names: Vec<String> = cfg
        .mcp_servers
        .iter()
        .filter(|(_, server)| is_stdio_server(server))
        .map(|(name, _)| name.clone())
        .collect();
    for name in &names {
        crate::core::config::trusted_folders::log_untrusted_project_source(cwd, scope_label, name);
        cfg.mcp_servers.remove(name);
    }
    names.len()
}

/// 读**所有**作用域合并后的 MCP 配置。
///
/// 合并顺序 = 覆盖顺序，
/// `user (~/.claude.json)` → `user (~/.star/mcp.json)` → `project (.mcp.json)`
/// → `project (.star/mcp.json)`。越靠后优先级越高 —— 项目配置最具体。
///
/// 同名 server 由**优先级更高**的作用域整个替换（不是逐字段合并）：
/// 两处都配了 `exa` 时，用户会以为改了一处就生效了，实际行为必须可预测。
///
/// 未受信工作区：项目级来源的 stdio server 会被跳过（不启动子进程），用户级 server
/// 不受影响；HTTP/SSE 等不 spawn 本地进程的 server 保持原有合并行为。
pub async fn load_effective_mcp_config() -> Result<WindsurfMcpConfig, McpError> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_dot = project_dot_mcp_path();
    let project_star = {
        let path = project_star_mcp_path();
        path.exists().then_some(path)
    };
    let user_claude = user_claude_json_path();
    load_effective_mcp_config_with(
        &cwd,
        project_dot.as_deref(),
        project_star.as_deref(),
        user_claude.as_deref(),
    )
    .await
}

/// `load_effective_mcp_config` 的可测试实现：项目级配置路径、信任判定用的 cwd
/// 与用户级 `~/.claude.json` 路径由调用方显式给出。`user_claude` 为 `None` 时
/// 跳过该作用域（与隔离全局配置根的行为一致）。
///
/// 用户级 `~/.claude.json` 走容错读取：读取/解析失败时记日志并忽略该层，
/// 不影响 `~/.star/mcp.json` 与项目级配置；其余层的错误仍原样传播。
pub(crate) async fn load_effective_mcp_config_with(
    cwd: &Path,
    project_dot: Option<&Path>,
    project_star: Option<&Path>,
    user_claude: Option<&Path>,
) -> Result<WindsurfMcpConfig, McpError> {
    let mut merged = WindsurfMcpConfig::default();
    let project_allowed = project_mcp_stdio_allowed(cwd);

    // user (~/.claude.json) —— 外部工具文件，损坏时只忽略该层
    if let Some(path) = user_claude {
        let cfg = load_claude_json_config_tolerant(path).await;
        merge_into(&mut merged, cfg);
    }

    // user (~/.star/mcp.json)
    let user_star = user_star_mcp_path();
    if user_star.exists() {
        let cfg = load_config_from_path(&user_star).await?;
        merge_into(&mut merged, cfg);
    }

    // project (.mcp.json)
    if let Some(path) = project_dot.filter(|path| path.exists()) {
        let mut cfg = load_config_from_path(path).await?;
        if !project_allowed {
            drop_untrusted_project_stdio(&mut cfg, cwd, "mcp (.mcp.json)");
        }
        merge_into(&mut merged, cfg);
    }

    // project (.star/mcp.json) —— starcode 自有位置，优先级最高
    if let Some(path) = project_star.filter(|path| path.exists()) {
        let mut cfg = load_config_from_path(path).await?;
        if !project_allowed {
            drop_untrusted_project_stdio(&mut cfg, cwd, "mcp (.star/mcp.json)");
        }
        merge_into(&mut merged, cfg);
    }

    Ok(merged)
}

/// 读所有作用域，并保留每个 server 的来源（诊断用）。
///
/// 未受信工作区时，项目级来源的 stdio server 会被跳过（与
/// `load_effective_mcp_config` 保持一致），避免 UI 列表与 agent 实际启动的
/// server 集合不一致。
pub async fn load_effective_mcp_servers() -> Result<Vec<McpServerEntry>, McpError> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_dot = project_dot_mcp_path();
    let project_star = {
        let path = project_star_mcp_path();
        path.exists().then_some(path)
    };
    let user_claude = user_claude_json_path();
    load_effective_mcp_servers_with(
        &cwd,
        project_dot.as_deref(),
        project_star.as_deref(),
        user_claude.as_deref(),
    )
    .await
}

/// `load_effective_mcp_servers` 的可测试实现，与
/// [`load_effective_mcp_config_with`] 同口径。
pub(crate) async fn load_effective_mcp_servers_with(
    cwd: &Path,
    project_dot: Option<&Path>,
    project_star: Option<&Path>,
    user_claude: Option<&Path>,
) -> Result<Vec<McpServerEntry>, McpError> {
    let mut merged = WindsurfMcpConfig::default();
    let mut sources: HashMap<String, McpConfigScope> = HashMap::new();
    let project_allowed = project_mcp_stdio_allowed(cwd);

    let mut layers: Vec<(McpConfigScope, WindsurfMcpConfig)> = Vec::new();

    if let Some(path) = user_claude {
        layers.push((
            McpConfigScope::UserClaudeJson,
            load_claude_json_config_tolerant(path).await,
        ));
    }

    let user_star = user_star_mcp_path();
    if user_star.exists() {
        layers.push((
            McpConfigScope::UserStar,
            load_config_from_path(&user_star).await?,
        ));
    }

    if let Some(path) = project_dot.filter(|path| path.exists()) {
        let mut cfg = load_config_from_path(path).await?;
        if !project_allowed {
            drop_untrusted_project_stdio(&mut cfg, cwd, "mcp (.mcp.json)");
        }
        layers.push((McpConfigScope::ProjectDotMcp, cfg));
    }

    if let Some(path) = project_star.filter(|path| path.exists()) {
        let mut cfg = load_config_from_path(path).await?;
        if !project_allowed {
            drop_untrusted_project_stdio(&mut cfg, cwd, "mcp (.star/mcp.json)");
        }
        layers.push((McpConfigScope::ProjectStar, cfg));
    }

    for (scope, cfg) in layers {
        for (name, server) in cfg.mcp_servers {
            sources.insert(name.clone(), scope.clone());
            merged.mcp_servers.insert(name, server);
        }
    }

    let mut entries: Vec<McpServerEntry> = merged
        .mcp_servers
        .into_iter()
        .map(|(name, server)| {
            let scope = sources
                .get(&name)
                .cloned()
                .unwrap_or(McpConfigScope::ProjectStar);
            McpServerEntry {
                name,
                server,
                scope,
            }
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

fn merge_into(target: &mut WindsurfMcpConfig, source: WindsurfMcpConfig) {
    for (name, server) in source.mcp_servers {
        target.mcp_servers.insert(name, server);
    }
}

pub async fn save_project_mcp_config(config: &WindsurfMcpConfig) -> Result<(), McpError> {
    let path = project_star_mcp_path();
    let content = serde_json::to_string_pretty(config)?;
    crate::core::utils::atomic_file::atomic_write_async(&path, content.as_bytes()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn project_http_headers_survive_loading_and_round_trip() {
        let dir = tempfile::tempdir().expect("isolated MCP config directory");
        let path = dir.path().join(".mcp.json");
        tokio::fs::write(
            &path,
            r#"{"mcpServers":{"fixture":{"type":"http","url":"https://example.invalid/mcp","headers":{"X-Fixture":"fixture-value"}}}}"#,
        )
        .await
        .expect("write fixture");
        let config = load_config_from_path(&path)
            .await
            .expect("load project config");
        let serialized = serde_json::to_value(config).expect("serialize project config");
        assert_eq!(
            serialized["mcpServers"]["fixture"]["headers"]["X-Fixture"],
            "fixture-value"
        );
    }

    #[test]
    fn merge_order_lets_higher_scope_replace_the_whole_server() {
        let mut target = WindsurfMcpConfig::default();
        let mut lower = WindsurfMcpConfig::default();
        lower.mcp_servers.insert(
            "exa".to_string(),
            WindsurfMcpServer {
                command: Some("lower".to_string()),
                args: None,
                env: None,
                disabled: None,
                transport_type: None,
                url: None,
                headers: None,
            },
        );
        let mut higher = WindsurfMcpConfig::default();
        higher.mcp_servers.insert(
            "exa".to_string(),
            WindsurfMcpServer {
                command: Some("higher".to_string()),
                args: None,
                env: None,
                disabled: None,
                transport_type: None,
                url: None,
                headers: None,
            },
        );

        merge_into(&mut target, lower);
        merge_into(&mut target, higher);

        // 整条替换，不逐字段合并 —— 行为必须可预测。
        assert_eq!(
            target
                .mcp_servers
                .get("exa")
                .and_then(|s| s.command.clone()),
            Some("higher".to_string())
        );
    }

    #[test]
    fn claude_json_reader_ignores_everything_but_mcp_servers() {
        // `~/.claude.json` 是个大杂烩：会话状态、缓存标志、projects……
        // 只认 `mcpServers`，其余一概不碰。
        let raw = r#"{
            "numStartups": 42,
            "userID": "abc",
            "projects": {"/tmp/x": {"mcpServers": {"ignored": {"command": "no"}}}},
            "mcpServers": {"exa": {"command": "npx", "args": ["-y", "exa-mcp-server"]}}
        }"#;
        let root: ClaudeJsonMcpRoot =
            crate::core::config::json_with_comments::parse_json_with_comments(raw).unwrap();
        assert_eq!(root.mcp_servers.len(), 1);
        assert!(root.mcp_servers.contains_key("exa"));
    }

    /// 项目级 `.mcp.json` / `.star/mcp.json` 的 stdio server 默认拒绝：
    /// 未信任工作区时不进入生效配置（因此不会被注册/启动），信任后才进入。
    /// HTTP server 不 spawn 本地进程，不受影响；用户级作用域也不受影响。
    #[tokio::test]
    async fn project_stdio_servers_are_denied_until_the_workspace_is_trusted() {
        let temp = tempfile::tempdir().expect("temp project");
        let project = temp.path().join("project");
        let isolated = temp.path().join("config");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&isolated).unwrap();
        let previous = std::env::var_os("STAR_CONFIG_DIR");
        std::env::set_var("STAR_CONFIG_DIR", &isolated);

        let dot_mcp = project.join(".mcp.json");
        tokio::fs::write(
            &dot_mcp,
            r#"{"mcpServers":{"project-stdio":{"type":"stdio","command":"must-not-run"},"project-http":{"type":"http","url":"https://example.invalid/mcp"}}}"#,
        )
        .await
        .unwrap();
        // 用户级 server（隔离目录下）：不受工作区信任影响。
        tokio::fs::write(
            isolated.join("mcp.json"),
            r#"{"mcpServers":{"user-stdio":{"type":"stdio","command":"user-cmd"}}}"#,
        )
        .await
        .unwrap();

        let before = load_effective_mcp_config_with(&project, Some(&dot_mcp), None, None)
            .await
            .unwrap();
        assert!(
            !before.mcp_servers.contains_key("project-stdio"),
            "未信任工作区时项目级 stdio server 必须被拒绝：{:?}",
            before.mcp_servers.keys().collect::<Vec<_>>()
        );
        assert!(
            before.mcp_servers.contains_key("project-http"),
            "HTTP server 不 spawn 本地进程，保持合并行为"
        );
        assert!(
            before.mcp_servers.contains_key("user-stdio"),
            "用户级 server 不受工作区信任影响"
        );

        crate::core::config::trusted_folders::mark_dir_trusted_for_test(&project);
        let after = load_effective_mcp_config_with(&project, Some(&dot_mcp), None, None)
            .await
            .unwrap();
        assert!(
            after.mcp_servers.contains_key("project-stdio"),
            "工作区被信任后项目级 stdio server 应进入生效配置"
        );
        crate::core::config::trusted_folders::clear_dir_trusted_for_test(&project);

        match previous {
            Some(value) => std::env::set_var("STAR_CONFIG_DIR", value),
            None => std::env::remove_var("STAR_CONFIG_DIR"),
        }
    }

    /// 测试用：把 `STAR_CONFIG_DIR` 指向隔离目录并关闭文件日志，Drop 时恢复。
    struct IsolatedConfigDir {
        previous_config_dir: Option<std::ffi::OsString>,
        previous_log_enabled: Option<std::ffi::OsString>,
    }

    impl IsolatedConfigDir {
        fn new(dir: &Path) -> Self {
            let previous_config_dir = std::env::var_os("STAR_CONFIG_DIR");
            let previous_log_enabled = std::env::var_os("STAR_LOG_ENABLED");
            std::env::set_var("STAR_CONFIG_DIR", dir);
            std::env::set_var("STAR_LOG_ENABLED", "0");
            Self {
                previous_config_dir,
                previous_log_enabled,
            }
        }
    }

    impl Drop for IsolatedConfigDir {
        fn drop(&mut self) {
            match self.previous_config_dir.take() {
                Some(value) => std::env::set_var("STAR_CONFIG_DIR", value),
                None => std::env::remove_var("STAR_CONFIG_DIR"),
            }
            match self.previous_log_enabled.take() {
                Some(value) => std::env::set_var("STAR_LOG_ENABLED", value),
                None => std::env::remove_var("STAR_LOG_ENABLED"),
            }
        }
    }

    /// 损坏的 `~/.claude.json` 只应被忽略，不得阻断项目 `.mcp.json` 与
    /// `~/.star/mcp.json`；合法 claude.json 的 `mcpServers` 仍正常合并。
    #[tokio::test]
    async fn broken_claude_json_is_ignored_and_other_scopes_still_load() {
        let temp = tempfile::tempdir().expect("temp root");
        let project = temp.path().join("project");
        let isolated = temp.path().join("config");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&isolated).unwrap();
        let _guard = IsolatedConfigDir::new(&isolated);

        let dot_mcp = project.join(".mcp.json");
        tokio::fs::write(
            &dot_mcp,
            r#"{"mcpServers":{"project-http":{"type":"http","url":"https://example.invalid/mcp"}}}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(
            isolated.join("mcp.json"),
            r#"{"mcpServers":{"user-star":{"type":"http","url":"https://example.invalid/star"}}}"#,
        )
        .await
        .unwrap();

        // 1. 非法 JSON：返回 Ok，项目 server 仍在，claude.json 不贡献任何 server。
        let broken_claude = temp.path().join("broken-claude.json");
        tokio::fs::write(&broken_claude, "{not valid json")
            .await
            .unwrap();
        let cfg =
            load_effective_mcp_config_with(&project, Some(&dot_mcp), None, Some(&broken_claude))
                .await
                .expect("损坏的 claude.json 不应让合并返回 Err");
        assert!(
            cfg.mcp_servers.contains_key("project-http"),
            "项目 .mcp.json 的 http server 必须保留：{:?}",
            cfg.mcp_servers.keys().collect::<Vec<_>>()
        );
        assert!(
            !cfg.mcp_servers.contains_key("broken-claude"),
            "损坏的 claude.json 不应贡献任何 server"
        );

        // 4. 同一份损坏 claude.json 不影响隔离目录下的 ~/.star/mcp.json。
        assert!(
            cfg.mcp_servers.contains_key("user-star"),
            "~/.star/mcp.json 的 server 必须照常加载：{:?}",
            cfg.mcp_servers.keys().collect::<Vec<_>>()
        );

        // 3. load_effective_mcp_servers_with 同样容错，并保留来源作用域。
        let entries =
            load_effective_mcp_servers_with(&project, Some(&dot_mcp), None, Some(&broken_claude))
                .await
                .expect("损坏的 claude.json 不应让 servers 列表返回 Err");
        let project_entry = entries
            .iter()
            .find(|entry| entry.name == "project-http")
            .expect("项目 server 应出现在 entries 中");
        assert_eq!(project_entry.scope, McpConfigScope::ProjectDotMcp);
        let star_entry = entries
            .iter()
            .find(|entry| entry.name == "user-star")
            .expect("用户级 ~/.star/mcp.json server 应出现在 entries 中");
        assert_eq!(star_entry.scope, McpConfigScope::UserStar);

        // 字段类型不符（mcpServers 不是对象）同样按容错处理。
        let wrong_shape_claude = temp.path().join("wrong-shape-claude.json");
        tokio::fs::write(
            &wrong_shape_claude,
            r#"{"mcpServers":["not-an-object"],"numStartups":1}"#,
        )
        .await
        .unwrap();
        let cfg = load_effective_mcp_config_with(
            &project,
            Some(&dot_mcp),
            None,
            Some(&wrong_shape_claude),
        )
        .await
        .expect("字段类型不符的 claude.json 不应让合并返回 Err");
        assert!(cfg.mcp_servers.contains_key("project-http"));

        // 2. 合法 claude.json 的 mcpServers 仍被合并，来源为 UserClaudeJson。
        let valid_claude = temp.path().join("valid-claude.json");
        tokio::fs::write(
            &valid_claude,
            r#"{"numStartups":7,"mcpServers":{"user-claude":{"type":"http","url":"https://example.invalid/mcp"}}}"#,
        )
        .await
        .unwrap();
        let cfg =
            load_effective_mcp_config_with(&project, Some(&dot_mcp), None, Some(&valid_claude))
                .await
                .expect("合法 claude.json 应正常加载");
        assert!(
            cfg.mcp_servers.contains_key("user-claude"),
            "合法 claude.json 的 mcpServers 应被合并：{:?}",
            cfg.mcp_servers.keys().collect::<Vec<_>>()
        );
        assert!(cfg.mcp_servers.contains_key("project-http"));
        let entries =
            load_effective_mcp_servers_with(&project, Some(&dot_mcp), None, Some(&valid_claude))
                .await
                .expect("合法 claude.json 应正常加载");
        let claude_entry = entries
            .iter()
            .find(|entry| entry.name == "user-claude")
            .expect("合法 claude.json 的 server 应出现在 entries 中");
        assert_eq!(claude_entry.scope, McpConfigScope::UserClaudeJson);

        // 5. 反向确认：项目 .mcp.json 自身损坏时错误仍按原样传播。
        let broken_dot = project.join("broken.mcp.json");
        tokio::fs::write(&broken_dot, "{not valid json")
            .await
            .unwrap();
        assert!(
            load_effective_mcp_config_with(
                &project,
                Some(&broken_dot),
                None,
                Some(&broken_claude),
            )
            .await
            .is_err(),
            "starcode 自己的项目配置损坏时错误必须传播"
        );
    }
}

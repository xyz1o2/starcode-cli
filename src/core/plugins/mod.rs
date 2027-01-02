mod lifecycle;
pub mod marketplace;
pub mod mcp;
mod tool;

pub use lifecycle::{
    run_plugin_lifecycle, run_plugin_lifecycle_for_plugin, PluginLifecycleExecution,
    PluginLifecycleStage, PluginRuntimeLifecycle,
};
pub use mcp::{
    is_valid_plugin_mcp_server_name, is_valid_plugin_name, qualify_plugin_mcp_server_name,
    PluginMcpServerConfig, ResolvedPluginMcpServer,
};
pub use tool::build_plugin_declarative_tools;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;

mod types;
pub(crate) use types::*;

fn storage(project_root: &Path) -> crate::core::config::storage::Storage {
    crate::core::config::storage::Storage::new(project_root.to_path_buf())
}

/// 安装范围对应的存储根目录：user → 用户主目录，project → 项目根
pub fn scope_target_dir(project_root: &Path, scope: &str) -> PathBuf {
    if scope == SCOPE_USER {
        dirs::home_dir().unwrap_or_else(|| project_root.to_path_buf())
    } else {
        project_root.to_path_buf()
    }
}

/// 安装入口的插件名闸门：名字必须是 `[a-zA-Z0-9-]`。
///
/// 与发现端（`discover_plugin_*` 的 `is_valid_plugin_name` 跳过）同一条规则，
/// 但在**装的时候**就拒绝，而不是装完静默不加载 —— 否则用户面对
/// 「/plugin 显示已装、什么都调不着」，排查全靠翻 debug 日志。原因见
/// `mcp::is_valid_plugin_name`：插件名带 `_` 时工具名往返必然拆错。
fn validate_new_plugin_name(plugin_name: &str) -> Result<(), String> {
    if is_valid_plugin_name(plugin_name) {
        return Ok(());
    }
    Err(format!(
        "invalid plugin name `{plugin_name}`: only [a-zA-Z0-9-] is allowed (underscores in a plugin name break the tool-name round-trip, so the plugin would be installed but never load)"
    ))
}

/// 校验已存在的插件路径在规范化（解析符号链接、折叠 `..`）后仍位于插件根目录之内。
///
/// 名字闸门（`validate_new_plugin_name`）已经挡住 `..`、路径分隔符与绝对路径；
/// 这里再兜一层，防止插件目录本身是指向根目录之外的符号链接时被
/// `remove_dir_all` 或 `git pull` 误操作。`plugin_path` 必须已存在。
fn ensure_plugin_path_within_plugins_dir(
    plugins_dir: &Path,
    plugin_path: &Path,
) -> Result<(), String> {
    let dir_canonical = plugins_dir.canonicalize().map_err(|e| {
        format!(
            "failed to resolve plugins directory {}: {}",
            plugins_dir.display(),
            e
        )
    })?;
    let path_canonical = plugin_path.canonicalize().map_err(|e| {
        format!(
            "failed to resolve plugin path {}: {}",
            plugin_path.display(),
            e
        )
    })?;
    if !path_canonical.starts_with(&dir_canonical) {
        return Err(format!(
            "plugin path escapes plugins directory: {} (resolved to {})",
            plugin_path.display(),
            path_canonical.display()
        ));
    }
    Ok(())
}

fn scope_storage(project_root: &Path, scope: &str) -> crate::core::config::storage::Storage {
    crate::core::config::storage::Storage::new(scope_target_dir(project_root, scope))
}

pub fn plugins_dir(project_root: &Path) -> PathBuf {
    plugins_dir_scoped(project_root, SCOPE_PROJECT)
}

pub fn plugins_dir_scoped(project_root: &Path, scope: &str) -> PathBuf {
    if scope == SCOPE_USER {
        crate::core::config::storage::Storage::global_star_dir().join("extensions")
    } else {
        scope_storage(project_root, scope).extensions_dir()
    }
}

pub fn manifest_path(project_root: &Path) -> PathBuf {
    manifest_path_scoped(project_root, SCOPE_PROJECT)
}

pub fn manifest_path_scoped(project_root: &Path, scope: &str) -> PathBuf {
    plugins_dir_scoped(project_root, scope).join("star-extension.json")
}

async fn ensure_parent(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("failed to create {}: {}", parent.display(), e))?;
        }
    }
    Ok(())
}

pub async fn load_manifest(project_root: &Path) -> Result<PluginManifest, String> {
    load_manifest_scoped(project_root, SCOPE_PROJECT).await
}

pub async fn load_manifest_scoped(
    project_root: &Path,
    scope: &str,
) -> Result<PluginManifest, String> {
    let path = manifest_path_scoped(project_root, scope);
    if !path.exists() {
        return Ok(PluginManifest::default());
    }

    let text = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;

    if text.trim().is_empty() {
        return Ok(PluginManifest::default());
    }

    serde_json::from_str(&text).map_err(|e| format!("failed to parse {}: {}", path.display(), e))
}

pub async fn save_manifest(project_root: &Path, manifest: &PluginManifest) -> Result<(), String> {
    save_manifest_scoped(project_root, SCOPE_PROJECT, manifest).await
}

pub async fn save_manifest_scoped(
    project_root: &Path,
    scope: &str,
    manifest: &PluginManifest,
) -> Result<(), String> {
    let path = manifest_path_scoped(project_root, scope);
    let text = serde_json::to_string_pretty(manifest)
        .map_err(|e| format!("failed to serialize plugin manifest: {}", e))?;
    crate::core::utils::atomic_file::atomic_write_async(&path, text.as_bytes())
        .await
        .map_err(|e| format!("failed to write {}: {}", path.display(), e))
}

pub async fn list_plugins(project_root: &Path) -> Result<Vec<PluginEntry>, String> {
    let manifest = load_manifest(project_root).await?;
    Ok(manifest.plugins)
}

pub async fn resolve_installed_plugins(project_root: &Path) -> Result<Vec<ResolvedPlugin>, String> {
    // 合并两个安装范围：project 优先于 user（同名覆盖）
    let mut entries: Vec<PluginEntry> = Vec::new();
    for scope in [SCOPE_USER, SCOPE_PROJECT] {
        let list = load_manifest_scoped(project_root, scope).await?.plugins;
        for mut e in list {
            // manifest 里的插件名是安装/卸载/更新拼接路径的唯一来源，
            // 非法名字（含 `..`、路径分隔符、绝对路径等）不能进入解析结果，
            // 否则 UI 面板会把越界路径当成可卸载项。
            if !is_valid_plugin_name(&e.name) {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[plugin] manifest entry {:?} in {} scope skipped: name must be [a-zA-Z0-9-]",
                    e.name, scope
                ));
                continue;
            }
            e.scope = scope.to_string();
            entries.push(e);
        }
    }
    // 去重：project 覆盖 user（后写入者保留）
    let mut seen = std::collections::HashSet::new();
    let mut deduped = Vec::with_capacity(entries.len());
    for e in entries.into_iter().rev() {
        if seen.insert(e.name.clone()) {
            deduped.push(e);
        }
    }
    deduped.reverse();

    let mut resolved = Vec::with_capacity(deduped.len());

    for entry in deduped {
        let root = plugins_dir_scoped(project_root, &entry.scope).join(&entry.name);
        let root_exists = root.exists();
        let (manifest_path, runtime_manifest, runtime_error) = if root_exists {
            resolve_runtime_manifest(&root).await
        } else {
            (
                None,
                None,
                Some(format!("plugin directory not found: {}", root.display())),
            )
        };
        let runtime_warnings = runtime_manifest
            .as_ref()
            .map(|manifest| validate_runtime_manifest(&entry.name, manifest))
            .unwrap_or_default();

        resolved.push(ResolvedPlugin {
            entry,
            root,
            root_exists,
            manifest_path,
            runtime_manifest,
            runtime_error,
            runtime_warnings,
        });
    }

    Ok(resolved)
}

pub async fn inspect_plugin(
    project_root: &Path,
    plugin_name: &str,
) -> Result<Option<ResolvedPlugin>, String> {
    // 名字闸门：inspect 不直接拼路径（路径拼接在 resolve_installed_plugins），
    // 但调用方（inspect/validate/enable/disable）都用它按名查找，非法名字
    // 直接拒绝，避免下游把越界名字当作可操作插件。
    validate_new_plugin_name(plugin_name)?;
    let plugins = resolve_installed_plugins(project_root).await?;
    Ok(plugins
        .into_iter()
        .find(|plugin| plugin.entry.name == plugin_name))
}

pub async fn discover_plugin_hooks(
    project_root: &Path,
) -> Result<Vec<PluginHookRegistration>, String> {
    let plugins = resolve_installed_plugins(project_root).await?;
    let mut hooks = Vec::new();

    for plugin in plugins {
        if !plugin.entry.enabled {
            continue;
        }

        // 插件名字符校验：含 `_`（或其它非 `[a-zA-Z0-9-]`）的插件名会让
        // 工具名拆回时必然算不出注册键（见 `mcp::server_name_from_tool_name`）。
        // 跳过而不是带病注册 —— 否则装了一个不可调用的 server 却看不出来为什么。
        if !is_valid_plugin_name(&plugin.entry.name) {
            crate::utils::logging::append_debug_log_line(&format!(
                "[MCP] plugin {:?} skipped: name must be [a-zA-Z0-9-] (underscores break tool-name round-trip)",
                plugin.entry.name
            ));
            continue;
        }

        let Some(runtime_manifest) = plugin.runtime_manifest.as_ref() else {
            continue;
        };

        for (event, specs) in &runtime_manifest.hooks {
            for (index, spec) in specs.iter().enumerate() {
                let spec = spec.command_spec();
                if spec.enabled == Some(false) || spec.command.trim().is_empty() {
                    continue;
                }

                hooks.push(PluginHookRegistration {
                    name: spec.name.unwrap_or_else(|| {
                        format!(
                            "plugin:{}:{}:{}",
                            plugin.entry.name,
                            event.trim(),
                            index + 1
                        )
                    }),
                    event: event.trim().to_string(),
                    command: spec.command.trim().to_string(),
                    timeout_secs: spec.timeout.unwrap_or(20).max(1),
                    blocking: spec.blocking.unwrap_or(false),
                    source: format!("plugin:{}", plugin.entry.name),
                    working_dir: plugin.root.clone(),
                });
            }
        }
    }

    Ok(hooks)
}

pub async fn discover_plugin_commands(
    project_root: &Path,
) -> Result<Vec<ResolvedPluginCommand>, String> {
    let plugins = resolve_installed_plugins(project_root).await?;
    let mut commands = Vec::new();

    for plugin in plugins {
        if !plugin.entry.enabled {
            continue;
        }

        // 插件名字符校验：含 `_`（或其它非 `[a-zA-Z0-9-]`）的插件名会让
        // 工具名拆回时必然算不出注册键（见 `mcp::server_name_from_tool_name`）。
        // 跳过而不是带病注册 —— 否则装了一个不可调用的 server 却看不出来为什么。
        if !is_valid_plugin_name(&plugin.entry.name) {
            crate::utils::logging::append_debug_log_line(&format!(
                "[MCP] plugin {:?} skipped: name must be [a-zA-Z0-9-] (underscores break tool-name round-trip)",
                plugin.entry.name
            ));
            continue;
        }

        let Some(runtime_manifest) = plugin.runtime_manifest.as_ref() else {
            continue;
        };

        for command in &runtime_manifest.commands {
            let name = command.name.trim();
            if !command.is_enabled()
                || name.is_empty()
                || command.command.trim().is_empty()
                || !is_valid_plugin_command_name(name)
            {
                continue;
            }

            commands.push(ResolvedPluginCommand {
                name: name.to_string(),
                description: command.description.trim().to_string(),
                command: command.command.trim().to_string(),
                timeout_secs: command.timeout.unwrap_or(120).max(1),
                source: format!("plugin:{}", plugin.entry.name),
                plugin_name: plugin.entry.name.clone(),
                working_dir: plugin.root.clone(),
            });
        }
    }

    Ok(commands)
}

pub async fn discover_plugin_tools(project_root: &Path) -> Result<Vec<ResolvedPluginTool>, String> {
    let plugins = resolve_installed_plugins(project_root).await?;
    let mut tools = Vec::new();

    for plugin in plugins {
        if !plugin.entry.enabled {
            continue;
        }

        // 插件名字符校验：含 `_`（或其它非 `[a-zA-Z0-9-]`）的插件名会让
        // 工具名拆回时必然算不出注册键（见 `mcp::server_name_from_tool_name`）。
        // 跳过而不是带病注册 —— 否则装了一个不可调用的 server 却看不出来为什么。
        if !is_valid_plugin_name(&plugin.entry.name) {
            crate::utils::logging::append_debug_log_line(&format!(
                "[MCP] plugin {:?} skipped: name must be [a-zA-Z0-9-] (underscores break tool-name round-trip)",
                plugin.entry.name
            ));
            continue;
        }

        let Some(runtime_manifest) = plugin.runtime_manifest.as_ref() else {
            continue;
        };

        for tool in &runtime_manifest.tools {
            let name = tool.name.trim();
            if !tool.is_enabled()
                || name.is_empty()
                || tool.command.trim().is_empty()
                || !is_valid_plugin_tool_name(name)
            {
                continue;
            }

            tools.push(ResolvedPluginTool {
                name: name.to_string(),
                description: tool.description.trim().to_string(),
                input_schema: tool.input_schema.clone(),
                command: tool.command.trim().to_string(),
                args: tool.args.clone(),
                required_permission: tool.required_permission,
                source: format!("plugin:{}", plugin.entry.name),
                plugin_name: plugin.entry.name.clone(),
                working_dir: plugin.root.clone(),
                project_root: project_root.to_path_buf(),
            });
        }
    }

    Ok(tools)
}

pub async fn discover_plugin_mcp_servers(
    project_root: &Path,
) -> Result<Vec<ResolvedPluginMcpServer>, String> {
    let plugins = resolve_installed_plugins(project_root).await?;
    let mut servers = Vec::new();

    for plugin in plugins {
        if !plugin.entry.enabled {
            continue;
        }

        // 插件名字符校验：含 `_`（或其它非 `[a-zA-Z0-9-]`）的插件名会让
        // 工具名拆回时必然算不出注册键（见 `mcp::server_name_from_tool_name`）。
        // 跳过而不是带病注册 —— 否则装了一个不可调用的 server 却看不出来为什么。
        if !is_valid_plugin_name(&plugin.entry.name) {
            crate::utils::logging::append_debug_log_line(&format!(
                "[MCP] plugin {:?} skipped: name must be [a-zA-Z0-9-] (underscores break tool-name round-trip)",
                plugin.entry.name
            ));
            continue;
        }

        let Some(runtime_manifest) = plugin.runtime_manifest.as_ref() else {
            continue;
        };

        for (server_name, config) in &runtime_manifest.mcp_servers {
            let server_name = server_name.trim();
            if config.disabled == Some(true)
                || server_name.is_empty()
                || config.command.trim().is_empty()
                || !is_valid_plugin_mcp_server_name(server_name)
            {
                continue;
            }

            servers.push(ResolvedPluginMcpServer {
                plugin_name: plugin.entry.name.clone(),
                server_name: server_name.to_string(),
                qualified_name: qualify_plugin_mcp_server_name(&plugin.entry.name, server_name),
                config: config.clone(),
                working_dir: plugin.root.clone(),
                project_root: project_root.to_path_buf(),
            });
        }
    }

    Ok(servers)
}

pub async fn resolve_plugin_command(
    project_root: &Path,
    command_name: &str,
) -> Result<Option<ResolvedPluginCommand>, String> {
    let name = command_name.trim();
    if name.is_empty() {
        return Ok(None);
    }

    let matches = discover_plugin_commands(project_root)
        .await?
        .into_iter()
        .filter(|command| command.name == name)
        .collect::<Vec<_>>();

    if matches.len() > 1 {
        let sources = matches
            .iter()
            .map(|command| command.source.clone())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "plugin command `{}` is ambiguous across {}",
            name, sources
        ));
    }

    Ok(matches.into_iter().next())
}

pub async fn execute_plugin_command(
    project_root: &Path,
    command_name: &str,
    args: &[String],
) -> Result<Option<PluginCommandExecution>, String> {
    let Some(command) = resolve_plugin_command(project_root, command_name).await? else {
        return Ok(None);
    };

    let args_json =
        serde_json::to_string(args).map_err(|e| format!("failed to encode plugin args: {}", e))?;
    let args_joined = args.join(" ");

    let mut process = if cfg!(target_os = "windows") {
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.arg("/C").arg(&command.command);
        cmd
    } else {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-lc").arg(&command.command);
        cmd
    };

    process.current_dir(&command.working_dir);
    process.env("STAR_PLUGIN_COMMAND_NAME", &command.name);
    process.env("STAR_PLUGIN_SOURCE", &command.source);
    process.env("STAR_PLUGIN_WORKING_DIR", &command.working_dir);
    process.env("STAR_PLUGIN_PROJECT_ROOT", project_root);
    process.env("STAR_PLUGIN_ARGS", &args_joined);
    process.env("STAR_PLUGIN_ARGS_JSON", &args_json);
    process.env("STAR_PLUGIN_ARGC", args.len().to_string());
    process.env("PAGER", "cat");
    process.env("GIT_PAGER", "cat");
    process.env("GIT_TERMINAL_PROMPT", "0");
    process.env("CI", "1");
    process.stdin(Stdio::null());
    process.stdout(Stdio::piped());
    process.stderr(Stdio::piped());

    let output = tokio::time::timeout(
        std::time::Duration::from_secs(command.timeout_secs),
        process.output(),
    )
    .await;

    let execution = match output {
        Ok(Ok(output)) => PluginCommandExecution {
            command_name: command.name,
            plugin_name: command.plugin_name,
            source: command.source,
            stdout: String::from_utf8_lossy(&output.stdout).trim().to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            exit_code: output.status.code(),
            success: output.status.success(),
            timed_out: false,
        },
        Ok(Err(error)) => PluginCommandExecution {
            command_name: command.name,
            plugin_name: command.plugin_name,
            source: command.source,
            stdout: String::new(),
            stderr: format!("failed to execute plugin command: {}", error),
            exit_code: None,
            success: false,
            timed_out: false,
        },
        Err(_) => PluginCommandExecution {
            command_name: command.name,
            plugin_name: command.plugin_name,
            source: command.source,
            stdout: String::new(),
            stderr: format!("plugin command timed out after {}s", command.timeout_secs),
            exit_code: None,
            success: false,
            timed_out: true,
        },
    };

    Ok(Some(execution))
}

async fn prepare_install_destination(
    project_root: &Path,
    plugin_name: &str,
    scope: &str,
) -> Result<PathBuf, String> {
    let dst_root = plugins_dir_scoped(project_root, scope);
    if !dst_root.exists() {
        tokio::fs::create_dir_all(&dst_root)
            .await
            .map_err(|e| format!("failed to create plugin dir {}: {}", dst_root.display(), e))?;
    }

    let dst = dst_root.join(plugin_name);
    if dst.exists() {
        if dst.is_dir() {
            tokio::fs::remove_dir_all(&dst).await.map_err(|e| {
                format!(
                    "failed to replace existing plugin dir {}: {}",
                    dst.display(),
                    e
                )
            })?;
        } else {
            tokio::fs::remove_file(&dst).await.map_err(|e| {
                format!(
                    "failed to replace existing plugin file {}: {}",
                    dst.display(),
                    e
                )
            })?;
        }
    }

    Ok(dst)
}

async fn upsert_manifest_entry(
    project_root: &Path,
    plugin_name: &str,
    source: String,
    install_type: &str,
    scope: &str,
) -> Result<PluginEntry, String> {
    let mut manifest = load_manifest_scoped(project_root, scope).await?;
    manifest.plugins.retain(|p| p.name != plugin_name);

    let entry = PluginEntry {
        name: plugin_name.to_string(),
        source,
        install_type: install_type.to_string(),
        installed_at: Utc::now().timestamp(),
        enabled: true,
        scope: scope.to_string(),
    };

    manifest.plugins.push(entry.clone());
    save_manifest_scoped(project_root, scope, &manifest).await?;
    Ok(entry)
}

pub async fn install_plugin_local(
    project_root: &Path,
    source: &Path,
    plugin_name: &str,
    scope: &str,
) -> Result<PluginEntry, String> {
    if !source.exists() {
        return Err(format!("source path does not exist: {}", source.display()));
    }
    validate_new_plugin_name(plugin_name)?;

    let dst = prepare_install_destination(project_root, plugin_name, scope).await?;

    if source.is_file() {
        tokio::fs::copy(source, &dst)
            .await
            .map_err(|e| format!("failed to copy plugin file: {}", e))?;
    } else {
        copy_dir_recursive(source, &dst)?;
    }

    upsert_manifest_entry(
        project_root,
        plugin_name,
        source.to_string_lossy().to_string(),
        "local",
        scope,
    )
    .await
}

pub async fn install_plugin_git(
    project_root: &Path,
    source: &str,
    plugin_name: &str,
    git_ref: Option<&str>,
    scope: &str,
) -> Result<PluginEntry, String> {
    // 漏斗闸门：所有安装路径（local / git / marketplace）分别在装之前拒绝
    // 非法插件名，而不是装完靠发现端静默跳过。
    validate_new_plugin_name(plugin_name)?;

    let dst = prepare_install_destination(project_root, plugin_name, scope).await?;

    let clone = tokio::process::Command::new("git")
        .arg("clone")
        .arg(source)
        .arg(&dst)
        .output()
        .await
        .map_err(|e| format!("failed to run `git clone`: {}", e))?;
    if !clone.status.success() {
        let _ = tokio::fs::remove_dir_all(&dst).await;
        return Err(format!(
            "git clone failed (source={}): {}",
            source,
            summarize_process_output(&clone)
        ));
    }

    if let Some(reference) = git_ref.filter(|r| !r.trim().is_empty()) {
        let checkout = tokio::process::Command::new("git")
            .arg("-C")
            .arg(&dst)
            .arg("checkout")
            .arg(reference)
            .output()
            .await
            .map_err(|e| format!("failed to run `git checkout`: {}", e))?;
        if !checkout.status.success() {
            let _ = tokio::fs::remove_dir_all(&dst).await;
            return Err(format!(
                "git checkout failed (ref={}): {}",
                reference,
                summarize_process_output(&checkout)
            ));
        }
    }

    let recorded_source = if let Some(reference) = git_ref.filter(|r| !r.trim().is_empty()) {
        format!("{}#{}", source, reference)
    } else {
        source.to_string()
    };

    upsert_manifest_entry(project_root, plugin_name, recorded_source, "git", scope).await
}

pub struct UpdatePluginResult {
    pub plugin_name: String,
    pub install_type: String,
    pub output: String,
    pub success: bool,
    pub error: Option<String>,
}

pub async fn update_plugin(
    project_root: &Path,
    plugin_name: &str,
) -> Result<UpdatePluginResult, String> {
    // 名字闸门：拒绝 `..`、路径分隔符、绝对路径等越界插件名，
    // 防止 `git -C <root> pull` 作用到插件目录之外。
    validate_new_plugin_name(plugin_name)?;

    let plugin = inspect_plugin(project_root, plugin_name)
        .await?
        .ok_or_else(|| format!("plugin `{}` not found", plugin_name))?;

    if !plugin.root_exists {
        return Ok(UpdatePluginResult {
            plugin_name: plugin_name.to_string(),
            install_type: plugin.entry.install_type.clone(),
            output: String::new(),
            success: false,
            error: Some(format!(
                "plugin directory does not exist: {}",
                plugin.root.display()
            )),
        });
    }

    let plugins_dir = plugins_dir_scoped(project_root, &plugin.entry.scope);
    ensure_plugin_path_within_plugins_dir(&plugins_dir, &plugin.root)?;

    match plugin.entry.install_type.as_str() {
        "git" => {
            let git_dir = plugin.root.join(crate::core::utils::paths::GIT_DIR);
            if !git_dir.exists() {
                return Ok(UpdatePluginResult {
                    plugin_name: plugin_name.to_string(),
                    install_type: "git".to_string(),
                    output: String::new(),
                    success: false,
                    error: Some(format!(
                        "plugin directory is not a git repo: {}",
                        plugin.root.display()
                    )),
                });
            }

            let pull = tokio::process::Command::new("git")
                .arg("-C")
                .arg(&plugin.root)
                .arg("pull")
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .await
                .map_err(|e| format!("failed to run `git pull`: {}", e))?;

            if pull.status.success() {
                // scope 感知：插件的 entry 记在哪份 manifest 就更新哪份 ——
                // user scope 装的插件以前被写进 project manifest，循环空转。
                let mut manifest = load_manifest_scoped(project_root, &plugin.entry.scope).await?;
                for entry in manifest.plugins.iter_mut() {
                    if entry.name == plugin_name {
                        entry.installed_at = Utc::now().timestamp();
                        break;
                    }
                }
                save_manifest_scoped(project_root, &plugin.entry.scope, &manifest).await?;
            }

            let out = summarize_process_output(&pull);
            Ok(UpdatePluginResult {
                plugin_name: plugin_name.to_string(),
                install_type: "git".to_string(),
                output: out.clone(),
                success: pull.status.success(),
                error: if pull.status.success() {
                    None
                } else {
                    Some(out)
                },
            })
        }
        "local" => {
            let source_path = std::path::PathBuf::from(&plugin.entry.source);
            if !source_path.exists() {
                return Ok(UpdatePluginResult {
                    plugin_name: plugin_name.to_string(),
                    install_type: "local".to_string(),
                    output: String::new(),
                    success: false,
                    error: Some(format!(
                        "local source path no longer exists: {}",
                        plugin.entry.source
                    )),
                });
            }
            match install_plugin_local(project_root, &source_path, plugin_name, &plugin.entry.scope)
                .await
            {
                Ok(_) => Ok(UpdatePluginResult {
                    plugin_name: plugin_name.to_string(),
                    install_type: "local".to_string(),
                    output: format!("re-copied from {}", plugin.entry.source),
                    success: true,
                    error: None,
                }),
                Err(e) => Ok(UpdatePluginResult {
                    plugin_name: plugin_name.to_string(),
                    install_type: "local".to_string(),
                    output: String::new(),
                    success: false,
                    error: Some(e),
                }),
            }
        }
        t => Ok(UpdatePluginResult {
            plugin_name: plugin_name.to_string(),
            install_type: t.to_string(),
            output: String::new(),
            success: false,
            error: Some(format!("unsupported install type for update: `{}`", t)),
        }),
    }
}

pub async fn remove_plugin(project_root: &Path, plugin_name: &str) -> Result<bool, String> {
    // 名字闸门：拒绝 `..`、路径分隔符、绝对路径等越界插件名，
    // 防止 `plugins_dir.join(plugin_name)` 落到插件目录之外被 `remove_dir_all` 删除。
    validate_new_plugin_name(plugin_name)?;

    // 范围感知卸载：project 优先，其次 user
    let mut removed_any = false;
    for scope in [SCOPE_PROJECT, SCOPE_USER] {
        let plugins_dir = plugins_dir_scoped(project_root, scope);
        let plugin_path = plugins_dir.join(plugin_name);
        let mut removed_fs = false;
        if plugin_path.exists() {
            ensure_plugin_path_within_plugins_dir(&plugins_dir, &plugin_path)?;
            removed_fs = true;
            removed_any = true;
            if plugin_path.is_dir() {
                let _ = tokio::fs::remove_dir_all(&plugin_path).await;
            } else {
                let _ = tokio::fs::remove_file(&plugin_path).await;
            }
        }

        let mut manifest = load_manifest_scoped(project_root, scope).await?;
        let before = manifest.plugins.len();
        manifest.plugins.retain(|p| p.name != plugin_name);
        if before != manifest.plugins.len() {
            removed_any = true;
            save_manifest_scoped(project_root, scope, &manifest).await?;
        }
        if removed_fs {
            break; // 命中即止（同范围 FS+manifest 清理完）
        }
    }

    Ok(removed_any)
}

pub async fn set_plugin_enabled(
    project_root: &Path,
    plugin_name: &str,
    enabled: bool,
) -> Result<Option<PluginEnabledUpdate>, String> {
    // 范围感知启停：project 优先，其次 user
    for scope in [SCOPE_PROJECT, SCOPE_USER] {
        let mut manifest = load_manifest_scoped(project_root, scope).await?;
        let Some(entry) = manifest
            .plugins
            .iter_mut()
            .find(|entry| entry.name == plugin_name)
        else {
            continue;
        };

        let previous_enabled = entry.enabled;
        let changed = previous_enabled != enabled;
        entry.enabled = enabled;
        let updated = entry.clone();

        if changed {
            save_manifest_scoped(project_root, scope, &manifest).await?;
        }

        return Ok(Some(PluginEnabledUpdate {
            entry: updated,
            previous_enabled,
            changed,
        }));
    }

    Ok(None)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst)
        .map_err(|e| format!("failed to create {}: {}", dst.display(), e))?;

    for entry in walkdir::WalkDir::new(src) {
        let entry = entry.map_err(|e| format!("walkdir error: {}", e))?;
        let path = entry.path();
        let rel = path
            .strip_prefix(src)
            .map_err(|e| format!("strip_prefix error: {}", e))?;
        let target = dst.join(rel);

        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|e| format!("failed to create {}: {}", target.display(), e))?;
        } else {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create {}: {}", parent.display(), e))?;
            }
            std::fs::copy(path, &target).map_err(|e| {
                format!(
                    "failed to copy {} -> {}: {}",
                    path.display(),
                    target.display(),
                    e
                )
            })?;
        }
    }

    Ok(())
}

pub fn normalize_plugin_name(input: &str) -> String {
    let mut out = String::new();
    for c in input.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            // `_` 会破坏工具名往返（P0-2），归一成 `-`：git 仓库名
            // `my_plugin` 推断出的名字装上后必须能被发现，而不是静默不加载。
            if c == '_' {
                out.push('-');
            } else {
                out.push(c);
            }
        }
    }
    out
}

pub fn resolve_plugin_git_source(input: &str) -> String {
    let source = input.trim();
    if looks_like_github_shorthand(source) {
        format!("https://github.com/{}.git", source)
    } else {
        source.to_string()
    }
}

pub fn infer_plugin_name_from_git_source(input: &str) -> Option<String> {
    let mut source = input.trim().trim_end_matches('/');
    if source.is_empty() {
        return None;
    }
    if let Some((left, _)) = source.split_once('#') {
        source = left;
    }

    let mut tail = source;
    if let Some(idx) = source.rfind('/') {
        tail = &source[(idx + 1)..];
    }
    if let Some(idx) = tail.rfind(':') {
        tail = &tail[(idx + 1)..];
    }
    if let Some(stripped) = tail.strip_suffix(".git") {
        tail = stripped;
    }

    let name = normalize_plugin_name(tail);
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

async fn resolve_runtime_manifest(
    plugin_root: &Path,
) -> (
    Option<PathBuf>,
    Option<PluginRuntimeManifest>,
    Option<String>,
) {
    for relative_path in PLUGIN_RUNTIME_MANIFEST_CANDIDATES {
        let candidate = plugin_root.join(relative_path);
        if !candidate.exists() {
            continue;
        }

        let text = match tokio::fs::read_to_string(&candidate).await {
            Ok(text) => text,
            Err(error) => {
                return (
                    Some(candidate.clone()),
                    None,
                    Some(format!("failed to read {}: {}", candidate.display(), error)),
                );
            }
        };

        match crate::core::config::json_with_comments::parse_json_with_comments::<
            PluginRuntimeManifest,
        >(&text)
        {
            Ok(manifest) => return (Some(candidate), Some(manifest), None),
            Err(error) => {
                return (
                    Some(candidate.clone()),
                    None,
                    Some(format!(
                        "failed to parse {}: {}",
                        candidate.display(),
                        error
                    )),
                );
            }
        }
    }

    (None, None, None)
}

fn is_valid_plugin_command_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('/') && !name.chars().any(|ch| ch.is_whitespace())
}

fn is_valid_plugin_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn validate_mcp_servers(servers: &HashMap<String, PluginMcpServerConfig>) -> Vec<String> {
    let mut warnings = Vec::new();

    for (name, config) in servers {
        let name = name.trim();
        if name.is_empty() {
            warnings.push("mcpServers entry has an empty name".to_string());
        } else if !is_valid_plugin_mcp_server_name(name) {
            warnings.push(format!(
                "mcpServers name `{}` is invalid; server names may only use letters, numbers, `_` and `-`",
                name
            ));
        }

        if config.command.trim().is_empty() {
            warnings.push(format!(
                "mcpServers entry `{}` has an empty command",
                if name.is_empty() { "<unnamed>" } else { name }
            ));
        }
    }

    warnings
}

fn validate_runtime_manifest(entry_name: &str, manifest: &PluginRuntimeManifest) -> Vec<String> {
    let mut warnings = Vec::new();

    if let Some(runtime_name) = manifest
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let normalized = normalize_plugin_name(runtime_name);
        if !normalized.is_empty() && normalized != entry_name {
            warnings.push(format!(
                "manifest name `{}` does not match installed plugin name `{}`",
                runtime_name, entry_name
            ));
        }
    }

    let mut hook_names = HashSet::new();
    for (event, specs) in &manifest.hooks {
        if crate::core::hooks::store::ManagedHookEvent::parse(event).is_none() {
            warnings.push(format!(
                "hook event `{}` is not recognized and may be ignored by the runtime",
                event
            ));
        }

        for (index, spec) in specs.iter().enumerate() {
            let spec = spec.command_spec();
            if spec.enabled == Some(false) {
                continue;
            }
            if spec.command.trim().is_empty() {
                warnings.push(format!(
                    "hook entry #{} for event `{}` has an empty command",
                    index + 1,
                    event
                ));
            }

            if let Some(name) = spec
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                if !hook_names.insert(format!("{}:{}", event, name)) {
                    warnings.push(format!(
                        "hook name `{}` is duplicated under event `{}`",
                        name, event
                    ));
                }
            }
        }
    }

    let mut command_names = HashSet::new();
    for (index, command) in manifest.commands.iter().enumerate() {
        if !command.is_enabled() {
            continue;
        }

        let name = command.name.trim();
        if name.is_empty() {
            warnings.push(format!("command entry #{} is missing a name", index + 1));
        } else {
            if !is_valid_plugin_command_name(name) {
                warnings.push(format!(
                    "command `{}` is invalid; slash command names cannot contain whitespace or `/`",
                    name
                ));
            }
            if !command_names.insert(name.to_string()) {
                warnings.push(format!("command `{}` is defined more than once", name));
            }
        }

        if command.command.trim().is_empty() {
            warnings.push(format!(
                "command entry #{} (`{}`) has an empty command",
                index + 1,
                if name.is_empty() { "<unnamed>" } else { name }
            ));
        }
    }

    let mut tool_names = HashSet::new();
    for (index, tool) in manifest.tools.iter().enumerate() {
        if !tool.is_enabled() {
            continue;
        }

        let name = tool.name.trim();
        if name.is_empty() {
            warnings.push(format!("tool entry #{} is missing a name", index + 1));
        } else {
            if !is_valid_plugin_tool_name(name) {
                warnings.push(format!(
                    "tool `{}` is invalid; tool names may only use letters, numbers, `_` and `-`",
                    name
                ));
            }
            if !tool_names.insert(name.to_string()) {
                warnings.push(format!("tool `{}` is defined more than once", name));
            }
        }

        if tool.command.trim().is_empty() {
            warnings.push(format!(
                "tool entry #{} (`{}`) has an empty command",
                index + 1,
                if name.is_empty() { "<unnamed>" } else { name }
            ));
        }
    }

    warnings.extend(validate_lifecycle_stage(
        manifest.lifecycle.init.iter(),
        PluginLifecycleStage::Init,
    ));
    warnings.extend(validate_lifecycle_stage(
        manifest.lifecycle.shutdown.iter(),
        PluginLifecycleStage::Shutdown,
    ));

    warnings.extend(validate_mcp_servers(&manifest.mcp_servers));

    warnings
}

fn validate_lifecycle_stage<'a>(
    specs: impl Iterator<Item = &'a lifecycle::PluginLifecycleSpec>,
    stage: PluginLifecycleStage,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut names: HashSet<String> = HashSet::new();

    for (index, spec) in specs.enumerate() {
        let spec = spec.command_spec();
        if spec.enabled == Some(false) {
            continue;
        }

        if spec.command.trim().is_empty() {
            warnings.push(format!(
                "lifecycle {} entry #{} has an empty command",
                stage.as_str(),
                index + 1
            ));
        }

        if let Some(name) = spec
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name: &&str| !name.is_empty())
        {
            if !names.insert(name.to_string()) {
                warnings.push(format!(
                    "lifecycle {} name `{}` is defined more than once",
                    stage.as_str(),
                    name
                ));
            }
        }
    }

    warnings
}

fn default_plugin_tool_input_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {}
    })
}

fn summarize_process_output(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();

    if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!("exit status {:?}", output.status.code())
    }
}

fn looks_like_github_shorthand(input: &str) -> bool {
    if input.is_empty() || input.contains("://") || input.starts_with("git@") {
        return false;
    }
    if input.contains(' ') || input.contains('\\') || input.starts_with('/') {
        return false;
    }

    let mut parts = input.split('/');
    let owner = parts.next().unwrap_or_default();
    let repo = parts.next().unwrap_or_default();

    if parts.next().is_some() || owner.is_empty() || repo.is_empty() {
        return false;
    }

    let valid_part = |part: &str| {
        part.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    };
    valid_part(owner) && valid_part(repo)
}

#[cfg(test)]
mod install_gate_tests {
    use super::*;

    /// 安装入口必须拒绝带 `_` 的插件名 —— 否则装出「已装但永不加载」的插件，
    /// 用户只能事后翻 debug 日志才知道为什么。
    #[test]
    fn install_rejects_names_that_break_the_tool_name_round_trip() {
        let source = tempfile::tempdir().expect("tmp src");
        let project = tempfile::tempdir().expect("tmp project");
        std::fs::write(source.path().join("marker.txt"), "x").expect("write");

        let err = tokio::runtime::Runtime::new()
            .expect("rt")
            .block_on(install_plugin_local(
                project.path(),
                source.path(),
                "my_plugin",
                SCOPE_PROJECT,
            ))
            .expect_err("underscores must be rejected at install time");
        assert!(
            err.contains("my_plugin"),
            "错误信息里要带上被拒的名字：{err}"
        );

        // manifest 里也不能留下 entry。
        let manifest = tokio::runtime::Runtime::new()
            .expect("rt")
            .block_on(load_manifest(project.path()))
            .expect("manifest");
        assert!(
            manifest.plugins.is_empty(),
            "被拒的安装不能留下 manifest entry：{:?}",
            manifest.plugins
        );
    }

    /// 名字归一：`_` 进不来（会破坏拆名），但也不能把用户输入拍死 ——
    /// git 仓库名 `my_plugin` 归一成 `my-plugin` 后必须能装能被发现。
    #[test]
    fn normalize_turns_underscores_into_hyphens() {
        assert_eq!(normalize_plugin_name("my_plugin"), "my-plugin");
        assert_eq!(normalize_plugin_name("my-plugin"), "my-plugin");
        assert_eq!(normalize_plugin_name("My Plugin!"), "MyPlugin");
        // 归一后的名字必须通过安装闸门 —— 这是这两条规则互锁的本意。
        for name in ["my_plugin", "my-plugin", "exa"] {
            validate_new_plugin_name(&normalize_plugin_name(name))
                .expect("归一后的名字必须能过安装闸门");
        }
    }
}

#[cfg(test)]
mod plugin_name_traversal_tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::Mutex;

    /// 串行化会改写进程环境变量的用例（lib 测试本来就用 `--test-threads=1`）。
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// 把 `STAR_CONFIG_DIR` 指向工作树内的临时目录、关闭日志，并在 Drop 时还原。
    struct PluginTestEnv {
        _config_dir: tempfile::TempDir,
        previous_config_dir: Option<OsString>,
        previous_log_enabled: Option<OsString>,
    }

    impl PluginTestEnv {
        fn install() -> Self {
            let target_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
            std::fs::create_dir_all(&target_root).expect("mkdir target");
            let config_dir = tempfile::tempdir_in(&target_root).expect("tmp config dir");
            let previous_config_dir = std::env::var_os("STAR_CONFIG_DIR");
            let previous_log_enabled = std::env::var_os("STAR_LOG_ENABLED");
            std::env::set_var("STAR_CONFIG_DIR", config_dir.path());
            std::env::set_var("STAR_LOG_ENABLED", "0");
            Self {
                _config_dir: config_dir,
                previous_config_dir,
                previous_log_enabled,
            }
        }
    }

    impl Drop for PluginTestEnv {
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

    /// 构造 `tmp/a/b/c/proj`，在 `tmp/a/b/c` 放哨兵文件，在 `proj` 建 `.star/extensions`。
    fn traversal_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().expect("tmp");
        let c = tmp.path().join("a").join("b").join("c");
        let project_root = c.join("proj");
        std::fs::create_dir_all(plugins_dir(&project_root)).expect("mkdir extensions");
        let sentinel = c.join("sentinel.txt");
        std::fs::write(&sentinel, "keep me").expect("write sentinel");
        (tmp, project_root, sentinel)
    }

    fn run_blocking<T>(fut: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Runtime::new().expect("rt").block_on(fut)
    }

    /// `remove_plugin("../../..")` 必须在名字闸门被拒，且不能删掉插件目录之外的目录。
    #[test]
    fn remove_plugin_rejects_traversal_name_and_keeps_outside_dirs() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = PluginTestEnv::install();
        let (tmp, project_root, sentinel) = traversal_fixture();
        let c_dir = tmp.path().join("a").join("b").join("c");

        let err = run_blocking_remove(&project_root, "../../..")
            .expect_err("traversal name must be rejected");
        assert!(
            err.contains("invalid plugin name") || err.contains("escapes"),
            "unexpected error: {err}"
        );
        assert!(
            c_dir.exists(),
            "outside dir must survive: {}",
            c_dir.display()
        );
        assert!(sentinel.exists(), "sentinel file must survive");
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep me");
    }

    fn run_blocking_remove(project_root: &Path, name: &str) -> Result<bool, String> {
        run_blocking(remove_plugin(project_root, name))
    }

    /// Windows 绝对路径字符串同样必须被拒，且不删任何东西。
    #[test]
    fn remove_plugin_rejects_windows_absolute_path() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = PluginTestEnv::install();
        let (tmp, project_root, sentinel) = traversal_fixture();

        let err = run_blocking_remove(&project_root, "C:\\Windows")
            .expect_err("windows absolute path must be rejected");
        assert!(
            err.contains("invalid plugin name") || err.contains("escapes"),
            "unexpected error: {err}"
        );
        assert!(tmp.path().join("a").join("b").join("c").exists());
        assert!(sentinel.exists());
    }

    /// 合法名字且插件不存在 → `Ok(false)`，不 panic、不报错。
    #[test]
    fn remove_plugin_missing_valid_name_returns_false() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = PluginTestEnv::install();
        let (tmp, project_root, sentinel) = traversal_fixture();

        let removed = run_blocking_remove(&project_root, "valid-name").expect("ok");
        assert!(!removed);
        assert!(sentinel.exists());
        assert!(tmp.path().join("a").join("b").join("c").exists());
    }

    /// `update_plugin("../../..")` 必须被名字闸门拒绝，且不触发 `git pull`。
    #[test]
    fn update_plugin_rejects_traversal_name() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = PluginTestEnv::install();
        let (_tmp, project_root, sentinel) = traversal_fixture();

        let err = match run_blocking(update_plugin(&project_root, "../../..")) {
            Err(err) => err,
            Ok(result) => panic!(
                "traversal name must be rejected, got success={} error={:?}",
                result.success, result.error
            ),
        };
        assert!(
            err.contains("invalid plugin name") || err.contains("escapes"),
            "unexpected error: {err}"
        );
        assert!(sentinel.exists());
    }

    /// `inspect_plugin` 同样拒绝非法插件名。
    #[test]
    fn inspect_plugin_rejects_invalid_name() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = PluginTestEnv::install();
        let (_tmp, project_root, sentinel) = traversal_fixture();

        let err = run_blocking(inspect_plugin(&project_root, "../../.."))
            .expect_err("traversal name must be rejected");
        assert!(
            err.contains("invalid plugin name"),
            "unexpected error: {err}"
        );
        assert!(sentinel.exists());
    }

    /// manifest 里非法名字的 entry 不能进入 `resolve_installed_plugins` 的结果，
    /// 否则 UI 面板会把越界路径当成可卸载项。
    #[test]
    fn resolve_installed_plugins_skips_invalid_manifest_names() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = PluginTestEnv::install();
        let (tmp, project_root, _sentinel) = traversal_fixture();

        let manifest = serde_json::json!({
            "plugins": [
                {
                    "name": "../../evil",
                    "source": "local:./evil",
                    "install_type": "local",
                    "installed_at": 1,
                    "enabled": true,
                    "scope": "project"
                },
                {
                    "name": "good-plugin",
                    "source": "local:./good",
                    "install_type": "local",
                    "installed_at": 1,
                    "enabled": true,
                    "scope": "project"
                }
            ]
        });
        std::fs::write(
            manifest_path(&project_root),
            serde_json::to_string(&manifest).unwrap(),
        )
        .expect("write manifest");
        std::fs::create_dir_all(plugins_dir(&project_root).join("good-plugin"))
            .expect("mkdir good");

        let resolved = run_blocking(resolve_installed_plugins(&project_root)).expect("resolve");
        let names: Vec<&str> = resolved.iter().map(|p| p.entry.name.as_str()).collect();
        assert!(
            !names.contains(&"../../evil"),
            "invalid entry must be skipped: {names:?}"
        );
        assert!(
            names.contains(&"good-plugin"),
            "valid entry kept: {names:?}"
        );
        assert!(tmp.path().exists());
    }

    /// 规范化边界校验：插件目录若是指向插件根之外的符号链接，必须拒绝删改。
    #[cfg(unix)]
    #[test]
    fn remove_plugin_rejects_symlink_escaping_plugins_dir() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = PluginTestEnv::install();
        let tmp = tempfile::tempdir().expect("tmp");
        let project_root = tmp.path().join("proj");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).expect("mkdir outside");
        let outside_sentinel = outside.join("keep.txt");
        std::fs::write(&outside_sentinel, "x").expect("write outside sentinel");
        let extensions = plugins_dir(&project_root);
        std::fs::create_dir_all(&extensions).expect("mkdir extensions");
        std::os::unix::fs::symlink(&outside, extensions.join("linked")).expect("symlink");

        let err = run_blocking_remove(&project_root, "linked")
            .expect_err("symlink escape must be rejected");
        assert!(err.contains("escapes"), "unexpected error: {err}");
        assert!(outside.exists(), "outside dir must survive");
        assert!(outside_sentinel.exists(), "outside sentinel must survive");
    }
}

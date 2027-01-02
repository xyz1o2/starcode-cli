//! 从 settings.json 的 `hooks` 段读取兼容的 hook 定义。
//!
//! StarCode 自己的 hook 存在 `.star/hooks.json`（扁平数组），而兼容写法把
//! hooks 写在 settings.json 里，三层嵌套：
//!
//! ```json
//! {
//!   "hooks": {
//!     "PreToolUse": [
//!       { "matcher": "Bash",
//!         "hooks": [ { "type": "command", "command": "./guard.sh", "timeout": 30 } ] }
//!     ]
//!   }
//! }
//! ```
//!
//! 两者都读。settings.json 里的 hook **只读**（由用户自己维护，和外部工具一样），
//! `/hooks add|remove` 仍然只动 `.star/hooks.json` —— 所以导入项不���被
//! 误删，而本地新增的也不会污染用户提交进仓库的配置。
//!
//! 合并规则：**各层 hooks 累加而非互相替换**；同一个 handler 写进多个
//! settings 文件只跑一次。

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::store::{ManagedHook, ManagedHookEvent};

/// 外部工具对 `command` 类 hook 的默认超时（秒）。`runner.rs` 另有 1000ms 下限。
const DEFAULT_COMMAND_HOOK_TIMEOUT_SECS: u64 = 600;

/// 单个 settings 文件的来源层级：决定它是否受工作区信任门控。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingsFileScope {
    /// 用户级：`~/.star/settings.json`（遵循 `STAR_CONFIG_DIR`），始终允许。
    User,
    /// 项目级：`.star/settings.json` / `.star/settings.local.json`，
    /// 仅在工作区被 `TrustedFolders` 明确信任时才允许执行其 hooks。
    Project,
    /// 管理级：`STAR_HOOKS_MANAGED_SETTINGS_FILE` 指向的文件，始终允许。
    Managed,
}

/// 参与读取的 settings 文件及其来源层级，从低优先级到高优先级。
///
/// 与 `PermissionRuleSet::candidate_files_with_trust` 的列表保持一致 —— 全局
/// `~/.star/settings.json` 管权限，hooks 不该走另一套，所以这里刻意复制而不是
/// 复用：两边的取舍不同（那边要 trust 分级，这边只要顺序）。
pub(crate) fn settings_files_with_scope(cwd: &Path) -> Vec<(PathBuf, SettingsFileScope)> {
    use crate::core::config::storage::Storage;
    let mut files = Vec::new();
    // 全局层：与 PermissionRuleSet 读同一个路径常量，两边不会各写一遍字符串。
    files.push((Storage::global_settings_path(), SettingsFileScope::User));
    let star_dir = Storage::new(cwd.to_path_buf()).star_dir();
    files.push((star_dir.join("settings.json"), SettingsFileScope::Project));
    files.push((
        star_dir.join("settings.local.json"),
        SettingsFileScope::Project,
    ));
    if let Some(managed) = managed_settings_path() {
        files.push((managed, SettingsFileScope::Managed));
    }
    files
}

/// 参与读取的 settings 文件，从低优先级到高优先级。
pub(crate) fn settings_files(cwd: &Path) -> Vec<PathBuf> {
    settings_files_with_scope(cwd)
        .into_iter()
        .map(|(path, _)| path)
        .collect()
}

/// 显式 managed 设置文件（最高优先级，仅此文件里的 hook 属于 managed 来源）。
/// 未设置时返回 `None`，此时 `allowManagedHooksOnly` 会拒绝全部 hook。
pub(crate) fn managed_settings_path() -> Option<PathBuf> {
    std::env::var_os("STAR_HOOKS_MANAGED_SETTINGS_FILE")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty() && !path.to_string_lossy().trim().is_empty())
}

fn source_kind(path: &Path) -> super::store::SettingsSource {
    if managed_settings_path().is_some_and(|managed| managed == path) {
        super::store::SettingsSource::Managed
    } else {
        super::store::SettingsSource::Unmanaged
    }
}

/// 解析单个 settings 文件里的 `hooks` 段。
///
/// 单条坏 entry 只跳过那一条并留下日志，不让整份文件失效 —— 与外部工具的
/// "Settings Warning: only individual entries fail" 行为一致。
fn parse_settings_file(path: &Path) -> Vec<ManagedHook> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    // settings 允许注释（StarCode 的 json_with_comments），复用同一个解析器。
    let Ok(root) =
        crate::core::config::json_with_comments::parse_json_with_comments::<Value>(&text)
    else {
        return Vec::new();
    };
    let Some(events) = root.get("hooks") else {
        return Vec::new();
    };
    let Some(events) = events.as_object() else {
        crate::utils::logging::append_debug_log_line(&format!(
            "[Hooks] {} 的 hooks 段不是对象，已忽略",
            path.display()
        ));
        return Vec::new();
    };

    let mut out = Vec::new();
    let kind = source_kind(path);
    for (event_name, groups) in events {
        let Some(groups) = groups.as_array() else {
            continue;
        };

        // 未支持的事件由 parse 拒绝，记一笔日志，避免用户以为配错了。
        let Some(event) = ManagedHookEvent::parse(event_name) else {
            crate::utils::logging::append_debug_log_line(&format!(
                "[Hooks] {}: StarCode 暂无事件 `{}`，已跳过",
                path.display(),
                event_name
            ));
            continue;
        };

        for group in groups {
            let matcher = group
                .get("matcher")
                .and_then(|m| m.as_str())
                .map(|s| s.to_string());
            let Some(handlers) = group.get("hooks").and_then(|h| h.as_array()) else {
                continue;
            };

            for handler in handlers {
                match convert_handler(handler, event.clone(), &matcher, path, kind) {
                    Ok(Some(hook)) => out.push(hook),
                    Ok(None) => {}
                    Err(reason) => {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[Hooks] {} 的 {}/{} 条目已跳过：{}",
                            path.display(),
                            event_name,
                            matcher.as_deref().unwrap_or("*"),
                            reason
                        ));
                    }
                }
            }
        }
    }
    out
}

/// 把一个外部工具 hook handler 转成 `ManagedHook`。
///
/// `Ok(None)` = 这条 handler 被静默跳过（非 command 类型，无可执行语义）。
/// `Err` = 配置有问题，值得让用户看到。
fn convert_handler(
    handler: &Value,
    event: ManagedHookEvent,
    matcher: &Option<String>,
    path: &Path,
    kind: super::store::SettingsSource,
) -> Result<Option<ManagedHook>, String> {
    let hook_type = handler
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("command")
        .to_string();

    // 只有 command 类能落到 ManagedHook：StarCode 的 runner 是 `sh -c <command>`。
    // http / prompt / agent / mcp_tool 需要各自的 executor，跳过并留痕。
    if hook_type != "command" {
        return Ok(None);
    }

    let Some(command) = handler.get("command").and_then(|c| c.as_str()) else {
        return Err("command 类 handler 缺少 command 字段".to_string());
    };
    if command.trim().is_empty() {
        return Err("command 为空".to_string());
    }

    // 外部工具的 exec form：有 args 时 command 是可执行文件、args 是 argv，由 runner
    // 直接 exec，不经 shell 解释；没有 args 时仍是 shell form。
    let args = match handler.get("args") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|a| {
                    a.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| "args 只能包含字符串".to_string())
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => return Err("args 必须是字符串数组".to_string()),
    };

    let timeout_secs = handler
        .get("timeout")
        .and_then(|t| t.as_f64())
        .filter(|t| *t > 0.0)
        .map(|t| t as u64)
        .unwrap_or(DEFAULT_COMMAND_HOOK_TIMEOUT_SECS);

    // 外部工具的 `once`：只在本会话第一次命中时执行（runner.rs 负责记状态）。
    let once = handler
        .get("once")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // 外部工具的 `statusMessage`：执行时展示给用户的一行说明；空白串视为没配。
    let status_message = handler
        .get("statusMessage")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // 外部工具的 `if`：matcher 之上再收一层的条件（复用权限规则语法）。
    // 形状不对属于配置问题，直接报错让用户看到，不静默降级成「不设条件」——
    // 那会让本该被条件挡住的 hook 跑起来。
    let if_condition = match handler.get("if") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Some(_) => return Err("`if` 必须是字符串".to_string()),
    };

    let matcher_label = matcher.as_deref().unwrap_or("*");
    Ok(Some(ManagedHook {
        name: format!("settings:{}:{}", event.as_str(), matcher_label),
        event,
        command: command.to_string(),
        timeout_secs,
        // 外部工具里 command hook 默认不阻塞：exit 0 无输出即"无意见"，放行到正常
        // 权限流程。blocking 只在 hook 自己 exit 2 时由 runner 处理。
        blocking: false,
        enabled: true,
        created_at: 0,
        updated_at: 0,
        source: Some(path.display().to_string()),
        source_kind: Some(kind),
        working_dir: None,
        matcher: matcher.clone(),
        if_condition,
        once,
        status_message,
        args,
        run_async: handler
            .get("async")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        async_rewake: handler
            .get("asyncRewake")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }))
}

/// 读取并合并全部 settings 文件的 hooks。
///
/// 按 (event, command) 去重：外部工具明确写了"同一个 handler 在多个 settings 文件里
/// 定义只跑一次"。
pub fn load_settings_hooks(cwd: &Path) -> Vec<ManagedHook> {
    load_settings_hooks_with_source(cwd)
}

/// 与 `load_settings_hooks` 相同，但按设置文件记录 `source_kind` 供策略门控判定。
///
/// 项目级来源（`.star/settings.json`、`.star/settings.local.json`）的 hook
/// 只有在工作区被信任（`project_source_allowed`）时才会加载；未信任时跳过并记日志。
/// 用户级（`~/.star/settings.json`）与管理级文件不受影响。
pub(crate) fn load_settings_hooks_with_source(cwd: &Path) -> Vec<ManagedHook> {
    let mut out: Vec<ManagedHook> = Vec::new();
    for (path, scope) in settings_files_with_scope(cwd) {
        let is_project = scope == SettingsFileScope::Project;
        let allowed = crate::core::config::trusted_folders::project_source_allowed(
            cwd,
            scope == SettingsFileScope::User,
            scope == SettingsFileScope::Managed,
        );
        for hook in parse_settings_file(&path) {
            if is_project && !allowed {
                crate::core::config::trusted_folders::log_untrusted_project_source(
                    cwd,
                    "settings hook",
                    &hook.name,
                );
                continue;
            }
            if let Some(existing) = out.iter_mut().find(|existing| {
                existing.event == hook.event
                    && existing.command == hook.command
                    && existing.args == hook.args
            }) {
                // 官方语义：同名 handler 在多个 settings 层出现时，最具体层决定来源信任度。
                existing.source_kind = hook.source_kind;
            } else {
                out.push(hook);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::hooks::store::matcher_matches;

    #[test]
    fn matcher_wildcard_and_absent_match_everything() {
        assert!(matcher_matches(None, Some("Bash")));
        assert!(matcher_matches(Some("*"), Some("Bash")));
        assert!(matcher_matches(Some("   "), Some("Bash")));
    }

    #[test]
    fn matcher_exact_and_pipe_list() {
        // 只含 [A-Za-z0-9_- ,|] 的 matcher 走精确匹配
        assert!(matcher_matches(Some("Bash"), Some("Bash")));
        assert!(!matcher_matches(Some("Bash"), Some("NotebookEdit")));
        assert!(matcher_matches(Some("Edit|Write"), Some("Write")));
        assert!(matcher_matches(Some("Edit, Write"), Some("Edit")));
        // 带空格不影响
        assert!(matcher_matches(
            Some("code-reviewer"),
            Some("code-reviewer")
        ));
    }

    #[test]
    fn matcher_regex_path_is_unanchored() {
        // 含 `.` 等其他字符 → 走非锚定正则，任意位置子串命中。
        // 这意味着 `Edit.*` 同时匹配 Edit 和 NotebookEdit —— 忠实。
        assert!(matcher_matches(Some("Edit.*"), Some("NotebookEdit")));
        assert!(matcher_matches(Some("^Edit$"), Some("Edit")));
        assert!(!matcher_matches(Some("^Edit$"), Some("NotebookEdit")));
        assert!(matcher_matches(
            Some("mcp__memory__.*"),
            Some("mcp__memory__add")
        ));
    }

    #[test]
    fn matcher_without_tool_name_only_passes_wildcards() {
        // SessionStart 这类事件没有 tool_name，带 matcher 的 hook 不能因此误放行
        assert!(!matcher_matches(Some("Bash"), None));
        assert!(matcher_matches(None, None));
    }

    #[test]
    fn invalid_regex_fails_closed() {
        // 编译失败时选择不放行：宁可漏跑一条 hook，也不能让它拦下所有工具
        assert!(!matcher_matches(Some("[unclosed"), Some("Bash")));
    }

    fn write_settings(dir: &Path, body: &str) {
        // 顺序要紧：先建好 .star 再让任何 Storage::new 走一遍向上查找。
        // `find_nearest_existing_star_dir` 有进程内缓存，若在 .star 还不存在时先
        // 查一次，会把「没找到」按目录缓存住，之后这次测试再读就串到 home 下去了。
        let star = dir.join(".star");
        std::fs::create_dir_all(&star).unwrap();
        std::fs::write(star.join("settings.json"), body).unwrap();
        // 项目级 settings 的 hooks 默认拒绝；测试夹具显式信任该临时目录。
        crate::core::config::trusted_folders::mark_dir_trusted_for_test(dir);
    }

    #[test]
    fn parses_nested_cc_format() {
        let dir = std::env::temp_dir().join(format!("starcode-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_settings(
            &dir,
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[
                 {"type":"command","command":"./guard.sh","timeout":5}]}]}}"#,
        );

        let hooks = load_settings_hooks(&dir);
        let bash_hook = hooks
            .iter()
            .find(|h| h.matcher.as_deref() == Some("Bash"))
            .expect("Bash matcher 的 hook 应被解析出来");
        assert_eq!(bash_hook.event, ManagedHookEvent::PreToolUse);
        assert_eq!(bash_hook.command, "./guard.sh");
        assert_eq!(bash_hook.timeout_secs, 5);
        assert!(
            bash_hook.source.is_some(),
            "source 应记录来源文件供 /hooks 展示"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn args_are_kept_as_exec_argv() {
        let dir = std::env::temp_dir().join(format!("starcode-hooks-args-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_settings(
            &dir,
            r#"{"hooks":{"PostToolUse":[{"hooks":[
                 {"type":"command","command":"node","args":["my fmt.js","--x=\"a b\"","$(id);|"],
                  "once":true,"statusMessage":"  Formatting  "},
                 {"type":"command","command":"legacy.sh --flag"}]}]}}"#,
        );
        let hooks = load_settings_hooks(&dir);
        let exec = hooks
            .iter()
            .find(|h| h.command == "node")
            .expect("exec hook");
        assert_eq!(
            exec.args.as_deref(),
            Some(
                &[
                    "my fmt.js".to_string(),
                    "--x=\"a b\"".into(),
                    "$(id);|".into()
                ][..]
            )
        );
        assert!(exec.once);
        assert_eq!(exec.status_message.as_deref(), Some("Formatting"));
        let legacy = hooks
            .iter()
            .find(|h| h.command == "legacy.sh --flag")
            .expect("shell hook");
        assert!(legacy.args.is_none() && !legacy.once && legacy.status_message.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `if` 从 handler 解析出来；形状不对属于配置问题，要报错，
    /// 不能静默丢掉条件 —— 那会让本该被挡住的 hook 跑起来。
    #[test]
    fn if_condition_is_parsed_and_malformed_shapes_are_rejected() {
        let dir = std::env::temp_dir().join(format!("starcode-hooks-if-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_settings(
            &dir,
            r#"{"hooks":{"PreToolUse":[{"hooks":[
                 {"type":"command","command":"guard.sh","if":"Bash(git *)"},
                 {"type":"command","command":"plain.sh","if":"   "},
                 {"type":"command","command":"bad.sh","if":{"tool":"Bash"}}]}]}}"#,
        );
        let hooks = load_settings_hooks(&dir);
        let guarded = hooks
            .iter()
            .find(|h| h.command == "guard.sh")
            .expect("带条件的 hook 应被解析出来");
        assert_eq!(guarded.if_condition.as_deref(), Some("Bash(git *)"));
        let plain = hooks
            .iter()
            .find(|h| h.command == "plain.sh")
            .expect("空白条件的 hook 应被解析出来");
        assert!(plain.if_condition.is_none());
        assert!(
            hooks.iter().all(|h| h.command != "bad.sh"),
            "`if` 不是字符串时必须整条拒绝，不能降级成「不设条件」：{hooks:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_cc_event_is_skipped_without_failing_the_file() {
        let dir = std::env::temp_dir().join(format!("starcode-hooks-ev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 用一个**真的**不存在的��件名 —— 断言的是「未知事件被跳过，
        // 且不连累同文件的合法条目」这件事本身，不是「哪个事件名不存在」。
        //
        // 早先这里写的是 `PermissionRequest`，那是在 PermissionRequest 还不
        // 支持的年代写的；事件补齐之后它变成了合法事件，断言就翻了。
        write_settings(
            &dir,
            r#"{"hooks":{"NoSuchEvent":[{"hooks":[
                 {"type":"command","command":"nope.sh"}]}],
                     "PreToolUse":[{"hooks":[{"type":"command","command":"ok.sh"}]}]}}"#,
        );
        let hooks = load_settings_hooks(&dir);
        assert!(
            !hooks.iter().any(|h| h.command == "nope.sh"),
            "未知事件名应被跳过"
        );
        assert!(
            hooks.iter().any(|h| h.command == "ok.sh"),
            "同文件里的合法事件不该被坏条目连累"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 补齐的外部工具兼容事件必须真的能被 settings.json 认出来 ——
    /// 它们之前只存在于一个不参与编译的文件里，看着像支持，实际不是。
    #[test]
    fn claude_code_compatible_events_are_loadable() {
        let dir = std::env::temp_dir().join(format!(
            "starcode-hooks-cc-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_settings(
            &dir,
            r#"{"hooks":{
                 "PermissionRequest":[{"hooks":[{"type":"command","command":"perm.sh"}]}],
                 "PermissionDenied":[{"hooks":[{"type":"command","command":"denied.sh"}]}],
                 "PostToolUseFailure":[{"hooks":[{"type":"command","command":"fail.sh"}]}],
                 "StopFailure":[{"hooks":[{"type":"command","command":"stopfail.sh"}]}],
                 "SubagentStart":[{"hooks":[{"type":"command","command":"substart.sh"}]}],
                 "PostCompact":[{"hooks":[{"type":"command","command":"compact.sh"}]}]
               }}"#,
        );
        let hooks = load_settings_hooks(&dir);
        for command in [
            "perm.sh",
            "denied.sh",
            "fail.sh",
            "stopfail.sh",
            "substart.sh",
            "compact.sh",
        ] {
            assert!(
                hooks.iter().any(|h| h.command == command),
                "事件 {command} 没被加载：{hooks:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_command_handler_is_skipped() {
        let dir = std::env::temp_dir().join(format!("starcode-hooks-http-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_settings(
            &dir,
            r#"{"hooks":{"PreToolUse":[{"hooks":[
                 {"type":"http","url":"https://example.com/hook"}]}]}}"#,
        );
        assert!(load_settings_hooks(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_hooks_key_is_not_an_error() {
        let dir = std::env::temp_dir().join(format!("starcode-hooks-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_settings(&dir, r#"{"model":"gpt-4"}"#);
        assert!(load_settings_hooks(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

use crate::core::i18n;
use crate::types::{StarToolCall, ToolResult};

/// 把绝对路径缩短成相对当前工作目录的形式，给工具调用行节省宽度。
///
/// 路径**就是** cwd 时 `strip_prefix` 得到的是空相对路径。直接返回空串的话，
/// 调用行会变成 `ls()`，看不出在列哪个目录（LS 无 directory 参数时本就
/// 用 `"."` 兜底，这里保持同一约定）。
pub(crate) fn shorten_path_for_display(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let cwd = crate::core::utils::paths::current_dir_cached();
    let p = std::path::Path::new(path);
    if let Ok(rel) = p.strip_prefix(cwd) {
        let rel = rel.to_string_lossy();
        if rel.is_empty() {
            ".".to_string()
        } else {
            rel.to_string()
        }
    } else {
        path.to_string()
    }
}

fn truncate_text(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max {
            out.push_str("...");
            return out;
        }
        out.push(ch);
    }
    out
}

fn summarize_json_value(v: &serde_json::Value, max: usize) -> String {
    match v {
        serde_json::Value::String(s) => truncate_text(s, max),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Array(arr) => {
            if arr.is_empty() {
                "[]".to_string()
            } else {
                i18n::t1("ui.format.items").replace("{count}", &arr.len().to_string())
            }
        }
        serde_json::Value::Object(obj) => {
            i18n::t1("ui.format.fields").replace("{count}", &obj.len().to_string())
        }
    }
}

/// 工具名统一使用注册名；MCP 名称只把协议前缀改成可读的 `server:tool`。
///
/// 只做大小写归一，不给内置工具另起昵称。这样调用行、进度行和确认界面的名称一致，
/// `MultiEdit` 也不会被拆成含义不明的 `multi edit`。
pub fn tool_display_name(name: &str) -> String {
    let name = crate::core::tools::constants::resolve_registered_tool_name(name);
    crate::core::mcp::split_mcp_tool_name(name)
        .map(|(server, tool)| format!("{server}:{tool}"))
        .unwrap_or_else(|| name.to_string())
}

/// 把只用于后台任务状态机的内部类型名转换为用户看到的真实工具名。
pub(crate) fn agent_task_display_name(name: &str) -> String {
    if name == "BashTask" {
        tool_display_name("Bash")
    } else {
        name.to_string()
    }
}

/// 子代理终态「部分完成」的标记前缀（由运行时 runner / notification 写入摘要）。
///
/// 运行时把 `HandoffStatus::Partial` 映射到界面状态 `Failed`，只在文字前加
/// `PARTIAL COMPLETION`；本工作树还没有这个枚举变体，所以界面按字符串识别，
/// 不直接引用类型。前缀与运行时两处产出保持一致（`runner.rs` 的
/// `ui_status_for_handoff` 与 `notification.rs` 的 `ui_payload`）。
const PARTIAL_COMPLETION_MARKER: &str = "PARTIAL COMPLETION";

/// 摘要文本是否标记为「部分完成」终态（预算/轮数用尽但有实质中间结果）。
///
/// 运行时总把标记写在摘要开头，按前缀判断即可，避免正文里偶然出现同名字样被误判。
pub(crate) fn is_partial_completion_marker(text: &str) -> bool {
    text.trim_start().starts_with(PARTIAL_COMPLETION_MARKER)
}

/// 交接报告详情文本里的 `**Status**: \`partial\`` 行是否表示部分完成。
pub(crate) fn is_partial_completion_status(text: &str) -> bool {
    text.contains("`partial`")
}

/// 任务是否处于「部分完成」终态。
///
/// 运行时把 `HandoffStatus::Partial` 映射到界面的 `Failed`，只在摘要里留下
/// `PARTIAL COMPLETION` 前缀或交接报告的 `partial` 状态；界面据此单独显示，
/// 不与真正的失败混用。非 `Failed` 状态一律返回 false。
pub(crate) fn is_partial_completion(
    status: &crate::types::AgentTaskStatus,
    last_tool_info: Option<&str>,
    handoff_summary: Option<&str>,
) -> bool {
    matches!(status, crate::types::AgentTaskStatus::Failed)
        && (last_tool_info.is_some_and(is_partial_completion_marker)
            || handoff_summary.is_some_and(is_partial_completion_status))
}

/// 去掉摘要开头的 `PARTIAL COMPLETION` 标记，避免卡片上「部分完成」与英文前缀重复。
///
/// 运行时有两种写法：`PARTIAL COMPLETION — {reason}. ...` 和
/// `PARTIAL COMPLETION (incomplete — do not report as done): {reason} | ...`。
/// 只剥标记本身，后面的原因与缺口说明原样保留。
pub(crate) fn strip_partial_prefix(text: &str) -> &str {
    let trimmed = text.trim_start();
    let Some(rest) = trimmed.strip_prefix(PARTIAL_COMPLETION_MARKER) else {
        return text;
    };
    rest.trim_start()
        .strip_prefix("(incomplete — do not report as done):")
        .or_else(|| rest.trim_start().strip_prefix('—'))
        .or_else(|| rest.trim_start().strip_prefix(':'))
        .unwrap_or(rest)
        .trim_start()
}

fn tool_call_brief(tc: &StarToolCall) -> String {
    // 解析到注册名：大小写漂移在入口一次性纠正，下面的 arm 只写注册名。
    let name = crate::core::tools::constants::resolve_registered_tool_name(&tc.function.name);
    let raw_args = tc.function.arguments.as_str();

    // Key fix: if args look like XML/DSML format (contain DSML tags), return brief tool name
    if raw_args.contains("DSML")
        || raw_args.contains("<")
        || raw_args.contains(">")
        || raw_args.contains("function_calls")
    {
        // For XML/DSML format, only return tool name, avoid showing complex XML structure
        return tool_display_name(name);
    }

    // Normal JSON parsing
    let v: Option<serde_json::Value> = serde_json::from_str::<serde_json::Value>(raw_args).ok();
    let get_str = |k: &str| -> Option<String> {
        v.as_ref()
            .and_then(|vv| vv.get(k))
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
    };
    let get_u64 =
        |k: &str| -> Option<u64> { v.as_ref().and_then(|vv| vv.get(k)).and_then(|x| x.as_u64()) };

    match name {
        // TodoWrite 的调用行不带参数（renderToolUseMessage 返回 null）
        "TodoWrite" => {
            return String::new();
        }
        "Edit" | "MultiEdit" => {
            if let Some(p) = get_str("file_path").or_else(|| get_str("path")) {
                let replace_all = v
                    .as_ref()
                    .and_then(|vv| vv.get("replace_all"))
                    .and_then(|x| x.as_bool());
                let mut s = shorten_path_for_display(&p);
                if replace_all == Some(true) {
                    s.push_str(" (all=true)");
                }
                return s;
            }
        }
        "Write" => {
            if let Some(p) = get_str("path") {
                return shorten_path_for_display(&p);
            }
        }
        "SmartEdit" => {
            let p = get_str("file_path")
                .or_else(|| get_str("path"))
                .or_else(|| get_str("target_file"))
                .unwrap_or_else(|| "(unknown)".to_string());
            let old_lines = get_str("old_string")
                .or_else(|| get_str("old_str"))
                .or_else(|| get_str("old"))
                .map(|s| s.lines().count())
                .unwrap_or(0);
            let new_lines = get_str("new_string")
                .or_else(|| get_str("new_str"))
                .or_else(|| get_str("new"))
                .map(|s| s.lines().count())
                .unwrap_or(0);
            if old_lines > 0 || new_lines > 0 {
                return format!(
                    "{} (old:{} lines, new:{} lines)",
                    shorten_path_for_display(&p),
                    old_lines,
                    new_lines
                );
            }
            return shorten_path_for_display(&p);
        }
        "Read" => {
            if let Some(p) = get_str("path").or_else(|| get_str("file_path")) {
                let mut s = shorten_path_for_display(&p);
                if let Some(off) = get_u64("offset") {
                    s.push_str(&format!(" [offset={}]", off));
                }
                if let Some(lim) = get_u64("limit") {
                    s.push_str(&format!(" [limit={}]", lim));
                }
                return s;
            }
        }
        "Grep" => {
            let q = get_str("Query").unwrap_or_else(|| "".to_string());
            let p = get_str("SearchPath").unwrap_or_else(|| "".to_string());
            if !q.is_empty() || !p.is_empty() {
                if p.is_empty() {
                    return truncate_text(&q, 200);
                }
                return format!(
                    "{} in {}",
                    truncate_text(&q, 200),
                    shorten_path_for_display(&p)
                );
            }
        }
        "Glob" => {
            let pat = get_str("Pattern").unwrap_or_else(|| "".to_string());
            let dir = get_str("SearchDirectory").unwrap_or_else(|| "".to_string());
            if !pat.is_empty() || !dir.is_empty() {
                if dir.is_empty() {
                    return truncate_text(&pat, 200);
                }
                return format!(
                    "{} in {}",
                    truncate_text(&pat, 200),
                    shorten_path_for_display(&dir)
                );
            }
        }
        "LS" => {
            if let Some(dir) = get_str("directory") {
                return shorten_path_for_display(&dir);
            }
        }
        "Bash" => {
            if let Some(cmd) = get_str("command").or_else(|| get_str("CommandLine")) {
                return summarize_bash_command(&cmd);
            }
        }
        "EnterPlanMode" => {
            let reason = get_str("reason").unwrap_or_else(|| "".to_string());
            if !reason.is_empty() {
                return truncate_text(&reason, 220);
            }
            return "".to_string();
        }
        "ExitPlanMode" => {
            if let Some(plan) = get_str("plan") {
                let first = plan.lines().next().unwrap_or("").trim();
                if !first.is_empty() {
                    return truncate_text(first, 220);
                }
            }
            return "".to_string();
        }
        _ => {}
    }

    if let Some(vv) = v.as_ref() {
        if let Some(obj) = vv.as_object() {
            let mut parts = Vec::new();
            for (k, v) in obj.iter().take(3) {
                parts.push(format!("{}={}", k, summarize_json_value(v, 40)));
            }
            if obj.len() > 3 {
                parts.push(format!("+{} items", obj.len() - 3));
            }
            if !parts.is_empty() {
                return parts.join(", ");
            }
        }
        let compact = vv.to_string();
        return truncate_text(&compact, 200);
    }
    "".to_string()
}

// ============ UX improvement: modern tool status display ============
fn format_tool_call_running(tc: &StarToolCall) -> String {
    tool_call_brief(tc)
}

/// Summarize a bash command line for compact display.
/// Long commands (pipelines, multi-arg) are truncated to keep the
/// tool header readable.
fn summarize_bash_command(cmd: &str) -> String {
    let cmd = cmd.trim();
    // Extract just the first command name (before pipe/redirect/semicolon)
    let first_segment = cmd
        .split(&['|', ';', '>', '<', '&'][..])
        .next()
        .unwrap_or(cmd)
        .trim();
    // Take first few words: cmd + 2 args max
    let words: Vec<&str> = first_segment.split_whitespace().collect();
    if words.len() <= 3 {
        truncate_text(cmd, 100)
    } else {
        let brief = format!("{} {} ...", words[0], words[1]);
        truncate_text(&brief, 100)
    }
}
// ============================================

pub fn format_tool_call(tc: &StarToolCall) -> String {
    format_tool_call_running(tc)
}

// ============ UX improvement: StarCode-style result display ============
pub fn format_tool_result(_tc: &StarToolCall, tr: &ToolResult) -> String {
    // Edit tools: show diff with +N/-M summary
    if let Some(data) = &tr.data {
        if let Some(diff) = data.get("diff").and_then(|v| v.as_str()) {
            if !diff.trim().is_empty() {
                let mut added = 0;
                let mut removed = 0;
                for line in diff.lines() {
                    if line.starts_with('+') && !line.starts_with("+++") {
                        added += 1;
                    } else if line.starts_with('-') && !line.starts_with("---") {
                        removed += 1;
                    }
                }
                let summary = format!("+{} -{}", added, removed);
                let d = truncate_text(diff.trim(), 2000);
                return format!("{}\n{}", summary, d);
            }
        }
    }

    let display_output = tr.display_output();
    let out_raw = display_output.as_ref();
    let out_clean = crate::ui::utils::text::sanitize_for_tui(out_raw);
    let out = truncate_text(&out_clean, 1200);

    let lines: Vec<&str> = out.trim().lines().collect();
    let n = lines.len();

    if !tr.success {
        return truncate_text(out_raw, 100).to_string();
    }
    if n == 0 {
        return String::new();
    }
    if n == 1 {
        return out.trim().to_string();
    }
    format!("{} lines", n)
}
// ============================================

pub fn format_tool_result_with_saved_path(
    tc: &StarToolCall,
    tr: &ToolResult,
    saved_path: &str,
) -> String {
    let base = format_tool_result(tc, tr);
    let mut it = base.lines();
    let first = it.next().unwrap_or("");
    let rest = it.collect::<Vec<_>>().join("\n");

    // Generate friendlier save notification
    let path_display = truncate_text(saved_path, 100);
    let filename = std::path::Path::new(saved_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(saved_path);
    let viewer = if cfg!(unix) { "less" } else { "type" };

    let first_with_path = if rest.trim().is_empty() {
        let template = i18n::t1("ui.tool.output.saved.short");
        template
            .replace("{first}", first)
            .replace("{file}", filename)
            .replace("{viewer}", viewer)
    } else {
        let template = i18n::t1("ui.tool.output.saved.tag");
        template
            .replace("{first}", first)
            .replace("{file}", filename)
    };

    if rest.trim().is_empty() {
        let template = i18n::t1("ui.tool.output.saved.full");
        template
            .replace("{first}", &first_with_path)
            .replace("{path}", &path_display)
    } else {
        let template = i18n::t1("ui.tool.output.saved.full_with_body");
        template
            .replace("{first}", &first_with_path)
            .replace("{rest}", &rest)
            .replace("{path}", &path_display)
    }
}

#[cfg(test)]
mod tests {
    use super::{shorten_path_for_display, tool_display_name};

    #[test]
    fn tool_display_uses_one_canonical_name_for_every_builtin() {
        for tool in crate::core::tools::constants::ToolName::all_builtin() {
            let name = tool.as_str();
            assert_eq!(tool_display_name(name), name);
            assert_eq!(tool_display_name(&name.to_ascii_lowercase()), name);
        }
        assert_eq!(tool_display_name("multiedit"), "MultiEdit");
        assert_eq!(tool_display_name("todowrite"), "TodoWrite");
        assert_eq!(tool_display_name("SomeFutureTool"), "SomeFutureTool");
        assert_eq!(tool_display_name("mcp__exa__web_search"), "exa:web_search");
    }

    /// 默认的单处替换不占摘要空间，显式全量替换仍需提示。
    #[test]
    fn false_replace_all_is_omitted_but_true_is_visible() {
        let call = |replace_all| crate::types::StarToolCall {
            id: "edit-1".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "MultiEdit".into(),
                arguments: serde_json::json!({
                    "file_path": "src/lib.rs",
                    "replace_all": replace_all,
                })
                .to_string(),
            },
        };
        assert_eq!(super::format_tool_call(&call(false)), "src/lib.rs");
        assert_eq!(
            super::format_tool_call(&call(true)),
            "src/lib.rs (all=true)"
        );
    }

    #[test]
    fn task_display_hides_internal_bash_type_and_preserves_agent_types() {
        assert_eq!(super::agent_task_display_name("BashTask"), "Bash");
        assert_eq!(super::agent_task_display_name("Explore"), "Explore");
        assert_eq!(
            super::agent_task_display_name("custom-agent"),
            "custom-agent"
        );
    }

    #[test]
    fn the_retired_complete_task_name_is_not_special_cased() {
        // 原样显示，不映射成 "done" —— 这个工具名已经不存在了。
        assert_eq!(tool_display_name("complete_task"), "complete_task");
    }

    /// 回归：LS 列的正是当前工作目录时，`strip_prefix` 给出空相对路径，
    /// 缩短函数返回空串，工具调用行就变成了看不懂的 `ls()`。这里必须回落到 "."。
    #[test]
    fn the_cwd_itself_shortens_to_dot_not_empty() {
        let cwd = crate::core::utils::paths::current_dir_cached();
        assert_eq!(
            shorten_path_for_display(&cwd.to_string_lossy()),
            ".",
            "cwd = {}",
            cwd.display()
        );
    }

    #[test]
    fn path_under_cwd_stays_relative() {
        let cwd = crate::core::utils::paths::current_dir_cached();
        let p = cwd.join("src").join("lib.rs");
        // strip_prefix 保留平台原生分隔符，Windows 上就是反斜杠。
        let expected = if cfg!(windows) {
            r"src\lib.rs"
        } else {
            "src/lib.rs"
        };
        assert_eq!(shorten_path_for_display(&p.to_string_lossy()), expected);
    }

    /// cwd 之外的路径原样保留，不能被误缩短成别的
    #[test]
    fn path_outside_cwd_is_kept_verbatim() {
        let p = if cfg!(windows) {
            "C:\\Other\\place"
        } else {
            "/other/place"
        };
        assert_eq!(shorten_path_for_display(p), p);
    }
}

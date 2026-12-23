use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::core::i18n;
use crate::types::{ChatEntryType, EntryStatus};
use crate::ui::state::ChatState;
use crate::ui::themes::theme::{Theme, ThemeManager};
use crate::ui::utils::format::shorten_path_for_display;

pub(crate) fn is_tool_entry(entry: &crate::types::ChatEntry) -> bool {
    entry.entry_type == ChatEntryType::ToolCall
        || entry.entry_type == ChatEntryType::ToolResult
        || entry.entry_type == ChatEntryType::ToolConfirmation
}

/// 只读任务查询属于内部调度；默认隐藏正常调用，但错误、取消和审批不能被吞掉。
/// 原始条目仍保留在历史中，完整转录可查看。
pub(crate) fn is_hidden_task_query(entry: &crate::types::ChatEntry) -> bool {
    matches!(
        entry.entry_type,
        ChatEntryType::ToolCall | ChatEntryType::ToolResult
    ) && entry.tool_call.as_ref().is_some_and(|call| {
        matches!(
            crate::core::tools::constants::resolve_registered_tool_name(&call.function.name),
            "TaskList" | "TaskGet"
        )
    }) && !matches!(
        entry.status,
        Some(
            EntryStatus::Error
                | EntryStatus::SoftError
                | EntryStatus::Warning
                | EntryStatus::Cancelled
        )
    ) && !entry
        .tool_result
        .as_ref()
        .is_some_and(|result| !result.success)
}

/// 工具状态统一用圆点表示，只改变颜色，避免终态切换符号造成视觉噪音和宽度跳动。
pub fn get_tool_status_icon(
    entry: &crate::types::ChatEntry,
    theme: &Theme,
) -> (&'static str, Color) {
    let color = match entry.status {
        Some(EntryStatus::Success) => theme.tool_success,
        Some(EntryStatus::Error) => theme.tool_error,
        // 非终结的工具报错保持弱化，不抢占整个回合的视觉焦点。
        Some(EntryStatus::SoftError) => theme.subtle,
        Some(EntryStatus::Warning) => theme.warning,
        Some(EntryStatus::Cancelled | EntryStatus::Pending) => theme.inactive,
        Some(EntryStatus::InProgress) => theme.primary,
        _ => match entry.tool_result.as_ref() {
            Some(result) if result.success => theme.tool_success,
            Some(_) => theme.tool_error,
            None if entry.is_streaming == Some(true) => theme.primary,
            None => theme.inactive,
        },
    };
    ("●", color)
}

/// 运行灯按实际耗时作 1.6 秒的明暗呼吸，80ms 一档，长时间无输出也不中断。
fn tool_status_pulse_phase(elapsed: std::time::Duration) -> u8 {
    ((elapsed.as_millis() % 1_600) / 80) as u8
}

fn tool_status_pulse_color(theme: &Theme, phase: u8) -> Color {
    let angle = f64::from(phase) / 20.0 * std::f64::consts::TAU;
    let intensity = (1.0 + angle.cos()) / 2.0;
    match (theme.inactive, theme.primary) {
        (Color::Rgb(ar, ag, ab), Color::Rgb(br, bg, bb)) => Color::Rgb(
            (f64::from(ar) + (f64::from(br) - f64::from(ar)) * intensity).round() as u8,
            (f64::from(ag) + (f64::from(bg) - f64::from(ag)) * intensity).round() as u8,
            (f64::from(ab) + (f64::from(bb) - f64::from(ab)) * intensity).round() as u8,
        ),
        // ANSI 命名色无法直接插值，仍保留亮暗反馈。
        _ if intensity >= 0.5 => theme.primary,
        _ => theme.inactive,
    }
}

/// 两层聊天缓存与实际绘制共用同一状态色，不能只在绘制时计算动画。
pub(crate) fn tool_status_color(
    state: &ChatState,
    entry: &crate::types::ChatEntry,
    theme: &Theme,
) -> Color {
    // 明确状态和结果优先于迟到的 streaming 标记，终态绝不能重新呼吸。
    if entry.is_streaming != Some(true)
        || entry.tool_result.is_some()
        || matches!(
            entry.status,
            Some(
                EntryStatus::Success
                    | EntryStatus::Error
                    | EntryStatus::SoftError
                    | EntryStatus::Cancelled
                    | EntryStatus::Pending
                    | EntryStatus::Warning
            )
        )
    {
        return get_tool_status_icon(entry, theme).1;
    }
    if state.cancelling_since.is_some() {
        return theme.warning;
    }
    let elapsed = entry
        .tool_call
        .as_ref()
        .and_then(|call| state.tool_started_at.get(&call.id))
        .map(std::time::Instant::elapsed)
        // 子代理转录等无本地启动时钟的活动行仍沿用 UI 动画节拍。
        .unwrap_or_else(|| std::time::Duration::from_millis(state.animation_tick.wrapping_mul(33)));
    tool_status_pulse_color(theme, tool_status_pulse_phase(elapsed))
}

pub(crate) const MAX_CONFIRMATION_CARD_WRAP_WIDTH: usize = 96;

/// 工具结果预览最大行数（类似 codex 的 TOOL_CALL_MAX_LINES=5，这里更宽松一些）
/// 折叠态下所有工具输出统一截断到此行数
pub(crate) const TOOL_RESULT_PREVIEW_LINES: usize = 12;

pub(crate) fn confirmation_card_wrap_width(area_width: u16) -> usize {
    (area_width as usize)
        .saturating_sub(4)
        .min(MAX_CONFIRMATION_CARD_WRAP_WIDTH)
}

pub(crate) fn render_tool_entry_blocks(
    state: &ChatState,
    entry: &crate::types::ChatEntry,
    entry_idx: usize,
    area_width: u16,
    _prev_is_tool: bool,
    _next_is_tool: bool,
    _prev_is_confirmation: bool,
) -> Vec<Vec<Line<'static>>> {
    if !state.is_transcript_mode && is_hidden_task_query(entry) {
        return Vec::new();
    }
    // 审批卡被提升为顶层模态后，主历史里不再重复画同一张卡。
    // 只隐藏当前正等待裁决的那一张；排队中的卡仍作为上下文留在聊天流里。
    if state.pending_confirmation_entry_idx == Some(entry_idx)
        && state
            .modal_stack
            .iter()
            .any(|m| matches!(m, crate::ui::state::modal::Modal::PermissionConfirm))
    {
        return Vec::new();
    }

    let theme = state.theme_manager.current();
    let _theme_scope = ThemeManager::enter_theme(theme);
    let mut blocks = Vec::new();
    let is_tool_result = entry.entry_type == ChatEntryType::ToolResult;
    let tool_box_width = area_width as usize;
    // TodoWrite 清单紧跟连接线，其他工具保留原有的 5 列结果前缀。
    let (result_prefix, continuation_prefix) = if is_tool_result
        && entry.tool_call.as_ref().is_some_and(|tc| {
            crate::core::tools::constants::resolve_registered_tool_name(&tc.function.name)
                == "TodoWrite"
        }) {
        ("  ⎿ ", "    ")
    } else {
        ("  ⎿  ", "     ")
    };
    // 内容宽度再留 1 列右边距，避免与滚动条列重叠。
    let prefix_width = result_prefix.chars().count();
    let tool_inner_width = tool_box_width.saturating_sub(prefix_width + 1);

    // 折叠状态统一由 ChatState 判定（默认展开 + 翻转位），
    // 与 mouse / Tab 的切换入口是同一份逻辑。
    let expanded = state.is_tool_expanded(entry);

    // ToolCall: 只显示工具名称和参数摘要（单行）
    // ToolResult: 显示结果内容
    // ToolConfirmation: 显示确认卡片
    let content_lines = if entry.entry_type == ChatEntryType::ToolConfirmation {
        if let Some(ref conf) = entry.confirmation {
            if matches!(
                conf.operation_type,
                crate::types::ConfirmationType::AskUserQuestion
            ) {
                crate::ui::components::confirmation_dialog::build_ask_user_question_card(
                    conf,
                    confirmation_card_wrap_width(area_width),
                    state.pending_confirmation_choice,
                    &state.pending_question_selections,
                    &state.pending_other_input,
                    state.pending_question_index,
                    theme,
                )
            } else {
                crate::ui::components::confirmation_dialog::build_confirmation_card_block(
                    conf,
                    confirmation_card_wrap_width(area_width),
                    state.pending_confirmation_choice,
                    state.show_permission_explanation,
                    state.show_permission_debug,
                    state.confirmation_feedback_mode,
                    &state.pending_confirmation_feedback,
                    theme,
                )
            }
        } else {
            vec![Line::from(Span::styled(
                "Error: confirmation data missing",
                Style::default().fg(theme.tool_error),
            ))]
        }
    } else if entry.entry_type == ChatEntryType::ToolCall {
        // ToolCall: 显示工具名称和参数，格式为 ● ToolName(args)
        if let Some(tc) = &entry.tool_call {
            let (args_str, _extra_info) = build_tool_argument_display(tc, state.ui_verbose);
            let tool_name = crate::ui::utils::format::tool_display_name(tc.function.name.as_str());

            // 构建完整行：工具名(参数)；参数为空时只显示注册名（如 TodoWrite）。
            let full_line = if args_str.trim().is_empty() {
                tool_name.clone()
            } else {
                format!("{}({})", tool_name, args_str)
            };

            // 按终端宽度截断（对标 Claude Code wrap="truncate-end"）
            let display_args = if !state.ui_verbose {
                let truncated = crate::ui::utils::render::truncate_to_display_width(
                    &full_line,
                    tool_inner_width,
                );
                // 从截断后的行中提取参数部分
                truncated
                    .strip_prefix(&tool_name)
                    .and_then(|s| s.strip_prefix('('))
                    .and_then(|s| s.strip_suffix(')'))
                    .unwrap_or(&args_str)
                    .to_string()
            } else {
                args_str
            };

            // 参数摘要为空时真正去掉括号 —— 上面 `full_line` 算了不带括号的形态，
            // 但之前渲染那行永远硬写 "(" ")"，结果出来的是 "Update Todos()"、
            // "ls()"，看上去像工具调用坏掉了。参数为空本身是有效语义：
            // TodoWrite 只显工具名，LS 列当前目录时摘要已回落到 "."。
            let name_span = Span::styled(
                tool_name,
                Style::default()
                    .add_modifier(Modifier::BOLD)
                    .fg(theme.primary),
            );
            if display_args.is_empty() {
                vec![Line::from(vec![name_span])]
            } else {
                vec![Line::from(vec![
                    name_span,
                    Span::raw("("),
                    Span::styled(display_args, Style::default()),
                    Span::raw(")"),
                ])]
            }
        } else {
            vec![]
        }
    } else if entry.entry_type == ChatEntryType::ToolResult {
        // ToolResult: 显示结果内容
        if let Some(tc) = &entry.tool_call {
            // 常驻清单已经显示完整状态，聊天只保留更新回执，避免每次更新铺满视口。
            // 隐藏面板、队友详情和完整转录仍显示原清单；失败结果不折叠成成功摘要。
            if state.task_panel.is_visible
                && state.viewing_agent_task_id.is_none()
                && !state.is_transcript_mode
                && crate::core::tools::constants::resolve_registered_tool_name(&tc.function.name)
                    == "TodoWrite"
                && entry
                    .tool_result
                    .as_ref()
                    .is_some_and(|result| result.success)
            {
                vec![Line::from(
                    i18n::t1("ui.tasks.updated").replace(
                        "{count}",
                        &serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                            .ok()
                            .and_then(|args| args.get("todos")?.as_array().map(Vec::len))
                            .unwrap_or(0)
                            .to_string(),
                    ),
                )]
            } else {
                render_rich_tool_content(
                    entry,
                    tc,
                    tool_inner_width,
                    expanded,
                    _prev_is_confirmation,
                    theme,
                )
            }
        } else if !entry.content.trim().is_empty() {
            crate::ui::utils::render::build_tool_body_block(
                &entry.content,
                tool_inner_width,
                expanded,
            )
        } else {
            vec![]
        }
    } else {
        crate::ui::utils::render::build_tool_body_block(&entry.content, tool_inner_width, expanded)
    };

    let mut boxed_lines = Vec::new();
    // ToolCall: ● (呼吸) + ToolName (args)
    // ToolResult: 无标记，直接显示结果内容
    if entry.entry_type == ChatEntryType::ToolCall {
        // ToolCall 行：圆点 + 工具名称 + 参数
        // 运行态和终态始终使用同一个圆点，呼吸只改变亮度，不改变字符宽度。
        let (marker, _) = get_tool_status_icon(entry, theme);
        let marker_color = tool_status_color(state, entry, theme);

        // 第一行：圆点 + 工具信息（在 content_lines 中已经渲染好了）
        // 这里只需要添加前缀
        for (i, line) in content_lines.into_iter().enumerate() {
            let line_is_blank = line.spans.iter().all(|s| s.content.trim().is_empty());
            if line_is_blank {
                boxed_lines.push(Line::from(""));
                continue;
            }

            let mut spans = Vec::new();
            if i == 0 {
                // 首行：● + 空格
                spans.push(Span::styled(
                    format!("{} ", marker),
                    Style::default()
                        .fg(marker_color)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                // 续行：2空格缩进
                spans.push(Span::raw("  "));
            }
            spans.extend(line.spans);
            boxed_lines.push(Line::from(spans));
        }
    } else if entry.entry_type == ChatEntryType::ToolResult {
        // ToolResult: 首行带 ⎿ 标记，续行用等宽空格缩进，保证整个输出块左缘对齐，
        // 而不是只有首行缩进、其余行顶到行首。
        let mut first_line = true;
        for line in content_lines.into_iter() {
            let line_is_blank = line.spans.iter().all(|s| s.content.trim().is_empty());
            if line_is_blank {
                boxed_lines.push(Line::from(""));
                continue;
            }

            let mut spans = Vec::with_capacity(line.spans.len() + 1);
            if first_line {
                spans.push(Span::styled(
                    result_prefix,
                    Style::default().fg(theme.subtle),
                ));
                first_line = false;
            } else {
                spans.push(Span::raw(continuation_prefix));
            }
            spans.extend(line.spans);
            boxed_lines.push(Line::from(spans));
        }
    } else {
        // 其他类型（ToolConfirmation 等）
        for line in content_lines.into_iter() {
            boxed_lines.push(line);
        }
    }

    if is_tool_result {
        // 输出内部的空行保留；块边缘留白交给聊天布局统一管理，不能随工具输出而变化。
        let first = boxed_lines
            .iter()
            .position(|line| {
                line.spans
                    .iter()
                    .any(|span| !span.content.trim().is_empty())
            })
            .unwrap_or(boxed_lines.len());
        boxed_lines.drain(..first);
        while boxed_lines
            .last()
            .is_some_and(|line| line.spans.iter().all(|span| span.content.trim().is_empty()))
        {
            boxed_lines.pop();
        }
    }
    // 单行回执不是详情面板；展开也不应在 Delivered/Done 等短消息后铺满灰色横带。
    if is_tool_result && expanded && boxed_lines.len() > 1 {
        super::chat_history::apply_expanded_block_background(
            &mut boxed_lines,
            tool_box_width,
            theme.tool_bg,
            theme,
        );
    }
    if !boxed_lines.is_empty() {
        blocks.push(boxed_lines);
    }

    blocks
}

fn truncate_chars_with_ellipsis(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn summarize_arg_value(v: &serde_json::Value, max_chars: usize) -> String {
    match v {
        serde_json::Value::String(s) => truncate_chars_with_ellipsis(s, max_chars),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Array(arr) => {
            if arr.is_empty() {
                "[]".to_string()
            } else {
                format!("[{} items]", arr.len())
            }
        }
        serde_json::Value::Object(obj) => format!("{{{} fields}}", obj.len()),
    }
}

fn summarize_object_inline(obj: &serde_json::Map<String, serde_json::Value>) -> String {
    let mut parts = Vec::new();
    for (k, v) in obj.iter().take(3) {
        parts.push(format!("{}={}", k, summarize_arg_value(v, 40)));
    }
    if obj.len() > 3 {
        parts.push(format!("+{} items", obj.len() - 3));
    }
    parts.join(", ")
}

/// MCP 动态工具调用行的参数摘要（对标 CC 的 MCP 工具展示：只亮出"调什么"）。
///
/// 外部 server 的参数名没有规范，但常见的"主谓键"就那几个：query / url /
/// path / tool_name / prompt / id / uri / repo / pr。命中其一 → 调用行直显
/// 值；字符串值偏长（正文类参数）截断进 extra_info。一个都不命中 → 参数
/// 压成 `{N fields}`，完整内容留给结果块和展开态 —— 键值倾倒一行铺满屏
/// 在这里只制造噪音。
fn summarize_mcp_args(
    obj: &serde_json::Map<String, serde_json::Value>,
    extra_info: &mut Vec<String>,
    detail_lim: usize,
) -> String {
    // 值得直接上调用行的键，按常见度排序。
    const PRIMARY_KEYS: &[&str] = &[
        "query",
        "q",
        "url",
        "uri",
        "path",
        "file_path",
        "tool",
        "tool_name",
        "name",
        "repo",
        "pr",
        "pr_number",
        "id",
        "symbol",
        "sql",
        "command",
    ];
    for key in PRIMARY_KEYS {
        if let Some(v) = obj.get(*key) {
            match v {
                serde_json::Value::String(s) => {
                    let s = s.trim();
                    // 正文类长参数：调用行放前视短摘要，全文进 extra_info。
                    if s.chars().count() > 80 {
                        if let Some(rest) = obj
                            .iter()
                            .find(|(k, _)| *k != *key)
                            .and_then(|(_, v)| v.as_str())
                        {
                            extra_info.push(truncate_chars_with_ellipsis(rest, detail_lim));
                        }
                        return truncate_chars_with_ellipsis(s, 60);
                    }
                    return s.to_string();
                }
                serde_json::Value::Number(n) => return n.to_string(),
                _ => {}
            }
        }
    }
    // 没有可直显的键：参数量少时退回通用倾倒（两三个键还是可读的），
    // 多了就只要张数。
    if obj.len() <= 3 {
        summarize_object_inline(obj)
    } else {
        format!("{{{} fields}}", obj.len())
    }
}

fn build_tool_argument_display(
    tc: &crate::types::StarToolCall,
    verbose: bool,
) -> (String, Vec<String>) {
    // 解析到注册名：大小写漂移在入口一次性纠正，下面的 arm 只写注册名。
    //
    // 以前这里是 `"WebFetch" | "web_fetch"` 这样一串别名。内置工具名早已
    // 硬切成 PascalCase（`core/tools/constants.rs` 的 `ToolName` 枚举），
    // 那串 snake_case 别名既不是注册名（`canonical_tool_name` 原样返回），
    // 也过不了执行器的 `get_tool()` —— 是改名时漏掉的残留。
    let name = crate::core::tools::constants::resolve_registered_tool_name(&tc.function.name);
    // verbose 模式不截断、不缩短路径（对标 Claude Code verbose 显示）
    let lim = |n: usize| if verbose { usize::MAX } else { n };
    let shorten = |p: &str| {
        if verbose {
            p.to_string()
        } else {
            shorten_path_for_display(p)
        }
    };
    let args = match serde_json::from_str::<serde_json::Value>(&tc.function.arguments) {
        Ok(v) => v,
        Err(_) => {
            let raw = tc.function.arguments.trim();
            return (truncate_chars_with_ellipsis(raw, lim(140)), Vec::new());
        }
    };

    let obj = if let Some(o) = args.as_object() {
        o
    } else {
        return (summarize_arg_value(&args, 140), Vec::new());
    };

    let get_str = |keys: &[&str]| -> Option<String> {
        for k in keys {
            if let Some(v) = obj.get(*k).and_then(|x| x.as_str()) {
                return Some(v.to_string());
            }
        }
        None
    };
    let get_u64 = |keys: &[&str]| -> Option<u64> {
        for k in keys {
            if let Some(v) = obj.get(*k).and_then(|x| x.as_u64()) {
                return Some(v);
            }
        }
        None
    };

    // summary: 头部显示的简短摘要
    // extra_info: 展开时显示的额外信息（summary 中未包含的）
    let mut extra_info: Vec<String> = Vec::new();

    let mut summary = match name {
        // 技能正文和参数不是调用标题；保留调用 ID，避免内部数组摘要抢占整行。
        "Skill" => get_str(&["skill"]).unwrap_or_default(),
        "EnterPlanMode" => {
            let reason = get_str(&["reason"]).unwrap_or_else(|| "No reason provided".to_string());
            extra_info.push(reason);
            "Enter plan mode".to_string()
        }
        "ExitPlanMode" => {
            let plan = get_str(&["plan"]).unwrap_or_default();
            if !plan.trim().is_empty() {
                extra_info.push(truncate_chars_with_ellipsis(&plan, lim(200)));
            }
            "Exit plan mode".to_string()
        }
        "Read" => {
            let path = get_str(&["path", "file_path", "target_file"])
                .map(|p| shorten(&p))
                .unwrap_or_else(|| "(no path provided)".to_string());
            let range = if let (Some(s), Some(e)) =
                (get_u64(&["start_line"]), get_u64(&["end_line"]))
            {
                format!(" [{}-{}]", s, e)
            } else if let (Some(off), Some(limit)) = (get_u64(&["offset"]), get_u64(&["limit"])) {
                format!(" [offset={}, limit={}]", off, limit)
            } else {
                String::new()
            };
            format!("{}{}", path, range)
        }
        "ReadManyFiles" => {
            let paths: Vec<_> = obj
                .get("file_paths")
                .and_then(|value| value.as_array())
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str())
                .collect();
            let path = if verbose {
                paths.join(", ")
            } else {
                paths.first().map(|path| shorten(path)).unwrap_or_default()
            };
            let mut summary = i18n::t1("ui.tool.read_many_targets")
                .replace("{count}", &paths.len().to_string())
                .replace("{path}", &path);
            if let Some(limit) = get_u64(&["truncate_lines"]) {
                summary.push_str(&format!(" · truncate_lines={limit}"));
            }
            summary
        }
        "Write" | "NotebookEdit" => {
            // 调用行只显示目标路径 —— `content=` 倾倒的是整个文件正文，
            // 把真正有决策价值的 path 挤到截断省略号之后
            // （现场：`Write(content=# 零依赖单进程 Node 服务…, file_path=…Docker…)`）。
            // 文件写了多少行由结果块的 "Wrote N lines to path" 摘要说。
            get_str(&["path", "file_path", "target_file", "notebook_path"])
                .map(|p| shorten(&p))
                .unwrap_or_else(|| "(no path provided)".to_string())
        }
        "MultiEdit" => {
            let paths = crate::core::tools::multi_edit::multi_edit_target_paths(&args);
            if let Some(n) = obj
                .get("edits")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .filter(|n| *n > 0)
            {
                extra_info.push(format!("{} edits", n));
            }
            match paths.as_slice() {
                [] => String::new(),
                [path] => shorten(path),
                [first, rest @ ..] => crate::core::i18n::t1("ui.tool.multi_edit_targets")
                    .replace("{count}", &rest.len().to_string())
                    .replace("{path}", &shorten(first)),
            }
        }
        "Bash" => {
            let cmd = get_str(&["command", "CommandLine"]).unwrap_or_default();
            let dir = get_str(&["dir_path", "working_dir"])
                .map(|p| shorten(&p))
                .unwrap_or_default();
            if !dir.is_empty() {
                extra_info.push(format!("directory: {}", dir));
            }
            truncate_chars_with_ellipsis(&cmd, lim(180))
        }
        "Edit" | "SmartEdit" => {
            let path = get_str(&["path", "target_file", "file_path"])
                .map(|p| shorten(&p))
                .unwrap_or_else(|| "(no path provided)".to_string());
            if obj.get("replace_all").and_then(|x| x.as_bool()) == Some(true) {
                extra_info.push("replace_all: true".to_string());
            }
            path
        }
        "Grep" => {
            let q = get_str(&["query", "Query", "pattern", "Pattern"]).unwrap_or_default();
            let p = get_str(&["path", "Path", "SearchPath", "glob", "include_pattern"])
                .unwrap_or_default();
            if p.is_empty() {
                q
            } else {
                format!("{} in {}", q, shorten(&p))
            }
        }
        "TodoWrite" => {
            // 对标 CC：调用行只显示工具名，参数以 "N items" 摘要挂在 extra_info
            if let Some(todos) = obj.get("todos").and_then(|v| v.as_array()) {
                extra_info.push(format!("{} items", todos.len()));
            }
            String::new()
        }
        "Agent" => {
            // 对标 CC：子代理调用行只显示 description，不倾倒 prompt 全文
            let desc = get_str(&["description"]).unwrap_or_default();
            if let Some(kind) = get_str(&["subagent_type", "agent_type"]) {
                extra_info.push(format!("type: {}", kind));
            }
            desc
        }
        "LS" => get_str(&["directory", "path"])
            .map(|p| shorten(&p))
            .unwrap_or_else(|| ".".to_string()),
        // CodebaseSearch: 摘要显示搜索词本身，不带键名（对标 Claude Code 的
        // `Grep(pattern)` 形态：`CodebaseSearch(不动)`）。turn 是内部回合数，
        // 对用户是噪声，不再显示。
        //
        // 冷启动补跑与首查的 query 完全相同 —— 不标出来的话，补跑在 UI 上
        // 就是"同一个调用出现了两次"。补跑在尾部追加 ` · retry` 后缀。
        "CodebaseSearch" => {
            let mut summary = get_str(&["query"])
                .map(|q| truncate_chars_with_ellipsis(&q, 40))
                .unwrap_or_default();
            if obj.get("warmup_retry").and_then(|v| v.as_bool()) == Some(true) {
                if !summary.is_empty() {
                    summary.push(' ');
                }
                summary.push_str("· retry");
            }
            summary
        }
        // MCP：`mcp__<server>__<tool>`，参数结构由外部 server 决定。
        // 参数的风格千奇百怪，但"这行在调什么"的答案几乎总是同一类键
        // （query/url/path/tool_name），识别得出来就直显值 + 内容摘要进
        // extra_info；识别不出来再退回通用倾倒 —— 全部键值铺一行，
        // 大 payload 的调用行会占满屏。
        _ if name.starts_with("mcp__") => {
            // 拆名走统一入口：插件 server 要显示冒号还原后的注册键
            // （`plugin:exa:exa`），显示原始段会与管理器里的名字对不上。
            if let Some((server, _)) = crate::core::mcp::split_mcp_tool_name(name) {
                extra_info.push(format!("server: {server}"));
            }
            summarize_mcp_args(obj, &mut extra_info, lim(160))
        }
        _ => summarize_object_inline(obj),
    };

    // 网络类：URL / query 是这行唯一有决策价值的信息，
    // 落进 summarize_object_inline 会得到 `{"url": "…", "prompt": "…"}` 这种倾倒。
    //
    // 匹配注册名（大小写漂移已在入口归一）。
    match name {
        "WebFetch" => {
            let url = get_str(&["url"]).unwrap_or_default();
            if let Some(p) = get_str(&["prompt"]) {
                extra_info.push(truncate_chars_with_ellipsis(&p, lim(160)));
            }
            summary = shorten(&url);
        }
        "WebSearch" => {
            let q = get_str(&["query", "q"]).unwrap_or_default();
            summary = truncate_chars_with_ellipsis(&q, lim(180));
        }
        _ => {}
    }

    (summary, extra_info)
}

/// TodoWrite 结果块：把 args 里的 todos 渲染成清单（对标 Claude Code TaskListV2::TaskItem）。
/// completed `` + 删除线暗色；in_progress `▪` 高亮加粗（优先显示 activeForm）；
/// pending `▫` 默认色。args 解析不出条目时返回空，由调用方回退到通用渲染。
fn render_todo_checklist(
    tc: &crate::types::StarToolCall,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let todos = serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
        .ok()
        .and_then(|v| v.get("todos").and_then(|t| t.as_array()).cloned())
        .unwrap_or_default();

    let mut lines = Vec::with_capacity(todos.len());
    for todo in &todos {
        let status = todo
            .get("status")
            .and_then(|s| s.as_str())
            .unwrap_or("pending");
        let content = todo.get("content").and_then(|c| c.as_str()).unwrap_or("");
        let active_form = todo
            .get("activeForm")
            .or_else(|| todo.get("active_form"))
            .and_then(|a| a.as_str())
            .filter(|s| !s.trim().is_empty());

        let (icon, icon_style, text_style) = match status {
            "completed" => (
                "",
                Style::default().fg(theme.success),
                Style::default()
                    .fg(theme.inactive)
                    .add_modifier(Modifier::CROSSED_OUT | Modifier::DIM),
            ),
            "in_progress" => (
                "▪",
                Style::default().fg(theme.primary),
                Style::default()
                    .fg(theme.primary)
                    .add_modifier(Modifier::BOLD),
            ),
            _ => (
                "▫",
                Style::default().fg(theme.secondary),
                Style::default().fg(theme.foreground),
            ),
        };

        // 进行中的行显示 activeForm（"Running tests"），其余显示 content
        let label = if status == "in_progress" {
            active_form.unwrap_or(content)
        } else {
            content
        };
        // 外层已提供结果前缀，不再叠加缩进；只为状态图标和空格预留宽度。
        let marker_width = if icon.is_empty() { 0 } else { 2 };
        let label = crate::ui::utils::render::truncate_to_display_width(
            label,
            width.saturating_sub(marker_width),
        );
        lines.push(Line::from(vec![
            // completed 的图标为空串：此时不补尾随空格，避免左侧多出一个空格。
            Span::styled(
                if icon.is_empty() {
                    String::new()
                } else {
                    format!("{} ", icon)
                },
                icon_style,
            ),
            Span::styled(label.to_string(), text_style),
        ]));
    }
    lines
}

/// 只从工具元数据统计批读结果；旧会话回退到原有摘要头，不按正文行数猜测。
fn render_read_many_summary(
    result: &crate::types::ToolResult,
    text: &str,
    width: usize,
    color: Color,
    theme: &Theme,
) -> Option<Vec<Line<'static>>> {
    let mut lines = Vec::new();
    if let Some(data) = result
        .data
        .as_ref()
        .filter(|data| data.get("total_files").is_some())
    {
        let total = data.get("total_files")?.as_u64()?;
        let succeeded = data.get("succeeded")?.as_u64()?;
        let failed = data.get("failed")?.as_u64()?;
        let shown = data.get("shown_lines")?.as_u64()?;
        if succeeded.checked_add(failed)? != total {
            return None;
        }
        let count = if failed > 0 {
            format!("{succeeded}/{total}")
        } else {
            succeeded.to_string()
        };
        let mut summary = i18n::t1("ui.tool.read_many_summary")
            .replace("{count}", &count)
            .replace("{lines}", &shown.to_string());
        if failed > 0 {
            summary.push_str(" · ");
            summary.push_str(
                &i18n::t1("ui.tool.read_many_failed").replace("{count}", &failed.to_string()),
            );
        }
        if let Some(truncated) = data
            .get("truncated_files")
            .and_then(|value| value.as_u64())
            .filter(|count| *count > 0)
        {
            summary.push_str(" · ");
            summary.push_str(
                &i18n::t1("ui.tool.read_many_truncated").replace("{count}", &truncated.to_string()),
            );
        }
        lines.push(Line::from(Span::styled(
            summary,
            Style::default().fg(color),
        )));
        if let Some(files) = data.get("files").and_then(|value| value.as_array()) {
            for file in files
                .iter()
                .filter(|file| file.get("success").and_then(|value| value.as_bool()) == Some(false))
                .take(2)
            {
                let path = file
                    .get("path")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let error = file
                    .get("error")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let detail = crate::ui::utils::text::sanitize_for_tui(&format!("{path}: {error}"));
                let detail = crate::ui::utils::render::truncate_to_display_width(
                    detail.lines().next().unwrap_or(""),
                    width,
                );
                lines.push(Line::from(Span::styled(
                    detail,
                    Style::default().fg(theme.tool_error),
                )));
            }
        }
    } else {
        let header = text.lines().next()?;
        let (count, _) = header.strip_prefix("Read ")?.split_once(" files")?;
        count.parse::<usize>().ok()?;
        lines.push(Line::from(Span::styled(
            header.to_string(),
            Style::default().fg(color),
        )));
    }
    Some(lines)
}

fn render_rich_tool_content(
    entry: &crate::types::ChatEntry,
    tc: &crate::types::StarToolCall,
    tool_inner_width: usize,
    expanded: bool,
    _prev_is_confirmation: bool,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let _theme_scope = ThemeManager::enter_theme(theme);
    // 解析到注册名：大小写漂移在入口一次性纠正，下面的 arm 只写注册名。
    //
    // UI 拿到的是模型原样发出的 tool_call（`agent_tool_process::emit_tool_started`），
    // 模型偶尔写成 `webfetch`/`WEBFETCH` —— 解析后仍是注册名 `WebFetch`。
    let name = crate::core::tools::constants::resolve_registered_tool_name(&tc.function.name);

    // ===== TodoWrite：结果块直接渲染 todos 清单（对标 Claude Code TaskListV2） =====
    if name == "TodoWrite" {
        if let Some(tr) = &entry.tool_result {
            if tr.success {
                return render_todo_checklist(tc, tool_inner_width, theme);
            }
        }
    }

    let mut lines = Vec::new();

    // 此函数只处理 ToolResult
    let tool_color = if let Some(tr) = &entry.tool_result {
        if entry.status == Some(EntryStatus::SoftError) {
            // 软失败：灰化，工具失败不代表回合失败
            theme.subtle
        } else if tr.success {
            theme.tool_success
        } else {
            theme.tool_error
        }
    } else {
        theme.warning
    };

    let _tool_name = crate::ui::utils::format::tool_display_name(tc.function.name.as_str());

    // ===== Write 工具：折叠态显示 Wrote N lines to path =====
    if !expanded && name == "Write" {
        if let Some(tr) = &entry.tool_result {
            if tr.success {
                // 从 args 提取文件路径和内容行数
                if let Ok(args) = serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                {
                    let path = args
                        .get("path")
                        .or_else(|| args.get("file_path"))
                        .or_else(|| args.get("target_file"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("(unknown)");

                    // 优先从 args.content 获取行数，其次从 output 获取
                    let line_count = args
                        .get("content")
                        .or_else(|| args.get("file_text"))
                        .and_then(|v| v.as_str())
                        .map(|c| c.lines().count())
                        .or_else(|| tr.output.as_deref().map(|o| o.lines().count()))
                        .unwrap_or(0);

                    let short_path = shorten_path_for_display(path);
                    lines.push(Line::from(vec![
                        Span::raw("Wrote "),
                        Span::styled(
                            format!("{}", line_count),
                            Style::default().fg(tool_color).add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(" lines to "),
                        Span::styled(short_path, Style::default().add_modifier(Modifier::BOLD)),
                    ]));
                    return lines;
                }
            }
        }
    }

    // ===== ToolResult 路径 =====
    if let Some(tr) = &entry.tool_result {
        let diff_str = tr
            .data
            .as_ref()
            .and_then(|d| d.get("diff").and_then(|v| v.as_str()));
        let has_diff = diff_str.is_some() && !diff_str.unwrap_or("").trim().is_empty();

        // 编辑工具：始终显示摘要行 + 完整 diff
        if has_diff {
            let diff_content = diff_str.unwrap();
            // 与 diff 解析使用相同的 hunk 边界，正文中的 ---/+++ 也属于改动。
            let stats = crate::ui::utils::render::calculate_diff_stats(diff_content);
            let added = stats.additions;
            let removed = stats.deletions;
            // 文件路径及 hunk 行号是摘要信息，放在增删统计和代码正文之前。
            let (metadata, body) =
                crate::ui::utils::render::build_diff_block_parts(diff_content, tool_inner_width);
            lines.extend(metadata);
            // 摘要行（对标 FileEditToolUpdatedMessage）
            lines.push(Line::from(vec![
                Span::raw("Added "),
                Span::styled(
                    format!("{}", added),
                    Style::default()
                        .fg(theme.diff_added)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" lines, removed "),
                Span::styled(
                    format!("{}", removed),
                    Style::default()
                        .fg(theme.diff_removed)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" lines"),
            ]));
            // 完整 diff 内容
            lines.extend(body);
            return lines;
        }

        // 非 diff 工具：根据工具类型决定折叠态显示方式
        let display_output = tr.display_output();
        let text = display_output.as_ref();

        // 批量读的成功、部分失败和全失败都只展示摘要，原文留给手动展开。
        if !expanded && name == "ReadManyFiles" {
            if let Some(summary) =
                render_read_many_summary(tr, text, tool_inner_width, tool_color, theme)
            {
                return summary;
            }
        }

        // 仅目录技能带加载标记。fork、custom agent 以及失败结果仍走原有结果路径。
        if tr.success
            && crate::core::tools::constants::resolve_registered_tool_name(&tc.function.name)
                == "Skill"
            && tr
                .data
                .as_ref()
                .and_then(|data| data.get("loaded_skill"))
                .and_then(|name| name.as_str())
                .is_some()
        {
            lines.push(Line::from(i18n::t1("ui.tool.skill_loaded")));
            if expanded {
                let body = crate::ui::utils::text::sanitize_for_tui(text);
                lines.extend(crate::ui::utils::render::build_assistant_body_block(
                    &body,
                    false,
                    tool_inner_width.max(1),
                ));
            } else if !text.trim().is_empty() {
                push_result_preview(&mut lines, text, tool_inner_width);
                push_collapsed_summary(
                    &mut lines,
                    "",
                    text.lines().count(),
                    "line",
                    None,
                    tool_color,
                );
            }
            return lines;
        }

        // ===== 查看类工具：折叠态只显示摘要行 =====
        if !expanded && !text.trim().is_empty() && tr.success {
            // 匹配**折叠名**（全小写），不用原始名、也不列别名。
            //
            // 以前这里写的是 `tc.function.name.as_str()`，于是每个分支都得
            // 额外列一遍小写/下划线别名（`"WebFetch" | "web_fetch" | …`）。
            // 但那些别名是**死代码**：`canonical_tool_name` 只认注册名
            // （`ToolName::from_str` 精确匹配），`web_fetch` 不在注册名里，
            // 归一后原样不变；而执行器早就用注册名去 `get_tool()` 解析，
            // 别名根本走不到工具实现，UI 里更不会出现。
            //
            // 实测（canonical_tool_name 的行为）：
            //   "web_fetch" → "web_fetch"（不变，非注册名）
            //   "WebFetch"  → "WebFetch"（注册名，原样）
            //
            // 所以别名分支既不会命中，又让每个读者以为"这些写法都支持"。
            //
            // 真正要防的是**大小写漂移**：UI 拿到的是模型原样发出的
            // tool_call（见 `agent_tool_process::emit_tool_started`），模型写成
            // `webfetch`/`WEBFETCH` 时 UI 就该照样认出来 —— 入口已把它解析回
            // 注册名，这里的 arm 只写注册名。
            match name {
                // Read: "Read N lines"
                "Read" => {
                    let line_count = text.lines().count();
                    push_collapsed_summary(
                        &mut lines, "Read", line_count, "line", None, tool_color,
                    );
                    return lines;
                }
                // Grep: 命中数从输出头部解析。
                //
                // 以前这里数的是**非空行数**：一条 "No results found for ..." 正好
                // 也是 1 行，于是折叠态写 "Found 1 matches"、展开却空空如也；
                // 新格式（每文件一个路径行 + N 条命中行）同样会被数成"命中行数 +
                // 文件数 + 1"。
                "Grep" => {
                    let (count, files) = summarise_grep_output(text);
                    if count == 0 {
                        lines.push(Line::from(Span::styled(
                            crate::core::i18n::t1("tool.no_matches"),
                            crate::ui::themes::theme::muted_dim_style(),
                        )));
                        return lines;
                    }
                    let extra = files.filter(|f| *f > 0).map(|f| {
                        format!(
                            "in {}",
                            crate::core::tools::ripgrep::plural_count(f, "file")
                        )
                    });
                    push_collapsed_summary(&mut lines, "", count, "match", extra, tool_color);
                    return lines;
                }
                // Glob/LS: "Found N files"
                //
                // 计数必须来自**权威来源**，不能数输出行数：
                // - Glob 的 `data` 字段就是 `found_file_paths`（真实文件列表）；
                //   `output` 是给模型看的正文（"Found N file(s) matching ..."），
                //   空结果时是单行 "No files found matching ..." ——
                //   按行数数会得出"1 个文件"，展开却是"没找到"，自相矛盾。
                // - LS 的 `output` 是表格，末行写着 "Total: N items"；
                //   按行数数会把表头、分割线一起算进去。
                "Glob" => {
                    let file_count = tr
                        .data
                        .as_ref()
                        .and_then(|data| data.as_array())
                        .map(|paths| paths.len())
                        .unwrap_or_else(|| count_glob_paths_in_output(text));
                    if file_count == 0 {
                        lines.push(Line::from(Span::styled(
                            crate::core::i18n::t1("tool.no_files"),
                            crate::ui::themes::theme::muted_dim_style(),
                        )));
                        return lines;
                    }
                    push_collapsed_summary(
                        &mut lines, "Found", file_count, "file", None, tool_color,
                    );
                    return lines;
                }
                "LS" => {
                    match parse_ls_total_items(text) {
                        Some(count) => {
                            push_collapsed_summary(
                                &mut lines, "Listed", count, "item", None, tool_color,
                            );
                            return lines;
                        }
                        // 空目录：输出是一行 "Directory '...' is empty"。
                        None if is_empty_directory_notice(text) => {
                            lines.push(Line::from(Span::styled(
                                crate::core::i18n::t1("tool.empty_dir"),
                                crate::ui::themes::theme::muted_dim_style(),
                            )));
                            return lines;
                        }
                        // 表格没解析出总数：退回通用预览，不编造数字。
                        None => {}
                    }
                }
                // CodebaseSearch：词法模式折叠态显示命中数与首个文件，
                // 避免索引元数据挤占预览；结构模式保留自己的符号与调用关系预览。
                "CodebaseSearch" => {
                    // 当前输出是 "CodebaseSearch: N result(s) ..."；旧会话仍可能
                    // 保存 "Ranked results for ... — N file(s):"。优先读取头部，
                    // 避免正文截断后误报 0；未知格式交给通用预览，不编造计数。
                    let hits = text
                        .lines()
                        .find_map(|line| {
                            if let Some(tail) = line.strip_prefix("CodebaseSearch: ") {
                                return leading_count_before(tail, "result(s)");
                            }
                            let tail = line.strip_prefix("Ranked results for ")?;
                            let tail = tail.rsplit_once("— ")?.1;
                            leading_count_before(tail, "file(s)")
                        })
                        .or_else(|| {
                            let count = text.lines().filter(|l| l.starts_with("File: ")).count();
                            (count > 0).then_some(count)
                        });
                    // 结构模式折叠时突出调用者、被调者与影响范围，避免整块源码预览
                    // 抢占有限行数；原始结果仍可展开查看。
                    if text.starts_with("Explore '") {
                        if let Some(header) = text.lines().next() {
                            push_result_preview(&mut lines, header, tool_inner_width);
                        }
                        for (label, prefix) in [
                            ("Callers", "Callers ("),
                            ("Callees", "Callees ("),
                            ("Impact", "Impact ("),
                        ] {
                            if let Some(line) = text.lines().find(|line| line.starts_with(prefix)) {
                                let summary = line
                                    .strip_prefix(prefix)
                                    .unwrap_or(line)
                                    .split_once("): ")
                                    .map(|(count, detail)| format!("{count}: {detail}"))
                                    .unwrap_or_else(|| line.to_string());
                                lines.push(Line::from(Span::styled(
                                    format!("  {label}: {summary}"),
                                    crate::ui::themes::theme::muted_style(),
                                )));
                            }
                        }
                        if let Some(note) = text.lines().find(|line| line.starts_with("Note:")) {
                            lines.push(Line::from(Span::styled(
                                format!(
                                    "  {}: {}",
                                    i18n::t1("ui.tool.call_graph_confidence"),
                                    note.trim_start_matches("Note: ")
                                ),
                                crate::ui::themes::theme::muted_style(),
                            )));
                        }
                        return lines;
                    }
                    // 索引未就绪时输出是"still building"——渲染成 `0 ranked results`
                    // 会让人以为是"搜了但没有"，实际是"还没建好"。这两件事必须
                    // 在界面上就分得开（现场：连续两个 0，看不出哪里不对）。
                    if text.contains("still building") {
                        lines.push(Line::from(vec![
                            Span::raw("CodebaseSearch · ".to_string()),
                            Span::styled(
                                "building index".to_string(),
                                Style::default().fg(tool_color).add_modifier(Modifier::BOLD),
                            ),
                        ]));
                        return lines;
                    }
                    if let Some(hits) = hits {
                        push_collapsed_summary(
                            &mut lines,
                            "CodebaseSearch ·",
                            hits,
                            "ranked result",
                            None,
                            tool_color,
                        );
                        // 首个路径一定在首个代码围栏前；不把代码里的路径样式文本
                        // 当成命中。从右拆行号，兼容 Windows 盘符里的冒号。
                        let first_path = text
                            .lines()
                            .take_while(|line| !line.starts_with("```"))
                            .find_map(|line| {
                                if let Some(path) = line.strip_prefix("File: ") {
                                    return Some(path.split(" (Score:").next()?.trim());
                                }
                                let (path, range) = line.rsplit_once(':')?;
                                let (start, end) = range.split_once('-')?;
                                start.parse::<usize>().ok()?;
                                end.parse::<usize>().ok()?;
                                Some(path)
                            });
                        if let Some(path) = first_path.filter(|_| hits > 0) {
                            lines.push(Line::from(Span::styled(
                                format!("  top: {}", path),
                                crate::ui::themes::theme::muted_style(),
                            )));
                        }
                        return lines;
                    }
                }
                // ProjectMap: 折叠态显示扫描概要
                "ProjectMap" => {
                    if let Some(scanned) = text
                        .lines()
                        .find_map(|l| l.strip_prefix("- scanned_files: "))
                        .and_then(|s| s.split(" (limit").next())
                    {
                        let scanned = scanned.trim().parse::<usize>().unwrap_or(0);
                        push_collapsed_summary(
                            &mut lines,
                            "Project map ·",
                            scanned,
                            "file",
                            Some("scanned".to_string()),
                            tool_color,
                        );
                        return lines;
                    }
                    // 解析失败则走通用预览
                }
                // RepoMap: 折叠态显示符号概要。表头行是权威计数来源
                // （"Repo map — N of M symbols, ranked by call-graph centrality"），
                // 数正文行会把 "── file" 分组行一起算进去。
                "RepoMap" => {
                    if let Some((shown, total)) = text.lines().find_map(|l| {
                        let rest = l.strip_prefix("Repo map — ")?;
                        let counts =
                            rest.strip_suffix(" symbols, ranked by call-graph centrality")?;
                        let mut parts = counts.split(" of ");
                        let shown = parts.next()?.trim().parse::<usize>().ok()?;
                        let total = parts.next()?.trim().parse::<usize>().ok()?;
                        Some((shown, total))
                    }) {
                        push_collapsed_summary(
                            &mut lines,
                            "Repo map ·",
                            shown,
                            "symbol",
                            Some(format!("of {} indexed", total)),
                            tool_color,
                        );
                        return lines;
                    }
                    // 解析失败则走通用预览
                }
                // Bash 和非加载型 Skill：折叠态显示首行预览 + 总行数。
                // 失败态不走这里（guard 里已限 success），错误正文保留通用预览。
                "Bash" | "Skill" => {
                    // 后台任务提示行有专属渲染（Done/Running in background），
                    // 交给通用路径单独处理。
                    if text.contains("Running in the background") {
                        // fall through
                    } else {
                        push_result_preview(&mut lines, text, tool_inner_width);
                        let total = text.lines().count();
                        push_collapsed_summary(&mut lines, "", total, "line", None, tool_color);
                        return lines;
                    }
                }
                // WebFetch/WebSearch：折叠态给"抓了多少内容"而不是倾倒全文。
                // 折叠态还看不出抓到了什么，是这两类工具此前最大的问题 ——
                // 调用行是 URL/查询，结果块却是通用 JSON 倾倒。
                "WebFetch" | "WebSearch" => {
                    let bytes = text.len();
                    let preview = crate::ui::utils::render::truncate_to_display_width(
                        text.trim(),
                        tool_inner_width.saturating_sub(2),
                    );
                    push_collapsed_summary(
                        &mut lines,
                        if name == "WebFetch" {
                            "Fetched"
                        } else {
                            "Found"
                        },
                        bytes,
                        "byte",
                        None,
                        tool_color,
                    );
                    if !preview.is_empty() {
                        lines.push(Line::from(Span::styled(
                            format!("  {}", preview),
                            crate::ui::themes::theme::muted_style(),
                        )));
                    }
                    return lines;
                }
                // 子代理：折叠态显示它最终交回了什么，而不是一段 JSON。
                // 子代理的工作全在这个结果里，不给摘要用户就只能全程等它跑完。
                "Agent" => {
                    let body = text.trim();
                    if !body.is_empty() {
                        lines.push(Line::from(Span::styled(
                            format!(
                                "  {}",
                                crate::ui::utils::render::truncate_to_display_width(
                                    body.lines().next().unwrap_or(""),
                                    tool_inner_width.saturating_sub(2)
                                )
                            ),
                            crate::ui::themes::theme::muted_style(),
                        )));
                        return lines;
                    }
                    // 没有正文时退回通用预览，不返回空块
                }
                // 其他工具：维持预览逻辑
                _ => {}
            }
        }

        // MCP 的 JSON 和纯文本共用紧凑摘要；失败仍走下方错误预览，展开保留原文。
        if !expanded
            && tr.success
            && crate::core::mcp::split_mcp_tool_name(name).is_some()
            && !text.trim().is_empty()
        {
            push_collapsed_summary(&mut lines, "Got", text.len(), "byte", None, tool_color);
            if let Some(preview) = mcp_result_preview(text) {
                push_result_preview(&mut lines, &preview, tool_inner_width);
            }
            return lines;
        }

        let soft = entry.status == Some(EntryStatus::SoftError);
        render_tool_result_text(
            &mut lines,
            text,
            tr.success,
            soft,
            tool_inner_width,
            expanded,
        );
    } else {
        // 回退：tool_result 字段缺失时（如会话恢复），使用 entry.content 渲染
        if !entry.content.trim().is_empty() {
            render_tool_result_text(
                &mut lines,
                &entry.content,
                true,
                false,
                tool_inner_width,
                expanded,
            );
        }
    }

    lines
}

/// 成功结果的单行预览：先去控制符，再按显示列截断，不能把换行带进 Line。
fn push_result_preview(lines: &mut Vec<Line<'static>>, text: &str, width: usize) {
    let clean = crate::ui::utils::text::sanitize_for_tui(text);
    if let Some(first) = clean.lines().find(|line| !line.trim().is_empty()) {
        let preview = crate::ui::utils::render::truncate_to_display_width(
            first.trim(),
            width.saturating_sub(2),
        );
        if !preview.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  {preview}"),
                crate::ui::themes::theme::muted_style(),
            )));
        }
    }
}

/// MCP 结果优先取 content/text 等正文字段，不把协议里的 type 当作摘要。
/// 只处理已知的正文容器，未知 JSON 用数量概括，完整结构留在展开态。
fn mcp_result_preview(text: &str) -> Option<String> {
    fn body(value: &serde_json::Value) -> Option<&str> {
        match value {
            serde_json::Value::String(text) => (!text.trim().is_empty()).then_some(text.as_str()),
            serde_json::Value::Array(items) => items.iter().find_map(body),
            serde_json::Value::Object(fields) => ["text", "content", "message", "result", "output"]
                .into_iter()
                .find_map(|key| fields.get(key).and_then(body)),
            _ => None,
        }
    }

    let Ok(json) = serde_json::from_str::<serde_json::Value>(text.trim()) else {
        return Some(text.to_string());
    };
    if let Some(text) = body(&json) {
        return Some(text.to_string());
    }
    Some(match json {
        serde_json::Value::Array(items) => {
            crate::core::tools::ripgrep::plural_count(items.len(), "item")
        }
        serde_json::Value::Object(fields) => {
            crate::core::tools::ripgrep::plural_count(fields.len(), "field")
        }
        _ => json.to_string(),
    })
}

/// 从 Glob 的输出里数出文件路径条数。
///
/// 权威来源是 `data` 里的 `found_file_paths`；这个函数只在 `data` 缺失
/// （例如旧会话恢复）时兜底，从输出头部读工具自己写的数字：
/// - UI 展示格式（`return_display`）首行是 "{count} files"；
/// - 给模型的正文（`output`）首行是 "Found {count} file(s) matching ..."。
///
/// 空结果输出 "No files found ..." 必须算 0，而不是 1。
fn count_glob_paths_in_output(text: &str) -> usize {
    let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let first = first.trim();
    if first.starts_with("No files found") || first.starts_with("No results") {
        return 0;
    }
    // "{count} files" —— UI 展示格式。
    if let Some(count) = leading_count_before(first, "file") {
        return count;
    }
    // "Found {count} file(s) matching ..." —— 给模型的正文。
    let mut words = first.split_whitespace();
    if words
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("found"))
    {
        if let Some(count) = words.next().and_then(|w| w.parse::<usize>().ok()) {
            return count;
        }
    }
    // 头部认不出来：只数路径行（不含空行和说明行），不做更激进的猜测。
    text.lines()
        .skip(1)
        .filter(|l| !l.trim().is_empty())
        .count()
}

/// 读 "{count} file(s)" 里的 count。
fn leading_count_before(text: &str, unit: &str) -> Option<usize> {
    let mut words = text.split_whitespace();
    let count = words.next()?.parse::<usize>().ok()?;
    let rest = words.next()?;
    if rest.starts_with(unit) {
        return Some(count);
    }
    None
}

/// 从 LS 的表格输出里读出条目总数（末行 "Total: N items"）。
fn parse_ls_total_items(text: &str) -> Option<usize> {
    text.lines().find_map(|line| {
        let line = line.trim();
        let rest = line.strip_prefix("Total: ")?;
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            return None;
        }
        digits.parse::<usize>().ok()
    })
}

/// LS 的"空目录"提示行。
fn is_empty_directory_notice(text: &str) -> bool {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .any(|l| l.contains("is empty"))
}

/// 从 Grep 输出里读回真实的命中数和命中文件数。
///
/// 折叠态摘要以前数的是**输出行数**（`text.lines().filter(non-empty).count()`）：
/// 一条 "No results found for ..." 也正好是 1 行，于是界面写 "Found 1 matches"、
/// 展开什么都没有。新格式（`12 matches in 3 files for "..."`、路径行 + 命中行）
/// 同样会被数成"命中数 + 文件数 + 1"。
///
/// 头部格式由 `core::tools::ripgrep::format_grep_hits` 保证稳定：
/// - `12 matches in 3 files for "..."` / `1 match in 1 file for "..."`
/// - `3 files with matches:`（files_with_matches）
/// - `3 files matching by name:`（只有文件名命中）
/// - `No matches found for "..."` / `No results found ...` / `No files ...`
fn summarise_grep_output(text: &str) -> (usize, Option<usize>) {
    let Some(first) = text.lines().find(|l| !l.trim().is_empty()) else {
        return (0, None);
    };
    let first = first.trim();

    if first.starts_with("No matches")
        || first.starts_with("No results")
        || first.starts_with("No files")
    {
        return (0, Some(0));
    }

    let words: Vec<&str> = first.split_whitespace().collect();
    // 旧兜底格式是 "Found 5 matches for pattern ..."，新格式直接以数字开头。
    let offset = match words.first() {
        Some(word) if word.eq_ignore_ascii_case("found") => 1,
        _ => 0,
    };

    let number = words.get(offset).and_then(|w| w.parse::<usize>().ok());
    if let (Some(count), Some(kind)) = (number, words.get(offset + 1)) {
        if kind.starts_with("match") {
            let files = match (words.get(offset + 2), words.get(offset + 3)) {
                (Some(&"in"), Some(files)) => files.parse::<usize>().ok(),
                _ => None,
            };
            return (count, files);
        }
        if kind.starts_with("file") {
            return (count, Some(count));
        }
    }

    // 头部认不出来就保守估计：减掉头部两行，剩下的非空行都是命中行。
    let body = text
        .lines()
        .skip(2)
        .filter(|line| !line.trim().is_empty())
        .count();
    (body, None)
}

/// 折叠态摘要行的统一构造：`<label> <count> <unit>[ <extra>]`。
///
/// `render_rich_tool_content` 里 Read / Grep / Glob / LS / CodebaseSearch /
/// ProjectMap / WebFetch 各写一份同样的三四行 `lines.push(...)`，样式和提示文案
/// 散落各处；改一处忘七处已经是这个文件最常见的 bug 形态。收在这里后，各工具臂只
/// 负责算出 (label, count, unit, extra)。
fn push_collapsed_summary(
    lines: &mut Vec<Line<'static>>,
    label: &str,
    count: usize,
    unit: &str,
    extra: Option<String>,
    color: Color,
) {
    let mut spans: Vec<Span<'static>> = Vec::new();
    if !label.is_empty() {
        spans.push(Span::raw(format!("{} ", label)));
    }
    spans.push(Span::styled(
        format!("{}", count),
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::raw(format!(
        " {}",
        crate::core::tools::ripgrep::plural_word(count, unit)
    )));
    if let Some(extra) = extra {
        spans.push(Span::raw(format!(" {}", extra)));
    }
    lines.push(Line::from(spans));
}

/// ToolResult 文本渲染的公共函数（折叠态：第一行预览 + 行数；展开态：完整内容）
/// `soft` = 软失败（回合未因它终结）：错误正文不刷红，灰化呈现
fn render_tool_result_text(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    success: bool,
    soft: bool,
    width: usize,
    expanded: bool,
) {
    let total = text.lines().count();

    // ===== Bash 无输出时显示 Done =====
    if success && text.trim().is_empty() && !expanded {
        lines.push(Line::from(Span::styled(
            crate::core::i18n::t1("tool.done"),
            crate::ui::themes::theme::muted_dim_style(),
        )));
        return;
    }

    // ===== Bash 后台任务显示 =====
    // 检查 text 是否包含后台任务标识
    if success && text.contains("Running in the background") && !expanded {
        lines.push(Line::from(Span::styled(
            "Running in the background (↓ to manage)",
            crate::ui::themes::theme::muted_dim_style(),
        )));
        return;
    }

    if !expanded {
        // 折叠态：预览前几行真实内容 + "Tab 展开"提示（而非只有行数）。
        // 之前只显示第一行 + N lines，用户看不到任何正文，误以为输出被截断/不显示。
        // 带颜色的行保留 ANSI 颜色（对标参考实现折叠输出仍显示彩色）。
        let mut shown = 0usize;
        for raw_line in text.lines() {
            if shown >= TOOL_RESULT_PREVIEW_LINES {
                break;
            }
            if raw_line.trim().is_empty() {
                continue;
            }
            if raw_line.contains('\x1b') {
                let spans = crate::ui::utils::render::parse_ansi_text(raw_line);
                let truncated = crate::ui::utils::render::truncate_spans_to_width(&spans, width);
                if !truncated.is_empty() {
                    lines.push(Line::from(truncated));
                    shown += 1;
                }
                continue;
            }
            let clean = crate::ui::utils::render::strip_ansi_codes(raw_line);
            let preview = crate::ui::utils::render::truncate_to_display_width(clean.trim(), width);
            if !preview.is_empty() {
                lines.push(Line::from(Span::styled(
                    preview,
                    crate::ui::themes::theme::muted_style(),
                )));
                shown += 1;
            }
        }
        // 折叠提示行（内容更多时只标省略，不再反复提醒按键）
        if total > shown.max(1) {
            let hidden = total.saturating_sub(shown);
            lines.push(Line::from(Span::styled(
                format!("... +{} lines", hidden),
                crate::ui::themes::theme::muted_dim_style(),
            )));
        }
        return;
    }

    // 展开态保留合法 ANSI 样式，由下游解析为 Span；过滤其他终端控制指令。
    let result_text = crate::ui::utils::text::sanitize_tool_output(text);
    if result_text.trim().is_empty() {
        return;
    }

    if !success {
        // 软失败灰化（不会终结回合的工具报错），硬失败保持红色
        let error_style = if soft {
            crate::ui::themes::theme::muted_style()
        } else {
            Style::default().fg(ThemeManager::current_theme().tool_error)
        };
        for line in result_text.lines() {
            // 错误输出同样保留 ANSI 颜色，无色部分补红色（对标 OutputLine isError）
            if line.contains('\x1b') {
                let spans = crate::ui::utils::render::parse_ansi_text(line);
                let rows = if crate::ui::utils::render::line_spans_display_width(&spans) > width {
                    crate::ui::utils::render::wrap_spans_to_width(spans, width)
                } else {
                    vec![spans]
                };
                for mut row in rows {
                    for span in row.iter_mut() {
                        span.style = error_style.patch(span.style);
                    }
                    lines.push(Line::from(row));
                }
            } else {
                let stripped = crate::ui::utils::render::strip_ansi_codes(line);
                lines.push(Line::from(vec![Span::styled(stripped, error_style)]));
            }
        }
    } else {
        lines.extend(crate::ui::utils::render::build_tool_body_block(
            &result_text,
            width,
            true,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test_support::assert_lines_render;

    fn todo_call(args: &str) -> crate::types::StarToolCall {
        crate::types::StarToolCall {
            id: "t1".to_string(),
            call_type: "function".to_string(),
            function: crate::types::StarToolCallFunction {
                name: "TodoWrite".to_string(),
                arguments: args.to_string(),
            },
        }
    }

    fn theme() -> Theme {
        // 测试只取色值字段，用内置暗色主题即可
        crate::ui::themes::theme::Theme::default_dark()
    }

    #[test]
    fn task_queries_are_quiet_but_failures_and_transcripts_remain_visible() {
        let mut state = ChatState::test_fixture();
        for name in ["TaskList", "TaskGet"] {
            let call = call_for(name, r#"{"limit":12}"#);
            let entry = crate::types::ChatEntry::tool_call("", call.clone()).with_streaming(true);
            assert!(is_hidden_task_query(&entry));
            assert!(
                render_tool_entry_blocks(&state, &entry, 0, 80, false, false, false).is_empty()
            );
            let mut result = crate::types::ChatEntry::tool_result(
                "3 tasks",
                call,
                crate::types::ToolResult {
                    success: true,
                    output: Some("3 tasks".into()),
                    error: None,
                    data: None,
                    llm_content: None,
                },
            );
            assert!(
                render_tool_entry_blocks(&state, &result, 1, 80, false, false, false).is_empty()
            );
            state.is_transcript_mode = true;
            assert!(
                !render_tool_entry_blocks(&state, &entry, 0, 80, false, false, false).is_empty()
            );
            assert!(
                !render_tool_entry_blocks(&state, &result, 1, 80, false, false, false).is_empty()
            );
            state.is_transcript_mode = false;
            for status in [
                EntryStatus::Error,
                EntryStatus::SoftError,
                EntryStatus::Warning,
                EntryStatus::Cancelled,
            ] {
                let mut failed = entry.clone();
                failed.status = Some(status);
                assert!(!is_hidden_task_query(&failed));
                assert!(
                    !render_tool_entry_blocks(&state, &failed, 0, 80, false, false, false)
                        .is_empty()
                );
            }
            let failure = result.tool_result.as_mut().unwrap();
            failure.success = false;
            failure.error = Some("task store unavailable".into());
            assert!(!is_hidden_task_query(&result));
            assert!(
                !render_tool_entry_blocks(&state, &result, 1, 80, false, false, false).is_empty()
            );
            result.entry_type = ChatEntryType::ToolConfirmation;
            assert!(!is_hidden_task_query(&result));
        }
        for name in ["TaskUpdate", "TodoWrite", "mcp__demo__TaskList", "Bash"] {
            let entry = crate::types::ChatEntry::tool_call("", call_for(name, "{}"));
            assert!(!is_hidden_task_query(&entry), "{name}");
        }
    }

    /// 三种状态按 CC TaskListV2 渲染：pending ▫、in_progress ▪ + activeForm、
    /// completed + 删除线
    #[test]
    fn todo_checklist_renders_cc_styling() {
        let tc = todo_call(
            r#"{"todos":[
                {"content":"安装 recharts 图表库","status":"pending","activeForm":"安装中"},
                {"content":"跑回测","status":"in_progress","activeForm":"跑回测中"},
                {"content":"接入真实历史数据","status":"completed","activeForm":"接入中"}
            ]}"#,
        );
        let lines = render_todo_checklist(&tc, 80, &theme());
        assert_eq!(lines.len(), 3);

        // pending：▫ + content（祈使句）
        assert_eq!(lines[0].spans[0].content, "▫ ");
        assert_eq!(lines[0].spans[1].content, "安装 recharts 图表库");

        // in_progress：▪ + activeForm（进行时）
        assert_eq!(lines[1].spans[0].content, "▪ ");
        assert_eq!(lines[1].spans[1].content, "跑回测中");

        // completed：+ 删除线
        assert_eq!(lines[2].spans[0].content, "");
        assert!(
            lines[2].spans[1]
                .style
                .add_modifier
                .contains(Modifier::CROSSED_OUT)
        );
    }

    #[test]
    fn todo_checklist_uses_compact_result_prefix() {
        let state = ChatState::test_fixture();
        let entry = crate::types::ChatEntry::tool_result(
            "",
            todo_call(
                r#"{"todos":[
                    {"content":"核查实现","status":"in_progress","activeForm":"核查中"},
                    {"content":"对照说明","status":"pending"},
                    {"content":"汇总建议","status":"completed"}
                ]}"#,
            ),
            crate::types::ToolResult {
                success: true,
                output: None,
                error: None,
                data: None,
                llm_content: None,
            },
        );
        let blocks = render_tool_entry_blocks(&state, &entry, 0, 52, false, false, false);
        let texts: Vec<_> = blocks[0]
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect();
        let texts: Vec<_> = texts.iter().map(|line| line.trim_end()).collect();
        assert_eq!(texts, ["  ⎿ ▪ 核查中", "    ▫ 对照说明", "    汇总建议"]);
    }

    #[test]
    fn pinned_todo_panel_avoids_repeating_checklist_but_preserves_errors_and_transcripts() {
        let mut state = ChatState::test_fixture();
        let mut entry = crate::types::ChatEntry::tool_result(
            "",
            todo_call(r#"{"todos":[{"content":"CHECKLIST_SENTINEL","status":"pending"}]}"#),
            crate::types::ToolResult {
                success: true,
                output: None,
                error: None,
                data: None,
                llm_content: None,
            },
        );
        let text = |state: &ChatState, entry: &crate::types::ChatEntry| {
            render_tool_entry_blocks(state, entry, 0, 52, false, false, false)
                .into_iter()
                .flatten()
                .map(|line| line.to_string())
                .collect::<String>()
        };
        state.task_panel.is_visible = true;
        let receipt = text(&state, &entry);
        assert!(!receipt.contains("CHECKLIST_SENTINEL"));
        assert!(receipt.contains(&i18n::t1("ui.tasks.updated").replace("{count}", "1")));
        assert!(!receipt.contains(&i18n::t1("ui.tasks.header").replace("{count}", "1")));
        state.is_transcript_mode = true;
        assert!(text(&state, &entry).contains("CHECKLIST_SENTINEL"));
        state.is_transcript_mode = false;
        state.viewing_agent_task_id = Some("child".into());
        assert!(text(&state, &entry).contains("CHECKLIST_SENTINEL"));
        state.viewing_agent_task_id = None;
        state.task_panel.is_visible = false;
        assert!(text(&state, &entry).contains("CHECKLIST_SENTINEL"));
        state.task_panel.is_visible = true;
        entry.tool_result.as_mut().unwrap().success = false;
        entry.tool_result.as_mut().unwrap().error = Some("TODO_SAVE_FAILED".into());
        assert!(text(&state, &entry).contains("TODO_SAVE_FAILED"));
    }

    /// 窄宽度下中文标签被截断但不能 panic
    #[test]
    fn todo_checklist_truncates_cjk_at_narrow_width() {
        let tc = todo_call(
            r#"{"todos":[{"content":"安装 recharts 图表库到前端项目","status":"pending","activeForm":"安装中"}]}"#,
        );
        for width in 0..=30usize {
            let lines = render_todo_checklist(&tc, width, &theme());
            assert_eq!(lines.len(), 1, "width = {width}");
        }
    }

    /// 解析不出 todos（如空参数）时返回空，由调用方回退到通用结果渲染
    #[test]
    fn todo_checklist_without_todos_yields_empty() {
        let tc = todo_call(r#"{"todos":[]}"#);
        assert!(render_todo_checklist(&tc, 80, &theme()).is_empty());
        let tc = todo_call("not json");
        assert!(render_todo_checklist(&tc, 80, &theme()).is_empty());
    }

    fn call_for(name: &str, args: &str) -> crate::types::StarToolCall {
        crate::types::StarToolCall {
            id: "t1".to_string(),
            call_type: "function".to_string(),
            function: crate::types::StarToolCallFunction {
                name: name.to_string(),
                arguments: args.to_string(),
            },
        }
    }

    #[test]
    fn tool_entry_uses_state_theme_for_body_diff_and_errors() {
        let mut state = ChatState::test_fixture();
        let mut theme = Theme::default_light();
        theme.tool_fg = Color::Rgb(13, 24, 35);
        theme.tool_error = Color::Rgb(46, 57, 68);
        theme.diff_added = Color::Rgb(79, 80, 91);
        theme.diff_removed = Color::Rgb(92, 83, 74);
        theme.diff_added_dimmed = Color::Rgb(210, 220, 230);
        theme.diff_removed_dimmed = Color::Rgb(230, 220, 210);
        *state.theme_manager.current_mut() = theme.clone();
        state.expanded_tool_call_ids.insert("c3".into());
        // 外层主题故意不同，直接工具入口必须优先使用 state 的主题并恢复作用域。
        let outer = Theme::default_dark();
        ThemeManager::with_theme(&outer, || {
            let entry = tool_result_entry("Bash", "plain output", None);
            let blocks = render_tool_entry_blocks(&state, &entry, 0, 80, false, false, false);
            assert_eq!(blocks[0][0].spans[1].style.fg, Some(theme.tool_fg));

            let entry = tool_result_entry(
                "Edit",
                "",
                Some(serde_json::json!({
                    "diff": "--- a/notes.txt\n+++ b/notes.txt\n@@ -1 +1 @@\n-old text\n+new text\n"
                })),
            );
            let blocks = render_tool_entry_blocks(&state, &entry, 0, 80, false, false, false);
            let summary = blocks[0]
                .iter()
                .find(|line| line.to_string().contains("Added "))
                .unwrap();
            assert_eq!(summary.spans[2].style.fg, Some(theme.diff_added));
            assert_eq!(summary.spans[4].style.fg, Some(theme.diff_removed));
            for (text, foreground, background) in [
                ("old text", theme.diff_removed, theme.diff_removed_dimmed),
                ("new text", theme.diff_added, theme.diff_added_dimmed),
            ] {
                let line = blocks[0]
                    .iter()
                    .find(|line| line.to_string().contains(text))
                    .unwrap();
                assert_eq!(line.spans[3].style.fg, Some(foreground));
                assert_eq!(line.spans[3].style.bg, Some(background));
            }

            let mut failed =
                tool_result_entry("Bash", "\x1b[1mfailed\x1b[0m \x1b[32mgreen\x1b[0m", None);
            failed.tool_result.as_mut().unwrap().success = false;
            let blocks = render_tool_entry_blocks(&state, &failed, 0, 80, false, false, false);
            let spans = &blocks[0][0].spans;
            assert_eq!(spans[1].style.fg, Some(theme.tool_error));
            assert!(spans[1].style.add_modifier.contains(Modifier::BOLD));
            assert_eq!(spans[3].style.fg, Some(Color::Green));
            failed.status = Some(EntryStatus::SoftError);
            let blocks = render_tool_entry_blocks(&state, &failed, 0, 80, false, false, false);
            assert_eq!(blocks[0][0].spans[1].style.fg, Some(theme.subtle));

            let missing =
                crate::types::ChatEntry::new(ChatEntryType::ToolConfirmation, String::new());
            let blocks = render_tool_entry_blocks(&state, &missing, 0, 80, false, false, false);
            assert_eq!(blocks[0][0].spans[0].style.fg, Some(theme.tool_error));
            assert_eq!(*ThemeManager::current_theme(), outer);
        });
    }

    fn batch_read_display_fixture(failed: usize) -> ChatState {
        crate::core::i18n::reset_for_tests();
        let mut state = ChatState::test_fixture();
        state.chat_history.clear();
        let call = call_for("ReadManyFiles", r#"{"file_paths":["a.rs","b.rs"]}"#);
        let succeeded = 2 - failed;
        let files: Vec<_> = ["a.rs", "b.rs"].into_iter().enumerate().map(|(index, path)| {
            serde_json::json!({"path": path, "success": index >= failed, "error": (index < failed).then_some("File not found")})
        }).collect();
        use crate::core::tools::read_many::{FileMetadata, FileOpResult, format_batch_results};
        let results: Vec<_> = ["a.rs", "b.rs"]
            .into_iter()
            .enumerate()
            .map(|(index, path)| {
                if index < failed {
                    FileOpResult::error(path.into(), "File not found".into())
                } else {
                    FileOpResult::success(
                        path.into(),
                        "source-only-on-expand\nsecond-source-line".into(),
                        FileMetadata {
                            size: 45,
                            lines: 2,
                            is_binary: false,
                            encoding: "UTF-8".into(),
                        },
                    )
                }
            })
            .collect();
        let output = format_batch_results(&results);
        state
            .chat_history
            .push(crate::types::ChatEntry::tool_call("", call.clone()));
        state.chat_history.push(crate::types::ChatEntry::tool_result("", call, crate::types::ToolResult {
            success: failed == 0,
            output: Some(output), error: (failed > 0).then_some("Batch read error".into()),
            data: Some(serde_json::json!({"total_files": 2, "succeeded": succeeded, "failed": failed, "shown_lines": succeeded * 2, "truncated_files": 0, "files": files})),
            llm_content: None,
        }));
        state
    }

    #[test]
    fn snapshot_read_many_collapsed_counts_without_source_preview() {
        let mut state = batch_read_display_fixture(0);
        assert!(!state.is_tool_expanded(&state.chat_history[1]));
        let lines = super::super::chat_history::render_chat_lines(&mut state, 64);
        let text = lines
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Read 2 files"), "{text}");
        assert!(!text.contains("source-only-on-expand"), "{text}");
        assert_lines_render!("read_many_collapsed", 64, 6, &lines);
    }

    #[test]
    fn snapshot_read_many_partial_failure_stays_compact_and_visible() {
        let mut state = batch_read_display_fixture(1);
        let lines = super::super::chat_history::render_chat_lines(&mut state, 64);
        let text = lines
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("1 failed"), "{text}");
        assert!(text.contains("a.rs: File not found"), "{text}");
        assert!(!text.contains("source-only-on-expand"), "{text}");
        assert_lines_render!("read_many_partial_failure", 64, 7, &lines);
    }

    #[test]
    fn read_many_expands_original_text_and_counts_total_failure_and_truncation() {
        let mut state = batch_read_display_fixture(0);
        state.expanded_tool_call_ids.insert("t1".into());
        let lines = super::super::chat_history::render_chat_lines(&mut state, 80);
        let text = lines
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("source-only-on-expand"), "{text}");
        let state = batch_read_display_fixture(2);
        let entry = &state.chat_history[1];
        let lines = render_rich_tool_content(
            entry,
            entry.tool_call.as_ref().unwrap(),
            80,
            false,
            false,
            &theme(),
        );
        let text = lines
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("0/2"), "{text}");
        assert!(text.contains("2 failed"), "{text}");
        assert!(text.contains("b.rs: File not found"), "{text}");
        let mut state = batch_read_display_fixture(0);
        state.chat_history[1]
            .tool_result
            .as_mut()
            .unwrap()
            .data
            .as_mut()
            .unwrap()["truncated_files"] = serde_json::json!(1);
        let entry = &state.chat_history[1];
        let lines = render_rich_tool_content(
            entry,
            entry.tool_call.as_ref().unwrap(),
            80,
            false,
            false,
            &theme(),
        );
        assert!(
            lines
                .iter()
                .any(|line| crate::ui::utils::text::line_plain_text(line).contains("1 truncated"))
        );
    }

    #[test]
    fn batch_read_legacy_header_and_arguments_are_not_json_dumps() {
        crate::core::i18n::reset_for_tests();
        let state = batch_read_display_fixture(0);
        let mut result = state.chat_history[1].tool_result.clone().unwrap();
        result.data = None;
        let lines = render_read_many_summary(
            &result,
            result.output.as_deref().unwrap(),
            64,
            theme().tool_success,
            &theme(),
        )
        .unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(
            crate::ui::utils::text::line_plain_text(&lines[0]),
            "Read 2 files"
        );
        assert!(!lines.iter().any(|line| {
            crate::ui::utils::text::line_plain_text(line).contains("source-only-on-expand")
        }));
        let (summary, _) = build_tool_argument_display(
            &call_for(
                "ReadManyFiles",
                r#"{"file_paths":["a.rs","b.rs"],"truncate_lines":100}"#,
            ),
            false,
        );
        assert!(summary.contains("2 files"), "{summary}");
        assert!(summary.contains("a.rs"), "{summary}");
        assert!(summary.contains("truncate_lines=100"), "{summary}");
        assert!(!summary.contains("file_paths="), "{summary}");
    }

    #[test]
    fn snapshot_edit_diff_file_location_and_header_like_content() {
        crate::core::i18n::reset_for_tests();
        let mut state = ChatState::test_fixture();
        state.chat_history.clear();
        let call = call_for("Edit", r#"{"file_path":"notes.md"}"#);
        state
            .chat_history
            .push(crate::types::ChatEntry::tool_call("", call.clone()));
        state.chat_history.push(crate::types::ChatEntry::tool_result("", call, crate::types::ToolResult {
            success: true,
            output: None,
            error: None,
            data: Some(serde_json::json!({"diff": "--- a/notes.md\n+++ b/notes.md\n@@ -1,2 +1,2 @@\n--- old heading\n+++ new heading\n tail\n"})),
            llm_content: None,
        }));
        let lines = super::super::chat_history::render_chat_lines(&mut state, 64);
        let text = lines
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Added 1 lines, removed 1 lines"), "{text}");
        assert!(!text.contains("Lines 1–2"), "{text}");
        assert!(text.contains("notes.md"), "{text}");
        assert!(text.contains("-- old heading"), "{text}");
        assert!(text.contains("++ new heading"), "{text}");
        assert!(!text.contains("@@"), "{text}");
        assert_lines_render!("edit_diff_file_location", 64, 10, &lines);
    }

    fn skill_display_fixture() -> ChatState {
        use crate::types::{
            ChatEntry, ChatEntryType, ConfirmationDetails, ConfirmationType, ToolConfirmation,
        };
        let mut state = ChatState::test_fixture();
        // 只拍本次工具交互，避免欢迎页与本机工作目录占据快照。
        state.chat_history.clear();
        let call = call_for(
            "Skill",
            r#"{"skill":"ui-ux-pro-max","args":["design a page"]}"#,
        );
        state
            .chat_history
            .push(ChatEntry::tool_call("", call.clone()));
        let mut approval = ChatEntry::new(ChatEntryType::ToolConfirmation, String::new());
        approval.tool_call = Some(call.clone());
        approval.confirmation = Some(ToolConfirmation {
            tool_name: "Skill".into(),
            operation_type: ConfirmationType::Generic,
            details: ConfirmationDetails::Generic {
                title: "Permission required: Skill".into(),
                prompt: "Load skill".into(),
            },
            is_dangerous: false,
            outcome: Some(i18n::t1("ui.confirm.outcome.persisted")),
            outcome_state: crate::types::ConfirmationOutcomeState::Persisted,
            reason: None,
            presentation: Default::default(),
        });
        state.chat_history.push(approval);
        state.chat_history.push(ChatEntry::tool_result("", call, crate::types::ToolResult {
            success: true,
            output: Some("# Design guidance\n\nUse **clear hierarchy**.\n\n- Check contrast\n- Keep focus visible".into()),
            error: None,
            data: Some(serde_json::json!({"loaded_skill": "ui-ux-pro-max"})),
            llm_content: Some("<skill_sandbox name=\"ui-ux-pro-max\" source=\"/private/SKILL.md\">complete model content</skill_sandbox>".into()),
        }));
        state
    }

    #[test]
    fn snapshot_skill_loaded_collapsed() {
        let mut state = skill_display_fixture();
        let lines = super::super::chat_history::render_chat_lines(&mut state, 64);
        let text = lines
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Skill(ui-ux-pro-max)"), "{text}");
        assert!(text.contains(&i18n::t1("ui.tool.skill_loaded")), "{text}");
        assert!(text.contains("# Design guidance"), "{text}");
        assert!(text.contains("6 lines"), "{text}");
        for hidden in [
            "args=",
            "Permission required",
            "skill_sandbox",
            "/private",
            "Use clear hierarchy",
            "Tab",
        ] {
            assert!(!text.contains(hidden), "{text}");
        }
        assert_lines_render!("skill_loaded_collapsed", 64, 7, &lines);
    }

    #[test]
    fn snapshot_skill_loaded_expanded() {
        let mut state = skill_display_fixture();
        state.expanded_tool_call_ids.insert("t1".into());
        let lines = super::super::chat_history::render_chat_lines(&mut state, 44);
        let text = lines
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Design guidance"), "{text}");
        assert!(text.contains("clear hierarchy"), "{text}");
        assert!(text.contains("Keep focus visible"), "{text}");
        assert!(!text.contains("**"), "{text}");
        assert!(!text.contains("skill_sandbox"), "{text}");
        let theme = state.theme_manager.current();
        let background = if theme.tool_bg == Color::Reset {
            theme.user_message_bg
        } else {
            theme.tool_bg
        };
        assert_ne!(background, Color::Reset);
        assert!(lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.style.bg == Some(background))
        }));
        assert_lines_render!("skill_loaded_expanded", 44, 16, &lines);
    }

    #[test]
    fn skill_results_without_loading_metadata_keep_actual_output() {
        let _state = ChatState::test_fixture();
        for success in [true, false] {
            let mut entry = tool_result_entry("Skill", "actual fork or error result", None);
            entry.tool_result.as_mut().unwrap().success = success;
            // 即使存在标记，执行失败仍然必须展示错误，不能伪装成加载成功。
            if !success {
                entry.tool_result.as_mut().unwrap().data =
                    Some(serde_json::json!({"loaded_skill":"fixture"}));
            }
            let lines = render_rich_tool_content(
                &entry,
                entry.tool_call.as_ref().unwrap(),
                40,
                false,
                false,
                &theme(),
            );
            let text = lines
                .iter()
                .map(crate::ui::utils::text::line_plain_text)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("actual fork or error result"), "{text}");
            assert!(!text.contains(&i18n::t1("ui.tool.skill_loaded")), "{text}");
        }
    }

    #[test]
    fn mcp_and_skill_results_stay_compact_until_expanded() {
        for name in [
            "mcp__demo__lookup",
            "mcp__plugin_demo_demo__lookup",
            "Skill",
        ] {
            for width in [32, 80] {
                let mut state = ChatState::test_fixture();
                state.chat_history.clear();
                let output =
                    "Result overview\nsecond line only on expand\nlast line only on expand";
                let entry = tool_result_entry(name, output, None);
                let call = entry.tool_call.clone().unwrap();
                state
                    .chat_history
                    .push(crate::types::ChatEntry::tool_call("", call));
                state.chat_history.push(entry);
                assert!(!state.is_tool_expanded(&state.chat_history[1]));
                let collapsed = super::super::chat_history::render_chat_lines(&mut state, width);
                let text = collapsed
                    .iter()
                    .map(crate::ui::utils::text::line_plain_text)
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(text.contains("Result overview"), "{name}: {text}");
                assert!(!text.contains("only on expand"), "{name}: {text}");
                assert!(!text.contains("Tab"), "{name}: {text}");
                assert!(
                    text.contains(if name == "Skill" { "3 lines" } else { "bytes" }),
                    "{text}"
                );
                let body = render_tool_entry_blocks(
                    &state,
                    &state.chat_history[1],
                    1,
                    width,
                    false,
                    false,
                    false,
                );
                assert_eq!(body[0].len(), 2, "{name}");
                assert!(
                    body[0]
                        .iter()
                        .all(|line| line.width() <= usize::from(width))
                );

                // 使用真实切换入口，覆盖头/身共用状态及两层渲染缓存失效。
                assert!(state.toggle_tool_expansion(0));
                assert!(state.is_tool_expanded(&state.chat_history[1]));
                let expanded = super::super::chat_history::render_chat_lines(&mut state, width);
                let text = expanded
                    .iter()
                    .map(crate::ui::utils::text::line_plain_text)
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(text.contains("last line only on expand"), "{name}: {text}");
                assert!(state.toggle_tool_expansion(1));
                let collapsed_again =
                    super::super::chat_history::render_chat_lines(&mut state, width);
                assert_eq!(collapsed_again, collapsed);
            }
        }
    }

    #[test]
    fn mcp_json_preview_uses_content_not_protocol_fields_or_multiline_spans() {
        let state = ChatState::test_fixture();
        let cases = [
            serde_json::json!([{"type":"text", "text":"\n可读摘要\nexpanded-only-tail"}]),
            serde_json::json!({"content":[{"type":"text", "text":"\u{1b}[32m可读摘要\u{1b}[0m\nexpanded-only-tail"}]}),
            serde_json::json!({"message":"可读摘要\nexpanded-only-tail"}),
            serde_json::json!("可读摘要\nexpanded-only-tail"),
        ];
        for json in cases {
            let output = serde_json::to_string_pretty(&json).unwrap();
            let entry = tool_result_entry("mcp__demo__lookup", &output, None);
            for width in [24, 64] {
                let blocks =
                    render_tool_entry_blocks(&state, &entry, 0, width, false, false, false);
                let lines = &blocks[0];
                let text = lines
                    .iter()
                    .map(crate::ui::utils::text::line_plain_text)
                    .collect::<Vec<_>>()
                    .join("\n");
                assert_eq!(lines.len(), 2, "{text}");
                assert!(text.contains("可读摘要"), "{text}");
                assert!(!text.contains("expanded-only-tail"), "{text}");
                assert!(!text.contains("type"), "{text}");
                assert!(lines.iter().all(|line| line.width() <= usize::from(width)));
                assert!(
                    lines
                        .iter()
                        .flat_map(|line| &line.spans)
                        .all(|span| !span.content.contains(['\n', '\r', '\u{1b}']))
                );
            }
            let expanded = render_rich_tool_content(
                &entry,
                entry.tool_call.as_ref().unwrap(),
                80,
                true,
                false,
                &theme(),
            );
            assert!(expanded.iter().any(|line| {
                crate::ui::utils::text::line_plain_text(line).contains("expanded-only-tail")
            }));
        }
        assert_eq!(
            mcp_result_preview(r#"[{"count":1},{"count":2}]"#).as_deref(),
            Some("2 items")
        );
        assert_eq!(
            mcp_result_preview(r#"{"count":1}"#).as_deref(),
            Some("1 field")
        );
        assert_eq!(mcp_result_preview("true").as_deref(), Some("true"));
    }

    #[test]
    fn mcp_and_skill_failures_and_empty_results_remain_visible() {
        let state = ChatState::test_fixture();
        for name in ["mcp__demo__lookup", "Skill"] {
            let empty = tool_result_entry(name, "", None);
            let blocks = render_tool_entry_blocks(&state, &empty, 0, 64, false, false, false);
            assert!(first_line_text(&blocks).contains(&i18n::t1("tool.done")));
            let mut failed = tool_result_entry(name, "retry details\nmore error context", None);
            let result = failed.tool_result.as_mut().unwrap();
            result.success = false;
            result.error = Some("Service unavailable".into());
            let blocks = render_tool_entry_blocks(&state, &failed, 0, 64, false, false, false);
            let text = blocks
                .iter()
                .flatten()
                .map(crate::ui::utils::text::line_plain_text)
                .collect::<Vec<_>>()
                .join("\n");
            for expected in ["Service unavailable", "retry details", "more error context"] {
                assert!(text.contains(expected), "{name}: {text}");
            }
            assert!(!text.contains("Skill loaded"), "{text}");
            assert!(!text.contains("Got "), "{text}");
        }
    }

    /// WebFetch/WebSearch/Task/MCP 的调用行此前全部落进通用 JSON 倾倒，
    /// 结果块也没有专属摘要 —— 这些工具"干了什么"在屏幕上不可读。
    #[test]
    fn network_and_agent_tools_get_a_readable_call_summary() {
        let cases: Vec<(&str, &str, &str)> = vec![
            (
                "WebFetch",
                r#"{"url":"https://example.com/docs/api","prompt":"总结 API"}"#,
                "example.com",
            ),
            (
                "WebSearch",
                r#"{"query":"rust tokio select abort"}"#,
                "tokio",
            ),
            (
                "Task",
                r#"{"description":"找出所有调用点","subagent_type":"Explore"}"#,
                "找出所有调用点",
            ),
        ];
        for (name, args, needle) in cases {
            let (summary, _) = build_tool_argument_display(&call_for(name, args), false);
            assert!(
                summary.contains(needle),
                "{name} 的调用行摘要应包含 {needle:?}，实际 {summary:?}"
            );
            assert!(
                !summary.contains('{'),
                "{name} 的调用行不该倾倒 JSON，实际 {summary:?}"
            );
        }

        // MCP：参数结构由外部 server 决定，倾倒是合理的，但 server 名要标出来
        let (summary, extra) = build_tool_argument_display(
            &call_for("mcp__github__create_issue", r#"{"title":"x"}"#),
            false,
        );
        assert!(
            extra.iter().any(|e| e.contains("github")),
            "MCP 调用行应标出 server 名，实际 {extra:?}"
        );
        assert!(!summary.is_empty());
    }

    /// 回归：Write 调用行此前落进通用 JSON 倾倒，得到
    /// `Write(content=# 零依赖单进程 Node 服务…, file_path=…Docker…)` ——
    /// 整个文件正文被截进参数位，真正有决策价值的 path 反而被挤到
    /// 截断省略号后面。调用行必须只显示目标路径。
    #[test]
    fn write_call_line_shows_path_not_content_dump() {
        // 用 json! 构造：content 里的真实换行才是现场形态（模型把多行文件
        // 正文整个塞进 content），手写转义在这里既费劲又容易写错语义
        let args = serde_json::json!({
            "content": "# 零依赖单进程 Node 服务：不需要 npm install，也没有 package.json\n这是一段很长的文件正文，会把调用行撑爆",
            "file_path": "/mnt/d/ai-workspace/workbuddy_ext/Dockerfile"
        })
        .to_string();
        let (summary, _) = build_tool_argument_display(&call_for("Write", &args), false);

        assert!(
            summary.contains("Dockerfile"),
            "调用行摘要必须包含路径，实际 {summary:?}"
        );
        assert!(
            !summary.contains("content="),
            "调用行不得倾倒 content=（正文归属结果块的 Wrote N lines）：{summary:?}"
        );
        assert!(
            !summary.contains('{'),
            "Write 调用行不该形如 JSON 倾倒：{summary:?}"
        );
    }

    #[test]
    fn false_replace_all_is_not_shown_as_a_tool_argument() {
        let make_args = |replace_all| {
            serde_json::json!({
                "file_path": "src/lib.rs",
                "replace_all": replace_all,
            })
            .to_string()
        };
        let (summary, extra) =
            build_tool_argument_display(&call_for("Edit", &make_args(false)), false);
        assert_eq!(summary, "src/lib.rs");
        assert!(extra.is_empty());

        let (_, extra) = build_tool_argument_display(&call_for("Edit", &make_args(true)), false);
        assert_eq!(extra, ["replace_all: true"]);
    }

    /// MultiEdit 同款回归：edits 数组不该占掉调用行，路径 + 编辑数分开交代。
    #[test]
    fn multi_edit_call_line_shows_path_and_edit_count() {
        let args = serde_json::json!({"edits": [
            {"file_path": "src/main.rs", "old_string": "a", "new_string": "b"},
            {"file_path": "src/main.rs", "old_string": "c", "new_string": "d"},
        ]});
        let (summary, extra) =
            build_tool_argument_display(&call_for("MultiEdit", &args.to_string()), false);
        assert_eq!(summary, "src/main.rs");
        assert_eq!(extra, ["2 edits"]);

        let mut args = args;
        args["edits"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "file_path": "src/lib.rs", "old_string": "e", "new_string": "f"
            }));
        let (summary, extra) =
            build_tool_argument_display(&call_for("MultiEdit", &args.to_string()), false);
        assert_eq!(
            summary,
            crate::core::i18n::t1("ui.tool.multi_edit_targets")
                .replace("{count}", "1")
                .replace("{path}", "src/main.rs")
        );
        assert_eq!(extra, ["3 edits"]);
    }

    /// 回归：CodebaseSearch 折叠态以前预览输出头部，那是索引元数据
    /// （query/root/统计行），真正的代码命中一行看不见。
    #[test]
    fn codebase_search_collapsed_shows_hit_count_and_top_file() {
        let output = concat!(
            "Ranked results for 'auth flow' — 3 file(s):\n\n",
            "File: src/auth.rs (Score: 0.92, Lines: 10-40)\n",
            "```\ncode here\n```\n\n",
            "File: src/session.rs (Score: 0.71, Lines: 5-9)\n\n",
            "File: src/token.rs (Score: 0.66, Lines: 1-3)\n",
        );
        let entry = crate::types::ChatEntry::tool_result(
            "",
            crate::types::StarToolCall {
                id: "c1".to_string(),
                call_type: "function".to_string(),
                function: crate::types::StarToolCallFunction {
                    name: "CodebaseSearch".to_string(),
                    arguments: r#"{"query":"auth flow"}"#.to_string(),
                },
            },
            crate::types::ToolResult {
                success: true,
                output: Some(output.to_string()),
                error: None,
                data: None,
                llm_content: None,
            },
        );

        let lines = render_rich_tool_content(
            &entry,
            entry.tool_call.as_ref().unwrap(),
            80,
            false, // 折叠态
            false,
            &theme(),
        );

        let body: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref().to_string()))
            .collect();
        assert!(body.contains("3 ranked results"), "got: {body:?}");
        assert!(body.contains("src/auth.rs"), "top file missing: {body:?}");
        // 元数据头不应出现在折叠态（新格式已不再生成，老会话里的旧缓存行也要挡住）
        assert!(!body.contains("RRF fusion"), "metadata leaked: {body:?}");
    }

    /// 回归：正文预览可能被截断在头部之后，折叠摘要仍要从头部读命中数，
    /// 不能因为看不到 `File:` 行就显示 0。
    #[test]
    fn codebase_search_collapsed_reads_count_from_header_when_body_is_truncated() {
        let output = "Ranked results for 'auth flow' — 3 file(s):\n\n";
        let entry = crate::types::ChatEntry::tool_result(
            "",
            crate::types::StarToolCall {
                id: "c1".to_string(),
                call_type: "function".to_string(),
                function: crate::types::StarToolCallFunction {
                    name: "CodebaseSearch".to_string(),
                    arguments: r#"{"query":"auth flow"}"#.to_string(),
                },
            },
            crate::types::ToolResult {
                success: true,
                output: Some(output.to_string()),
                error: None,
                data: None,
                llm_content: None,
            },
        );

        let lines = render_rich_tool_content(
            &entry,
            entry.tool_call.as_ref().unwrap(),
            80,
            false,
            false,
            &theme(),
        );
        let body: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref().to_string()))
            .collect();
        assert!(body.contains("3 ranked results"), "got: {body:?}");
    }

    /// 当前工具输出采用精简头部和路径行，折叠态必须与正文一致，并兼容正文截断。
    #[test]
    fn codebase_search_collapsed_reads_current_output_format() {
        for (output, expected_count, top_file) in [
            (
                concat!(
                    "CodebaseSearch: 2 result(s) for `auth flow`.\n",
                    "src/auth.rs:10-40\nContext: auth\nTerms: auth\n```\ncode here\n```\n\n",
                    "src/session.rs:5-9\n```\ncode here\n```\n",
                ),
                "2 ranked results",
                Some("src/auth.rs"),
            ),
            (
                "CodebaseSearch: 3 result(s) for `auth flow`.\n",
                "3 ranked results",
                None,
            ),
            (
                concat!(
                    "CodebaseSearch: 0 result(s) for `auth flow`.\n",
                    "No relevant code found.\nDiagnosis:\n",
                ),
                "0 ranked results",
                None,
            ),
            (
                concat!(
                    "CodebaseSearch: 1 result(s) for `auth — 99 flow`.\n",
                    "Index: serving previous revision — rebuild running in background\n",
                    "C:\\repo\\auth.rs:10-40\n```\ncode here\n```\n",
                ),
                "1 ranked result",
                Some("C:\\repo\\auth.rs"),
            ),
        ] {
            let entry = crate::types::ChatEntry::tool_result(
                "",
                call_for("CodebaseSearch", r#"{"query":"auth flow"}"#),
                crate::types::ToolResult {
                    success: true,
                    output: Some(output.to_string()),
                    error: None,
                    data: None,
                    llm_content: None,
                },
            );
            let lines = render_rich_tool_content(
                &entry,
                entry.tool_call.as_ref().unwrap(),
                80,
                false,
                false,
                &theme(),
            );
            let body: String = lines
                .iter()
                .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
                .collect();
            assert!(body.contains(expected_count), "got: {body:?}");
            if let Some(path) = top_file {
                assert!(body.contains(&format!("top: {path}")), "got: {body:?}");
                assert!(!body.contains(":10-40"), "line range leaked: {body:?}");
            } else {
                assert!(!body.contains("top:"), "unexpected top file: {body:?}");
            }
        }
    }

    /// 结构模式没有词法排名头部，必须展示实际预览，不能误报零结果。
    #[test]
    fn codebase_search_structure_output_is_not_reported_as_zero_ranked_results() {
        crate::core::i18n::reset_for_tests();
        let entry = crate::types::ChatEntry::tool_result(
            "",
            call_for(
                "CodebaseSearch",
                r#"{"query":"auth_handler","mode":"structure"}"#,
            ),
            crate::types::ToolResult {
                success: true,
                output: Some(
                    concat!(
                        "Explore 'auth_handler' — 1 match(es); indexed 12 symbols / 8 edges\n\n",
                        "── function `auth_handler` — src/auth.rs:10-40\n",
                        "Callers (2): `route` (src/routes.rs), `main` (src/main.rs)\n",
                        "Callees (1): `validate` (src/auth.rs)\n",
                        "Impact (depth 2): 2 upstream / 1 downstream — e.g. validate\n",
                        "Note: 2 call-graph edge(s) are ambiguous name matches; verify before relying on impact.\n",
                        "```rust\nfn auth_handler() {}\n```\n",
                    )
                    .to_string(),
                ),
                error: None,
                data: None,
                llm_content: None,
            },
        );
        let lines = render_rich_tool_content(
            &entry,
            entry.tool_call.as_ref().unwrap(),
            80,
            false,
            false,
            &theme(),
        );
        let body: String = lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
            .collect();
        assert!(!body.contains("0 ranked results"), "got: {body:?}");
        assert!(body.contains("1 match(es)"), "missing preview: {body:?}");
        assert!(
            body.contains("Callers: 2: `route`"),
            "callers missing: {body:?}"
        );
        assert!(
            body.contains("Callees: 1: `validate`"),
            "callees missing: {body:?}"
        );
        assert!(
            body.contains("Impact: depth 2: 2 upstream"),
            "impact missing: {body:?}"
        );
        assert!(
            body.contains("Graph confidence: 2 call-graph edge(s) are ambiguous"),
            "ambiguity warning missing: {body:?}"
        );
        assert!(
            !body.contains("fn auth_handler()"),
            "folded UI should omit source"
        );
    }

    /// 索引未就绪时不能渲染成 `0 ranked results`。
    ///
    /// "还在构建"与"搜了但没有"是两件事，界面上必须分得开 —— 现场正是连续
    /// 两个 0，用户看不出哪里不对（而模型据此判断"索引已建立"，改用了别的
    /// 工具，把搜索绕开了）。
    #[test]
    fn codebase_search_collapsed_says_when_the_index_is_building() {
        let output = concat!(
            "The cross-file search index for '/repo' is still building in the background ",
            "(first build; typically finishes in seconds).\n",
            "Meanwhile, a literal text search found these candidates:\n\n",
        );
        let entry = crate::types::ChatEntry::tool_result(
            "",
            crate::types::StarToolCall {
                id: "c1".to_string(),
                call_type: "function".to_string(),
                function: crate::types::StarToolCallFunction {
                    name: "CodebaseSearch".to_string(),
                    arguments: r#"{"query":"auth flow"}"#.to_string(),
                },
            },
            crate::types::ToolResult {
                success: true,
                output: Some(output.to_string()),
                error: None,
                data: None,
                llm_content: None,
            },
        );

        let lines = render_rich_tool_content(
            &entry,
            entry.tool_call.as_ref().unwrap(),
            80,
            false, // 折叠态
            false,
            &theme(),
        );

        let body: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref().to_string()))
            .collect();
        assert!(body.contains("building index"), "got: {body:?}");
        assert!(
            !body.contains("0 ranked results"),
            "未就绪不能显示成 0 命中：{body:?}"
        );
    }

    /// 冷启动补跑必须与首查**可区分**。
    ///
    /// 冷启动补跑必须与首查**可区分**。
    ///
    /// 事故记录（旧 tool-io-token-audit §1.5）里 `turn=1` 双发在 UI 上
    /// 完全 identical —— 根因是补跑沿用了首查的 query。所以补跑的 `· retry`
    /// 后缀必须守住。
    ///
    /// 摘要形态（对标 Claude Code 的参数直显风格）：
    /// 首查 `codebase search(auth flow)`，补跑 `codebase search(auth flow · retry)`。
    /// `turn=` 是内部回合数，只对排障者有意义，已不再显示。
    #[test]
    fn codebase_search_marks_the_warmup_retry() {
        let call = |args: &str| crate::types::StarToolCall {
            id: "c1".to_string(),
            call_type: "function".to_string(),
            function: crate::types::StarToolCallFunction {
                name: "CodebaseSearch".to_string(),
                arguments: args.to_string(),
            },
        };
        let render = |args: &str| {
            let (summary, _) = build_tool_argument_display(&call(args), false);
            summary
        };

        let first = render(r#"{"query":"auth flow","turn":1}"#);
        let retry = render(r#"{"query":"auth flow","turn":1,"warmup_retry":true}"#);

        assert_eq!(
            first, "auth flow",
            "首查摘要应该只显示搜索词本身：{first:?}"
        );
        assert!(!first.contains("turn="), "内部回合数不该显示：{first:?}");
        assert!(!first.contains("retry"), "首查不该被标成补跑：{first:?}");
        assert!(
            retry.contains("retry"),
            "补跑必须标出来，否则与首查长得一模一样：{retry:?}"
        );
    }

    /// ProjectMap 折叠态应显示扫描文件数，而非原始输出行。
    #[test]
    fn project_map_collapsed_shows_scanned_count() {
        let entry = crate::types::ChatEntry::tool_result(
            "",
            crate::types::StarToolCall {
                id: "c2".to_string(),
                call_type: "function".to_string(),
                function: crate::types::StarToolCallFunction {
                    name: "ProjectMap".to_string(),
                    arguments: "{}".to_string(),
                },
            },
            crate::types::ToolResult {
                success: true,
                output: Some(
                    "Summary\n- scanned_files: 88 (limit: 500)\n- max_depth: 4\n\nLanguages / File Types (top)\n- rust: 80\n"
                        .to_string(),
                ),
                error: None,
                data: None,
                llm_content: None,
            },
        );

        let lines = render_rich_tool_content(
            &entry,
            entry.tool_call.as_ref().unwrap(),
            80,
            false,
            false,
            &theme(),
        );

        let body: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref().to_string()))
            .collect();
        assert!(body.contains("88 files scanned"), "got: {body:?}");
    }

    /// RepoMap 折叠态应显示符号概要（排名数 / 索引总数），计数来自表头行
    /// 而非正文行数 —— 正文里的 "── file" 分组行不能算进去。
    #[test]
    fn repo_map_collapsed_shows_symbol_summary() {
        let entry = crate::types::ChatEntry::tool_result(
            "",
            crate::types::StarToolCall {
                id: "c3".to_string(),
                call_type: "function".to_string(),
                function: crate::types::StarToolCallFunction {
                    name: "RepoMap".to_string(),
                    arguments: "{}".to_string(),
                },
            },
            crate::types::ToolResult {
                success: true,
                output: Some(
                    "Repo map — 60 of 312 symbols, ranked by call-graph centrality\nFocus: license\n\n── src/a.rs\n   fn tool_render  (line 11)\n"
                        .to_string(),
                ),
                error: None,
                data: None,
                llm_content: None,
            },
        );

        let lines = render_rich_tool_content(
            &entry,
            entry.tool_call.as_ref().unwrap(),
            80,
            false,
            false,
            &theme(),
        );

        let body: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref().to_string()))
            .collect();
        assert!(
            body.contains("Repo map · 60 symbols of 312 indexed"),
            "got: {body:?}"
        );
        assert!(
            !body.contains("── src/a.rs"),
            "折叠态不该铺符号表：{body:?}"
        );
    }

    /// Bash 折叠态只显示首行输出预览 + 总行数，不再一次铺 8 行命令输出；
    /// 后台任务提示行有专属渲染，不被摘要臂截胡。
    #[test]
    fn bash_collapsed_shows_first_line_preview_and_count() {
        let entry = crate::types::ChatEntry::tool_result(
            "",
            crate::types::StarToolCall {
                id: "c4".to_string(),
                call_type: "function".to_string(),
                function: crate::types::StarToolCallFunction {
                    name: "Bash".to_string(),
                    arguments: r#"{"command":"cargo build"}"#.to_string(),
                },
            },
            crate::types::ToolResult {
                success: true,
                output: Some(
                    "\n  Compiling starcode-cli v0.3.0\nwarning: unused variable\nanother output line\n"
                        .to_string(),
                ),
                error: None,
                data: None,
                llm_content: None,
            },
        );

        let lines = render_rich_tool_content(
            &entry,
            entry.tool_call.as_ref().unwrap(),
            80,
            false,
            false,
            &theme(),
        );

        let body: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref().to_string()))
            .collect();
        assert!(
            body.contains("Compiling starcode-cli"),
            "应显示首行输出预览：{body:?}"
        );
        assert!(
            !body.contains("unused variable"),
            "折叠态不该铺出后续输出行：{body:?}"
        );
        assert!(body.contains("4 lines"), "应显示输出总行数：{body:?}");
    }

    fn tool_call_entry(name: &str, arguments: &str) -> crate::types::ChatEntry {
        let mut entry =
            crate::types::ChatEntry::new(crate::types::ChatEntryType::ToolCall, String::new());
        entry.tool_call = Some(crate::types::StarToolCall {
            id: "t1".to_string(),
            call_type: "function".to_string(),
            function: crate::types::StarToolCallFunction {
                name: name.to_string(),
                arguments: arguments.to_string(),
            },
        });
        entry
    }

    /// 把某个工具调用块的第一行拼成纯文本，便于整行断言
    fn first_line_text(blocks: &[Vec<Line<'_>>]) -> String {
        blocks
            .first()
            .and_then(|b| b.first())
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 回归：LS 列的正是当前工作目录时，路径缩短函数返回空串，
    /// 调用行显示成 `ls()` —— 看不出在列哪个目录。现在回落到 "."。
    #[test]
    fn listdir_on_the_cwd_shows_ls_dot_not_empty_parens() {
        let mut state = ChatState::new();
        state.ui_verbose = false;
        let cwd = crate::core::utils::paths::current_dir_cached();
        let args = serde_json::json!({ "directory": cwd.to_string_lossy() }).to_string();
        let entry = tool_call_entry("LS", &args);

        let blocks = render_tool_entry_blocks(&state, &entry, 0, 80, false, false, false);
        assert_eq!(first_line_text(&blocks), "● LS(.)");
    }

    #[test]
    fn listdir_under_the_cwd_shows_relative_path() {
        let mut state = ChatState::new();
        state.ui_verbose = false;
        let dir = crate::core::utils::paths::current_dir_cached().join("src");
        let args = serde_json::json!({ "directory": dir.to_string_lossy() }).to_string();
        let entry = tool_call_entry("LS", &args);

        let blocks = render_tool_entry_blocks(&state, &entry, 0, 80, false, false, false);
        assert_eq!(first_line_text(&blocks), "● LS(src)");
    }

    /// 回归：参数摘要为空时渲染行仍硬写 "(" ")"，
    /// 于是 TodoWrite 显示成 "Update Todos()"，像是工具调用坏掉了。
    #[test]
    fn tool_call_with_empty_summary_has_no_parens() {
        let mut state = ChatState::new();
        state.ui_verbose = false;
        let entry = tool_call_entry("TodoWrite", r#"{"todos":[]}"#);

        let blocks = render_tool_entry_blocks(&state, &entry, 0, 80, false, false, false);
        assert_eq!(first_line_text(&blocks), "● TodoWrite");
    }

    #[test]
    fn tool_status_pulse_uses_elapsed_time_instead_of_loop_ticks() {
        use std::time::{Duration, Instant};

        assert_eq!(tool_status_pulse_phase(Duration::ZERO), 0);
        assert_eq!(tool_status_pulse_phase(Duration::from_millis(79)), 0);
        assert_eq!(tool_status_pulse_phase(Duration::from_millis(400)), 5);
        assert_eq!(tool_status_pulse_phase(Duration::from_millis(800)), 10);
        assert_eq!(tool_status_pulse_phase(Duration::from_millis(1600)), 0);
        assert_eq!(tool_status_pulse_phase(Duration::from_millis(300_800)), 0);
        let mut rgb_theme = theme();
        rgb_theme.inactive = Color::Rgb(40, 60, 80);
        rgb_theme.primary = Color::Rgb(200, 180, 160);
        assert_eq!(tool_status_pulse_color(&rgb_theme, 0), rgb_theme.primary);
        assert_eq!(tool_status_pulse_color(&rgb_theme, 10), rgb_theme.inactive);
        assert_eq!(
            tool_status_pulse_color(&rgb_theme, 5),
            Color::Rgb(120, 120, 120)
        );

        let mut ansi_theme = theme();
        ansi_theme.inactive = Color::DarkGray;
        ansi_theme.primary = Color::Cyan;
        assert_eq!(tool_status_pulse_color(&ansi_theme, 0), ansi_theme.primary);
        assert_eq!(
            tool_status_pulse_color(&ansi_theme, 10),
            ansi_theme.inactive
        );

        let mut state = ChatState::test_fixture();
        let mut entry = tool_call_entry("Bash", r#"{"command":"sleep 1"}"#);
        entry.is_streaming = Some(true);
        state.animation_tick = 18; // 与刚启动工具的实际阶段相反。
        state.tool_started_at.insert("t1".into(), Instant::now());
        let blocks = render_tool_entry_blocks(&state, &entry, 0, 72, false, false, false);
        assert_eq!(
            blocks[0][0].spans[0].style.fg,
            Some(state.theme_manager.current().primary)
        );

        state.animation_tick = 0;
        state
            .tool_started_at
            .insert("t1".into(), Instant::now() - Duration::from_millis(800));
        let blocks = render_tool_entry_blocks(&state, &entry, 0, 72, false, false, false);
        assert_eq!(
            blocks[0][0].spans[0].style.fg,
            Some(state.theme_manager.current().inactive)
        );
    }

    #[test]
    fn multi_edit_name_uses_the_registered_spelling_without_an_inserted_space() {
        let state = ChatState::test_fixture();
        let entry = tool_call_entry(
            "MultiEdit",
            r#"{"edits":[{"file_path":"src/lib.rs","old_string":"a","new_string":"b"}]}"#,
        );
        let blocks = render_tool_entry_blocks(&state, &entry, 0, 80, false, false, false);
        assert!(first_line_text(&blocks).starts_with("● MultiEdit("));
    }

    /// 状态只改变圆点颜色，失败、取消和排队都不能切换成另一种符号。
    #[test]
    fn tool_status_uses_a_dot_for_every_state() {
        let mut state = ChatState::test_fixture();
        let theme = state.theme_manager.current().clone();
        for (status, color) in [
            (EntryStatus::Success, theme.tool_success),
            (EntryStatus::Error, theme.tool_error),
            (EntryStatus::SoftError, theme.subtle),
            (EntryStatus::Warning, theme.warning),
            (EntryStatus::Cancelled, theme.inactive),
            (EntryStatus::Pending, theme.inactive),
            (EntryStatus::InProgress, theme.primary),
        ] {
            let mut entry = tool_call_entry("Bash", r#"{"command":"false"}"#);
            entry.status = Some(status);
            assert_eq!(get_tool_status_icon(&entry, &theme), ("●", color));
            let blocks = render_tool_entry_blocks(&state, &entry, 0, 72, false, false, false);
            assert!(first_line_text(&blocks).starts_with("● Bash("));
            assert_eq!(blocks[0][0].spans[0].style.fg, Some(color));
        }
        let mut entry = tool_call_entry("Bash", r#"{"command":"sleep 1"}"#);
        entry.is_streaming = Some(true);
        for (tick, color) in [(0, theme.primary), (25, theme.inactive)] {
            state.animation_tick = tick;
            let blocks = render_tool_entry_blocks(&state, &entry, 0, 72, false, false, false);
            assert_eq!(blocks[0][0].spans[0].content, "● ");
            assert_eq!(blocks[0][0].spans[0].style.fg, Some(color));
        }
        state.cancelling_since = Some(std::time::Instant::now());
        let blocks = render_tool_entry_blocks(&state, &entry, 0, 72, false, false, false);
        assert_eq!(blocks[0][0].spans[0].content, "● ");
        assert_eq!(blocks[0][0].spans[0].style.fg, Some(theme.warning));
    }

    /// 输出块只清理边缘留白，不吞掉正文内部有意义的空行。
    #[test]
    fn tool_result_trims_edge_spacing_but_keeps_internal_blank_lines() {
        let state = ChatState::test_fixture();
        let entry = crate::types::ChatEntry::new(
            ChatEntryType::ToolResult,
            "\n\nfirst\n\nsecond\n\n".into(),
        );
        let blocks = render_tool_entry_blocks(&state, &entry, 0, 72, false, false, false);
        let lines = &blocks[0];
        let texts: Vec<_> = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        let texts: Vec<_> = texts.iter().map(|line| line.trim_end()).collect();
        assert_eq!(texts, ["  ⎿  first", "", "     second"]);
        assert!(lines.iter().all(|line| line.width() == 72));
    }

    #[test]
    fn snapshot_tool_status_dots() {
        let state = ChatState::test_fixture();
        let mut lines = Vec::new();
        for status in [
            EntryStatus::Success,
            EntryStatus::Error,
            EntryStatus::SoftError,
            EntryStatus::Warning,
            EntryStatus::Cancelled,
            EntryStatus::Pending,
        ] {
            let mut entry = tool_call_entry("Bash", r#"{"command":"cargo check"}"#);
            entry.status = Some(status);
            lines.extend(
                render_tool_entry_blocks(&state, &entry, 0, 44, false, false, false)
                    .into_iter()
                    .flatten(),
            );
        }
        assert_lines_render!("tool_status_dots", 44, 6, &lines);
    }

    // ── 渲染快照 ────────────────────────────────────────────────────────────
    //
    // 上面那些断言都是"某段文字在不在"，既对不上位置，也对不上颜色。工具条目是
    // 整个 UI 里样式最密的地方（状态图标色、工具名按状态取色、缩进、截断、删除
    // 线），最适合当快照的样板：改任何一处样式都会变成一条 diff。

    /// TodoWrite 三种状态：▫ / ▪ / 三种符号、三种颜色，completed 带删除线。
    /// 宽度压到 52 是为了把 CJK 截断也一起钉进基线。
    #[test]
    fn snapshot_todo_checklist_states() {
        let tc = todo_call(
            r#"{"todos":[
                {"content":"安装 recharts 图表库","status":"pending","activeForm":"安装中"},
                {"content":"跑回测","status":"in_progress","activeForm":"跑回测中"},
                {"content":"接入真实历史数据并校验口径","status":"completed","activeForm":"接入中"}
            ]}"#,
        );
        let lines = render_todo_checklist(&tc, 52, &theme());
        assert_lines_render!("tool_render_todo_checklist", 52, 5, &lines);
    }

    /// 工具调用条目本体：工具名按状态取色，参数摘要跟在后面。
    #[test]
    fn snapshot_tool_call_entry() {
        let mut state = ChatState::test_fixture();
        state.ui_verbose = false;
        let mut entry = tool_call_entry(
            "Bash",
            r#"{"command":"cargo test --lib","description":"跑单元测试"}"#,
        );
        entry.status = Some(EntryStatus::Success);

        let blocks = render_tool_entry_blocks(&state, &entry, 0, 72, false, false, false);
        let flat: Vec<Line> = blocks.iter().flat_map(|b| b.iter()).cloned().collect();
        assert_lines_render!("tool_render_tool_call", 72, 4, &flat);
    }

    // ── Grep 折叠摘要 ──────────────────────────────────────────────────────

    /// 回归：折叠态写 "Found 1 matches"、展开却是空的。
    ///
    /// 摘要以前数的是输出里的非空行数，而 "No results found for ..." 恰好一行。
    #[test]
    fn grep_summary_of_an_empty_result_is_zero() {
        assert_eq!(
            summarise_grep_output("No results found for \"^type .*Adapter interface\""),
            (0, Some(0))
        );
        assert_eq!(
            summarise_grep_output("No matches found for pattern \"nope\""),
            (0, Some(0))
        );
    }

    /// 新格式：头部就写着真实命中数和文件数，不要再去数正文行。
    #[test]
    fn grep_summary_reads_the_header() {
        let text = "1 match in 1 file for \"type Adapter interface\"\n\
                    relay/channel/adapter.go\n\
                    \x20 12: type Adapter interface {";
        assert_eq!(summarise_grep_output(text), (1, Some(1)));

        let many = "12 matches in 3 files for \"model\\.DB\"\nsrc/a.go\n  1: model.DB = nil";
        assert_eq!(summarise_grep_output(many), (12, Some(3)));
    }

    /// 只回文件名 / 只回计数的模式也要认得。
    #[test]
    fn grep_summary_understands_path_only_modes() {
        assert_eq!(
            summarise_grep_output("3 files with matches:\nsrc/a.go\nsrc/b.go\nsrc/c.go"),
            (3, Some(3))
        );
        assert_eq!(
            summarise_grep_output("2 files matching by name:\nsrc/a.go\nsrc/b.go"),
            (2, Some(2))
        );
        // 旧兜底格式
        assert_eq!(
            summarise_grep_output("Found 5 matches for pattern \"x\":\n---\nsrc/a.go\nL1: x"),
            (5, None)
        );
    }

    // ── Glob / LS 折叠摘要 ─────────────────────────────────────────────────

    fn tool_result_entry(
        name: &str,
        output: &str,
        data: Option<serde_json::Value>,
    ) -> crate::types::ChatEntry {
        crate::types::ChatEntry::tool_result(
            "",
            crate::types::StarToolCall {
                id: "c3".to_string(),
                call_type: "function".to_string(),
                function: crate::types::StarToolCallFunction {
                    name: name.to_string(),
                    arguments: "{}".to_string(),
                },
            },
            crate::types::ToolResult {
                success: true,
                output: Some(output.to_string()),
                error: None,
                data,
                llm_content: None,
            },
        )
    }

    /// 回归：Glob 折叠态写 "Found 1 file"，展开却是 "没找到"。
    ///
    /// 摘要以前数的是输出里的非空行数，而空结果的输出恰好一行
    /// （"No files found matching ..."），于是凭空多出一个文件。
    /// 权威来源是 `data` 里的文件路径列表。
    #[test]
    fn glob_summary_of_an_empty_result_is_not_one_file() {
        let _state = ChatState::test_fixture();
        let entry = tool_result_entry(
            "Glob",
            "No files found matching pattern \"**/*.svg\" within /tmp/test_svg",
            Some(serde_json::json!([])),
        );

        let lines = render_rich_tool_content(
            &entry,
            entry.tool_call.as_ref().unwrap(),
            80,
            false,
            false,
            &theme(),
        );

        let body: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref().to_string()))
            .collect();
        assert!(
            !body.contains("Found 1 file"),
            "空结果不能算 1 个文件：{body:?}"
        );
        assert!(body.contains("No files"), "应显示没有文件：{body:?}");
    }

    /// Glob 有命中时，摘要数字必须等于真实文件数（`data` 里的路径条数）。
    ///
    /// 运行时 UI 的 output 是分组树（"1 files\n  a.svg"），按行数数会得出 2。
    #[test]
    fn glob_summary_counts_the_data_file_list() {
        let entry = tool_result_entry(
            "Glob",
            "1 files\n  a.svg",
            Some(serde_json::json!(["/tmp/a.svg"])),
        );

        let lines = render_rich_tool_content(
            &entry,
            entry.tool_call.as_ref().unwrap(),
            80,
            false,
            false,
            &theme(),
        );

        let body: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref().to_string()))
            .collect();
        assert!(body.contains("Found 1 file"), "got: {body:?}");
        assert!(
            !body.contains("Found 2 files"),
            "不能按输出行数计数：{body:?}"
        );
    }

    /// `data` 缺失时（旧会话恢复）退回到头部解析，空结果仍然不能算 1。
    #[test]
    fn glob_summary_falls_back_to_the_output_header() {
        assert_eq!(count_glob_paths_in_output("No files found"), 0);
        assert_eq!(
            count_glob_paths_in_output("No files found matching pattern \"**/*.svg\" within /tmp"),
            0
        );
        // UI 展示格式：首行就是工具自己写的 "{count} files"。
        assert_eq!(
            count_glob_paths_in_output("3 files\n  a.svg\n  b.svg\n  c.svg"),
            3
        );
        // 给模型的正文格式。
        assert_eq!(
            count_glob_paths_in_output("Found 2 file(s) matching \"**/*.svg\":\n/a.svg\n/b.svg"),
            2
        );
    }

    /// LS 的摘要读末行 "Total: N items"，不能把表头和分割线算成条目。
    #[test]
    fn ls_summary_reads_the_total_items_line() {
        let output = "Directory Listing: /tmp\n\
                      --------------------------------------------------\n\
                      Type  | Size       | Modified            | Name\n\
                     ------+------------+---------------------+------\n\
                      dir   | -          | 2026-01-01 00:00:00 | sub\n\
                      file  | 12 B       | 2026-01-01 00:00:00 | a.txt\n\
                      --------------------------------------------------\n\
                      Total: 2 items";
        assert_eq!(parse_ls_total_items(output), Some(2));
        assert!(!is_empty_directory_notice(output));
    }

    /// LS 空目录不能显示成 "Listed 1 item"。
    #[test]
    fn ls_summary_of_an_empty_directory_is_empty() {
        assert_eq!(
            parse_ls_total_items("Directory '/tmp/empty' is empty (or all files filtered out)"),
            None
        );
        assert!(is_empty_directory_notice(
            "Directory '/tmp/empty' is empty (or all files filtered out)"
        ));
    }
}

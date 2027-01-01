use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use crate::core::i18n;
use crate::ui::themes::Theme;
use crate::ui::utils::format::tool_display_name;

pub use crate::runtime::confirmation_bridge::build_confirmation_from_tool_call;

/// 确认卡的调色板 —— **从当前主题取色**，不再写死一套 RGB。
///
/// 以前这里是一组暗色主题的硬编码 RGB（紫蓝/亮绿/亮红…），
/// 用户切到 monokai 等别的主题时，确认卡是屏幕上唯一不换装的组件。
/// 现在每个 render 函数从 `ChatState.theme_manager` 拿 `Theme`，把六个语义
/// 槽位（强调 / 成功 / 错误 / 次要 / 弱化 / 更弱）映射到主题字段：
/// `accent -> primary`、`success -> success`、`error -> error`、
/// `inactive -> secondary`、`subtle -> inactive`、`dim -> subtle`。
///
/// 结构体传参而不是散传六个 `Color`：render 调用处一处 `Palette::of(&theme)`
/// 即可，将来加槽位不用改所有调用点。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConfirmPalette {
    /// 标题、选中项指示 —— 主题强调色。
    pub accent: Color,
    /// 放行图标、`$` 提示。
    pub success: Color,
    /// 拒绝图标、高风险。
    pub error: Color,
    /// 路径、正文 —— 比正文弱一档。
    pub secondary: Color,
    /// 风险标签、弱提示。
    pub dim: Color,
    /// 分隔线、按键提示 —— 最弱的一档。
    pub faint: Color,
}

impl ConfirmPalette {
    pub(crate) fn of(theme: &Theme) -> Self {
        Self {
            accent: theme.primary,
            success: theme.success,
            error: theme.error,
            secondary: theme.secondary,
            dim: theme.inactive,
            faint: theme.subtle,
        }
    }
}

fn risk_label(risk: &crate::types::RiskLevel) -> String {
    match risk {
        crate::types::RiskLevel::Safe => i18n::t1("ui.confirm.risk.safe"),
        crate::types::RiskLevel::Low => i18n::t1("ui.confirm.risk.low"),
        crate::types::RiskLevel::Medium => i18n::t1("ui.confirm.risk.medium"),
        crate::types::RiskLevel::High => i18n::t1("ui.confirm.risk.high"),
        crate::types::RiskLevel::Critical => i18n::t1("ui.confirm.risk.critical"),
    }
}

fn risk_color(risk: &crate::types::RiskLevel, palette: &ConfirmPalette) -> Color {
    match risk {
        crate::types::RiskLevel::Safe => palette.success,
        crate::types::RiskLevel::Low => palette.secondary,
        crate::types::RiskLevel::Medium => palette.accent,
        crate::types::RiskLevel::High => palette.error,
        crate::types::RiskLevel::Critical => palette.error,
    }
}

/// 非 Shell 类确认卡的风险分级。
///
/// ShellCommand 自带 `estimated_risk`（`tool_gate::estimate_bash_risk`），本函数只管其余类型：
/// 它们原先只有一行布尔警告「可能修改文件或执行命令」，改不改系统目录都是同一句话。
/// 落到系统路径的写/删按 `dangerous_patterns::is_system_path` 抬一级。
fn estimate_details_risk(confirmation: &crate::types::ToolConfirmation) -> crate::types::RiskLevel {
    use crate::core::auto_mode::dangerous_patterns::is_system_path;
    use crate::types::{ConfirmationDetails, RiskLevel};

    match &confirmation.details {
        ConfirmationDetails::DeleteFile { file_path } => {
            if is_system_path(file_path) {
                RiskLevel::Critical
            } else {
                RiskLevel::High
            }
        }
        ConfirmationDetails::EditFile { file_path, .. }
        | ConfirmationDetails::CreateFile { file_path, .. } => {
            if is_system_path(file_path) {
                RiskLevel::High
            } else {
                RiskLevel::Low
            }
        }
        ConfirmationDetails::NetworkRequest { .. } => RiskLevel::Medium,
        ConfirmationDetails::AskUserQuestion { .. } => RiskLevel::Safe,
        // Generic 覆盖 MCP / 插件等无结构信息的工具，只能听 is_dangerous
        ConfirmationDetails::Generic { .. } | ConfirmationDetails::ShellCommand { .. } => {
            if confirmation.is_dangerous {
                RiskLevel::Medium
            } else {
                RiskLevel::Low
            }
        }
    }
}

/// 确认卡里 diff 的最大行数。
///
/// 审批是"看一眼就决定"的动作，卡片高度必须让下面的选项留在屏幕内；
/// 整份 diff 在工具结果块里有完整版。
const EDIT_DIFF_PREVIEW_LINES: usize = 24;

/// 从 unified diff 数出增删行；工具已经给出行数时用工具的。
fn diff_line_counts(diff: &str, old_lines: usize, new_lines: usize) -> (usize, usize) {
    if old_lines != 0 || new_lines != 0 {
        return (
            new_lines.saturating_sub(old_lines),
            old_lines.saturating_sub(new_lines),
        );
    }
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in diff.lines() {
        if line.starts_with('+') && !line.starts_with("+++") {
            added += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            removed += 1;
        }
    }
    (added, removed)
}

/// unified diff 的元信息行：文件头、模式说明、纯行号 hunk 头。
///
/// 这些行对"要不要放行"这个决定没有帮助，卡片标题已经写了文件路径，
/// 行号区间只会把有限的预览高度吃掉。带章节名的 hunk 头不在此列。
fn is_diff_metadata(line: &str) -> bool {
    const METADATA_PREFIXES: [&str; 10] = [
        "diff --git ",
        "index ",
        "new file mode",
        "deleted file mode",
        "old mode ",
        "new mode ",
        "similarity index",
        "rename from ",
        "rename to ",
        "Binary files ",
    ];
    if METADATA_PREFIXES.iter().any(|p| line.starts_with(p)) {
        return true;
    }
    line.starts_with("@@") && crate::ui::utils::render::hunk_header_context(line).is_none()
}

/// 编辑类确认卡的 diff 预览（`+` 绿 / `-` 红 / `@@` 亮），超出上限折叠成一行计数。
///
/// **只留改动本身。** unified diff 的 `@@ -961,11 +961,36 @@` 与 `--- a/x.rs` /
/// `+++ b/x.rs` 是给 patch 工具看的定位信息；审批是"看一眼就决定"的动作，
/// 行号区间既不改变决定、又占掉预览行数，因此一律不显示。hunk 头若带章节名
/// （`@@ fn main @@`）则保留成 `@@ fn main @@`，那部分对人有信息量。
fn render_edit_diff_preview(diff: &str, wrap_width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let diff = diff.trim();
    if diff.is_empty() {
        return Vec::new();
    }

    let mut lines = vec![Line::from(Span::styled(
        format!("  {}", i18n::t1("ui.confirm.label.diff")),
        Style::default().fg(theme.inactive),
    ))];

    let raw_lines: Vec<&str> = diff.lines().collect();
    // similar 生成的 diff 固定以 "--- path" + "+++ path" 两行开头，去掉它们。
    let body_start = usize::from(
        raw_lines.first().is_some_and(|l| l.starts_with("--- "))
            && raw_lines.get(1).is_some_and(|l| l.starts_with("+++ ")),
    ) * 2;

    let mut display: Vec<String> = Vec::with_capacity(raw_lines.len());
    for raw in &raw_lines[body_start..] {
        if is_diff_metadata(raw) {
            continue;
        }
        if raw.starts_with("@@") {
            if let Some(context) = crate::ui::utils::render::hunk_header_context(raw) {
                display.push(format!("@@ {} @@", context));
            }
            continue;
        }
        display.push((*raw).to_string());
    }

    let shown = display.len().min(EDIT_DIFF_PREVIEW_LINES);
    for raw in &display[..shown] {
        let color = if raw.starts_with('+') && !raw.starts_with("+++") {
            theme.diff_added
        } else if raw.starts_with('-') && !raw.starts_with("---") {
            theme.diff_removed
        } else if raw.starts_with("@@") {
            theme.info
        } else {
            theme.inactive
        };
        lines.push(Line::from(Span::styled(
            format!(
                "  {}",
                crate::ui::utils::text::truncate_display(raw, wrap_width.saturating_sub(4))
            ),
            Style::default().fg(color),
        )));
    }
    if display.len() > shown {
        lines.push(Line::from(Span::styled(
            format!("  … +{} more diff lines", display.len() - shown),
            Style::default().fg(theme.subtle),
        )));
    }
    lines
}

/// 已裁决的确认卡该配什么颜色和图标。
///
/// 状态由 [`crate::types::ToolConfirmation::resolved_outcome_state`] 给出。
/// 这里不再对本地化文案做大小写折叠或子串匹配：未知文案落到 `Other`，
/// 按保守的失败态处理，绝不会因为碰巧含有 "allowed" 就穿绿勾。
fn outcome_style(
    state: crate::types::ConfirmationOutcomeState,
    palette: &ConfirmPalette,
) -> (Color, &'static str) {
    use crate::types::ConfirmationOutcomeState as S;

    match state {
        S::Pending => (palette.secondary, "·"),
        S::Queued | S::Persisting => (palette.secondary, "…"),
        S::Rejected | S::Cancelled | S::Superseded | S::PersistFailed | S::Other => {
            (palette.error, "")
        }
        S::AllowedOnce | S::AllowedSession | S::AllowedAlways | S::Persisted | S::Answered => {
            (palette.success, "")
        }
    }
}

/// 只有「用户刚选过且没有附带新信息」的授权回执才不占历史行。
///
/// 这里只比较精确文案（本地化 key），不再做 `starts_with("allowed")`
/// 这类猜测；带反馈、保存失败、排队都必须继续显示。
fn is_silent_receipt(outcome: &str, state: crate::types::ConfirmationOutcomeState) -> bool {
    use crate::types::ConfirmationOutcomeState as S;

    if !state.is_silent_receipt() {
        return false;
    }
    match state {
        S::AllowedOnce => outcome == i18n::t1("ui.confirm.outcome.once"),
        S::AllowedSession => outcome == i18n::t1("ui.confirm.outcome.session"),
        S::AllowedAlways => outcome == i18n::t1("ui.confirm.outcome.always"),
        S::Persisted => outcome == i18n::t1("ui.confirm.outcome.persisted"),
        _ => false,
    }
}

/// 禁用的授权选项：仍占位（保持四项布局），但文字弱化并带删除线，
/// 与可用项一眼可辨。
fn disabled_option(choice: usize, label: &str, palette: &ConfirmPalette) -> Line<'static> {
    Line::from(vec![
        Span::styled("  ", Style::default()),
        Span::styled(
            format!("{choice}. "),
            Style::default()
                .fg(palette.faint)
                .add_modifier(Modifier::DIM | Modifier::CROSSED_OUT),
        ),
        Span::styled(
            label.to_string(),
            Style::default()
                .fg(palette.faint)
                .add_modifier(Modifier::DIM | Modifier::CROSSED_OUT),
        ),
    ])
}

pub fn build_confirmation_card_block(
    confirmation: &crate::types::ToolConfirmation,
    wrap_width: usize,
    selected_choice: usize,
    show_explanation: bool,
    show_debug: bool,
    feedback_mode: bool,
    feedback: &str,
    theme: &Theme,
) -> Vec<Line<'static>> {
    use crate::types::{ConfirmationDetails, ConfirmationType};
    let palette = ConfirmPalette::of(theme);

    // 放行不再额外回执；保留裁决状态，且不吞掉附有反馈或保存失败的结果。
    //
    // 授权范围（一次 / 本会话 / 永久）是用户刚亲手选的，裁决后再单独占一行
    // 复述一遍只是噪音。按**整条文案相等**来判，不按前缀：带反馈后缀
    // （`… · user feedback`）、保存失败（`persist_failed`）、提交中
    // （`persisting`）都必须继续显示 —— 它们携带的是用户还不知道的信息。
    //
    // 裁决状态是唯一真相源；旧数据不做兼容推定。
    //
    if let Some(outcome) = &confirmation.outcome {
        let state = confirmation.resolved_outcome_state();
        if is_silent_receipt(outcome, state) {
            return Vec::new();
        }
        let (color, icon) = outcome_style(state, &palette);
        let detail = match &confirmation.details {
            ConfirmationDetails::EditFile { file_path, .. } => format_display_path(file_path),
            ConfirmationDetails::CreateFile { file_path, .. } => format_display_path(file_path),
            ConfirmationDetails::DeleteFile { file_path } => format_display_path(file_path),
            ConfirmationDetails::ShellCommand { command, .. } => {
                let cmd = command.trim();
                if cmd.is_empty() {
                    confirmation.tool_name.clone()
                } else {
                    format!("$ {}", crate::ui::utils::text::truncate_display(cmd, 80))
                }
            }
            ConfirmationDetails::NetworkRequest { url, method } => {
                format!(
                    "{} {}",
                    method,
                    crate::ui::utils::text::truncate_display(url, 60)
                )
            }
            ConfirmationDetails::Generic { title, .. } => {
                if title.is_empty() {
                    confirmation.tool_name.clone()
                } else {
                    title.clone()
                }
            }
            ConfirmationDetails::AskUserQuestion { questions, .. } => {
                let first = questions.first();
                let header = first.and_then(|q| q.header.clone());
                header.clone().unwrap_or_else(|| {
                    crate::ui::utils::text::truncate_display(
                        first.map(|q| q.question.as_str()).unwrap_or(""),
                        40,
                    )
                })
            }
        };
        // 审批结果与执行结果分开表达：放行用中性色及明确文字，避免绿色勾号
        // 被读成命令执行成功；拒绝和排队仍保留各自标记。
        let approval_receipt = state.is_approval_receipt();
        let (color, icon) = if state.is_allowed_approval() {
            (palette.secondary, "›")
        } else {
            (color, icon)
        };
        let label = outcome.clone();
        // 这些工具的标题已经由调用行表达；裁决后只保留授权范围，不再复述待审批标题。
        let generic_permission_title = match &confirmation.details {
            ConfirmationDetails::Generic { title, .. } => title
                .strip_prefix("Permission required:")
                .is_some_and(|name| name.trim() == confirmation.tool_name),
            _ => false,
        };
        let summary = if approval_receipt
            && (generic_permission_title
                || (matches!(
                    confirmation.tool_name.as_str(),
                    "Bash" | "MultiEdit" | "Skill"
                ) && matches!(confirmation.details, ConfirmationDetails::Generic { .. })))
        {
            label
        } else {
            format!("{label} · {detail}")
        };
        return vec![Line::from(vec![
            Span::styled(
                format!("{} ", icon),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(summary, Style::default().fg(palette.secondary)),
        ])];
    }

    let mut lines: Vec<Line<'static>> = Vec::new();

    // ── Title (bold, permission color) ──
    let title = match &confirmation.operation_type {
        ConfirmationType::EditFile => i18n::t1("ui.confirm.title.edit_file"),
        ConfirmationType::ShellCommand => i18n::t1("ui.confirm.title.bash"),
        ConfirmationType::CreateFile => i18n::t1("ui.confirm.title.create_file"),
        ConfirmationType::AskUserQuestion => "Question".to_string(), // rendered by build_ask_user_question_card
        _ => i18n::t1("ui.confirm.title.tool_use")
            .replace("{tool}", &tool_display_name(&confirmation.tool_name)),
    };
    lines.push(Line::from(Span::styled(
        title,
        Style::default()
            .fg(palette.accent)
            .add_modifier(Modifier::BOLD),
    )));

    // 先展示动作，再说明为什么需要确认；不让内部诊断抢占命令的位置。
    lines.push(Line::from(""));

    // ── Content (command/file with description) ──
    match &confirmation.operation_type {
        ConfirmationType::EditFile => {
            if let ConfirmationDetails::EditFile {
                file_path,
                diff,
                old_lines,
                new_lines,
            } = &confirmation.details
            {
                // 行数优先用工具给的；DIFF_VIEW 那条路径给的是 0，就现算。
                let (added, removed) = diff_line_counts(diff, *old_lines, *new_lines);
                lines.push(Line::from(vec![
                    Span::styled("  ", Style::default()),
                    Span::styled(file_path.clone(), Style::default().fg(theme.warning)),
                    Span::styled(
                        format!(" (+{} -{})", added, removed),
                        Style::default().fg(palette.secondary),
                    ),
                ]));
                // 审批前必须看得到将写入什么 —— 在这里给完整 diff。
                // 只给 `path (+N -M)` 的话，用户只能盲批，"要不要看"这个问题就没了。
                lines.extend(render_edit_diff_preview(diff, wrap_width, theme));
            }
        }
        ConfirmationType::ShellCommand => {
            if let ConfirmationDetails::ShellCommand {
                command,
                estimated_risk,
                diff_preview,
                ..
            } = &confirmation.details
            {
                // 审批前完整展示命令，不能截掉末尾的管道、重定向或后续动作。
                for (index, wrapped) in crate::ui::utils::text::wrap_detail(
                    command,
                    wrap_width.saturating_sub(4).max(1),
                )
                .into_iter()
                .enumerate()
                {
                    lines.push(Line::from(vec![
                        Span::styled(
                            if index == 0 { "  $ " } else { "    " },
                            Style::default().fg(palette.secondary),
                        ),
                        Span::styled(wrapped, Style::default().fg(theme.foreground)),
                    ]));
                }
                lines.push(Line::from(""));
                lines.push(Line::from(vec![Span::styled(
                    format!(
                        "{}{}",
                        i18n::t1("ui.confirm.label.risk"),
                        risk_label(estimated_risk)
                    ),
                    Style::default().fg(risk_color(estimated_risk, &palette)),
                )]));
                // Render diff preview if available
                if let Some(diff) = diff_preview {
                    if !diff.is_empty() {
                        lines.push(Line::from(Span::styled(
                            format!("  {}", i18n::t1("ui.confirm.label.diff")),
                            Style::default().fg(palette.secondary),
                        )));
                        for diff_line in diff.lines().take(20) {
                            let color = if diff_line.starts_with('+') {
                                theme.diff_added
                            } else if diff_line.starts_with('-') {
                                theme.diff_removed
                            } else if diff_line.starts_with("@@") {
                                theme.info
                            } else {
                                theme.code_fg
                            };
                            lines.push(Line::from(Span::styled(
                                format!(
                                    "  {}",
                                    crate::ui::utils::text::truncate_display(
                                        diff_line,
                                        wrap_width.saturating_sub(4)
                                    )
                                ),
                                Style::default().fg(color),
                            )));
                        }
                    }
                }
            }
        }
        ConfirmationType::CreateFile => {
            if let ConfirmationDetails::CreateFile { file_path, .. } = &confirmation.details {
                lines.push(Line::from(vec![
                    Span::styled("  ", Style::default()),
                    Span::styled(file_path.clone(), Style::default().fg(theme.warning)),
                ]));
            }
        }
        ConfirmationType::AskUserQuestion => {
            // AskUserQuestion is rendered by build_ask_user_question_card() in tool_render.rs.
            // If we reach here, fall through gracefully.
        }
        _ => {
            if let ConfirmationDetails::Generic { title, prompt } = &confirmation.details {
                for wrapped in
                    crate::ui::utils::text::wrap_detail(title, wrap_width.saturating_sub(2).max(1))
                {
                    lines.push(Line::from(Span::styled(
                        format!("  {}", wrapped),
                        Style::default().fg(theme.foreground),
                    )));
                }
                for wrapped in
                    crate::ui::utils::text::wrap_detail(prompt, wrap_width.saturating_sub(2).max(1))
                {
                    lines.push(Line::from(Span::styled(
                        format!("  {}", wrapped),
                        Style::default().fg(palette.secondary),
                    )));
                }
            }
        }
    }

    // ── Risk line ──
    // ShellCommand 分支上面已经打印过分级风险，这里只补其余类型：原先它们无论改的是
    // 项目里的一个文件还是 /etc 下的系统文件，都只有同一句布尔警告。
    if !matches!(
        confirmation.operation_type,
        ConfirmationType::ShellCommand | ConfirmationType::AskUserQuestion
    ) {
        let risk = estimate_details_risk(confirmation);
        if confirmation.is_dangerous || !matches!(risk, crate::types::RiskLevel::Safe) {
            lines.push(Line::from(Span::styled(
                format!("{}{}", i18n::t1("ui.confirm.label.risk"), risk_label(&risk)),
                Style::default()
                    .fg(risk_color(&risk, &palette))
                    .add_modifier(
                        if matches!(
                            risk,
                            crate::types::RiskLevel::High | crate::types::RiskLevel::Critical
                        ) {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        },
                    ),
            )));
        }
    }

    let reason = confirmation
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty());
    let reason_in_details = reason.is_some_and(|reason| match &confirmation.details {
        ConfirmationDetails::Generic { title, prompt } => {
            title.trim() == reason || prompt.lines().any(|line| line.trim() == reason)
        }
        _ => false,
    });
    // 工具警告与自动审批原因可以同时存在，安全提示默认可见而非藏到详情。
    if matches!(confirmation.operation_type, ConfirmationType::ShellCommand) {
        if let Some(warning) = confirmation
            .presentation
            .tool_warning
            .as_deref()
            .filter(|warning| {
                // 完全相同的原因稍后统一显示；独立的安全警告不能被 Auto 信息吞掉。
                Some(warning.trim()) != reason
            })
        {
            for wrapped in
                crate::ui::utils::text::wrap_detail(warning, wrap_width.saturating_sub(2).max(1))
            {
                lines.push(Line::from(Span::styled(
                    format!("  {wrapped}"),
                    Style::default().fg(theme.warning),
                )));
            }
        }
    }

    // Ask 与 Unavailable 的真实原因必须默认可见；不把分类结果都改称“需要确认”。
    // 正文已完整显示同一行时不重复，展开说明区也不再抄写第二遍。
    if let Some(reason) = reason.filter(|_| !reason_in_details) {
        for wrapped in
            crate::ui::utils::text::wrap_detail(reason, wrap_width.saturating_sub(2).max(1))
        {
            lines.push(Line::from(Span::styled(
                format!("  {wrapped}"),
                Style::default().fg(palette.secondary),
            )));
        }
    }

    // 授权选择与动作、原因分区，避免连续段落淹没操作入口。
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        i18n::t1("ui.confirm.question.proceed"),
        Style::default().fg(theme.foreground),
    )));

    // ── Options (style) ──
    let option = |choice: usize, label: &str| -> Line<'static> {
        let selected = selected_choice == choice;
        let indicator = if selected {
            Span::styled(
                "",
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled("  ", Style::default())
        };
        let num = Span::styled(
            format!("{}. ", choice),
            Style::default().fg(if selected {
                palette.accent
            } else {
                palette.secondary
            }),
        );
        let text = Span::styled(
            label.to_string(),
            Style::default()
                .fg(if selected {
                    theme.foreground
                } else {
                    palette.dim
                })
                .add_modifier(if selected {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        );
        Line::from(vec![indicator, num, text])
    };

    // 文案里不要再写 "1. " —— option() 自己会加序号和当前项的 `>` 标记，
    // 写了就渲染成 "1. 1. Allow once"（见 confirmation_dialog 的历史截图）。
    //
    // 选项表由 `ToolConfirmation::permission_options` 统一给出：
    // - 一次性确认（直接读写敏感文件）：只有「1. 允许一次 / 2. 拒绝」并说明原因；
    // - 其余确认固定四项；某个授权不可用时该项禁用并显示原因（而不是消失，
    //   避免「有时 2 个、有时 4 个」的困惑）。
    if confirmation.presentation.one_shot_only {
        let notice = confirmation
            .presentation
            .one_shot_reason
            .as_deref()
            .map(str::to_string)
            .unwrap_or_else(|| i18n::t1("ui.confirm.one_shot.notice"));
        for wrapped in
            crate::ui::utils::text::wrap_detail(notice.trim(), wrap_width.saturating_sub(2).max(1))
        {
            lines.push(Line::from(Span::styled(
                format!("  {wrapped}"),
                Style::default().fg(theme.warning),
            )));
        }
        lines.push(Line::from(""));
    }
    for choice in confirmation.permission_options() {
        let number = confirmation.permission_option_display_number(choice);
        let label = match choice {
            crate::types::PermissionOption::Once => i18n::t1("ui.confirm.option.once"),
            crate::types::PermissionOption::Session => i18n::t1("ui.confirm.option.session"),
            crate::types::PermissionOption::Always => i18n::t1("ui.confirm.option.always"),
            crate::types::PermissionOption::Deny => i18n::t1("ui.confirm.option.deny"),
        };
        let enabled = confirmation.permission_option_enabled(choice);
        let line = if enabled {
            option(number, &label)
        } else {
            disabled_option(number, &label, &palette)
        };
        lines.push(line);
        if let Some(reason) = confirmation.permission_option_disabled_reason(choice) {
            for wrapped in crate::ui::utils::text::wrap_detail(
                &format!("     ({reason})"),
                wrap_width.saturating_sub(2).max(1),
            ) {
                lines.push(Line::from(Span::styled(
                    wrapped,
                    Style::default().fg(palette.faint),
                )));
            }
        }
        // 「总是允许」显示将要保存的窄规则，让用户看清授权范围。
        if choice == crate::types::PermissionOption::Always && enabled {
            if let Some(rule) = confirmation.presentation.always_rule.as_deref() {
                lines.push(Line::from(Span::styled(
                    format!("     ↳ {}", rule),
                    Style::default().fg(palette.faint),
                )));
            }
        }
    }

    // ── Feedback input (Tab) ──
    //
    // 不再常驻：只有进入反馈模式（Tab）或已经打了草稿才渲染这一行。
    // 一个几乎没人用的输入位在每张确认卡上白占两行，是卡片「重」的一部分；
    // 需要反馈的用户本来就知道按 Tab（底部提示写明了）。
    if feedback_mode || !feedback.is_empty() {
        let feedback_prompt = if feedback_mode {
            "  Feedback (Tab to return): "
        } else {
            "  Feedback (Tab to add): "
        };
        let feedback_display = if feedback.is_empty() && feedback_mode {
            "Type feedback…"
        } else {
            feedback
        };
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(
                feedback_prompt,
                Style::default().fg(if feedback_mode {
                    palette.accent
                } else {
                    palette.secondary
                }),
            ),
            Span::styled(
                feedback_display.to_string(),
                Style::default().fg(if feedback.is_empty() {
                    palette.secondary
                } else {
                    theme.foreground
                }),
            ),
        ]));
    }

    // ── Explanation section (Ctrl+E) ──
    if show_explanation {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            i18n::t1("ui.confirm.explain.title"),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )));
        let explanation = match &confirmation.details {
            ConfirmationDetails::EditFile { .. } | ConfirmationDetails::CreateFile { .. } => {
                i18n::t1("ui.confirm.explain.edit")
            }
            ConfirmationDetails::DeleteFile { .. } => i18n::t1("ui.confirm.explain.delete"),
            ConfirmationDetails::ShellCommand { .. } => i18n::t1("ui.confirm.explain.bash"),
            ConfirmationDetails::NetworkRequest { .. } => i18n::t1("ui.confirm.explain.network"),
            _ => i18n::t1("ui.confirm.explain.generic"),
        };
        for wrapped in
            crate::ui::utils::text::wrap_detail(&explanation, wrap_width.saturating_sub(2).max(1))
        {
            lines.push(Line::from(Span::styled(
                format!("  {wrapped}"),
                Style::default().fg(palette.secondary),
            )));
        }
    }

    // ── Debug section (Ctrl+D): 工具入参 JSON ──
    if show_debug {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "  Debug (tool input)",
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )));
        let debug_json = match &confirmation.details {
            ConfirmationDetails::Generic { title, .. } => title.clone(),
            _ => format!(
                "{{\"tool\": \"{}\", \"operation\": \"{}\"}}",
                confirmation.tool_name,
                format!("{:?}", confirmation.operation_type)
                    .trim_start_matches("ConfirmationType::")
            ),
        };
        for l in wrap_text(&debug_json, wrap_width.saturating_sub(4)) {
            lines.push(Line::from(Span::styled(
                format!("  {}", l),
                Style::default().fg(palette.faint),
            )));
        }
    }

    // ── Bottom hint ──
    // 说明行（prompt_reason）与按键提示合并成一段，省一个空行。
    // 反馈默认隐藏后，按键提示也裁掉 Feedback —— Tab 仍然可用，
    // 但一行提示里排五个动作已经超出扫视体验，低频动作交给 Ctrl+E 解释。
    lines.push(Line::from(""));
    for wrapped in crate::ui::utils::text::wrap_detail(
        i18n::t1("ui.confirm.hint.key_guide").trim(),
        wrap_width.saturating_sub(2).max(1),
    ) {
        lines.push(Line::from(Span::styled(
            format!("  {wrapped}"),
            Style::default().fg(palette.faint),
        )));
    }

    lines
}

/// Render an ask_user_question confirmation card with selectable options.
pub fn build_ask_user_question_card(
    confirmation: &crate::types::ToolConfirmation,
    wrap_width: usize,
    selected_choice: usize,
    selected_options: &[usize],
    other_input: &str,
    question_index: usize, // 当前正在回答第几个问题（0-based）
    answers: &[crate::types::AskUserAnswer],
    theme: &Theme,
) -> Vec<Line<'static>> {
    use crate::types::ConfirmationDetails;
    let palette = ConfirmPalette::of(theme);

    // Already resolved — show outcome.
    //
    // 与上面那条一样：**只显示图标**，不显示 "Allowed (once)" 这类裁决文字。
    // 这个渲染器没有内容摘要可配，所以整行就只剩一个图标 —— 那正好，
    // 它本来就是「一行摘要」的形状。
    if confirmation.outcome.is_some() {
        let state = confirmation.resolved_outcome_state();
        let (color, icon) = outcome_style(state, &palette);
        return vec![Line::from(vec![Span::styled(
            format!("{} ", icon),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )])];
    }

    let mut lines: Vec<Line<'static>> = Vec::new();

    // Extract owned data to satisfy 'static lifetime. index == len 是检查页。
    let (item, questions_len, questions): (
        Option<&crate::types::AskUserQuestionItem>,
        usize,
        &[crate::types::AskUserQuestionItem],
    ) = if let ConfirmationDetails::AskUserQuestion { questions } = &confirmation.details {
        (
            questions.get(question_index),
            questions.len(),
            questions.as_slice(),
        )
    } else {
        (None, 0, &[])
    };
    if question_index >= questions_len {
        return build_question_review_card(questions, answers, wrap_width, theme);
    }
    let Some(item) = item else {
        return lines;
    };
    let question_text = item.question.clone();
    let multi_select_flag = item.multi_select;
    let mode_label = if item.multi_select {
        " (多选)"
    } else {
        " (单选)"
    };
    let header_text = item
        .header
        .clone()
        .unwrap_or_else(|| i18n::t1("ui.question.title"));
    let options_data: Vec<(String, String)> = item
        .options
        .iter()
        .map(|o| (o.label.clone(), o.description.clone()))
        .collect();

    // ── Header ──
    lines.push(Line::from(vec![
        Span::styled(
            "? ",
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "{}{}{}",
                header_text,
                mode_label,
                progress_suffix(questions_len, question_index)
            ),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ),
    ]));

    // ── Separator ──
    let sep = "─".repeat(wrap_width.saturating_sub(2));
    lines.push(Line::from(Span::styled(
        sep,
        Style::default().fg(palette.faint),
    )));

    // ── Question text (wrapped) ──
    let max_line = wrap_width.saturating_sub(4);
    for line_text in question_text.split('\n') {
        if line_text.is_empty() {
            lines.push(Line::from(Span::raw("")));
            continue;
        }
        for chunk in wrap_text(line_text, max_line) {
            lines.push(Line::from(vec![
                Span::styled("  ", Style::default()),
                Span::styled(chunk, Style::default().fg(theme.foreground)),
            ]));
        }
    }
    lines.push(Line::from(""));

    if let Some(installation) = &item.installation {
        lines.push(Line::from(Span::styled(
            format!("  {}", i18n::t1("ui.question.install.title")),
            Style::default()
                .fg(theme.warning)
                .add_modifier(Modifier::BOLD),
        )));
        for (key, value) in [
            (
                i18n::t1("ui.question.install.packages"),
                installation.packages.join(", "),
            ),
            (
                i18n::t1("ui.question.install.reason"),
                installation.reason.clone(),
            ),
            (
                i18n::t1("ui.question.install.command"),
                installation.command.clone(),
            ),
            (
                i18n::t1("ui.question.install.scope"),
                installation.scope.clone(),
            ),
            (
                i18n::t1("ui.question.install.install_choice"),
                installation.install_option.clone(),
            ),
            (
                i18n::t1("ui.question.install.skip_choice"),
                installation.skip_option.clone(),
            ),
        ] {
            for chunk in wrap_text(&format!("{}: {}", key, value), max_line) {
                lines.push(Line::from(vec![
                    Span::styled("  ", Style::default()),
                    Span::styled(chunk, Style::default().fg(palette.secondary)),
                ]));
            }
        }
        lines.push(Line::from(""));
    }

    // ── Options ──
    let max_desc_width = wrap_width.saturating_sub(8);
    let other_idx = options_data.len(); // 0-based: options indices are 0..N-1, other is N
    let other_input_owned = other_input.to_string();

    for (i, (label, desc)) in options_data.iter().enumerate() {
        let idx = i + 1;
        let is_focused = selected_choice == i;
        let is_selected = multi_select_flag && selected_options.contains(&i);

        let pointer = if is_focused {
            Span::styled(
                "› ",
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled("  ", Style::default())
        };

        let focus_style = if is_focused {
            Style::default()
                .fg(theme.foreground)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.dim)
        };

        let label_str = label.clone();
        if multi_select_flag {
            let checkbox = if is_selected { "[x]" } else { "[ ]" };
            lines.push(Line::from(vec![
                pointer,
                Span::styled(format!("{}. {} ", idx, checkbox), focus_style),
                Span::styled(label_str, focus_style),
            ]));
        } else {
            lines.push(Line::from(vec![
                pointer,
                Span::styled(format!("{}. ", idx), focus_style),
                Span::styled(label_str, focus_style),
            ]));
        }

        if is_focused && !item.options[i].preview.as_deref().unwrap_or("").is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  {}", i18n::t1("ui.question.preview")),
                Style::default()
                    .fg(palette.secondary)
                    .add_modifier(Modifier::BOLD),
            )));
            for chunk in wrap_text(
                item.options[i].preview.as_deref().unwrap_or(""),
                max_desc_width,
            ) {
                lines.push(Line::from(vec![
                    Span::styled("     ", Style::default()),
                    Span::styled(chunk, Style::default().fg(palette.faint)),
                ]));
            }
        }

        if !desc.is_empty() {
            let desc_style = if is_focused {
                Style::default().fg(palette.secondary)
            } else {
                Style::default().fg(palette.faint)
            };
            let desc_str = desc.clone();
            for chunk in wrap_text(&desc_str, max_desc_width) {
                lines.push(Line::from(vec![
                    Span::styled("     ", Style::default()),
                    Span::styled(chunk, desc_style),
                ]));
            }
        }
    }

    // ── "Other" option ──
    let is_other_focused = selected_choice == other_idx;
    let pointer = if is_other_focused {
        Span::styled(
            "› ",
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled("  ", Style::default())
    };
    let other_style = if is_other_focused {
        Style::default()
            .fg(theme.foreground)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.dim)
    };

    lines.push(Line::from(""));
    let other_display = if other_input_owned.is_empty() {
        "(type to input)".to_string()
    } else {
        other_input_owned.clone()
    };
    lines.push(Line::from(vec![
        pointer,
        Span::styled(format!("{}. Other: ", other_idx + 1), other_style),
        Span::styled(
            other_display,
            if other_input_owned.is_empty() {
                Style::default().fg(palette.faint)
            } else {
                Style::default().fg(theme.foreground)
            },
        ),
    ]));

    // ── Help ──
    lines.push(Line::from(""));
    let help = if multi_select_flag {
        crate::core::i18n::t1("ui.confirm.help_multiselect")
    } else {
        crate::core::i18n::t1("ui.confirm.help_single")
    };
    lines.push(Line::from(Span::styled(
        format!("  {}", help),
        Style::default().fg(palette.faint),
    )));

    lines
}

fn build_question_review_card(
    questions: &[crate::types::AskUserQuestionItem],
    answers: &[crate::types::AskUserAnswer],
    wrap_width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let palette = ConfirmPalette::of(theme);
    let mut lines = vec![Line::from(vec![
        Span::styled(
            "✓ ",
            Style::default()
                .fg(palette.success)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "{} · {}/{}",
                i18n::t1("ui.question.review"),
                answers.len(),
                questions.len()
            ),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ),
    ])];
    lines.push(Line::from(Span::styled(
        "─".repeat(wrap_width.saturating_sub(2)),
        Style::default().fg(palette.faint),
    )));
    for question in questions {
        let answer = answers
            .iter()
            .find(|answer| answer.question == question.question);
        let mut values = answer.map(|a| a.selected.clone()).unwrap_or_default();
        if let Some(text) = answer.and_then(|a| a.text_input.as_deref()) {
            if !text.trim().is_empty() {
                values.push(text.to_string());
            }
        }
        let value = if values.is_empty() {
            i18n::t1("ui.question.unanswered")
        } else {
            values.join(", ")
        };
        for chunk in wrap_text(
            &format!(
                "{}: {}",
                question.header.as_deref().unwrap_or(&question.question),
                value
            ),
            wrap_width.saturating_sub(4),
        ) {
            lines.push(Line::from(vec![
                Span::styled("  ", Style::default()),
                Span::styled(chunk, Style::default().fg(theme.foreground)),
            ]));
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        format!("  {}", i18n::t1("ui.question.review_hint")),
        Style::default().fg(palette.faint),
    )));
    lines
}

/// Wrap text to a max character width, breaking at word boundaries when possible.
/// 多问题调用的进度后缀：只有一个问题时省略，多个时显示当前进度（` · 2/4`）。
fn progress_suffix(total: usize, index: usize) -> String {
    if total <= 1 {
        String::new()
    } else {
        format!(" · {}/{}", index + 1, total)
    }
}

fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 {
        return vec![text.to_string()];
    }
    let mut result = Vec::new();
    for paragraph in text.split('\n') {
        if paragraph.is_empty() {
            result.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in paragraph.split(' ') {
            if current.is_empty() {
                current = word.to_string();
            } else if current.len() + 1 + word.len() > max_width {
                result.push(current);
                current = word.to_string();
            } else {
                current.push(' ');
                current.push_str(word);
            }
        }
        if !current.is_empty() {
            result.push(current);
        }
    }
    result
}

fn format_display_path(path: &str) -> String {
    if path.is_empty() {
        return "(unknown)".to_string();
    }
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let home = dirs::home_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    if !cwd.is_empty() && path.starts_with(&cwd) {
        let rel = &path[cwd.len()..];
        return rel.strip_prefix('/').unwrap_or(rel).to_string();
    }
    if !home.is_empty() && path.starts_with(&home) {
        return format!("~{}", &path[home.len()..]);
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ConfirmationDetails, ConfirmationType, RiskLevel, ToolConfirmation};

    fn conf(operation_type: ConfirmationType, details: ConfirmationDetails) -> ToolConfirmation {
        ToolConfirmation {
            tool_name: "T".to_string(),
            operation_type,
            details,
            is_dangerous: false,
            outcome: None,
            outcome_state: Default::default(),
            reason: None,
            presentation: Default::default(),
        }
    }

    /// 放行不占行：授权范围是用户刚选的，不必再复述一遍。
    #[test]
    fn approval_receipts_are_hidden() {
        use crate::types::ConfirmationOutcomeState as S;

        let mut confirmation = conf(
            ConfirmationType::Generic,
            ConfirmationDetails::Generic {
                title: "Permission required: MultiEdit".into(),
                prompt: "Update src/main.rs".into(),
            },
        );
        confirmation.tool_name = "MultiEdit".into();
        let theme = test_theme();
        let render = |confirmation: &ToolConfirmation| {
            build_confirmation_card_block(confirmation, 80, 1, false, false, false, "", &theme)
        };
        // 裁决前照常是一张完整的卡。
        assert!(!render(&confirmation).is_empty());
        for (outcome, state) in [
            (i18n::t1("ui.confirm.outcome.once"), S::AllowedOnce),
            (i18n::t1("ui.confirm.outcome.session"), S::AllowedSession),
            (i18n::t1("ui.confirm.outcome.always"), S::AllowedAlways),
            (i18n::t1("ui.confirm.outcome.persisted"), S::Persisted),
        ] {
            confirmation.outcome = Some(outcome.clone());
            confirmation.outcome_state = state;
            assert!(render(&confirmation).is_empty(), "{outcome}");
        }
    }

    /// 回执可以隐藏，但不能吞掉用户还不知道的信息：拒绝、取消、排队、
    /// 保存失败、提交中，以及任何带反馈的结果。
    #[test]
    fn meaningful_outcomes_survive_the_hidden_receipt() {
        use crate::types::ConfirmationOutcomeState as S;

        let mut confirmation = conf(
            ConfirmationType::Generic,
            ConfirmationDetails::Generic {
                title: "Edit".into(),
                prompt: "Update src/main.rs".into(),
            },
        );
        let theme = test_theme();
        let render = |confirmation: &ToolConfirmation| {
            build_confirmation_card_block(confirmation, 80, 1, false, false, false, "", &theme)
        };
        for (outcome, state) in [
            (i18n::t1("ui.confirm.outcome.persisting"), S::Persisting),
            (
                i18n::t1("ui.confirm.outcome.persist_failed")
                    .replace("{error}", "disk is read-only"),
                S::PersistFailed,
            ),
            ("Rejected".to_string(), S::Rejected),
            ("Rejected: user feedback".to_string(), S::Rejected),
            ("Cancelled".to_string(), S::Cancelled),
            (
                format!("{} · user feedback", i18n::t1("ui.confirm.outcome.once")),
                S::AllowedOnce,
            ),
            (
                format!("{} · user feedback", i18n::t1("ui.confirm.outcome.session")),
                S::AllowedSession,
            ),
        ] {
            confirmation.outcome = Some(outcome.clone());
            confirmation.outcome_state = state;
            let lines = render(&confirmation);
            assert_eq!(lines.len(), 1, "{outcome}");
            let text = crate::ui::utils::text::line_plain_text(&lines[0]);
            assert!(text.contains(&outcome), "{text}");
        }
    }

    /// 放行回执整行不显示，自然不会再复述待审批标题；保存失败与拒绝
    /// 的原因必须保留，且不带绿色勾号（勾号会被读成"执行成功"）。
    #[test]
    fn skill_permission_receipt_does_not_repeat_pending_title() {
        use crate::types::ConfirmationOutcomeState as S;

        let _state = crate::ui::state::ChatState::test_fixture();
        let mut confirmation = conf(
            ConfirmationType::Generic,
            ConfirmationDetails::Generic {
                title: "Permission required: Skill".into(),
                prompt: "Load ui-ux-pro-max".into(),
            },
        );
        confirmation.tool_name = "Skill".into();
        let render = |confirmation: &ToolConfirmation| {
            build_confirmation_card_block(
                confirmation,
                80,
                1,
                false,
                false,
                false,
                "",
                &test_theme(),
            )
        };
        for (outcome, state) in [
            (i18n::t1("ui.confirm.outcome.persisted"), S::Persisted),
            (i18n::t1("ui.confirm.outcome.session"), S::AllowedSession),
        ] {
            confirmation.outcome = Some(outcome.clone());
            confirmation.outcome_state = state;
            assert!(render(&confirmation).is_empty(), "{outcome}");
        }
        confirmation.outcome =
            Some(i18n::t1("ui.confirm.outcome.persist_failed").replace("{error}", "read-only"));
        confirmation.outcome_state = S::PersistFailed;
        let text = crate::ui::utils::text::line_plain_text(&render(&confirmation)[0]);
        assert!(text.contains("read-only"), "{text}");
        assert!(!text.contains("Permission required"), "{text}");

        // 拒绝：保留原因与用户反馈。拒绝时标题不去重 —— 它说明拒的是哪一张卡。
        confirmation.outcome = Some("Rejected: user feedback".into());
        confirmation.outcome_state = S::Rejected;
        let text = crate::ui::utils::text::line_plain_text(&render(&confirmation)[0]);
        assert!(text.contains("user feedback"), "{text}");
        assert!(text.contains("Permission required: Skill"), "{text}");
    }

    /// MCP 授权回执同样不占行，更不会把待审批标题拼在结果后面。
    #[test]
    fn mcp_permission_receipt_does_not_repeat_pending_title() {
        use crate::types::ConfirmationOutcomeState as S;

        let mut confirmation = conf(
            ConfirmationType::Generic,
            ConfirmationDetails::Generic {
                title: "Permission required: mcp__magpie__anysearch__search".into(),
                prompt: "Search the web".into(),
            },
        );
        confirmation.tool_name = "mcp__magpie__anysearch__search".into();

        for (outcome, state) in [
            (i18n::t1("ui.confirm.outcome.persisted"), S::Persisted),
            (i18n::t1("ui.confirm.outcome.session"), S::AllowedSession),
        ] {
            confirmation.outcome = Some(outcome.clone());
            confirmation.outcome_state = state;
            let lines = build_confirmation_card_block(
                &confirmation,
                100,
                1,
                false,
                false,
                false,
                "",
                &test_theme(),
            );
            assert!(lines.is_empty(), "{outcome}");
        }

        // 保存失败仍要说出来：用户以为自己选了"永久允许"，实际没存上。
        confirmation.outcome =
            Some(i18n::t1("ui.confirm.outcome.persist_failed").replace("{error}", "disk full"));
        confirmation.outcome_state = S::PersistFailed;
        let lines = build_confirmation_card_block(
            &confirmation,
            100,
            1,
            false,
            false,
            false,
            "",
            &test_theme(),
        );
        let text = crate::ui::utils::text::line_plain_text(&lines[0]);
        assert!(text.contains("disk full"), "{text}");
        assert!(!text.contains("Permission required"), "{text}");
    }

    /// Bash 卡片的风险来自 `estimate_bash_risk`，这里锚定两端：
    /// `rm -rf /` 必须是 Critical，纯读命令不能被报成高风险。
    #[test]
    fn bash_risk_spans_critical_to_safe() {
        use crate::agent::policies::tool_gate::estimate_bash_risk;
        assert_eq!(estimate_bash_risk("rm -rf /"), RiskLevel::Critical);
        assert_eq!(estimate_bash_risk("rm -fr /tmp/x"), RiskLevel::Critical);
        assert_eq!(estimate_bash_risk("pwd"), RiskLevel::Low);
        assert_eq!(estimate_bash_risk("whoami"), RiskLevel::Low);
    }

    /// 非 Shell 卡片的分级：写到系统路径比写到项目里高一级。
    #[test]
    fn details_risk_escalates_on_system_paths() {
        let del_project = conf(
            ConfirmationType::DeleteFile,
            ConfirmationDetails::DeleteFile {
                file_path: "src/main.rs".to_string(),
            },
        );
        assert_eq!(estimate_details_risk(&del_project), RiskLevel::High);

        let del_system = conf(
            ConfirmationType::DeleteFile,
            ConfirmationDetails::DeleteFile {
                file_path: "/etc/passwd".to_string(),
            },
        );
        assert_eq!(estimate_details_risk(&del_system), RiskLevel::Critical);

        let edit_project = conf(
            ConfirmationType::EditFile,
            ConfirmationDetails::EditFile {
                file_path: "src/main.rs".to_string(),
                diff: String::new(),
                old_lines: 1,
                new_lines: 2,
            },
        );
        assert_eq!(estimate_details_risk(&edit_project), RiskLevel::Low);

        let edit_system = conf(
            ConfirmationType::EditFile,
            ConfirmationDetails::EditFile {
                file_path: "/etc/hosts".to_string(),
                diff: String::new(),
                old_lines: 1,
                new_lines: 2,
            },
        );
        assert_eq!(estimate_details_risk(&edit_system), RiskLevel::High);

        let net = conf(
            ConfirmationType::NetworkRequest,
            ConfirmationDetails::NetworkRequest {
                url: "https://example.com".to_string(),
                method: "GET".to_string(),
            },
        );
        assert_eq!(estimate_details_risk(&net), RiskLevel::Medium);
    }

    /// 卡片上只能出现一条 Risk 行：Shell 由 details 分支打印，其余类型由新增分支打印。
    #[test]
    fn card_renders_exactly_one_risk_line() {
        let count_risk = |c: &ToolConfirmation| {
            build_confirmation_card_block(c, 60, 0, false, false, false, "", &test_theme())
                .iter()
                .filter(|l| {
                    let text: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
                    text.contains("Risk:") || text.contains("风险:")
                })
                .count()
        };

        let shell = conf(
            ConfirmationType::ShellCommand,
            ConfirmationDetails::ShellCommand {
                command: "rm -rf /tmp/x".to_string(),
                working_dir: ".".to_string(),
                estimated_risk: RiskLevel::Critical,
                diff_preview: None,
            },
        );
        assert_eq!(count_risk(&shell), 1);

        let edit = conf(
            ConfirmationType::EditFile,
            ConfirmationDetails::EditFile {
                file_path: "/etc/hosts".to_string(),
                diff: String::new(),
                old_lines: 1,
                new_lines: 2,
            },
        );
        assert_eq!(count_risk(&edit), 1);
    }

    #[test]
    fn feedback_row_shows_draft_and_tab_hint() {
        let confirmation = conf(
            ConfirmationType::Generic,
            ConfirmationDetails::Generic {
                title: "Confirm operation".to_string(),
                prompt: "Continue?".to_string(),
            },
        );
        let lines = build_confirmation_card_block(
            &confirmation,
            80,
            1,
            false,
            false,
            true,
            "Use the safe path",
            &test_theme(),
        );
        let rendered: String = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect();

        assert!(rendered.contains("Feedback (Tab to return): Use the safe path"));
        assert!(rendered.contains("Ctrl+E"));
    }

    /// 反馈行不再常驻：没进反馈模式、也没有草稿时不渲染。
    #[test]
    fn feedback_row_is_hidden_until_needed() {
        let confirmation = conf(
            ConfirmationType::ShellCommand,
            ConfirmationDetails::ShellCommand {
                command: "ls".to_string(),
                working_dir: ".".to_string(),
                estimated_risk: RiskLevel::Low,
                diff_preview: None,
            },
        );
        let rendered: String = build_confirmation_card_block(
            &confirmation,
            80,
            1,
            false,
            false,
            false,
            "",
            &test_theme(),
        )
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect();

        assert!(
            !rendered.contains("Feedback"),
            "空闲态不该出现 Feedback 行：{rendered}"
        );
    }

    /// 多行授权正文必须在审批前完整可见，窄终端仍有四个可选动作。
    #[test]
    fn generic_card_wraps_full_message_and_keeps_choices() {
        let confirmation = conf(
            ConfirmationType::Generic,
            ConfirmationDetails::Generic {
                title: "Permission required: SendMessage".to_string(),
                prompt: "To: worker-1\nSummary: Hand off audit\nMessage:\n请检查这个很长的用户界面文字并报告结果".to_string(),
            },
        );
        let lines = build_confirmation_card_block(
            &confirmation,
            20,
            1,
            false,
            false,
            false,
            "",
            &test_theme(),
        );
        let rendered = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(rendered.contains("To: worker-1"), "{rendered}");
        assert!(rendered.contains("Summary: Hand off"), "{rendered}");
        let without_layout_spacing: String =
            rendered.chars().filter(|ch| !ch.is_whitespace()).collect();
        assert!(
            without_layout_spacing.contains("请检查这个很长的用户界面文字并报告结果"),
            "{rendered}"
        );
        for choice in ["1. ", "2. ", "3. ", "4. "] {
            assert!(rendered.contains(choice), "{choice} missing: {rendered}");
        }
        for line in lines.iter().filter(|line| {
            line.spans.iter().any(|span| {
                let text = span.content.as_ref();
                text.contains("To:")
                    || text.contains("Summary:")
                    || text.contains("Message:")
                    || text.contains("报告结果")
            })
        }) {
            assert!(line.width() <= 20, "overlong detail line: {line:?}");
        }
    }

    /// 「这次为什么要问」要上卡 —— ask 规则 / 兜底询问的区分靠它。
    #[test]
    fn reason_line_renders_when_present() {
        let mut confirmation = conf(
            ConfirmationType::ShellCommand,
            ConfirmationDetails::ShellCommand {
                command: "cargo publish".to_string(),
                working_dir: ".".to_string(),
                estimated_risk: RiskLevel::Medium,
                diff_preview: None,
            },
        );
        let without = build_confirmation_card_block(
            &confirmation,
            80,
            1,
            false,
            false,
            false,
            "",
            &test_theme(),
        )
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect::<String>();
        assert!(
            !without.contains("ask rule"),
            "reason 为 None 时不得出现原因行：{without}"
        );

        confirmation.reason =
            Some("Your permission settings say `ask` for this tool — asked every time".to_string());
        let with = build_confirmation_card_block(
            &confirmation,
            80,
            1,
            false,
            false,
            false,
            "",
            &test_theme(),
        )
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect::<String>();
        assert!(
            with.contains("ask` for this tool") || with.contains("ask\" for this tool"),
            "reason 出现时必须渲染出原文：{with}"
        );
    }

    /// 高风险与严重风险必须保留清晰文字和告警颜色，不能依赖形状符号。
    #[test]
    fn dangerous_shell_risks_remain_visible_without_symbols() {
        let theme = test_theme();
        for risk in [RiskLevel::High, RiskLevel::Critical] {
            let confirmation = conf(
                ConfirmationType::ShellCommand,
                ConfirmationDetails::ShellCommand {
                    command: "review-target".into(),
                    working_dir: ".".into(),
                    estimated_risk: risk.clone(),
                    diff_preview: None,
                },
            );
            let lines = build_confirmation_card_block(
                &confirmation,
                44,
                1,
                false,
                false,
                false,
                "",
                &theme,
            );
            let label = format!("{}{}", i18n::t1("ui.confirm.label.risk"), risk_label(&risk));
            let risk_line = lines
                .iter()
                .find(|line| crate::ui::utils::text::line_plain_text(line) == label)
                .expect("risk warning remains visible");
            assert_eq!(risk_line.spans[0].style.fg, Some(theme.error));
            assert!(!label.contains(['○', '△', '▲']));
        }
    }

    /// diff 预览只留改动本身：行号区间与文件头是给 patch 工具看的，
    /// 不该出现在给人做审批决定的卡片上；带章节名的 hunk 头要保留。
    #[test]
    fn diff_preview_hides_patch_metadata_but_keeps_section_names() {
        let theme = test_theme();
        let diff =
            "--- src/main.rs\n+++ src/main.rs\n@@ -961,11 +961,36 @@\n context\n-old\n+new\n";
        let lines = render_edit_diff_preview(diff, 80, &theme);
        let text = lines
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("@@ -961,11 +961,36 @@"), "{text}");
        assert!(!text.contains("--- src/main.rs"), "{text}");
        assert!(!text.contains("+++ src/main.rs"), "{text}");
        assert!(text.contains("-old"), "{text}");
        assert!(text.contains("+new"), "{text}");

        let with_section =
            render_edit_diff_preview("@@ -1,3 +1,3 @@ fn main()\n-old\n+new\n", 80, &theme);
        let section_text = with_section
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(section_text.contains("@@ fn main() @@"), "{section_text}");
    }

    #[test]
    fn renders_question_review_and_installation_details() {
        use crate::types::{
            AskUserAnswer, AskUserQuestionItem, AskUserQuestionOption, ConfirmationDetails,
            QuestionInstallation,
        };

        let confirmation = conf(
            ConfirmationType::AskUserQuestion,
            ConfirmationDetails::AskUserQuestion {
                questions: vec![AskUserQuestionItem {
                    question: "Install the formatter?".into(),
                    header: Some("Formatter".into()),
                    options: vec![
                        AskUserQuestionOption {
                            label: "Install".into(),
                            description: "Enable formatting support".into(),
                            preview: Some("cargo fmt --all".into()),
                        },
                        AskUserQuestionOption {
                            label: "Skip".into(),
                            description: "Continue without it".into(),
                            preview: None,
                        },
                    ],
                    multi_select: false,
                    installation: Some(QuestionInstallation {
                        packages: vec!["rustfmt".into()],
                        reason: "Format Rust files".into(),
                        command: "rustup component add rustfmt".into(),
                        scope: "Current toolchain".into(),
                        install_option: "Install".into(),
                        skip_option: "Skip".into(),
                    }),
                }],
            },
        );
        let answers = vec![AskUserAnswer {
            question: "Install the formatter?".into(),
            selected: vec!["Install".into()],
            text_input: None,
        }];
        let theme = test_theme();
        let question_lines =
            build_ask_user_question_card(&confirmation, 60, 0, &[], "", 0, &[], &theme);
        let question_text = question_lines
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            question_text.contains("Installation details"),
            "{question_text}"
        );
        assert!(
            question_text.contains("rustup component add rustfmt"),
            "{question_text}"
        );
        assert!(question_text.contains("cargo fmt --all"), "{question_text}");

        let review_lines =
            build_ask_user_question_card(&confirmation, 60, 0, &[], "", 1, &answers, &theme);
        let review_text = review_lines
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(review_text.contains("Review answers"), "{review_text}");
        assert!(review_text.contains("Install"), "{review_text}");
    }

    /// 一次性确认（敏感文件门闸命中）：只有「允许一次 / 拒绝」两个选项，
    /// 不显示「本会话允许」「总是允许」，并说明原因。
    #[test]
    fn one_shot_confirmation_renders_only_once_and_deny_options() {
        let mut confirmation = conf(
            ConfirmationType::ShellCommand,
            ConfirmationDetails::ShellCommand {
                command: "cat .env".to_string(),
                working_dir: ".".to_string(),
                estimated_risk: RiskLevel::Medium,
                diff_preview: None,
            },
        );
        confirmation.presentation.one_shot_only = true;
        let theme = test_theme();
        let lines =
            build_confirmation_card_block(&confirmation, 80, 1, false, false, false, "", &theme);
        let rendered = lines
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            rendered.contains(&format!("1. {}", i18n::t1("ui.confirm.option.once"))),
            "{rendered}"
        );
        assert!(
            rendered.contains(&format!("2. {}", i18n::t1("ui.confirm.option.deny"))),
            "{rendered}"
        );
        assert!(
            !rendered.contains("3. "),
            "一次性确认不应有第 3 项：{rendered}"
        );
        assert!(
            !rendered.contains("4. "),
            "一次性确认不应有第 4 项：{rendered}"
        );
        assert!(
            !rendered.contains(&i18n::t1("ui.confirm.option.session")),
            "一次性确认不应出现「本会话允许」：{rendered}"
        );
        assert!(
            !rendered.contains(&i18n::t1("ui.confirm.option.always")),
            "一次性确认不应出现「总是允许」：{rendered}"
        );
        let notice = i18n::t1("ui.confirm.one_shot.notice");
        let compact: String = rendered.chars().filter(|ch| !ch.is_whitespace()).collect();
        let notice_compact: String = notice.chars().filter(|ch| !ch.is_whitespace()).collect();
        assert!(
            compact.contains(&notice_compact),
            "必须说明只能本次允许的原因：{rendered}"
        );
        // 2 号选项是「拒绝」，不能是「本会话允许」。
        let deny_line = lines
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .find(|line| line.contains("2. "))
            .expect("second option line");
        assert!(deny_line.contains(&i18n::t1("ui.confirm.option.deny")));
        assert!(!deny_line.contains(&i18n::t1("ui.confirm.option.session")));
    }

    /// 非一次性确认仍保持四个选项和原有行为。
    #[test]
    fn normal_confirmation_keeps_four_options() {
        let confirmation = conf(
            ConfirmationType::ShellCommand,
            ConfirmationDetails::ShellCommand {
                command: "cargo build".to_string(),
                working_dir: ".".to_string(),
                estimated_risk: RiskLevel::Low,
                diff_preview: None,
            },
        );
        let lines = build_confirmation_card_block(
            &confirmation,
            80,
            1,
            false,
            false,
            false,
            "",
            &test_theme(),
        );
        let rendered = lines
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        for choice in ["1. ", "2. ", "3. ", "4. "] {
            assert!(rendered.contains(choice), "{choice} missing: {rendered}");
        }
        assert!(rendered.contains(&i18n::t1("ui.confirm.option.session")));
        assert!(rendered.contains(&i18n::t1("ui.confirm.option.always")));
        let notice = i18n::t1("ui.confirm.one_shot.notice");
        assert!(!rendered.contains(notice.trim()));
    }

    /// 普通确认固定四项；「本会话允许 / 总是允许」不可用时该项禁用并显示原因，
    /// 「总是允许」可用时显示将要保存的窄规则。
    #[test]
    fn disabled_grant_options_show_reason_and_narrow_rule() {
        let mut confirmation = conf(
            ConfirmationType::ShellCommand,
            ConfirmationDetails::ShellCommand {
                command: "cat $FILE".to_string(),
                working_dir: ".".to_string(),
                estimated_risk: RiskLevel::High,
                diff_preview: None,
            },
        );
        confirmation.presentation.session_unavailable =
            Some("cannot be saved for this command".into());
        confirmation.presentation.always_unavailable =
            Some("cannot be saved for this command".into());
        let theme = test_theme();
        let render = |confirmation: &ToolConfirmation| {
            build_confirmation_card_block(confirmation, 80, 1, false, false, false, "", &theme)
                .iter()
                .map(crate::ui::utils::text::line_plain_text)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let rendered = render(&confirmation);
        for choice in ["1. ", "2. ", "3. ", "4. "] {
            assert!(rendered.contains(choice), "{choice} missing: {rendered}");
        }
        assert!(
            rendered.contains("cannot be saved for this command"),
            "disabled reason must be shown: {rendered}"
        );
        assert!(rendered.contains(&i18n::t1("ui.confirm.option.session")));
        assert!(rendered.contains(&i18n::t1("ui.confirm.option.always")));
        assert!(!rendered.contains("↳"), "{rendered}");

        // 可保存时：四项可用，并展示将要保存的窄规则。
        confirmation.presentation.session_unavailable = None;
        confirmation.presentation.always_unavailable = None;
        confirmation.presentation.always_rule = Some("Bash(exact: cat $(echo x))".into());
        let rendered = render(&confirmation);
        assert!(
            rendered.contains("↳ Bash(exact: cat $(echo x))"),
            "always rule must be shown: {rendered}"
        );
        assert!(
            !rendered.contains("cannot be saved for this command"),
            "{rendered}"
        );
    }

    /// 测试用主题 —— `ThemeManager::new()` 是纯构造（13 套硬编码预设），无需固定。
    fn test_theme() -> crate::ui::themes::Theme {
        crate::core::i18n::reset_for_tests();
        crate::ui::themes::ThemeManager::new().current().clone()
    }
}

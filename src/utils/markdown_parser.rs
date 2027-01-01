mod safe_boundary;
mod table;

use crate::ui::themes::ThemeManager;
use crate::ui::utils::render::{
    char_display_width, display_width, line_spans_display_width, MAX_WRAP_SOURCE_CHARS,
};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use safe_boundary::last_paragraph_boundary;
pub use safe_boundary::split_markdown_at_safe_boundary;
use table::render_table;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, PartialEq)]
pub enum Alignment {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone)]
pub enum ContentBlock {
    Text(String),
    Thinking(String),
}

/// 被识别为"思考过程"的标签对。顺序无关 —— 提取始终按文档顺序进行。
const THINKING_TAGS: &[(&str, &str)] = &[
    ("<thinking>", "</thinking>"),
    ("<think>", "</think>"),
    ("<思考>", "</思考>"),
    ("<thought>", "</thought>"),
    ("<plan>", "</plan>"),
    ("<thinking_process>", "</thinking_process>"),
];

/// Parse Markdown content into structured blocks.
/// When `extract_thinking` is true, `<thinking>` blocks are extracted and
/// rendered with dimmed styling. For non-thinking models this should be false
/// so that `<thinking>` tags in the output are treated as plain text.
pub fn parse_markdown_content_ext(content: &str, extract_thinking: bool) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();

    if extract_thinking {
        // 按**文档顺序**逐个取最靠前的开标签。
        //
        // 旧实现以标签种类为外层循环（先抽干所有 `<thinking>`，再处理
        // `<think>`…），混用两种标签时会把夹在中间的 `<think>…</think>`
        // 连标签一起当正文输出，并且正文块的先后顺序被打乱。
        let mut rest = content;
        while let Some((start, open, close)) = THINKING_TAGS
            .iter()
            .filter_map(|&(open, close)| rest.find(open).map(|i| (i, open, close)))
            .min_by_key(|&(i, _, _)| i)
        {
            let before = rest[..start].trim();
            if !before.is_empty() {
                blocks.push(ContentBlock::Text(before.to_string()));
            }
            let body_start = start + open.len();
            match rest[body_start..].find(close) {
                Some(end_rel) => {
                    let inner = &rest[body_start..body_start + end_rel];
                    if !inner.trim().is_empty() {
                        blocks.push(ContentBlock::Thinking(inner.to_string()));
                    }
                    rest = &rest[body_start + end_rel + close.len()..];
                }
                None => {
                    // 闭标签还没到（流式输出中）：剩余内容整体作为思考块，
                    // 而不是把裸的 `<think>` 标签打到界面上
                    let inner = &rest[body_start..];
                    if !inner.trim().is_empty() {
                        blocks.push(ContentBlock::Thinking(inner.to_string()));
                    }
                    rest = "";
                    break;
                }
            }
        }

        // Add remaining text
        if !rest.trim().is_empty() {
            blocks.push(ContentBlock::Text(rest.to_string()));
        }
    } else {
        // Strip all thinking tags (语义与流式路径共用 strip_thinking_tags_inline，
        // 保证完成态与流式态对标签的处理一字不差)
        let remaining = strip_thinking_tags_inline(content);

        if !remaining.trim().is_empty() {
            blocks.push(ContentBlock::Text(remaining));
        }
    }

    if blocks.is_empty() {
        blocks.push(ContentBlock::Text(String::new()));
    }

    blocks
}

/// Backward-compatible wrapper: always extracts `<thinking>` blocks.
pub fn parse_markdown_content(content: &str) -> Vec<ContentBlock> {
    parse_markdown_content_ext(content, true)
}

/// 把内容里的 `<thinking>` / `༿` 标签剥成纯正文。
///
/// 流式与完成两条渲染路径必须对思考标签同一态度：旧实现只在完成路径剥标签，
/// 流式把 `<thinking>` 当正文逐字打出来，闭合瞬间整行消失、文档高度跳 1 行。
///
/// 这是 `parse_markdown_content_ext` 的 `extract_thinking = false` 路径的抽取，
/// 语义与其逐字一致：剥掉所有成对标签；如果剥完什么都不剩而原文非空
/// （模型把整个回复包在 `༿` 里），从标签内部提取正文。
pub(crate) fn strip_thinking_tags_inline(content: &str) -> String {
    let mut remaining = content.to_string();
    for (open, close) in THINKING_TAGS {
        remaining = remaining.replace(open, "").replace(close, "");
    }

    if remaining.trim().is_empty() && !content.trim().is_empty() {
        for (open, close) in THINKING_TAGS {
            if let Some(start) = content.find(open) {
                let content_start = start + open.len();
                if let Some(end) = content[content_start..].find(close) {
                    let inner = &content[content_start..content_start + end];
                    if !inner.trim().is_empty() {
                        remaining = inner.to_string();
                        break;
                    }
                }
            }
        }
    }
    remaining
}

/// 内容里是否出现任意一种思考标签（含未闭合的开标签）。
///
/// 完成态会剥掉所有 `THINKING_TAGS`，流式路径也必须认全，否则 `<think>`
/// 等变体会先原样显示在屏幕上，流结束的瞬间才消失。
fn contains_thinking_tag(content: &str) -> bool {
    THINKING_TAGS
        .iter()
        .any(|(open, close)| content.contains(open) || content.contains(close))
}

/// Render a single thinking block with dimmed styling and vertical bar prefix.
fn render_thinking_lines(text: &str, wrap_width: Option<usize>) -> Vec<Line<'static>> {
    let theme = ThemeManager::current_theme();
    let mut lines = Vec::new();

    lines.push(Line::from(vec![Span::styled(
        "Thinking Process:",
        Style::default()
            .fg(theme.subtle)
            .add_modifier(ratatui::style::Modifier::BOLD),
    )]));

    let process_lines = |text: &str| {
        if let Some(width) = wrap_width {
            let effective_width = width.saturating_sub(2);
            let mut out_lines = Vec::new();
            for line in text.lines() {
                let wrapped = crate::ui::utils::render::wrap_text_to_width(line, effective_width);
                for w in wrapped {
                    out_lines.push(w.to_string());
                }
            }
            out_lines
        } else {
            text.lines().map(|s| s.to_string()).collect()
        }
    };

    for line in process_lines(text) {
        if line.trim().is_empty() {
            lines.push(Line::from(""));
        } else {
            lines.push(Line::from(vec![
                Span::styled("│ ", Style::default().fg(theme.subtle)),
                Span::styled(
                    line,
                    Style::default()
                        .fg(theme.subtle)
                        .add_modifier(ratatui::style::Modifier::ITALIC),
                ),
            ]));
        }
    }
    lines.push(Line::from(""));
    lines
}

/// Syntax-highlight a code line using syntect (100+ languages, TextMate grammars).
/// Falls back to plain text for unknown languages.
pub fn highlight_code_line(line: &str, language: &str) -> Line<'static> {
    crate::utils::syntax_highlight::highlight_line(line, language)
}

/// 代码块围栏（上下边框）的总显示宽度，从第 0 列算起。
///
/// 贴着正文最宽的一行，但至少要放得下语言标签加一根 dash，且不超过可用宽度。
/// 旧实现写死 `40.min(wrap_width)`：正文按 `wrap_width - 2` 折行，宽终端里
/// 一行 CJK 正文轻松超过 40 列，于是围栏只框住左边一小截，正文从框子右侧
/// 溢出去 —— 看起来像框画歪了（见 code_fence_hugs_widest_content_line）。
fn code_fence_width(content_w: usize, language: &str, wrap_width: Option<usize>) -> usize {
    let corner_w = display_width("  ┌");
    // 语言标签比正文宽时也必须放得下：上边框要在 `  ┌ ` 后完整写出标签，
    // 再留至少一根 dash。旧实现只看正文宽度，导致 `typescript` 被压成空的
    // `  ┌─`（见 labeled_code_fence_keeps_label_and_one_dash）。
    let label_w = display_width(language);
    let min_for_label = if label_w == 0 {
        corner_w + 1
    } else {
        corner_w + 2 + label_w + 1
    };
    let want = content_w.max(min_for_label);
    match wrap_width {
        Some(w) => want.min(w),
        None => want,
    }
}

/// 上边框的引导部分：`(显示宽度, 文本)`。默认 `  ┌ rust `；窄终端下按
/// `total` 截断语言标签，连 `  ┌` 都放不下时整段留空，避免右边界截断。
fn code_fence_head(language: &str, total: usize) -> (usize, String) {
    const CORNER: &str = "  ┌";
    let corner_w = display_width(CORNER);
    if total < corner_w {
        return (0, String::new());
    }
    if language.is_empty() {
        return (corner_w, CORNER.to_string());
    }
    // `CORNER + 空格 + 语言 + 空格` 至少占 corner_w + 2 列；再留 1 列 dash。
    let budget = total.saturating_sub(corner_w + 3);
    if budget == 0 {
        return (corner_w, CORNER.to_string());
    }
    let label = truncate_to_width(language, budget);
    if label.is_empty() {
        return (corner_w, CORNER.to_string());
    }
    (
        corner_w + 2 + display_width(&label),
        format!("{CORNER} {label} "),
    )
}

/// 代码块上边框：`  ┌ rust ─────` / `  ┌────────`。
///
/// `total` 是含 dash 的总宽，与 [`code_fence_bottom`] 取同一个值，两条边右端对齐。
/// 无语言标签时 dash 紧接 `┌`（旧实现写成 `"  ┌ "` + dash，顶边比底边晚一列起笔，
/// 左上角凭空多出一个缺口）。
fn code_fence_top(language: &str, total: usize) -> Line<'static> {
    let theme = ThemeManager::current_theme();
    let border = Style::default().fg(theme.border);
    let (head_w, head) = code_fence_head(language, total);
    let head_style = if language.is_empty() || head_w == display_width("  ┌") {
        border
    } else {
        Style::default().fg(theme.info).add_modifier(Modifier::BOLD)
    };
    Line::from(vec![
        Span::styled(head, head_style),
        Span::styled("─".repeat(total.saturating_sub(head_w)), border),
    ])
}

/// 代码块下边框：`  └────────`，宽度与 [`code_fence_top`] 一致。
fn code_fence_bottom(total: usize) -> Line<'static> {
    let border = Style::default().fg(ThemeManager::current_theme().border);
    const HEAD: &str = "  └";
    if total < display_width(HEAD) {
        return Line::from("");
    }
    Line::from(vec![
        Span::styled(HEAD, border),
        Span::styled(
            "─".repeat(total.saturating_sub(display_width(HEAD))),
            border,
        ),
    ])
}

/// 单行源码的 OOM 护栏，与 `wrap_text_to_width` 同口径。
/// 代码块正文的一行 → 渲染行（可能因折行变成多行）。
///
/// 左侧统一缩进 2 列（GUTTER），与 `  ┌` / `  └` 边框对齐（此前正文顶到第 0 列，
/// 边框却从第 2 列开始，看起来像框歪了）。折行宽度相应减 2。
///
/// **折行续行必须重复源行的前导缩进。** 旧实现直接用 `wrap_text_to_width`，
/// 而它只在首行保留缩进、续行一律顶到最左边：
///
/// ```text
///   function f() {
///       const
///   averyveryverylongvariablename =
///   someCall(alpha, beta, gamma, delta);
///   }
/// ```
///
/// 一条被折断的语句在框里看着像三条语句 —— 代码块的缩进正是语义，丢掉它比
/// 折行本身更容易误导（见 code_block_wrap_keeps_indent）。
fn code_block_lines(
    line_str: &str,
    language: &str,
    wrap_width: Option<usize>,
) -> Vec<Line<'static>> {
    let theme = ThemeManager::current_theme();
    const GUTTER: &str = "  ";
    // 完成态、流式态与思考块共用同一个 tab 展开点，避免流结束时缩进跳变。
    let expanded = line_str.replace('\t', "    ");
    let line_str = expanded.as_str();
    /// 扣掉 GUTTER 与源行缩进后，正文区至少要有这么宽，才值得保留缩进对齐。
    const MIN_BODY_W: usize = 4;

    if line_str.trim().is_empty() {
        // 保留代码内部的空行；非空的 gutter 同时避免块间空行归一逻辑吞掉它们。
        return vec![Line::from(" ".repeat(wrap_width.unwrap_or(2).min(2)))];
    }

    // 单行源码的 OOM 护栏。超限不再静默截尾，而是在末尾追加可见提示。
    let total_chars = line_str.chars().count();
    let source: String = line_str.chars().take(MAX_WRAP_SOURCE_CHARS).collect();
    let indent_len = source.bytes().take_while(|&ch| ch == b' ').count();
    let indent = &source[..indent_len];
    let indent_w = display_width(indent);
    // 正文不含前导缩进：缩进只通过前缀保留，折行器不会再把它算一遍。
    let body = &source[indent_len..];

    let mut out: Vec<Line<'static>> = match wrap_width {
        // 极窄终端放不下 GUTTER：移除装饰缩进，但仍按完整字素折行。
        Some(w) if w < 4 => wrap_code_body("", &source, language, w),
        Some(max_w) => {
            let body_w = max_w.saturating_sub(GUTTER.len()).saturating_sub(indent_w);
            if indent_len == 0 || body_w >= MIN_BODY_W {
                // 首行与续行同宽：两者的前缀都是 GUTTER + 源行缩进
                let prefix = format!("{GUTTER}{indent}");
                let width = body_w.max(1);
                wrap_code_body(&prefix, body, language, width)
            } else {
                // 源行缩进深到正文区放不下：放弃缩进对齐，正文按整宽折行，
                // 保证内容完整可见。旧实现整行原样输出，超出右边界的部分会被裁掉。
                let width = max_w.saturating_sub(GUTTER.len()).max(1);
                wrap_code_body(GUTTER, body, language, width)
            }
        }
        None => vec![code_body_line(&format!("{GUTTER}{indent}"), body, language)],
    };

    if total_chars > MAX_WRAP_SOURCE_CHARS {
        out.push(Line::from(Span::styled(
            format!(
                "{GUTTER}… [本行过长，省略了后面 {} 字符]",
                total_chars - MAX_WRAP_SOURCE_CHARS
            ),
            Style::default().fg(theme.subtle),
        )));
    }
    out
}

/// 预格式化内容按 ratatui 字素簇折行，不丢弃断点空格，也不拆开组合字形。
/// 普通段落的按词折行会吞空格，不能用于源码和依赖列对齐的文字图。
fn wrap_code_body(prefix: &str, body: &str, language: &str, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let source = Span::raw(body);
    let mut lines = Vec::new();
    let mut piece = String::new();
    let mut used = 0;
    for grapheme in source.styled_graphemes(Style::default()) {
        // 单列视口放不下双宽字形时给出占位，避免写屏直接吞字。
        let symbol = if display_width(grapheme.symbol) > width {
            "…"
        } else {
            grapheme.symbol
        };
        let symbol_width = display_width(symbol);
        if used + symbol_width > width && !piece.is_empty() {
            lines.push(code_body_line(prefix, &piece, language));
            piece.clear();
            used = 0;
        }
        piece.push_str(symbol);
        used += symbol_width;
    }
    if !piece.is_empty() {
        lines.push(code_body_line(prefix, &piece, language));
    }
    lines
}

/// 代码块正文的一条折行：前缀（GUTTER + 源行缩进）原样保留，正文做语法高亮。
fn code_body_line(prefix: &str, text: &str, language: &str) -> Line<'static> {
    let highlighted = highlight_code_line(text, language);
    let mut spans: Vec<Span<'static>> = vec![Span::raw(prefix.to_string())];
    spans.extend(highlighted.spans.iter().cloned());
    Line::from(spans)
}

/// 思考块内的围栏代码段 → 完整渲染（顶框 + 高亮正文 + 底框）。
///
/// 思考内容整体走逐行紧凑排版，但模型在思考里贴的代码块需要真正渲染——语法
/// 高亮 + 围栏边框，与正文代码块同一视觉语言，而不是把围栏标记（比如 `bash`）
/// 原样亮出来或整段藏掉。
pub(crate) fn render_thinking_code_segment(
    code: &str,
    language: &str,
    wrap_width: Option<usize>,
) -> Vec<Line<'static>> {
    // 嵌入思考面板时，应用生成的代码背景继承整块背板；外部 ANSI 背景仍保留。
    let mut theme = (*ThemeManager::current_theme()).clone();
    theme.code_bg = ratatui::style::Color::Reset;
    let _theme_scope = ThemeManager::enter_theme(&theme);
    let mut body = Vec::new();
    let mut content_w = 0usize;
    for src_line in code.lines() {
        for l in code_block_lines(src_line, language, wrap_width) {
            content_w = content_w.max(line_spans_display_width(&l.spans));
            body.push(l);
        }
    }
    let total = code_fence_width(content_w, language, wrap_width);
    let mut out = vec![code_fence_top(language, total)];
    out.extend(body);
    out.push(code_fence_bottom(total));
    out
}

/// 把累积的内联 spans 按显示宽度折行，样式与空格原样保留。
///
/// 折行必须在"整行内联内容收齐之后"做，不能在每个 `Event::Text` 里各自折 ——
/// 一个带 `**bold**`/`` `code` ``/链接的段落会拆成多个 Text 事件，逐事件折行时
/// 每个片段单看都不超宽，拼到同一行后整行远超终端宽度（右侧被裁掉）。
///
/// `cont_prefix` 是续行前缀（列表悬挂缩进 / 引用竖线），首行不加。
fn wrap_spans_to_lines(
    spans: &[Span<'static>],
    wrap_width: Option<usize>,
    cont_prefix: &[Span<'static>],
) -> Vec<Line<'static>> {
    if spans.is_empty() {
        return Vec::new();
    }
    let Some(total) = wrap_width else {
        return vec![Line::from(spans.to_vec())];
    };
    // 展平成字符流（样式逐字符对齐），折行后再按样式合并回 span
    let mut chars: Vec<char> = Vec::new();
    let mut styles: Vec<Style> = Vec::new();
    for span in spans {
        for c in span.content.chars() {
            chars.push(c);
            styles.push(span.style);
        }
    }
    let prefix_w: usize = cont_prefix
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let ranges = crate::ui::utils::render::wrap_char_ranges(
        &chars,
        total.max(1),
        total.saturating_sub(prefix_w).max(1),
    );

    let mut out = Vec::with_capacity(ranges.len());
    for (idx, (s, e)) in ranges.into_iter().enumerate() {
        let mut line_spans: Vec<Span<'static>> = Vec::new();
        if idx > 0 {
            line_spans.extend(cont_prefix.iter().cloned());
        }
        let mut k = s;
        while k < e {
            let style = styles[k];
            let mut text = String::new();
            while k < e && styles[k] == style {
                text.push(chars[k]);
                k += 1;
            }
            line_spans.push(Span::styled(text, style));
        }
        out.push(Line::from(line_spans));
    }
    out
}

/// 输出当前累积的内联内容（折行 + 续行前缀）。
///
/// 无内容时什么都不做：空行一律由块级处理显式插入。旧实现在这里无条件补一个
/// 空行，嵌套列表结束时会凭空多出一行，把同级的下一项与前面隔开。
fn flush_inline(
    spans: &mut Vec<Span<'static>>,
    lines: &mut Vec<Line<'static>>,
    wrap_width: Option<usize>,
    cont_prefix: &[Span<'static>],
) {
    if spans.is_empty() {
        return;
    }
    lines.extend(wrap_spans_to_lines(spans, wrap_width, cont_prefix));
    spans.clear();
}

/// 续行前缀：引用块用竖线，列表用与标记等宽的缩进。
fn continuation_prefix(blockquote_depth: usize, list_marker_width: usize) -> Vec<Span<'static>> {
    let theme = ThemeManager::current_theme();
    if blockquote_depth > 0 {
        vec![Span::styled(
            "│ ".repeat(blockquote_depth),
            Style::default().fg(theme.subtle),
        )]
    } else if list_marker_width > 0 {
        vec![Span::raw(" ".repeat(list_marker_width))]
    } else {
        Vec::new()
    }
}

/// Render markdown text using pulldown-cmark, producing ratatui `Line`s.
pub(crate) fn render_markdown_to_lines(text: &str, wrap_width: usize) -> Vec<Line<'static>> {
    render_markdown(text, Some(wrap_width))
}

fn render_markdown(text: &str, wrap_width: Option<usize>) -> Vec<Line<'static>> {
    let theme = ThemeManager::current_theme();
    let parser = Parser::new_ext(text, Options::all());
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current_spans: Vec<Span<'static>> = Vec::new();
    let mut style_stack: Vec<Style> = vec![Style::default().fg(theme.foreground)];

    // Block-level state
    let mut in_code_block = false;
    let mut in_table = false;
    let mut in_table_head = false;
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut current_row: Vec<String> = Vec::new();
    let mut current_cell = String::new();
    let mut list_depth: usize = 0;
    let mut list_is_ordered: Vec<bool> = Vec::new();
    let mut list_counters: Vec<u64> = Vec::new();
    // 当前列表项标记（"• " / "1. " 含缩进）的显示宽度，用于续行悬挂缩进
    let mut list_marker_width: usize = 0;
    let mut language = String::new();
    // 代码块上边框的占位行下标 + 正文最宽一行的显示宽度：上边框在正文之前就要
    // 发出，宽度却取决于正文，所以先占位，到 TagEnd::CodeBlock 再回填
    let mut code_fence_top_idx: Option<usize> = None;
    let mut code_fence_content_w: usize = 0;
    let mut blockquote_depth: usize = 0;
    let mut link_url_stack: Vec<String> = Vec::new();
    let mut table_alignments: Vec<pulldown_cmark::Alignment> = Vec::new();

    let current_style = |stack: &[Style]| stack.last().copied().unwrap_or_default();

    // 折行发生在这里（整行内联内容收齐后），续行前缀按当前引用/列表状态计算
    macro_rules! flush_line {
        () => {{
            let cp = continuation_prefix(blockquote_depth, list_marker_width);
            flush_inline(&mut current_spans, &mut lines, wrap_width, &cp);
        }};
    }

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    // 引用块内每个段落自带竖线前缀（在 BlockQuote 起始处只加一次的话，
                    // 多段引用的第二段起就没有前缀了）
                    if blockquote_depth > 0 && current_spans.is_empty() {
                        current_spans.push(Span::styled(
                            "│ ".repeat(blockquote_depth),
                            Style::default().fg(theme.subtle),
                        ));
                    }
                }
                Tag::Heading { level, .. } => {
                    let heading_style = match level {
                        HeadingLevel::H1 => Style::default()
                            .fg(theme.primary)
                            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                        HeadingLevel::H2 => Style::default()
                            .fg(theme.primary)
                            .add_modifier(Modifier::BOLD),
                        HeadingLevel::H3 => Style::default()
                            .fg(theme.secondary)
                            .add_modifier(Modifier::BOLD),
                        _ => Style::default().fg(theme.secondary),
                    };
                    style_stack.push(heading_style);
                }
                Tag::BlockQuote(_) => {
                    blockquote_depth += 1;
                    style_stack.push(current_style(&style_stack).fg(theme.subtle));
                }
                Tag::CodeBlock(kind) => {
                    in_code_block = true;
                    language = match kind {
                        CodeBlockKind::Fenced(lang) => lang.to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    flush_line!();
                    // 上边框要贴着正文最宽的一行，而正文还没解析到 —— 先占位，
                    // 到 TagEnd::CodeBlock 与下边框一起按同一个宽度发出
                    code_fence_top_idx = Some(lines.len());
                    code_fence_content_w = 0;
                    lines.push(Line::from(""));
                }
                Tag::List(order) => {
                    list_depth += 1;
                    list_is_ordered.push(order.is_some());
                    list_counters.push(0);
                    if list_depth > 1 {
                        flush_line!();
                    }
                }
                Tag::Item => {
                    if list_depth > 0 {
                        let indent = "  ".repeat(list_depth.saturating_sub(1));
                        let marker = if list_is_ordered.last().copied().unwrap_or(false) {
                            let n = list_counters
                                .last_mut()
                                .map(|c| {
                                    *c += 1;
                                    *c
                                })
                                .unwrap_or(1);
                            format!("{}{}. ", indent, n)
                        } else {
                            format!("{}• ", indent)
                        };
                        // 续行按标记宽度悬挂缩进，长条目折行后与首行文字左对齐。
                        // 这里用 width（非 width_cjk）：ratatui 与终端按 width 排版，
                        // "• " 这类 Ambiguous 字符用 width_cjk 会多算一列、缩进歪一格
                        list_marker_width = UnicodeWidthStr::width(marker.as_str());
                        current_spans
                            .push(Span::styled(marker, Style::default().fg(theme.secondary)));
                    }
                }
                Tag::FootnoteDefinition(_) => {}
                Tag::Table(alignments) => {
                    in_table = true;
                    table_rows.clear();
                    // 必须连同 current_row 一起清：上一张表最后一行结束后没人清 current_row
                    // （清除只发生在下一行开始时），残留行会被下一张表的表头单元格追加，
                    // 渲染出 [上一表末行 | 下一表表头] 的合并表头
                    current_row.clear();
                    table_alignments = alignments;
                }
                Tag::TableHead => {
                    in_table_head = true;
                }
                Tag::TableRow => {
                    current_row.clear();
                }
                Tag::TableCell => {
                    current_cell.clear();
                }
                Tag::Emphasis => {
                    let mut s = current_style(&style_stack);
                    s = s.add_modifier(Modifier::ITALIC);
                    style_stack.push(s);
                }
                Tag::Strong => {
                    let mut s = current_style(&style_stack);
                    s = s.add_modifier(Modifier::BOLD);
                    style_stack.push(s);
                }
                Tag::Strikethrough => {
                    let mut s = current_style(&style_stack);
                    s = s.add_modifier(Modifier::CROSSED_OUT);
                    style_stack.push(s);
                }
                Tag::Link { dest_url, .. } => {
                    let mut s = current_style(&style_stack);
                    s = s.fg(theme.link_fg).add_modifier(Modifier::UNDERLINED);
                    style_stack.push(s);
                    link_url_stack.push(dest_url.to_string());
                }
                Tag::Image { dest_url, .. } => {
                    current_spans.push(Span::styled("[img: ", Style::default().fg(theme.subtle)));
                    let mut s = current_style(&style_stack);
                    s = s.fg(theme.link_fg).add_modifier(Modifier::UNDERLINED);
                    style_stack.push(s);
                    link_url_stack.push(dest_url.to_string());
                }
                Tag::MetadataBlock(_) => {}
                Tag::HtmlBlock => {}
                Tag::DefinitionList | Tag::DefinitionListTitle | Tag::DefinitionListDefinition => {}
                // pulldown-cmark 0.13 新增：sup/sub 内联标记，TUI 无对应样式，
                // 按纯文本透传（与上方无样式标签同一处理）。
                Tag::Superscript | Tag::Subscript => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Paragraph => {
                    flush_line!();
                    // 引用块内的段落不各自留空行（空行没有竖线前缀，会把引用切开），
                    // 块间空行统一由 TagEnd::BlockQuote 补
                    if blockquote_depth == 0 {
                        lines.push(Line::from(""));
                    }
                }
                TagEnd::Heading(_) => {
                    style_stack.pop();
                    flush_line!();
                    lines.push(Line::from(""));
                }
                TagEnd::BlockQuote(_) => {
                    // 先 flush 再降深度：续行前缀依赖当前深度
                    flush_line!();
                    blockquote_depth = blockquote_depth.saturating_sub(1);
                    style_stack.pop();
                    if blockquote_depth == 0 {
                        lines.push(Line::from(""));
                    }
                }
                TagEnd::CodeBlock => {
                    // 上下边框同宽（见 code_fence_width）：上边框此前是占位行，这里回填
                    let total = code_fence_width(code_fence_content_w, &language, wrap_width);
                    if let Some(idx) = code_fence_top_idx.take() {
                        lines[idx] = code_fence_top(&language, total);
                    }
                    lines.push(code_fence_bottom(total));
                    // 与段落/标题一致：块后留一个空行
                    lines.push(Line::from(""));
                    in_code_block = false;
                }
                TagEnd::List(_) => {
                    list_depth = list_depth.saturating_sub(1);
                    list_is_ordered.pop();
                    list_counters.pop();
                    flush_line!();
                    if list_depth == 0 {
                        lines.push(Line::from(""));
                    }
                }
                TagEnd::Item => {
                    flush_line!();
                    list_marker_width = 0;
                }
                TagEnd::Table => {
                    if !table_rows.is_empty() {
                        render_table(&mut lines, &table_rows, &table_alignments, wrap_width);
                    }
                    in_table = false;
                    table_rows.clear();
                    // 表格结束即清残留行，不把状态带进后续块（与 Tag::Table 处双保险）
                    current_row.clear();
                    table_alignments.clear();
                    lines.push(Line::from(""));
                }
                TagEnd::TableHead => {
                    in_table_head = false;
                    // 表头行收集完立即入表：pulldown 的表头不触发 TableRow 结束事件，
                    // 不在这里 push 的话会被下一个 TableRow 的 clear() 清掉，表头丢失
                    if !current_row.is_empty() {
                        table_rows.push(current_row.clone());
                        current_row.clear();
                    }
                }
                TagEnd::TableRow => {
                    if !current_row.is_empty() {
                        table_rows.push(current_row.clone());
                    }
                }
                TagEnd::TableCell => {
                    current_row.push(current_cell.clone());
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                    style_stack.pop();
                }
                TagEnd::Link => {
                    style_stack.pop();
                    if let Some(url) = link_url_stack.pop() {
                        current_spans.push(Span::styled(
                            format!(" ({})", url),
                            Style::default().fg(theme.subtle),
                        ));
                    }
                }
                TagEnd::Image => {
                    style_stack.pop();
                    if let Some(url) = link_url_stack.pop() {
                        current_spans.push(Span::styled(
                            format!("]({})", url),
                            Style::default().fg(theme.subtle),
                        ));
                    }
                }
                TagEnd::FootnoteDefinition | TagEnd::MetadataBlock(_) => {}
                TagEnd::HtmlBlock => {}
                TagEnd::DefinitionList
                | TagEnd::DefinitionListTitle
                | TagEnd::DefinitionListDefinition => {}
                // 与 Start 侧对称：sup/sub 透传，不做样式收尾。
                TagEnd::Superscript | TagEnd::Subscript => {}
            },
            Event::Code(text) => {
                if in_code_block {
                    for line_str in text.lines() {
                        for l in code_block_lines(line_str, &language, wrap_width) {
                            code_fence_content_w =
                                code_fence_content_w.max(line_spans_display_width(&l.spans));
                            lines.push(l);
                        }
                    }
                } else if in_table_head || in_table {
                    current_cell.push_str(text.as_ref());
                } else {
                    current_spans.push(Span::styled(
                        text.to_string(),
                        current_style(&style_stack)
                            .fg(theme.code_fg)
                            .bg(theme.code_bg),
                    ));
                }
            }
            Event::Text(text) => {
                let text = text.as_ref();
                if in_code_block {
                    for line_str in text.lines() {
                        for l in code_block_lines(line_str, &language, wrap_width) {
                            code_fence_content_w =
                                code_fence_content_w.max(line_spans_display_width(&l.spans));
                            lines.push(l);
                        }
                    }
                } else if in_table_head || in_table {
                    current_cell.push_str(text);
                } else {
                    // 不在这里折行：本段的内联片段还没收齐（见 wrap_spans_to_lines）
                    let style = current_style(&style_stack);
                    current_spans.push(Span::styled(text.to_string(), style));
                }
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                if !in_table {
                    current_spans.push(Span::styled(
                        html.to_string(),
                        Style::default().fg(theme.subtle),
                    ));
                }
            }
            Event::InlineMath(_) | Event::DisplayMath(_) => {}
            Event::FootnoteReference(_) => {}
            Event::SoftBreak => {
                if !in_code_block && !in_table {
                    current_spans.push(Span::from(" "));
                }
            }
            Event::HardBreak => {
                if current_spans.is_empty() {
                    lines.push(Line::from(""));
                } else {
                    flush_line!();
                }
                if blockquote_depth > 0 {
                    let prefix = "│ ".repeat(blockquote_depth);
                    current_spans.push(Span::styled(prefix, Style::default().fg(theme.subtle)));
                }
            }
            Event::Rule => {
                flush_line!();
                // 铺满可用宽度，而不是固定 60 列（窄终端会溢出、宽终端又太短）
                let rule_w = wrap_width.unwrap_or(60).min(200);
                let rule = "─".repeat(rule_w);
                lines.push(Line::from(Span::styled(
                    rule,
                    Style::default().fg(theme.subtle),
                )));
                lines.push(Line::from(""));
            }
            Event::TaskListMarker(checked) => {
                // 复选框取代圆点标记，避免渲染成 "• [ ] 任务"
                if let Some(last) = current_spans.last_mut() {
                    if last.content.ends_with("• ") {
                        let indent = last.content[..last.content.len() - "• ".len()].to_string();
                        list_marker_width = UnicodeWidthStr::width(indent.as_str()) + 4;
                        *last = Span::raw(indent);
                    }
                }
                let marker = if checked { "[x] " } else { "[ ] " };
                current_spans.push(Span::styled(
                    marker,
                    Style::default().fg(if checked {
                        theme.success
                    } else {
                        theme.secondary
                    }),
                ));
            }
        }
    }

    flush_line!();

    // 连续空行归一为单行 — 保证块与块之间固定一个空行，
    // 避免 stable/unstable 拼接或源文本多空行造成"突然多换几行"的观感
    let mut collapsed: Vec<Line<'static>> = Vec::with_capacity(lines.len());
    let mut prev_blank = false;
    for line in lines {
        let is_blank = line.spans.is_empty() || line.spans.iter().all(|s| s.content.is_empty());
        if is_blank && prev_blank {
            continue;
        }
        prev_blank = is_blank;
        collapsed.push(line);
    }
    let mut lines = collapsed;

    // Trim trailing empty lines to avoid double-blank at end of content
    while lines
        .last()
        .is_some_and(|l| l.spans.is_empty() || l.spans.iter().all(|s| s.content.is_empty()))
    {
        lines.pop();
    }

    lines
}

/// 截断到 `max_width` 显示列以内。返回值宽度**严格** ≤ `max_width`
/// （省略号 `…` 也算 1 列，从预算里扣）。
fn truncate_to_width(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(s) <= max_width {
        return s.to_string();
    }
    let budget = max_width - 1; // 留给 "…"
    let mut result = String::new();
    let mut width = 0usize;
    for ch in s.chars() {
        let ch_width = char_display_width(ch);
        if width + ch_width > budget {
            break;
        }
        result.push(ch);
        width += ch_width;
    }
    result.push('…');
    result
}

/// Convert content blocks to Ratatui Lines for display.
/// get custom dimmed rendering.
pub fn render_content_blocks(
    blocks: &[ContentBlock],
    wrap_width: Option<usize>,
) -> Vec<Line<'static>> {
    let theme = ThemeManager::current_theme();
    const MAX_MD_LINES: usize = 3000;
    let mut lines = Vec::new();

    for block in blocks {
        if lines.len() >= MAX_MD_LINES {
            lines.push(Line::from(Span::styled(
                "... (content too long, truncated) ...",
                Style::default().fg(theme.warning),
            )));
            break;
        }

        match block {
            ContentBlock::Thinking(text) => {
                lines.extend(render_thinking_lines(text, wrap_width));
            }
            ContentBlock::Text(text) => {
                let safe_text = text.replace('\t', "    ");
                lines.extend(render_markdown(&safe_text, wrap_width));
            }
        }
    }

    lines
}

struct StableMarkdownCacheEntry {
    text: String,
    wrap_width: Option<usize>,
    theme: std::sync::Arc<crate::ui::themes::Theme>,
    lines: std::rc::Rc<Vec<Line<'static>>>,
}

std::thread_local! {
    static STABLE_MARKDOWN_CACHE: std::cell::RefCell<
        std::collections::VecDeque<StableMarkdownCacheEntry>,
    > = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

/// 稳定前缀（最后一个段落边界之前）的 markdown 渲染结果缓存。
///
/// 流式期间每个 token 都重渲染，但稳定前缀只在跨过新的段落边界时才变化。
/// 命中时只克隆行、不再重新解析整段 markdown；键含文本全文、折行宽度与主题，
/// 保证结果与直接调用 `render_markdown` 完全一致。
fn render_stable_markdown_cached(
    text: &str,
    wrap_width: Option<usize>,
    theme: &std::sync::Arc<crate::ui::themes::Theme>,
) -> std::rc::Rc<Vec<Line<'static>>> {
    const MAX_ENTRIES: usize = 4;
    const MAX_TOTAL_BYTES: usize = 512 * 1024;

    STABLE_MARKDOWN_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(position) = cache.iter().position(|entry| {
            entry.wrap_width == wrap_width && entry.text == text && *entry.theme == **theme
        }) {
            let entry = cache.remove(position).expect("position just found");
            let lines = entry.lines.clone();
            cache.push_front(entry);
            return lines;
        }
        let lines = std::rc::Rc::new(render_markdown(text, wrap_width));
        cache.push_front(StableMarkdownCacheEntry {
            text: text.to_string(),
            wrap_width,
            theme: theme.clone(),
            lines: lines.clone(),
        });
        let mut total: usize = cache.iter().map(|entry| entry.text.len()).sum();
        while cache.len() > MAX_ENTRIES || (total > MAX_TOTAL_BYTES && cache.len() > 1) {
            if let Some(evicted) = cache.pop_back() {
                total = total.saturating_sub(evicted.text.len());
            }
        }
        lines
    })
}

/// Render markdown content incrementally by splitting into stable and unstable parts.
///
/// During streaming, content grows token by token. Instead of re-parsing the
/// entire content every frame, this function:
/// 1. Finds the last paragraph boundary (double newline)
/// 2. Treats everything before as "stable" (already rendered correctly)
/// 3. Only re-parses the "unstable" tail (current paragraph being streamed)
///
/// `stable_cache`: previously rendered stable lines (if available).
/// Returns `(stable_lines, unstable_lines)` where `stable_lines` should be
/// cached and reused, and `unstable_lines` should be re-rendered each frame.
pub fn render_markdown_incremental(
    content: &str,
    wrap_width: Option<usize>,
) -> (Vec<Line<'static>>, Vec<Line<'static>>) {
    // 与完成态一致地剥掉思考标签：流式不再把 `<thinking>` 当正文逐字打出来，
    // 闭合瞬间也不会整行消失（旧实现 completion 路径剥、流式路径不剥 → 跳行）。
    // 无标签时零拷贝走原引用，避免流式每个 token 都做一次全量字符串分配。
    let stripped;
    let content: &str = if contains_thinking_tag(content) {
        stripped = strip_thinking_tags_inline(content);
        &stripped
    } else {
        content
    };
    let boundary = {
        let b = last_paragraph_boundary(content);
        if b == 0 || b > content.len() || !content.is_char_boundary(b) {
            0
        } else {
            b
        }
    };

    if boundary == 0 {
        // No paragraph boundary found — entire content is unstable
        let lines = render_markdown(content, wrap_width);
        return (Vec::new(), lines);
    }

    let stable_text = &content[..boundary];
    let unstable_text = &content[boundary..];

    let theme = ThemeManager::current_theme();
    let stable_lines = render_stable_markdown_cached(stable_text, wrap_width, &theme);
    let unstable_lines = if unstable_text.is_empty() {
        Vec::new()
    } else {
        render_markdown(unstable_text, wrap_width)
    };

    ((*stable_lines).clone(), unstable_lines)
}

#[cfg(test)]
mod boundary_tests {
    use super::*;
    use crate::ui::themes::Theme;
    use ratatui::style::Color;

    #[test]
    fn custom_theme_colors_markdown_and_table_without_global_switch() {
        let mut theme = Theme::default_light();
        theme.foreground = Color::Indexed(140);
        theme.primary = Color::Rgb(10, 30, 50);
        theme.secondary = Color::Indexed(141);
        theme.subtle = Color::Rgb(20, 40, 60);
        theme.code_fg = Color::Indexed(142);
        theme.code_bg = Color::Rgb(30, 50, 70);
        theme.link_fg = Color::Indexed(143);
        theme.border = Color::Rgb(40, 60, 80);
        theme.success = Color::Indexed(144);
        ThemeManager::with_theme(&theme, || {
            let md = "# 标题一\n\n## 标题二\n\n### 标题三\n\n> 引用正文\n\n`inline_code` [链接](https://example.test)\n\n- 列表项\n- [x] 已完成\n\n| 表头 |\n| --- |\n| 内容 |";
            let lines = render_markdown(md, Some(80));
            let spans: Vec<_> = lines.iter().flat_map(|line| &line.spans).collect();
            for (text, color) in [
                ("标题一", theme.primary),
                ("标题二", theme.primary),
                ("标题三", theme.secondary),
                ("引用正文", theme.subtle),
                ("inline_code", theme.code_fg),
                ("链接", theme.link_fg),
                ("• ", theme.secondary),
                ("[x] ", theme.success),
                ("表头", theme.primary),
                ("内容", theme.foreground),
                ("┌", theme.border),
            ] {
                assert!(
                    spans
                        .iter()
                        .any(|span| span.content.contains(text) && span.style.fg == Some(color)),
                    "{text} 必须使用自定义主题: {lines:?}"
                );
            }
            assert!(spans
                .iter()
                .any(|span| span.content.contains("inline_code")
                    && span.style.bg == Some(theme.code_bg)));
            let compact = render_markdown("| A | B |\n| --- | --- |\n| 1 | 2 |", Some(3));
            assert!(compact
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| span.style.fg == Some(theme.foreground)));
        });
    }

    #[test]
    fn tiny_terminal_markdown_blocks_stay_within_width() {
        let md =
            "```rust\nfn main() { let x = 1; }\n```\n\n| A | B |\n| --- | --- |\n| 1 | 2 |\n\n---";
        for width in [1usize, 2, 3, 4, 8] {
            for line in render_markdown(md, Some(width)) {
                assert!(
                    crate::ui::utils::render::line_spans_display_width(&line.spans) <= width,
                    "宽度 {width} 下 Markdown 行溢出: {:?}",
                    line.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn debug_table_streaming() {
        // 模拟流式：表格前有完整段落，表格正在输出
        let content = "前面段落\n\n| A | B |\n|---|---|\n| 1 | 2 |";
        let (stable, unstable) = render_markdown_incremental(content, Some(80));
        let all: Vec<String> = stable
            .iter()
            .chain(unstable.iter())
            .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();
        for s in &all {
            println!("S: [{}]", s);
        }
        assert!(
            all.iter().any(|s| s.contains('┌')) && all.iter().any(|s| s.contains('A')),
            "streaming table must render"
        );
    }

    #[test]
    fn mixed_length_tables_never_exceed_width() {
        // 长短文本混排：每一行（含右边框）的显示宽度必须严格等于 max_width
        let content = "| 名称 | 说明 |\n|---|---|\n| A | 短 |\n| 一个非常非常非常非常非常非常非常非常非常非常长的名称 | 这是一段很长很长很长很长很长很长很长很长很长的说明文字用来撑爆列宽 |\n";
        for w in [8usize, 12, 20, 40, 60] {
            for l in render_markdown(content, Some(w)) {
                let dw = crate::ui::utils::render::line_spans_display_width(&l.spans);
                assert!(dw <= w, "宽度 {} 下行溢出 {} 列", w, dw);
            }
        }
        let content2 = "| Name | Note |\n|---|---|\n| A | short |\n| extremely-long-identifier-name-that-keeps-going-and-going | a very very very very very very very very long sentence here |\n";
        for w in [8usize, 12, 20, 40, 60] {
            for l in render_markdown(content2, Some(w)) {
                let dw = crate::ui::utils::render::line_spans_display_width(&l.spans);
                assert!(dw <= w, "宽度 {} 下 ASCII 行溢出 {} 列", w, dw);
            }
        }
    }

    #[test]
    fn ansi_escape_codes_do_not_break_table_borders() {
        // 工具输出常带 ANSI 颜色码：它们应被清理，不参与列宽计算，
        // 否则 padding 变少、右边框会冲出可用宽度
        let content = "| Name | Value |\n|---|---|\n| \x1b[31mRED\x1b[0m | ok |\n| \x1b[32mGREEN\x1b[0m | long value here |\n";
        let lines = render_markdown(content, Some(40));
        let widths: Vec<usize> = lines
            .iter()
            .map(|l| crate::ui::utils::render::line_spans_display_width(&l.spans))
            .collect();
        assert!(
            widths.iter().all(|&dw| dw <= 40),
            "ANSI 单元格导致行溢出: {:?}",
            widths
        );
        // 清理后不应残留转义字符
        for l in &lines {
            for span in &l.spans {
                assert!(
                    !span.content.contains('\x1b'),
                    "单元格残留 ANSI 转义码: {:?}",
                    span.content
                );
            }
        }
    }

    #[test]
    fn table_cells_wrap_instead_of_overflowing() {
        let content = "| Name | Note |\n|---|---|\n| A | short |\n| extremely-long-identifier-name-that-keeps-going | a very very very very very very very very long sentence here |\n";
        let lines = render_markdown(content, Some(40));
        let rendered: Vec<String> = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.to_string())
                    .collect()
            })
            .collect();
        assert!(
            rendered.iter().any(|line| line.contains('┌')),
            "表格边框应存在: {:?}",
            rendered
        );
        assert!(
            rendered.iter().any(|line| line.contains("extremely-long")),
            "长单元格折行后应保留首段: {:?}",
            rendered
        );
        assert!(
            rendered.iter().any(|line| line.contains("going")),
            "长单元格折行后应保留尾段: {:?}",
            rendered
        );
        for line in &lines {
            let dw = crate::ui::utils::render::line_spans_display_width(&line.spans);
            assert!(dw <= 40, "折行表格溢出: {} > 40", dw);
        }
    }

    #[test]
    fn debug_table_render() {
        let content = "| A | B |
|---|---|
| 1 | 2 |
| 3 | 4 |";
        let lines = render_markdown(content, Some(80));
        for l in &lines {
            let s: String = l.spans.iter().map(|s| s.content.to_string()).collect();
            println!("LINE: [{}]", s);
        }
        assert!(
            lines.iter().any(|l| l
                .spans
                .iter()
                .any(|s| s.content.contains('┌') || s.content.contains('│'))),
            "table borders not found"
        );
    }

    #[test]
    fn boundary_never_exceeds_content_len() {
        // 内容以空行结尾 — 旧实现会把边界推到 len+1 导致切片 panic
        let content = "para\n\n";
        let b = last_paragraph_boundary(content);
        assert!(b <= content.len());
        let content2 = "para\n\n\n";
        assert!(last_paragraph_boundary(content2) <= content2.len());
    }

    #[test]
    fn boundary_skips_blank_lines_inside_code_fence() {
        let content = "before\n\n```\ncode\n\nstill code\n```\n";
        let b = last_paragraph_boundary(content);
        // 围栏开始后的空行不能作为边界：边界必须 <= 围栏起始处
        let fence_start = content.find("```").unwrap();
        assert!(b <= fence_start, "boundary {} must not be inside fence", b);
    }

    #[test]
    fn boundary_does_not_split_list() {
        let content = "1. one\n\n2. two\n\n3. three";
        let b = last_paragraph_boundary(content);
        // 列表中间的空行不能作为边界：整个列表必须留在 unstable 段
        assert_eq!(b, 0);
    }

    #[test]
    fn boundary_after_complete_paragraph() {
        let content = "first para\n\nsecond para streaming";
        let b = last_paragraph_boundary(content);
        assert_eq!(&content[..b], "first para\n\n");
    }

    #[test]
    fn incremental_never_panics_on_multibyte() {
        // 中文内容 + 空行结尾
        let content = "第一段\n\n第二段流式中\n\n";
        let (stable, unstable) = render_markdown_incremental(content, Some(80));
        assert!(!stable.is_empty());
        let _ = unstable;
    }

    #[test]
    fn incremental_strips_every_thinking_tag_variant() {
        // 完成态会剥掉 THINKING_TAGS 里的每一种标签；流式路径也必须如此。
        // 旧实现只判断 `<thinking>`，于是 `<think>` / `<plan>` / `<思考>`
        // 在流式中原样漏到界面上，收到 `</think>` 的那一帧又突然消失。
        for &(open, close) in THINKING_TAGS {
            let content = format!("开头{open}内部{close}结尾");
            let (stable, unstable) = render_markdown_incremental(&content, Some(80));
            let body: String = stable
                .iter()
                .chain(unstable.iter())
                .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
                .collect();
            assert!(!body.contains(open), "流式残留开标签 {open}: {body:?}");
            assert!(!body.contains(close), "流式残留闭标签 {close}: {body:?}");
            assert!(body.contains("开头"), "前缀丢失: {body:?}");
            assert!(body.contains("内部"), "标签内容丢失: {body:?}");
            assert!(body.contains("结尾"), "后缀丢失: {body:?}");
        }
    }
}

#[cfg(test)]
mod table_render_tests {
    use super::*;

    fn rendered(md: &str, width: usize) -> Vec<String> {
        render_markdown(md, Some(width))
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect())
            .collect()
    }

    #[test]
    fn consecutive_tables_keep_headers_separate() {
        // 回归：表格结束后 current_row 残留上一张表的最后一行，下一张表的表头
        // 单元格会追加到它上面，渲染出 [上一表末行 | 下一表表头] 的合并表头。
        // 典型场景：相邻两个小节各带一张表，中间只隔一个标题。
        let md = "| A | B |\n|---|---|\n| 1 | 2 |\n\n# Title\n\n| C | D |\n|---|---|\n| 3 | 4 |\n";
        let lines = rendered(md, 80);

        // 含 "C" 的行必然是第二张表的表头，其中不允许出现第一张表的数据 "1"
        let head2 = lines
            .iter()
            .find(|l| l.contains('C'))
            .expect("second table header must render");
        assert!(
            !head2.contains(" 1 "),
            "下一张表的表头混入了上一张表的末行: {:?}",
            head2
        );
        // 标题独立成行，两张表各自有完整的上边框
        assert!(lines.iter().any(|l| l.trim() == "Title"));
        assert_eq!(lines.iter().filter(|l| l.contains('┌')).count(), 2);
    }

    #[test]
    fn consecutive_tables_with_cjk_cells_keep_headers_separate() {
        // CJK 单元格 + 行内代码 + emoji（真实对话回复的构成）同样不能串行
        let md = "| 模块 | 结果 |\n|---|---|\n| 前端 | 正常 |\n\n### 下节\n\n| 端点 | 状态 |\n|---|---|\n| `GET /x` | |\n";
        let lines = rendered(md, 80);

        let head2 = lines
            .iter()
            .find(|l| l.contains("端点"))
            .expect("second table header must render");
        assert!(
            !head2.contains("前端"),
            "下一张表的表头混入了上一张表的末行: {:?}",
            head2
        );
    }

    #[test]
    fn table_rows_align_with_borders() {
        // 内容行与边框行必须等宽：行尾不允许再多一列（旧实现在每个单元格后
        // 追加 "│ "，导致最右侧竖线落在 ┐/┘ 之外一格）
        let md = "| A | B |\n|---|---|\n| 1 | 2 |";
        let lines = rendered(md, 80);
        let border = lines
            .iter()
            .find(|l| l.starts_with('┌'))
            .expect("top border must render");
        let row = lines
            .iter()
            .find(|l| l.starts_with('│'))
            .expect("table row must render");
        assert_eq!(
            row.chars().count(),
            border.chars().count(),
            "row {:?} vs border {:?}",
            row,
            border
        );
    }
}

#[cfg(test)]
mod safe_split_tests {
    use super::*;

    /// 段落边界：切在最后一个空行之后，两半各自都是完整段落。
    #[test]
    fn splits_at_the_last_paragraph_boundary() {
        let content = "第一段。\n\n第二段。\n\n第三段还在写";
        let (head, tail) = split_markdown_at_safe_boundary(content);

        assert_eq!(head, "第一段。\n\n第二段。\n\n");
        assert_eq!(tail, "第三段还在写");
    }

    /// **代码块不能被劈开。** 这是整件事的核心：切在代码块中间会让前半的
    /// ``` 没闭合，渲染时把后面整段（含用户那条消息）当成代码。
    #[test]
    fn an_open_code_block_is_never_cut_in_half() {
        let content = "说明文字\n\n```rust\nfn main() {\n    println!(\"hi\");\n";
        let (head, tail) = split_markdown_at_safe_boundary(content);

        assert_eq!(head, "说明文字\n\n", "前半应是代码块之前的干净正文");
        assert!(
            tail.starts_with("```rust"),
            "代码块整体要留在后半: {:?}",
            tail
        );
        assert!(tail.contains("fn main()"), "代码块内容不能丢: {:?}", tail);
    }

    /// 已闭合的代码块可以正常按段落边界切。
    #[test]
    fn a_closed_code_block_splits_normally() {
        let content = "前面\n\n```rust\nfn a() {}\n```\n\n后面";
        let (head, tail) = split_markdown_at_safe_boundary(content);

        assert!(head.contains("```rust"), "前半应包含完整的代码块");
        assert!(head.contains("fn a() {}"));
        assert_eq!(tail, "后面");
    }

    /// 没有段落边界时不做切分（前半是全部内容，后半为空）。
    #[test]
    fn content_without_a_boundary_is_not_split() {
        let content = "只有一行，还没有结束";
        let (head, tail) = split_markdown_at_safe_boundary(content);

        assert_eq!(head, content);
        assert_eq!(tail, "");
    }

    /// 空内容不切。
    #[test]
    fn empty_content_is_not_split() {
        let (head, tail) = split_markdown_at_safe_boundary("");
        assert_eq!(head, "");
        assert_eq!(tail, "");
    }

    /// 列表项中间不切 —— 否则后半的列表会从中间开始。
    #[test]
    fn a_list_is_not_cut_in_the_middle() {
        let content = "说明\n\n- 第一项\n- 第二项\n";
        let (head, tail) = split_markdown_at_safe_boundary(content);

        assert_eq!(head, content, "列表前面没有可切的边界就不切");
        assert_eq!(tail, "");
    }

    /// 表格也不切 —— 后半没了表头会被当成普通段落。
    #[test]
    fn a_table_is_not_cut_in_the_middle() {
        let content = "说明\n\n| A | B |\n|---|---|\n| 1 | 2 |\n";
        let (head, tail) = split_markdown_at_safe_boundary(content);

        assert_eq!(head, content, "表格前面没有可切的边界就不切");
        assert_eq!(tail, "");
    }

    /// GFM 允许无前导 `|` 的表格（`A | B` + `--- | ---`），同样不能被切开。
    #[test]
    fn a_table_without_leading_pipe_is_not_cut() {
        let content = "说明\n\nA | B\n--- | ---\n1 | 2\n";
        let (head, tail) = split_markdown_at_safe_boundary(content);

        assert_eq!(head, content, "无前导管道的表格也不能被切开");
        assert_eq!(tail, "");
    }

    /// 代码块从偏移 0 开始时，整体应留在后半（前半为空），不能反过来。
    #[test]
    fn a_code_block_at_offset_zero_stays_entirely_in_tail() {
        let content = "```rust\nfn main() {}\n\n// 注释里的空行不是边界\n";
        let (head, tail) = split_markdown_at_safe_boundary(content);

        assert_eq!(head, "", "未闭合代码块从开头开始，前半必须为空");
        assert_eq!(tail, content, "代码块整体留在后半");
    }

    /// 混合围栏不能互相关闭：` ``` ` 不能被 `~~~` 错误关闭。
    #[test]
    fn a_tilde_fence_does_not_close_a_backtick_fence() {
        let content = "说明\n\n```rust\nfn a() {}\n~~~\n\n后面";
        let (head, tail) = split_markdown_at_safe_boundary(content);

        assert_eq!(head, "说明\n\n", "`~~~` 不是关闭行，围栏仍开着");
        assert!(tail.starts_with("```rust"), "代码块整体留在后半");
    }

    /// 缩进 4 空格的内容不是围栏（CommonMark 最多允许 3 个前导空格）。
    #[test]
    fn four_space_indented_content_is_not_a_fence() {
        let content = "说明\n\n    ```\n    这不是围栏\n\n后面";
        let (head, tail) = split_markdown_at_safe_boundary(content);

        // 缩进 4 空格的 ``` 不是围栏，空行是安全边界，可以切在它之后
        assert!(head.ends_with("\n\n"), "应切在最后一个有效空行之后");
        assert_eq!(tail, "后面");
    }

    /// 关闭围栏长度必须不短于开启围栏，否则不算关闭。
    #[test]
    fn a_shorter_fence_does_not_close_the_block() {
        let content = "说明\n\n````rust\nfn a() {}\n```\n\n后面";
        let (head, tail) = split_markdown_at_safe_boundary(content);

        assert_eq!(head, "说明\n\n", "3 个反引号不能关闭 4 个反引号的围栏");
        assert!(tail.starts_with("````rust"), "代码块整体留在后半");
    }
}

#[cfg(test)]
mod code_block_tests {
    use super::*;

    fn rendered(md: &str, width: usize) -> Vec<String> {
        render_markdown(md, Some(width))
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect())
            .collect()
    }

    #[test]
    fn code_wrapping_preserves_spaces_and_graphemes() {
        let source = "foo    👩‍💻 e\u{301}  bar";
        let lines = wrap_code_body("", source, "text", 5);
        let joined: String = lines
            .iter()
            .flat_map(|line| &line.spans)
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(joined, source);
        assert!(lines.iter().all(|line| line.width() <= 5));
        assert!(lines.iter().any(|line| line.to_string().contains("👩‍💻")));
        assert!(lines
            .iter()
            .any(|line| line.to_string().contains("e\u{301}")));
    }

    #[test]
    fn streaming_code_tabs_match_completed_rendering() {
        let md = "```rust\nfn main() {\n\tprintln!(\"中文\");\n}\n```";
        let (stable, unstable) = render_markdown_incremental(md, Some(30));
        let streaming: Vec<_> = stable.into_iter().chain(unstable).collect();
        let completed = render_content_blocks(&[ContentBlock::Text(md.into())], Some(30));
        assert_eq!(streaming, completed);
    }

    #[test]
    fn code_block_preserves_consecutive_blank_lines() {
        let lines = rendered("```text\nA\n\n\nB\n```", 40);
        assert_eq!(
            lines,
            ["  ┌ text ─", "  A", "  ", "  ", "  B", "  └───────"]
        );
    }

    #[test]
    fn narrow_code_with_wide_characters_fits_viewport() {
        for width in 1..=8 {
            let lines = rendered("```java\n中文😀\n```", width);
            assert!(
                lines.iter().all(|line| display_width(line) <= width),
                "width {width}: {lines:?}"
            );
        }
    }

    /// 折行后的代码行必须仍然读作**一条**语句：续行重复源行的前导缩进。
    /// 旧实现续行顶到最左边，`const xxx = someCall(...)` 在框里看着像三条语句。
    #[test]
    fn code_block_wrap_keeps_indent() {
        let md = "```\nfunction f() {\n    const averyveryverylongvariablename = someCall(alpha, beta, gamma, delta);\n}\n```\n";
        let lines = rendered(md, 40);

        // 找到被折行的那条语句的所有片段（它不含换行，是纯代码行）
        let body: Vec<&String> = lines
            .iter()
            .filter(|l| l.contains("const") || l.contains("averyvery") || l.contains("someCall"))
            .collect();
        assert!(body.len() >= 2, "该行必须真的折行了，实际片段: {:?}", body);
        for l in &body {
            assert!(
                l.starts_with("      "),
                "折行续行丢了 4 列缩进（源行缩进 4 + GUTTER 2）: {:?}",
                l
            );
        }
    }

    /// 折行也不能把行顶出可用宽度：围栏右端之外的字符会被右边界直接截掉。
    #[test]
    fn code_block_wrap_never_exceeds_width() {
        let md = "```\n        const x = alpha + beta + gamma + delta + epsilon + zeta + eta + theta;\n```\n";
        for w in [20usize, 24, 30, 40, 60, 80] {
            for l in rendered(md, w) {
                assert!(
                    display_width(&l) <= w,
                    "宽度 {} 下渲染出 {} 列的行: {:?}",
                    w,
                    display_width(&l),
                    l
                );
            }
        }
    }

    /// 缩进本身就顶满一行时不能把缩进自己折成一行（内容会被甩到右边）。
    #[test]
    fn code_block_deep_indent_is_not_split() {
        let md = "```\n                return 1;\n```\n";
        let lines = rendered(md, 20);
        assert!(
            lines.iter().any(|l| l.contains("return 1;")),
            "深缩进行必须完整出现: {:?}",
            lines
        );
    }

    /// 折行首行与续行必须用同一个宽度预算：旧实现把源行缩进喂给折行器后，
    /// 又只在续行前补 `GUTTER + indent`，首行少了 `indent_w` 列，出现锯齿。
    #[test]
    fn code_block_wrap_first_line_uses_full_width() {
        let long = "x".repeat(120);
        let md = format!("```\n    {long}\n```\n");
        let lines = rendered(&md, 40);
        let wrapped: Vec<&String> = lines.iter().filter(|l| l.contains('x')).collect();
        assert!(wrapped.len() >= 2, "长行必须折行: {:?}", lines);
        assert_eq!(
            display_width(wrapped[0]),
            40,
            "首行没有用满可用宽度: {:?}",
            wrapped[0]
        );
        assert!(
            wrapped.iter().all(|l| l.starts_with("      ")),
            "所有折行片段都要保留源行缩进: {:?}",
            wrapped
        );
    }
}

#[cfg(test)]
mod ratatui_width_parity_tests {
    use super::*;

    /// ratatui 用 `width()`（非 CJK）分配缓冲区单元格 —— 见
    /// `ratatui-core/src/text/span.rs` 与 `ratatui-widgets/src/reflow.rs`。
    /// 排版度量必须与之一致，否则 East-Asian *Ambiguous* 字符
    /// （`─ │ ┌ • → … α д`：`width_cjk`=2 而 `width`=1）会让
    /// 计算宽度与实际渲染宽度逐字符错位。
    fn ratatui_width(s: &str) -> usize {
        UnicodeWidthStr::width(s)
    }

    fn rendered(md: &str, width: usize) -> Vec<String> {
        render_markdown(md, Some(width))
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect())
            .collect()
    }

    #[test]
    fn table_borders_align_when_cells_contain_ambiguous_width_chars() {
        // 单元格含 Ambiguous 字符（箭头/对勾/省略号/希腊字母/西里尔字母）时，
        // 用 width_cjk 补空格会让该行按 ratatui 的度量比边框窄，右边框逐行左移
        let md = "| Key | Value |\n|---|---|\n| a→b | |\n| α | д |\n";
        let lines = rendered(md, 80);
        let border = lines
            .iter()
            .find(|l| l.starts_with('┌'))
            .expect("top border must render");
        for row in lines.iter().filter(|l| l.starts_with('│')) {
            assert_eq!(
                ratatui_width(row),
                ratatui_width(border),
                "行与边框显示宽度不一致\n row: {:?} ({})\n bord: {:?} ({})",
                row,
                ratatui_width(row),
                border,
                ratatui_width(border)
            );
        }
    }

    #[test]
    fn narrow_table_never_exceeds_wrap_width() {
        // 列多、终端窄：按比例缩放后每列还要 `.max(3)` 兜底，
        // 各列之和可能反超可用宽度 —— 表格行溢出后被 Paragraph 的
        // Wrap 重新折行，整张表当场散架
        let md = "| aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa | b | c | d | e | f |\n\
                  |---|---|---|---|---|---|\n\
                  | 1 | 2 | 3 | 4 | 5 | 6 |\n";
        // 19 是 6 列表格的 chrome 下限（`3n + 1`），也就是这条不变式的边界；
        // 再窄就连竖线和内边距都放不下，函数不再承诺不溢出
        for &w in &[19usize, 20, 24, 32, 40, 56] {
            for line in rendered(md, w) {
                assert!(
                    ratatui_width(&line) <= w,
                    "宽度 {} 下表格溢出 {} 列: {:?}",
                    w,
                    ratatui_width(&line),
                    line
                );
            }
        }
    }

    #[test]
    fn paragraph_lines_fit_ratatui_width() {
        // 段落里的 Ambiguous 字符同样要按 ratatui 的度量折行，
        // 否则同一行在计算上"超宽"而被提前折断，右侧留出大片空白
        let md = "列表箭头 a→b→c 与对勾 混排的长段落，用来验证折行宽度度量一致，\
                  再加上 **加粗** 与 `code` 以及 α β γ δ ε 等 Ambiguous 字符。\n";
        for &w in &[40usize, 60, 80] {
            for line in rendered(md, w) {
                assert!(ratatui_width(&line) <= w, "宽度 {} 下溢出: {:?}", w, line);
            }
        }
    }

    #[test]
    fn blockquote_continuation_hangs_at_bar_width() {
        // `│ ` 前缀 width_cjk=3 / width=2 —— 按 3 预留会让续行少用一列
        let md = "> 引用内容很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长\n";
        let lines = rendered(md, 40);
        let quoted: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
        assert!(quoted.len() >= 2, "长引用必须折行: {:?}", lines);
        for l in &quoted {
            assert!(ratatui_width(l) <= 40, "引用行溢出: {:?}", l);
        }
    }
}

#[cfg(test)]
mod thinking_extraction_tests {
    use super::*;

    fn kinds(blocks: &[ContentBlock]) -> Vec<String> {
        blocks
            .iter()
            .map(|b| match b {
                ContentBlock::Text(t) => format!("T:{}", t.trim()),
                ContentBlock::Thinking(t) => format!("K:{}", t.trim()),
            })
            .collect()
    }

    #[test]
    fn mixed_thinking_tags_keep_document_order() {
        // 回归：提取按"标签种类"外层循环，而不是按文档顺序 —— 先把所有
        // <thinking> 抽干，剩下的 <think> 连标签一起当正文输出，
        // 且正文顺序被打乱
        let content = "A\n\n<think>t1</think>\n\nB\n\n<thinking>t2</thinking>\n\nC";
        let blocks = parse_markdown_content_ext(content, true);
        assert_eq!(
            kinds(&blocks),
            vec!["T:A", "K:t1", "T:B", "K:t2", "T:C"],
            "混用 <think>/<thinking> 时块顺序或类型错误"
        );
    }

    #[test]
    fn thinking_tags_never_leak_into_text() {
        let content = "<think>inner</think>after";
        for b in parse_markdown_content_ext(content, true) {
            if let ContentBlock::Text(t) = b {
                assert!(!t.contains("<think"), "正文残留 thinking 标签: {:?}", t);
            }
        }
    }
}

#[cfg(test)]
mod inline_layout_tests {
    use super::*;

    fn rendered(md: &str, width: usize) -> Vec<String> {
        let blocks = parse_markdown_content_ext(md, false);
        render_content_blocks(&blocks, Some(width))
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect())
            .collect()
    }

    #[test]
    fn inline_marks_keep_surrounding_spaces() {
        // 回归：逐 Text 事件调用 split_whitespace 折行会吃掉片段首尾空格，
        // "with **bold** inside" 被粘成 "withboldinside"
        let lines = rendered("with **bold** inside and `code` here\n", 80);
        let body = lines.join("\n");
        assert!(
            body.contains("with bold inside and code here"),
            "行内标记两侧空格丢失: {:?}",
            body
        );
    }

    #[test]
    fn paragraph_with_inline_marks_wraps_within_width() {
        // 回归：折行在每个 Text 事件里各自进行，片段单看都不超宽，
        // 拼回同一行后整段远超终端宽度，右侧被裁掉
        let md = "这是一个比较长的段落，包含 **加粗文字** 和 *斜体* 以及 `inline_code`，\
                  还有一个 [链接](https://example.com/very/long/path)，用来测试折行。\n";
        for &w in &[40usize, 60, 80] {
            for line in rendered(md, w) {
                assert!(
                    display_width(line.as_str()) <= w,
                    "宽度 {} 下溢出: {:?}",
                    w,
                    line
                );
            }
        }
    }

    #[test]
    fn code_block_keeps_indentation_and_aligns_with_border() {
        // 回归：wrap_text_to_width 曾用 split_whitespace 重组文本，代码块的
        // 前导缩进全部被吃掉，整段代码顶到最左侧
        let md = "```rust\nfn main() {\n    let x = 42;\n}\n```\n";
        let lines = rendered(md, 80);
        assert!(
            lines.iter().any(|l| l == "      let x = 42;"),
            "代码缩进丢失或未与边框对齐: {:?}",
            lines
        );
        // 正文与 "  ┌" / "  └" 边框同起于第 2 列
        assert!(lines.iter().any(|l| l.starts_with("  fn main() {")));
    }

    /// 围栏的上下边框 + 正文行（跳过块前后的空行）
    fn fence_parts(lines: &[String]) -> (String, String, Vec<String>) {
        let top = lines
            .iter()
            .find(|l| l.starts_with("  ┌"))
            .expect("上边框必须渲染")
            .clone();
        let bottom = lines
            .iter()
            .find(|l| l.starts_with("  └"))
            .expect("下边框必须渲染")
            .clone();
        let body = lines
            .iter()
            .filter(|l| !l.trim().is_empty() && **l != top && **l != bottom)
            .cloned()
            .collect();
        (top, bottom, body)
    }

    #[test]
    fn code_fence_hugs_widest_content_line() {
        // 回归：围栏宽度写死 40.min(wrap_width)，而正文按 wrap_width - 2 折行 ——
        // 宽终端里一行 CJK 正文轻松超过 40 列，围栏只框住左边一小截，
        // 正文整片从框子右侧溢出去，看起来像框画歪了
        let md = "```\n\
                  第 1 步： 配置管理 （解耦环境，方便后续所有工作）\n\
                  第 2 步： 接入真实行情数据源\n\
                  第 3 步： 测试覆盖 + 部署\n\
                  ```\n";
        let lines = rendered(md, 100);
        let (top, bottom, body) = fence_parts(&lines);
        let widest = body.iter().map(|l| display_width(l)).max().unwrap_or(0);
        assert!(widest > 40, "样例正文必须超过旧的 40 列硬上限: {}", widest);
        assert_eq!(
            display_width(&top),
            widest,
            "上边框没有贴住最宽的正文行\n top: {:?}\n body: {:?}",
            top,
            body
        );
        assert_eq!(
            display_width(&bottom),
            display_width(&top),
            "上下边框不同宽: {:?} / {:?}",
            top,
            bottom
        );
    }

    #[test]
    fn unlabeled_code_fence_has_no_notch_at_top_left() {
        // 回归：无语言标签时上边框写成 "  ┌ " + dash，比下边框晚一列起笔，
        // 左上角凭空多出一个缺口
        let lines = rendered("```\nplain\n```\n", 80);
        let (top, bottom, _) = fence_parts(&lines);
        assert!(top.starts_with("  ┌─"), "左上角有缺口: {:?}", top);
        assert!(bottom.starts_with("  └─"), "左下角有缺口: {:?}", bottom);
    }

    #[test]
    fn labeled_code_fence_keeps_label_and_one_dash() {
        // 语言标签比正文还宽时，围栏不能被正文压得放不下标签
        let lines = rendered("```typescript\nx\n```\n", 80);
        let (top, bottom, _) = fence_parts(&lines);
        assert!(
            top.starts_with("  ┌ typescript ─"),
            "语言标签或其后的 dash 丢失: {:?}",
            top
        );
        assert_eq!(
            display_width(&bottom),
            display_width(&top),
            "上下边框不同宽: {:?} / {:?}",
            top,
            bottom
        );
    }

    #[test]
    fn code_fence_never_exceeds_wrap_width() {
        let md =
            "```rust\nlet very_long_identifier_name = compute_something_expensive(a, b, c);\n```\n";
        for &w in &[20usize, 32, 48, 80] {
            let lines = rendered(md, w);
            for line in &lines {
                assert!(
                    display_width(line) <= w,
                    "宽度 {} 下溢出 {} 列: {:?}",
                    w,
                    display_width(line),
                    line
                );
            }
            let (top, bottom, _) = fence_parts(&lines);
            assert_eq!(
                display_width(&top),
                display_width(&bottom),
                "宽度 {} 下上下边框不同宽: {:?} / {:?}",
                w,
                top,
                bottom
            );
        }
    }

    #[test]
    fn nested_list_keeps_siblings_adjacent() {
        // 回归：flush 在无内容时也塞一个空行，子列表结束后同级下一项被空行隔开
        let md = "- A\n  - A1\n  - A2\n- B\n";
        let lines = rendered(md, 80);
        let b = lines
            .iter()
            .position(|l| l.contains('B'))
            .expect("最后一项必须渲染");
        assert!(
            !lines[b - 1].trim().is_empty(),
            "子列表结束后多出空行: {:?}",
            lines
        );
    }

    #[test]
    fn long_list_item_wraps_with_hanging_indent() {
        let md = "- 这一项内容很长很长很长很长很长很长很长很长很长很长很长很长很长很长，需要折行\n";
        let lines = rendered(md, 40);
        assert!(lines.len() >= 2, "长条目必须折行: {:?}", lines);
        assert!(
            lines[1].starts_with("  ") && !lines[1].starts_with("  •"),
            "续行未做悬挂缩进: {:?}",
            lines[1]
        );
    }

    #[test]
    fn blockquote_continuation_keeps_bar() {
        let md = "> 引用内容很长很长很长很长很长很长很长很长很长很长很长很长很长很长很长\n";
        let lines = rendered(md, 40);
        let quoted: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
        assert!(quoted.len() >= 2, "长引用必须折行: {:?}", lines);
        assert!(
            quoted.iter().all(|l| l.starts_with('│')),
            "折行后的引用缺少竖线前缀: {:?}",
            quoted
        );
    }
}

#[cfg(test)]
mod safe_boundary_tests {
    use super::*;

    /// 切分后两部分拼接必须还原原文，且切点落在空行边界或围栏起始行。
    fn assert_roundtrip(content: &str) {
        let (stable, unstable) = split_markdown_at_safe_boundary(content);
        assert_eq!(
            format!("{}{}", stable, unstable),
            content,
            "切分后无法还原原文"
        );
    }

    #[test]
    fn mixed_fence_markers_do_not_close_each_other() {
        // 回归：旧逻辑用 starts_with("```") || starts_with("~~~") 无脑翻转围栏状态，
        // ~~~ 会错误关闭 ``` 开启的代码块，导致块内空行被当安全边界切开代码块
        let content = "正文段落。\n\n```rust\nfn main() {}\n\n~~~\nlet x = 1;\n";
        assert_roundtrip(content);
        let (stable, unstable) = split_markdown_at_safe_boundary(content);
        assert!(
            !stable.contains("```") && !stable.contains("~~~"),
            "代码块被切进前半部分: {:?}",
            stable
        );
        assert!(
            unstable.contains("```"),
            "代码块应完整留在后半: {:?}",
            unstable
        );
    }

    #[test]
    fn short_fence_is_not_a_marker() {
        // 回归：两个反引号不构成围栏，不应翻转状态
        let content = "段落一。\n\n``not a fence\n\n段落二。\n";
        assert_roundtrip(content);
        let (stable, _) = split_markdown_at_safe_boundary(content);
        assert!(
            stable.contains("``not a fence"),
            "短围栏行不应触发代码块切分: {:?}",
            stable
        );
    }

    #[test]
    fn deeply_indented_fence_is_not_a_marker() {
        // 回归：缩进 4 空格以上是代码内容，不是围栏；trim_start 误判会翻转状态
        let content = "段落一。\n\n    ```\n    indent code\n    ```\n\n段落二。\n";
        assert_roundtrip(content);
        let (stable, _) = split_markdown_at_safe_boundary(content);
        assert!(
            stable.contains("    ```"),
            "缩进代码不应被当作围栏切开: {:?}",
            stable
        );
    }

    #[test]
    fn fence_at_offset_zero_goes_entirely_to_unstable() {
        // 回归：未闭合围栏从偏移 0 开始时，旧逻辑返回 (全部, 空)，
        // 把代码块留在前半、违反"代码块整体留在后半"的契约
        let content = "```rust\nfn main() {}\n\nmore code\n";
        let (stable, unstable) = split_markdown_at_safe_boundary(content);
        assert!(
            stable.is_empty(),
            "代码块从 0 开始时前半应为空: {:?}",
            stable
        );
        assert_eq!(unstable, content, "代码块应整体留在后半");
        assert_roundtrip(content);
    }

    #[test]
    fn table_without_leading_pipe_is_not_cut() {
        // 回归：GFM 允许无前导管道的表格，旧逻辑只认 '|' 开头，可能把表格切成两半
        let content = "前文。\n\nA | B\n--- | ---\n1 | 2\n";
        assert_roundtrip(content);
        let (stable, unstable) = split_markdown_at_safe_boundary(content);
        assert!(
            stable.contains("A | B") && stable.contains("--- | ---") && stable.contains("1 | 2"),
            "表格应完整保留，不被切开: stable={:?} unstable={:?}",
            stable,
            unstable
        );
    }

    #[test]
    fn shorter_closing_fence_does_not_close() {
        // 回归：关闭围栏长度必须 >= 开启围栏，'``' 不能关闭 '```'
        let content = "正文。\n\n````\ncode\n``\nstill code\n";
        assert_roundtrip(content);
        let (stable, unstable) = split_markdown_at_safe_boundary(content);
        assert!(
            !stable.contains("````"),
            "短围栏不应关闭长围栏，代码块应整体留在后半: {:?}",
            stable
        );
        assert!(unstable.contains("````"), "代码块应完整留在后半");
    }
}

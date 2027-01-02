use ratatui::layout::HorizontalAlignment as Alignment;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use regex::Regex;
use std::sync::OnceLock;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::ui::themes::ThemeManager;

/// Detect language from content for syntax highlighting
fn detect_language_from_content(content: &str) -> &'static str {
    let trimmed = content.trim();

    // JSON detection
    if ((trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']')))
        && serde_json::from_str::<serde_json::Value>(trimmed).is_ok()
    {
        return "json";
    }

    // YAML detection (simple heuristic)
    if trimmed.contains("---") && (trimmed.contains(": ") || trimmed.contains(":\n")) {
        return "yaml";
    }

    // TOML detection
    if trimmed.contains("[[") && trimmed.contains("]]") && trimmed.contains("=") {
        return "toml";
    }

    // HTML detection
    if trimmed.starts_with("<!DOCTYPE") || trimmed.starts_with("<html") || trimmed.contains("</") {
        return "html";
    }

    // CSS detection
    if trimmed.contains("{")
        && trimmed.contains("}")
        && trimmed.contains(":")
        && !trimmed.contains("def ")
        && !trimmed.contains("function ")
    {
        return "css";
    }

    // Python detection
    if trimmed.contains("def ") && trimmed.contains(":") && !trimmed.contains("{") {
        return "python";
    }

    // JavaScript/TypeScript detection
    if (trimmed.contains("function ")
        || trimmed.contains("=>")
        || trimmed.contains("const ")
        || trimmed.contains("let "))
        && (trimmed.contains("{") || trimmed.contains(";"))
    {
        return "javascript";
    }

    // Rust detection
    if trimmed.contains("fn ") && (trimmed.contains("let ") || trimmed.contains("->")) {
        return "rust";
    }

    // Go detection
    if trimmed.contains("func ") && trimmed.contains("package ") {
        return "go";
    }

    // Java detection
    if trimmed.contains("public class ")
        || trimmed.contains("private ") && trimmed.contains("void ")
    {
        return "java";
    }

    // Shell detection
    if trimmed.starts_with("#!/bin/bash")
        || trimmed.starts_with("#!/bin/sh")
        || trimmed.contains("#!/usr/bin/env bash")
    {
        return "shell";
    }

    // SQL detection
    if trimmed.contains("SELECT ") && trimmed.contains("FROM ") {
        return "sql";
    }

    // XML detection
    if trimmed.starts_with("<?xml") || trimmed.starts_with("<") && trimmed.contains("xmlns:") {
        return "xml";
    }

    "unknown"
}

static ANSI_REGEX: OnceLock<Regex> = OnceLock::new();

/// 一个字符串占用的终端列数 —— **必须与 ratatui 的度量一致**。
///
/// ratatui 按 `UnicodeWidthStr::width()`（非 CJK 变体）分配缓冲区单元格，
/// 折行也用同一个函数：见 `ratatui-core/src/text/span.rs` 的 `Span::width`
/// 与 `ratatui-widgets/src/reflow.rs` 的 `grapheme.symbol.width()`。
///
/// 因此排版计算只能用 `width()`。改用 `width_cjk()` 会把 East-Asian
/// *Ambiguous* 字符算成 2 列而 ratatui 只给 1 列 —— 而这套 UI 恰好到处都是
/// 这类字符：`─ │ ┌ ┬ └`（表格与代码块边框）、`•`（列表标记）、`→ …`、
/// 希腊字母与西里尔字母。每出现一个就错位一列，表现为表格右边框逐行左移、
/// 段落提前折行、悬挂缩进歪一格。
///
/// 真正的 CJK 汉字/假名/谚文是 Wide 或 Fullwidth，两个函数都返回 2，
/// 所以中文排版不受影响。
pub fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// 单个字符占用的终端列数，度量口径同 [`display_width`]。
pub fn char_display_width(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(0)
}

/// 把 `lines[scroll..]` 逐格写进 `area`，超出右边界的部分截断。
///
/// 聊天区不走 `Paragraph`，而是直接写缓冲区 —— 单元格位置稳定，ratatui 的
/// 帧间 diff 才能只重绘变化的格子（长会话滚动时这是主要的性能来源）。
///
/// 光标按 ratatui 字素簇的显示宽度推进：组合音标与 ZWJ emoji 必须一起写入，
/// 不能逐 char 丢弃零宽部分，否则字形被拆开，后面的边框也会错位。
/// 用 `width_cjk` 会把 East-Asian *Ambiguous* 字符（表格边框 `─ │ ┌ ┬ └`、
/// 列表标记 `•`、`→ … ▌`、希腊/西里尔字母）每出现一个就多跳一格，造成表格错行、
/// 缩进歪斜。真正的宽字符（CJK / emoji）两个函数都返回 2，不受影响。
///
/// 内容格在写入时重置旧样式，避免 `set_style` 的增量合并残留背景或修饰符；
/// 行尾单独清空，不预先清整行。宽字符越界仍整字丢弃。
pub fn write_lines_to_buffer(
    buf: &mut ratatui::buffer::Buffer,
    area: ratatui::layout::Rect,
    lines: &[Line<'_>],
    scroll: usize,
) {
    let right = area.x.saturating_add(area.width);
    for y in 0..area.height {
        let row = area.y + y;
        let Some(line) = scroll.checked_add(y as usize).and_then(|i| lines.get(i)) else {
            for cx in area.x..right {
                if let Some(cell) = buf.cell_mut((cx, row)) {
                    cell.reset();
                }
            }
            continue;
        };
        let mut cx = area.x;
        'spans: for span in &line.spans {
            for grapheme in span.styled_graphemes(line.style) {
                let w = display_width(grapheme.symbol);
                if w == 0 {
                    continue;
                }
                let w = w as u16;
                // 宽字素放不下就整体停止，不能写入半个字形或拆开 emoji。
                if cx.saturating_add(w) > right {
                    break 'spans;
                }
                if let Some(cell) = buf.cell_mut((cx, row)) {
                    cell.reset();
                    cell.set_symbol(grapheme.symbol).set_style(grapheme.style);
                }
                // 宽字素的后续格也覆盖旧内容，并继承底色。
                for offset in 1..w {
                    if let Some(cell) = buf.cell_mut((cx + offset, row)) {
                        cell.reset();
                        cell.set_char(' ').set_style(grapheme.style);
                    }
                }
                cx = cx.saturating_add(w);
            }
        }
        // 只清内容未覆盖的尾部；旧实现先清整行再写，等于每格至少写两次。
        for x in cx..right {
            if let Some(cell) = buf.cell_mut((x, row)) {
                cell.reset();
            }
        }
    }
}

/// Truncate a string to fit within `max_width` display cells, appending "..." if needed.
/// Uses Unicode display width, safe for CJK and other wide chars.
pub fn truncate_to_display_width(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let width = display_width(s);
    if width <= max_width {
        return s.to_string();
    }
    // 极窄区域放不下三个 ASCII 点；单字符省略号仍然只占 1 列。
    // 旧实现返回 "..."，在 1/2 列的输入框、状态栏里反而比限制更宽。
    if max_width < 3 {
        return "…".to_string();
    }
    let suffix = "...";
    let suffix_w = 3; // "..." is always 3 ASCII chars = 3 cells
    let target = max_width.saturating_sub(suffix_w);
    let mut result = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = char_display_width(c);
        if w + cw > target {
            break;
        }
        result.push(c);
        w += cw;
    }
    result.push_str(suffix);
    result
}

/// ratatui Span 序列的显示宽度，度量口径同 [`display_width`]。
pub fn line_spans_display_width(spans: &[Span]) -> usize {
    spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum()
}

/// Split a span's content at a display-width boundary.
/// Returns (part that fits within `max_width`, remainder).
fn split_span_at_width(content: &str, max_width: usize) -> (String, String) {
    let mut w = 0usize;
    let mut fitted = String::new();
    let mut rest = String::new();
    let mut full = false;
    for c in content.chars() {
        let cw = char_display_width(c);
        if !full && w + cw <= max_width {
            fitted.push(c);
            w += cw;
        } else {
            full = true;
            rest.push(c);
        }
    }
    (fitted, rest)
}

/// Truncate styled spans to a maximum display width (drops the overflow, caller
/// may append an ellipsis span). Equivalent of the reference implementation's
/// ANSI-aware slicing for truncation.
pub fn truncate_spans_to_width(spans: &[Span<'static>], max_width: usize) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut remaining = max_width;
    for span in spans {
        if remaining == 0 {
            break;
        }
        let w = display_width(span.content.as_ref());
        if w <= remaining {
            remaining -= w;
            out.push(span.clone());
        } else {
            let (fitted, _) = split_span_at_width(&span.content, remaining);
            if !fitted.is_empty() {
                out.push(Span::styled(fitted, span.style));
            }
            break;
        }
    }
    out
}

/// Hard-wrap styled spans into rows of at most `wrap_width` display columns.
/// Mirrors the reference implementation: long lines are sliced at fixed width
/// boundaries while preserving ANSI-derived styles (not word-wrapped).
pub fn wrap_spans_to_width(
    spans: Vec<Span<'static>>,
    wrap_width: usize,
) -> Vec<Vec<Span<'static>>> {
    let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for span in spans {
        let mut rest_content = span.content.to_string();
        let style = span.style;
        while !rest_content.is_empty() {
            let space = wrap_width.saturating_sub(used);
            if space == 0 {
                rows.push(std::mem::take(&mut current));
                used = 0;
                continue;
            }
            let (fitted, rest) = split_span_at_width(&rest_content, space);
            if fitted.is_empty() {
                if used > 0 {
                    // Wide char doesn't fit the remaining columns — flush the
                    // row and retry at the start of the next row.
                    rows.push(std::mem::take(&mut current));
                    used = 0;
                    continue;
                }
                // Char is wider than the whole row width — drop it to avoid
                // an infinite loop.
                let mut chars = rest_content.chars();
                chars.next();
                rest_content = chars.as_str().to_string();
                continue;
            }
            used += display_width(fitted.as_str());
            current.push(Span::styled(fitted, style));
            rest_content = rest;
        }
    }
    if !current.is_empty() || rows.is_empty() {
        rows.push(current);
    }
    rows
}

/// Strip ALL ANSI escape sequences — complete, partial, and malformed.
/// Bash output often contains broken sequences (truncated pipes, partial writes).
/// We must consume everything from ESC until a safe boundary to prevent leaked chars.
pub fn strip_ansi_codes(s: &str) -> String {
    strip_ansi_sequences(s, false)
}

/// 仅保留合法 SGR，其他终端控制序列不能进入工具输出。
pub(crate) fn strip_ansi_controls(s: &str) -> String {
    strip_ansi_sequences(s, true)
}

fn strip_ansi_sequences(s: &str, preserve_sgr: bool) -> String {
    let regex = ANSI_REGEX.get_or_init(|| {
        Regex::new(concat!(
            r"\x1b\[[0-?]*[ -/]*[@-~]", // CSI: parameter, intermediate and final bytes
            r"|\x1b\[[0-?]*[ -/]*",     // Broken CSI: no final byte
            r"|\x1b\].*?(\x07|\x1b\\)", // OSC: ESC ] ... (BEL or ST)
            r"|\x1b\][^\x07\x1b]*",     // Broken OSC: ESC ] ... (no terminator)
            r"|\x1b[PX^_].*?\x1b\\",    // DCS/SOS/PM/APC ... ST
            r"|\x1b.",                  // Lone ESC + one char (any)
        ))
        .unwrap()
    });
    regex
        .replace_all(s, |captures: &regex::Captures<'_>| {
            let sequence = &captures[0];
            if preserve_sgr
                && sequence.starts_with("\x1b[")
                && sequence.ends_with('m')
                && sequence[2..sequence.len() - 1]
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b';')
            {
                sequence.to_string()
            } else {
                String::new()
            }
        })
        .into_owned()
}

pub fn parse_ansi_text(text: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut current_style = Style::default();
    let mut current_text = String::new();
    let mut chars = text.chars().peekable();

    while let Some(c) = chars.next() {
        if c != '\x1b' {
            current_text.push(c);
            continue;
        }
        // ESC found — flush accumulated text
        if !current_text.is_empty() {
            spans.push(Span::styled(current_text.clone(), current_style));
            current_text.clear();
        }

        match chars.peek().copied() {
            Some('[') => {
                chars.next(); // consume '['
                let mut params = String::new();
                // ECMA-48 参数包括冒号（Kitty 按键事件），不能留下 `3u` 等片段。
                while let Some(&pc) = chars.peek() {
                    if ('0'..='?').contains(&pc) {
                        params.push(chars.next().unwrap());
                    } else {
                        break;
                    }
                }
                let mut has_intermediate = false;
                while chars.peek().is_some_and(|pc| (' '..='/').contains(pc)) {
                    has_intermediate = true;
                    chars.next();
                }
                // 只消费合法终止字节；不把截断序列后的换行或中文吞掉。
                if let Some(term) = chars.peek().copied().filter(|pc| ('@'..='~').contains(pc)) {
                    chars.next();
                    if term == 'm' && !has_intermediate {
                        // SGR: apply style
                        if params.is_empty() {
                            current_style = Style::default();
                        } else {
                            let param_list: Vec<&str> = params.split(';').collect();
                            current_style = apply_sgr_params(current_style, &param_list);
                        }
                    }
                    // Non-m: cursor/erase/etc. — silently consumed
                }
            }
            Some(']') => {
                // OSC: ESC ] ... BEL or ESC ] ... ST
                chars.next(); // consume ']'
                for pc in chars.by_ref() {
                    if pc == '\x07' {
                        break;
                    }
                    if pc == '\x1b' {
                        // ST: ESC backslash
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            _ => {
                // Unknown ESC sequence: consume one char as fallback
                chars.next();
            }
        }
    }

    if !current_text.is_empty() {
        spans.push(Span::styled(current_text, current_style));
    }
    if spans.is_empty() {
        spans.push(Span::raw(""));
    }
    spans
}

/// Apply a full SGR parameter list to a style, with look-ahead support for
/// 256-color (`38;5;N` / `48;5;N`) and truecolor (`38;2;R;G;B` / `48;2;R;G;B`).
/// 对标参考实现 `<Ansi>` 组件的完整色彩支持。
fn apply_sgr_params(mut style: Style, params: &[&str]) -> Style {
    let mut i = 0;
    while i < params.len() {
        match params[i] {
            "0" => style = Style::default(),
            "1" => style = style.add_modifier(Modifier::BOLD),
            "2" => style = style.add_modifier(Modifier::DIM),
            "3" => style = style.add_modifier(Modifier::ITALIC),
            "4" => style = style.add_modifier(Modifier::UNDERLINED),
            "7" => style = style.add_modifier(Modifier::REVERSED),
            "9" => style = style.add_modifier(Modifier::CROSSED_OUT),
            "22" => {
                style = style.remove_modifier(Modifier::BOLD);
                style = style.remove_modifier(Modifier::DIM);
            }
            "23" => style = style.remove_modifier(Modifier::ITALIC),
            "24" => style = style.remove_modifier(Modifier::UNDERLINED),
            "29" => style = style.remove_modifier(Modifier::CROSSED_OUT),
            "30" => style = style.fg(Color::Black),
            "31" => style = style.fg(Color::Red),
            "32" => style = style.fg(Color::Green),
            "33" => style = style.fg(Color::Yellow),
            "34" => style = style.fg(Color::Blue),
            "35" => style = style.fg(Color::Magenta),
            "36" => style = style.fg(Color::Cyan),
            "37" => style = style.fg(Color::Gray),
            "39" => style = style.fg(Color::Reset),
            "40" => style = style.bg(Color::Black),
            "41" => style = style.bg(Color::Red),
            "42" => style = style.bg(Color::Green),
            "43" => style = style.bg(Color::Yellow),
            "44" => style = style.bg(Color::Blue),
            "45" => style = style.bg(Color::Magenta),
            "46" => style = style.bg(Color::Cyan),
            "47" => style = style.bg(Color::Gray),
            "49" => style = style.bg(Color::Reset),
            "90" => style = style.fg(Color::DarkGray),
            "91" => style = style.fg(Color::LightRed),
            "92" => style = style.fg(Color::LightGreen),
            "93" => style = style.fg(Color::LightYellow),
            "94" => style = style.fg(Color::LightBlue),
            "95" => style = style.fg(Color::LightMagenta),
            "96" => style = style.fg(Color::LightCyan),
            "97" => style = style.fg(Color::White),
            "100" => style = style.bg(Color::DarkGray),
            "101" => style = style.bg(Color::LightRed),
            "102" => style = style.bg(Color::LightGreen),
            "103" => style = style.bg(Color::LightYellow),
            "104" => style = style.bg(Color::LightBlue),
            "105" => style = style.bg(Color::LightMagenta),
            "106" => style = style.bg(Color::LightCyan),
            "107" => style = style.bg(Color::White),
            "38" | "48" => {
                let is_fg = params[i] == "38";
                // 38;5;N (256-color) or 38;2;R;G;B (truecolor)
                if i + 1 < params.len() {
                    let color = match params[i + 1] {
                        "5" if i + 2 < params.len() => {
                            params[i + 2].parse::<u8>().ok().map(Color::Indexed)
                        }
                        "2" if i + 4 < params.len() => {
                            let (r, g, b) = (
                                params[i + 2].parse::<u8>().ok(),
                                params[i + 3].parse::<u8>().ok(),
                                params[i + 4].parse::<u8>().ok(),
                            );
                            match (r, g, b) {
                                (Some(r), Some(g), Some(b)) => Some(Color::Rgb(r, g, b)),
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    if let Some(c) = color {
                        style = if is_fg { style.fg(c) } else { style.bg(c) };
                    }
                    // Skip consumed sub-params (5;N or 2;R;G;B); unknown forms
                    // skip only the mode byte to avoid swallowing content params.
                    i += match params.get(i + 1) {
                        Some(&"5") => 2,
                        Some(&"2") => 4,
                        _ => 1,
                    };
                }
            }
            _ => {} // Ignore unsupported
        }
        i += 1;
    }
    style
}

pub fn get_spinner_anim() -> &'static str {
    // ASCII spinner is more portable across terminals/codepages and avoids glyph width issues.
    const SPINNERS: &[&str] = &["|", "/", "-", "\\"];
    let idx = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as usize
        / 100
        % SPINNERS.len();
    SPINNERS[idx]
}

use crate::utils::markdown_parser::{
    parse_markdown_content_ext, render_content_blocks, render_markdown_incremental,
};

pub fn build_assistant_body_block(
    content: &str,
    is_streaming: bool,
    wrap_width: usize,
) -> Vec<Line<'static>> {
    if is_streaming {
        // During streaming, use incremental rendering: only re-parse the last paragraph
        let (stable, unstable) = render_markdown_incremental(content, Some(wrap_width));
        let mut lines = stable;
        // 拼接处补一个空行：stable 尾部空行已被裁剪，块间距保持固定一行
        if !lines.is_empty() && !unstable.is_empty() {
            lines.push(Line::from(""));
        }
        lines.extend(unstable);
        // 最终归一：连续空行折叠为一行，杜绝流式期间出现双空行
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
        collapsed
    } else {
        let blocks = parse_markdown_content_ext(content, false);
        render_content_blocks(&blocks, Some(wrap_width))
    }
}

/// Word-aware text wrapping — wraps at whitespace boundaries, hard-breaks long words.
/// Safe for CJK via UnicodeWidthChar. 截断也必须**有提示**：静默截尾会让用户
/// 以为内容丢了/程序错了，所以超限行在尾部显式标注省略量。
///
/// 保留原文空白：行首缩进（代码块）与词间连续空格都不会被折叠，
/// 只有折行断点处的空格被丢弃（与终端/浏览器的折行行为一致）。
pub fn wrap_text_to_width(text: &str, wrap_width: usize) -> Vec<String> {
    if wrap_width == 0 {
        return vec![String::new()];
    }
    let width = wrap_width.max(1);
    // 1 列容不下 CJK/emoji 等宽字符：用 1 列的省略号占位。直接切片会产出
    // 显示宽度 2 的行，在极窄终端越界；替换后再交给通用折行器。
    let chars: Vec<char> = text
        .chars()
        .take(MAX_WRAP_SOURCE_CHARS)
        .map(|c| {
            if width < 2 && char_display_width(c) > width {
                '…'
            } else {
                c
            }
        })
        .collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    let mut out: Vec<String> = wrap_char_ranges(&chars, width, width)
        .into_iter()
        .map(|(s, e)| chars[s..e].iter().collect())
        .collect();
    // 超限走显式提示，不许静默丢字：用户看到"截断了 N 字符"才知道去哪里找全文
    let dropped = text.chars().count().saturating_sub(chars.len());
    if dropped > 0 {
        out.push(format!("… [本行过长，省略了后面 {dropped} 字符]",));
    }
    out
}

/// 单行折行前允许保留的最大源字符数（防 OOM）。此前是 5000 且**静默**截尾 ——
/// 正文渲染路径（markdown 段落、代码块）都从这里过，正常回答里贴一段长 JSON /
/// 长 URL 就会在 5000 字符处无声少一截。上限放宽到 20 万，超限必须有可见提示。
pub(crate) const MAX_WRAP_SOURCE_CHARS: usize = 200_000;

/// 折行核心：按显示宽度对字符流做贪心断行，返回每行在 `chars` 中的区间 `[start, end)`。
///
/// 断点规则：
/// - `'\n'` 强制换行；
/// - 空格处可断，断点处的空格被丢弃（行尾不留空格）；
/// - 宽字符（CJK / emoji）两侧可断，实现逐字折行；
/// - 单个 token 比整行还宽（长 URL、长路径）时硬断。
///
/// 与按空白重组文本的实现不同，这里只切片不重写，因此：
/// 源行的前导缩进保留（代码块靠它对齐），词间的连续空格也保留
/// （`**bold**` 前后的空格曾被 `split_whitespace` 吃掉，粘成 "withboldinside"）。
///
/// `first_width` 用于首行，`rest_width` 用于续行（悬挂缩进场景）。
pub fn wrap_char_ranges(
    chars: &[char],
    first_width: usize,
    rest_width: usize,
) -> Vec<(usize, usize)> {
    let n = chars.len();
    if n == 0 {
        return Vec::new();
    }
    let cw = char_display_width;
    // 只含空白的行归一为空行，避免行尾残留空格
    fn push_line(out: &mut Vec<(usize, usize)>, chars: &[char], s: usize, e: usize) {
        if e > s && chars[s..e].iter().all(|c| c.is_whitespace()) {
            out.push((s, s));
        } else {
            out.push((s, e.max(s)));
        }
    }

    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut avail = first_width.max(1);
    // 当前行：start = 行首下标，end = 最后一个已放入字符之后，width = 可见宽度
    let mut start: Option<usize> = None;
    let mut end = 0usize;
    let mut width = 0usize;
    // 待定空格：只有后面还跟内容时才计入行宽
    let mut pending = 0usize;
    // 本源行尚未放下第一个词 —— 此时的空格是缩进，必须保留
    let mut keep_indent = true;
    // 本输出行已有词 —— 只有这样才允许软断行（避免缩进独占一行）
    let mut has_word = false;

    let mut i = 0usize;
    while i < n {
        let c = chars[i];
        if c == '\n' {
            let s = start.unwrap_or(i);
            push_line(&mut out, chars, s, end);
            start = None;
            end = 0;
            width = 0;
            pending = 0;
            keep_indent = true;
            has_word = false;
            avail = rest_width.max(1);
            i += 1;
            continue;
        }
        if c.is_whitespace() {
            let ws_start = i;
            let mut ws_w = 0usize;
            while i < n && chars[i].is_whitespace() && chars[i] != '\n' {
                ws_w += cw(chars[i]).max(1);
                i += 1;
            }
            match start {
                // 源行缩进：保留；折行断点处的空格：丢弃
                None if keep_indent => {
                    start = Some(ws_start);
                    end = i;
                    width = ws_w;
                }
                None => {}
                Some(_) => pending += ws_w,
            }
            continue;
        }
        // 取一个 token：单个宽字符，或一段连续窄字符
        let tok_start = i;
        if cw(c) >= 2 {
            i += 1;
        } else {
            while i < n && !chars[i].is_whitespace() && cw(chars[i]) < 2 {
                i += 1;
            }
        }
        let tok_w: usize = chars[tok_start..i].iter().map(|&ch| cw(ch)).sum();

        if has_word && width + pending + tok_w > avail {
            push_line(&mut out, chars, start.unwrap_or(tok_start), end);
            start = None;
            width = 0;
            pending = 0;
            avail = rest_width.max(1);
        }
        match start {
            None => {
                start = Some(tok_start);
                end = i;
                width = tok_w;
            }
            Some(_) => {
                end = i;
                width += pending + tok_w;
            }
        }
        pending = 0;
        keep_indent = false;
        has_word = true;

        // token 本身超过整行宽度（长 URL / 无空格长串）→ 硬断
        while width > avail {
            let s = start.unwrap_or(tok_start);
            let mut k = s;
            let mut acc = 0usize;
            while k < end {
                let ch_w = cw(chars[k]);
                if acc + ch_w > avail && k > s {
                    break;
                }
                acc += ch_w;
                k += 1;
            }
            if k == s {
                k = s + 1;
            }
            push_line(&mut out, chars, s, k);
            start = Some(k);
            width = chars[k..end].iter().map(|&ch| cw(ch)).sum();
            avail = rest_width.max(1);
            if k >= end {
                start = None;
                width = 0;
                has_word = false;
                break;
            }
        }
    }
    if let Some(s) = start {
        push_line(&mut out, chars, s, end);
    }
    if out.is_empty() {
        out.push((0, 0));
    }
    out
}

fn is_box_drawing(ch: char) -> bool {
    matches!(ch,
        '\u{2500}'..='\u{259F}' |  // Box Drawing + Block Elements
        '\u{2308}'..='\u{230F}' |  // Ceiling/Floor corners
        '\u{2370}'..='\u{237F}'    // APL symbols (includes ⎿ U+237F)
    )
}

/// Trim trailing lines that only contain whitespace and box-drawing characters.
/// These are visual artifacts from tool output using box-drawing formats
/// (e.g. trailing `│` lines with no actual content).
fn trim_trailing_visual_empty_lines(text: &str) -> &str {
    let mut end = text.len();
    for line in text.lines().rev() {
        let visually_empty = line.chars().all(|c| c.is_whitespace() || is_box_drawing(c));
        if visually_empty {
            end = line.as_ptr() as usize - text.as_ptr() as usize;
        } else {
            break;
        }
    }
    text[..end].trim_end()
}

/// Format a single line as pretty-printed JSON when it parses as a JSON
/// object/array (对标参考实现 tryFormatJson 的逐行处理，覆盖 ndjson/日志行)。
fn try_format_json_line(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.len() < 2 || (!trimmed.starts_with('{') && !trimmed.starts_with('[')) {
        return line.to_string();
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Ok(pretty) = serde_json::to_string_pretty(&val) {
            return pretty;
        }
    }
    line.to_string()
}

pub fn build_tool_body_block(
    content: &str,
    wrap_width: usize,
    expanded: bool,
) -> Vec<Line<'static>> {
    let theme = ThemeManager::current_theme();
    let tool_style = Style::default().fg(theme.tool_fg);
    if !expanded {
        // Collapsed: show first line (display-width truncated), don't wrap.
        // Wrapping short summaries (like "Found 4 file(s)") across multiple lines
        // makes the collapsed view harder to scan.
        let total_lines = content.lines().count();
        let clean_first = content.lines().next().unwrap_or("").trim();
        let clean_first = strip_ansi_codes(clean_first);
        let preview = truncate_to_display_width(&clean_first, wrap_width.saturating_sub(3));

        let mut result = vec![Line::from(Span::styled(preview, tool_style))];
        if total_lines > 1 {
            result.push(Line::from(vec![Span::styled(
                format!("... +{} lines", total_lines - 1),
                crate::ui::themes::theme::muted_style(),
            )]));
        }
        return result;
    }

    let content = trim_trailing_visual_empty_lines(content);

    // 尝试将单行 JSON 格式化为多行（提高可读性）
    let formatted_content = if content.starts_with('{') || content.starts_with('[') {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(content) {
            serde_json::to_string_pretty(&val).unwrap_or_else(|_| content.to_string())
        } else {
            content.to_string()
        }
    } else {
        content.to_string()
    };

    // 逐行 JSON 美化（对标参考实现 tryJsonFormatContent，长度上限一致）
    const MAX_JSON_FORMAT_LENGTH: usize = 10_000;
    let formatted_content = if formatted_content.len() <= MAX_JSON_FORMAT_LENGTH {
        formatted_content
            .split('\n')
            .map(try_format_json_line)
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        formatted_content
    };

    // Detect language for syntax highlighting
    let language = detect_language_from_content(&formatted_content);
    let use_syntax_highlight = language != "unknown";
    // 整块只建一次高亮状态，逐行顺序喂入；不再每行重新初始化 HighlightLines。
    let mut highlighter = use_syntax_highlight
        .then(|| crate::utils::syntax_highlight::LineHighlighter::new(language));

    let mut lines: Vec<Line<'static>> = Vec::new();
    const MAX_TOOL_LINES: usize = 2000;
    let mut line_count = 0;
    let mut consecutive_empty = 0;

    for line in formatted_content.lines() {
        if line_count >= MAX_TOOL_LINES {
            lines.push(Line::from(vec![Span::styled(
                "... (output too long, truncated) ...".to_string(),
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            )]));
            break;
        }
        line_count += 1;

        // Strip ANSI codes from each line to prevent screen corruption
        let clean_line = strip_ansi_codes(line);
        let trimmed = clean_line.trim();

        // Collapse consecutive empty lines (keep at most 1)
        if trimmed.is_empty() {
            consecutive_empty += 1;
            if consecutive_empty <= 1 {
                lines.push(Line::from(""));
            }
            continue;
        }
        consecutive_empty = 0;

        // 带颜色输出的行：保留 ANSI 颜色渲染（对标参考实现 <Ansi> 组件），
        // 而不是剥掉全部转义序列导致彩色输出（git/ls/测试运行器等）褪色。
        if line.contains('\x1b') {
            let mut spans = parse_ansi_text(line);
            for span in &mut spans {
                span.style = tool_style.patch(span.style);
            }
            let rows = if line_spans_display_width(&spans) > wrap_width {
                wrap_spans_to_width(spans, wrap_width)
            } else {
                vec![spans]
            };
            for row in rows {
                lines.push(Line::from(row));
            }
            continue;
        }

        // Use syntax highlighting if language is detected
        if let Some(highlighter) = highlighter.as_mut() {
            let highlighted = highlighter.highlight_line(&clean_line);
            // Manual wrapping logic (CJK-aware width check)
            if line_spans_display_width(&highlighted.spans) > wrap_width {
                for wrapped in wrap_text_to_width(&clean_line, wrap_width) {
                    lines.push(Line::from(Span::styled(wrapped, tool_style)));
                }
            } else {
                lines.push(highlighted);
            }
        } else {
            // Enhanced rendering for lists and key-values
            let mut spans = Vec::new();

            // Check for list items
            if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
                spans.push(Span::styled(
                    "  • ",
                    crate::ui::themes::theme::muted_style(),
                ));
                spans.push(Span::styled(trimmed[2..].to_string(), tool_style));
            }
            // Check for JSON key-value patterns: "key": value
            //
            // `colon_pos > 1` 是必需的：行本身以 `": ` 开头时 `find` 返回 0，
            // `&trimmed[1..0]` 会直接切片越界（模型输出 `"": foo` 即可触发）。
            // key 为空或找不到 `": ` 时按普通行输出，不做切片。
            else if trimmed.starts_with('"') {
                if let Some(colon_pos) = trimmed.find("\": ").filter(|pos| *pos > 1) {
                    let key = &trimmed[1..colon_pos];
                    let val = &trimmed[colon_pos + 3..].trim_end_matches(',');
                    spans.push(Span::styled(
                        format!("\"{}\"", key),
                        Style::default().fg(theme.keyword),
                    ));
                    spans.push(Span::styled(": ", crate::ui::themes::theme::muted_style()));
                    spans.push(Span::styled(val.to_string(), tool_style));
                } else {
                    spans.push(Span::styled(clean_line.to_string(), tool_style));
                }
            }
            // Check for Key: Value patterns (simple heuristic)
            else if let Some(idx) = clean_line.find(": ") {
                let key = &clean_line[..idx];
                let val = &clean_line[idx + 2..];
                if !key.contains(char::is_whitespace) && key.len() < 30 {
                    spans.push(Span::styled(
                        key.to_string(),
                        Style::default().fg(theme.keyword),
                    ));
                    spans.push(Span::styled(": ", crate::ui::themes::theme::muted_style()));
                    spans.push(Span::styled(val.to_string(), tool_style));
                } else {
                    spans.push(Span::styled(clean_line.to_string(), tool_style));
                }
            }
            // Check for JSON brackets/braces (standalone)
            else if trimmed == "{" || trimmed == "}" || trimmed == "[" || trimmed == "]" {
                spans.push(Span::styled(
                    clean_line.to_string(),
                    crate::ui::themes::theme::muted_style(),
                ));
            }
            // Check for file paths
            else if (clean_line.contains('/') || clean_line.contains('\\'))
                && !clean_line.contains(' ')
            {
                spans.push(Span::styled(
                    clean_line.to_string(),
                    Style::default()
                        .fg(theme.link_fg)
                        .add_modifier(Modifier::UNDERLINED),
                ));
            } else {
                spans.push(Span::styled(clean_line.to_string(), tool_style));
            }

            // Manual wrapping logic (CJK-aware width check)
            if line_spans_display_width(&spans) > wrap_width {
                for wrapped in wrap_text_to_width(&clean_line, wrap_width) {
                    lines.push(Line::from(Span::styled(wrapped, tool_style)));
                }
            } else {
                lines.push(Line::from(spans));
            }
        }
    }
    lines
}

pub fn build_user_body_block(content: &str, wrap_width: usize) -> Vec<Line<'static>> {
    if wrap_width == 0 {
        return vec![];
    }
    // 底色板走当前主题的 `user_message_bg`：13 套主题都定义了这个字段、
    // 却一直没有渲染引用 —— 用户消息「> 」与 assistant 正文毫无视觉区分。
    // 深色主题配深灰底、浅色主题配浅灰底，与 `Theme::user_fg` 同一套来源。
    let theme = ThemeManager::current_theme();
    let user_style = Style::default().fg(theme.user_fg).bg(theme.user_message_bg);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for line in content.lines() {
        let clean = strip_ansi_codes(line);
        if line_spans_display_width(&[Span::raw(&clean)]) <= wrap_width {
            lines.push(pad_line_to_width(
                Span::styled(clean, user_style),
                wrap_width,
            ));
        } else {
            for wrapped in wrap_text_to_width(&clean, wrap_width) {
                lines.push(pad_line_to_width(
                    Span::styled(wrapped, user_style),
                    wrap_width,
                ));
            }
        }
    }
    lines
}

/// 给一条 span 打底色并补空格填充到指定显示宽度。
///
/// 底色板要"整行铺满"才好看：只给文字部分在不补格的情况下，同一消息里长行短行
/// 的底色块参差不齐。补的空格继承同一个样式，`write_lines_to_buffer` 会把
/// `bg` 写进那些格子。
fn pad_line_to_width(content_span: Span<'static>, target_width: usize) -> Line<'static> {
    let span_style = content_span.style;
    let current = line_spans_display_width(std::slice::from_ref(&content_span));
    if current >= target_width {
        return Line::from(content_span);
    }
    let pad = " ".repeat(target_width - current);
    Line::from(vec![content_span, Span::styled(pad, span_style)])
}

/// 提取 hunk 头末尾的章节或函数名，不向用户暴露原始 patch 语法。
pub fn hunk_header_context(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("@@")?;
    let end = rest.find("@@")?;
    let context = rest[end + 2..].trim();
    if context.is_empty() {
        None
    } else {
        Some(context)
    }
}

/// 面向用户的分段位置：优先显示章节名，否则显示新文件中的实际行区间。
pub fn format_hunk_header(line: &str) -> String {
    if let Some(context) = hunk_header_context(line) {
        return context.to_string();
    }
    let Some((old_range, new_range)) = parse_hunk_ranges(line) else {
        return crate::core::i18n::t1("ui.tool.diff_section");
    };
    // 纯删除 hunk 在新文件中没有内容，定位到旧文件的实际删除范围。
    let (start, count) = if new_range.1 == 0 {
        old_range
    } else {
        new_range
    };
    let range = if count > 1 {
        format!("{}–{}", start, start.saturating_add(count - 1))
    } else {
        start.to_string()
    };
    crate::core::i18n::t1("ui.tool.diff_location").replace("{range}", &range)
}

/// 返回 hunk 范围；省略计数表示一行，显式零表示该侧没有内容。
fn parse_diff_range(part: &str, sign: char) -> Option<(usize, usize)> {
    let mut parts = part.strip_prefix(sign)?.split(',');
    let start = parts.next()?.parse().ok()?;
    let count = parts.next().map(str::parse).transpose().ok()?.unwrap_or(1);
    if parts.next().is_some() {
        return None;
    }
    Some((start, count))
}

/// 仅接受完整的 unified diff hunk 定位头，避免把普通文本误当行号。
fn parse_hunk_ranges(line: &str) -> Option<((usize, usize), (usize, usize))> {
    let mut parts = line.split_whitespace();
    if parts.next()? != "@@" {
        return None;
    }
    let old = parse_diff_range(parts.next()?, '-')?;
    let new = parse_diff_range(parts.next()?, '+')?;
    (parts.next()? == "@@").then_some((old, new))
}

/// 文件头可携带制表符分隔的时间戳；路径中的普通空格属于文件名。
fn diff_header_path(path: &str) -> &str {
    let path = path.split('\t').next().unwrap_or(path).trim();
    path.strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path)
}

fn diff_language(path: &str) -> &'static str {
    crate::utils::syntax_highlight::language_for_path(path)
}

pub fn build_diff_block(diff_content: &str, wrap_width: usize) -> Vec<Line<'static>> {
    let (mut metadata, mut body) = build_diff_block_parts(diff_content, wrap_width);
    metadata.append(&mut body);
    metadata
}

/// 渲染 diff 正文；文件路径直接位于对应 diff 段前，纯行号分段标题不再展示。
pub fn build_diff_block_parts(
    diff_content: &str,
    wrap_width: usize,
) -> (Vec<Line<'static>>, Vec<Line<'static>>) {
    let theme = ThemeManager::current_theme();
    let metadata_lines = Vec::new();
    let mut lines = Vec::new();
    if wrap_width == 0 {
        return (metadata_lines, lines);
    }

    // 文件语言随行保存，后续文件不能改变前一个文件的高亮。
    let mut language = "text";
    let mut old_path = String::new();
    struct DiffLine {
        line_type: u8, // 0: 其他，1: 分段标题，2: 新增，3: 删除，4: 上下文，5: 文件，6: 不可见 hunk 边界
        old_line: Option<usize>,
        new_line: Option<usize>,
        content: String,
        language: &'static str,
    }

    let mut parsed_lines: Vec<DiffLine> = Vec::new();
    let mut current_old_line = 0;
    let mut current_new_line = 0;
    let mut in_hunk = false;
    let mut remaining_old = 0usize;
    let mut remaining_new = 0usize;

    // Safety limit for parsing large diffs to prevent UI freeze
    const MAX_PARSE_LINES: usize = 3000;

    for (line_idx, raw_line) in diff_content.lines().enumerate() {
        if line_idx >= MAX_PARSE_LINES {
            break;
        }

        let line_string = if raw_line.contains('\x1b') {
            strip_ansi_codes(raw_line)
        } else {
            raw_line.to_string()
        };
        let line = line_string.as_str();

        // 只在 hunk 内容耗尽后解释文件头，避免把正文中以 ---/+++ 开始的行吞掉。
        if !in_hunk {
            if line.starts_with("diff --git ") {
                old_path.clear();
                language = "text";
                continue;
            }
            if let Some(path) = line.strip_prefix("--- ") {
                old_path = diff_header_path(path).to_string();
                continue;
            }
            if let Some(path) = line.strip_prefix("+++ ") {
                let path = diff_header_path(path);
                let path = if path == "/dev/null" { &old_path } else { path };
                language = diff_language(path);
                parsed_lines.push(DiffLine {
                    line_type: 5,
                    old_line: None,
                    new_line: None,
                    content: path.to_string(),
                    language,
                });
                continue;
            }
        }

        if let Some(((old_start, old_count), (new_start, new_count))) = parse_hunk_ranges(line) {
            current_old_line = old_start.saturating_sub(1);
            current_new_line = new_start.saturating_sub(1);
            remaining_old = old_count;
            remaining_new = new_count;
            in_hunk = remaining_old > 0 || remaining_new > 0;
            if let Some(context) = hunk_header_context(line) {
                parsed_lines.push(DiffLine {
                    line_type: 1,
                    old_line: None,
                    new_line: None,
                    content: context.to_string(),
                    language,
                });
            } else {
                // 不展示纯行号标题，但仍要标记 hunk 边界，避免跨 hunk 画间隔线。
                parsed_lines.push(DiffLine {
                    line_type: 6,
                    old_line: None,
                    new_line: None,
                    content: String::new(),
                    language,
                });
            }
            continue;
        }

        if in_hunk && line.starts_with('+') {
            remaining_new = remaining_new.saturating_sub(1);
            current_new_line += 1;
            parsed_lines.push(DiffLine {
                line_type: 2,
                old_line: None,
                new_line: Some(current_new_line),
                content: line[1..].to_string(),
                language,
            });
        } else if in_hunk && line.starts_with('-') {
            remaining_old = remaining_old.saturating_sub(1);
            current_old_line += 1;
            parsed_lines.push(DiffLine {
                line_type: 3,
                old_line: Some(current_old_line),
                new_line: None,
                content: line[1..].to_string(),
                language,
            });
        } else if in_hunk && line.starts_with(' ') {
            remaining_old = remaining_old.saturating_sub(1);
            remaining_new = remaining_new.saturating_sub(1);
            current_old_line += 1;
            current_new_line += 1;
            parsed_lines.push(DiffLine {
                line_type: 4,
                old_line: Some(current_old_line),
                new_line: Some(current_new_line),
                content: line[1..].to_string(),
                language,
            });
        } else if in_hunk && line.trim().is_empty() {
            // 兼容省略了空格前缀的空白上下文行。
            remaining_old = remaining_old.saturating_sub(1);
            remaining_new = remaining_new.saturating_sub(1);
            current_old_line += 1;
            current_new_line += 1;
            parsed_lines.push(DiffLine {
                line_type: 4,
                old_line: Some(current_old_line),
                new_line: Some(current_new_line),
                content: String::new(),
                language,
            });
        }
        // 元数据与无换行标记不消耗 hunk 行数，也不作为源代码渲染。
        in_hunk = remaining_old > 0 || remaining_new > 0;
    }

    // 3. Calculate base indentation (Smart Indentation)
    let mut base_indentation = usize::MAX;
    for line in &parsed_lines {
        if line.line_type == 2 || line.line_type == 3 || line.line_type == 4 {
            // add, del, context
            if !line.content.trim().is_empty() {
                let indent = line.content.len() - line.content.trim_start().len();
                if indent < base_indentation {
                    base_indentation = indent;
                }
            }
        }
    }
    if base_indentation == usize::MAX {
        base_indentation = 0;
    }

    // 4. Render
    let max_line_num = parsed_lines
        .iter()
        .map(|l| l.new_line.unwrap_or(0).max(l.old_line.unwrap_or(0)))
        .max()
        .unwrap_or(0);
    let gutter_width = max_line_num.to_string().len().max(3);

    // Gap detection constants
    let mut last_line_num: Option<usize> = None;
    let _max_context_lines_without_gap = 5;

    // 文件名与分段位置是视觉元信息，不进入新增/删除计数或代码缩进计算。
    let displayable_lines: Vec<&DiffLine> = parsed_lines.iter().collect();

    if displayable_lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "No changes detected.",
            crate::ui::themes::theme::muted_style(),
        )));
        return (metadata_lines, lines);
    }

    use crate::utils::markdown_parser::highlight_code_line;

    // Limit rendered lines to avoid UI freeze on large diffs
    const MAX_RENDER_LINES: usize = 2000;
    let total_lines = displayable_lines.len();
    let render_limit = total_lines.min(MAX_RENDER_LINES);

    for (_idx, line) in displayable_lines.iter().enumerate().take(render_limit) {
        if line.line_type == 6 {
            last_line_num = None;
            continue;
        }

        // 文件和分段标题本身就是跳跃标记，避免紧随的正文重复补间隔线。
        if line.line_type == 1 || line.line_type == 5 {
            last_line_num = None;
            let indent = if line.line_type == 1 {
                (gutter_width + 6).min(wrap_width.saturating_sub(1))
            } else {
                0
            };
            let style = if line.line_type == 5 {
                Style::default()
                    .fg(theme.link_fg)
                    .add_modifier(Modifier::BOLD)
            } else {
                crate::ui::themes::theme::muted_style()
            };
            lines.extend(
                wrap_spans_to_width(
                    vec![Span::styled(
                        format!("{}{content}", " ".repeat(indent), content = line.content),
                        style,
                    )],
                    wrap_width,
                )
                .into_iter()
                .map(Line::from),
            );
            continue;
        }

        // Gap Indicator
        let relevant_line_num = if line.line_type == 3 {
            line.old_line
        } else {
            line.new_line
        };

        if let Some(last) = last_line_num {
            if let Some(curr) = relevant_line_num {
                // If jump is too big, show gap
                if curr > last + 1 {
                    let sep = "═".repeat(wrap_width.min(100));
                    lines.push(Line::from(Span::styled(
                        sep,
                        crate::ui::themes::theme::muted_style(),
                    )));
                }
            }
        }

        // Update last line num
        if line.line_type == 2 || line.line_type == 4 {
            // Add or Context updates new_line
            last_line_num = line.new_line;
        } else if line.line_type == 3 {
            // Del updates old_line
            last_line_num = line.old_line;
        }

        // Content processing
        let display_content = if line.content.len() >= base_indentation {
            // Safety: We must operate on char boundaries, not bytes, to avoid panic on wide chars
            let mut char_indices = line.content.char_indices();
            if let Some((byte_pos, _)) = char_indices.nth(base_indentation) {
                &line.content[byte_pos..]
            } else {
                // If base_indentation is beyond string length (unlikely given the check above, but safe fallback)
                // Note: base_indentation was calculated based on byte len diff in step 3, which is correct for space indentation
                // But if indentation mixes tabs/spaces/chars, it's tricky.
                // However, since we used len() - trim_start().len() before, that was byte count.
                // So actually, line.content[base_indentation..] IS technically correct IF base_indentation is byte offset.
                // Let's verify step 3.
                // Step 3: let indent = line.content.len() - line.content.trim_start().len(); -> This IS byte offset.
                // So simple slicing IS safe IF base_indentation is exactly at a char boundary.
                // Since trim_start() only trims whitespace (which are 1-byte chars usually), it should be safe.
                // BUT, to be absolutely robust against mixed weirdness:
                if base_indentation <= line.content.len()
                    && line.content.is_char_boundary(base_indentation)
                {
                    &line.content[base_indentation..]
                } else {
                    &line.content // Fallback: don't dedent if unsafe
                }
            }
        } else {
            &line.content
        };

        // Advanced Diff Rendering with Single Line Number Column for Alignment
        // Format: " Num │ M │ Content "

        let (num_str, marker, _style, bg_color) = match line.line_type {
            2 => (
                // Add: Show new line num
                line.new_line
                    .map(|n| format!("{:width$}", n, width = gutter_width))
                    .unwrap_or_else(|| " ".repeat(gutter_width)),
                "+",
                Style::default().fg(theme.diff_added),
                Some(theme.diff_added_dimmed),
            ),
            3 => (
                // Del: Show old line num
                line.old_line
                    .map(|n| format!("{:width$}", n, width = gutter_width))
                    .unwrap_or_else(|| " ".repeat(gutter_width)),
                "-",
                Style::default().fg(theme.diff_removed),
                Some(theme.diff_removed_dimmed),
            ),
            4 => (
                // Context: Show new line num (or old if new is missing, but context usually has both)
                line.new_line
                    .or(line.old_line)
                    .map(|n| format!("{:width$}", n, width = gutter_width))
                    .unwrap_or_else(|| " ".repeat(gutter_width)),
                " ",
                crate::ui::themes::theme::muted_style(),
                None,
            ),
            _ => (String::new(), " ", Style::default(), None),
        };

        // Render syntax highlighted content
        let highlighted_line = highlight_code_line(display_content, line.language);

        let mut spans = Vec::new();
        let gutter_style = crate::ui::themes::theme::muted_style();

        // Line Num
        let num_display = if num_str.is_empty() {
            " ".repeat(gutter_width)
        } else {
            num_str
        };
        spans.push(Span::styled(
            format!(" {} ", num_display),
            if let Some(bg) = bg_color {
                gutter_style.bg(bg)
            } else {
                gutter_style
            },
        ));

        // Separator
        spans.push(Span::styled(
            "│",
            if let Some(bg) = bg_color {
                gutter_style.bg(bg)
            } else {
                gutter_style
            },
        ));

        // Marker
        let marker_style = match line.line_type {
            2 => Style::default().fg(theme.diff_added),
            3 => Style::default().fg(theme.diff_removed),
            _ => crate::ui::themes::theme::muted_style(),
        };
        spans.push(Span::styled(
            format!(" {} ", marker),
            if let Some(bg) = bg_color {
                marker_style.bg(bg)
            } else {
                marker_style
            },
        ));

        // Content (Highlighted)
        // Optimize: Merge spans during construction to reduce rendering overhead
        let mut last_span: Option<Span> = None;

        for span in highlighted_line.spans {
            let mut s = span.style;
            if let Some(bg) = bg_color {
                s = s.bg(bg);
            }

            if let Some(mut last) = last_span.take() {
                if last.style == s {
                    last.content = format!("{}{}", last.content, span.content).into();
                    last_span = Some(last);
                } else {
                    spans.push(last);
                    last_span = Some(Span::styled(span.content, s));
                }
            } else {
                last_span = Some(Span::styled(span.content, s));
            }
        }
        if let Some(last) = last_span {
            spans.push(last);
        }

        lines.extend(
            wrap_spans_to_width(spans, wrap_width)
                .into_iter()
                .map(Line::from),
        );
    }

    if total_lines > MAX_RENDER_LINES {
        lines.push(Line::from(vec![Span::styled(
            format!(
                "... (diff too long, omitted {} remaining lines) ...",
                total_lines - MAX_RENDER_LINES
            ),
            Style::default()
                .fg(theme.warning)
                .add_modifier(Modifier::BOLD),
        )]));
    }

    (metadata_lines, lines)
}

/// Diff 统计信息
pub struct DiffStats {
    pub additions: usize,
    pub deletions: usize,
    pub files_changed: usize,
}

/// 计算 Diff 统计信息
pub fn calculate_diff_stats(diff_content: &str) -> DiffStats {
    let mut additions = 0;
    let mut deletions = 0;
    let mut files_changed = 0;
    let mut current_file_added = false;
    let mut current_file_deleted = false;

    let mut remaining_old = 0usize;
    let mut remaining_new = 0usize;
    for raw_line in diff_content.lines() {
        let line = strip_ansi_codes(raw_line);
        if let Some(((_, old_count), (_, new_count))) = parse_hunk_ranges(&line) {
            remaining_old = old_count;
            remaining_new = new_count;
        } else if remaining_old > 0 || remaining_new > 0 {
            if line.starts_with('+') {
                additions += 1;
                current_file_added = true;
                remaining_new = remaining_new.saturating_sub(1);
            } else if line.starts_with('-') {
                deletions += 1;
                current_file_deleted = true;
                remaining_old = remaining_old.saturating_sub(1);
            } else if line.starts_with(' ') || line.trim().is_empty() {
                remaining_old = remaining_old.saturating_sub(1);
                remaining_new = remaining_new.saturating_sub(1);
            }
        } else if line.starts_with("diff --git ") || line.starts_with("--- ") {
            // 同时支持 git patch 与没有 diff --git 行的多文件 unified diff。
            if current_file_added || current_file_deleted {
                files_changed += 1;
            }
            current_file_added = false;
            current_file_deleted = false;
        }
    }

    // 计算最后一个文件
    if current_file_added || current_file_deleted {
        files_changed += 1;
    }

    DiffStats {
        additions,
        deletions,
        files_changed,
    }
}

/// 渲染 Diff 统计摘要
pub fn render_diff_stats_summary(stats: &DiffStats) -> Line<'static> {
    let theme = ThemeManager::current_theme();
    Line::from(vec![
        Span::styled(
            format!("+{}", stats.additions),
            Style::default()
                .fg(theme.diff_added)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ", Style::default()),
        Span::styled(
            format!("-{}", stats.deletions),
            Style::default()
                .fg(theme.diff_removed)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" in {} file(s)", stats.files_changed),
            crate::ui::themes::theme::muted_style(),
        ),
    ])
}

/// 渲染折叠的 Diff 摘要
pub fn render_collapsed_diff_summary(diff_content: &str, file_path: &str) -> Vec<Line<'static>> {
    let theme = ThemeManager::current_theme();
    let stats = calculate_diff_stats(diff_content);
    let mut lines = vec![Line::from(vec![
        Span::styled("", Style::default().fg(theme.primary)),
        Span::styled(
            file_path.to_string(),
            Style::default()
                .fg(theme.link_fg)
                .add_modifier(Modifier::BOLD),
        ),
    ])];

    // 统计信息
    lines.push(render_diff_stats_summary(&stats));

    lines
}

/// 渲染展开的 Diff 内容
pub fn render_expanded_diff(
    diff_content: &str,
    file_path: &str,
    wrap_width: usize,
) -> Vec<Line<'static>> {
    let theme = ThemeManager::current_theme();
    let mut lines = Vec::new();

    // 文件路径标题
    lines.push(Line::from(vec![
        Span::styled("", Style::default().fg(theme.primary)),
        Span::styled(
            file_path.to_string(),
            Style::default()
                .fg(theme.link_fg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            " (Tab to collapse)",
            crate::ui::themes::theme::muted_style(),
        ),
    ]));

    // 分隔线
    lines.push(Line::from(Span::styled(
        "─".repeat(wrap_width.min(100)),
        crate::ui::themes::theme::muted_style(),
    )));

    // Diff 内容
    let diff_lines = build_diff_block(diff_content, wrap_width);
    lines.extend(diff_lines);

    lines
}

/// 增强的 Diff 块构建函数，支持折叠/展开
pub fn build_diff_block_with_collapse(
    diff_content: &str,
    file_path: &str,
    wrap_width: usize,
    expanded: bool,
) -> Vec<Line<'static>> {
    if expanded {
        render_expanded_diff(diff_content, file_path, wrap_width)
    } else {
        render_collapsed_diff_summary(diff_content, file_path)
    }
}

pub fn apply_alignment(lines: &mut Vec<Line<'static>>, align: Alignment) {
    match align {
        Alignment::Left => {}
        Alignment::Center => {
            let max_width = lines.iter().map(|l| l.width()).max().unwrap_or(0);
            for line in lines.iter_mut() {
                let line_width = line.width();
                if line_width < max_width {
                    let padding = " ".repeat((max_width - line_width) / 2);
                    line.spans.insert(0, Span::raw(padding));
                }
            }
        }
        Alignment::Right => {
            let max_width = lines.iter().map(|l| l.width()).max().unwrap_or(0);
            for line in lines.iter_mut() {
                let line_width = line.width();
                if line_width < max_width {
                    let padding = " ".repeat(max_width - line_width);
                    line.spans.insert(0, Span::raw(padding));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_lines_to_buffer_never_writes_half_a_wide_char() {
        use ratatui::layout::Rect;
        let area = Rect::new(0, 0, 2, 1);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        write_lines_to_buffer(&mut buf, area, &[Line::from("A中")], 0);
        assert_eq!(buf[(0, 0)].symbol(), "A");
        assert_eq!(buf[(1, 0)].symbol(), " ", "宽字符放不下时应整字丢弃");
    }

    #[test]
    fn truncate_to_display_width_never_exceeds_tiny_width() {
        for width in [1usize, 2] {
            let result = truncate_to_display_width("abcdef", width);
            assert!(
                display_width(&result) <= width,
                "宽度 {width} 下溢出: {result:?}"
            );
        }
        assert_eq!(truncate_to_display_width("abcdef", 1), "…");
    }

    #[test]
    fn wrap_text_to_width_handles_tiny_width() {
        for width in [1usize, 2] {
            for line in wrap_text_to_width("abc 中文", width) {
                assert!(
                    display_width(&line) <= width,
                    "宽度 {width} 下溢出: {line:?}"
                );
            }
        }
    }

    /// 用户消息必须带主题底色板，且铺满整行 —— 只给文字部分上底色时，
    /// 长行短行的色块参差不齐，"底色板"就名不副实。
    #[test]
    fn user_body_lines_carry_message_bg_filled_to_full_width() {
        let bg = crate::ui::themes::ThemeManager::current_theme().user_message_bg;
        let lines = build_user_body_block("短行\n多长一些的一行内容", 40);
        assert_eq!(lines.len(), 2);
        for l in lines {
            assert_eq!(
                l.spans
                    .iter()
                    .find(|s| !s.content.trim().is_empty())
                    .map(|s| s.style.bg),
                Some(Some(bg)),
                "每行可见文字必须带 user_message_bg 底色"
            );
            // 行宽铺满：末尾的填充格继承同一 bg
            let width = line_spans_display_width(&l.spans);
            assert_eq!(width, 40, "底色板必须铺满折行宽度");
            // 所有 span 都带 bg（含尾部空白填充）
            for s in &l.spans {
                assert_eq!(
                    s.style.bg,
                    Some(bg),
                    "填充格也必须染上底色：{:?}",
                    s.content
                );
            }
        }
    }

    /// 组合字形必须完整写入一个 cell，后续边框不能因 ZWJ 被拆分而右移。
    #[test]
    fn buffer_writer_preserves_graphemes_and_following_border() {
        use ratatui::{buffer::Buffer, layout::Rect};

        let area = Rect::new(0, 0, 12, 1);
        let mut buffer = Buffer::empty(area);
        let line = Line::from("│e\u{301}👩‍💻│");
        write_lines_to_buffer(&mut buffer, area, &[line], 0);
        assert_eq!(buffer[(1, 0)].symbol(), "e\u{301}");
        assert_eq!(buffer[(2, 0)].symbol(), "👩‍💻");
        assert_eq!(buffer[(4, 0)].symbol(), "│");
    }

    /// 写入普通回执时不能沿用原位置的黑底、反色或暗化，显式背景仍须保留。
    #[test]
    fn buffer_writer_replaces_stale_styles_including_wide_continuation_cells() {
        use ratatui::{buffer::Buffer, layout::Rect};
        let area = Rect::new(0, 0, 20, 2);
        let lines = vec![
            Line::from(vec![
                Span::raw("Done 中"),
                Span::styled("code", Style::default().bg(Color::Blue)),
            ]),
            Line::from("No files"),
        ];
        let mut clean = Buffer::empty(area);
        write_lines_to_buffer(&mut clean, area, &lines, 0);
        let mut dirty = Buffer::empty(area);
        dirty.set_style(
            area,
            Style::default()
                .fg(Color::Red)
                .bg(Color::Black)
                .add_modifier(Modifier::REVERSED | Modifier::ITALIC | Modifier::DIM),
        );
        write_lines_to_buffer(&mut dirty, area, &lines, 0);
        assert_eq!(dirty, clean, "绘制结果不应取决于缓冲区旧样式");
        assert_eq!(dirty[(0, 0)].bg, Color::Reset);
        assert_eq!(dirty[(5, 0)].bg, Color::Reset);
        assert_eq!(dirty[(7, 0)].bg, Color::Blue);
    }

    #[test]
    fn buffer_writer_applies_line_style_to_code_and_borders() {
        use ratatui::{buffer::Buffer, layout::Rect};

        let area = Rect::new(0, 0, 4, 1);
        let mut buffer = Buffer::empty(area);
        let line = Line::from(vec![
            Span::raw("┌"),
            Span::styled("─", Style::default().fg(Color::Cyan)),
        ])
        .style(Style::default().fg(Color::Red).bg(Color::Black));
        write_lines_to_buffer(&mut buffer, area, &[line], 0);
        assert_eq!(buffer[(0, 0)].fg, Color::Red);
        assert_eq!(buffer[(1, 0)].fg, Color::Cyan);
        assert_eq!(buffer[(1, 0)].bg, Color::Black);
    }

    /// 度量口径守卫：独立字符的显示宽度必须与 ratatui 一致。
    /// 组合字形不能用逐 char 求和，另由上面的写屏测试覆盖。
    #[test]
    fn display_width_matches_ratatui_span_width() {
        use ratatui::text::Line as RLine;

        // 前一组是 Ambiguous（width=1 / width_cjk=2），后一组是真正的宽字符
        let samples = [
            "─", "│", "┌", "┬", "└", "├", "┼", "•", "→", "", "…", "▌", "α", "д", "①", "中文",
            "かな", "한", "", "abc",
        ];
        for s in samples {
            let span = Span::raw(s);
            assert_eq!(
                display_width(s),
                span.width(),
                "display_width 与 ratatui Span::width 不一致: {:?}",
                s
            );
            assert_eq!(
                line_spans_display_width(&[Span::raw(s)]),
                RLine::from(s).width(),
                "line_spans_display_width 与 ratatui Line::width 不一致: {:?}",
                s
            );
            assert_eq!(
                s.chars().map(char_display_width).sum::<usize>(),
                span.width(),
                "逐字符宽度之和与整串宽度不一致: {:?}",
                s
            );
        }
    }

    #[test]
    fn wrapped_lines_fit_ratatui_width() {
        // 折行结果按 ratatui 的度量不得超宽 —— 超出的部分会被聊天区右边界截掉
        let text = "表格边框 ─│┌ 与项目符号 • 箭头 → 对勾 混排的长行，外加 α β γ 和 ASCII words";
        for w in [12usize, 20, 33, 48] {
            for line in wrap_text_to_width(text, w) {
                assert!(
                    display_width(&line) <= w,
                    "宽度 {} 下溢出 {} 列: {:?}",
                    w,
                    display_width(&line),
                    line
                );
            }
        }
    }

    #[test]
    fn diff_block_keeps_file_and_section_without_patch_syntax() {
        // 文件归属与章节名保留，原始 patch 定位语法不直接展示。
        let diff = "diff --git a/src/main.rs b/src/main.rs\n\
--- a/src/main.rs\n\
+++ b/src/main.rs\n\
@@ -12,3 +12,4 @@ fn main() {\n\
     let x = 1;\n\
-    let y = 2;\n\
+    let y = 3;\n\
+    let z = 4;\n";
        let lines = build_diff_block(diff, 80);
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();

        assert!(
            rendered.iter().any(|l| l.trim() == "fn main() {"),
            "章节名要保留，实际渲染: {rendered:#?}"
        );
        assert!(
            !rendered.iter().any(|l| l.contains("@@ -12,3 +12,4 @@")),
            "行号区间不该出现，实际渲染: {rendered:#?}"
        );
        assert!(
            !rendered
                .iter()
                .any(|l| l.contains("diff --git") || l.contains("+++ b/")),
            "原始文件头不进 diff 块，实际渲染: {rendered:#?}"
        );
        assert_eq!(rendered[0], "src/main.rs");
        assert!(
            rendered.iter().any(|l| l.contains("let z = 4;")),
            "新增行必须在，实际渲染: {rendered:#?}"
        );
        for line in &lines {
            assert!(
                line_spans_display_width(&line.spans) <= 80,
                "diff 行不得超宽: {:?}",
                line
            );
        }
    }

    /// 纯行号分段标题不再占位；只有带章节名的 hunk 才保留标题，且不补间隔线。
    #[test]
    fn numeric_hunk_locations_are_hidden_without_a_gap() {
        let diff = "@@ -1,2 +1,2 @@\n a\n-b\n+B\n\
@@ -40,2 +40,2 @@\n c\n-d\n+D\n";
        let lines = build_diff_block(diff, 80);
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(!rendered.iter().any(|l| l.contains('═')));
        for range in ["1–2", "40–41"] {
            let label = crate::core::i18n::t1("ui.tool.diff_location").replace("{range}", range);
            assert!(
                !rendered.iter().any(|line| line.trim() == label),
                "{rendered:#?}"
            );
        }
        assert!(!rendered.iter().any(|line| line.contains("@@")));
    }

    #[test]
    fn hunk_locations_handle_omitted_counts_and_pure_deletions() {
        let label =
            |range| crate::core::i18n::t1("ui.tool.diff_location").replace("{range}", range);
        assert_eq!(format_hunk_header("@@ -4 +5 @@"), label("5"));
        assert_eq!(format_hunk_header("@@ -7,3 +6,0 @@"), label("7–9"));
        assert_eq!(format_hunk_header("@@ -0,0 +1,2 @@"), label("1–2"));
        assert_eq!(format_hunk_header("@@ -1 +1 @@ fn main()"), "fn main()");
        assert_eq!(
            format_hunk_header("@@ invalid @@"),
            crate::core::i18n::t1("ui.tool.diff_section")
        );
        assert!(parse_diff_range("+1,2,3", '+').is_none());
    }

    #[test]
    fn diff_block_preserves_header_like_source_lines_and_counts_them() {
        let diff = "--- a/notes.md\n+++ b/notes.md\n@@ -1,2 +1,2 @@\n--- old heading\n+++ new heading\n tail\n";
        let lines = build_diff_block(diff, 80);
        let text = lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("-- old heading"), "{text}");
        assert!(text.contains("++ new heading"), "{text}");
        assert!(text.contains("  2 │   tail"), "{text}");
        let stats = calculate_diff_stats(diff);
        assert_eq!(
            (stats.additions, stats.deletions, stats.files_changed),
            (1, 1, 1)
        );
    }

    /// 真实 diff 渲染复用统一语法库，并为任意文本保留正文及增删背景。
    #[test]
    fn diff_block_uses_shared_syntax_for_code_and_plain_text() {
        let theme = crate::ui::themes::Theme::default_light();
        ThemeManager::with_theme(&theme, || {
            for (path, content) in [
                ("lib.c", "int answer = 42;"),
                ("query.sql", "SELECT value FROM records;"),
                ("Makefile", "all: target"),
                ("notes.unknown_ext", "中文 arbitrary text"),
            ] {
                let language = crate::utils::syntax_highlight::language_for_path(path);
                assert_eq!(diff_language(path), language);
                let diff = format!("--- a/{path}\n+++ b/{path}\n@@ -0,0 +1 @@\n+{content}\n");
                let lines = build_diff_block(&diff, 100);
                let added = lines
                    .iter()
                    .find(|line| line.to_string().contains(content))
                    .unwrap();
                let mut expected: Vec<Span<'static>> = vec![];
                for span in crate::utils::syntax_highlight::highlight_line(content, language).spans
                {
                    let style = span.style.bg(theme.diff_added_dimmed);
                    if let Some(last) = expected.last_mut().filter(|last| last.style == style) {
                        last.content = format!("{}{}", last.content, span.content).into();
                    } else {
                        expected.push(Span::styled(span.content, style));
                    }
                }
                assert_eq!(
                    &added.spans[3..3 + expected.len()],
                    expected.as_slice(),
                    "{path}"
                );
            }
        });
    }

    #[test]
    fn diff_block_keeps_each_file_and_its_syntax_language() {
        let first = "--- a/main.rs\n+++ b/main.rs\n@@ -1 +1 @@\n-let n = 1;\n+let n = 2;\n";
        let second =
            "--- a/settings.json\n+++ b/settings.json\n@@ -1 +1 @@\n-{\"n\":1}\n+{\"n\":2}\n";
        let (metadata, body) = build_diff_block_parts(&format!("{first}{second}"), 80);
        let (rust_metadata, rust_body) = build_diff_block_parts(first, 80);
        let (json_metadata, json_body) = build_diff_block_parts(second, 80);
        // 定位元信息统一位于正文之前，分别比较两部分，仍校验每个文件的语法色。
        assert_eq!(metadata, [rust_metadata, json_metadata].concat());
        assert_eq!(body, [rust_body, json_body].concat());
        let stats = calculate_diff_stats(&format!("{first}{second}"));
        assert_eq!(
            (stats.additions, stats.deletions, stats.files_changed),
            (2, 2, 2)
        );
    }

    #[test]
    fn diff_block_deleted_file_uses_old_path_without_range() {
        let diff = "--- a/old file.rs\t2026-01-01\n+++ /dev/null\n@@ -4,2 +3,0 @@\n-old\n-file\n\\ No newline at end of file\n";
        let lines = build_diff_block(diff, 80);
        let rendered: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
        assert_eq!(rendered[0], "old file.rs");
        let label = crate::core::i18n::t1("ui.tool.diff_location").replace("{range}", "4–5");
        assert!(
            !rendered.iter().any(|line| line.trim() == label),
            "{rendered:#?}"
        );
        assert_eq!(rendered.len(), 3);
    }

    #[test]
    fn diff_block_wraps_long_metadata_and_source_at_narrow_widths() {
        let diff = "--- a/very/long/中文文件.rs\n+++ b/very/long/中文文件.rs\n@@ -1 +1 @@ a long section name\n-old content\n+一段很长的新增代码 with ASCII content\n";
        assert!(build_diff_block(diff, 0).is_empty());
        for width in [2, 8, 20, 44] {
            let lines = build_diff_block(diff, width);
            assert!(!lines.is_empty());
            for line in &lines {
                assert!(line.width() <= width, "width={width}: {line:?}");
            }
            let text: String = lines.iter().map(|line| line.to_string()).collect();
            assert!(text.contains("very/long/中文文件.rs"), "{text}");
            assert!(
                text.contains("一段很长的新增代码 with ASCII content"),
                "{text}"
            );
        }
    }

    #[test]
    fn csi_keyboard_sequences_are_removed_without_leaking_parameters() {
        for sequence in [
            "\x1b[13;5u",
            "\x1b[57442;1:3u",
            "\x1b[?25l",
            "\x1b[1 q",
            "\x1b[200~",
            "\x1b[201~",
        ] {
            let text = format!("前{sequence}后");
            assert_eq!(strip_ansi_codes(&text), "前后", "{sequence:?}");
            let parsed: String = parse_ansi_text(&text)
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            assert_eq!(parsed, "前后", "{sequence:?}");
        }
        let text = "\x1b[32mTaskList\x1b[13;5u\x1b[57442;1:3u\x1b[0m 3 tasks";
        assert_eq!(strip_ansi_codes(text), "TaskList 3 tasks");
        let spans = parse_ansi_text(text);
        assert_eq!(spans[0].content, "TaskList");
        assert_eq!(spans[0].style.fg, Some(Color::Green));
        assert_eq!(
            spans.iter().map(|s| s.content.as_ref()).collect::<String>(),
            "TaskList 3 tasks"
        );
    }

    #[test]
    fn partial_csi_preserves_following_newline_and_unicode() {
        for (input, expected) in [
            ("before\x1b[57442;1:3", "before"),
            ("before\x1b[13;\n后", "before\n后"),
            ("before\x1b[13;后", "before后"),
            ("plain [13;5u and 中文", "plain [13;5u and 中文"),
        ] {
            assert_eq!(strip_ansi_codes(input), expected);
            assert_eq!(
                parse_ansi_text(input)
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>(),
                expected
            );
        }
    }

    #[test]
    fn sgr_256_and_truecolor_are_preserved() {
        let spans = parse_ansi_text("\x1b[38;5;196mred\x1b[0m plain");
        assert_eq!(spans[0].style.fg, Some(Color::Indexed(196)));
        assert_eq!(spans[0].content, "red");

        let spans = parse_ansi_text("\x1b[38;2;12;34;56mtrue\x1b[0m");
        assert_eq!(spans[0].style.fg, Some(Color::Rgb(12, 34, 56)));

        let spans = parse_ansi_text("\x1b[48;5;22mgreen-bg\x1b[0m");
        assert_eq!(spans[0].style.bg, Some(Color::Indexed(22)));

        // dim + bold combos and reset
        let spans = parse_ansi_text("\x1b[1;31mbold-red\x1b[22m plain-red\x1b[0m x");
        assert!(spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(spans[0].style.fg, Some(Color::Red));
        assert!(!spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(spans[1].style.fg, Some(Color::Red));
    }

    #[test]
    fn custom_theme_colors_tool_and_user_bodies_without_overriding_ansi() {
        let mut theme = crate::ui::themes::Theme::default_light();
        theme.tool_fg = Color::Rgb(12, 34, 56);
        theme.user_fg = Color::Rgb(21, 43, 65);
        theme.user_message_bg = Color::Rgb(230, 231, 232);
        theme.keyword = Color::Rgb(67, 89, 101);
        theme.link_fg = Color::Rgb(90, 70, 50);
        ThemeManager::with_theme(&theme, || {
            for expanded in [false, true] {
                let lines = build_tool_body_block("plain output", 80, expanded);
                assert_eq!(lines[0].spans[0].style.fg, Some(theme.tool_fg));
            }
            let lines = build_tool_body_block("- item\nkey: value\nsrc/file.txt", 80, true);
            assert_eq!(lines[0].spans[1].style.fg, Some(theme.tool_fg));
            assert_eq!(lines[1].spans[0].style.fg, Some(theme.keyword));
            assert_eq!(lines[1].spans[2].style.fg, Some(theme.tool_fg));
            assert_eq!(lines[2].spans[0].style.fg, Some(theme.link_fg));
            let wrapped = build_tool_body_block("plain output", 4, true);
            assert!(wrapped
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| span.style.fg == Some(theme.tool_fg)));
            let user = build_user_body_block("短行\nwrapped user text", 8);
            for line in user {
                assert_eq!(line.width(), 8);
                for span in line.spans {
                    assert_eq!(span.style.fg, Some(theme.user_fg));
                    assert_eq!(span.style.bg, Some(theme.user_message_bg));
                }
            }
            let ansi = build_tool_body_block(
                "\x1b[31mred\x1b[0m plain\x1b[39m reset\x1b[0m\n\x1b[38;5;196mindexed\x1b[0m\n\x1b[38;2;1;2;3mtruecolor\x1b[0m", 80, true,
            );
            assert_eq!(ansi[0].spans[0].style.fg, Some(Color::Red));
            assert_eq!(ansi[0].spans[1].style.fg, Some(theme.tool_fg));
            assert_eq!(ansi[0].spans[2].style.fg, Some(Color::Reset));
            assert_eq!(ansi[1].spans[0].style.fg, Some(Color::Indexed(196)));
            assert_eq!(ansi[2].spans[0].style.fg, Some(Color::Rgb(1, 2, 3)));
        });
    }

    #[test]
    fn custom_theme_colors_diff_parts_and_summaries() {
        let mut theme = crate::ui::themes::Theme::default_light();
        theme.diff_added = Color::Rgb(11, 22, 33);
        theme.diff_removed = Color::Rgb(44, 55, 66);
        theme.diff_added_dimmed = Color::Rgb(210, 220, 230);
        theme.diff_removed_dimmed = Color::Rgb(230, 220, 210);
        theme.link_fg = Color::Rgb(70, 80, 90);
        let diff = "--- a/notes.txt\n+++ b/notes.txt\n@@ -1 +1 @@\n-old text\n+new text\n";
        ThemeManager::with_theme(&theme, || {
            let (mut metadata, body) = build_diff_block_parts(diff, 80);
            metadata.extend(body.iter().cloned());
            assert_eq!(metadata[0].spans[0].style.fg, Some(theme.link_fg));
            for (line, foreground, background) in [
                (&metadata[1], theme.diff_removed, theme.diff_removed_dimmed),
                (&metadata[2], theme.diff_added, theme.diff_added_dimmed),
            ] {
                assert_eq!(line.spans[2].style.fg, Some(foreground));
                assert!(line
                    .spans
                    .iter()
                    .all(|span| span.style.bg == Some(background)));
            }
            let summary = render_diff_stats_summary(&calculate_diff_stats(diff));
            assert_eq!(summary.spans[0].style.fg, Some(theme.diff_added));
            assert_eq!(summary.spans[2].style.fg, Some(theme.diff_removed));
            for lines in [
                render_collapsed_diff_summary(diff, "notes.txt"),
                render_expanded_diff(diff, "notes.txt", 80),
            ] {
                assert_eq!(lines[0].spans[1].style.fg, Some(theme.link_fg));
            }
        });
    }

    #[test]
    fn ansi_colors_survive_in_tool_body() {
        let lines = build_tool_body_block("\x1b[32mdone\x1b[0m\nplain", 80, true);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::Green));
        assert_eq!(lines[1].spans[0].content, "plain");
    }

    #[test]
    fn ansi_lines_are_hard_wrapped_by_display_width() {
        let long = format!("\x1b[36m{}\x1b[0m", "x".repeat(50));
        let lines = build_tool_body_block(&long, 20, true);
        assert_eq!(lines.len(), 3);
        for line in &lines {
            assert!(line_spans_display_width(&line.spans) <= 20);
        }
    }

    /// 回归：工具输出行本身以 `": ` 开头时 `find("\": ")` 返回 0，
    /// 旧代码 `&trimmed[1..0]` 直接切片越界（展开工具输出即可被模型输出触发）。
    #[test]
    fn tool_body_line_starting_with_quote_colon_does_not_panic() {
        // 展开态与折叠态都不能 panic
        let expanded = build_tool_body_block("\": foo", 80, true);
        assert!(!expanded.is_empty());
        let collapsed = build_tool_body_block("\": foo", 80, false);
        assert!(!collapsed.is_empty());

        // 混合在普通输出里（模型 / 命令输出里夹着这样一行）
        let mixed = build_tool_body_block("ok\n\": foo\n\": bar", 80, true);
        let text: String = mixed
            .iter()
            .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(text.contains("\": foo"));
        assert!(text.contains("\": bar"));

        // 空 key 的 JSON 行（`"": foo`）走普通行分支，不切片
        let empty_key = build_tool_body_block("\"\": foo", 80, true);
        let empty_text: String = empty_key
            .iter()
            .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert_eq!(empty_text, "\"\": foo");
    }

    /// 正常 JSON key-value 行仍按 key / `: ` / value 三段分色。
    #[test]
    fn tool_body_json_key_value_line_still_highlights() {
        let theme = ThemeManager::current_theme();
        let lines = build_tool_body_block("\"key\": \"value\"", 80, true);
        assert_eq!(lines.len(), 1);
        let spans = &lines[0].spans;
        assert_eq!(spans.len(), 3, "spans: {spans:?}");
        assert_eq!(spans[0].content, "\"key\"");
        assert_eq!(spans[0].style.fg, Some(theme.keyword));
        assert_eq!(spans[1].content, ": ");
        assert_eq!(spans[2].content, "\"value\"");
    }

    #[test]
    fn truncate_spans_keeps_style_and_width() {
        let spans = vec![
            Span::styled("abcdef", Style::default().fg(Color::Red)),
            Span::styled("ghij", Style::default().fg(Color::Blue)),
        ];
        let cut = truncate_spans_to_width(&spans, 4);
        assert_eq!(line_spans_display_width(&cut), 4);
        assert_eq!(cut[0].content, "abcd");
        assert_eq!(cut.len(), 1);
    }

    #[test]
    fn wide_chars_are_never_split() {
        let spans = vec![Span::raw("中文中文")];
        // width 4 = exactly two CJK chars per row
        let rows = wrap_spans_to_width(spans.clone(), 4);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0].content, "中文");
        assert_eq!(rows[1][0].content, "中文");
        // width 3: one char per row, nothing dropped or split
        let rows = wrap_spans_to_width(spans, 3);
        assert_eq!(rows.len(), 4);
        let joined: String = rows
            .iter()
            .flat_map(|r| r.iter().map(|s| s.content.to_string()))
            .collect();
        assert_eq!(joined, "中文中文");
        for row in &rows {
            assert!(line_spans_display_width(row) <= 3);
        }
    }

    #[test]
    fn json_lines_are_pretty_printed_per_line() {
        let out = try_format_json_line(r#"{"a":1,"b":[2,3]}"#);
        assert!(out.contains("\n"));
        assert_eq!(try_format_json_line("not json {"), "not json {");
        assert_eq!(try_format_json_line("text"), "text");
    }

    #[test]
    fn cjk_truncate_uses_display_width() {
        // 7 cells: 3 for "..." leaves 4 → two CJK chars (4 cells) fit
        let s = truncate_to_display_width("中文中文中文", 7);
        assert_eq!(s, "中文...");
        assert!(display_width(s.as_str()) <= 7);
        // ASCII unaffected
        assert_eq!(truncate_to_display_width("abcdef", 10), "abcdef");
    }

    #[test]
    fn wrap_preserves_leading_indentation() {
        // 回归：split_whitespace 重组会吃掉行首缩进，代码块整体左移
        let out = wrap_text_to_width("fn main() {\n    let x = 42;\n}", 40);
        assert_eq!(out, vec!["fn main() {", "    let x = 42;", "}"]);
    }

    #[test]
    fn wrap_preserves_inner_spacing() {
        // 回归："with **bold** inside" 各片段分别折行时被粘成 "withboldinside"
        let src = "with  bold inside and code here";
        assert_eq!(wrap_text_to_width(src, 80), vec![src.to_string()]);
    }

    #[test]
    fn wrap_breaks_cjk_per_char_without_loss() {
        let out = wrap_text_to_width("中文中文中文", 5);
        assert_eq!(out.len(), 3);
        assert_eq!(out.concat(), "中文中文中文");
        for line in &out {
            assert!(display_width(line.as_str()) <= 5);
        }
    }

    #[test]
    fn wrap_hard_breaks_overlong_token() {
        let url = format!("https://example.com/{}", "a".repeat(80));
        let out = wrap_text_to_width(&url, 20);
        assert_eq!(out.concat(), url);
        for line in &out {
            assert!(
                display_width(line.as_str()) <= 20,
                "长 token 未硬断: {:?}",
                line
            );
        }
    }

    #[test]
    fn wrap_never_exceeds_width_for_mixed_content() {
        let src = "混合 content with 中文 and a very-long-hyphenated-identifier-token plus  \
                   trailing words to force several breaks";
        for w in [12usize, 20, 33, 50] {
            for line in wrap_text_to_width(src, w) {
                assert!(
                    display_width(line.as_str()) <= w,
                    "width {} 超宽: {:?}",
                    w,
                    line
                );
            }
        }
    }

    #[test]
    fn wrap_char_ranges_supports_hanging_indent() {
        let chars: Vec<char> = "aaa bbb ccc ddd".chars().collect();
        // 首行 7 列、续行 3 列 → "aaa bbb" / "ccc" / "ddd"
        let rows: Vec<String> = wrap_char_ranges(&chars, 7, 3)
            .into_iter()
            .map(|(s, e)| chars[s..e].iter().collect())
            .collect();
        assert_eq!(rows, vec!["aaa bbb", "ccc", "ddd"]);
    }

    /// 回归：超上限单行不能静默截尾 —— 必须带显式省略提示。
    /// 旧实现 `take(5000)` 后无声丢字，正文里贴一段长 JSON 就少一截。
    #[test]
    fn wrap_overlimit_line_shows_truncation_marker() {
        let long = "x".repeat(MAX_WRAP_SOURCE_CHARS + 123);
        let out = wrap_text_to_width(&long, 80);
        assert!(
            out.concat().contains("省略了后面 123 字符"),
            "缺少截断提示: {:?}",
            out.last()
        );
        // 提示行之前的正文不丢字（除被截掉的 123 个）
        let kept_x = out
            .iter()
            .take(out.len() - 1)
            .map(|l| l.chars().filter(|c| *c == 'x').count())
            .sum::<usize>();
        assert_eq!(kept_x, MAX_WRAP_SOURCE_CHARS, "保留的正文应精确等于上限");
    }

    /// 回归：低于上限的行行为不变（不出现提示行）。
    #[test]
    fn wrap_within_limit_has_no_marker() {
        let src = "a".repeat(6000); // 远超旧 5000 上限，但在新上限内
        let out = wrap_text_to_width(&src, 80);
        assert!(out.iter().all(|l| !l.contains("省略")));
        assert_eq!(out.concat(), src);
    }
}

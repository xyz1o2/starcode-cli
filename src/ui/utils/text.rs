pub fn is_status_text(s: &str) -> bool {
    let t = s.trim();
    crate::core::i18n::status_prefixes()
        .iter()
        .any(|prefix| t.starts_with(prefix))
}

// ── 选区相关的列宽换算 ────────────────────────────────────────────────────
//
// 选区要同时回答两个问题："屏幕上第 N 列是哪个字符"和"这一段字符占几列"。
// 以前这两个换算分散在三处（state/store.rs、components/chat_history.rs 各写一份），
// 而且口径不完全一致：有的按字符累加，有的按整个 span 的宽度切。
// 结果就是中文/框线字符（Ambiguous 宽度）一出现，高亮范围和复制出来的文本就对不上。
//
// 这里定一份口径：**列宽一律按 `render::char_display_width` 算**，也就是
// ratatui 分配缓冲区格子的那套规则（见 render::display_width 的注释）。

/// 按**显示宽度**截断，超出部分用 `…` 收尾。
///
/// 这是全 UI 唯一该用的截断函数。以前每个组件自己写一份 `truncate_str`，
/// 至少四种实现：
/// - 字节切片 `&s[..n]`（`collapsed_group` / `confirmation_dialog`）——
///   切点落在多字节字符中间直接 panic；
/// - 按字符数切（三个 modal + `command_suggestions`）——CJK 实际占 2 列，
///   长度会算少一倍；
/// - 按显示宽度切（`agent_task_render`）——只有这一种是对的。
///
/// 省略号也统一成 `…`（`...` 占 3 列，`…` 占 1 列）。
pub fn truncate_display(text: &str, max_width: usize) -> String {
    crate::ui::utils::render::truncate_to_display_width(text, max_width)
}

/// 按终端列宽折行，保留段落和空行；超窄视口仍保留完整宽字符。
pub fn wrap_detail(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut current = String::new();
        let mut used = 0;
        for ch in paragraph.chars() {
            let ch_width = crate::ui::utils::render::char_display_width(ch);
            if !current.is_empty() && used + ch_width > width {
                lines.push(std::mem::take(&mut current));
                used = 0;
            }
            current.push(ch);
            used += ch_width;
        }
        lines.push(current);
    }
    lines
}

/// 一行渲染结果里的纯文本（去掉所有样式）。
pub fn line_plain_text(line: &ratatui::text::Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>()
}

/// 把可视列号（鼠标坐标）换算成字符下标。
///
/// 可视列 ≠ 字符下标：CJK 汉字、emoji 占 2 列。选区复制必须走这个换算，
/// 否则中文只会复制到一半。
pub fn char_index_at_visual_col(text: &str, visual_col: usize) -> usize {
    let mut width = 0usize;
    for (i, ch) in text.chars().enumerate() {
        if width >= visual_col {
            return i;
        }
        width += crate::ui::utils::render::char_display_width(ch);
    }
    text.chars().count()
}

/// 按可视宽度把一行切成三段：前缀 / 选中段 / 后缀。
///
/// - `start_width`：前缀占多少**可视列**
/// - `end_width`：前缀 + 选中段一共占多少可视列
///
/// 切点落在宽字符中间时，整个宽字符归到后一段（宁可多给半个字，也不要把
/// 一个汉字劈成两半 —— 半个汉字进剪贴板是没法用的）。
pub fn split_by_width(
    text: &str,
    start_width: usize,
    end_width: usize,
) -> (String, String, String) {
    let mut prefix = String::new();
    let mut middle = String::new();
    let mut suffix = String::new();
    let mut current_width = 0usize;

    // 起点就在本段开头时**没有前缀**，必须直接进选中段。
    //
    // 以前这里一律 `in_prefix = true`，而 `in_middle` 只在前缀分支里被置位 ——
    // 于是 `start_width == 0` 时 `in_middle` 永远是 false，整段文字都掉进
    // suffix，选中段恒为空。选区起点落在某个 span 开头时（最常见的情形），
    // 屏幕上一点高亮都不会出现，拖选看着像"没生效"。
    let mut in_middle = start_width == 0;
    let mut in_prefix = !in_middle;

    for ch in text.chars() {
        let ch_width = crate::ui::utils::render::char_display_width(ch).max(1);

        if in_prefix && current_width < start_width {
            prefix.push(ch);
            current_width += ch_width;
            if current_width >= start_width {
                in_prefix = false;
                in_middle = true;
            }
        } else if in_middle && current_width < end_width {
            middle.push(ch);
            current_width += ch_width;
            if current_width >= end_width {
                in_middle = false;
            }
        } else {
            suffix.push(ch);
            current_width += ch_width;
        }
    }

    (prefix, middle, suffix)
}

pub fn strip_tool_running_prefix(s: &str) -> String {
    let t = s.trim();
    for prefix in crate::core::i18n::running_prefixes() {
        if let Some(rest) = t.strip_prefix(prefix) {
            return rest.trim().to_string();
        }
    }
    t.trim().to_string()
}

pub fn input_placeholder_text() -> String {
    crate::core::i18n::t1("ui.input.placeholder")
}

pub fn strip_system_reminder_blocks_inplace(s: &mut String) {
    if s.is_empty() {
        return;
    }
    if !s.to_ascii_lowercase().contains("system-reminder") {
        return;
    }

    const START_TAG: &str = "<system-reminder>";
    const END_TAG: &str = "</system-reminder>";

    loop {
        let lower = s.to_ascii_lowercase();
        let Some(start) = lower.find(START_TAG) else {
            break;
        };

        if let Some(end_rel) = lower[start..].find(END_TAG) {
            let mut end = start + end_rel + END_TAG.len();
            if s[end..].starts_with('\n') {
                end += 1;
            }
            s.replace_range(start..end, "");
        } else {
            s.truncate(start);
            break;
        }
    }

    while s.contains("\n\n\n") {
        *s = s.replace("\n\n\n", "\n\n");
    }
}

pub fn sanitize_for_tui(input: &str) -> String {
    sanitize_tui_text(input, false)
}

/// `sanitize_for_tui` 的结果缓存（容量很小的线程本地 LRU）。
///
/// 展开的思考块在流式期间会因 spinner 换帧而每帧重渲染；reasoning 正文在两次
/// token 之间并没有变化，却每次都要重跑 ANSI 全局正则与标签清理。这里按内容
/// 精确匹配复用上次的清理结果，命中时只剩一次引用计数拷贝。
pub(crate) fn sanitize_for_tui_cached(input: &str) -> std::rc::Rc<str> {
    const MAX_ENTRIES: usize = 8;
    const MAX_TOTAL_BYTES: usize = 1 << 20;

    std::thread_local! {
        static CACHE: std::cell::RefCell<
            std::collections::VecDeque<(u64, usize, std::rc::Rc<str>)>,
        > = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    }

    if input.is_empty() {
        return std::rc::Rc::from("");
    }
    let hash = input.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x1000_0000_01b3)
    });
    let len = input.len();
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(position) = cache.iter().position(|(cached_hash, cached_len, cached)| {
            *cached_hash == hash && *cached_len == len && &**cached == input
        }) {
            let entry = cache.remove(position).expect("position just found");
            let sanitized = entry.2.clone();
            cache.push_front(entry);
            return sanitized;
        }
        let sanitized: std::rc::Rc<str> = sanitize_for_tui(input).into();
        cache.push_front((hash, len, sanitized.clone()));
        let mut total: usize = cache.iter().map(|(_, _, cached)| cached.len()).sum();
        while cache.len() > MAX_ENTRIES || (total > MAX_TOTAL_BYTES && cache.len() > 1) {
            if let Some(evicted) = cache.pop_back() {
                total = total.saturating_sub(evicted.2.len());
            }
        }
        sanitized
    })
}

/// 工具输出保留可解析的 SGR 颜色和字体样式，但不保留终端控制指令。
pub(crate) fn sanitize_tool_output(input: &str) -> String {
    sanitize_tui_text(input, true)
}

/// 子代理转录 / 交接报告正文的统一清理：去掉 ANSI 序列，换行归一，过滤控制字符。
///
/// 交接报告的 reason / partial_result / evidence 都来自子代理输出，渲染前必须
/// 走同一份清理，不能直接把原始文本交给 Markdown 渲染器。
pub(crate) fn sanitize_agent_transcript_text(text: &str) -> String {
    let clean = crate::ui::utils::render::strip_ansi_codes(text)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ");
    clean
        .chars()
        .filter(|ch| !ch.is_control() || *ch == '\n')
        .collect()
}

fn sanitize_tui_text(input: &str, preserve_sgr: bool) -> String {
    if input.is_empty() {
        return String::new();
    }

    let cleaned = if preserve_sgr {
        crate::ui::utils::render::strip_ansi_controls(input)
    } else {
        crate::ui::utils::render::strip_ansi_codes(input)
    };

    let mut out = String::with_capacity(cleaned.len());
    let mut prev_was_cr = false;
    let mut last_was_newline = false;

    for ch in cleaned.chars() {
        match ch {
            '\r' => {
                if !last_was_newline {
                    out.push('\n');
                    last_was_newline = true;
                }
                prev_was_cr = true;
            }
            '\n' => {
                if prev_was_cr {
                    prev_was_cr = false;
                    continue;
                }
                out.push('\n');
                last_was_newline = true;
            }
            '\t' => {
                out.push_str("    ");
                prev_was_cr = false;
                last_was_newline = false;
            }
            // 普通不可见空白统一为空格；连接符必须保留，否则会拆散 emoji 和文字字形。
            '\u{200B}' | // Zero-width space
            '\u{FEFF}' | // Zero-width no-break space (BOM)
            '\u{00A0}' | // Non-breaking space
            '\u{202F}' | // Narrow no-break space
            '\u{205F}' | // Medium mathematical space
            '\u{3000}'   // Ideographic space
            => {
                out.push(' ');
                prev_was_cr = false;
                last_was_newline = false;
            }
            // 上方已过滤非 SGR 序列；保留 ESC 供样式解析器消费，不直接写终端。
            '\x1b' if preserve_sgr => {
                out.push(ch);
                prev_was_cr = false;
            }
            c if c.is_control() => {
                // Skip other control characters
                prev_was_cr = false;
            }
            c => {
                out.push(c);
                prev_was_cr = false;
                last_was_newline = false;
            }
        }
    }

    strip_internal_markup_outside_code(&out)
}

/// 内部提示和工具协议只从普通正文中清理，代码示例必须保留原文。
///
/// 使用 Markdown 解析器的源偏移识别代码范围，覆盖缩进代码、嵌套围栏、
/// 尚未闭合的流式围栏和行内代码，避免手写围栏判断与实际解析结果不一致。
fn strip_internal_markup_outside_code(text: &str) -> String {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};

    if !text.contains('<') {
        return text.to_owned();
    }

    let mut result = String::with_capacity(text.len());
    let mut copied_until = 0;
    let mut code_start = None;
    for (event, range) in Parser::new(text).into_offset_iter() {
        let protected = match event {
            Event::Start(Tag::CodeBlock(_)) => {
                code_start = Some(range.start);
                None
            }
            Event::End(TagEnd::CodeBlock) => code_start.take().map(|start| start..range.end),
            Event::Code(_) => Some(range),
            _ => None,
        };
        if let Some(range) = protected {
            let mut prose = text[copied_until..range.start].to_owned();
            strip_system_reminder_blocks_inplace(&mut prose);
            strip_dsml_blocks_inplace(&mut prose);
            strip_xml_tags_inplace(&mut prose);
            result.push_str(&prose);
            result.push_str(&text[range.clone()]);
            copied_until = range.end;
        }
    }
    let mut prose = text[copied_until..].to_owned();
    strip_system_reminder_blocks_inplace(&mut prose);
    strip_dsml_blocks_inplace(&mut prose);
    strip_xml_tags_inplace(&mut prose);
    result.push_str(&prose);
    result
}

/// Strip XML/HTML tags that LLMs sometimes generate in thinking content.
/// This prevents tags like `<parameter=file_path>`, `<thinking>`, etc. from
/// being displayed as raw text in the UI.
fn strip_xml_tags_inplace(s: &mut String) {
    let mut result = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '<' {
            // Check if this looks like an XML tag (not a comparison operator)
            let remaining: String = chars[i..].iter().take(20).collect();
            if remaining.starts_with("</")
                || remaining.starts_with("<parameter")
                || remaining.starts_with("<thinking")
                || remaining.starts_with("</think>")
                || remaining.starts_with("<function")
                || remaining.starts_with("</tool_call>")
                || remaining.starts_with("<tool")
                || remaining.starts_with("<system")
            {
                // Skip to end of tag
                while i < chars.len() && chars[i] != '>' {
                    i += 1;
                }
                if i < chars.len() {
                    i += 1; // Skip '>'
                }
                continue;
            }
        }
        result.push(chars[i]);
        i += 1;
    }

    *s = result;
}

pub fn sanitize_filename(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out.chars().take(80).collect()
}

pub fn should_save_tool_output(s: &str) -> bool {
    if s.len() > 8000 {
        return true;
    }
    let mut lines = 0usize;
    for _ in s.lines() {
        lines += 1;
        if lines > 120 {
            return true;
        }
    }
    false
}

pub fn format_elapsed_for_tool(ms: u128) -> String {
    if ms < 1000 {
        format!("{}ms", ms)
    } else {
        let s = ms as f64 / 1000.0;
        if s < 10.0 {
            format!("{:.1}s", s)
        } else {
            format!("{:.0}s", s)
        }
    }
}

pub fn inject_elapsed_into_tool_first_line(content: String, elapsed: Option<String>) -> String {
    let Some(e) = elapsed else {
        return content;
    };
    if let Some(pos) = content.find('\n') {
        let (first, rest) = content.split_at(pos);
        // Star CLI 风格：tool_name 或 × tool_name
        let updated = if first.starts_with("") {
            first.replacen("", &format!("({}) ", e), 1)
        } else if first.starts_with("× ") {
            first.replacen("× ", &format!("×({}) ", e), 1)
        } else {
            first.to_string()
        };
        let mut out = updated;
        out.push_str(rest);
        out
    } else if content.starts_with("") {
        content.replacen("", &format!("({}) ", e), 1)
    } else if content.starts_with("× ") {
        content.replacen("× ", &format!("×({}) ", e), 1)
    } else {
        content
    }
}

pub fn is_action_chain_line(line: &str) -> bool {
    let l = line.trim();
    if l.is_empty() {
        return false;
    }
    // 经验规则：这种中间态通常很短，并包含 input/action/do 以及分隔符
    if l.len() > 240 {
        return false;
    }
    let lower = l.to_ascii_lowercase();
    (lower.contains("input") && lower.contains("action") && lower.contains("do"))
        && (lower.contains('>') || lower.contains('→'))
}

pub fn collapse_action_chain_lines_inplace(s: &mut String) {
    if s.is_empty() {
        return;
    }
    // 只在出现明显动作链痕迹时才做处理，避免影响正常内容
    if !(s.contains('>') || s.contains('→')) {
        return;
    }
    if !(s.contains("input") || s.contains("Input")) {
        return;
    }

    let had_trailing_newline = s.ends_with('\n');
    let mut kept: Vec<String> = Vec::new();
    let mut last_chain: Option<String> = None;
    for line in s.split('\n') {
        if is_action_chain_line(line) {
            last_chain = Some(line.trim().to_string());
        } else {
            kept.push(line.to_string());
        }
    }
    if let Some(chain) = last_chain {
        kept.push(chain);
    }
    let mut rebuilt = kept.join("\n");
    if had_trailing_newline && !rebuilt.ends_with('\n') {
        rebuilt.push('\n');
    }
    *s = rebuilt;
}

pub fn strip_dsml_blocks_inplace(s: &mut String) {
    if s.is_empty() {
        return;
    }
    if !s.contains("DSML") {
        return;
    }

    // 有些上游会输出全角竖线格式，例如：<｜DSML｜invoke ...>
    // 这种情况下往往没有统一的 "<| DSML ... </| DSML" 包裹。
    // 先按行剔除明显的 DSML 行，避免其在 TUI/终端中透出。
    if s.contains("<｜DSML｜") || s.contains("</｜DSML｜") {
        let had_trailing_newline = s.ends_with('\n');
        let kept: Vec<&str> = s
            .lines()
            .filter(|line| {
                !(line.contains("DSML")
                    && (line.contains("<｜DSML｜")
                        || line.contains("</｜DSML｜")
                        || line.contains("function_calls")
                        || line.contains("invoke name=")))
            })
            .collect();
        let mut rebuilt = kept.join("\n");
        if had_trailing_newline && !rebuilt.ends_with('\n') {
            rebuilt.push('\n');
        }
        *s = rebuilt;
    }

    // 兼容旧的包裹格式：<| DSML ... </| DSML
    if !(s.contains("<|") || s.contains("<｜")) {
        return;
    }

    loop {
        let start = s
            .find("<| DSML")
            .or_else(|| s.find("<|DSML"))
            .or_else(|| s.find("<｜DSML"))
            .or_else(|| s.find("<｜ DSML"));
        let Some(start) = start else {
            break;
        };

        let end_candidates = ["</| DSML", "</|DSML", "</｜DSML", "</｜ DSML"];
        let mut end: Option<usize> = None;
        for m in end_candidates {
            if let Some(pos) = s[start..].find(m).map(|i| start + i) {
                end = match end {
                    Some(prev) => Some(prev.min(pos)),
                    None => Some(pos),
                };
            }
        }

        match end {
            Some(end) => {
                // 删除到结束标记所在行末（含换行），避免留下残片
                let after_end = s[end..]
                    .find('\n')
                    .map(|i| end + i + 1)
                    .unwrap_or_else(|| s.len());
                s.replace_range(start..after_end, "");
            }
            None => {
                // 只出现起始但还没等到结束：直接截断后半段
                s.truncate(start);
                break;
            }
        }
    }
}

pub fn stream_split_threshold_chars() -> usize {
    std::env::var("STAR_STREAM_SPLIT_CHARS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(8000)
}

/// 在 `max_chars` 个字符以内找最后一个安全切分点（字节偏移）。
///
/// 优先切在最后一个换行之后；没有换行时退化为「前 `max_chars` 个字符的字节长度」。
/// 返回值永远是字符边界，不会把多字节字符切成两半（旧实现用 `s[..=idx]` 按字节
/// 取前缀，遇到中文且没有换行时会切到字符中间 panic）。
pub fn find_last_split_point(s: &str, max_chars: usize) -> usize {
    let mut last_boundary = 0usize;
    let mut last_char_end = 0usize;
    let mut count = 0usize;
    for (i, ch) in s.char_indices() {
        if count >= max_chars {
            break;
        }
        count += 1;
        last_char_end = i + ch.len_utf8();
        if ch == '\n' {
            last_boundary = last_char_end;
        }
    }
    if last_boundary == 0 {
        last_char_end
    } else {
        last_boundary
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_wrap_preserves_cjk_and_blank_lines() {
        let lines = wrap_detail("错误原因\n\ntail", 4);
        assert_eq!(lines, vec!["错误", "原因", "", "tail"]);
        assert_eq!(wrap_detail("中", 0), vec!["中"]);
    }

    /// 截断不能切碎宽字符，也不能 panic。
    ///
    /// 回归：以前每个组件自己写一份 `truncate_str`，其中两处是**字节切片**
    /// （`&s[..n]`），切点落在多字节字符中间直接 panic —— 中文描述、中文路径
    /// 都会踩到。
    #[test]
    fn truncate_display_never_splits_a_multibyte_char() {
        let cjk = "研究 src/hooks 目录下的组件实现";
        for width in 0..=40 {
            let out = truncate_display(cjk, width);
            // 极窄宽度下用 1 列的 `…`，宽一点则是 `...`；两种省略号都要剥掉。
            let kept = out.trim_end_matches("...").trim_end_matches('…');
            assert!(cjk.starts_with(kept), "宽度 {width}：{out}");
        }
    }

    /// 截断按**显示列**算，不是字符数：中文一个字占 2 列。
    #[test]
    fn truncate_display_counts_display_columns() {
        // 6 个汉字 = 12 列
        assert_eq!(crate::ui::utils::render::display_width("中文测试文本"), 12);
        let out = truncate_display("中文测试文本", 5);
        assert!(
            crate::ui::utils::render::display_width(&out) <= 6,
            "实际：{out}"
        );
    }

    /// 短文本原样返回，不加省略号。
    #[test]
    fn truncate_display_keeps_short_input_intact() {
        assert_eq!(truncate_display("abc", 10), "abc");
    }

    #[test]
    fn tool_sanitizer_preserves_sgr_without_terminal_controls() {
        let raw = "\x1b[1mfailed\x1b[0m \x1b[32mgreen\x1b[0m\x1b[2J\x1b[?25l\x1b]0;title\x07\r\nnext\tline\x07";
        let clean = sanitize_tool_output(raw);
        assert_eq!(
            clean,
            "\x1b[1mfailed\x1b[0m \x1b[32mgreen\x1b[0m\nnext    line"
        );
        assert_eq!(sanitize_for_tui(raw), "failed green\nnext    line");
        let spans = crate::ui::utils::render::parse_ansi_text(&clean);
        assert!(spans[0]
            .style
            .add_modifier
            .contains(ratatui::style::Modifier::BOLD));
        assert_eq!(spans[2].style.fg, Some(ratatui::style::Color::Green));
        for sequence in ["\x1b[31", "\x1b[1 q", "\x1b[57442;1:3u", "\x1b]broken"] {
            let clean = sanitize_tool_output(&format!("safe{sequence}"));
            assert_eq!(clean, "safe", "{sequence:?}");
        }
    }

    #[test]
    fn sanitize_preserves_html_svg_and_inline_code() {
        let samples = [
            "```html\n<div><span>中文</span></div>\n```",
            "```svg\n<svg><text>图</text></svg>\n```",
            "~~~xml\n<tool>example</tool>\n~~~",
            "```html\n<div>streaming</div>",
            "    <div>indented</div>\n",
            "inline `</div>` example",
        ];
        for sample in samples {
            assert_eq!(sanitize_for_tui(sample), sample);
        }
    }

    #[test]
    fn sanitize_preserves_joiners_and_diagram_spacing() {
        let diagram = "```text\n┌───────┐\n│👩‍💻   │\n└───────┘\n```";
        assert_eq!(sanitize_for_tui(diagram), diagram);
        assert_eq!(
            sanitize_for_tui("e\u{301} a\u{200c}b"),
            "e\u{301} a\u{200c}b"
        );
    }

    #[test]
    fn sanitize_removes_internal_markup_but_keeps_neighboring_code() {
        let open = format!("<{}>", "system-reminder");
        let close = format!("</{}>", "system-reminder");
        let raw = format!("{open}\nhidden\n{close}\n\n```html\n<div>visible</div>\n```\n");
        let out = sanitize_for_tui(&raw);
        assert!(!out.contains("hidden"));
        assert!(out.contains("<div>visible</div>"));
    }

    /// harness 注入的 system-reminder 块不能漏到 UI 文本里。
    #[test]
    fn sanitize_for_tui_strips_system_reminder_blocks() {
        let open = format!("<{}>", "system-reminder");
        let close = format!("</{}>", "system-reminder");
        let raw = format!("before\n{open}\nHidden harness prompt\n{close}\nafter");
        let out = sanitize_for_tui(&raw);
        assert!(!out.contains("Hidden harness prompt"));
        assert!(!out.contains("system-reminder"));
        assert!(out.contains("before"));
        assert!(out.contains("after"));
    }

    /// 回归：旧实现用 `s[..=idx]` 按字节取前缀，中文且没有换行时切到字符中间 panic。
    #[test]
    fn find_last_split_point_returns_char_boundaries() {
        // 纯中文、无换行：任何 max_chars 都不能 panic，且切点落在字符边界
        for max_chars in 0..=8 {
            let idx = find_last_split_point("中文测试文本", max_chars);
            assert!(
                "中文测试文本".is_char_boundary(idx),
                "max_chars={max_chars}: idx={idx}"
            );
        }
        assert_eq!(find_last_split_point("中文测试文本", 0), 0);
        assert_eq!(find_last_split_point("中文测试文本", 1), "中".len());
        assert_eq!(find_last_split_point("中文测试文本", 2), "中文".len());

        // 有换行时切在最后一个换行之后
        assert_eq!(find_last_split_point("ab\n中文\ncd", 8), "ab\n中文\n".len());
        // max_chars 只数到 4 个字符（"ab\n中"），最后一个换行在 3 个字符处
        assert_eq!(find_last_split_point("ab\n中文\ncd", 4), "ab\n".len());
        // 空串
        assert_eq!(find_last_split_point("", 10), 0);
    }
}

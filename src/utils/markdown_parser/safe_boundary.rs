//! Markdown 流式输出的安全切分边界识别。
//!
//! 仅分析 UTF-8 文本行结构，不访问终端、会话状态或外部资源。围栏、列表和
//! 表格的判定集中于此；增量渲染继续由父模块负责。

/// 围栏标记解析结果。CommonMark: 最多 3 个前导空格，` 或 ~ 至少 3 个连续字符。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FenceMarker {
    ch: u8,
    len: usize,
}

/// 解析一行是否为 markdown 围栏标记（开启或关闭）。
fn parse_fence_marker(line: &str) -> Option<FenceMarker> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let first = *rest.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = rest.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    // 反引号围栏的 info string 不能含反引号
    if first == b'`' && rest[len..].contains('`') {
        return None;
    }
    Some(FenceMarker { ch: first, len })
}

/// 判断一行是否为给定开启围栏的合法关闭行：同字符、长度不短、尾部只有空白。
fn is_closing_fence(line: &str, open: &FenceMarker) -> bool {
    match parse_fence_marker(line) {
        Some(m) => {
            m.ch == open.ch && m.len >= open.len && line.trim_start()[m.len..].trim().is_empty()
        }
        None => false,
    }
}

/// Find the byte offset of the last paragraph boundary in the content.
/// A paragraph boundary is a double newline (`\n\n`) OUTSIDE a fenced code block.
/// Returns 0 if no safe boundary is found (entire content is unstable).
pub(super) fn last_paragraph_boundary(content: &str) -> usize {
    let mut candidates: Vec<usize> = Vec::new();
    let mut open_fence: Option<FenceMarker> = None;

    // 逐行扫描，跟踪代码围栏状态；围栏内的空行是代码内容，不能作为切分点，
    // 否则 stable 部分会包含未闭合围栏，流式期间反复重排导致页面跳动
    let bytes = content.as_bytes();
    let mut line_start = 0usize;
    for i in 0..=bytes.len() {
        if i == bytes.len() || bytes[i] == b'\n' {
            let line = &content[line_start..i];
            if let Some(marker) = parse_fence_marker(line) {
                match &open_fence {
                    Some(open) if is_closing_fence(line, open) => open_fence = None,
                    None => open_fence = Some(marker),
                    _ => {}
                }
            } else if open_fence.is_none()
                && line.trim().is_empty()
                && line_start > 0
                && i < bytes.len()
            {
                // 边界取换行符之后；i == len 是文件末尾虚拟行，不是有效边界
                candidates.push(i + 1);
            }
            line_start = i + 1;
        }
    }

    // 从后往前取第一个"安全"边界
    for &boundary in candidates.iter().rev() {
        if is_safe_boundary_start(&content[boundary..]) {
            return boundary;
        }
    }

    0
}

/// 判断文本开头是否是 markdown 列表项标记
fn starts_list_item(s: &str) -> bool {
    let first_line = s.lines().next().unwrap_or("").trim_start();
    for marker in ["- ", "* ", "+ ", "• "] {
        if first_line.starts_with(marker) {
            return true;
        }
    }
    // 有序列表: "1. " / "23) " 等
    let digits: String = first_line
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if !digits.is_empty() {
        let after = &first_line[digits.len()..];
        if after.starts_with(". ") || after.starts_with(") ") {
            return true;
        }
    }
    false
}

/// 判断边界之后的下一个非空行是否会破坏 markdown 结构。
/// 列表和表格的中间都不能切：列表会重新编号，表格后半会失去表头。
fn is_safe_boundary_start(s: &str) -> bool {
    !starts_list_item(s) && !starts_table_row(s)
}

/// 判断文本开头是否是 markdown 表格行。
/// GFM 表格允许带前导 `|`，也允许无前导 `|`（`A | B` + `--- | ---`）。
fn starts_table_row(s: &str) -> bool {
    let lines: Vec<&str> = s.lines().take(2).collect();
    let first = lines.first().map(|l| l.trim_start()).unwrap_or("");
    if first.starts_with('|') {
        return true;
    }
    // 无前导管道时，若下一行是分隔行且当前行含管道，则视为表格
    lines.get(1).map(|l| is_table_delimiter(l)).unwrap_or(false) && first.contains('|')
}

/// 判断一行是否为 GFM 表格分隔行（如 `--- | ---` / `:---: | ---:`）。
fn is_table_delimiter(line: &str) -> bool {
    let s = line.trim();
    if !s.contains('-') {
        return false;
    }
    let core = s.strip_prefix('|').unwrap_or(s);
    let core = core.strip_suffix('|').unwrap_or(core);
    let cells: Vec<&str> = core.split('|').collect();
    if cells.is_empty() {
        return false;
    }
    cells.iter().all(|c| {
        let c = c.trim();
        let c = c.strip_prefix(':').unwrap_or(c);
        let c = c.strip_suffix(':').unwrap_or(c);
        !c.is_empty() && c.bytes().all(|b| b == b'-')
    })
}

/// 把一段正在流式输出的 markdown 切成两半，返回 `(前半, 后半)`。
///
/// **为什么需要切**：会话运行中插入的需求，会把助手正在写的这段输出切成两半
/// —— 前半在用户消息之前，后半在之后。切点必须落在 markdown 的安全边界上，
/// 否则两半都不是合法 markdown：最常见的是**代码块被劈开**，前半的 ``` 没
/// 闭合，渲染时会把后面整段（含用户那条消息）都当成代码，用户的消息就
/// "插到 markdown 里面"了。
///
/// 规则：
/// - 正文此刻在代码块**外面**：切在最后一个段落边界（空行）之后，两半各自
///   都是完整段落；列表项中间不切（与 `last_paragraph_boundary` 同一口径）。
/// - 正文此刻在代码块**里面**：切在那个代码块的**开头**之前 —— 代码块整体
///   留在后半，前半是干净的正文，代码块不会被劈开。
/// - 找不到任何安全边界：前半是全部内容，后半为空（后续输出另起一条）。
/// - 代码块从偏移 0 开始：前半为空，代码块整体留在后半（与上面同口径）。
///
/// 切点永远是 UTF-8 字符边界（按行取，不会切进多字节字符中间）。
pub fn split_markdown_at_safe_boundary(content: &str) -> (String, String) {
    let bytes = content.as_bytes();
    let mut line_start = 0usize;
    let mut open_fence: Option<FenceMarker> = None;
    let mut fence_start: usize = 0;
    // 段落边界（空行之后的字节偏移）
    let mut boundaries: Vec<usize> = Vec::new();

    for i in 0..=bytes.len() {
        if i == bytes.len() || bytes[i] == b'\n' {
            let line = &content[line_start..i];
            if let Some(marker) = parse_fence_marker(line) {
                match &open_fence {
                    Some(open) if is_closing_fence(line, open) => open_fence = None,
                    None => {
                        open_fence = Some(marker);
                        fence_start = line_start;
                    }
                    _ => {}
                }
            } else if open_fence.is_none()
                && line.trim().is_empty()
                && line_start > 0
                && i < bytes.len()
            {
                boundaries.push(i + 1);
            }
            line_start = i + 1;
        }
    }

    let split_at = if open_fence.is_some() {
        // 正在代码块中间：切在代码块开头之前，代码块整体留在后半
        fence_start
    } else {
        boundaries
            .iter()
            .rev()
            .find(|&&b| is_safe_boundary_start(&content[b..]))
            .copied()
            .unwrap_or(content.len())
    };

    if split_at >= content.len() {
        return (content.to_string(), String::new());
    }
    if split_at == 0 {
        // 代码块从偏移 0 开始（或没有可切边界）：前半为空，整体留在后半
        return (String::new(), content.to_string());
    }

    (
        content[..split_at].to_string(),
        content[split_at..].to_string(),
    )
}

//! 会话内搜索（Ctrl+F）：在已经发生过的对话里找关键词。
//!
//! 光标语义：`ChatSearchState::cursor` 是 **query 的字节偏移**，始终落在字符边界上。
//! 所有 insert / remove / 切片都先用 [`clamp_cursor`] 夹到合法边界，中文与 emoji
//! 不会再被按字符数当字节下标切碎。
//!
use super::*;

/// 把光标夹到 `query` 的合法字符边界（`0..=len` 且 `is_char_boundary`）。
///
/// 查询串可能被外部测试或恢复逻辑直接赋值，光标因此可能越界或停在多字节字符中间；
/// 每个按键处理都先过这一步，保证后续切片不会 panic。
fn clamp_cursor(query: &str, cursor: usize) -> usize {
    let mut cursor = cursor.min(query.len());
    while cursor > 0 && !query.is_char_boundary(cursor) {
        cursor -= 1;
    }
    cursor
}

/// 光标前一个字符的起始字节位置。
fn prev_char_boundary(query: &str, cursor: usize) -> Option<usize> {
    if cursor == 0 {
        return None;
    }
    query[..cursor].char_indices().next_back().map(|(i, _)| i)
}

/// 光标处字符的结束字节位置。
fn next_char_boundary(query: &str, cursor: usize) -> Option<usize> {
    query[cursor..]
        .chars()
        .next()
        .map(|c| cursor + c.len_utf8())
}

/// 按词退格时的字符分类（与 tui-textarea 的 `CharKind` 保持一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordCharKind {
    Space,
    Punct,
    Other,
}

fn word_char_kind(c: char) -> WordCharKind {
    if c.is_whitespace() {
        WordCharKind::Space
    } else if c == '_' {
        WordCharKind::Other
    } else if c.is_ascii_punctuation() {
        WordCharKind::Punct
    } else {
        WordCharKind::Other
    }
}

/// 光标前的词起点（字节偏移）：退到前一个词的开头。
///
/// 空白是词的分隔符，退格时保留（与 tui-textarea 的 `delete_word` 一致）：
/// `"中 abc"` 在末尾按一次 Ctrl+Backspace 得到 `"中 "`。
fn word_start_before(query: &str, cursor: usize) -> usize {
    let mut chars = query[..cursor].chars().rev();
    let Some(first) = chars.next() else {
        return 0;
    };
    let mut kind = word_char_kind(first);
    let mut start = cursor - first.len_utf8();
    for c in chars {
        let next_kind = word_char_kind(c);
        if kind != WordCharKind::Space && next_kind != kind {
            return start;
        }
        kind = next_kind;
        start -= c.len_utf8();
    }
    0
}

/// 光标后的下一个词起点（字节偏移）；到末尾则返回 `query.len()`。
fn word_start_after(query: &str, cursor: usize) -> usize {
    let mut chars = query[cursor..].chars();
    let Some(first) = chars.next() else {
        return cursor;
    };
    let mut prev_kind = word_char_kind(first);
    let mut offset = cursor + first.len_utf8();
    for c in chars {
        let cur_kind = word_char_kind(c);
        if cur_kind != WordCharKind::Space && prev_kind != cur_kind {
            return offset;
        }
        prev_kind = cur_kind;
        offset += c.len_utf8();
    }
    query.len()
}

/// 打开对话内搜索面板（Ctrl+F）。
///
/// 搜的是**已经渲染出来的对话行**，不是 `chat_history` 里的结构化条目 ——
/// 用户记得的是"屏幕上那行写着 `cargo test`"，让他按渲染行去搜才对得上。
/// 命中行号落在 `ChatSearchState::matches` 里，与滚动/高亮共用一套坐标。
pub fn open_chat_search(state: &mut ChatState) {
    let scroll = state.scroll;
    state.chat_search.open(scroll);
    rerun_chat_search(state);
    // 面板是叠加层，不抢输入焦点：主输入框保持可打字
    state.auto_follow = false;
}

/// 关闭面板并回到打开前的滚动位置。
pub fn close_chat_search(state: &mut ChatState) {
    let restore = state.chat_search.restore_scroll;
    state.chat_search.close();
    let max_scroll = state
        .total_rendered_lines
        .saturating_sub(state.last_chat_height as usize);
    state.scroll = restore.min(max_scroll);
    // 只有原本就贴着底部才恢复跟随，否则会把用户正在读的历史拽走
    state.auto_follow = restore >= max_scroll;
}

/// 用当前 query 重跑搜索，并跳到视口内的第一个命中。
pub(super) fn rerun_chat_search(state: &mut ChatState) {
    let haystack = chat_search_haystack(state);
    state.chat_search.run(&haystack);

    let height = state.last_chat_height as usize;
    let top = state.scroll;
    let bottom = top + height;
    let viewport = |row: usize| row >= top && row < bottom;
    // 视口内没有命中时跳第一个，否则跳第一个落在视口里的
    let target = state
        .chat_search
        .matches
        .iter()
        .position(|row| viewport(*row))
        .unwrap_or(0);
    state.chat_search.selected = target;
    reveal_chat_search_match(state);
}

/// 把命中行滚进视口中央。
pub(super) fn reveal_chat_search_match(state: &mut ChatState) {
    let Some(row) = state.chat_search.current_match() else {
        return;
    };
    let height = state.last_chat_height as usize;
    if height == 0 {
        return;
    }
    state.scroll = row.saturating_sub(height / 3);
    let max_scroll = state.total_rendered_lines.saturating_sub(height);
    state.scroll = state.scroll.min(max_scroll);
    state.auto_follow = false;
}

/// 搜索用的逐行文本：与 `render_chat_lines` 的输出逐行对齐。
///
/// 必须与渲染同源，否则命中行号会整体错位（用户跳过去看到的是隔壁那条）。
/// 因此这里**按 entry 下标顺序**遍历 `rendered_cache` —— 它是 `HashMap`，
/// 直接 `.values()` 拿到的是任意顺序，命中会全落到错误的行上。
pub(super) fn chat_search_haystack(state: &ChatState) -> Vec<String> {
    let mut lines = Vec::with_capacity(state.total_rendered_lines);
    for idx in 0..state.chat_history.len() {
        // 缓存里没有的条目（尚未渲染过）当空行跳过：它们的行数在缓存缺失时不可知，
        // 猜一个高度只会让后面的行号全错。
        let Some((_, entry_lines)) = state.rendered_cache.get(&idx) else {
            continue;
        };
        for line in entry_lines {
            lines.push(
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>(),
            );
        }
    }
    lines
}

/// 搜索面板的按键处理。返回 `true` 表示这个键已被面板消费；`false` 表示应当
/// 继续走后面的处理层（目前只有 `Ctrl+Shift+F`：先收面板，再开全局文件搜索）。
///
/// 面板打开期间吞掉除下面这些键以外的一切 —— 漏一个就会表现为"打一个字进了主输入框"。
pub(super) fn handle_chat_search_key(state: &mut ChatState, key: KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    // AltGr 字符（如德语/波兰语布局的 `{`、`[`、`@`）在 Windows 上由 crossterm
    // 报告为 CONTROL|ALT；只有「修饰键成对出现或都缺失」时才插入字符。
    let altgr_or_plain = ctrl == alt;
    match key.code {
        KeyCode::Esc => {
            close_chat_search(state);
            true
        }
        // 纯 Ctrl+F 再按一次关掉自己；带 Shift 时顺手让全局文件搜索接手。
        // AltGr 的 'f' 不是快捷键，交给下面插入分支。
        KeyCode::Char('f') if ctrl && !alt => {
            close_chat_search(state);
            !key.modifiers.contains(KeyModifiers::SHIFT)
        }
        KeyCode::Enter => {
            if state.chat_search.step(true).is_some() {
                reveal_chat_search_match(state);
            }
            true
        }
        KeyCode::Backspace => {
            let cursor = clamp_cursor(&state.chat_search.query, state.chat_search.cursor);
            state.chat_search.cursor = cursor;
            if let Some(prev) = prev_char_boundary(&state.chat_search.query, cursor) {
                // Ctrl+Backspace 按词退格：退到前一个词的开头（空白保留，与编辑器一致）
                let new_cursor = if ctrl {
                    word_start_before(&state.chat_search.query, cursor)
                } else {
                    prev
                };
                state
                    .chat_search
                    .query
                    .replace_range(new_cursor..cursor, "");
                state.chat_search.cursor = new_cursor;
                rerun_chat_search(state);
            }
            true
        }
        KeyCode::Delete => {
            let cursor = clamp_cursor(&state.chat_search.query, state.chat_search.cursor);
            state.chat_search.cursor = cursor;
            let end = if ctrl {
                word_start_after(&state.chat_search.query, cursor)
            } else {
                next_char_boundary(&state.chat_search.query, cursor).unwrap_or(cursor)
            };
            if end > cursor {
                state.chat_search.query.replace_range(cursor..end, "");
                rerun_chat_search(state);
            }
            true
        }
        KeyCode::Left => {
            let cursor = clamp_cursor(&state.chat_search.query, state.chat_search.cursor);
            state.chat_search.cursor = if ctrl {
                word_start_before(&state.chat_search.query, cursor)
            } else {
                prev_char_boundary(&state.chat_search.query, cursor).unwrap_or(cursor)
            };
            true
        }
        KeyCode::Right => {
            let cursor = clamp_cursor(&state.chat_search.query, state.chat_search.cursor);
            state.chat_search.cursor = if ctrl {
                word_start_after(&state.chat_search.query, cursor)
            } else {
                next_char_boundary(&state.chat_search.query, cursor).unwrap_or(cursor)
            };
            true
        }
        KeyCode::Home => {
            state.chat_search.cursor = 0;
            true
        }
        KeyCode::End => {
            state.chat_search.cursor = state.chat_search.query.len();
            true
        }
        KeyCode::Char(c) if altgr_or_plain => {
            let cursor = clamp_cursor(&state.chat_search.query, state.chat_search.cursor);
            state.chat_search.query.insert(cursor, c);
            state.chat_search.cursor = cursor + c.len_utf8();
            rerun_chat_search(state);
            true
        }
        // 其余带 Ctrl/Alt 的字符不写入查询串（否则 Ctrl+A 之类的组合键会变成普通字符）
        KeyCode::Char(_) => true,
        KeyCode::Tab | KeyCode::Down => {
            if state.chat_search.step(true).is_some() {
                reveal_chat_search_match(state);
            }
            true
        }
        KeyCode::Up => {
            state.chat_search.step(false);
            reveal_chat_search_match(state);
            true
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn type_str(state: &mut ChatState, text: &str) {
        for c in text.chars() {
            assert!(handle_chat_search_key(
                state,
                key(KeyCode::Char(c), KeyModifiers::NONE)
            ));
        }
    }

    fn search_state(query: &str, cursor: usize) -> ChatState {
        let mut state = ChatState::test_fixture();
        state.chat_search.active = true;
        state.chat_search.query = query.to_string();
        state.chat_search.cursor = cursor;
        state
    }

    /// 回归：输入中文后光标按字符数累加，再敲字符时 `String::insert` 落到多字节
    /// 字符中间直接 panic（事件路径没有 catch_unwind，整个 TUI 退出）。
    #[test]
    fn typing_after_cjk_does_not_panic_and_keeps_byte_cursor() {
        let mut state = ChatState::test_fixture();
        state.chat_search.active = true;
        type_str(&mut state, "中");
        assert_eq!(state.chat_search.query, "中");
        assert_eq!(state.chat_search.cursor, "中".len());

        type_str(&mut state, "a");
        assert_eq!(state.chat_search.query, "中a");
        assert_eq!(state.chat_search.cursor, "中a".len());

        // emoji 同样按 UTF-8 字节推进
        type_str(&mut state, "😀");
        assert_eq!(state.chat_search.query, "中a😀");
        assert_eq!(state.chat_search.cursor, "中a😀".len());
        assert!(state
            .chat_search
            .query
            .is_char_boundary(state.chat_search.cursor));
    }

    /// 回归：中文 + Ctrl+Backspace 以前用字符下标切片 `query[..cursor]` 直接越界。
    #[test]
    fn ctrl_backspace_after_cjk_does_not_panic() {
        let mut state = ChatState::test_fixture();
        state.chat_search.active = true;
        type_str(&mut state, "中 abc");
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Backspace, KeyModifiers::CONTROL)
        ));
        // 删掉光标前的整个词（"abc"），连同词前的空白一起保留
        assert_eq!(state.chat_search.query, "中 ");
        assert_eq!(state.chat_search.cursor, "中 ".len());

        // 纯中文串（同一类字符）整段删掉，不会 panic
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Backspace, KeyModifiers::CONTROL)
        ));
        assert_eq!(state.chat_search.query, "");
        assert_eq!(state.chat_search.cursor, 0);

        // 已经是空串时再按也不 panic
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Backspace, KeyModifiers::CONTROL)
        ));
        assert_eq!(state.chat_search.query, "");
    }

    /// 退格必须删掉光标前那一个完整字符，而不是按字节删错或 panic。
    #[test]
    fn backspace_removes_the_character_before_the_cursor() {
        let mut state = ChatState::test_fixture();
        state.chat_search.active = true;
        type_str(&mut state, "中文a");
        assert_eq!(state.chat_search.cursor, "中文a".len());

        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Backspace, KeyModifiers::NONE)
        ));
        assert_eq!(state.chat_search.query, "中文");
        assert_eq!(state.chat_search.cursor, "中文".len());

        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Backspace, KeyModifiers::NONE)
        ));
        assert_eq!(state.chat_search.query, "中");
        assert_eq!(state.chat_search.cursor, "中".len());

        // 光标移到开头后插入
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Left, KeyModifiers::NONE)
        ));
        assert_eq!(state.chat_search.cursor, 0);
        type_str(&mut state, "前");
        assert_eq!(state.chat_search.query, "前中");
        assert_eq!(state.chat_search.cursor, "前".len());
    }

    /// 左右方向键 / Home / End / 词跳转都在字符边界上移动。
    #[test]
    fn cursor_movement_stays_on_char_boundaries() {
        let mut state = ChatState::test_fixture();
        state.chat_search.active = true;
        type_str(&mut state, "中a文");
        assert_eq!(state.chat_search.cursor, "中a文".len());

        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Left, KeyModifiers::NONE)
        ));
        assert_eq!(state.chat_search.cursor, "中a".len());
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Left, KeyModifiers::NONE)
        ));
        assert_eq!(state.chat_search.cursor, "中".len());
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Right, KeyModifiers::NONE)
        ));
        assert_eq!(state.chat_search.cursor, "中a".len());

        // 在中间插入，不破坏相邻多字节字符
        type_str(&mut state, "x");
        assert_eq!(state.chat_search.query, "中ax文");
        assert_eq!(state.chat_search.cursor, "中ax".len());

        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Home, KeyModifiers::NONE)
        ));
        assert_eq!(state.chat_search.cursor, 0);
        // 开头继续左移保持 0
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Left, KeyModifiers::NONE)
        ));
        assert_eq!(state.chat_search.cursor, 0);

        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::End, KeyModifiers::NONE)
        ));
        assert_eq!(state.chat_search.cursor, state.chat_search.query.len());
        // 末尾继续右移不越界
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Right, KeyModifiers::NONE)
        ));
        assert_eq!(state.chat_search.cursor, state.chat_search.query.len());

        // Ctrl+Left 跳到上一个词起点（"文" 与前面是同一类字符时退到整个串头）
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Left, KeyModifiers::CONTROL)
        ));
        assert_eq!(state.chat_search.cursor, 0);
    }

    /// Delete / Ctrl+Delete 与越界或落在非字符边界上的旧光标也不能 panic。
    #[test]
    fn delete_and_stale_cursor_are_safe() {
        let mut state = ChatState::test_fixture();
        state.chat_search.active = true;
        type_str(&mut state, "中a");
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Home, KeyModifiers::NONE)
        ));
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Delete, KeyModifiers::NONE)
        ));
        assert_eq!(state.chat_search.query, "a");
        assert_eq!(state.chat_search.cursor, 0);
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Delete, KeyModifiers::CONTROL)
        ));
        assert_eq!(state.chat_search.query, "");

        // 旧状态：cursor 落在「中」的字节 1（非字符边界）或越界
        for (query, cursor) in [("中", 1), ("中", 99), ("中a", 2)] {
            let mut state = search_state(query, cursor);
            assert!(handle_chat_search_key(
                &mut state,
                key(KeyCode::Char('x'), KeyModifiers::NONE)
            ));
            assert!(state
                .chat_search
                .query
                .is_char_boundary(state.chat_search.cursor));
            assert!(handle_chat_search_key(
                &mut state,
                key(KeyCode::Backspace, KeyModifiers::CONTROL)
            ));
            assert!(handle_chat_search_key(
                &mut state,
                key(KeyCode::Backspace, KeyModifiers::NONE)
            ));
            assert!(handle_chat_search_key(
                &mut state,
                key(KeyCode::Left, KeyModifiers::NONE)
            ));
        }
    }

    /// 带 Ctrl/Alt 的字符键不写入查询串（Ctrl+A 之类不该变成普通字符）。
    #[test]
    fn ctrl_chars_are_not_inserted() {
        let mut state = ChatState::test_fixture();
        state.chat_search.active = true;
        for (c, mods) in [
            ('a', KeyModifiers::CONTROL),
            ('x', KeyModifiers::CONTROL),
            ('a', KeyModifiers::ALT),
        ] {
            assert!(handle_chat_search_key(
                &mut state,
                key(KeyCode::Char(c), mods)
            ));
        }
        assert_eq!(state.chat_search.query, "");
    }

    /// AltGr（Windows 报告为 CONTROL|ALT）字符必须正常写入查询串；
    /// 纯 Ctrl 的 'f' 仍关闭搜索，AltGr 的 'f' 走插入。
    #[test]
    fn altgr_chars_are_inserted_but_plain_ctrl_f_still_closes() {
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let mut state = ChatState::test_fixture();
        state.chat_search.active = true;
        for c in ['{', '[', '@'] {
            assert!(handle_chat_search_key(
                &mut state,
                key(KeyCode::Char(c), altgr)
            ));
        }
        assert_eq!(state.chat_search.query, "{[@");

        // AltGr 的 'f' 是普通字符，不关闭面板。
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Char('f'), altgr)
        ));
        assert_eq!(state.chat_search.query, "{[@f");
        assert!(state.chat_search.active);

        // 无修饰键字符照常插入。
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Char('a'), KeyModifiers::NONE)
        ));
        assert_eq!(state.chat_search.query, "{[@fa");

        // 纯 Ctrl+F 关闭面板。
        assert!(handle_chat_search_key(
            &mut state,
            key(KeyCode::Char('f'), KeyModifiers::CONTROL)
        ));
        assert!(!state.chat_search.active);
    }
}

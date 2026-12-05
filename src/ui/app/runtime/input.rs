//! 输入缓冲：一批字符攒成整段插入，还是一行一行攒到回车为止。

use super::*;

/// Flush character batch buffer as paste block (>= 8 lines) or direct text insertion.
/// Used for capturing large paste from terminals that don't support Bracketed Paste.
pub(super) fn flush_input_batch(state: &mut ChatState, buf: &mut String) {
    if buf.is_empty() {
        return;
    }
    // Skip if Event::Paste was just processed — prevents double-paste when
    // WSL2/terminal sends both Event::Paste and individual char events for one action.
    if let Some(end_time) = state.paste_end_time {
        if end_time.elapsed() < Duration::from_millis(PASTE_DEBOUNCE_MS) {
            buf.clear();
            return;
        }
    }
    let text = std::mem::take(buf);
    if crate::ui::services::provider_models::paste(state, &text) {
        return;
    }

    // When the palette is open, route chars to the search filter, not the main textarea.
    if state.is_palette_open() {
        for c in text.chars() {
            if !c.is_control() {
                state.palette_filter.push(c);
            }
        }
        state.selected_palette_index = 0;
        return;
    }

    let line_count = text.chars().filter(|&c| c == '\n').count() + 1;
    let is_large = line_count >= crate::ui::state::INPUT_FOLD_MIN_LINES
        || text.len() >= crate::ui::events::clipboard_paste::PASTE_CHAR_THRESHOLD;
    if !state.is_input_modal_open() && is_large {
        state.paste_in_progress = true;
        state.paste_end_time = Some(Instant::now());
        crate::ui::events::clipboard_paste::insert_paste_block(state, text);
        crate::ui::events::clipboard_paste::sync_input_from_textarea(state);
        crate::ui::services::suggestions::on_input_changed(state);
    } else if state.is_input_modal_open() {
        state.modal_textarea.insert_str(&text);
    } else {
        state.textarea.insert_str(&text);
        state.input_line_count = state.textarea.lines().len();
        state.input = state.textarea.lines().join("\n");
        crate::ui::services::suggestions::on_input_changed(state);
    }
}

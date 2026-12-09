//! 页面布局回归：确认提示必须有自己的行，不能覆盖排队面板或挤掉输入区。

use super::*;
use ratatui::{backend::TestBackend, buffer::Buffer, Terminal};

fn render_confirmation(paste: bool, height: u16, queued: usize) -> (ChatState, Buffer) {
    let mut state = ChatState::test_fixture();
    state.show_clear_confirmation = !paste;
    state.show_paste_confirmation = paste;
    state.pending_paste = paste.then(|| "first\nsecond\nthird".to_string());
    for index in 0..queued {
        state
            .pending_user_messages
            .push_back(crate::types::UserInput::from(format!("/queued-{index}")));
    }
    let mut terminal = Terminal::new(TestBackend::new(100, height)).unwrap();
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    (state, terminal.backend().buffer().clone())
}

fn row_text(buffer: &Buffer, y: u16) -> String {
    (0..buffer.area.width)
        .map(|x| buffer[(x, y)].symbol())
        .collect()
}

fn confirmation_text(paste: bool) -> String {
    if paste {
        crate::core::i18n::t1("ui.paste.confirm").replace("{0}", "3")
    } else {
        crate::core::i18n::t1("ui.clear.confirm")
    }
}

#[test]
fn inline_confirmation_does_not_overwrite_the_queued_panel_footer() {
    for paste in [false, true] {
        let (state, buffer) = render_confirmation(paste, 24, 2);
        let input = state.last_input_area.unwrap();
        let footer = crate::core::i18n::t1("ui.queued.footer").replace("{0}", "2");
        assert!(row_text(&buffer, input.y - 1).contains(&confirmation_text(paste)));
        assert!(
            row_text(&buffer, input.y - 2).contains(&footer),
            "paste={paste}: queued footer must remain above the confirmation"
        );
        assert!(row_text(&buffer, input.y - 3).contains("/queued-1"));
        assert_eq!(state.pending_user_messages.len(), 2);
    }
}

#[test]
fn inline_confirmation_and_input_survive_short_viewports_with_a_full_queue() {
    for height in [8, 12, 18] {
        for paste in [false, true] {
            let (state, buffer) = render_confirmation(paste, height, 10);
            let input = state.last_input_area.unwrap();
            assert!(input.y > 0, "{height}: {input:?}");
            assert!(
                input.height >= 3,
                "{height}: confirmation must not squeeze the input borders and content: {input:?}"
            );
            assert!(
                row_text(&buffer, input.y - 1).contains(&confirmation_text(paste)),
                "{height}: confirmation must remain visible"
            );
            assert!(input.bottom() <= height);
            assert_eq!(state.pending_user_messages.len(), 10);
        }
    }
}

#[test]
fn inline_confirmation_releases_its_layout_row_when_dismissed() {
    for paste in [false, true] {
        let (mut state, _) = render_confirmation(paste, 24, 2);
        let confirmed_chat_height = state.last_chat_height;
        state.show_clear_confirmation = false;
        state.show_paste_confirmation = false;
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
        assert_eq!(state.last_chat_height, confirmed_chat_height + 1);
        let input = state.last_input_area.unwrap();
        let footer = crate::core::i18n::t1("ui.queued.footer").replace("{0}", "2");
        assert!(row_text(terminal.backend().buffer(), input.y - 1).contains(&footer));
    }
}

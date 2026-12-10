//! 启动等待期间的局部 ASCII 绕轨动画。
//!
//! 帧由启动事件循环推进；本组件只读帧号并写入指定区域，不读取时钟、启动任务或
//! 输出终端控制序列。空间不足时不绘制，避免挤占欢迎抬头、输入框和状态行。

use ratatui::{layout::Rect, style::Style, widgets::Paragraph, Frame};

use crate::ui::themes::Theme;

const WIDTH: u16 = 25;
const HEIGHT: u16 = 7;
const ORBIT: [(u16, u16); 12] = [
    (12, 0),
    (18, 1),
    (22, 2),
    (24, 3),
    (22, 4),
    (18, 5),
    (12, 6),
    (6, 5),
    (2, 4),
    (0, 3),
    (2, 2),
    (6, 1),
];

/// 在留白中居中绘制固定大小的字符图；窄屏和矮屏保持原有页面。
pub(crate) fn render(f: &mut Frame<'_>, area: Rect, tick: u64, theme: &Theme) {
    if area.width < WIDTH || area.height < HEIGHT {
        return;
    }
    let x = area.x + (area.width - WIDTH) / 2;
    let y = area.y + (area.height - HEIGHT) / 2;
    let track = Style::default().fg(theme.secondary);
    for (dx, dy) in ORBIT {
        f.buffer_mut()[(x + dx, y + dy)]
            .set_symbol(".")
            .set_style(track);
    }
    f.render_widget(
        Paragraph::new("< * >").style(Style::default().fg(theme.primary)),
        Rect::new(x + 10, y + 3, 5, 1),
    );
    let (dx, dy) = ORBIT[(tick % ORBIT.len() as u64) as usize];
    f.buffer_mut()[(x + dx, y + dy)]
        .set_symbol("o")
        .set_style(Style::default().fg(theme.primary));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::state::ChatState;
    use ratatui::{backend::TestBackend, buffer::Buffer, Terminal};

    fn capture(width: u16, height: u16, draw: impl FnOnce(&mut Frame<'_>)) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(draw).unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn startup_animation_moves_and_loops_without_changing_its_bounds() {
        let state = ChatState::test_fixture();
        let theme = state.theme_manager.current();
        let draw = |tick| capture(29, 11, |f| render(f, Rect::new(2, 2, 25, 7), tick, theme));
        let first = draw(0);
        let next = draw(1);
        assert_ne!(first, next);
        assert_eq!(first, draw(12));
        assert_eq!(first[(14, 2)].symbol(), "o");
        assert_eq!(next[(20, 3)].symbol(), "o");
        assert_eq!(next[(14, 2)].symbol(), ".");
        assert_eq!(first[(14, 5)].symbol(), "*");
        assert_eq!(first[(14, 5)].fg, theme.primary);
        for y in 0..11 {
            for x in 0..29 {
                if !(2..27).contains(&x) || !(2..9).contains(&y) {
                    assert_eq!(first[(x, y)].symbol(), " ");
                }
            }
        }
    }

    #[test]
    fn startup_animation_first_frame_snapshot() {
        let state = ChatState::test_fixture();
        crate::ui::test_support::assert_render!("startup_animation_first_frame", 29, 11, |f| {
            render(f, Rect::new(2, 2, 25, 7), 0, state.theme_manager.current());
        });
    }

    #[test]
    fn startup_animation_skips_small_areas() {
        let state = ChatState::test_fixture();
        for (width, height) in [(0, 0), (24, 7), (25, 6)] {
            let buffer = capture(30, 10, |f| {
                render(
                    f,
                    Rect::new(0, 0, width, height),
                    0,
                    state.theme_manager.current(),
                );
            });
            assert!(buffer.content.iter().all(|cell| cell.symbol() == " "));
        }
    }
}

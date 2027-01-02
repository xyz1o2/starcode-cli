//! 页面布局回归：确认提示、浮层和动态面板不能越界、覆盖输入区或留下残影。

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

#[test]
fn scroll_to_bottom_area_stays_inside_chat_bounds() {
    for width in 0..=22 {
        for height in [0, 1, 4] {
            let chat = Rect::new(7, 11, width, height);
            let indicator = scroll_to_bottom_area(chat);
            if width == 0 || height == 0 {
                assert_eq!(indicator, None, "{chat:?}");
                continue;
            }
            let indicator = indicator.unwrap();
            assert_eq!(indicator.width, width.min(18));
            assert_eq!(indicator.height, 1);
            assert!(indicator.x >= chat.x && indicator.right() <= chat.right());
            assert!(indicator.y >= chat.y);
            assert_eq!(indicator.bottom(), chat.bottom());
        }
    }
    assert_eq!(
        scroll_to_bottom_area(Rect::new(7, 11, 40, 4)),
        Some(Rect::new(27, 14, 18, 1)),
        "normal viewports keep the existing two-column right margin"
    );
}

#[test]
fn scroll_to_bottom_is_not_drawn_when_chat_height_is_zero() {
    let mut state = ChatState::test_fixture();
    state.auto_follow = false;
    let mut terminal = Terminal::new(TestBackend::new(24, 3)).unwrap();
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    let before = terminal.backend().buffer().clone();
    assert_eq!(state.last_chat_area.unwrap().height, 0);
    assert!(state.last_input_area.unwrap().height > 0);

    state.show_scroll_to_bottom = true;
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    assert_eq!(
        terminal.backend().buffer(),
        &before,
        "an empty chat area must not let the indicator overwrite the input or footer"
    );
}

/// 极矮终端（高度 < 4）下 footer 不能超出视口：`footer_h` 夹到 `viewport.height` 后，
/// 输入区与状态栏仍落在屏幕内，不 panic。
#[test]
fn footer_stays_within_ultra_short_viewports() {
    for height in 1..=4u16 {
        for paste in [false, true] {
            let mut state = ChatState::test_fixture();
            state.show_clear_confirmation = !paste;
            state.show_paste_confirmation = paste;
            state.pending_paste = paste.then(|| "a\nb".to_string());
            let mut terminal = Terminal::new(TestBackend::new(40, height)).unwrap();
            terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
            let input = state.last_input_area.unwrap();
            assert!(
                input.y.saturating_add(input.height) <= height,
                "height={height} paste={paste}: input {input:?} must stay inside the viewport"
            );
            let chat = state.last_chat_area.unwrap();
            assert!(chat.y.saturating_add(chat.height) <= height);
        }
    }
}

#[test]
fn scroll_to_bottom_is_clipped_in_narrow_viewports() {
    for width in 1..=20 {
        let mut state = ChatState::test_fixture();
        state.auto_follow = false;
        let mut terminal = Terminal::new(TestBackend::new(width, 18)).unwrap();
        terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
        let before = terminal.backend().buffer().clone();

        state.show_scroll_to_bottom = true;
        terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
        let chat = state.last_chat_area.unwrap();
        let indicator = scroll_to_bottom_area(chat).unwrap();
        let input = state.last_input_area.unwrap();
        assert!(indicator.right() <= chat.right());
        assert!(indicator.bottom() <= chat.bottom());
        assert!(indicator.bottom() <= input.y);
        let buffer = terminal.backend().buffer();
        assert_eq!(
            buffer[(indicator.x, indicator.y)].bg,
            state.theme_manager.current().selection_bg
        );
        for y in 0..buffer.area.height {
            for x in 0..width {
                if y != indicator.y || x < indicator.x || x >= indicator.right() {
                    assert_eq!(
                        buffer[(x, y)],
                        before[(x, y)],
                        "width={width}: indicator must not modify cell ({x}, {y}) outside {indicator:?}"
                    );
                }
            }
        }
    }
}

/// 真实绘制入口往返详情时隔离主进度和清单，不能靠改 is_processing/is_visible 藏掉状态。
#[test]
fn subagent_view_hides_main_progress_and_todo_then_restores_them() {
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    state.current_status_line = Some("MAIN_PROGRESS_SENTINEL".into());
    state.current_model = "configured-model".into();
    state.turn_tokens = 8700;
    state.task_panel.task_manager = crate::core::tasks::manager::TaskManager::new();
    state.task_panel.active_goals.clear();
    state
        .task_panel
        .task_manager
        .add_task(crate::core::tasks::models::TaskNode::new(
            "MAIN_TODO_SENTINEL".into(),
        ))
        .unwrap();
    state.task_panel.is_visible = true;
    let started_at = std::time::Instant::now();
    state.active_agent_tasks.insert(
        "child".into(),
        crate::ui::state::store::AgentTaskInfo {
            task_id: "child".into(),
            agent_type: "Explore".into(),
            description: "child task".into(),
            status: crate::types::AgentTaskStatus::Running,
            tool_use_count: 0,
            tokens: 0,
            is_async: true,
            is_resolved: false,
            is_error: false,
            last_tool_info: None,
            name: None,
            task_description: None,
            started_at,
            finished_at: Some(started_at),
            sub_entries: vec![crate::types::ChatEntry::assistant(
                "CHILD_TRANSCRIPT_SENTINEL",
            )],
            entry_idx: 0,
            handoff_summary: None,
        },
    );
    // 光标停在选择器不等于正在查看详情，主进度和 Todo 仍须显示。
    state.bg_agent_selection = Some(1);
    let mut terminal = Terminal::new(TestBackend::new(140, 32)).unwrap();
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    let main_text: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(main_text.contains("MAIN_PROGRESS_SENTINEL"));
    assert!(main_text.contains("MAIN_TODO_SENTINEL"));
    let main_chat_height = state.last_chat_height;

    state.enter_teammate_view("child");
    state.bg_agent_selection = None;
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    let child_text: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(child_text.contains("CHILD_TRANSCRIPT_SENTINEL"));
    assert!(!child_text.contains("MAIN_PROGRESS_SENTINEL"));
    assert!(!child_text.contains("MAIN_TODO_SENTINEL"));
    assert!(!child_text.contains("tokens this turn"));
    assert!(child_text.contains("configured-model"));
    let selector = state.last_bg_selector_area.unwrap();
    let return_hint = crate::core::i18n::t1("ui.agent.return_hint");
    assert!(row_text(terminal.backend().buffer(), selector.y).contains(&return_hint));
    let input = state.last_input_area.unwrap();
    assert!((0..input.width).all(|x| {
        terminal.backend().buffer()[(input.x + x, input.bottom() - 1)].symbol() == "─"
    }));
    assert!(state.last_chat_height > main_chat_height);
    assert!(state.task_panel.is_visible && state.is_processing);

    state.exit_teammate_view();
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    let restored: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(restored.contains("MAIN_PROGRESS_SENTINEL"));
    assert!(restored.contains("MAIN_TODO_SENTINEL"));
    assert!(!restored.contains("CHILD_TRANSCRIPT_SENTINEL"));
    assert!(!restored.contains(&return_hint));
    assert_eq!(state.last_chat_height, main_chat_height);
}

/// 清单反复更新时，主聊天仍须显示实际正文和工具结果，而不是被重复清单挤走。
#[test]
fn repeated_todo_updates_keep_main_chat_output_visible() {
    use crate::types::{ChatEntry, StarToolCall, StarToolCallFunction, ToolResult};
    let mut state = ChatState::test_fixture();
    state.typewriter.enabled = false;
    state.is_processing = true;
    state.auto_follow = true;
    state.chat_history.clear();
    state.task_panel.task_manager = crate::core::tasks::manager::TaskManager::new();
    state.task_panel.active_goals.clear();
    let todos: Vec<_> = (0..40)
        .map(|index| {
            let label = format!("TODO_ITEM_{index}");
            state
                .task_panel
                .task_manager
                .add_task(crate::core::tasks::models::TaskNode::new(label.clone()))
                .unwrap();
            serde_json::json!({"content": label, "status": "pending"})
        })
        .collect();
    state.task_panel.is_visible = true;
    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    for turn in 0..3 {
        state
            .chat_history
            .push(ChatEntry::assistant("MAIN_REPLY_SENTINEL"));
        let read = StarToolCall {
            id: format!("read-{turn}"),
            call_type: "function".into(),
            function: StarToolCallFunction {
                name: "Bash".into(),
                arguments: r#"{"command":"pwd"}"#.into(),
            },
        };
        let result = ToolResult {
            success: true,
            output: Some("MAIN_TOOL_OUTPUT_SENTINEL".into()),
            error: None,
            data: None,
            llm_content: None,
        };
        state
            .chat_history
            .push(ChatEntry::tool_call("", read.clone()).with_streaming(false));
        state
            .chat_history
            .push(ChatEntry::tool_result("", read, result.clone()));
        let todo = StarToolCall {
            id: format!("todo-{turn}"),
            call_type: "function".into(),
            function: StarToolCallFunction {
                name: "TodoWrite".into(),
                arguments: serde_json::json!({"todos": todos}).to_string(),
            },
        };
        state
            .chat_history
            .push(ChatEntry::tool_call("", todo.clone()).with_streaming(false));
        state
            .chat_history
            .push(ChatEntry::tool_result("", todo, result));
        terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
        let area = state.last_chat_area.unwrap();
        let chat = (area.y..area.bottom())
            .map(|y| row_text(terminal.backend().buffer(), y))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(chat.contains("MAIN_REPLY_SENTINEL"), "turn={turn}: {chat}");
        assert!(
            chat.contains("MAIN_TOOL_OUTPUT_SENTINEL"),
            "turn={turn}: {chat}"
        );
        assert!(
            !chat.contains("TODO_ITEM_39"),
            "the pinned panel owns the checklist: {chat}"
        );
    }
}

#[test]
fn compaction_animation_updates_in_the_live_page_and_leaves_no_residue() {
    let mut state = ChatState::test_fixture();
    let mut terminal = Terminal::new(TestBackend::new(80, 18)).unwrap();
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    let chat_height = state.last_chat_height;
    state.is_processing = true;
    state.compaction_started_at = Some(std::time::Instant::now());
    let label = crate::core::i18n::t1("ui.compaction.working");
    for tick in [0, 3, 12] {
        state.animation_tick = tick;
        terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
        let input = state.last_input_area.unwrap();
        let progress = row_text(terminal.backend().buffer(), input.y - 1);
        assert!(progress.contains(&label), "{progress}");
        assert!(
            progress.contains(crate::ui::components::common::spinner::get_compaction_frame(tick))
        );
        assert_eq!(state.last_chat_height, chat_height);
        assert_eq!(
            state.animation_tick, tick,
            "render must not advance the clock"
        );
    }
    state.is_processing = false;
    state.compaction_started_at = None;
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    let input = state.last_input_area.unwrap();
    assert!(row_text(terminal.backend().buffer(), input.y - 1)
        .trim()
        .is_empty());
    assert_eq!(state.last_chat_height, chat_height);
}

#[test]
fn background_panel_leaves_no_residue_across_consecutive_frames() {
    let mut state = ChatState::test_fixture();
    // 紧凑状态栏不显示墙钟耗时，连续帧只比较面板带来的变化。
    let mut terminal = Terminal::new(TestBackend::new(58, 24)).unwrap();
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    let without_panel = terminal.backend().buffer().clone();
    let chat_height = state.last_chat_height;
    let started_at = std::time::Instant::now();
    state.active_agent_tasks.insert(
        "layout-agent".into(),
        crate::ui::state::store::AgentTaskInfo {
            task_id: "layout-agent".into(),
            agent_type: "Explore".into(),
            description: "panel residue sentinel".into(),
            status: crate::types::AgentTaskStatus::Running,
            tool_use_count: 0,
            tokens: 0,
            is_async: true,
            is_resolved: true,
            is_error: false,
            last_tool_info: None,
            name: None,
            task_description: None,
            started_at,
            finished_at: Some(started_at),
            sub_entries: Vec::new(),
            entry_idx: 0,
            handoff_summary: None,
        },
    );
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    let panel = state.last_bg_selector_area.unwrap();
    assert_eq!(panel.height, 2);
    assert!(row_text(terminal.backend().buffer(), panel.y + 1).contains("panel residue sentinel"));
    assert_eq!(state.last_chat_height + panel.height, chat_height);

    // 即使后台任务超过视口容量，也不能把主聊天压缩成一行。
    let template = state.active_agent_tasks["layout-agent"].clone();
    for index in 0..30 {
        let id = format!("layout-agent-{index}");
        let mut task = template.clone();
        task.task_id = id.clone();
        state.active_agent_tasks.insert(id, task);
    }
    state.task_panel.is_visible = true;
    state.task_panel.task_manager = crate::core::tasks::manager::TaskManager::new();
    state.task_panel.active_goals.clear();
    for index in 0..10 {
        state
            .task_panel
            .task_manager
            .add_task(crate::core::tasks::models::TaskNode::new(format!(
                "Task {index}"
            )))
            .unwrap();
    }
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    assert!(state.last_chat_height >= chat_height / 2);
    assert!(state.last_input_area.unwrap().bottom() <= 24);
    state.task_panel.is_visible = false;
    state.active_agent_tasks.clear();
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    assert_eq!(state.last_bg_selector_area, None);
    assert_eq!(state.last_chat_height, chat_height);
    assert_eq!(
        terminal.backend().buffer(),
        &without_panel,
        "the same terminal must remove panel text and styles without an explicit clear"
    );
}

#[cfg(test)]
mod terminal_handoff_ux_tests {
    use super::*;
    use crate::types::{AgentTaskStatus, ChatEntry};
    use crate::ui::state::store::AgentTaskInfo;
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn insert_long_agent_task(
        state: &mut ChatState,
        id: &str,
        status: AgentTaskStatus,
        summary: &str,
        sub_entries: Vec<ChatEntry>,
    ) {
        state.active_agent_tasks.insert(
            id.to_string(),
            AgentTaskInfo {
                task_id: id.to_string(),
                agent_type: "Explore".to_string(),
                description: "Inspect retry paths".to_string(),
                status: status.clone(),
                tool_use_count: 5,
                tokens: 1200,
                is_async: true,
                is_resolved: true,
                is_error: status == AgentTaskStatus::Failed,
                last_tool_info: Some("Max turns reached: incomplete (partial retained)".into()),
                name: None,
                task_description: Some("Inspect retry paths".into()),
                started_at: std::time::Instant::now(),
                finished_at: Some(std::time::Instant::now()),
                sub_entries,
                entry_idx: 0,
                handoff_summary: Some(summary.to_string()),
            },
        );
    }

    fn draw_frame(state: &mut ChatState, width: u16, height: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|f| crate::ui::app::draw_ui(f, state)).unwrap();
        term.backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    fn buffer_lines(state: &mut ChatState, width: u16, height: u16) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|f| crate::ui::app::draw_ui(f, state)).unwrap();
        let buf = term.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                // TestBackend 的宽字符续占位不是正文；最后一列属于 scrollbar。
                let mut text = String::new();
                let mut x = 0;
                while x < buf.area.width.saturating_sub(1) {
                    let symbol = buf[(x, y)].symbol();
                    text.push_str(symbol);
                    x += unicode_width::UnicodeWidthStr::width(symbol).max(1) as u16;
                }
                text.trim_end().to_string()
            })
            .collect()
    }

    fn mouse_click(state: &mut ChatState, x: u16, y: u16) {
        crate::ui::events::mouse::handle_mouse_event(
            state,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            },
        );
        crate::ui::events::mouse::handle_mouse_event(
            state,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            },
        );
    }

    async fn press(state: &mut ChatState, code: KeyCode, modifiers: KeyModifiers) {
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        crate::ui::events::input::handle_key_event(
            state,
            KeyEvent::new(code, modifiers),
            &tx,
            None,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn detail_view_survives_main_stream_and_restores_scroll_on_terminal_update() {
        use crate::ui::services::stream::handle_stream_update;
        let mut state = ChatState::test_fixture();
        state.chat_history = (0..100)
            .map(|i| ChatEntry::assistant(format!("main {i}")))
            .collect();
        let task_update = |status| crate::runtime::messages::StreamMessage::AgentTaskUpdate {
            message_id: 1,
            originating_tool_call_id: None,
            task_id: "child".into(),
            agent_type: "Explore".into(),
            description: "Inspect retry paths".into(),
            status,
            duration_ms: None,
            tool_use_count: 2,
            tokens: 42,
            is_async: true,
            is_resolved: true,
            is_error: false,
            last_tool_info: None,
            name: None,
            task_description: None,
            new_sub_entries: vec![ChatEntry::assistant("child output\n\n".repeat(80))],
            sub_entries_is_snapshot: true,
            handoff_summary: None,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        handle_stream_update(&mut state, task_update(AgentTaskStatus::Running), &tx)
            .await
            .unwrap();
        draw_frame(&mut state, 80, 30);
        state.auto_follow = false;
        state.scroll = 54;
        state.enter_teammate_view("child");
        draw_frame(&mut state, 80, 30);
        state.scroll = 17;
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        handle_stream_update(
            &mut state,
            crate::runtime::messages::StreamMessage::Start {
                message_id: 999,
                kind: crate::runtime::messages::StreamStartKind::Operation,
            },
            &tx,
        )
        .await
        .unwrap();
        assert_eq!((state.scroll, state.auto_follow), (17, false));
        state.auto_follow = true;
        draw_frame(&mut state, 80, 30);
        let detail_tail = state.scroll;
        handle_stream_update(&mut state, task_update(AgentTaskStatus::Running), &tx)
            .await
            .unwrap();
        assert_eq!(
            state.scroll, detail_tail,
            "main virtual_list must not clamp detail auto-follow"
        );
        handle_stream_update(&mut state, task_update(AgentTaskStatus::Completed), &tx)
            .await
            .unwrap();
        assert!(state.viewing_agent_task_id.is_none());
        assert_eq!((state.scroll, state.auto_follow), (54, false));
        draw_frame(&mut state, 80, 30);
        assert_eq!((state.scroll, state.auto_follow), (54, false));
    }

    #[tokio::test]
    async fn detail_scroll_isolation_covers_selector_reopen_resize_and_navigation() {
        for width in [44, 120] {
            for main_follow in [false, true] {
                for status in [AgentTaskStatus::Completed, AgentTaskStatus::Paused] {
                    let mut state = ChatState::test_fixture();
                    state.chat_history = (0..100)
                        .map(|i| ChatEntry::assistant(format!("main {i}")))
                        .collect();
                    let card = state.chat_history.len();
                    state
                        .chat_history
                        .push(ChatEntry::agent_task("child", "Explore"));
                    let report = format!(
                        "REPORT_START\n\n{}\n\nREPORT_END",
                        "中文证据 RetryBackoff evidence with several wrapped words\n\n".repeat(60)
                    );
                    insert_long_agent_task(
                        &mut state,
                        "child",
                        status,
                        &report,
                        (0..40)
                            .map(|i| ChatEntry::system_message(format!("tool {i}")))
                            .collect(),
                    );
                    draw_frame(&mut state, width, 24);
                    state.auto_follow = main_follow;
                    if !main_follow {
                        state.scroll = 54;
                    }
                    draw_frame(&mut state, width, 24);
                    let saved = (state.scroll, state.auto_follow);
                    assert!(state.open_agent_view_from_entry(card));
                    assert!(draw_frame(&mut state, width, 24).contains("REPORT_START"));
                    let report_start = state.scroll;
                    press(&mut state, KeyCode::PageDown, KeyModifiers::NONE).await;
                    draw_frame(&mut state, width, 24);
                    assert!(state.scroll > report_start);
                    press(&mut state, KeyCode::PageUp, KeyModifiers::NONE).await;
                    draw_frame(&mut state, width, 24);
                    assert_eq!(state.scroll, report_start);
                    press(&mut state, KeyCode::End, KeyModifiers::CONTROL).await;
                    assert!(draw_frame(&mut state, width, 24).contains("REPORT_END"));
                    assert!(state.auto_follow);
                    let resized = if width == 44 { 120 } else { 44 };
                    assert!(draw_frame(&mut state, resized, 24).contains("REPORT_END"));
                    press(&mut state, KeyCode::Home, KeyModifiers::CONTROL).await;
                    assert!(draw_frame(&mut state, resized, 24).contains("Inspect retry paths"));
                    assert_eq!(state.scroll, 0);
                    press(&mut state, KeyCode::Esc, KeyModifiers::NONE).await;
                    assert_eq!((state.scroll, state.auto_follow), saved);
                    // 恢复原宽度后主会话仍在原位置；重新打开卡片首帧用新的真实宽度。
                    draw_frame(&mut state, width, 24);
                    assert_eq!((state.scroll, state.auto_follow), saved);
                    assert!(state.open_agent_view_from_entry(card));
                    assert!(draw_frame(&mut state, resized, 24).contains("REPORT_START"));
                    press(&mut state, KeyCode::Esc, KeyModifiers::NONE).await;
                    // 暂停任务在选择器中可用；Enter 从说明开始，再 Enter 恢复主会话。
                    state.active_agent_tasks.get_mut("child").unwrap().status =
                        AgentTaskStatus::Paused;
                    state.bg_agent_selection = Some(1);
                    press(&mut state, KeyCode::Enter, KeyModifiers::NONE).await;
                    assert_eq!(state.viewing_agent_task_id.as_deref(), Some("child"));
                    assert!(draw_frame(&mut state, width, 24).contains("Inspect retry paths"));
                    assert_eq!(state.scroll, 0);
                    press(&mut state, KeyCode::Enter, KeyModifiers::NONE).await;
                    assert!(state.viewing_agent_task_id.is_none());
                    assert_eq!((state.scroll, state.auto_follow), saved);
                }
            }
        }
    }

    #[tokio::test]
    async fn detail_mouse_copy_matches_scrolled_wrapped_rows_at_both_widths() {
        for width in [44, 120] {
            let mut state = ChatState::test_fixture();
            state.chat_history = vec![ChatEntry::agent_task("hidden", "Explore")];
            insert_long_agent_task(&mut state, "hidden", AgentTaskStatus::Running, "", vec![]);
            insert_long_agent_task(
                &mut state,
                "child",
                AgentTaskStatus::Completed,
                &format!(
                    "REPORT_START\n\n{}",
                    "中文证据 RetryBackoff evidence with several wrapped words\n\n".repeat(60)
                ),
                vec![ChatEntry::system_message("child tool")],
            );
            draw_frame(&mut state, width, 24);
            state.enter_teammate_view("child");
            draw_frame(&mut state, width, 24);
            state.scroll = 17;
            let rows = buffer_lines(&mut state, width, 24);
            let area = state.last_chat_area.unwrap();
            mouse_click(&mut state, area.x + 2, area.y);
            assert_eq!(state.viewing_agent_task_id.as_deref(), Some("child"));
            let x_end = area.x + width - 2;
            for (kind, y, x) in [
                (MouseEventKind::Down(MouseButton::Left), area.y, area.x),
                (MouseEventKind::Drag(MouseButton::Left), area.y + 2, x_end),
                (MouseEventKind::Up(MouseButton::Left), area.y + 2, x_end),
            ] {
                crate::ui::events::mouse::handle_mouse_event(
                    &mut state,
                    MouseEvent {
                        kind,
                        column: x,
                        row: y,
                        modifiers: KeyModifiers::NONE,
                    },
                );
            }
            let expected = rows[area.y as usize..area.y as usize + 3]
                .iter()
                .filter(|s| !s.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                state.get_selected_text().as_deref(),
                Some(expected.as_str())
            );
            // 首尾空白区拖选钳到详情尾部，不沿用主会话最后一个条目的高度。
            press(&mut state, KeyCode::End, KeyModifiers::CONTROL).await;
            draw_frame(&mut state, width, 24);
            crate::ui::events::mouse::handle_mouse_event(
                &mut state,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: area.x,
                    row: area.y,
                    modifiers: KeyModifiers::NONE,
                },
            );
            crate::ui::events::mouse::handle_mouse_event(
                &mut state,
                MouseEvent {
                    kind: MouseEventKind::Drag(MouseButton::Left),
                    column: x_end,
                    row: area.y + area.height + 5,
                    modifiers: KeyModifiers::NONE,
                },
            );
            let range =
                crate::ui::selection::SelectionRange::resolve(&state.text_selection).unwrap();
            assert_eq!(range.end.0, 0);
            assert_eq!(range.end.1, state.total_rendered_lines - 1);
        }
    }

    #[tokio::test]
    async fn long_report_card_starts_at_handoff_and_escape_restores_main_scroll() {
        let mut state = ChatState::test_fixture();
        // 主会话放入足够多条目产生真实高度（让主会话可向上滚动到中间位置）。
        for i in 0..30 {
            state.chat_history.push(ChatEntry::user(format!(
                "main message {i} with extra text to wrap"
            )));
            state.chat_history.push(ChatEntry::assistant(format!(
                "main assistant answer {i} more text"
            )));
        }
        state
            .chat_history
            .push(ChatEntry::agent_task("agent-long-report", "Explore"));
        let card_idx = state.chat_history.len() - 1;

        // 构造长 Markdown 报告（明确包含头/中/尾三段哨兵文本）+ 工具转录。
        let mut report = String::from("HEADER_SENTINEL_001\n\n");
        for i in 0..120 {
            report.push_str(&format!("- Evidence item {i:03} with explanation detail so markdown wraps across lines nicely.\n"));
        }
        report.push_str("\nMIDDLE_SENTINEL_200\n");
        for i in 0..120 {
            report.push_str(&format!(
                "Additional analysis paragraph {i:03} for wrapping coverage.\n"
            ));
        }
        report.push_str("\n### Unfinished work\nREMAINING_GAP_SENTINEL_999\n");
        let sub_entries: Vec<ChatEntry> = (0..40)
            .map(|i| ChatEntry::system_message(format!("tool activity {i}")))
            .collect();
        insert_long_agent_task(
            &mut state,
            "agent-long-report",
            AgentTaskStatus::Failed,
            &report,
            sub_entries,
        );

        // 先渲染主会话并向上滚动（用户阅读历史时的常见状态：auto_follow=false）。
        for _ in 0..2 {
            draw_frame(&mut state, 80, 30);
        }
        state.auto_follow = false;
        crate::ui::state::scroll_chat(&mut state, -50);
        for _ in 0..2 {
            draw_frame(&mut state, 80, 30);
        }
        let main_scroll_before_open = state.scroll;
        let main_auto_before_open = state.auto_follow;
        assert!(main_scroll_before_open > 0);
        assert!(!main_auto_before_open);

        // 点击失败卡片 → 打开详情。
        assert!(state.open_agent_view_from_entry(card_idx));
        let rows_open = buffer_lines(&mut state, 80, 30);
        let first_frame_text = rows_open.join("\n");
        assert!(
            first_frame_text.contains("HEADER_SENTINEL_001"),
            "card must open at the start of the handoff report"
        );
        assert!(
            !state.auto_follow,
            "report start must not immediately jump to its tail"
        );

        // 测试键盘 PageDown 多次后能否看到末尾的 REMAINING_GAP_SENTINEL_999
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        for _ in 0..50 {
            crate::ui::events::input::handle_key_event(
                &mut state,
                KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
                &tx,
                None,
            )
            .await
            .unwrap();
            draw_frame(&mut state, 80, 30);
        }
        let end_text = buffer_lines(&mut state, 80, 30).join("\n");
        assert!(end_text.contains("REMAINING_GAP_SENTINEL_999"));

        // 退出详情再重开：位置是否可预期
        crate::ui::events::input::handle_key_event(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &tx,
            None,
        )
        .await
        .unwrap();
        assert_eq!(state.scroll, main_scroll_before_open);
        assert_eq!(state.auto_follow, main_auto_before_open);
        buffer_lines(&mut state, 80, 30);
        assert_eq!(state.scroll, main_scroll_before_open);
        assert!(state.open_agent_view_from_entry(card_idx));
        assert!(buffer_lines(&mut state, 80, 30)
            .join("\n")
            .contains("HEADER_SENTINEL_001"));
    }
    #[tokio::test]
    async fn detail_click_and_drag_use_detail_rows_not_hidden_main_heights() {
        let mut state = ChatState::test_fixture();
        // 主会话：一张另一子代理的卡片在 index 0 附近，方便观察点击详情是否误点中主会话条目
        state.chat_history.clear();
        state
            .chat_history
            .push(ChatEntry::agent_task("agent-other-main", "Explore"));
        state
            .chat_history
            .push(ChatEntry::assistant("main tail message".to_string()));
        insert_long_agent_task(
            &mut state,
            "agent-other-main",
            AgentTaskStatus::Running,
            "other main agent summary",
            vec![],
        );

        let summary = "TOP_HEADER_SENTINEL_LINE\n\nbody line A about retry_once at src/a.rs:10\nbody line B about retry_backoff at src/b.rs:20\nbottom info";
        insert_long_agent_task(
            &mut state,
            "agent-in-detail",
            AgentTaskStatus::Completed,
            summary,
            vec![ChatEntry::system_message("child sub entry 1")],
        );
        state
            .chat_history
            .push(ChatEntry::agent_task("agent-in-detail", "Explore"));
        state.open_agent_view_from_entry(state.chat_history.len() - 1);

        // 画一帧让布局稳定（详情视图 draw_ui 写 total_rendered_lines，但不写 last_item_heights）
        draw_frame(&mut state, 80, 30);

        // 详情屏幕第 0 行是表头，中间行是转录；点击屏幕 (5, 4) 位置。
        // 预期：在详情里点任意普通文本行不应触发主会话的卡片跳转，也不应改变 viewing_agent_task_id。
        mouse_click(&mut state, 5, 4);
        // 模拟真实场景：先渲染主会话填充 last_item_heights，再打开详情（此时 last_item_heights 仍是主会话的）。
        state.exit_teammate_view();
        draw_frame(&mut state, 80, 30);
        let main_heights = state.last_item_heights.clone();
        state.open_agent_view_from_entry(2); // card for agent-in-detail is index 2
        draw_frame(&mut state, 80, 30);
        // 详情共 12 行，屏幕 y=4 对应详情第 4 行；主会话 heights=[h0,h1,h2]，若 sum(h0,h1) <= 4 就会命中主会话条目 1 或 0。
        mouse_click(&mut state, 5, 4);
        assert_eq!(state.last_item_heights, main_heights);
        assert_eq!(
            state.viewing_agent_task_id.as_deref(),
            Some("agent-in-detail"),
            "detail click must never open a hidden main card"
        );

        // 拖选报告第 7~9 屏幕行，复制必须与同一帧的可见正文一致。
        draw_frame(&mut state, 80, 30);
        let screen_rows = buffer_lines(&mut state, 80, 30);
        crate::ui::events::mouse::handle_mouse_event(
            &mut state,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: 7,
                modifiers: KeyModifiers::NONE,
            },
        );
        crate::ui::events::mouse::handle_mouse_event(
            &mut state,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 40,
                row: 9,
                modifiers: KeyModifiers::NONE,
            },
        );
        crate::ui::events::mouse::handle_mouse_event(
            &mut state,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 40,
                row: 9,
                modifiers: KeyModifiers::NONE,
            },
        );
        let sel = state.get_selected_text();
        let expected = [
            screen_rows[7].clone(),
            screen_rows[8].clone(),
            screen_rows[9].chars().take(41).collect::<String>(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
        assert_eq!(
            sel.as_deref(),
            Some(expected.as_str()),
            "copied detail text must match visible document rows"
        );
    }
}

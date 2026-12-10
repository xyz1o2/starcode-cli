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
fn startup_animation_is_live_and_leaves_no_residue_or_layout_changes() {
    let mut state = ChatState::test_fixture();
    let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    let idle = terminal.backend().buffer().clone();
    let chat_area = state.last_chat_area;
    let input_area = state.last_input_area;
    let total = state.total_rendered_lines;

    state.startup_animation_tick = Some(0);
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    let first = terminal.backend().buffer().clone();
    assert_ne!(first, idle, "启动装饰必须接入真实页面绘制路径");
    state.startup_animation_tick = Some(1);
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    assert_ne!(terminal.backend().buffer(), &first);
    assert_eq!(state.last_chat_area, chat_area);
    assert_eq!(state.last_input_area, input_area);
    assert_eq!(state.total_rendered_lines, total);
    for y in input_area.unwrap().y..30 {
        assert_eq!(row_text(terminal.backend().buffer(), y), row_text(&idle, y));
    }

    state.startup_animation_tick = None;
    terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
    assert_eq!(terminal.backend().buffer(), &idle);
}

#[test]
fn startup_animation_does_not_cover_typed_input_or_small_viewports() {
    for (width, height, input) in [(24, 10, ""), (80, 16, ""), (80, 30, "hello")] {
        let mut state = ChatState::test_fixture();
        state.set_input_text(input);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
        let idle = terminal.backend().buffer().clone();
        state.startup_animation_tick = Some(0);
        terminal.draw(|f| draw_ui(f, &mut state)).unwrap();
        assert_eq!(
            terminal.backend().buffer(),
            &idle,
            "{width}x{height}: {input}"
        );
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

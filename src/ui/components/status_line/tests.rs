//! 状态栏与 spinner 的测试。

#[test]
fn compaction_animation_is_ascii_stable_and_fits_narrow_widths() {
    let mut state = crate::ui::state::ChatState::test_fixture();
    state.is_processing = true;
    state.compaction_started_at = Some(std::time::Instant::now());
    state.current_status_line = Some("Waiting for provider response".into());
    let label = crate::core::i18n::t1("ui.compaction.working");
    let frames: Vec<_> = (0..24)
        .map(crate::ui::components::common::spinner::get_compaction_frame)
        .collect();
    assert!(frames
        .iter()
        .all(|frame| frame.is_ascii() && frame.len() == 11));
    assert_eq!(frames[0], frames[2]);
    assert_ne!(frames[2], frames[3]);
    for tick in [0, 3, 12, 23, u64::MAX] {
        state.animation_tick = tick;
        for width in [0, 1, 2, 3, 8, 16, 24, 44, 80, 120] {
            let lines = processing_spinner_line(&state, width);
            assert_eq!(lines.len(), 2);
            assert!(lines.iter().all(|line| line.width() <= usize::from(width)));
            let text = crate::ui::utils::text::line_plain_text(&lines[1]);
            if width >= 24 {
                assert!(text.contains(&label), "{width}: {text}");
            }
            if width >= 44 {
                assert!(text
                    .contains(crate::ui::components::common::spinner::get_compaction_frame(tick)));
            }
            assert!(!text.contains("Waiting for provider"));
        }
    }
    state.is_awaiting_confirmation = true;
    assert!(
        !crate::ui::utils::text::line_plain_text(&processing_spinner_line(&state, 80)[1])
            .contains(&label)
    );
    state.is_awaiting_confirmation = false;
    state.cancelling_since = Some(std::time::Instant::now());
    assert!(
        !crate::ui::utils::text::line_plain_text(&processing_spinner_line(&state, 80)[1])
            .contains(&label)
    );
    state.is_processing = false;
    assert!(processing_spinner_line(&state, 80).is_empty());
}

#[test]
fn retry_progress_stays_visible_at_narrow_width_without_extra_rows() {
    let mut state = crate::ui::state::ChatState::test_fixture();
    state.is_processing = true;
    state.active_retry_status = Some("Retry 1/3 in 12s — Network Error".into());
    state.current_status_line = Some("Waiting for provider response".into());
    for width in [0, 1, 2, 3, 12, 24, 44, 96] {
        let lines = processing_spinner_line(&state, width);
        assert_eq!(lines.len(), 2);
        let text: String = lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        if width >= 24 {
            assert!(text.contains("1/3"), "{width}: {text}");
        }
        if width >= 12 {
            // 上行正文与下行动词共享同一列，不与 spinner 字形或输入框左边缘对齐。
            let verb_column = lines[1].spans[0].width();
            assert_eq!(text.chars().take_while(|c| *c == ' ').count(), verb_column);
            assert!(text.trim_start().starts_with("Retry"));
        }
        assert!(lines[0].width() <= width as usize);
        assert_eq!(
            lines[0].spans[0].style.fg,
            Some(state.theme_manager.current().warning)
        );
    }
    state.is_awaiting_confirmation = true;
    assert_eq!(processing_spinner_line(&state, 44)[0].width(), 0);
    state.is_awaiting_confirmation = false;
    state.cancelling_since = Some(std::time::Instant::now());
    assert_eq!(processing_spinner_line(&state, 44)[0].width(), 0);
    state.is_processing = false;
    assert!(processing_spinner_line(&state, 44).is_empty());
}

use super::spinner::{
    text_color, SHIMMER_BAND_HALF_WIDTH, SHIMMER_GAP_COLUMNS, SHIMMER_TICKS_PER_COLUMN,
    SPINNER_VERBS,
};
use super::*;
use crate::ui::themes::ThemeManager;

#[test]
fn subagent_view_suppresses_all_main_progress_states() {
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    state.current_status_line = Some("local request prep".into());
    state.turn_tokens = 8700;
    state.active_retry_status = Some("Retry 1/3".into());
    assert!(!processing_spinner_line(&state, 120).is_empty());
    state.viewing_agent_task_id = Some("child".into());
    for awaiting in [false, true] {
        state.is_awaiting_confirmation = awaiting;
        assert!(processing_spinner_line(&state, 120).is_empty());
    }
    state.is_awaiting_confirmation = false;
    state.viewing_agent_task_id = None;
    assert!(!processing_spinner_line(&state, 120).is_empty());
    assert!(state.is_processing);
    assert_eq!(state.turn_tokens, 8700);
}

#[test]
fn subagent_status_keeps_configuration_but_not_main_session_telemetry() {
    let mut state = ChatState::test_fixture();
    state.current_model = "configured-model".into();
    state.network_offline = true;
    state.fast_mode = true;
    state.is_processing = true;
    state.processing_started_at = Some(std::time::Instant::now());
    state.total_cost = 12.34;
    state.token_usage = Some(crate::types::StarUsage {
        prompt_tokens: 4321,
        total_tokens: 4321,
        cache_read_tokens: 1234,
        cache_telemetry_reported: true,
        ..Default::default()
    });
    state.task_panel.task_manager = crate::core::tasks::manager::TaskManager::new();
    state
        .task_panel
        .task_manager
        .add_task(crate::core::tasks::models::TaskNode::new(
            "main todo".into(),
        ))
        .unwrap();
    state.task_panel.is_visible = false;
    let summary = state.task_panel.get_summary().unwrap();
    let text = |state: &ChatState| {
        build_status_lines(state, 200)
            .iter()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<String>()
    };
    let main = text(&state);
    assert!(
        main.contains("4.3k") && main.contains("$12.34") && main.contains("Cache last response")
    );
    assert!(main.contains(&summary));
    state.viewing_agent_task_id = Some("child".into());
    let child = text(&state);
    for label in ["configured-model", "OFFLINE", "fast", "default"] {
        assert!(child.contains(label), "{child}");
    }
    for label in ["4.3k", "$12.34", "Cache last response", "0s", &summary] {
        assert!(!child.contains(label), "{child}");
    }
    state.pending_model_confirmation = true;
    assert_eq!(build_status_lines(&state, 200).len(), 2);
    state.pending_model_confirmation = false;
    state.viewing_agent_task_id = None;
    let restored = text(&state);
    assert!(restored.contains("$12.34") && restored.contains(&summary));
}

/// 父模块的历史公开入口与子模块必须指向同一个实现，避免再次出现两份动词表。
#[test]
fn public_random_verb_paths_share_one_implementation() {
    assert!(std::ptr::fn_addr_eq(
        random_spinner_verb as fn() -> &'static str,
        spinner::random_spinner_verb as fn() -> &'static str,
    ));
    assert!(SPINNER_VERBS.contains(&random_spinner_verb()));
}

/// 直接覆盖真实行构建入口，锁定字形顺序、呼吸颜色与文字流光的接线。
#[test]
fn processing_row_uses_spinner_animation_without_changing_its_frames() {
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    state.current_status_line = Some("Working".into());
    let theme = state.theme_manager.current();
    let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let cycle_ticks =
        ("Working".width() + SHIMMER_GAP_COLUMNS as usize) as u64 * SHIMMER_TICKS_PER_COLUMN;

    for tick in 0..cycle_ticks {
        state.animation_tick = tick;
        let lines = processing_spinner_line(&state, 120);
        assert_eq!(lines.len(), 2);
        let spans = &lines[1].spans;
        assert_eq!(
            spans[0].content,
            format!(" {} ", frames[(tick / 3) as usize % 10])
        );
        assert_eq!(
            spans[0].style.fg,
            Some(spinner::spinner_color(theme.primary, 0.0, 0.0, tick)),
        );
        let segments = spinner::shimmer_segments("Working", tick);
        for (span, (text, highlighted)) in spans[1..].iter().zip(&segments) {
            assert_eq!(span.content, *text);
            assert_eq!(
                span.style.fg,
                Some(if *highlighted {
                    theme.primary_shimmer
                } else {
                    theme.primary
                }),
            );
        }
        assert_eq!(spans[segments.len() + 1].content, "…");
    }
}

/// 字形保持三帧再推进，且整圈始终单列，不推挤后面的标题。
#[test]
fn spinner_frames_hold_their_cadence_and_column_width() {
    use crate::ui::components::common::spinner::get_spinner_frame;

    let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    for tick in 0..90 {
        let frame = get_spinner_frame(tick);
        assert_eq!(frame, frames[(tick / 3) as usize % frames.len()]);
        assert_eq!(frame.width(), 1);
    }
    assert!(frames.contains(&get_spinner_frame(u64::MAX)));
}

/// 呼吸应逐帧平滑、跨周期连续；颜色不是 RGB 时保持主题语义色。
#[test]
fn spinner_breathing_is_smooth_and_periodic() {
    let base = Color::Rgb(200, 200, 200);
    let channel = |tick| match spinner::pulse_color(base, tick, 3) {
        Color::Rgb(r, _, _) => r,
        color => panic!("unexpected color: {color:?}"),
    };
    assert_eq!(channel(0), 140);
    assert_eq!(channel(36), 200);
    assert_eq!(channel(72), channel(0));
    for tick in 0..72 {
        assert!(channel(tick).abs_diff(channel(tick + 1)) <= 3);
    }
    assert_eq!(spinner::pulse_color(Color::Cyan, 12, 3), Color::Cyan);
    assert_eq!(
        spinner::pulse_color(base, 0, 0),
        spinner::pulse_color(base, 24, 0)
    );
}

/// 逐列缩小到零宽也不能溢出；普通状态、确认状态及宽字符共用同一预算。
#[test]
fn spinner_title_and_metadata_fit_every_terminal_width() {
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    state.current_tool_name = Some("Bash".into());
    state.turn_tokens = 8700;
    for awaiting in [false, true] {
        state.is_awaiting_confirmation = awaiting;
        for status in [
            None,
            Some("Running preflight checks"),
            Some("Waiting for a very long provider response"),
            Some("正在检查工具执行状态"),
            Some("Checking 👩‍💻 deployment"),
        ] {
            state.current_status_line = status.map(str::to_string);
            for width in 0..=120 {
                let lines = processing_spinner_line(&state, width);
                assert_eq!(lines.len(), 2);
                for line in &lines {
                    assert!(line.width() <= width as usize, "{width}: {line:?}");
                }
            }
        }
    }
}

/// 刚好容纳时钟时也要显示，不额外收费首组分隔符或一列括号。
#[test]
fn spinner_metadata_uses_exact_remaining_columns() {
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    state.current_status_line = Some("Working".into());
    let lines = processing_spinner_line(&state, 16);
    let text = crate::ui::utils::text::line_plain_text(&lines[1]);
    assert_eq!(text, " ⠋ Working… (0s)");
    assert_eq!(lines[1].width(), 16);

    let groups = vec![(Color::Gray, "0s".into()), (Color::Gray, "Bash".into())];
    assert_eq!(fit_meta_groups(&groups, 2).len(), 1);
    assert_eq!(fit_meta_groups(&groups, 9).len(), 3);
}

/// 确认等待优先保留完整短标题，而不是半句 Waiting for 或随机动词。
#[test]
fn narrow_spinner_keeps_a_complete_action_label() {
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    state.is_awaiting_confirmation = true;
    let lines = processing_spinner_line(&state, 24);
    let text = crate::ui::utils::text::line_plain_text(&lines[1]);
    assert_eq!(text, " ! Approval needed");
    let lines = processing_spinner_line(&state, 12);
    assert_eq!(
        crate::ui::utils::text::line_plain_text(&lines[1]),
        " ! Approve?"
    );
}

/// 等待态不随动画时钟改变像素，不再让用户误以为系统仍在自动推进。
#[test]
fn approval_wait_is_static_and_has_contextual_actions() {
    let mut state = ChatState::test_fixture();
    state.is_awaiting_confirmation = true;
    state.current_tool_name = Some("Bash".into());
    state.active_retry_status = Some("Retry 1/3".into());
    state.turn_tokens = 8700;
    let baseline = processing_spinner_line(&state, 120);
    let text = crate::ui::utils::text::line_plain_text(&baseline[1]);
    assert!(text.contains("Waiting for your approval"), "{text}");
    assert!(
        text.contains("↑/↓ select · Enter confirm · Esc deny"),
        "{text}"
    );
    assert!(text.contains("elapsed this turn"), "{text}");
    assert!(!text.contains("interrupt") && !text.contains("tokens") && !text.contains("Bash"));
    assert_eq!(baseline[0].width(), 0);
    for tick in [1, 15, 60, 120] {
        state.animation_tick = tick;
        assert_eq!(processing_spinner_line(&state, 120), baseline);
    }
    state.confirmation_feedback_mode = true;
    let lines = processing_spinner_line(&state, 120);
    let text = crate::ui::utils::text::line_plain_text(&lines[1]);
    assert!(text.contains("Enter submit decision · Esc back"), "{text}");
    assert!(!text.contains("Esc deny"), "{text}");
}

/// 问答等待不能显示审批或中断提示；宽度不足时保留完整的行动标题。
#[test]
fn question_wait_has_answer_specific_labels_and_actions() {
    use crate::types::{ChatEntry, ConfirmationDetails, ConfirmationType, ToolConfirmation};
    let mut state = ChatState::test_fixture();
    state.is_awaiting_confirmation = true;
    let confirmation = ToolConfirmation {
        tool_name: "AskUserQuestion".into(),
        operation_type: ConfirmationType::AskUserQuestion,
        details: ConfirmationDetails::AskUserQuestion { questions: vec![] },
        is_dangerous: false,
        outcome: None,
        outcome_state: Default::default(),
        reason: None,
        presentation: Default::default(),
    };
    state
        .chat_history
        .push(ChatEntry::assistant("").with_confirmation(confirmation));
    state.pending_confirmation_entry_idx = Some(state.chat_history.len() - 1);
    let lines = processing_spinner_line(&state, 120);
    let text = crate::ui::utils::text::line_plain_text(&lines[1]);
    assert!(text.contains("Waiting for your answer"), "{text}");
    assert!(text.contains("Enter confirm answer · Esc cancel"), "{text}");
    assert!(!text.contains("approval") && !text.contains("deny") && !text.contains("interrupt"));
    let lines = processing_spinner_line(&state, 24);
    assert_eq!(
        crate::ui::utils::text::line_plain_text(&lines[1]),
        " ! Answer needed"
    );
    for width in 0..=120 {
        assert!(processing_spinner_line(&state, width)
            .iter()
            .all(|line| line.width() <= width as usize));
    }
}

/// 工具已在标题中出现时不再重复；相似工具名不应被误判为重复。
#[test]
fn tool_metadata_deduplicates_registered_and_mcp_display_names() {
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    for (tool, title, expected) in [
        ("Bash", "Running Bash", "Bash"),
        ("Bash", "Running Bash (2s) · building", "Bash"),
        (
            "mcp__exa__web_search",
            "Running exa:web_search",
            "exa:web_search",
        ),
    ] {
        state.current_tool_name = Some(tool.into());
        state.current_status_line = Some(title.into());
        let lines = processing_spinner_line(&state, 160);
        let text = crate::ui::utils::text::line_plain_text(&lines[1]);
        assert_eq!(text.matches(expected).count(), 1, "{text}");
    }
    state.current_tool_name = Some("Read".into());
    state.current_status_line = Some("Running ReadFile".into());
    let lines = processing_spinner_line(&state, 160);
    assert!(crate::ui::utils::text::line_plain_text(&lines[1]).contains(" · Read"));
    for id in ["one", "two", "three"] {
        state
            .tool_started_at
            .insert(id.into(), std::time::Instant::now());
    }
    let lines = processing_spinner_line(&state, 160);
    assert!(crate::ui::utils::text::line_plain_text(&lines[1]).contains("3 tools running"));
}

#[test]
fn turn_elapsed_is_labeled_when_space_allows() {
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    let lines = processing_spinner_line(&state, 120);
    let text = crate::ui::utils::text::line_plain_text(&lines[1]);
    assert!(text.contains("0s elapsed this turn"), "{text}");
    let lines = processing_spinner_line(&state, 26);
    assert!(crate::ui::utils::text::line_plain_text(&lines[1]).contains("0s this turn"));
}

/// 把分段还原成"高亮起止列"，方便断言光带位置。
fn shimmer_columns(text: &str, tick: u64) -> Option<(usize, usize)> {
    let mut col = 0usize;
    let mut found: Option<(usize, usize)> = None;
    for (seg, is_shimmer) in shimmer_segments(text, tick) {
        let w = seg.width();
        if is_shimmer {
            found = Some((col, col + w));
        }
        col += w;
    }
    found
}

/// 模型切换的 y/n 确认框必须**一直看得见**。
///
/// 它原先只写进 `current_status_line`，而那一行只在回合进行中渲染 ——
/// 空闲时按回车选模型，面板关掉后屏幕上什么都不出现，用户看到的现象
/// 就是"切不动"。
#[test]
fn the_model_switch_confirmation_is_always_visible() {
    let mut state = crate::ui::state::ChatState::test_fixture();
    state.is_processing = false;
    state.pending_model_confirmation = true;
    state.pending_model_change = Some(crate::ui::state::store::PendingModelChange {
        model: "model-b".to_string(),
        provider_id: Some("local".to_string()),
    });

    let lines = build_status_lines(&state, 100);
    let text: String = lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect();

    assert!(
        text.contains("model-b") && text.contains("(y/n)"),
        "确认框必须看得见: {:?}",
        text
    );
}

/// 历史压缩事件不应在后续回合或恢复会话后留下常驻工作标记。
#[test]
fn historical_compaction_does_not_change_the_footer() {
    let mut state = crate::ui::state::ChatState::test_fixture();
    state.current_model = "test-model".into();
    for width in [44, 100, 180] {
        state.au2_compressed = false;
        let before = build_status_lines(&state, width);
        state.au2_compressed = true;
        let after = build_status_lines(&state, width);
        assert_eq!(before, after);
        let text: String = after
            .iter()
            .flat_map(|line| &line.spans)
            .map(|span| span.content.as_ref())
            .collect();
        assert!(text.contains("test-model"));
        assert!(!text.contains("[COMPACTED]"));
    }
}

#[test]
fn ctrl_c_exit_hint_is_visible_while_idle_and_during_cancel_grace() {
    let mut state = crate::ui::state::ChatState::test_fixture();
    state.is_processing = false;
    state.last_ctrl_c = Some(std::time::Instant::now());

    let text: String = build_status_lines(&state, 100)
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains(&crate::core::i18n::t1("ui.status.ctrl_c_exit")));

    state.is_streaming = true;
    state.cancelling_since = Some(std::time::Instant::now());
    let cancelling: String = build_status_lines(&state, 100)
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect();
    assert!(cancelling.contains(&crate::core::i18n::t1("ui.status.ctrl_c_exit")));
    state.is_streaming = false;
    state.cancelling_since = None;
    state.last_ctrl_c = Some(std::time::Instant::now() - std::time::Duration::from_secs(2));
    assert_eq!(build_status_lines(&state, 100).len(), 1);
}

/// 没有待确认的切换时，状态栏就是原来那一行。
#[test]
fn no_confirmation_adds_no_extra_line() {
    let mut state = crate::ui::state::ChatState::test_fixture();
    state.pending_model_confirmation = false;
    let lines = build_status_lines(&state, 100);
    assert_eq!(lines.len(), 1, "不该多出一行: {:?}", lines);
}

/// 状态栏要显示用户**选中的**模型，并标出它还没生效 ——
/// worker 回执之前 `current_model` 还是旧模型，照旧显示的话用户看到的
/// 就是"切了没反应"。
#[test]
fn a_pending_model_switch_is_shown_as_pending() {
    let mut state = crate::ui::state::ChatState::test_fixture();
    state.current_model = "model-a".to_string();
    state
        .pending_runtime_settings
        .push_back(crate::runtime::messages::RuntimeSettingsMutation {
            ui_revision: 1,
            persistence: crate::runtime::messages::RuntimeSettingsPersistencePolicy::SessionOnly,
            model: Some(crate::runtime::messages::RuntimeModelSelection {
                model: "model-b".to_string(),
                provider_id: Some("local".to_string()),
            }),
            context_window: None,
            thinking_effort: None,
        });

    let (model, pending) = status_model(&state);
    assert_eq!(model, "model-b", "要显示用户选中的那个");
    assert!(pending, "并且标出还没生效");

    let text = status_line_text(&state);
    assert!(
        text.contains("model-b") && text.contains('⏳'),
        "状态栏要显示待生效的模型: {}",
        text
    );
}

/// 没有待生效的切换时，状态栏显示实际在用的模型，不带标记。
#[test]
fn an_applied_model_switch_is_shown_without_a_pending_marker() {
    let mut state = crate::ui::state::ChatState::test_fixture();
    state.current_model = "model-b".to_string();

    let (model, pending) = status_model(&state);
    assert_eq!(model, "model-b");
    assert!(!pending, "已经生效就不该再标记");
}

#[test]
fn shimmer_segments_rejoin_into_the_original_text() {
    // 三段拼回去必须和原文一字不差，否则状态行会漏字或重字
    let text = "Percolating";
    for tick in 0..(text.width() as u64 + SHIMMER_GAP_COLUMNS as u64 + 4) * SHIMMER_TICKS_PER_COLUMN
    {
        let joined: String = shimmer_segments(text, tick)
            .into_iter()
            .map(|(s, _)| s)
            .collect();
        assert_eq!(joined, text, "tick {} 拼接结果不一致", tick);
    }
}

#[test]
fn shimmer_band_is_narrow_and_moves() {
    // 光带宽度对标 Claude Code 的 glimmerIndex ± 1（3 列），并且要真的在走。
    // 之前的实现是 10 字符宽、从左侧长出来，短动词上整条几乎永远点亮。
    let text = "Percolating";
    let max_band = (2 * SHIMMER_BAND_HALF_WIDTH + 1) as usize;
    let mut seen = std::collections::BTreeSet::new();
    for step in 0..(text.width() + SHIMMER_GAP_COLUMNS as usize) {
        let tick = step as u64 * SHIMMER_TICKS_PER_COLUMN;
        if let Some((start, end)) = shimmer_columns(text, tick) {
            assert!(
                end - start <= max_band,
                "step {} 光带宽度 {} 超过 {}",
                step,
                end - start,
                max_band
            );
            seen.insert(start);
        }
    }
    assert!(seen.len() > 3, "光带没有移动，只出现在 {:?}", seen);
}

#[test]
fn shimmer_leaves_the_text_dark_between_sweeps() {
    // 扫光之间要有间隔：至少有一帧整条都不高亮
    let text = "Working";
    let all_dark = (0..(text.width() + SHIMMER_GAP_COLUMNS as usize))
        .any(|step| shimmer_columns(text, step as u64 * SHIMMER_TICKS_PER_COLUMN).is_none());
    assert!(all_dark, "整个周期里都有高亮，缺少扫光间隔");
}

#[test]
fn shimmer_splits_wide_characters_by_column_not_by_char() {
    // CJK 一个字占 2 列，光带宽 3 列 → 最多同时覆盖 2 个字
    let text = "正在完善前端页面";
    for step in 0..(text.width() + SHIMMER_GAP_COLUMNS as usize) {
        if let Some((start, end)) = shimmer_columns(text, step as u64 * SHIMMER_TICKS_PER_COLUMN) {
            assert!(end - start <= 4, "step {} 高亮了 {} 列", step, end - start);
        }
    }
}

#[test]
fn shimmer_handles_empty_text() {
    assert!(shimmer_segments("", 0).is_empty());
}

/// 用户任务内容保留原语言，也不因描述较长而退回无信息量的兜底词。
#[test]
fn task_descriptions_preserve_their_language_and_real_action() {
    use crate::core::tasks::models::{TaskNode, TaskStatus};
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    for description in [
        "Running tests",
        "正在完善前端页面",
        "Fixing 前端页面",
        "Running the focused regression tests for the current changes",
    ] {
        let mut node = TaskNode::new("task".into());
        node.status = TaskStatus::InProgress;
        node.active_form = Some(description.into());
        let graph = &mut state.task_panel.task_manager.graph;
        graph.nodes.clear();
        graph.root_ids = vec![node.id.clone()];
        graph.nodes.insert(node.id.clone(), node);
        assert_eq!(in_progress_todo_verb(&state).as_deref(), Some(description));
        let lines = processing_spinner_line(&state, 120);
        assert!(crate::ui::utils::text::line_plain_text(&lines[1]).contains(description));
    }
}

#[test]
fn missing_phase_uses_a_neutral_localized_fallback() {
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    for id in [None, Some(1), Some(42)] {
        state.active_message_id = id;
        let lines = processing_spinner_line(&state, 120);
        assert!(crate::ui::utils::text::line_plain_text(&lines[1]).starts_with(" ⠋ Working…"));
    }
}

#[test]
fn cache_telemetry_shows_raw_counts_and_a_cross_provider_hit_rate() {
    // 分母为 0 时不显示百分比（无法计算），只显示原始计数。
    let read_only = crate::types::StarUsage {
        cache_read_tokens: 12_345,
        cache_telemetry_reported: true,
        ..Default::default()
    };
    assert_eq!(
        format_cache_telemetry(Some(&read_only)).as_deref(),
        Some("Cache last response: read 12.3k")
    );

    let write_only = crate::types::StarUsage {
        cache_creation_tokens: 100,
        cache_telemetry_reported: true,
        ..Default::default()
    };
    assert_eq!(
        format_cache_telemetry(Some(&write_only)).as_deref(),
        Some("Cache last response: write 100")
    );
    assert!(format_cache_telemetry(None).is_none());
    assert!(format_cache_telemetry(Some(&crate::types::StarUsage::default())).is_none());
}

/// OpenAI 语义：`prompt_tokens` 已含缓存命中，命中率就是 cached / prompt。
#[test]
fn cache_hit_rate_uses_input_side_denominator_for_openai_semantics() {
    let usage = crate::types::StarUsage {
        prompt_tokens: 10_000,
        completion_tokens: 100,
        total_tokens: 10_100,
        cache_read_tokens: 9_000,
        cache_creation_tokens: 0,
        cache_telemetry_reported: true,
    };
    let rate = crate::types::cache_hit_rate(&usage).expect("rate should be computed");
    assert!((rate - 90.0).abs() < 0.1, "got {rate}");
    assert_eq!(
        format_cache_telemetry(Some(&usage)).as_deref(),
        Some("Cache last response: read 9.0k · 90%")
    );
}

/// Anthropic 语义：`input_tokens` 不含缓存读，输入侧总量是
/// `total - completion`，绝不能拿 `prompt_tokens` 当分母（会算出 >100%）。
#[test]
fn cache_hit_rate_does_not_exceed_100_for_anthropic_semantics() {
    let usage = crate::types::StarUsage {
        prompt_tokens: 1_000,
        completion_tokens: 500,
        total_tokens: 10_500,
        cache_read_tokens: 9_000,
        cache_creation_tokens: 500,
        cache_telemetry_reported: true,
    };
    let rate = crate::types::cache_hit_rate(&usage).expect("rate should be computed");
    assert!(
        rate <= 100.0,
        "Anthropic 语义下命中率不得超过 100%，得到 {rate}"
    );
    assert!((rate - 90.0).abs() < 0.1, "got {rate}");
}

/// provider 没上报缓存遥测时不该编一个命中率出来。
#[test]
fn cache_hit_rate_is_none_without_reported_telemetry() {
    let usage = crate::types::StarUsage {
        prompt_tokens: 10_000,
        total_tokens: 10_100,
        completion_tokens: 100,
        cache_read_tokens: 9_000,
        cache_creation_tokens: 0,
        cache_telemetry_reported: false,
    };
    assert!(crate::types::cache_hit_rate(&usage).is_none());
}

#[test]
fn input_context_tokens_counts_anthropic_cache_read_and_creation() {
    // Anthropic：input_tokens 不含缓存读，total = input + read + creation + output。
    // 上下文占用必须三者相加，只取 prompt_tokens 会系统性低估。
    let anthropic = crate::types::StarUsage {
        prompt_tokens: 8_000,
        completion_tokens: 1_200,
        total_tokens: 8_000 + 40_000 + 500 + 1_200,
        cache_read_tokens: 40_000,
        cache_creation_tokens: 500,
        cache_telemetry_reported: true,
    };
    assert_eq!(input_context_tokens(&anthropic), 48_500);
}

#[test]
fn input_context_tokens_does_not_double_count_openai_cached_tokens() {
    // OpenAI/DeepSeek：prompt_tokens 已含缓存命中，cached_tokens 是其子集。
    // 仍然三项相加会把同一批 token 算两遍，必须走 total - completion。
    let openai = crate::types::StarUsage {
        prompt_tokens: 50_000,
        completion_tokens: 900,
        total_tokens: 50_900,
        cache_read_tokens: 45_000,
        cache_creation_tokens: 0,
        cache_telemetry_reported: true,
    };
    assert_eq!(input_context_tokens(&openai), 50_000);
}

#[test]
fn input_context_tokens_falls_back_when_total_omits_input() {
    // 只零散上报的 provider：total 与 completion 相等时回退 prompt_tokens，
    // 全空时兜底 total_tokens，绝不让状态栏凭空归零。
    let partial = crate::types::StarUsage {
        prompt_tokens: 7_000,
        completion_tokens: 7_000,
        total_tokens: 7_000,
        ..Default::default()
    };
    assert_eq!(input_context_tokens(&partial), 7_000);

    let total_only = crate::types::StarUsage {
        total_tokens: 333,
        ..Default::default()
    };
    assert_eq!(input_context_tokens(&total_only), 333);
}

/// 回归：变暖通道必须真的有地方可走。
///
/// `spinner_color` 的基色此前取 `theme.warning`，而 13 套主题里 warning 全是
/// `Yellow` 或琥珀，变暖目标色又恰好是琥珀 `Rgb(222,160,40)` —— 起点即终点，
/// "静默 10 秒变暖"在任何真实主题下都不会产生任何可见变化。
///
/// 上一条 `a_slow_turn_warms_to_amber_and_never_to_red` 之所以是绿的，是因为它
/// 喂进去的 base 是 `Rgb(10,10,10)`，绕开了这个 bug。这里直接拿真实主题值当
/// 基色断言"确实变了"，免得它再回来一次。
#[test]
fn warmup_actually_moves_the_spinner_in_a_real_theme() {
    let manager = ThemeManager::new();
    let theme = manager.current();
    let _scope = ThemeManager::enter_theme(theme);

    // 冷态与暖态必须可区分。暖态取 40 秒静默（满格）。
    let cold = spinner_color(theme.primary, 0.0, 0.0, 0);
    let warm = spinner_color(theme.primary, 1.0, 0.0, 0);
    assert_ne!(
        cold, warm,
        "spinner 必须真的从基色走到琥珀；两者相同说明变暖通道断了"
    );
    assert_eq!(warm, theme.warning);
}

/// 回归：`current_status_line` 里的**通知**不该出现在活动 spinner 行上。
///
/// 该字段上混着两类东西："现在成立"的状态，和"刚刚发生过的通知"
/// （`Copied` / `Theme: X` / **Verbose output: ON**）。两类都往这一行里塞，
/// 于是 Ctrl+O 的提示会占住一个 `·` 分隔位、与回合计时并排显示成
/// `18s · Verbose output: OFF` —— 一条过期通知伪装成了"现在正在发生的事"，
/// 而且和左侧的耗时读起来像同一句话的两个宾语。
///
/// 通知侧已迁到 `push_toast`（见 `input.rs` 的 `ToggleTranscript`）；这里守的是
/// 渲染侧那道拦网，好让尚未迁移的写入点（`Copied`、`Theme:`、
/// `Press Esc again to …`）同样不漏。真状态必须照常显示。
#[test]
fn notifications_never_leak_into_the_live_line() {
    let mut state = ChatState::new();
    state.is_processing = true;
    state.processing_started_at =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(18));

    // 对照：真状态要显示。
    state.current_status_line = Some("Status: running preflight checks".to_string());
    let live: String = processing_spinner_line(&state, 120)[1]
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(live.contains("running preflight checks"), "{live:?}");

    // 通知类文案：一条都不许漏进来。
    for notification in [
        "Verbose output: OFF",
        "Copied",
        "Theme: Dracula",
        "Press Esc again to clear input",
        "Press Ctrl+C again to exit",
        "Switching to model gpt-4o…",
    ] {
        state.current_status_line = Some(notification.to_string());
        let line: String = processing_spinner_line(&state, 120)[1]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(
            !line.contains(notification),
            "通知 {notification:?} 又漏回活动行了：{line:?}"
        );
    }
}

/// 回归：元数据装不下时**整组**丢弃，不切出半个单词。
///
/// 此前是逐段 `width - 24` 截断，窄屏必然切出 `Verbose outp…` 这种残词。
/// 分组之后退场的是"有工具名"/"有实时状态"这种语义。
#[test]
fn narrow_terminals_drop_whole_meta_groups_never_half_a_word() {
    let mut state = ChatState::new();
    state.is_processing = true;
    state.processing_started_at =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(64));
    state.current_tool_name = Some("Bash".to_string());
    state.current_status_line = Some("Status: running preflight checks".to_string());

    // 宽屏：两段都在。
    let wide = processing_spinner_line(&state, 120);
    let wide_text: String = wide[1].spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(wide_text.contains("Bash"), "{wide_text:?}");
    assert!(wide_text.contains("preflight"), "{wide_text:?}");

    // 逐级收窄：任何一段都不许出现被切断的残词，且任何宽度下都不许溢出。
    let status = "running preflight checks";
    for width in 40..120u16 {
        let line = processing_spinner_line(&state, width);
        let text: String = line[1].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            text.width() <= width as usize,
            "{width} 列下渲染了 {} 列，会溢出：{text:?}",
            text.width()
        );
        // 阶段位于主标题，出现时必须完整，且不在元数据里重复。
        let present = text.contains(status);
        if present {
            assert!(text.starts_with(&format!(" ⠋ {status}…")), "{text:?}");
            assert_eq!(text.matches(status).count(), 1, "{text:?}");
        } else {
            assert!(!text.contains("preflight"), "{text:?}");
        }
        assert!(
            !text.contains("..."),
            "{width} 列下不该出现旧的逐段截断标记：{text:?}"
        );
        // 动词和时钟在任何宽度下都必须还在
        assert!(
            text.contains("Combobulating") || text.contains('…'),
            "{width} 列下动词不该消失：{text:?}"
        );
        assert!(text.contains("1m 4s"), "{width} 列下时钟不该消失：{text:?}");
    }
}

#[test]
fn active_tool_timestamp_does_not_depend_on_display_label() {
    let mut state = ChatState::new();
    let older = std::time::Instant::now() - std::time::Duration::from_secs(20);
    let newer = std::time::Instant::now() - std::time::Duration::from_secs(5);
    state.tool_started_at.insert("older".to_string(), older);
    state.tool_started_at.insert("newer".to_string(), newer);

    assert!(state.current_tool_name.is_none());
    assert_eq!(latest_active_tool_started_at(&state), Some(newer));
}

#[test]
fn interrupt_hint_requires_a_wide_active_request() {
    let mut state = ChatState::new();
    assert!(processing_spinner_line(&state, 120).is_empty());

    state.is_processing = true;
    let wide: String = processing_spinner_line(&state, INTERRUPT_HINT_MIN_WIDTH)[1]
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(wide.contains("esc to interrupt"));

    // 窄终端只丢提示，动词和耗时必须还在。
    let narrow: String = processing_spinner_line(&state, INTERRUPT_HINT_MIN_WIDTH - 1)[1]
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(!narrow.contains("esc to interrupt"));
    assert!(
        narrow.contains('…'),
        "窄终端不该把动词和耗时一起丢掉：{narrow:?}"
    );
}

/// 回归：状态栏那个秒数在回合进行中必须是**本回合**耗时。
///
/// 它此前固定显示会话年龄（`session_started_at`），也就是"这个进程开了多久"。
/// 那是一个跟"现在有没有在干活"毫无关系的数，却是界面上唯一一直在动的东西：
/// 用户自然把它读成回合计时器 —— 于是"任务还在运行中"和"什么都没有发生"这两
/// 种真实状态，在界面上长得一模一样。
#[test]
fn elapsed_counter_tracks_the_turn_while_processing() {
    let mut state = ChatState::new();
    // 会话已经开了很久，但这一回合刚开始。
    //
    // 回拨的量不能超过系统单调时钟的起点 —— Windows 上 `Instant` 减 duration
    // 会直接 panic（"overflow when subtracting duration from instant"），
    // 而 `Instant::now()` 距开机只有几十秒。所以这里用"开机以来的时长"当
    // 会话年龄：足够老（与 7 秒的回合形成对比），又不会溢出。
    //
    // 机器刚开机时这个减法依然可能溢出，所以退回到"不早于起点"。
    let uptime = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(3600))
        .unwrap_or(std::time::Instant::now());
    state.session_started_at = uptime;
    state.processing_started_at =
        std::time::Instant::now().checked_sub(std::time::Duration::from_secs(7));

    assert_eq!(turn_elapsed_secs(&state), None, "空闲时没有回合计时");

    state.is_processing = true;
    assert_eq!(
        turn_elapsed_secs(&state),
        Some(7),
        "回合进行中必须报本回合耗时，而不是一小时前的会话年龄"
    );

    // 回合结束：回合计时让位给会话年龄，不能把 7s 继续挂在那里。
    state.is_processing = false;
    assert_eq!(turn_elapsed_secs(&state), None);
}

/// 回归：整行只允许存在**一个**中断提示，且措辞统一为 `esc to interrupt`。
///
/// 修复前同一行上并存三套说法——`Esc to interrupt` 和两处
/// `press Ctrl+C to cancel`——它们互斥显示，切换条件是"思考是否超过 20 秒"
/// 和"工具是否 stall"，与功能无关。两个键其实都发 `AgentRequest::Abort`，
/// 所以用户实际只需要知道一个。
#[test]
fn spinner_line_carries_one_interrupt_hint_in_one_wording() {
    for (label, tool, thinking) in [
        ("idle", None, false),
        ("thinking", None, true),
        ("running tool", Some("Bash"), false),
        ("stalled tool", Some("Bash"), true),
    ] {
        let mut state = ChatState::new();
        state.is_processing = true;
        state.current_tool_name = tool.map(|t| t.to_string());
        if thinking {
            state.thinking_started_at =
                Some(std::time::Instant::now() - std::time::Duration::from_secs(300));
        }
        if let Some(name) = tool {
            state.tool_started_at.insert(
                name.to_string(),
                std::time::Instant::now() - std::time::Duration::from_secs(90),
            );
        }

        let text: String = processing_spinner_line(&state, 120)[1]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();

        assert_eq!(
            text.matches("esc to interrupt").count(),
            1,
            "{label}: 中断提示必须恰好出现一次，实际 {text:?}"
        );
        assert!(
            !text.contains("Ctrl+C"),
            "{label}: 不该再出现 Ctrl+C 提示，实际 {text:?}"
        );
        assert!(
            !text.contains("Esc to interrupt"),
            "{label}: 大写 Esc 的旧措辞应已废弃，实际 {text:?}"
        );
    }
}

/// 回归：长时间静默是"还在算"，不是"卡住了"。
///
/// 此前 stall 判定 3 秒起跳、5 秒插值到满红，并附带一句
/// `press Ctrl+C to cancel`。思考段落之间静默几十秒是常态，首 token 等一分钟
/// 更常见，于是整轮几乎全程红字 —— 红色成了默认状态，也就不再携带信息，
/// 用户既分不清"在跑"和"卡死"，真卡死时也不会当回事。
///
/// 对标 Claude Code v2.1.138 changelog："the spinner now warms to amber after
/// 10 seconds to signal Claude is still working"。关键是**琥珀**，且只染
/// spinner 字形，不染文字。
#[test]
fn a_slow_turn_warms_to_amber_and_never_to_red() {
    let base = Color::Rgb(10, 10, 10);
    let theme = crate::ui::themes::Theme::monokai();
    let _scope = ThemeManager::enter_theme(&theme);
    let warm = theme.warning;
    let stalled = theme.error;

    // 未到阈值：保持主题色。
    assert_eq!(
        warmup_intensity(
            Some(std::time::Instant::now() - std::time::Duration::from_secs(5)),
            0,
        ),
        0.0
    );

    // 稳态插值点上是纯琥珀色。
    let warming = warmup_intensity(
        Some(std::time::Instant::now() - std::time::Duration::from_secs(40)),
        0,
    );
    assert!(warming > 0.9, "40 秒静默应接近满格，实际 {warming}");
    assert_eq!(spinner_color(base, warming, 0.0, 0), warm);

    // 静默 5 分钟依然是琥珀，不是红：变暖强度会饱和，不会继续往红走。
    let long_wait = warmup_intensity(
        Some(std::time::Instant::now() - std::time::Duration::from_secs(300)),
        0,
    );
    assert!(long_wait > 0.9, "变暖强度应饱和：{long_wait}");
    assert_eq!(spinner_color(base, long_wait, 0.0, 0), warm);
    assert_ne!(spinner_color(base, long_wait, 0.0, 0), stalled);

    // 文字 span 完全不参与变暖，只在工具真报警时偏红。
    assert_eq!(text_color(base, 0.0), base);
    assert_eq!(text_color(base, 1.0), text_color(base, 1.0));
    let alarmed_text = text_color(base, 1.0);
    assert_ne!(alarmed_text, base, "工具报警时文字也应当偏红");
    assert_ne!(
        alarmed_text, stalled,
        "文字只跟着偏移 70%，不与 spinner 字形一样染满红 —— 整行全红会盖掉动词本身"
    );
}

/// 像素 helper 仍支持显式报警色；仅耗时的 live 接线不能使用该通道。
#[test]
fn explicit_alarm_color_remains_available_to_spinner_helper() {
    let base = Color::Rgb(10, 10, 10);
    let theme = crate::ui::themes::Theme::monokai();
    let _scope = ThemeManager::enter_theme(&theme);

    let running = tool_stall_intensity(
        Some(std::time::Instant::now() - std::time::Duration::from_secs(5)),
        0,
    );
    assert_eq!(running, 0.0, "工具刚起步不该报警");

    let overdue = tool_stall_intensity(
        Some(std::time::Instant::now() - std::time::Duration::from_secs(120)),
        0,
    );
    assert!(
        overdue > 0.9,
        "120 秒未结束的工具应满格报警，实际 {overdue}"
    );
    // 工具报警优先于变暖：正在跑一个四分钟的构建恰恰最该让人知道它在占资源。
    assert_eq!(spinner_color(base, 1.0, overdue, 0), theme.error);
}

/// 慢工具不等于执行失败：真实行构建只让字形变暖，不把文字、时钟和 token 染红。
#[test]
fn elapsed_tool_wait_does_not_color_processing_row_as_error() {
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    state.is_streaming = true;
    state.current_status_line = Some("Working".into());
    state.current_tool_name = Some("Bash".into());
    state.turn_tokens = 1200;
    state.tool_started_at.insert(
        "build".into(),
        std::time::Instant::now() - std::time::Duration::from_secs(300),
    );
    let theme = state.theme_manager.current();
    for tick in [0, 1, 15, 60, 120] {
        state.animation_tick = tick;
        let lines = processing_spinner_line(&state, 120);
        assert_eq!(
            lines[1].spans[0].style.fg,
            Some(spinner_color(
                theme.primary,
                tool_stall_intensity(latest_active_tool_started_at(&state), tick),
                0.0,
                tick,
            ))
        );
        for span in &lines[1].spans[1..] {
            let color = span.style.fg.unwrap();
            assert!(
                [
                    theme.primary,
                    theme.primary_shimmer,
                    theme.secondary,
                    theme.inactive,
                    theme.subtle,
                ]
                .contains(&color),
                "unexpected wait color: {color:?}"
            );
        }
    }
    state.is_awaiting_confirmation = true;
    let lines = processing_spinner_line(&state, 120);
    assert_eq!(lines[1].spans[0].style.fg, Some(theme.warning));
}

/// 回归：`current_status_line` 此前全仓 40+ 处写入、零处渲染。
///
/// 它是这一行天然的位置——用户盯着的就是这里。现在带信息量的状态（preflight、
/// checkpoint、取消、卡住）会显示出来，而与动词重复的 `Status: processing`
/// 一类直接吞掉，否则这行会变成两层废话。
#[test]
fn explicit_phase_replaces_random_verb_and_normalizes_ellipsis() {
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    state.current_status_line = Some("Analyzing task complexity...".into());
    state.processing_started_at =
        std::time::Instant::now().checked_sub(std::time::Duration::from_secs(3));
    let lines = processing_spinner_line(&state, 100);
    let text = crate::ui::utils::text::line_plain_text(&lines[1]);
    assert!(text.contains("Analyzing task complexity… (3s"), "{text}");
    assert_eq!(text.matches("Analyzing task complexity").count(), 1);
    assert_eq!(text.matches('…').count(), 1);
    assert!(!text.contains("..."));
    assert!(!text.contains("Working"));
    assert!(text.contains("esc to interrupt"));
    crate::ui::test_support::assert_lines_render!("spinner_explicit_phase", 100, 2, &lines);
}

#[test]
fn current_status_line_reaches_the_spinner_row() {
    let mut state = ChatState::new();
    state.current_status_line = Some("Status: running preflight checks".to_string());

    // 不处理时这一行整体缺席，状态不该被塞进别处。
    assert!(processing_spinner_line(&state, 120).is_empty());

    state.is_processing = true;
    let text: String = processing_spinner_line(&state, 120)[1]
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        text.contains("running preflight checks"),
        "状态必须真的显示出来，实际 {text:?}"
    );
    assert!(
        !text.contains("Status: "),
        "前缀在这个上下文里没有信息量，应当剥掉，实际 {text:?}"
    );

    // 与动词重复的泛化状态不显示。
    state.current_status_line = Some("Status: processing request".to_string());
    let text: String = processing_spinner_line(&state, 120)[1]
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        !text.to_lowercase().contains("processing"),
        "与动词重复的状态应当吞掉，实际 {text:?}"
    );
}

/// 回归：动词表换成 Claude Code 真实的那份之后，池子里不再有闲置/字面任务词。
///
/// 旧表 200 条里塞了 16 个 Napping/Snoozing/Loafing 类的闲置动词和 13 个
/// Reading/Compiling/Indexing 类的字面任务词（后者是在编造一个并不存在的具体
/// 动作），还有 14 条重复把 `hash % len` 的分布打歪。
#[test]
fn verb_table_matches_the_real_claude_code_list() {
    const REMOVED: &[&str] = &[
        "Napping",
        "Snoozing",
        "Dozing",
        "Dreaming",
        "Lazing",
        "Loafing",
        "Lounging",
        "Lolling",
        "Resting",
        "Reclining",
        "Sprawling",
        "Futzing",
        "Dawdling",
        "Pottering",
        "Twiddling",
        "Reading",
        "Writing",
        "Compiling",
        "Executing",
        "Searching",
        "Indexing",
        "Debugging",
        "Planning",
        "Reasoning",
        "Validating",
        "Optimizing",
        "Analyzing",
    ];
    for verb in REMOVED {
        assert!(!SPINNER_VERBS.contains(verb), "`{verb}` 不该出现在动词表里");
    }

    // `Thinking` 是唯一在任何时刻都不会说错的词，必须在。
    assert!(
        SPINNER_VERBS.contains(&"Thinking"),
        "Thinking 必须留在动词表里"
    );

    // 不允许重复项：重复会按出现次数加权，打歪 `hash % len` 的分布。
    let mut seen = std::collections::HashSet::new();
    for verb in SPINNER_VERBS {
        assert!(seen.insert(*verb), "`{verb}` 重复了");
    }

    assert_eq!(SPINNER_VERBS.len(), 187, "应与 Claude Code 真实表等长");
}

/// 回归：spinner 行 token 用量走**回合累计**口径，对标 CC `↓ 8.7k tokens`。
///
/// 旧实现显示最近一次响应的 prompt_tokens（上下文占用），且要等满 30 秒才出
/// —— 工具循环里用户看不到任何数字在动。现在逐响应 total_tokens 求和，
/// 一到就显示且随每轮工具调用上涨；`token_usage` 仍是上下文口径，互不污染。
#[test]
fn spinner_token_group_shows_turn_cumulative_down_tokens_immediately() {
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    state.turn_tokens = 8_700;

    let text: String = processing_spinner_line(&state, 120)[1]
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    let expected = crate::core::i18n::t1("ui.status.turn_tokens").replace("{count}", "8.7k");
    assert!(text.contains(&expected), "{text:?}");

    // 无可用累计（回合还没出第一条 provider 响应，或新回合刚归零）时不显示。
    state.turn_tokens = 0;
    let text: String = processing_spinner_line(&state, 120)[1]
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(!text.contains("tokens"), "{text:?}");
}

#[test]
fn pending_approval_overrides_the_processing_verb_until_answered() {
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    state.is_awaiting_confirmation = true;
    state.current_status_line = Some("Preparing request".into());
    let text: String = processing_spinner_line(&state, 120)[1]
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    let expected = crate::core::i18n::t1("ui.status.waiting_for_approval");
    assert!(text.contains(&expected), "{text}");
    state.clear_pending_confirmation();
    assert_eq!(status_suffix(&state).as_deref(), Some("Preparing request"));
}

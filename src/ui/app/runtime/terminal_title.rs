//! 终端标题动画：由 UI 事件循环节流驱动，不触发聊天重绘或创建后台写屏线程。

use std::time::{Duration, Instant};

use crate::types::AgentTaskStatus;
use crate::ui::components::status_line::{spinner::in_progress_todo_verb, status_suffix};
use crate::ui::state::ChatState;

const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const FRAME_INTERVAL: Duration = Duration::from_millis(250);
const APP_NAME: &str = "starcode-cli";
const MAX_LABEL_CHARS: usize = 60;

/// 只保留有界的单行摘要，避免用户输入向 OSC 标题中注入控制序列。
fn title_label(text: &str) -> String {
    let mut label = String::new();
    let mut chars = 0;
    let mut pending_space = false;
    for ch in text.chars().take(4096) {
        if ch.is_whitespace() {
            pending_space = !label.is_empty();
            continue;
        }
        if ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            continue;
        }
        let needed = 1 + usize::from(pending_space);
        if chars + needed > MAX_LABEL_CHARS {
            label.push('…');
            break;
        }
        if pending_space {
            label.push(' ');
            chars += 1;
            pending_space = false;
        }
        label.push(ch);
        chars += 1;
    }
    label
}

/// 有工作时返回简短动作摘要；None 表示空闲，不以原始用户输入充当任务名。
fn task_label(state: &ChatState) -> Option<String> {
    if state.is_processing || state.is_streaming || state.cancelling_since.is_some() {
        let label = in_progress_todo_verb(state)
            .or_else(|| status_suffix(state))
            .unwrap_or_else(|| crate::core::i18n::t1("ui.status.working"));
        return Some(title_label(&label));
    }

    // Background 的 is_resolved 只表示工具已返回，不代表任务已完成。
    let task = state
        .active_agent_tasks
        .values()
        .filter(|task| {
            task.finished_at.is_none()
                && matches!(
                    task.status,
                    AgentTaskStatus::Running
                        | AgentTaskStatus::Background
                        | AgentTaskStatus::Paused
                )
        })
        .min_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| a.task_id.cmp(&b.task_id))
        });
    if let Some(task) = task {
        for text in [Some(task.description.as_str()), task.name.as_deref()] {
            if let Some(label) = text.map(title_label).filter(|s| !s.is_empty()) {
                return Some(label);
            }
        }
        return Some(crate::core::i18n::t1("ui.status.working"));
    }
    None
}

/// 动画器只跟踪标题和时间；任务变化立即输出，帧变化最多每 250ms 一次。
pub(super) struct TerminalTitle {
    frame: usize,
    next_frame: Option<Instant>,
    last_title: String,
}

impl TerminalTitle {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            frame: 0,
            next_frame: Some(now + FRAME_INTERVAL),
            last_title: String::new(),
        }
    }

    pub(super) fn update(&mut self, state: &ChatState, now: Instant) -> Option<String> {
        let label = task_label(state);
        if label.is_some() {
            match self.next_frame {
                Some(next_frame) if now >= next_frame => {
                    self.frame = (self.frame + 1) % FRAMES.len();
                    self.next_frame = Some(now + FRAME_INTERVAL);
                }
                None => self.next_frame = Some(now + FRAME_INTERVAL),
                _ => {}
            }
        } else {
            self.frame = 0;
            self.next_frame = None;
        }
        let title = format!(
            "{} {}",
            FRAMES[self.frame],
            label.as_deref().unwrap_or(APP_NAME)
        );
        if title == self.last_title {
            return None;
        }
        self.last_title.clone_from(&title);
        Some(title)
    }

    pub(super) fn time_until_next_frame(&self, now: Instant) -> Duration {
        self.next_frame
            .map(|next_frame| next_frame.saturating_duration_since(now))
            .unwrap_or(Duration::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ChatEntry;
    use crate::ui::state::store::AgentTaskInfo;

    #[test]
    fn idle_title_stays_static_without_animation_wakeups_or_redundant_writes() {
        let state = ChatState::test_fixture();
        let now = Instant::now();
        let mut title = TerminalTitle::new(now);
        assert_eq!(title.update(&state, now).as_deref(), Some("⠋ starcode-cli"));
        for elapsed in [
            Duration::from_millis(100),
            FRAME_INTERVAL,
            Duration::from_secs(60),
        ] {
            assert!(title.update(&state, now + elapsed).is_none());
            assert_eq!(title.time_until_next_frame(now + elapsed), Duration::MAX);
        }
        assert!(!super::super::is_animating(&state));
    }

    #[test]
    fn title_animates_only_while_working_and_restarts_after_idle() {
        let mut state = ChatState::test_fixture();
        let now = Instant::now();
        let mut title = TerminalTitle::new(now);
        title.update(&state, now);

        let started = now + Duration::from_secs(60);
        state.is_processing = true;
        assert_eq!(title.update(&state, started).as_deref(), Some("⠋ Working"));
        assert_eq!(title.time_until_next_frame(started), FRAME_INTERVAL);
        assert_eq!(
            title.update(&state, started + FRAME_INTERVAL).as_deref(),
            Some("⠙ Working")
        );

        state.is_processing = false;
        let stopped = started + FRAME_INTERVAL;
        assert_eq!(
            title.update(&state, stopped).as_deref(),
            Some("⠋ starcode-cli")
        );
        assert_eq!(title.time_until_next_frame(stopped), Duration::MAX);
        let restarted = stopped + Duration::from_secs(60);
        assert!(title.update(&state, restarted).is_none());

        state.is_streaming = true;
        assert_eq!(
            title.update(&state, restarted).as_deref(),
            Some("⠋ Working")
        );
        assert_eq!(title.time_until_next_frame(restarted), FRAME_INTERVAL);
        assert_eq!(
            title.update(&state, restarted + FRAME_INTERVAL).as_deref(),
            Some("⠙ Working")
        );
    }

    #[test]
    fn task_title_uses_action_summary_and_restores_after_every_terminal_state() {
        let mut state = ChatState::test_fixture();
        state.chat_history = vec![
            ChatEntry::user("修复编译错误"),
            ChatEntry::user("还没执行的消息"),
        ];
        state.active_message_id = Some(7);
        state.message_start_indices.insert(7, 0);
        let mut node = crate::core::tasks::models::TaskNode::new("修复编译错误".into());
        node.status = crate::core::tasks::models::TaskStatus::InProgress;
        node.active_form = Some("运行测试".into());
        let graph = &mut state.task_panel.task_manager.graph;
        graph.root_ids = vec![node.id.clone()];
        graph.nodes.insert(node.id.clone(), node);
        state.current_status_line = Some("Status: Analyzing task complexity...".into());
        let now = Instant::now();
        let mut title = TerminalTitle::new(now);
        for failed in [false, true] {
            state.is_processing = true;
            assert_eq!(title.update(&state, now).as_deref(), Some("⠋ 运行测试"));
            state.is_processing = false;
            state.last_turn_failed = failed;
            assert_eq!(title.update(&state, now).as_deref(), Some("⠋ starcode-cli"));
        }
        state.is_streaming = true;
        assert_eq!(title.update(&state, now).as_deref(), Some("⠋ 运行测试"));
        state.is_streaming = false;
        state.cancelling_since = Some(now);
        assert!(title.update(&state, now).is_none());
        state.cancelling_since = None;
        assert_eq!(title.update(&state, now).as_deref(), Some("⠋ starcode-cli"));
    }

    fn background_task(id: &str, description: &str, started_at: Instant) -> AgentTaskInfo {
        AgentTaskInfo {
            task_id: id.into(),
            agent_type: "BashTask".into(),
            description: description.into(),
            status: AgentTaskStatus::Background,
            tool_use_count: 0,
            tokens: 0,
            is_async: true,
            is_resolved: true,
            is_error: false,
            last_tool_info: None,
            name: None,
            task_description: None,
            started_at,
            finished_at: None,
            sub_entries: Vec::new(),
            entry_idx: 0,
            handoff_summary: None,
        }
    }

    #[test]
    fn background_tasks_keep_title_busy_until_all_finish_with_stable_order() {
        let mut state = ChatState::test_fixture();
        let now = Instant::now();
        state
            .active_agent_tasks
            .insert("b".into(), background_task("b", "构建应用", now));
        state
            .active_agent_tasks
            .insert("a".into(), background_task("a", "运行测试", now));
        assert_eq!(task_label(&state).as_deref(), Some("运行测试"));
        state.active_agent_tasks.get_mut("a").unwrap().status = AgentTaskStatus::Completed;
        assert_eq!(task_label(&state).as_deref(), Some("构建应用"));
        for status in [
            AgentTaskStatus::Completed,
            AgentTaskStatus::Failed,
            AgentTaskStatus::Rejected,
            AgentTaskStatus::Killed,
        ] {
            state.active_agent_tasks.get_mut("b").unwrap().status = status;
            assert_eq!(task_label(&state), None);
        }
        state.active_agent_tasks.get_mut("b").unwrap().status = AgentTaskStatus::Running;
        state.active_agent_tasks.get_mut("b").unwrap().finished_at = Some(now);
        assert_eq!(task_label(&state), None);
    }

    #[test]
    fn task_title_falls_back_to_phase_without_using_raw_user_input() {
        let mut state = ChatState::test_fixture();
        state.is_processing = true;
        state.chat_history.push(ChatEntry::user(
            "请修复编译错误，保留现有改动并验证相关测试",
        ));
        assert_eq!(task_label(&state).as_deref(), Some("Working"));
        state.current_status_line = Some("Status: Running tests".into());
        assert_eq!(task_label(&state).as_deref(), Some("Running tests"));
    }

    #[test]
    fn title_labels_are_single_line_bounded_unicode_and_control_safe() {
        assert_eq!(title_label("  修复\n\t标题   动画  "), "修复 标题 动画");
        let label = title_label("任务\x1b]0;other\x07\u{009c}\u{202e}完成");
        assert!(!label.chars().any(char::is_control));
        assert!(!label.contains('\u{202e}'));
        let long = title_label(&"中".repeat(1000));
        assert_eq!(long.chars().count(), MAX_LABEL_CHARS + 1);
        assert!(long.ends_with('…'));
        let mut state = ChatState::test_fixture();
        state.is_processing = true;
        state.chat_history.push(ChatEntry::user(" \n\x07"));
        assert_eq!(task_label(&state).as_deref(), Some("Working"));
    }
}

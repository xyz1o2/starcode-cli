//! 终端标题动画：由 UI 事件循环节流驱动，不触发聊天重绘或创建后台写屏线程。

use std::time::{Duration, Instant};

use crate::types::{AgentTaskStatus, ChatEntryType};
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

fn task_label(state: &ChatState) -> String {
    if state.is_processing || state.is_streaming || state.cancelling_since.is_some() {
        let user = state
            .active_message_id
            .and_then(|id| state.message_start_indices.get(&id))
            .and_then(|&idx| state.chat_history.get(idx))
            .filter(|entry| entry.entry_type == ChatEntryType::User);
        // 部分命令没有请求索引，只在确实忙碌时使用最后一条用户输入。
        let user = user.or_else(|| {
            state
                .chat_history
                .iter()
                .rev()
                .find(|entry| entry.entry_type == ChatEntryType::User)
        });
        if let Some(label) = user
            .map(|entry| title_label(&entry.content))
            .filter(|s| !s.is_empty())
        {
            return label;
        }
        return APP_NAME.into();
    }

    // Background 的 is_resolved 只表示工具已返回，不代表任务已完成。
    let task = state
        .active_agent_tasks
        .values()
        .filter(|task| {
            task.finished_at.is_none()
                && matches!(
                    task.status,
                    AgentTaskStatus::Running | AgentTaskStatus::Background
                )
        })
        .min_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| a.task_id.cmp(&b.task_id))
        });
    if let Some(task) = task {
        for text in [
            Some(task.description.as_str()),
            task.task_description.as_deref(),
            task.name.as_deref(),
        ] {
            if let Some(label) = text.map(title_label).filter(|s| !s.is_empty()) {
                return label;
            }
        }
    }
    APP_NAME.into()
}

/// 动画器只跟踪标题和时间；任务变化立即输出，帧变化最多每 250ms 一次。
pub(super) struct TerminalTitle {
    frame: usize,
    next_frame: Instant,
    last_title: String,
}

impl TerminalTitle {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            frame: 0,
            next_frame: now + FRAME_INTERVAL,
            last_title: String::new(),
        }
    }

    pub(super) fn update(&mut self, state: &ChatState, now: Instant) -> Option<String> {
        if now >= self.next_frame {
            self.frame = (self.frame + 1) % FRAMES.len();
            self.next_frame = now + FRAME_INTERVAL;
        }
        let title = format!("{} {}", FRAMES[self.frame], task_label(state));
        if title == self.last_title {
            return None;
        }
        self.last_title.clone_from(&title);
        Some(title)
    }

    pub(super) fn time_until_next_frame(&self, now: Instant) -> Duration {
        self.next_frame.saturating_duration_since(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ChatEntry;
    use crate::ui::state::store::AgentTaskInfo;

    #[test]
    fn idle_title_animates_without_chat_animation_or_redundant_writes() {
        let state = ChatState::test_fixture();
        let now = Instant::now();
        let mut title = TerminalTitle::new(now);
        assert_eq!(title.update(&state, now).as_deref(), Some("⠋ starcode-cli"));
        assert!(title
            .update(&state, now + Duration::from_millis(100))
            .is_none());
        assert_eq!(title.time_until_next_frame(now), FRAME_INTERVAL);
        assert_eq!(
            title.update(&state, now + FRAME_INTERVAL).as_deref(),
            Some("⠙ starcode-cli")
        );
        assert!(!super::super::is_animating(&state));
    }

    #[test]
    fn task_title_uses_active_request_and_restores_after_every_terminal_state() {
        let mut state = ChatState::test_fixture();
        state.chat_history = vec![
            ChatEntry::user("修复编译错误"),
            ChatEntry::user("还没执行的消息"),
        ];
        state.active_message_id = Some(7);
        state.message_start_indices.insert(7, 0);
        let now = Instant::now();
        let mut title = TerminalTitle::new(now);
        for failed in [false, true] {
            state.is_processing = true;
            assert_eq!(title.update(&state, now).as_deref(), Some("⠋ 修复编译错误"));
            state.is_processing = false;
            state.last_turn_failed = failed;
            assert_eq!(title.update(&state, now).as_deref(), Some("⠋ starcode-cli"));
        }
        state.is_streaming = true;
        assert_eq!(title.update(&state, now).as_deref(), Some("⠋ 修复编译错误"));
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
        assert_eq!(task_label(&state), "运行测试");
        state.active_agent_tasks.get_mut("a").unwrap().status = AgentTaskStatus::Completed;
        assert_eq!(task_label(&state), "构建应用");
        for status in [
            AgentTaskStatus::Completed,
            AgentTaskStatus::Failed,
            AgentTaskStatus::Rejected,
            AgentTaskStatus::Killed,
        ] {
            state.active_agent_tasks.get_mut("b").unwrap().status = status;
            assert_eq!(task_label(&state), APP_NAME);
        }
        state.active_agent_tasks.get_mut("b").unwrap().status = AgentTaskStatus::Running;
        state.active_agent_tasks.get_mut("b").unwrap().finished_at = Some(now);
        assert_eq!(task_label(&state), APP_NAME);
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
        assert_eq!(task_label(&state), APP_NAME);
    }
}

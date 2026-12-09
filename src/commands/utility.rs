use crate::commands::execution::{CommandContext, CommandResult};
use crate::core::i18n;
use crate::types::{ChatEntry, ChatEntryType};
use crate::utils::checkpoint_manager;

pub async fn undo(ctx: CommandContext<'_>, _args: Vec<String>) -> CommandResult {
    // File-history rewind: revert to the most recent snapshot.
    // Uses the new file-history API; falls back to "none found" message if
    // no snapshots exist (e.g. sessions created before file-history was
    // enabled, or file-history disabled via STAR_DISABLE_FILE_CHECKPOINTING).
    //
    // session_id is None: resolve_session_id falls back to a stable per-cwd
    // hash so snapshots taken by write tools (which also pass None) are
    // visible here. This keeps all snapshots for the current project
    // together regardless of UI session.
    let latest = checkpoint_manager::latest_snapshot_id(None)
        .await
        .map_err(|e| format!("Failed to query latest snapshot: {}", e))?;

    if let Some(snapshot_id) = latest {
        let changed = checkpoint_manager::rewind(&snapshot_id, None)
            .await
            .map_err(|e| format!("Failed to rewind to snapshot {}: {}", snapshot_id, e))?;

        let summary = if changed.is_empty() {
            "no files changed (already at this state)".to_string()
        } else {
            format!(
                "restored {} file(s):\n{}",
                changed.len(),
                changed.join("\n")
            )
        };

        let template = i18n::t1("cmd.undo.success");
        let content = template
            .replace("{id}", &snapshot_id)
            .replace("{summary}", &summary);
        ctx.state
            .chat_history
            .push(ChatEntry::assistant(content).with_streaming(false));
        return Ok(());
    }

    // No file-history snapshots — show the "none found" message.
    ctx.state
        .chat_history
        .push(ChatEntry::assistant(i18n::t1("cmd.undo.none")).with_streaming(false));

    Ok(())
}

fn is_copyable_reply(entry: &ChatEntry) -> bool {
    matches!(entry.entry_type, ChatEntryType::Assistant) && !entry.content.trim().is_empty()
}

/// Select the `index`-th most recent assistant reply (1 = latest).
///
/// Claude Code's `/copy [N]` accepts a 1-based reply number; zero and values
/// past the end are errors, not wraparound.
pub(crate) fn nth_latest_assistant(history: &[ChatEntry], index: usize) -> Option<&ChatEntry> {
    if index == 0 {
        return None;
    }
    history
        .iter()
        .rev()
        .filter(|entry| is_copyable_reply(entry))
        .nth(index - 1)
}

pub async fn copy(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let index = match args.first() {
        None => 1,
        Some(raw) => match raw.parse::<usize>() {
            Ok(index) if index > 0 => index,
            _ => {
                ctx.state.chat_history.push(
                    ChatEntry::assistant(
                        "Usage: /copy [N] — copy the Nth most recent assistant reply (default: 1).",
                    )
                    .with_streaming(false),
                );
                return Ok(());
            }
        },
    };

    let available = ctx
        .state
        .chat_history
        .iter()
        .filter(|entry| is_copyable_reply(entry))
        .count();

    if let Some(msg) = nth_latest_assistant(&ctx.state.chat_history, index) {
        let content_to_copy = msg.content.clone();
        match crate::ui::utils::clipboard::copy_to_clipboard(&content_to_copy) {
            Ok(()) => {
                let template = i18n::t1("cmd.copy.success_nth");
                ctx.state.chat_history.push(
                    ChatEntry::assistant(
                        template
                            .replace("{index}", &index.to_string())
                            .replace("{total}", &available.to_string()),
                    )
                    .with_streaming(false),
                );
            }
            Err(e) => {
                let prefix = i18n::t1("cmd.copy.error");
                return Err(format!("{}{}", prefix, e));
            }
        }
    } else if available == 0 {
        ctx.state
            .chat_history
            .push(ChatEntry::assistant(i18n::t1("cmd.copy.none")).with_streaming(false));
    } else {
        let template = i18n::t1("cmd.copy.unavailable");
        ctx.state.chat_history.push(
            ChatEntry::assistant(
                template
                    .replace("{index}", &index.to_string())
                    .replace("{total}", &available.to_string()),
            )
            .with_streaming(false),
        );
    }

    Ok(())
}

/// `/compact [instructions]` — text after the command is a focus hint for the
/// summarizer. Empty/whitespace-only text is the same as no hint at all.
pub(crate) fn compact_instructions(args: &[String]) -> Option<String> {
    let instructions = args.join(" ");
    let instructions = instructions.trim();
    if instructions.is_empty() {
        None
    } else {
        Some(instructions.to_string())
    }
}

pub async fn compact(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let message_id = ctx.state.next_message_id;
    // 不阻塞输入循环；入队失败时保留原状态和 message_id，不能伪报正在压缩。
    ctx.agent_tx
        .try_send(crate::runtime::messages::AgentRequest::Compress {
            message_id,
            instructions: compact_instructions(&args),
        })
        .map_err(|error| {
            i18n::t1("ui.compaction.start_failed").replace("{error}", &error.to_string())
        })?;
    ctx.state.next_message_id += 1;

    let now = std::time::Instant::now();
    ctx.state.active_message_id = Some(message_id);
    ctx.state.is_processing = true;
    ctx.state.is_streaming = true;
    ctx.state.processing_started_at = Some(now);
    ctx.state.compaction_started_at = Some(now);
    ctx.state.processing_time_secs = 0;
    ctx.state.last_token_time = Some(now);
    ctx.state.model_wait_started_at = None;
    ctx.state.cancelling_since = None;
    ctx.state.last_turn_failed = false;
    ctx.state.active_retry_status = None;
    ctx.state.current_tool_name = None;
    ctx.state.current_status_line = Some(i18n::t1("ui.compaction.working"));

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> Vec<ChatEntry> {
        vec![
            ChatEntry::user("question"),
            ChatEntry::assistant("first answer"),
            ChatEntry::assistant(""),
            ChatEntry::user("follow-up"),
            ChatEntry::assistant("second answer"),
        ]
    }

    #[test]
    fn copy_defaults_to_the_latest_reply() {
        let history = history();
        assert_eq!(
            nth_latest_assistant(&history, 1).map(|entry| entry.content.as_str()),
            Some("second answer")
        );
    }

    #[test]
    fn copy_can_select_older_replies_by_one_based_index() {
        let history = history();
        assert_eq!(
            nth_latest_assistant(&history, 2).map(|entry| entry.content.as_str()),
            Some("first answer"),
            "empty assistant entries must not consume a reply number"
        );
        assert!(nth_latest_assistant(&history, 3).is_none());
    }

    #[test]
    fn copy_rejects_zero_and_out_of_range_numbers() {
        let history = history();
        assert!(nth_latest_assistant(&history, 0).is_none());
        assert!(nth_latest_assistant(&history, 99).is_none());
        assert!(nth_latest_assistant(&[], 1).is_none());
    }

    #[tokio::test]
    async fn compact_starts_animation_only_after_the_request_is_queued() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.last_turn_failed = true;
        state.active_retry_status = Some("old retry".into());
        let message_id = state.next_message_id;
        let (agent_tx, mut agent_rx) = tokio::sync::mpsc::channel(1);
        compact(
            CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
            vec!["keep the API".into()],
        )
        .await
        .unwrap();
        assert!(matches!(agent_rx.try_recv().unwrap(),
            crate::runtime::messages::AgentRequest::Compress { message_id: id, instructions }
                if id == message_id && instructions.as_deref() == Some("keep the API")
        ));
        assert_eq!(state.next_message_id, message_id + 1);
        assert_eq!(state.active_message_id, Some(message_id));
        assert!(state.is_processing && state.is_streaming);
        assert!(state.compaction_started_at.is_some());
        assert_eq!(state.processing_started_at, state.compaction_started_at);
        assert!(!state.last_turn_failed);
        assert!(state.active_retry_status.is_none());
        assert_eq!(
            state.current_status_line,
            Some(i18n::t1("ui.compaction.working"))
        );
    }

    #[tokio::test]
    async fn compact_queue_failure_keeps_the_previous_state_and_message_id() {
        for closed in [false, true] {
            let mut state = crate::ui::state::ChatState::test_fixture();
            let message_id = state.next_message_id;
            state.current_status_line = Some("keep previous status".into());
            state.last_turn_failed = true;
            let (agent_tx, agent_rx) = tokio::sync::mpsc::channel(1);
            agent_tx
                .try_send(crate::runtime::messages::AgentRequest::Abort)
                .unwrap();
            if closed {
                drop(agent_rx);
            }
            let result = compact(
                CommandContext {
                    state: &mut state,
                    agent_tx: &agent_tx,
                },
                Vec::new(),
            )
            .await;
            assert!(result.is_err());
            assert_eq!(state.next_message_id, message_id);
            assert!(!state.is_processing && !state.is_streaming);
            assert!(state.compaction_started_at.is_none());
            assert!(state.processing_started_at.is_none());
            assert!(state.last_turn_failed);
            assert_eq!(
                state.current_status_line.as_deref(),
                Some("keep previous status")
            );
        }
    }

    #[test]
    fn compact_instructions_are_optional_and_keep_their_spacing() {
        assert_eq!(compact_instructions(&[]), None);
        assert_eq!(
            compact_instructions(&["  ".to_string(), "\t".to_string()]),
            None,
            "whitespace-only text must not reach the summarizer"
        );
        assert_eq!(
            compact_instructions(&[
                "focus".to_string(),
                "on".to_string(),
                "the".to_string(),
                "migration".to_string()
            ]),
            Some("focus on the migration".to_string())
        );
    }
}

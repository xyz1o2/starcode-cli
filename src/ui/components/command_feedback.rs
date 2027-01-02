use std::sync::atomic::{AtomicU64, Ordering};

use crate::core::i18n;
use crate::types::{ChatEntry, EntryStatus};
use crate::ui::state::ChatState;

const CARD_GROUP_PREFIX: &str = "command-card:";
static NEXT_CARD_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub(crate) struct CommandCardHandle {
    card_id: u64,
    group_id: String,
    invocation: String,
    canonical_name: String,
}

pub(crate) fn begin_command(
    state: &mut ChatState,
    name: &str,
    args: &[String],
) -> CommandCardHandle {
    let card_id = NEXT_CARD_ID.fetch_add(1, Ordering::Relaxed);
    let canonical_name = crate::commands::system::canonical_command_name(name);
    let group_id = format!("{CARD_GROUP_PREFIX}{card_id}:pending:{canonical_name}");
    let invocation = invocation(name, args);
    let description = command_description(&canonical_name);
    let content = render_progress(&invocation, &description);
    push_card(
        state,
        group_id.clone(),
        content,
        EntryStatus::InProgress,
        None,
    );
    CommandCardHandle {
        card_id,
        group_id,
        invocation,
        canonical_name,
    }
}

pub(crate) fn finish_command(
    state: &mut ChatState,
    card: &mut CommandCardHandle,
    output_start: usize,
    status_before: Option<String>,
    message_id: Option<u64>,
) {
    if card.canonical_name == "clear" && state.show_clear_confirmation {
        let content = render_clear_confirmation(state.pending_clear_name.as_deref());
        upsert_card(state, card, content, EntryStatus::Pending, None);
        state.current_status_line = Some(i18n::t1("ui.clear.awaiting_status").to_string());
        return;
    }

    if let Some(message_id) = message_id {
        let group_id = format!(
            "{CARD_GROUP_PREFIX}{}:msg:{message_id}:{}",
            card.card_id, card.canonical_name
        );
        let content = if is_compact(&card.canonical_name) {
            render_compact_progress(None, None, None)
        } else {
            render_queued(&card.invocation)
        };
        bind_and_upsert(state, card, group_id, content, EntryStatus::InProgress);
        set_status_if_unchanged(
            state,
            status_before.as_deref(),
            i18n::t1("ui.command.queued.status").replace("{command}", &card.canonical_name),
        );
        return;
    }

    if card.canonical_name == "clear" {
        let content = render_clear_nothing_to_clear();
        upsert_card(state, card, content, EntryStatus::Success, None);
        return;
    }

    let output_count = if find_card(state, &card.group_id).is_some() {
        state
            .chat_history
            .iter()
            .skip(output_start)
            .filter(|entry| !entry.is_welcome && !is_command_card(entry))
            .count()
    } else {
        0
    };
    let content = render_success(&card.invocation, &card.canonical_name, output_count);
    upsert_card(state, card, content, EntryStatus::Success, None);
    set_status_if_unchanged(
        state,
        status_before.as_deref(),
        i18n::t1("ui.command.completed.status").replace("{command}", &card.canonical_name),
    );
}

/// 把卡片结算为失败态；返回 `true` 表示失败已经由聊天区里的错误卡片呈现，
/// 调用方不应再追加一条重复的 "Command Error:" 条目。
pub(crate) fn fail_command(state: &mut ChatState, card: &CommandCardHandle, error: &str) -> bool {
    let next = i18n::t1("ui.command.next.error");
    let content = render_failure(&card.invocation, error, &next);
    if let Some(idx) = find_card(state, &card.group_id) {
        set_card(
            state,
            idx,
            content,
            EntryStatus::Error,
            Some(card.group_id.clone()),
            None,
        );
    } else {
        push_card(
            state,
            card.group_id.clone(),
            content,
            EntryStatus::Error,
            None,
        );
    }
    state.current_status_line =
        Some(i18n::t1("ui.command.failed.status").replace("{command}", &card.canonical_name));
    find_card(state, &card.group_id).is_some()
}

pub(crate) fn apply_compact_trace(
    state: &mut ChatState,
    message_id: u64,
    payload: &serde_json::Value,
) -> bool {
    let Some(idx) = find_card_by_message(state, message_id) else {
        return false;
    };
    if !card_is_compact(state, idx) {
        return false;
    }
    if payload.get("on").and_then(serde_json::Value::as_bool) != Some(true) {
        return false;
    }

    let before = payload
        .get("tokens_before")
        .and_then(serde_json::Value::as_u64);
    let after = payload
        .get("tokens_after")
        .and_then(serde_json::Value::as_u64);
    let strategy = payload
        .get("strategy")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("compact")
        .to_string();
    let metadata = format!(
        "{}|{}|{}",
        before.unwrap_or_default(),
        after.unwrap_or_default(),
        strategy
    );
    set_card(
        state,
        idx,
        render_compact_progress(before, after, Some(&strategy)),
        EntryStatus::InProgress,
        None,
        Some(metadata),
    );
    if let Some(after) = after {
        refresh_context_usage(state, after);
    }
    true
}

pub(crate) fn apply_compact_content(state: &mut ChatState, message_id: u64, content: &str) -> bool {
    let Some(idx) = find_card_by_message(state, message_id) else {
        return false;
    };
    if !card_is_compact(state, idx) {
        return false;
    }

    let (meta_before, meta_after, meta_strategy) =
        parse_compact_metadata(state.chat_history[idx].collapse_summary.as_deref());
    let parsed = parse_compact_stats(content);
    let before = parsed.map(|(before, _, _)| before).or(meta_before);
    let after = parsed.map(|(_, after, _)| after).or(meta_after);
    let messages_kept = parsed.and_then(|(_, _, count)| count);
    let strategy = meta_strategy.unwrap_or_else(|| "compact".to_string());

    let card = if let (Some(before), Some(after)) = (before, after) {
        render_compact_success(before, after, messages_kept, &strategy)
    } else if let Some(tokens) = parse_tokens_only(content) {
        render_compact_noop_with_tokens(content, tokens)
    } else {
        render_compact_fallback(content)
    };
    let status = if before.is_some() && after.is_some() {
        i18n::t1("ui.command.compact.status")
            .replace("{before}", &format_number(before.unwrap_or_default()))
            .replace("{after}", &format_number(after.unwrap_or_default()))
    } else {
        i18n::t1("ui.command.compact.finished_status").to_string()
    };
    set_card(state, idx, card, EntryStatus::Success, None, None);
    if let Some(after) = after {
        refresh_context_usage(state, after);
    }
    state.current_status_line = Some(status);
    true
}

pub(crate) fn finish_async_command(state: &mut ChatState, message_id: u64) -> bool {
    let Some(idx) = find_card_by_message(state, message_id) else {
        return false;
    };
    let status = state.chat_history[idx].status.clone();
    if !matches!(
        status,
        None | Some(EntryStatus::InProgress | EntryStatus::Pending)
    ) {
        return true;
    }
    let canonical =
        canonical_from_group(state.chat_history[idx].group_id.as_deref()).unwrap_or_default();
    let invocation = format!("/{canonical}");
    let content = if is_compact(&canonical) {
        let (before, after, strategy) =
            parse_compact_metadata(state.chat_history[idx].collapse_summary.as_deref());
        match (before, after) {
            (Some(before), Some(after)) => render_compact_success(
                before,
                after,
                None,
                strategy.as_deref().unwrap_or("compact"),
            ),
            _ => render_compact_fallback(&i18n::t1("ui.command.compact.finished_status")),
        }
    } else {
        render_async_complete(&invocation, &canonical)
    };
    set_card(state, idx, content, EntryStatus::Success, None, None);
    if is_compact(&canonical) {
        state.current_status_line =
            Some(i18n::t1("ui.command.compact.finished_status").to_string());
    } else {
        state.current_status_line =
            Some(i18n::t1("ui.command.completed.status").replace("{command}", &canonical));
    }
    true
}

pub(crate) fn fail_async_command(state: &mut ChatState, message_id: u64, error: &str) -> bool {
    let Some(idx) = find_card_by_message(state, message_id) else {
        return false;
    };
    let canonical =
        canonical_from_group(state.chat_history[idx].group_id.as_deref()).unwrap_or_default();
    let invocation = format!("/{canonical}");
    let next = i18n::t1("ui.command.next.error");
    set_card(
        state,
        idx,
        render_failure(&invocation, error, &next),
        EntryStatus::Error,
        None,
        None,
    );
    true
}

pub(crate) fn clear_confirmation_cancelled(state: &mut ChatState) -> bool {
    let Some(idx) = find_pending_clear(state) else {
        return false;
    };
    set_card(
        state,
        idx,
        render_clear_cancelled(),
        EntryStatus::Cancelled,
        None,
        None,
    );
    state.current_status_line = Some(i18n::t1("ui.clear.cancelled_status").to_string());
    true
}

pub(crate) fn clear_confirmation_failed(state: &mut ChatState, error: &str) -> bool {
    let Some(idx) = find_pending_clear(state) else {
        return false;
    };
    set_card(
        state,
        idx,
        render_failure_with_next("/clear", error, &i18n::t1("ui.clear.next.save_failed")),
        EntryStatus::Error,
        None,
        None,
    );
    true
}

pub(crate) fn append_clear_result(state: &mut ChatState, saved: Option<&str>) {
    let card_id = NEXT_CARD_ID.fetch_add(1, Ordering::Relaxed);
    push_card(
        state,
        format!("{CARD_GROUP_PREFIX}{card_id}:result:clear"),
        render_clear_completed(saved),
        EntryStatus::Success,
        None,
    );
}

/// 追加一张“命令没有产出、但需要告诉用户”的提示卡片。
///
/// 提示本身不是会话内容：用 `command-card:` 分组，`is_session_history_entry`
/// 会把它排除在保存/导出/恢复/模型上下文之外。`finish_command` 统计输出块时
/// 也跳过命令卡片，因此这张提示不会让进度卡片显示成「1 段输出」。
pub(crate) fn append_command_notice(state: &mut ChatState, canonical_name: &str, message: &str) {
    let card_id = NEXT_CARD_ID.fetch_add(1, Ordering::Relaxed);
    push_card(
        state,
        format!("{CARD_GROUP_PREFIX}{card_id}:notice:{canonical_name}"),
        render_notice(&format!("/{canonical_name}"), canonical_name, message),
        EntryStatus::Success,
        None,
    );
}

fn render_notice(invocation: &str, canonical_name: &str, message: &str) -> String {
    card(
        invocation,
        "ui.command.card.status.completed",
        &[
            field("ui.command.card.result", message),
            field("ui.command.card.next", &next_step(canonical_name)),
        ],
    )
}

pub(crate) fn is_command_card(entry: &ChatEntry) -> bool {
    entry
        .group_id
        .as_deref()
        .is_some_and(|group| group.starts_with(CARD_GROUP_PREFIX))
}

/// 会话历史条目：欢迎抬头与斜杠命令卡片都是界面反馈，不随会话保存、导出或恢复。
pub(crate) fn is_session_history_entry(entry: &ChatEntry) -> bool {
    !entry.is_welcome && !is_command_card(entry)
}

/// 过滤出可保存/导出的会话历史，保持原顺序。
pub(crate) fn session_history(entries: &[ChatEntry]) -> Vec<ChatEntry> {
    entries
        .iter()
        .filter(|entry| is_session_history_entry(entry))
        .cloned()
        .collect()
}

pub(crate) fn conversation_entry_count(state: &ChatState) -> usize {
    state
        .chat_history
        .iter()
        .filter(|entry| !is_command_card(entry))
        .count()
}

fn render_progress(invocation: &str, description: &str) -> String {
    card(
        invocation,
        "ui.command.card.status.in_progress",
        &[
            field("ui.command.card.summary", description),
            field(
                "ui.command.card.next",
                &i18n::t1("ui.command.card.working_detail"),
            ),
        ],
    )
}

fn render_queued(invocation: &str) -> String {
    card(
        invocation,
        "ui.command.card.status.queued",
        &[
            field(
                "ui.command.card.result",
                &i18n::t1("ui.command.card.queued_detail"),
            ),
            field(
                "ui.command.card.next",
                &i18n::t1("ui.command.card.queued_detail"),
            ),
        ],
    )
}

fn render_success(invocation: &str, canonical_name: &str, output_count: usize) -> String {
    let result = if output_count > 0 {
        i18n::t1("ui.command.card.result_outputs").replace("{count}", &output_count.to_string())
    } else {
        i18n::t1("ui.command.card.result_applied")
    };
    card(
        invocation,
        "ui.command.card.status.completed",
        &[
            field("ui.command.card.result", &result),
            field("ui.command.card.next", &next_step(canonical_name)),
        ],
    )
}

fn render_async_complete(invocation: &str, canonical_name: &str) -> String {
    card(
        invocation,
        "ui.command.card.status.completed",
        &[
            field(
                "ui.command.card.result",
                &i18n::t1("ui.command.card.result_ready"),
            ),
            field("ui.command.card.next", &next_step(canonical_name)),
        ],
    )
}

fn render_failure(invocation: &str, error: &str, next: &str) -> String {
    render_failure_with_next(invocation, error, next)
}

fn render_failure_with_next(invocation: &str, error: &str, next: &str) -> String {
    let reason = sanitize_reason(error);
    let lines = vec![
        format!("### {invocation}"),
        status_line("ui.command.card.status.failed"),
        format!("**{}:**", i18n::t1("ui.command.card.reason")),
        "```text".to_string(),
        reason,
        "```".to_string(),
        field("ui.command.card.next", next),
    ];
    lines.join("\n")
}

fn render_clear_confirmation(checkpoint_name: Option<&str>) -> String {
    let mut fields = vec![
        field(
            "ui.command.card.result",
            &i18n::t1("ui.clear.confirm.consequence"),
        ),
        field("ui.command.card.safety", &i18n::t1("ui.clear.safety")),
    ];
    if let Some(name) = checkpoint_name.filter(|name| !name.trim().is_empty()) {
        fields.push(format!(
            "**{}:** `{}`",
            i18n::t1("ui.clear.checkpoint"),
            name.trim()
        ));
    }
    fields.push(field(
        "ui.command.card.next",
        &i18n::t1("ui.command.next.confirm"),
    ));
    card(
        "/clear",
        "ui.command.card.status.awaiting_confirmation",
        &fields,
    )
}

fn render_clear_cancelled() -> String {
    card(
        "/clear",
        "ui.command.card.status.cancelled",
        &[
            field(
                "ui.command.card.result",
                &i18n::t1("ui.clear.result.cancelled"),
            ),
            field("ui.command.card.next", &next_step("clear")),
        ],
    )
}

fn render_clear_nothing_to_clear() -> String {
    card(
        "/clear",
        "ui.command.card.status.completed",
        &[
            field(
                "ui.command.card.result",
                &i18n::t1("ui.clear.result.nothing"),
            ),
            field("ui.command.card.next", &next_step("clear")),
        ],
    )
}

fn render_clear_completed(saved: Option<&str>) -> String {
    let saved_line = match saved {
        Some(id) => i18n::t1("ui.clear.result.saved").replace("{id}", id),
        None => i18n::t1("ui.clear.result.not_saved"),
    };
    card(
        "/clear",
        "ui.command.card.status.completed",
        &[
            field(
                "ui.command.card.result",
                &i18n::t1("ui.clear.result.cleared"),
            ),
            field("ui.command.card.saved", &saved_line),
            field(
                "ui.command.card.context",
                &i18n::t1("ui.clear.result.context_reset"),
            ),
            field("ui.command.card.next", &next_step("clear")),
        ],
    )
}

fn render_compact_progress(
    before: Option<u64>,
    after: Option<u64>,
    strategy: Option<&str>,
) -> String {
    let mut fields = vec![format!(
        "**{}:** {}…",
        i18n::t1("ui.command.card.summary"),
        i18n::t1("ui.compaction.working")
    )];
    if let (Some(before), Some(after)) = (before, after) {
        fields.push(field(
            "ui.command.compact.tokens",
            &compact_tokens_value(before, after),
        ));
        if let Some(strategy) = strategy {
            fields.push(field("ui.command.compact.strategy", strategy));
        }
        fields.push(field(
            "ui.command.card.next",
            &i18n::t1("ui.command.compact.finalizing"),
        ));
    } else {
        fields.push(field(
            "ui.command.card.next",
            &i18n::t1("ui.command.compact.working_detail"),
        ));
    }
    card("/compact", "ui.command.card.status.in_progress", &fields)
}

fn render_compact_success(
    before: u64,
    after: u64,
    messages_kept: Option<usize>,
    strategy: &str,
) -> String {
    let mut fields = vec![field(
        "ui.command.compact.tokens",
        &compact_tokens_value(before, after),
    )];
    if let Some(messages_kept) = messages_kept {
        fields.push(field(
            "ui.command.compact.messages",
            &messages_kept.to_string(),
        ));
    }
    fields.push(field("ui.command.compact.strategy", strategy));
    fields.push(field(
        "ui.command.card.summary",
        &i18n::t1("ui.command.compact.summary"),
    ));
    fields.push(field(
        "ui.command.card.where",
        &i18n::t1("ui.command.compact.where"),
    ));
    fields.push(field(
        "ui.command.card.next",
        &i18n::t1("ui.command.next.compact"),
    ));
    card("/compact", "ui.command.card.status.completed", &fields)
}

fn render_compact_noop_with_tokens(content: &str, tokens: u64) -> String {
    card(
        "/compact",
        "ui.command.card.status.completed",
        &[
            field("ui.command.card.result", content.trim()),
            field(
                "ui.command.compact.tokens",
                &i18n::t1("ui.command.compact.current_tokens")
                    .replace("{tokens}", &format_number(tokens)),
            ),
            field("ui.command.card.next", &i18n::t1("ui.command.next.compact")),
        ],
    )
}

fn render_compact_fallback(content: &str) -> String {
    let result = content.trim();
    let result = if result.is_empty() {
        i18n::t1("ui.command.compact.finished_status")
    } else {
        result.to_string()
    };
    card(
        "/compact",
        "ui.command.card.status.completed",
        &[
            field("ui.command.card.result", &result),
            field("ui.command.card.next", &i18n::t1("ui.command.next.compact")),
        ],
    )
}

fn card(title: &str, status_key: &str, fields: &[String]) -> String {
    let mut lines = vec![format!("### {title}"), status_line(status_key)];
    lines.extend(fields.iter().cloned());
    lines.join("\n")
}

fn status_line(status_key: &str) -> String {
    format!(
        "**{}:** {}",
        i18n::t1("ui.command.card.status"),
        i18n::t1(status_key)
    )
}

fn field(label_key: &str, value: &str) -> String {
    format!("**{}:** {}", i18n::t1(label_key), value.trim())
}

fn invocation(name: &str, args: &[String]) -> String {
    let joined = args
        .iter()
        .map(|arg| arg.trim())
        .filter(|arg| !arg.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if joined.is_empty() {
        format!("/{name}")
    } else {
        let compact = joined.split_whitespace().collect::<Vec<_>>().join(" ");
        format!(
            "/{name} {}",
            crate::ui::utils::text::truncate_display(&compact, 72)
        )
    }
}

fn command_description(name: &str) -> String {
    crate::commands::system::command_display_for_label(&format!("/{name}"), "").description
}

fn next_step(canonical_name: &str) -> String {
    let key = match canonical_name {
        "help" | "?" => "ui.command.next.help",
        "model" | "models" | "provider" => "ui.command.next.model",
        "clear" | "new" | "reset" => "ui.command.next.clear",
        "compact" | "compact-ext" => "ui.command.next.compact",
        "config" | "settings" | "theme" | "lang" | "permissions" | "fewer-permission-prompts" => {
            "ui.command.next.settings"
        }
        "resume" | "restore" | "rewind" | "chat" | "share" | "export" | "import" | "rename" => {
            "ui.command.next.session"
        }
        "loop" | "goal-loop" | "agents" | "hooks" | "plugin" | "extension" | "ext" | "remote"
        | "skills" | "mcp" => "ui.command.next.automation",
        _ => "ui.command.next.default",
    };
    i18n::t1(key)
}

fn compact_tokens_value(before: u64, after: u64) -> String {
    let saved = before.saturating_sub(after);
    let percent = if before > 0 {
        ((saved as f64 / before as f64) * 100.0).round() as u64
    } else {
        0
    };
    i18n::t1("ui.command.compact.tokens_value")
        .replace("{before}", &format_number(before))
        .replace("{after}", &format_number(after))
        .replace("{saved}", &format_number(saved))
        .replace("{percent}", &percent.to_string())
}

fn format_number(value: u64) -> String {
    let digits = value.to_string();
    let mut formatted = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            formatted.push(',');
        }
        formatted.push(ch);
    }
    formatted
}

fn sanitize_reason(error: &str) -> String {
    let clean = error
        .replace(['\r', '\n'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let clean = clean.replace("```", "'''");
    crate::ui::utils::text::truncate_display(clean.trim(), 1200)
}

fn parse_compact_stats(content: &str) -> Option<(u64, u64, Option<usize>)> {
    let (before_raw, after_raw) = if let Some(index) = content.find(" -> ") {
        (&content[..index], &content[index + 4..])
    } else if let Some(index) = content.find(" → ") {
        (&content[..index], &content[index + " → ".len()..])
    } else {
        return None;
    };
    let before = parse_last_number(before_raw)?;
    let after = parse_first_number(after_raw)?;
    let messages_kept = content
        .split_once("message count ")
        .and_then(|(_, tail)| parse_first_number(tail))
        .map(|count| count as usize);
    Some((before, after, messages_kept))
}

fn parse_tokens_only(content: &str) -> Option<u64> {
    let (_, tail) = content.split_once("about ")?;
    parse_number(tail)
}

fn parse_compact_metadata(metadata: Option<&str>) -> (Option<u64>, Option<u64>, Option<String>) {
    let Some(metadata) = metadata else {
        return (None, None, None);
    };
    let mut parts = metadata.split('|');
    let before = parts.next().and_then(parse_number);
    let after = parts.next().and_then(parse_number);
    let strategy = parts
        .next()
        .map(str::trim)
        .filter(|strategy| !strategy.is_empty())
        .map(str::to_string);
    (before, after, strategy)
}

fn parse_number(text: &str) -> Option<u64> {
    parse_first_number(text)
}

fn parse_first_number(text: &str) -> Option<u64> {
    let digits: String = text
        .trim_start_matches(|ch: char| !ch.is_ascii_digit())
        .chars()
        .take_while(|ch| ch.is_ascii_digit() || *ch == ',')
        .filter(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn parse_last_number(text: &str) -> Option<u64> {
    let digits: String = text
        .rsplit(|ch: char| !ch.is_ascii_digit() && ch != ',')
        .find(|part| part.chars().any(|ch| ch.is_ascii_digit()))
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn refresh_context_usage(state: &mut ChatState, context_tokens: u64) {
    let context_tokens = context_tokens.min(u32::MAX as u64) as u32;
    let completion_tokens = state
        .token_usage
        .as_ref()
        .map(|usage| usage.completion_tokens)
        .unwrap_or_default();
    state.token_usage = Some(crate::types::StarUsage {
        prompt_tokens: context_tokens,
        completion_tokens,
        total_tokens: context_tokens.saturating_add(completion_tokens),
        ..Default::default()
    });
    state.token_count = context_tokens;
}

fn is_compact(name: &str) -> bool {
    matches!(name, "compact" | "compact-ext")
}

fn upsert_card(
    state: &mut ChatState,
    card: &CommandCardHandle,
    content: String,
    status: EntryStatus,
    collapse_summary: Option<String>,
) {
    if let Some(idx) = find_card(state, &card.group_id) {
        set_card(
            state,
            idx,
            content,
            status,
            Some(card.group_id.clone()),
            collapse_summary,
        );
    } else {
        push_card(
            state,
            card.group_id.clone(),
            content,
            status,
            collapse_summary,
        );
    }
}

fn bind_and_upsert(
    state: &mut ChatState,
    card: &mut CommandCardHandle,
    group_id: String,
    content: String,
    status: EntryStatus,
) {
    if let Some(idx) = find_card(state, &card.group_id) {
        set_card(state, idx, content, status, Some(group_id.clone()), None);
    } else {
        push_card(state, group_id.clone(), content, status, None);
    }
    card.group_id = group_id;
}

fn push_card(
    state: &mut ChatState,
    group_id: String,
    content: String,
    status: EntryStatus,
    collapse_summary: Option<String>,
) {
    let mut entry = ChatEntry::assistant(content)
        .with_streaming(false)
        .with_status(status)
        .with_group_id(group_id);
    entry.collapse_summary = collapse_summary;
    state.chat_history.push(entry);
    let idx = state.chat_history.len() - 1;
    state.rendered_cache.remove(&idx);
    state.virtual_list.mark_dirty(idx);
}

fn set_card(
    state: &mut ChatState,
    idx: usize,
    content: String,
    status: EntryStatus,
    group_id: Option<String>,
    collapse_summary: Option<String>,
) {
    let Some(entry) = state.chat_history.get_mut(idx) else {
        return;
    };
    entry.content = content;
    entry.is_streaming = Some(false);
    entry.status = Some(status);
    if let Some(group_id) = group_id {
        entry.group_id = Some(group_id);
    }
    entry.collapse_summary = collapse_summary;
    state.rendered_cache.remove(&idx);
    state.virtual_list.mark_dirty(idx);
}

fn find_card(state: &ChatState, group_id: &str) -> Option<usize> {
    state
        .chat_history
        .iter()
        .rposition(|entry| entry.group_id.as_deref() == Some(group_id))
}

fn find_card_by_message(state: &ChatState, message_id: u64) -> Option<usize> {
    let marker = format!(":msg:{message_id}:");
    state.chat_history.iter().rposition(|entry| {
        entry
            .group_id
            .as_deref()
            .is_some_and(|group| group.starts_with(CARD_GROUP_PREFIX) && group.contains(&marker))
    })
}

fn find_pending_clear(state: &ChatState) -> Option<usize> {
    state.chat_history.iter().rposition(|entry| {
        entry.group_id.as_deref().is_some_and(|group| {
            group.starts_with(CARD_GROUP_PREFIX) && group.ends_with(":pending:clear")
        })
    })
}

fn canonical_from_group(group: Option<&str>) -> Option<String> {
    let group = group?;
    let (_, tail) = group.split_once(":msg:")?;
    let (_, canonical) = tail.split_once(':')?;
    Some(canonical.to_string())
}

fn card_is_compact(state: &ChatState, idx: usize) -> bool {
    canonical_from_group(
        state
            .chat_history
            .get(idx)
            .and_then(|entry| entry.group_id.as_deref()),
    )
    .is_some_and(|name| is_compact(&name))
}

fn set_status_if_unchanged(state: &mut ChatState, before: Option<&str>, status: String) {
    if state.current_status_line.as_deref() == before {
        state.current_status_line = Some(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_history_skips_welcome_and_command_cards() {
        let welcome = ChatEntry::assistant("welcome").with_welcome();
        let card = ChatEntry::assistant("### /help")
            .with_streaming(false)
            .with_group_id("command-card:1:result:help");
        let user = ChatEntry::user("question");
        let reply = ChatEntry::assistant("answer").with_streaming(false);

        assert!(!is_session_history_entry(&welcome));
        assert!(!is_session_history_entry(&card));
        assert!(is_session_history_entry(&user));
        assert!(is_session_history_entry(&reply));

        let history = session_history(&[welcome, user, card, reply]);
        assert_eq!(
            history
                .iter()
                .map(|entry| entry.content.as_str())
                .collect::<Vec<_>>(),
            vec!["question", "answer"]
        );
    }

    #[test]
    fn compact_stats_and_metadata_are_parsed_without_losing_counts() {
        assert_eq!(
            parse_compact_stats("Context compressed: tokens 114839 -> 5765, message count 10."),
            Some((114_839, 5_765, Some(10)))
        );
        assert_eq!(
            parse_compact_stats("Context compressed: tokens 120000 -> 50000, message count 8."),
            Some((120_000, 50_000, Some(8)))
        );
        assert_eq!(
            parse_compact_stats("Context compacted: 114839 → 5765 tokens (summary)"),
            Some((114_839, 5_765, None))
        );
        assert_eq!(
            parse_tokens_only("current context is about 4096 tokens."),
            Some(4096)
        );
    }

    #[test]
    fn compact_usage_refresh_updates_context_without_discarding_completion() {
        let mut state = ChatState::new();
        state.token_usage = Some(crate::types::StarUsage {
            prompt_tokens: 90_000,
            completion_tokens: 250,
            total_tokens: 90_250,
            ..Default::default()
        });

        refresh_context_usage(&mut state, 5_765);

        let usage = state.token_usage.expect("refreshed usage");
        assert_eq!(usage.prompt_tokens, 5_765);
        assert_eq!(usage.completion_tokens, 250);
        assert_eq!(usage.total_tokens, 6_015);
        assert_eq!(state.token_count, 5_765);
    }

    #[test]
    fn new_command_card_locale_keys_exist_in_both_languages() {
        let english: serde_json::Value =
            serde_json::from_str(include_str!("../../../i18n/en-US.json")).unwrap();
        let chinese: serde_json::Value =
            serde_json::from_str(include_str!("../../../i18n/zh-CN.json")).unwrap();
        for key in [
            "ui.command.card.status",
            "ui.command.card.status.in_progress",
            "ui.command.card.status.queued",
            "ui.command.card.status.completed",
            "ui.command.card.status.awaiting_confirmation",
            "ui.command.card.status.cancelled",
            "ui.command.card.status.failed",
            "ui.command.card.summary",
            "ui.command.card.result",
            "ui.command.card.next",
            "ui.command.card.reason",
            "ui.command.card.where",
            "ui.command.card.result_ready",
            "ui.command.card.working_detail",
            "ui.command.card.queued_detail",
            "ui.clear.confirm.consequence",
            "ui.clear.confirm.detail",
            "ui.clear.awaiting_status",
            "ui.clear.result.cleared",
            "ui.clear.result.cancelled",
            "ui.clear.next.save_failed",
            "ui.command.compact.tokens",
            "ui.command.compact.tokens_value",
            "ui.command.compact.messages",
            "ui.command.compact.strategy",
            "ui.command.compact.summary",
            "ui.command.compact.where",
            "ui.command.compact.finalizing",
            "ui.command.compact.working_detail",
            "ui.command.compact.status",
            "ui.command.compact.finished_status",
            "ui.command.compact.current_tokens",
            "ui.command.category.general",
            "ui.command.category.automation",
        ] {
            for locale in [&english, &chinese] {
                assert!(
                    locale[key].as_str().is_some_and(|text| !text.is_empty()),
                    "missing {key}"
                );
            }
        }
    }
}

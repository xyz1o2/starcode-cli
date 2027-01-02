//! agent -> UI 的流式消息处理。
//!
//! 本文件是**消息分发的骨架**：收到哪种 StreamMessage 就改哪块状态。
//! 具体实现拆在子模块：
//!
//! - [gent_task] —— 后台代理任务的状态更新
//! - [index_shift] —— 条目增删后各类索引表的整体位移
//! - [`model_list`] —— 模型列表状态、缓存预填充与候选集合并
//! - [`tool_result`] —— 工具结果与正文消息

mod agent_task;
mod index_shift;
mod model_list;
mod tool_result;

use agent_task::*;
use index_shift::*;
use tool_result::*;

#[cfg(test)]
mod tests;

/// Stream message handler — processes Agent→UI messages.
///
/// # Message Processing
///
/// This function handles all `StreamMessage` variants from the agent worker.
/// Each message type updates the UI state and may trigger a redraw.
///
/// # Performance Notes
/// - Called from the main UI loop with a time budget (8ms per batch)
/// - Heavy operations (e.g. large tool outputs) should be deferred or truncated
/// - The `rendered_cache` and `virtual_list` are invalidated on content changes
///
/// # Error Handling
/// - 单条流消息处理失败不会结束界面：由事件循环记录日志、在状态栏提示后继续处理后续消息
/// - 只有终端写入失败这类无法继续的错误才向上返回，由调用方决定退出
///
use super::status_helpers::{
    format_running_tool_label, format_tool_name_for_status,
    should_suppress_redundant_result_after_confirmation, truncate_status_detail,
};
use crate::core::i18n;
use crate::runtime::messages::{
    AgentRequest, RuntimeSettingsAcknowledgement, StreamMessage, StreamStartKind,
};
use crate::types::{ChatEntry, ChatEntryType, EntryStatus, StarToolCall, ToolResult};
use crate::ui::app::logic::{emit_status_text, recover_missing_tool_results, save_tool_output};
use crate::ui::state::store::{
    ChatState, QueuedConfirmation, RuntimeSettingsPersistence, ToastKind,
};
use crate::ui::utils::format::{
    format_tool_call, format_tool_result, format_tool_result_with_saved_path,
};
use crate::ui::utils::text::{
    format_elapsed_for_tool, inject_elapsed_into_tool_first_line, sanitize_for_tui,
    should_save_tool_output,
};

pub(crate) use model_list::{
    apply_models_to_state, merge_declared_and_discovered_models, refresh_models_on_entry,
    seed_models_from_disk_cache,
};

/// 只复用该消息指向的末尾流式助手条目；预留位置被占用时改在历史末尾创建。
/// 未登记的消息仍忽略，避免迟到输出凭空创建条目。
fn assistant_stream_target(state: &ChatState, message_id: u64) -> Option<usize> {
    let idx = *state.stream_targets.get(&message_id)?;
    let can_append = state.chat_history.get(idx).is_some_and(|entry| {
        entry.entry_type == ChatEntryType::Assistant
            && idx == state.chat_history.len() - 1
            && entry.is_streaming == Some(true)
    });
    Some(if can_append {
        idx
    } else {
        state.chat_history.len()
    })
}

/// 结束 entry 的 streaming 状态，并冻结 thinking 计时器。
/// 统一处理所有 is_streaming = false 的场景，避免遗漏 reasoning_finished_elapsed_ms。
pub(crate) fn finalize_entry_streaming(state: &mut ChatState, idx: usize) {
    // animation_tick 可能已推进但尚未绘制；从上一份文档取帧，才能停在用户
    // 最后真正看到的字形上，而不是在完成瞬间额外跳一帧。
    let marker = state
        .document_cache
        .as_ref()
        .and_then(|cache| cache.thinking_marker(idx))
        .unwrap_or_else(|| {
            crate::ui::components::common::spinner::get_thinking_marker_frame(state.animation_tick)
        });
    if let Some(entry) = state.chat_history.get_mut(idx) {
        entry.is_streaming = Some(false);
        // 冻结 thinking 计时器：只对有 reasoning 且未冻结的 entry 设置。
        //
        // 计时基准优先用**这个思考块自己的**开始时刻（`reasoning_started_at`）：
        // 回合级的 `processing_started_at` 算的是整轮耗时，一轮里有两个思考块
        // （工具调用前后各一个）时，第二个块会显示出"从回合开始算"的时长 ——
        // 比实际思考时间大得多，而且两个块的耗时一模一样。
        //
        // 恢复的会话等场景没有时钟基准，冻结成 0 会把每块都显示成
        // "Thought for 1s"，所以只有真有基准时才冻结。
        let has_reasoning = entry
            .reasoning_content
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty());
        if has_reasoning && entry.reasoning_finished_marker.is_none() {
            entry.reasoning_finished_marker = Some(marker.to_string());
        }
        if has_reasoning && entry.reasoning_finished_elapsed_ms.is_none() {
            let elapsed = entry
                .reasoning_started_at
                .map(|started| started.elapsed().as_millis())
                .or_else(|| {
                    state
                        .processing_started_at
                        .map(|started| started.elapsed().as_millis())
                });
            if let Some(elapsed) = elapsed {
                entry.reasoning_finished_elapsed_ms = Some(elapsed);
            }
        }
    }
    state.rendered_cache.remove(&idx);
    state.virtual_list.mark_dirty(idx);
    // 注意：**不**丢弃打字机进度。
    //
    // 以前这里 `typewriter.flush(idx)` —— 流一结束就把剩余文字整块弹出来，
    // 屏幕上最后一段是"啪"一下出现的。正确做法是让打字机继续按同样的速率把
    // 剩下的字"落针"完（见 `TypewriterState::advance` 的 settle 分支），
    // 铺满之后进度自然被丢掉，预览回到全文。
}

/// 从仍在执行的工具中选出最后启动的一项，保持状态行的显示标签与 ID 生命周期同步。
fn refresh_current_tool_name(state: &mut ChatState) {
    let active_id = state
        .tool_started_at
        .iter()
        .max_by(|(left_id, left_started), (right_id, right_started)| {
            left_started
                .cmp(right_started)
                .then_with(|| left_id.cmp(right_id))
        })
        .map(|(id, _)| id.as_str());

    state.current_tool_name = active_id.and_then(|id| {
        state.chat_history.iter().rev().find_map(|entry| {
            entry
                .tool_call
                .as_ref()
                .filter(|tool_call| tool_call.id == id)
                .map(|tool_call| tool_call.function.name.clone())
        })
    });
}

/// 将 worker 已确认的 runtime snapshot 作为 UI active 状态的唯一事实来源。
///
/// revision `0` 是兼容旧请求；只要 UI 已发出过 revisioned mutation，就不能让旧消息
/// 倒灌覆盖新请求。对于正常 revision，晚到的 acknowledgement 不会改写更晚的 requested
/// intent，但仍可确认对应 worker 已安装的 active snapshot。
fn apply_runtime_settings_acknowledgement(
    state: &mut ChatState,
    acknowledgement: RuntimeSettingsAcknowledgement,
) {
    let ui_revision = acknowledgement.ui_revision;
    let newest_pending_revision = state
        .pending_runtime_settings
        .back()
        .map(|mutation| mutation.ui_revision);
    let newest_ack_revision = state
        .last_runtime_settings_ack
        .as_ref()
        .map(|ack| ack.ui_revision)
        .unwrap_or(0);

    if (ui_revision == 0 && state.next_runtime_settings_revision > 1)
        || (ui_revision != 0 && ui_revision < newest_ack_revision)
    {
        return;
    }

    let has_later_pending = newest_pending_revision.is_some_and(|revision| revision > ui_revision);
    let fast_transition = state
        .pending_fast_mode_transition
        .as_ref()
        .filter(|transition| transition.ui_revision == ui_revision)
        .cloned();
    if let Some(transition) = fast_transition {
        if matches!(
            acknowledgement.outcome,
            crate::core::context_policy::RuntimeSettingOutcome::Applied
                | crate::core::context_policy::RuntimeSettingOutcome::Degraded
        ) {
            state.fast_mode = transition.enabled;
            state.fast_mode_prev_model = if transition.enabled {
                transition.previous_model
            } else {
                None
            };
        }
        state.pending_fast_mode_transition = None;
    }
    state
        .pending_runtime_settings
        .retain(|pending| pending.ui_revision > ui_revision || pending.ui_revision == 0);
    if has_later_pending {
        return;
    }

    // The worker snapshot is authoritative for active values. Once no newer UI request is
    // pending, it also becomes the displayed requested intent.
    let active = &acknowledgement.snapshot.active;
    state.current_model = active.model.model.clone();
    state.current_provider_id = active
        .model
        .provider_id
        .clone()
        .or_else(|| state.model_provider_map.get(&state.current_model).cloned());
    state.thinking_effort = active.thinking_effort.clone();
    state.context_window_override = active.context_policy.selection.as_fixed();
    state.current_model_supports_thinking = state
        .available_models_info
        .iter()
        .find(|model| {
            model.id == state.current_model
                && (state.current_provider_id.is_none()
                    || model.provider == state.current_provider_id.as_deref().unwrap_or_default())
        })
        .and_then(|model| model.supports_thinking);
    state.confirmed_runtime_settings = Some(acknowledgement.snapshot.clone());

    let persisted_by_worker = matches!(
        acknowledgement.outcome,
        crate::core::context_policy::RuntimeSettingOutcome::Applied
            | crate::core::context_policy::RuntimeSettingOutcome::Degraded
    );
    if persisted_by_worker {
        state.requested_runtime_settings = Some(acknowledgement.snapshot.requested.clone());
    } else if matches!(
        state.runtime_settings_persistence.as_ref(),
        Some(RuntimeSettingsPersistence::Pending { ui_revision: pending_revision })
            if *pending_revision == ui_revision
    ) {
        // Rejected, failed, and superseded mutations never start persistence. Do not leave a
        // local "Pending" marker that could be mistaken for an outstanding file write.
        state.runtime_settings_persistence = None;
    }
    if ui_revision >= newest_ack_revision {
        state.last_runtime_settings_ack = Some(acknowledgement.clone());
    }

    let active_context =
        crate::core::context_policy::format_context_window(active.context_policy.effective_tokens);
    let detail = acknowledgement
        .reason
        .as_deref()
        .or(active.context_policy.reason.as_deref());
    state.current_status_line = Some(match acknowledgement.outcome {
        crate::core::context_policy::RuntimeSettingOutcome::Applied => {
            format!("Runtime settings applied · context {}", active_context)
        }
        crate::core::context_policy::RuntimeSettingOutcome::Degraded => format!(
            "Runtime settings applied with reduced context {}{}",
            active_context,
            detail
                .map(|reason| format!(" · {}", reason))
                .unwrap_or_default()
        ),
        crate::core::context_policy::RuntimeSettingOutcome::Rejected
        | crate::core::context_policy::RuntimeSettingOutcome::Failed => {
            // 模型切换失败要指名道姓，不能只说 "Runtime settings not applied"。
            // 用户刚按下 Enter、切的是哪个模型、为什么没成 —— 三件事必须一次说清，
            // 否则状态栏那一行等于没说话（这正是"切不动"却查不出原因的那一段）。
            //
            // 判据用 worker 自己报回来的两份状态：`requested` 是用户要的，`active`
            // 是真正生效的。模型切换没成时前者停在用户选的那个、后者仍是原来的，
            // 两者不等即说明"没切过去的那个"就是这次失败的标的 —— 比在 UI 侧
            // 另存一份意图可靠，不用担心两边对不上。
            let requested_model = &acknowledgement.snapshot.requested.model;
            let active_model = &acknowledgement.snapshot.active.model;
            let switch_did_not_take = requested_model.model != active_model.model;
            let failed_model = if switch_did_not_take {
                Some(requested_model.model.as_str())
            } else {
                None
            };
            match failed_model {
                Some(model) => format!(
                    "{} · {}",
                    crate::core::i18n::t1("ui.model.switch_failed").replace("{0}", model),
                    detail.unwrap_or("unknown reason"),
                ),
                None => format!(
                    "Runtime settings not applied{}",
                    detail
                        .map(|reason| format!(" · {}", reason))
                        .unwrap_or_default()
                ),
            }
        }
        crate::core::context_policy::RuntimeSettingOutcome::Superseded => {
            "Runtime settings request superseded by a newer update.".to_string()
        }
    });
}

fn apply_runtime_settings_persistence(
    state: &mut ChatState,
    ui_revision: u64,
    error: Option<String>,
) {
    let newest_known_revision = state
        .last_runtime_settings_ack
        .as_ref()
        .map(|ack| ack.ui_revision)
        .unwrap_or(0)
        .max(
            state
                .pending_runtime_settings
                .back()
                .map(|mutation| mutation.ui_revision)
                .unwrap_or(0),
        );
    if ui_revision == 0 || ui_revision < newest_known_revision {
        return;
    }

    state.runtime_settings_persistence = Some(match error {
        Some(reason) => RuntimeSettingsPersistence::Failed {
            ui_revision,
            reason,
        },
        None => RuntimeSettingsPersistence::Saved { ui_revision },
    });
}

use crate::ui::utils::transcript::append_transcript_event;
use std::time::Instant;
use tokio::sync::mpsc;

pub async fn handle_stream_update(
    state: &mut ChatState,
    update: StreamMessage,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<(), Box<dyn std::error::Error>> {
    // 迟到的输出和状态不能复活已终结/取消的回合，也不能清掉新回合的重试提示。
    let progress_id = match &update {
        StreamMessage::Content { message_id, .. }
        | StreamMessage::TextDelta { message_id, .. }
        | StreamMessage::ReasoningDelta { message_id, .. }
        | StreamMessage::Thinking { message_id, .. }
        | StreamMessage::ToolCalls { message_id, .. }
        | StreamMessage::RetryStatus { message_id, .. }
        | StreamMessage::StatusUpdate { message_id, .. } => Some(*message_id),
        _ => None,
    };
    if progress_id.is_some_and(|id| {
        id != 0
            && (state.active_message_id.is_some_and(|active| active != id)
                || state.complete_task_message_ids.contains(&id)
                || state.last_turn_failed
                || state.cancelling_since.is_some())
    }) {
        return Ok(());
    }
    if matches!(&update,
        StreamMessage::Done { message_id } | StreamMessage::Error { message_id, .. }
            if *message_id != 0
                && state.active_message_id.is_some_and(|active| active != *message_id)
    ) {
        return Ok(());
    }
    match update {
        StreamMessage::ReloadTasks => {
            state.task_panel.reload();
        }
        StreamMessage::StatsUpdate {
            au2_compressed,
            token_usage: _,
        } => {
            state.au2_compressed = au2_compressed;
            // Context compression carries an estimate, not a concrete provider response.
            // Keep the latest provider usage and cache telemetry intact.
            append_transcript_event(
                state,
                "stats_update",
                state.active_message_id,
                serde_json::json!({
                    "au2_compressed": state.au2_compressed,
                }),
            );
        }
        StreamMessage::MessageWithdrawal {
            message_id,
            withdrawn,
        } => {
            if let Some(pos) = state
                .steered_user_messages
                .iter()
                .position(|(id, _)| *id == message_id)
            {
                let (_, raw) = state.steered_user_messages.remove(pos);
                if withdrawn {
                    let tag = format!("user-message:{message_id}");
                    let images = if let Some(idx) = state.chat_history.iter().position(|entry| {
                        entry.entry_type == ChatEntryType::User
                            && entry.group_id.as_deref() == Some(tag.as_str())
                    }) {
                        let images = state.chat_history[idx].images.clone();
                        remove_chat_entry_and_shift_indices(state, idx);
                        images
                    } else {
                        raw.images.clone()
                    };
                    state.textarea.move_cursor(tui_textarea::CursorMove::Top);
                    state.textarea.move_cursor(tui_textarea::CursorMove::Head);
                    state.textarea.insert_str(format!("{}\n", raw.text));
                    state.input_intent = crate::types::InputIntent::Literal;
                    crate::ui::events::clipboard_paste::restore_image_attachments(state, images);
                    crate::ui::events::clipboard_paste::sync_input_from_textarea(state);
                    crate::ui::services::suggestions::on_input_changed(state);
                    append_transcript_event(
                        state,
                        "user_withdrawn",
                        Some(message_id),
                        serde_json::json!({}),
                    );
                }
            }
            let message = if withdrawn {
                i18n::t1("ui.withdraw.success")
            } else {
                i18n::t1("ui.withdraw.unavailable")
            };
            state.push_toast(&message, ToastKind::Info);
        }
        StreamMessage::Start { message_id, kind } => {
            // 手动压缩在命令成功入队时就开始显示；同一操作的 Start 保留其计时。
            // 新回合或其他操作不能继承上一次压缩的动画。
            if state.active_message_id != Some(message_id)
                || matches!(&kind, StreamStartKind::UserTurn { .. })
            {
                state.compaction_started_at = None;
            }
            let is_fresh_user_turn = matches!(&kind, StreamStartKind::UserTurn { .. })
                && !state.response_models.contains_key(&message_id);
            if let StreamStartKind::UserTurn { model } = &kind {
                state
                    .steered_user_messages
                    .retain(|(id, _)| *id != message_id);
                state
                    .response_models
                    .entry(message_id)
                    .or_insert_with(|| model.clone());
            }
            if is_fresh_user_turn {
                state.active_retry_status = None;
                state.complete_task_message_ids.remove(&message_id);
                state.auto_continued_message_ids.remove(&message_id);
                state.response_costs.remove(&message_id);
                state.cache_warning_shown.clear();
                // 保留上一回合的 provider 用量与缓存读数作基线：新回合的真实 usage
                // 要等响应结束才回来（agent_tool_process 只在回合末发 StatsUpdate），
                // 若在这里清空，UI 只能退回字符数估算，等真实值一到就出现
                // 「~估算 ↔ 真实」的格式与数值横跳。基线在下次 TokenCount 整体替换。
                // token_count 是流内增量计数，语义不跨回合，仍归零。
                state.token_count = 0;
                // 回合累计口径跟着回合计时一起归零：↓ 计数只统计本回合。
                state.turn_tokens = 0;
            }
            state
                .stream_targets
                .entry(message_id)
                .or_insert(state.chat_history.len());
            state
                .message_start_indices
                .entry(message_id)
                .or_insert(state.chat_history.len());
            state.active_message_id = Some(message_id);
            state.is_processing = true;
            state.is_streaming = true;
            state.processing_started_at = Some(std::time::Instant::now());
            state.last_token_time = Some(std::time::Instant::now());
            state.thinking_started_at = None;
            // 新一轮请求开始：清掉上一轮遗留的思考结束回顾，避免新 spinner 行闪现
            state.thinking_finished = None;
            state.current_tool_name = None;
            // 主回合开始不能把用户正在阅读的详情拉到底；退出时恢复原主会话视口。
            if state.viewing_agent_task_id.is_none() {
                state.auto_follow = true;
                state.show_scroll_to_bottom = false;
            }
            emit_status_text(state, message_id, &i18n::t1("ui.status.start"));
            append_transcript_event(
                state,
                "start",
                Some(message_id),
                serde_json::json!({
                    "kind": match &kind {
                        StreamStartKind::UserTurn { .. } => "user_turn",
                        StreamStartKind::Operation => "operation",
                    },
                    "queued_inputs": state.pending_user_messages.len(),
                }),
            );
        }
        StreamMessage::RestoreCheckpointApplied {
            message_id,
            checkpoint_id,
            summary,
            chat_history: restored_history,
        } => {
            state.chat_history = restored_history;
            state.clear_subagent_state();
            state.stream_targets.clear();
            state.message_start_indices.clear();
            state.tool_started_at.clear();
            state.tool_call_args_cache.clear();
            state.auto_follow = true;
            state
                .chat_list_state
                .select(if state.chat_history.is_empty() {
                    None
                } else {
                    Some(state.chat_history.len() - 1)
                });
            state.active_message_id = Some(message_id);
            emit_status_text(
                state,
                message_id,
                &i18n::t1("ui.status.restore").replace("{id}", &checkpoint_id),
            );
            state.chat_history.push(
                ChatEntry::assistant(
                    i18n::t1("ui.status.restore.summary")
                        .replace("{id}", &checkpoint_id)
                        .replace("{summary}", &summary),
                )
                .with_streaming(false),
            );
            append_transcript_event(
                state,
                "restore_checkpoint",
                Some(message_id),
                serde_json::json!({
                    "checkpoint_id": checkpoint_id,
                    "summary": summary,
                    "restored_entries": state.chat_history.len(),
                }),
            );
        }
        StreamMessage::Content {
            message_id,
            content,
        } => {
            if crate::ui::components::command_feedback::apply_compact_content(
                state, message_id, &content,
            ) {
                state.last_token_time = Some(std::time::Instant::now());
                clear_stale_retry_status(state);
                return Ok(());
            }
            if !content.trim().is_empty() {
                clear_stale_retry_status(state);
            }
            handle_content_message(state, message_id, &content);
        }
        StreamMessage::TextDelta {
            message_id,
            content,
        } => {
            let content = sanitize_for_tui(&content);
            if !content.trim().is_empty() {
                state.last_token_time = Some(std::time::Instant::now());
                clear_stale_retry_status(state);
            }
            if let Some(idx) = assistant_stream_target(state, message_id) {
                state.stream_targets.insert(message_id, idx);
                if idx == state.chat_history.len() {
                    state
                        .chat_history
                        .push(ChatEntry::assistant("").with_streaming(true));
                    state.stream_targets.insert(message_id, idx);
                }
                if idx < state.chat_history.len() {
                    state.chat_history[idx].content.push_str(&content);
                    state.rendered_cache.remove(&idx);
                    state.virtual_list.mark_dirty(idx);
                    // Show scroll-to-bottom indicator when user scrolled up during streaming
                    if !state.auto_follow {
                        state.show_scroll_to_bottom = true;
                    }
                }
            }
        }
        StreamMessage::ReasoningDelta {
            message_id,
            content,
        } => {
            if state
                .active_message_id
                .is_some_and(|active| active != message_id)
                || state.complete_task_message_ids.contains(&message_id)
                || state.last_turn_failed
            {
                return Ok(());
            }
            let content = sanitize_for_tui(&content);
            // Providers may emit an empty reasoning delta as a heartbeat or
            // transition marker. It is not a visible thought and must not
            // create an empty Assistant entry that later renders as `Thought`.
            if content.trim().is_empty() {
                return Ok(());
            }
            state.last_token_time = Some(std::time::Instant::now());
            if !state.is_awaiting_confirmation {
                clear_stale_retry_status(state);
                state.model_wait_started_at = None;
            }
            if let Some(idx) = assistant_stream_target(state, message_id) {
                state.stream_targets.insert(message_id, idx);
                if idx == state.chat_history.len() {
                    state.chat_history.push(
                        ChatEntry::assistant("")
                            .with_streaming(true)
                            .with_reasoning(""),
                    );
                    state.stream_targets.insert(message_id, idx);
                }
                if idx < state.chat_history.len() {
                    let entry = &mut state.chat_history[idx];
                    if entry.reasoning_content.is_none() {
                        entry.reasoning_content = Some(String::new());
                    }
                    if let Some(rc) = &mut entry.reasoning_content {
                        rc.push_str(&content);
                    }
                    // 计时起点：第一次收到这个思考块的正文。
                    if entry.reasoning_started_at.is_none() {
                        entry.reasoning_started_at = Some(std::time::Instant::now());
                    }
                    state.rendered_cache.remove(&idx);
                    state.virtual_list.mark_dirty(idx);
                }
            }
        }
        StreamMessage::Thinking {
            message_id,
            content,
        } => {
            let content = sanitize_for_tui(&content);
            if content.trim().is_empty() {
                return Ok(());
            }
            state.last_token_time = Some(std::time::Instant::now());
            clear_stale_retry_status(state);
            if state.thinking_started_at.is_none() {
                state.thinking_started_at = Some(std::time::Instant::now());
            }
            if let Some(idx) = assistant_stream_target(state, message_id) {
                state.stream_targets.insert(message_id, idx);
                if idx == state.chat_history.len() {
                    state.chat_history.push(
                        ChatEntry::assistant("")
                            .with_streaming(true)
                            .with_reasoning(""),
                    );
                }
                if idx < state.chat_history.len() {
                    let entry = &mut state.chat_history[idx];
                    if entry.reasoning_content.is_none() {
                        entry.reasoning_content = Some(String::new());
                    }
                    if let Some(rc) = &mut entry.reasoning_content {
                        rc.push_str(&content);
                    }
                    // 计时起点：第一次收到这个思考块的正文。
                    if entry.reasoning_started_at.is_none() {
                        entry.reasoning_started_at = Some(std::time::Instant::now());
                    }
                    state.rendered_cache.remove(&idx);
                    state.virtual_list.mark_dirty(idx);
                }
            }
        }
        StreamMessage::AssistantNote {
            message_id,
            content,
        } => {
            let note = content.trim();
            if note.is_empty() {
                return Ok(());
            }
            emit_status_text(state, message_id, note);
            // Warning 是运行期诊断，留在状态行和 transcript 即可；把它追加成
            // assistant 消息会把子代理交接、恢复提示等内部文案混进主回答。
            // Error 仍需持久展示，避免用户错过最终失败原因。
            if note.starts_with("Error:") {
                state
                    .chat_history
                    .push(ChatEntry::assistant(note).with_streaming(false));
            }
            append_transcript_event(
                state,
                "assistant_note",
                Some(message_id),
                serde_json::json!({
                    "content": note,
                }),
            );
        }
        StreamMessage::Trace {
            message_id,
            event,
            payload,
        } => {
            let is_model_phase = matches!(
                event.as_str(),
                "model_request_preparing"
                    | "model_request_started"
                    | "provider_request_started"
                    | "provider_response_headers"
                    | "provider_first_byte"
                    | "model_first_chunk"
                    | "agent_status"
            );
            // 旧回合和低优先级阶段仍留痕，但不能覆盖当前审批或终结性错误。
            if is_model_phase
                && (state
                    .active_message_id
                    .is_some_and(|active| active != message_id)
                    || state.complete_task_message_ids.contains(&message_id)
                    || state.is_awaiting_confirmation
                    || state.cancelling_since.is_some()
                    || state.last_turn_failed)
            {
                append_transcript_event(state, &event, Some(message_id), payload);
                return Ok(());
            }
            match event.as_str() {
                "tool_confirmation_cancelled" => {
                    if let Some(correlation_id) = payload
                        .get("correlation_id")
                        .and_then(|value| value.as_str())
                        .filter(|id| !id.is_empty())
                    {
                        state.cancel_confirmation_by_correlation_id(
                            correlation_id,
                            &i18n::t1("ui.confirm.cancelled_tool_done"),
                        );
                    }
                }
                "model_request_preparing" => {
                    state.model_wait_started_at = None;
                    emit_status_text(state, message_id, &i18n::t1("ui.status.model_prepare"));
                }
                "model_request_started" => {
                    state.model_wait_started_at = Some(Instant::now());
                    let prepare_elapsed_ms = payload
                        .get("prepare_elapsed_ms")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(0);
                    let status = if prepare_elapsed_ms > 0 {
                        i18n::t1("ui.status.model_wait")
                            .replace("{ms}", &prepare_elapsed_ms.to_string())
                    } else {
                        i18n::t1("ui.status.model_wait_no_ms")
                    };
                    emit_status_text(state, message_id, &status);
                }
                "provider_request_started" => {
                    state.model_wait_started_at = Some(Instant::now());
                    emit_status_text(state, message_id, &i18n::t1("ui.status.provider_send"));
                }
                "provider_response_headers" => {
                    let elapsed_ms = payload
                        .get("elapsed_ms")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(0);
                    state.model_wait_started_at = Some(Instant::now());
                    let status = if elapsed_ms > 0 {
                        i18n::t1("ui.status.provider_headers")
                            .replace("{ms}", &elapsed_ms.to_string())
                    } else {
                        i18n::t1("ui.status.provider_headers_no_ms")
                    };
                    emit_status_text(state, message_id, &status);
                }
                "provider_first_byte" => {
                    let elapsed_ms = payload
                        .get("elapsed_ms")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(0);
                    state.model_wait_started_at = Some(Instant::now());
                    let status = if elapsed_ms > 0 {
                        i18n::t1("ui.status.provider_first_byte")
                            .replace("{ms}", &elapsed_ms.to_string())
                    } else {
                        i18n::t1("ui.status.provider_first_byte_no_ms")
                    };
                    emit_status_text(state, message_id, &status);
                }
                "model_first_chunk" => {
                    state.model_wait_started_at = None;
                    // 首事件可能只是心跳；重试要等有效正文、思考或工具调用才算恢复。
                    // 双通道可能晚送首片段通知，只清模型阶段，不抹掉已开始的工具或错误。
                    let model_statuses = [
                        i18n::t1("ui.status.model_prepare"),
                        i18n::t1("ui.status.model_wait"),
                        i18n::t1("ui.status.model_wait_no_ms"),
                        i18n::t1("ui.status.provider_send"),
                        i18n::t1("ui.status.provider_headers"),
                        i18n::t1("ui.status.provider_headers_no_ms"),
                        i18n::t1("ui.status.provider_first_byte"),
                        i18n::t1("ui.status.provider_first_byte_no_ms"),
                        i18n::t1("ui.status.model_ready"),
                        i18n::t1("ui.status.model_ready_no_ms"),
                    ];
                    if state.current_status_line.as_deref().is_some_and(|status| {
                        model_statuses.iter().any(|template| {
                            let prefix = template.split('{').next().unwrap_or(template).trim();
                            !prefix.is_empty() && status.starts_with(prefix)
                        })
                    }) {
                        state.current_status_line = None;
                    }
                }
                "agent_status" => {
                    // Keep the STALL watchdog alive during agent_status events
                    // (e.g. rate-limit cooldown). Without this the watchdog
                    // clears is_processing after 30s even though the agent
                    // is still working.
                    let msg = payload
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    if !msg.is_empty() {
                        state.last_token_time = Some(std::time::Instant::now());
                        if payload.get("phase").and_then(|v| v.as_str()) == Some("llm_retry")
                            && payload.get("status").and_then(|v| v.as_str()) == Some("retrying")
                        {
                            state.active_retry_status = Some(msg.to_string());
                        } else {
                            let status = i18n::t1("ui.status.agent").replace("{msg}", msg);
                            emit_status_text(state, message_id, &status);
                        }
                    }
                }
                "auto_compact" => {
                    // 压缩完成后短暂提示，并将结果留在聊天中供回看。
                    // 不把历史压缩事件作为状态栏的常驻工作状态。
                    if let Some(on) = payload.get("on").and_then(|value| value.as_bool()) {
                        if on {
                            state.push_toast(
                                &i18n::t1("ui.compaction.completed"),
                                ToastKind::Success,
                            );
                            let command_card =
                                crate::ui::components::command_feedback::apply_compact_trace(
                                    state, message_id, &payload,
                                );
                            let tokens_before = payload
                                .get("tokens_before")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            let tokens_after = payload
                                .get("tokens_after")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            let strategy = payload
                                .get("strategy")
                                .and_then(|v| v.as_str())
                                .unwrap_or("compact");
                            let line = if tokens_before > 0 {
                                i18n::t1("ui.compaction.summary")
                                    .replace("{before}", &tokens_before.to_string())
                                    .replace("{after}", &tokens_after.to_string())
                                    .replace("{strategy}", strategy)
                            } else {
                                i18n::t1("ui.compaction.summary_no_tokens")
                                    .replace("{strategy}", strategy)
                            };
                            // 同一行不重复插：Trace 可能对 predictive 与常规压缩
                            // 各发一次，相邻两条一样的提示行只是噪声
                            let dupe = state
                                .chat_history
                                .last()
                                .map(|e| {
                                    e.entry_type == ChatEntryType::Assistant && e.content == line
                                })
                                .unwrap_or(false);
                            if !dupe && !command_card {
                                state
                                    .chat_history
                                    .push(ChatEntry::assistant(&line).with_streaming(false));
                                state.virtual_list.mark_all_dirty();
                            }
                        } else {
                            state.push_toast(&i18n::t1("ui.compaction.disabled"), ToastKind::Info);
                        }
                    }
                }
                _ => {}
            }
            append_transcript_event(state, &event, Some(message_id), payload);
        }
        StreamMessage::ToolCalls {
            message_id,
            tool_calls,
        } => {
            // Get the current associated Assistant message index
            let assistant_idx = match state.stream_targets.get(&message_id).copied() {
                Some(v) => v,
                None => return Ok(()),
            };
            if tool_calls.is_empty() {
                return Ok(());
            }
            clear_stale_retry_status(state);
            // 1. End the current Assistant message's streaming state
            finalize_entry_streaming(state, assistant_idx);
            // 工具行会立刻出现在正文下方；如果此时正文还在打字机“落针”，
            // 屏幕上就是“工具先显示、文字还在慢慢冒”的双行错位。
            // 工具要出现时把上一段正文整段露出，保证两者同步出现。
            state.typewriter.reveal_all(assistant_idx);

            // 2. Append tool calls with individual transition messages
            // This creates: thinking → explain1 → tool1 → explain2 → tool2 → ...
            for tc in tool_calls.iter().cloned() {
                // 只有主流真实工具事件可证明归属；共享 bus 附带的 message_id 不可用。
                state
                    .tool_call_message_ids
                    .insert(tc.id.clone(), message_id);
                // Skip if this tool call already exists (e.g., re-emitted after confirmation)
                let existing_idx = state.chat_history.iter().position(|e| {
                    e.entry_type == ChatEntryType::ToolCall
                        && e.tool_call.as_ref().map(|t| t.id == tc.id).unwrap_or(false)
                });
                if let Some(idx) = existing_idx {
                    // 双通道迟到的开始事件不能把已经收尾的工具重新标成运行中。
                    if matches!(
                        state.chat_history[idx].status,
                        Some(
                            EntryStatus::Success
                                | EntryStatus::Error
                                | EntryStatus::SoftError
                                | EntryStatus::Cancelled
                        )
                    ) {
                        continue;
                    }
                    // Still update tracking state for the existing entry
                    state
                        .tool_started_at
                        .entry(tc.id.clone())
                        .or_insert_with(Instant::now);
                    state
                        .tool_call_args_cache
                        .insert(tc.id.clone(), tc.function.arguments.clone());
                    state.current_tool_name = Some(tc.function.name.clone());
                    // Mark existing entry as streaming again
                    state.chat_history[idx].is_streaming = Some(true);
                    state.rendered_cache.remove(&idx);
                    state.virtual_list.mark_dirty(idx);
                    continue;
                }
                // Add the tool call itself
                state
                    .tool_started_at
                    .entry(tc.id.clone())
                    .or_insert_with(Instant::now);
                state
                    .tool_call_args_cache
                    .insert(tc.id.clone(), tc.function.arguments.clone());
                // Track current tool name for spinner display
                state.current_tool_name = Some(tc.function.name.clone());
                state.chat_history.push(
                    ChatEntry::tool_call(format_tool_call(&tc), tc.clone()).with_streaming(true),
                );
                // 状态更新：Running {tool}
                emit_status_text(
                    state,
                    message_id,
                    &format!(
                        "Running {}",
                        format_running_tool_label(state, &tc.id, &tc.function.name),
                    ),
                );
                append_transcript_event(
                    state,
                    "tool_call",
                    Some(message_id),
                    serde_json::json!({
                        "tool_call_id": tc.id,
                        "name": tc.function.name,
                        "arguments": tc.function.arguments,
                    }),
                );
            }
            // 3. Update stream_targets to point to the next position
            // This way, when the next Content message arrives, it will create a new Assistant Entry because idx == len
            state
                .stream_targets
                .insert(message_id, state.chat_history.len());
            // Auto-scroll to bottom
            if state.auto_follow {
                state
                    .chat_list_state
                    .select(Some(state.chat_history.len().saturating_sub(1)));
            }
        }
        StreamMessage::ToolResult {
            message_id,
            tool_call,
            tool_result,
        } => {
            handle_tool_result_message(state, message_id, tool_call, tool_result);
        }
        StreamMessage::ToolOutput {
            message_id,
            tool_call_id,
            output,
        } => {
            let output = sanitize_for_tui(&output);
            let start_idx = state
                .message_start_indices
                .get(&message_id)
                .copied()
                .unwrap_or(0);
            // Search backwards for matching tool call
            let search_end_idx = state.chat_history.len();
            let mut found: Option<usize> = None;
            for i in (start_idx..search_end_idx).rev() {
                let e = &state.chat_history[i];
                if e.entry_type == ChatEntryType::ToolCall {
                    if let Some(tc) = &e.tool_call {
                        // Check if id matches OR name matches (since we passed name as id)
                        if tc.id == tool_call_id || tc.function.name == tool_call_id {
                            found = Some(i);
                            break;
                        }
                    }
                }
            }
            if let Some(idx) = found {
                let active_tool_id = state.chat_history[idx]
                    .tool_call
                    .as_ref()
                    .map(|tool_call| tool_call.id.as_str());
                // 仅已登记工具的真实进度可以维持请求存活；迟到的输出不能掩盖完成后的停滞。
                if active_tool_id
                    .is_some_and(|active_id| state.tool_started_at.contains_key(active_id))
                {
                    state.last_token_time = Some(Instant::now());
                }
                // 更新流式状态和缓存（不再往 ToolCall 的 content 追加输出，避免与 ToolResult 重复）
                state.rendered_cache.remove(&idx);
                state.virtual_list.mark_dirty(idx);

                if let Some(tc) = state.chat_history[idx].tool_call.as_ref() {
                    let detail = output
                        .lines()
                        .rev()
                        .find(|line| !line.trim().is_empty())
                        .unwrap_or_else(|| output.trim());

                    if !detail.trim().is_empty() {
                        let tool_label =
                            format_running_tool_label(state, &tc.id, &tc.function.name);
                        let status = format!(
                            "Running {} · {}",
                            tool_label,
                            truncate_status_detail(detail.trim(), 90),
                        );
                        emit_status_text(state, message_id, &status);
                    }
                }
            }
        }
        StreamMessage::TokenCount {
            message_id,
            tokens,
            usage,
        } => {
            // 终态之后的 drain/重复 chunk 不属于新的 provider 响应，不能污染显示或再次计费。
            if state.complete_task_message_ids.contains(&message_id) {
                return Ok(());
            }

            state.token_count = tokens;
            if let Some(ref u) = usage {
                // 回合累计（`↓ Xk tokens`）：一条 StatsUpdate 就是一次真实
                // provider 响应，逐响应累加；不能拿 token_usage 整体替换盖过来——
                // 那个只是最近一次响应的上下文口径。
                state.turn_tokens = state.turn_tokens.saturating_add(u.total_tokens);
                // 每个 TokenCount 带的是一次具体 provider 响应，必须整体替换。
                // 不能将工具循环中不同模型调用的 prompt/completion/cache 字段拼成一条。
                state.token_usage = Some(u.clone());
                // 当前响应未明确报告缓存计数时，不能保留上一响应的数字。
                state.cache_read_tokens = 0;
                state.cache_creation_tokens = 0;
                if u.cache_telemetry_reported {
                    state.cache_read_tokens = u.cache_read_tokens as u64;
                    state.cache_creation_tokens = u.cache_creation_tokens as u64;
                }

                // 显示的是最近一次响应；费用则必须累计同一逻辑请求的每次真实 provider 响应。
                let model = state
                    .response_models
                    .get(&message_id)
                    .map(String::as_str)
                    .unwrap_or(state.current_model.as_str());
                // 未知模型没有可靠单价时返回 None：不累加、不编造金额，
                // 界面费用显示按「没有已计价响应」处理（/cost 显示 unavailable），
                // 并记下模型名让 /cost 提示用户去 model-pricing.json 配置单价。
                if let Some(response_cost) = crate::ui::utils::cost::compute_response_cost(u, model)
                {
                    *state.response_costs.entry(message_id).or_insert(0.0) += response_cost;
                } else if !model.trim().is_empty()
                    && !state.unpriced_models.iter().any(|known| known == model)
                {
                    state.unpriced_models.push(model.to_string());
                }

                // 只有具备明确来源的缓存遥测才能触发提示；缺失字段的零值不表示缓存未命中。
                if u.cache_telemetry_reported {
                    let detector = crate::agent::cache_warning::CacheWarningDetector::new();
                    if let Some(warning) = detector.warning_for_usage(u) {
                        let warning_key = (message_id, warning.warning_type);
                        if state.cache_warning_shown.insert(warning_key) {
                            state.push_toast(&warning.message, ToastKind::Warning);
                        }
                    }
                }
            }
        }
        StreamMessage::SessionRestoreFinished(result) => {
            crate::ui::services::session_restore::finish(state, result);
        }
        StreamMessage::Done { message_id } => {
            handle_done_message(state, agent_tx, message_id).await?
        }
        StreamMessage::Error { message_id, error } => {
            handle_error_message(state, agent_tx, message_id, error).await?
        }
        StreamMessage::ModelsList {
            models,
            cache_age_secs,
        } => {
            apply_models_to_state(state, &models, cache_age_secs);
            if let Some(pid) = state.pending_model_provider.take() {
                let remembered_model = state.pending_provider_selected_model.take();

                if let Some(model) = remembered_model
                    .filter(|model| models.iter().any(|m| m.id == *model && m.provider == pid))
                {
                    let provider_id = state
                        .model_provider_map
                        .get(&model)
                        .cloned()
                        .or_else(|| Some(pid.clone()));
                    let _ = crate::ui::events::input::request_runtime_model_change(
                        state,
                        model,
                        provider_id,
                        agent_tx,
                    )
                    .await;
                } else {
                    state.current_provider_id = Some(pid.clone());
                    state.current_model.clear();
                    emit_status_text(
                        state,
                        0,
                        &i18n::t1("ui.status.provider.awaiting_model").replace("{provider}", &pid),
                    );
                }
            }
            state.awaiting_models = false;
            state.awaiting_models_since = None;
            // 自动开面板前先确认用户没有在别处输入。
            //
            // 此前只要模型列表回来了就无条件 open_palette(Model)，会把用户正填的
            // API Key 输入框（Modal::InputModal）从栈顶顶掉却不走 exit_input_modal：
            // 面板画出来了，但 handle_modal_key 见到 show_input_modal 就让位，
            // handle_input_modal 继续吞掉所有按键 —— 「面板看得见、却什么都按不动」。
            // 同理，已开着 Provider 页时也不该被异步响应换成 Model 页。
            //
            // 刻意**不**用 `KeyContext::is_exclusive()`：它把建议浮层也算成遮挡层，
            // 而打 `/model` 时命令补全浮层必然是开着的，会把正常流程一起挡掉。
            // `is_dialog()` 只认真正占屏幕的对话框：模态栈上的窗口、输入框、工具审批。
            let user_is_elsewhere =
                crate::ui::events::key_context::KeyContext::of(state).is_dialog();
            // If Palette is open in Model mode, refresh the list
            if state.is_palette_open()
                && matches!(
                    state.palette_mode,
                    crate::ui::state::palette::PaletteMode::Model
                )
            {
                state.selected_palette_index =
                    crate::ui::components::palette::model_selection_index(state);
            }
            // Fallback: models arrived, open palette in Model mode for selection.
            // 只在确实没有可用模型时才代开 —— 启动时的 ListModels 预取
            //（runtime/mod.rs 起始段）也会让模型列表到达，配置好的会话不能因此
            // 每次启动都弹模型选择面板；provider 切换路径（上方）会把
            // current_model 清空等用户选型，那才是这个 fallback 该服务的场景。
            else if !state.available_models.is_empty()
                && state.current_model.is_empty()
                && !user_is_elsewhere
            {
                state.palette_history.clear();
                state.open_palette(crate::ui::state::palette::PaletteMode::Model);
                state.selected_palette_index =
                    crate::ui::components::palette::model_selection_index(state);
                state.palette_filter.clear();
            }
        }
        StreamMessage::ModelsError(err) => {
            state.awaiting_models = false;
            state.awaiting_models_since = None;
            state.chat_history.push(
                ChatEntry::assistant(i18n::t1("ui.status.error").replace("{error}", &err))
                    .with_streaming(false),
            );
            emit_status_text(
                state,
                0,
                &i18n::t1("ui.status.error").replace("{error}", &err),
            );
        }
        StreamMessage::McpStatus { ready, error } => {
            state.mcp_ready = ready;
            if let Some(e) = error.as_deref() {
                emit_status_text(state, 0, &i18n::t1("ui.status.error").replace("{error}", e));
            }
        }
        StreamMessage::McpServers(_) => {}
        StreamMessage::McpTools {
            server: _,
            tools: _,
        } => {}
        StreamMessage::PluginOpResult { message } => {
            // 插件市场后台操作完成：清 pending、回填消息并刷新列表。
            // 批量安装时聚合进度（批量安装的逐项状态）：
            // 每个结果计一次进度，全部完成才刷新列表
            state.plugin_op_pending = false;
            state.plugin_loading = false;
            if state.plugin_batch_total > 0 {
                state.plugin_batch_done += 1;
                let done = state.plugin_batch_done;
                let total = state.plugin_batch_total;
                let last = message.unwrap_or_default();
                if done >= total {
                    state.plugin_batch_total = 0;
                    state.plugin_batch_done = 0;
                    state.plugin_message = Some(format!(
                        "Batch install finished ({}/{}). Last: {}",
                        done, total, last
                    ));
                } else {
                    state.plugin_message =
                        Some(format!("Installing {}/{}... ({})", done, total, last));
                    return Ok(());
                }
            } else if let Some(m) = message {
                state.plugin_message = Some(m);
            }
            state.plugin_selected.clear();
            state.reload_plugins_state().await;
        }
        StreamMessage::GlobalSearchResults {
            request_id,
            results,
            truncated,
        } => {
            // 只允许仍处于前台且请求 ID 匹配的弹窗消费结果。
            if matches!(
                state.top_modal(),
                Some(crate::ui::state::modal::Modal::GlobalSearch)
            ) {
                state
                    .global_search_state
                    .apply_results(request_id, results, truncated);
            }
        }
        StreamMessage::NoteGenerated {
            message_id: _,
            kind,
            content,
        } => {
            // /summary、/recap 旁路生成结果：作为独立助手条目展示（不进入主上下文）
            state.active_retry_status = None;
            state.current_status_line = None;
            state.is_processing = false;
            let note = content.trim();
            if note.is_empty() {
                return Ok(());
            }
            let entry = if note.starts_with("") {
                note.to_string()
            } else {
                format!("**{}**\n\n{}", kind.label(), note)
            };
            state
                .chat_history
                .push(ChatEntry::assistant(entry).with_streaming(false));
        }
        StreamMessage::ConfiguredProviders(ids) => {
            state.configured_providers = ids.into_iter().collect();
            // 顺手算出"没填密钥"的那批。必须现算：key 可能来自环境变量，也可能
            // 刚在 provider 表单里补上，存成配置里的字段会立刻过期。
            //
            // 读盘失败时退化成"全都算有凭证"—— 那只是少一个标记，不能反过来把
            // 所有 provider 都标成缺密钥、让用户以为配置全坏了。
            let store = crate::core::config::provider_store::ProviderStore::new();
            state.keyless_providers = match store.load().await {
                Ok(config) => state
                    .configured_providers
                    .iter()
                    .filter(|id| {
                        !crate::core::config::providers::provider_has_usable_credentials(
                            id,
                            config.providers.get(id.as_str()),
                        )
                    })
                    .cloned()
                    .collect(),
                Err(_) => Vec::new(),
            };
        }
        StreamMessage::AgentTeamUpdate(members) => {
            // 隐式 team 快照（/list-agents 列 live teammates）。
            // None = hub 缺席 → 清空快照；Some = 全量刷新。
            state.agent_team_snapshot = members;
        }
        StreamMessage::CurrentModelChanged { model, provider_id } => {
            // Legacy startup/provider-listing notifications cannot overwrite a newer
            // revisioned UI request or the worker-confirmed runtime snapshot.
            if state.next_runtime_settings_revision > 1
                || !state.pending_runtime_settings.is_empty()
                || state.confirmed_runtime_settings.is_some()
            {
                return Ok(());
            }
            state.current_model = model;
            state.current_provider_id =
                provider_id.or_else(|| state.model_provider_map.get(&state.current_model).cloned());
            // 从可用模型列表中查找当前模型是否支持 thinking
            state.current_model_supports_thinking = state
                .available_models_info
                .iter()
                .find(|m| m.id == state.current_model)
                .and_then(|m| m.supports_thinking);
        }
        StreamMessage::RuntimeSettingsAcknowledged(acknowledgement) => {
            apply_runtime_settings_acknowledgement(state, acknowledgement);
        }
        StreamMessage::RuntimeSettingsPersistenceCompleted { ui_revision, error } => {
            apply_runtime_settings_persistence(state, ui_revision, error);
        }
        StreamMessage::ToolApprovalRecorded {
            correlation_id,
            originating_tool_call_id: _,
            persisted,
            requested_persist,
            error,
        } => {
            if let Some(idx) = state.chat_history.iter().position(|entry| {
                entry.confirmation_correlation_id.as_deref() == Some(correlation_id.as_str())
            }) {
                if let Some(confirmation) = state.chat_history[idx].confirmation.as_mut() {
                    if requested_persist {
                        confirmation.outcome_state = if persisted {
                            crate::types::ConfirmationOutcomeState::Persisted
                        } else {
                            crate::types::ConfirmationOutcomeState::PersistFailed
                        };
                        confirmation.outcome = Some(if persisted {
                            i18n::t1("ui.confirm.outcome.persisted")
                        } else {
                            i18n::t1("ui.confirm.outcome.persist_failed").replace(
                                "{error}",
                                error.as_deref().unwrap_or("unknown persistence error"),
                            )
                        });
                    }
                }
                state.rendered_cache.remove(&idx);
                state.virtual_list.mark_dirty(idx);
            }
        }
        StreamMessage::SandboxSession(session) => {
            state.sandbox_enabled = session.enabled();
            state.sandbox_session = Some(session);
        }
        StreamMessage::ApprovalModeChanged { mode } => {
            state.approval_mode = mode.clone();
            let mode_name = match mode {
                crate::types::ApprovalMode::Default => i18n::t1("ui.mode.default"),
                crate::types::ApprovalMode::AcceptEdits => i18n::t1("ui.mode.accept_edits"),
                crate::types::ApprovalMode::Plan => i18n::t1("ui.mode.plan"),
                crate::types::ApprovalMode::BypassPermissions => i18n::t1("ui.mode.bypass"),
                crate::types::ApprovalMode::DontAsk => i18n::t1("ui.mode.dont_ask"),
                crate::types::ApprovalMode::Auto => i18n::t1("ui.mode.auto"),
            };
            // 这里**不再**往 chat_history 推一条 assistant 条目。
            //
            // 之前推的那条是 `"...changed to: " + mode_name + mode_desc`，而
            // `mode_desc` 本身又以 "Build mode: " 开头，于是渲染出来是
            // `...changed to: BuildBuild mode: confirm dangerous actions; ...`
            // —— 模式名重复，且整条近 80 字符，压在欢迎抬头下面很占版面。
            //
            // 模式是持续状态而不是一次对话，底部状态栏已经一直在显示它
            // （见下面的 emit_status_text），聊天区再留一条纯属重复。
            emit_status_text(
                state,
                0,
                &i18n::t1("ui.status.approval.current").replace("{name}", &mode_name),
            );
        }
        StreamMessage::UpdateGitStatus { cwd, status } => {
            // 发送前检查不够：旧消息可能在 `/cd` 完成前已入队，消费时再校验。
            if cwd == *crate::core::utils::paths::current_dir_cached() {
                let status = status.trim();
                if status.is_empty() {
                    state.git_branch = None;
                    state.git_status = None;
                } else {
                    state.git_branch = Some(status.to_string());
                    state.git_status = Some(status.to_string());
                }
            }
        }
        StreamMessage::ToolConfirmationRequest {
            message_id,
            tool_call_id,
            originating_tool_call_id,
            confirmation,
        } => {
            let mut confirmation = confirmation;
            // 旧式/外部畸形提问在 bridge 中已拒绝；历史失败卡不是用户答复，
            // 还必须通知真实 waiter 收手，否则它会永远等一个不可操作的请求。
            if matches!(
                confirmation.operation_type,
                crate::types::ConfirmationType::AskUserQuestion
            ) && confirmation.outcome_state == crate::types::ConfirmationOutcomeState::Rejected
                && state
                    .cancelled_confirmation_ids
                    .insert(tool_call_id.clone())
            {
                let _ = agent_tx
                    .send(AgentRequest::ConfirmTool {
                        tool_call_id: tool_call_id.clone(),
                        outcome: crate::types::ToolConfirmationOutcome::Cancel,
                        feedback: confirmation.outcome.clone(),
                    })
                    .await;
            }
            if confirmation.outcome.is_none() {
                let already_cancelled = state.cancelled_confirmation_ids.contains(&tool_call_id);
                let tool_finished = originating_tool_call_id.as_deref().is_some_and(|origin| {
                    state
                        .tool_call_message_ids
                        .get(origin)
                        .is_some_and(|id| state.complete_task_message_ids.contains(id))
                        || state.chat_history.iter().any(|entry| {
                            entry.entry_type == ChatEntryType::ToolResult
                                && entry
                                    .tool_call
                                    .as_ref()
                                    .is_some_and(|call| call.id == origin)
                        })
                });
                if already_cancelled || tool_finished {
                    confirmation.outcome = Some(i18n::t1("ui.confirm.cancelled_tool_done"));
                    confirmation.outcome_state = crate::types::ConfirmationOutcomeState::Cancelled;
                    state
                        .cancelled_confirmation_ids
                        .insert(tool_call_id.clone());
                    if !already_cancelled {
                        let _ = agent_tx
                            .send(AgentRequest::ConfirmTool {
                                tool_call_id: tool_call_id.clone(),
                                outcome: crate::types::ToolConfirmationOutcome::Cancel,
                                feedback: None,
                            })
                            .await;
                    }
                }
            }
            let awaiting = confirmation.outcome.is_none();
            let is_ask = matches!(
                confirmation.operation_type,
                crate::types::ConfirmationType::AskUserQuestion
            );
            // 并发确认按 FIFO 排队。保留当前用户正在查看和编辑的卡片，
            // 否则新请求会重置选择/反馈，使 2/3 看起来像是没有生效。
            let has_active_confirmation = awaiting && state.is_awaiting_confirmation;
            let idx = state.chat_history.len();
            let mut entry = ChatEntry::new(ChatEntryType::ToolConfirmation, String::new())
                .with_confirmation(confirmation)
                .with_streaming(false);
            entry.confirmation_correlation_id = Some(tool_call_id.clone());
            if has_active_confirmation {
                if let Some(pending) = entry.confirmation.as_mut() {
                    pending.outcome = Some(i18n::t1("ui.confirm.queued"));
                    pending.outcome_state = crate::types::ConfirmationOutcomeState::Queued;
                }
            }
            state.chat_history.push(entry);
            if has_active_confirmation {
                state.auto_follow = false;
                state
                    .pending_confirmation_queue
                    .push_back(QueuedConfirmation {
                        entry_idx: idx,
                        message_id,
                        tool_call_id,
                        originating_tool_call_id,
                        is_ask,
                    });
                state.rendered_cache.remove(&idx);
                state.virtual_list.mark_dirty(idx);
            } else if awaiting {
                // 确认卡在主历史中，先退出代理详情，避免不可见的卡片接收确认键。
                state.exit_teammate_view();
                state.bg_agent_selection = None;
                state.auto_follow = true;
                state.show_scroll_to_bottom = false;
                state.pending_confirmation_entry_idx = Some(idx);
                state.pending_message_id = Some(message_id);
                state.is_awaiting_confirmation = true;
                state.pending_tool_call_id = Some(tool_call_id);
                state.pending_confirmation_originating_id = originating_tool_call_id;
                state.confirmation_feedback_mode = false;
                state.pending_confirmation_feedback.clear();
                state.pending_confirmation_choice = if is_ask {
                    0 // 0-based: first option
                } else {
                    1 // 1-based: "Allow once" is option 1
                };
                state.ensure_permission_modal();
            } else if !state.is_awaiting_confirmation {
                state.pending_confirmation_entry_idx = Some(idx);
                state.pending_message_id = Some(message_id);
                state.pending_tool_call_id = None;
                state.pending_confirmation_originating_id = None;
                state.pending_confirmation_choice = 0;
            }

            // 仅 active 卡接收焦点，排队请求不能抢走用户正在阅读的视口。
            if !has_active_confirmation && (awaiting || !state.is_awaiting_confirmation) {
                state.chat_list_state.select(Some(idx));
            }
            if state.auto_follow {
                // Force scroll to bottom calculation in next render
            }
        }
        StreamMessage::RetryStatus { status, .. } => {
            if !state.is_awaiting_confirmation && !status.trim().is_empty() {
                state.active_retry_status = Some(status);
                state.last_token_time = Some(Instant::now());
            }
        }
        StreamMessage::StatusUpdate {
            message_id: _,
            status,
        } => {
            state.current_status_line = Some(status);
            // 状态更新即 worker 存活信号：流式退避重试等待最长可达数十秒，
            // 只有这一行状态在动（agent_status 走的是 Trace 路径已经喂过
            // 看门狗；StatusUpdate 此前没有）。不刷新的话 STALL 看门狗会在
            // 30s 处把重试等待误判成无响应并提前收场。
            state.last_token_time = Some(std::time::Instant::now());
        }
        StreamMessage::AgentTaskUpdate {
            message_id: _,
            originating_tool_call_id,
            task_id,
            agent_type,
            description,
            status,
            tool_use_count,
            tokens,
            is_async,
            is_resolved,
            is_error,
            last_tool_info,
            name,
            task_description,
            duration_ms,
            new_sub_entries,
            sub_entries_is_snapshot,
            handoff_summary,
        } => {
            let encoded_identity = new_sub_entries
                .iter()
                .find_map(|entry| decode_agent_run_identity(&entry.content))
                .or_else(|| {
                    task_description
                        .as_deref()
                        .and_then(decode_agent_run_identity)
                })
                .or_else(|| decode_agent_run_identity(&description))
                .or_else(|| {
                    state.chat_history.iter().rev().find_map(|entry| {
                        entry
                            .agent_task_description
                            .as_deref()
                            .and_then(decode_agent_run_identity)
                    })
                });
            let cleaned_task_description =
                task_description.as_deref().map(strip_agent_run_identity);
            if let Some(call_id) = originating_tool_call_id {
                agent_task::bind_agent_tool_call(state, &call_id, &task_id);
            } else if let Some(encoded) = encoded_identity.as_ref() {
                if !encoded.tool_call_id.is_empty() {
                    agent_task::bind_agent_tool_call(state, &encoded.tool_call_id, &task_id);
                }
            }
            handle_agent_task_update(
                state,
                AgentTaskUpdateArgs {
                    task_id,
                    agent_type,
                    description,
                    status,
                    tool_use_count,
                    tokens,
                    is_async,
                    is_resolved,
                    is_error,
                    last_tool_info,
                    name,
                    task_description: cleaned_task_description,
                    duration_ms,
                    new_sub_entries,
                    sub_entries_is_snapshot,
                    handoff_summary,
                },
            );
        }
        StreamMessage::BackgroundAgentLifecycleResult {
            task_id,
            action,
            result,
        } => {
            if action == "close" && result.is_ok() {
                state.bg_agent_selection = None;
                state.closed_subagent_tasks.insert(task_id.clone());
                if state.viewing_agent_task_id.as_deref() == Some(task_id.as_str()) {
                    state.exit_teammate_view();
                }
            }
            match result {
                Ok(detail) => {
                    state.push_toast(
                        &format!("{action} {task_id}: {detail}"),
                        crate::ui::state::store::ToastKind::Info,
                    );
                }
                Err(error) => {
                    state.push_toast(
                        &format!("{action} {task_id} failed: {error}"),
                        crate::ui::state::store::ToastKind::Error,
                    );
                }
            }
        }
        StreamMessage::BackgroundAgentStopResult { task_id, result } => {
            let (message, kind) = match result {
                Ok(true) => (
                    crate::core::i18n::t1("agent.stop.requested"),
                    crate::ui::state::store::ToastKind::Info,
                ),
                Ok(false) => (
                    crate::core::i18n::t1("agent.stop.not_cancellable"),
                    crate::ui::state::store::ToastKind::Info,
                ),
                Err(error) => (
                    crate::core::i18n::t1("agent.stop.failed").replace("{error}", &error),
                    crate::ui::state::store::ToastKind::Error,
                ),
            };
            state.push_toast(&message.replace("{task}", &task_id), kind);
        }
    }
    Ok(())
}

/// 同一批并发 Agent 的归组时间窗。
///
/// 把同一条 assistant 消息里的多个 Agent tool_use 合并成
/// 一个 group 渲染；这里用「相邻启动」近似「同一批并发」。
const AGENT_GROUP_WINDOW_MS: i64 = 3000;

/// 从兼容字段中恢复通知身份。旧消息没有这些标记时返回 None，行为不变。
fn decode_agent_run_identity(text: &str) -> Option<AgentRunIdentity> {
    let marker = "\u{2063}starcode-run-identity:";
    let marker_start = text.find(marker)?;
    let rest = &text[marker_start + marker.len()..];
    let end = rest.find('\u{2064}')?;
    let encoded = &rest[..end];
    let bytes = encoded
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let hex = std::str::from_utf8(pair).ok()?;
            u8::from_str_radix(hex, 16).ok()
        })
        .collect::<Option<Vec<_>>>()?;
    let json = std::str::from_utf8(&bytes).ok()?;
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let tool_call_id = value
        .get("originating_tool_call_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    Some(AgentRunIdentity { tool_call_id })
}

struct AgentRunIdentity {
    tool_call_id: String,
}

fn strip_agent_run_identity(text: &str) -> String {
    let marker = "\u{2063}starcode-run-identity:";
    let Some(marker_start) = text.find(marker) else {
        return text.to_string();
    };
    let rest_start = marker_start + marker.len();
    let rest = &text[rest_start..];
    let Some(end) = rest.find('\u{2064}') else {
        return text.to_string();
    };
    let mut cleaned = String::with_capacity(text.len());
    cleaned.push_str(&text[..marker_start]);
    cleaned.push_str(&rest[end + '\u{2064}'.len_utf8()..]);
    cleaned
}

/// 一次 Agent 进度更新的全部字段（原先是 12 个位置参数）
pub(crate) struct AgentTaskUpdateArgs {
    pub task_id: String,
    pub agent_type: String,
    pub description: String,
    pub status: crate::types::AgentTaskStatus,
    pub tool_use_count: u32,
    pub tokens: u32,
    pub is_async: bool,
    pub is_resolved: bool,
    pub is_error: bool,
    pub last_tool_info: Option<String>,
    pub name: Option<String>,
    pub task_description: Option<String>,
    pub duration_ms: Option<u64>,
    pub new_sub_entries: Vec<crate::types::ChatEntry>,
    pub sub_entries_is_snapshot: bool,
    pub handoff_summary: Option<String>,
}

async fn handle_done_message(
    state: &mut ChatState,
    agent_tx: &mpsc::Sender<AgentRequest>,
    message_id: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    if state.complete_task_message_ids.contains(&message_id) {
        return Ok(());
    }

    crate::utils::logging::append_debug_log_line(&format!(
        "[DEBUG] StreamHandler: Received Done message (message_id={})",
        message_id
    ));
    recover_missing_tool_results(state, message_id, "stream_done");
    let assistant_idx = state.stream_targets.get(&message_id).copied();
    // 这一轮正常收尾，Esc 重发的判据随之作废。
    state.last_turn_failed = false;

    let cancelling_graceful = state
        .cancelling_since
        .map(|t| t.elapsed() < std::time::Duration::from_millis(1500))
        .unwrap_or(false);

    if let Some(idx) = assistant_idx {
        if idx < state.chat_history.len()
            && state.chat_history[idx].entry_type == ChatEntryType::Assistant
            && !cancelling_graceful
        {
            finalize_entry_streaming(state, idx);
        }
    }
    let start_idx = state
        .message_start_indices
        .get(&message_id)
        .copied()
        .unwrap_or(0);
    let has_tools = assistant_idx
        .map(|ai| {
            let end = ai.min(state.chat_history.len());
            (start_idx, end)
        })
        .is_some_and(|(s, e)| {
            // 回合进行中历史被截断时 start_idx 可能越过末尾；按无工具处理，
            // 不能让 `chat_history[s..e]` 的切片越界把界面带崩。
            s < e
                && state.chat_history[s..e].iter().any(|ce| {
                    ce.entry_type == ChatEntryType::ToolCall
                        || ce.entry_type == ChatEntryType::ToolResult
                })
        });
    let assistant_empty = assistant_idx
        .and_then(|idx| state.chat_history.get(idx))
        .map(|ce| ce.content.trim().is_empty())
        .unwrap_or(true);
    // Auto-continue keeps the same message ID, so this logical request retains its cost and model.
    let can_auto_continue = state.pending_session_restore.is_none()
        && state.auto_continue_enabled
        && state.auto_continue_remaining > 0
        && has_tools
        && !state.auto_continued_message_ids.contains(&message_id);
    if can_auto_continue && !cancelling_graceful {
        state.active_retry_status = None;
        state.auto_continue_remaining = state.auto_continue_remaining.saturating_sub(1);
        state.auto_continued_message_ids.insert(message_id);
        if let Some(idx) = assistant_idx {
            if idx < state.chat_history.len() {
                state.chat_history[idx].is_streaming = Some(true);
            }
        }
        state.is_processing = true;
        state.is_streaming = true;
        state.active_message_id = Some(message_id);

        let continue_msg = i18n::t1("ui.status.continue");
        state
            .chat_history
            .push(ChatEntry::assistant(format!("⟳ {}", continue_msg)).with_streaming(false));
        emit_status_text(state, message_id, &continue_msg);
        append_transcript_event(
            state,
            "auto_continue",
            Some(message_id),
            serde_json::json!({
                "remaining": state.auto_continue_remaining,
                "has_tools": has_tools,
                "assistant_empty": assistant_empty,
            }),
        );
        let _ = agent_tx
            .send(AgentRequest::SendMessage {
                message_id,
                message: i18n::t1("agent.auto_continue.prompt"),
            })
            .await;
        return Ok(());
    }

    if let Some(idx) = assistant_idx {
        if idx < state.chat_history.len() {
            if !cancelling_graceful {
                state.chat_history[idx].is_streaming = Some(false);
            }
            state.rendered_cache.remove(&idx);
            state.last_rendered_stream_key.remove(&idx);
            state.virtual_list.mark_dirty(idx);
        }
    }
    settle_response_cost(state, message_id, assistant_idx);
    cancel_terminal_confirmations(state, agent_tx, message_id).await;
    finish_terminal_stream(state, message_id, cancelling_graceful);
    let command_card_finished =
        crate::ui::components::command_feedback::finish_async_command(state, message_id);
    if !cancelling_graceful && !command_card_finished {
        state.current_status_line = Some("Done".to_string());
    }

    if let Some(idx) = assistant_idx.filter(|&idx| idx < state.chat_history.len()) {
        let content = &state.chat_history[idx].content;
        state.last_code_block_content = extract_last_code_block(content);
    }

    append_transcript_event(
        state,
        "done",
        Some(message_id),
        serde_json::json!({
            "auto_continued": false,
        }),
    );
    dequeue_pending_user_input(state, agent_tx).await
}

/// 共享总线也承载仍有效的后台审批；只拒绝有主工具归属证据的等待项。
async fn cancel_terminal_confirmations(
    state: &mut ChatState,
    agent_tx: &mpsc::Sender<AgentRequest>,
    message_id: u64,
) {
    let ids =
        state.cancel_confirmations_for_message(message_id, &i18n::t1("ui.confirm.cancelled_turn"));
    for tool_call_id in ids {
        let _ = agent_tx
            .send(AgentRequest::ConfirmTool {
                tool_call_id,
                outcome: crate::types::ToolConfirmationOutcome::Cancel,
                feedback: None,
            })
            .await;
    }
}

/// 终态状态仅允许结算一次；错误和完成路径共享清理逻辑。
fn finish_terminal_stream(state: &mut ChatState, message_id: u64, cancelling_graceful: bool) {
    state.active_retry_status = None;
    state.is_processing = false;
    state.current_tool_name = None;
    state.end_thinking();
    state.last_token_time = None;
    if !cancelling_graceful {
        state.is_streaming = false;
    }
    state.model_wait_started_at = None;
    state.processing_started_at = None;
    state.compaction_started_at = None;
    state.active_message_id = Some(message_id);
    state.complete_task_message_ids.insert(message_id);
    state.stream_targets.remove(&message_id);
    state.message_start_indices.remove(&message_id);
}

async fn dequeue_pending_user_input(
    state: &mut ChatState,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<(), Box<dyn std::error::Error>> {
    if !state.is_awaiting_confirmation && state.pending_session_restore.is_none() {
        if let Some(next_input) = state.pending_user_messages.pop_front() {
            crate::ui::app::logic::enqueue_user_input(state, next_input, agent_tx).await?;
        }
    }
    Ok(())
}

/// 有效正文、思考或工具调用到达时关闭独立重试提示。
///
/// 同时兼容清理旧状态行中的重试/复杂度分析文案，不抹掉确认、错误等其他状态。
/// 请求阶段或首个心跳不代表恢复，不能调用这里。
fn clear_stale_retry_status(state: &mut ChatState) {
    state.active_retry_status = None;
    const RETRY_MARKERS: [&str; 2] = ["— retrying now", "— retry"];
    let Some(status) = state.current_status_line.as_deref() else {
        return;
    };
    let lowered = status.to_lowercase();
    if RETRY_MARKERS.iter().any(|m| lowered.contains(m))
        || lowered.contains("analyzing task complexity")
    {
        state.current_status_line = None;
    }
}

async fn handle_error_message(
    state: &mut ChatState,
    agent_tx: &mpsc::Sender<AgentRequest>,
    message_id: u64,
    error: String,
) -> Result<(), Box<dyn std::error::Error>> {
    if state.complete_task_message_ids.contains(&message_id) {
        return Ok(());
    }

    recover_missing_tool_results(state, message_id, &error);
    let assistant_idx = state.stream_targets.get(&message_id).copied();
    // 回合终结性门控的红 提级：回合走到 Error，说明这一轮没有产出正常回复，
    // 本回合的软失败（SoftError）很可能就是原因 —— 全部提级回红，让用户一眼
    // 看到是哪些工具坏了。正常 Done 收尾则保持软失败灰化不动。
    let turn_start_idx = state
        .message_start_indices
        .get(&message_id)
        .copied()
        .unwrap_or(0);
    for idx in turn_start_idx..state.chat_history.len() {
        let is_failed_result = {
            let e = &state.chat_history[idx];
            e.entry_type == ChatEntryType::ToolResult
                && e.tool_result
                    .as_ref()
                    .map(|tr| !tr.success)
                    .unwrap_or(false)
                && e.status != Some(EntryStatus::Error)
        };
        if is_failed_result {
            state.chat_history[idx].status = Some(EntryStatus::Error);
            state.rendered_cache.remove(&idx);
            state.virtual_list.mark_dirty(idx);
        }
    }
    let cancelling_graceful = state
        .cancelling_since
        .map(|t| t.elapsed() < std::time::Duration::from_millis(1500))
        .unwrap_or(false);

    if !cancelling_graceful {
        if let Some(idx) = assistant_idx {
            if idx < state.chat_history.len()
                && state.chat_history[idx].entry_type == ChatEntryType::Assistant
            {
                finalize_entry_streaming(state, idx);
            }
        }
    }

    // 模型调用失败**不弹模态**。
    //
    // 错误信息已经完整落在两个地方：
    // - 聊天记录里的一条 Error 条目（原始错误全文，可展开）
    // - 状态栏的一行精简提示（"Error: <摘要>" + 下一步该做什么）
    //
    // 用户要做的动作也都不需要模态来承载：
    // - 重发 → 在输入框按 Esc（`last_turn_failed` 置位后一直有效）
    // - 换 provider → Ctrl+P → Providers
    //
    // 弹窗唯一多出来的东西是"抢焦点"：它打断正在输入的下一条消息，而错误
    // 本身并没有因为多了个模态而更容易被看到。API 失败
    // 只在消息流里提示。

    // 状态栏只放一行精简信息：标签 + 下一步提示；原始错误全文另进 chat_history
    // （可换行查看）。按 "Original error:" 显式切开，即便上游把换行吞了，也不会
    // 让状态栏拖出一长串 "…then retry.Original error: …"。
    let concise = error.split("Original error:").next().unwrap_or(&error);
    let first_line = concise.lines().next().unwrap_or(concise).trim().to_string();
    let error_label = i18n::t1("ui.status.error");
    let format_error = |text: &str| {
        let prefix = error_label.split("{error}").next().unwrap_or("");
        if !prefix.is_empty() && text.starts_with(prefix) {
            text.to_string()
        } else {
            error_label.replace("{error}", text)
        }
    };
    emit_status_text(state, message_id, &format_error(&first_line));
    let command_card_failed =
        crate::ui::components::command_feedback::fail_async_command(state, message_id, &error);
    let error_idx = if command_card_failed {
        assistant_idx
    } else {
        state
            .chat_history
            .push(ChatEntry::assistant(format_error(error.trim())).with_streaming(false));
        Some(state.chat_history.len() - 1)
    };
    settle_response_cost(state, message_id, error_idx);
    cancel_terminal_confirmations(state, agent_tx, message_id).await;
    finish_terminal_stream(state, message_id, cancelling_graceful);
    // Esc 重发的判据。见 `ChatState::last_turn_failed`。
    state.last_turn_failed = true;
    append_transcript_event(
        state,
        "error",
        Some(message_id),
        serde_json::json!({
            "error": error,
        }),
    );
    dequeue_pending_user_input(state, agent_tx).await
}

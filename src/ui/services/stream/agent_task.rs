//! 后台代理任务的状态更新（AgentTaskUpdate 消息）。
//!
use super::*;

/// 根据真实调用 ID 关联派生任务；保留原始工具记录供完整转录查看。
///
/// 这里是统一 run identity 的通知回绑点：不再只认 `Agent`，而是按
/// `tool_call.id` 匹配任意 ToolCall/ToolResult。允许集合只覆盖会派生后台任务、
/// 因而会发通知的工具；同 id 但不属于这些工具的 entry 不绑定，避免误伤。
pub(super) fn bind_agent_tool_call(state: &mut ChatState, call_id: &str, task_id: &str) {
    if call_id.is_empty() || task_id.is_empty() {
        return;
    }
    for (idx, entry) in state.chat_history.iter_mut().enumerate() {
        let is_notification_source = entry
            .tool_call
            .as_ref()
            .is_some_and(|call| call.id == call_id && is_notification_tool(&call.function.name));
        if matches!(
            entry.entry_type,
            ChatEntryType::ToolCall | ChatEntryType::ToolResult
        ) && is_notification_source
        {
            entry.agent_task_id = Some(task_id.to_string());
            state.rendered_cache.remove(&idx);
            state.virtual_list.mark_dirty(idx);
            state.streaming_height_floor.remove(&idx);
            state.last_rendered_stream_key.remove(&idx);
            // 相邻条目的前导空行依赖前一条可见记录，隐藏调用时一并失效。
            state.rendered_cache.remove(&(idx + 1));
            state.virtual_list.mark_dirty(idx + 1);
        }
    }
}

fn is_notification_tool(tool_name: &str) -> bool {
    let resolved = crate::core::tools::constants::resolve_registered_tool_name(tool_name.trim());
    matches!(resolved, "Agent" | "Bash" | "BashTask" | "Skill") || resolved.starts_with("Mcp")
}

/// 查询先完成、任务通知后到时，查询块和相邻条目的间距缓存都必须重算。
fn invalidate_bash_task_queries(state: &mut ChatState, task_id: &str) {
    let indices: Vec<_> = state
        .chat_history
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            let call = entry.tool_call.as_ref()?;
            if !matches!(
                entry.entry_type,
                ChatEntryType::ToolCall | ChatEntryType::ToolResult
            ) || !matches!(
                crate::core::tools::constants::resolve_registered_tool_name(&call.function.name),
                "BashTaskOutput" | "TaskOutput"
            ) {
                return None;
            }
            let args: serde_json::Value = serde_json::from_str(&call.function.arguments).ok()?;
            (args.get("task_id").and_then(|id| id.as_str()) == Some(task_id)).then_some(idx)
        })
        .collect();
    for idx in indices {
        state.rendered_cache.remove(&idx);
        state.virtual_list.mark_dirty(idx);
        state.streaming_height_floor.remove(&idx);
        state.last_rendered_stream_key.remove(&idx);
        state.rendered_cache.remove(&(idx + 1));
        state.virtual_list.mark_dirty(idx + 1);
    }
}

/// 处理 Agent 任务更新：创建或更新 chat_history 中的 AgentTask / AgentGroup 条目
///
/// 条目归属只在该 task 的**第一条**更新时决定，之后一直复用
/// `AgentTaskInfo::entry_idx`。否则每条进度更新都会重新走一遍归属判断，
/// 把同一个 agent 反复追加进 `agent_task_ids`。
pub(super) fn handle_agent_task_update(state: &mut ChatState, mut args: AgentTaskUpdateArgs) {
    use crate::types::ChatEntryType;

    // 会话重置（`/clear`、恢复检查点、会话恢复）后，旧任务仍可能在后台继续发进度。
    // 这些任务已被记为关闭，不能在新会话里重新建卡或复活。
    if state.closed_subagent_tasks.contains(&args.task_id) {
        return;
    }
    let prior = state.active_agent_tasks.get(&args.task_id);
    // 工具的 async_launched 结果可能晚于子代理终态到达 UI。终态是单向的：
    // 迟到的 Background / Running 快照不能把已经完成的任务重新挂回选择器。
    let _incoming_terminal = matches!(
        args.status,
        crate::types::AgentTaskStatus::Completed
            | crate::types::AgentTaskStatus::Failed
            | crate::types::AgentTaskStatus::Rejected
            | crate::types::AgentTaskStatus::Killed
            | crate::types::AgentTaskStatus::Paused
    );
    let is_real_terminal = matches!(
        args.status,
        crate::types::AgentTaskStatus::Completed
            | crate::types::AgentTaskStatus::Failed
            | crate::types::AgentTaskStatus::Rejected
            | crate::types::AgentTaskStatus::Killed
    );
    let first_terminal = is_real_terminal && prior.is_none_or(|info| info.finished_at.is_none());
    if prior.is_some_and(|info| {
        (info.finished_at.is_some() || info.status == crate::types::AgentTaskStatus::Paused)
            && !matches!(
                args.status,
                crate::types::AgentTaskStatus::Completed
                    | crate::types::AgentTaskStatus::Failed
                    | crate::types::AgentTaskStatus::Rejected
                    | crate::types::AgentTaskStatus::Killed
            )
    }) {
        // 已终结或已暂停的任务不会被迟到的 Running / Background 快照复活；
        // 只有明确的终态更新（例如暂停中的任务被取消）可以改写。
        if !(prior.is_some_and(|info| info.status == crate::types::AgentTaskStatus::Paused)
            && matches!(
                args.status,
                crate::types::AgentTaskStatus::Completed
                    | crate::types::AgentTaskStatus::Failed
                    | crate::types::AgentTaskStatus::Killed
            ))
        {
            return;
        }
    }
    if let Some(info) = prior {
        // 双通道的终态重放只能补全数据，不能回退终态或累计统计。
        args.tool_use_count = args.tool_use_count.max(info.tool_use_count);
        args.tokens = args.tokens.max(info.tokens);
        if info.finished_at.is_some() {
            args.status = info.status.clone();
            args.is_resolved = info.is_resolved;
            args.is_error = info.is_error;
            args.is_async = info.is_async;
            if matches!(info.status, crate::types::AgentTaskStatus::Failed) {
                if let Some(reason) = info
                    .last_tool_info
                    .as_ref()
                    .filter(|reason| !reason.trim().is_empty() && reason.trim() != "Failed")
                {
                    args.last_tool_info = Some(reason.clone());
                }
            }
        }
    }
    let now = std::time::Instant::now();
    let observed_start = prior.map(|i| i.started_at).unwrap_or(now);
    // 首次进入**终态**时冻结耗时，之后不再随渲染增长。
    // `Background` 不算终态 —— 它只表示 Agent 工具交回了控制权，任务还在后台跑；
    // 早先按 `is_resolved` 判断会在启动那一刻就把 finished_at 钉住，
    // 于是后台代理的耗时永远显示 0s。
    let finished_at = if args.status == crate::types::AgentTaskStatus::Paused {
        None
    } else {
        prior
            .and_then(|i| i.finished_at)
            .or_else(|| is_real_terminal.then_some(now))
    };
    // 将权威耗时锚定到冻结的完成时刻，复用原有计时接口；不能从通知到达时重新计时。
    // 仅收到终态且没有耗时时，起止时刻相同，表示未知而不是伪造 0ms。
    let started_at = finished_at
        .and_then(|end| {
            args.duration_ms
                .and_then(|ms| end.checked_sub(std::time::Duration::from_millis(ms)))
        })
        .unwrap_or(observed_start);
    // 完整累计快照是该 task 的权威正文，不与已有增量再次拼接；同文的独立
    // 条目仍全部保留。仍通过统一合并器修复快照内按完成顺序到达的工具结果。
    let mut sub_entries = if args.sub_entries_is_snapshot {
        Vec::new()
    } else {
        prior.map(|i| i.sub_entries.clone()).unwrap_or_default()
    };
    let dirty_from = merge_sub_entries(&mut sub_entries, &args.new_sub_entries);

    // 进度 chunk 未携带这些字段时沿用旧值，避免状态行闪回 "Initializing…"
    // 失败终态缺正文时只保留之前的失败原因，不能把成功的工具活动当作错误。
    let last_tool_info = args.last_tool_info.clone().or_else(|| {
        prior
            .filter(|info| {
                !matches!(args.status, crate::types::AgentTaskStatus::Failed)
                    || matches!(info.status, crate::types::AgentTaskStatus::Failed)
            })
            .and_then(|info| info.last_tool_info.clone())
    });
    let name = args
        .name
        .clone()
        .or_else(|| prior.and_then(|i| i.name.clone()));
    let task_description = args
        .task_description
        .clone()
        .or_else(|| prior.and_then(|i| i.task_description.clone()));

    let prior_handoff_summary = prior.and_then(|info| info.handoff_summary.clone());
    let entry_idx = match prior.map(|i| i.entry_idx) {
        Some(idx)
            if state
                .chat_history
                .get(idx)
                .is_some_and(|entry| match entry.entry_type {
                    ChatEntryType::AgentTask => {
                        entry.agent_task_id.as_deref() == Some(args.task_id.as_str())
                    }
                    ChatEntryType::AgentGroup => entry
                        .agent_task_ids
                        .as_ref()
                        .is_some_and(|ids| ids.contains(&args.task_id)),
                    _ => false,
                }) =>
        {
            idx
        }
        _ => state
            .chat_history
            .iter()
            .position(|entry| match entry.entry_type {
                ChatEntryType::AgentTask => {
                    entry.agent_task_id.as_deref() == Some(args.task_id.as_str())
                }
                ChatEntryType::AgentGroup => entry
                    .agent_task_ids
                    .as_ref()
                    .is_some_and(|ids| ids.contains(&args.task_id)),
                _ => false,
            })
            .unwrap_or_else(|| attach_agent_task_entry(state, &args)),
    };

    // 快照可等长改写或清空正文；增量结果则可能回写较早的调用状态。
    state.teammate_view_cache.invalidate_from(
        &args.task_id,
        if args.sub_entries_is_snapshot {
            0
        } else {
            dirty_from
        },
    );
    // 独立 AgentTask 条目从 entry 自身取数渲染；AgentGroup 从
    // active_agent_tasks 取数，无需回写。
    let is_standalone = state
        .chat_history
        .get(entry_idx)
        .map(|e| e.entry_type == ChatEntryType::AgentTask)
        .unwrap_or(false);
    if is_standalone {
        if let Some(entry) = state.chat_history.get_mut(entry_idx) {
            entry.agent_description = Some(args.description.clone());
            entry.agent_status = Some(args.status.clone());
            entry.agent_tool_use_count = Some(args.tool_use_count);
            entry.agent_tokens = Some(args.tokens);
            entry.agent_is_resolved = Some(args.is_resolved);
            entry.agent_is_error = Some(args.is_error);
            entry.agent_is_async = Some(args.is_async);
            entry.agent_last_tool_info = last_tool_info.clone();
            entry.agent_name = name.clone();
            entry.agent_task_description = task_description.clone();
            if !sub_entries.is_empty() || args.sub_entries_is_snapshot {
                entry.agent_sub_entries = Some(sub_entries.clone());
            }
        }
    }
    state.rendered_cache.remove(&entry_idx);
    state.virtual_list.mark_dirty(entry_idx);

    // 已在查看的代理结束时自动回主会话；终态记录留在聊天历史中，
    // 不让已结束的详情继续占着整个聊天区。
    if first_terminal && args.is_async {
        if state.viewing_agent_task_id.as_deref() == Some(args.task_id.as_str()) {
            state.exit_teammate_view();
        }
        // 行列表缩短后旧索引可能指向另一个正在运行的代理；焦点回到输入框，
        // 避免下一次 Enter 打开错误的任务。
        state.bg_agent_selection = None;
    }

    if args.agent_type == "BashTask" {
        invalidate_bash_task_queries(state, &args.task_id);
    }
    state.active_agent_tasks.insert(
        args.task_id.clone(),
        crate::ui::state::store::AgentTaskInfo {
            task_id: args.task_id.clone(),
            agent_type: args.agent_type,
            description: args.description,
            status: args.status,
            tool_use_count: args.tool_use_count,
            tokens: args.tokens,
            is_async: args.is_async,
            is_resolved: args.is_resolved,
            is_error: args.is_error,
            last_tool_info,
            name,
            task_description,
            started_at,
            finished_at,
            sub_entries,
            entry_idx,
            handoff_summary: args
                .handoff_summary
                .clone()
                .or_else(|| prior_handoff_summary.clone()),
        },
    );
    // 失联兜底：记录最后更新时间；收到新进度就清除「可能已失联」标记。
    state.subagent_last_update.insert(args.task_id.clone(), now);
    state.stale_subagent_tasks.remove(&args.task_id);

    // 自动跟随到底部
    if state.viewing_agent_task_id.is_none() && state.auto_follow {
        state.scroll = state
            .virtual_list
            .total_lines()
            .saturating_sub(state.last_chat_height as usize);
    }
}

/// 合并 teammate transcript 的增量，并按 tool_call.id 把结果贴回调用。
///
/// 工具事件按完成顺序到达，而调用按开始顺序记录；直接 append 会让并发结果
/// 堆在 transcript 尾部。这里只关联带非空 ID 的工具条目，不凭工具名或文本去重。
/// 返回最早变化的条目下标；重复回放未改动时为 usize::MAX。
fn merge_sub_entries(
    existing: &mut Vec<crate::types::ChatEntry>,
    incoming: &[crate::types::ChatEntry],
) -> usize {
    use crate::types::{ChatEntryType, EntryStatus};

    let mut dirty_from = usize::MAX;
    for entry in incoming {
        let call_id = entry
            .tool_call
            .as_ref()
            .map(|call| call.id.as_str())
            .filter(|id| !id.is_empty());
        let Some(call_id) = call_id else {
            dirty_from = dirty_from.min(existing.len());
            existing.push(entry.clone());
            continue;
        };

        match entry.entry_type {
            ChatEntryType::ToolCall => {
                if existing.iter().any(|prior| {
                    prior.entry_type == ChatEntryType::ToolCall
                        && prior
                            .tool_call
                            .as_ref()
                            .is_some_and(|call| call.id == call_id)
                }) {
                    continue;
                }

                // 结果可能因两个异步传输通道先于调用条目抵达；到达调用时，
                // 将它放到孤立结果之前，恢复一个可理解的调用组。
                let insert_pos = existing.iter().position(|prior| {
                    prior.entry_type == ChatEntryType::ToolResult
                        && prior
                            .tool_call
                            .as_ref()
                            .is_some_and(|call| call.id == call_id)
                });
                if let Some(insert_pos) = insert_pos {
                    let result_success = existing[insert_pos]
                        .tool_result
                        .as_ref()
                        .is_some_and(|result| result.success);
                    let mut call_entry = entry.clone();
                    call_entry.is_streaming = Some(false);
                    call_entry.status = Some(if result_success {
                        EntryStatus::Success
                    } else {
                        EntryStatus::SoftError
                    });
                    dirty_from = dirty_from.min(insert_pos);
                    existing.insert(insert_pos, call_entry);
                } else {
                    dirty_from = dirty_from.min(existing.len());
                    existing.push(entry.clone());
                }
            }
            ChatEntryType::ToolResult => {
                if existing.iter().any(|prior| {
                    prior.entry_type == ChatEntryType::ToolResult
                        && prior
                            .tool_call
                            .as_ref()
                            .is_some_and(|call| call.id == call_id)
                }) {
                    continue;
                }

                let call_pos = existing.iter().position(|prior| {
                    prior.entry_type == ChatEntryType::ToolCall
                        && prior
                            .tool_call
                            .as_ref()
                            .is_some_and(|call| call.id == call_id)
                });
                if let Some(call_pos) = call_pos {
                    let success = entry
                        .tool_result
                        .as_ref()
                        .is_some_and(|result| result.success);
                    dirty_from = dirty_from.min(call_pos);
                    let tool_call = &mut existing[call_pos];
                    tool_call.is_streaming = Some(false);
                    tool_call.status = Some(if success {
                        EntryStatus::Success
                    } else {
                        EntryStatus::SoftError
                    });
                    existing.insert(call_pos + 1, entry.clone());
                } else {
                    // 保留尚未匹配的结果；调用晚到时由 ToolCall 分支插回结果之前。
                    dirty_from = dirty_from.min(existing.len());
                    existing.push(entry.clone());
                }
            }
            _ => {
                dirty_from = dirty_from.min(existing.len());
                existing.push(entry.clone());
            }
        }
    }
    dirty_from
}

/// 决定一个**新** Agent 落在哪个 chat_history 条目上，返回该条目索引。
///
/// - 时间窗内已有同类型的 AgentGroup → 加入该组
/// - 时间窗内是独立 AgentTask → 原地升级为 AgentGroup，两个 agent 一起渲染
/// - 否则 → 新建独立 AgentTask 条目
///
/// 只在「最近一条聊天条目就是子代理卡片」时并组：中间隔了用户消息或主代理
/// 回复时另起新卡，避免长时间运行的子代理结束 3 秒内启动的下一个被并入旧组。
pub(super) fn attach_agent_task_entry(state: &mut ChatState, args: &AgentTaskUpdateArgs) -> usize {
    use crate::types::{ChatEntry, ChatEntryType};

    let now = chrono::Utc::now();
    let recent = state
        .chat_history
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, e)| {
            // 原始工具调用壳（ToolCall / ToolResult）是临时条目，随后会被移除，
            // 不算「隔着对话」——跳过它继续往前找卡片，否则启动期的壳会阻断并组。
            if matches!(
                e.entry_type,
                ChatEntryType::ToolCall | ChatEntryType::ToolResult
            ) {
                return None;
            }
            if !matches!(
                e.entry_type,
                ChatEntryType::AgentTask | ChatEntryType::AgentGroup
            ) {
                // 遇到真正的对话条目（用户消息、主代理回复等）就停止：不能并组。
                return Some(None);
            }
            let elapsed_ms = now.signed_duration_since(e.timestamp).num_milliseconds();
            // 下界防时钟回拨：负数差值同样满足 `< WINDOW`，会把任意久之前的卡片并组。
            if elapsed_ms < 0 || elapsed_ms >= AGENT_GROUP_WINDOW_MS {
                return Some(None);
            }
            let same_kind = e
                .agent_type
                .as_deref()
                .map(|kind| kind == "BashTask")
                .or_else(|| {
                    e.agent_task_ids
                        .as_ref()?
                        .first()
                        .and_then(|id| state.active_agent_tasks.get(id))
                        .map(|info| info.agent_type == "BashTask")
                })
                == Some(args.agent_type == "BashTask");
            if same_kind {
                Some(Some(idx))
            } else {
                // 不同种类的卡片不并组，但继续往前找同类型的卡片。
                None
            }
        });
    let recent = recent.flatten();

    let Some(idx) = recent else {
        let mut entry = ChatEntry::agent_task(&args.task_id, &args.agent_type);
        entry.agent_description = Some(args.description.clone());
        state.chat_history.push(entry);
        let idx = state.chat_history.len() - 1;
        state.virtual_list.mark_dirty(idx);
        return idx;
    };

    if state.chat_history[idx].entry_type == ChatEntryType::AgentGroup {
        if let Some(ids) = state.chat_history[idx].agent_task_ids.as_mut() {
            if !ids.contains(&args.task_id) {
                ids.push(args.task_id.clone());
            }
        }
    } else {
        // 独立 AgentTask 遇到并发的第二个 agent → 升级成组
        let mut ids: Vec<String> = state.chat_history[idx]
            .agent_task_id
            .clone()
            .into_iter()
            .collect();
        ids.push(args.task_id.clone());
        let scopes = std::mem::take(&mut state.chat_history[idx].agent_delegated_scopes);
        state.chat_history[idx] = ChatEntry::agent_group(ids.clone());
        state.chat_history[idx].agent_delegated_scopes = scopes;
        // 组内既有成员的 entry_idx 仍指向同一索引，无需迁移，
        // 但要确保它们不会再被当作独立条目回写。
        for id in ids {
            if let Some(info) = state.active_agent_tasks.get_mut(&id) {
                info.entry_idx = idx;
            }
        }
    }

    state.rendered_cache.remove(&idx);
    state.virtual_list.mark_dirty(idx);
    idx
}

pub(super) fn settle_response_cost(
    state: &mut ChatState,
    message_id: u64,
    assistant_idx: Option<usize>,
) {
    let response_cost = state.response_costs.remove(&message_id).unwrap_or(0.0);
    state.response_models.remove(&message_id);
    if response_cost == 0.0 {
        return;
    }

    let start_idx = state
        .message_start_indices
        .get(&message_id)
        .copied()
        .unwrap_or(0);
    let entry_idx = assistant_idx.and_then(|idx| {
        if state
            .chat_history
            .get(idx)
            .is_some_and(|entry| entry.entry_type == ChatEntryType::Assistant)
        {
            return Some(idx);
        }

        let end_idx = idx.saturating_add(1).min(state.chat_history.len());
        state.chat_history[start_idx.min(end_idx)..end_idx]
            .iter()
            .rposition(|entry| entry.entry_type == ChatEntryType::Assistant)
            .map(|offset| start_idx.min(end_idx) + offset)
    });

    state.total_cost += response_cost;
    if let Some(idx) = entry_idx {
        let entry = &mut state.chat_history[idx];
        entry.cost = Some(entry.cost.unwrap_or(0.0) + response_cost);
    }
}

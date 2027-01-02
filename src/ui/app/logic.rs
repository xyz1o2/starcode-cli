use crate::core::i18n;
use crate::runtime::messages::AgentRequest;
use crate::types::{ChatEntry, ChatEntryType, EntryStatus, ToolResult};
use crate::ui::services::at_processor;
use crate::ui::state::ChatState;
use crate::ui::utils::text::{is_status_text, sanitize_filename, strip_tool_running_prefix};
use crate::ui::utils::transcript::{append_transcript_event, build_user_transcript_payload};
use serde_json::json;
use std::time::Instant;
use tokio::sync::mpsc;

pub fn emit_status_text(state: &mut ChatState, message_id: u64, text: &str) {
    let note = text.trim();
    if note.is_empty() {
        return;
    }
    if !is_status_text(note) {
        return;
    }

    if state.current_status_line.as_deref() == Some(note) {
        return;
    }

    if message_id == 0 {
        state.current_status_line = Some(note.to_string());
        return;
    }

    state.current_status_line = Some(note.to_string());
}

pub fn recover_missing_tool_results(state: &mut ChatState, message_id: u64, reason: &str) {
    let Some(&assistant_idx) = state.stream_targets.get(&message_id) else {
        return;
    };
    let start_idx = state
        .message_start_indices
        .get(&message_id)
        .copied()
        .unwrap_or(0);

    let mut pending_ids: Vec<String> = Vec::new();
    let safe_end = assistant_idx.min(state.chat_history.len());
    for i in start_idx..safe_end {
        let e = &state.chat_history[i];
        if e.entry_type != ChatEntryType::ToolCall {
            continue;
        }
        if e.is_streaming != Some(true) {
            continue;
        }
        if let Some(tc) = e.tool_call.as_ref() {
            if state.tool_started_at.contains_key(&tc.id) {
                pending_ids.push(tc.id.clone());
            }
        }
    }

    if pending_ids.is_empty() {
        return;
    }

    let mut recovered_count: usize = 0;

    for tool_call_id in pending_ids {
        let mut found: Option<usize> = None;
        for i in (start_idx..safe_end).rev() {
            let e = &state.chat_history[i];
            if e.entry_type != ChatEntryType::ToolCall {
                continue;
            }
            if e.is_streaming != Some(true) {
                continue;
            }
            if let Some(tc) = e.tool_call.as_ref() {
                if tc.id == tool_call_id {
                    found = Some(i);
                    break;
                }
            }
        }

        // Clean up the tool timing entry even though we don't display the
        // elapsed time for interrupted tools.
        state.tool_started_at.remove(&tool_call_id);

        let Some(i) = found else {
            continue;
        };

        let brief = state.chat_history[i]
            .tool_call
            .as_ref()
            .map(|tc| strip_tool_running_prefix(&crate::ui::utils::format::format_tool_call(tc)))
            .unwrap_or_default();

        let (tool_name, tool_args) = state.chat_history[i]
            .tool_call
            .as_ref()
            .map(|tc| {
                let args = state
                    .tool_call_args_cache
                    .get(&tool_call_id)
                    .cloned()
                    .unwrap_or_else(|| tc.function.arguments.clone());
                (tc.function.name.clone(), args)
            })
            .unwrap_or_else(|| {
                let args = state
                    .tool_call_args_cache
                    .get(&tool_call_id)
                    .cloned()
                    .unwrap_or_default();
                (String::new(), args)
            });

        // Silently mark missing tool as failed — no alarming warning message.
        // The tool call entry just transitions to a clean "interrupted" state.
        let content = format!("{} (interrupted)", brief);

        state.chat_history[i].entry_type = ChatEntryType::ToolResult;
        state.chat_history[i].content = content;
        state.chat_history[i].timestamp = chrono::Utc::now();
        state.chat_history[i].tool_result = Some(ToolResult {
            success: false,
            output: None,
            error: Some("stream ended before result".to_string()),
            data: None,
            llm_content: None,
        });
        state.chat_history[i].is_streaming = Some(false);
        // 中断的工具结果同样是软失败：回合还在收尾，不提级红
        // （回合走到 Error 时由 handle_error_message 统一提级）。
        state.chat_history[i].status = Some(EntryStatus::SoftError);

        append_transcript_event(
            state,
            "tool_result_missing",
            Some(message_id),
            json!({
                "tool_call_id": tool_call_id,
                "name": tool_name,
                "arguments": tool_args,
                "reason": reason,
            }),
        );

        recovered_count += 1;
    }

    if recovered_count > 0 {
        // Log the recovery for diagnostics but don't show a distracting
        // warning card in the chat — the individual tool entries already
        // show "(interrupted)".
        append_transcript_event(
            state,
            "recovery_notice",
            Some(message_id),
            json!({
                "kind": "tool_result_missing",
                "count": recovered_count,
                "reason": reason,
            }),
        );
    }
}

struct SavedToolOutputJob {
    path: std::path::PathBuf,
    output: String,
}

/// 工具输出落盘由独立写线程完成：大输出写到慢盘时不再阻塞 UI 事件循环。
fn tool_output_writer() -> &'static std::sync::mpsc::Sender<SavedToolOutputJob> {
    static SENDER: std::sync::OnceLock<std::sync::mpsc::Sender<SavedToolOutputJob>> =
        std::sync::OnceLock::new();
    SENDER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<SavedToolOutputJob>();
        let _ = std::thread::Builder::new()
            .name("star-tool-output-writer".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    if let Some(parent) = job.path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if std::fs::write(&job.path, job.output).is_err() {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[TOOL-OUTPUT] failed to save {}",
                            job.path.display()
                        ));
                    }
                }
            });
        tx
    })
}

pub fn save_tool_output(tool_call: &crate::types::StarToolCall, output: &str) -> Option<String> {
    let tool_name = sanitize_filename(&tool_call.function.name);
    let timestamp = chrono::Utc::now().format("%Y%m%d_%H%M%S");
    let filename = format!("tool_output_{}_{}.txt", tool_name, timestamp);

    let mut path = std::env::temp_dir();
    path.push("starcode");
    path.push(&filename);
    let display_path = path.to_string_lossy().to_string();

    // 路径同步算好给聊天内容引用，写盘交给后台写线程。
    let job = SavedToolOutputJob {
        path,
        output: output.to_string(),
    };
    match tool_output_writer().send(job) {
        Ok(()) => Some(display_path),
        Err(err) => {
            // 写线程不可用时退回同步写，保持行为可用。
            let job = err.0;
            if let Some(parent) = job.path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(&job.path, job.output)
                .is_ok()
                .then_some(display_path)
        }
    }
}

/// 流式期间可安全立即执行的命令（纯 UI / 只读查询）。
/// 会替换会话（/resume /clear）、与 agent 交互（/compact /review）、
/// 或做破坏性操作（/session delete /restore）的命令不在此列，仍排队等待。
fn is_streaming_safe_command(input: &str) -> bool {
    let Some(rest) = input.strip_prefix('/') else {
        return false;
    };
    let mut it = rest.split_whitespace();
    match (it.next(), it.next()) {
        // 无子命令限制的安全命令
        (
            Some(
                "tasks" | "todos" | "stats" | "cost" | "tokens" | "usage" | "status" | "about"
                | "version" | "help" | "tools" | "bashes" | "context" | "files" | "diff" | "export"
                | "doctor" | "bug" | "feedback" | "ide" | "theme" | "lang" | "vim" | "models"
                | "model" | "model-info" | "provider-info" | "token-count" | "workflows"
                | "network" | "detach",
            ),
            _,
        ) => true,
        // 子命令受限的安全命令
        (Some("memory"), Some("show")) => true,
        (Some("session"), None | Some("list")) => true,
        _ => false,
    }
}

/// `!command` 输出进上下文前的截断：保留头尾，掐掉中间
///
/// 一次 `!cargo test` 可能刷出几万字符，整段塞进上下文会把预算吃干。
/// 报错信息通常在头部或尾部，中间是重复的进度行 —— 所以两头都留。
/// 上限用 STAR_LOCAL_COMMAND_OUTPUT_MAX_CHARS 调（默认 8000）。
fn truncate_local_command_output(output: &str) -> String {
    let max_chars = std::env::var("STAR_LOCAL_COMMAND_OUTPUT_MAX_CHARS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(8000);
    truncate_local_command_output_with_limit(output, max_chars)
}

/// 带显式上限的截断实现（便于单测覆盖极小上限，不依赖环境变量）。
fn truncate_local_command_output_with_limit(output: &str, max_chars: usize) -> String {
    // 下界保护：上限小于 3 时头尾分配没有意义，统一按 3 处理。
    let max_chars = max_chars.max(3);

    let chars: Vec<char> = output.chars().collect();
    if chars.len() <= max_chars {
        return output.to_string();
    }

    // 头部取上限的 2/3，尾部拿剩下的；两处都再夹一次 `chars.len()`，
    // 保证无论上限怎么配都不会越界切片。
    let head_len = (max_chars * 2 / 3).min(chars.len());
    let tail_len = (max_chars - head_len).min(chars.len());
    let head: String = chars[..head_len].iter().collect();
    let tail: String = chars[chars.len() - tail_len..].iter().collect();
    format!(
        "{head}\n\n... [{} chars omitted] ...\n\n{tail}",
        chars.len() - max_chars
    )
}

/// 运行中输入的内容是不是一条「需求」。
///
/// `/command`、`!shell` 都有各自的处理路径（开面板 / 改会话 / 直接跑
/// 命令），不能当需求插进对话。`![` 是 markdown 图片语法，与 `!shell` 无关，
/// 按需求处理。
fn is_plain_requirement(input: &str) -> bool {
    let trimmed = input.trim_start();
    if trimmed.starts_with('/') {
        return false;
    }
    !(trimmed.starts_with('!') && !trimmed.starts_with("!["))
}

/// 把运行中输入的需求插进**当前这一轮**。
///
/// 之前的行为是排队进 `pending_user_messages`，等本轮跑完才发出去 —— 用户在
/// agent 还在跑时提的补充要求，模型要等到整轮结束才看得见；这期间它可能已经
/// 沿着错误的方向跑完了，用户还得再等一整轮才看得到自己的补充被采纳。
///
/// 现在这条需求立刻进入对话：runtime 侧把回合中的 `SendMessage` 收进 steering
/// 队列，agent 侧在每轮开始时消费它、作为 user 消息插进对话。
///
/// 聊天区里的顺序是「助手已输出的前半 / 用户这条 / 助手还没写完的后半」。
/// 前半在这里被收尾，后半另起一条继续流 —— 切点必须落在 markdown 的安全边界
/// 上，否则前半的代码块没闭合，渲染时会把用户这条一起当成代码。
/// `!cmd` / `!!cmd` 的本地执行；返回 true 表示已消费输入。
async fn handle_bang_command(
    state: &mut ChatState,
    user_input: &str,
    agent_tx: &mpsc::Sender<AgentRequest>,
    commands_allowed: bool,
) -> Result<bool, Box<dyn std::error::Error>> {
    // Check for ! shortcut (Bash/Shell) - Direct Execution
    // Exclude markdown image syntax ![...] which starts with ! but is NOT a shell command
    //
    // `!cmd` → 本地执行，并把输出追加进模型上下文
    // `!!cmd` → 本地执行，输出只给人看，不进上下文
    if commands_allowed
        && user_input.trim().starts_with('!')
        && !user_input.trim().starts_with("![")
    {
        if state.approval_mode == crate::types::ApprovalMode::Plan {
            state.chat_history.push(ChatEntry {
                 is_streaming: Some(false),
                 ..ChatEntry::assistant("Plan Mode is active. Direct shell execution is disabled in this mode to prevent accidental changes. Please switch to Default mode (Shift+Tab) to execute commands.")
             });
            return Ok(true);
        }

        let trimmed = user_input.trim();
        let local_only = trimmed.starts_with("!!");
        let cmd = trimmed[if local_only { 2 } else { 1 }..].trim();
        if !cmd.is_empty() {
            // Show the command in history as user message
            state.chat_history.push(ChatEntry::user(user_input));

            // Execute directly
            let cwd = crate::core::utils::paths::current_dir_cached();
            let config = crate::core::services::shell_execution_service::ShellExecutionConfig {
                terminal_width: None,
                terminal_height: None,
                pager: None,
                show_color: Some(true),
                default_fg: None,
                default_bg: None,
                sanitization_config:
                    crate::core::services::shell_execution_service::EnvironmentSanitizationConfig {
                        allowed_environment_variables: vec![],
                        blocked_environment_variables: vec![],
                        enable_environment_variable_redaction: false,
                    },
                disable_dynamic_line_trimming: None,
                scrollback: None,
            };

            let result_handle =
                crate::core::services::shell_execution_service::ShellExecutionService::execute(
                    cmd,
                    cwd.to_str().unwrap_or("."),
                    |_| {},
                    None,
                    config,
                )
                .await;

            match result_handle {
                Ok(handle) => {
                    // ShellExecutionService::execute returns a handle that runs in background.
                    // We await the result immediately for this synchronous-like CLI experience.
                    let result = handle.result.await;
                    match result {
                        Ok(res) => {
                            let content = if res.exit_code == Some(0) {
                                res.output
                            } else {
                                format!("Exit Code: {:?}\n\n{}", res.exit_code, res.output)
                            };

                            // 先喂给模型再回显：`!!` 才跳过这一步。
                            // 包成 <local-command-stdout> 是为了让模型明确知道
                            // 这段是用户自己在终端里跑出来的，不是它调工具的结果。
                            if !local_only {
                                let payload = format!(
                                    "<local-command-stdout cmd=\"{}\">\n{}\n</local-command-stdout>",
                                    cmd.replace('"', "'"),
                                    truncate_local_command_output(&content)
                                );
                                let _ = agent_tx
                                    .send(AgentRequest::AppendContext { content: payload })
                                    .await;
                            }

                            state.chat_history.push(ChatEntry {
                                is_streaming: Some(false),
                                ..ChatEntry::assistant(content)
                            });
                        }
                        Err(e) => {
                            state.chat_history.push(ChatEntry {
                                is_streaming: Some(false),
                                ..ChatEntry::assistant(format!("Execution Panic: {}", e))
                            });
                        }
                    }
                }
                Err(e) => {
                    state.chat_history.push(ChatEntry {
                        is_streaming: Some(false),
                        ..ChatEntry::assistant(format!("Execution Start Error: {}", e))
                    });
                }
            }
            return Ok(true);
        }
    }
    Ok(false)
}

async fn steer_user_message(
    state: &mut ChatState,
    user_input: String,
    images: Vec<crate::types::ImageAttachment>,
    intent: crate::types::InputIntent,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<(), Box<dyn std::error::Error>> {
    // `@file` 引用与普通发送走同一套处理：插进对话的必须是展开后的正文。
    let workspace_root = if at_processor::may_contain_at_command(&user_input) {
        Some(crate::core::utils::paths::current_dir_cached().as_path())
    } else {
        None
    };
    let processed =
        at_processor::process_at_command(&user_input, workspace_root, &state.extra_working_dirs);
    let final_message = at_processor::format_processed_message(&processed);

    // 助手正在输出的那段正文要在这里切开：前半留在用户消息之前，还没写完的
    // 后半挪到用户消息之后接着流。
    //
    // 切点必须落在 markdown 的安全边界上，否则前半的代码块没闭合，渲染时会把
    // 用户那条消息一起当成代码 —— 消息就"插到 markdown 里面"了。
    //
    // `stream_targets` **可能是悬空的**：工具调用之后它指向 `chat_history.len()`
    // （等下一段内容再建一条助手条目，见 stream.rs 的 ToolCalls 分支）。那种
    // 时候没有可切的助手条目，硬切就越界了。
    let mut resumed_entry: Option<(u64, String)> = None;
    if let Some(turn_id) = state.active_message_id {
        if let Some(&idx) = state.stream_targets.get(&turn_id) {
            if idx < state.chat_history.len()
                && state.chat_history[idx].entry_type == ChatEntryType::Assistant
            {
                let (head, tail) = crate::utils::markdown_parser::split_markdown_at_safe_boundary(
                    &state.chat_history[idx].content,
                );
                state.chat_history[idx].content = head;
                crate::ui::services::stream::finalize_entry_streaming(state, idx);
                resumed_entry = Some((turn_id, tail));
            }
        }
    }

    // 用户输入照常显示在聊天区。
    let mut entry = ChatEntry::user(user_input.clone());
    entry.images = images.clone();
    entry.input_intent = intent;
    state.chat_history.push(entry);

    // 助手那条要么被切走（后半另起一条继续流），要么本来就不存在/是悬空的 ——
    // 两种情况都得把流的落点挪到用户消息**之后**，否则下一段助手内容会被追加
    // 到用户这条上（`handle_content_message` 只认助手/工具条目）。
    if let Some(turn_id) = state.active_message_id {
        match resumed_entry {
            Some((tid, tail)) if !tail.is_empty() => {
                let tail_idx = state.chat_history.len();
                state
                    .chat_history
                    .push(ChatEntry::assistant(tail).with_streaming(true));
                state.stream_targets.insert(tid, tail_idx);
                state.rendered_cache.remove(&tail_idx);
                state.virtual_list.mark_dirty(tail_idx);
            }
            _ => {
                // 指向末尾：下一段内容会在这里另起一条助手条目。
                state
                    .stream_targets
                    .insert(turn_id, state.chat_history.len());
            }
        }
    }

    // 这条属于**当前这一轮**，但要用自己的 message_id：万一当前这轮在 agent
    // 消费它之前就结束了，runtime 会把它当成新的一条用户消息起新一轮 ——
    // 沿用当前回合的 id 会让那一轮的 Done 被当成重复消息吞掉。
    let message_id = state.next_message_id;
    state.next_message_id += 1;

    if let Some(entry) = state
        .chat_history
        .iter_mut()
        .rev()
        .find(|entry| entry.entry_type == ChatEntryType::User && entry.content == user_input)
    {
        entry.group_id = Some(format!("user-message:{message_id}"));
    }
    state.steered_user_messages.push((
        message_id,
        crate::types::UserInput {
            text: user_input.clone(),
            images: images.clone(),
            intent,
        },
    ));

    append_transcript_event(
        state,
        "user",
        Some(message_id),
        build_user_transcript_payload(&user_input, &final_message, processed.file_contents.len()),
    );

    crate::utils::logging::append_debug_log_line(&format!(
        "[UI] Steering user message into the running turn: id={}, raw_chars={}, final_chars={}",
        message_id,
        user_input.chars().count(),
        final_message.chars().count(),
    ));

    // 发出：runtime 在回合进行中会把它收进 steering 队列，agent 在下一轮开始时消费。
    let request = if images.is_empty() {
        AgentRequest::SendMessage {
            message_id,
            message: final_message,
        }
    } else {
        AgentRequest::SendUserInput {
            message_id,
            input: crate::types::UserInput {
                text: final_message,
                images,
                intent,
            },
        }
    };
    if let Err(error) = agent_tx.send(request).await {
        let images = match error.0 {
            AgentRequest::SendUserInput { input, .. } => input.images,
            _ => Vec::new(),
        };
        state.set_user_input(crate::types::UserInput {
            text: user_input,
            images,
            intent,
        });
        state.is_processing = false;
        state.is_streaming = false;
        return Err("Agent worker channel closed".into());
    }

    // 提交回执是一次性反馈，不覆盖当前真正的运行阶段（例如正在执行的 Bash）。
    state.push_toast(
        &i18n::t1("ui.status.steered"),
        crate::ui::state::store::ToastKind::Info,
    );

    Ok(())
}

/// 详情页用户按 Enter 时，这段输入应该走哪条生命周期动作（纯函数、不修改状态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DetailInputAction {
    /// 子代理仍在真实执行：走 `send_input` 入队到后续 turn，不打断当前请求。
    LiveQueueInput,
    /// 子代理已结束（完成/失败/Max turns）或已暂停：按 Enter 提交等于以这段文字为 prompt 发起 `resume`（新 task_id）。
    ResumeFromCheckpoint,
    /// 不可续派（例如已关闭、前台未持久化、正在暂停确认中、已请求停止）：给出明确原因和可用命令。
    ExplainUnavailable,
}

pub(crate) fn detail_input_action(state: &ChatState, task_id: &str) -> DetailInputAction {
    if state.closed_subagent_tasks.contains(task_id) {
        return DetailInputAction::ExplainUnavailable;
    }
    if state.pending_subagent_resume.is_some() {
        return DetailInputAction::ExplainUnavailable;
    }
    let Some(info) = state.active_agent_tasks.get(task_id) else {
        return DetailInputAction::ExplainUnavailable;
    };
    match info.status {
        crate::types::AgentTaskStatus::Running | crate::types::AgentTaskStatus::Background => {
            if task_id.starts_with("bash-") || info.agent_type == "BashTask" {
                DetailInputAction::ExplainUnavailable
            } else {
                DetailInputAction::LiveQueueInput
            }
        }
        crate::types::AgentTaskStatus::Paused
        | crate::types::AgentTaskStatus::Failed
        | crate::types::AgentTaskStatus::Killed
        | crate::types::AgentTaskStatus::Completed => {
            if task_id.starts_with("bash-") || info.agent_type == "BashTask" {
                DetailInputAction::ExplainUnavailable
            } else {
                DetailInputAction::ResumeFromCheckpoint
            }
        }
        crate::types::AgentTaskStatus::Rejected => DetailInputAction::ExplainUnavailable,
    }
}

/// 详情页按 Enter 的入口：运行中走队列，已结束/已暂停走续派，不可续派明确提示而不报 `not accepting input`。
pub(crate) fn submit_subagent_input(state: &mut ChatState, agent_tx: &mpsc::Sender<AgentRequest>) {
    let Some(task_id) = state.viewing_agent_task_id.clone() else {
        return;
    };
    match detail_input_action(state, &task_id) {
        DetailInputAction::LiveQueueInput => submit_live_subagent_input(state, agent_tx, task_id),
        DetailInputAction::ResumeFromCheckpoint => {
            submit_detail_resume_input(state, agent_tx, task_id)
        }
        DetailInputAction::ExplainUnavailable => {
            let reason = if state.closed_subagent_tasks.contains(&task_id) {
                i18n::t1("ui.agent.input.closed_hint")
            } else if state.pending_subagent_resume.is_some() {
                i18n::t1("ui.agent.input.resume_pending")
            } else {
                i18n::t1("ui.agent.input.unavailable_hint")
            };
            state.push_toast(
                &reason.replace("{task_id}", &task_id),
                crate::ui::state::ToastKind::Warning,
            );
        }
    }
}

fn submit_detail_resume_input(
    state: &mut ChatState,
    agent_tx: &mpsc::Sender<AgentRequest>,
    task_id: String,
) {
    if state.is_awaiting_confirmation || state.pending_confirmation_entry_idx.is_some() {
        state.push_toast(
            &i18n::t1("ui.agent.input.approval_paste"),
            crate::ui::state::ToastKind::Warning,
        );
        return;
    }
    let mut input = match state.prepared_input() {
        Ok(input) => input,
        Err(error) => {
            state.push_toast(&error, crate::ui::state::ToastKind::Error);
            return;
        }
    };
    if input.text.trim().is_empty() && input.images.is_empty() {
        return;
    }
    input.intent = crate::types::InputIntent::Literal;
    state.set_user_input(input.clone());
    queue_subagent_resume(state, agent_tx, task_id, input);
}

/// 选择器的空草稿续派复用详情回执/deferred 路径，不把主会话草稿当作子任务输入。
pub(crate) fn queue_subagent_resume(
    state: &mut ChatState,
    agent_tx: &mpsc::Sender<AgentRequest>,
    task_id: String,
    input: crate::types::UserInput,
) {
    if state.is_awaiting_confirmation || state.pending_confirmation_entry_idx.is_some() {
        state.push_toast(
            &i18n::t1("ui.agent.input.approval_paste"),
            crate::ui::state::ToastKind::Warning,
        );
        return;
    }
    let (response, receiver) = mpsc::channel(1);
    let request = AgentRequest::ResumeSubagentFromDetail {
        task_id: task_id.clone(),
        input: input.clone(),
        response,
    };
    match agent_tx.try_send(request) {
        Ok(()) => {
            state.pending_subagent_resume = Some(crate::ui::state::store::PendingSubagentResume {
                source_task_id: task_id,
                input,
                response: receiver,
            });
        }
        Err(error) => {
            let message = match error {
                mpsc::error::TrySendError::Full(_) => i18n::t1("ui.agent.input.queue_full"),
                mpsc::error::TrySendError::Closed(_) => i18n::t1("ui.agent.input.worker_closed"),
            };
            state.push_toast(&message, crate::ui::state::ToastKind::Error);
        }
    }
    crate::ui::services::suggestions::on_input_changed(state);
}

/// 轮询续派回执：成功后清空对应草稿并切到新任务详情（新任务终态会正常回到 main 通知）。
pub(crate) fn poll_subagent_resume_ack(state: &mut ChatState) {
    let Some(pending) = state.pending_subagent_resume.as_mut() else {
        return;
    };
    let result = match pending.response.try_recv() {
        Ok(r) => r,
        Err(mpsc::error::TryRecvError::Empty) => return,
        Err(mpsc::error::TryRecvError::Disconnected) => {
            Err("Resume channel closed before acknowledgement".to_string())
        }
    };
    let pending = state
        .pending_subagent_resume
        .take()
        .expect("pending resume");
    match result {
        Ok(new_task_id) => {
            if state.prepared_input().as_ref() == Ok(&pending.input) {
                state.set_input_text("");
                state.clear_draft();
                state.subagent_input_target = None;
                crate::ui::services::suggestions::on_input_changed(state);
            }
            // 若还在看来源任务详情，则切到新创建的续派任务详情（当新任务 AgentTaskUpdate 尚未到达时先保留主视图并给状态提示）。
            if state.viewing_agent_task_id.as_deref() == Some(pending.source_task_id.as_str()) {
                state.exit_teammate_view();
            }
            state.current_status_line = Some(format!(
                "Resumed {} → new task {} (partial findings were handed off; result will arrive in main)",
                pending.source_task_id, new_task_id
            ));
            state.push_toast(
                &i18n::t1("ui.agent.input.resumed").replace("{new_id}", &new_task_id),
                crate::ui::state::ToastKind::Info,
            );
        }
        Err(error) => {
            state.push_toast(
                &i18n::t1("ui.agent.input.resume_failed").replace("{error}", &error),
                crate::ui::state::ToastKind::Error,
            );
        }
    }
}

fn submit_live_subagent_input(
    state: &mut ChatState,
    agent_tx: &mpsc::Sender<AgentRequest>,
    task_id: String,
) {
    if state.pending_subagent_input.is_some() {
        state.push_toast(
            &i18n::t1("ui.agent.input.pending"),
            crate::ui::state::ToastKind::Info,
        );
        return;
    }
    let mut input = match state.prepared_input() {
        Ok(input) => input,
        Err(error) => {
            state.push_toast(&error, crate::ui::state::ToastKind::Error);
            return;
        }
    };
    if input.text.trim().is_empty() && input.images.is_empty() {
        return;
    }
    input.intent = crate::types::InputIntent::Literal;
    // 固化图片内容而不是临时路径；失败或等待回执期间仍能完整编辑、重试。
    state.set_user_input(input.clone());
    state.subagent_input_target = Some(task_id.clone());
    let message_id = state.next_message_id;
    let (response, receiver) = mpsc::channel(1);
    let request = AgentRequest::SendSubagentInput {
        task_id: task_id.clone(),
        message_id,
        input: input.clone(),
        response,
    };
    match agent_tx.try_send(request) {
        Ok(()) => {
            state.next_message_id += 1;
            state.pending_subagent_input = Some(crate::ui::state::store::PendingSubagentInput {
                task_id,
                input,
                response: receiver,
            });
        }
        Err(error) => {
            let reason = match error {
                mpsc::error::TrySendError::Full(_) => i18n::t1("ui.agent.input.queue_full"),
                mpsc::error::TrySendError::Closed(_) => i18n::t1("ui.agent.input.worker_closed"),
            };
            show_subagent_input_error(state, &task_id, &reason);
        }
    }
    crate::ui::services::suggestions::on_input_changed(state);
}

fn show_subagent_input_error(state: &mut ChatState, task_id: &str, reason: &str) {
    state.push_toast(
        &i18n::t1("ui.agent.input.failed")
            .replace("{task_id}", task_id)
            .replace("{error}", reason),
        crate::ui::state::ToastKind::Error,
    );
}

/// 非阻塞读取回执；Ok 只说明已入队，不创建父 user turn 或修改父 steering。
pub(crate) fn poll_subagent_input_ack(state: &mut ChatState) {
    let Some(pending) = state.pending_subagent_input.as_mut() else {
        return;
    };
    let result = match pending.response.try_recv() {
        Ok(result) => result,
        Err(mpsc::error::TryRecvError::Empty) => return,
        Err(mpsc::error::TryRecvError::Disconnected) => Err(i18n::t1("ui.agent.input.ack_lost")),
    };
    let pending = state.pending_subagent_input.take().expect("pending input");
    match result {
        Ok(()) => {
            // 用户等待期间可继续编辑；只有草稿仍是已提交的那一份才清空。
            if state.prepared_input().as_ref() == Ok(&pending.input) {
                state.set_input_text("");
                state.clear_draft();
                state.subagent_input_target = None;
                crate::ui::services::suggestions::on_input_changed(state);
            }
            state.push_toast(
                &i18n::t1("ui.agent.input.queued").replace("{task_id}", &pending.task_id),
                crate::ui::state::ToastKind::Info,
            );
        }
        Err(error) => {
            // 等待期间可继续编辑；失败时原提交与新草稿都保留，附件不依赖临时路径。
            if state.prepared_input().as_ref() != Ok(&pending.input) {
                let mut restored = pending.input;
                let raw = state.textarea.lines().join("\n");
                let current = state
                    .prepared_input()
                    .unwrap_or_else(|_| crate::types::UserInput {
                        text: raw,
                        images: Vec::new(),
                        intent: crate::types::InputIntent::Literal,
                    });
                if !current.text.is_empty() || !current.images.is_empty() {
                    restored.text.push('\n');
                    restored.text.push_str(&current.text);
                    restored.images.extend(current.images);
                }
                let segments = state.paste_segments.clone();
                state.set_user_input(restored);
                // 无法展开的粘贴引用仍保留其记录，不能静默丢掉用户的新附件。
                for segment in segments {
                    if !state
                        .paste_segments
                        .iter()
                        .any(|saved| saved.id == segment.id)
                    {
                        state.paste_segments.push(segment);
                    }
                }
            }
            state.subagent_input_target = Some(pending.task_id.clone());
            state.save_draft();
            show_subagent_input_error(state, &pending.task_id, &error);
        }
    }
}

pub async fn enqueue_user_message(
    state: &mut ChatState,
    user_input: String,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<(), Box<dyn std::error::Error>> {
    enqueue_user_input(
        state,
        crate::types::UserInput::command_eligible(user_input),
        agent_tx,
    )
    .await
}

/// 保留内置命令优先级，未命中时将命令名与实参交给插件回退分发。
fn parse_submitted_slash_command(input: &str) -> Option<(String, Vec<String>)> {
    if let Some(parsed) = crate::commands::system::parse_command(input) {
        let args = crate::commands::system::parsed_command_args(&parsed);
        return Some((parsed.path[0].clone(), args));
    }

    let without_slash = input.trim().strip_prefix('/')?.trim();
    let name_end = without_slash
        .find(char::is_whitespace)
        .unwrap_or(without_slash.len());
    let name = &without_slash[..name_end];
    if name.is_empty() {
        return None;
    }
    // 直接解析原始尾部；重新拼接单词会丢失引号内的连续空白。
    let args = crate::commands::system::split_command_args(&without_slash[name_end..]);
    Some((name.to_string(), args))
}

pub async fn enqueue_user_input(
    state: &mut ChatState,
    input: crate::types::UserInput,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<(), Box<dyn std::error::Error>> {
    if crate::ui::services::session_restore::block_submission(state) {
        state.pending_user_messages.push_back(input);
        return Ok(());
    }
    let crate::types::UserInput {
        text: user_input,
        images,
        intent,
    } = input;
    let commands_allowed = intent == crate::types::InputIntent::CommandEligible;
    // 附件消息不可走命令分流或在离线时进入 steering；重试入口同样需要保护。
    if !images.is_empty()
        && (state.network_offline
            || crate::core::offline::is_offline()
            || state.current_model.trim().is_empty()
            || (commands_allowed && user_input.trim_start().starts_with(['/', '!'])))
    {
        state.set_user_input(crate::types::UserInput {
            text: user_input,
            images,
            intent,
        });
        state.push_toast(
            &i18n::t1("ui.image.send_unavailable"),
            crate::ui::state::ToastKind::Warning,
        );
        return Ok(());
    }
    // Ensure we jump back to latest messages when user submits input.
    state.auto_follow = true;

    // Trigger send animation
    state.send_animation_since = Some(Instant::now());

    // Clear saved draft
    state.clear_draft();

    // Save to command history (deduplicate consecutive entries)
    let trimmed = user_input.trim().to_string();
    let history_input = crate::types::UserInput {
        text: trimmed.clone(),
        images: images.clone(),
        intent,
    };
    if !trimmed.is_empty() {
        let is_duplicate = state
            .command_history
            .front()
            .map(|last| last == &history_input)
            .unwrap_or(false);
        if !is_duplicate {
            state.command_history.push_front(history_input);
            if state.command_history.len() > 100 {
                state.command_history.pop_back();
            }
            state.save_input_history();
        }
    }
    // Reset history navigation state
    state.history_index = None;
    state.history_input_snapshot = None;

    // 等待工具确认 / 本轮还在跑 —— 输入进队列，由输入框上方的排队面板
    // （queued_input，对标 PromptInputQueuedCommands）原样显示出来，
    // 所以这里不再往状态栏塞 "⏳ N pending" 这种看不出内容的提示。
    //
    // 需求是个例外：它插进当前这一轮（模型下一次调用就能看到），不用等本轮
    // 跑完 —— 工具在等审批时用户补充的说明，正是要赶在下一轮之前送达的。
    if state.pending_confirmation_entry_idx.is_some() {
        if !commands_allowed || is_plain_requirement(&user_input) {
            return steer_user_message(state, user_input, images, intent, agent_tx).await;
        }
        state
            .pending_user_messages
            .push_back(crate::types::UserInput {
                text: user_input,
                images,
                intent,
            });
        return Ok(());
    }

    // 流式期间的"安全命令"直接执行，不进等待队列：
    // 仅限纯 UI / 只读查询类命令；会改动会话状态或与 agent 交互的命令仍排队
    let is_safe_command_during_stream =
        commands_allowed && is_streaming_safe_command(user_input.trim());

    // 「真正在流式中」= is_streaming && 不在取消宽限期内。
    // 取消宽限期里 is_streaming 仍是 true（用于 UI 动画平滑收尾），但不应拦住用户输入。
    let actually_streaming = state.is_streaming
        && state
            .cancelling_since
            .map(|t| t.elapsed() > std::time::Duration::from_millis(1500))
            .unwrap_or(true);

    if (state.is_processing || actually_streaming) && !is_safe_command_during_stream {
        // 需求插进当前这一轮（模型下一次调用就能看到），不用等本轮跑完。
        // 命令类（/ !）仍排队 —— 它们各有各的处理路径，不是需求。
        if !commands_allowed || is_plain_requirement(&user_input) {
            return steer_user_message(state, user_input, images, intent, agent_tx).await;
        }
        state
            .pending_user_messages
            .push_back(crate::types::UserInput {
                text: user_input,
                images,
                intent,
            });
        return Ok(());
    }

    // Check for slash command
    if commands_allowed && user_input.trim().starts_with('/') {
        let Some((command_name, args_vec)) = parse_submitted_slash_command(&user_input) else {
            return Ok(());
        };

        // Show the command in history as user message
        state.chat_history.push(ChatEntry::user(user_input.clone()));

        let ctx = crate::commands::execution::CommandContext { state, agent_tx };

        match crate::commands::handle_command_detailed(&command_name, args_vec, ctx).await {
            Ok(_) => return Ok(()),
            Err(failure) if failure.card_rendered => {
                // 失败卡片已经呈现了原因与下一步，不能再追加重复的 "Command Error:" 条目。
                return Ok(());
            }
            Err(failure) => {
                state.chat_history.push(ChatEntry {
                    is_streaming: Some(false),
                    ..ChatEntry::assistant(format!("Command Error: {}", failure.message))
                });
                return Ok(());
            }
        }
    }

    if handle_bang_command(state, &user_input, agent_tx, commands_allowed).await? {
        return Ok(());
    }

    // 离线模式：拒绝发送真正的消息（/、! 前缀在上方已分流，能走到这里的是普通消息）。
    // 调用方在 enqueue 之前就清空了输入框（input.rs 的 reset_main_textarea），所以这里
    // 把文本放回去，用户 /network off 之后可以直接重发，不用重新打一遍。
    if state.network_offline || crate::core::offline::is_offline() {
        state.push_toast(
            "Offline mode is ON — message not sent. Use /network off to go back online.",
            crate::ui::state::store::ToastKind::Warning,
        );
        state.set_user_input(crate::types::UserInput {
            text: user_input,
            images,
            intent,
        });
        return Ok(());
    }

    if state.current_model.trim().is_empty()
        && state
            .current_provider_id
            .as_deref()
            .map(|provider_id| !provider_id.trim().is_empty())
            .unwrap_or(false)
    {
        state.palette_history.clear();
        let was_already_open = state.is_palette_open()
            && state.palette_mode == crate::ui::state::palette::PaletteMode::Model;
        state.open_palette(crate::ui::state::palette::PaletteMode::Model);
        crate::ui::services::stream::refresh_models_on_entry(state, agent_tx).await;
        // 已经在模型面板上、而且上一条就是这条提示时，**不要再推一条一模一样的**。
        //
        // 没有这个去重就会形成死循环：Esc 重发上一条 → 这里挡住并开面板 → 用户再按
        // Esc → 再重发 → 再推一条 …… 屏幕上一排相同的 "No model selected"，而且
        // 一次真正的问题（为什么模型是空的）被完全淹没。真实事故里这个循环转了 6 次。
        if !was_already_open {
            state.chat_history.push(ChatEntry {
                is_streaming: Some(false),
                ..ChatEntry::assistant(i18n::t1("ui.provider.no_model_selected"))
            });
        }
        state.current_status_line = Some(i18n::t1("ui.provider.no_model_selected.status"));
        // 清掉失败标志：这条消息不可能成功，`last_turn_failed` 再留着只会让 Esc
        // 继续无意义地重发（每次都撞回这里）。
        state.last_turn_failed = false;
        state.active_retry_status = None;
        state.set_user_input(crate::types::UserInput {
            text: user_input,
            images,
            intent,
        });
        return Ok(());
    }

    // /break-cache 的消费点：清掉进程内提示词缓存，让这一条消息的系统提示重新读盘，
    // 然后解除标记（只作用于下一条消息，一次性 cache break）。
    if state.break_cache_next {
        state.break_cache_next = false;
        let dropped = crate::core::prompts::loader::invalidate_cache();
        crate::utils::logging::append_debug_log_line(&format!(
            "[CACHE-BREAK] Dropped {} cached prompt file(s) before sending",
            dropped
        ));
    }

    let message_id = state.next_message_id;
    state.next_message_id += 1;
    state.active_message_id = Some(message_id);

    let auto_continue_max = std::env::var("STAR_AUTO_CONTINUE_MAX")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(1);
    state.auto_continue_remaining = auto_continue_max;
    state.auto_continued_message_ids.remove(&message_id);

    // Check for ! shortcut (Bash/Shell)
    let processing_input = user_input.clone();

    // 处理 @ 命令，读取文件内容
    let workspace_root = if at_processor::may_contain_at_command(&processing_input) {
        Some(crate::core::utils::paths::current_dir_cached().as_path())
    } else {
        None
    };
    let processed = at_processor::process_at_command(
        &processing_input,
        workspace_root,
        &state.extra_working_dirs,
    );

    let user_entry_idx = state.chat_history.len();

    // 显示用户原始输入，并随历史保存附件。
    let mut entry = ChatEntry::user(user_input.clone());
    entry.images = images.clone();
    entry.input_intent = intent;
    state.chat_history.push(entry);

    // 如果有文件内容，显示已读取的文件
    if !processed.file_contents.is_empty() {
        let fmt_size = |bytes: usize| -> String {
            if bytes >= 1024 {
                format!("{:.1} KB", bytes as f64 / 1024.0)
            } else {
                format!("{} B", bytes)
            }
        };

        let cwd = workspace_root;
        let display_path = |raw: &str| -> String {
            let p = std::path::PathBuf::from(raw);
            if p.is_absolute() {
                if let Some(cwd) = cwd {
                    if let Ok(rel) = p.strip_prefix(cwd) {
                        let s = rel.to_string_lossy().to_string();
                        if !s.is_empty() {
                            return s;
                        }
                    }
                }
                if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    return name.to_string();
                }
            }
            raw.to_string()
        };

        let items: Vec<String> = processed
            .file_contents
            .iter()
            .map(|f| format!("{} ({})", display_path(&f.path), fmt_size(f.size)))
            .collect();

        let content = if items.len() == 1 {
            format!(
                "{} 1 {}: {}",
                crate::core::i18n::t1("status.read_files"),
                crate::core::i18n::t1("status.file"),
                items[0]
            )
        } else {
            let mut s = format!(
                "{} {} {}:",
                crate::core::i18n::t1("status.read_files"),
                items.len(),
                crate::core::i18n::t1("status.files")
            );
            for it in &items {
                s.push_str("\n  ");
                s.push_str(it);
            }
            s
        };

        emit_status_text(state, message_id, &content);

        // Notify agent that files have been read
        let paths: Vec<String> = processed
            .file_contents
            .iter()
            .map(|f| f.path.clone())
            .collect();
        let _ = agent_tx.send(AgentRequest::MarkFilesAsRead(paths)).await;
    }

    // 如果有错误，显示错误信息
    if !processed.errors.is_empty() {
        let errors_text = processed.errors.join("\n  - ");
        state.chat_history.push(ChatEntry::assistant(format!(
            "异常：文件读取错误:\n  - {}",
            errors_text
        )));
    }

    // 使用处理后的消息（包含文件内容）
    let final_message = at_processor::format_processed_message(&processed);

    append_transcript_event(
        state,
        "user",
        Some(message_id),
        build_user_transcript_payload(&user_input, &final_message, processed.file_contents.len()),
    );

    let start_idx = user_entry_idx;
    state.chat_history.push(ChatEntry {
        is_streaming: Some(true),
        ..ChatEntry::assistant("")
    });

    // 新回合真的发出去了，之前那次失败不再是"当前状态"。
    state.last_turn_failed = false;
    state.active_retry_status = None;

    let response_idx = state.chat_history.len() - 1;
    state.stream_targets.insert(message_id, response_idx);
    state.message_start_indices.insert(message_id, start_idx);

    if !state.is_processing {
        state.is_processing = true;
        state.processing_started_at = Some(Instant::now());
        state.processing_time_secs = 0;
    }
    state.model_wait_started_at = None;
    state.cancelling_since = None;
    state.is_streaming = true;

    emit_status_text(state, message_id, "状态：分析中");

    crate::utils::logging::append_debug_log_line(&format!(
        "[UI] Enqueue user message: id={}, raw_chars={}, final_chars={}, attachments={}",
        message_id,
        user_input.chars().count(),
        final_message.chars().count(),
        processed.file_contents.len()
    ));

    // 发送处理后的消息（包含文件内容）给 Agent
    let request = if images.is_empty() {
        AgentRequest::SendMessage {
            message_id,
            message: final_message,
        }
    } else {
        AgentRequest::SendUserInput {
            message_id,
            input: crate::types::UserInput {
                text: final_message,
                images,
                intent,
            },
        }
    };
    if let Err(error) = agent_tx.send(request).await {
        let images = match error.0 {
            AgentRequest::SendUserInput { input, .. } => input.images,
            _ => Vec::new(),
        };
        state.set_user_input(crate::types::UserInput {
            text: user_input,
            images,
            intent,
        });
        state.is_processing = false;
        state.is_streaming = false;
        return Err("Agent worker channel closed".into());
    }
    Ok(())
}

#[cfg(test)]
mod command_error_tests {
    use crate::ui::state::ChatState;

    /// 回归：失败的斜杠命令由错误卡片呈现，输入总入口不再追加重复的
    /// "Command Error:" 条目；对话条目计数只算用户那条命令。
    #[tokio::test]
    async fn failed_slash_command_keeps_only_the_error_card() {
        let _project = crate::ui::test_support::TestProject::new();
        let mut state = ChatState::test_fixture();
        state.chat_history.clear();
        state.draft_path = None;
        state.current_model = "test-model".into();
        state.command_history.push_front("/zzunknowncommand".into());
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);

        super::enqueue_user_message(&mut state, "/zzunknowncommand".into(), &tx)
            .await
            .expect("submit unknown command");

        assert!(
            rx.try_recv().is_err(),
            "unknown command must not reach the agent"
        );
        let error_cards = state
            .chat_history
            .iter()
            .filter(|entry| {
                crate::ui::components::command_feedback::is_command_card(entry)
                    && entry.status == Some(crate::types::EntryStatus::Error)
            })
            .collect::<Vec<_>>();
        assert_eq!(error_cards.len(), 1, "{:?}", state.chat_history);
        assert!(error_cards[0]
            .content
            .contains("Unknown command: /zzunknowncommand"));
        assert!(
            state
                .chat_history
                .iter()
                .all(|entry| !entry.content.starts_with("Command Error:")),
            "{:?}",
            state.chat_history
        );
        assert_eq!(
            crate::ui::components::command_feedback::conversation_entry_count(&state),
            1,
            "只有用户那条命令算对话条目"
        );
    }

    /// 成功命令不受影响：不出现 Command Error 条目，卡片为成功态。
    #[tokio::test]
    async fn successful_slash_command_has_no_command_error_entry() {
        let mut state = ChatState::test_fixture();
        state.chat_history.clear();
        state.draft_path = None;
        state.current_model = "test-model".into();
        state.command_history.push_front("/about".into());
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);

        super::enqueue_user_message(&mut state, "/about".into(), &tx)
            .await
            .expect("submit about command");

        assert!(rx.try_recv().is_err(), "/about stays local");
        assert!(
            state
                .chat_history
                .iter()
                .all(|entry| !entry.content.starts_with("Command Error:")),
            "{:?}",
            state.chat_history
        );
        let card = state
            .chat_history
            .iter()
            .rev()
            .find(|entry| crate::ui::components::command_feedback::is_command_card(entry))
            .expect("success card");
        assert_eq!(card.status, Some(crate::types::EntryStatus::Success));
        // 用户命令 + `/about` 的正常输出，卡片不计入对话条目。
        assert_eq!(
            crate::ui::components::command_feedback::conversation_entry_count(&state),
            2
        );
    }
}

#[cfg(test)]
mod no_model_guard_tests {
    /// 回归："没选模型"的保护不能形成死循环。
    ///
    /// 真实事故：apinex 余额耗尽报错 → 用户按 Esc 重发 → `current_model` 是空的
    /// → `enqueue_user_message` 的保护代为打开模型面板并推一条 "No model
    /// selected…" → 再按 Esc → 再重发 → 再推一条 …… 屏幕上 6 行一模一样的报错，
    /// 而真正的问题（模型为什么是空的）被完全淹没。
    ///
    /// 面板已经开着、且上一条就是这条提示时，必须安静下来：不开第二次、不推第二条。
    #[tokio::test]
    async fn the_no_model_guard_does_not_repeat_itself() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.current_provider_id = Some("apinex".to_string());
        state.current_model = String::new();
        state.last_turn_failed = true;
        let (tx, _rx) = tokio::sync::mpsc::channel(16);

        crate::ui::app::logic::enqueue_user_message(&mut state, "hi".to_string(), &tx)
            .await
            .unwrap();
        assert_eq!(
            state
                .chat_history
                .iter()
                .filter(|e| e.content.contains("No model selected"))
                .count(),
            1,
            "第一次应当推一条提示"
        );
        assert!(state.is_palette_open(), "第一次应当打开模型面板");

        // 再来一次（模拟用户再按 Esc 重发）
        crate::ui::app::logic::enqueue_user_message(&mut state, "hi".to_string(), &tx)
            .await
            .unwrap();
        assert_eq!(
            state
                .chat_history
                .iter()
                .filter(|e| e.content.contains("No model selected"))
                .count(),
            1,
            "提示不能重复推 —— 这正是那 6 行重复报错的成因"
        );
        assert!(
            !state.last_turn_failed,
            "这条消息不可能成功，别再让 Esc 重发它"
        );
    }

    /// 选了模型时不受影响 —— 保护只针对"必然失败"这一种情况。
    #[tokio::test]
    async fn the_no_model_guard_does_not_fire_when_a_model_is_selected() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.current_provider_id = Some("apinex".to_string());
        state.current_model = "free/deepseek-v4.1-flash".to_string();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);

        crate::ui::app::logic::enqueue_user_message(&mut state, "hi".to_string(), &tx)
            .await
            .unwrap();

        assert!(!state.is_palette_open(), "有模型时不该被劫持去开模型面板");
        assert!(!state
            .chat_history
            .iter()
            .any(|e| e.content.contains("No model selected")));
        assert!(rx.try_recv().is_ok(), "消息应当真的被发出去");
    }
}

#[cfg(test)]
mod steering_tests {
    use crate::types::ChatEntryType;
    use crate::ui::state::ChatState;

    #[tokio::test]
    async fn markdown_hash_messages_never_write_memory_or_queue_as_commands() {
        let project = crate::ui::test_support::TestProject::new();
        let memory = project.path().join(".star/memory.md");
        std::fs::create_dir_all(memory.parent().unwrap()).unwrap();
        let sentinel = "existing memory\n";
        std::fs::write(&memory, sentinel).unwrap();
        for text in ["# 标题\n\n正文", "## 标题", "#foo", " \n # 标题", "#"] {
            for phase in 0..3 {
                let mut state = ChatState::test_fixture();
                state.chat_history.clear();
                state.draft_path = None;
                state.current_model = "test-model".into();
                state.command_history.push_front(text.trim().into());
                state.next_message_id = 8;
                if phase > 0 {
                    state.is_processing = true;
                    state.is_streaming = true;
                    state.active_message_id = Some(7);
                }
                if phase == 2 {
                    state.is_awaiting_confirmation = true;
                    state.pending_confirmation_entry_idx = Some(0);
                    state.pending_tool_call_id = Some("approval-7".into());
                    state.chat_history.push(crate::types::ChatEntry::new(
                        ChatEntryType::ToolConfirmation,
                        String::new(),
                    ));
                }
                let (tx, mut rx) = tokio::sync::mpsc::channel(8);
                super::enqueue_user_message(&mut state, text.into(), &tx)
                    .await
                    .expect("submit Markdown");
                assert!(
                    matches!(rx.try_recv().expect("Markdown must reach the agent"),
                    crate::runtime::messages::AgentRequest::SendMessage { message_id: 8, message }
                        if message == text),
                    "phase {phase}, text {text:?}"
                );
                assert!(rx.try_recv().is_err(), "only one agent request");
                assert!(state.pending_user_messages.is_empty());
                assert_eq!(std::fs::read_to_string(&memory).unwrap(), sentinel);
                if phase == 2 {
                    assert!(state.is_awaiting_confirmation);
                    assert_eq!(state.pending_tool_call_id.as_deref(), Some("approval-7"));
                }
            }
        }
    }

    #[tokio::test]
    async fn markdown_hash_with_image_preserves_the_attachment() {
        let project = crate::ui::test_support::TestProject::new();
        let mut state = ChatState::test_fixture();
        state.draft_path = None;
        state.current_model = "test-model".into();
        let text = "# 图片任务\n请分析附件";
        state.command_history.push_front(text.into());
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let image = crate::types::ImageAttachment::from_bytes(png.get_ref()).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        super::enqueue_user_input(
            &mut state,
            crate::types::UserInput {
                text: text.into(),
                images: vec![image.clone()],
                intent: crate::types::InputIntent::Literal,
            },
            &tx,
        )
        .await
        .expect("submit Markdown with image");
        assert!(matches!(rx.try_recv().expect("image must reach the agent"),
            crate::runtime::messages::AgentRequest::SendUserInput { input, .. }
                if input.text == text && input.images == vec![image]));
        assert!(rx.try_recv().is_err());
        assert!(!project.path().join(".star/memory.md").exists());
    }

    #[tokio::test]
    async fn explicit_memory_add_still_appends_without_sending_to_the_agent() {
        let project = crate::ui::test_support::TestProject::new();
        let memory = project.path().join(".star/memory.md");
        std::fs::create_dir_all(memory.parent().unwrap()).unwrap();
        std::fs::write(&memory, "existing memory\n").unwrap();
        let mut state = ChatState::test_fixture();
        state.chat_history.clear();
        state.draft_path = None;
        let command = "/memory add explicit new memory";
        state.command_history.push_front(command.into());
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        super::enqueue_user_message(&mut state, command.into(), &tx)
            .await
            .expect("explicit memory command");
        let saved = std::fs::read_to_string(memory).unwrap();
        assert!(saved.starts_with("existing memory\n"));
        assert!(saved.contains("explicit new memory"));
        assert!(rx.try_recv().is_err(), "memory command must stay local");
        assert!(state
            .chat_history
            .iter()
            .any(|entry| entry.content.contains("Saved in")));
    }

    /// 审批等待期间的补充需求仍进入当前回合，不会被当成批准或排到下一回合。
    #[tokio::test]
    async fn steering_during_approval_keeps_the_pending_decision() {
        let mut state = ChatState::test_fixture();
        state.chat_history.clear();
        state.is_processing = true;
        state.is_streaming = true;
        state.active_message_id = Some(7);
        state.next_message_id = 8;
        state.is_awaiting_confirmation = true;
        state.pending_confirmation_entry_idx = Some(0);
        state.pending_tool_call_id = Some("approval-7".into());
        state.current_status_line = Some("Running Bash".into());
        state.chat_history.push(crate::types::ChatEntry::new(
            ChatEntryType::ToolConfirmation,
            String::new(),
        ));
        state.stream_targets.insert(7, state.chat_history.len());
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        // 命中历史去重，避免此回归写入开发者的全局命令历史。
        state
            .command_history
            .push_front("只分析，不要改文件".into());
        super::enqueue_user_message(&mut state, "只分析，不要改文件".into(), &tx)
            .await
            .expect("steering should succeed");
        assert!(matches!(rx.try_recv().expect("message sent"),
            crate::runtime::messages::AgentRequest::SendMessage { message_id: 8, message }
                if message.contains("只分析，不要改文件")));
        assert!(rx.try_recv().is_err(), "steering must not send approval");
        assert!(state.is_awaiting_confirmation);
        assert_eq!(state.pending_tool_call_id.as_deref(), Some("approval-7"));
        assert!(state.pending_user_messages.is_empty());
        assert_eq!(state.current_status_line.as_deref(), Some("Running Bash"));
        let toast = state
            .toast_queue
            .back()
            .expect("steering confirmation toast");
        assert_eq!(toast.message, crate::core::i18n::t1("ui.status.steered"));
        assert!(matches!(
            toast.kind,
            crate::ui::state::store::ToastKind::Info
        ));
        assert_eq!(state.chat_history[1].entry_type, ChatEntryType::User);
        assert_eq!(state.stream_targets.get(&7), Some(&2));
    }

    /// 运行中插入的需求会把助手正在写的那段输出切成两半：前半在用户消息之前，
    /// 后半在之后。**代码块不能被劈开** —— 前半的 ``` 没闭合时，渲染会把后面
    /// 整段（含用户那条消息）当成代码，消息就"插到 markdown 里面"了。
    #[tokio::test]
    async fn steering_splits_an_open_code_block_cleanly() {
        let mut state = ChatState::new();
        state.is_streaming = true;
        state.is_processing = true;
        state.active_message_id = Some(7);

        // 助手正在写一个代码块，围栏还没闭合
        let streaming = "说明文字\n\n```rust\nfn main() {\n";
        let assistant_idx = state.chat_history.len();
        state
            .chat_history
            .push(crate::types::ChatEntry::assistant(streaming.to_string()).with_streaming(true));
        state.stream_targets.insert(7, assistant_idx);

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        super::steer_user_message(
            &mut state,
            "顺便补个测试".to_string(),
            Vec::new(),
            crate::types::InputIntent::CommandEligible,
            &tx,
        )
        .await
        .expect("steering should succeed");

        // 顺序：助手前半 / 用户消息 / 助手后半
        assert_eq!(
            state.chat_history.len(),
            assistant_idx + 3,
            "{:?}",
            state.chat_history
        );
        assert_eq!(
            state.chat_history[assistant_idx].entry_type,
            ChatEntryType::Assistant
        );
        assert_eq!(state.chat_history[assistant_idx].content, "说明文字\n\n");
        assert_eq!(
            state.chat_history[assistant_idx + 1].entry_type,
            ChatEntryType::User
        );
        assert_eq!(
            state.chat_history[assistant_idx + 2].entry_type,
            ChatEntryType::Assistant
        );

        // 代码块整体在后半，前半不留下没闭合的围栏
        let tail = &state.chat_history[assistant_idx + 2].content;
        assert!(
            tail.starts_with("```rust") && tail.contains("fn main() {"),
            "代码块应完整留在后半: {:?}",
            tail
        );
        assert!(
            !state.chat_history[assistant_idx].content.contains("```"),
            "前半不能留下没闭合的围栏: {:?}",
            state.chat_history[assistant_idx].content
        );

        // 后续输出继续落到后半那条
        assert_eq!(
            state.stream_targets.get(&7),
            Some(&(assistant_idx + 2)),
            "后续输出要接着后半那条"
        );

        // 需求确实发出去了
        assert!(rx.try_recv().is_ok(), "需求应当真的被发出去");
    }

    /// 正文不在代码块里时，按段落边界切，两半都是完整段落。
    #[tokio::test]
    async fn steering_splits_at_a_paragraph_boundary() {
        let mut state = ChatState::new();
        state.is_streaming = true;
        state.is_processing = true;
        state.active_message_id = Some(3);

        let assistant_idx = state.chat_history.len();
        state.chat_history.push(
            crate::types::ChatEntry::assistant("第一段。\n\n第二段。\n\n第三段".to_string())
                .with_streaming(true),
        );
        state.stream_targets.insert(3, assistant_idx);

        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        super::steer_user_message(
            &mut state,
            "补充".to_string(),
            Vec::new(),
            crate::types::InputIntent::CommandEligible,
            &tx,
        )
        .await
        .expect("steering should succeed");

        assert_eq!(state.chat_history.len(), assistant_idx + 3);
        assert_eq!(
            state.chat_history[assistant_idx].content,
            "第一段。\n\n第二段。\n\n"
        );
        assert_eq!(state.chat_history[assistant_idx + 2].content, "第三段");
    }

    /// 端到端：画出来的画面里，用户那条消息**不在代码块里面**。
    ///
    /// 这是用户看到的那个现象：围栏没闭合时，渲染会把后面整段（含用户消息）
    /// 都当成代码，消息就"插到 markdown 里面"了。
    #[tokio::test]
    async fn the_steered_message_is_not_rendered_inside_the_code_block() {
        let mut state = ChatState::test_fixture();
        state.is_streaming = true;
        state.is_processing = true;
        state.active_message_id = Some(7);

        let assistant_idx = state.chat_history.len();
        state.chat_history.push(
            crate::types::ChatEntry::assistant("说明文字\n\n```rust\nfn main() {\n".to_string())
                .with_streaming(true),
        );
        state.stream_targets.insert(7, assistant_idx);
        state.rendered_cache.clear();

        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        super::steer_user_message(
            &mut state,
            "顺便补个测试".to_string(),
            Vec::new(),
            crate::types::InputIntent::CommandEligible,
            &tx,
        )
        .await
        .expect("steering should succeed");
        state.rendered_cache.clear();

        let lines = crate::ui::components::chat_history::render_chat_lines(&mut state, 80);
        let texts: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();

        let user_line = texts
            .iter()
            .position(|t| t.contains("顺便补个测试"))
            .expect("用户消息要出现在画面上");
        let code_top = texts
            .iter()
            .position(|t| t.contains('┌'))
            .expect("代码块要有上边框");
        let code_bottom = texts
            .iter()
            .position(|t| t.contains('└'))
            .expect("代码块要有下边框");

        assert!(
            user_line < code_top,
            "用户消息不该落在代码块里（它应该在代码块之前）: {:?}",
            texts
        );
        assert!(code_top < code_bottom, "代码块要完整: {:?}", texts);
    }

    /// 回归：expand 后再 collapse 的 ∴ Thinking 块，文档总高必须缩回折叠态的高度
    /// —— 用户报的现象是「展开后再折叠，大片空白行缩不上去」。
    ///
    /// 状态变化与 `mouse.rs::try_toggle_on_click` 完全同构：切 `expanded_thinking_indices`
    /// 并移除该条目的 `rendered_cache` 强制跨帧重测。
    #[test]
    fn collapsing_an_expanded_thinking_block_shrinks_back_to_the_collapsed_document() {
        let mut state = ChatState::test_fixture();

        let mut entry = crate::types::ChatEntry::assistant("");
        entry.reasoning_content =
            Some("first step of the reasoning\n\nsecond step\nthird line\n".to_string());
        state.chat_history.push(entry);
        let idx = state.chat_history.len() - 1;

        let collapsed =
            crate::ui::components::chat_history::render_chat_lines(&mut state, 80).len() as u16;

        state.expanded_thinking_indices.insert(idx);
        state.rendered_cache.remove(&idx);
        let expanded =
            crate::ui::components::chat_history::render_chat_lines(&mut state, 80).len() as u16;
        assert!(
            expanded > collapsed,
            "展开必须变高：{expanded} <= {collapsed}"
        );

        state.expanded_thinking_indices.remove(&idx);
        state.rendered_cache.remove(&idx);
        let back =
            crate::ui::components::chat_history::render_chat_lines(&mut state, 80).len() as u16;
        assert_eq!(
            back, collapsed,
            "再折叠必须缩回折叠态高度（空白行没缩回去就是这条）"
        );
    }

    /// 回归：`streaming_height_floor` 在流式期间"只增不减"，若用户手动收起后
    /// 它仍生效，会把折叠后的 1 行标题钉在展开时刻的高度 —— 用户报的
    /// 「展开后再折叠，大片空白行缩不上去」。
    ///
    /// 当前默认：流式中的思考块**收起**（自动展开已停用，见
    /// `is_thinking_expanded`），floor 只在手动展开期间被钉到展开高度 ——
    /// 所以路径是：手动展开 → 内容增长钉底 → 收起 → 验证不被 floor 垫回。
    #[test]
    fn collapsing_mid_stream_must_not_be_pinned_by_the_streaming_height_floor() {
        let mut state = ChatState::test_fixture();

        let mut entry = crate::types::ChatEntry::assistant("");
        entry.reasoning_content =
            Some("reasoning alpha\nreasoning beta\nreasoning gamma\n".to_string());
        state.chat_history.push(entry);
        state.chat_history.last_mut().unwrap().is_streaming = Some(true);
        let idx = state.chat_history.len() - 1;

        // 流式默认收起 → 基线是折叠态（1 行标题）的高度。
        let base =
            crate::ui::components::chat_history::render_chat_lines(&mut state, 80).len() as u16;

        // 用户手动展开（走真实点击路径）：流式重测把 floor 钉在展开高度，
        // 这正是下面收起时要对抗的下限。
        assert!(
            crate::ui::events::mouse::try_toggle_on_click(&mut state, idx, 0),
            "点击思考块应展开"
        );
        let expanded =
            crate::ui::components::chat_history::render_chat_lines(&mut state, 80).len() as u16;
        assert!(expanded > base, "手动展开必须变高：{expanded} <= {base}");

        // 流式又长了一段：stale 重测，floor 从此刻起钉在展开高度
        if let Some(r) = state.chat_history[idx].reasoning_content.as_mut() {
            r.push_str("reasoning delta grows the block\n");
        }
        let _ = crate::ui::components::chat_history::render_chat_lines(&mut state, 80);

        // 用户手动收起：floor 从点击帧起作废，折叠后的 1 行标题不许被
        // 钉回展开时刻的高度（大片空白行就是这条）。
        assert!(
            crate::ui::events::mouse::try_toggle_on_click(&mut state, idx, 0),
            "再点击应收起"
        );
        let collapsed =
            crate::ui::components::chat_history::render_chat_lines(&mut state, 80).len() as u16;
        assert!(
            collapsed < expanded,
            "收起必须变矮：{collapsed} >= {expanded}"
        );

        // 流式仍在继续：手动收起过的块**不许被自动化撑开**。
        if let Some(r) = state.chat_history[idx].reasoning_content.as_mut() {
            r.push_str("more content after manual collapse\n");
        }
        let _ = crate::ui::components::chat_history::render_chat_lines(&mut state, 80);
        let after_growth =
            crate::ui::components::chat_history::render_chat_lines(&mut state, 80).len() as u16;
        assert!(
            after_growth <= collapsed,
            "用户手动收起后，自动化不许再撑开它：{after_growth} > {collapsed}"
        );
    }

    /// 回归：工具调用之后 `stream_targets` 是**悬空**的（指向
    /// `chat_history.len()`，等下一段内容再建一条助手条目）。
    /// 那个窗口里插入需求会越界 panic（index out of bounds）。
    #[tokio::test]
    async fn steering_while_the_stream_target_dangles_does_not_panic() {
        let mut state = ChatState::test_fixture();
        state.is_streaming = true;
        state.is_processing = true;
        state.active_message_id = Some(11);

        // 助手那条已经收尾，工具调用条目也进去了；流的落点悬空在末尾
        state.chat_history.push(
            crate::types::ChatEntry::assistant("我要先看看这个文件".to_string())
                .with_streaming(false),
        );
        state.chat_history.push(crate::types::ChatEntry::tool_call(
            "Read",
            crate::types::StarToolCall {
                id: "call-1".to_string(),
                call_type: "function".to_string(),
                function: crate::types::StarToolCallFunction {
                    name: "Read".to_string(),
                    arguments: "{}".to_string(),
                },
            },
        ));
        state.stream_targets.insert(11, state.chat_history.len());
        assert_eq!(
            state.stream_targets.get(&11),
            Some(&state.chat_history.len()),
            "前提：落点是悬空的"
        );

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        super::steer_user_message(
            &mut state,
            "顺便补个测试".to_string(),
            Vec::new(),
            crate::types::InputIntent::CommandEligible,
            &tx,
        )
        .await
        .expect("steering should not panic");

        // 需求照常显示，也照常发出去
        assert!(state
            .chat_history
            .iter()
            .any(|e| e.content == "顺便补个测试"));
        assert!(rx.try_recv().is_ok());

        // 流的落点必须挪到用户消息之后 —— 否则下一段助手内容会被追加到用户那条上
        let user_idx = state
            .chat_history
            .iter()
            .position(|e| e.content == "顺便补个测试")
            .expect("用户消息在");
        assert!(
            state.stream_targets.get(&11).copied().unwrap_or(0) > user_idx,
            "落点必须在用户消息之后: {:?}",
            state.stream_targets
        );
    }
}

#[cfg(test)]
mod local_command_tests {
    use super::{parse_submitted_slash_command, truncate_local_command_output};

    #[test]
    fn plugin_slash_arguments_preserve_quoted_and_empty_values() {
        assert_eq!(
            parse_submitted_slash_command(r#"/fixture-check --path "a b" """#),
            Some((
                "fixture-check".to_string(),
                vec!["--path".to_string(), "a b".to_string(), String::new()],
            ))
        );
    }

    #[test]
    fn plugin_slash_arguments_keep_original_spacing_and_literals() {
        for (input, expected) in [
            (
                r#"/fixture-check "two  words" 'single quoted'"#,
                vec!["two  words", "single quoted"],
            ),
            (
                r#" /fixture-check   C:\work\file.rs  don't 用户的路径 "#,
                vec![r"C:\work\file.rs", "don't", "用户的路径"],
            ),
            ("/fixture-check\t\"a\tb\"\n''", vec!["a\tb", ""]),
            (
                r#"/fixture-check output="two words" "unclosed"#,
                vec!["output=two words", "\"unclosed"],
            ),
        ] {
            let (name, args) = parse_submitted_slash_command(input).expect("非空插件命令");
            assert_eq!(name, "fixture-check", "{input:?}");
            assert_eq!(args, expected, "{input:?}");
        }
    }

    #[test]
    fn slash_submission_preserves_command_names_and_empty_input() {
        for input in ["", " / \t", "plain text"] {
            assert_eq!(parse_submitted_slash_command(input), None, "{input:?}");
        }
        for input in ["/fixture-check", "  /fixture-check \t", "/ fixture-check"] {
            assert_eq!(
                parse_submitted_slash_command(input),
                Some(("fixture-check".to_string(), Vec::new())),
                "{input:?}"
            );
        }
        assert_eq!(
            parse_submitted_slash_command(r#"/fixture-"check --path "a b""#),
            Some((
                "fixture-\"check".to_string(),
                vec!["--path".to_string(), "a b".to_string()]
            ))
        );
    }

    #[test]
    fn slash_submission_keeps_builtin_alias_subcommand_and_prefix_resolution() {
        for input in [
            r#"/memory add "fact  with  spaces" """#,
            "/?",
            "/resum sample-session",
            "/plugin commands fixture",
        ] {
            let parsed =
                crate::commands::system::parse_command(input).expect("现有内置命令解析应命中");
            assert_eq!(
                parse_submitted_slash_command(input),
                Some((
                    parsed.path[0].clone(),
                    crate::commands::system::parsed_command_args(&parsed)
                )),
                "{input:?}"
            );
        }
    }

    #[test]
    fn short_output_passes_through_untouched() {
        assert_eq!(truncate_local_command_output("ok\n"), "ok\n");
    }

    #[test]
    fn long_output_keeps_head_and_tail() {
        // 不动环境变量（单测并行，set_var 会漏给别的测试）：默认上限 8000，
        // 直接喂一段更长的。
        let out = truncate_local_command_output(&format!(
            "{}{}{}",
            "H".repeat(100),
            "M".repeat(20_000),
            "T".repeat(100)
        ));
        assert!(out.starts_with("HHHH"));
        assert!(out.ends_with("TTTT"));
        assert!(out.contains("chars omitted"));
    }

    #[test]
    fn multibyte_output_does_not_split_a_char() {
        // 4 个汉字 × 3000 = 12000 字符，超过默认 8000 上限
        let out = truncate_local_command_output(&"编译错误".repeat(3000));
        assert!(out.starts_with('编'));
        assert!(out.contains("chars omitted"));
        // 按字符切而不是按字节切：切点不会落在汉字中间产生替换字符
        assert!(!out.contains('\u{FFFD}'));
    }

    /// 极小上限也不能越界：旧实现里 `head_len` / `tail_len` 没有夹到 `chars.len()`。
    #[test]
    fn tiny_limit_never_slices_out_of_bounds() {
        let text = "编译错误";
        for limit in 0..=12 {
            let out = super::truncate_local_command_output_with_limit(text, limit);
            assert!(!out.contains('\u{FFFD}'), "limit={limit}: {out}");
            if limit >= 3 && text.chars().count() > limit {
                assert!(out.contains("chars omitted"), "limit={limit}: {out}");
            }
        }
        assert_eq!(
            super::truncate_local_command_output_with_limit("abcdef", 3),
            "ab\n\n... [3 chars omitted] ...\n\nf"
        );
    }
}

#[cfg(test)]
mod detail_input_action_tests {
    use super::*;

    fn insert_task(
        state: &mut ChatState,
        id: &str,
        status: crate::types::AgentTaskStatus,
        agent_type: &str,
    ) {
        state.active_agent_tasks.insert(
            id.to_string(),
            crate::ui::state::store::AgentTaskInfo {
                task_id: id.to_string(),
                agent_type: agent_type.to_string(),
                description: "task".into(),
                status,
                tool_use_count: 0,
                tokens: 0,
                is_async: true,
                is_resolved: false,
                is_error: false,
                last_tool_info: None,
                name: None,
                task_description: None,
                started_at: std::time::Instant::now(),
                finished_at: None,
                sub_entries: Vec::new(),
                entry_idx: 0,
                handoff_summary: None,
            },
        );
    }

    #[test]
    fn detail_input_action_covers_terminal_paused_running_closed_and_bash() {
        use crate::types::AgentTaskStatus;
        let mut state = ChatState::test_fixture();
        insert_task(&mut state, "run-1", AgentTaskStatus::Running, "Explore");
        insert_task(&mut state, "pause-1", AgentTaskStatus::Paused, "Explore");
        insert_task(&mut state, "fail-1", AgentTaskStatus::Failed, "Explore");
        insert_task(&mut state, "done-1", AgentTaskStatus::Completed, "Explore");
        insert_task(&mut state, "kill-1", AgentTaskStatus::Killed, "Explore");
        insert_task(&mut state, "rej-1", AgentTaskStatus::Rejected, "Explore");
        insert_task(&mut state, "bash-1", AgentTaskStatus::Failed, "BashTask");

        assert_eq!(
            detail_input_action(&state, "run-1"),
            DetailInputAction::LiveQueueInput
        );
        assert_eq!(
            detail_input_action(&state, "pause-1"),
            DetailInputAction::ResumeFromCheckpoint
        );
        assert_eq!(
            detail_input_action(&state, "fail-1"),
            DetailInputAction::ResumeFromCheckpoint
        );
        assert_eq!(
            detail_input_action(&state, "done-1"),
            DetailInputAction::ResumeFromCheckpoint
        );
        assert_eq!(
            detail_input_action(&state, "kill-1"),
            DetailInputAction::ResumeFromCheckpoint
        );
        assert_eq!(
            detail_input_action(&state, "rej-1"),
            DetailInputAction::ExplainUnavailable
        );
        assert_eq!(
            detail_input_action(&state, "bash-1"),
            DetailInputAction::ExplainUnavailable
        );

        // 关闭标记覆盖一切非运行分支：关闭后永不进入 Resume。
        state.closed_subagent_tasks.insert("fail-1".into());
        assert_eq!(
            detail_input_action(&state, "fail-1"),
            DetailInputAction::ExplainUnavailable
        );
    }
}

use crate::agent::agent_core::Agent;
use crate::agent::agent_llm::LlmResult;
use crate::agent::loop_engineering::{LoopBudgetStop, LoopState, RecoveryManager};
use crate::agent::messaging::AgentEvent;
use crate::agent::nudges;
use crate::agent::tool_routing::{
    build_tool_selection_system_message, resolved_tool_loop_repeat_threshold,
    select_tools_for_turn_for_client, ToolSelection,
};
use crate::agent::{hooks, tool_helpers};
use crate::types::{StarMessage, StarToolCall, ToolResult};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

/// 主 agentic 循环的执行结果
type LoopResult = Result<Vec<StarMessage>, (Vec<StarMessage>, AgentEvent)>;

/// 受保护的最近工具结果条数：这些结果一个字都不动
///
/// 模型请求一个工具，结果在**下一轮**才会被它读到 —— 而"释放"是在每轮开头跑的。
/// 所以只要保护窗口小于"请求→读到"的距离，就等于在模型看之前把答案撕了。取 4 是
/// 因为一轮里并行调好几个工具很常见（`join_all`），保护窗口得能装下一整轮。
use crate::agent::message_processing::KEEP_RECENT_TOOL_RESULTS;

/// 旧工具结果的压缩门槛（字符数）
///
/// 原来是 10_000 **字节**。这里放宽并改成按字符算：一次网页搜索（3 条正文摘录）
/// 通常几千字符，落在门槛以下，于是完全不受影响。
const RELEASE_THRESHOLD_CHARS: usize = 20_000;

/// 压缩后保留的开头字符数
const RELEASE_HEAD_CHARS: usize = 1_500;

/// 压缩后保留的结尾字符数
///
/// 留尾巴是因为命令输出的结论往往在最后（错误摘要、退出码、统计行）。
const RELEASE_TAIL_CHARS: usize = 500;

/// 把一条超长的旧工具结果压成"头 + 省略标记 + 尾"
///
/// 标记只说明省略了多少，不给模型任何"重新搜索/重新读取"的指令 —— 原来的措辞正是
/// 反复联网搜索的直接诱因。
fn release_summary(content: &str, char_count: usize) -> String {
    debug_assert!(char_count > RELEASE_THRESHOLD_CHARS);

    let head: String = content.chars().take(RELEASE_HEAD_CHARS).collect();
    let tail: String = content
        .chars()
        .skip(char_count.saturating_sub(RELEASE_TAIL_CHARS))
        .collect();
    let omitted = char_count
        .saturating_sub(RELEASE_HEAD_CHARS)
        .saturating_sub(RELEASE_TAIL_CHARS);

    format!(
        "{}\n\n[... {} of {} characters omitted from this earlier tool result to save context; \
         the first {} and last {} characters are shown ...]\n\n{}",
        head, omitted, char_count, RELEASE_HEAD_CHARS, RELEASE_TAIL_CHARS, tail
    )
}

/// [`Agent::release_stale_tool_results`] 的实际逻辑，返回 `(条数, 回收的字符数)`
///
/// 抽成自由函数纯粹是为了可测：这段逻辑不碰 `Agent` 的任何字段，没必要为了测它去
/// 造一个真的 agent（构造要读配置、建 LLM 客户端）。
fn release_stale_tool_results_in(messages: &mut Vec<StarMessage>) -> (usize, usize) {
    use crate::agent::compact::tool_output_compact::EXEMPT_TOOLS;

    let protected_from = crate::agent::message_processing::recent_tool_boundary(messages);
    let messages = &mut messages[..protected_from];
    let tool_name_map = Agent::collect_tool_name_map(messages);
    let mut released_count = 0usize;
    let mut released_chars = 0usize;

    for msg in messages.iter_mut() {
        if msg.role != "tool" {
            continue;
        }
        let is_exempt = msg
            .tool_call_id
            .as_ref()
            .and_then(|id| tool_name_map.get(id))
            .map(|tool_name| EXEMPT_TOOLS.iter().any(|e| e == tool_name))
            .unwrap_or(false);
        if is_exempt {
            continue;
        }

        let Some(content) = &msg.content else {
            continue;
        };
        if content.len() <= RELEASE_THRESHOLD_CHARS {
            continue;
        }
        let char_count = content.chars().count();
        if char_count <= RELEASE_THRESHOLD_CHARS {
            continue;
        }

        let released = release_summary(content, char_count);
        released_chars += char_count.saturating_sub(released.chars().count());
        msg.content = Some(released);
        released_count += 1;
    }

    (released_count, released_chars)
}

/// 把运行中插入的需求取出来，插进对话（作为 user 角色消息）。
///
/// 返回真正插进去的条数。空白的忽略 —— 那不是需求。
///
/// 队列里的每条消息只会被取走一次（`try_next`），所以同一条不会既被当前这轮
/// 消费、又被下一轮重复消费。
fn drain_steering_messages(
    queue: Option<&Arc<crate::agent::messaging::AsyncMessageQueue<(u64, crate::types::UserInput)>>>,
    messages: &mut Vec<StarMessage>,
) -> usize {
    let Some(queue) = queue else {
        return 0;
    };
    let mut injected = 0usize;
    while let Some((steer_id, input)) = queue.try_next() {
        if input.text.trim().is_empty() && input.images.is_empty() {
            continue;
        }
        crate::utils::logging::append_debug_log_line(&format!(
            "[AGENT] Steering message injected (id={}): {}",
            steer_id,
            input.text.chars().take(120).collect::<String>()
        ));
        let mut message = StarMessage::user(input.text);
        message.images = input.images;
        messages.push(message);
        injected += 1;
    }
    injected
}

/// 子代理终态通知在状态行/日志里的紧凑文案。
///
/// `status_label` 来自 `TaskNotification::status_str()`：有 handoff 时是
/// `HandoffStatus::as_str()`（completed / partial / max_turns / budget_exhausted /
/// timeout / cancelled / paused / failed ...）。`partial` 必须显示成「部分完成」，
/// 不能落到普通 `Failed (incomplete)`；通知卡片（`notification::ui_payload`）的
/// `PARTIAL COMPLETION` 前缀与之语义一致。
fn short_status_for_label(status_label: &str) -> &'static str {
    match status_label {
        "completed" => "Done",
        "paused" => "Paused (resumable)",
        "partial" => "Partial (incomplete)",
        "max_turns" => "Max turns reached (incomplete)",
        "timeout" => "Timeout (incomplete)",
        "cancelled" => "Cancelled",
        "budget_exhausted" => "Budget exhausted (incomplete)",
        _ => "Failed (incomplete)",
    }
}

impl Agent {
    /// 取走运行中切进来的模型选择，套到本回合的 client 上。
    ///
    /// 用户在 agent 还在跑的时候切模型：改动落在**下一次请求**上 ——
    /// （"/model … applies the change without waiting for the
    /// current response to finish"）与 OpenCode（"changes admitted after the
    /// provider-turn boundary apply to the next provider turn"）。既不是等整轮
    /// 结束，也不是打断当前请求。
    ///
    /// 解析失败（provider 不存在之类）不在这里报错：权威的判定在轮末由
    /// `apply_runtime_settings` 给出并回执给 UI。这里只跳过，让这一轮继续用
    /// 旧模型跑完 —— 报错会把整个回合打断，代价太大。
    pub(crate) async fn adopt_pending_model_switch(&mut self) {
        let Some(pending) = crate::agent::model_switch::take(&self.model_switch_cell).await else {
            return;
        };

        // 切换前后各发一个事件：PreModelSwitch 给 hook 一个收尾/记账的机会，
        // PostModelSwitch 用来记录"最后生效的模型是什么"。hook 失败不影响切换。
        Self::emit_model_switch_hook(
            &self.config,
            "PreModelSwitch",
            &pending.model,
            pending.provider_id.as_deref(),
        )
        .await;

        match crate::agent::model_switch::resolve(
            &pending.model,
            pending.provider_id.as_deref(),
            &self.client,
        )
        .await
        {
            Ok(resolved) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[ModelSwitch] applied mid-turn: model={} provider={:?}",
                    resolved.model, resolved.provider_id
                ));
                crate::agent::model_switch::apply_to_client(&mut self.client, &resolved);
                Self::emit_model_switch_hook(
                    &self.config,
                    "PostModelSwitch",
                    &resolved.model,
                    resolved.provider_id.as_deref(),
                )
                .await;
            }
            Err(reason) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[ModelSwitch] mid-turn switch skipped: {}",
                    reason
                ));
            }
        }
    }

    /// 模型切换前后的生命周期事件发射。hook 出错只记日志，不影响切换本身。
    async fn emit_model_switch_hook(
        config: &crate::core::config::Config,
        name: &str,
        model: &str,
        provider_id: Option<&str>,
    ) {
        let Ok(root) = config.session_hook_root() else {
            return;
        };
        let event = match crate::core::hooks::store::ManagedHookEvent::parse(name) {
            Some(event) => event,
            None => return,
        };
        let args = serde_json::json!({ "model": model, "provider_id": provider_id });
        crate::runtime::hooks::emit_lifecycle_hook(
            Some(root.as_path()),
            event,
            "",
            "model_switch",
            Some("ModelSwitch"),
            Some(&args.to_string()),
            &config.hook_once_ledger,
        )
        .await;
    }

    /// 执行主 agentic 循环。
    ///
    /// 事件通过 `event_tx` 实时发送，由调用方通过 `event_rx` 接收。
    pub(crate) async fn run_agentic_loop(
        &mut self,
        user_input: &str,
        routing_input: &str,
        messages: &mut Vec<StarMessage>,
        all_tools: &[crate::types::StarTool],
        shortlist_profile: &str,
        history_len: usize,
        _initial_tool_selection: &ToolSelection,
    ) -> LoopResult {
        let mut current_turn = 0i32;
        let mut stop_hook_active = false;
        let max_turns = {
            let t = self.config.max_session_turns();
            if t <= 0 {
                200
            } else {
                t
            }
        };
        let skip_verification =
            crate::agent::policies::automation::should_skip_verification(routing_input);
        let mut verification_required = crate::agent::tool_helpers::VerificationState::default();
        let tool_loop_repeat_threshold = resolved_tool_loop_repeat_threshold();
        let mut tool_signature_history: VecDeque<String> = VecDeque::new();
        let mut tool_loop_interventions = 0usize;
        let mut nudge_interventions = 0usize;
        let mut consecutive_read_only_turns = 0usize;
        let mut file_read_tracker: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        // 初始化恢复管理器，从环境变量读取后备模型/provider
        let mut fallback_providers: Vec<String> = Vec::new();
        if let Ok(fb) = std::env::var("STAR_FALLBACK_MODEL") {
            fallback_providers.push(fb);
        }
        if let Ok(fb) = std::env::var("STAR_FALLBACK_BASE_URL") {
            fallback_providers.push(fb);
        }
        let mut recovery_manager = RecoveryManager::new(fallback_providers);

        // 延迟初始化 ContextEngine（首次使用时才做 I/O）
        self.lazy_init().await;
        let mut loop_state = LoopState::new(max_turns as usize);
        if self.config.subagent_type == Some(crate::core::agents::SubagentType::Explorer) {
            loop_state.configure_explorer_budget(self.config.subagent_search_breadth);
        }

        // Main loop
        // 本 loop 的第一个 turn 即「用户回合首轮」（agent_run 为每条用户消息新建
        // fresh Agent）。之后各 turn 的 `first` 标注为 0。
        self.loop_first_turn = true;
        self.compacted_since_last_response = false;
        while current_turn < max_turns && loop_state.should_continue() {
            current_turn += 1;
            loop_state.next_turn();
            self.journal_turn = u32::try_from(current_turn).ok();
            if current_turn > 1 {
                self.loop_first_turn = false;
            }

            // 归零本结构的输出 token 计数与续写计数。
            //
            // 注意 LoopState 里那个同名的 ToolCallBudget::reset_turn 已经由
            // 上面的 next_turn() 调过了——但那是"每轮工具调用次数"预算，与
            // TokenBudgetTracker 的"输出 token / 续写次数"是两个独立结构。
            // 本结构此前没有任何调用者，turn_output_tokens 会跨整个 session
            // 单调累加，一旦累计续写达到 max_continuations（默认 5），
            // "输出截断 → 注入续写指令继续"的机制对剩余整个会话永久失效。
            self.token_budget_tracker.reset_turn();

            // 记录到当前 turn 开始前的安全边界上下文（本轮后续工具结果会再刷新）。
            if self.config.subagent_type.is_some() {
                self.run_exit
                    .record_safe_boundary(messages, (current_turn - 1) as u32);
            }

            // Abort check
            if self.is_aborted() {
                let _ = self.consume_hook_results(messages);
                crate::utils::logging::append_debug_log_line(&format!(
                    "[AGENT] Loop exited: {} (turn={})",
                    StopReason::Aborted,
                    current_turn,
                ));
                return Err((messages.clone(), AgentEvent::Done));
            }

            if let Err(reason) = self.consume_hook_results(messages) {
                return Err((messages.clone(), AgentEvent::Error(reason)));
            }

            // 消费运行中插入的需求（steering）
            //
            // 用户在 agent 还在跑的时候又提了一条要求，这条必须进**当前这一轮**
            // 的对话，而不是等本轮跑完才发出去 —— 否则 agent 可能已经沿着错误
            // 的方向跑完了，用户还要再等一整轮才看得到自己的补充被采纳。
            //
            // 位置：每轮 turn 的开头，紧挨着 SubAgent 通知的注入点。插进去的
            // 是 user 角色消息，下一次调用模型时就在请求里。
            drain_steering_messages(self.steering_queue.as_ref(), messages);

            // 消费异步 SubAgent 完成通知（注入为 user-role 消息；唯一消费端，避免双写）。
            if let Some(ref queue) = self.async_notification_queue {
                let drained = {
                    let mut q = queue.lock().await;
                    q.drain_for_next_turn()
                };
                for notification in drained {
                    let status_label = notification.status_str().to_string();
                    let notification_message = notification.to_message();
                    // 若尾部已有未回复的 user 消息（例如 steering 先注入），合并进去保持角色交替干净。
                    if let Some(last) = messages.last_mut().filter(|m| {
                        m.role == "user"
                            && m.tool_call_id.is_none()
                            && m.tool_calls.as_ref().is_none_or(Vec::is_empty)
                    }) {
                        let existing = last.content.take().unwrap_or_default();
                        last.content = Some(format!(
                            "{existing}\n\n{}",
                            notification_message.content.unwrap_or_default()
                        ));
                    } else {
                        messages.push(notification_message);
                    }
                    // 记录最近交付的 task_id，便于去重诊断。
                    self.run_exit.partial_messages.lock().ok().map(|_| ());

                    // UI 可见反馈：状态行给一条紧凑终态；完整 evidence、未完成范围
                    // 与恢复信息由下面的 AgentTaskUpdate 结构化卡片承载。不要把这些
                    // 交接文本伪装成 assistant 正文，更不要把内部 Agent(resume=...)
                    // 调用参数直接拼给用户。
                    let short_status = short_status_for_label(&status_label);
                    let note = format!(
                        "[SubAgent {}] {} — {}",
                        notification.task_id, short_status, notification.summary
                    );
                    self.emit_direct_chunk(crate::types::StreamingChunk::assistant_note(
                        note.clone(),
                    ));

                    let payload = notification
                        .ui_payload()
                        .with_originating_tool_call_id(notification.tool_use_id.clone())
                        .with_run_id(notification.run_id.clone());
                    self.emit_direct_chunk(crate::types::StreamingChunk::agent_task_update(
                        payload,
                    ));

                    crate::utils::logging::append_debug_log_line(&format!(
                        "[SubAgent] notification injected into main context and surfaced to UI: {}",
                        note
                    ));
                }
            }

            // 消费 Agent 间消息（hub mailbox → user-role XML 注入）。
            //
            // lead 与 worker 跑的是同一份 agent_loop，所以这段写一次两个身份
            // 同时受益：worker 在自己的每个 turn 开头消费发给它的消息，
            // lead 同理。见 docs/03-agent-messaging.md §4/§5。
            if let (Some(hub), Some(identity)) = (self.agent_hub.clone(), self.hub_identity.clone())
            {
                let drained = {
                    let mut router = hub.lock().await;
                    router.drain(&identity)
                };
                for msg in drained {
                    // UI 侧短注（不进对话正文，只让用户知道有 agent 来信）
                    self.emit_direct_chunk(crate::types::StreamingChunk::assistant_note(format!(
                        "[message from {}] {}",
                        msg.from, msg.summary
                    )));
                    messages.push(crate::types::StarMessage::new("user", Some(msg.to_xml())));
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[AgentHub] injected message {} from {} into turn {}",
                        msg.id, msg.from, current_turn
                    ));
                }
            }

            // Inject loop state context if there have been failures
            if loop_state.consecutive_failures > 0 {
                let context_summary = loop_state.generate_context_summary();
                crate::utils::logging::append_debug_log_line(&format!(
                    "[LOOP_CONTEXT] turn={}, failures={}: {}",
                    current_turn, loop_state.consecutive_failures, context_summary
                ));
            }

            // Compression Check
            //
            // 例行压缩（tool_output_compact / micro_compact / 旧工具结果释放与预算裁剪）
            // 会原地改写历史中段，只在用户回合边界执行；回合内保留紧急兜底
            // （agent_llm::prepare_llm_call 的 80% 预压缩、force_compact_before_send、
            // 90% 预算提示）。边界判定见 `message_processing::is_user_turn_boundary`。
            if let Err(reason) = self
                .run_compression_check(user_input, messages, current_turn)
                .await
            {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[WARN] Context compression failed: {} — continuing anyway",
                    reason,
                ));
            }

            if let Err(reason) = self.consume_hook_results(messages) {
                return Err((messages.clone(), AgentEvent::Error(reason)));
            }

            // 子代理协作式暂停/墙钟/请求预算在安全边界裁决：
            // 确认暂停时返回 Ok(messages)，让外层正常交还上下文并保存检查点。
            if self.config.subagent_type.is_some() {
                if self.run_exit.timed_out_or_now() {
                    self.run_exit
                        .timed_out
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.run_exit.set_label("timeout");
                    self.run_exit
                        .record_safe_boundary(messages, (current_turn - 1) as u32);
                    return Err((
                        messages.clone(),
                        AgentEvent::Error("Subagent time budget exceeded".to_string()),
                    ));
                }
                if self
                    .run_exit
                    .pause_requested
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    // 没有正在执行的请求/工具（本检查点位于 turn 之间）：确认暂停。
                    self.run_exit
                        .pause_confirmed
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.run_exit.set_label("paused");
                    self.run_exit
                        .record_safe_boundary(messages, (current_turn - 1) as u32);
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[AGENT] subagent paused at safe boundary (turn={})",
                        current_turn - 1
                    ));
                    return Ok(messages.clone());
                }
                if self.run_exit.request_budget_remaining() == Some(0) {
                    self.run_exit
                        .request_budget_exhausted
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.run_exit.set_label("request_budget");
                    self.run_exit
                        .record_safe_boundary(messages, (current_turn - 1) as u32);
                    return Err((
                        messages.clone(),
                        AgentEvent::Error("Subagent provider request budget exhausted".to_string()),
                    ));
                }
            }

            // Tool Selection and LLM Call
            crate::utils::logging::append_debug_log_line(&format!(
                "[AGENT] Turn {} starting execute_turn",
                current_turn
            ));
            let turn_result = self
                .execute_turn(
                    user_input,
                    routing_input,
                    messages,
                    all_tools,
                    shortlist_profile,
                    current_turn,
                    skip_verification,
                    &mut verification_required,
                    tool_loop_repeat_threshold,
                    &mut tool_signature_history,
                    &mut tool_loop_interventions,
                    &mut nudge_interventions,
                    &mut consecutive_read_only_turns,
                    &mut file_read_tracker,
                    &mut recovery_manager,
                    &mut loop_state,
                    history_len,
                )
                .await;

            crate::utils::logging::append_debug_log_line(&format!(
                "[AGENT] Turn {} completed: {:?}",
                current_turn,
                match &turn_result {
                    TurnResult::Continue => "Continue",
                    TurnResult::Done => "Done",
                    TurnResult::Error(_) => "Error",
                }
            ));

            if self.config.subagent_type.is_some() {
                self.run_exit
                    .record_safe_boundary(messages, (current_turn) as u32);
            }

            match turn_result {
                TurnResult::Continue => {
                    // 工具执行期间到达的暂停请求在 turn 边界确认。
                    if self.config.subagent_type.is_some()
                        && self
                            .run_exit
                            .pause_requested
                            .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        self.run_exit
                            .pause_confirmed
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        self.run_exit.set_label("paused");
                        return Ok(messages.clone());
                    }
                    continue;
                }
                TurnResult::Done => {
                    if self.config.subagent_type.is_some()
                        && self
                            .run_exit
                            .pause_requested
                            .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        self.run_exit
                            .pause_confirmed
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        self.run_exit.set_label("paused");
                        return Ok(messages.clone());
                    }
                    // 唤醒重试（agent teams：「messaging a stuck teammate
                    // wakes it to retry immediately」）。带 hub 身份的 agent 在
                    // turn 收尾时若邮箱里躺着未消费的消息，绝不能就此收工 ——
                    // 把下一条消息当新 turn 的输入继续跑，而不是把收掉 turn 的
                    // 结果带进下一个进程事件。
                    if hub_has_pending_mail(self.agent_hub.as_ref(), self.hub_identity.as_deref())
                        .await
                    {
                        continue;
                    }
                    // 后台 SubAgent 还在跑时不能收工（2.1.196：派出的
                    // 后台任务完成时会通知，主循环必须活着等通知）。模型说 Done
                    // 只代表它此刻没别的事可做 —— `<task-notification>` 只在
                    // run_agentic_loop 每轮 turn 开头注入（drain_for_next_turn），
                    // 循环退出后队列里的终态通知永久无人消费，用户就永远等不到
                    // 汇总（本次事故：主 agent turn 2 即退出，3 个后台 Explore
                    // 的结果烂在队列里）。
                    //
                    // 两个动作：
                    // 1. 有就绪通知 → continue 直接进入下一轮注入；
                    // 2. 都还在跑 → 等待第一个终态（abort / 全部返回 / 超时兜底
                    //    醒来），醒来后也 continue —— 终态已在队列里，下一轮
                    //    开头的 drain 会注入并让模型汇总。
                    if self.has_ready_subagent_notifications().await {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[AGENT] turn done but {} background subagent notification(s) pending; continuing to consume (turn={})",
                            self.pending_subagent_notification_count().await,
                            current_turn,
                        ));
                        continue;
                    }
                    if self.has_inflight_subagents().await {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[AGENT] turn done but background subagent(s) still running; waiting for completion (turn={})",
                            current_turn,
                        ));
                        // 明确告诉用户在等什么 —— 否则这段等待在界面上就是
                        // 「卡壳」：spinner 在转但没有任何新输出（本次事故的
                        // 用户观感）。
                        self.emit_direct_chunk(crate::types::StreamingChunk::assistant_note(
                            "Waiting for background subagent(s) to finish…".to_string(),
                        ));
                        match self.wait_for_background_subagents().await {
                            crate::agent::agent_core::BackgroundWaitOutcome::GotNotifications
                            | crate::agent::agent_core::BackgroundWaitOutcome::GotInput => {
                                // 下一轮边界统一注入结果或新输入，等待层不消费消息。
                                continue;
                            }
                            crate::agent::agent_core::BackgroundWaitOutcome::Aborted => {
                                return Err((messages.clone(), AgentEvent::Done));
                            }
                            crate::agent::agent_core::BackgroundWaitOutcome::TimedOut => {
                                // 等超时仍不能把子代理结果当“不存在”悄悄收工：
                                // 为仍在跑的子代理本地生成 Timeout 状态包（含已知部分证据），直接写进 main 上下文。
                                let delivered =
                                    self.deliver_abandoned_subagent_timeouts(messages).await;
                                // 提示必须与事实一致：只有确实写入了交接包才说已注入。
                                // 数量为 0 说明超时那一刻已没有在途任务（它们恰好刚完成，
                                // 真实通知已在队列里），不能谎称注入过任何东西。
                                let note = if delivered > 0 {
                                    format!(
                                        "{delivered} background subagent(s) exceeded the wait budget; timeout handoff packages with partial evidence have been injected into this session."
                                    )
                                } else {
                                    "The wait for background subagent(s) ended without any task still running; no timeout handoff was needed.".to_string()
                                };
                                self.emit_direct_chunk(
                                    crate::types::StreamingChunk::assistant_note(note),
                                );
                                if self.has_ready_subagent_notifications().await {
                                    continue;
                                }
                                // 继续走收尾 hooks，但 main 已经拿到可汇报的 Timeout 包。
                            }
                        }
                    }
                    match self
                        .run_completion_hooks(user_input, messages, &mut stop_hook_active)
                        .await
                    {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(event) => return Err((messages.clone(), event)),
                    }
                    // 子任务收尾与投递共用路由锁：有信则续跑，无信则原子关闭寻址。
                    // lead 保持常驻，由同一个到信信号唤醒下一个用户回合。
                    if let (Some(hub), Some(identity)) = (&self.agent_hub, &self.hub_identity) {
                        if !hub.lock().await.close_if_idle(identity) {
                            continue;
                        }
                    }
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[AGENT] Loop exited: {} (turn={})",
                        StopReason::Completed,
                        current_turn,
                    ));
                    return Ok(messages.clone());
                }
                TurnResult::Error(event) => {
                    if self.config.subagent_type.is_some() {
                        // 暂停请求若打断了在途请求/工具批次，流已退出、无工具在跑：
                        // 这就是安全边界，确认暂停并保存上下文，而不是把它当失败丢弃。
                        if self
                            .run_exit
                            .pause_requested
                            .load(std::sync::atomic::Ordering::SeqCst)
                            && !self.run_exit.timed_out_or_now()
                            && !self.is_aborted()
                            && !self
                                .abort_flag
                                .as_ref()
                                .is_some_and(|f| f.load(std::sync::atomic::Ordering::SeqCst))
                        {
                            self.run_exit
                                .pause_confirmed
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                            self.run_exit.set_label("paused");
                            self.run_exit
                                .record_safe_boundary(messages, (current_turn) as u32);
                            self.consume_hook_results(messages).ok();
                            return Ok(messages.clone());
                        }
                        self.run_exit
                            .record_safe_boundary(messages, (current_turn) as u32);
                        if self.run_exit.timed_out_or_now() {
                            self.run_exit.set_label("timeout");
                        } else if self
                            .run_exit
                            .request_budget_exhausted
                            .load(std::sync::atomic::Ordering::SeqCst)
                        {
                            self.run_exit.set_label("request_budget");
                        }
                    }
                    let consumed = self.consume_hook_results(messages);
                    let event = if self.is_aborted() {
                        AgentEvent::Done
                    } else if let Err(reason) = consumed {
                        AgentEvent::Error(reason)
                    } else {
                        event
                    };
                    return Err((messages.clone(), event));
                }
            }
        }

        // Max turns reached or loop stopped: clear synchronous decisions before handing back.
        if let Err(reason) = self.consume_hook_results(messages) {
            return Err((messages.clone(), AgentEvent::Error(reason)));
        }
        if self.config.subagent_type.is_some() {
            self.run_exit
                .record_safe_boundary(messages, (current_turn) as u32);
            self.run_exit
                .set_label(if loop_state.budget_stop_label == Some("tool_budget") {
                    "tool_budget"
                } else {
                    "max_turns"
                });
        }
        let stop_reason = match loop_state.budget_stop() {
            Some(LoopBudgetStop::ConsecutiveFailures) => StopReason::ConsecutiveFailures,
            _ => StopReason::MaxTurns,
        };
        crate::utils::logging::append_debug_log_line(&format!(
            "[AGENT] Loop exited: {} (turn={}, consecutive_failures={})",
            stop_reason, current_turn, loop_state.consecutive_failures,
        ));
        Err((
            messages.clone(),
            AgentEvent::Error(format!(
                "{}: {}{}",
                stop_reason,
                loop_state.format_status(),
                loop_state
                    .budget_stop_label
                    .map(|l| format!(" (budget_stop={l})"))
                    .unwrap_or_default()
            )),
        ))
    }

    /// 保存可靠的末轮正文，但始终保留限额错误；意外工具调用绝不执行或伪造结果。
    fn finish_budget_summary(
        &mut self,
        messages: &mut Vec<StarMessage>,
        result: LlmResult,
    ) -> TurnResult {
        let detail = match result {
            LlmResult::Success {
                content,
                tool_calls,
                usage,
                content_streamed,
                reasoning_streamed,
                was_truncated,
                ..
            } => {
                self.last_content_streamed = content_streamed;
                self.last_reasoning_streamed = reasoning_streamed;
                self.emit_event(AgentEvent::StatsUpdate { token_usage: usage });
                if !tool_calls.is_empty() {
                    "final summary requested unavailable tools"
                } else if content.trim().is_empty() {
                    "final summary returned no text"
                } else {
                    messages.push(StarMessage::new("assistant", Some(content.clone())));
                    if !content_streamed {
                        self.emit_event(AgentEvent::Message(content));
                    }
                    if was_truncated {
                        "partial final summary retained (output truncated)"
                    } else {
                        "partial final summary retained"
                    }
                }
            }
            LlmResult::Error(AgentEvent::Done) => return TurnResult::Error(AgentEvent::Done),
            LlmResult::Error(event) => {
                return TurnResult::Error(AgentEvent::Error(format!(
                    "Max turns reached; final summary failed: {event:?}"
                )));
            }
            LlmResult::Retry => "final summary could not complete within the turn budget",
        };
        TurnResult::Error(AgentEvent::Error(format!("Max turns reached; {detail}")))
    }

    /// 逐个执行带 hook 的调用，进度直接转发给 UI，实际参数交回调用方。
    pub(super) async fn execute_audited_tool(&self, call: &mut StarToolCall) -> ToolResult {
        let progress = self.stream_tx.clone().map(|tx| {
            let name = call.function.name.clone();
            let id = call.id.clone();
            let callback: std::sync::Arc<dyn Fn(String) + Send + Sync> =
                std::sync::Arc::new(move |message| {
                    let _ = tx.send(crate::types::StreamingChunk::tool_progress(
                        crate::types::ToolProgress {
                            tool_name: name.clone(),
                            tool_call_id: Some(id.clone()),
                            status: crate::types::ToolProgressStatus::Running,
                            message,
                            current: None,
                            total: None,
                        },
                    ));
                });
            callback
        });
        self.tool_executor
            .execute_audited(call, progress, self.abort_token.clone())
            .await
    }

    // 执行单个工具（带进度报告）
    pub(crate) async fn execute_single_tool(&self, tool_call: &StarToolCall) -> ToolResult {
        let (mut progress_rx, tool_future) = tool_helpers::execute_single_tool_with_progress(
            self.tool_executor.clone(),
            tool_call.clone(),
            self.abort_token.clone(),
        );
        tokio::pin!(tool_future);

        // 工具的实时输出（Bash 的 stdout/stderr 增量、检索引擎的索引进度）经
        // `update_output` 回调流进 progress_rx。以前这里直接丢弃，于是命令跑得
        // 再久界面上也只有一个转圈图标，表现就是「卡住无反应」。现在把每一段
        // 输出包成 Running 状态的 ToolProgress 直发 UI（stream_tx），状态行
        // 就能跟着命令一起刷新；headless 模式没有 stream_tx，跳过即可。
        let stream_tx = self.stream_tx.clone();
        let tool_name = tool_call.function.name.clone();
        let tool_call_id = tool_call.id.clone();

        loop {
            tokio::select! {
                Some(chunk) = progress_rx.recv() => {
                    if let Some(tx) = &stream_tx {
                        let _ = tx.send(crate::types::StreamingChunk::tool_progress(
                            crate::types::ToolProgress {
                                tool_name: tool_name.clone(),
                                tool_call_id: Some(tool_call_id.clone()),
                                status: crate::types::ToolProgressStatus::Running,
                                message: chunk,
                                current: None,
                                total: None,
                            },
                        ));
                    }
                }
                result = &mut tool_future => {
                    return result;
                }
            }
        }
    }

    /// 对工具结果执行预算限制
    ///
    /// 限制单个工具结果的大小，防止上下文爆炸
    /// 注意：Read等文件查看工具不会被截断
    fn apply_tool_result_budget(&self, messages: &mut Vec<StarMessage>) {
        use crate::agent::compact::tool_output_compact::ToolResultBudget;

        let budget = ToolResultBudget::new();
        let mut changed = false;

        // 最近工具批次将在本轮首次送给模型；与过期结果释放保持同一保护窗口，
        // 避免模型还没读到的结果先被预算裁掉。边界回退到完整 assistant/tool 批次。
        let protected_from = crate::agent::message_processing::recent_tool_boundary(messages);
        let tool_name_map = Self::collect_tool_name_map(messages);

        for msg in messages.iter_mut().take(protected_from) {
            if msg.role == "tool" {
                if let Some(content) = &msg.content {
                    // 获取工具名称
                    let tool_name = msg
                        .tool_call_id
                        .as_ref()
                        .and_then(|id| tool_name_map.get(id))
                        .map(|s| s.as_str());

                    let enforced = budget.enforce(content, tool_name);
                    if enforced != *content {
                        msg.content = Some(enforced);
                        changed = true;
                    }
                }
            }
        }

        if changed {
            crate::utils::logging::append_debug_log_line(
                "[COMPACT] Applied tool result budget to messages",
            );
        }
    }

    /// 释放旧轮次的大工具结果，避免 `session_messages` 无限增长
    ///
    /// # 这个函数原来会把刚拿到的结果毁掉
    ///
    /// 原实现每轮开头无条件扫全部 `role="tool"` 消息，凡超过 10K 的一律砍成
    /// **开头 200 字节**，再附一句"如需完整内容请重新读取/搜索"。三个后果：
    ///
    /// 1. `&content[..200]` 是字节切片，工具输出带中文时直接 panic；
    /// 2. 上一轮刚抓回来的网页正文/命令输出，在模型真正读到之前就被砍了 —— 表现
    ///    就是"上网找了但系统不知道"；
    /// 3. 那句提示还明确要求模型重新搜索，于是它照做，再被砍，再搜 —— "不停地找"。
    ///
    /// 现在的规则：
    /// - 最近 [`KEEP_RECENT_TOOL_RESULTS`] 条工具结果**完全不动**（模型必须读得到
    ///   自己刚要来的东西）；
    /// - 更早的结果只在超过 [`RELEASE_THRESHOLD_CHARS`] 个**字符**时压缩，且保留
    ///   头 + 尾，而不是只留一个头；
    /// - 豁免工具（Read / Grep / …）继续完全不动；
    /// - 标记只陈述"这里省略了多少"，不再指挥模型重新搜索。
    fn release_stale_tool_results(&self, messages: &mut Vec<StarMessage>) {
        let (released_count, released_chars) = release_stale_tool_results_in(messages);

        if released_count > 0 {
            crate::utils::logging::append_debug_log_line(&format!(
                "[MEMORY] Released {} stale tool results ({} chars reclaimed, {} recent results kept intact)",
                released_count, released_chars, KEEP_RECENT_TOOL_RESULTS
            ));
        }
    }

    /// 收集 `tool_call_id -> tool_name` 映射（判断豁免工具要用）
    fn collect_tool_name_map(messages: &[StarMessage]) -> HashMap<String, String> {
        let mut map = HashMap::new();
        for msg in messages.iter() {
            if msg.role == "assistant" {
                if let Some(tool_calls) = &msg.tool_calls {
                    for tc in tool_calls {
                        map.insert(tc.id.clone(), tc.function.name.clone());
                    }
                }
            }
        }
        map
    }

    // 运行压缩检查
    //
    // 「用户回合边界」= 本次 loop 的第一个 turn，或最后一条消息是新的 user 消息。
    // 例行压缩只在边界执行；回合内保留紧急兜底。
    pub(crate) async fn run_compression_check(
        &mut self,
        user_input: &str,
        messages: &mut Vec<StarMessage>,
        current_turn: i32,
    ) -> Result<(), String> {
        let at_boundary =
            current_turn == 1 || crate::agent::message_processing::is_user_turn_boundary(messages);
        self.run_compression_check_at_boundary(user_input, messages, current_turn, at_boundary)
            .await
    }

    /// 带显式「是否用户回合边界」的压缩检查。
    ///
    /// 回合内（`at_user_turn_boundary == false`）跳过的例行策略会打日志说明，
    /// 紧急路径（预测性压缩 / auto_compact / snip_compact / 80% 预压缩 /
    /// 90% 预算提示）照旧执行。
    pub(crate) async fn run_compression_check_at_boundary(
        &mut self,
        user_input: &str,
        messages: &mut Vec<StarMessage>,
        current_turn: i32,
        at_user_turn_boundary: bool,
    ) -> Result<(), String> {
        // `autoCompactEnabled`（/autocompact off）关掉的是
        // **整个**自动压缩——预测性、常规、后备全部跳过，只留手动 /compact 和
        // prompt-too-long 的 reactive 恢复。此前这个开关只管 legacy 摘要路径，
        // 用户关了自动压缩上下文照样被压，属于行为正确性 bug。
        // 工具结果预算与过期释放是内存管理而非上下文压缩，仍然照跑（但回合内延后）。
        if !crate::agent::context::auto_compact_enabled() {
            if at_user_turn_boundary {
                self.apply_tool_result_budget(messages);
            } else {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[COMPACT] Turn {}: skipped tool result budget (mid-turn; deferred to user turn boundary)",
                    current_turn,
                ));
            }
            return Ok(());
        }

        // 0/1. 旧工具结果释放与预算裁剪会原地改写历史中段：回合内延后到用户回合边界。
        if at_user_turn_boundary {
            // 0. 释放前一轮次的工具结果原始数据（防止内存无限增长）
            self.release_stale_tool_results(messages);

            // 1. 先执行工具结果预算限制
            self.apply_tool_result_budget(messages);
        } else {
            crate::utils::logging::append_debug_log_line(&format!(
                "[COMPACT] Turn {}: skipped release_stale_tool_results / tool result budget (mid-turn; deferred to user turn boundary)",
                current_turn,
            ));
        }

        // 2. 执行预测性压缩（估算当前轮次增长是否会超过阈值）
        // 回合内跳过原地改写类策略，只保留 auto_compact / snip_compact 这类紧急压缩。
        let predictive_result = if at_user_turn_boundary {
            self.compact_manager.predictive_compact(messages)
        } else {
            self.compact_manager.predictive_compact_mid_turn(messages)
        };
        if let Some(mut predictive_result) = predictive_result {
            if predictive_result.was_compacted {
                self.note_compaction();
                hooks::apply_compact_candidate(
                    &self.config,
                    user_input,
                    current_turn,
                    messages,
                    &mut predictive_result,
                )
                .await?;
                // 压缩延续消息：告诉模型会话因上下文耗尽而
                // 被接续，直接从摘要之后继续，不要复述摘要。
                messages.push(StarMessage::system(format!(
                    "Context was preemptively compressed using '{}' based on predicted growth. \
                     Original: {} tokens → Now: {} tokens. {}",
                    predictive_result.strategy_name,
                    predictive_result.original_token_count,
                    predictive_result.new_token_count,
                    crate::agent::workflows::context_compression::compact_continuation_message_suffix(),
                )));

                crate::utils::logging::append_debug_log_line(&format!(
                    "[COMPACT] Predictive compression: {} → {} tokens (strategy={})",
                    predictive_result.original_token_count,
                    predictive_result.new_token_count,
                    predictive_result.strategy_name,
                ));

                // 通知 UI：auto-compact 发生（实时提示）
                self.emit_event(crate::agent::messaging::AgentEvent::Trace {
                    event: "auto_compact".to_string(),
                    payload: serde_json::json!({
                        "on": true,
                        "tokens_before": predictive_result.original_token_count,
                        "tokens_after": predictive_result.new_token_count,
                        "strategy": predictive_result.strategy_name,
                    }),
                });

                return Ok(());
            }
        }

        // 3. 使用新的 CompactManager 进行常规压缩
        // 回合内跳过原地改写类策略（tool_output_compact / micro_compact），
        // 避免改写历史中段导致服务端前缀缓存失效。
        let compact_result = if at_user_turn_boundary {
            self.compact_manager.compact(messages)
        } else {
            self.compact_manager.compact_mid_turn(messages)
        };
        if !at_user_turn_boundary && !compact_result.was_compacted {
            crate::utils::logging::append_debug_log_line(&format!(
                "[COMPACT] Turn {}: skipped tool_output_compact / micro_compact (mid-turn; deferred to user turn boundary)",
                current_turn,
            ));
        }

        // 如果 CompactManager 没有执行压缩，使用原有的 ContextCompressor 作为后备
        // decision 需要 'static 生命周期：静态策略名直接借用，动态策略名用
        // `Box::leak` 兜底会泄漏。策略名集合是封闭的小集合，逐个映射零成本。
        let compression_result = if compact_result.was_compacted {
            if compact_result.strategy_name == "auto_compact" {
                hooks::run_pre_auto_compact(&self.config, user_input, current_turn, messages.len())
                    .await?;
            }
            let decision: &'static str = match compact_result.strategy_name.as_str() {
                "tool_output_compact" => "tool_output_compact",
                "micro_compact" => "micro_compact",
                "auto_compact" => "auto_compact",
                "snip_compact" => "snip_compact",
                _ => Box::leak(compact_result.strategy_name.clone().into_boxed_str()),
            };
            crate::agent::workflows::context_compression::CompressionResult {
                messages: compact_result.messages,
                was_compacted: true,
                original_token_count: compact_result.original_token_count,
                new_token_count: compact_result.new_token_count,
                threshold_tokens: self.compact_manager.config().max_tokens,
                decision,
            }
        } else {
            tokio::time::timeout(
                std::time::Duration::from_secs(60),
                self.context_compressor.compress_if_needed(
                    messages.clone(),
                    Some(&self.client),
                    hooks::run_pre_auto_compact(
                        &self.config,
                        user_input,
                        current_turn,
                        messages.len(),
                    ),
                ),
            )
            .await
            .unwrap_or_else(|_| {
                crate::utils::logging::append_debug_log_line(
                    "[WARN] Context compression timed out, skipping",
                );
                Ok(
                    crate::agent::workflows::context_compression::CompressionResult {
                        messages: messages.clone(),
                        was_compacted: false,
                        original_token_count: 0,
                        new_token_count: 0,
                        threshold_tokens: 0,
                        decision: "timeout_skip",
                    },
                )
            })
            .map_err(|e: Box<dyn std::error::Error + Send + Sync>| e.to_string())?
        };

        if compression_result.was_compacted {
            self.note_compaction();
            *messages = compression_result.messages;
            if matches!(
                compression_result.decision,
                "auto_compact" | "level2_summary"
            ) {
                hooks::run_post_compact_hook_scoped(
                    &self.config,
                    compression_result.original_token_count,
                    compression_result.new_token_count,
                )
                .await;
            }

            // Insert a natural language message about compression (no system marker prefix)
            // 压缩延续消息。
            messages.push(StarMessage::system(format!(
                "Context was compressed using '{}' to fit within the token budget. \
                 Original: {} tokens → Now: {} tokens. {}",
                compression_result.decision,
                compression_result.original_token_count,
                compression_result.new_token_count,
                crate::agent::workflows::context_compression::compact_continuation_message_suffix(),
            )));

            crate::utils::logging::append_debug_log_line(&format!(
                "[COMPACT] Context compressed: {} → {} tokens (strategy={}, threshold={})",
                compression_result.original_token_count,
                compression_result.new_token_count,
                compression_result.decision,
                compression_result.threshold_tokens,
            ));

            // Emit ContextUpdated event
            if let Some(bus) = self.runtime_message_bus() {
                let _ = bus.publish(crate::core::confirmation_bus::types::Message::ContextUpdated(
                    crate::core::confirmation_bus::types::ContextUpdated {
                        message_type: crate::core::confirmation_bus::types::MessageBusType::ContextUpdated,
                        new_token_count: compression_result.new_token_count,
                        messages_count: messages.len(),
                    }
                )).await;
            }

            // 通知 UI：auto-compact 发生（实时提示）。
            // 只有真正的上下文摘要压缩才打扰用户 —— tool_output_compact /
            // micro_compact / snip_compact 是每轮可能跑的例行裁剪，每轮弹一条
            // 「Context compacted」是噪声（对微压缩也不出提示）。
            if compression_result.decision == "auto_compact" {
                self.emit_event(crate::agent::messaging::AgentEvent::Trace {
                    event: "auto_compact".to_string(),
                    payload: serde_json::json!({
                        "on": true,
                        "tokens_before": compression_result.original_token_count,
                        "tokens_after": compression_result.new_token_count,
                        "strategy": compression_result.decision,
                    }),
                });
            }
        }

        Ok(())
    }

    // 执行单轮对话
    pub(crate) async fn execute_turn(
        &mut self,
        user_input: &str,
        routing_input: &str,
        messages: &mut Vec<StarMessage>,
        all_tools: &[crate::types::StarTool],
        shortlist_profile: &str,
        current_turn: i32,
        skip_verification: bool,
        verification_required: &mut crate::agent::tool_helpers::VerificationState,
        tool_loop_repeat_threshold: usize,
        tool_signature_history: &mut VecDeque<String>,
        tool_loop_interventions: &mut usize,
        nudge_interventions: &mut usize,
        consecutive_read_only_turns: &mut usize,
        file_read_tracker: &mut std::collections::HashMap<String, usize>,
        recovery_manager: &mut RecoveryManager,
        loop_state: &mut LoopState,
        _history_len: usize,
    ) -> TurnResult {
        // 运行中切模型：用户在 agent 还在跑的时候换了模型，这个改动落在
        // **下一次请求**上（/ OpenCode 的做法），不是等整轮结束。
        // 位置在工具选择之前 —— 模型变了，工具短名单和 thinking 判定都该按新模型算。
        self.adopt_pending_model_switch().await;

        // Tool Selection
        if let Err(reason) = self
            .run_stage_hooks_and_consume(
                messages,
                user_input,
                crate::core::hooks::store::ManagedHookEvent::BeforeToolSelection,
                "before_tool_selection",
                Some(serde_json::json!({
                    "turn": current_turn,
                    "total_tools": all_tools.len(),
                })),
            )
            .await
        {
            return TurnResult::Error(AgentEvent::Error(reason));
        }

        // 只在子代理的既有预算内预留末轮；主会话的完成语义保持不变。
        // 单轮调用没有可留给后续总结的轮次，保留原有执行与限额语义。
        let final_summary_turn = self.config.subagent_type.is_some()
            && ((current_turn > 1 && loop_state.is_final_turn()) || loop_state.force_final_summary);
        let turn_tool_selection = if final_summary_turn {
            ToolSelection {
                tools: Vec::new(),
                selected_names: HashSet::new(),
                rationale: "Reserved final summary turn".to_string(),
                total_tools: all_tools.len(),
            }
        } else {
            select_tools_for_turn_for_client(
                &self.client,
                all_tools,
                routing_input,
                current_turn,
                &self.approval_mode,
            )
        };

        if !turn_tool_selection.tools.is_empty()
            && crate::core::config::models::is_deepseek_reasoner_model(
                self.client.get_current_model(),
            )
        {
            let reason = "DeepSeek `deepseek-reasoner` does not support function calling according to the official API docs. This agent workflow requires tools, so please switch to a tool-capable model such as `deepseek-chat`/`deepseek-v4-pro` with thinking mode enabled.".to_string();
            return TurnResult::Error(AgentEvent::Error(reason));
        }

        let turn_active_tools = turn_tool_selection.selected_names.clone();
        if !final_summary_turn {
            self.remind_pending_verification(messages, verification_required, skip_verification);
        }
        if self
            .abort_token
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
            || self
                .abort_flag
                .as_ref()
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        {
            return TurnResult::Continue;
        }
        crate::utils::logging::append_debug_log_line(&format!(
            "[TOOL_ROUTER] turn={} profile={} shortlist={}/{} rationale={}",
            current_turn,
            shortlist_profile,
            turn_tool_selection.tools.len(),
            turn_tool_selection.total_tools,
            turn_tool_selection.rationale
        ));

        // BeforeModel 必须先消费再克隆，additionalContext 属于本次请求。
        let mut request_messages = match self.prepare_model_messages_with_hooks(
            messages,
            user_input,
            Some(serde_json::json!({
                "turn": current_turn,
                "selected_tools": turn_tool_selection.selected_names.iter().cloned().collect::<Vec<_>>(),
                "shortlist_size": turn_tool_selection.tools.len(),
            })),
        ).await {
            Ok(request) => request,
            Err(reason) => return TurnResult::Error(AgentEvent::Error(reason)),
        };

        // Append request-only tool selection notes, leaving the stored prefix untouched.
        if final_summary_turn {
            request_messages.push(StarMessage::system(
                "This is the final turn within your existing turn budget. No tools or further turns are available. Return a concise handoff using only evidence already collected. Separate verified facts with file:line evidence, unverified candidates, blockers, and unfinished work; name the specific missing evidence and any extra scope needed. A candidate is not a confirmed defect. Do not request tools or claim unfinished work is complete. The run will remain marked as turn-limit exceeded.".to_string(),
            ));
        } else if self.config.subagent_type.is_some() && loop_state.should_warn_scope_convergence()
        {
            request_messages.push(StarMessage::system(
                "Your delegated task budget is nearly exhausted: two tool-enabled turns remain including this one, followed by a tool-free final handoff. Stop opening new search branches or adjacent investigations. Use these turns only to close a specific evidence gap within the delegated scope; if it cannot fit, return the gap and proposed extra scope now. If the acceptance criteria are met, return your answer now. Keep verified facts separate from unverified candidates and blockers; a supported no-finding result is valid.".to_string(),
            ));
        }
        // build_tool_selection_system_message 目前返回空串；空 system 消息会白占一条
        // 消息槽并干扰前缀缓存，因此只在非空时追加。
        let tool_selection_note =
            build_tool_selection_system_message(&turn_tool_selection, current_turn);
        if !tool_selection_note.trim().is_empty() {
            request_messages.push(StarMessage::system(tool_selection_note));
        }
        // Only repair tool sequence if there are tool messages (avoid unnecessary mutation)
        if crate::agent::message_processing::tool_sequence_repair_needed(&request_messages) {
            crate::agent::message_processing::repair_tool_message_sequence(&mut request_messages);
        }
        crate::agent::message_processing::normalize_messages_for_llm(
            &mut request_messages,
            self.client.supports_thinking(),
        );

        // Make LLM call
        crate::utils::logging::append_debug_log_line(&format!(
            "[AGENT] Turn {} calling LLM ({} messages, {} tools)",
            current_turn,
            request_messages.len(),
            turn_tool_selection.tools.len()
        ));
        let model_message_count = messages.len();
        let llm_result = self
            .call_llm(
                user_input,
                messages,
                &mut request_messages,
                &turn_tool_selection,
                current_turn,
                recovery_manager,
                loop_state,
            )
            .await;

        crate::utils::logging::append_debug_log_line(&format!(
            "[AGENT] Turn {} LLM call completed: {}",
            current_turn,
            match &llm_result {
                LlmResult::Success { tool_calls, .. } =>
                    format!("Success ({} tool_calls)", tool_calls.len()),
                LlmResult::Error(_) => "Error".to_string(),
                LlmResult::Retry => "Retry".to_string(),
            }
        ));

        // 总结轮不能进入自动工具、nudge 或 token 续写路径，也不能伪装正常完成。
        if final_summary_turn {
            return self.finish_budget_summary(messages, llm_result);
        }

        match llm_result {
            LlmResult::Success {
                content,
                reasoning,
                tool_calls,
                usage,
                content_streamed,
                reasoning_streamed,
                was_truncated,
            } => {
                // AfterModel 已消费，但应放在这次 assistant/tool 响应之后供下一请求读取。
                let mut model_hook_messages = messages.split_off(model_message_count);
                let model_hook_context_injected = !model_hook_messages.is_empty();
                // Store streaming state so agent_run.rs can avoid duplicate emission
                self.last_content_streamed = content_streamed;
                self.last_reasoning_streamed = reasoning_streamed;

                // Record token usage for budget tracking
                if let Some(ref usage) = usage {
                    self.token_budget_tracker
                        .record_output_tokens(usage.completion_tokens as usize);
                }

                // Check token budget for auto-continuation
                let budget_decision = self.token_budget_tracker.should_continue();
                match &budget_decision {
                    crate::agent::token_budget::TokenBudgetDecision::Continue {
                        nudge_message,
                        continuation_count,
                        pct,
                        turn_tokens,
                        budget,
                    } => {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[TOKEN_BUDGET] Continuation #{}: {}% ({} / {} tokens)",
                            continuation_count, pct, turn_tokens, budget
                        ));
                        // Inject continuation nudge
                        messages.push(StarMessage::user(nudge_message.clone()));
                        self.token_budget_tracker.increment_continuation();
                    }
                    crate::agent::token_budget::TokenBudgetDecision::Stop { reason } => {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[TOKEN_BUDGET] Stop: {}",
                            reason
                        ));
                    }
                }

                // Truncation recovery: model hit max_tokens before finishing.
                // Inject a continuation nudge so the model picks up where it left off.
                if was_truncated {
                    crate::utils::logging::append_debug_log_line(
                        "[AGENT] response was truncated (finish_reason=length) — injecting continuation nudge",
                    );
                    messages.push(StarMessage::system(
                        nudges::NUDGE_TRUNCATED_STREAM.to_string(),
                    ));
                }

                // Process the response
                let result = self
                    .process_llm_response(
                        user_input,
                        messages,
                        content,
                        reasoning,
                        tool_calls,
                        usage,
                        content_streamed,
                        reasoning_streamed,
                        current_turn,
                        skip_verification,
                        verification_required,
                        tool_loop_repeat_threshold,
                        tool_signature_history,
                        tool_loop_interventions,
                        nudge_interventions,
                        consecutive_read_only_turns,
                        file_read_tracker,
                        &turn_active_tools,
                        loop_state,
                    )
                    .await;

                messages.append(&mut model_hook_messages);
                // PostToolUse/Failure 即使随本轮 Done 返回也必须消费停止指令。
                let hook_context_injected = match self.consume_hook_results(messages) {
                    Ok(injected) => injected,
                    Err(reason) => return TurnResult::Error(AgentEvent::Error(reason)),
                };

                // If token budget or hooks say continue, override Done with Continue
                if (model_hook_context_injected
                    || hook_context_injected
                    || matches!(
                        budget_decision,
                        crate::agent::token_budget::TokenBudgetDecision::Continue { .. }
                    ))
                    && matches!(result, TurnResult::Done)
                {
                    TurnResult::Continue
                } else {
                    result
                }
            }
            LlmResult::Error(event) => TurnResult::Error(event),
            LlmResult::Retry => TurnResult::Continue,
        }
    }
}

/// 单轮对话的结果
pub(crate) enum TurnResult {
    Continue,
    Done,
    Error(AgentEvent),
}

/// 唤醒重试的判定（agent teams：「messaging a stuck teammate wakes it
/// to retry immediately」）—— turn 收尾时邮箱里是否躺着未消费的消息。
///
/// 独立成函数是为了可测：hub / identity 两个 Option 组合出四种罢工姿势，
/// 只有「两个都有 && pending > 0」才应续跑；lead（投递方主动 notify 的那个）
/// 与命名 worker（被投递的那个）走的是同一条判定。
pub(crate) async fn hub_has_pending_mail(
    hub: Option<&crate::agent::messaging::SharedAgentRouter>,
    identity: Option<&str>,
) -> bool {
    let (Some(hub), Some(identity)) = (hub, identity) else {
        return false;
    };
    let pending = hub.lock().await.pending_count(identity);
    if pending > 0 {
        crate::utils::logging::append_debug_log_line(&format!(
            "[AGENT] turn done but mailbox has {} pending message(s) for '{}'; continuing to consume",
            pending, identity,
        ));
        true
    } else {
        false
    }
}

/// Agent 停止原因。
///
/// 只保留循环实际会产生的分支；不再保留没有构造点的终止条件枚举，
/// 避免读取方误以为这些状态会被发出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StopReason {
    /// AI 完成了任务（无 tool_use，且内容完整）
    Completed,
    /// 达到最大轮次限制
    MaxTurns,
    /// 用户中断（Ctrl+C）
    Aborted,
    /// 连续失败次数超限
    ConsecutiveFailures,
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StopReason::Completed => write!(f, "Task completed"),
            StopReason::MaxTurns => write!(f, "Max turns reached"),
            StopReason::Aborted => write!(f, "Aborted by user"),
            StopReason::ConsecutiveFailures => write!(f, "Too many consecutive failures"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{StarToolCall, StarToolCallFunction};

    async fn budget_summary_test_agent() -> (Agent, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let mut config = crate::core::config::Config::new(crate::core::config::ConfigParameters {
            target_dir: directory.path().to_owned(),
            core_tools: Some(Vec::new()),
            mcp_enabled: Some(false),
            enable_agents: Some(false),
            ..Default::default()
        });
        config.initialize().await.unwrap();
        let client = crate::llm::client::StarClient::new("", None, None, None, None);
        (Agent::new(client, Arc::new(config)), directory)
    }

    /// 子代理终态通知文案：`partial` 不能再落到 `Failed (incomplete)`，
    /// 必须能看出是「部分完成」；其余状态映射保持不变。
    #[test]
    fn short_status_for_label_distinguishes_partial_from_failed() {
        assert_eq!(short_status_for_label("partial"), "Partial (incomplete)");
        assert_eq!(short_status_for_label("completed"), "Done");
        assert_eq!(short_status_for_label("paused"), "Paused (resumable)");
        assert_eq!(
            short_status_for_label("max_turns"),
            "Max turns reached (incomplete)"
        );
        assert_eq!(short_status_for_label("timeout"), "Timeout (incomplete)");
        assert_eq!(short_status_for_label("cancelled"), "Cancelled");
        assert_eq!(
            short_status_for_label("budget_exhausted"),
            "Budget exhausted (incomplete)"
        );
        assert_eq!(short_status_for_label("failed"), "Failed (incomplete)");
        assert_eq!(short_status_for_label("unknown"), "Failed (incomplete)");
        // partial 的通知文案不得包含 Failed。
        assert!(!short_status_for_label("partial").contains("Failed"));
    }

    #[tokio::test]
    async fn budget_summary_retains_text_without_success_or_continuation() {
        let (mut agent, _directory) = budget_summary_test_agent().await;
        for truncated in [false, true] {
            let mut messages = vec![StarMessage::user("inspect")];
            let result = agent.finish_budget_summary(
                &mut messages,
                LlmResult::Success {
                    content: "Findings in auth.rs; further checks unfinished".into(),
                    reasoning: "private reasoning".into(),
                    tool_calls: vec![],
                    usage: None,
                    content_streamed: true,
                    reasoning_streamed: true,
                    was_truncated: truncated,
                },
            );
            assert!(
                matches!(result, TurnResult::Error(AgentEvent::Error(ref error)) if error.contains("Max turns reached"))
            );
            assert_eq!(messages.len(), 2);
            assert_eq!(messages[1].role, "assistant");
            assert_eq!(
                messages[1].content.as_deref(),
                Some("Findings in auth.rs; further checks unfinished")
            );
            assert!(messages[1].tool_calls.as_ref().is_none_or(Vec::is_empty));
        }
    }

    #[tokio::test]
    async fn budget_summary_rejects_tool_calls_empty_text_and_retry() {
        let (mut agent, _directory) = budget_summary_test_agent().await;
        let call = assistant_call("must-not-execute", "Write")
            .tool_calls
            .unwrap();
        for (content, tool_calls) in [("", vec![]), ("progress only", call)] {
            let mut messages = vec![StarMessage::user("inspect")];
            let result = agent.finish_budget_summary(
                &mut messages,
                LlmResult::Success {
                    content: content.into(),
                    reasoning: String::new(),
                    tool_calls,
                    usage: None,
                    content_streamed: false,
                    reasoning_streamed: false,
                    was_truncated: false,
                },
            );
            assert!(matches!(result, TurnResult::Error(_)));
            assert_eq!(messages.len(), 1);
        }
        for result in [
            LlmResult::Retry,
            LlmResult::Error(AgentEvent::Error("provider failed".into())),
        ] {
            let mut messages = vec![StarMessage::user("inspect")];
            assert!(matches!(
                agent.finish_budget_summary(&mut messages, result),
                TurnResult::Error(_)
            ));
            assert_eq!(messages.len(), 1);
        }
    }

    /// 唤醒重试四象限（cab stuck teammate 被 SendMessage 即唤醒重试）。
    #[tokio::test]
    async fn wakeup_retry_gates_on_identity_and_pending_mail() {
        // 无 hub / 无身份 → 不续跑
        assert!(!hub_has_pending_mail(None, None).await);
        // hub + 身份 + 空箱 → 不续跑
        let hub = crate::agent::messaging::new_shared_router();
        hub.lock()
            .await
            .register_entry("w1", "agent-111", Some("w1".into()));
        assert!(!hub_has_pending_mail(Some(&hub), Some("w1")).await);
        // hub + 身份 + 有信 → 续跑，且 drain 后不再续
        hub.lock().await.deliver(
            crate::agent::messaging::AgentMessage::new("lead", "收到没", "追赶"),
            "w1",
            "lead",
        );
        assert!(hub_has_pending_mail(Some(&hub), Some("w1")).await);
        hub.lock().await.drain("w1");
        assert!(!hub_has_pending_mail(Some(&hub), Some("w1")).await);
    }

    fn assistant_call(id: &str, tool_name: &str) -> StarMessage {
        StarMessage::assistant_with_tool_calls(vec![StarToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: StarToolCallFunction {
                name: tool_name.to_string(),
                arguments: "{}".to_string(),
            },
        }])
    }

    /// 一段远超门槛的中文内容 —— 字节切片版本在这里直接 panic。
    fn big_cjk() -> String {
        "上网找到的知识点，模型必须读得到。".repeat(4_000)
    }

    fn tool_content(messages: &[StarMessage], idx: usize) -> &str {
        messages[idx].content.as_deref().unwrap()
    }

    #[test]
    fn the_most_recent_tool_results_are_never_touched() {
        let body = big_cjk();
        let mut messages = vec![
            assistant_call("call-1", "WebSearch"),
            StarMessage::tool("call-1", body.clone()),
        ];

        let (released, _) = release_stale_tool_results_in(&mut messages);

        // 上一轮刚抓回来的东西，模型还没读到，一个字都不能少。
        assert_eq!(released, 0);
        assert_eq!(tool_content(&messages, 1), body);
    }

    #[test]
    fn older_oversized_results_are_trimmed_but_keep_head_and_tail() {
        let body = format!("HEAD-MARKER{}TAIL-MARKER", big_cjk());
        let mut messages = vec![assistant_call("old", "WebSearch")];
        messages.push(StarMessage::tool("old", body.clone()));
        // 再塞满保护窗口，把上面那条挤成"旧的"。
        for i in 0..KEEP_RECENT_TOOL_RESULTS {
            let id = format!("recent-{}", i);
            messages.push(assistant_call(&id, "Bash"));
            messages.push(StarMessage::tool(&id, "small"));
        }

        let (released, reclaimed) = release_stale_tool_results_in(&mut messages);

        assert_eq!(released, 1);
        assert!(reclaimed > 0, "reclaimed was {}", reclaimed);

        let trimmed = tool_content(&messages, 1);
        assert!(trimmed.starts_with("HEAD-MARKER"));
        assert!(trimmed.ends_with("TAIL-MARKER"), "tail was dropped");
        assert!(trimmed.contains("characters omitted"));
        assert!(trimmed.chars().count() < body.chars().count());

        // 标记不能再指挥模型重新搜索 —— 那正是"不停地找"的来源。
        let lowered = trimmed.to_lowercase();
        assert!(!lowered.contains("re-search"));
        assert!(!lowered.contains("重新搜索"));
        assert!(!lowered.contains("重新读取"));
    }

    #[test]
    fn exempt_tools_are_left_alone_even_when_stale() {
        let body = big_cjk();
        let mut messages = vec![assistant_call("read-1", "Read")];
        messages.push(StarMessage::tool("read-1", body.clone()));
        for i in 0..KEEP_RECENT_TOOL_RESULTS {
            let id = format!("recent-{}", i);
            messages.push(assistant_call(&id, "Bash"));
            messages.push(StarMessage::tool(&id, "small"));
        }

        let (released, _) = release_stale_tool_results_in(&mut messages);

        assert_eq!(released, 0);
        assert_eq!(tool_content(&messages, 1), body);
    }

    #[test]
    fn results_under_the_threshold_survive_untouched() {
        // 一次典型的网页搜索：3 条正文摘录，几千字符 —— 现在完全不受影响。
        let body = "search result 内容".repeat(200);
        assert!(body.chars().count() < RELEASE_THRESHOLD_CHARS);

        let mut messages = vec![assistant_call("old", "WebSearch")];
        messages.push(StarMessage::tool("old", body.clone()));
        for i in 0..KEEP_RECENT_TOOL_RESULTS {
            let id = format!("recent-{}", i);
            messages.push(assistant_call(&id, "Bash"));
            messages.push(StarMessage::tool(&id, "small"));
        }

        let (released, _) = release_stale_tool_results_in(&mut messages);

        assert_eq!(released, 0);
        assert_eq!(tool_content(&messages, 1), body);
    }

    #[test]
    fn releasing_is_idempotent() {
        let body = big_cjk();
        let mut messages = vec![assistant_call("old", "WebFetch")];
        messages.push(StarMessage::tool("old", body));
        for i in 0..KEEP_RECENT_TOOL_RESULTS {
            let id = format!("recent-{}", i);
            messages.push(assistant_call(&id, "Bash"));
            messages.push(StarMessage::tool(&id, "small"));
        }

        assert_eq!(release_stale_tool_results_in(&mut messages).0, 1);
        let after_first = tool_content(&messages, 1).to_string();

        // 每轮开头都会跑一次，第二次不该再啃一口。
        assert_eq!(release_stale_tool_results_in(&mut messages).0, 0);
        assert_eq!(tool_content(&messages, 1), after_first);
    }

    #[tokio::test]
    async fn tool_budget_preserves_recent_batch_until_model_reads_it() {
        let (agent, _directory) = budget_summary_test_agent().await;
        let old_output = (0..1_200)
            .map(|index| format!("old-line-{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let recent_output = (0..1_200)
            .map(|index| format!("recent-line-{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut messages = vec![
            assistant_call("old", "Bash"),
            StarMessage::tool("old", old_output),
        ];
        for index in 0..3 {
            let id = format!("recent-{index}");
            messages.push(assistant_call(&id, "Bash"));
            messages.push(StarMessage::tool(&id, "small"));
        }
        messages.push(assistant_call("latest", "Bash"));
        messages.push(StarMessage::tool("latest", recent_output.clone()));

        agent.apply_tool_result_budget(&mut messages);

        assert!(tool_content(&messages, 1).contains("lines omitted"));
        assert_eq!(tool_content(&messages, messages.len() - 1), recent_output);
    }

    /// 方案 A：同一用户回合的第二、第三个 turn 不跑原地改写类压缩；
    /// 新的用户回合首轮（最后一条是 user 消息）会触发。
    #[tokio::test]
    async fn tool_output_compact_runs_at_user_turn_boundary_only() {
        let (mut agent, _directory) = budget_summary_test_agent().await;

        // 一条旧 Bash 结果（未豁免、>50 行），外加足够多的近期工具结果把它挤出
        // recent_tool_boundary 保护窗口。
        let long_output = (0..200)
            .map(|index| format!("old-line-{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut messages = vec![
            StarMessage::user("do the task"),
            assistant_call("old", "Bash"),
            StarMessage::tool("old", long_output.clone()),
        ];
        for index in 0..KEEP_RECENT_TOOL_RESULTS {
            let id = format!("recent-{index}");
            messages.push(assistant_call(&id, "Bash"));
            messages.push(StarMessage::tool(&id, "small"));
        }
        // 回合中间的 turn：末尾是 tool 消息。
        let mut mid_turn = messages.clone();
        agent
            .run_compression_check_at_boundary("do the task", &mut mid_turn, 2, false)
            .await
            .unwrap();
        assert_eq!(
            mid_turn[2].content.as_deref(),
            Some(long_output.as_str()),
            "mid-turn must not rewrite old tool output"
        );

        // 用户回合首轮：末尾是新的 user 消息。
        let mut new_turn = messages.clone();
        new_turn.push(StarMessage::user("next request"));
        agent
            .run_compression_check_at_boundary("next request", &mut new_turn, 1, true)
            .await
            .unwrap();
        let rewritten = new_turn[2].content.as_deref().unwrap();
        assert!(
            rewritten.contains("more lines"),
            "user-turn boundary should apply tool_output_compact, got: {rewritten}"
        );
    }

    /// 方案 A：回合内跳过的是原地改写类策略；紧急的 auto_compact 仍然会执行。
    #[tokio::test]
    async fn emergency_auto_compact_still_runs_mid_turn() {
        use crate::agent::compact::{CompactConfig, CompactManager};

        let (mut agent, _directory) = budget_summary_test_agent().await;
        agent.compact_manager = CompactManager::new(CompactConfig {
            max_tokens: 200,
            target_tokens: 100,
            ..Default::default()
        });

        // 足够多的历史，使 auto_compact（token > max_tokens）在回合内也能触发。
        let mut messages = vec![StarMessage::user("long task ".repeat(200))];
        for index in 0..12 {
            messages.push(StarMessage::assistant(format!(
                "assistant reply {index} {}",
                "detail ".repeat(200)
            )));
            messages.push(StarMessage::user(format!("follow up {index}")));
        }
        let before_len = messages.len();
        agent
            .run_compression_check_at_boundary("long task", &mut messages, 2, false)
            .await
            .unwrap();
        assert!(
            messages.len() < before_len,
            "mid-turn emergency auto_compact must still run: {} -> {}",
            before_len,
            messages.len()
        );
    }

    /// 方案 D：`[TOKEN-API]` 的 first / after_compact 标注随 turn 状态变化。
    #[tokio::test]
    async fn token_api_annotations_track_first_turn_and_compaction() {
        use crate::types::StarUsage;

        let (mut agent, _directory) = budget_summary_test_agent().await;
        let usage = StarUsage {
            prompt_tokens: 1000,
            completion_tokens: 100,
            total_tokens: 1100,
            cache_read_tokens: 800,
            cache_creation_tokens: 0,
            cache_telemetry_reported: true,
        };

        // loop 首个 turn：first=1, after_compact=0
        let (first, after) = agent.record_token_api_usage(&usage, 1);
        assert!(first && !after, "first={first} after={after}");

        // 中间 turn 前发生压缩：first=0, after_compact=1
        agent.loop_first_turn = false;
        agent.note_compaction();
        let (first, after) = agent.record_token_api_usage(&usage, 2);
        assert!(!first && after, "first={first} after={after}");

        // 紧接的下一轮：压缩标注读后清零
        let (first, after) = agent.record_token_api_usage(&usage, 3);
        assert!(!first && !after, "first={first} after={after}");
        assert_eq!(agent.cache_stats.excluded_first_turns(), 1);
        assert_eq!(agent.cache_stats.counted_turns(), 2);
    }

    /// 方案 D：剔除首轮后的加权命中率。
    #[test]
    fn weighted_hit_rate_excluding_first_turns_matches_samples() {
        use crate::agent::cache_stats::{weighted_hit_rate_excluding_first_turn, CacheTurnSample};
        use crate::types::StarUsage;

        let sample = |prompt: u32, cache: u32, first: bool| {
            CacheTurnSample::from_usage(
                &StarUsage {
                    prompt_tokens: prompt,
                    completion_tokens: 100,
                    total_tokens: prompt + 100,
                    cache_read_tokens: cache,
                    cache_creation_tokens: 0,
                    cache_telemetry_reported: true,
                },
                first,
            )
        };
        // 两个用户回合：首轮 0%，后续轮 80% / 100%。
        let samples = vec![
            sample(1000, 0, true),
            sample(2000, 1600, false),
            sample(1000, 0, true),
            sample(4000, 4000, false),
        ];
        let rate = weighted_hit_rate_excluding_first_turn(&samples).unwrap();
        assert!((rate - 93.333_333).abs() < 0.01, "rate was {rate}");
    }

    /// 运行中插入的需求必须进对话 —— 这是「会话运行中我输入需求，它不追加进去」
    /// 的正解：它不是排到本轮结束才发，而是下一轮就出现在请求里。
    #[test]
    fn image_attachment_steering_keeps_image_only_messages() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let image = crate::types::ImageAttachment::from_bytes(png.get_ref()).unwrap();
        let queue = Arc::new(crate::agent::messaging::AsyncMessageQueue::new());
        queue
            .enqueue((
                1,
                crate::types::UserInput {
                    text: String::new(),
                    images: vec![image.clone()],
                    intent: crate::types::InputIntent::Literal,
                },
            ))
            .unwrap();
        let mut messages = Vec::new();
        assert_eq!(drain_steering_messages(Some(&queue), &mut messages), 1);
        assert_eq!(messages[0].content.as_deref(), Some(""));
        assert_eq!(messages[0].images, vec![image]);
        assert_eq!(drain_steering_messages(Some(&queue), &mut messages), 0);
    }

    #[test]
    fn steering_preserves_text_whitespace() {
        for text in [
            "    first-line indentation\n  next line",
            "\n\n正文\n\n",
            "\n    indented code\n  trailing spaces  \n\t",
        ] {
            let queue = Arc::new(crate::agent::messaging::AsyncMessageQueue::new());
            queue.enqueue((1, text.into())).unwrap();
            let mut messages = Vec::new();
            assert_eq!(drain_steering_messages(Some(&queue), &mut messages), 1);
            assert_eq!(messages[0].content.as_deref(), Some(text));
            assert!(queue.is_empty());
        }
    }

    #[test]
    fn steering_preserves_image_body_and_whitespace_only_image_body() {
        let image = crate::types::ImageAttachment {
            media_type: "image/png".into(),
            data: "fixture".into(),
            width: 1,
            height: 1,
        };
        for text in ["", "\n\n  图片正文  \n\n", "\n  图片正文  \n\t", " \n\t "] {
            let queue = Arc::new(crate::agent::messaging::AsyncMessageQueue::new());
            queue
                .enqueue((
                    1,
                    crate::types::UserInput {
                        text: text.into(),
                        images: vec![image.clone()],
                        ..Default::default()
                    },
                ))
                .unwrap();
            let mut messages = Vec::new();
            assert_eq!(drain_steering_messages(Some(&queue), &mut messages), 1);
            assert_eq!(messages[0].content.as_deref(), Some(text));
            assert_eq!(messages[0].images, vec![image.clone()]);
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].role, "user");
            assert!(queue.is_empty());
            assert_eq!(drain_steering_messages(Some(&queue), &mut messages), 0);
        }
    }

    #[test]
    fn steering_ignores_whitespace_only_input_and_releases_capacity() {
        let queue = Arc::new(crate::agent::messaging::AsyncMessageQueue::with_bounds(
            1,
            4,
            |(_, input): &(u64, crate::types::UserInput)| input.text.len(),
        ));
        let mut messages = Vec::new();
        for text in ["", " ", " \n\t ", "\r\n\t", "\u{2003}"] {
            queue.enqueue((1, text.into())).unwrap();
            assert_eq!(drain_steering_messages(Some(&queue), &mut messages), 0);
            assert!(messages.is_empty());
            assert!(queue.is_empty());
        }
        queue.enqueue((2, "body".into())).unwrap();
        assert_eq!(drain_steering_messages(Some(&queue), &mut messages), 1);
        assert_eq!(messages[0].content.as_deref(), Some("body"));
    }

    #[test]
    fn steering_messages_are_injected_into_the_conversation() {
        let queue = Arc::new(crate::agent::messaging::AsyncMessageQueue::new());
        queue
            .enqueue((1, "顺便把测试也改了".to_string().into()))
            .unwrap();
        queue.enqueue((2, "   ".to_string().into())).unwrap();
        queue
            .enqueue((3, "还有 README".to_string().into()))
            .unwrap();

        let mut messages = vec![StarMessage::user("最初的需求".to_string())];
        let injected = drain_steering_messages(Some(&queue), &mut messages);

        assert_eq!(injected, 2, "空白的不是需求，不该插进去");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].role, "user");
        assert_eq!(tool_content(&messages, 1), "顺便把测试也改了");
        assert_eq!(tool_content(&messages, 2), "还有 README");
    }

    /// 队列里的每条消息只能被取走一次：不能既被当前这轮消费、又被下一轮重复消费。
    #[test]
    fn steering_messages_are_consumed_only_once() {
        let queue = Arc::new(crate::agent::messaging::AsyncMessageQueue::new());
        queue.enqueue((1, "只应插一次".to_string().into())).unwrap();

        let mut first = Vec::new();
        assert_eq!(drain_steering_messages(Some(&queue), &mut first), 1);

        let mut second = Vec::new();
        assert_eq!(
            drain_steering_messages(Some(&queue), &mut second),
            0,
            "同一条不能被插两遍"
        );
        assert!(second.is_empty());
    }

    /// 没有队列时是 no-op。
    #[test]
    fn draining_without_a_queue_is_a_noop() {
        let mut messages = vec![StarMessage::user("原有对话".to_string())];
        assert_eq!(drain_steering_messages(None, &mut messages), 0);
        assert_eq!(messages.len(), 1);
    }
}

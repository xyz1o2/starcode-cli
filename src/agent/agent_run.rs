use crate::agent::agent_core::Agent;
use crate::agent::messaging::AgentEvent;
use crate::types::StarMessage;
use futures::Stream;
use std::pin::Pin;

/// 关闭本轮 direct-chunk 发送端；全局 UI sink 仅在仍指向它时才注销。
fn close_turn_stream(
    tx: &mut Option<tokio::sync::mpsc::UnboundedSender<crate::types::StreamingChunk>>,
) {
    if let Some(sender) = tx.take() {
        crate::agent::subagent::progress::clear_ui_sink(&sender);
    }
}

/// 把 `run_agentic_loop` 返回的错误事件归类为 journal 终态。
fn classify_run_outcome(message: &str) -> &'static str {
    let trimmed = message.trim_start();
    if trimmed.starts_with("Max turns reached") || trimmed.starts_with("MaxTurns") {
        "max_turns"
    } else if trimmed.starts_with("Too many consecutive failures")
        || trimmed.starts_with("ConsecutiveFailures")
    {
        "consecutive_failures"
    } else if trimmed.starts_with("Aborted by user") {
        "aborted"
    } else {
        "error"
    }
}

fn finish_run_journal(
    guard: &mut Option<crate::core::observability::RunJournalGuard>,
    outcome: &str,
    error: Option<&str>,
) {
    if let Some(guard) = guard.take() {
        guard.finish(outcome, error);
    }
}

/// 回合终态落盘后按配置异步触发本地 playbook 监测。
async fn maybe_trigger_evolution_monitor(config: &crate::core::config::Config) {
    if !crate::core::evolution::monitor::monitor_enabled_from_env() {
        return;
    }
    let project_root = config.project_root().to_path_buf();
    let monitor_config = crate::core::evolution::monitor::MonitorConfig::from_env();
    let result = tokio::task::spawn_blocking(move || {
        crate::core::evolution::monitor::check_latest_version(&project_root, &monitor_config)
    })
    .await;
    match result {
        Ok(Ok(Some(report))) => {
            if report.decision.regressed {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[EVOLUTION] runtime regression detected for playbook v{}: {}",
                    report.version,
                    report.decision.reasons.join("; ")
                ));
            }
        }
        Ok(Ok(None)) => {}
        Ok(Err(error)) => crate::utils::logging::append_debug_log_line(&format!(
            "[EVOLUTION] runtime monitor failed: {error}"
        )),
        Err(error) => crate::utils::logging::append_debug_log_line(&format!(
            "[EVOLUTION] runtime monitor task failed: {error}"
        )),
    }
}

/// 新消息开始时清除旧回合策略，再为当前 child 身份重装 fork Skill grant。
async fn reset_turn_tool_policy_for_message(
    config: &crate::core::config::Config,
    bus: &crate::core::confirmation_bus::MessageBus,
) {
    let identity = config.agent_identity.as_deref();
    bus.clear_turn_tool_policy_for(identity).await;
    if let Some(identity) = identity {
        if !config.child_skill_allowed_tools.is_empty()
            && bus.approval_mode().await != crate::core::policy::ApprovalMode::Plan
        {
            bus.apply_turn_tool_policy_for(Some(identity), &config.child_skill_allowed_tools, &[])
                .await;
        }
    }
}

/// 只解析 UI 分派的内部技能协议；普通文本不能借 slash 形状改变调用来源。
fn user_skill_call(
    intent: crate::types::InputIntent,
    text: &str,
) -> Result<Option<crate::types::StarToolCall>, serde_json::Error> {
    if intent != crate::types::InputIntent::CommandEligible {
        return Ok(None);
    }
    let Some((name, tail)) = text.strip_prefix('/').and_then(|s| s.split_once(' ')) else {
        return Ok(None);
    };
    let args: Vec<String> = serde_json::from_str(tail)?;
    Ok(Some(crate::types::StarToolCall {
        id: format!("user-skill-{}", uuid::Uuid::new_v4()),
        call_type: "function".to_string(),
        function: crate::types::StarToolCallFunction {
            name: "Skill".to_string(),
            arguments: serde_json::to_string(&serde_json::json!({"skill": name, "args": args}))?,
        },
    }))
}

/// 构造 auto 档位分类器要读的对话摘要。
///
/// 只保留 **user 与 assistant 的正文**，跳过 system 提示与 tool 输出：
/// - system 提示是几万字的固定前缀，对"用户想要什么"没有增量信息，纯烧 token；
/// - tool 输出是模型的中间产物，可能极长，同样不提供意图信号。
///
/// 每条正文截断到 2000 字符（与 `/btw` 的 transcript 压缩口径一致），
/// 总长封顶 8000 字符 —— 分类器侧还会再截一次，两道闸门都留着。
fn build_auto_mode_transcript(messages: &[StarMessage], user_input: &str) -> String {
    const PER_MESSAGE_LIMIT: usize = 2000;
    const TOTAL_LIMIT: usize = 8000;

    // 角色前缀、换行和截断标记也计入字符预算，避免中文按字节提前耗尽。
    fn bounded_line(role: &str, content: &str, limit: usize) -> String {
        const MARKER: &str = "…[truncated]";
        let body_limit = limit.saturating_sub(role.chars().count() + 3);
        let body = if content.chars().count() > body_limit {
            let take = body_limit.saturating_sub(MARKER.chars().count());
            format!("{}{MARKER}", content.chars().take(take).collect::<String>())
        } else {
            content.to_string()
        };
        format!("{role}: {body}\n")
    }

    let current = user_input.trim();
    let current_line = if current.is_empty() {
        String::new()
    } else {
        bounded_line("user", current, PER_MESSAGE_LIMIT + "user".len() + 3)
    };
    let mut budget = TOTAL_LIMIT - current_line.chars().count();
    let latest_user = messages.iter().rposition(|msg| msg.role == "user");
    let mut recent = Vec::new();
    for (idx, msg) in messages.iter().enumerate().rev() {
        let role = msg.role.as_str();
        if role != "user" && role != "assistant" {
            continue;
        }
        let Some(content) = msg.content.as_deref().map(str::trim) else {
            continue;
        };
        if content.is_empty()
            || (!current.is_empty() && Some(idx) == latest_user && content == current)
        {
            continue;
        }
        // 仅去掉与本轮输入完全一致的最新 user；带附件/附加上下文的消息不能丢。
        if budget < role.chars().count() + 3 + "…[truncated]".chars().count() {
            break;
        }
        let line = bounded_line(
            role,
            content,
            budget.min(PER_MESSAGE_LIMIT + role.len() + 3),
        );
        budget -= line.chars().count();
        recent.push(line);
    }
    recent.reverse();
    let mut out = recent.concat();
    // 当前请求优先预留空间并置于末尾；旧历史再长也不能挤掉本轮意图。
    out.push_str(&current_line);
    out
}

/// 把摘要写入当前代理自己的 Auto 分类上下文槽位。
async fn publish_auto_mode_transcript(
    config: &crate::core::config::Config,
    global_state: &crate::core::state::GlobalState,
    transcript: String,
) {
    global_state
        .set_auto_mode_transcript_for(config.agent_identity.as_deref(), Some(transcript))
        .await;
}

/// 把当轮的用户消息并进对话。
///
/// **紧跟在另一条 user 消息后面时合并成一条。** 运行中插入的需求（steering）
/// 如果赶在这一轮开始前被用户打断，就给会话留下一个"没人回答过的 user 消息"；
/// 下一条用户消息再追加上去就成了连续两条 user。Anthropic 会把连续的 user 轮
/// 合并（没事），AWS Bedrock 则直接报 `roles must alternate`。
///
/// 返回 `true` 表示合并进了上一条，`false` 表示新起了一条。
fn push_or_merge_user_message(messages: &mut Vec<StarMessage>, turn_message: String) -> bool {
    let merged = match messages.last_mut() {
        Some(last) if last.role == "user" && last.content.is_some() => {
            if let Some(content) = last.content.as_mut() {
                content.push_str("\n\n");
                content.push_str(&turn_message);
            }
            true
        }
        _ => false,
    };
    if !merged {
        messages.push(StarMessage::user(turn_message));
    }
    merged
}

/// [`Agent::run_collecting_events`] 的返回值。
#[derive(Debug, Clone)]
pub struct RunOutcome {
    /// 最终的助手正文。
    pub final_response: String,
    /// 最后一次上报的 token 用量。
    pub usage: Option<crate::types::StarUsage>,
    /// 全部事件，按发生顺序。
    pub events: Vec<crate::agent::messaging::events::AgentEvent>,
}

impl Agent {
    pub fn run_stream(
        &mut self,
        user_input: String,
    ) -> Pin<
        Box<
            dyn Stream<Item = Result<AgentEvent, Box<dyn std::error::Error + Send + Sync>>>
                + Send
                + '_,
        >,
    > {
        self.run_input_stream(user_input.into())
    }

    /// 分类本轮请求、写入动态思考预算所需的 complexity，并选出策略提示。
    async fn prepare_turn_routing(
        &mut self,
        routing_input: &str,
        history_len: usize,
    ) -> (crate::core::routing::RoutingContext, Option<String>) {
        // 从 strategies 文本中抽取指定小节（如 "## COMPLEX" 到下一个 "## "）
        fn extract_strategy_section<'a>(strategies: &'a str, section: &str) -> Option<&'a str> {
            let start = strategies.find(section)?;
            let rest = &strategies[start..];
            let end = rest[section.len()..]
                .find("\n## ")
                .map(|i| section.len() + i)
                .unwrap_or(rest.len());
            Some(rest[..end].trim())
        }

        // 子代理不额外发起未计入轮数预算的路由 LLM 请求；复杂度按长度快速分类。
        let request_complexity = if self.config.subagent_type.is_some() {
            crate::agent::router::Router::classify(routing_input, history_len)
        } else {
            crate::agent::router::Router::classify_with_semantic_upgrade(
                &self.client,
                routing_input,
                history_len,
            )
            .await
        };
        // Store complexity for dynamic thinking limits in call_llm
        self.task_complexity = request_complexity;
        let ctx = crate::core::routing::RoutingContext {
            history_length: history_len,
            request_complexity,
            user_override: None,
            default_model: self.client.model.clone(),
            fast_model: None,
            cheap_model: None,
        };

        // Complexity Hint Logic
        // Loaded from complexity-strategies.md (external dir overrides embedded).
        let complexity_hint = {
            let strategies = crate::core::prompts::loader::load_prompt("complexity-strategies.md");
            match ctx.request_complexity {
                crate::core::routing::RequestComplexity::Complex => {
                    crate::utils::logging::append_debug_log_line(
                        "[ROUTER] Task complexity: Complex. Planning internally by default.",
                    );
                    extract_strategy_section(&strategies, "## COMPLEX").map(ToOwned::to_owned)
                }
                crate::core::routing::RequestComplexity::Medium => {
                    crate::utils::logging::append_debug_log_line(
                        "[ROUTER] Task complexity: Medium.",
                    );
                    extract_strategy_section(&strategies, "## MEDIUM").map(ToOwned::to_owned)
                }
                crate::core::routing::RequestComplexity::Simple => {
                    crate::utils::logging::append_debug_log_line(
                        "[ROUTER] Task complexity: Simple.",
                    );
                    extract_strategy_section(&strategies, "## SIMPLE").map(ToOwned::to_owned)
                }
            }
        };
        (ctx, complexity_hint)
    }

    pub fn run_input_stream<'a>(
        &'a mut self,
        input: crate::types::UserInput,
    ) -> Pin<
        Box<
            dyn Stream<Item = Result<AgentEvent, Box<dyn std::error::Error + Send + Sync>>>
                + Send
                + 'a,
        >,
    > {
        self.turn_context_handed_back = false;
        let mut user_input = input.text;
        let input_chars = user_input.chars().count();
        // Skill 正文保留在模型消息里，但自动路由只能看用户原始请求。
        let routing_input = user_input.clone();
        let input_intent = input.intent;
        let images = input.images;
        // 系统唤醒（后台子代理终态通知）不是用户说的话：不写用户消息、
        // 不跑 preflight/after-agent hooks，只让 agent 循环在 turn 起点
        // drain `<task-notification>`。否则它会以用户消息身份进入对话历史、
        // 进入后续每次模型请求，还会触发一次 preflight hooks。
        let is_system_wakeup = input_intent == crate::types::InputIntent::SystemWakeup;
        Box::pin(async_stream::try_stream! {
            // 冻结 tool_search 粘滞集合：本条用户消息的所有轮次共享同一份快照，
            // 中途新发现的工具要到下一条消息才进入 tools 数组，避免击穿 prompt 缓存前缀。
            crate::core::tools::tool_search::begin_message_epoch();

            // 清空上一条消息留下的**本轮**工具策略。
            //
            // skill 的 `allowed-tools` / `disallowed-tools` 只到下一条用户消息为止
            // （语义：grant clears when you send your next message）。
            // 不清的话，上一条消息的 skill 授权会漏到下一条 —— 那条消息
            // 可能压根没调用过任何 skill。
            if let Some(bus) = self.runtime_message_bus() {
                reset_turn_tool_policy_for_message(&self.config, &bus).await;
            }
            // 本轮思考力度同样只到下一条用户消息为止
            // （skill 的 `effort` frontmatter 字段）。
            crate::llm::thinking::clear_turn_effort();

            // 换一个干净的中断 token：CancellationToken 一旦 cancel 就不可撤销，
            // 上一回合的 ESC 不能把本回合的流和工具一起废掉。
            self.arm_abort_token();

            // 每条用户消息创建根 run；RAII guard 在流被提前 drop 时补记 cancelled。
            let mut journal_guard: Option<crate::core::observability::RunJournalGuard> = None;
            if let Some(journal) = self.runtime_journal.clone() {
                let run = self
                    .config
                    .run_identity(format!("run-{}", uuid::Uuid::new_v4()), None);
                let guard = crate::core::observability::RunJournalGuard::start(
                    journal,
                    run.clone(),
                    &self.client.model,
                    self.client.provider_id.as_deref(),
                    self.config.agent_working_dir(),
                    input_chars,
                );
                self.journal_run = Some(run);
                journal_guard = Some(guard);
            }

            // UI preflight 已运行生命周期 hook；此处只消费，不重复触发。
            let mut input_hook_messages = Vec::new();
            if let Err(reason) = self.consume_hook_results(&mut input_hook_messages) {
                close_turn_stream(&mut self.stream_tx);
                if !self.is_aborted() {
                    let event = AgentEvent::Error(reason.clone());
                    self.record_journal_event(&event);
                    yield event;
                }
                let (outcome, error) = if self.is_aborted() {
                    ("aborted", "aborted by user")
                } else {
                    ("error", reason.as_str())
                };
                finish_run_journal(&mut journal_guard, outcome, Some(error));
                self.journal_run = None;
                self.journal_turn = None;
                maybe_trigger_evolution_monitor(&self.config).await;
                yield AgentEvent::Done;
                return;
            }

            // 在惰性事件流中等待技能门禁/预审批，外层 streaming select 此时仍可
            // 处理 ConfirmTool 和 Abort。不能在创建流之前执行，也不能包确认超时。
            let skill_call = match user_skill_call(input_intent, &user_input) {
                Ok(call) => call,
                Err(error) => {
                    close_turn_stream(&mut self.stream_tx);
                    let message = error.to_string();
                    let event = AgentEvent::Error(message.clone());
                    self.record_journal_event(&event);
                    yield event;
                    finish_run_journal(&mut journal_guard, "error", Some(&message));
                    self.journal_run = None;
                    self.journal_turn = None;
                    maybe_trigger_evolution_monitor(&self.config).await;
                    yield AgentEvent::Done;
                    return;
                }
            };
            // 覆盖属于本条惰性流，不写回会话实例；中断或提前 drop 也不会泄漏。
            let mut turn_thinking_effort = self.thinking_effort.clone();
            if let Some(mut tool_call) = skill_call {
                let mut parent_messages = self.session_messages.clone();
                push_or_merge_user_message(&mut parent_messages, user_input.clone());
                self.tool_executor.set_agent_parent_context(&parent_messages);
                self.tool_executor.set_agent_parent_client(&self.client);
                self.tool_executor.set_agent_parent_thinking_effort(self.thinking_effort.clone());
                if let Some(gs) = self.runtime_global_state() {
                    publish_auto_mode_transcript(
                        &self.config,
                        gs.as_ref(),
                        build_auto_mode_transcript(&parent_messages, &user_input),
                    )
                    .await;
                }
                // 先发布开始事件，确保后续 provider 失败不能触发整条输入重放，
                // 否则技能 shell 或 fork 的副作用可能被执行两次。
                let started_event = AgentEvent::ToolStarted {
                    tool_call: tool_call.clone(),
                };
                self.record_journal_event(&started_event);
                yield started_event;
                let result = self.execute_user_skill_with_hooks(&user_input, &mut tool_call).await;
                if let Some(effort) = Self::skill_effort(&tool_call, &result) {
                    turn_thinking_effort = effort;
                }
                let success = result.success;
                let skill_failure = if success {
                    None
                } else {
                    Some(
                        result
                            .error
                            .clone()
                            .or_else(|| result.output.clone())
                            .unwrap_or_else(|| "user skill failed".to_string()),
                    )
                };
                let content = result.llm_content.clone().or_else(|| result.output.clone()).unwrap_or_default();
                // 在 ToolFinished yield 前清账，调用方丢弃流也不能遗留停止指令。
                let hook_outcome = self.consume_hook_results(&mut input_hook_messages);
                let finished_event = AgentEvent::ToolFinished { tool_call, result };
                self.record_journal_event(&finished_event);
                yield finished_event;
                if self.is_aborted() || !success || hook_outcome.is_err() {
                    close_turn_stream(&mut self.stream_tx);
                    let mut finish_error: Option<String> = None;
                    if !self.is_aborted() {
                        if let Err(reason) = hook_outcome {
                            let event = AgentEvent::Error(reason.clone());
                            self.record_journal_event(&event);
                            yield event;
                            finish_error = Some(reason);
                        } else if !success {
                            finish_error = skill_failure;
                        }
                    }
                    let (outcome, error) = if self.is_aborted() {
                        ("aborted", "aborted by user".to_string())
                    } else {
                        (
                            "error",
                            finish_error.unwrap_or_else(|| "user skill failed".to_string()),
                        )
                    };
                    finish_run_journal(&mut journal_guard, outcome, Some(&error));
                    self.journal_run = None;
                    self.journal_turn = None;
                    maybe_trigger_evolution_monitor(&self.config).await;
                    yield AgentEvent::Done;
                    return;
                }
                user_input.push_str("\n\n");
                user_input.push_str(&content);
            }

            let history_len = self
                .session_messages
                .iter()
                .filter(|m| m.role != "system")
                .count();

            // 3. Routing & Context (with optional LLM-based semantic upgrade for short inputs)
            let status_trace = AgentEvent::Trace {
                event: "agent_status".to_string(),
                payload: serde_json::json!({
                    "status": "analyzing",
                    "phase": "task_classification",
                    "message": "Analyzing task complexity...",
                }),
            };
            self.record_journal_event(&status_trace);
            yield status_trace;
            let (ctx, complexity_hint) =
                self.prepare_turn_routing(&routing_input, history_len).await;
            let preparing_trace = AgentEvent::Trace {
                event: "model_request_preparing".to_string(),
                payload: serde_json::json!({"phase": "context_preparation"}),
            };
            self.record_journal_event(&preparing_trace);
            yield preparing_trace;

            // 4. Get Tool Definitions (all tools + first-turn shortlist)
            let all_tools = self.tool_executor.get_tool_definitions();
            let mut all_active_tools = std::collections::HashSet::new();
            for tool in &all_tools {
                all_active_tools.insert(tool.function.name.clone());
            }
            let shortlist_profile = if self.client.is_kimi_code_provider() {
                "kimi_code_compact"
            } else {
                "default"
            };
            let initial_tool_selection =
                crate::agent::tool_routing::select_tools_for_turn_for_client(
                    &self.client, &all_tools, &routing_input, 1, &self.approval_mode,
                );
            let routing_trace = AgentEvent::Trace {
                event: "routing_context_resolved".to_string(),
                payload: serde_json::json!({
                    "history_len": history_len,
                    "request_complexity": crate::agent::tool_routing::request_complexity_label(ctx.request_complexity),
                    "tool_count": all_tools.len(),
                    "initial_shortlist_size": initial_tool_selection.tools.len(),
                    "shortlist_profile": shortlist_profile,
                }),
            };
            self.record_journal_event(&routing_trace);
            yield routing_trace;

            // 5. Load Context + Auto-Plan in PARALLEL
            let cwd = self.config.agent_working_dir().to_path_buf();
            let load_dynamic_context = history_len > 0 || crate::agent::tool_routing::dynamic_context_first_turn_enabled();

            // Check if model supports thinking (using runtime detection if available)
            let is_thinking_model = self.client.supports_thinking();

            // Run context loading and auto-plan in PARALLEL using tokio::join!
            // Both tasks are independent and can run concurrently
            let context_future = async {
                if load_dynamic_context {
                    match self.context_engine.load_context_for_project(&cwd).await {
                        Ok(ctx) => {
                            if ctx.trim().is_empty() {
                                (None, "empty", "full", 0usize, None)
                            } else {
                                let chars = ctx.chars().count();
                                (Some(ctx), "loaded", "full", chars, None)
                            }
                        }
                        Err(e) => {
                            crate::utils::logging::append_debug_log_line(&format!(
                                "[WARN] Failed to load dynamic context: {}",
                                e
                            ));
                            (None, "load_failed", "full", 0usize, Some(e.to_string()))
                        }
                    }
                } else {
                    crate::utils::logging::append_debug_log_line(
                        "[Context] Skipping heavy dynamic context matching on the first turn",
                    );
                    let ctx = self.context_engine.load_static_context_for_project();
                    if ctx.trim().is_empty() {
                        (None, "skipped_first_turn", "static_only", 0usize, None)
                    } else {
                        let chars = ctx.chars().count();
                        (Some(ctx), "skipped_first_turn", "static_only", chars, None)
                    }
                }
            };

            // 子代理跳过 auto-plan：它额外发起不计入 max_rounds 的非流式规划请求，
            // 既消耗墙钟/请求预算，又会在暂停或取消后仍多打一发 provider 请求。
            // 规划职责归 main；子代理只执行派单 brief。
            let subagent_child = self.config.subagent_type.is_some();
            let plan_future = async {
                if subagent_child {
                    crate::agent::tool_routing::AutoPlanDecision {
                        plan: None,
                        reason: "subagent_skip_auto_plan",
                        history_len,
                        max_history: 0,
                        max_chars: 0,
                        request_complexity: "bounded",
                        plan_chars: 0,
                        was_truncated: false,
                    }
                } else {
                    crate::agent::tool_routing::maybe_generate_auto_plan(
                        &self.client,
                        &routing_input,
                        &ctx.request_complexity,
                        history_len,
                        is_thinking_model,
                    )
                    .await
                }
            };
            // 子代理禁用 auto-plan（plan_future 立即返回 None），context_future 为纯本地加载。
            let context_result = context_future.await;
            let auto_plan_decision = plan_future.await;

            // Unpack context result
            let (
                dynamic_context,
                dynamic_context_status,
                dynamic_context_mode,
                dynamic_context_chars,
                dynamic_context_error,
            ) = context_result;

            let dynamic_trace = AgentEvent::Trace {
                event: "dynamic_context_resolved".to_string(),
                payload: serde_json::json!({
                    "status": dynamic_context_status,
                    "mode": dynamic_context_mode,
                    "chars": dynamic_context_chars,
                    "error": dynamic_context_error,
                }),
            };
            self.record_journal_event(&dynamic_trace);
            yield dynamic_trace;

            // Process auto-plan result
            if let Some(plan) = &auto_plan_decision.plan {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[AUTO_PLAN] Generated plan ({} chars)",
                    plan.chars().count()
                ));
            }
            let auto_plan_trace = AgentEvent::Trace {
                event: "auto_plan_decision".to_string(),
                payload: serde_json::json!({
                    "reason": auto_plan_decision.reason,
                    "generated": auto_plan_decision.plan.is_some(),
                    "history_len": auto_plan_decision.history_len,
                    "max_history": auto_plan_decision.max_history,
                    "max_chars": auto_plan_decision.max_chars,
                    "request_complexity": auto_plan_decision.request_complexity,
                    "plan_chars": auto_plan_decision.plan_chars,
                    "was_truncated": auto_plan_decision.was_truncated,
                }),
            };
            self.record_journal_event(&auto_plan_trace);
            yield auto_plan_trace;

            // 6. Build System Prompt (with Prompt Cache optimization)
            // Uses Anthropic-style cache_control: {"type": "ephemeral"} on static

            // 读取 output_style 设置
            let output_style =
                std::fs::read_to_string(crate::core::config::storage::Storage::global_user_settings_path())
                    .ok()
                .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
                .and_then(|v| v.get("output_style").and_then(|s| s.as_str()).map(String::from));
            // system prompt parts, saving 30-50% token costs on repeated turns.
            // Gracefully degrades to plain system messages when cache is disabled.
            // Wrapped in spawn_blocking because prompt_builder makes synchronous git calls.
            let include_extended_bundle =
                crate::agent::prompt_builder::PromptBuilder::include_extended_bundle_for_history_len(history_len);
            let cwd_str = cwd.to_string_lossy().to_string();
            let dynamic_ctx = dynamic_context;
            // 每轮都会变的三样（复杂度提示 + 检索到的动态上下文 + git 快照）不再进
            // system prompt，而是挂到当轮 user 消息上。system 数组整体就是 Anthropic
            // 的缓存前缀（rig 只在最后一块上打断点），放进去等于每条消息都把 4 万
            // 字符的前缀击穿一次。git 快照尤其关键：它的 300s TTL 一到，`git status`
            // 的文件数就变，system 前缀整段重算 —— 实测把命中率从 ~99% 打到 ~1%。
            // 见 PromptBuilder::build_turn_context。
            let git_snapshot = crate::agent::prompt_builder::PromptBuilder::render_git_snapshot(
                &cwd,
            ).await;
            // 活跃目标（`/goal` 持久化的）注入当轮上下文：模型不知道目标存在的话，
            // `/goal` 就只是一条本地笔记 —— 设定了目标 agent 也照做自己的。
            // 每轮重读 goals.json（本地小文件 IO），用户刚改的 progress 下一轮
            // 就能被看到，不值得上缓存。
            let goal_context = Self::render_active_goals(&cwd);
            let mut turn_context = crate::agent::prompt_builder::PromptBuilder::build_turn_context(
                dynamic_ctx.as_deref(),
                complexity_hint.as_deref(),
                git_snapshot.as_deref(),
                goal_context.as_deref(),
            );
            // 受控演进生效的 playbook 是 advisory 指导，只进当轮 user 侧上下文，
            // 不覆盖安全策略、权限、系统提示或用户当前指令。
            if let Some(guidance) = crate::core::evolution::render_active_guidance(&cwd) {
                let context = turn_context.get_or_insert_with(String::new);
                if !context.is_empty() {
                    context.push_str("\n\n");
                }
                context.push_str(&guidance);
            }
            // 映射只进入当轮上下文，不污染工具 schema / 静态缓存前缀。
            // 选型由主模型完成；这里不再发起分类器或按 agent 类型猜模型。
            if all_active_tools.contains("Agent") {
                match crate::core::agents::model_selection::SubagentModelSettings::load_for_provider(
                    self.client.provider_id.as_deref(),
                ).await {
                    Ok(settings) => {
                        let context = turn_context.get_or_insert_with(String::new);
                        context.push_str("\n\n");
                        context.push_str(&settings.selection_hint());
                    }
                    Err(_) => crate::utils::logging::append_debug_log_line(
                        "[WARN] Subagent model settings unavailable; role mapping was not injected",
                    ),
                }
            }
            // 日期只落在静态断点之后的准静态 system 块，跨日更新不会
            // 击穿工具定义和静态 system 的缓存前缀。
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            let output_style_clone = output_style.clone();
            let prompt_mode = if self.config.subagent_type == Some(crate::core::agents::SubagentType::Explorer) {
                crate::agent::prompt_builder::PromptMode::Explorer
            } else {
                crate::agent::prompt_builder::PromptMode::Agent
            };
            let (cached_system_msgs, automatic_instructions) = tokio::task::spawn_blocking(move || {
                crate::agent::prompt_builder::PromptBuilder::build_cached_system_messages_with_instruction_mode(
                    prompt_mode,
                    &today,
                    std::env::consts::OS,
                    &cwd_str,
                    None,
                    None,
                    is_thinking_model,
                    include_extended_bundle,
                    output_style_clone.as_deref(),
                )
            }).await.unwrap_or_default();
            self.tool_executor.configure_scoped_instructions(automatic_instructions);

            // 6. Execution Loop (Orchestrator Role)
            let mut messages = cached_system_msgs;
            let prefix = crate::agent::message_processing::leading_system_count(&self.session_messages);
            messages.extend_from_slice(&self.session_messages[prefix..]);
            // auto-plan 与 plan-mode 提醒都是"每轮可能变化"的内容，不能进 system
            // 数组：整个 system 数组就是 Anthropic 的缓存前缀（rig 只在最后一块
            // system 上打断点），而 plan 文本每轮不同，放进去等于每轮击穿一次
            // 4 万字符的前缀。
            // system-reminder-plan-mode-is-active.md —— 它也是挂在 user 侧的
            // <system-reminder> 里，而不是 system prompt。
            //
            // 顺带去掉了 [AUTO_PLAN] / [PLAN_MODE] 包裹标记：它们此前会被
            // normalize_messages_for_llm 的 retain 连消息体一起整条删掉，导致
            // plan 明明花了一次 LLM 调用生成，却从未送达模型；plan-mode 的
            // 只读护栏同样因此失效。
            let mut turn_extras: Vec<String> = Vec::new();
            if let Some(plan) = auto_plan_decision.plan {
                let template =
                    crate::core::prompts::loader::load_prompt("auto-plan-injection.md");
                turn_extras.push(crate::core::prompts::loader::render_template(
                    &template,
                    &[("plan", &plan)],
                ));
            }
            if let Some(reminder) =
                crate::agent::context::plan_mode_reminder_if_needed(&self.approval_mode)
            {
                turn_extras.push(reminder);
            }
            // auto 档位的自主执行提醒 —— 与 plan mode 提醒同一条通路
            // （挂当轮 user 消息，不进 system 缓存前缀）。
            if let Some(reminder) =
                crate::agent::context::auto_mode_reminder_if_needed(&self.approval_mode)
            {
                turn_extras.push(reminder);
            }

            // 当轮上下文跟在用户输入后面（<system-reminder> 位置：
            // 用户的话先说完，附加上下文再跟上），这样 system 前缀保持稳定。
            // `!command` 攒下的输出排在最前面 —— 它是"用户在问之前做过的事"。
            let mut turn_message = String::new();
            if !is_system_wakeup {
                for local in self.pending_local_context.drain(..) {
                    turn_message.push_str(&local);
                    turn_message.push_str("\n\n");
                }
                turn_message.push_str(&user_input);
                if let Some(ctx) = &turn_context {
                    turn_message.push_str("\n\n");
                    turn_message.push_str(ctx);
                }
                for extra in turn_extras {
                    turn_message.push_str("\n\n");
                    turn_message.push_str("<system-reminder>\n");
                    turn_message.push_str(&extra);
                    turn_message.push_str("\n</system-reminder>");
                }
            }
            // 系统唤醒：不把唤醒文本当作一条用户消息写进对话历史。通知内容由
            // agent 循环在 turn 起点 drain `<task-notification>` 注入。这里不注入
            // turn_context / 本地命令输出——它们属于「用户回合」的上下文，留给
            // 下一条真实用户消息一起发出（`pending_local_context` 原样保留）。
            if is_system_wakeup {
                messages.append(&mut input_hook_messages);
            } else {
                // 紧跟在另一条 user 消息后面时合并成一条（见 `push_or_merge_user_message`）。
                push_or_merge_user_message(&mut messages, turn_message);
                if let Some(message) = messages.last_mut() {
                    message.images.extend(images);
                }
                messages.append(&mut input_hook_messages);
            }

            // 自动权限分类只看历史对话与用户原始请求；不能把 Skill 正文、检索上下文
            // 或系统提醒误当成用户意图，否则会改变 auto 档位对工具调用的授权判断。
            if let Some(gs) = self.runtime_global_state() {
                let transcript = build_auto_mode_transcript(&self.session_messages, &routing_input);
                publish_auto_mode_transcript(&self.config, gs.as_ref(), transcript).await;
            }

            // Create the event bridging channel and wire it on the agent.
            // Events are emitted through this channel via emit_event().
            let (event_tx, mut event_rx) =
                tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
            self.event_tx = Some(event_tx);

            // Run the main agentic loop in a background task
            let mut agent_for_loop = Agent::new(self.client.clone(), self.config.clone());
            // fresh Agent 承担本条消息的实际工具循环，必须先安装 worker 已冻结的
            // 快照，避免构造期 Config 或全局状态覆写本轮 context/thinking 设置。
            agent_for_loop.apply_runtime_snapshot(
                self.context_policy.clone(),
                turn_thinking_effort,
            );
            agent_for_loop.event_tx = self.event_tx.clone();
            agent_for_loop.stream_tx = self.stream_tx.clone();
            agent_for_loop.approval_mode = self.approval_mode.clone();
            agent_for_loop.session_messages = self.session_messages.clone();
            agent_for_loop.abort_flag = self.abort_flag.clone();
            agent_for_loop.abort_token = self.abort_token.clone();
            agent_for_loop.task_complexity = self.task_complexity;
            // 同一个用户回合的 fresh Agent 共享 journal sink 与根 run 身份。
            agent_for_loop.runtime_journal = self.runtime_journal.clone();
            agent_for_loop.journal_run = self.journal_run.clone();
            agent_for_loop.journal_turn = self.journal_turn;
            // steering 队列要一路传到这个 fresh Agent —— 运行中插入的需求
            // 是在这里被消费、插进对话的。
            agent_for_loop.steering_queue = self.steering_queue.clone();
            agent_for_loop.steering_signal = self.steering_signal.clone();
            agent_for_loop.run_exit = self.run_exit.clone();
            if crate::agent::agent_core::consumes_subagent_notifications(self.config.recursion_depth) {
                agent_for_loop.async_notification_queue = self.async_notification_queue.clone();
            }
            // 实际循环继承外层的寻址身份，不能退回构造器的 lead 默认值。
            agent_for_loop.agent_hub = self.agent_hub.clone();
            agent_for_loop.hub_identity = self.hub_identity.clone();
            // 同一个代理的外层与内部循环共享槽；不同子代理在构造时各自建槽。
            agent_for_loop.model_switch_cell = self.model_switch_cell.clone();
            #[cfg(test)]
            { agent_for_loop.panic_loop_before_handoff = self.panic_loop_before_handoff; }

            let (result_tx, result_rx) =
                tokio::sync::oneshot::channel::<(Result<Vec<StarMessage>, (Vec<StarMessage>, AgentEvent)>, Vec<StarMessage>)>();

            let user_input_clone = user_input.clone();
            let routing_input_clone = routing_input.clone();
            let all_tools_clone = all_tools.clone();
            let shortlist_profile_clone = shortlist_profile.to_string();
            let initial_tool_selection_clone = initial_tool_selection.clone();
            let mut messages_clone = messages.clone();

            tokio::spawn(async move {
                #[cfg(test)]
                if agent_for_loop.panic_loop_before_handoff {
                    panic!("controlled test panic before session handoff");
                }
                let result = agent_for_loop.run_agentic_loop(
                    &user_input_clone,
                    &routing_input_clone,
                    &mut messages_clone,
                    &all_tools_clone,
                    &shortlist_profile_clone,
                    history_len,
                    &initial_tool_selection_clone,
                ).await;
                messages_clone.retain(crate::agent::message_processing::is_session_message);
                let _ = result_tx.send((result, messages_clone));
            });

            // Yield events in real-time as they arrive
            let mut result_rx = Box::pin(result_rx);
            let mut run_outcome = "success";
            let mut run_error: Option<String> = None;
            loop {
                tokio::select! {
                    Some(event) = event_rx.recv() => {
                        yield event;
                    }
                    result = &mut result_rx => {
                        // Loop completed, drain remaining events
                        while let Ok(event) = event_rx.try_recv() {
                            yield event;
                        }
                        // 更新 session_messages 以保留对话历史
                        if let Ok((loop_result, updated_session_messages)) = result {
                            self.session_messages = updated_session_messages;
                            self.turn_context_handed_back = true;

                            // `run_agentic_loop` 的失败**只**活在这个 Err 里 ——
                            // 循环内部不 emit_event，所以之前把它丢进 `_`、
                            // 再无条件 yield Done，等于把「流式失败三次后放弃」
                            // 「Max turns reached」「hook 拒绝」全部报成正常完成。
                            // 用户那边看到的就是：转了半天，什么都没发生。
                            if self.run_exit.is_paused() {
                                run_outcome = "paused";
                            } else if let Err((_, event)) = loop_result {
                                match event {
                                    AgentEvent::Done => {
                                        // 中断走的也是 Err，但载荷是 Done（agent_loop.rs
                                        // 的 abort 分支），不能当错误弹出来。
                                        run_outcome = "aborted";
                                        run_error = Some("aborted by user".to_string());
                                    }
                                    event => {
                                        if let AgentEvent::Error(message) = &event {
                                            run_outcome = classify_run_outcome(message);
                                            run_error = Some(message.clone());
                                        } else {
                                            run_outcome = "error";
                                            run_error = Some("agent execution failed".to_string());
                                        }
                                        crate::utils::logging::append_debug_log_line(&format!(
                                            "[AGENT] loop failed, surfacing to UI: {:?}",
                                            event,
                                        ));
                                        self.record_journal_event(&event);
                                        yield event;
                                    }
                                }
                            }
                        } else {
                            let message = "Agent execution task exited without returning session context".to_owned();
                            run_outcome = "error";
                            run_error = Some(message.clone());
                            let event = AgentEvent::Error(message);
                            self.record_journal_event(&event);
                            yield event;
                        }
                        break;
                    }
                }
            }

            // 先释放本轮 direct-chunk 发送端，再结束事件流。合并流的接收端
            // 只有所有发送端都释放后才会关闭；子 Agent 正是等它关闭才写终态通知。
            self.event_tx = None;
            close_turn_stream(&mut self.stream_tx);

            // 落盘终态并释放 journal run 上下文，再通知 UI 完成。
            finish_run_journal(&mut journal_guard, run_outcome, run_error.as_deref());
            self.journal_run = None;
            self.journal_turn = None;
            maybe_trigger_evolution_monitor(&self.config).await;

            // 通知 UI 处理完成
            yield AgentEvent::Done;
        })
    }

    /// 跑一轮并**收集全部事件**。
    ///
    /// # 为什么需要这个变体
    ///
    /// [`Self::run`] 只留最终文本和 token 用量，其余事件（工具调用轨迹、进度、
    /// 逐字增量、错误分类）全被 `_ => {}` 丢掉。headless 的 `--output-format
    /// stream-json` 需要完整事件流才能给外部 harness —— 少了工具轨迹，外部
    /// 根本没法知道 agent 做了什么。
    ///
    /// 返回值里的事件顺序就是发生顺序，外部 harness 可以据此重建整个过程。
    pub async fn run_collecting_events(
        &mut self,
        user_input: &str,
    ) -> Result<RunOutcome, Box<dyn std::error::Error + Send + Sync>> {
        use futures::StreamExt;
        let mut stream = self.run_stream(user_input.to_string());
        let mut final_response = String::new();
        let mut latest_usage = None;
        let mut events = Vec::new();

        while let Some(event_result) = stream.next().await {
            match event_result {
                Ok(event) => {
                    match &event {
                        crate::agent::messaging::events::AgentEvent::Message(content) => {
                            final_response = content.clone();
                        }
                        crate::agent::messaging::events::AgentEvent::StatsUpdate {
                            token_usage,
                        } => {
                            if token_usage.is_some() {
                                latest_usage = token_usage.clone();
                            }
                        }
                        crate::agent::messaging::events::AgentEvent::Error(err) => {
                            let message = err.clone();
                            events.push(event);
                            return Err(message.into());
                        }
                        _ => {}
                    }
                    events.push(event);
                }
                Err(e) => return Err(e),
            }
        }

        Ok(RunOutcome {
            final_response,
            usage: latest_usage,
            events,
        })
    }

    pub async fn run(
        &mut self,
        user_input: &str,
    ) -> Result<(String, Option<crate::types::StarUsage>), Box<dyn std::error::Error + Send + Sync>>
    {
        crate::utils::logging::append_debug_log_line("[DEBUG] Agent::run: Starting");
        use futures::StreamExt;
        let mut stream = self.run_stream(user_input.to_string());
        crate::utils::logging::append_debug_log_line(
            "[DEBUG] Agent::run: run_stream created, polling events",
        );
        let mut final_response = String::new();
        let mut latest_usage = None;

        while let Some(event_result) = stream.next().await {
            match event_result {
                Ok(event) => match event {
                    AgentEvent::Message(content) => {
                        final_response = content;
                    }
                    AgentEvent::StatsUpdate { token_usage } => {
                        if token_usage.is_some() {
                            latest_usage = token_usage;
                        }
                    }
                    AgentEvent::Error(err) => {
                        return Err(err.into());
                    }
                    _ => {}
                },
                Err(e) => return Err(e),
            }
        }

        // 流式纯文本只有 TextDelta；Stop 续跑后只返回最后一轮完成的助手正文。
        drop(stream);
        if self.turn_context_handed_back && !self.is_aborted() {
            if let Some(last) = self.session_messages.last().filter(|message| {
                message.role == "assistant" && message.tool_calls.as_ref().is_none_or(Vec::is_empty)
            }) {
                final_response = last.content.clone().unwrap_or_default();
            }
        }
        Ok((final_response, latest_usage))
    }

    /// 活跃目标（`/goal` 设定的）当轮上下文块。无活跃目标返回 None。
    ///
    /// 之所以在 agent 侧重读文件而不是跟着命令走：`/goal` 写进的只是
    /// `.star/goals.json`，模型对它毫无感知 —— 这就是「goal 指令没实现好」
    /// 的根子：设了目标，agent 照样不知道要往哪个方向推进。
    fn render_active_goals(cwd: &std::path::Path) -> Option<String> {
        let path = crate::core::goal_tracking::persistence::project_goals_path(cwd);
        if !path.exists() {
            return None;
        }
        let content = std::fs::read_to_string(&path).ok()?;
        let goals: Vec<crate::core::goal_tracking::Goal> = serde_json::from_str(&content).ok()?;
        let active: Vec<_> = goals
            .iter()
            .filter(|g| {
                !matches!(
                    g.status,
                    crate::core::goal_tracking::GoalStatus::Completed
                        | crate::core::goal_tracking::GoalStatus::Cancelled
                )
            })
            .collect();
        if active.is_empty() {
            return None;
        }
        let mut body = String::from("## Active Goals (set via /goal)\n\n");
        for g in active {
            body.push_str(&format!("- **{}** — {}%\n", g.title, g.progress));
        }
        body.push_str(
            "\nThese are goals the user is tracking for this project. Work towards them when \
             relevant to the current request; report progress updates back so the user can \
             run `/goal progress`.\n",
        );
        Some(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    #[test]
    fn skill_protocol_requires_trusted_intent_and_preserves_positional_arguments() {
        let args = vec!["two  words", "", r"C:\work\path", "中文\nnext"];
        let text = format!("/directory-id {}", serde_json::to_string(&args).unwrap());
        assert!(user_skill_call(crate::types::InputIntent::Literal, &text)
            .unwrap()
            .is_none());
        let call = user_skill_call(crate::types::InputIntent::CommandEligible, &text)
            .unwrap()
            .unwrap();
        assert_eq!(call.function.name, "Skill");
        let payload: serde_json::Value = serde_json::from_str(&call.function.arguments).unwrap();
        assert_eq!(payload["skill"], "directory-id");
        assert_eq!(payload["args"], serde_json::json!(args));
        assert!(payload.get("user_invoked").is_none());
        assert!(
            user_skill_call(crate::types::InputIntent::CommandEligible, "/id [broken").is_err()
        );
        assert!(
            user_skill_call(crate::types::InputIntent::CommandEligible, "ordinary text")
                .unwrap()
                .is_none()
        );
    }

    fn user_skill_fixture(
        policy: crate::core::policy::PolicyEngine,
        definition: &str,
    ) -> (
        tempfile::TempDir,
        Agent,
        std::sync::Arc<crate::core::confirmation_bus::MessageBus>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        // 项目级 hooks 默认拒绝：测试夹具显式信任该临时目录。
        crate::core::config::trusted_folders::mark_dir_trusted_for_test(dir.path());
        let root = dir.path().join(".claude/skills/manual-only");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("SKILL.md"), definition).unwrap();
        let mut config = crate::core::config::Config::new(crate::core::config::ConfigParameters {
            target_dir: dir.path().to_path_buf(),
            cwd: dir.path().to_path_buf(),
            ..Default::default()
        });
        let bus = std::sync::Arc::new(crate::core::confirmation_bus::MessageBus::new(
            policy, false,
        ));
        let registry = std::sync::Arc::new(crate::core::tools::ToolRegistry::new(
            std::sync::Arc::new(config.clone()),
        ));
        config.install_runtime_services(crate::core::config::RuntimeServices::new(
            Some(registry.clone()),
            bus.clone(),
            None,
            std::sync::Arc::new(crate::core::state::GlobalState::new()),
        ));
        let client = crate::llm::client::StarClient::new("", None, None, None, None);
        registry.register_tool(std::sync::Arc::new(
            crate::agent::tools::skill::SkillTool::new(
                client.clone(),
                std::sync::Arc::new(config.clone()),
            ),
        ));
        (dir, Agent::new(client, std::sync::Arc::new(config)), bus)
    }

    #[cfg(unix)]
    fn skill_hook(
        event: crate::core::hooks::store::ManagedHookEvent,
        command: &str,
    ) -> crate::core::hooks::store::ManagedHook {
        serde_json::from_value(serde_json::json!({
            "name": format!("skill-{event:?}"), "event": event, "command": command,
            "timeout_secs": 5, "blocking": true, "enabled": true,
            "created_at": 0, "updated_at": 0, "matcher": "Skill"
        }))
        .unwrap()
    }

    /// 项目级与定义级前置 hook 都必须在模板 shell 和当轮授权之前生效。
    #[cfg(unix)]
    #[tokio::test]
    async fn trusted_user_skill_blocking_pre_hooks_prevent_execution_and_post_hooks() {
        use crate::core::hooks::store::{save_store, HookStore, ManagedHookEvent};
        use crate::core::policy::{ApprovalMode, PolicyEngine, PolicyEngineConfig};
        for definition_level in [false, true] {
            let (directory, mut agent, bus) = user_skill_fixture(
                PolicyEngine::new(PolicyEngineConfig {
                    approval_mode: Some(ApprovalMode::BypassPermissions),
                    ..Default::default()
                }),
                "---\nallowed-tools: Bash\n---\n!(touch must-not-exist)",
            );
            let hooks = vec![
                skill_hook(ManagedHookEvent::PreToolUse, "touch pre-ran; exit 2"),
                skill_hook(ManagedHookEvent::PostToolUse, "touch post-must-not-run"),
                skill_hook(
                    ManagedHookEvent::PostToolUseFailure,
                    "touch failure-must-not-run",
                ),
            ];
            if definition_level {
                std::sync::Arc::make_mut(&mut agent.config).subagent_hooks = hooks;
            } else {
                save_store(directory.path(), &HookStore { hooks })
                    .await
                    .unwrap();
            }
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let mut stream = agent.run_input_stream(crate::types::UserInput::command_eligible(
                    "/manual-only []".into(),
                ));
                assert!(matches!(
                    stream.next().await.unwrap().unwrap(),
                    AgentEvent::ToolStarted { .. }
                ));
                let AgentEvent::ToolFinished { result, .. } = stream.next().await.unwrap().unwrap()
                else {
                    panic!("expected blocked skill result");
                };
                assert!(!result.success);
                assert!(result.error.unwrap().contains("PreToolUse"));
                assert!(matches!(
                    stream.next().await.unwrap().unwrap(),
                    AgentEvent::Done
                ));
                assert!(stream.next().await.is_none());
            })
            .await
            .unwrap();
            assert!(directory.path().join("pre-ran").exists());
            assert!(!directory.path().join("must-not-exist").exists());
            assert!(!directory.path().join("post-must-not-run").exists());
            assert!(!directory.path().join("failure-must-not-run").exists());
            bus.set_approval_mode(ApprovalMode::Default).await;
            let bash = crate::core::policy::FunctionCall {
                name: "Bash".into(),
                args: Some(serde_json::json!({"command": "git push"})),
                read_only: None,
            };
            assert_eq!(
                bus.check_tool_policy_for(&bash, None, None).await.decision,
                crate::core::policy::PolicyDecision::AskUser
            );
        }
    }

    /// 已进入执行器的成功和失败都触发两级完成审计，并携带准确的结果状态。
    #[cfg(unix)]
    #[tokio::test]
    async fn trusted_user_skill_post_hooks_observe_success_and_failure() {
        use crate::core::hooks::store::{save_store, HookStore, ManagedHookEvent};
        for available in [true, false] {
            let (directory, mut agent, _) = user_skill_fixture(
                crate::core::policy::PolicyEngine::new(crate::core::policy::PolicyEngineConfig {
                    approval_mode: Some(crate::core::policy::ApprovalMode::BypassPermissions),
                    ..Default::default()
                }),
                "---\ndisable-model-invocation: true\n---\nLocal body",
            );
            let hooks = |scope: &str| {
                let command = format!(
                    r#"IFS= read -r payload && printf '%s|%s|%s|%s\n' '{scope}' "$STAR_HOOK_TOOL_NAME" "$STAR_HOOK_TOOL_SUCCESS" "$payload" >> audit.log"#
                );
                vec![
                    skill_hook(ManagedHookEvent::PostToolUse, &command),
                    skill_hook(ManagedHookEvent::PostToolUseFailure, &command),
                ]
            };
            save_store(
                directory.path(),
                &HookStore {
                    hooks: hooks("project"),
                },
            )
            .await
            .unwrap();
            std::sync::Arc::make_mut(&mut agent.config).subagent_hooks = hooks("defined");
            let name = if available {
                "manual-only"
            } else {
                "missing-local-skill"
            };
            let mut stream = agent.run_input_stream(crate::types::UserInput::command_eligible(
                format!("/{name} []"),
            ));
            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                AgentEvent::ToolStarted { .. }
            ));
            let AgentEvent::ToolFinished { tool_call, result } =
                stream.next().await.unwrap().unwrap()
            else {
                panic!("expected skill result");
            };
            assert_eq!(result.success, available, "{result:?}");
            drop(stream);
            let args: serde_json::Value =
                serde_json::from_str(&tool_call.function.arguments).unwrap();
            let reason = if available {
                None
            } else {
                Some(result.error.as_ref().or(result.output.as_ref()).unwrap())
            };
            let log = std::fs::read_to_string(directory.path().join("audit.log")).unwrap();
            let mut expected = vec![("project", "PostToolUse"), ("defined", "PostToolUse")];
            if !available {
                expected.extend([
                    ("defined", "PostToolUseFailure"),
                    ("project", "PostToolUseFailure"),
                ]);
            }
            assert_eq!(log.lines().count(), expected.len(), "{log}");
            for (line, (scope, event)) in log.lines().zip(expected) {
                let prefix = format!("{scope}|Skill|{available}|");
                let payload: serde_json::Value =
                    serde_json::from_str(line.strip_prefix(&prefix).unwrap()).unwrap();
                assert_eq!(payload["hook_event_name"], event);
                assert_eq!(payload["tool_success"], available);
                assert_eq!(payload["tool_use_id"], tool_call.id);
                assert_eq!(payload["tool_input"], args);
                assert_eq!(payload["stop_reason"], serde_json::json!(reason));
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn trusted_user_skill_continue_false_ends_without_provider_and_drains_stop() {
        use crate::core::hooks::store::{save_store, HookStore, ManagedHookEvent};
        for available in [true, false] {
            let (directory, mut agent, _) = user_skill_fixture(
                crate::core::policy::PolicyEngine::new(crate::core::policy::PolicyEngineConfig {
                    approval_mode: Some(crate::core::policy::ApprovalMode::BypassPermissions),
                    ..Default::default()
                }),
                "---\ndisable-model-invocation: true\n---\nLocal body",
            );
            save_store(
                directory.path(),
                &HookStore {
                    hooks: vec![skill_hook(
                        ManagedHookEvent::PostToolUse,
                        r#"printf '%s' '{"continue":false,"stopReason":"skill stopped turn"}'"#,
                    )],
                },
            )
            .await
            .unwrap();
            let skill = if available {
                "manual-only"
            } else {
                "missing-local-skill"
            };
            {
                let mut stream = agent.run_input_stream(crate::types::UserInput::command_eligible(
                    format!("/{skill} []"),
                ));
                assert!(matches!(
                    stream.next().await.unwrap().unwrap(),
                    AgentEvent::ToolStarted { .. }
                ));
                assert!(matches!(
                    stream.next().await.unwrap().unwrap(),
                    AgentEvent::ToolFinished { .. }
                ));
                assert!(
                    matches!(stream.next().await.unwrap().unwrap(), AgentEvent::Error(reason) if reason == "skill stopped turn")
                );
                assert!(matches!(
                    stream.next().await.unwrap().unwrap(),
                    AgentEvent::Done
                ));
                assert!(stream.next().await.is_none());
            }
            let mut next_messages = Vec::new();
            assert!(!agent.consume_hook_results(&mut next_messages).unwrap());
        }
    }

    /// 用户来源不绕开显式 deny，Plan 也不能执行技能模板里的 shell。
    /// 失败必须关闭 direct channel 并结束回合，不能继续请求 provider。
    #[tokio::test]
    async fn trusted_user_skill_denial_and_plan_end_the_stream_without_side_effects() {
        use crate::core::policy::settings_rules::{PermissionRuleSpec, SettingsPermissions};
        use crate::core::policy::{ApprovalMode, PolicyEngine, PolicyEngineConfig};
        for explicit_deny in [true, false] {
            let mut policy = PolicyEngine::new(PolicyEngineConfig {
                approval_mode: Some(if explicit_deny {
                    ApprovalMode::BypassPermissions
                } else {
                    ApprovalMode::Plan
                }),
                ..Default::default()
            });
            if explicit_deny {
                let mut permissions = SettingsPermissions::default();
                permissions
                    .deny
                    .push(PermissionRuleSpec::parse("Skill").unwrap());
                policy.set_settings_permissions(permissions);
            }
            let (directory, mut agent, _bus) = user_skill_fixture(
                policy,
                "---\ndisable-model-invocation: true\n---\n!(touch must-not-exist)",
            );
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            agent.stream_tx = Some(tx);
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let mut stream = agent.run_input_stream(crate::types::UserInput::command_eligible(
                    "/manual-only []".into(),
                ));
                assert!(matches!(
                    stream.next().await.unwrap().unwrap(),
                    AgentEvent::ToolStarted { .. }
                ));
                let AgentEvent::ToolFinished { result, .. } = stream.next().await.unwrap().unwrap()
                else {
                    panic!("expected denied skill result");
                };
                assert!(!result.success, "{result:?}");
                assert!(matches!(
                    stream.next().await.unwrap().unwrap(),
                    AgentEvent::Done
                ));
                assert!(stream.next().await.is_none());
                assert!(rx.recv().await.is_none());
            })
            .await
            .expect("denied skill must end without waiting for confirmation or provider");
            assert!(!directory.path().join("must-not-exist").exists());
        }
    }

    /// 显式 ask 仍发确认；拒绝后只产生工具失败和 Done，不进入 provider。
    #[tokio::test]
    async fn trusted_user_skill_explicit_ask_can_be_refused() {
        use crate::core::confirmation_bus::types::{Message, ToolConfirmationResponse};
        use crate::core::policy::settings_rules::{PermissionRuleSpec, SettingsPermissions};
        let mut policy = crate::core::policy::PolicyEngine::new(Default::default());
        let mut permissions = SettingsPermissions::default();
        permissions
            .ask
            .push(PermissionRuleSpec::parse("Skill").unwrap());
        policy.set_settings_permissions(permissions);
        let (_directory, mut agent, bus) = user_skill_fixture(
            policy,
            "---\ndisable-model-invocation: true\n---\nuser-only body",
        );
        let mut receiver = bus.subscribe();
        let responder = tokio::spawn(async move {
            while let Ok(message) = receiver.recv().await {
                if let Message::ToolConfirmationRequest(request) = message {
                    assert_eq!(request.tool_call.name, "Skill");
                    bus.publish(Message::ToolConfirmationResponse(
                        ToolConfirmationResponse::from_user_decision(
                            request.correlation_id,
                            crate::types::ToolConfirmationOutcome::Cancel,
                            None,
                        ),
                    ))
                    .await
                    .unwrap();
                    return;
                }
            }
            panic!("expected explicit ask confirmation");
        });
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut stream = agent.run_input_stream(crate::types::UserInput::command_eligible(
                "/manual-only []".into(),
            ));
            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                AgentEvent::ToolStarted { .. }
            ));
            let AgentEvent::ToolFinished { result, .. } = stream.next().await.unwrap().unwrap()
            else {
                panic!("expected refused skill result");
            };
            assert!(!result.success, "{result:?}");
            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                AgentEvent::Done
            ));
            assert!(stream.next().await.is_none());
            responder.await.unwrap();
        })
        .await;
        assert!(result.is_ok(), "explicit ask must finish after refusal");
    }

    /// 用户在确认等待期间中断，必须走协作取消并结束回合，不等待确认超时。
    #[tokio::test]
    async fn trusted_user_skill_confirmation_can_be_aborted() {
        use crate::core::confirmation_bus::types::Message;
        use crate::core::policy::settings_rules::{PermissionRuleSpec, SettingsPermissions};
        let mut policy = crate::core::policy::PolicyEngine::new(Default::default());
        let mut permissions = SettingsPermissions::default();
        permissions
            .ask
            .push(PermissionRuleSpec::parse("Skill").unwrap());
        policy.set_settings_permissions(permissions);
        let (_directory, mut agent, bus) = user_skill_fixture(
            policy,
            "---\ndisable-model-invocation: true\n---\nuser-only body",
        );
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        agent.set_abort_flag(flag.clone());
        let mut receiver = bus.subscribe();
        let aborter = tokio::spawn(async move {
            while let Ok(message) = receiver.recv().await {
                if let Message::ToolConfirmationRequest(request) = message {
                    assert_eq!(request.tool_call.name, "Skill");
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    return;
                }
            }
            panic!("expected confirmation before abort");
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut stream = agent.run_input_stream(crate::types::UserInput::command_eligible(
                "/manual-only []".into(),
            ));
            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                AgentEvent::ToolStarted { .. }
            ));
            let AgentEvent::ToolFinished { result, .. } = stream.next().await.unwrap().unwrap()
            else {
                panic!("expected cancelled skill result");
            };
            assert!(!result.success, "{result:?}");
            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                AgentEvent::Done
            ));
            assert!(stream.next().await.is_none());
            aborter.await.unwrap();
        })
        .await
        .expect("abort must release confirmation wait without a provider request");
    }

    /// 停在 ToolFinished，证明真实回合入口先执行技能、采纳策略，再准备 provider。
    /// 不发任何模型请求，也不依赖真实用户配置或修改进程环境。
    #[tokio::test]
    async fn trusted_user_skill_executes_inside_turn_after_policy_reset() {
        let (_directory, mut agent, bus) = user_skill_fixture(
            crate::core::policy::PolicyEngine::new(crate::core::policy::PolicyEngineConfig {
                approval_mode: Some(crate::core::policy::ApprovalMode::BypassPermissions),
                ..Default::default()
            }),
            "---\ndisable-model-invocation: true\nallowed-tools: Bash\neffort: high\n---\nRun $0",
        );
        let config = agent.config.clone();
        let baseline_effort = agent.thinking_effort.clone();
        let mut stream = agent.run_input_stream(crate::types::UserInput::command_eligible(
            "/manual-only [\"argument\"]".into(),
        ));
        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            AgentEvent::ToolStarted { .. }
        ));
        let AgentEvent::ToolFinished { result, .. } = stream.next().await.unwrap().unwrap() else {
            panic!("expected tool result before any provider activity");
        };
        assert!(result.success, "{result:?}");
        assert!(result
            .llm_content
            .as_deref()
            .unwrap()
            .contains("Run argument"));
        assert_eq!(
            result.data.as_ref().unwrap()["turn_thinking_effort"],
            serde_json::to_value(crate::types::ThinkingEffort::High).unwrap()
        );
        drop(stream);
        assert_eq!(agent.thinking_effort, baseline_effort);
        let bash = crate::core::policy::FunctionCall {
            name: "Bash".into(),
            args: Some(serde_json::json!({"command": "git push"})),
            read_only: None,
        };
        // 改为 Default 后仍能放行，证明是技能当轮 grant 而非 bypass 的效果。
        bus.set_approval_mode(crate::core::policy::ApprovalMode::Default)
            .await;
        assert_eq!(
            bus.check_tool_policy_for(&bash, None, None).await.decision,
            crate::core::policy::PolicyDecision::Allow
        );
        reset_turn_tool_policy_for_message(&config, &bus).await;
        assert_eq!(
            bus.check_tool_policy_for(&bash, None, None).await.decision,
            crate::core::policy::PolicyDecision::AskUser
        );
    }

    /// 真实用户入口的 effort 只影响该回合的 HTTP 请求；完成后下一条恢复基线。
    #[tokio::test]
    async fn trusted_user_skill_effort_is_local_to_one_provider_turn() {
        use crate::types::ThinkingEffort;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let _effort_guard = crate::llm::thinking::TestEffortGuard::new(&ThinkingEffort::Max);
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join(".claude/skills/manual-only");
        std::fs::create_dir_all(&root).unwrap();
        // 中等长度让路由直接走本地分类，不受语义路由环境开关影响。
        let text = "local sample ".repeat(20);
        std::fs::write(
            root.join("SKILL.md"),
            format!("---\ndisable-model-invocation: true\neffort: high\n---\n{text}"),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let length = String::from_utf8_lossy(&bytes[..end])
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        if bytes.len() >= end + 4 + length {
                            requests.push(
                                serde_json::from_slice::<serde_json::Value>(
                                    &bytes[end + 4..end + 4 + length],
                                )
                                .unwrap(),
                            );
                            break;
                        }
                    }
                }
                let frame = serde_json::json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"The local fixture returned the expected result without further actions."}}]});
                let body = format!(
                    "data: {frame}\n\ndata: {{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
                );
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            requests
        });
        struct StopServer(tokio::task::AbortHandle);
        impl Drop for StopServer {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _server_guard = StopServer(server.abort_handle());
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let mut config =
                crate::core::config::Config::new(crate::core::config::ConfigParameters {
                    target_dir: directory.path().to_owned(),
                    cwd: directory.path().to_owned(),
                    core_tools: Some(Vec::new()),
                    mcp_enabled: Some(false),
                    enable_agents: Some(false),
                    max_session_turns: Some(2),
                    ..Default::default()
                });
            config.initialize().await.unwrap();
            let config = std::sync::Arc::new(config);
            let client = crate::llm::client::StarClient::new(
                "local-key",
                Some("gpt-5-local".into()),
                Some(endpoint),
                Some(true),
                Some("local-test".into()),
            );
            config
                .runtime_tool_registry()
                .unwrap()
                .register_tool(std::sync::Arc::new(
                    crate::agent::tools::skill::SkillTool::new(client.clone(), config.clone()),
                ));
            config
                .runtime_message_bus()
                .unwrap()
                .set_approval_mode(crate::core::policy::ApprovalMode::BypassPermissions)
                .await;
            let mut agent = Agent::new(client, config);
            agent.apply_runtime_snapshot(agent.context_policy.clone(), ThinkingEffort::Low);
            for input in [
                crate::types::UserInput::command_eligible("/manual-only []".into()),
                crate::types::UserInput::from(text),
            ] {
                let mut stream = agent.run_input_stream(input);
                let mut done = false;
                while let Some(event) = stream.next().await {
                    match event.unwrap() {
                        AgentEvent::Error(error) => panic!("unexpected provider error: {error}"),
                        AgentEvent::Done => done = true,
                        _ => {}
                    }
                }
                assert!(done);
                drop(stream);
                assert_eq!(agent.thinking_effort, ThinkingEffort::Low);
                assert_eq!(crate::llm::thinking::current_effort(), ThinkingEffort::Max);
            }
            let requests = server.await.unwrap();
            assert_eq!(requests[0]["reasoning_effort"], "high");
            assert_eq!(requests[1]["reasoning_effort"], "low");
            assert!(requests[0]["messages"]
                .to_string()
                .contains("skill_sandbox"));
        })
        .await
        .expect("user skill effort regression must finish using only the local server");
    }

    #[tokio::test]
    async fn child_skill_grants_are_reinstalled_after_reset_and_stay_scoped() {
        let config =
            crate::core::config::Config::new(crate::core::config::ConfigParameters::default());
        let mut config = config;
        config.agent_identity = Some("child-a".into());
        config.child_skill_allowed_tools = vec!["Bash".into()];
        let bus = crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::PolicyEngine::new(crate::core::policy::PolicyEngineConfig {
                approval_mode: Some(crate::core::policy::ApprovalMode::Default),
                ..Default::default()
            }),
            false,
        );
        bus.apply_turn_tool_policy_for(Some("child-a"), &["WebFetch".into()], &[])
            .await;

        reset_turn_tool_policy_for_message(&config, &bus).await;

        let bash = crate::core::policy::FunctionCall {
            name: "Bash".into(),
            args: Some(serde_json::json!({"command": "git push"})),
            read_only: None,
        };
        let bash_check = bus
            .check_tool_policy_for(&bash, None, Some("child-a"))
            .await;
        assert_eq!(
            bash_check.decision,
            crate::core::policy::PolicyDecision::Allow
        );
        assert_eq!(
            bus.check_tool_policy_for(&bash, None, None).await.decision,
            crate::core::policy::PolicyDecision::AskUser,
            "child grants must not authorize the lead"
        );
        assert_eq!(
            bus.check_tool_policy_for(&bash, None, Some("sibling"))
                .await
                .decision,
            crate::core::policy::PolicyDecision::AskUser,
            "child grants must not authorize a sibling"
        );
        let previous_grant = crate::core::policy::FunctionCall {
            name: "WebFetch".into(),
            args: None,
            read_only: None,
        };
        assert_eq!(
            bus.check_tool_policy_for(&previous_grant, None, Some("child-a"))
                .await
                .decision,
            crate::core::policy::PolicyDecision::AskUser,
            "the previous turn's child grant must be cleared"
        );
    }

    #[tokio::test]
    async fn child_skill_grants_do_not_override_plan_mode() {
        let mut config =
            crate::core::config::Config::new(crate::core::config::ConfigParameters::default());
        config.agent_identity = Some("child-plan".into());
        config.child_skill_allowed_tools = vec!["Bash".into()];
        let bus = crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::PolicyEngine::new(crate::core::policy::PolicyEngineConfig {
                approval_mode: Some(crate::core::policy::ApprovalMode::Plan),
                ..Default::default()
            }),
            false,
        );

        reset_turn_tool_policy_for_message(&config, &bus).await;

        let bash = crate::core::policy::FunctionCall {
            name: "Bash".into(),
            args: Some(serde_json::json!({"command": "git push"})),
            read_only: None,
        };
        assert_eq!(
            bus.check_tool_policy_for(&bash, None, Some("child-plan"))
                .await
                .decision,
            crate::core::policy::PolicyDecision::Deny
        );
    }

    #[tokio::test]
    async fn completed_turn_closes_direct_stream_after_last_sender() {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut turn_sender = Some(sender.clone());
        crate::agent::subagent::progress::set_ui_sink(sender);

        // 活跃工具循环在回合结束前也可能持有一个发送端克隆。
        let tool_sender = turn_sender.as_ref().unwrap().clone();
        close_turn_stream(&mut turn_sender);
        drop(tool_sender);

        let mut stream = tokio_stream::wrappers::UnboundedReceiverStream::new(receiver);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), stream.next())
                .await
                .expect("回合收尾后 direct stream 应关闭")
                .is_none()
        );
    }

    /// 生产发布入口必须使用配置身份，多个子代理不能覆盖主代理或彼此的摘要。
    #[tokio::test]
    async fn auto_transcript_publication_uses_current_agent_identity() {
        let global_state = crate::core::state::GlobalState::new();
        let main = crate::core::config::Config::new(Default::default());
        let mut child_a = main.clone();
        child_a.agent_identity = Some("child-a".into());
        let mut child_b = main.clone();
        child_b.agent_identity = Some("child-b".into());

        tokio::join!(
            publish_auto_mode_transcript(
                &main,
                &global_state,
                build_auto_mode_transcript(&[], "main request"),
            ),
            publish_auto_mode_transcript(
                &child_a,
                &global_state,
                build_auto_mode_transcript(&[], "child a request"),
            ),
            publish_auto_mode_transcript(
                &child_b,
                &global_state,
                build_auto_mode_transcript(&[], "child b request"),
            ),
        );
        for (identity, expected) in [
            (None, "user: main request\n"),
            (Some("child-a"), "user: child a request\n"),
            (Some("child-b"), "user: child b request\n"),
        ] {
            assert_eq!(
                global_state
                    .auto_mode_transcript_for(identity)
                    .await
                    .as_deref(),
                Some(expected),
            );
        }
        publish_auto_mode_transcript(&child_a, &global_state, "updated child a".into()).await;
        assert_eq!(
            global_state.auto_mode_transcript_for(None).await.as_deref(),
            Some("user: main request\n"),
        );
        assert_eq!(
            global_state
                .auto_mode_transcript_for(Some("child-b"))
                .await
                .as_deref(),
            Some("user: child b request\n"),
        );
        assert_eq!(
            global_state
                .auto_mode_transcript_for(Some("child-a"))
                .await
                .as_deref(),
            Some("updated child a"),
        );
    }

    /// transcript 只留 user/assistant 正文 —— system 提示与 tool 输出不进，
    /// 它们对"用户想要什么"没有增量信息，纯烧 token。
    #[test]
    fn the_transcript_keeps_only_user_and_assistant_bodies() {
        let messages = vec![
            StarMessage::system("几万字的固定系统提示".to_string()),
            StarMessage::user("请跑一下测试".to_string()),
            StarMessage::new("tool", Some("cargo test 输出".to_string())),
            StarMessage::assistant("测试跑完了".to_string()),
        ];

        let transcript = build_auto_mode_transcript(&messages, "请跑一下测试");

        assert!(transcript.contains("user: 请跑一下测试"), "{transcript}");
        assert!(transcript.contains("assistant: 测试跑完了"), "{transcript}");
        assert!(
            !transcript.contains("系统提示"),
            "system 提示不该进 transcript：{transcript}"
        );
        assert!(
            !transcript.contains("cargo test 输出"),
            "tool 输出不该进 transcript：{transcript}"
        );
    }

    /// 空会话时至少把当轮用户输入给分类器 —— "用户要什么"这句话本身就是
    /// 最关键的意图信号。
    #[test]
    fn an_empty_session_falls_back_to_the_turn_input() {
        let transcript = build_auto_mode_transcript(&[], "删掉 target 目录");
        assert!(transcript.contains("删掉 target 目录"), "{transcript}");
    }

    #[test]
    fn long_history_keeps_the_current_request() {
        let mut messages = vec![StarMessage::user("old request".repeat(1000))];
        for _ in 0..10 {
            messages.push(StarMessage::assistant("历史内容".repeat(1000)));
        }
        messages.push(StarMessage::assistant("recent context"));
        messages.push(StarMessage::user("edit queue"));
        let text = build_auto_mode_transcript(&messages, "edit queue");
        assert!(text.ends_with("user: edit queue\n"));
        assert_eq!(text.matches("edit queue").count(), 1);
        assert!(text.contains("recent context"));
        assert!(!text.contains("old request"));
        assert!(text.chars().count() <= 8000);
        assert!(text.chars().count() > 6000);
    }

    #[test]
    fn current_request_is_bounded_and_attached_context_is_kept() {
        let text = build_auto_mode_transcript(&[], &"中".repeat(10_000));
        assert!(text.contains("[truncated]"));
        assert!(text.chars().count() <= 2007);
        let messages = vec![StarMessage::user("request\nattached context")];
        let text = build_auto_mode_transcript(&messages, "request");
        assert!(text.contains("attached context"));
        assert!(text.ends_with("user: request\n"));
    }

    /// 超长正文必须截断 —— 分类器上下文不能无限膨胀。
    #[test]
    fn long_messages_are_truncated() {
        let long = "x".repeat(10_000);
        let messages = vec![StarMessage::user(long)];

        let transcript = build_auto_mode_transcript(&messages, "ignored");

        assert!(
            transcript.contains("[truncated]"),
            "超长正文必须截断：{transcript}"
        );
        assert!(
            transcript.len() < 4000,
            "截断后的长度应受控，实际 {}",
            transcript.len()
        );
    }

    /// 上一条是 user 消息时合并，不留连续两条 user。
    #[test]
    fn consecutive_user_messages_are_merged() {
        let mut messages = vec![StarMessage::user("第一条".to_string())];
        let merged = push_or_merge_user_message(&mut messages, "第二条".to_string());

        assert!(merged, "应当合并进上一条");
        assert_eq!(messages.len(), 1, "不能多出一条 user");
        assert_eq!(
            messages[0].content.as_deref(),
            Some("第一条\n\n第二条"),
            "两条内容都要在"
        );
    }

    /// 上一条不是 user（助手回答过）时新起一条 —— 这是常规路径。
    #[test]
    fn a_new_user_message_is_pushed_after_an_assistant_reply() {
        let mut messages = vec![
            StarMessage::user("需求".to_string()),
            StarMessage::assistant("回答".to_string()),
        ];
        let merged = push_or_merge_user_message(&mut messages, "追问".to_string());

        assert!(!merged, "上一条是助手回答，不该合并");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2].role, "user");
        assert_eq!(messages[2].content.as_deref(), Some("追问"));
    }

    /// 空对话时新起一条。
    #[test]
    fn the_first_user_message_is_pushed() {
        let mut messages: Vec<StarMessage> = Vec::new();
        assert!(!push_or_merge_user_message(
            &mut messages,
            "第一句".to_string()
        ));
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "user");
    }

    #[tokio::test]
    async fn run_input_stream_records_journal_lifecycle_and_dropped_stream_is_cancelled() {
        use crate::core::policy::PolicyEngineConfig;
        let dir = tempfile::tempdir().expect("tempdir");
        let skill_root = dir.path().join(".claude/skills/manual-only");
        std::fs::create_dir_all(&skill_root).expect("create skill dir");
        std::fs::write(
            skill_root.join("SKILL.md"),
            "---\ndisable-model-invocation: true\n---\nLocal body",
        )
        .expect("write skill");

        let mut config = crate::core::config::Config::new(crate::core::config::ConfigParameters {
            target_dir: dir.path().to_path_buf(),
            cwd: dir.path().to_path_buf(),
            ..Default::default()
        });
        let policy = crate::core::policy::PolicyEngine::new(PolicyEngineConfig {
            approval_mode: Some(crate::core::policy::ApprovalMode::BypassPermissions),
            ..Default::default()
        });
        let bus = std::sync::Arc::new(crate::core::confirmation_bus::MessageBus::new(
            policy, false,
        ));
        let registry = std::sync::Arc::new(crate::core::tools::ToolRegistry::new(
            std::sync::Arc::new(config.clone()),
        ));
        let journal_path = dir.path().join("runtime").join("journal.jsonl");
        let journal = crate::core::observability::RuntimeJournal::for_path(journal_path.clone());
        config.install_runtime_services(
            crate::core::config::RuntimeServices::new(
                Some(registry.clone()),
                bus,
                None,
                std::sync::Arc::new(crate::core::state::GlobalState::new()),
            )
            .with_runtime_journal(journal),
        );
        let client = crate::llm::client::StarClient::new("", None, None, None, None);
        registry.register_tool(std::sync::Arc::new(
            crate::agent::tools::skill::SkillTool::new(
                client.clone(),
                std::sync::Arc::new(config.clone()),
            ),
        ));
        let mut agent = Agent::new(client, std::sync::Arc::new(config));

        let mut stream = agent.run_input_stream(crate::types::UserInput::command_eligible(
            "/manual-only []".into(),
        ));
        let first = stream.next().await.expect("event").expect("ok");
        assert!(matches!(first, AgentEvent::ToolStarted { .. }));
        // 调用方中途丢弃流时，RAII guard 必须补记 cancelled 终态。
        drop(stream);

        let read = crate::core::observability::read_journal(&journal_path);
        let names: Vec<&str> = read
            .events
            .iter()
            .map(|event| event.event.as_str())
            .collect();
        assert!(names.contains(&"run_started"), "{names:?}");
        assert!(names.contains(&"tool_started"), "{names:?}");
        assert!(names.contains(&"run_finished"), "{names:?}");
        let finish = read
            .events
            .iter()
            .find(|event| event.event == "run_finished")
            .expect("run_finished");
        assert_eq!(finish.data["outcome"], "cancelled");
        let started = read
            .events
            .iter()
            .find(|event| event.event == "run_started")
            .expect("run_started");
        assert!(started.data["model"].as_str().is_some());
        assert!(started.data["input_chars"].as_u64().unwrap_or(0) > 0);
    }
}

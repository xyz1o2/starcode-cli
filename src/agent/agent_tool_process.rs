use crate::agent::agent_core::Agent;
use crate::agent::agent_loop::TurnResult;
use crate::agent::loop_engineering::{LoopState, LoopStrategy, StructuredError, ToolCallBudget};
use crate::agent::nudges;
use crate::agent::tool_routing::{
    build_tool_loop_signature, detect_tool_loop, is_edit_tool_name, is_read_only_tool_name,
    json_fallback_enabled, json_fallback_extract_tool_call, resolved_read_only_turn_limit,
};
use crate::agent::{hooks, reflection, tool_helpers};
use crate::core::i18n;
use crate::types::{StarMessage, StarToolCall, ToolResult};
use std::collections::{HashSet, VecDeque};

/// 判断本轮纯文本是否在回应刚返回的工具结果。
///
/// `process_llm_response` 已把本轮 assistant 消息压进 `messages`。
/// 从它向前只略过目标收敛和验证提醒：它们允许报告完成或未执行的验证，
/// 不应把合法收尾误判为拒绝行动。用户消息、其他系统指令和更早的
/// assistant 消息仍是边界，不能拿历史工具调用作为本轮已行动的证据。
#[cfg(test)]
fn follows_tool_results(messages: &[StarMessage]) -> bool {
    let Some(assistant_index) = messages.iter().rposition(|m| m.role == "assistant") else {
        return false;
    };
    messages[..assistant_index]
        .iter()
        .rev()
        .find(|message| {
            !(message.role == "system"
                && message.content.as_deref().is_some_and(|text| {
                    text.starts_with("[GOAL_CONVERGE] ")
                        || text.starts_with("[VERIFICATION_REMINDER] ")
                }))
        })
        .is_some_and(|message| message.role == "tool")
}

impl Agent {
    // 处理 LLM 响应（包括工具执行）
    pub(crate) async fn process_llm_response(
        &mut self,
        user_input: &str,
        messages: &mut Vec<StarMessage>,
        content: String,
        reasoning: String,
        tool_calls: Vec<StarToolCall>,
        usage: Option<crate::types::StarUsage>,
        content_streamed: bool,
        reasoning_streamed: bool,
        current_turn: i32,
        skip_verification: bool,
        verification_required: &mut tool_helpers::VerificationState,
        tool_loop_repeat_threshold: usize,
        tool_signature_history: &mut VecDeque<String>,
        tool_loop_interventions: &mut usize,
        nudge_interventions: &mut usize,
        consecutive_read_only_turns: &mut usize,
        file_read_tracker: &mut std::collections::HashMap<String, usize>,
        turn_active_tools: &HashSet<String>,
        loop_state: &mut LoopState,
    ) -> TurnResult {
        // Emit stats update
        if let Some(ref usage) = usage {
            // 命中率用跨 provider 的分母（见 `types::cache_hit_rate`）—— 直接拿
            // cache_read / prompt_tokens 在 Anthropic 侧会算出 >100% 的荒谬值。
            let hit = crate::types::cache_hit_rate(usage)
                .map(|p| format!(" ({p:.1}%)"))
                .unwrap_or_default();
            crate::utils::logging::append_debug_log_line(&format!(
                "[TOKEN-API] Turn {} actual: prompt={}, completion={}, total={}, cache_read={}, cache_write={}{hit}",
                current_turn,
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.total_tokens,
                usage.cache_read_tokens,
                usage.cache_creation_tokens,
            ));
            // Surface usage to consumers (eval harness, UI, cost tracking).
            self.emit_event(crate::agent::messaging::AgentEvent::StatsUpdate {
                token_usage: Some(usage.clone()),
            });
        }

        // JSON 协议兼容仅转换模型明确返回的对象，随后复用正常的预算、hook 和权限链。
        let tool_calls = if tool_calls.is_empty() && json_fallback_enabled() {
            json_fallback_extract_tool_call(&content, turn_active_tools)
                .into_iter()
                .collect()
        } else {
            tool_calls
        };

        // Check for tool loop
        if !tool_calls.is_empty() {
            let signature = build_tool_loop_signature(&tool_calls);
            tool_signature_history.push_back(signature);
            while tool_signature_history.len() > 12 {
                tool_signature_history.pop_front();
            }
            if let Some(loop_reason) =
                detect_tool_loop(tool_signature_history, tool_loop_repeat_threshold)
            {
                *tool_loop_interventions += 1;
                let guard_msg = format!(
                    "Tool loop guard: {}. The repeated tool call was not executed. Reuse the previous tool result already in the conversation, or switch to a different tool such as `Grep`, `Glob`, `Read`, or `ProjectMap`. Do not call the same tool with the same arguments again.",
                    loop_reason
                );
                messages.push(StarMessage::system(format!(
                    "[TOOL_LOOP_GUARD]\n{}\nContinue the task without repeating that tool call.",
                    guard_msg
                )));
                // 不清空历史：保留历史让同一模式的重复检测在下一轮更快触发，
                // 避免相同的工具调用模式需要重新累积 repeat_threshold 次才再次拦截。
                // 当 LLM 切换到不同工具时，detect_tool_loop 会自然地不再触发。

                let max_interventions = std::env::var("STAR_TOOL_LOOP_MAX_INTERVENTIONS")
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(5)
                    .clamp(2, 20);
                if *tool_loop_interventions >= max_interventions {
                    let msg = i18n::t1("agent.tool_loop.guard.limit")
                        .replace("{0}", &max_interventions.to_string());
                    messages.push(StarMessage::system(msg));
                    // Reset counter so next intervention cycle starts fresh
                    *tool_loop_interventions = 0;
                    return TurnResult::Continue;
                }

                return TurnResult::Continue;
            }
        }

        // Build assistant message from collected content
        let mut assistant_message = StarMessage::assistant(content.clone());
        assistant_message.reasoning_content = if reasoning.is_empty() {
            None
        } else {
            Some(reasoning.clone())
        };
        if !tool_calls.is_empty() {
            assistant_message.tool_calls = Some(tool_calls.clone());
        }
        messages.push(assistant_message);

        // Check if we have tool calls to execute
        if !tool_calls.is_empty() {
            // 工具前补发尚未交付的内容。正文保留 headless 的 Message 契约，
            // 推理则在 UI 直连或 headless 增量已发送后跳过整段重放。
            if !content.is_empty() && !content_streamed {
                self.emit_event(crate::agent::messaging::AgentEvent::Message(
                    content.clone(),
                ));
            }
            if !reasoning.is_empty() && !reasoning_streamed {
                self.emit_event(crate::agent::messaging::AgentEvent::ReasoningDelta(
                    reasoning.clone(),
                ));
            }

            // 不再合成 "Reading/Editing xxx" 之类的文字说明：
            // UI 的 ⏺ 工具行已完整显示工具名与参数，合成文字会与之重复

            // 模型产生了有效的工具调用 — 重置 nudge 计数器
            // 只有连续的空响应才会累积计数防止无限循环
            *nudge_interventions = 0;

            // Execute tool calls
            self.execute_tool_calls_in_loop(
                user_input,
                messages,
                &tool_calls,
                current_turn,
                skip_verification,
                verification_required,
                consecutive_read_only_turns,
                file_read_tracker,
                loop_state,
            )
            .await;

            // Continue to next round
            TurnResult::Continue
        } else {
            // No tool calls — detect empty/silent responses that indicate the model
            // refused to act (e.g. safety guardrails, context pollution). Inject a
            // recovery nudge and retry once instead of silently exiting the loop.
            let content_trimmed = content.trim();

            // Global nudge limit: prevent infinite loops from guards injecting nudges
            let max_nudge_interventions = std::env::var("STAR_NUDGE_MAX_INTERVENTIONS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(3)
                .clamp(1, 10);

            if content_trimmed.is_empty() && reasoning.is_empty() {
                // Truly empty response — no content AND no reasoning at all.
                // Use nudge_interventions counter as the sole termination
                // condition (not the fragile already_nudged message check).
                if *nudge_interventions >= max_nudge_interventions {
                    crate::utils::logging::append_debug_log_line(
                        "[AGENT] empty model response persisted after recovery nudge — giving up",
                    );
                    messages.pop();
                    return TurnResult::Done;
                }
                crate::utils::logging::append_debug_log_line(
                    "[AGENT] empty model response (no content, no reasoning, no tool calls) — injecting recovery nudge",
                );
                messages.pop();
                *nudge_interventions += 1;
                self.emit_event(crate::agent::messaging::AgentEvent::Trace {
                    event: "agent_status".to_string(),
                    payload: serde_json::json!({
                        "status": "retrying",
                        "phase": "empty_response_recovery",
                        "message": "Model returned empty response, retrying...",
                    }),
                });
                messages.push(StarMessage::system(
                    nudges::NUDGE_EMPTY_RESPONSE.to_string(),
                ));
                return TurnResult::Continue;
            }

            // Model produced reasoning but no content/tool_calls — this is a
            // "thinking-only" response (common with DeepSeek reasoning models).
            // Instead of treating it as empty, inject a targeted nudge asking
            // the model to produce a concrete response after its reasoning.
            if content_trimmed.is_empty() && !reasoning.is_empty() {
                if *nudge_interventions >= max_nudge_interventions {
                    crate::utils::logging::append_debug_log_line(
                        "[AGENT] thinking-only response persisted after recovery nudge — giving up",
                    );
                    messages.pop();
                    return TurnResult::Done;
                }
                crate::utils::logging::append_debug_log_line(&format!(
                    "[AGENT] thinking-only response (reasoning={}chars, content=0) — injecting continue nudge",
                    reasoning.len(),
                ));
                messages.pop();
                *nudge_interventions += 1;
                self.emit_event(crate::agent::messaging::AgentEvent::Trace {
                    event: "agent_status".to_string(),
                    payload: serde_json::json!({
                        "status": "retrying",
                        "phase": "thinking_only_recovery",
                        "message": "Model produced reasoning but no response, retrying...",
                    }),
                });
                messages.push(StarMessage::system(nudges::NUDGE_THINKING_ONLY.to_string()));
                return TurnResult::Continue;
            }
            // Conclusion guard: if the agent is about to finish (Done) but
            // the last assistant message has no meaningful content, inject a
            // request for a conclusion/summary so the user sees a result.
            if content_trimmed.len() < 20 {
                let already_asked_conclusion = messages
                    .last()
                    .map(|m| {
                        m.role == "system"
                            && m.content
                                .as_deref()
                                .unwrap_or("")
                                .starts_with("[CONCLUSION_REQUEST]")
                    })
                    .unwrap_or(false);
                if !already_asked_conclusion
                    && current_turn > 1
                    && *nudge_interventions < max_nudge_interventions
                {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[AGENT] turn {} finishing with minimal content ({} chars) — requesting conclusion",
                        current_turn, content_trimmed.len(),
                    ));
                    *nudge_interventions += 1;
                    messages.push(StarMessage::system(
                        nudges::NUDGE_CONCLUSION_REQUEST.to_string(),
                    ));
                    return TurnResult::Continue;
                } else {
                    // Conclusion guard 放行（内容够长 / 首轮 / 已到上限）。
                    //
                    // 这里**不**重置 nudge 计数器：计数器的语义是「连续多少轮
                    // 没产出工具调用」（见 line 174 的唯一归零点）。模型给了一
                    // 段长文本不代表它干了活 —— 「几个工具调用 → 一段长文本」
                    // 的交替模式正是空转的形态，文本轮归零会让 nudge 上限对
                    // 那种空转永久失效（本次事故：子代理被拖到 turn 54+，
                    // token 烧到 84k+）。
                    //
                    // 真正的归零点只有一个：本轮产生了工具调用。
                }
            }

            // 有正文且没有工具调用即为终稿，不按自然语言动词重新开启工具循环。
            TurnResult::Done
        }
    }

    // 执行工具调用
    pub(crate) async fn execute_tool_calls_in_loop(
        &mut self,
        user_input: &str,
        messages: &mut Vec<StarMessage>,
        tool_calls: &[StarToolCall],
        current_turn: i32,
        skip_verification: bool,
        verification_required: &mut tool_helpers::VerificationState,
        consecutive_read_only_turns: &mut usize,
        file_read_tracker: &mut std::collections::HashMap<String, usize>,
        loop_state: &mut LoopState,
    ) {
        // 整个模型批次只推进一次：不能在内部 Batch/Barrier 段之间提前确认。
        self.tool_executor
            .retain_visible_scoped_instructions(messages);
        self.tool_executor.begin_scoped_instruction_batch();
        if tool_calls.iter().any(|call| {
            matches!(
                crate::core::tools::constants::resolve_registered_tool_name(&call.function.name),
                "Agent" | "Skill" | "WorkflowTool"
            )
        }) {
            self.tool_executor.set_agent_parent_context(messages);
            self.tool_executor.set_agent_parent_client(&self.client);
        }
        // ── Budget enforcement ──
        // 在 hook 前接受整个模型批次，避免部分执行导致协议消息不完整。
        // 暂停请求在工具边界生效：尚未执行的工具一律不启动，补齐 tool 结果保持协议完整。
        if self.run_exit.pause_requested_or_stop() && !self.is_aborted() {
            for call in tool_calls {
                messages.push(StarMessage::tool(
                    call.id.clone(),
                    "Paused by caller before tool execution; this call was NOT run. Resume from saved context.",
                ));
            }
            return;
        }
        if let Err(exhausted) = accept_tool_calls(&mut loop_state.budget, tool_calls) {
            crate::utils::logging::append_debug_log_line(&format!(
                "[BUDGET] turn {} rejected tool calls: {:?}",
                current_turn, exhausted
            ));
            if matches!(&exhausted, ToolBudgetExhausted::TotalSession { .. }) {
                loop_state.force_final_summary = true;
                loop_state.budget_stop_label = Some("tool_budget");
            }
            messages.push(StarMessage::system(
                exhausted.recovery_message(tool_calls.len()),
            ));
            return;
        }

        use crate::core::hooks::store::{has_enabled_hooks_for_events, ManagedHookEvent};
        let tool_events = [
            ManagedHookEvent::PreToolUse,
            ManagedHookEvent::PermissionRequest,
            ManagedHookEvent::PermissionDenied,
            ManagedHookEvent::PostToolUse,
            ManagedHookEvent::PostToolUseFailure,
            ManagedHookEvent::SubagentStart,
            ManagedHookEvent::SubagentStop,
        ];
        // 同步 hook 可要求立刻停下。此时一次只启动一个调用，避免后置审计落后于执行。
        // 没有相关 hook 时保留原有并发，已经提交的并行段由 execute_batch 收齐结果。
        let serial_hooks = self
            .config
            .subagent_hooks
            .iter()
            .any(|hook| hook.enabled && tool_events.contains(&hook.event))
            || match self.config.session_hook_root() {
                Ok(root) => has_enabled_hooks_for_events(&root, &tool_events)
                    .await
                    .unwrap_or(true),
                Err(_) => true,
            };
        let mut runnable_tool_calls: Vec<StarToolCall> = Vec::new();
        let mut lens_grep_nudged = false;
        let mut successful_edit_happened = false;
        let mut sequence_failed = false;
        for tool_call in tool_calls {
            if self.is_aborted() {
                messages.push(StarMessage::tool(
                    tool_call.id.clone(),
                    "Tool execution cancelled before start.",
                ));
                continue;
            }
            if let Some(reason) = self.config.hook_once_ledger.pending_stop() {
                messages.push(StarMessage::tool(tool_call.id.clone(), reason));
                continue;
            }
            if sequence_failed {
                messages.push(StarMessage::tool(
                    tool_call.id.clone(),
                    "skipped: earlier tool failed in sequence mode",
                ));
                continue;
            }
            // 定义级 hooks 是额外约束，不替换项目/用户级 hooks。先跑
            // 全局安全 hook，再跑代理定义内的局部 hook；任一 blocking
            // hook 拒绝都阻止本次工具调用。
            let pre_hook_result = self.run_tool_pre_hooks(user_input, tool_call).await;
            match pre_hook_result {
                Ok(mut prepared) => {
                    // StarLens：首个 Grep 前轻推一次"先回想系统认知"（默认关，不拦截 grep）。
                    if !lens_grep_nudged
                        && crate::core::tools::constants::resolve_registered_tool_name(
                            &tool_call.function.name,
                        ) == "Grep"
                        && crate::core::context::lens_service::is_enabled()
                    {
                        messages.push(StarMessage::system(
                            "StarLens: before grepping for where something lives or what calls what, \
                             recall the injected System Cognition (StarLens) overview — it may already \
                             name the file/owner. Grep stays correct for exact strings."
                                .to_string(),
                        ));
                        lens_grep_nudged = true;
                    }
                    if serial_hooks {
                        self.publish_tool_start(&prepared);
                        let result = self.execute_audited_tool(&mut prepared).await;
                        self.publish_tool_finish(&prepared, &result);
                        // 回写真实执行入参，不让下轮模型以为改写前的操作已发生。
                        if let Some(saved) = messages
                            .iter_mut()
                            .rev()
                            .find(|m| m.role == "assistant")
                            .and_then(|m| m.tool_calls.as_mut())
                            .and_then(|calls| calls.iter_mut().find(|call| call.id == prepared.id))
                        {
                            saved
                                .function
                                .arguments
                                .clone_from(&prepared.function.arguments);
                        }
                        sequence_failed = !result.success
                            && crate::agent::tool_executor::ToolExecutor::stop_sequence_on_failure(
                            );
                        verification_required.observe_batch(
                            std::slice::from_ref(&prepared),
                            std::slice::from_ref(&result),
                            skip_verification,
                        );
                        self.consume_tool_result(
                            user_input,
                            messages,
                            &prepared,
                            result,
                            skip_verification,
                            verification_required,
                            loop_state,
                            &mut successful_edit_happened,
                        )
                        .await;
                    }
                    runnable_tool_calls.push(prepared);
                }
                Err(reason) => {
                    // ── Denial Tracking ──
                    // Detect same-tool consecutive denials (≥3 → auto-inject
                    // nudge). 与连续拒绝跟踪一致。
                    if let Some(nudge_msg) = self
                        .denial_tracker
                        .record_denial(&tool_call.function.name, &reason)
                    {
                        let thresh = self.denial_tracker.threshold();
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[DENIAL_TRACKING] threshold ({thresh}) reached for {} — injecting nudge",
                            tool_call.function.name,
                        ));
                        messages.push(StarMessage::system(nudge_msg));
                    }

                    let blocked_result = ToolResult {
                        success: false,
                        output: None,
                        error: Some(reason),
                        data: None,
                        llm_content: None,
                    };
                    reflection::maybe_write_reflection_memory(
                        self.config.agent_working_dir(),
                        user_input,
                        tool_call,
                        &blocked_result,
                    )
                    .await;
                    messages.push(StarMessage::tool(
                        tool_call.id.clone(),
                        blocked_result.error.unwrap_or_default(),
                    ));
                }
            }
        }

        if !runnable_tool_calls.is_empty() {
            let segments = if serial_hooks {
                Vec::new()
            } else {
                tool_execution_segments(&runnable_tool_calls)
            };
            for segment in segments {
                match segment {
                    ToolExecutionSegment::Batch(indices) => {
                        let calls = indices
                            .iter()
                            .map(|&index| runnable_tool_calls[index].clone())
                            .collect::<Vec<_>>();
                        let results = self
                            .tool_executor
                            .execute_batch_with_events(
                                calls,
                                None,
                                self.abort_token.clone(),
                                |call| self.publish_tool_start(call),
                                |call, result| self.publish_tool_finish(call, result),
                            )
                            .await;
                        let observed_calls = indices
                            .iter()
                            .map(|&index| runnable_tool_calls[index].clone())
                            .collect::<Vec<_>>();
                        verification_required.observe_batch(
                            &observed_calls,
                            &results,
                            skip_verification,
                        );
                        for (index, result) in indices.into_iter().zip(results) {
                            self.consume_tool_result(
                                user_input,
                                messages,
                                &runnable_tool_calls[index],
                                result,
                                skip_verification,
                                verification_required,
                                loop_state,
                                &mut successful_edit_happened,
                            )
                            .await;
                        }
                    }
                    ToolExecutionSegment::Barrier(index) => {
                        let tool_call = &runnable_tool_calls[index];
                        self.publish_tool_start(tool_call);
                        let result = self.execute_single_tool(tool_call).await;
                        self.publish_tool_finish(tool_call, &result);
                        verification_required.observe_batch(
                            std::slice::from_ref(tool_call),
                            std::slice::from_ref(&result),
                            skip_verification,
                        );
                        self.consume_tool_result(
                            user_input,
                            messages,
                            tool_call,
                            result,
                            skip_verification,
                            verification_required,
                            loop_state,
                            &mut successful_edit_happened,
                        )
                        .await;
                    }
                }
            }

            // B1: Goal convergence nudge — injected ONCE per session, right
            // after the first successful edit. Keeps the agent from drifting
            // into unrelated code once the requested change is done.
            if successful_edit_happened {
                let already_nudged = messages.iter().any(|m| {
                    m.content
                        .as_deref()
                        .map(|c| c.contains("[GOAL_CONVERGE]"))
                        .unwrap_or(false)
                });
                if !already_nudged {
                    messages.push(StarMessage::system(
                        "[GOAL_CONVERGE] The user's request is the scope. If the requested change is complete and verified, stop here — do not fix unrelated issues, refactor adjacent code, or explore extra files. If verification has not run yet, verify the change now, then report done."
                            .to_string(),
                    ));
                }
            }

            // Track exploration depth and repeated file reads
            let had_action = runnable_tool_calls
                .iter()
                .any(|tc| !is_read_only_tool_name(&tc.function.name));
            if had_action {
                *consecutive_read_only_turns = 0;
                // B3: only reset counters for files that were actually edited.
                // Files read while exploring OTHER files keep their counts, so
                // the edit-one → explore-next pattern can't slip under the
                // REPEATED_READ radar.
                let edited_files: std::collections::HashSet<String> = runnable_tool_calls
                    .iter()
                    .filter(|tc| is_edit_tool_name(&tc.function.name))
                    .filter_map(extract_file_path_from_tool_call)
                    .collect();
                if edited_files.is_empty() {
                    file_read_tracker.clear();
                } else {
                    file_read_tracker.retain(|f, _| !edited_files.contains(f));
                }
            } else {
                *consecutive_read_only_turns += 1;

                // Track which files are being read
                for tc in &runnable_tool_calls {
                    if is_read_only_tool_name(&tc.function.name) {
                        if let Some(file_path) = extract_file_path_from_tool_call(tc) {
                            let count = file_read_tracker.entry(file_path.clone()).or_insert(0);
                            *count += 1;

                            // 检索可能按行段多次读同一文件；Explore 用下方证据收敛提醒，
                            // 不使用要求立即编辑、禁止再次读文件的规则。
                            if *count >= 3
                                && self.config.subagent_type
                                    != Some(crate::core::agents::SubagentType::Explorer)
                            {
                                messages.push(StarMessage::system(format!(
                                    "[REPEATED_READ] You have read '{}' {} times without making any changes. \
                                     You MUST now make the edit or provide your analysis. Do NOT read this file again.",
                                    file_path, count
                                )));
                            }
                        }
                    }
                }

                let read_only_limit = resolved_read_only_turn_limit();
                if *consecutive_read_only_turns >= read_only_limit {
                    let count = *consecutive_read_only_turns;
                    *consecutive_read_only_turns = 0;
                    // 检索代理只做证据收敛；不能把编辑型任务的催促注入只读任务。
                    messages.push(StarMessage::system(read_only_turn_nudge(
                        self.config.subagent_type.as_ref(),
                        count,
                    )));
                }
            }
        }
    }

    fn publish_tool_start(&self, tool_call: &StarToolCall) {
        self.emit_tool_started(tool_call);
        self.emit_event(crate::agent::messaging::AgentEvent::ToolStarted {
            tool_call: tool_call.clone(),
        });
    }

    fn publish_tool_finish(&self, tool_call: &StarToolCall, result: &ToolResult) {
        self.emit_tool_finished(tool_call, result);
        self.emit_event(crate::agent::messaging::AgentEvent::ToolFinished {
            tool_call: tool_call.clone(),
            result: result.clone(),
        });
    }

    /// 模型和可信用户入口共享全局及定义级安全 hook，不能因调用来源而绕过。
    pub(super) async fn run_tool_pre_hooks(
        &self,
        user_input: &str,
        tool_call: &StarToolCall,
    ) -> Result<StarToolCall, String> {
        let mut outcome =
            hooks::run_pre_tool_hooks_scoped(&self.config, user_input, tool_call).await?;
        let mut prepared = tool_call.clone();
        if let Some(input) = &outcome.updated_input {
            prepared.function.arguments = input.to_string();
        }
        outcome.merge(
            hooks::run_defined_pre_tool_hooks_scoped(
                &self.config,
                &self.config.subagent_hooks,
                user_input,
                &prepared,
            )
            .await?,
        );
        if let Some(input) = outcome.updated_input {
            prepared.function.arguments = input.to_string();
        }
        if let Some(decision) = outcome.permission_decision {
            self.config
                .hook_once_ledger
                .set_permission(&prepared.id, decision);
        }
        Ok(prepared)
    }

    /// 用户技能仍走工具 hook 生命周期；前置拒绝不能进入权限门禁或模板预执行。
    pub(super) async fn execute_user_skill_with_hooks(
        &mut self,
        user_input: &str,
        tool_call: &mut StarToolCall,
    ) -> ToolResult {
        let prepared = match self.run_tool_pre_hooks(user_input, tool_call).await {
            Ok(prepared) => prepared,
            Err(reason) => {
                let result = ToolResult {
                    success: false,
                    output: None,
                    error: Some(reason),
                    data: None,
                    llm_content: None,
                };
                reflection::maybe_write_reflection_memory(
                    self.config.agent_working_dir(),
                    user_input,
                    tool_call,
                    &result,
                )
                .await;
                return result;
            }
        };
        *tool_call = prepared;
        let result = self
            .tool_executor
            .execute_user_skill_audited(tool_call, self.abort_token.clone())
            .await;
        self.run_tool_post_hooks(user_input, tool_call, &result)
            .await;
        result
    }

    /// 只读取成功 Skill 的内部元数据，不改动长寿命会话的基线档位。
    pub(super) fn skill_effort(
        tool_call: &StarToolCall,
        result: &ToolResult,
    ) -> Option<crate::types::ThinkingEffort> {
        if !result.success || tool_call.function.name != "Skill" {
            return None;
        }
        result
            .data
            .as_ref()
            .and_then(|data| data.get("turn_thinking_effort"))
            .and_then(serde_json::Value::as_str)
            .and_then(crate::types::ThinkingEffort::parse_skill_effort)
    }

    /// 只在一次性工具循环实例内采纳覆盖，保持子代理与父会话的档位相互独立。
    fn adopt_skill_effort(&mut self, tool_call: &StarToolCall, result: &ToolResult) {
        if let Some(effort) = Self::skill_effort(tool_call, result) {
            self.thinking_effort = effort.clone();
            self.tool_executor.set_agent_parent_thinking_effort(effort);
        }
    }

    /// 两种调用来源共享完成、失败审计与反思，不对前置 hook 已阻止的工具补发完成。
    async fn run_tool_post_hooks(
        &self,
        user_input: &str,
        tool_call: &StarToolCall,
        result: &ToolResult,
    ) {
        hooks::run_post_tool_hooks_scoped(&self.config, user_input, tool_call, result).await;
        if !self.config.subagent_hooks.is_empty() {
            hooks::run_defined_post_tool_hooks_scoped(
                &self.config,
                &self.config.subagent_hooks,
                user_input,
                tool_call,
                result,
            )
            .await;
        }
        if let Some(reason) = hooks::tool_failure_reason(result) {
            hooks::run_post_tool_failure_hooks_scoped(&self.config, tool_call, &reason).await;
        }
        reflection::maybe_write_reflection_memory(
            self.config.agent_working_dir(),
            user_input,
            tool_call,
            result,
        )
        .await;
    }

    /// 消费一次工具执行结果，保证串行 barrier 与批处理的后处理完全一致。
    #[allow(clippy::too_many_arguments)]
    async fn consume_tool_result(
        &mut self,
        user_input: &str,
        messages: &mut Vec<StarMessage>,
        tool_call: &StarToolCall,
        result: ToolResult,
        _skip_verification: bool,
        _verification_required: &mut tool_helpers::VerificationState,
        loop_state: &mut LoopState,
        successful_edit_happened: &mut bool,
    ) {
        if result.success {
            match crate::core::tools::constants::resolve_registered_tool_name(
                &tool_call.function.name,
            ) {
                "EnterPlanMode" => self.set_approval_mode(crate::types::ApprovalMode::Plan),
                "ExitPlanMode" => self.set_approval_mode(crate::types::ApprovalMode::Default),
                _ => {}
            }
        }
        self.adopt_skill_effort(tool_call, &result);

        if is_edit_tool_name(&tool_call.function.name) && result.success {
            *successful_edit_happened = true;
            self.verify_successful_edit(messages, tool_call);
        }
        self.run_tool_post_hooks(user_input, tool_call, &result)
            .await;
        if let Some(instruction) =
            record_tool_outcome(loop_state, &tool_call.function.name, &result)
        {
            messages.push(StarMessage::system(instruction));
        }

        // Record file access in memory system
        if is_read_only_tool_name(&tool_call.function.name) && result.success {
            if let Some(file_path) = extract_file_path_from_tool_call(tool_call) {
                let _ = self
                    .memory_manager
                    .record_file_access(&file_path, None, None)
                    .await;
            }
        }

        // 模型看到的正文优先用 `llm_content`：那是工具专门写给模型的一份
        // （工具名清单、参数 schema、使用说明），而 `output` 只是给人看的一行
        // 摘要。两者不同时，只发 `output` 等于把发现结果整个丢掉 ——
        // `ToolSearch` 就是这样让模型拿到 "Found 3 tool(s)" 却不知道是哪三个。
        let tool_msg_content = tool_helpers::llm_facing_content(&result);
        messages.push(StarMessage::tool(
            tool_call.id.clone(),
            tool_msg_content.clone(),
        ));
        self.tool_executor
            .record_scoped_instruction_delivery(&result);

        if is_edit_tool_name(&tool_call.function.name)
            && tool_msg_content.contains(crate::core::tools::constants::EDIT_FILE_NOT_READ_MARKER)
        {
            self.handle_edit_not_read_error(messages, tool_call);
        }
    }

    /// 成功编辑后执行已有的语法验证，失败结果注入模型上下文。
    fn verify_successful_edit(&self, messages: &mut Vec<StarMessage>, tool_call: &StarToolCall) {
        let Some(file_path) = extract_file_path_from_tool_call(tool_call) else {
            return;
        };
        let file_path = crate::core::utils::paths::resolve_tool_path(
            self.config.agent_working_dir(),
            &file_path,
        );
        let Ok(content) = std::fs::read_to_string(&file_path) else {
            return;
        };
        let verify_result = crate::core::tools::verify_edit::verify_edit_syntax(
            &file_path.to_string_lossy(),
            &content,
        );
        if verify_result.syntax_ok {
            return;
        }

        let verify_msg =
            crate::core::tools::verify_edit::format_verification_result(&verify_result);
        crate::utils::logging::append_debug_log_line(&format!(
            "[VERIFY] Post-edit syntax check failed: {}",
            verify_msg
        ));
        messages.push(StarMessage::system(verify_msg));
    }

    /// 处理编辑未读错误
    fn handle_edit_not_read_error(
        &self,
        messages: &mut Vec<StarMessage>,
        tool_call: &StarToolCall,
    ) {
        if let Ok(args) = serde_json::from_str::<serde_json::Value>(&tool_call.function.arguments) {
            let is_multi = args.get("edits").and_then(|e| e.as_array()).is_some();
            if is_multi {
                messages.push(StarMessage::system(format!(
                    "[REQUIRED ACTION] {} was blocked. The error above lists all unread files. \
                     Batch-call Read for EVERY file listed in the error in ONE response, then retry {}.",
                    tool_call.function.name, tool_call.function.name
                )));
            } else if let Some(fp) = args.get("file_path").and_then(|v| v.as_str()) {
                messages.push(StarMessage::system(format!(
                    "[REQUIRED ACTION] {} was blocked — '{}' has not been read. \
                     Call Read('{}') NOW, then retry. Do NOT retry without reading first.",
                    tool_call.function.name, fp, fp
                )));
            }
        }
    }

    /// 下一次 provider 请求前每代编辑仅提醒一次；不执行命令、不占预算，也不报告检查结果。
    pub(crate) fn remind_pending_verification(
        &self,
        messages: &mut Vec<StarMessage>,
        state: &mut tool_helpers::VerificationState,
        skip_verification: bool,
    ) {
        if !state.is_pending() {
            return;
        }
        // 跳过或取消也消费这代提醒，避免恢复后补发过期提醒；新编辑仍可触发。
        state.record_reminder();
        if skip_verification
            || self
                .abort_token
                .as_ref()
                .is_some_and(|token| token.is_cancelled())
            || self
                .abort_flag
                .as_ref()
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        {
            return;
        }
        messages.push(StarMessage::system(
            "[VERIFICATION_REMINDER] Files were edited. This reminder has not run any checks and is not evidence of verification. Use the repository instructions and build/test/lint configuration, changed scope, available toolchain, and user constraints to choose appropriate verification commands via Bash. Reuse relevant completed checks when they cover the latest edits; do not rerun them just because of this reminder. Report the commands actually run, working directory, scope, actual exit codes, and checks not run with reasons. Failed, denied, cancelled, unavailable, skipped, or unfinished checks are not passes. Respect instructions to skip verification."
                .to_string(),
        ));
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ToolBudgetExhausted {
    Total {
        accepted: usize,
        pending: usize,
        limit: usize,
    },
    TotalSession {
        accepted: usize,
        pending: usize,
        limit: usize,
    },
    PerTool {
        tool_name: String,
        accepted: usize,
        pending: usize,
        limit: usize,
    },
}

impl ToolBudgetExhausted {
    fn recovery_message(&self, batch_size: usize) -> String {
        match self {
            Self::Total {
                accepted,
                pending,
                limit,
            } => format!(
                "Tool call budget exhausted this turn ({accepted}/{limit} calls already made, \
                 {pending} pending in this {batch_size}-call response). Summarize your progress \
                 so far and describe the remaining work."
            ),
            Self::TotalSession {
                accepted,
                pending,
                limit,
            } => format!(
                "Total tool-call budget exhausted ({accepted}/{limit} calls already made, \
                 {pending} pending in this {batch_size}-call response). Do not call more tools; \
                 return a concise handoff using evidence already collected and state any gaps."
            ),
            Self::PerTool {
                tool_name,
                accepted,
                pending,
                limit,
            } => format!(
                "Tool call limit for `{tool_name}` is exhausted this turn ({accepted}/{limit} \
                 already accepted, {pending} pending in this {batch_size}-call response). Do not \
                 execute a partial batch; use prior results or choose a different tool."
            ),
        }
    }
}

/// 原子地接受一次模型/自动触发提出的工具批次；拒绝时不改变现有计数。
fn accept_tool_calls(
    budget: &mut ToolCallBudget,
    tool_calls: &[StarToolCall],
) -> Result<(), ToolBudgetExhausted> {
    if budget.calls_total.saturating_add(tool_calls.len()) > budget.max_calls_total {
        return Err(ToolBudgetExhausted::TotalSession {
            accepted: budget.calls_total,
            pending: tool_calls.len(),
            limit: budget.max_calls_total,
        });
    }
    if budget.calls_this_turn + tool_calls.len() > budget.max_calls_per_turn {
        return Err(ToolBudgetExhausted::Total {
            accepted: budget.calls_this_turn,
            pending: tool_calls.len(),
            limit: budget.max_calls_per_turn,
        });
    }

    let mut proposed_by_tool = std::collections::HashMap::<&str, usize>::new();
    for tool_call in tool_calls {
        *proposed_by_tool
            .entry(tool_call.function.name.as_str())
            .or_default() += 1;
    }
    for (tool_name, pending) in proposed_by_tool {
        let accepted = budget
            .tool_calls
            .get(tool_name)
            .copied()
            .unwrap_or_default();
        if accepted + pending > budget.max_calls_per_tool {
            return Err(ToolBudgetExhausted::PerTool {
                tool_name: tool_name.to_string(),
                accepted,
                pending,
                limit: budget.max_calls_per_tool,
            });
        }
    }

    budget.calls_this_turn += tool_calls.len();
    budget.calls_total += tool_calls.len();
    for tool_call in tool_calls {
        *budget
            .tool_calls
            .entry(tool_call.function.name.clone())
            .or_default() += 1;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum ToolExecutionSegment {
    Batch(Vec<usize>),
    Barrier(usize),
}

/// 将必须独占的检索工具、以及会流式产出进度的工具作为 barrier，保留相邻普通
/// 调用的批处理并发。
fn tool_execution_segments(tool_calls: &[StarToolCall]) -> Vec<ToolExecutionSegment> {
    let mut segments = Vec::new();
    let mut batch = Vec::new();

    for (index, tool_call) in tool_calls.iter().enumerate() {
        if is_barrier_tool(&tool_call.function.name) {
            if !batch.is_empty() {
                segments.push(ToolExecutionSegment::Batch(std::mem::take(&mut batch)));
            }
            segments.push(ToolExecutionSegment::Barrier(index));
        } else {
            batch.push(index);
        }
    }
    if !batch.is_empty() {
        segments.push(ToolExecutionSegment::Batch(batch));
    }

    segments
}

/// 走 Barrier（`execute_single_tool`）而非 Batch 的工具。
///
/// 以下工具必须独占执行：
/// - Skill：先消费本轮设置，再启动后续 Agent，避免同批调用继承旧档位。
/// - 检索类（CodebaseSearch / ProjectMap）：占用索引引擎，批处理并发会互相踩。
/// - 流式进度类（Bash / WebSearch）：只有 Barrier 路径会装 `update_output`
///   回调并把进度事件转发给 UI（见 `execute_single_tool`）。走 Batch 的话回调
///   是 `None`，命令运行期间界面上只有一个转圈图标、一点输出都看不到，
///   用户只能干等到超时 —— 这就是「卡住无反应」的来源。
///
/// 入口的工具名已由 `canonical_tool_name` 归一，这里仍按小写匹配，模型偶尔
/// 大小写写错也不会漏掉。Bash 是写工具，在 Batch 里本来就是串行执行的，
/// 改成 Barrier 不损失并发，反而因此拿到 abort_token：ESC 能真正打断正在跑
/// 的命令，而不是只打断 LLM 流。
fn is_barrier_tool(name: &str) -> bool {
    matches!(
        crate::core::tools::constants::resolve_registered_tool_name(name),
        "CodebaseSearch"
            | "ProjectMap"
            | "Bash"
            | "WebSearch"
            | "EnterPlanMode"
            | "ExitPlanMode"
            | "Skill"
    )
}

/// Extract file path from tool call arguments
fn extract_file_path_from_tool_call(tool_call: &StarToolCall) -> Option<String> {
    let args: serde_json::Value = serde_json::from_str(&tool_call.function.arguments).ok()?;

    // Try common parameter names
    for key in &["file_path", "filePath", "path", "filename", "file"] {
        if let Some(value) = args.get(*key).and_then(|v| v.as_str()) {
            return Some(value.to_string());
        }
    }

    // For multi_edit, extract from edits array
    if let Some(edits) = args.get("edits").and_then(|v| v.as_array()) {
        if let Some(first_edit) = edits.first() {
            if let Some(fp) = first_edit.get("file_path").and_then(|v| v.as_str()) {
                return Some(fp.to_string());
            }
        }
    }

    None
}

/// Record a tool execution outcome in the LoopState for failure tracking
/// and strategy adaptation. This was previously dead code — now wired up.
///
/// 返回一个可选的恢复指令：工具失败时，根据 `LoopState` 当前采纳的
/// `LoopStrategy` 生成明确的下一步动作，注入会话供 LLM 执行，使策略
/// 真正驱动行为（而非仅作展示/统计）。
fn record_tool_outcome(
    loop_state: &mut LoopState,
    tool_name: &str,
    result: &crate::types::ToolResult,
) -> Option<String> {
    // 子代理任务本身的失败/预算耗尽是交付结果（状态包已进工具正文），不是 main 的工具调用故障。
    // 计入 main 的 consecutive_failures 会让主会话在收到几个子代理失败后误判自己陷入死循环并退出。
    let canonical = crate::core::tools::constants::resolve_registered_tool_name(tool_name);
    if matches!(canonical, "Agent" | "TaskOutput" | "TaskStop") {
        return None;
    }
    if result.success {
        loop_state.record_success(tool_name, "tool_executed");
        return None;
    }

    let structured = StructuredError::from_tool_output(
        tool_name,
        result.output.as_deref().unwrap_or(""),
        result.error.as_deref().unwrap_or("unknown error"),
    );
    loop_state.record_failure(tool_name, "tool_executed", structured.clone());

    // 依据已采纳的策略生成可执行的恢复指令。
    let instruction = match loop_state.strategy {
        LoopStrategy::Normal => None,
        LoopStrategy::RetryWithDifferentArgs => Some(format!(
            "[RECOVERY] Tool `{}` failed. Retry with different arguments or a modified approach. Error: {}",
            tool_name, structured.error
        )),
        LoopStrategy::FallbackToSimplerTool => Some(format!(
            "[RECOVERY] Tool `{}` keeps failing. Switch to a simpler or alternative tool. Error: {}",
            tool_name, structured.error
        )),
        LoopStrategy::BreakAndReport => Some(format!(
            "[RECOVERY] Repeated failures with `{}`. STOP retrying this. Clearly report the blocker to the user and suggest concrete next steps. Error: {}",
            tool_name, structured.error
        )),
    };

    if instruction.is_some() {
        crate::utils::logging::append_debug_log_line(&format!(
            "[LOOP_CONTEXT] {:?} strategy -> recovery instruction injected",
            loop_state.strategy
        ));
    }

    instruction
}

/// 共用循环的收敛策略按任务职责区分，不按“多久没有写代码”惩罚检索代理。
fn read_only_turn_nudge(kind: Option<&crate::core::agents::SubagentType>, count: usize) -> String {
    let template = if matches!(kind, Some(crate::core::agents::SubagentType::Explorer)) {
        i18n::t1("agent.exploration.readonly_limit")
    } else {
        i18n::t1("agent.exploration.limit")
    };
    template.replace("{count}", &count.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::StarToolCallFunction;

    #[derive(Clone)]
    struct VerificationFakeTool {
        name: &'static str,
        status: &'static str,
        calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl crate::core::tools::tools::BaseDeclarativeTool for VerificationFakeTool {
        fn name(&self) -> &str {
            self.name
        }
        fn display_name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "Local verification regression fixture"
        }
        fn kind(&self) -> crate::core::tools::tools::Kind {
            crate::core::tools::tools::Kind::Other
        }
        fn parameter_schema(&self) -> serde_json::Value {
            serde_json::json!({"type":"object"})
        }
        fn create_invocation(
            &self,
            _params: serde_json::Value,
        ) -> Result<
            Box<dyn crate::core::tools::tools::ToolInvocation>,
            Box<dyn std::error::Error + Send + Sync>,
        > {
            Ok(Box::new(self.clone()))
        }
    }

    impl crate::core::tools::tools::ToolInvocation for VerificationFakeTool {
        fn get_description(&self) -> String {
            self.name.into()
        }
        fn tool_locations(&self) -> Vec<crate::core::tools::tools::ToolLocation> {
            Vec::new()
        }
        fn execute(
            &self,
            _signal: Option<&tokio_util::sync::CancellationToken>,
            _update: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            crate::core::tools::tools::ToolResult,
                            Box<dyn std::error::Error>,
                        >,
                    > + Send
                    + '_,
            >,
        > {
            Box::pin(async move {
                self.calls
                    .lock()
                    .expect("fake call log")
                    .push(self.name.into());
                Ok(crate::core::tools::tools::ToolResult {
                    output: format!("local-{}-{}", self.name, self.status),
                    data: None,
                    error: (self.status == "failed").then(|| {
                        crate::core::tools::tools::ToolError {
                            error_type: "fixture_failure".into(),
                            message: "local checker failed".into(),
                        }
                    }),
                    ..Default::default()
                })
            })
        }
    }

    type FakeCallLog = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    async fn verification_fixture(
        root: &std::path::Path,
        endpoint: String,
        status: &'static str,
    ) -> (
        Agent,
        std::sync::Arc<crate::core::confirmation_bus::MessageBus>,
        FakeCallLog,
    ) {
        use crate::core::policy::{
            types::{ApprovalMode, PolicyEngineConfig},
            PolicyEngine,
        };
        let mut config = crate::core::config::Config::new(crate::core::config::ConfigParameters {
            target_dir: root.to_path_buf(),
            cwd: root.to_path_buf(),
            core_tools: Some(Vec::new()),
            mcp_enabled: Some(false),
            enable_agents: Some(false),
            max_session_turns: Some(4),
            ..Default::default()
        });
        config
            .initialize()
            .await
            .expect("initialize local fake-tool project");
        let config = std::sync::Arc::new(config);
        let client = crate::llm::client::StarClient::new(
            "local-key",
            Some("gpt-5-local".into()),
            Some(endpoint),
            Some(true),
            Some("local-test".into()),
        );
        let bus = std::sync::Arc::new(crate::core::confirmation_bus::MessageBus::new(
            PolicyEngine::new(PolicyEngineConfig {
                approval_mode: Some(ApprovalMode::BypassPermissions),
                ..Default::default()
            }),
            false,
        ));
        let registry = std::sync::Arc::new(crate::core::tools::tool_registry::ToolRegistry::new(
            config.clone(),
        ));
        let calls = FakeCallLog::default();
        for name in ["Edit", "Bash", "Grep", "Read"] {
            registry.register_tool(std::sync::Arc::new(VerificationFakeTool {
                name,
                status,
                calls: calls.clone(),
            }));
        }
        let mut agent = Agent::new(client.clone(), config.clone());
        agent.tool_executor = std::sync::Arc::new(crate::agent::tool_executor::ToolExecutor::new(
            client,
            registry,
            Some(bus.clone()),
            config,
        ));
        (agent, bus, calls)
    }

    async fn apply_fake_batch(
        agent: &mut Agent,
        state: &mut tool_helpers::VerificationState,
        messages: &mut Vec<StarMessage>,
        calls: &[StarToolCall],
        skip_verification: bool,
        loop_state: &mut LoopState,
    ) {
        messages.push(StarMessage::assistant_with_tool_calls(calls.to_vec()));
        agent
            .execute_tool_calls_in_loop(
                "Return the requested change.",
                messages,
                calls,
                1,
                skip_verification,
                state,
                &mut 0,
                &mut std::collections::HashMap::new(),
                loop_state,
            )
            .await;
    }

    #[tokio::test]
    async fn parallel_tool_events_finish_in_completion_order_and_results_stay_ordered() {
        use crate::agent::messaging::AgentEvent;
        use crate::core::policy::{
            types::{ApprovalMode, PolicyEngineConfig},
            PolicyEngine,
        };
        use crate::core::tools::tools::{BaseDeclarativeTool, Kind};
        struct DelayRead;
        struct DelayInvocation {
            delay_ms: u64,
            tag: String,
        }
        impl BaseDeclarativeTool for DelayRead {
            fn name(&self) -> &str {
                "DelayRead"
            }
            fn display_name(&self) -> &str {
                "DelayRead"
            }
            fn description(&self) -> &str {
                "test-only delayed read"
            }
            fn kind(&self) -> Kind {
                Kind::Read
            }
            fn is_read_only(&self) -> bool {
                true
            }
            fn parameter_schema(&self) -> serde_json::Value {
                serde_json::json!({"type":"object"})
            }
            fn create_invocation(
                &self,
                params: serde_json::Value,
            ) -> Result<
                Box<dyn crate::core::tools::tools::ToolInvocation>,
                Box<dyn std::error::Error + Send + Sync>,
            > {
                Ok(Box::new(DelayInvocation {
                    delay_ms: params["delay_ms"].as_u64().unwrap_or(0),
                    tag: params["tag"].as_str().unwrap_or("").to_string(),
                }))
            }
        }
        impl crate::core::tools::tools::ToolInvocation for DelayInvocation {
            fn get_description(&self) -> String {
                self.tag.clone()
            }
            fn tool_locations(&self) -> Vec<crate::core::tools::tools::ToolLocation> {
                Vec::new()
            }
            fn execute(
                &self,
                _s: Option<&tokio_util::sync::CancellationToken>,
                _u: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<
                                crate::core::tools::tools::ToolResult,
                                Box<dyn std::error::Error>,
                            >,
                        > + Send
                        + '_,
                >,
            > {
                Box::pin(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
                    Ok(crate::core::tools::tools::ToolResult {
                        output: self.tag.clone(),
                        ..Default::default()
                    })
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::core::config::Config::new(crate::core::config::ConfigParameters {
            target_dir: dir.path().into(),
            cwd: dir.path().into(),
            core_tools: Some(Vec::new()),
            mcp_enabled: Some(false),
            enable_agents: Some(false),
            ..Default::default()
        });
        config.initialize().await.unwrap();
        let config = std::sync::Arc::new(config);
        let bus = std::sync::Arc::new(crate::core::confirmation_bus::MessageBus::new(
            PolicyEngine::new(PolicyEngineConfig {
                approval_mode: Some(ApprovalMode::BypassPermissions),
                ..Default::default()
            }),
            false,
        ));
        let registry = std::sync::Arc::new(crate::core::tools::tool_registry::ToolRegistry::new(
            config.clone(),
        ));
        registry.register_tool(std::sync::Arc::new(DelayRead));
        let client = crate::llm::client::StarClient::new(
            "k",
            Some("gpt-5-local".into()),
            Some("http://127.0.0.1:1/v1".into()),
            Some(true),
            Some("local".into()),
        );
        let mut agent = Agent::new(client.clone(), config.clone());
        agent.tool_executor = std::sync::Arc::new(crate::agent::tool_executor::ToolExecutor::new(
            client,
            registry,
            Some(bus),
            config,
        ));
        let make_call = |id: &str, ms: u64| StarToolCall {
            id: id.into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "DelayRead".into(),
                arguments: serde_json::json!({"delay_ms": ms, "tag": id}).to_string(),
            },
        };
        let calls = [make_call("slow", 250), make_call("fast", 20)];
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        agent.event_tx = Some(tx);
        let mut messages = Vec::new();
        let mut verification = tool_helpers::VerificationState::default();
        let mut loop_state = LoopState::new(10);
        agent
            .execute_tool_calls_in_loop(
                "go",
                &mut messages,
                &calls,
                1,
                false,
                &mut verification,
                &mut 0,
                &mut Default::default(),
                &mut loop_state,
            )
            .await;
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AgentEvent::ToolStarted { tool_call } => {
                    events.push(format!("start:{}", tool_call.id))
                }
                AgentEvent::ToolFinished { tool_call, .. } => {
                    events.push(format!("end:{}", tool_call.id))
                }
                _ => {}
            }
        }
        assert_eq!(
            events,
            ["start:slow", "start:fast", "end:fast", "end:slow"],
            "{events:?}"
        );
        let tool_msgs = messages
            .iter()
            .filter(|m| m.role == "tool")
            .map(|m| m.tool_call_id.as_deref().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            tool_msgs,
            ["slow", "fast"],
            "model tool results must keep model call order"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_stop_pairs_each_call_and_skips_remaining_batch_and_barriers() {
        use crate::core::hooks::store::{save_store, HookStore, ManagedHook};
        for (event, status, expected) in [
            ("PreToolUse", "passed", 0),
            ("PostToolUse", "passed", 1),
            ("PostToolUseFailure", "failed", 1),
        ] {
            for first in ["Edit", "Bash"] {
                let root = tempfile::tempdir().unwrap();
                let (mut agent, _, log) =
                    verification_fixture(root.path(), "http://127.0.0.1:1/v1".into(), status).await;
                let hook: ManagedHook = serde_json::from_value(serde_json::json!({
                    "name": "stop-batch", "event": event,
                    "command": r#"printf '%s\n' "$STAR_HOOK_TOOL_CALL_ID" >> calls.log; printf '%s' '{"continue":false,"stopReason":"enough"}'"#,
                    "timeout_secs": 5, "blocking": false, "enabled": true,
                    "created_at": 0, "updated_at": 0
                })).unwrap();
                save_store(root.path(), &HookStore { hooks: vec![hook] })
                    .await
                    .unwrap();
                let calls = [
                    tool_call(1, first),
                    tool_call(2, "Grep"),
                    tool_call(3, "Bash"),
                ];
                let mut messages = Vec::new();
                apply_fake_batch(
                    &mut agent,
                    &mut tool_helpers::VerificationState::default(),
                    &mut messages,
                    &calls,
                    true,
                    &mut LoopState::new(10),
                )
                .await;
                assert_eq!(log.lock().unwrap().len(), expected, "{event} {first}");
                assert_eq!(
                    std::fs::read_to_string(root.path().join("calls.log")).unwrap(),
                    format!("{}\n", calls[0].id)
                );
                let ids: Vec<_> = messages
                    .iter()
                    .filter(|m| m.role == "tool")
                    .map(|m| m.tool_call_id.as_deref().unwrap())
                    .collect();
                assert_eq!(ids, calls.each_ref().map(|call| call.id.as_str()));
                assert_eq!(
                    agent.consume_hook_results(&mut messages),
                    Err("enough".into())
                );
                assert_eq!(agent.consume_hook_results(&mut messages), Ok(false));
            }
        }
    }

    #[tokio::test]
    async fn scoped_rules_are_delivered_before_next_model_batch_and_survive_internal_barriers() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("B/.git")).unwrap();
        std::fs::write(root.path().join("B/STAR.md"), "LOOP_SCOPE_RULE").unwrap();
        let (mut agent, bus, log) =
            verification_fixture(root.path(), "http://127.0.0.1:1/v1".into(), "passed").await;
        let registry =
            std::sync::Arc::new(crate::core::tools::ToolRegistry::new(agent.config.clone()));
        for name in ["Read", "Write", "Bash"] {
            registry.register_tool(std::sync::Arc::new(VerificationFakeTool {
                name,
                status: "passed",
                calls: log.clone(),
            }));
        }
        agent.tool_executor = std::sync::Arc::new(crate::agent::tool_executor::ToolExecutor::new(
            agent.client.clone(),
            registry,
            Some(bus),
            agent.config.clone(),
        ));
        agent.tool_executor.configure_scoped_instructions(true);
        let mut calls = vec![
            tool_call(1, "Read"),
            tool_call(2, "Bash"),
            tool_call(3, "Write"),
            tool_call(4, "Write"),
        ];
        calls[0].function.arguments = serde_json::json!({"file_path":"B/file"}).to_string();
        calls[1].function.arguments =
            serde_json::json!({"command":"ignored","dir_path":"B"}).to_string();
        for call in &mut calls[2..] {
            call.function.arguments =
                serde_json::json!({"file_path":"B/file","content":"new"}).to_string();
        }
        let mut messages = vec![StarMessage::user("Perform the scoped change.")];
        let mut verification = tool_helpers::VerificationState::default();
        let mut loop_state = LoopState::new(20);
        apply_fake_batch(
            &mut agent,
            &mut verification,
            &mut messages,
            &calls,
            true,
            &mut loop_state,
        )
        .await;
        assert!(
            log.lock().unwrap().is_empty(),
            "same model batch must execute nothing, even after an internal barrier"
        );
        let delivered = messages
            .iter()
            .filter(|m| m.role == "tool")
            .collect::<Vec<_>>();
        assert_eq!(delivered.len(), 4);
        for message in delivered {
            assert!(
                message
                    .content
                    .as_deref()
                    .unwrap()
                    .contains("LOOP_SCOPE_RULE"),
                "llm_content must be delivered, not the display summary"
            );
        }
        apply_fake_batch(
            &mut agent,
            &mut verification,
            &mut messages,
            &calls,
            true,
            &mut loop_state,
        )
        .await;
        assert_eq!(
            log.lock().unwrap().len(),
            4,
            "next model batch acknowledges actually delivered rules"
        );
        // 模拟压缩丢失完整工具正文，内存中的确认不能继续生效。
        messages.retain(|m| m.role != "tool");
        apply_fake_batch(
            &mut agent,
            &mut verification,
            &mut messages,
            &calls[..1],
            true,
            &mut loop_state,
        )
        .await;
        assert_eq!(log.lock().unwrap().len(), 4);
        assert!(messages.iter().any(|m| m.role == "tool"
            && m.content
                .as_deref()
                .is_some_and(|c| c.contains("LOOP_SCOPE_RULE"))));
    }

    #[tokio::test]
    async fn explorer_read_only_turns_receive_evidence_nudge_not_editing_orders() {
        i18n::reset_for_tests();
        let root = tempfile::tempdir().unwrap();
        let (mut agent, _, calls) =
            verification_fixture(root.path(), "http://127.0.0.1:1/v1".into(), "passed").await;
        let mut config = (*agent.config).clone();
        config.subagent_type = Some(crate::core::agents::SubagentType::Explorer);
        agent.config = std::sync::Arc::new(config);
        let limit = resolved_read_only_turn_limit();
        let mut messages = vec![StarMessage::user("Locate the registration only.")];
        let mut consecutive = 0;
        let mut reads = std::collections::HashMap::new();
        let mut loop_state = LoopState::new(limit + 1);
        let mut verification = tool_helpers::VerificationState::default();
        for round in 0..limit {
            let mut call = tool_call(round, "Grep");
            call.function.arguments = serde_json::json!({"file_path":"src/lib.rs"}).to_string();
            messages.push(StarMessage::assistant_with_tool_calls(vec![call.clone()]));
            agent
                .execute_tool_calls_in_loop(
                    "Locate the registration only.",
                    &mut messages,
                    &[call],
                    round as i32 + 1,
                    true,
                    &mut verification,
                    &mut consecutive,
                    &mut reads,
                    &mut loop_state,
                )
                .await;
        }
        assert_eq!(calls.lock().unwrap().len(), limit);
        assert_eq!(consecutive, 0);
        let expected =
            read_only_turn_nudge(Some(&crate::core::agents::SubagentType::Explorer), limit);
        assert!(messages
            .iter()
            .any(|m| m.content.as_deref() == Some(expected.as_str())));
        assert!(!expected.contains("Edit/Write"));
        assert!(expected.contains("caller's scope"));
        assert!(expected.contains("tool errors"));
        assert!(!expected.contains("five candidate files"));
        assert!(!messages.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.starts_with("[REPEATED_READ]"))));
        crate::agent::message_processing::normalize_messages_for_llm(&mut messages, false);
        assert!(messages
            .iter()
            .any(|m| m.content.as_deref() == Some(expected.as_str())));
        assert_eq!(
            read_only_turn_nudge(None, limit),
            i18n::t1("agent.exploration.limit").replace("{count}", &limit.to_string())
        );
    }

    #[tokio::test]
    async fn verification_reminder_does_not_repeat_a_bash_command_in_the_edit_batch() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("Cargo.toml"), "[package]\n").unwrap();
        let (mut agent, _, calls) =
            verification_fixture(root.path(), "http://127.0.0.1:1/v1".into(), "passed").await;
        let mut edit = tool_call(20, "Edit");
        edit.function.arguments =
            serde_json::json!({"file_path":root.path().join("lib.rs")}).to_string();
        let mut bash = tool_call(21, "Bash");
        bash.function.arguments = serde_json::json!({"command":"cargo check --lib"}).to_string();
        let mut state = tool_helpers::VerificationState::default();
        let mut messages = vec![StarMessage::user("Return the requested change.")];
        let mut loop_state = LoopState::new(5);
        apply_fake_batch(
            &mut agent,
            &mut state,
            &mut messages,
            &[edit, bash],
            false,
            &mut loop_state,
        )
        .await;
        assert!(state.is_pending());
        let budget_before = loop_state.budget.calls_total;
        for _ in 0..2 {
            agent.remind_pending_verification(&mut messages, &mut state, false);
        }
        assert!(!state.is_pending());
        assert_eq!(loop_state.budget.calls_total, budget_before);
        assert_eq!(*calls.lock().unwrap(), ["Edit", "Bash"]);
        let reminders: Vec<_> = messages
            .iter()
            .filter_map(|message| message.content.as_deref())
            .filter(|text| text.starts_with("[VERIFICATION_REMINDER]"))
            .collect();
        assert_eq!(reminders.len(), 1);
        assert!(reminders[0].contains("do not rerun them just because of this reminder"));
    }

    #[tokio::test]
    async fn verification_reminders_respect_skip_cancel_and_new_edits_in_any_language() {
        for scenario in ["rust", "go", "svg", "skip", "cancel", "skip_after_edit"] {
            let root = tempfile::tempdir().unwrap();
            let (mut agent, _, calls) =
                verification_fixture(root.path(), "http://127.0.0.1:1/v1".into(), "passed").await;
            let mut edit = tool_call(30, "Edit");
            let filename = match scenario {
                "go" => "main.go",
                "svg" => "logo.svg",
                _ => "lib.rs",
            };
            edit.function.arguments =
                serde_json::json!({"file_path":root.path().join(filename)}).to_string();
            let mut state = tool_helpers::VerificationState::default();
            let mut messages = vec![StarMessage::user("Return the requested change.")];
            let mut loop_state = LoopState::new(8);
            apply_fake_batch(
                &mut agent,
                &mut state,
                &mut messages,
                &[edit.clone()],
                scenario == "skip",
                &mut loop_state,
            )
            .await;
            if scenario == "cancel" {
                let token = tokio_util::sync::CancellationToken::new();
                token.cancel();
                agent.abort_token = Some(token);
            }
            let suppressed = matches!(scenario, "skip" | "cancel" | "skip_after_edit");
            let budget_before = loop_state.budget.calls_total;
            for _ in 0..2 {
                agent.remind_pending_verification(
                    &mut messages,
                    &mut state,
                    matches!(scenario, "skip" | "skip_after_edit"),
                );
            }
            let count_reminders = |messages: &[StarMessage]| {
                messages
                    .iter()
                    .filter(|message| {
                        message
                            .content
                            .as_deref()
                            .is_some_and(|text| text.starts_with("[VERIFICATION_REMINDER]"))
                    })
                    .count()
            };
            assert_eq!(
                count_reminders(&messages),
                usize::from(!suppressed),
                "{scenario}"
            );
            assert_eq!(loop_state.budget.calls_total, budget_before);
            assert_eq!(*calls.lock().unwrap(), ["Edit"]);
            assert!(!state.is_pending(), "{scenario}");
            // 恢复不会补发过期提醒，但新的成功编辑会产生新一代提醒。
            agent.abort_token = None;
            agent.remind_pending_verification(&mut messages, &mut state, false);
            assert_eq!(count_reminders(&messages), usize::from(!suppressed));
            apply_fake_batch(
                &mut agent,
                &mut state,
                &mut messages,
                &[edit],
                false,
                &mut loop_state,
            )
            .await;
            assert!(state.is_pending());
            agent.remind_pending_verification(&mut messages, &mut state, false);
            assert_eq!(count_reminders(&messages), usize::from(!suppressed) + 1);
            assert_eq!(*calls.lock().unwrap(), ["Edit", "Edit"]);
        }
    }

    #[tokio::test]
    async fn explicit_bash_verification_keeps_permission_gates_and_is_not_retried_by_reminders() {
        use crate::core::confirmation_bus::types::{Message, ToolConfirmationResponse};
        use crate::core::policy::{
            types::{PolicyDecision, PolicyEngineConfig, PolicyRule},
            PolicyEngine,
        };
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("Cargo.toml"), "[package]\n").unwrap();
        let (mut agent, _, calls) =
            verification_fixture(root.path(), "http://127.0.0.1:1/v1".into(), "passed").await;
        let config = agent.config.clone();
        let registry = std::sync::Arc::new(crate::core::tools::tool_registry::ToolRegistry::new(
            config.clone(),
        ));
        registry.register_tool(std::sync::Arc::new(VerificationFakeTool {
            name: "Bash",
            status: "passed",
            calls: calls.clone(),
        }));
        let bus = std::sync::Arc::new(crate::core::confirmation_bus::MessageBus::new(
            PolicyEngine::new(PolicyEngineConfig {
                rules: Some(vec![PolicyRule {
                    tool_name: Some("Bash".into()),
                    args_pattern: None,
                    decision: PolicyDecision::AskUser,
                    priority: Some(100),
                    modes: None,
                    allow_redirection: None,
                }]),
                ..Default::default()
            }),
            false,
        ));
        agent.tool_executor = std::sync::Arc::new(crate::agent::tool_executor::ToolExecutor::new(
            agent.client.clone(),
            registry,
            Some(bus.clone()),
            config,
        ));
        let mut receiver = bus.subscribe();
        let responder = tokio::spawn(async move {
            while let Ok(message) = receiver.recv().await {
                if let Message::ToolConfirmationRequest(request) = message {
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
            panic!("expected a real executor permission request");
        });
        let mut edit = tool_call(40, "Edit");
        edit.function.arguments = serde_json::json!({"file_path":"lib.rs"}).to_string();
        let mut state = tool_helpers::VerificationState::default();
        state.observe_batch(
            &[edit],
            &[ToolResult {
                success: true,
                output: Some("edited".into()),
                error: None,
                data: None,
                llm_content: None,
            }],
            false,
        );
        let mut messages = Vec::new();
        for _ in 0..2 {
            agent.remind_pending_verification(&mut messages, &mut state, false);
        }
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "system");
        let mut bash = tool_call(41, "Bash");
        bash.function.arguments = serde_json::json!({"command":"cargo check --lib"}).to_string();
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let result = agent.execute_single_tool(&bash).await;
            responder.await.unwrap();
            result
        })
        .await
        .expect("explicit Bash must resolve its real permission request");
        assert!(!result.success);
        state.observe_batch(&[bash], &[result], false);
        agent.remind_pending_verification(&mut messages, &mut state, false);
        assert!(calls.lock().unwrap().is_empty());
        assert!(!state.is_pending());
        assert_eq!(
            messages.len(),
            1,
            "a denied command must not trigger another reminder"
        );
    }

    #[tokio::test]
    async fn verification_reminder_precedes_the_next_request_without_running_a_checker() {
        assert_local_stream_reasoning(false).await;
    }

    #[tokio::test]
    async fn direct_stream_reasoning_is_not_replayed_on_the_event_channel() {
        assert_local_stream_reasoning(true).await;
    }

    // 同时覆盖工具前推理、无工具最终推理和净化器尾部；相同增量必须原样保留。
    async fn assert_local_stream_reasoning(direct_stream: bool) {
        use crate::agent::messaging::AgentEvent;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("Cargo.toml"), "[package]\n").unwrap();
        let file = root.path().join("lib.rs");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for index in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(end) = bytes.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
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
                let delta = if index == 0 {
                    serde_json::json!({"tool_calls":[{"index":0,"id":"edit-http","type":"function","function":{"name":"Edit","arguments":serde_json::json!({"file_path":file}).to_string()}}]})
                } else {
                    serde_json::json!({"content":"The requested change is complete. Verification was not run."})
                };
                let frame = serde_json::json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":delta}]});
                let mut body = String::new();
                for reasoning in ["trace\n", "trace\n", "<"] {
                    let frame = serde_json::json!({
                        "object": "chat.completion.chunk",
                        "choices": [{"index": 0, "delta": {"reasoning_content": reasoning}}],
                    });
                    body.push_str(&format!("data: {frame}\n\n"));
                }
                body.push_str(&format!("data: {frame}\n\ndata: {{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"));
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            requests
        });
        let server_abort = server.abort_handle();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            let (mut agent, _, calls) = verification_fixture(root.path(), endpoint, "passed").await;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            agent.event_tx = Some(tx);
            let (direct_tx, mut direct_rx) = tokio::sync::mpsc::unbounded_channel();
            if direct_stream {
                agent.stream_tx = Some(direct_tx);
            }
            let tools = agent.tool_executor.get_tool_definitions();
            let names = tools
                .iter()
                .map(|tool| tool.function.name.clone())
                .collect::<HashSet<_>>();
            let selection = crate::agent::tool_routing::ToolSelection {
                tools: tools.clone(),
                selected_names: names.clone(),
                rationale: "local verification regression".into(),
                total_tools: tools.len(),
            };
            let mut messages = vec![StarMessage::user("Return the requested change.")];
            let result = agent
                .run_agentic_loop(
                    "Return the requested change.",
                    "Return the requested change.",
                    &mut messages,
                    &tools,
                    "local",
                    0,
                    &selection,
                )
                .await;
            assert!(result.is_ok(), "{result:?}");
            let requests = server.await.unwrap();
            assert_eq!(requests.len(), 2);
            assert!(requests[1]["messages"]
                .to_string()
                .contains("[VERIFICATION_REMINDER]"));
            assert!(!requests[1]["messages"].to_string().contains("local-Bash"));
            assert_eq!(*calls.lock().unwrap(), ["Edit"]);
            assert_eq!(
                messages
                    .iter()
                    .filter(|message| message.role == "assistant"
                        && message.tool_calls.is_none()
                        && message
                            .content
                            .as_deref()
                            .is_some_and(|text| text.contains("The requested change is complete.")))
                    .count(),
                1
            );
            let expected_reasoning = "trace\ntrace\n<trace\ntrace\n<";
            let mut order = Vec::new();
            let mut event_reasoning = String::new();
            while let Ok(event) = rx.try_recv() {
                match event {
                    AgentEvent::ReasoningDelta(text) => event_reasoning.push_str(&text),
                    AgentEvent::ToolFinished { tool_call, .. } => {
                        order.push(tool_call.function.name)
                    }
                    AgentEvent::TextDelta(text) | AgentEvent::Message(text) => {
                        assert!(
                            !text.contains("trace"),
                            "reasoning must not enter body events"
                        );
                        if text.contains("The requested change is complete.") {
                            order.push("final".into());
                        }
                    }
                    _ => {}
                }
            }
            let mut direct_reasoning = String::new();
            while let Ok(chunk) = direct_rx.try_recv() {
                match chunk.chunk_type {
                    crate::types::StreamingChunkType::ReasoningDelta => {
                        direct_reasoning.push_str(chunk.content.as_deref().unwrap());
                    }
                    crate::types::StreamingChunkType::TextDelta => {
                        let text = chunk.content.as_deref().unwrap();
                        assert!(!text.contains("trace"));
                        if text.contains("The requested change is complete.") {
                            order.push("final".into());
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(order, ["Edit", "final"]);
            assert_eq!(
                event_reasoning,
                if direct_stream {
                    ""
                } else {
                    expected_reasoning
                }
            );
            assert_eq!(
                direct_reasoning,
                if direct_stream {
                    expected_reasoning
                } else {
                    ""
                }
            );
            let saved_reasoning = messages
                .iter()
                .filter(|message| message.role == "assistant")
                .filter_map(|message| message.reasoning_content.as_deref())
                .collect::<String>();
            assert_eq!(saved_reasoning, expected_reasoning);
        })
        .await;
        server_abort.abort();
        outcome.expect("local edit/verification/final regression must finish");
    }

    struct AllowSkillCommands;

    #[async_trait::async_trait]
    impl crate::core::tools::tools::CommandApproval for AllowSkillCommands {
        async fn approve_command(
            &self,
            command: &str,
            cwd: &std::path::Path,
            _signal: Option<&tokio_util::sync::CancellationToken>,
        ) -> Result<crate::core::tools::tools::ApprovedCommand, String> {
            Ok(crate::core::tools::tools::ApprovedCommand::new(
                command.to_owned(),
                cwd.to_owned(),
            ))
        }
    }

    fn tool_call(id: usize, name: &str) -> StarToolCall {
        StarToolCall {
            id: format!("call_{id}"),
            call_type: "function".to_string(),
            function: StarToolCallFunction {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
        }
    }

    #[tokio::test]
    async fn loaded_skill_effort_updates_only_the_calling_agent() {
        use crate::core::tools::tools::BaseDeclarativeTool;
        use crate::types::ThinkingEffort;

        let directory = tempfile::tempdir().expect("temporary project");
        let skill_dir = directory.path().join(".star/skills/local-effort");
        std::fs::create_dir_all(&skill_dir).expect("skill directory");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: local-effort\ndescription: test\neffort: high\n---\nRead the source.\n",
        )
        .expect("skill fixture");
        let mut config = crate::core::config::Config::new(crate::core::config::ConfigParameters {
            target_dir: directory.path().to_path_buf(),
            core_tools: Some(Vec::new()),
            mcp_enabled: Some(false),
            enable_agents: Some(false),
            ..Default::default()
        });
        config.initialize().await.expect("local test runtime");
        let config = std::sync::Arc::new(config);
        let client = crate::llm::client::StarClient::new(
            "test-key",
            Some("test-model".into()),
            Some("http://127.0.0.1:1/v1".into()),
            Some(true),
            None,
        );
        let tool = crate::agent::tools::skill::SkillTool::new(client.clone(), config.clone());
        let mut invocation = tool
            .create_invocation(serde_json::json!({"skill": "local-effort"}))
            .expect("skill invocation");
        invocation.set_agent_parent_config(config.as_ref());
        invocation
            .preflight(&AllowSkillCommands, None)
            .await
            .expect("skill preflight");
        let global_before = crate::llm::thinking::current_effort();
        let core_result = invocation.execute(None, None).await.expect("skill loads");
        assert!(core_result.error.is_none(), "{:?}", core_result.error);
        let mut result = ToolResult {
            success: true,
            output: Some(core_result.output),
            error: None,
            data: core_result.data,
            llm_content: core_result.llm_content,
        };
        let mut caller = Agent::new(client.clone(), config.clone());
        let sibling = Agent::new(client, config);
        let policy = caller.context_policy.clone();
        caller.apply_runtime_snapshot(policy.clone(), ThinkingEffort::Low);
        let sibling_before = sibling.thinking_effort.clone();
        let call = tool_call(0, "Skill");
        result.success = false;
        caller.adopt_skill_effort(&call, &result);
        assert_eq!(caller.thinking_effort, ThinkingEffort::Low);
        result.success = true;
        caller.adopt_skill_effort(&tool_call(1, "Read"), &result);
        assert_eq!(caller.thinking_effort, ThinkingEffort::Low);
        caller.adopt_skill_effort(&call, &result);
        assert_eq!(caller.thinking_effort, ThinkingEffort::High);
        assert_eq!(sibling.thinking_effort, sibling_before);
        assert_eq!(crate::llm::thinking::current_effort(), global_before);
        caller.apply_runtime_snapshot(policy, ThinkingEffort::Low);
        assert_eq!(caller.thinking_effort, ThinkingEffort::Low);
    }

    /// 模型实际调用内联 Skill 后，下一次 provider 请求必须消费局部 effort。
    #[tokio::test]
    async fn inline_skill_changes_the_next_http_request_and_keeps_global_effort_unchanged() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".star/skills/http-effort");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("SKILL.md"), "---\nname: http-effort\ndescription: local fixture\neffort: high\n---\nReturn the local result.\n").unwrap();
        let _effort_guard =
            crate::llm::thinking::TestEffortGuard::new(&crate::types::ThinkingEffort::Max);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for index in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buf = [0; 4096];
                loop {
                    let count = socket.read(&mut buf).await.unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buf[..count]);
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
                let frame = if index == 0 {
                    serde_json::json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"skill-http","type":"function","function":{"name":"Skill","arguments":"{\"skill\":\"http-effort\"}"}}]}}]})
                } else {
                    serde_json::json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"The local skill completed and returned the expected result."}}]})
                };
                let body = format!("data: {frame}\n\ndata: {{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n");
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
                .set_approval_mode(crate::core::policy::types::ApprovalMode::BypassPermissions)
                .await;
            let mut agent = Agent::new(client, config);
            let policy = agent.context_policy.clone();
            agent.apply_runtime_snapshot(policy.clone(), crate::types::ThinkingEffort::Low);
            let tools = agent.tool_executor.get_tool_definitions();
            let names = tools
                .iter()
                .map(|tool| tool.function.name.clone())
                .collect::<std::collections::HashSet<_>>();
            let selection = crate::agent::tool_routing::ToolSelection {
                tools: tools.clone(),
                selected_names: names.clone(),
                rationale: "local regression".into(),
                total_tools: tools.len(),
            };
            let mut messages = vec![StarMessage::user(
                "Use the http-effort skill and return its result.",
            )];
            let result = agent
                .run_agentic_loop(
                    "Use the http-effort skill and return its result.",
                    "Use the http-effort skill and return its result.",
                    &mut messages,
                    &tools,
                    "local",
                    0,
                    &selection,
                )
                .await;
            assert!(result.is_ok(), "{result:?}");
            let requests = server.await.unwrap();
            assert_eq!(requests[0]["reasoning_effort"], "low");
            assert_eq!(requests[1]["reasoning_effort"], "high");
            assert!(requests[1]["messages"]
                .to_string()
                .contains("Return the local result."));
            assert_eq!(agent.thinking_effort, crate::types::ThinkingEffort::High);
            assert_eq!(
                crate::llm::thinking::current_effort(),
                crate::types::ThinkingEffort::Max
            );
            agent.apply_runtime_snapshot(policy, crate::types::ThinkingEffort::Low);
            assert_eq!(agent.thinking_effort, crate::types::ThinkingEffort::Low);
        })
        .await
        .expect("inline Skill HTTP regression must finish");
    }

    #[test]
    fn text_only_reply_right_after_tool_results_is_a_final_report() {
        // 工具刚跑完 → 模型给了纯文本回应。这是收尾报告，不该被 nudge。
        let messages = vec![
            StarMessage::new("user", Some("修一下登录 bug".to_string())),
            StarMessage::assistant_with_tool_calls(vec![tool_call(0, "Read")]),
            StarMessage::tool("call_0", "file contents"),
            StarMessage::assistant("已修复登录校验。".to_string()),
        ];
        assert!(follows_tool_results(&messages));
    }

    #[test]
    fn text_only_reply_without_a_preceding_tool_is_not_a_final_report() {
        // 用户问完，模型直接给纯文本（前面没有工具结果）→ 该 nudge。
        let messages = vec![
            StarMessage::new("user", Some("修一下登录 bug".to_string())),
            StarMessage::assistant("我需要先看看代码。".to_string()),
        ];
        assert!(!follows_tool_results(&messages));
    }

    #[test]
    fn an_older_tool_call_does_not_count_as_following_tool_results() {
        // 关键回归：上一轮用过工具，但**本轮**的文本回应前面是 user 消息
        // —— 那不是收尾报告。早先的判据会撞上带 tool_calls 的 assistant
        // 消息而恒假；现在必须正确地区分「本轮」和「更早」。
        let messages = vec![
            StarMessage::new("user", Some("修一下登录 bug".to_string())),
            StarMessage::assistant_with_tool_calls(vec![tool_call(0, "Read")]),
            StarMessage::tool("call_0", "file contents"),
            StarMessage::assistant("继续看看。".to_string()),
            StarMessage::new(
                "user",
                Some("<task-notification>done</task-notification>".to_string()),
            ),
            StarMessage::assistant("好的，我继续处理。".to_string()),
        ];
        assert!(
            !follows_tool_results(&messages),
            "the tool result is not adjacent to the latest assistant message"
        );
    }

    #[test]
    fn completion_reminders_preserve_tool_result_adjacency() {
        for reminders in [
            vec!["[GOAL_CONVERGE] Report the completed scope."],
            vec!["[VERIFICATION_REMINDER] Report checks not run."],
            vec![
                "[GOAL_CONVERGE] Report the completed scope.",
                "[VERIFICATION_REMINDER] Report checks not run.",
            ],
        ] {
            let mut messages = vec![
                StarMessage::user("Make the requested change."),
                StarMessage::assistant_with_tool_calls(vec![tool_call(0, "Edit")]),
                StarMessage::tool("call_0", "file edited"),
            ];
            messages.extend(reminders.iter().map(|text| StarMessage::system(*text)));
            messages.push(StarMessage::assistant("Done; verification was not run."));
            assert!(follows_tool_results(&messages), "{reminders:?}");
        }
    }

    #[test]
    fn completion_reminders_do_not_hide_new_instructions_or_missing_tool_results() {
        for boundary in [
            StarMessage::user("Now fix another file."),
            StarMessage::system("[CONCLUSION_REQUEST] please summarize"),
            StarMessage::assistant("An earlier final response."),
        ] {
            let messages = vec![
                StarMessage::user("Make the requested change."),
                StarMessage::assistant_with_tool_calls(vec![tool_call(0, "Edit")]),
                StarMessage::tool("call_0", "file edited"),
                boundary,
                StarMessage::system("[VERIFICATION_REMINDER] Report checks not run."),
                StarMessage::assistant("Done; verification was not run."),
            ];
            assert!(!follows_tool_results(&messages));
        }
        let messages = vec![
            StarMessage::system("[VERIFICATION_REMINDER] Report checks not run."),
            StarMessage::assistant("No tools were called."),
        ];
        assert!(!follows_tool_results(&messages));
    }

    #[test]
    fn a_system_nudge_between_tool_and_text_breaks_the_adjacency() {
        // 中间插了 system 消息（nudge / 通知）→ 文本回应不是紧跟工具结果。
        let messages = vec![
            StarMessage::new("user", Some("修一下登录 bug".to_string())),
            StarMessage::assistant_with_tool_calls(vec![tool_call(0, "Read")]),
            StarMessage::tool("call_0", "file contents"),
            StarMessage::system("[CONCLUSION_REQUEST] please summarize"),
            StarMessage::assistant("好的，我继续处理。".to_string()),
        ];
        assert!(!follows_tool_results(&messages));
    }

    #[test]
    fn total_tool_budget_rejects_batches_atomically_and_survives_turn_reset() {
        let mut budget = ToolCallBudget::new(4, 0.0);
        budget.max_calls_total = 2;
        accept_tool_calls(&mut budget, &[tool_call(0, "Grep"), tool_call(1, "Read")])
            .expect("initial batch fits the session cap");
        budget.reset_turn();

        let rejected = accept_tool_calls(&mut budget, &[tool_call(2, "Glob")]);
        assert!(matches!(
            rejected,
            Err(ToolBudgetExhausted::TotalSession {
                accepted: 2,
                pending: 1,
                limit: 2,
            })
        ));
        assert_eq!(budget.calls_this_turn, 0);
        assert_eq!(budget.calls_total, 2);
    }

    #[test]
    fn tool_budget_enforces_independent_per_tool_limits_and_turn_reset() {
        let mut budget = ToolCallBudget::new(50, 50.0);
        let reads = (0..15).map(|id| tool_call(id, "Read")).collect::<Vec<_>>();
        accept_tool_calls(&mut budget, &reads).expect("fifteenth Read is permitted");
        assert_eq!(budget.calls_this_turn, 15);
        assert_eq!(budget.tool_calls.get("Read"), Some(&15));

        let rejected = accept_tool_calls(&mut budget, &[tool_call(15, "Read")]);
        assert!(matches!(
            rejected,
            Err(ToolBudgetExhausted::PerTool {
                ref tool_name,
                accepted: 15,
                pending: 1,
                limit: 15,
            }) if tool_name == "Read"
        ));
        assert_eq!(budget.calls_this_turn, 15, "rejected batches stay atomic");
        assert_eq!(budget.tool_calls.get("Read"), Some(&15));

        accept_tool_calls(&mut budget, &[tool_call(16, "Grep")])
            .expect("different tools retain independent ceilings");
        assert_eq!(budget.tool_calls.get("Grep"), Some(&1));

        budget.reset_turn();
        assert_eq!(budget.calls_this_turn, 0);
        assert!(budget.tool_calls.is_empty());
        accept_tool_calls(&mut budget, &[tool_call(17, "Read")])
            .expect("the existing turn reset restores the tool quota");
    }

    #[test]
    fn tool_segments_preserve_order_around_long_running_barriers() {
        let calls = [
            tool_call(0, "Read"),
            tool_call(1, "Grep"),
            tool_call(2, "CodebaseSearch"),
            tool_call(3, "Read"),
            tool_call(4, "ProjectMap"),
            tool_call(5, "Glob"),
        ];
        assert_eq!(
            tool_execution_segments(&calls),
            vec![
                ToolExecutionSegment::Batch(vec![0, 1]),
                ToolExecutionSegment::Barrier(2),
                ToolExecutionSegment::Batch(vec![3]),
                ToolExecutionSegment::Barrier(4),
                ToolExecutionSegment::Batch(vec![5]),
            ]
        );
    }

    #[test]
    fn skill_settings_are_consumed_before_a_following_agent_launch() {
        let calls = [tool_call(0, "Skill"), tool_call(1, "Agent")];
        assert_eq!(
            tool_execution_segments(&calls),
            vec![
                ToolExecutionSegment::Barrier(0),
                ToolExecutionSegment::Batch(vec![1]),
            ]
        );
    }

    #[test]
    fn tool_segments_batch_calls_without_or_beside_long_running_tools() {
        let regular = [tool_call(0, "Read"), tool_call(1, "Grep")];
        assert_eq!(
            tool_execution_segments(&regular),
            vec![ToolExecutionSegment::Batch(vec![0, 1])]
        );

        let edges = [
            tool_call(0, "CodebaseSearch"),
            tool_call(1, "Read"),
            tool_call(2, "ProjectMap"),
        ];
        assert_eq!(
            tool_execution_segments(&edges),
            vec![
                ToolExecutionSegment::Barrier(0),
                ToolExecutionSegment::Batch(vec![1]),
                ToolExecutionSegment::Barrier(2),
            ]
        );
    }

    #[test]
    fn tool_segments_isolate_streaming_tools_so_progress_reaches_the_ui() {
        // Bash / WebSearch 必须走 Barrier：Batch 路径不装 update_output 回调，
        // 命令运行期间 UI 收不到任何输出。Bash 夹在只读工具中间时，两侧的
        // 只读调用仍应各自成批，保留并发。
        let calls = [
            tool_call(0, "Read"),
            tool_call(1, "Grep"),
            tool_call(2, "Bash"),
            tool_call(3, "Read"),
            tool_call(4, "WebSearch"),
        ];
        assert_eq!(
            tool_execution_segments(&calls),
            vec![
                ToolExecutionSegment::Batch(vec![0, 1]),
                ToolExecutionSegment::Barrier(2),
                ToolExecutionSegment::Batch(vec![3]),
                ToolExecutionSegment::Barrier(4),
            ]
        );

        // 模型偶尔大小写写错，入口归一失败时也不能漏掉：Bash 卡在 Batch 里
        // 就是「命令在跑但界面一动不动」。
        assert!(is_barrier_tool("bash"));
        assert!(is_barrier_tool("BASH"));
        assert!(!is_barrier_tool("Read"));
    }

    #[test]
    fn plan_mode_transitions_do_not_race_with_adjacent_tool_calls() {
        let calls = [
            tool_call(0, "Read"),
            tool_call(1, "ExitPlanMode"),
            tool_call(2, "Write"),
        ];
        assert_eq!(
            tool_execution_segments(&calls),
            vec![
                ToolExecutionSegment::Batch(vec![0]),
                ToolExecutionSegment::Barrier(1),
                ToolExecutionSegment::Batch(vec![2]),
            ]
        );
        assert!(is_barrier_tool("EnterPlanMode"));
    }
}

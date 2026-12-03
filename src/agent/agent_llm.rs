use crate::agent::agent_core::Agent;
use crate::agent::loop_engineering::{
    AgentError, LoopState, RecoveryAction, RecoveryContext, RecoveryManager,
};
use crate::agent::messaging::AgentEvent;
use crate::agent::tool_routing::ToolSelection;
use crate::agent::{hooks, tool_helpers};
use crate::llm::retry;
use crate::types::{StarMessage, StarToolCall, StarUsage};
use std::time::Instant;

fn parse_usage(usage: &serde_json::Map<String, serde_json::Value>) -> Option<StarUsage> {
    let prompt_tokens = usage
        .get("prompt_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let completion_tokens = usage
        .get("completion_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let reported = usage
        .get("total_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let total_tokens = if reported > 0 {
        reported
    } else {
        prompt_tokens + completion_tokens
    };

    let cache_read_tokens = usage
        .get("cache_read_tokens")
        .or_else(|| usage.get("prompt_cache_hit_tokens"))
        .or_else(|| usage.get("cache_read_input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let cache_creation_tokens = usage
        .get("cache_creation_tokens")
        .or_else(|| usage.get("prompt_cache_miss_tokens"))
        .or_else(|| usage.get("cache_creation_input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let cache_telemetry_reported = usage
        .get("cache_telemetry_reported")
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| {
            [
                "cache_read_tokens",
                "cache_creation_tokens",
                "prompt_cache_hit_tokens",
                "prompt_cache_miss_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
            ]
            .iter()
            .any(|key| usage.contains_key(*key))
        });

    (total_tokens > 0 || prompt_tokens > 0 || completion_tokens > 0 || cache_telemetry_reported)
        .then_some(StarUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            cache_telemetry_reported,
        })
}

/// usage、角色和空心跳都不代表模型已开始产生输出。
fn chunk_has_model_output(chunk: &serde_json::Value) -> bool {
    let Some(delta) = chunk
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("delta"))
    else {
        return false;
    };
    let has_text = |value: Option<&serde_json::Value>| {
        value
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
    };
    has_text(delta.get("content"))
        || has_text(delta.get("reasoning_content"))
        || delta
            .get("tool_calls")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|calls| {
                calls.iter().any(|call| {
                    has_text(call.get("id"))
                        || call.get("function").is_some_and(|function| {
                            has_text(function.get("name")) || has_text(function.get("arguments"))
                        })
                })
            })
}

/// LLM 调用的结果
pub(crate) enum LlmResult {
    Success {
        content: String,
        reasoning: String,
        tool_calls: Vec<StarToolCall>,
        usage: Option<crate::types::StarUsage>,
        /// Whether content was already streamed to the UI via TextDelta (Branch B).
        content_streamed: bool,
        /// Whether reasoning was already streamed to the UI via ReasoningDelta (Branch B).
        reasoning_streamed: bool,
        /// True when the model hit its output token limit (finish_reason="length").
        /// Truncated tool calls have already been removed.
        was_truncated: bool,
    },
    Error(AgentEvent),
    Retry,
}

impl Agent {
    // 调用 LLM 并处理流式响应
    pub(crate) async fn call_llm(
        &mut self,
        user_input: &str,
        messages: &mut Vec<StarMessage>,
        request_messages: &mut Vec<StarMessage>,
        turn_tool_selection: &ToolSelection,
        current_turn: i32,
        recovery_manager: &mut RecoveryManager,
        loop_state: &mut LoopState,
    ) -> LlmResult {
        let prepare_started_at = Instant::now();
        self.emit_event(AgentEvent::Trace {
            event: "model_request_preparing".to_string(),
            payload: serde_json::json!({"turn": current_turn}),
        });
        let verbose_debug_logging = crate::utils::logging::is_verbose_debug_logging_enabled();

        // Token 用量预估日志
        let estimated_tokens: usize = request_messages
            .iter()
            .map(|m| {
                let content_len = m.content.as_ref().map(|c| c.len()).unwrap_or(0);
                let reasoning_len = m.reasoning_content.as_ref().map(|r| r.len()).unwrap_or(0);
                let tool_call_len = m.tool_calls.as_ref().map(|tc| tc.len() * 80).unwrap_or(0);
                (content_len + reasoning_len) / 4 + tool_call_len
            })
            .sum();
        let tool_schema_json_len: usize = turn_tool_selection
            .tools
            .iter()
            .map(|t| {
                *self
                    .tool_schema_len_cache
                    .entry(t.function.name.clone())
                    .or_insert_with(|| serde_json::to_string(t).map(|s| s.len()).unwrap_or(0))
            })
            .sum();
        let tool_schema_tokens = tool_schema_json_len / 4;

        crate::utils::logging::append_debug_log_line(&format!(
            "[TOKEN] Turn {}: {} msgs, ~{} msg tokens + ~{} tool-schema tokens ({} tools, {} bytes JSON), ~{} total est.",
            current_turn,
            request_messages.len(),
            estimated_tokens,
            tool_schema_tokens,
            turn_tool_selection.tools.len(),
            tool_schema_json_len,
            estimated_tokens + tool_schema_tokens,
        ));

        // 请求出线指纹：registry 本身按名字索引（重名会互相覆盖），短名单又由
        // 多个来源拼装（核心集 / 评分 / MCP 配额 / 已发现配额），按理不可能
        // 发出重名条目；但只要抓包看到某个工具在请求里出现两次，就需要能
        // 首先排除"本进程真的发重了"这一条 —— 这行就是为那一刻准备的对照。
        {
            let mut seen: std::collections::HashSet<&str> =
                std::collections::HashSet::with_capacity(turn_tool_selection.tools.len());
            let dedup_names: Vec<&str> = turn_tool_selection
                .tools
                .iter()
                .filter(|t| !seen.insert(t.function.name.as_str()))
                .map(|t| t.function.name.as_str())
                .collect();
            crate::utils::logging::append_debug_log_line(&format!(
                "[LLM] Turn {} request tools: {} entries, {} unique{}",
                current_turn,
                turn_tool_selection.tools.len(),
                seen.len(),
                if dedup_names.is_empty() {
                    String::new()
                } else {
                    format!(" — DUPLICATE: {}", dedup_names.join(", "))
                }
            ));
        }

        // 预发送 Token 检查
        let context_window = self.context_compressor.context_window() as usize;
        let safety_threshold = (context_window as f64 * 0.80) as usize;
        if estimated_tokens + tool_schema_tokens > safety_threshold {
            crate::utils::logging::append_debug_log_line(&format!(
                "[WARN] Estimated tokens {} > {} (80% of {}), auto-compressing before send",
                estimated_tokens + tool_schema_tokens,
                safety_threshold,
                context_window,
            ));

            let before_tokens = estimated_tokens;
            let compact_result = self.compact_manager.compact(request_messages);

            if compact_result.was_compacted {
                *request_messages = compact_result.messages;
                // 压缩完成 —— 外部 harness 靠这个事件知道上下文被裁过
                // （以及裁了多少），否则它看到的 token 曲线会毫无征兆地掉一截。
                crate::agent::hooks::run_post_compact_hook(
                    before_tokens,
                    crate::agent::compact::token_counter::count_tokens(request_messages),
                )
                .await;
            } else {
                // Clone messages before compression attempt so we can recover on failure
                let original_messages = request_messages.clone();
                match self
                    .context_compressor
                    .force_compress(request_messages.clone(), Some(&self.client), None)
                    .await
                {
                    Ok(compression_result) => {
                        *request_messages = compression_result.messages;
                    }
                    Err(e) => {
                        // Don't stop the agent for compression failures
                        // Restore original messages and continue
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[WARN] Pre-send compression failed: {} — using original messages",
                            e,
                        ));
                        *request_messages = original_messages;
                    }
                }
            }
        }

        // Make the actual LLM call — take ownership of request_messages
        // to avoid a full Vec clone (hundreds of KB on hot path)
        let msgs = std::mem::take(request_messages);

        // ── Token Budget Nudge ──
        // When the estimated token count exceeds 90% of the context window,
        // inject a system message telling the model to wrap up its work.
        // This prevents the agent from being abruptly cut off when the
        // context window is exhausted. Mirrors Claude Code's cost-tracker
        // nudge that fires at $5+ spend.
        let nudge_threshold = (context_window as f64 * 0.90) as usize;
        let total_est = estimated_tokens + tool_schema_tokens;
        let msgs = if total_est > nudge_threshold {
            let pct = ((total_est as f64 / context_window as f64) * 100.0) as u32;
            crate::utils::logging::append_debug_log_line(&format!(
                "[TOKEN_BUDGET] {pct}% of context window used (~{est}/{max} tokens) — injecting budget nudge",
                pct = pct,
                est = total_est,
                max = context_window,
            ));
            let mut nudged_msgs = msgs;
            let warning_template =
                crate::core::prompts::loader::load_prompt("token-budget-warning.md");
            nudged_msgs.push(StarMessage::system(
                crate::core::prompts::loader::render_template(
                    &warning_template,
                    &[
                        ("pct", &format!("{pct}")),
                        ("est", &format!("{total_est}")),
                        ("max", &format!("{context_window}")),
                    ],
                ),
            ));
            nudged_msgs
        } else {
            msgs
        };

        // 请求头尚未返回时同样响应取消，不能只在取得流后才监听中断。
        let request_abort = self.abort_token.clone();
        let request_options = crate::llm::LlmRequestOptions {
            thinking_effort: Some(self.thinking_effort.clone()),
        };
        let model_request_started_at = Instant::now();
        self.emit_event(AgentEvent::Trace {
            event: "model_request_started".to_string(),
            payload: serde_json::json!({
                "turn": current_turn,
                "prepare_elapsed_ms": prepare_started_at.elapsed().as_millis() as u64,
            }),
        });
        let stream_result = tokio::select! {
            biased;
            _ = async {
                if let Some(token) = &request_abort { token.cancelled().await; }
                else { std::future::pending::<()>().await; }
            } => return LlmResult::Error(AgentEvent::Done),
            result = self.client.chat_stream_with_options(
                msgs,
                Some(turn_tool_selection.tools.clone()),
                None,
                None,
                &request_options,
            ) => result,
        };
        let mut stream = match stream_result {
            Ok(stream) => stream,
            Err(e) => {
                return self
                    .handle_llm_error(
                        e.to_string(),
                        messages,
                        recovery_manager,
                        loop_state,
                        current_turn,
                        estimated_tokens,
                        context_window,
                    )
                    .await;
            }
        };

        if verbose_debug_logging {
            crate::utils::logging::append_debug_log_line(
                "[DEBUG] Agent: chat_stream created, starting to read chunks",
            );
        }

        let mut current_content = String::new();
        let mut current_reasoning = String::new();
        // reasoning 净化必须跨分片保持状态：逐片净化会吃掉片首/片尾空白，
        // " user" → "user"，拼接后就粘成 "theuserwants"
        let mut reasoning_sanitizer = tool_helpers::ReasoningSanitizer::default();
        let mut tool_calls: Vec<StarToolCall> = Vec::new();
        let mut content_streamed = false;
        let mut reasoning_streamed = false;
        let mut finish_reason: Option<String> = None;
        let mut last_usage: Option<crate::types::StarUsage> = None;

        // Thinking protection limits — prevent models from getting stuck in
        // infinite reasoning loops. Defaults scale by task complexity:
        //   Simple: 5000 tokens / 30s
        //   Medium: 15000 tokens / 60s
        //   Complex: 30000 tokens / 120s
        // Users can override via env vars.
        let complexity_default_tokens = match self.task_complexity {
            crate::core::routing::RequestComplexity::Simple => 5000,
            crate::core::routing::RequestComplexity::Medium => 15000,
            crate::core::routing::RequestComplexity::Complex => 30000,
        };
        let complexity_default_secs = match self.task_complexity {
            crate::core::routing::RequestComplexity::Simple => 30,
            crate::core::routing::RequestComplexity::Medium => 60,
            crate::core::routing::RequestComplexity::Complex => 120,
        };
        let max_thinking_tokens: usize = std::env::var("STAR_MAX_THINKING_TOKENS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(complexity_default_tokens);
        // `thinking_started_at` tracks the LAST reasoning activity (not stream
        // start). Every incoming reasoning chunk refreshes it, so the
        // thinking limit acts as an IDLE timeout: a model may reason for as
        // long as it keeps producing thinking content. Only a pause longer
        // than max_thinking_duration (or exceeding max_thinking_tokens)
        // triggers the limit — this prevents thinking from being cut off
        // mid-reasoning on deep-thinker models (DeepSeek R1 etc.).
        let mut thinking_started_at = std::time::Instant::now();
        let max_thinking_duration = std::time::Duration::from_secs(
            std::env::var("STAR_MAX_THINKING_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(complexity_default_secs),
        );

        use futures::StreamExt;
        let mut chunk_count = 0;
        let mut first_model_chunk_seen = false;
        let mut thinking_limit_reached = false;
        let mut thinking_limit_reached_at: Option<std::time::Instant> = None;
        // Grace period after thinking limit: if the model STILL hasn't produced
        // text or tool calls within this window, abort the stream to avoid
        // hanging the UI on a runaway thinking loop. Default 3s, configurable.
        let thinking_abort_grace = std::time::Duration::from_secs(
            std::env::var("STAR_THINKING_ABORT_GRACE_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(10),
        );
        // 流式停滞检测（类似 Claude Code 的 stall detection）：
        // - stall_threshold: 10s 无事件视为一次 stall
        // - idle_timeout: 120s 无事件则终止；保留环境变量覆盖，容纳推理模型首字等待
        let stall_threshold = std::time::Duration::from_secs(
            std::env::var("STAR_STREAM_STALL_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(10),
        );
        let idle_timeout = std::time::Duration::from_secs(
            crate::agent::stream_stall::StreamStallConfig::from_env().idle_timeout_secs,
        );
        let mut last_event_at = Instant::now();
        let mut stall_count = 0u32;
        let mut total_stall_ms = 0u64;
        // 这些标记不能只靠循环结束后的缓冲区推断：idle timeout、正常 EOF
        // 和用户中断最后都会走到同一个收尾区，但它们的语义完全不同。
        // 尤其是 timeout，绝不能落成 Success(0 tool_calls)，否则 agent loop
        // 会把上游已经断掉的请求当成模型正常完成。
        let mut stream_idle_timed_out = false;
        let mut thinking_grace_expired = false;
        let mut user_aborted = false;

        // Get abort token for user-initiated cancellation (Ctrl+C)
        let abort_token = self.abort_token.clone();

        loop {
            // Idle timeout: if no chunk arrives within idle_timeout,
            // abort the stream to prevent indefinite hanging.
            // Also check for user abort signal (Ctrl+C).
            // Also check for thinking timeout.
            let chunk_result = tokio::select! {
                result = stream.next() => result,
                _ = tokio::time::sleep(idle_timeout) => {
                    let elapsed = last_event_at.elapsed();
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[STALL] Stream idle timeout after {:.1}s (last event {:.1}s ago, {} stalls, {}ms total stall)",
                        idle_timeout.as_secs_f64(),
                        elapsed.as_secs_f64(),
                        stall_count,
                        total_stall_ms,
                    ));
                    stream_idle_timed_out = true;
                    break;
                }
                // Thinking timeout: independent of event stream
                _ = async {
                    if !thinking_limit_reached {
                        let remaining = max_thinking_duration.saturating_sub(thinking_started_at.elapsed());
                        if remaining.is_zero() {
                            return;
                        }
                        tokio::time::sleep(remaining).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if !thinking_limit_reached => {
                    thinking_limit_reached = true;
                    thinking_limit_reached_at = Some(std::time::Instant::now());
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[THINKING] timeout in select: {:.1}s elapsed (max {}s) — will abort if no content",
                        thinking_started_at.elapsed().as_secs_f64(),
                        max_thinking_duration.as_secs(),
                    ));
                    continue;
                }
                // Thinking abort grace: after thinking_limit_reached, wait
                // for the grace period then force-break the stream. This runs
                // independently of chunk arrivals, so it handles the case
                // where the model stops sending chunks entirely.
                _ = async {
                    if let Some(limit_at) = thinking_limit_reached_at {
                        let remaining = thinking_abort_grace.saturating_sub(limit_at.elapsed());
                        if remaining.is_zero() {
                            return;
                        }
                        tokio::time::sleep(remaining).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if thinking_limit_reached && current_content.trim().is_empty() && tool_calls.is_empty() => {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[THINKING] abort grace timer fired — forcing stream break (no content/tool_calls after {:.1}s)",
                        thinking_limit_reached_at.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0),
                    ));
                    thinking_grace_expired = true;
                    break;
                }
                _ = async {
                    if let Some(ref token) = abort_token {
                        token.cancelled().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    crate::utils::logging::append_debug_log_line(
                        "[ABORT] User abort signal received during streaming — breaking stream",
                    );
                    user_aborted = true;
                    break;
                }
            };
            let chunk_result = match chunk_result {
                Some(result) => result,
                None => break, // Stream ended normally
            };
            chunk_count += 1;
            if verbose_debug_logging && chunk_count <= 3 {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[DEBUG] Agent: Received chunk #{}",
                    chunk_count
                ));
            }

            match chunk_result {
                Ok(json) => {
                    // Handle trace events
                    if let Some(trace) = json.get("star_trace") {
                        if let Some(event_name) =
                            trace.get("event").and_then(|value| value.as_str())
                        {
                            // 转发给 UI。以前这里直接 continue（注释说"由调用方处理"，
                            // 但调用方拿到的是已经被这层吃掉的流），于是 provider 层
                            // 想告诉用户的事 —— 比如"流式失败，已降级为非流式" ——
                            // 一律进不了界面。
                            let payload = trace
                                .get("payload")
                                .cloned()
                                .unwrap_or_else(|| serde_json::Value::Object(Default::default()));
                            self.emit_event(AgentEvent::Trace {
                                event: event_name.to_string(),
                                payload,
                            });
                            continue;
                        }
                    }

                    if !first_model_chunk_seen && chunk_has_model_output(&json) {
                        first_model_chunk_seen = true;
                        self.emit_event(AgentEvent::Trace {
                            event: "model_first_chunk".to_string(),
                            payload: serde_json::json!({
                                "turn": current_turn,
                                "elapsed_ms": model_request_started_at.elapsed().as_millis() as u64,
                            }),
                        });
                    }

                    // Parse usage update
                    if let Some(usage) = json.get("usage").and_then(|v| v.as_object()) {
                        if let Some(parsed_usage) = parse_usage(usage) {
                            if parsed_usage.cache_telemetry_reported {
                                crate::utils::logging::append_debug_log_line(&format!(
                                    "[CACHE] Turn {}: read={} write={}",
                                    current_turn,
                                    parsed_usage.cache_read_tokens,
                                    parsed_usage.cache_creation_tokens,
                                ));
                            }
                            last_usage = Some(parsed_usage);
                        }
                    }

                    // Parse the JSON chunk
                    if let Some(choices) = json.get("choices").and_then(|c| c.as_array()) {
                        if let Some(choice) = choices.first() {
                            if let Some(delta) = choice.get("delta").and_then(|d| d.as_object()) {
                                // Text content — streamed in real-time via Branch B
                                // for typewriter effect, also buffered for session history.
                                // Only mark as streamed when stream_tx is active (interactive mode);
                                // in headless mode the Branch A emission is needed.
                                if let Some(content) = delta.get("content").and_then(|c| c.as_str())
                                {
                                    if !content.is_empty() {
                                        self.emit_direct_chunk(
                                            crate::types::StreamingChunk::text_delta(content),
                                        );
                                        content_streamed = self.stream_tx.is_some();
                                        // 没有 UI 通道时（headless），Branch B 的
                                        // 增量没人收 —— 这里补发一份 Branch A 事件，
                                        // 否则 `AgentEvent::TextDelta` 永远没有
                                        // 生产者，外部消费者（headless 的
                                        // stream-json）就看不到模型在说什么。
                                        //
                                        // UI 在场时不发：UI 消费的是
                                        // `select()` 合并流，两边都发会让文本
                                        // 渲染两遍（`star_agent.rs` 里对
                                        // `AgentEvent::TextDelta` 显式跳过正是
                                        // 为了这个）。
                                        if self.stream_tx.is_none() {
                                            self.emit_event(AgentEvent::TextDelta(
                                                content.to_string(),
                                            ));
                                        }
                                        current_content.push_str(content);
                                    }
                                }

                                // Reasoning content — streamed in real-time via Branch B
                                // for typewriter effect, also buffered for session history.
                                if let Some(raw_reasoning) =
                                    delta.get("reasoning_content").and_then(|r| r.as_str())
                                {
                                    if !raw_reasoning.is_empty() && !thinking_limit_reached {
                                        // Refresh the thinking idle timer: each incoming
                                        // reasoning chunk counts as activity, so the
                                        // limit only fires after a genuine pause.
                                        thinking_started_at = std::time::Instant::now();
                                        let reasoning = reasoning_sanitizer.push(raw_reasoning);
                                        if !reasoning.is_empty() {
                                            let thinking_tokens = current_reasoning.len() / 4;
                                            let thinking_elapsed = thinking_started_at.elapsed();

                                            if thinking_tokens >= max_thinking_tokens {
                                                thinking_limit_reached = true;
                                                thinking_limit_reached_at =
                                                    Some(std::time::Instant::now());
                                                crate::utils::logging::append_debug_log_line(&format!(
                                                    "[THINKING] limit reached: {} tokens (max {}) — suppressing further reasoning",
                                                    thinking_tokens, max_thinking_tokens,
                                                ));
                                            } else if thinking_elapsed >= max_thinking_duration {
                                                thinking_limit_reached = true;
                                                thinking_limit_reached_at =
                                                    Some(std::time::Instant::now());
                                                crate::utils::logging::append_debug_log_line(&format!(
                                                    "[THINKING] limit reached: {:.1}s elapsed (max {}s) — suppressing further reasoning",
                                                    thinking_elapsed.as_secs_f64(), max_thinking_duration.as_secs(),
                                                ));
                                            } else {
                                                self.emit_direct_chunk(
                                                    crate::types::StreamingChunk::reasoning_delta(
                                                        &reasoning,
                                                    ),
                                                );
                                                reasoning_streamed = self.stream_tx.is_some();
                                                // 同上：headless 没有 UI 通道，
                                                // Branch B 的思考增量没人收。
                                                if self.stream_tx.is_none() {
                                                    self.emit_event(AgentEvent::ReasoningDelta(
                                                        reasoning.clone(),
                                                    ));
                                                }
                                                current_reasoning.push_str(&reasoning);
                                            }
                                        }
                                    }
                                }

                                // Tool calls
                                if let Some(tc_array) =
                                    delta.get("tool_calls").and_then(|t| t.as_array())
                                {
                                    for tc in tc_array {
                                        let index =
                                            tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0)
                                                as usize;
                                        while tool_calls.len() <= index {
                                            tool_calls.push(StarToolCall {
                                                id: String::new(),
                                                call_type: "function".to_string(),
                                                function: crate::types::StarToolCallFunction {
                                                    name: String::new(),
                                                    arguments: String::new(),
                                                },
                                            });
                                        }
                                        if let Some(id) = tc.get("id").and_then(|i| i.as_str()) {
                                            if !id.is_empty() {
                                                tool_calls[index].id = id.to_string();
                                            }
                                        }
                                        if let Some(func) = tc.get("function") {
                                            if let Some(name) =
                                                func.get("name").and_then(|n| n.as_str())
                                            {
                                                if !name.is_empty() {
                                                    tool_calls[index].function.name =
                                                        name.to_string();
                                                }
                                            }
                                            if let Some(args) =
                                                func.get("arguments").and_then(|a| a.as_str())
                                            {
                                                tool_calls[index].function.arguments.push_str(args);
                                            }
                                        }
                                    }
                                }
                            }

                            // Handle finish reason
                            if let Some(finish) =
                                choice.get("finish_reason").and_then(|f| f.as_str())
                            {
                                if finish != "null" && !finish.is_empty() {
                                    finish_reason = Some(finish.to_string());
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    if !current_content.is_empty() {
                        // 用 take 避免 clone：此处 return 后不再使用这些变量
                        let content = std::mem::take(&mut current_content);
                        let reasoning = std::mem::take(&mut current_reasoning);
                        let mut partial = StarMessage::assistant(content);
                        if !reasoning.is_empty() {
                            partial.reasoning_content = Some(reasoning);
                        }
                        messages.push(partial);
                    }

                    let err_str = e.to_string();
                    return self
                        .handle_llm_error(
                            err_str,
                            messages,
                            recovery_manager,
                            loop_state,
                            current_turn,
                            estimated_tokens,
                            context_window,
                        )
                        .await;
                }
            }

            // 流式停滞检测：每次收到事件后更新计时器
            {
                let since_last = last_event_at.elapsed();
                if since_last > stall_threshold {
                    stall_count += 1;
                    total_stall_ms += since_last.as_millis() as u64;
                }
                last_event_at = Instant::now();
            }

            // 检查 thinking 时间限制（即使没有新 reasoning 内容也要检查）
            // 这处理模型停发 reasoning 但不关流的情况
            if !thinking_limit_reached {
                let thinking_elapsed = thinking_started_at.elapsed();
                let thinking_tokens = current_reasoning.len() / 4;
                if thinking_tokens >= max_thinking_tokens {
                    thinking_limit_reached = true;
                    thinking_limit_reached_at = Some(std::time::Instant::now());
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[THINKING] limit reached: {} tokens (max {}) — suppressing further reasoning",
                        thinking_tokens, max_thinking_tokens,
                    ));
                } else if thinking_elapsed >= max_thinking_duration {
                    thinking_limit_reached = true;
                    thinking_limit_reached_at = Some(std::time::Instant::now());
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[THINKING] limit reached: {:.1}s elapsed (max {}s) — suppressing further reasoning",
                        thinking_elapsed.as_secs_f64(), max_thinking_duration.as_secs(),
                    ));
                }
            }

            // Abort runaway thinking: if the thinking limit was reached but the
            // model still hasn't produced any text or tool calls within the grace
            // period, drop the stream (cancelling the in-flight request) so the
            // recovery nudge in process_llm_response can retry the turn.
            if thinking_limit_reached && current_content.trim().is_empty() && tool_calls.is_empty()
            {
                if let Some(limit_at) = thinking_limit_reached_at {
                    if limit_at.elapsed() >= thinking_abort_grace {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[THINKING] aborting stream after {:.1}s grace (thinking limit reached, no content/tool_calls) — will trigger recovery",
                            limit_at.elapsed().as_secs_f64(),
                        ));
                        break;
                    }
                }
            }
        }

        // 收尾净化器：最后一行若以 '<' 开头且没有换行符结尾，它还压在缓冲区里，
        // 不 flush 就会从思考块和会话历史里双双丢失
        {
            let tail = reasoning_sanitizer.flush();
            if !tail.is_empty() && !thinking_limit_reached {
                self.emit_direct_chunk(crate::types::StreamingChunk::reasoning_delta(&tail));
                if self.stream_tx.is_some() {
                    reasoning_streamed = true;
                }
                current_reasoning.push_str(&tail);
            }
        }

        // 流被 idle timeout 或 thinking grace 强制打断时，不能继续走下面的
        // Success 收尾。否则空缓冲会被 process_llm_response 当成正常文本完成，
        // 主循环随即输出 "Task completed"，而实际上请求已经断了。
        // 这条路径沿用 provider 流错误的恢复阶梯：保留已经收到的文本，
        // 让 RecoveryManager 决定重试 / 切 provider / 向用户报错。
        if stream_idle_timed_out || thinking_grace_expired {
            if !current_content.is_empty() {
                let content = std::mem::take(&mut current_content);
                let reasoning = std::mem::take(&mut current_reasoning);
                let mut partial = StarMessage::assistant(content);
                if !reasoning.is_empty() {
                    partial.reasoning_content = Some(reasoning);
                }
                messages.push(partial);
            }
            let reason = if stream_idle_timed_out {
                format!(
                    "Stream idle timeout after {:.1}s without a provider event",
                    idle_timeout.as_secs_f64()
                )
            } else {
                format!(
                    "Thinking timeout after {:.1}s without usable content",
                    thinking_abort_grace.as_secs_f64()
                )
            };
            return self
                .handle_llm_error(
                    reason,
                    messages,
                    recovery_manager,
                    loop_state,
                    current_turn,
                    estimated_tokens,
                    context_window,
                )
                .await;
        }

        // 用户中断是正常的取消，不应进入错误恢复，也不应被记成一次成功完成。
        if user_aborted {
            return LlmResult::Error(AgentEvent::Done);
        }

        // Detect thinking-loop: model exhausted its thinking budget without
        // producing meaningful text or tool calls. Log so the recovery nudge
        // in process_llm_response has context.
        if thinking_limit_reached && tool_calls.is_empty() && current_content.trim().len() < 20 {
            crate::utils::logging::append_debug_log_line(&format!(
                "[THINKING] thinking limit reached with no usable output (content={}chars, tool_calls=0, reasoning={}chars) — will trigger recovery",
                current_content.trim().len(),
                current_reasoning.len(),
            ));
        }

        // After model hook
        if let Err(reason) = hooks::run_stage_hooks(
            user_input,
            crate::core::hooks::store::ManagedHookEvent::AfterModel,
            "after_model",
            Some(serde_json::json!({
                "turn": current_turn,
                "finish_reason": finish_reason,
                "tool_calls_count": tool_calls.len(),
                "has_content": !current_content.is_empty(),
            })),
        )
        .await
        {
            return LlmResult::Error(AgentEvent::Error(reason));
        }

        // Filter out incomplete tool calls and assign missing IDs
        tool_calls.retain(|tc| !tc.function.name.is_empty());

        // Detect output-length truncation: the model hit max_tokens before
        // finishing.  Drop tool calls with empty arguments (they would
        // execute with "{}" and produce meaningless results) and tag the
        // response so process_llm_response can inject a continuation nudge.
        let was_truncated = finish_reason.as_deref() == Some("length");
        if was_truncated {
            crate::utils::logging::append_debug_log_line(&format!(
                "[AGENT] output truncated (finish_reason=length, {} tool_calls before cleanup)",
                tool_calls.len(),
            ));
            // Drop tool calls whose arguments are empty — they were cut off
            // mid-stream and would execute with meaningless "{}" args.
            let before = tool_calls.len();
            tool_calls.retain(|tc| !tc.function.arguments.is_empty());
            let dropped = before - tool_calls.len();
            if dropped > 0 {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[AGENT] dropped {} truncated tool call(s) (empty arguments) — will retry",
                    dropped,
                ));
            }
        }

        for (i, tc) in tool_calls.iter_mut().enumerate() {
            if tc.id.is_empty() {
                tc.id = format!("call_auto_{}", i);
            }
            if tc.function.arguments.is_empty() {
                tc.function.arguments = "{}".to_string();
            }
        }

        // 成功响应：重置回退状态，使下一次失败从首选项重新开始
        self.model_fallback.reset();

        LlmResult::Success {
            content: current_content,
            reasoning: current_reasoning,
            tool_calls,
            usage: last_usage,
            content_streamed,
            reasoning_streamed,
            was_truncated,
        }
    }

    // 处理 LLM 错误
    //
    // 分三条路走，别混在一起：
    //   1. 终止类（认证 / 欠费 / 请求非法）—— 立刻停，带上"怎么修"。
    //      重试和压缩对它们毫无作用，只会把同一个错误重复三遍再报出来。
    //   2. 可重试类（网络抖动 / 5xx / 过载）—— 自己做指数退避 + 抖动，
    //      每次等待都发 Trace 让状态栏有字，别让 UI 看起来像卡死。
    //   3. 其余（限流 / 上下文超限 / 认不出来）—— 交给 RecoveryManager
    //      的策略阶梯（切 provider、压缩、冷却）。
    pub(crate) async fn handle_llm_error(
        &mut self,
        err_str: String,
        messages: &mut Vec<StarMessage>,
        recovery_manager: &mut RecoveryManager,
        _loop_state: &mut LoopState,
        current_turn: i32,
        estimated_tokens: usize,
        context_window: usize,
    ) -> LlmResult {
        use crate::llm::error_kind::{diagnose, retry_after_secs, LlmErrorKind};

        let recovery_context = RecoveryContext {
            current_tokens: estimated_tokens,
            max_tokens: context_window,
            current_output_tokens: 0,
            max_output_tokens: 4096,
            turn_count: current_turn as u32,
            messages_since_last_compact: 0,
            last_tool_used: None,
            last_tool_error: None,
        };

        // 记录原始错误，便于诊断流式失败的根本原因
        let kind = LlmErrorKind::classify(&err_str);
        let err_preview: String = err_str.chars().take(300).collect();
        crate::utils::logging::append_debug_log_line(&format!(
            "[LLM_ERROR] turn={} kind={:?} error={}",
            current_turn, kind, err_preview,
        ));

        // ── 1. 终止类：重试改变不了结果，立刻把原因和下一步交给用户 ──
        if kind.is_terminal() {
            crate::utils::logging::append_debug_log_line(&format!(
                "[LLM_ERROR] terminal ({}) — not retrying",
                kind.label(),
            ));
            self.emit_retry_status(&format!("{} — stopping", kind.label()));
            return LlmResult::Error(AgentEvent::Error(diagnose(&err_str)));
        }

        // ── 2. 可重试类：真正的退避重试，退避期间有可见反馈 ──
        // 只覆盖"等一会儿就能好"的错误。限流交给下面的 RecoveryManager ——
        // 它还会顺手切 provider，比单纯等待强。
        // Unknown 一并进退避（对标 Claude Code `shouldRetry`：能连上、有
        // 结构化响应体的错误按 `status >= 500` 粗判可重试；认不出 ≠ 终止）。
        // 反例记录：曾把反代 554 空回复按 Unknown 裸放进恢复了阶梯 —— 零
        // 间隔打完重试预算，直接 "Recovery gave up"。退避间隔才是网关恢复
        // 的正确节奏。
        if matches!(
            kind,
            LlmErrorKind::Network
                | LlmErrorKind::StreamTimeout
                | LlmErrorKind::ThinkingTimeout
                | LlmErrorKind::ServerError
                | LlmErrorKind::Overloaded
                | LlmErrorKind::Unknown
        ) {
            // 退避预算用尽后保留已知错误原因，不再落入未知断流的第二套重试。
            if let Some(result) = self
                .backoff_retry(&err_str, kind, recovery_manager, current_turn)
                .await
            {
                return result;
            }
            return LlmResult::Error(AgentEvent::Error(diagnose(&err_str)));
        }

        let agent_error = match kind {
            LlmErrorKind::ContextWindow => AgentError::PromptTooLong,
            LlmErrorKind::RateLimit => AgentError::RateLimit,
            _ if err_str.contains("max_output_tokens") => AgentError::MaxOutputTokens,
            _ => AgentError::StreamingError,
        };

        // 服务端给了 Retry-After 就听它的，比本地猜的退避准
        let server_delay = retry_after_secs(&err_str);

        match recovery_manager.handle_error(&agent_error, &recovery_context) {
            RecoveryAction::CompactAndRetry => {
                crate::utils::logging::append_debug_log_line(
                    "[RECOVERY] Attempting context compression and retry",
                );
                let before_tokens = recovery_context.current_tokens as usize;
                let compact_result = self.compact_manager.compact(messages);
                if compact_result.was_compacted {
                    *messages = compact_result.messages;
                    crate::agent::hooks::run_post_compact_hook(
                        before_tokens,
                        crate::agent::compact::token_counter::count_tokens(messages),
                    )
                    .await;
                    // 对齐 Claude Code：任何压缩（包括 prompt-too-long 的 reactive
                    // 恢复）都要让用户看见。此前这条路径只在日志里留痕，UI 上
                    // 上下文悄悄从 90 万掉到 20 万，用户毫无感知。
                    self.emit_event(crate::agent::messaging::AgentEvent::Trace {
                        event: "auto_compact".to_string(),
                        payload: serde_json::json!({
                            "on": true,
                            "trigger": "reactive",
                            "tokens_before": before_tokens,
                            "tokens_after": compact_result.new_token_count,
                            "strategy": compact_result.strategy_name,
                        }),
                    });
                }
                LlmResult::Retry
            }
            RecoveryAction::EscalateOutputTokens => {
                crate::utils::logging::append_debug_log_line(
                    "[RECOVERY] Escalating output tokens and retry",
                );
                // 实际提升 max_tokens：每次翻倍，上限 64K
                let current = self.client.default_max_tokens;
                let new_max = (current * 2).min(65536);
                if new_max > current {
                    self.client.default_max_tokens = new_max;
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[RECOVERY] Max output tokens: {} -> {}",
                        current, new_max
                    ));
                }
                // Claude Code 模式：注入 continue-where-you-left-off 提示
                messages.push(StarMessage::system(
                    "Continue where you left off. Your previous response was truncated. \
                     Pick up exactly where you stopped and complete the remaining work concisely."
                        .to_string(),
                ));
                LlmResult::Retry
            }
            RecoveryAction::InjectRecoveryMessage(msg) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[RECOVERY] Injecting recovery message: {}",
                    msg
                ));
                messages.push(StarMessage::system(msg));
                LlmResult::Retry
            }
            RecoveryAction::SwitchProviderAndRetry => {
                crate::utils::logging::append_debug_log_line(
                    "[RECOVERY] Switching provider and retry",
                );
                // 优先使用环境变量中配置的单个后备模型/端点（保持原有行为）
                let fallback_model = std::env::var("STAR_FALLBACK_MODEL").ok();
                let fallback_url = std::env::var("STAR_FALLBACK_BASE_URL").ok();
                if let Some(ref alt_model) = fallback_model {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[RECOVERY] Switching to STAR_FALLBACK_MODEL: {} -> {}",
                        self.client.model, alt_model
                    ));
                    self.client.set_model(alt_model);
                    self.emit_fallback_event(&err_str, alt_model, None);
                } else if let Some(ref url) = fallback_url {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[RECOVERY] Switching to STAR_FALLBACK_BASE_URL: {}",
                        url
                    ));
                    self.client.set_base_url(url);
                    self.emit_fallback_event(&err_str, &self.client.model, Some(url));
                } else if self.model_fallback.is_fallback_eligible_error(&err_str) {
                    // 列表式回退配置（STAR_FALLBACK_MODELS / STAR_FALLBACK_BASE_URLS）：
                    // 由 ModelFallbackManager 统一管理回退顺序与重试上限。
                    let original_model = self.client.model.clone();
                    match self.model_fallback.try_fallback(&original_model) {
                        crate::agent::model_fallback::FallbackDecision::Fallback {
                            model,
                            base_url,
                            reason,
                        } => {
                            crate::utils::logging::append_debug_log_line(&format!(
                                "[MODEL_FALLBACK] Applying: {}",
                                reason
                            ));
                            if let Some(ref url) = base_url {
                                self.client.set_base_url(url);
                            } else {
                                self.client.set_model(&model);
                            }
                            self.emit_fallback_event(&err_str, &model, base_url.as_deref());
                        }
                        crate::agent::model_fallback::FallbackDecision::NoFallback { reason } => {
                            crate::utils::logging::append_debug_log_line(&format!(
                                "[MODEL_FALLBACK] No fallback: {}",
                                reason
                            ));
                            self.fallback_cooldown(&err_str).await;
                        }
                    }
                } else {
                    // 错误不可回退（如认证失败）：冷却等待后重试
                    self.fallback_cooldown(&err_str).await;
                }
                LlmResult::Retry
            }
            RecoveryAction::StopWithError(error_msg) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[RECOVERY] Stopping with error: {}",
                    error_msg
                ));
                if kind == LlmErrorKind::ContextWindow {
                    // 单纯溢出不能证明一个精确的新上限；只有 provider 明确报告容量时才写入
                    // safe-cap cache，避免把一次猜测变成后续会话的事实。
                    let recorded_cap =
                        crate::agent::model_catalog::record_provider_safe_context_cap(
                            self.client.provider_id.as_deref(),
                            self.client.get_current_model(),
                            None,
                        );
                    let capacity_note = recorded_cap
                        .map(|cap| format!(" Provider-reported safe capacity: {cap} tokens."))
                        .unwrap_or_else(|| {
                            " The provider did not report an exact usable capacity, so no setting was changed."
                                .to_string()
                        });
                    LlmResult::Error(AgentEvent::Error(format!(
                        "Context Overflow: the request exceeded the context window.{} Run `/compact` \
                         before retrying.\nOriginal error: {}",
                        capacity_note, err_str
                    )))
                } else {
                    // 带上恢复层放弃的原因，否则用户只看到一句 "Stream error"，
                    // 不知道背后已经试过压缩 / 切 provider / 冷却。
                    LlmResult::Error(AgentEvent::Error(format!(
                        "{}\nRecovery gave up: {}",
                        diagnose(&err_str),
                        error_msg
                    )))
                }
            }
            RecoveryAction::Continue => LlmResult::Error(AgentEvent::Error(diagnose(&err_str))),
            RecoveryAction::CircuitBreakerCooldown(duration) => {
                // 服务端说等多久就等多久（429 常带 Retry-After），只在它比
                // 本地阶梯更长时采纳 —— 更短的值往往会立刻再撞一次限流。
                let duration = match server_delay {
                    Some(secs) => duration.max(std::time::Duration::from_secs(secs)),
                    None => duration,
                };
                crate::utils::logging::append_debug_log_line(&format!(
                    "[RECOVERY] Circuit breaker cooldown: {:?} (server hint: {:?})",
                    duration, server_delay,
                ));
                // Send periodic heartbeats during cooldown so the UI's STALL
                // watchdog doesn't clear is_processing (30s threshold).
                // Also gives the user visible feedback that the agent is alive.
                let heartbeat_interval = std::time::Duration::from_secs(5);
                let mut remaining = duration;
                while remaining > std::time::Duration::ZERO {
                    if self.is_aborted() {
                        return LlmResult::Error(AgentEvent::Error(
                            "Cancelled during rate-limit cooldown.".to_string(),
                        ));
                    }
                    let wait = remaining.min(heartbeat_interval);
                    self.emit_event(crate::agent::messaging::AgentEvent::Trace {
                        event: "agent_status".to_string(),
                        payload: serde_json::json!({
                            "status": "retrying",
                            "phase": "rate_limit_cooldown",
                            "message": format!(
                                "Rate limit hit — retrying in {}s",
                                remaining.as_secs(),
                            ),
                        }),
                    });
                    tokio::time::sleep(wait).await;
                    remaining = remaining.saturating_sub(wait);
                }
                LlmResult::Retry
            }
            RecoveryAction::FallbackToSimplerTool {
                original_tool,
                fallback_tool,
                reason,
            } => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[RECOVERY] Falling back from {} to {}: {}",
                    original_tool, fallback_tool, reason
                ));
                LlmResult::Retry
            }
            RecoveryAction::RetryWithDifferentArgs { suggestion } => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[RECOVERY] Retrying with different args: {}",
                    suggestion
                ));
                messages.push(StarMessage::system(format!(
                    "Previous attempt failed. {}",
                    suggestion
                )));
                LlmResult::Retry
            }
            RecoveryAction::SkipAndContinue { reason } => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[RECOVERY] Skipping step: {}",
                    reason
                ));
                messages.push(StarMessage::system(format!(
                    "Skipping previous step: {}",
                    reason
                )));
                LlmResult::Retry
            }
        }
    }

    /// 回退生效时通过 Trace 事件通知 UI（对标 Claude Code 显示 fallback 提示）。
    /// 仅报告，不影响回退本身的成功与否。
    fn emit_fallback_event(&self, original_error: &str, model: &str, base_url: Option<&str>) {
        crate::utils::logging::append_debug_log_line(&format!(
            "[MODEL_FALLBACK] emit_fallback_event model={} url={:?} err={}",
            model,
            base_url,
            original_error.chars().take(120).collect::<String>()
        ));
        self.emit_event(crate::agent::messaging::AgentEvent::Trace {
            event: "model_fallback".to_string(),
            payload: serde_json::json!({
                "model": model,
                "base_url": base_url,
                "error": original_error.chars().take(300).collect::<String>(),
            }),
        });
    }

    /// 无回退可用时的冷却等待（应对临时限流 429）。
    ///
    /// # 为什么不能直接 `tokio::time::sleep`
    ///
    /// 两个问题：
    ///
    /// 1. **不可中断** —— 用户按了 ESC，UI 已经收手，这里还在傻等。同一文件里
    ///    的 `backoff_retry` 是可中断的（分片睡眠 + 检查 abort flag），两处行为
    ///    不一致，用户会觉得「Ctrl+C 有时不管用」。
    /// 2. **不尊重 `Retry-After`** —— 服务端说等 30 秒就等 30 秒，比本地猜的准；
    ///    等少了会立刻再撞一次限流，等多了纯属浪费。这个文件里的
    ///    `CircuitBreakerCooldown` 分支已经这么做了（取 `max`），这里没跟上。
    async fn fallback_cooldown(&self, err_str: &str) {
        let wait_secs = std::env::var("STAR_RATE_LIMIT_RETRY_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10u64);
        // 服务端建议优先（只在比本地更长时采纳 —— 更短的值往往会立刻再撞一次）。
        let wait_secs = match crate::llm::error_kind::retry_after_secs(err_str) {
            Some(secs) => wait_secs.max(secs),
            None => wait_secs,
        };
        crate::utils::logging::append_debug_log_line(&format!(
            "[RECOVERY] No fallback configured, waiting {}s before retry",
            wait_secs
        ));

        // 分片睡眠，每秒检查一次 abort —— 用户随时能打断等待。
        let mut remaining = std::time::Duration::from_secs(wait_secs);
        let tick = std::time::Duration::from_secs(1);
        while !remaining.is_zero() {
            if self.is_aborted() {
                crate::utils::logging::append_debug_log_line(
                    "[RECOVERY] Cancelled during rate-limit cooldown",
                );
                return;
            }
            let step = remaining.min(tick);
            tokio::time::sleep(step).await;
            remaining -= step;
        }
    }

    /// 用户是否按了中断。退避等待可能长达数十秒，期间必须能被打断，
    /// 否则 Ctrl+C 之后 UI 已经收手了，这里还在傻等。
    fn is_aborted(&self) -> bool {
        self.abort_flag
            .as_ref()
            .map(|f| f.load(std::sync::atomic::Ordering::SeqCst))
            .unwrap_or(false)
    }

    /// 把一句状态送到状态栏（走 `agent_status` Trace，`ui/services/stream.rs`
    /// 已经在渲染它，顺带刷新 STALL 看门狗的计时）。
    fn emit_retry_status(&self, message: &str) {
        self.emit_event(crate::agent::messaging::AgentEvent::Trace {
            event: "agent_status".to_string(),
            payload: serde_json::json!({
                "status": "retrying",
                "phase": "llm_retry",
                "message": message,
            }),
        });
    }

    /// 网络 / 5xx / 过载错误的退避重试。
    ///
    /// 返回 `Some(LlmResult::Retry)` 表示已等待完毕、让外层重跑这一轮；
    /// 返回 `None` 表示次数用尽，由调用方保留原始分类并结束重试。
    async fn backoff_retry(
        &mut self,
        err_str: &str,
        kind: crate::llm::error_kind::LlmErrorKind,
        recovery_manager: &mut RecoveryManager,
        current_turn: i32,
    ) -> Option<LlmResult> {
        // 参数、退避公式与状态文案全部来自 `llm::retry` 内核（唯一口径，
        // 流式会话的重试用同一份；见该模块头注释）。
        let max_attempts = retry::max_attempts();
        if max_attempts == 0 {
            return None;
        }
        // 计数按类别分桶：一次网络抖动不该消耗 5xx 的重试预算。
        let key = format!("llm_backoff:{:?}", kind);
        let attempt = recovery_manager
            .retry_counts
            .get(&key)
            .copied()
            .unwrap_or(0);
        if attempt >= max_attempts {
            crate::utils::logging::append_debug_log_line(&format!(
                "[LLM_RETRY] {}",
                retry::exhausted_log(kind, max_attempts),
            ));
            return None;
        }
        recovery_manager.retry_counts.insert(key, attempt + 1);

        let delay_ms = retry::delay_ms(err_str, attempt);
        crate::utils::logging::append_debug_log_line(&format!(
            "[LLM_RETRY] turn={} {} attempt {}/{} — waiting {}ms",
            current_turn,
            kind.label(),
            attempt + 1,
            max_attempts,
            delay_ms,
        ));

        let abort_flag = self.abort_flag.clone();
        let completed = retry::wait_interruptible(
            std::time::Duration::from_millis(delay_ms),
            abort_flag.as_deref(),
            |remaining| {
                self.emit_retry_status(&retry::waiting_status(kind, attempt, remaining));
            },
        )
        .await;
        if !completed {
            return Some(LlmResult::Error(AgentEvent::Error(
                "Cancelled while waiting to retry.".to_string(),
            )));
        }

        self.emit_retry_status(&retry::retrying_status(kind, attempt));
        Some(LlmResult::Retry)
    }
}

#[cfg(test)]
mod tests {
    use super::parse_usage;
    use serde_json::json;

    #[test]
    fn phase_accuracy_first_chunk_requires_model_output_not_heartbeats() {
        for chunk in [
            json!({}),
            json!({"usage": {"total_tokens": 1}}),
            json!({"choices": [{"delta": {"role": "assistant"}}]}),
            json!({"choices": [{"delta": {"content": "", "reasoning_content": " \n", "tool_calls": []}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": ""}}]}}]}),
            json!({"choices": [{"finish_reason": "stop", "delta": {}}]}),
        ] {
            assert!(!super::chunk_has_model_output(&chunk), "{chunk}");
        }
        for delta in [
            json!({"content": "answer"}),
            json!({"reasoning_content": "compare branches"}),
            json!({"tool_calls": [{"index": 0, "id": "call-1"}]}),
            json!({"tool_calls": [{"index": 0, "function": {"name": "Read"}}]}),
            json!({"tool_calls": [{"index": 0, "function": {"arguments": "{"}}]}),
        ] {
            let chunk = json!({"choices": [{"delta": delta}]});
            assert!(super::chunk_has_model_output(&chunk), "{chunk}");
        }
    }

    #[test]
    fn parse_usage_preserves_canonical_cache_telemetry() {
        let usage = json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "total_tokens": 120,
            "cache_read_tokens": 80,
            "cache_creation_tokens": 40,
            "cache_telemetry_reported": true,
        });
        let parsed = parse_usage(usage.as_object().unwrap()).expect("usage should parse");

        assert_eq!(parsed.cache_read_tokens, 80);
        assert_eq!(parsed.cache_creation_tokens, 40);
        assert!(parsed.cache_telemetry_reported);
    }

    #[test]
    fn parse_usage_supports_aliases_and_cache_only_telemetry() {
        let aliases = json!({
            "prompt_cache_hit_tokens": 20,
            "prompt_cache_miss_tokens": 5,
        });
        let parsed = parse_usage(aliases.as_object().unwrap()).expect("aliases should parse");
        assert_eq!(parsed.total_tokens, 0);
        assert_eq!(parsed.cache_read_tokens, 20);
        assert_eq!(parsed.cache_creation_tokens, 5);
        assert!(parsed.cache_telemetry_reported);

        let empty = json!({ "prompt_tokens": 0, "total_tokens": 0 });
        assert!(parse_usage(empty.as_object().unwrap()).is_none());
    }
}

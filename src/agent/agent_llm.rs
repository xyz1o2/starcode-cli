use crate::agent::agent_core::Agent;
use crate::agent::loop_engineering::{
    AgentError, LoopState, RecoveryAction, RecoveryContext, RecoveryManager,
};
use crate::agent::messaging::AgentEvent;
use crate::agent::tool_helpers;
use crate::agent::tool_routing::ToolSelection;
use crate::llm::retry;
use crate::types::{StarMessage, StarToolCall, StarUsage};
use std::time::Instant;

/// 根据当前待发送消息判断压力，零窗口视为未知配置，不触发比例提醒。
fn context_pressure_tokens(
    messages: &[StarMessage],
    tool_schema_tokens: usize,
    context_window: usize,
) -> Option<usize> {
    if context_window == 0 {
        return None;
    }
    let total = crate::agent::compact::token_counter::count_tokens(messages)
        .saturating_add(tool_schema_tokens);
    (total > (context_window as f64 * 0.90) as usize).then_some(total)
}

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

/// 单次响应允许流式拼装的 tool call 数量上限。
///
/// OpenAI-style 流式 delta 的 `index` 是 `0..N` 的小整数。旧实现直接按
/// 服务端给出的 `index` 用 `while tool_calls.len() <= index` 扩容，
/// 一个异常大的 `index`（模型/provider 可控的 `u64`）就能把 `Vec` 撑到
/// 几十亿元素并触发 OOM。超过上限的 delta 直接丢弃并记日志。
const MAX_STREAMED_TOOL_CALLS: usize = 1024;

/// 把一个流式 `tool_calls[]` delta 合并进已累积的 `tool_calls`。
///
/// 保留原有语义：按 `index` 扩容占位、非空 `id`/`name` 覆盖、
/// `arguments` 追加。唯一的改动是 `index` 先做上限校验。
fn apply_tool_call_delta(tool_calls: &mut Vec<StarToolCall>, tc: &serde_json::Value) {
    let raw_index = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
    let index = match usize::try_from(raw_index) {
        Ok(index) if index < MAX_STREAMED_TOOL_CALLS => index,
        _ => {
            crate::utils::logging::append_debug_log_line(&format!(
                "[AGENT] ignore streamed tool_call with out-of-range index {} (cap {})",
                raw_index, MAX_STREAMED_TOOL_CALLS
            ));
            return;
        }
    };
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
        if let Some(name) = func.get("name").and_then(|n| n.as_str()) {
            if !name.is_empty() {
                tool_calls[index].function.name = name.to_string();
            }
        }
        if let Some(args) = func.get("arguments").and_then(|a| a.as_str()) {
            tool_calls[index].function.arguments.push_str(args);
        }
    }
}

/// 思考片段可能被上游缓冲，缺少片段不能证明模型停止思考。
/// 默认沿用流空闲超时，避免正文输出前额外施加更短的隐式截止时间。
fn thinking_abort_grace(
    idle_timeout: std::time::Duration,
    configured_secs: Option<&str>,
) -> std::time::Duration {
    configured_secs
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or(idle_timeout)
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
        /// 推理是否已通过 UI 直连或 headless 事件通道发送，避免工具前整段重放。
        reasoning_streamed: bool,
        /// True when the model hit its output token limit (finish_reason="length").
        /// Truncated tool calls have already been removed.
        was_truncated: bool,
    },
    Error(AgentEvent),
    Retry,
}

/// 发送前准备的结果，避免 `call_llm` 在压缩/预算逻辑之间维护十几个局部变量。
struct PreparedLlmCall {
    msgs: Vec<StarMessage>,
    estimated_tokens: usize,
    context_window: usize,
    prepare_started_at: Instant,
}

impl Agent {
    /// 推理增量只走一个通道；普通增量和净化器尾部必须采用相同的分发规则。
    fn emit_reasoning_delta(&self, reasoning: &str) -> bool {
        if let Some(tx) = &self.stream_tx {
            tx.send(crate::types::StreamingChunk::reasoning_delta(reasoning))
                .is_ok()
        } else if let Some(tx) = &self.event_tx {
            tx.send(AgentEvent::ReasoningDelta(reasoning.to_owned()))
                .is_ok()
        } else {
            false
        }
    }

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
        if self.is_aborted() {
            return LlmResult::Error(AgentEvent::Done);
        }
        if self.run_exit.timed_out_or_now() {
            self.run_exit
                .timed_out
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return LlmResult::Error(AgentEvent::Error(
                "Subagent time budget exceeded before provider request".to_string(),
            ));
        }
        if !self.run_exit.try_acquire_request() {
            return LlmResult::Error(AgentEvent::Error(
                "Subagent provider request budget exhausted".to_string(),
            ));
        }
        self.run_exit
            .requests_made
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let verbose_debug_logging = crate::utils::logging::is_verbose_debug_logging_enabled();
        let PreparedLlmCall {
            mut msgs,
            estimated_tokens,
            context_window,
            prepare_started_at,
        } = self
            .prepare_llm_call(request_messages, turn_tool_selection, current_turn)
            .await;

        // 请求快照可能再次压缩。此处消费 PostCompact，不能等到模型已响应才停止。
        match self.consume_hook_results(&mut msgs) {
            Err(reason) => return LlmResult::Error(AgentEvent::Error(reason)),
            Ok(true) => crate::agent::message_processing::normalize_messages_for_llm(
                &mut msgs,
                self.client.supports_thinking(),
            ),
            Ok(false) => {}
        }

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
        let deadline_opt = self.run_exit.deadline.lock().ok().and_then(|d| *d);
        let external_cancel = self.run_exit.abort_stream.clone();
        let stream_result = tokio::select! {
            biased;
            _ = async {
                if let Some(token) = &request_abort { token.cancelled().await; }
                else { std::future::pending::<()>().await; }
            } => return LlmResult::Error(AgentEvent::Done),
            _ = external_cancel.cancelled() => {
                return LlmResult::Error(AgentEvent::Error(
                    "Subagent execution interrupted (timeout, pause, or close)".to_string(),
                ));
            }
            _ = async {
                match deadline_opt {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                self.run_exit.timed_out.store(true, std::sync::atomic::Ordering::SeqCst);
                return LlmResult::Error(AgentEvent::Error("Subagent time budget exceeded during request headers".to_string()));
            }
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

        // Thinking budget — bounds how much reasoning we forward to the UI and
        // keep in session history, so a runaway thinker cannot bloat the
        // context window. Defaults scale by task complexity:
        //   Simple: 15000 tokens
        //   Medium: 40000 tokens
        //   Complex: 80000 tokens
        // Users can override via env vars.
        //
        // 这只是**展示/上下文预算**，不是超时：预算耗尽后停止转发 reasoning，
        // 但请求继续读下去。真正的中断只由"流静默"决定（见
        // `last_reasoning_at` 与 grace 分支）。旧实现把预算耗尽当成卡死证据，
        // 于是任何需要长时间思考的需求都会在 10s 宽限后被整条杀掉。
        let complexity_default_tokens = match self.task_complexity {
            crate::core::routing::RequestComplexity::Simple => 15_000,
            crate::core::routing::RequestComplexity::Medium => 40_000,
            crate::core::routing::RequestComplexity::Complex => 80_000,
        };
        let max_thinking_tokens: usize = std::env::var("STAR_MAX_THINKING_TOKENS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(complexity_default_tokens);
        // 思考活动的时间戳。注意两件事：
        //
        // 1. `last_reasoning_at` 记录**最近一次**收到 reasoning 增量的时刻。
        //    增量能证明流仍活跃，但缺少增量不能证明模型停止思考：上游可能
        //    缓冲或省略思考输出，因此默认宽限不能短于常规流空闲超时。
        // 2. 旧代码把"正文为空且没有工具调用"当成卡死证据，但长时间思考期间
        //    这恰恰是**正常状态**（模型还没开始回答）。用错信号 → 合法的深度
        //    思考被当成 runaway loop 杀掉。
        //
        // `first_reasoning_at` 用于日志和报错文案，报出真实的思考时长。
        let mut last_reasoning_at: Option<Instant> = None;
        let mut first_reasoning_at: Option<Instant> = None;

        use futures::StreamExt;
        let mut chunk_count = 0;
        let mut first_model_chunk_seen = false;
        // 预算耗尽：停止把 reasoning 转发给 UI / 累积进历史，但**不中断请求**。
        let mut thinking_limit_reached = false;
        // 流式停滞检测（类似 stall detection）：
        // - stall_threshold: 10s 无事件视为一次 stall
        // - idle_timeout: 300s 无事件则终止；保留环境变量覆盖，容纳推理模型首字等待
        let stall_threshold = crate::agent::stream_stall::stall_threshold();
        let idle_timeout = crate::agent::stream_stall::idle_timeout();
        let thinking_abort_grace = thinking_abort_grace(
            idle_timeout,
            std::env::var("STAR_THINKING_ABORT_GRACE_SECS")
                .ok()
                .as_deref(),
        );
        let mut last_event_at = Instant::now();
        let mut stall_count = 0u32;
        let mut total_stall_ms = 0u64;
        // 这些标记不能只靠循环结束后的缓冲区推断：idle timeout、正常 EOF
        // 和用户中断最后都会走到同一个收尾区，但它们的语义完全不同。
        // 尤其是 timeout，绝不能落成 Success(0 tool_calls)，否则 agent loop
        // 会把上游已经断掉的请求当成模型正常完成。
        let mut stream_idle_timed_out = false;
        let mut external_interrupted = false;
        let mut deadline_interrupted = false;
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
                // 思考静默看门狗只限制片段间隔，不限制累计思考时长。
                // 缺少片段可能只是上游缓冲，默认与 idle_timeout 一致，
                // 不再因收到过一次 reasoning 就把容忍度降到 10 秒。
                _ = async {
                    match last_reasoning_at {
                        Some(last) => {
                            let remaining = thinking_abort_grace.saturating_sub(last.elapsed());
                            if !remaining.is_zero() {
                                tokio::time::sleep(remaining).await;
                            }
                        }
                        // 还没收到任何 reasoning：让 idle_timeout 那条分支负责，
                        // 这里永不就绪，避免"首字前"被误判成思考卡死。
                        None => std::future::pending::<()>().await,
                    }
                }, if current_content.trim().is_empty() && tool_calls.is_empty() => {
                    let silent = last_reasoning_at.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
                    let total = first_reasoning_at.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[THINKING] stream went silent for {:.1}s after {:.1}s of thinking \
                         (grace {}s, budget exhausted={}) — forcing stream break",
                        silent,
                        total,
                        thinking_abort_grace.as_secs(),
                        thinking_limit_reached,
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
                _ = external_cancel.cancelled() => {
                    if abort_token.as_ref().is_some_and(|t| t.is_cancelled()) {
                        user_aborted = true;
                        break;
                    }
                    external_interrupted = true;
                    break;
                }
                _ = async {
                    match deadline_opt {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    deadline_interrupted = true;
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

                                // 推理实时发送到 UI 直连或 headless 事件通道，
                                // 同时单独累积，供会话历史保存。
                                if let Some(raw_reasoning) =
                                    delta.get("reasoning_content").and_then(|r| r.as_str())
                                {
                                    if !raw_reasoning.is_empty() {
                                        // 关键：无论预算是否已耗尽，**每个** reasoning
                                        // 增量都要刷新存活时间戳。模型还在吐思考内容
                                        // = 流是活的 = 绝不能中断。旧实现把预算耗尽
                                        // 当成卡死证据，于是合法的深度思考被整条杀掉。
                                        let now = Instant::now();
                                        last_reasoning_at = Some(now);
                                        if first_reasoning_at.is_none() {
                                            first_reasoning_at = Some(now);
                                        }

                                        if !thinking_limit_reached {
                                            let reasoning = reasoning_sanitizer.push(raw_reasoning);
                                            if !reasoning.is_empty() {
                                                let thinking_tokens = current_reasoning.len() / 4;
                                                if thinking_tokens >= max_thinking_tokens {
                                                    // 预算耗尽只停止**转发与累积**
                                                    // （省上下文 / 省 UI），请求继续读。
                                                    thinking_limit_reached = true;
                                                    crate::utils::logging::append_debug_log_line(&format!(
                                                        "[THINKING] display budget reached: {} tokens (max {}) — suppressing further reasoning to UI/history, stream continues",
                                                        thinking_tokens, max_thinking_tokens,
                                                    ));
                                                } else {
                                                    reasoning_streamed |=
                                                        self.emit_reasoning_delta(&reasoning);
                                                    current_reasoning.push_str(&reasoning);
                                                }
                                            }
                                        }
                                    }
                                }

                                // Tool calls
                                if let Some(tc_array) =
                                    delta.get("tool_calls").and_then(|t| t.as_array())
                                {
                                    for tc in tc_array {
                                        apply_tool_call_delta(&mut tool_calls, tc);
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

            // 检查思考预算（即使没有新 reasoning 内容也要检查）—— 这处理
            // 模型一次性吐出大段 reasoning 的情况。预算只影响转发/累积，
            // 不中断请求。
            if !thinking_limit_reached {
                let thinking_tokens = current_reasoning.len() / 4;
                if thinking_tokens >= max_thinking_tokens {
                    thinking_limit_reached = true;
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[THINKING] display budget reached: {} tokens (max {}) — suppressing further reasoning to UI/history, stream continues",
                        thinking_tokens, max_thinking_tokens,
                    ));
                }
            }

            // 思考静默检测：只有当模型**停止产出 reasoning 增量**达到 grace
            // 时才中断 —— 与 select! 里的看门狗同一口径（两者谁先到谁生效）。
            //
            // 这里刻意不再用 "thinking_limit_reached && 正文为空 && 无工具调用"
            // 作为条件：长时间思考期间正文为空、无工具调用是**正常状态**，用它
            // 当卡死证据会把合法的深度思考整条杀掉。判定信号必须是"流静默"。
            if current_content.trim().is_empty() && tool_calls.is_empty() {
                if let Some(last) = last_reasoning_at {
                    if last.elapsed() >= thinking_abort_grace {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[THINKING] reasoning went silent for {:.1}s (total thinking {:.1}s) — breaking stream, will trigger recovery",
                            last.elapsed().as_secs_f64(),
                            first_reasoning_at.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0),
                        ));
                        thinking_grace_expired = true;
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
                reasoning_streamed |= self.emit_reasoning_delta(&tail);
                current_reasoning.push_str(&tail);
            }
        }

        if deadline_interrupted || self.run_exit.timed_out_or_now() {
            self.run_exit
                .timed_out
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if !current_content.trim().is_empty() {
                messages.push(StarMessage::assistant(std::mem::take(&mut current_content)));
            }
            return LlmResult::Error(AgentEvent::Error(
                "Subagent time budget exceeded while streaming provider response".to_string(),
            ));
        }
        if external_interrupted || self.run_exit.abort_stream.is_cancelled() {
            if !current_content.trim().is_empty() {
                messages.push(StarMessage::assistant(std::mem::take(&mut current_content)));
            }
            return LlmResult::Error(AgentEvent::Error(
                "Subagent provider stream interrupted by lifecycle control".to_string(),
            ));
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
                // 报出真实的静默时长与累计思考时长。旧文案把 grace 当成
                // "思考了多久"，用户看到 "after 10.0s" 误以为模型只思考了
                // 10 秒就被砍 —— 实际是"停止产出 reasoning 达 10 秒"。
                format!(
                    "Thinking timeout after {:.1}s without usable content (reasoning stalled for {:.1}s after {:.1}s of thinking)",
                    thinking_abort_grace.as_secs_f64(),
                    last_reasoning_at.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0),
                    first_reasoning_at.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0),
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
        if let Err(reason) = self
            .run_stage_hooks_and_consume(
                messages,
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
        if !was_truncated {
            recovery_manager.reset_llm_retries();
        }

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

    async fn force_compact_before_send(
        &self,
        messages: &mut Vec<StarMessage>,
        current_turn: i32,
        before_tokens: usize,
    ) -> Result<bool, String> {
        if !crate::agent::workflows::context_compression::can_force_compress(messages) {
            return Ok(false);
        }
        crate::agent::hooks::run_pre_auto_compact(&self.config, "", current_turn, messages.len())
            .await?;
        let result = self
            .context_compressor
            .force_compress(messages.clone(), Some(&self.client), None)
            .await
            .map_err(|e| e.to_string())?;
        if result.was_compacted {
            *messages = result.messages;
            crate::agent::hooks::run_post_compact_hook_scoped(
                &self.config,
                before_tokens,
                result.new_token_count,
            )
            .await;
            return Ok(true);
        }
        Ok(false)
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
    /// 发送前的 token 预估、压缩与上下文压力提示。
    async fn prepare_llm_call(
        &mut self,
        request_messages: &mut Vec<StarMessage>,
        turn_tool_selection: &ToolSelection,
        current_turn: i32,
    ) -> PreparedLlmCall {
        let prepare_started_at = Instant::now();
        self.emit_event(AgentEvent::Trace {
            event: "model_request_preparing".to_string(),
            payload: serde_json::json!({"turn": current_turn}),
        });

        // Token 用量预估日志
        let estimated_tokens = crate::agent::compact::token_counter::count_tokens(request_messages);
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
        let context_window = self.context_compressor.context_window();
        let safety_threshold = (context_window as f64 * 0.80) as usize;
        if estimated_tokens + tool_schema_tokens > safety_threshold
            && crate::agent::context::auto_compact_enabled()
        {
            crate::utils::logging::append_debug_log_line(&format!(
                "[WARN] Estimated tokens {} > {} (80% of {}), auto-compressing before send",
                estimated_tokens + tool_schema_tokens,
                safety_threshold,
                context_window,
            ));

            let mut candidate = self.compact_manager.compact(request_messages);
            let compacted = if candidate.was_compacted {
                match crate::agent::hooks::apply_compact_candidate(
                    &self.config,
                    "",
                    current_turn,
                    request_messages,
                    &mut candidate,
                )
                .await
                {
                    Ok(()) => true,
                    Err(error) => {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[WARN] Pre-send compression skipped: {error}"
                        ));
                        false
                    }
                }
            } else {
                match self
                    .force_compact_before_send(request_messages, current_turn, estimated_tokens)
                    .await
                {
                    Ok(compacted) => compacted,
                    Err(error) => {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[WARN] Pre-send compression skipped: {error}"
                        ));
                        false
                    }
                }
            };
            if compacted {
                // 80% 紧急预压缩同样会改写历史前缀：下一轮 `[TOKEN-API]` 标注 after_compact。
                self.note_compaction();
            }
        }

        // 压缩可能改变待发送消息，提醒及后续恢复诊断不能复用压缩前估算。
        let estimated_tokens = crate::agent::compact::token_counter::count_tokens(request_messages);
        let pressure_tokens =
            context_pressure_tokens(request_messages, tool_schema_tokens, context_window);
        let msgs = std::mem::take(request_messages);

        // 上下文压力不是任务期限，也不扩大用户的修改授权。
        let msgs = if let Some(total_est) = pressure_tokens {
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
        PreparedLlmCall {
            msgs,
            estimated_tokens,
            context_window,
            prepare_started_at,
        }
    }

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

        if self.is_aborted() {
            return LlmResult::Error(AgentEvent::Done);
        }
        if self.run_exit.timed_out_or_now() {
            self.run_exit
                .timed_out
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return LlmResult::Error(AgentEvent::Error(format!(
                "Subagent time budget exceeded; last provider error: {}",
                err_str
            )));
        }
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

        if self.run_exit.pause_requested_or_stop()
            || self.run_exit.request_budget_remaining() == Some(0)
        {
            return LlmResult::Error(AgentEvent::Error(format!(
                "Subagent paused or request-budget exhausted before retry; last provider error: {}",
                err_str
            )));
        }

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

        // ── 2. 可重试类：真正的退避重试，退避期间有可见反馈 ──
        // 只覆盖"等一会儿就能好"的错误。限流交给下面的 RecoveryManager ——
        // 它还会顺手切 provider，比单纯等待强。
        // Unknown 一并进退避（`shouldRetry`：能连上、有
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
            // 先退避重试，再有限地尝试用户配置的备用模型；没有备用项时
            // 保留原始错误，不落入未知断流的第二套重试，也不压缩历史。
            if let Some(result) = self
                .backoff_retry(&err_str, kind, recovery_manager, current_turn)
                .await
            {
                return result;
            }
            if self.try_configured_model_fallback(&err_str) {
                return LlmResult::Retry;
            }
            return LlmResult::Error(AgentEvent::Error(diagnose(&err_str)));
        }

        let agent_error = match kind {
            LlmErrorKind::ContextWindow => AgentError::PromptTooLong,
            LlmErrorKind::RateLimit => AgentError::RateLimit,
            LlmErrorKind::OutputLimit => AgentError::MaxOutputTokens,
            _ => AgentError::StreamingError,
        };

        // 服务端给了 Retry-After 就听它的，比本地猜的退避准
        let server_delay = retry_after_secs(&err_str);

        match recovery_manager.handle_error(&agent_error, &recovery_context) {
            RecoveryAction::CompactAndRetry => {
                crate::utils::logging::append_debug_log_line(
                    "[RECOVERY] Attempting context compression and retry",
                );
                let before_tokens = recovery_context.current_tokens;
                let mut compact_result = self.compact_manager.compact(messages);
                if compact_result.was_compacted {
                    if let Err(error) = crate::agent::hooks::apply_compact_candidate(
                        &self.config,
                        "",
                        current_turn,
                        messages,
                        &mut compact_result,
                    )
                    .await
                    {
                        let reason = self.consume_hook_results(messages).err().unwrap_or(error);
                        return LlmResult::Error(AgentEvent::Error(reason));
                    }
                    // prompt-too-long 的 reactive 压缩同样会改写历史前缀。
                    self.note_compaction();
                    // 任何压缩（包括 prompt-too-long 的 reactive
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
                // 模式：注入 continue-where-you-left-off 提示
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
                if !self.try_configured_model_fallback(&err_str)
                    && !self.fallback_cooldown(&err_str).await
                {
                    return LlmResult::Error(AgentEvent::Done);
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
                if self.try_configured_model_fallback(&err_str) {
                    return LlmResult::Retry;
                }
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
                let completed = self
                    .wait_for_recovery(duration, |remaining| {
                        self.emit_retry_status(&format!(
                            "Rate limit hit — retrying in {}s",
                            remaining.as_secs_f64().ceil(),
                        ));
                    })
                    .await;
                if completed {
                    LlmResult::Retry
                } else {
                    LlmResult::Error(AgentEvent::Done)
                }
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

    /// 所有可恢复 provider 错误共用有界的配置回退链，不猜测模型或端点。
    fn try_configured_model_fallback(&mut self, err_str: &str) -> bool {
        if self.is_aborted() || !self.model_fallback.is_fallback_eligible_error(err_str) {
            return false;
        }
        loop {
            match self.model_fallback.try_fallback(&self.client.model) {
                crate::agent::model_fallback::FallbackDecision::Fallback {
                    model,
                    base_url,
                    ..
                } => {
                    if let Some(ref url) = base_url {
                        if url == &self.client.base_url {
                            continue;
                        }
                        self.client.set_base_url(url);
                    } else {
                        self.client.set_model(&model);
                    }
                    self.emit_fallback_event(err_str, &model, base_url.as_deref());
                    return true;
                }
                crate::agent::model_fallback::FallbackDecision::NoFallback => return false,
            }
        }
    }

    /// 退避、限流和回退冷却统一监听 token；仅有 flag 的调用方仍按秒检查。
    async fn wait_for_recovery(
        &self,
        duration: std::time::Duration,
        on_tick: impl FnMut(std::time::Duration),
    ) -> bool {
        if self.is_aborted() {
            return false;
        }
        let external_cancel = self.run_exit.abort_stream.clone();
        let run_exit = self.run_exit.clone();
        let is_subagent = self.config.subagent_type.is_some();
        let completed = tokio::select! {
            biased;
            _ = async {
                match &self.abort_token {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            } => false,
            _ = external_cancel.cancelled() => false,
            _ = async move {
                if !is_subagent { std::future::pending::<()>().await }
                else {
                    while !run_exit.pause_requested_or_stop() {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            } => false,
            completed = retry::wait_interruptible(duration, self.abort_flag.as_deref(), on_tick) => completed,
        };
        completed && !self.is_aborted()
    }

    /// 回退生效时通过 Trace 事件通知 UI（显示 fallback 提示）。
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
    async fn fallback_cooldown(&self, err_str: &str) -> bool {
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

        self.wait_for_recovery(std::time::Duration::from_secs(wait_secs), |remaining| {
            self.emit_retry_status(&format!(
                "Rate limit hit — retrying in {}s",
                remaining.as_secs_f64().ceil(),
            ));
        })
        .await
    }

    /// 用户是否按了中断。退避等待可能长达数十秒，期间必须能被打断，
    /// 否则 Ctrl+C 之后 UI 已经收手了，这里还在傻等。
    pub(crate) fn is_aborted(&self) -> bool {
        self.abort_token
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
            || self
                .abort_flag
                .as_ref()
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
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
        let key = crate::agent::loop_engineering::RetryBucket::Llm(kind);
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

        let completed = self
            .wait_for_recovery(std::time::Duration::from_millis(delay_ms), |remaining| {
                self.emit_retry_status(&retry::waiting_status(kind, attempt, remaining));
            })
            .await;
        if !completed {
            return Some(LlmResult::Error(AgentEvent::Done));
        }

        self.emit_retry_status(&retry::retrying_status(kind, attempt));
        Some(LlmResult::Retry)
    }
}

#[cfg(test)]
mod tests {
    use super::{context_pressure_tokens, parse_usage};
    use crate::types::StarMessage;
    use serde_json::json;

    #[test]
    fn context_pressure_uses_current_messages_after_compression() {
        let original = vec![StarMessage::user("x".repeat(4000))];
        let compressed = vec![StarMessage::user("Short continuation state")];
        assert!(context_pressure_tokens(&original, 0, 1000).is_some());
        assert!(context_pressure_tokens(&compressed, 0, 1000).is_none());
        assert!(context_pressure_tokens(&compressed, 950, 1000).is_some());
        assert!(context_pressure_tokens(&original, 0, 0).is_none());
    }

    #[test]
    fn context_pressure_threshold_counts_schema_and_handles_small_windows() {
        assert_eq!(context_pressure_tokens(&[], 900, 1000), None);
        assert_eq!(context_pressure_tokens(&[], 901, 1000), Some(901));
        assert_eq!(context_pressure_tokens(&[], 0, 1), None);
        assert_eq!(context_pressure_tokens(&[], 1, 1), Some(1));
        assert_eq!(
            context_pressure_tokens(&[], usize::MAX, 1000),
            Some(usize::MAX)
        );
    }

    async fn recovery_test_agent() -> (super::Agent, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let mut config = crate::core::config::Config::new(crate::core::config::ConfigParameters {
            target_dir: directory.path().to_owned(),
            cwd: directory.path().to_owned(),
            core_tools: Some(Vec::new()),
            mcp_enabled: Some(false),
            enable_agents: Some(false),
            ..Default::default()
        });
        config.initialize().await.unwrap();
        let client = crate::llm::client::StarClient::new(
            "local-key",
            Some("primary".into()),
            Some("http://127.0.0.1:9/v1".into()),
            Some(true),
            Some("local-test".into()),
        );
        (
            super::Agent::new(client, std::sync::Arc::new(config)),
            directory,
        )
    }

    #[tokio::test]
    async fn exhausted_stream_retries_use_only_configured_bounded_fallbacks() {
        use crate::agent::loop_engineering::{LoopState, RecoveryManager, RetryBucket};
        use crate::agent::model_fallback::{ModelFallbackConfig, ModelFallbackManager};
        use crate::llm::error_kind::LlmErrorKind;
        let (mut agent, _directory) = recovery_test_agent().await;
        for error in [
            "Stream idle timeout after 120.0s without a provider event",
            "Thinking timeout after 120.0s without usable content",
            "error decoding response body",
        ] {
            agent.client.set_model("primary");
            agent.model_fallback = ModelFallbackManager::with_config(ModelFallbackConfig {
                fallback_models: vec!["primary".into(), "backup".into()],
                ..Default::default()
            });
            let mut recovery = RecoveryManager::new(Vec::new());
            recovery.retry_counts.insert(
                RetryBucket::Llm(LlmErrorKind::classify(error)),
                crate::llm::retry::max_attempts(),
            );
            let mut state = LoopState::new(20);
            let mut messages = vec![crate::types::StarMessage::user("Keep existing work")];
            let result = agent
                .handle_llm_error(
                    error.into(),
                    &mut messages,
                    &mut recovery,
                    &mut state,
                    1,
                    100,
                    8000,
                )
                .await;
            assert!(matches!(result, super::LlmResult::Retry));
            assert_eq!(agent.client.model, "backup");
            let result = agent
                .handle_llm_error(
                    error.into(),
                    &mut messages,
                    &mut recovery,
                    &mut state,
                    2,
                    100,
                    8000,
                )
                .await;
            assert!(
                matches!(result, super::LlmResult::Error(crate::agent::messaging::AgentEvent::Error(ref text)) if text.contains(error))
            );
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].content.as_deref(), Some("Keep existing work"));
            assert!(!recovery.retry_counts.contains_key(&RetryBucket::Streaming));
        }
        agent.model_fallback = ModelFallbackManager::with_config(ModelFallbackConfig {
            fallback_models: vec!["must-not-use".into()],
            ..Default::default()
        });
        let mut recovery = RecoveryManager::new(Vec::new());
        let result = agent
            .handle_llm_error(
                "401 Unauthorized".into(),
                &mut vec![],
                &mut recovery,
                &mut LoopState::new(20),
                1,
                0,
                8000,
            )
            .await;
        assert!(matches!(result, super::LlmResult::Error(_)));
        assert_eq!(agent.model_fallback.retry_count(), 0);
    }

    #[tokio::test]
    async fn completed_provider_stream_resets_retries_but_truncation_does_not() {
        use crate::agent::loop_engineering::{LoopState, RecoveryManager, RetryBucket};
        use crate::agent::tool_routing::ToolSelection;
        use crate::llm::error_kind::LlmErrorKind;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut agent, _directory) = recovery_test_agent().await;
        for finish in ["stop", "length"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            agent
                .client
                .set_base_url(&format!("http://{}/v1", listener.local_addr().unwrap()));
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0, "request closed before its body arrived");
                    request.extend_from_slice(&buffer[..count]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let length = String::from_utf8_lossy(&request[..end])
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                let chunk = json!({
                    "id": "recovery-test", "object": "chat.completion.chunk", "model": "primary",
                    "choices": [{"index": 0, "delta": {"content": "Recovered"}, "finish_reason": finish}]
                });
                let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            });
            let selection = ToolSelection {
                tools: vec![],
                selected_names: Default::default(),
                rationale: String::new(),
                total_tools: 0,
            };
            let bucket = RetryBucket::Llm(LlmErrorKind::StreamTimeout);
            let tool_bucket = RetryBucket::ToolFailure("Edit".into());
            let mut recovery = RecoveryManager::new(vec![]);
            recovery.retry_counts.insert(bucket.clone(), 3);
            recovery.retry_counts.insert(tool_bucket.clone(), 2);
            let mut messages = vec![crate::types::StarMessage::user("hello")];
            let mut request_messages = messages.clone();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                agent.call_llm(
                    "hello",
                    &mut messages,
                    &mut request_messages,
                    &selection,
                    1,
                    &mut recovery,
                    &mut LoopState::new(20),
                ),
            )
            .await
            .expect("local provider stream must complete");
            server.await.unwrap();
            assert!(
                matches!(result, super::LlmResult::Success { ref content, was_truncated, .. }
                if content == "Recovered" && was_truncated == (finish == "length"))
            );
            assert_eq!(
                recovery.retry_counts.get(&bucket).copied(),
                (finish == "length").then_some(3)
            );
            assert_eq!(recovery.retry_counts.get(&tool_bucket), Some(&2));
        }
    }

    #[tokio::test]
    async fn token_cancellation_interrupts_retry_and_cooldown_without_false_errors() {
        use crate::agent::loop_engineering::{LoopState, RecoveryManager};
        use crate::agent::messaging::AgentEvent;
        let (mut agent, _directory) = recovery_test_agent().await;
        // Token may be cancelled independently of the flag (e.g. child task shutdown).
        agent.abort_flag = Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            false,
        )));
        let token = tokio_util::sync::CancellationToken::new();
        agent.abort_token = Some(token.clone());
        let wait = agent.wait_for_recovery(std::time::Duration::from_secs(60), |_| {});
        let cancel = async {
            tokio::task::yield_now().await;
            token.cancel();
        };
        let (completed, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(wait, cancel)
        })
        .await
        .expect("token must wake a recovery wait immediately");
        assert!(!completed);
        assert!(!agent.fallback_cooldown("429 retry-after: 60").await);
        for error in ["Stream idle timeout after 120.0s", "429 rate limit"] {
            let result = agent
                .handle_llm_error(
                    error.into(),
                    &mut vec![],
                    &mut RecoveryManager::new(Vec::new()),
                    &mut LoopState::new(20),
                    1,
                    0,
                    8000,
                )
                .await;
            assert!(matches!(result, super::LlmResult::Error(AgentEvent::Done)));
        }
    }

    #[test]
    fn reasoning_silence_ignores_invalid_override() {
        let idle = std::time::Duration::from_secs(120);
        for value in ["", "0", "-1", "invalid"] {
            assert_eq!(super::thinking_abort_grace(idle, Some(value)), idle);
        }
    }

    #[test]
    fn reasoning_silence_keeps_explicit_override() {
        let idle = std::time::Duration::from_secs(120);
        let grace = super::thinking_abort_grace(idle, Some("10"));
        assert_eq!(grace.as_secs(), 10);
    }

    #[test]
    fn reasoning_silence_uses_idle_timeout_by_default() {
        for seconds in [30, 120, 300] {
            let idle = std::time::Duration::from_secs(seconds);
            assert_eq!(super::thinking_abort_grace(idle, None), idle);
        }
    }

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

    /// 回归防线：思考中断必须由"流静默"驱动，不能由"正文为空且无工具调用"
    /// 或"思考预算耗尽"驱动 —— 后两者在长时间思考期间都是**正常状态**。
    ///
    /// 真实事故：一个需要深度思考的需求被分类成 Simple（预算 5000 token ≈
    /// 20k 字符），思考刚过预算就被判成 runaway loop，10s 宽限后整条流被杀，
    /// 用户看到 "Thinking timeout after 10.0s"。重试同样失败，最终放弃。
    ///
    /// 这里锁的是源码级不变量（`call_llm` 的中断路径无法在单测里跑起来）。
    /// 针字符串一律**运行时拼接**，否则断言会匹配到本测试自己的字面量，
    /// 变成永远通过的空检查。
    #[test]
    fn thinking_abort_is_gated_on_stream_silence_not_content_presence() {
        let src = include_str!("agent_llm.rs");
        let join = |parts: &[&str]| parts.join(" ");

        // 1. 中断条件必须读 `last_reasoning_at`（流静默），而不是
        //    `thinking_limit_reached_at`（预算耗尽时刻）。
        assert!(
            src.contains(&join(&["last.elapsed()", ">=", "thinking_abort_grace"])),
            "abort must be driven by reasoning silence"
        );
        assert!(
            !src.contains(&join(&["limit_at.elapsed()", ">=", "thinking_abort_grace"])),
            "abort must not be driven by the budget-exhaustion timestamp"
        );

        // 2. 每个 reasoning 增量都必须刷新存活时间戳 —— 且刷新必须发生在
        //    预算判断之外，否则预算耗尽后模型仍在思考，却因不再刷新而被误判
        //    成静默（这正是旧实现杀掉深度思考的直接原因）。
        let refresh = join(&["last_reasoning_at", "=", "Some(now);"]);
        assert!(
            src.contains(&refresh),
            "every reasoning delta must refresh the liveness timestamp"
        );
        // 存活刷新不得被 `&& !thinking_limit_reached` 挡住。
        let guarded = join(&["&&", "!thinking_limit_reached", "{", "//", "Refresh"]);
        assert!(
            !src.contains(&guarded),
            "liveness refresh must not be skipped once the display budget is exhausted"
        );

        // 3. 预算耗尽只做展示抑制，不得与中断绑定。
        assert!(
            src.contains("display budget reached"),
            "budget exhaustion must be reported as display suppression"
        );
    }

    #[test]
    fn tool_call_delta_rejects_out_of_range_index_without_oom() {
        use super::{apply_tool_call_delta, MAX_STREAMED_TOOL_CALLS};
        let mut tool_calls = Vec::new();
        // 超大 index 不得触发扩容循环（旧实现会 OOM）。
        apply_tool_call_delta(
            &mut tool_calls,
            &serde_json::json!({
                "index": u64::MAX,
                "function": {"name": "Bash", "arguments": "{}"}
            }),
        );
        assert!(tool_calls.is_empty());
        // 边界：cap - 1 合法，cap 本身越界。
        apply_tool_call_delta(
            &mut tool_calls,
            &serde_json::json!({
                "index": MAX_STREAMED_TOOL_CALLS - 1,
                "id": "call-last",
                "function": {"name": "Read", "arguments": "{\"file_path\":\"a\"}"}
            }),
        );
        assert_eq!(tool_calls.len(), MAX_STREAMED_TOOL_CALLS);
        assert_eq!(tool_calls[MAX_STREAMED_TOOL_CALLS - 1].id, "call-last");
        assert_eq!(
            tool_calls[MAX_STREAMED_TOOL_CALLS - 1].function.name,
            "Read"
        );
        apply_tool_call_delta(
            &mut tool_calls,
            &serde_json::json!({
                "index": MAX_STREAMED_TOOL_CALLS,
                "function": {"name": "Bash"}
            }),
        );
        assert_eq!(tool_calls.len(), MAX_STREAMED_TOOL_CALLS);
    }

    #[test]
    fn tool_call_delta_preserves_indexed_accumulation_semantics() {
        use super::apply_tool_call_delta;
        let mut tool_calls = Vec::new();
        apply_tool_call_delta(
            &mut tool_calls,
            &serde_json::json!({
                "index": 0,
                "id": "call-1",
                "function": {"name": "Bash", "arguments": "{\"command\":\"e"}
            }),
        );
        apply_tool_call_delta(
            &mut tool_calls,
            &serde_json::json!({
                "index": 1,
                "id": "call-2",
                "function": {"name": "Read", "arguments": "{}"}
            }),
        );
        apply_tool_call_delta(
            &mut tool_calls,
            &serde_json::json!({
                "index": 0,
                "function": {"arguments": "cho hi\"}"}
            }),
        );
        assert_eq!(tool_calls.len(), 2);
        assert_eq!(tool_calls[0].id, "call-1");
        assert_eq!(tool_calls[0].function.name, "Bash");
        assert_eq!(
            tool_calls[0].function.arguments,
            "{\"command\":\"echo hi\"}"
        );
        assert_eq!(tool_calls[1].id, "call-2");
    }
}

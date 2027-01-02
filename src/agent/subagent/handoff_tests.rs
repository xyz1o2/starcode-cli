//! 主会话 ↔ 子代理任务边界、可靠交接与生命周期故障注入测试。
//!
//! 全部使用本机 127.0.0.1 模拟 OpenAI 兼容 SSE 端点与独立临时目录：
//! - 不调用任何真实模型或远端业务服务；
//! - 不读写真实用户配置（通过 `STAR_CONFIG_DIR` 临时重定向并在 Drop 恢复）；
//! - 断言 main 的真实会话上下文 / 工具结果收到可验收交接包，而不是只看子面板日志。

use super::notification::{
    NotificationQueue, NotificationStatus, NotificationUsage, TaskNotification,
};
use super::runner::{AsyncSubagentRunner, StarAgentRunner};
use crate::core::agents::{HandoffStatus, SubAgentRequest, SubagentType};
use crate::core::config::{Config, ConfigParameters};
use crate::core::tools::tools::BaseDeclarativeTool;
use crate::llm::client::StarClient;
use crate::types::StarMessage;
use futures::StreamExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

/// 隔离全局配置目录（仅测试进程内串行使用），避免本机 `~/.star` 的插件/Hook 配置干扰模型循环。
struct GlobalConfigGuard {
    dir: tempfile::TempDir,
    previous: Option<std::ffi::OsString>,
}

impl GlobalConfigGuard {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("STAR_CONFIG_DIR");
        std::env::set_var("STAR_CONFIG_DIR", dir.path());
        Self { dir, previous }
    }
}

impl Drop for GlobalConfigGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(val) => std::env::set_var("STAR_CONFIG_DIR", val),
            None => std::env::remove_var("STAR_CONFIG_DIR"),
        }
        let _ = self.dir.path();
    }
}

fn sse_text(text: &str) -> String {
    let frame = serde_json::json!({
        "object": "chat.completion.chunk",
        "choices": [{"index": 0, "delta": {"content": text}}],
    });
    format!(
        "data: {}\n\ndata: {{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n",
        frame
    )
}

fn sse_tool_calls(calls: &[(&str, &str)]) -> String {
    let items: Vec<String> = calls
        .iter()
        .enumerate()
        .map(|(i, (name, args))| {
            format!(
                "{{\"index\":{i},\"id\":\"call_{i}_{}\",\"type\":\"function\",\"function\":{{\"name\":\"{}\",\"arguments\":{}}}}}",
                uuid::Uuid::new_v4().simple(),
                name,
                serde_json::to_string(args).unwrap()
            )
        })
        .collect();
    let frame = format!(
        "{{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{}]}}}}]}}",
        items.join(",")
    );
    format!(
        "data: {frame}\n\ndata: {{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
    )
}

fn sse_with_partial_then_error(partial_text: &str, err_body: &str) -> Vec<u8> {
    let frame = sse_text(partial_text);
    // 只保留第一段 data 帧（去掉结束帧和 DONE），模拟回答到一半断流/出错。
    let partial_delta = frame.split("\n\n").next().unwrap_or("").to_string() + "\n\n";
    format!("{partial_delta}data: {{\"error\": {err_body}}}\n\n").into_bytes()
}

enum MockStep {
    Text(String),
    ToolCalls(Vec<(&'static str, &'static str)>),
    /// 收到请求后挂起（不发送响应头或正文），直到客户端取消连接或超时释放。
    HangUntilDisconnect,
    /// 模拟流式中途断流并发送非终止错误（触发有界退避后 LlmResult::Retry）。
    MidStreamError(String),
    HttpError(u16, String),
}

struct MockProvider {
    endpoint: String,
    stream_requests: Arc<AtomicUsize>,
    non_stream_requests: Arc<AtomicUsize>,
    seen_bodies: Arc<Mutex<Vec<serde_json::Value>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockProvider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockProvider {
    async fn start(steps: Vec<MockStep>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let stream_requests = Arc::new(AtomicUsize::new(0));
        let non_stream_requests = Arc::new(AtomicUsize::new(0));
        let seen_bodies = Arc::new(Mutex::new(Vec::new()));
        let steps = Arc::new(Mutex::new(std::collections::VecDeque::from(steps)));

        let sr = stream_requests.clone();
        let nsr = non_stream_requests.clone();
        let sb = seen_bodies.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let steps = steps.clone();
                let sr = sr.clone();
                let nsr = nsr.clone();
                let sb = sb.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 8192];
                    let body_value = loop {
                        let count = match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        request.extend_from_slice(&buf[..count]);
                        if request.len() > 16 * 1024 * 1024 {
                            return;
                        }
                        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&request[..end]);
                            let length = headers
                                .lines()
                                .find_map(|line| {
                                    let (key, value) = line.split_once(':')?;
                                    key.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            if request.len() >= end + 4 + length {
                                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(
                                    &request[end + 4..end + 4 + length],
                                ) {
                                    break value;
                                }
                                return;
                            }
                        }
                    };

                    if body_value.get("stream").and_then(|v| v.as_bool()) != Some(true) {
                        nsr.fetch_add(1, Ordering::SeqCst);
                        let completion = serde_json::json!({
                            "id": "non-stream-unexpected",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "local-model",
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": "Non-stream fallback reply"}, "finish_reason": "stop"}],
                            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            completion.len(), completion
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                        return;
                    }

                    sr.fetch_add(1, Ordering::SeqCst);
                    sb.lock().await.push(body_value.clone());

                    let step = steps.lock().await.pop_front();
                    let Some(step) = step else {
                        // 脚本耗尽后默认给一个简短文本回复，避免测试进程死等。
                        let body = sse_text("mock script exhausted — default reply");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                        return;
                    };

                    match step {
                        MockStep::Text(text) => {
                            let body = sse_text(&text);
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        }
                        MockStep::ToolCalls(calls) => {
                            let body = sse_tool_calls(&calls);
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        }
                        MockStep::MidStreamError(partial) => {
                            let payload = sse_with_partial_then_error(
                                &partial,
                                r#"{"message":"upstream stream broke","type":"server_error","code":"internal_error"}"#,
                            );
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            let mut bytes = header.into_bytes();
                            bytes.extend(payload);
                            let _ = socket.write_all(&bytes).await;
                            let _ = socket.shutdown().await;
                        }
                        MockStep::HttpError(code, body) => {
                            let reason = match code {
                                400 => "Bad Request",
                                429 => "Too Many Requests",
                                503 => "Service Unavailable",
                                _ => "Error",
                            };
                            let resp = format!(
                                "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        }
                        MockStep::HangUntilDisconnect => {
                            // 挂起直到客户端关闭连接（取消 / 超时 / abort_stream 触发 drop 上游流）。
                            let mut scratch = [0u8; 256];
                            let _ = tokio::time::timeout(Duration::from_secs(15), async {
                                loop {
                                    match socket.read(&mut scratch).await {
                                        Ok(0) | Err(_) => break,
                                        Ok(_) => continue,
                                    }
                                }
                            })
                            .await;
                        }
                    }
                });
            }
        });

        Self {
            endpoint,
            stream_requests,
            non_stream_requests,
            seen_bodies,
            task,
        }
    }

    fn client(&self, model: &str) -> StarClient {
        StarClient::new(
            "local-test-key",
            Some(model.to_string()),
            Some(self.endpoint.clone()),
            Some(true),
            Some("local-test".to_string()),
        )
    }

    async fn stream_count(&self) -> usize {
        self.stream_requests.load(Ordering::SeqCst)
    }

    async fn non_stream_count(&self) -> usize {
        self.non_stream_requests.load(Ordering::SeqCst)
    }

    async fn bodies(&self) -> Vec<serde_json::Value> {
        self.seen_bodies.lock().await.clone()
    }

    async fn wait_for_streams(&self, at_least: usize, timeout: Duration) -> bool {
        let start = tokio::time::Instant::now();
        while start.elapsed() < timeout {
            if self.stream_count().await >= at_least {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }
}

async fn make_config(root: &Path, core_tools: Option<Vec<String>>) -> Arc<Config> {
    make_config_with_mode(
        root,
        core_tools,
        crate::core::policy::types::ApprovalMode::BypassPermissions,
    )
    .await
}

async fn make_config_with_mode(
    root: &Path,
    core_tools: Option<Vec<String>>,
    mode: crate::core::policy::types::ApprovalMode,
) -> Arc<Config> {
    let mut config = Config::new(ConfigParameters {
        target_dir: root.to_path_buf(),
        cwd: root.to_path_buf(),
        core_tools,
        mcp_enabled: Some(false),
        enable_agents: Some(false),
        max_session_turns: Some(40),
        ..Default::default()
    });
    let _ = mode;
    config.initialize().await.unwrap();
    let bus = config.runtime_message_bus().unwrap();
    bus.set_approval_mode(mode).await;
    Arc::new(config)
}

fn find_tool_message_containing<'a>(
    messages: &'a [StarMessage],
    needle: &str,
) -> Option<&'a StarMessage> {
    messages
        .iter()
        .find(|m| m.role == "tool" && m.content.as_deref().is_some_and(|c| c.contains(needle)))
}

async fn drain_star_stream(
    agent: &mut crate::agent::StarAgent,
    text: &str,
) -> Vec<crate::types::StreamingChunk> {
    let mut out = Vec::new();
    let stream = agent
        .process_user_input_stream(crate::types::UserInput::from(text.to_string()))
        .await
        .expect("create star stream");
    tokio::pin!(stream);
    let fut = async {
        while let Some(item) = stream.next().await {
            match item {
                Ok(chunk) => out.push(chunk),
                Err(e) => panic!("star stream Err: {e}"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(45), fut)
        .await
        .expect("drain star stream timed out");
    out
}

// ────────────────────────────────────────────────────────────────────────────
// 1. Max turns 有 partial / 无 partial：经真实 main 循环进入 tool_result 与 provider 请求
// ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn max_turns_with_partial_summary_reaches_main_tool_result_and_next_provider_request() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.rs"),
        "pub fn alpha() -> u32 { 42 } // EVIDENCE_ALPHA",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("b.rs"),
        "pub fn beta() -> u32 { 99 } // EVIDENCE_BETA",
    )
    .unwrap();

    run_main_with_child_provider(
        dir.path(),
        vec![
            // main turn 1: launch sync Explorer (max_rounds=4)
            MainStep::ToolCalls(vec![("Agent", r#"{"description":"trace alpha beta","prompt":"Locate alpha and beta in a.rs/b.rs","subagent_type":"explorer","background":false,"max_rounds":4}"#)]),
            // main turn 2: 在收到工具结果后给出收敛回答（断言在 DynamicTool 脚本闭包外检查请求体）
            MainStep::Text("Main report: alpha verified in a.rs; beta remains unverified after child turn-limit exhaustion.".to_string()),
        ],
        vec![
            ChildStep::ToolCalls(vec![("Read", r#"{"file_path":"a.rs"}"#)]),
            ChildStep::ToolCalls(vec![("Read", r#"{"file_path":"b.rs"}"#)]),
            ChildStep::ToolCalls(vec![("Read", r#"{"file_path":"a.rs","limit":5}"#)]),
            ChildStep::Text("Located alpha in a.rs (EVIDENCE_ALPHA); beta integration remains unverified.".to_string()),
        ],
        |main_agent, bodies, session_messages| {
            // main 上下文（session_messages）必须包含子代理 tool_result 状态包。
            let tool_msg = find_tool_message_containing(session_messages, "## SubAgent Handoff")
                .expect("main session context must contain subagent handoff tool result");
            let content = tool_msg.content.as_deref().unwrap_or("");
            // 预算/轮数用尽但已有实质结果（读过文件）→ 部分完成（partial），不再判 max_turns 失败。
            assert!(content.contains("partial"), "{content}");
            assert!(content.contains("is this completed? false"), "{content}");
            assert!(content.contains("Located alpha in a.rs"), "{content}");
            assert!(content.contains("EVIDENCE_ALPHA"), "tool evidence preserved: {content}");

            // main 下一次发往 provider 的请求体中必须包含这份交接内容（模型真正看得到）。
            assert!(bodies.len() >= 5, "expected 1 main + 4 child + 1 main = 6 requests, got {}", bodies.len());
            let last_body = &bodies[bodies.len() - 1];
            let last_json = last_body.to_string();
            assert!(last_json.contains("Max turns reached"), "provider request must contain Max turns handoff: {last_json}");
            assert!(last_json.contains("Located alpha in a.rs"), "provider request must contain partial text");

            // 主代理自身没有把子代理的未完成当成自己的失败；main 正常完成并产出收敛文本。
            let (messages, _) = main_agent.session_context_snapshot();
            let last_assistant = messages.iter().rev().find(|m| m.role == "assistant").unwrap();
            assert!(last_assistant.content.as_deref().unwrap_or("").contains("Main report:"));
        },
    )
    .await;
}

#[tokio::test]
async fn max_turns_without_partial_and_final_summary_retry_explicitly_report_no_conclusion() {
    // A. 末轮模型仍请求工具 -> `final summary requested unavailable tools`，且无 final text。
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("x.rs"),
        "pub fn x() {} // NO_PARTIAL_EVIDENCE",
    )
    .unwrap();

    // B. 末轮流式请求中途断流 -> backoff_retry -> LlmResult::Retry ->
    // `final summary could not complete within the turn budget`（owner 原始报错文案）。
    let provider = MockProvider::start(vec![
        MockStep::ToolCalls(vec![("Read", r#"{"file_path":"x.rs"}"#)]),
        MockStep::ToolCalls(vec![("Read", r#"{"file_path":"x.rs","limit":1}"#)]),
        // 3 turns max -> turn 3 是 final summary turn：发出部分文本后断流。
        MockStep::MidStreamError("Half-written summary about x.rs only".to_string()),
        // 退避后重试（max_attempts 默认 3，消耗 1 次退避重试）：也立刻断流。
        MockStep::MidStreamError(String::new()),
        MockStep::MidStreamError(String::new()),
        MockStep::MidStreamError(String::new()),
        MockStep::MidStreamError(String::new()),
    ])
    .await;

    let config = make_config(dir.path(), Some(vec!["Read".to_string()])).await;
    let runner = StarAgentRunner::new(provider.client("child-model"), config.clone());
    let request = SubAgentRequest::new("Inspect x.rs only")
        .with_subagent_type(SubagentType::Explorer)
        .with_max_rounds(3)
        .with_identity("agent-no-partial-maxturns");
    let err = runner.run_with_progress(request, None).await.unwrap_err();
    let h = err.handoff.as_ref().unwrap();
    // 轮数用尽但已有工具证据（Read x.rs）→ 部分完成（partial），不再判 MaxTurns 失败。
    assert_eq!(h.status, HandoffStatus::Partial, "reason: {}", h.reason);
    let rendered = h.render_for_main();
    assert!(rendered.contains("Max turns reached"), "{rendered}");
    assert!(rendered.contains("is this completed? false"), "{rendered}");

    // 单独精确测试 `LlmResult::Retry` 对应的 finish_budget_summary 分支文案：
    // 通过真实 run_agentic_loop 在末轮连续 4 次流错误、且第 4 次耗尽重试时返回 LlmResult::Error 或 Retry。
    // 用直接调用循环（Agent::finish_budget_summary 已通过单元测试覆盖三种分支）断言 Retry 文案：
    let loop_test = tokio::time::timeout(Duration::from_secs(20), async {
        let provider2 = MockProvider::start(vec![
            MockStep::ToolCalls(vec![("Read", r#"{"file_path":"x.rs"}"#)]),
            MockStep::ToolCalls(vec![("Read", r#"{"file_path":"x.rs","limit":2}"#)]),
            // turn 3 是 final summary turn。compact/context 不触发，用 Retry-After: 0 之外的普通 ServerError？
            // backoff_retry 在重试次数未用尽时返回 Retry；第一次末轮请求就 Retry 即产生 LlmResult::Retry。
            // 设置 STAR_MAX_RETRIES=0 时不返回 Retry；默认 3 时第一次失败即 backoff_retry 返回 LlmResult::Retry。
            MockStep::HttpError(
                503,
                r#"{"error":{"message":"overloaded upstream","type":"server_error"}}"#.to_string(),
            ),
        ])
        .await;
        let runner2 = StarAgentRunner::new(provider2.client("child-model"), config.clone());
        let r = SubAgentRequest::new("Inspect x.rs")
            .with_subagent_type(SubagentType::Explorer)
            .with_max_rounds(3)
            .with_identity("agent-retry-exhausted");
        let err2 = runner2.run(r).await.unwrap_err();
        let h2 = err2.handoff.unwrap();
        // 有工具证据（Read x.rs）但无最终正文 → 部分完成，不是 MaxTurns 失败。
        assert_eq!(h2.status, HandoffStatus::Partial);
        assert!(
            h2.reason
                .contains("final summary could not complete within the turn budget"),
            "exact reason must be preserved: {}",
            h2.reason
        );
        // 没有任何部分正文：必须明确说“未完成、无可验收结论”，不能编造成功。
        assert!(
            h2.partial_result.is_empty(),
            "partial_result must be empty: {}",
            h2.partial_result
        );
        let text = h2.render_for_main();
        assert!(
            text.contains("task did not produce an acceptable conclusion"),
            "{text}"
        );
        assert!(text.contains("do NOT treat it as success"), "{text}");
        // 工具结果证据（第 1 轮 Read x.rs）仍保留在 handoff 中。
        assert!(
            h2.evidence
                .iter()
                .any(|e| e.contains("NO_PARTIAL_EVIDENCE")),
            "{:?}",
            h2.evidence
        );
    })
    .await;
    loop_test.expect("retry-exhaustion max-turns scenario timed out");
}

// ────────────────────────────────────────────────────────────────────────────
// 多路复用 MockProvider（按请求是否包含子代理首条输入区分 main 与 child）
// ────────────────────────────────────────────────────────────────────────────

enum MainStep {
    Text(String),
    ToolCalls(Vec<(&'static str, &'static str)>),
}

enum ChildStep {
    Text(String),
    ToolCalls(Vec<(&'static str, &'static str)>),
}

/// 启动一个区分 main / child 请求的本地 HTTP 服务，跑真实 `StarAgent`（含 AgentTool 同步/后台路径），
/// 收集 main 的 session 消息与所有 provider 请求体，并在 main 回合结束后回调断言。
async fn run_main_with_child_provider<F>(
    root: &Path,
    main_script: Vec<MainStep>,
    child_script: Vec<ChildStep>,
    verify: F,
) -> Vec<crate::types::StreamingChunk>
where
    F: FnOnce(&crate::agent::StarAgent, &[serde_json::Value], &[StarMessage]),
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let main_steps = Arc::new(Mutex::new(std::collections::VecDeque::from(main_script)));
    let child_steps = Arc::new(Mutex::new(std::collections::VecDeque::from(child_script)));
    let bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let child_identity_text = "## Subagent execution";

    let srv_main = main_steps.clone();
    let srv_child = child_steps.clone();
    let srv_bodies = bodies.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let srv_main = srv_main.clone();
            let srv_child = srv_child.clone();
            let srv_bodies = srv_bodies.clone();
            let conn_bodies = srv_bodies.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 8192];
                let body_value = loop {
                    let count = match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    request.extend_from_slice(&buf[..count]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]);
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(
                                &request[end + 4..end + 4 + length],
                            ) {
                                break v;
                            }
                            return;
                        }
                    }
                };
                if body_value.get("stream").and_then(|v| v.as_bool()) != Some(true) {
                    let completion = serde_json::json!({"id":"nonstream","object":"chat.completion","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":""},"finish_reason":"stop"}]}).to_string();
                    let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{completion}", completion.len()).as_bytes()).await;
                    return;
                }
                let is_child = body_value["messages"]
                    .as_array()
                    .map(|arr| {
                        arr.iter().any(|m| {
                            m["content"]
                                .as_str()
                                .is_some_and(|s| s.contains("## Subagent execution"))
                        })
                    })
                    .unwrap_or(false);
                conn_bodies.lock().await.push(body_value.clone());

                if is_child {
                    let step = srv_child.lock().await.pop_front();
                    let body = match step {
                        Some(ChildStep::Text(t)) => sse_text(&t),
                        Some(ChildStep::ToolCalls(calls)) => {
                            let refs: Vec<(&str, &str)> = calls;
                            sse_tool_calls(&refs)
                        }
                        None => sse_text("child fallback done"),
                    };
                    let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                } else {
                    let _ = child_identity_text;
                    let step = srv_main.lock().await.pop_front();
                    let body = match step {
                        Some(MainStep::Text(t)) => sse_text(&t),
                        Some(MainStep::ToolCalls(calls)) => {
                            let refs: Vec<(&str, &str)> = calls;
                            sse_tool_calls(&refs)
                        }
                        None => sse_text("main fallback done"),
                    };
                    let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                }
            });
        }
    });

    struct AbortOnDrop(tokio::task::AbortHandle);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _srv_guard = AbortOnDrop(server.abort_handle());

    let config = make_config(root, None).await;
    let client = StarClient::new(
        "local-key",
        Some("main-model".to_string()),
        Some(endpoint),
        Some(true),
        Some("local-test".to_string()),
    );
    let mut main_agent = crate::agent::StarAgent::new_with_provider(
        "local-key",
        Some("main-model".to_string()),
        Some(client.base_url.clone()),
        None,
        Some(true),
        Some(config.clone()),
        Some("local-test".to_string()),
    )
    .await
    .unwrap();

    let chunks = tokio::time::timeout(
        Duration::from_secs(45),
        drain_star_stream(
            &mut main_agent,
            "Investigate alpha in a.rs with an Explore subagent, then report to me.",
        ),
    )
    .await
    .expect("main turn timed out");

    let (session_messages, _) = main_agent.session_context_snapshot();
    let all_bodies = bodies.lock().await.clone();
    verify(&main_agent, &all_bodies, &session_messages);
    chunks
}

// ────────────────────────────────────────────────────────────────────────────
// 2. 后台 Explore Max turns：`<task-notification>` 真实注入 main 上下文、只注入一次、main 继续收敛
// ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn background_explorer_max_turns_delivers_task_notification_to_main_and_main_converges() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("mod_a.rs"),
        "pub const RETRY_MARK: &str = \"BG_PARTIAL_EVIDENCE\";",
    )
    .unwrap();

    let chunks = run_main_with_child_provider(
        dir.path(),
        vec![
            // 省略 background：验证 Explorer 默认后台路由仍然保留，且 main 会等待其终态通知再收束。
            MainStep::ToolCalls(vec![("Agent", r#"{"description":"trace retry marker","prompt":"Locate RETRY_MARK in mod_a.rs only; return file:line","subagent_type":"explorer","max_rounds":4}"#)]),
            // 当后台子代理还在跑时 main 若先说 Done，run_agentic_loop 必须等待子代理终态。
            MainStep::Text("Waiting for subagent notification before answering.".to_string()),
            // 收到 task-notification 后 main 给出真实收敛答复。
            MainStep::Text("Converged: retry marker located at mod_a.rs:1; full audit unfinished due to subagent Max turns.".to_string()),
        ],
        vec![
            ChildStep::ToolCalls(vec![("Grep", r#"{"pattern":"RETRY_MARK","path":"mod_a.rs"}"#)]),
            ChildStep::ToolCalls(vec![("Read", r#"{"file_path":"mod_a.rs"}"#)]),
            ChildStep::ToolCalls(vec![("Grep", r#"{"pattern":"retry","path":"mod_a.rs"}"#)]),
            ChildStep::Text("Found RETRY_MARK at mod_a.rs:1 (BG_PARTIAL_EVIDENCE); remaining files unchecked.".to_string()),
        ],
        |main_agent, bodies, session_messages| {
            // main 会话上下文必须收到 <task-notification>，且只收到一次。
            let notifications: Vec<&StarMessage> = session_messages
                .iter()
                .filter(|m| {
                    m.role == "user"
                        && m.content.as_deref().is_some_and(|c| c.contains("<task-notification>"))
                })
                .collect();
            assert_eq!(notifications.len(), 1, "exactly one task-notification must be in main context: {session_messages:?}");
            let xml = notifications[0].content.as_deref().unwrap();
            // 轮数用尽但已有工具证据（Grep/Read）→ 部分完成（partial）。
            assert!(xml.contains("<status>partial</status>"), "{xml}");
            assert!(xml.contains("Max turns reached"), "{xml}");
            assert!(xml.contains("Found RETRY_MARK at mod_a.rs:1"), "{xml}");

            // 发往 provider 的请求体中必须包含 task-notification（不只是子代理 UI 日志里有）。
            let saw_in_provider = bodies.iter().any(|body| {
                body["messages"]
                    .as_array()
                    .map(|arr| arr.iter().any(|m| m["content"].as_str().is_some_and(|c| c.contains("<task-notification>") && c.contains("<status>partial</status>"))))
                    .unwrap_or(false)
            });
            assert!(saw_in_provider, "provider request messages must carry <task-notification>");

            let (msgs, _) = main_agent.session_context_snapshot();
            let last_assistant = msgs.iter().rev().find(|m| m.role == "assistant").unwrap();
            assert!(last_assistant.content.as_deref().unwrap_or("").contains("Converged:"));
        },
    )
    .await;

    // 真实 main 消费出来的 chunk 必须在主 UI 提供可定位的失败入口，不只是模型上下文。
    use crate::runtime::messages::{AgentRequest, StreamMessage};
    use crate::types::{AgentTaskStatus, AgentTaskUpdatePayload};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut state = crate::ui::state::ChatState::test_fixture();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<StreamMessage>(100);
    let (agent_tx, mut requests) = tokio::sync::mpsc::channel::<AgentRequest>(100);
    for chunk in chunks {
        crate::runtime::stream_chunks::handle_stream_chunk(&tx, 1, chunk).await;
        while let Ok(message) = rx.try_recv() {
            crate::ui::services::stream::handle_stream_update(&mut state, message, &agent_tx)
                .await
                .unwrap();
        }
    }
    let failed_id = state
        .active_agent_tasks
        .values()
        .find(|t| t.status == AgentTaskStatus::Failed && t.handoff_summary.is_some())
        .expect("main notification must create a failed handoff entry")
        .task_id
        .clone();
    let card_idx = state.active_agent_tasks[&failed_id].entry_idx;
    let before = state.chat_history.len();
    let replay = crate::types::StreamingChunk::agent_task_update(
        AgentTaskUpdatePayload::new(&failed_id, "Explore")
            .with_async(true)
            .with_status(AgentTaskStatus::Background),
    );
    crate::runtime::stream_chunks::handle_stream_chunk(&tx, 1, replay).await;
    crate::ui::services::stream::handle_stream_update(
        &mut state,
        rx.recv().await.unwrap(),
        &agent_tx,
    )
    .await
    .unwrap();
    assert_eq!(
        state.chat_history.len(),
        before,
        "late progress cannot create a second card"
    );
    assert_eq!(
        state.active_agent_tasks[&failed_id].status,
        AgentTaskStatus::Failed
    );

    // 同组仍有运行成员时，组卡优先打开运行成员；选择器必须能单独选择失败成员。
    let running = "still-running";
    let mut info = state.active_agent_tasks[&failed_id].clone();
    info.task_id = running.into();
    info.status = AgentTaskStatus::Background;
    info.handoff_summary = None;
    info.finished_at = None;
    state.active_agent_tasks.insert(running.into(), info);
    state.chat_history[card_idx] =
        crate::types::ChatEntry::agent_group(vec![failed_id.clone(), running.into()]);
    assert!(state.open_agent_view_from_entry(card_idx));
    assert_eq!(state.viewing_agent_task_id.as_deref(), Some(running));
    state.exit_teammate_view();
    let rows = state.background_agent_rows();
    assert_eq!(rows.iter().filter(|t| t.task_id == failed_id).count(), 1);
    let row = rows.iter().position(|t| t.task_id == failed_id).unwrap() + 1;
    state.bg_agent_selection = Some(row);
    let selector = crate::ui::components::bg_agent_selector::render_selector(&state, 160);
    let selector_text: String = selector
        .iter()
        .flat_map(|l| &l.spans)
        .map(|s| s.content.as_ref())
        .collect();
    assert!(selector_text.contains("Enter findings"), "{selector_text}");
    crate::ui::events::input::handle_key_event(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &agent_tx,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        state.viewing_agent_task_id.as_deref(),
        Some(failed_id.as_str())
    );
    let rendered = crate::ui::components::chat_history::render_chat_lines(&mut state, 120);
    let text: String = rendered
        .iter()
        .flat_map(|l| &l.spans)
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        text.contains("Max turns reached")
            && text.contains("BG_PARTIAL_EVIDENCE")
            && text.contains("Unfinished"),
        "{text}"
    );
    assert!(
        requests.try_recv().is_err(),
        "viewing results must not send model work"
    );
}

// ────────────────────────────────────────────────────────────────────────────
// 3. 墙钟超时：保留已收集证据并交付 Timeout 状态包，不伪装取消也不无限等待
// ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn wall_clock_timeout_preserves_partial_tool_evidence_and_delivers_timeout_handoff() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("cfg.rs"),
        "// TIMEOUT_EVIDENCE_LINE_1\npub const X: u8 = 1;",
    )
    .unwrap();

    let provider = MockProvider::start(vec![
        MockStep::ToolCalls(vec![("Read", r#"{"file_path":"cfg.rs"}"#)]),
        MockStep::HangUntilDisconnect,
        MockStep::HangUntilDisconnect,
    ])
    .await;
    let config = make_config(dir.path(), Some(vec!["Read".to_string()])).await;
    let runner = StarAgentRunner::new(provider.client("child-model"), config.clone());
    let mut request = SubAgentRequest::new("Read cfg.rs then inspect all sibling configs")
        .with_subagent_type(SubagentType::Explorer)
        .with_max_rounds(20)
        .with_identity("agent-timeout-handoff");
    request.time_budget_secs = Some(2);

    let start = std::time::Instant::now();
    let err = tokio::time::timeout(Duration::from_secs(20), runner.run(request))
        .await
        .expect("runner must respect wall-clock budget")
        .expect_err("timeout must be an Err status, never Completed");
    assert!(start.elapsed() < Duration::from_secs(15));
    let h = err.handoff.expect("timeout carries handoff");
    // 超时但已有工具证据（Read cfg.rs）→ 部分完成（partial），不再判 Timeout 失败。
    assert_eq!(h.status, HandoffStatus::Partial, "reason: {}", h.reason);
    assert!(h.reason.contains("Time budget exceeded"), "{}", h.reason);
    assert!(
        h.evidence
            .iter()
            .any(|e| e.contains("TIMEOUT_EVIDENCE_LINE_1")),
        "turn 1 tool evidence must survive timeout: {:?}",
        h.evidence
    );
    let rendered = h.render_for_main();
    assert!(rendered.contains("timeout"));
    assert!(rendered.contains("TIMEOUT_EVIDENCE_LINE_1"));

    // 超时后没有继续发出新的 provider 请求（后台 watchdog 已停止）。
    let count_after = provider.stream_count().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(provider.stream_count().await, count_after);
}

// ────────────────────────────────────────────────────────────────────────────
// 4. 暂停/继续：安全边界确认、不谎报已暂停、继续不重置预算且不双跑、不重复已做工具
// ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn pause_saves_checkpoint_rejects_new_work_and_resume_keeps_budget_and_evidence() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("step1.rs"),
        "pub fn step1() {} // STEP1_EVIDENCE",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("step2.rs"),
        "pub fn step2() {} // STEP2_EVIDENCE",
    )
    .unwrap();

    let provider = MockProvider::start(vec![
        // Turn 1: Read step1.rs
        MockStep::ToolCalls(vec![("Read", r#"{"file_path":"step1.rs"}"#)]),
        // Turn 2: 挂起（模拟正在进行的长模型请求），等待暂停请求打断并确认。
        MockStep::HangUntilDisconnect,
        // 续派后：只返回剩余缺口的增量结论，验证它看得到 step1.rs 的原始证据。
        MockStep::Text("Resume delta: step2 remains unverified in this pass; step1 confirmed from prior evidence.".to_string()),
        MockStep::Text("Unexpected extra turn should not be reached after budget exhausted".to_string()),
        MockStep::Text("Unexpected extra turn 2".to_string()),
    ])
    .await;

    let config = make_config(
        dir.path(),
        Some(vec![
            "Read".to_string(),
            "Grep".to_string(),
            "Glob".to_string(),
        ]),
    )
    .await;
    let tasks = config.runtime_subagent_tasks().unwrap();
    let queue = config.runtime_notification_queue().unwrap();
    let sync_runner = StarAgentRunner::shared(provider.client("child-model"), config.clone());
    let async_runner = AsyncSubagentRunner::new(sync_runner.clone(), queue.clone());

    let mut request = SubAgentRequest::new("Read step1.rs and step2.rs and compare them.")
        .with_subagent_type(SubagentType::Explorer)
        .with_max_rounds(8)
        .with_identity("agent-pause-resume-1");
    request.request_budget = Some(10);
    request.time_budget_secs = Some(60);

    let launch = async_runner
        .spawn_background(
            request,
            None,
            "Read step1 and step2".to_string(),
            "Explore".to_string(),
        )
        .await;

    // 等待第 2 个流式请求已到达 provider（子代理确实正在运行 turn 2）。
    assert!(
        provider.wait_for_streams(2, Duration::from_secs(15)).await,
        "turn 2 request must reach mock provider"
    );

    // 通过真实 TaskStop(pause=true) 工具入口请求暂停：回执必须如实说“尚未暂停，等待安全边界”。
    let stop_tool = crate::core::tools::task_management::TaskStopTool::new(config.clone());
    let pause_tool_result = stop_tool
        .create_invocation(serde_json::json!({"task_id": launch.agent_id, "pause": true}))
        .unwrap()
        .execute(None, None)
        .await
        .unwrap();
    let pause_ack = pause_tool_result.llm_content.unwrap_or_default();
    assert!(
        pause_ack.contains("NOT paused yet"),
        "must not claim immediate pause: {pause_ack}"
    );

    // 在暂停被确认之前，任务记录里 status 仍为空、paused 不能提前置真。
    let state_before = tasks.lock().await.get(&launch.agent_id).unwrap();
    assert_eq!(state_before.status, None);
    if state_before.lifecycle_label() != "pausing" && !state_before.paused {
        assert_eq!(state_before.lifecycle_label(), "running");
    }
    // 暂停请求后立刻尝试投递新工作：注册表拒绝继续派新活。
    let send_new =
        tasks
            .lock()
            .await
            .send_input(&launch.agent_id, 999, "Do another unrelated task".into());
    assert!(
        send_new.is_err(),
        "pausing/paused task must reject new input work"
    );

    // 等待暂停终态通知（含 handoff.status == Paused）。
    let pause_notification = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let drained = queue.lock().await.drain_for_next_turn();
            if let Some(n) = drained.into_iter().find(|n| n.task_id == launch.agent_id) {
                break n;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("paused task must deliver a task-notification to main's queue");

    assert_eq!(pause_notification.status_str(), "paused");
    let pause_handoff = pause_notification
        .handoff
        .clone()
        .expect("paused handoff present");
    assert_eq!(pause_handoff.status, HandoffStatus::Paused);
    assert!(
        pause_handoff.checkpoint_saved,
        "checkpoint must be saved on pause"
    );
    assert!(pause_handoff
        .render_for_main()
        .contains("remaining turn budget"));

    let paused_snap = tasks.lock().await.get(&launch.agent_id).unwrap();
    assert!(paused_snap.paused, "task must be marked paused");
    assert!(
        paused_snap.status.is_none(),
        "paused is distinct from cancelled/failed terminal status"
    );
    assert_eq!(paused_snap.lifecycle_label(), "paused");
    assert!(
        tasks.lock().await.input_control(&launch.agent_id).is_none(),
        "input closed while paused"
    );

    // 暂停后不复活、不派发新工具请求。
    let count_after_pause = provider.stream_count().await;
    assert_eq!(
        count_after_pause, 2,
        "turn 1 and interrupted turn 2 only; no extra work after pause"
    );

    // 用 TaskOutput 读取已暂停任务：必须返回 paused 和可执行动作，而不是 Failed 或 running。
    let out_tool = crate::core::tools::task_management::TaskOutputTool::new(config.clone());
    let out_res = out_tool
        .create_invocation(serde_json::json!({"task_id": launch.agent_id}))
        .unwrap()
        .execute(None, None)
        .await
        .unwrap();
    assert_eq!(out_res.data.as_ref().unwrap()["status"], "paused");

    // 继续（resume）：不带 max_rounds 时继承原任务剩余轮数与剩余请求预算，保留原任务类型与已有证据。
    let mut resume_req =
        SubAgentRequest::new("Continue only to report remaining step2 evidence gap.")
            .with_subagent_type(SubagentType::Explorer)
            .with_identity("agent-pause-resume-2");
    resume_req.resume = Some(launch.agent_id.clone());
    resume_req.parent_depth = 0;

    let resume_result = runner_run_with_lineage(&config, &provider, resume_req).await;
    let h2 = resume_result.handoff.as_ref().expect("resume handoff");
    assert_eq!(h2.status, HandoffStatus::Completed, "reason: {}", h2.reason);
    assert_eq!(h2.resumed_from.as_deref(), Some(launch.agent_id.as_str()));
    assert_eq!(
        h2.origin_task_id.as_deref(),
        Some(launch.agent_id.as_str()),
        "original task identity preserved via origin_task_id"
    );
    assert!(
        resume_result.output.contains("Resume delta:"),
        "{}",
        resume_result.output
    );

    // 续派请求里保留了第一次 Read step1.rs 的会话证据（不重跑 turn 1 的 Read 工具调用也能看到结果）。
    let bodies = provider.bodies().await;
    let last_req = bodies.last().unwrap().to_string();
    assert!(
        last_req.contains("STEP1_EVIDENCE"),
        "resume must carry prior session context: {}",
        last_req.chars().take(500).collect::<String>()
    );

    // 保存原始总预算与累计用量，下一次暂停继续才能继续扣减，不能让零默认值通过。
    let resumed_session =
        super::session::AgentSession::load(config.storage(), "agent-pause-resume-2")
            .await
            .unwrap();
    assert_eq!(resumed_session.max_rounds_budget, 8);
    assert_eq!(
        resumed_session.turns_used,
        pause_handoff.turns_used + h2.turns_used
    );
    assert_eq!(resumed_session.request_budget_total, 10);
    assert_eq!(resumed_session.requests_used, 3);
    assert_eq!(h2.max_rounds, 8 - pause_handoff.turns_used);
    assert_eq!(resumed_session.subagent_type, SubagentType::Explorer);

    // 旧任务 ID 不会被并发二次续跑或复活；同一时刻尝试从仍 running 的任务续派应被拒绝。
    // 当前旧任务处于 paused（本地循环已退出），不能向它发新输入（原实例绝不双跑）。
    assert!(tasks
        .lock()
        .await
        .send_input(&launch.agent_id, 1000, "revive old id".into())
        .is_err());
}

async fn runner_run_with_lineage(
    config: &Arc<Config>,
    provider: &MockProvider,
    request: SubAgentRequest,
) -> crate::core::agents::SubAgentResult {
    let runner = StarAgentRunner::new(provider.client("child-model"), config.clone());
    tokio::time::timeout(Duration::from_secs(30), runner.run(request))
        .await
        .expect("resume timed out")
        .expect("resume should succeed")
}

// ────────────────────────────────────────────────────────────────────────────
// 5. 取消传播、关闭不复活、竞态一致性与主代理取消
// ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn main_cancel_propagates_to_sync_child_and_delivers_cancelled_tool_result() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let child_started = Arc::new(tokio::sync::Notify::new());
    let child_stream_count = Arc::new(AtomicUsize::new(0));
    let csc_for_watcher = child_stream_count.clone();
    let cs = child_stream_count.clone();
    let cs_started = child_started.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let cs = cs.clone();
            let cs_started = cs_started.clone();
            tokio::spawn(async move {
                let mut req = Vec::new();
                let mut buf = [0u8; 8192];
                let body: serde_json::Value = loop {
                    let n = match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    req.extend_from_slice(&buf[..n]);
                    if let Some(end) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&req[..end]);
                        let len = headers
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if req.len() >= end + 4 + len {
                            if let Ok(v) = serde_json::from_slice(&req[end + 4..end + 4 + len]) {
                                break v;
                            }
                            return;
                        }
                    }
                };
                if body.get("stream").and_then(|v| v.as_bool()) != Some(true) {
                    let c = r#"{"id":"p","object":"chat.completion","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":""},"finish_reason":"stop"}]}"#;
                    let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{c}", c.len()).as_bytes()).await;
                    return;
                }
                let is_child = body["messages"]
                    .to_string()
                    .contains("## Subagent execution");
                if is_child {
                    cs.fetch_add(1, Ordering::SeqCst);
                    cs_started.notify_waiters();
                    // 子代理请求挂起，等待 main 的取消传播断开连接。
                    let mut tmp = [0u8; 64];
                    let _ =
                        tokio::time::timeout(Duration::from_secs(10), socket.read(&mut tmp)).await;
                } else {
                    let body_s = sse_tool_calls(&[(
                        "Agent",
                        r#"{"description":"hang child","prompt":"Inspect everything about retries broadly","subagent_type":"explorer","background":false,"max_rounds":10}"#,
                    )]);
                    let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_s}", body_s.len()).as_bytes()).await;
                }
            });
        }
    });
    struct StopS(tokio::task::AbortHandle);
    impl Drop for StopS {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _guard_srv = StopS(server.abort_handle());

    let config = make_config(dir.path(), None).await;
    let mut main_agent = crate::agent::StarAgent::new_with_provider(
        "local-key",
        Some("main-model".to_string()),
        Some(endpoint),
        None,
        Some(true),
        Some(config.clone()),
        Some("local-test".to_string()),
    )
    .await
    .unwrap();

    let abort_handle = main_agent.abort_handle();
    let mut stream = main_agent
        .process_user_input_stream("Launch a child and cancel it".into())
        .await
        .unwrap();

    let watcher = tokio::spawn(async move {
        let start = tokio::time::Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            if csc_for_watcher.load(Ordering::SeqCst) >= 1 {
                // 子代理流已经发出并挂起，主代理取消（等价用户 ESC / Abort）。
                abort_handle.store(true, Ordering::SeqCst);
                return true;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        false
    });

    let start = tokio::time::Instant::now();
    let mut saw_child_tool_result = None;
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(item) = stream.next().await {
            let chunk = item.expect("stream chunk");
            if let Some(tr) = chunk.tool_result {
                if chunk
                    .tool_call
                    .as_ref()
                    .is_some_and(|c| c.function.name == "Agent")
                {
                    saw_child_tool_result = Some(tr.llm_content.unwrap_or_default());
                }
            }
        }
    })
    .await
    .expect("main must finish promptly after cancel, not hang on child");
    drop(stream);
    assert!(
        watcher.await.unwrap(),
        "child request must have started before cancel"
    );
    assert!(start.elapsed() < Duration::from_secs(15));

    let tool_text =
        saw_child_tool_result.expect("cancelled child still produces a tool_result for main");
    assert!(
        tool_text.contains("cancelled"),
        "expected cancelled handoff status in main tool result: {tool_text}"
    );
    assert!(
        tool_text.contains("is this completed? false"),
        "{tool_text}"
    );
    assert_eq!(
        child_stream_count.load(Ordering::SeqCst),
        1,
        "cancelled child must not retry or dispatch more requests"
    );
}

#[tokio::test]
async fn close_is_irreversible_resume_rejected_and_pause_close_race_consistent() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let provider = MockProvider::start(vec![MockStep::Text(
        "should never be called for closed".to_string(),
    )])
    .await;
    let config = make_config(dir.path(), Some(vec!["Read".to_string()])).await;
    let tasks = config.runtime_subagent_tasks().unwrap();

    // 1. 直接注册一个处于 paused 的任务并走 close_inactive_task_and_notify（关闭路径）。
    let closed_id = "agent-closed-never-revive";
    {
        let mut guard = tasks.lock().await;
        guard.register(
            closed_id,
            "closed test".into(),
            dir.path().join("closed.txt"),
        );
        guard.attach_pause(closed_id, Arc::new(AtomicBool::new(false)));
        guard.attach_cancel(closed_id, Arc::new(AtomicBool::new(false)));
        assert!(guard.request_pause(closed_id).unwrap());
        assert!(guard.mark_paused(closed_id));
    }
    // 给 closed 任务写一份已保存的原生快照，验证 close 把快照也标 closed。
    let sess = super::session::AgentSession::new(
        config.storage(),
        closed_id.to_string(),
        SubagentType::Explorer,
        vec![StarMessage::user("old"), StarMessage::assistant("partial")],
        Vec::new(),
    )
    .unwrap();
    sess.save(config.storage()).await.unwrap();

    crate::core::tools::task_management::close_inactive_task_and_notify(config.clone(), closed_id)
        .await;
    assert_eq!(
        tasks.lock().await.get(closed_id).unwrap().lifecycle_label(),
        "closed"
    );

    // 关闭后的任务不能 resume（同步 Agent 工具路径直接返回错误 ToolResult，不发模型请求）。
    let sync = StarAgentRunner::shared(provider.client("m"), config.clone());
    let tool = crate::core::tools::agent_tool::AgentTool::new(sync);
    let invocation = tool
        .create_invocation(serde_json::json!({
            "description": "revive closed",
            "prompt": "try to revive",
            "resume": closed_id,
            "background": false
        }))
        .unwrap();
    let result = invocation
        .execute(None, None)
        .await
        .expect("AgentTool returns ToolResult");
    let tool_err = result
        .error
        .clone()
        .expect("resuming a closed task ID must return tool error");
    assert!(
        tool_err.message.contains("closed") || result.output.contains("closed"),
        "err: {tool_err:?} out: {}",
        result.output
    );
    assert_eq!(
        provider.stream_count().await,
        0,
        "closed resume must not call provider"
    );

    // 后台路径 resume 已关闭 ID 同样被 runner 预检拒绝，并发取消通知明确失败，且不复活旧任务。
    let queue = config.runtime_notification_queue().unwrap();
    let async_runner = AsyncSubagentRunner::new(
        StarAgentRunner::shared(provider.client("m"), config.clone()),
        queue.clone(),
    );
    let mut req_bg = SubAgentRequest::new("revive closed in background")
        .with_identity("agent-closed-bg-attempt");
    req_bg.resume = Some(closed_id.to_string());
    let launch_bg = async_runner
        .spawn_background(req_bg, None, "revive closed".into(), "Explore".to_string())
        .await;
    let notif_bg = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let drained = queue.lock().await.drain_for_next_turn();
            if let Some(n) = drained
                .into_iter()
                .find(|n| n.task_id == launch_bg.agent_id)
            {
                break n;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("closed background resume must deliver failed notification");
    assert_eq!(notif_bg.status, NotificationStatus::Failed);
    assert_eq!(
        provider.stream_count().await,
        0,
        "closed background resume must never call model"
    );

    // 关闭屏障后注册表 shutting_down = true 时新任务也被拒绝。
    {
        let mut guard = tasks.lock().await;
        assert!(
            !guard.close_task(closed_id).unwrap(),
            "second close is idempotent"
        );
        guard.shutdown_all();
    }
    assert!(tasks.lock().await.get(closed_id).unwrap().closed);

    // 2. 并发完成 / 暂停 / 取消 / 关闭竞态（50 轮随机时序）：
    // 状态永不倒退、已取消/关闭绝不变成 Completed 或 Paused，通知队列不双写。
    for i in 0..50 {
        let race_id = format!("agent-race-{i}");
        let (cancel, pause) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        {
            let mut g = tasks.lock().await;
            g.register(
                &race_id,
                "race".into(),
                dir.path().join(format!("{race_id}.txt")),
            );
            g.attach_cancel(&race_id, cancel.clone());
            g.attach_pause(&race_id, pause.clone());
        }
        let tasks_a = tasks.clone();
        let tasks_b = tasks.clone();
        let tasks_c = tasks.clone();
        let id_a = race_id.clone();
        let id_b = race_id.clone();
        let id_c = race_id.clone();
        let (ra, rb, rc) = tokio::join!(
            tokio::spawn(async move {
                let mut g = tasks_a.lock().await;
                g.request_pause(&id_a).ok();
                tokio::task::yield_now().await;
                g.mark_paused(&id_a);
            }),
            tokio::spawn(async move {
                let g = tasks_b.lock().await;
                tokio::task::yield_now().await;
                g.request_stop(&id_b).ok();
            }),
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1)).await;
                let mut g = tasks_c.lock().await;
                g.close_task(&id_c).ok();
            }),
        );
        let _ = (ra.unwrap(), rb.unwrap(), rc.unwrap());
        // 模拟执行器晚到 finish（即便晚到的是 Completed，closed/cancel 也必须胜出）。
        tasks
            .lock()
            .await
            .finish(&race_id, NotificationStatus::Completed, None);
        let snap = tasks.lock().await.get(&race_id).unwrap();
        if cancel.load(Ordering::SeqCst) || snap.closed {
            assert_ne!(
                snap.status,
                Some(NotificationStatus::Completed),
                "cancel/close must beat late Completed (round {i})"
            );
            assert!(!snap.paused, "cancel/closed task must not remain paused");
        }
        if snap.closed {
            assert!(
                !tasks.lock().await.request_pause(&race_id).unwrap(),
                "closed task cannot be paused/revived"
            );
            assert!(!tasks.lock().await.mark_paused(&race_id));
        }
    }

    // NotificationQueue 重复/迟到入队不双写：跨迭代共享同一个队列。
    let queue = NotificationQueue::new();
    let mut queue = queue;
    for i in 0..10 {
        let id = format!("dup-{i}");
        queue.mark_spawned(&id);
        // 连投 3 次同 ID（模拟双通道重复、迟到终态）。
        for _ in 0..3 {
            let _ = queue.enqueue(crate::agent::subagent::notification::TaskNotification {
                task_id: id.clone(),
                tool_use_id: None,
                run_id: None,
                status: NotificationStatus::Completed,
                summary: "done".into(),
                result: "ok".into(),
                usage: crate::agent::subagent::notification::NotificationUsage {
                    total_tokens: 0,
                    tool_uses: 0,
                    duration_ms: 0,
                },
                entries: Vec::new(),
                agent_type: Some("Explore".into()),
                name: None,
                handoff: None,
            });
        }
    }
    let first_drain = queue.drain_for_next_turn();
    assert_eq!(first_drain.len(), 10, "each task notified at most once");
    assert!(!queue.has_inflight());
    assert!(
        queue.drain_for_next_turn().is_empty(),
        "second drain is empty"
    );
}

// ────────────────────────────────────────────────────────────────────────────
// 6. Explore 只读边界与禁止派生孙任务（模型主动尝试 Write/Agent/Bash 均被硬拦截）
// ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn explorer_schema_and_execution_block_writes_and_nested_agent_spawning() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("readme.md"), "hello evidence").unwrap();

    let provider = MockProvider::start(vec![
        // Explorer 尝试派生孙任务 Agent + 写文件 Write + Bash + AskUserQuestion（混合批次，全部应被拦截且不执行）。
        MockStep::ToolCalls(vec![
            ("Agent", r#"{"description":"nested","prompt":"spawn grandchild"}"#),
            ("Write", r#"{"file_path":"forbidden.txt","content":"must not exist"}"#),
            ("Bash", r#"{"command":"touch forbidden-bash.txt"}"#),
        ]),
        MockStep::Text("Read-only scope enforced: no files changed, no nested agents launched. Handing off gap.".to_string()),
    ])
    .await;

    // 父级 core_tools=None（默认全部注册，含 Agent/Write/Bash/AskUserQuestion）。
    let config = make_config(dir.path(), None).await;
    let runner = StarAgentRunner::new(provider.client("explorer-model"), config.clone());
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        runner.run(
            SubAgentRequest::new("Check readme.md and report; do not widen scope")
                .with_subagent_type(SubagentType::Explorer)
                .with_max_rounds(5)
                .with_identity("agent-explorer-readonly"),
        ),
    )
    .await
    .expect("explorer run timed out")
    .expect("explorer finishes cleanly after blocked disallowed tools");

    assert!(
        result.output.contains("Read-only scope enforced"),
        "{}",
        result.output
    );
    assert!(
        !dir.path().join("forbidden.txt").exists(),
        "Explorer must never write project files"
    );
    assert!(
        !dir.path().join("forbidden-bash.txt").exists(),
        "Explorer must never execute Bash"
    );

    // 断言发给 provider 的 schema 里没有任何写工具/派生工具/交互问题工具。
    let bodies = provider.bodies().await;
    assert_eq!(
        bodies.len(),
        2,
        "explorer ran 2 turns (no planner, no nested child turns)"
    );
    assert_eq!(
        provider.non_stream_count().await,
        0,
        "Explorer must not fire hidden non-stream planner requests"
    );
    let tools_arr = bodies[0]["tools"].as_array().expect("tools schema present");
    let names: Vec<&str> = tools_arr
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(!names.is_empty(), "explorer must expose read tools");
    for forbidden in [
        "Agent",
        "Write",
        "Edit",
        "MultiEdit",
        "Bash",
        "Skill",
        "WorkflowTool",
        "AskUserQuestion",
        "TaskStop",
    ] {
        assert!(
            !names.contains(&forbidden),
            "Explorer schema must not include {forbidden}: {names:?}"
        );
    }
    for required in ["Read", "Grep", "Glob"] {
        assert!(
            names.contains(&required),
            "Explorer schema must include {required}"
        );
    }

    // 第 2 次请求（含被拒绝工具的结果）必须显示明确的“unavailable / denied”原因，子代理知情后收敛。
    let req2 = bodies[1].to_string();
    assert!(
        req2.contains("unavailable for this sub-agent") || req2.contains("denied"),
        "{req2}"
    );
    assert_eq!(provider.non_stream_count().await, 0);
}

// ────────────────────────────────────────────────────────────────────────────
// 7. 主代理取消后台子代理后自动收到终态（Tool 通道 TaskStop / TaskOutput 可验证）
// ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn task_stop_cancel_on_background_task_emits_killed_notification_once_with_handoff() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("k.rs"), "K_EVIDENCE_1").unwrap();

    let provider = MockProvider::start(vec![
        MockStep::ToolCalls(vec![("Read", r#"{"file_path":"k.rs"}"#)]),
        MockStep::HangUntilDisconnect,
        MockStep::HangUntilDisconnect,
    ])
    .await;
    let config = make_config(dir.path(), Some(vec!["Read".to_string()])).await;
    let queue = config.runtime_notification_queue().unwrap();
    let tasks = config.runtime_subagent_tasks().unwrap();
    let sync = StarAgentRunner::shared(provider.client("m"), config.clone());
    let async_runner = AsyncSubagentRunner::new(sync, queue.clone());

    let launch = async_runner
        .spawn_background(
            SubAgentRequest::new("Read k.rs then wait")
                .with_subagent_type(SubagentType::Explorer)
                .with_max_rounds(10),
            None,
            "cancel test".to_string(),
            "Explore".to_string(),
        )
        .await;
    assert!(provider.wait_for_streams(2, Duration::from_secs(10)).await);

    let stop_tool = crate::core::tools::task_management::TaskStopTool::new(config.clone());
    let r = stop_tool
        .create_invocation(serde_json::json!({"task_id": launch.agent_id}))
        .unwrap()
        .execute(None, None)
        .await
        .unwrap();
    assert_eq!(r.data.unwrap()["stop_requested"], true);
    // 取消请求发出后，在真实循环退出前状态仍未落定（不谎报已停止）。
    // 随后在限定时间内必须收到唯一一条 Killed 终态通知，并携带 handoff（含 turn 1 的证据）。
    let notif = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let list = queue.lock().await.drain_for_next_turn();
            if let Some(n) = list.into_iter().next() {
                break n;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("cancelled background task must notify main");
    assert_eq!(notif.status, NotificationStatus::Killed);
    assert_eq!(notif.status_str(), "cancelled");
    let h = notif.handoff.expect("cancel notification carries handoff");
    assert_eq!(h.status, HandoffStatus::Cancelled);
    assert!(
        h.evidence.iter().any(|e| e.contains("K_EVIDENCE_1")),
        "{:?}",
        h.evidence
    );

    // TaskOutput 返回 killed 与 handoff 文本；重复 TaskStop 是幂等的且不会二次写通知。
    let out_tool = crate::core::tools::task_management::TaskOutputTool::new(config.clone());
    let out = out_tool
        .create_invocation(serde_json::json!({"task_id": launch.agent_id}))
        .unwrap()
        .execute(None, None)
        .await
        .unwrap();
    assert_eq!(out.data.unwrap()["status"], "killed");
    assert_eq!(
        tasks.lock().await.get(&launch.agent_id).unwrap().status,
        Some(NotificationStatus::Killed)
    );
    assert!(!queue.lock().await.has_inflight());
    assert_eq!(queue.lock().await.drain_for_next_turn().len(), 0);
}

// ────────────────────────────────────────────────────────────────────────────
// 8. 防止同一来源并发双跑（双 resume 同时启动时只有一个能运行）与消费后 TaskOutput 可读
// ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn concurrent_resume_of_same_running_source_is_rejected_without_double_work() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("src.txt"), "ORIGINAL_SOURCE_FACT").unwrap();

    // turn 1 快速完成并保存快照；第二个请求（续派执行中）挂起，验证在续派运行期间再对同一源发起续派会被拒绝。
    let provider = MockProvider::start(vec![
        MockStep::Text("Initial done: ORIGINAL_SOURCE_FACT".to_string()),
        MockStep::HangUntilDisconnect,
    ])
    .await;
    let config = make_config(dir.path(), Some(vec!["Read".to_string()])).await;
    let runner = StarAgentRunner::new(provider.client("m"), config.clone());
    let first = runner
        .run(
            SubAgentRequest::new("Initial")
                .with_subagent_type(SubagentType::Explorer)
                .with_max_rounds(6)
                .with_identity("agent-dbl-src"),
        )
        .await
        .expect("first run succeeds");

    let mut cont_req = SubAgentRequest::new("Continue gap A")
        .with_subagent_type(SubagentType::Explorer)
        .with_max_rounds(4)
        .with_identity("agent-dbl-cont1");
    cont_req.resume = Some("agent-dbl-src".to_string());

    let cont_runner = runner.clone();
    let cont_handle = tokio::spawn(async move { cont_runner.run(cont_req).await });
    assert!(
        provider.wait_for_streams(2, Duration::from_secs(10)).await,
        "continuation request reaches provider"
    );

    // 续派仍在执行时，再对源任务发起 resume：precheck 必须拒绝（不能两个实例同时跑同一上下文）。
    let mut cont2 = SubAgentRequest::new("Continue gap B simultaneously")
        .with_subagent_type(SubagentType::Explorer)
        .with_max_rounds(4)
        .with_identity("agent-dbl-cont2");
    cont2.resume = Some("agent-dbl-src".to_string());
    let err2 = runner
        .run(cont2)
        .await
        .expect_err("concurrent resume must be rejected");
    assert!(err2.handoff.is_some());
    assert_eq!(err2.handoff.unwrap().status, HandoffStatus::Failed);

    // 取消第一个续派，等待它收敛。
    let stop_flag_tasks = config.runtime_subagent_tasks().unwrap();
    stop_flag_tasks
        .lock()
        .await
        .request_stop("agent-dbl-cont1")
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), cont_handle).await;
    let count_after_cancel = provider.stream_count().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        provider.stream_count().await,
        count_after_cancel,
        "no orphaned requests after cancel"
    );

    // 已消费通知后 TaskOutput 仍能读到首轮持久化结果。
    let _ = first;
    let out_tool = crate::core::tools::task_management::TaskOutputTool::new(config.clone());
    let out = out_tool
        .create_invocation(serde_json::json!({"task_id": "agent-dbl-src"}))
        .unwrap()
        .execute(None, None)
        .await
        .unwrap();
    assert_eq!(out.data.unwrap()["status"], "completed");
    assert!(out.output.contains("ORIGINAL_SOURCE_FACT") || out.output.contains("Initial done"));
}

// ────────────────────────────────────────────────────────────────────────────
// 11. 易用性闭环验收（真实 UI 消息流 + 键盘事件 + 本地 SSE 续派）：
//     失败卡片点击打开 → 看到交接报告与部分成果 → 详情页打字追问（含 r/p 开头）→ Enter 触发续派 → 新任务完成回到 main
// ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn failed_explore_card_opens_in_ui_shows_handoff_and_detail_input_resumes_from_saved_context()
{
    use crate::runtime::messages::{AgentRequest, StreamMessage};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("retry.rs"),
        "pub fn retry_once() {} // RETRY_FUNC_FOUND_AT_42\npub fn retry_backoff() {}",
    )
    .unwrap();

    // 同一个本地 SSE provider 同时服务：
    // - 首轮失败探索（只查一个文件就被 Max turns 截断，末轮留下部分结论）
    // - 续派追问（只补查 retry_backoff）
    let provider = MockProvider::start(vec![
        MockStep::ToolCalls(vec![("Read", r#"{"file_path":"retry.rs"}"#)]),
        MockStep::ToolCalls(vec![("Grep", r#"{"pattern":"retry","path":"retry.rs"}"#)]),
        MockStep::Text("FOUND retry_once in retry.rs (RETRY_FUNC_FOUND_AT_42); retry_backoff still unverified.".to_string()),
        // 续派运行（第 4 次模型请求）：直接给出补充后的增量结论。
        MockStep::Text("RESUMED_VERIFIED: retry_backoff verified in retry.rs; full scope now answered.".to_string()),
        MockStep::Text("should-not-run".to_string()),
    ])
    .await;

    let config = make_config(
        dir.path(),
        Some(vec!["Read".to_string(), "Grep".to_string()]),
    )
    .await;
    let queue = config.runtime_notification_queue().unwrap();
    let sync = StarAgentRunner::shared(provider.client("child-model"), config.clone());
    let async_runner = AsyncSubagentRunner::new(sync, queue.clone());

    // 建 UI ChatState 与真实的 worker→UI mpsc 流。
    let mut state = crate::ui::state::ChatState::test_fixture();
    let (ui_stream_tx, mut ui_stream_rx) = tokio::sync::mpsc::channel::<StreamMessage>(64);
    let (agent_req_tx, mut agent_req_rx) = tokio::sync::mpsc::channel::<AgentRequest>(64);

    // 1. 派发后台 Explorer（max_rounds=3，让第 3 轮作为末轮总结：读到第 2 个工具结果前就耗尽工具轮？第 3 轮无工具总结）。
    let launch = async_runner
        .spawn_background(
            SubAgentRequest::new("Verify retry_once and retry_backoff in retry.rs")
                .with_subagent_type(SubagentType::Explorer)
                .with_max_rounds(3)
                .with_identity("agent-ui-resume-src"),
            None,
            "Trace retry helpers".to_string(),
            "Explore".to_string(),
        )
        .await;

    // 用真实 `handle_stream_chunk` 把后台终态推给 UI（模拟 turn 内的 direct sink）。
    // 注意：worker 也会在空闲时用 bg_progress_sink 推终态；这里直接测试 turn 流路径。
    // 先把 progress sink 设到 ui_stream_tx 以覆盖真实 emit_to_ui 路径：
    let (chunk_tx, mut chunk_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::types::StreamingChunk>();
    crate::agent::subagent::progress::set_ui_sink(chunk_tx);
    // 后台常驻转发任务（与 worker.rs 空闲转发逻辑一致）：把非 turn 专属 chunk 转成 StreamMessage 给 UI。
    let fwd_tx = ui_stream_tx.clone();
    let _ui_fwd = tokio::spawn(async move {
        while let Some(ch) = chunk_rx.recv().await {
            crate::runtime::stream_chunks::handle_stream_chunk(&fwd_tx, 0, ch).await;
        }
    });

    // 消费后台通知队列（模拟 main agent 消费通知后发出 AgentTaskUpdate，和 agent_loop 一致）：
    // 我们从真实队列里 drain 出通知，转成 StreamingChunk 走 `handle_stream_chunk` → `handle_stream_update`。
    let notif = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let list = queue.lock().await.drain_for_next_turn();
            if let Some(n) = list.into_iter().find(|n| n.task_id == launch.agent_id) {
                break n;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("background failed Explore must deliver notification");

    assert_eq!(notif.status_str(), "partial");
    let chunk = crate::types::StreamingChunk::agent_task_update(notif.ui_payload());
    crate::runtime::stream_chunks::handle_stream_chunk(&ui_stream_tx, 1, chunk).await;
    // 排空 UI channel 中的 AgentTaskUpdate 与 AssistantNote，走真实 `handle_stream_update` 更新 ChatState。
    tokio::time::sleep(Duration::from_millis(100)).await;
    while let Ok(msg) = ui_stream_rx.try_recv() {
        crate::ui::services::stream::handle_stream_update(&mut state, msg, &agent_req_tx)
            .await
            .unwrap();
    }
    // 子代理会话快照落盘检查（runner 同步写 snapshot）。
    assert!(
        super::session::AgentSession::load(config.storage(), &launch.agent_id)
            .await
            .is_ok(),
        "session snapshot for resume must exist on disk"
    );

    // 2. 点击聊天里的失败卡片 → 详情视图真实打开（修复前返回 false）。
    let card_idx = state
        .chat_history
        .iter()
        .position(|e| {
            e.entry_type == crate::types::ChatEntryType::AgentTask
                && e.agent_task_id.as_deref() == Some(launch.agent_id.as_str())
        })
        .expect("AgentTask card exists in chat history");
    assert!(
        state.open_agent_view_from_entry(card_idx),
        "clicking failed agent card must open detail"
    );
    assert_eq!(
        state.viewing_agent_task_id.as_deref(),
        Some(launch.agent_id.as_str())
    );

    // 3. 用真实渲染路径（render_chat_lines）渲染详情，检查失败原因、部分成果与证据均可见。
    let lines = crate::ui::components::chat_history::render_chat_lines(&mut state, 120);
    let rendered: String = lines
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
        .collect();
    assert!(
        rendered.contains("Max turns reached"),
        "failure banner missing: {rendered}"
    );
    assert!(
        rendered.contains("FOUND retry_once in retry.rs"),
        "partial result missing: {rendered}"
    );
    assert!(
        rendered.contains("RETRY_FUNC_FOUND_AT_42"),
        "collected evidence missing: {rendered}"
    );
    assert!(
        rendered.contains("Unfinished"),
        "handoff unfinished section missing: {rendered}"
    );

    // 4. 详情页内裸字母 r 必须进入输入框打字（绝不能被快捷键拦截成无输入的续派）。
    for ch in "remaining: verify retry_backoff only".chars() {
        crate::ui::events::input::handle_key_event(
            &mut state,
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &agent_req_tx,
            None,
        )
        .await
        .unwrap();
    }
    assert_eq!(
        state.textarea.lines().join(""),
        "remaining: verify retry_backoff only",
        "bare letters must type into detail input box"
    );

    // 5. 按 Enter：必须发出 `ResumeSubagentFromDetail`（带完整 prompt），而不是 `SendSubagentInput`（会报 closed input）或发给 main 的普通消息。
    crate::ui::events::input::handle_key_event(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &agent_req_tx,
        None,
    )
    .await
    .unwrap();

    let req = agent_req_rx
        .try_recv()
        .expect("resume request sent to worker");
    let (req_task_id, req_input) = match req {
        AgentRequest::ResumeSubagentFromDetail { task_id, input, .. } => (task_id, input),
        other => panic!("expected ResumeSubagentFromDetail, got {other:?}"),
    };
    assert_eq!(req_task_id, launch.agent_id);
    assert_eq!(req_input.text, "remaining: verify retry_backoff only");

    // 6. 通过真实 `StarAgent::resume_background_subagent`（即 worker 处理该请求时调用的方法）执行续派，并把新 agent_id 回执送回 UI。
    let lead = crate::agent::StarAgent::new_with_provider(
        "local-test-key",
        Some("child-model".to_string()),
        Some(provider.endpoint.clone()),
        None,
        Some(true),
        Some(config.clone()),
        Some("local-test".to_string()),
    )
    .await
    .unwrap();
    let launch2 = lead
        .resume_background_subagent(
            &req_task_id,
            req_input.clone(),
            format!("Follow-up on {req_task_id}"),
        )
        .await
        .expect("resume from UI detail succeeds");

    // 把回执送入 UI 的 pending_subagent_resume 通道并驱动 ack 轮询。
    let (ack_tx, ack_rx) = tokio::sync::mpsc::channel(1);
    // 构造一个 pending 持有 ack_rx，完成后再 send Ok(new_id) 模拟 runtime 回执到达。
    state.pending_subagent_resume = Some(crate::ui::state::store::PendingSubagentResume {
        source_task_id: req_task_id.clone(),
        input: req_input,
        response: ack_rx,
    });
    ack_tx.send(Ok(launch2.agent_id.clone())).await.unwrap();
    // 再发一个任意按键让 handle_key_event 轮询 ack。
    crate::ui::events::input::handle_key_event(
        &mut state,
        KeyEvent::new(KeyCode::Null, KeyModifiers::NONE),
        &agent_req_tx,
        None,
    )
    .await
    .unwrap();
    assert!(
        state.pending_subagent_resume.is_none(),
        "resume ack must be consumed"
    );
    assert_eq!(
        state.textarea.lines().join(""),
        "",
        "submitted draft cleared on successful resume"
    );

    // 7. 等待新任务真实完成并收到 `<task-notification>`，其中包含续派结论，且原任务快照未被改写。
    let notif2 = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let list = queue.lock().await.drain_for_next_turn();
            if let Some(n) = list.into_iter().find(|n| n.task_id == launch2.agent_id) {
                break n;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("resumed task must deliver notification");
    assert_eq!(notif2.status_str(), "completed", "{}", notif2.result);
    assert!(
        notif2.result.contains("RESUMED_VERIFIED: retry_backoff"),
        "{}",
        notif2.result
    );

    // 关闭来源任务：关闭标记进入 UI 后不能再用输入复活。
    crate::ui::services::stream::handle_stream_update(
        &mut state,
        StreamMessage::BackgroundAgentLifecycleResult {
            task_id: launch.agent_id.clone(),
            action: "close".to_string(),
            result: Ok("closed".to_string()),
        },
        &agent_req_tx,
    )
    .await
    .unwrap();
    assert!(state.closed_subagent_tasks.contains(&launch.agent_id));
    state.enter_teammate_view(&launch.agent_id);
    state.set_input_text("try to revive closed task");
    crate::ui::app::logic::submit_subagent_input(&mut state, &agent_req_tx);
    assert!(state.pending_subagent_resume.is_none());
    assert!(
        agent_req_rx.try_recv().is_err(),
        "closed task must never emit a resume request"
    );
}

#[tokio::test]
async fn background_output_persistence_failure_notifies_and_releases_task_registry() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let config = make_config(dir.path(), Some(vec![])).await;
    let queue = config.runtime_notification_queue().unwrap();
    let tasks = config.runtime_subagent_tasks().unwrap();
    let provider = MockProvider::start(vec![MockStep::HangUntilDisconnect]).await;
    let runner = AsyncSubagentRunner::new(
        StarAgentRunner::shared(provider.client("child-model"), config),
        queue.clone(),
    );
    let launch = runner
        .spawn_background(
            SubAgentRequest::new("Inspect"),
            None,
            "persistence failure".into(),
            "Agent".into(),
        )
        .await;
    assert!(provider.wait_for_streams(1, Duration::from_secs(10)).await);
    // 用目录占据终态记录路径，确定性触发文件发布失败。
    tokio::fs::create_dir_all(launch.output_file.with_extension("json"))
        .await
        .unwrap();
    assert!(tasks.lock().await.request_stop(&launch.agent_id).unwrap());
    let notifications = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notifications = queue.lock().await.drain_for_next_turn();
            if !notifications.is_empty() {
                break notifications;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("persistence failure must still deliver terminal notification");
    let snapshot = tokio::time::timeout(Duration::from_secs(1), tasks.lock())
        .await
        .expect("registry must remain usable")
        .get(&launch.agent_id)
        .unwrap();
    assert_eq!(notifications.len(), 1);
    assert_eq!(snapshot.status, Some(NotificationStatus::Killed));
    assert!(snapshot.output_error.is_some());
    assert!(notifications[0].result.contains("persistence failed"));
    assert!(!queue.lock().await.has_inflight());
}

#[tokio::test]
async fn sync_precheck_failure_finishes_task_and_stops_watchers() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let config = make_config(dir.path(), Some(vec![])).await;
    let run_exit = Arc::new(crate::agent::RunExitState::default());
    let runner = StarAgentRunner::new(
        StarClient::new("local-key", None, None, None, None),
        config.clone(),
    );
    let mut request = SubAgentRequest::new("Inspect")
        .with_identity("sync-rejected")
        .with_parent_depth(usize::MAX);
    request.time_budget_secs = Some(1);
    request.run_exit = Some(run_exit.clone());
    let error = runner.run(request).await.unwrap_err();
    assert!(error.message.contains("recursion"), "{}", error.message);
    let tasks = config.runtime_subagent_tasks().unwrap();
    let snapshot = tasks.lock().await.get("sync-rejected").unwrap();
    assert_eq!(snapshot.status, Some(NotificationStatus::Failed));
    assert_eq!(snapshot.handoff.unwrap().status, HandoffStatus::Failed);
    assert!(tasks.lock().await.input_control("sync-rejected").is_none());
    let stored = super::tasks::SubagentTask::load_final(
        &config.storage().project_subagent_outputs_dir(),
        "sync-rejected",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(stored.status, Some(NotificationStatus::Failed));
    assert!(stored.handoff.is_some());
    // 已返回的预检错误不能在原时间预算到期后被遗留看守器改成超时。
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!run_exit.timed_out.load(Ordering::SeqCst));
}

#[tokio::test]
async fn dropping_sync_execution_propagates_cancel_before_reclaiming_watchers() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let config = make_config(dir.path(), Some(vec![])).await;
    let tasks = config.runtime_subagent_tasks().unwrap();
    let provider = MockProvider::start(vec![MockStep::HangUntilDisconnect]).await;
    let run_exit = Arc::new(crate::agent::RunExitState::default());
    let mut request = SubAgentRequest::new("Inspect").with_identity("dropped-execution");
    request.run_exit = Some(run_exit.clone());
    let runner = StarAgentRunner::shared(provider.client("child-model"), config);
    let execution = tokio::spawn(async move { runner.run(request).await });
    assert!(provider.wait_for_streams(1, Duration::from_secs(10)).await);
    execution.abort();
    assert!(execution.await.unwrap_err().is_cancelled());
    assert!(run_exit.was_cancelled());
    assert!(run_exit.abort_stream.is_cancelled());
    tasks.lock().await.close_task("dropped-execution").unwrap();
}

async fn pause_sync_with_budget(
    config: &Arc<Config>,
    provider: &MockProvider,
    id: &str,
) -> crate::core::agents::SubAgentHandoff {
    let runner = StarAgentRunner::shared(provider.client("child-model"), config.clone());
    let mut request = SubAgentRequest::new("Read step1.rs and report the evidence")
        .with_subagent_type(SubagentType::Explorer)
        .with_identity(id)
        .with_max_rounds(8);
    request.request_budget = Some(10);
    request.time_budget_secs = Some(20);
    let execution = tokio::spawn(async move { runner.run(request).await });
    assert!(provider.wait_for_streams(2, Duration::from_secs(10)).await);
    assert!(config
        .runtime_subagent_tasks()
        .unwrap()
        .lock()
        .await
        .request_pause(id)
        .unwrap());
    let error = tokio::time::timeout(Duration::from_secs(10), execution)
        .await
        .expect("sync pause must finish")
        .unwrap()
        .unwrap_err();
    let handoff = *error.handoff.unwrap();
    assert_eq!(handoff.status, HandoffStatus::Paused);
    handoff
}

#[tokio::test]
async fn sync_paused_task_resumes_with_saved_remaining_budgets() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("step1.rs"),
        "pub fn step1() {} // SAVED_EVIDENCE",
    )
    .unwrap();
    let config = make_config(dir.path(), Some(vec!["Read".into()])).await;
    let provider = MockProvider::start(vec![
        MockStep::ToolCalls(vec![("Read", r#"{"file_path":"step1.rs"}"#)]),
        MockStep::HangUntilDisconnect,
        MockStep::Text("Completed continuation from saved evidence.".into()),
    ])
    .await;
    let paused = pause_sync_with_budget(&config, &provider, "sync-paused").await;
    let saved = super::session::AgentSession::load(config.storage(), "sync-paused")
        .await
        .unwrap();
    assert_eq!(
        (
            saved.turns_used,
            saved.max_rounds_budget,
            saved.request_budget_total
        ),
        (2, 8, 10)
    );
    let stored = super::tasks::SubagentTask::load_final(
        &config.storage().project_subagent_outputs_dir(),
        "sync-paused",
    )
    .await
    .unwrap()
    .unwrap();
    assert!(stored.paused && !stored.closed && stored.status.is_none());
    // 走 Agent 工具的真实同步恢复入口，不能在路由层把未传的预算填成默认值。
    let tool = crate::core::tools::agent_tool::AgentTool::new(StarAgentRunner::shared(
        provider.client("child-model"),
        config.clone(),
    ));
    let result = tool
        .create_invocation(serde_json::json!({
            "description":"continue evidence", "prompt":"Continue only the remaining scope",
            "resume":"sync-paused", "background":false,
        }))
        .unwrap()
        .execute(None, None)
        .await
        .unwrap();
    assert!(result.error.is_none(), "{result:?}");
    let data = result.data.unwrap();
    assert_eq!(data["handoff"]["max_rounds"], 8 - paused.turns_used);
    assert_eq!(data["handoff"]["request_budget"], 8);
    let resumed_id = data["agent_id"].as_str().unwrap();
    let resumed = super::session::AgentSession::load(config.storage(), resumed_id)
        .await
        .unwrap();
    assert_eq!(
        (
            resumed.turns_used,
            resumed.max_rounds_budget,
            resumed.request_budget_total
        ),
        (3, 8, 10)
    );
    assert_eq!(resumed.requests_used, 3);
    assert!(provider
        .bodies()
        .await
        .last()
        .unwrap()
        .to_string()
        .contains("SAVED_EVIDENCE"));
}

#[tokio::test]
async fn exhausted_pause_budget_never_grants_an_extra_provider_request() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let config = make_config(dir.path(), Some(vec![])).await;
    let provider =
        MockProvider::start(vec![MockStep::Text("Unexpected extra request".into())]).await;
    let tasks = config.runtime_subagent_tasks().unwrap();
    for (id, turns_used, requests_used, expected) in [
        ("turns-exhausted", 8, 2, HandoffStatus::MaxTurns),
        ("requests-exhausted", 2, 10, HandoffStatus::BudgetExhausted),
    ] {
        let mut saved = super::session::AgentSession::new(
            config.storage(),
            id.into(),
            SubagentType::Explorer,
            vec![StarMessage::user("Original scope")],
            Vec::new(),
        )
        .unwrap();
        saved.turns_used = turns_used;
        saved.max_rounds_budget = 8;
        saved.request_budget_total = 10;
        saved.requests_used = requests_used;
        saved.save_checkpoint(config.storage()).await.unwrap();
        {
            let mut guard = tasks.lock().await;
            guard.register(
                id,
                "paused source".into(),
                dir.path().join(format!("{id}.txt")),
            );
            assert!(guard.mark_paused(id));
        }
        let mut request = SubAgentRequest::new("Continue saved scope")
            .with_subagent_type(SubagentType::Explorer)
            .with_identity(format!("{id}-continued"));
        request.resume = Some(id.into());
        let result = StarAgentRunner::new(provider.client("child-model"), config.clone())
            .run(request)
            .await
            .unwrap_err();
        assert_eq!(result.handoff.unwrap().status, expected);
    }
    assert_eq!(provider.stream_count().await, 0);
    assert_eq!(provider.non_stream_count().await, 0);
}

#[tokio::test]
async fn repeated_pauses_preserve_original_budget_and_count_only_new_turns() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("step1.rs"), "pub fn step1() {}").unwrap();
    let config = make_config(dir.path(), Some(vec!["Read".into()])).await;
    let tasks = config.runtime_subagent_tasks().unwrap();
    let provider = MockProvider::start(vec![
        MockStep::ToolCalls(vec![("Read", r#"{"file_path":"step1.rs"}"#)]),
        MockStep::HangUntilDisconnect,
        MockStep::ToolCalls(vec![("Read", r#"{"file_path":"step1.rs"}"#)]),
        MockStep::HangUntilDisconnect,
        MockStep::Text("Completed after two pauses.".into()),
    ])
    .await;
    let mut previous = None;
    for (id, expected_total) in [("pause-first", 2), ("pause-second", 4)] {
        let mut request = SubAgentRequest::new("Read step1.rs and report")
            .with_subagent_type(SubagentType::Explorer)
            .with_identity(id);
        request.resume = previous;
        request.time_budget_secs = Some(20);
        if request.resume.is_none() {
            request.max_rounds = Some(8);
            request.request_budget = Some(10);
        }
        let runner = StarAgentRunner::shared(provider.client("child-model"), config.clone());
        let execution = tokio::spawn(async move { runner.run(request).await });
        assert!(
            provider
                .wait_for_streams(expected_total, Duration::from_secs(10))
                .await
        );
        assert!(tasks.lock().await.request_pause(id).unwrap());
        let error = tokio::time::timeout(Duration::from_secs(10), execution)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.handoff.unwrap().status, HandoffStatus::Paused);
        let saved = super::session::AgentSession::load(config.storage(), id)
            .await
            .unwrap();
        assert_eq!(saved.turns_used, expected_total as u32);
        assert_eq!(saved.max_rounds_budget, 8);
        assert_eq!(saved.request_budget_total, 10);
        previous = Some(id.to_owned());
    }
    let mut request = SubAgentRequest::new("Conclude using prior evidence")
        .with_subagent_type(SubagentType::Explorer)
        .with_identity("pause-concluded");
    request.resume = previous;
    let result = StarAgentRunner::new(provider.client("child-model"), config.clone())
        .run(request)
        .await
        .unwrap();
    assert_eq!(
        result.handoff.unwrap().origin_task_id.as_deref(),
        Some("pause-first")
    );
    let saved = super::session::AgentSession::load(config.storage(), "pause-concluded")
        .await
        .unwrap();
    assert_eq!(
        (
            saved.turns_used,
            saved.max_rounds_budget,
            saved.request_budget_total
        ),
        (5, 8, 10)
    );
    assert_eq!(saved.requests_used, 5);
    assert_eq!(saved.origin_task_id.as_deref(), Some("pause-first"));
}

#[tokio::test]
async fn sync_agent_tool_registers_name_and_id_then_closes_mailbox() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let config = make_config(dir.path(), Some(vec![])).await;
    let hub = config.runtime_agent_hub().unwrap();
    let tasks = config.runtime_subagent_tasks().unwrap();
    let provider = MockProvider::start(vec![MockStep::HangUntilDisconnect]).await;
    let tool = crate::core::tools::agent_tool::AgentTool::new(StarAgentRunner::shared(
        provider.client("child-model"),
        config,
    ));
    let invocation = tool
        .create_invocation(serde_json::json!({
            "description":"inspect evidence", "prompt":"Inspect", "name":"sync-researcher",
            "background":false, "max_rounds":3,
        }))
        .unwrap();
    let execution = tokio::spawn(async move {
        invocation
            .execute(None, None)
            .await
            .map_err(|error| error.to_string())
    });
    assert!(provider.wait_for_streams(1, Duration::from_secs(10)).await);
    let id = tasks
        .lock()
        .await
        .list()
        .into_iter()
        .find(|task| task.is_executing())
        .unwrap()
        .task_id;
    {
        let mut router = hub.lock().await;
        assert_eq!(router.resolve("sync-researcher"), Some(id.clone()));
        assert_eq!(router.resolve(&id), Some(id.clone()));
        assert!(matches!(
            router.deliver(
                crate::agent::messaging::AgentMessage::new("lead", "Follow-up evidence", "update"),
                "sync-researcher",
                "lead",
            ),
            crate::agent::messaging::Delivery::Delivered { .. }
        ));
    }
    assert!(tasks.lock().await.request_stop(&id).unwrap());
    tokio::time::timeout(Duration::from_secs(10), execution)
        .await
        .expect("sync stop must finish")
        .unwrap()
        .unwrap();
    let router = hub.lock().await;
    assert!(router.resolve(&id).is_none());
    assert!(router.resolve("sync-researcher").is_none());
}

/// 系统唤醒（后台子代理终态通知）不以用户消息身份进入对话：
/// 会话里没有新增的 `<system-reminder>` 用户消息，而 `<task-notification>` 已被消费。
#[tokio::test]
async fn system_wakeup_does_not_forge_user_message_but_consumes_notification() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let config = make_config(dir.path(), None).await;
    let endpoint_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", endpoint_listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = endpoint_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    let count = match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    request.extend_from_slice(&buf[..count]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]);
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                let body = sse_text("wakeup reply");
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            });
        }
    });
    struct AbortOnDrop(tokio::task::AbortHandle);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _server_guard = AbortOnDrop(server.abort_handle());

    let mut agent = crate::agent::StarAgent::new_with_provider(
        "local-key",
        Some("main-model".to_string()),
        Some(endpoint),
        None,
        Some(true),
        Some(config.clone()),
        Some("local-test".to_string()),
    )
    .await
    .unwrap();

    // 往共享通知队列里放一条待消费的终态通知（模拟后台子代理刚完成）。
    let queue = config
        .runtime_notification_queue()
        .expect("notification queue");
    let notification = TaskNotification {
        task_id: "bg-wake".into(),
        tool_use_id: None,
        run_id: None,
        status: NotificationStatus::Completed,
        summary: "background scan".into(),
        result: "FOUND_EVIDENCE".into(),
        usage: NotificationUsage {
            total_tokens: 10,
            tool_uses: 2,
            duration_ms: 1000,
        },
        entries: Vec::new(),
        agent_type: Some("Explore".into()),
        name: None,
        handoff: None,
    };
    queue.lock().await.enqueue(notification);

    // 以系统唤醒意图驱动一次「回合」，而不是用户消息。
    let mut stream = agent
        .process_user_input_stream(crate::types::UserInput {
            text: "Background subagent completion/failure notifications are now available.".into(),
            intent: crate::types::InputIntent::SystemWakeup,
            images: Vec::new(),
        })
        .await
        .expect("create star stream");
    let fut = async {
        while let Some(item) = stream.next().await {
            assert!(item.is_ok(), "wakeup stream failed: {:?}", item.err());
        }
    };
    tokio::time::timeout(Duration::from_secs(30), fut)
        .await
        .expect("wakeup turn timed out");
    drop(stream);

    let (messages, _) = agent.session_context_snapshot();
    let forged = messages.iter().any(|m| {
        m.role == "user"
            && m.content
                .as_deref()
                .is_some_and(|c| c.contains("Background subagent completion/failure notifications"))
    });
    assert!(!forged, "系统唤醒不能伪造用户消息: {messages:?}");
    let system_reminder = messages.iter().any(|m| {
        m.role == "user"
            && m.content
                .as_deref()
                .is_some_and(|c| c.contains("<system-reminder>"))
    });
    assert!(
        !system_reminder,
        "系统唤醒不应注入 <system-reminder> 用户消息: {messages:?}"
    );
    // `<task-notification>` 已被 agent 循环消费并进入对话。
    let consumed = messages.iter().any(|m| {
        m.role == "user"
            && m.content
                .as_deref()
                .is_some_and(|c| c.contains("<task-notification>"))
    });
    assert!(consumed, "<task-notification> 应被消费: {messages:?}");
    // 队列已被 drain。
    assert_eq!(queue.lock().await.pending_count(), 0);
}

// ────────────────────────────────────────────────────────────────────────────
// 12. Completed 子代理最终结论超过 8K 上限：主上下文/通知有界，完整原文留在终态记录
// ────────────────────────────────────────────────────────────────────────────

/// 741a92c 为保留 partial 尾部结论把 `final_answer_in` 改为返回完整文本，但 Completed
/// 路径的 `result.output` 直接进入主上下文（Agent 在工具结果预算里豁免）。这里用真实
/// SSE 模拟超长最终报告，验证 Completed 的 `result.output` 被收敛到 8K 且有截断标记，
/// 同时 `handoff.partial_result_full` 与 `.txt` 交接包保留完整原文。
#[tokio::test]
async fn completed_long_final_answer_is_bounded_for_main_and_full_text_is_persisted() {
    let _guard = GlobalConfigGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let config = make_config(dir.path(), Some(vec![])).await;

    let full = format!(
        "COMPLETED_HEAD {} COMPLETED_TAIL_CONCLUSION",
        "结论".repeat(4_000)
    );
    assert!(full.chars().count() > 8_000);
    let provider = MockProvider::start(vec![MockStep::Text(full.clone())]).await;
    let result = runner_run_with_lineage(
        &config,
        &provider,
        SubAgentRequest::new("Report the audit findings")
            .with_identity("agent-completed-long")
            .with_max_rounds(4),
    )
    .await;

    let h = result.handoff.as_ref().expect("completed handoff");
    assert_eq!(h.status, HandoffStatus::Completed, "reason: {}", h.reason);

    // 进入主上下文的正文有界：不超过 8K + 截断标记，且不含尾部结论。
    assert!(result.output.chars().count() <= 8_000 + 16);
    assert!(result.output.ends_with("… (truncated)"));
    assert!(result.output.contains("COMPLETED_HEAD"));
    assert!(!result.output.contains("COMPLETED_TAIL_CONCLUSION"));

    // 完整原文保留在终态记录字段与落盘 `.txt` 交接包。
    assert_eq!(h.partial_result_full.as_deref(), Some(full.as_str()));
    let stored = super::tasks::SubagentTask::load_final(
        &config.storage().project_subagent_outputs_dir(),
        "agent-completed-long",
    )
    .await
    .unwrap()
    .expect("terminal task record");
    assert!(stored.handoff.is_some());
    let persisted = tokio::fs::read_to_string(&stored.output_file)
        .await
        .unwrap();
    assert!(
        persisted.contains("COMPLETED_TAIL_CONCLUSION"),
        "terminal package must keep the full conclusion"
    );
}

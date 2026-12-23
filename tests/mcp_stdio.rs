//! 经真实 CLI 子进程验证 MCP 握手、检索和错误契约；不调用外部模型或服务。

use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(30);

async fn exchange(root: &Path, requests: &[Value], close_before_replies: bool) -> Vec<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_starcode-cli"))
        .args(["mcp", "serve"])
        .current_dir(root)
        .env("STAR_LOG_ENABLED", "0")
        .env_remove("STAR_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("MCP child process");
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut replies = BufReader::new(child.stdout.take().expect("child stdout")).lines();
    let mut stderr = child.stderr.take().expect("child stderr");
    let errors = tokio::spawn(async move {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).await.expect("child stderr");
        bytes
    });

    for request in requests {
        let line = format!("{request}\n");
        stdin.write_all(line.as_bytes()).await.expect("MCP request");
    }
    stdin.flush().await.expect("flush MCP requests");
    let stdin = if close_before_replies {
        drop(stdin);
        None
    } else {
        Some(stdin)
    };

    let mut output = Vec::new();
    for request in requests {
        let line = timeout(DEADLINE, replies.next_line())
            .await
            .expect("MCP response deadline")
            .expect("MCP response read")
            .expect("MCP must respond to every request before EOF");
        let response: Value = serde_json::from_str(&line).expect("JSON-RPC stdout only");
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], request["id"], "{response}");
        output.push(response);
    }
    drop(stdin);
    assert!(
        timeout(DEADLINE, replies.next_line())
            .await
            .expect("MCP stdout close deadline")
            .expect("MCP stdout close")
            .is_none(),
        "server must not emit unsolicited stdout after replies"
    );
    let status = timeout(DEADLINE, child.wait())
        .await
        .expect("MCP shutdown deadline")
        .expect("MCP child status");
    let errors = errors.await.expect("stderr task");
    assert!(status.success(), "{}", String::from_utf8_lossy(&errors));
    output
}

fn initialize(id: i64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "integration-test", "version": "1"}
        }
    })
}

#[tokio::test]
async fn tool_listing_requires_initialization() {
    let project = tempfile::tempdir().expect("project");
    let output = exchange(
        project.path(),
        &[json!({"jsonrpc": "2.0", "id": "before-init", "method": "tools/list"})],
        false,
    )
    .await;

    assert_eq!(output[0]["error"]["code"], -32002);
    assert!(output[0].get("result").is_none());
}

#[tokio::test]
async fn handshake_lists_the_actual_tools_and_answers_ping() {
    let project = tempfile::tempdir().expect("project");
    let output = exchange(
        project.path(),
        &[
            initialize(1),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": "health", "method": "ping"}),
        ],
        false,
    )
    .await;

    assert_eq!(
        output[0]["result"]["serverInfo"]["name"],
        "starcode-context-engine"
    );
    let tools = output[1]["result"]["tools"].as_array().expect("tool list");
    let names: Vec<_> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["search_code", "trace_call_chain"]);
    assert_eq!(tools[0]["inputSchema"]["required"], json!(["query"]));
    assert_eq!(output[2]["result"], json!({}));
}

#[tokio::test]
async fn search_call_round_trips_through_the_real_context_engine() {
    let project = tempfile::tempdir().expect("project");
    std::fs::write(
        project.path().join("fixture.rs"),
        "pub fn nebula_search_marker() -> bool { true }\n",
    )
    .expect("search fixture");
    let output = exchange(
        project.path(),
        &[
            initialize(1),
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "search_code", "arguments": {"query": "nebula_search_marker"}}
            }),
        ],
        false,
    )
    .await;

    let text = output[1]["result"]["content"][0]["text"]
        .as_str()
        .expect("search text");
    assert!(text.contains("fixture.rs:"), "{text}");
    assert!(text.contains("pub fn nebula_search_marker"), "{text}");
    assert!(output[1].get("error").is_none(), "{}", output[1]);
}

#[tokio::test]
async fn missing_arguments_and_unknown_tools_have_distinct_errors() {
    let project = tempfile::tempdir().expect("project");
    let output = exchange(
        project.path(),
        &[
            initialize(1),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "search_code"}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "not_a_tool"}}),
        ],
        false,
    )
    .await;

    assert_eq!(output[1]["error"]["code"], -32602);
    assert_eq!(output[2]["error"]["code"], -32601);
    assert!(output[1].get("result").is_none());
    assert!(output[2].get("result").is_none());
}

#[tokio::test]
async fn stdin_eof_drains_all_already_accepted_requests() {
    let project = tempfile::tempdir().expect("project");
    let mut requests = vec![initialize(1)];
    requests.extend((2..=20).map(|id| json!({"jsonrpc": "2.0", "id": id, "method": "ping"})));
    let output = exchange(project.path(), &requests, true).await;

    assert_eq!(output.len(), requests.len());
    for response in &output[1..] {
        assert_eq!(response["result"], json!({}));
    }
}

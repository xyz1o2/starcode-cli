use crate::core::mcp::client::McpClient;
use crate::core::mcp::request::{CancelOutcome, RequestHandle, RequestId, RequestStatus};
use crate::core::mcp::transport::{
    SseTransport, StdioTransport, StreamableHttpTransport, Transport,
};
use crate::core::mcp::types::{
    MCPPrompt, MCPPromptArgument, MCPResource, MCPResourceContent, MCPServerConfig,
    MCPServerStatus, MCPTool, McpError, TransportConfig,
};
use std::sync::Arc;
use tokio::sync::Mutex;

#[cfg(test)]
type TestTransportFactory =
    Arc<dyn Fn(&TransportConfig) -> Result<Box<dyn Transport>, McpError> + Send + Sync>;

#[derive(Clone)]
pub struct MCPServer {
    pub name: String,
    pub config: MCPServerConfig,
    pub tools: Vec<MCPTool>,
    pub resources: Vec<MCPResource>,
    pub prompts: Vec<MCPPrompt>,
    client: Option<Arc<Mutex<McpClient>>>,
    pub status: MCPServerStatus,
    pub last_error: Option<String>,
    pub last_discovered_at: Option<i64>,
    is_refreshing_tools: bool,
    pending_tool_refresh: bool,
    is_refreshing_resources: bool,
    pending_resource_refresh: bool,
    is_refreshing_prompts: bool,
    pending_prompt_refresh: bool,
    #[cfg(test)]
    transport_factory: Option<TestTransportFactory>,
    retry_count: u32,
    max_retries: u32,
    last_retry_at: Option<i64>,
    base_retry_delay_ms: u64,
    cached_mcp_skills: Vec<(String, String)>,
}

impl Drop for MCPServer {
    fn drop(&mut self) {
        // 撤销服务后仍允许已派发请求完成；最后一个连接所有者才关闭传输。
        let Some(client) = self
            .client
            .as_ref()
            .filter(|client| Arc::strong_count(client) == 1)
        else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let client = client.clone();
            runtime.spawn(async move {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    client.lock().await.close().await
                })
                .await;
            });
        }
    }
}

impl MCPServer {
    pub fn new(config: MCPServerConfig) -> Self {
        MCPServer {
            name: config.name.clone(),
            config,
            tools: Vec::new(),
            resources: Vec::new(),
            prompts: Vec::new(),
            client: None,
            status: MCPServerStatus::Disconnected,
            last_error: None,
            last_discovered_at: None,
            is_refreshing_tools: false,
            pending_tool_refresh: false,
            is_refreshing_resources: false,
            pending_resource_refresh: false,
            is_refreshing_prompts: false,
            pending_prompt_refresh: false,
            #[cfg(test)]
            transport_factory: None,
            retry_count: 0,
            max_retries: 5,
            last_retry_at: None,
            base_retry_delay_ms: 1000,
            cached_mcp_skills: Vec::new(),
        }
    }

    pub fn add_tool(&mut self, tool: MCPTool) {
        self.tools.push(tool);
    }

    pub fn add_resource(&mut self, resource: MCPResource) {
        self.resources.push(resource);
    }

    pub fn get_tools(&self) -> &[MCPTool] {
        &self.tools
    }

    pub fn get_resources(&self) -> &[MCPResource] {
        &self.resources
    }

    pub fn get_prompts(&self) -> &[MCPPrompt] {
        &self.prompts
    }

    fn build_transport(&self, t: &TransportConfig) -> Result<Box<dyn Transport>, McpError> {
        #[cfg(test)]
        if let Some(factory) = &self.transport_factory {
            return factory(t);
        }

        match t.transport_type.as_str() {
            "stdio" => Ok(Box::new(StdioTransport::new(t)?)),
            "sse" => Ok(Box::new(SseTransport::new(t)?)),
            "streamable_http" | "http" => Ok(Box::new(StreamableHttpTransport::new(t)?)),
            other => Err(format!("unsupported MCP transport: {}", other).into()),
        }
    }

    async fn ensure_connected(&mut self) -> Result<(), McpError> {
        if self.client.is_some() {
            return Ok(());
        }
        let t = &self.config.transport;

        // Any failure while constructing/starting/initialising the client must
        // leave the server in Error (never stuck at Connecting) so callers can
        // see why the connection failed and retry cleanly.
        self.status = MCPServerStatus::Connecting;
        let connection: Result<McpClient, McpError> = async {
            let mut client = McpClient::new(self.build_transport(t)?);
            client.start().await?;
            client.ensure_initialized().await?;
            Ok(client)
        }
        .await;

        match connection {
            Ok(client) => {
                self.client = Some(Arc::new(Mutex::new(client)));
                self.status = MCPServerStatus::Connected;
                self.last_error = None;
                Ok(())
            }
            Err(e) => {
                self.status = MCPServerStatus::Error;
                self.last_error = Some(e.to_string());
                Err(e)
            }
        }
    }

    pub async fn disconnect(&mut self) {
        if let Some(client) = self.client.take() {
            let mut client = client.lock().await;
            let _ = client.close().await;
        }
        self.status = MCPServerStatus::Disconnected;
    }

    pub async fn discover(&mut self) -> Result<(), McpError> {
        self.refresh_tools().await?;
        self.refresh_resources().await?;
        self.refresh_prompts().await?;
        self.last_discovered_at = Some(chrono::Utc::now().timestamp());
        Ok(())
    }

    pub async fn refresh_tools(&mut self) -> Result<(), McpError> {
        if self.is_refreshing_tools {
            self.pending_tool_refresh = true;
            return Ok(());
        }
        self.is_refreshing_tools = true;

        if let Err(e) = self.ensure_connected().await {
            self.is_refreshing_tools = false;
            return Err(e);
        }

        let mut last_err: Option<String> = None;
        loop {
            self.pending_tool_refresh = false;

            let cli_arc = if let Some(c) = self.client.as_ref() {
                c.clone()
            } else {
                last_err = Some("MCP client not connected".to_string());
                break;
            };
            let mut cli = cli_arc.lock().await;
            if let Err(e) = cli.ensure_initialized().await {
                last_err = Some(e.to_string());
                break;
            }
            cli.tool_list_changed_seen = false;
            let req = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "tools/list"
            });

            let result = match cli.send_and_wait(req).await {
                Ok(v) => v,
                Err(e) => {
                    last_err = Some(e.to_string());
                    break;
                }
            };
            if cli.tool_list_changed_seen {
                self.pending_tool_refresh = true;
            }
            let tools = match result.get("tools").and_then(|v| v.as_array()).cloned() {
                Some(v) => v,
                None => {
                    last_err = Some("mcp tools/list response missing tools field".to_string());
                    break;
                }
            };

            let mut out: Vec<MCPTool> = Vec::new();
            let mut first_raw: Option<serde_json::Value> = None;
            for t in tools {
                if first_raw.is_none() {
                    first_raw = Some(t.clone());
                }

                let name = if let Some(s) = t.as_str() {
                    s.to_string()
                } else {
                    t.get("name")
                        .and_then(|v| v.as_str())
                        .or_else(|| t.get("tool").and_then(|v| v.as_str()))
                        .or_else(|| t.get("id").and_then(|v| v.as_str()))
                        .or_else(|| {
                            t.get("function")
                                .and_then(|v| v.get("name"))
                                .and_then(|v| v.as_str())
                        })
                        .unwrap_or("")
                        .to_string()
                };
                if name.trim().is_empty() {
                    continue;
                }

                let description = t
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let input_schema = t
                    .get("inputSchema")
                    .or_else(|| t.get("input_schema"))
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({"type":"object"}));
                out.push(MCPTool {
                    name,
                    description,
                    input_schema,
                    annotations: t.get("annotations").cloned(),
                    meta: t.get("_meta").cloned(),
                });
            }

            self.tools = out;

            if !self.pending_tool_refresh {
                break;
            }
        }

        self.is_refreshing_tools = false;
        if let Some(e) = last_err {
            self.status = MCPServerStatus::Error;
            self.last_error = Some(e.clone());
            return Err(e.into());
        }
        self.status = MCPServerStatus::Connected;
        self.last_error = None;
        Ok(())
    }

    pub async fn refresh_resources(&mut self) -> Result<(), McpError> {
        if self.is_refreshing_resources {
            self.pending_resource_refresh = true;
            return Ok(());
        }
        self.is_refreshing_resources = true;

        if let Err(e) = self.ensure_connected().await {
            self.is_refreshing_resources = false;
            return Err(e);
        }

        let mut last_err: Option<String> = None;
        loop {
            self.pending_resource_refresh = false;

            let cli_arc = if let Some(c) = self.client.as_ref() {
                c.clone()
            } else {
                last_err = Some("MCP client not connected".to_string());
                break;
            };
            let mut cli = cli_arc.lock().await;
            if let Err(e) = cli.ensure_initialized().await {
                last_err = Some(e.to_string());
                break;
            }
            cli.resource_list_changed_seen = false;
            let req = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "resources/list"
            });
            let result = match cli.send_and_wait(req).await {
                Ok(v) => v,
                Err(e) => {
                    last_err = Some(e.to_string());
                    break;
                }
            };
            if cli.resource_list_changed_seen {
                self.pending_resource_refresh = true;
            }
            let resources = result
                .get("resources")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();

            let mut out: Vec<MCPResource> = Vec::new();
            for r in resources {
                let uri = r
                    .get("uri")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if uri.is_empty() {
                    continue;
                }
                let name = r
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let mime_type = r
                    .get("mimeType")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let description = r
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                out.push(MCPResource {
                    uri,
                    name,
                    mime_type,
                    description,
                });
            }
            self.resources = out;

            if !self.pending_resource_refresh {
                break;
            }
        }

        self.is_refreshing_resources = false;
        if let Some(e) = last_err {
            self.status = MCPServerStatus::Error;
            self.last_error = Some(e.clone());
            return Err(e.into());
        }
        self.status = MCPServerStatus::Connected;
        self.last_error = None;
        Ok(())
    }

    pub async fn refresh_prompts(&mut self) -> Result<(), McpError> {
        if self.is_refreshing_prompts {
            self.pending_prompt_refresh = true;
            return Ok(());
        }

        self.ensure_connected().await?;
        self.is_refreshing_prompts = true;
        let mut last_err: Option<String> = None;

        loop {
            self.pending_prompt_refresh = false;

            let cli_arc = if let Some(c) = self.client.as_ref() {
                c.clone()
            } else {
                last_err = Some("MCP client not connected".to_string());
                break;
            };
            let mut cli = cli_arc.lock().await;
            if let Err(e) = cli.ensure_initialized().await {
                last_err = Some(e.to_string());
                break;
            }
            cli.prompt_list_changed_seen = false;
            let req = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "prompts/list"
            });

            let result = match cli.send_and_wait(req).await {
                Ok(v) => v,
                Err(e) => {
                    // Ignore errors if prompts/list is not supported
                    if e.to_string().contains("Method not found") {
                        self.prompts = Vec::new();
                        break;
                    }
                    last_err = Some(e.to_string());
                    break;
                }
            };
            if cli.prompt_list_changed_seen {
                self.pending_prompt_refresh = true;
            }
            let prompts = result
                .get("prompts")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();

            let mut out: Vec<MCPPrompt> = Vec::new();
            for p in prompts {
                let name = p
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    continue;
                }
                let description = p
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let arguments = p.get("arguments").and_then(|v| v.as_array()).map(|arr| {
                    arr.iter()
                        .map(|a| MCPPromptArgument {
                            name: a
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            description: a
                                .get("description")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            required: a.get("required").and_then(|v| v.as_bool()),
                        })
                        .collect()
                });

                out.push(MCPPrompt {
                    name,
                    description,
                    arguments,
                });
            }
            self.prompts = out;

            if !self.pending_prompt_refresh {
                break;
            }
        }

        if let Some(e) = last_err {
            self.last_error = Some(e);
        }
        Ok(())
    }

    pub async fn call_tool(
        &mut self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, McpError> {
        self.ensure_connected().await?;
        let cli_arc = self
            .client
            .as_ref()
            .ok_or("MCP client not connected")?
            .clone();
        let mut cli = cli_arc.lock().await;
        match cli.call_tool(tool_name, arguments.clone()).await {
            Ok(result) => {
                drop(cli);
                self.reset_reconnect();
                Ok(result)
            }
            Err(e) => {
                drop(cli);
                // 重连只恢复后续请求，绝不重发当前调用：传输错误也可能发生在
                // 服务端完成副作用后、响应送达前，结果不确定时重复执行并不安全。
                if e.downcast_ref::<crate::core::mcp::types::McpJsonRpcError>()
                    .is_some()
                {
                    return Err(e);
                }
                match self.try_reconnect().await {
                    Ok(()) => Err(e),
                    Err(reconnect_error) => {
                        Err(crate::core::mcp::types::join_call_and_reconnect_errors(
                            &e,
                            &reconnect_error,
                        ))
                    }
                }
            }
        }
    }

    /// 发起带 request id 的调用；返回的句柄可交给上层在等待与取消之间选择。
    pub async fn begin_tool_call(
        &mut self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<RequestHandle, McpError> {
        self.ensure_connected().await?;
        let cli_arc = self
            .client
            .as_ref()
            .ok_or("MCP client not connected")?
            .clone();
        let mut cli = cli_arc.lock().await;
        cli.begin_tool_call(tool_name, arguments).await
    }

    pub async fn cancel_request(&self, id: RequestId) -> CancelOutcome {
        let Some(cli_arc) = self.client.clone() else {
            return CancelOutcome::Unavailable {
                id,
                reason: "MCP 客户端未连接；远端状态未知".to_string(),
            };
        };
        let cli = cli_arc.lock().await;
        cli.cancel_request(id).await
    }

    pub fn request_status(&self, id: RequestId) -> Option<RequestStatus> {
        let cli_arc = self.client.clone()?;
        let cli = cli_arc.try_lock().ok()?;
        cli.request_status(id)
    }

    /// 连接故障或取消不可达时，只声明远端状态未知，不宣称成功停止。
    pub fn mark_remote_unknown(&mut self, reason: &str) {
        self.status = MCPServerStatus::Error;
        self.last_error = Some(reason.to_string());
    }

    pub async fn get_prompt(
        &mut self,
        name: &str,
        arguments: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, McpError> {
        self.ensure_connected().await?;
        let cli_arc = self
            .client
            .as_ref()
            .ok_or("MCP client not connected")?
            .clone();
        let mut cli = cli_arc.lock().await;
        cli.get_prompt(name, arguments).await
    }

    pub async fn read_resource(&mut self, uri: &str) -> Result<Vec<MCPResourceContent>, McpError> {
        self.ensure_connected().await?;
        let cli_arc = self
            .client
            .as_ref()
            .ok_or("MCP client not connected")?
            .clone();
        let mut cli = cli_arc.lock().await;
        cli.read_resource(uri).await
    }

    pub fn reset_reconnect(&mut self) {
        self.retry_count = 0;
        self.last_retry_at = None;
    }

    pub async fn try_reconnect(&mut self) -> Result<(), McpError> {
        if self.retry_count >= self.max_retries {
            return Err(format!(
                "Max retries ({}) exhausted for server {}",
                self.max_retries, self.name
            )
            .into());
        }

        let delay_ms = std::cmp::min(self.base_retry_delay_ms * (1u64 << self.retry_count), 30000);

        if let Some(last) = self.last_retry_at {
            let now = chrono::Utc::now().timestamp_millis();
            if (now - last) < delay_ms as i64 {
                return Err("Retry too soon".into());
            }
        }

        self.disconnect().await;
        match self.ensure_connected().await {
            Ok(()) => {
                self.retry_count = 0;
                self.last_retry_at = None;
                Ok(())
            }
            Err(e) => {
                self.retry_count += 1;
                self.last_retry_at = Some(chrono::Utc::now().timestamp_millis());
                Err(e)
            }
        }
    }

    pub async fn discover_mcp_skills(&mut self) -> Result<Vec<(String, String)>, McpError> {
        self.refresh_resources().await?;

        let skill_resources: Vec<MCPResource> = self
            .resources
            .iter()
            .filter(|r| r.uri.starts_with("skill://"))
            .cloned()
            .collect();

        let mut skills: Vec<(String, String)> = Vec::new();

        for res in skill_resources {
            let uri = &res.uri;
            let name = res.name.clone();

            match self.read_resource(uri).await {
                Ok(contents) => {
                    for content in contents {
                        if let Some(text) = content.text {
                            skills.push((name.clone(), text));
                        }
                    }
                }
                Err(e) => {
                    eprintln!("Warning: Failed to read skill resource {}: {}", uri, e);
                }
            }
        }

        self.cached_mcp_skills = skills.clone();
        Ok(skills)
    }

    pub fn get_mcp_skills(&self) -> &[(String, String)] {
        &self.cached_mcp_skills
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::mcp::transport::Transport;
    use crate::core::mcp::types::TransportConfig;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn protocol_error_preserves_details_without_reconnecting_or_replaying() {
        use crate::core::mcp::test_support::{McpFixture, ToolReply};
        use crate::core::mcp::types::McpJsonRpcError;
        use serde_json::json;

        let details = json!({"field": "libraryName", "received": "18"});
        let fixture = McpFixture::start(ToolReply::ProtocolError(json!({
            "code": -32602, "message": "invalid remote arguments", "data": details
        })))
        .await;
        let mut server = MCPServer::new(fixture.config.clone());
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            server.call_tool("inspect", json!({"libraryName": "react"})),
        )
        .await
        .expect("protocol fixture timed out")
        .expect_err("protocol error must fail");
        let diagnostics = fixture.diagnostics().await;
        let error = error
            .downcast_ref::<McpJsonRpcError>()
            .unwrap_or_else(|| panic!("expected typed JSON-RPC error, got {error}; {diagnostics}"));
        assert_eq!(error.code, Some(-32602));
        assert_eq!(error.message, "invalid remote arguments");
        assert_eq!(error.data.as_ref(), Some(&details));
        assert_eq!(server.status, MCPServerStatus::Connected);
        assert_eq!(server.retry_count, 0);
        let requests = fixture.requests().await;
        assert_eq!(
            requests
                .iter()
                .filter(|v| v["method"] == "initialize")
                .count(),
            1
        );
        assert_eq!(
            requests
                .iter()
                .filter(|v| v["method"] == "tools/call")
                .count(),
            1
        );
        assert!(fixture.side_effects().await.is_empty());
        server.disconnect().await;
        fixture.shutdown().await;
    }

    #[derive(Default)]
    struct LostResponseState {
        tools_calls: Vec<serde_json::Value>,
        pending: Option<(u64, String)>,
        notify: Arc<Notify>,
    }

    struct LostResponseTransport {
        state: Arc<Mutex<LostResponseState>>,
        fail_tools_call: bool,
    }

    #[async_trait::async_trait]
    impl Transport for LostResponseTransport {
        async fn start(&self) -> Result<(), McpError> {
            Ok(())
        }

        async fn send(&self, message: serde_json::Value) -> Result<(), McpError> {
            let method = message["method"].as_str().unwrap_or("").to_string();
            if method == "tools/call" {
                self.state
                    .lock()
                    .await
                    .tools_calls
                    .push(message["params"]["arguments"].clone());
                if self.fail_tools_call {
                    return Err("lost tool response".into());
                }
            }
            if message.get("id").is_some() {
                let mut state = self.state.lock().await;
                state.pending = Some((message["id"].as_u64().unwrap_or(0), method));
                state.notify.notify_one();
            }
            Ok(())
        }

        async fn receive(&self) -> Result<Option<serde_json::Value>, McpError> {
            let notify = self.state.lock().await.notify.clone();
            loop {
                let pending = self.state.lock().await.pending.take();
                let Some((id, method)) = pending else {
                    notify.notified().await;
                    continue;
                };
                let result = match method.as_str() {
                    "initialize" => serde_json::json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "serverInfo": {"name": "scripted", "version": "1"}
                    }),
                    "tools/call" => serde_json::json!({"content": []}),
                    _ => serde_json::json!({}),
                };
                return Ok(Some(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result
                })));
            }
        }

        async fn close(&self) -> Result<(), McpError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn lost_tool_response_reconnects_without_replaying_the_call() {
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let config: MCPServerConfig = serde_json::from_value(json!({
            "name": "scripted-regression",
            "transport": {"type": "http", "url": "http://127.0.0.1:1/mcp"}
        }))
        .expect("scripted MCP config");
        let mut server = MCPServer::new(config);
        let connections = Arc::new(AtomicUsize::new(0));
        let observed = Arc::new(Mutex::new(LostResponseState::default()));
        let factory_connections = connections.clone();
        let factory_observed = observed.clone();
        server.transport_factory = Some(Arc::new(move |_| {
            let index = factory_connections.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(LostResponseTransport {
                state: factory_observed.clone(),
                fail_tools_call: index == 0,
            }))
        }));

        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            server.call_tool("inspect", json!({"libraryName": "react"})),
        )
        .await
        .expect("scripted response loss timed out")
        .expect_err("lost response must fail");
        assert!(error.to_string().contains("lost tool response"), "{error}");
        assert_eq!(server.status, MCPServerStatus::Connected);
        assert_eq!(server.retry_count, 0);
        assert_eq!(connections.load(Ordering::SeqCst), 2);
        assert_eq!(
            observed.lock().await.tools_calls,
            vec![json!({"libraryName": "react"})],
            "a lost response must never replay the tool call"
        );
        server.disconnect().await;
    }

    struct FailedCallTransport {
        pending_id: Arc<std::sync::atomic::AtomicU64>,
    }

    #[async_trait::async_trait]
    impl Transport for FailedCallTransport {
        async fn start(&self) -> Result<(), McpError> {
            Ok(())
        }

        async fn send(&self, message: serde_json::Value) -> Result<(), McpError> {
            // 初始化在 send 阶段成功，工具调用失败；不用子进程或网络。
            if message["method"] == "tools/call" {
                Err("original tool transport failure".into())
            } else {
                if let Some(id) = message["id"].as_u64() {
                    self.pending_id
                        .store(id, std::sync::atomic::Ordering::SeqCst);
                }
                Ok(())
            }
        }

        async fn receive(&self) -> Result<Option<serde_json::Value>, McpError> {
            loop {
                let id = self.pending_id.swap(0, std::sync::atomic::Ordering::SeqCst);
                if id != 0 {
                    return Ok(Some(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {}
                    })));
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }

        async fn close(&self) -> Result<(), McpError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn tool_failure_preserves_reconnect_reason_at_server_boundary() {
        for exhausted in [false, true] {
            let mut server = MCPServer::new(MCPServerConfig {
                name: "local-error-test".into(),
                transport: TransportConfig {
                    transport_type: "unsupported-test-transport".into(),
                    command: None,
                    args: None,
                    env: None,
                    url: None,
                    headers: None,
                },
                command: None,
                args: None,
                env: None,
                disabled: None,
            });
            server.client = Some(Arc::new(Mutex::new(McpClient::new(Box::new(
                FailedCallTransport {
                    pending_id: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                },
            )))));
            if exhausted {
                server.retry_count = server.max_retries;
            }
            let error = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                server.call_tool("inspect", serde_json::json!({})),
            )
            .await
            .unwrap()
            .unwrap_err()
            .to_string();
            assert!(error.contains("original tool transport failure"), "{error}");
            if exhausted {
                assert!(error.contains("Max retries (5) exhausted"), "{error}");
            } else {
                assert!(error.contains("unsupported MCP transport"), "{error}");
            }
        }
    }

    #[tokio::test]
    async fn failed_connection_rolls_back_to_error_instead_of_staying_connecting() {
        let mut server = MCPServer::new(MCPServerConfig {
            name: "failed-connection-test".into(),
            transport: TransportConfig {
                transport_type: "http".into(),
                command: None,
                args: None,
                env: None,
                // Port 1 is reserved and has no listener; initialization must fail.
                url: Some("http://127.0.0.1:1/mcp".into()),
                headers: None,
            },
            command: None,
            args: None,
            env: None,
            disabled: None,
        });

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            server.call_tool("inspect", serde_json::json!({})),
        )
        .await
        .expect("failed connection test timed out");

        assert!(result.is_err(), "unreachable MCP server must fail");
        assert_eq!(
            server.status,
            MCPServerStatus::Error,
            "failed connection must roll back to Error, not stay Connecting"
        );
        assert!(
            server.last_error.is_some(),
            "failed connection must record last_error"
        );
    }
}

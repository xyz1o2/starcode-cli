use crate::core::mcp::request::{
    CancelOutcome, CancellationSupport, RequestController, RequestHandle, RequestId, RequestStatus,
};
use crate::core::mcp::transport::Transport;
use crate::core::mcp::types::{MCPResourceContent, McpError};
use serde_json::Value;
use std::sync::Arc;
use tokio::time::{timeout, Duration};

pub struct McpClient {
    transport: Arc<dyn Transport>,
    controller: RequestController,
    pub next_id: u64,
    initialized: bool,
    pub cancellation_support: CancellationSupport,
    pub tool_list_changed_seen: bool,
    pub resource_list_changed_seen: bool,
    pub prompt_list_changed_seen: bool,
}

impl McpClient {
    pub fn new(transport: Box<dyn Transport>) -> Self {
        let transport: Arc<dyn Transport> = Arc::from(transport);
        let controller = RequestController::new(Arc::clone(&transport));
        Self {
            transport,
            controller,
            next_id: 1,
            initialized: false,
            cancellation_support: CancellationSupport::Unknown,
            tool_list_changed_seen: false,
            resource_list_changed_seen: false,
            prompt_list_changed_seen: false,
        }
    }

    pub async fn start(&mut self) -> Result<(), McpError> {
        self.transport.start().await
    }

    pub async fn ensure_initialized(&mut self) -> Result<(), McpError> {
        if self.initialized {
            return Ok(());
        }

        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "clientInfo": {"name": "starcode-cli", "version": "0.1.0"},
                "capabilities": {}
            }
        });
        self.next_id += 1;
        let result = self.send_and_wait(req).await?;
        self.cancellation_support = CancellationSupport::from_initialize_result(&result);
        self.controller
            .set_cancellation_support(self.cancellation_support);

        let notif = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        self.send_notification(notif).await?;

        self.initialized = true;
        Ok(())
    }

    pub async fn send_notification(&mut self, msg: Value) -> Result<(), McpError> {
        self.transport.send(msg).await
    }

    pub async fn ping(&mut self) -> Result<(), McpError> {
        self.ensure_initialized().await?;
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": "ping"
        });
        self.next_id += 1;
        self.send_and_wait(req).await.map(|_| ())
    }

    pub async fn send_and_wait(&mut self, msg: Value) -> Result<Value, McpError> {
        let handle = self.controller.begin_request(msg)?;
        let result = timeout(Duration::from_secs(60), handle.wait())
            .await
            .map_err(|_| -> McpError { "MCP 调用超过 60 秒；远端结果未知".into() })??;

        let flags = self.controller.notification_state().take();
        if flags.tool_list_changed {
            self.tool_list_changed_seen = true;
        }
        if flags.resource_list_changed {
            self.resource_list_changed_seen = true;
        }
        if flags.prompt_list_changed {
            self.prompt_list_changed_seen = true;
        }
        Ok(result)
    }

    pub fn cancellation_support(&self) -> CancellationSupport {
        self.cancellation_support
    }

    pub fn transport_handle(&self) -> Arc<dyn Transport> {
        Arc::clone(&self.transport)
    }

    /// 发起带显式 request id 的请求，调用方可以边等待边取消。
    pub async fn begin_cancellable_request(
        &mut self,
        msg: Value,
    ) -> Result<RequestHandle, McpError> {
        self.controller.begin_request(msg)
    }

    /// 发起可由 request id 取消的 `tools/call`。
    pub async fn begin_tool_call(
        &mut self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<RequestHandle, McpError> {
        self.ensure_initialized().await?;

        let args_obj = match arguments {
            serde_json::Value::Object(m) => serde_json::Value::Object(m),
            _ => serde_json::json!({}),
        };
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": args_obj
            }
        });
        self.next_id += 1;
        self.controller.begin_request(req)
    }

    pub async fn cancel_request(&self, id: RequestId) -> CancelOutcome {
        self.controller.cancel_request(id).await
    }

    pub fn request_status(&self, id: RequestId) -> Option<RequestStatus> {
        self.controller.request_status(id)
    }

    pub async fn close(&mut self) -> Result<(), McpError> {
        self.controller.shutdown();
        self.transport.close().await
    }

    pub async fn call_tool(
        &mut self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, McpError> {
        self.ensure_initialized().await?;

        let args_obj = match arguments {
            serde_json::Value::Object(m) => serde_json::Value::Object(m),
            _ => serde_json::json!({}),
        };

        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": args_obj
            }
        });
        self.next_id += 1;
        self.send_and_wait(req).await
    }

    pub async fn get_prompt(
        &mut self,
        name: &str,
        arguments: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, McpError> {
        self.ensure_initialized().await?;

        let mut params = serde_json::json!({ "name": name });
        if let Some(args) = arguments {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("arguments".to_string(), args);
            }
        }

        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": "prompts/get",
            "params": params
        });
        self.next_id += 1;
        self.send_and_wait(req).await
    }

    pub async fn read_resource(&mut self, uri: &str) -> Result<Vec<MCPResourceContent>, McpError> {
        self.ensure_initialized().await?;

        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": "resources/read",
            "params": {
                "uri": uri
            }
        });
        self.next_id += 1;

        let result = self.send_and_wait(req).await?;

        let contents = result
            .get("contents")
            .and_then(|v| v.as_array())
            .cloned()
            .ok_or("resources/read missing contents")?;

        let mut out = Vec::new();
        for c in contents {
            let uri = c
                .get("uri")
                .and_then(|v| v.as_str())
                .ok_or("resource content missing uri")?
                .to_string();
            let mime_type = c
                .get("mimeType")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let text = c
                .get("text")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let blob = c
                .get("blob")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            out.push(MCPResourceContent {
                uri,
                mime_type,
                text,
                blob,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::mcp::transport::Transport;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use tokio::sync::{Mutex, Notify};

    struct CapturingTransport {
        sent: Arc<Mutex<Vec<Value>>>,
        response: Arc<Mutex<Option<Value>>>,
        notify: Arc<Notify>,
        closed: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl Transport for CapturingTransport {
        async fn start(&self) -> Result<(), McpError> {
            Ok(())
        }

        async fn send(&self, message: Value) -> Result<(), McpError> {
            *self.response.lock().await = Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {"content": []}
            }));
            self.sent.lock().await.push(message);
            self.notify.notify_one();
            Ok(())
        }

        async fn receive(&self) -> Result<Option<Value>, McpError> {
            loop {
                let next = self.response.lock().await.take();
                if next.is_some() {
                    return Ok(next);
                }
                if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
                    return Ok(None);
                }
                self.notify.notified().await;
            }
        }

        async fn close(&self) -> Result<(), McpError> {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            self.notify.notify_waiters();
            Ok(())
        }
    }

    struct FixedReplyTransport {
        reply: Value,
        sent: Arc<Mutex<Vec<Value>>>,
        response: Arc<Mutex<Option<Value>>>,
        notify: Arc<Notify>,
        closed: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl Transport for FixedReplyTransport {
        async fn start(&self) -> Result<(), McpError> {
            Ok(())
        }

        async fn send(&self, message: Value) -> Result<(), McpError> {
            self.sent.lock().await.push(message.clone());
            *self.response.lock().await = Some(serde_json::json!({
                "jsonrpc": "2.0", "id": message["id"], "result": self.reply
            }));
            self.notify.notify_one();
            Ok(())
        }

        async fn receive(&self) -> Result<Option<Value>, McpError> {
            loop {
                let next = self.response.lock().await.take();
                if next.is_some() {
                    return Ok(next);
                }
                if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
                    return Ok(None);
                }
                self.notify.notified().await;
            }
        }

        async fn close(&self) -> Result<(), McpError> {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            self.notify.notify_waiters();
            Ok(())
        }
    }

    #[tokio::test]
    async fn tool_call_returns_remote_is_error_result_for_the_executor_to_classify() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let response = Arc::new(Mutex::new(None));
        let remote_result = serde_json::json!({
            "isError": true,
            "content": [{"type": "text", "text": "remote validation failure"}],
            "_meta": {"requestTag": "mcp-error-preserved"}
        });
        let mut client = McpClient::new(Box::new(FixedReplyTransport {
            reply: remote_result.clone(),
            sent: sent.clone(),
            response,
            notify: Arc::new(Notify::new()),
            closed: Arc::new(AtomicBool::new(false)),
        }));
        client.initialized = true;

        let result = client
            .call_tool("inspect", serde_json::json!({"libraryName": "react"}))
            .await
            .expect("isError is a tool result, not a JSON-RPC failure");
        assert_eq!(result, remote_result);
        assert_eq!(sent.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn call_tool_preserves_remote_argument_names_and_values() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let response = Arc::new(Mutex::new(None));
        let transport = CapturingTransport {
            sent: sent.clone(),
            response,
            notify: Arc::new(Notify::new()),
            closed: Arc::new(AtomicBool::new(false)),
        };
        let mut client = McpClient::new(Box::new(transport));
        client.initialized = true;

        let arguments = serde_json::json!({
            "libraryName": "react",
            "nestedOptions": {"includeBeta": true},
            "version": "18"
        });
        client
            .call_tool("resolve-library-id", arguments.clone())
            .await
            .expect("fixture call succeeds");

        let messages = sent.lock().await;
        assert_eq!(messages.len(), 1, "one tools/call RPC should be sent");
        assert_eq!(messages[0]["method"], "tools/call");
        assert_eq!(messages[0]["params"]["arguments"], arguments);
    }
}

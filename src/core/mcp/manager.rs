use crate::core::mcp::config::load_effective_mcp_config;
use crate::core::mcp::request::{CancelOutcome, RequestHandle, RequestId, RequestStatus};
use crate::core::mcp::server::MCPServer;
use crate::core::mcp::types::{
    MCPPrompt, MCPResource, MCPResourceContent, MCPServerConfig, MCPTool, McpError, TransportConfig,
};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

const PLUGIN_MCP_SERVER_PREFIX: &str = "plugin:";

/// 「刷新结果 + 工具缓存」→ 这次调用能不能继续。
///
/// 纯函数，好让"刷新失败不许变成 Tool not found"这条规则能直接被测，
/// 不必真的连一个 MCP server。
///
/// - 刷新失败 → 原样返回刷新错误。**不能**落到"工具不存在"的结论上：
///   那会把"没问成"说成"没有"。
/// - 刷新成功但缓存里没有这个工具 → `Tool X not found in server Y`。
/// - 刷新成功且工具在 → `Ok(())`，调用继续。
fn resolve_tool_call(
    server_name: &str,
    tool_name: &str,
    refresh: Result<(), McpError>,
    cached_tools: &[MCPTool],
) -> Result<(), McpError> {
    refresh?;
    if !cached_tools.iter().any(|t| t.name == tool_name) {
        return Err(format!("Tool {} not found in server {}", tool_name, server_name).into());
    }
    Ok(())
}

/// 服务表只保护映射；网络等待使用各服务自己的锁，互不阻塞。
#[derive(Clone)]
pub struct MCPManager {
    pub(crate) refresh_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) refreshing: Arc<std::sync::atomic::AtomicBool>,
    servers: Arc<RwLock<HashMap<String, Arc<tokio::sync::Mutex<MCPServer>>>>>,
    plugin_server_names: Arc<RwLock<Vec<String>>>,
    requests: Arc<std::sync::Mutex<HashMap<RequestId, (String, MCPServer)>>>,
}

pub(crate) async fn bounded<T>(
    operation: impl std::future::Future<Output = Result<T, McpError>>,
) -> Result<T, McpError> {
    tokio::time::timeout(std::time::Duration::from_secs(60), operation)
        .await
        .map_err(|_| -> McpError {
            "MCP operation exceeded 60 seconds; remote outcome is unknown".into()
        })?
}

impl MCPManager {
    pub fn new() -> Self {
        Self {
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            refreshing: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            servers: Arc::new(RwLock::new(HashMap::new())),
            plugin_server_names: Arc::new(RwLock::new(Vec::new())),
            requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    async fn server(&self, name: &str) -> Result<Arc<tokio::sync::Mutex<MCPServer>>, McpError> {
        self.servers
            .read()
            .await
            .get(name)
            .cloned()
            .ok_or_else(|| format!("Server {name} not found").into())
    }

    pub async fn add_server(&self, config: MCPServerConfig) -> Result<(), McpError> {
        self.servers.write().await.insert(
            config.name.clone(),
            Arc::new(tokio::sync::Mutex::new(MCPServer::new(config))),
        );
        Ok(())
    }
    pub async fn remove_server(&self, name: &str) -> Result<(), McpError> {
        self.servers.write().await.remove(name);
        Ok(())
    }
    pub async fn get_server(&self, name: &str) -> Option<MCPServer> {
        let server = self.server(name).await.ok()?;
        let snapshot = server.lock().await.clone();
        Some(snapshot)
    }
    pub async fn split_mcp_tool_name(&self, name: &str) -> Option<(String, String)> {
        let servers = self.servers.read().await;
        crate::core::mcp::split_mcp_tool_name_disambiguated(name, &|n| servers.contains_key(n))
    }
    pub async fn get_cached_tools(&self, name: &str) -> Option<Vec<MCPTool>> {
        Some(self.get_server(name).await?.tools.clone())
    }
    pub async fn get_cached_resources(&self, name: &str) -> Option<Vec<MCPResource>> {
        Some(self.get_server(name).await?.resources.clone())
    }
    pub async fn get_cached_prompts(&self, name: &str) -> Option<Vec<MCPPrompt>> {
        Some(self.get_server(name).await?.prompts.clone())
    }

    /// 各服务并发发现，总等待不随服务数线性累积；失败服务撤销缓存。
    pub async fn discover_all(&self) -> HashMap<String, String> {
        let entries: Vec<_> = self
            .servers
            .read()
            .await
            .iter()
            .map(|(n, s)| (n.clone(), s.clone()))
            .collect();
        futures::future::join_all(entries.into_iter().map(|(name, server)| async move {
            let result = bounded(async { server.lock().await.discover().await }).await;
            if result.is_err() {
                let mut server = server.lock().await;
                server.tools.clear();
                server.resources.clear();
                server.prompts.clear();
            }
            result.err().map(|error| (name, error.to_string()))
        }))
        .await
        .into_iter()
        .flatten()
        .collect()
    }
    pub async fn restart_server(&self, name: &str) -> Result<(), McpError> {
        bounded(async {
            let server = self.server(name).await?;
            let mut server = server.lock().await;
            server.disconnect().await;
            server.discover().await
        })
        .await
    }
    pub async fn call_tool(
        &self,
        name: &str,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, McpError> {
        let handle = self.call_tool_cancellable(name, tool, args).await?;
        let id = handle.id();
        let result = bounded(handle.wait()).await;
        if result.is_err() {
            self.cancel_request(name, id).await;
        }
        self.finish_request(id);
        result
    }
    pub async fn call_tool_cancellable(
        &self,
        name: &str,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<RequestHandle, McpError> {
        if self.refreshing.load(std::sync::atomic::Ordering::Acquire) {
            return Err("MCP refresh in progress; retry discovery after it finishes".into());
        }
        bounded(async {
            let shared = self.server(name).await?;
            let mut server = shared.lock().await;
            let refresh = server.refresh_tools().await;
            resolve_tool_call(name, tool, refresh, server.get_tools())?;
            // 等锁/刷新期间服务可能被撤销，派发前再次核对同一代映射。
            if self.refreshing.load(std::sync::atomic::Ordering::Acquire)
                || !self
                    .servers
                    .read()
                    .await
                    .get(name)
                    .is_some_and(|current| Arc::ptr_eq(current, &shared))
            {
                return Err("MCP server was removed or replaced before dispatch".into());
            }
            let handle = server.begin_tool_call(tool, args).await?;
            self.requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(handle.id(), (name.to_string(), server.clone()));
            Ok(handle)
        })
        .await
    }
    pub(crate) fn finish_request(&self, id: RequestId) {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }
    pub async fn cancel_request(&self, name: &str, id: RequestId) -> CancelOutcome {
        let captured = self
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .filter(|(n, _)| n == name)
            .map(|(_, s)| s.clone());
        let server = match captured {
            Some(s) => Some(s),
            None => self.get_server(name).await,
        };
        match server {
            Some(server) => server.cancel_request(id).await,
            None => CancelOutcome::Unavailable {
                id,
                reason: format!("Server {name} unavailable; remote outcome is unknown"),
            },
        }
    }
    pub async fn request_status(&self, name: &str, id: RequestId) -> Option<RequestStatus> {
        let captured = self
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .filter(|(n, _)| n == name)
            .map(|(_, s)| s.clone());
        match captured {
            Some(s) => s.request_status(id),
            None => self.get_server(name).await?.request_status(id),
        }
    }
    pub async fn get_prompt(
        &self,
        name: &str,
        prompt: &str,
        args: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, McpError> {
        bounded(async {
            self.server(name)
                .await?
                .lock()
                .await
                .get_prompt(prompt, args)
                .await
        })
        .await
    }
    pub async fn read_resource(
        &self,
        name: &str,
        uri: &str,
    ) -> Result<Vec<MCPResourceContent>, McpError> {
        bounded(async {
            self.server(name)
                .await?
                .lock()
                .await
                .read_resource(uri)
                .await
        })
        .await
    }
    pub async fn list_tools(&self, name: &str) -> Result<Vec<MCPTool>, McpError> {
        bounded(async {
            let shared = self.server(name).await?;
            let mut s = shared.lock().await;
            s.refresh_tools().await?;
            Ok(s.tools.clone())
        })
        .await
    }
    pub async fn list_resources(&self, name: &str) -> Result<Vec<MCPResource>, McpError> {
        bounded(async {
            let shared = self.server(name).await?;
            let mut s = shared.lock().await;
            s.refresh_resources().await?;
            Ok(s.resources.clone())
        })
        .await
    }
    pub async fn list_prompts(&self, name: &str) -> Result<Vec<MCPPrompt>, McpError> {
        bounded(async {
            let shared = self.server(name).await?;
            let mut s = shared.lock().await;
            s.refresh_prompts().await?;
            Ok(s.prompts.clone())
        })
        .await
    }
    pub async fn register_plugin_server(&self, config: MCPServerConfig) -> Result<(), McpError> {
        let name = config.name.clone();
        if !name.starts_with(PLUGIN_MCP_SERVER_PREFIX) {
            return Err(format!(
                "Plugin MCP server name must start with {PLUGIN_MCP_SERVER_PREFIX}, got: {name}"
            )
            .into());
        }
        self.add_server(config).await?;
        let mut names = self.plugin_server_names.write().await;
        if !names.contains(&name) {
            names.push(name);
        }
        Ok(())
    }
    pub async fn unregister_plugin_server(&self, name: &str) -> Result<(), McpError> {
        self.remove_server(name).await?;
        self.plugin_server_names.write().await.retain(|n| n != name);
        Ok(())
    }
    pub async fn unregister_all_plugin_servers(&self) -> Result<(), McpError> {
        let names = std::mem::take(&mut *self.plugin_server_names.write().await);
        let mut servers = self.servers.write().await;
        for name in names {
            servers.remove(&name);
        }
        Ok(())
    }
    pub async fn list_plugin_server_names(&self) -> Vec<String> {
        self.plugin_server_names.read().await.clone()
    }
    pub async fn is_plugin_server(&self, name: &str) -> bool {
        name.starts_with(PLUGIN_MCP_SERVER_PREFIX)
    }
    pub async fn initialize_plugin_mcp_servers(
        &self,
        servers: Vec<crate::core::plugins::ResolvedPluginMcpServer>,
    ) -> Result<(), McpError> {
        // 完整来源快照：空列表也撤销先前插件，不保留已卸载能力。
        let mut next = HashMap::new();
        for server in servers {
            let config = server.to_mcp_server_config();
            if !config.name.starts_with(PLUGIN_MCP_SERVER_PREFIX) {
                return Err("Invalid plugin MCP server name".into());
            }
            next.insert(
                config.name.clone(),
                Arc::new(tokio::sync::Mutex::new(MCPServer::new(config))),
            );
        }
        let names = next.keys().cloned().collect();
        let old = std::mem::replace(&mut *self.plugin_server_names.write().await, names);
        let mut map = self.servers.write().await;
        for name in old {
            map.remove(&name);
        }
        map.extend(next);
        Ok(())
    }
    pub async fn initialize_mcp_servers(&self) -> Result<(), McpError> {
        self.register_configured_servers(load_effective_mcp_config().await?)
            .await
    }
    pub(crate) async fn register_configured_servers(
        &self,
        cfg: crate::core::mcp::config::WindsurfMcpConfig,
    ) -> Result<(), McpError> {
        let mut next = HashMap::new();
        for (name, s) in cfg.mcp_servers {
            if s.disabled.unwrap_or(false) {
                continue;
            }
            let transport_type = s.transport_type.unwrap_or_else(|| {
                if s.url.is_some() {
                    "sse".into()
                } else {
                    "stdio".into()
                }
            });
            let config = MCPServerConfig {
                name: name.clone(),
                transport: TransportConfig {
                    transport_type,
                    command: s.command,
                    args: s.args,
                    env: s.env,
                    url: s.url,
                    headers: s.headers,
                },
                command: None,
                args: None,
                env: None,
                disabled: s.disabled,
            };
            next.insert(
                name,
                Arc::new(tokio::sync::Mutex::new(MCPServer::new(config))),
            );
        }
        let plugins = self.plugin_server_names.read().await.clone();
        let mut map = self.servers.write().await;
        map.retain(|name, _| plugins.contains(name));
        map.extend(next);
        Ok(())
    }
    pub async fn list_server_names(&self) -> Vec<String> {
        let mut names: Vec<_> = self.servers.read().await.keys().cloned().collect();
        names.sort();
        names
    }
    pub async fn discover_all_mcp_skills(&self) -> Vec<(String, String)> {
        let names = self.list_server_names().await;
        let mut out = Vec::new();
        for name in names {
            if let Ok(shared) = self.server(&name).await {
                if let Ok(skills) =
                    bounded(async { shared.lock().await.discover_mcp_skills().await }).await
                {
                    out.extend(skills.into_iter().map(|(n, c)| (format!("{name}:{n}"), c)));
                }
            }
        }
        out
    }
    pub async fn get_mcp_skills(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for name in self.list_server_names().await {
            if let Some(server) = self.get_server(&name).await {
                out.extend(
                    server
                        .get_mcp_skills()
                        .iter()
                        .map(|(n, c)| (format!("{name}:{n}"), c.clone())),
                );
            }
        }
        out
    }
}
impl Default for MCPManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod split_disambiguation_tests {
    use super::*;
    use crate::core::mcp::types::TransportConfig;

    #[tokio::test]
    async fn project_http_headers_reach_the_registered_transport() {
        let config = serde_json::from_str(
            r#"{"mcpServers":{"fixture":{"type":"http","url":"https://example.invalid/mcp","headers":{"X-Fixture":"fixture-value"}},"disabled":{"command":"must-not-run","disabled":true}}}"#,
        )
        .expect("parse fixture config");
        let manager = MCPManager::new();
        manager
            .register_configured_servers(config)
            .await
            .expect("register without connecting");
        let server = manager
            .get_server("fixture")
            .await
            .expect("registered server");
        assert_eq!(server.config.transport.transport_type, "http");
        assert_eq!(
            server.config.transport.headers.as_ref().unwrap()["X-Fixture"],
            "fixture-value"
        );
        assert!(manager.get_server("disabled").await.is_none());
    }

    fn stdio_config(name: &str) -> MCPServerConfig {
        MCPServerConfig {
            name: name.to_string(),
            transport: TransportConfig {
                transport_type: "stdio".to_string(),
                command: Some("true".to_string()),
                args: None,
                env: None,
                url: None,
                headers: None,
            },
            command: None,
            args: None,
            env: None,
            disabled: None,
        }
    }

    /// 普通 server 恰好叫 `plugin_x_y`：注册表在册的名字必须赢过前缀猜名；
    /// 真插件 server 的还原不受影响。
    #[tokio::test]
    async fn registry_lookup_beats_plugin_prefix_guess() {
        let manager = MCPManager::new();
        manager
            .add_server(stdio_config("plugin_x_y"))
            .await
            .unwrap();

        assert_eq!(
            manager.split_mcp_tool_name("mcp__plugin_x_y__do").await,
            Some(("plugin_x_y".to_string(), "do".to_string()))
        );

        manager
            .register_plugin_server(stdio_config("plugin:exa:exa"))
            .await
            .unwrap();
        assert_eq!(
            manager.split_mcp_tool_name("mcp__plugin_exa_exa__do").await,
            Some(("plugin:exa:exa".to_string(), "do".to_string()))
        );
    }
}

#[cfg(test)]
mod call_tool_error_tests {
    use super::*;
    use crate::core::mcp::types::join_call_and_reconnect_errors;

    fn tool(name: &str) -> MCPTool {
        MCPTool {
            name: name.to_string(),
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
            annotations: None,
            meta: None,
        }
    }

    /// 刷新失败时，**不能**报成 "Tool not found" —— 那会把"没问成"说成
    /// "这个 server 没有这个工具"。
    #[test]
    fn a_failed_refresh_is_never_reported_as_a_missing_tool() {
        let err = resolve_tool_call(
            "srv",
            "do_thing",
            Err("mcp server closed transport".into()),
            &[],
        )
        .expect_err("刷新失败必须让调用失败");

        let msg = err.to_string();
        assert!(
            !msg.contains("not found in server"),
            "刷新失败不能被报成工具不存在：{msg}"
        );
        assert!(
            msg.contains("mcp server closed transport"),
            "刷新失败的原因必须保留：{msg}"
        );
    }

    /// 刷新失败 + 缓存里其实有那个工具：仍然必须失败（刷新失败是硬错误），
    /// 且原因不能被"工具存在"掩盖。
    #[test]
    fn a_failed_refresh_wins_over_a_populated_cache() {
        let err = resolve_tool_call(
            "srv",
            "do_thing",
            Err("tools/list timed out".into()),
            &[tool("do_thing")],
        )
        .expect_err("刷新失败必须让调用失败");

        let msg = err.to_string();
        assert!(
            msg.contains("tools/list timed out"),
            "刷新失败的原因必须保留：{msg}"
        );
        assert!(
            !msg.contains("not found in server"),
            "有缓存也不该绕过刷新失败：{msg}"
        );
    }

    /// 刷新成功、工具确实不在 → 才是 "Tool not found"。
    #[test]
    fn a_successful_refresh_reports_a_genuinely_missing_tool() {
        let err = resolve_tool_call("srv", "do_thing", Ok(()), &[tool("other")])
            .expect_err("工具不存在必须报错");
        assert_eq!(
            err.to_string(),
            "Tool do_thing not found in server srv",
            "只有刷新成功后才允许下'工具不存在'的结论"
        );
    }

    /// 刷新成功、工具在 → 放行。
    #[test]
    fn a_successful_refresh_with_the_tool_present_passes() {
        resolve_tool_call("srv", "do_thing", Ok(()), &[tool("do_thing")])
            .expect("工具存在时不该报错");
    }

    /// 重连失败时，两段原因都要留着。
    #[test]
    fn a_failed_reconnect_keeps_both_reasons() {
        let call_err: McpError = "tool call timed out".into();
        let reconnect_err: McpError = "Max retries (5) exhausted for server srv".into();

        let msg = join_call_and_reconnect_errors(&call_err, &reconnect_err).to_string();
        assert!(
            msg.contains("tool call timed out"),
            "首次调用失败的原因必须保留：{msg}"
        );
        assert!(
            msg.contains("Max retries (5) exhausted"),
            "重连失败的原因必须保留：{msg}"
        );
    }

    /// 通过 manager 真实路径验证：刷新失败时，错误会**原样**报出，而不是
    /// 变成 "Tool not found in server ..."。
    ///
    /// 用一个**不支持的 transport 类型** —— `ensure_connected` 会直接返回
    /// 确定性的错误，不会去起任何子进程，也不需要网络（跨平台一致）。
    #[tokio::test]
    async fn a_manager_call_reports_the_refresh_failure_verbatim() {
        let manager = MCPManager::new();
        manager
            .add_server(MCPServerConfig {
                name: "srv".to_string(),
                transport: TransportConfig {
                    transport_type: "not-a-real-transport".to_string(),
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
            })
            .await
            .unwrap();

        let err = manager
            .call_tool("srv", "do_thing", serde_json::json!({}))
            .await
            .expect_err("刷新失败必须让调用失败");

        let msg = err.to_string();
        assert!(
            !msg.contains("not found in server"),
            "刷新失败不能被报成工具不存在：{msg}"
        );
        assert!(
            msg.contains("unsupported MCP transport"),
            "刷新失败的原因必须原样带出：{msg}"
        );
    }

    /// 同一个 server 上：刷新失败发生在**已有缓存**之后，也一样不许变成
    /// "Tool not found" —— 缓存里有工具不代表这次刷新成功了。
    #[tokio::test]
    async fn a_manager_call_reports_the_refresh_failure_even_with_cached_tools() {
        let manager = MCPManager::new();
        manager
            .add_server(MCPServerConfig {
                name: "srv".to_string(),
                transport: TransportConfig {
                    transport_type: "not-a-real-transport".to_string(),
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
            })
            .await
            .unwrap();

        // 手工塞一个缓存，模拟"之前发现过这个工具"。
        {
            let mut servers = manager.servers.write().await;
            let srv = servers.get_mut("srv").expect("server 在册");
            srv.lock().await.add_tool(tool("do_thing"));
        }
        assert_eq!(
            manager.get_cached_tools("srv").await.map(|t| t.len()),
            Some(1),
            "缓存里应有这个工具"
        );

        let err = manager
            .call_tool("srv", "do_thing", serde_json::json!({}))
            .await
            .expect_err("刷新失败必须让调用失败");

        let msg = err.to_string();
        assert!(
            !msg.contains("not found in server"),
            "有缓存也不该绕过刷新失败：{msg}"
        );
        assert!(
            msg.contains("unsupported MCP transport"),
            "刷新失败的原因必须原样带出：{msg}"
        );
    }
}

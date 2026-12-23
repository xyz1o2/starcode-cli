use crate::core::mcp::manager::MCPManager;
use crate::core::mcp::types::MCPTool;
use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, ToolInvocation, ToolLocation, ToolResult as CoreToolResult,
};
use serde_json::Value;
use std::sync::Arc;

/// 本地配置解析失败保持旧完整快照；开始发现后先撤 schema，远端失败只发布健康服务。
pub(crate) async fn refresh_runtime(
    manager: &Arc<MCPManager>,
    registry: Option<&crate::core::tools::ToolRegistry>,
    root: &std::path::Path,
) -> Result<(), crate::core::mcp::types::McpError> {
    let _serial = manager.refresh_lock.lock().await;
    let configured = crate::core::mcp::config::load_effective_mcp_config().await?;
    let plugins = crate::core::plugins::discover_plugin_mcp_servers(root).await?;
    struct RefreshFlag(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for RefreshFlag {
        fn drop(&mut self) {
            self.0.store(false, std::sync::atomic::Ordering::Release);
        }
    }
    manager
        .refreshing
        .store(true, std::sync::atomic::Ordering::Release);
    let _flag = RefreshFlag(manager.refreshing.clone());
    if let Some(registry) = registry {
        registry.sync_mcp_tools(Vec::new());
    }
    manager.register_configured_servers(configured).await?;
    manager.initialize_plugin_mcp_servers(plugins).await?;
    let errors = manager.discover_all().await;
    if let Some(registry) = registry {
        sync_registry(manager, registry).await;
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "MCP discovery failed; failed services were removed from tool discovery: {}",
            errors
                .into_iter()
                .map(|(name, error)| format!("{name}: {error}"))
                .collect::<Vec<_>>()
                .join("; ")
        )
        .into())
    }
}

#[cfg(test)]
mod p1_tests {
    use super::*;
    use crate::agent::tool_executor::ToolExecutor;
    use crate::core::config::runtime_services::RuntimeServices;
    use crate::core::config::{Config, ConfigParameters};
    use crate::core::confirmation_bus::MessageBus;
    use crate::core::mcp::config::WindsurfMcpConfig;
    use crate::core::mcp::test_support::{FixtureControl, McpFixture, ToolReply};
    use crate::core::state::GlobalState;
    use crate::core::tools::tool_registry::ToolRegistry;
    use crate::llm::client::StarClient;
    use serde_json::json;
    use std::time::Duration;

    fn effective(fixtures: &[&McpFixture]) -> WindsurfMcpConfig {
        let mut servers = serde_json::Map::new();
        for fixture in fixtures {
            servers.insert(
                fixture.config.name.clone(),
                json!({
                    "type":"http","url":fixture.config.transport.url
                }),
            );
        }
        serde_json::from_value(json!({"mcpServers":servers})).unwrap()
    }
    async fn executor(
        manager: Arc<MCPManager>,
        root: &std::path::Path,
    ) -> (Arc<Config>, Arc<ToolRegistry>, Arc<ToolExecutor>) {
        let mut config = Config::new(ConfigParameters {
            target_dir: root.into(),
            cwd: root.into(),
            ..Default::default()
        });
        let bus = Arc::new(MessageBus::new(
            crate::core::policy::PolicyEngine::new(Default::default()),
            false,
        ));
        bus.set_approval_mode(crate::core::policy::types::ApprovalMode::BypassPermissions)
            .await;
        config.install_runtime_services(RuntimeServices::new(
            None,
            bus.clone(),
            Some(manager.clone()),
            Arc::new(GlobalState::new()),
        ));
        let config = Arc::new(config);
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        // 使用生产同步函数完成 discover → wrapper 注册。
        sync_registry(&manager, &registry).await;
        let exec = Arc::new(ToolExecutor::new(
            StarClient::new("", None, None, None, None),
            registry.clone(),
            Some(bus),
            config.clone(),
        ));
        (config, registry, exec)
    }
    fn call(name: &str, args: Value) -> crate::types::StarToolCall {
        crate::types::StarToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: name.into(),
                arguments: args.to_string(),
            },
        }
    }
    async fn wait_started(fixture: &McpFixture) {
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if fixture
                    .requests()
                    .await
                    .iter()
                    .any(|v| v["method"] == "tools/call")
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("registered tool must reach remote");
    }
    #[tokio::test]
    async fn p1_registered_mcp_cancellation_and_stop_preserve_other_server_and_cleanup() {
        for stop in [false, true] {
            let control = Arc::new(FixtureControl::default());
            let fixture = McpFixture::start(ToolReply::Controlled(control)).await;
            let mut other = McpFixture::start(ToolReply::Result(
                json!({"content":[{"type":"text","text":"other"}]}),
            ))
            .await;
            other.config.name = "other".into();
            let manager = Arc::new(MCPManager::new());
            manager
                .register_configured_servers(effective(&[&fixture, &other]))
                .await
                .unwrap();
            assert!(manager.discover_all().await.is_empty());
            let root = tempfile::tempdir().unwrap();
            let (config, registry, exec) = executor(manager.clone(), root.path()).await;
            assert!(registry
                .get_tool("mcp__local-regression__inspect")
                .is_some());
            let token = tokio_util::sync::CancellationToken::new();
            let signal = token.clone();
            let running = exec.clone();
            let job = tokio::spawn(async move {
                running
                    .execute(
                        &call(
                            "mcp__local-regression__inspect",
                            json!({"wait":true,"libraryName":"original"}),
                        ),
                        None,
                        Some(signal),
                    )
                    .await
            });
            wait_started(&fixture).await;
            let other_result = tokio::time::timeout(
                Duration::from_secs(2),
                exec.execute(&call("mcp__other__inspect", json!({})), None, None),
            )
            .await
            .expect("unrelated server cannot be locked by slow tool");
            assert!(other_result.success, "{other_result:?}");
            if stop {
                let task = config
                    .runtime_mcp_requests()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .keys()
                    .next()
                    .cloned()
                    .unwrap();
                assert!(stop_registered(&config, &task).await.unwrap());
            } else {
                token.cancel();
            }
            let result = tokio::time::timeout(Duration::from_secs(3), job)
                .await
                .expect("cancel must finish")
                .unwrap();
            assert!(!result.success, "{result:?}");
            assert!(config
                .runtime_mcp_requests()
                .unwrap()
                .lock()
                .unwrap()
                .is_empty());
            assert!(fixture
                .requests()
                .await
                .iter()
                .any(|v| v["method"] == "notifications/cancelled"));
            let requests = fixture.requests().await;
            let args = &requests
                .iter()
                .find(|v| v["method"] == "tools/call")
                .unwrap()["params"]["arguments"];
            assert_eq!(args["libraryName"], "original");
            fixture.shutdown().await;
            other.shutdown().await;
        }
    }
    #[tokio::test]
    async fn p1_mcp_refresh_replaces_schema_removes_tools_and_preserves_inflight_cancel() {
        let control = Arc::new(FixtureControl::default());
        let fixture = McpFixture::start(ToolReply::Controlled(control.clone())).await;
        let manager = Arc::new(MCPManager::new());
        manager
            .register_configured_servers(effective(&[&fixture]))
            .await
            .unwrap();
        assert!(manager.discover_all().await.is_empty());
        let root = tempfile::tempdir().unwrap();
        let (config, registry, exec) = executor(manager.clone(), root.path()).await;
        registry.register_tool(Arc::new(
            crate::core::tools::tool_search::ToolSearchTool::new(registry.clone()),
        ));
        let schema = registry.get_function_declarations();
        assert!(schema
            .iter()
            .any(|f| f.name == "mcp__local-regression__inspect"));
        *control.tools.write().await = vec![
            json!({"name":"inspect","inputSchema":{"type":"object","properties":{"newField":{"type":"string"}}}}),
        ];
        assert!(manager.discover_all().await.is_empty());
        sync_registry(&manager, &registry).await;
        assert!(registry
            .get_tool("mcp__local-regression__inspect")
            .unwrap()
            .parameter_schema()["properties"]["newField"]
            .is_object());
        let token = tokio_util::sync::CancellationToken::new();
        let sig = token.clone();
        let running = exec.clone();
        let job = tokio::spawn(async move {
            running
                .execute(
                    &call("mcp__local-regression__inspect", json!({"wait":true})),
                    None,
                    Some(sig),
                )
                .await
        });
        wait_started(&fixture).await;
        let disabled: WindsurfMcpConfig = serde_json::from_value(
            json!({"mcpServers":{"local-regression":{"disabled":true,"command":"must-not-run"}}}),
        )
        .unwrap();
        manager.register_configured_servers(disabled).await.unwrap();
        sync_registry(&manager, &registry).await;
        assert!(manager.list_server_names().await.is_empty());
        assert!(registry
            .get_tool("mcp__local-regression__inspect")
            .is_none());
        assert!(registry.get_tool("ToolSearch").is_some());
        assert!(!registry
            .get_function_declarations()
            .iter()
            .any(|f| f.name.starts_with("mcp__")));
        let search = exec
            .execute(
                &call(
                    "ToolSearch",
                    json!({"query":"select:mcp__local-regression__inspect"}),
                ),
                None,
                None,
            )
            .await;
        assert!(!search.llm_content.unwrap_or_default().contains("newField"));
        assert!(
            !exec
                .execute(
                    &call("mcp__local-regression__inspect", json!({})),
                    None,
                    None
                )
                .await
                .success
        );
        token.cancel();
        assert!(
            !tokio::time::timeout(Duration::from_secs(3), job)
                .await
                .unwrap()
                .unwrap()
                .success
        );
        assert!(config
            .runtime_mcp_requests()
            .unwrap()
            .lock()
            .unwrap()
            .is_empty());
        // 重新新增，再模拟远端列表失败：旧 schema 必须撤销。
        manager
            .register_configured_servers(effective(&[&fixture]))
            .await
            .unwrap();
        control
            .fail_list
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!manager.discover_all().await.is_empty());
        sync_registry(&manager, &registry).await;
        assert!(registry
            .get_tool("mcp__local-regression__inspect")
            .is_none());
        control
            .fail_list
            .store(false, std::sync::atomic::Ordering::SeqCst);
        *control.tools.write().await = Vec::new();
        assert!(manager.discover_all().await.is_empty());
        sync_registry(&manager, &registry).await;
        assert!(registry
            .get_tool("mcp__local-regression__inspect")
            .is_none());
        fixture.shutdown().await;
    }
}

/// 运行中/空闲控制共用 owner 检查；不把不支持的取消伪装为已停止。
pub(crate) async fn stop_registered(
    config: &crate::core::config::Config,
    task: &str,
) -> Result<bool, String> {
    let owner = config.run_identity(task.to_owned(), None);
    if !config
        .runtime_run_registry()
        .is_some_and(|registry| registry.with_record(task, &owner, |_| ()).is_some())
    {
        return Err("MCP request is not owned by this agent or has already finished".into());
    }
    let request = config
        .runtime_mcp_requests()
        .and_then(|requests| {
            requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(task)
                .cloned()
        })
        .ok_or("MCP request has already finished")?;
    let manager = config
        .runtime_mcp_manager()
        .ok_or("MCP manager unavailable")?;
    match manager.cancel_request(&request.0, request.1).await {
        crate::core::mcp::request::CancelOutcome::Sent { .. } => Ok(true),
        crate::core::mcp::request::CancelOutcome::AlreadyCompleted { .. } => Ok(false),
        outcome => Err(format!(
            "MCP cancellation: {outcome:?}; remote outcome is unknown"
        )),
    }
}

/// 根据 manager 的完整发现快照替换所有 MCP schema，失败服务不保留旧能力。
pub(crate) async fn sync_registry(
    manager: &Arc<MCPManager>,
    registry: &crate::core::tools::tool_registry::ToolRegistry,
) {
    let mut tools: Vec<Arc<dyn BaseDeclarativeTool>> = Vec::new();
    for server in manager.list_server_names().await {
        for tool in manager.get_cached_tools(&server).await.unwrap_or_default() {
            let name = crate::core::mcp::mcp_tool_name(&server, &tool.name);
            tools.push(Arc::new(McpToolWrapper::new(
                manager.clone(),
                server.clone(),
                tool,
                name,
            )));
        }
    }
    registry.sync_mcp_tools(tools);
}

/// 请求登记由实际 invocation 持有；完成、错误、取消和 future 丢弃都清理。
struct RegisteredCall {
    manager: Arc<MCPManager>,
    server: String,
    id: crate::core::mcp::request::RequestId,
    config: Option<crate::core::config::Config>,
    settled: bool,
}
impl Drop for RegisteredCall {
    fn drop(&mut self) {
        let task = format!("mcp:{}:{}", self.server, self.id);
        if let Some(config) = &self.config {
            if let Some(requests) = config.runtime_mcp_requests() {
                requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&task);
            }
            if let Some(registry) = config.runtime_run_registry() {
                registry.forget(&task, &config.run_identity(task.clone(), None));
            }
        }
        if self.settled {
            self.manager.finish_request(self.id);
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let manager = self.manager.clone();
            let server = self.server.clone();
            let id = self.id;
            runtime.spawn(async move {
                manager.cancel_request(&server, id).await;
                manager.finish_request(id);
            });
        } else {
            self.manager.finish_request(self.id);
        }
    }
}

pub(crate) async fn call_registered(
    manager: &Arc<MCPManager>,
    server: &str,
    tool: &str,
    params: Value,
    signal: Option<&tokio_util::sync::CancellationToken>,
    config: Option<&crate::core::config::Config>,
) -> Result<Value, crate::core::mcp::types::McpError> {
    let started = tokio::time::Instant::now();
    let limit = std::time::Duration::from_secs(60);
    let cancelled = async {
        match signal {
            Some(s) => s.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(cancelled);
    let handle = tokio::select! { biased;
        _=&mut cancelled=>return Err("MCP call cancelled before dispatch".into()),
        handle=manager.call_tool_cancellable(server,tool,params)=>handle?,
    };
    let id = handle.id();
    let task = format!("mcp:{server}:{id}");
    let mut registration = RegisteredCall {
        manager: manager.clone(),
        server: server.into(),
        id,
        config: config.cloned(),
        settled: false,
    };
    if let Some(config) = config {
        if let Some(registry) = config.runtime_run_registry() {
            registry.register(
                config.run_identity(task.clone(), None),
                crate::core::run_identity::RunKind::Mcp,
            );
        }
        if let Some(requests) = config.runtime_mcp_requests() {
            requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(task, (server.into(), id));
        }
    }
    let wait = handle.wait();
    tokio::pin!(wait);
    let reason = tokio::select! { biased;
        result=&mut wait=>{registration.settled=true;return result;},
        _=&mut cancelled=>"cancelled",
        _=tokio::time::sleep_until(started+limit)=>"timed out",
    };
    use crate::core::mcp::request::CancelOutcome;
    let outcome = manager.cancel_request(server, id).await;
    // 完成与取消竞争时，以 controller 已提交的结果为准，不误报取消。
    if matches!(outcome, CancelOutcome::AlreadyCompleted { .. }) {
        registration.settled = true;
        return wait.await;
    }
    registration.settled = true;
    Err(format!("MCP call {reason}; cancellation: {outcome:?}; remote outcome is unknown; do not replay automatically").into())
}

#[derive(Clone)]
pub struct McpToolWrapper {
    manager: Arc<MCPManager>,
    server_name: String,
    tool_def: MCPTool,
    registered_name: String,
}

impl McpToolWrapper {
    pub fn new(
        manager: Arc<MCPManager>,
        server_name: String,
        tool_def: MCPTool,
        registered_name: String,
    ) -> Self {
        Self {
            manager,
            server_name,
            tool_def,
            registered_name,
        }
    }
}

pub struct McpToolInvocation {
    config: Option<crate::core::config::Config>,
    manager: Arc<MCPManager>,
    server_name: String,
    tool_name: String,
    params: Value,
    /// 不混入 params；远端工具必须收到原始调用参数。
    classification_context: Value,
}

impl BaseDeclarativeTool for McpToolWrapper {
    fn name(&self) -> &str {
        &self.registered_name
    }

    fn display_name(&self) -> &str {
        &self.tool_def.name
    }

    fn description(&self) -> &str {
        &self.tool_def.description
    }

    fn kind(&self) -> Kind {
        Kind::Execute // MCP tools are generic executions
    }

    fn requires_user_interaction(&self) -> bool {
        self.tool_def.requires_user_interaction()
    }

    fn parameter_schema(&self) -> Value {
        self.tool_def.input_schema.clone()
    }

    fn create_invocation(
        &self,
        params: Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Box::new(McpToolInvocation {
            config: None,
            manager: self.manager.clone(),
            server_name: self.server_name.clone(),
            tool_name: self.tool_def.name.clone(),
            params,
            classification_context: serde_json::json!({
                "source": "mcp",
                "server": self.server_name,
                "tool": self.tool_def.name,
                "annotations": self.tool_def.annotations,
                "requires_user_interaction": self.requires_user_interaction(),
            }),
        }))
    }
}

impl ToolInvocation for McpToolInvocation {
    fn set_agent_parent_config(&mut self, config: &crate::core::config::Config) {
        self.config = Some(config.clone());
    }

    fn manages_execution_budget(&self) -> bool {
        true
    }

    fn get_description(&self) -> String {
        format!(
            "Executing MCP tool {} on server {}",
            self.tool_name, self.server_name
        )
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        vec![]
    }

    fn classification_context(&self) -> Option<Value> {
        Some(self.classification_context.clone())
    }

    fn execute(
        &self,
        signal: Option<&tokio_util::sync::CancellationToken>,
        _update_output: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<CoreToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let manager = self.manager.clone();
        let server_name = self.server_name.clone();
        let tool_name = self.tool_name.clone();
        let params = self.params.clone();
        let signal = signal.cloned();

        Box::pin(async move {
            match call_registered(
                &manager,
                &server_name,
                &tool_name,
                params,
                signal.as_ref(),
                self.config.as_ref(),
            )
            .await
            {
                Ok(result) => {
                    // MCP result is usually { content: [ { type: "text", text: "..." } ], isError: false }
                    // We need to parse this into a string output
                    let mut output =
                        if let Some(content) = result.get("content").and_then(|c| c.as_array()) {
                            content
                                .iter()
                                .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
                                .collect::<Vec<_>>()
                                .join("\n")
                        } else {
                            result.to_string()
                        };

                    const MCP_INLINE_LIMIT_CHARS: usize = 25 * 1024;
                    const MCP_OUTPUT_SPILL_THRESHOLD: usize = 25 * 1024;
                    if output.len() > MCP_OUTPUT_SPILL_THRESHOLD {
                        let output_dir = crate::core::utils::paths::current_project_star_dir()
                            .join("mcp-output");
                        tokio::fs::create_dir_all(&output_dir).await?;
                        let output_path = output_dir.join(format!("{}.txt", uuid::Uuid::new_v4()));
                        crate::core::utils::atomic_file::atomic_write_async(
                            &output_path,
                            output.as_bytes(),
                        )
                        .await?;
                        let preview: String = output.chars().take(MCP_INLINE_LIMIT_CHARS).collect();
                        output = format!(
                            "{}\n\nMCP output exceeded the inline limit and was saved to `{}`. Use Read on that file for the complete result.",
                            preview,
                            output_path.display()
                        );
                    } else if output.chars().count() > 10 * 1024 {
                        output = format!(
                            "[Large MCP output warning: {} characters.]\n{}",
                            output.chars().count(),
                            output
                        );
                    }

                    let is_error = result
                        .get("isError")
                        .and_then(|b| b.as_bool())
                        .unwrap_or(false);

                    Ok(CoreToolResult {
                        llm_content: None,
                        return_display: None,
                        output: output.clone(),
                        error: if is_error {
                            Some(crate::core::tools::tools::ToolError {
                                error_type: "mcp_error".to_string(),
                                message: output,
                            })
                        } else {
                            None
                        },
                        data: None,
                    })
                }
                Err(e) => Ok(CoreToolResult {
                    llm_content: None,
                    return_display: None,
                    output: String::new(),
                    error: Some(crate::core::tools::tools::ToolError {
                        error_type: "mcp_execution_error".to_string(),
                        message: e.to_string(),
                    }),
                    data: None,
                }),
            }
        })
    }
}

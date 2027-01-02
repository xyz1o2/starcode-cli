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
    tokio::time::timeout(
        std::time::Duration::from_secs(65),
        refresh_runtime_inner(manager, registry, root),
    )
    .await
    .map_err(|_| -> crate::core::mcp::types::McpError {
        "MCP refresh exceeded 65 seconds; discovery is incomplete".into()
    })?
}

async fn refresh_runtime_inner(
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

/// `.star/mcp-output/` 配额：最多保留的文件数与总字节数。
/// 落盘前按修改时间删除最旧文件，直到回到上限以内。
const MCP_OUTPUT_MAX_FILES: usize = 100;
const MCP_OUTPUT_MAX_TOTAL_BYTES: u64 = 100 * 1024 * 1024;

/// 纯函数：目录当前是否超过配额（需要清理）。
fn mcp_output_should_prune(
    file_count: usize,
    total_bytes: u64,
    max_files: usize,
    max_total_bytes: u64,
) -> bool {
    file_count > max_files || total_bytes > max_total_bytes
}

/// 清理 `dir` 下最旧的文件，使文件数 ≤ `max_files` 且总大小 ≤ `max_total_bytes`。
///
/// 只处理普通文件；目录不存在返回 `Ok(0)`。删除单个文件失败时继续尝试其余文件，
/// 最后返回首个错误（调用方只记日志，不阻断落盘）。返回成功删除的文件数。
fn prune_mcp_output_dir(
    dir: &std::path::Path,
    max_files: usize,
    max_total_bytes: u64,
) -> Result<usize, std::io::Error> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let mut files: Vec<(std::time::SystemTime, std::path::PathBuf, u64)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        files.push((modified, entry.path(), meta.len()));
    }
    let mut total_bytes: u64 = files.iter().map(|(_, _, len)| *len).sum();
    if !mcp_output_should_prune(files.len(), total_bytes, max_files, max_total_bytes) {
        return Ok(0);
    }
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut remaining = files.len();
    let mut removed = 0usize;
    let mut first_error: Option<std::io::Error> = None;
    for (_, path, len) in files {
        if !mcp_output_should_prune(remaining, total_bytes, max_files, max_total_bytes) {
            break;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {
                removed += 1;
                remaining -= 1;
                total_bytes = total_bytes.saturating_sub(len);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                remaining -= 1;
                total_bytes = total_bytes.saturating_sub(len);
            }
            Err(err) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[MCP-output] failed to remove {}: {}",
                    path.display(),
                    err
                ));
                first_error.get_or_insert(err);
            }
        }
    }
    match first_error {
        Some(err) => Err(err),
        None => Ok(removed),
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
            let original_call = call(
                "mcp__local-regression__inspect",
                json!({"wait":true,"libraryName":"original"}),
            );
            let original_id = original_call.id.clone();
            let job =
                tokio::spawn(
                    async move { running.execute(&original_call, None, Some(signal)).await },
                );
            wait_started(&fixture).await;
            let (task, request) = config
                .runtime_mcp_requests()
                .unwrap()
                .lock()
                .unwrap()
                .iter()
                .next()
                .map(|(task, request)| (task.clone(), request.clone()))
                .unwrap();
            assert_eq!(
                manager.request_status(&request.0, request.1).await,
                Some(crate::core::mcp::request::RequestStatus::InFlight)
            );
            assert_eq!(
                config.runtime_run_registry().unwrap().with_record(
                    &task,
                    &config.run_identity(task.clone(), None),
                    |record| record.id.originating_tool_call_id.clone()
                ),
                Some(Some(original_id))
            );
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
            assert!(matches!(
                manager.request_status(&request.0, request.1).await,
                Some(crate::core::mcp::request::RequestStatus::ProtocolCancelled { .. })
            ));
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

    #[tokio::test]
    async fn p1_registered_mcp_completion_race_and_errors_cleanup_without_replay() {
        for reply in [
            ToolReply::Result(
                json!({"content":[{"type":"text","text":"complete"}],"isError":false}),
            ),
            ToolReply::Result(
                json!({"content":[{"type":"text","text":"remote failure"}],"isError":true}),
            ),
            ToolReply::ProtocolError(json!({"code":-32001,"message":"protocol fixture failure"})),
        ] {
            let expected_success =
                matches!(&reply, ToolReply::Result(value) if value["isError"] == false);
            let fixture = McpFixture::start(reply).await;
            let manager = Arc::new(MCPManager::new());
            manager
                .register_configured_servers(effective(&[&fixture]))
                .await
                .unwrap();
            assert!(manager.discover_all().await.is_empty());
            let root = tempfile::tempdir().unwrap();
            let (config, _, exec) = executor(manager.clone(), root.path()).await;
            let token = tokio_util::sync::CancellationToken::new();
            let result = exec
                .execute(
                    &call("mcp__local-regression__inspect", json!({})),
                    None,
                    Some(token.clone()),
                )
                .await;
            token.cancel();
            assert_eq!(result.success, expected_success, "{result:?}");
            assert!(config
                .runtime_mcp_requests()
                .unwrap()
                .lock()
                .unwrap()
                .is_empty());
            let requests = fixture.requests().await;
            let calls: Vec<_> = requests
                .iter()
                .filter(|request| request["method"] == "tools/call")
                .collect();
            assert_eq!(calls.len(), 1, "side effects cannot be replayed");
            let id = calls[0]["id"].as_u64().unwrap();
            assert!(matches!(
                manager.cancel_request("local-regression", id).await,
                crate::core::mcp::request::CancelOutcome::AlreadyCompleted { .. }
            ));
            fixture.shutdown().await;
        }
        // 同一次唤醒竞争完成和取消，允许 controller 任一先提交，但终态必须一致。
        for _ in 0..4 {
            let control = Arc::new(FixtureControl::default());
            let fixture = McpFixture::start(ToolReply::Controlled(control.clone())).await;
            let manager = Arc::new(MCPManager::new());
            manager
                .register_configured_servers(effective(&[&fixture]))
                .await
                .unwrap();
            assert!(manager.discover_all().await.is_empty());
            let root = tempfile::tempdir().unwrap();
            let (config, _, exec) = executor(manager.clone(), root.path()).await;
            let token = tokio_util::sync::CancellationToken::new();
            let signal = token.clone();
            let job = tokio::spawn(async move {
                exec.execute(
                    &call("mcp__local-regression__inspect", json!({"wait":true})),
                    None,
                    Some(signal),
                )
                .await
            });
            wait_started(&fixture).await;
            let id = fixture
                .requests()
                .await
                .iter()
                .find(|request| request["method"] == "tools/call")
                .unwrap()["id"]
                .as_u64()
                .unwrap();
            tokio::join!(
                async {
                    control.release.notify_one();
                },
                async {
                    token.cancel();
                }
            );
            let result = tokio::time::timeout(Duration::from_secs(3), job)
                .await
                .unwrap()
                .unwrap();
            match manager.request_status("local-regression", id).await {
                Some(crate::core::mcp::request::RequestStatus::Completed) => {
                    assert!(result.success)
                }
                Some(crate::core::mcp::request::RequestStatus::ProtocolCancelled { .. }) => {
                    assert!(!result.success)
                }
                status => panic!("race has inconsistent status {status:?}: {result:?}"),
            }
            assert!(config
                .runtime_mcp_requests()
                .unwrap()
                .lock()
                .unwrap()
                .is_empty());
            assert_eq!(
                fixture
                    .requests()
                    .await
                    .iter()
                    .filter(|request| request["method"] == "tools/call")
                    .count(),
                1
            );
            fixture.shutdown().await;
        }
    }

    struct RestoreCwd(std::path::PathBuf);

    #[tokio::test]
    async fn p1_registered_mcp_unsupported_cancel_reports_unknown_and_never_replays() {
        let control = Arc::new(FixtureControl::default());
        control
            .cancellation_supported
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let fixture = McpFixture::start(ToolReply::Controlled(control.clone())).await;
        let manager = Arc::new(MCPManager::new());
        manager
            .register_configured_servers(effective(&[&fixture]))
            .await
            .unwrap();
        assert!(manager.discover_all().await.is_empty());
        let root = tempfile::tempdir().unwrap();
        let (config, _, exec) = executor(manager.clone(), root.path()).await;
        let token = tokio_util::sync::CancellationToken::new();
        let signal = token.clone();
        let job = tokio::spawn(async move {
            exec.execute(
                &call("mcp__local-regression__inspect", json!({"wait":true})),
                None,
                Some(signal),
            )
            .await
        });
        wait_started(&fixture).await;
        token.cancel();
        let result = tokio::time::timeout(Duration::from_secs(3), job)
            .await
            .unwrap()
            .unwrap();
        assert!(!result.success);
        let error = result.error.unwrap();
        assert!(
            error.contains("Unsupported") && error.contains("remote outcome is unknown"),
            "{error}"
        );
        assert!(config
            .runtime_mcp_requests()
            .unwrap()
            .lock()
            .unwrap()
            .is_empty());
        let requests = fixture.requests().await;
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["method"] == "tools/call")
                .count(),
            1
        );
        assert!(!requests
            .iter()
            .any(|request| request["method"] == "notifications/cancelled"));
        control.release.notify_one();
        fixture.shutdown().await;
    }

    #[tokio::test]
    async fn p1_registered_mcp_slow_tool_exits_within_execution_budget() {
        let control = Arc::new(FixtureControl::default());
        let fixture = McpFixture::start(ToolReply::Controlled(control)).await;
        let manager = Arc::new(MCPManager::new());
        manager
            .register_configured_servers(effective(&[&fixture]))
            .await
            .unwrap();
        assert!(manager.discover_all().await.is_empty());
        let root = tempfile::tempdir().unwrap();
        let (config, _, exec) = executor(manager, root.path()).await;
        let result = tokio::time::timeout(
            Duration::from_secs(68),
            exec.execute(
                &call("mcp__local-regression__inspect", json!({"wait":true})),
                None,
                None,
            ),
        )
        .await
        .expect("registered invocation must own a finite budget");
        assert!(!result.success);
        assert!(result.error.unwrap().contains("timed out"));
        assert!(config
            .runtime_mcp_requests()
            .unwrap()
            .lock()
            .unwrap()
            .is_empty());
        fixture.shutdown().await;
    }

    #[tokio::test]
    async fn p1_plugin_mcp_removal_revokes_registered_execution() {
        let fixture = McpFixture::start(ToolReply::Result(
            json!({"content":[{"type":"text","text":"plugin complete"}]}),
        ))
        .await;
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(MCPManager::new());
        let plugin = crate::core::plugins::ResolvedPluginMcpServer {
            plugin_name: "fixture".into(),
            server_name: "local".into(),
            qualified_name: "plugin:fixture:local".into(),
            working_dir: root.path().into(),
            project_root: root.path().into(),
            config: crate::core::plugins::PluginMcpServerConfig {
                transport_type: Some("http".into()),
                url: fixture.config.transport.url.clone(),
                ..Default::default()
            },
        };
        manager
            .initialize_plugin_mcp_servers(vec![plugin])
            .await
            .unwrap();
        assert!(manager.discover_all().await.is_empty());
        let (_, registry, exec) = executor(manager.clone(), root.path()).await;
        let name = crate::core::mcp::mcp_tool_name("plugin:fixture:local", "inspect");
        assert!(
            exec.execute(&call(&name, json!({})), None, None)
                .await
                .success
        );
        manager.initialize_plugin_mcp_servers(vec![]).await.unwrap();
        sync_registry(&manager, &registry).await;
        let before = fixture.requests().await.len();
        assert!(
            !exec
                .execute(&call(&name, json!({})), None, None)
                .await
                .success
        );
        assert_eq!(fixture.requests().await.len(), before);
        assert!(!exec
            .get_tool_definitions()
            .iter()
            .any(|tool| tool.function.name == name));
        fixture.shutdown().await;
    }
    impl Drop for RestoreCwd {
        fn drop(&mut self) {
            crate::core::utils::paths::set_current_dir(&self.0).unwrap();
        }
    }

    #[tokio::test]
    async fn p1_mcp_refresh_actual_executor_loads_config_and_revokes_search_and_execution() {
        let root = tempfile::tempdir().unwrap();
        let _cwd = RestoreCwd(std::env::current_dir().unwrap());
        crate::core::utils::paths::set_current_dir(root.path()).unwrap();
        std::fs::create_dir_all(root.path().join(".star")).unwrap();
        let path = root.path().join(".star/mcp.json");
        let control = Arc::new(FixtureControl::default());
        let fixture = McpFixture::start(ToolReply::Controlled(control.clone())).await;
        let configured = json!({"mcpServers":{"local-regression":{"type":"http","url":fixture.config.transport.url}}});
        std::fs::write(&path, configured.to_string()).unwrap();
        let manager = Arc::new(MCPManager::new());
        let (_, registry, exec) = executor(manager.clone(), root.path()).await;
        registry.register_tool(Arc::new(
            crate::core::tools::tool_search::ToolSearchTool::new(registry.clone()),
        ));
        let refresh = call("McpRefresh", json!({}));
        assert!(exec.execute(&refresh, None, None).await.success);
        assert!(exec
            .get_tool_definitions()
            .iter()
            .any(|tool| tool.function.name == "mcp__local-regression__inspect"));
        let search = call(
            "ToolSearch",
            json!({"query":"select:mcp__local-regression__inspect"}),
        );
        assert_eq!(
            exec.execute(&search, None, None).await.data.unwrap()["total"],
            1
        );
        crate::core::tools::tool_search::begin_message_epoch();
        assert!(crate::core::tools::tool_search::discovered_tools_snapshot()
            .iter()
            .any(|name| name == "mcp__local-regression__inspect"));
        assert!(
            exec.execute(
                &call("mcp__local-regression__inspect", json!({})),
                None,
                None
            )
            .await
            .success
        );
        // 本地坏配置失败保持上一完整快照。
        std::fs::write(&path, "{invalid").unwrap();
        assert!(!exec.execute(&refresh, None, None).await.success);
        assert!(registry
            .get_tool("mcp__local-regression__inspect")
            .is_some());
        std::fs::write(&path, configured.to_string()).unwrap();
        *control.tools.write().await = vec![
            json!({"name":"inspect","inputSchema":{"type":"object","properties":{"updated":{"type":"boolean"}}}}),
        ];
        assert!(exec.execute(&refresh, None, None).await.success);
        assert!(exec
            .get_tool_definitions()
            .iter()
            .find(|tool| tool.function.name == "mcp__local-regression__inspect")
            .unwrap()
            .function
            .parameters
            .properties
            .contains_key("updated"));
        // 远端列表错误发布健康服务；失败服务 schema 和可执行能力同时撤销。
        control
            .fail_list
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!exec.execute(&refresh, None, None).await.success);
        assert!(!exec
            .get_tool_definitions()
            .iter()
            .any(|tool| tool.function.name == "mcp__local-regression__inspect"));
        control
            .fail_list
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(exec.execute(&refresh, None, None).await.success);
        for revoked in [
            json!({"mcpServers":{"local-regression":{"disabled":true,"command":"must-not-run"}}}),
            json!({"mcpServers":{}}),
        ] {
            std::fs::write(&path, revoked.to_string()).unwrap();
            assert!(exec.execute(&refresh, None, None).await.success);
            assert!(manager.list_server_names().await.is_empty());
            assert_eq!(
                exec.execute(&search, None, None).await.data.unwrap()["total"],
                0
            );
            assert!(registry.get_tool("ToolSearch").is_some());
            assert!(
                !crate::core::tools::tool_search::discovered_tools_snapshot()
                    .iter()
                    .any(|name| name == "mcp__local-regression__inspect")
            );
            let before = fixture.requests().await.len();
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
            assert_eq!(
                fixture.requests().await.len(),
                before,
                "revoked tool cannot contact remote"
            );
        }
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
    originating_tool_call_id: Option<&str>,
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
                config.run_identity(task.clone(), originating_tool_call_id.map(str::to_owned)),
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
    originating_tool_call_id: Option<String>,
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
            originating_tool_call_id: None,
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
    fn set_originating_tool_call(&mut self, call: &crate::types::StarToolCall) {
        self.originating_tool_call_id = Some(call.id.clone());
    }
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
                self.originating_tool_call_id.as_deref(),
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
                        // 落盘前清理最旧文件，保证目录文件数与总大小有上限。
                        // 清理失败只记日志，绝不阻断本次落盘。
                        let prune_dir = output_dir.clone();
                        if let Err(err) = tokio::task::spawn_blocking(move || {
                            prune_mcp_output_dir(
                                &prune_dir,
                                MCP_OUTPUT_MAX_FILES,
                                MCP_OUTPUT_MAX_TOTAL_BYTES,
                            )
                        })
                        .await
                        {
                            crate::utils::logging::append_debug_log_line(&format!(
                                "[MCP-output] prune task failed: {}",
                                err
                            ));
                        }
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

#[cfg(test)]
mod mcp_output_prune_tests {
    use super::*;

    #[test]
    fn mcp_output_should_prune_boundaries() {
        assert!(!mcp_output_should_prune(0, 0, 100, 1024));
        assert!(!mcp_output_should_prune(100, 1024, 100, 1024));
        assert!(mcp_output_should_prune(101, 0, 100, 1024));
        assert!(!mcp_output_should_prune(100, 1024, 100, 1024));
        assert!(mcp_output_should_prune(1, 1025, 100, 1024));
        assert!(!mcp_output_should_prune(1, 1024, 100, 1024));
    }

    #[test]
    fn prune_mcp_output_dir_enforces_file_count_and_keeps_newest() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("mcp-output");
        std::fs::create_dir_all(&dir).unwrap();
        let mut paths = Vec::new();
        for i in 0..6u64 {
            let path = dir.join(format!("{i}.txt"));
            std::fs::write(&path, vec![b'x'; 10]).unwrap();
            let mtime = std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(1_700_000_000 + i * 10);
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(mtime).unwrap();
            paths.push(path);
        }

        let removed = prune_mcp_output_dir(&dir, 3, 1024).unwrap();
        assert_eq!(removed, 3);
        let remaining: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining.len(), 3);
        for old in &paths[..3] {
            assert!(!old.exists(), "oldest files must be removed");
        }
        for new in &paths[3..] {
            assert!(new.exists(), "newest files must be kept");
        }
    }

    #[test]
    fn prune_mcp_output_dir_enforces_total_bytes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("mcp-output");
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..4u64 {
            let path = dir.join(format!("{i}.txt"));
            std::fs::write(&path, vec![b'y'; 100]).unwrap();
            let mtime = std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(1_700_000_000 + i * 10);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        }

        let removed = prune_mcp_output_dir(&dir, 100, 250).unwrap();
        assert_eq!(removed, 2);
        let total: u64 = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum();
        assert!(total <= 250);
        assert!(dir.join("2.txt").exists() && dir.join("3.txt").exists());
        assert!(!dir.join("0.txt").exists() && !dir.join("1.txt").exists());
    }

    #[test]
    fn prune_mcp_output_dir_missing_dir_and_under_quota() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");
        assert_eq!(prune_mcp_output_dir(&missing, 1, 1).unwrap(), 0);

        let dir = root.path().join("mcp-output");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"abc").unwrap();
        assert_eq!(prune_mcp_output_dir(&dir, 100, 100).unwrap(), 0);
        assert!(dir.join("a.txt").exists());
    }
}

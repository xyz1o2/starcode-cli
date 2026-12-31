mod agent_runtime;
mod core_runtime;

use crate::core::config::{Config, RuntimeServices};
use crate::core::confirmation_bus::MessageBus;
use crate::core::policy::{PolicyEngine, PolicyEngineConfig};
use crate::core::state::GlobalState;
use crate::core::tools::ToolRegistry;
use crate::llm::client::StarClient;
use std::sync::Arc;

pub struct RuntimeBootstrapArtifacts {
    pub services: RuntimeServices,
}

pub struct AgentRuntimeBootstrapArtifacts {
    pub tool_registry: Arc<ToolRegistry>,
    pub message_bus: Arc<MessageBus>,
}

#[derive(Clone, Copy)]
enum ToolRegistryAssemblyLayer {
    CoreRuntime,
    AgentRuntime,
}

pub async fn build_runtime_services(
    config: &Config,
    existing_runtime: Option<&Arc<RuntimeServices>>,
) -> Result<RuntimeBootstrapArtifacts, Box<dyn std::error::Error>> {
    // 权限源损坏不能被旧的 best-effort 解析静默跳过；校验同一组有效根。
    for path in crate::core::policy::settings_rules::SettingsPermissions::candidate_files(
        config.project_root(),
    ) {
        let content = match tokio::fs::read_to_string(&path).await {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(std::io::Error::new(
                    error.kind(),
                    format!(
                        "Failed to read permission settings {}: {error}",
                        path.display()
                    ),
                )
                .into())
            }
        };
        if content.trim().is_empty() {
            continue;
        }
        crate::core::config::json_with_comments::parse_json_with_comments::<serde_json::Value>(
            &content,
        )
        .map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "Failed to parse permission settings {}: {error}",
                    path.display()
                ),
            )
        })?;
    }
    // 读回模型上一轮自己调出来的覆盖值。这是交互与 headless 两条入口都会经过的
    // 公共路径，所以自调的配置对两种模式同样跨会话存活。放在这里而不是 main.rs，
    // 是因为 headless 路径不经过 main.rs 的那段初始化。
    crate::core::self_tuning::overrides::load_persisted();

    let message_bus = existing_runtime
        .map(|runtime| runtime.message_bus())
        .unwrap_or_else(|| {
            // 唯一真正参与运行时的 PolicyEngine 构造点：审批模式和磁盘上的权限规则
            // 都得在这里灌进去，否则用户在 settings.json 里配的 allow/deny 形同废纸。
            //
            // headless 必须开 non_interactive：`-p` 没有 UI 订阅消息总线，
            // `AskUser` 没人应答，调用方会一直等到确认超时（默认 10 分钟）才失败。
            Arc::new(MessageBus::new(
                PolicyEngine::with_project_rules(
                    PolicyEngineConfig {
                        approval_mode: Some(config.approval_mode().clone()),
                        non_interactive: config.is_headless().then_some(true),
                        ..Default::default()
                    },
                    config.project_root(),
                ),
                config.debug_mode(),
            ))
        });
    let global_state = existing_runtime
        .map(|runtime| runtime.global_state())
        .unwrap_or_else(|| Arc::new(GlobalState::new()));
    let mcp_manager = existing_runtime
        .and_then(|runtime| runtime.mcp_manager())
        .or_else(|| {
            if config.mcp_enabled() {
                Some(Arc::new(crate::core::mcp::MCPManager::new()))
            } else {
                None
            }
        });

    // lead 的 Agent 与 SkillTool 共用模型切换槽；子代理槽独立，避免竞争消费。
    let model_switch_cell = crate::agent::model_switch::new_cell();

    // Agent 间消息路由 hub（进程级单例）：与 notification_queue 同样的共享
    // 方式 —— 挂上 RuntimeServices 后经 config 的 Arc clone 流向所有子代理。
    // 见 docs/03-agent-messaging.md §4/§6 Phase 2。
    let agent_hub = existing_runtime
        .and_then(|runtime| runtime.agent_hub())
        .unwrap_or_else(crate::agent::messaging::new_shared_router);
    // 主代理（lead）在路由里必须有自己的条目，否则 `SendMessage(target_agent="lead")`
    // 会因别名表里查不到而返回 `UnknownTarget`。lead 不经过 runner 的登记路径，
    // 只能在这里补上；子代理有各自的 agent_identity，不走这条。
    // 幂等：同身份重复注册只重置条目状态，不会覆盖已投递的邮件。
    if config.recursion_depth == 0 && config.agent_identity.is_none() {
        agent_hub.lock().await.register_entry(
            crate::agent::messaging::LEAD_IDENTITY,
            "lead-session",
            Some(crate::agent::messaging::LEAD_IDENTITY.to_string()),
        );
    }
    let agent_hub_for_registry = agent_hub.clone();
    // AgentMail 局域网装配（入站 listener + 自动发现）在这里统一启动：
    // 交互与 headless 两条路径都会经过 build_runtime_services，headless
    // 不会发 InitAgentMail，若只在 UI 请求里装配就会收不到跨机来信。
    // 幂等且默认关闭，失败只记日志（见 remote::start_mail_surface）。
    let agent_hub_for_mail = agent_hub.clone();
    let subagent_tasks = existing_runtime
        .map(|runtime| runtime.subagent_tasks())
        .unwrap_or_default();
    // 统一运行注册表也随 RuntimeServices 跨重建/子代理传递，避免父子运行身份断裂。
    let run_registry = existing_runtime
        .map(|runtime| runtime.run_registry())
        .unwrap_or_default();
    let runtime_journal = existing_runtime
        .and_then(|runtime| runtime.runtime_journal())
        .unwrap_or_else(|| crate::core::observability::RuntimeJournal::from_config(config));
    let mcp_requests = existing_runtime
        .map(|runtime| runtime.mcp_requests())
        .unwrap_or_else(|| Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())));

    let mut registry_config = config.clone();
    registry_config.install_runtime_services(
        RuntimeServices::new(
            None,
            message_bus.clone(),
            mcp_manager.clone(),
            global_state.clone(),
        )
        .with_model_switch_cell(model_switch_cell.clone())
        .with_agent_hub(agent_hub_for_registry)
        .with_subagent_tasks(subagent_tasks.clone())
        .with_run_registry(run_registry.clone())
        .with_runtime_journal(runtime_journal.clone())
        .with_mcp_requests(mcp_requests.clone()),
    );
    let registry_config = Arc::new(registry_config);

    let tool_registry = build_core_tool_registry(
        config,
        registry_config,
        message_bus.clone(),
        global_state.clone(),
    )
    .await?;

    // 后台 SubAgent 通知队列（全局共享，供 AgentTool 写入、主 Agent 每轮消费）
    let notification_queue = existing_runtime
        .and_then(|runtime| runtime.notification_queue())
        .unwrap_or_else(|| {
            Arc::new(tokio::sync::Mutex::new(
                crate::agent::subagent::notification::NotificationQueue::new(),
            ))
        });

    // Re-install services with the notification queue attached (retains built registry)
    let mut services = RuntimeServices::new(
        Some(tool_registry.clone()),
        message_bus,
        mcp_manager,
        global_state,
    );
    services = services
        .with_notification_queue(notification_queue)
        .with_model_switch_cell(model_switch_cell)
        .with_agent_hub(agent_hub)
        .with_subagent_tasks(subagent_tasks)
        .with_run_registry(run_registry)
        .with_runtime_journal(runtime_journal)
        .with_mcp_requests(mcp_requests);

    // 启动 AgentMail 局域网装配（幂等；默认关闭，不起任何 socket）。
    crate::agent::messaging::remote::start_mail_surface(agent_hub_for_mail).await;

    Ok(RuntimeBootstrapArtifacts { services })
}

pub async fn build_core_tool_registry(
    config: &Config,
    config_arc: Arc<Config>,
    message_bus: Arc<MessageBus>,
    global_state: Arc<GlobalState>,
) -> Result<Arc<ToolRegistry>, Box<dyn std::error::Error>> {
    let registry = Arc::new(ToolRegistry::new(config_arc.clone()));

    apply_tool_registry_layer(
        ToolRegistryAssemblyLayer::CoreRuntime,
        &registry,
        config,
        &config_arc,
        &message_bus,
        &global_state,
        None,
    );

    Ok(registry)
}

fn apply_tool_registry_layer(
    layer: ToolRegistryAssemblyLayer,
    registry: &Arc<ToolRegistry>,
    selection_config: &Config,
    registry_config: &Arc<Config>,
    message_bus: &Arc<MessageBus>,
    global_state: &Arc<GlobalState>,
    client: Option<&StarClient>,
) {
    match layer {
        ToolRegistryAssemblyLayer::CoreRuntime => core_runtime::register_core_runtime_tools(
            registry,
            selection_config,
            registry_config,
            message_bus,
            global_state,
        ),
        ToolRegistryAssemblyLayer::AgentRuntime => agent_runtime::register_agent_runtime_tools(
            registry,
            registry_config,
            message_bus,
            global_state,
            client.expect("StarClient is required for agent runtime tool assembly"),
        ),
    }
}

/// 仅供测试：完整两层装配（CoreRuntime + AgentRuntime），Agent 层用空 StarClient。
///
/// 生产路径分两次走（`build_core_tool_registry` → `build_agent_runtime_artifacts`），
/// 中间隔着 RuntimeServices 的接线；测试只关心最终 registry 的完整视图。
#[cfg(test)]
pub(crate) async fn build_two_layer_registry_for_tests() -> Arc<ToolRegistry> {
    use crate::core::config::ConfigParameters;

    let bus = Arc::new(MessageBus::new(
        PolicyEngine::new(PolicyEngineConfig::default()),
        false,
    ));
    let gs = Arc::new(GlobalState::new());
    let model_switch_cell = crate::agent::model_switch::new_cell();

    let mut config = Config::new(ConfigParameters::default());
    config.install_runtime_services(
        RuntimeServices::new(None, bus.clone(), None, gs.clone())
            .with_model_switch_cell(model_switch_cell)
            .with_agent_hub(crate::agent::messaging::new_shared_router()),
    );
    let config = Arc::new(config);

    let registry = build_core_tool_registry(&config, config.clone(), bus.clone(), gs.clone())
        .await
        .expect("core tool registry should build in tests");
    let client = StarClient::new("", None, None, None, None);
    agent_runtime::register_agent_runtime_tools(&registry, &config, &bus, &gs, &client);
    registry
}

/// 子代理重装工具前先分离注册映射，避免覆盖父级或兄弟的客户端和 runner。

fn is_tool_in_child_config(config: &Config, name: &str) -> bool {
    if config
        .exclude_tools()
        .is_some_and(|list| list.iter().any(|t| t.eq_ignore_ascii_case(name)))
    {
        return false;
    }
    config
        .core_tools()
        .is_none_or(|list| list.iter().any(|t| t.eq_ignore_ascii_case(name)))
}

pub(crate) fn isolate_agent_tool_registry(config: Arc<Config>) -> Arc<Config> {
    let inherited = config
        .runtime_tool_registry()
        .expect("ToolRegistry not initialized");
    let services = config
        .runtime_services
        .as_ref()
        .expect("RuntimeServices not initialized");
    let mut local = (*config).clone();
    let registry_config = inherited.get_config();
    let same_agent = registry_config.recursion_depth == config.recursion_depth
        && registry_config.agent_identity == config.agent_identity;
    // 同一子代理每条消息会重建循环 Agent；保留它自己的槽，Skill 和循环才能读同一份。
    let model_switch_cell = if same_agent {
        config
            .runtime_model_switch_cell()
            .unwrap_or_else(crate::agent::model_switch::new_cell)
    } else {
        crate::agent::model_switch::new_cell()
    };
    let services = (**services)
        .clone()
        .with_tool_registry(None)
        .with_model_switch_cell(model_switch_cell);
    local.install_runtime_services(services.clone());
    // 注册表自己的配置不持有注册表，避免 Arc 循环；工具使用下面安装后的配置。
    let registry = Arc::new(inherited.fork_for_agent(Arc::new(local.clone())));
    local.install_runtime_services(services.with_tool_registry(Some(registry.clone())));
    let local = Arc::new(local);
    core_runtime::register_core_runtime_tools(
        &registry,
        &local,
        &local,
        &local
            .runtime_message_bus()
            .expect("message bus is inherited"),
        &local
            .runtime_global_state()
            .expect("global state is inherited"),
    );
    // TaskOutput / TaskStop 必须持有本子代理的配置（读取本项目的运行时任务注册表），
    // 不能直接沿用 fork_for_agent 克隆过来的父级 TaskStopTool（其内部 config 是父级白名单）。
    // Explorer 白名单不含它们，非 Explorer 子代理可查询/管理后台任务而不污染父级。
    if local.recursion_depth > 0 {
        if is_tool_in_child_config(&local, "TaskOutput") {
            registry.register_tool(Arc::new(
                crate::core::tools::task_management::TaskOutputTool::new(local.clone()),
            ));
        }
        if is_tool_in_child_config(&local, "TaskStop") {
            registry.register_tool(Arc::new(
                crate::core::tools::task_management::TaskStopTool::new(local.clone()),
            ));
        }
    }
    local
}

pub fn build_agent_runtime_artifacts(
    client: &StarClient,
    config: &Arc<Config>,
) -> AgentRuntimeBootstrapArtifacts {
    let tool_registry = config
        .runtime_tool_registry()
        .expect("ToolRegistry not initialized");
    let message_bus = config
        .runtime_message_bus()
        .expect("RuntimeServices not initialized");
    let global_state = config
        .runtime_global_state()
        .expect("RuntimeServices not initialized");

    apply_tool_registry_layer(
        ToolRegistryAssemblyLayer::AgentRuntime,
        &tool_registry,
        config.as_ref(),
        config,
        &message_bus,
        &global_state,
        Some(client),
    );

    AgentRuntimeBootstrapArtifacts {
        tool_registry,
        message_bus,
    }
}

use crate::agent::subagent::notification::NotificationQueue;
use crate::core::confirmation_bus::MessageBus;
use crate::core::mcp::request::RequestId;
use crate::core::state::GlobalState;
use crate::core::tools::ToolRegistry;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct RuntimeServices {
    tool_registry: Option<Arc<ToolRegistry>>,
    message_bus: Arc<MessageBus>,
    mcp_manager: Option<Arc<crate::core::mcp::MCPManager>>,
    global_state: Arc<GlobalState>,
    /// 后台 SubAgent 完成通知队列（全局共享，供 AgentTool 写入、主 Agent 每轮消费）
    notification_queue: Option<Arc<Mutex<NotificationQueue>>>,
    /// lead 的 Agent 与 SkillTool 共用；子代理使用独立模型切换槽。
    model_switch_cell: Option<crate::agent::model_switch::ModelSwitchCell>,
    /// Agent 间消息路由 hub（进程级单例，见 `agent::messaging::hub`）。
    agent_hub: Option<crate::agent::messaging::SharedAgentRouter>,
    subagent_tasks: crate::agent::subagent::tasks::SharedSubagentTasks,
    /// 统一运行注册表；跨 invocation 存活，供 Bash/SubAgent/MCP/Skill 共用身份与控制语义。
    run_registry: crate::core::run_identity::RunRegistry,
    /// 项目本地 Runtime Journal；跨 fresh Agent 共享同一写入 sink 与序号。
    runtime_journal: Option<crate::core::observability::RuntimeJournal>,
    /// MCP `tools/call` 的 request id 到可停止 task id 的临时映射。
    mcp_requests: Arc<std::sync::Mutex<HashMap<String, (String, RequestId)>>>,
}

impl RuntimeServices {
    pub fn new(
        tool_registry: Option<Arc<ToolRegistry>>,
        message_bus: Arc<MessageBus>,
        mcp_manager: Option<Arc<crate::core::mcp::MCPManager>>,
        global_state: Arc<GlobalState>,
    ) -> Self {
        Self {
            tool_registry,
            message_bus,
            mcp_manager,
            global_state,
            notification_queue: None,
            model_switch_cell: None,
            agent_hub: None,
            subagent_tasks: Arc::new(Mutex::new(Default::default())),
            run_registry: crate::core::run_identity::RunRegistry::new(),
            runtime_journal: None,
            mcp_requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    pub(crate) fn tool_registry(&self) -> Option<Arc<ToolRegistry>> {
        self.tool_registry.clone()
    }

    /// 仅替换工具映射，保留同一会话的审批、任务与消息句柄。
    pub(crate) fn with_tool_registry(mut self, registry: Option<Arc<ToolRegistry>>) -> Self {
        self.tool_registry = registry;
        self
    }

    pub(crate) fn message_bus(&self) -> Arc<MessageBus> {
        self.message_bus.clone()
    }

    pub(crate) fn mcp_manager(&self) -> Option<Arc<crate::core::mcp::MCPManager>> {
        self.mcp_manager.clone()
    }

    pub(crate) fn global_state(&self) -> Arc<GlobalState> {
        self.global_state.clone()
    }

    pub(crate) fn subagent_tasks(&self) -> crate::agent::subagent::tasks::SharedSubagentTasks {
        self.subagent_tasks.clone()
    }

    pub(crate) fn with_subagent_tasks(
        mut self,
        tasks: crate::agent::subagent::tasks::SharedSubagentTasks,
    ) -> Self {
        self.subagent_tasks = tasks;
        self
    }

    /// 设置或读取后台 SubAgent 通知队列
    pub fn with_notification_queue(mut self, queue: Arc<Mutex<NotificationQueue>>) -> Self {
        self.notification_queue = Some(queue);
        self
    }

    pub(crate) fn notification_queue(&self) -> Option<Arc<Mutex<NotificationQueue>>> {
        self.notification_queue.clone()
    }

    /// 设置 lead 的模型切换槽；子代理在 Agent 构造时各自建槽。
    pub fn with_model_switch_cell(
        mut self,
        cell: crate::agent::model_switch::ModelSwitchCell,
    ) -> Self {
        self.model_switch_cell = Some(cell);
        self
    }

    pub(crate) fn model_switch_cell(&self) -> Option<crate::agent::model_switch::ModelSwitchCell> {
        self.model_switch_cell.clone()
    }

    /// 设置或读取 Agent 间消息路由 hub（进程级单例）。
    pub fn with_agent_hub(mut self, hub: crate::agent::messaging::SharedAgentRouter) -> Self {
        self.agent_hub = Some(hub);
        self
    }

    pub(crate) fn agent_hub(&self) -> Option<crate::agent::messaging::SharedAgentRouter> {
        self.agent_hub.clone()
    }

    /// 统一运行注册表；所有后台/长运行工作共用身份与控制语义。
    pub fn run_registry(&self) -> crate::core::run_identity::RunRegistry {
        self.run_registry.clone()
    }

    /// 用指定注册表替换（子代理共享父注册表以便父子关联）。
    pub fn with_run_registry(mut self, registry: crate::core::run_identity::RunRegistry) -> Self {
        self.run_registry = registry;
        self
    }

    /// 挂载项目本地 Runtime Journal；子代理和 fresh Agent 共享同一 sink。
    pub fn with_runtime_journal(
        mut self,
        journal: crate::core::observability::RuntimeJournal,
    ) -> Self {
        self.runtime_journal = Some(journal);
        self
    }

    pub(crate) fn runtime_journal(&self) -> Option<crate::core::observability::RuntimeJournal> {
        self.runtime_journal.clone()
    }

    /// MCP 请求控制映射；跨 runtime 重建共享，避免取消时丢失 request id。
    pub(crate) fn mcp_requests(
        &self,
    ) -> Arc<std::sync::Mutex<HashMap<String, (String, RequestId)>>> {
        Arc::clone(&self.mcp_requests)
    }

    pub(crate) fn with_mcp_requests(
        mut self,
        requests: Arc<std::sync::Mutex<HashMap<String, (String, RequestId)>>>,
    ) -> Self {
        self.mcp_requests = requests;
        self
    }
}

pub type RuntimeHandles = RuntimeServices;

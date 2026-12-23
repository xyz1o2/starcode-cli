use crate::core::confirmation_bus::MessageBus;
use crate::types::ToolConfirmationOutcome;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

/// 工具执行流保留原错误类型及调用方的借用生命周期。
pub type ToolExecutionFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<ToolResult, Box<dyn std::error::Error>>>
            + Send
            + 'a,
    >,
>;

/// 确认准备的异步结果，和真正执行的 watchdog 生命周期分离。
pub type ToolConfirmationFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<
                    Option<ToolCallConfirmationDetails>,
                    Box<dyn std::error::Error + Send + Sync>,
                >,
            > + Send
            + 'a,
    >,
>;

#[derive(Debug, Clone)]
pub struct ToolLocation {
    pub path: PathBuf,
    pub location_type: LocationType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocationType {
    Read,
    Write,
    Execute,
}

/// 工具额外暴露的可查询信息。
///
/// 见 [`BaseDeclarativeTool::extras`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolExtras {
    /// `Skill` 工具管着的 skill 名字（用户自定义 agent + 用户 SKILL.md）。
    SkillNames(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Read,
    Edit,
    Search,
    Execute,
    Think,
    Other,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiffStat {
    pub model_added_lines: usize,
    pub model_removed_lines: usize,
    pub model_added_chars: usize,
    pub model_removed_chars: usize,
    pub user_added_lines: usize,
    pub user_removed_lines: usize,
    pub user_added_chars: usize,
    pub user_removed_chars: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileDiff {
    pub file_diff: String,
    pub file_name: String,
    pub original_content: Option<String>,
    pub new_content: String,
    pub diff_stat: Option<DiffStat>,
}

#[derive(Debug, Clone, Default)]
pub struct ToolResult {
    pub llm_content: Option<String>,
    pub return_display: Option<String>,
    pub output: String,
    pub error: Option<ToolError>,
    pub data: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct ToolError {
    pub error_type: String,
    pub message: String,
}

#[derive(Clone)]
pub struct ToolCallConfirmationDetails {
    pub confirmation_type: ConfirmationType,
    pub title: String,
    pub prompt: String,
    pub on_confirm: Arc<dyn Fn(ToolConfirmationOutcome, Option<String>) + Send + Sync>,
}

impl std::fmt::Debug for ToolCallConfirmationDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolCallConfirmationDetails")
            .field("confirmation_type", &self.confirmation_type)
            .field("title", &self.title)
            .field("prompt", &self.prompt)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmationType {
    Info,
    Warning,
    Danger,
    Ask,
}

/// 工具执行前的命令审批入口；批准值只能由执行器构造。
#[async_trait::async_trait]
pub trait CommandApproval: Send + Sync {
    async fn approve_command(
        &self,
        command: &str,
        cwd: &std::path::Path,
        signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<ApprovedCommand, String>;
}

/// 命令、工作目录与审批结果绑定，不允许执行阶段重新解析模板。
#[derive(Debug, Clone)]
pub struct ApprovedCommand {
    command: String,
    cwd: std::path::PathBuf,
}

impl ApprovedCommand {
    pub(crate) fn new(command: String, cwd: std::path::PathBuf) -> Self {
        Self { command, cwd }
    }

    pub async fn execute(
        &self,
        timeout: std::time::Duration,
        signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<String, String> {
        crate::core::tools::shell::run_controlled_command(&self.command, &self.cwd, timeout, signal)
            .await
    }
}

pub trait ToolInvocation: Send + Sync {
    /// 绑定真实工具调用身份，供派生任务的 UI 去重使用，不来自模型参数。
    fn set_originating_tool_call(&mut self, _call: &crate::types::StarToolCall) {}

    /// 由执行器注入本地用户调用来源；不得从模型工具参数恢复。
    fn set_user_invoked(&mut self, _user_invoked: bool) {}

    /// 具备独立有效执行预算的编排器可替代外层 watchdog；普通工具始终使用默认值。
    fn manages_execution_budget(&self) -> bool {
        false
    }

    /// 准备与审批不计入执行 watchdog；默认工具无需准备。
    fn preflight<'a>(
        &'a mut self,
        _approval: &'a dyn CommandApproval,
        _signal: Option<&'a tokio_util::sync::CancellationToken>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    /// 真实调用方的目录与工具范围，不使用共享注册表里的旧配置。
    fn set_agent_parent_config(&mut self, _config: &crate::core::config::Config) {}

    /// 执行器提供真实调用方的结构化历史，只有 Agent 的 fork 路径消费。
    /// 不从模型参数反序列化，避免伪造父会话或污染共享工具注册表。
    fn set_agent_parent_context(&mut self, _messages: Arc<Vec<crate::types::StarMessage>>) {}

    /// 从真实调用方继承当前客户端；共享注册表中的启动快照可能已经过时。
    fn set_agent_parent_client(&mut self, _client: &crate::llm::client::StarClient) {}

    /// 从真实调用方继承当前逻辑回合冻结的思考力度。
    fn set_agent_parent_thinking_effort(&mut self, _effort: crate::types::ThinkingEffort) {}

    /// 从真实调用方继承消息 hub 中的发件身份。
    fn set_agent_parent_identity(&mut self, _identity: Option<String>) {}

    fn get_description(&self) -> String;
    fn tool_locations(&self) -> Vec<ToolLocation>;

    /// 执行前冻结的实际参数；策略、确认卡和授权签名必须查看同一份调用。
    /// 默认沿用模型参数，不由工具名称猜测隐含命令。
    fn permission_arguments(&self) -> Option<serde_json::Value> {
        None
    }

    /// 额外的分类证据，不代表用户授权，也不能进入远端工具的参数正文。
    fn classification_context(&self) -> Option<serde_json::Value> {
        None
    }
    fn should_confirm_execute(
        &self,
        _abort_signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> ToolConfirmationFuture<'_> {
        Box::pin(async { Ok(None) })
    }
    fn execute(
        &self,
        signal: Option<&tokio_util::sync::CancellationToken>,
        update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> ToolExecutionFuture<'_>;
}

pub trait BaseDeclarativeTool: Send + Sync {
    fn name(&self) -> &str;
    fn display_name(&self) -> &str;
    fn description(&self) -> &str;
    fn kind(&self) -> Kind;
    fn parameter_schema(&self) -> serde_json::Value;

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>>;

    fn is_output_markdown(&self) -> bool {
        false
    }

    fn can_update_output(&self) -> bool {
        false
    }

    fn is_read_only(&self) -> bool {
        false
    }

    /// 必须由用户现场决定，不能用分类器或通用授权代替交互。
    fn requires_user_interaction(&self) -> bool {
        false
    }

    /// 这个工具**额外提供**的可查询信息（默认没有）。
    ///
    /// 注册表里存的是 `Arc<dyn BaseDeclarativeTool>`，有些查询需要工具
    /// **自己**才知道的信息 —— 比如「`Skill` 工具管着哪些 skill 名」。
    /// 不给 `as_any`（那要 80 多个实现都改）也不靠 `name()` 猜（那拿不到
    /// 列表），于是用这个可选钩子：只有需要暴露额外信息的工具才实现它。
    ///
    /// 当前唯一的使用者：`Skill` 工具 → `SkillExtras::SkillNames`。
    fn extras(&self) -> Option<ToolExtras> {
        None
    }

    fn permission_cache_identity(&self) -> Option<String> {
        None
    }

    /// 这个工具要求**每次都**过一遍自己的 `should_confirm_execute`，
    /// 即便已经有通用授权（策略放行 / 会话授权 / 持久授权）。
    ///
    /// 用于依赖具体参数或目标路径的二次授权（`Edit` 关心未信任目录）。
    ///
    /// 注意它**不是**"可以否决用户授权"：用户按下「本会话允许 / 总是允许」之后，
    /// 授权必须真的生效。曾经这条被当成否决权，于是授权写进去了却永远读不回来 ——
    /// 用户点完「允许本会话」，下一次照样弹框。
    fn requires_invocation_confirmation(&self) -> bool {
        false
    }

    fn normalize_confirmation_outcome(
        &self,
        outcome: crate::types::ToolConfirmationOutcome,
    ) -> crate::types::ToolConfirmationOutcome {
        outcome
    }

    /// 工具结果的最大字符数限制（对标 Claude Code 的 maxResultSizeChars）
    ///
    /// 超出限制的结果会被截断，完整内容持久化到磁盘。
    /// 返回 None 表示使用默认限制。
    /// 返回 Some(usize::MAX) 表示不限制（如 FileReadTool）。
    fn max_result_size_chars(&self) -> Option<usize> {
        None // 使用全局默认值
    }
}

pub struct BaseToolInvocation {
    pub params: serde_json::Value,
    pub message_bus: Option<MessageBus>,
    pub tool_name: Option<String>,
    pub tool_display_name: Option<String>,
    pub server_name: Option<String>,
}

impl BaseToolInvocation {
    pub fn new(
        params: serde_json::Value,
        message_bus: Option<MessageBus>,
        tool_name: Option<String>,
        tool_display_name: Option<String>,
        server_name: Option<String>,
    ) -> Self {
        Self {
            params,
            message_bus,
            tool_name,
            tool_display_name,
            server_name,
        }
    }

    pub fn get_tool_name(&self) -> &str {
        self.tool_name.as_deref().unwrap_or("unknown")
    }

    pub fn get_display_name(&self) -> &str {
        self.tool_display_name
            .as_deref()
            .unwrap_or_else(|| self.get_tool_name())
    }

    pub fn get_server_name(&self) -> Option<&str> {
        self.server_name.as_deref()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionDeclaration {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    #[serde(rename = "parametersJsonSchema")]
    pub parameters_json_schema: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub file: String,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub text: Option<String>,
    pub match_content: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileSearchResult {
    pub path: String,
    pub name: String,
    pub score: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedSearchResult {
    #[serde(rename = "type")]
    pub result_type: String, // "text" or "file"
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<u32>,
}

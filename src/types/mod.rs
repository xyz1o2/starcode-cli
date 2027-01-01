/// 类型定义模块
///
pub mod command;
pub mod image_attachment;
pub mod message;
pub use image_attachment::{ImageAttachment, InputIntent, UserInput};
pub mod permissions;
pub mod tools;

pub use command::*;
pub use message::*;
pub use permissions::*;
pub use tools::*;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    /// 给模型看的正文，与 `output` 分离。
    ///
    /// `output` 是**给人看**的摘要：UI 把它渲染成那一行折叠结果，模型不该读它。
    /// `llm_content` 是**给模型看**的完整正文：工具名列表、参数 schema、使用说明。
    ///
    /// 曾经这两个通道只有 `output` 一条，于是 `ToolSearch` 这类"摘要一行、
    /// 正文另存"的工具，模型只收到 `"Found 3 tool(s) for 'exa'"` —— 工具名和
    /// schema 全丢，模型只能反复瞎猜工具名。`llm_content` 存在却没人读，
    /// 等于把发现工具的唯一途径堵死了。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llm_content: Option<String>,
}

impl ToolResult {
    /// 展示正文保留失败输出和错误摘要；已含摘要时不重复添加。
    pub(crate) fn display_output(&self) -> std::borrow::Cow<'_, str> {
        let output = self.output.as_deref().unwrap_or("");
        if self.success {
            return std::borrow::Cow::Borrowed(output);
        }
        let error = self.error.as_deref().unwrap_or("");
        if output.trim().is_empty() {
            std::borrow::Cow::Borrowed(error)
        } else if error.trim().is_empty() || output.contains(error) {
            std::borrow::Cow::Borrowed(output)
        } else {
            std::borrow::Cow::Owned(format!("{error}\n{output}"))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditorCommand {
    pub command: EditorCommandType,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_str: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_str: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insert_line: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub enum EntryStatus {
    #[default]
    Normal, // 正常状态
    Success,    // 成功
    Error,      // 错误
    Warning,    // 警告
    Cancelled,  // 已取消
    InProgress, // 进行中
    Pending,    // 等待中
    /// 软失败：工具执行报错但回合仍在继续，红 提级按「回合终结性」门控 ——
    /// 正常收尾保持灰化折叠显示，回合出错（Error）时提级回红（见
    /// `stream::handle_error_message`）。工具失败不阻断回合时
    /// 只折叠呈现，不抢视觉焦点。
    SoftError,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum EditorCommandType {
    View,
    StrReplace,
    Create,
    Insert,
    UndoEdit,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub enum ChatEntryType {
    #[default]
    User,
    Assistant,
    ToolResult,
    ToolCall,
    ToolConfirmation, // 工具确认卡片（内联显示在对话流中）

    // 新增消息类型
    SystemMessage,   // 系统消息（通知、警告等）
    ErrorMessage,    // 错误消息
    DiffBlock,       // Diff 块
    CodeBlock,       // 代码块
    ProgressMessage, // 进度消息
    CollapsedGroup,  // 折叠组（用于折叠多个消息）
    GroupedToolUse,  // 分组工具调用（连续的工具调用合并显示）
    CompactSummary,  // 压缩摘要
    AgentTask,       // 单个 Agent 任务条目（含子消息列表）
    AgentGroup,      // 多个 Agent 并发任务组
}

/// Agent 任务状态
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum AgentTaskStatus {
    #[default]
    Running,
    Completed,
    Failed,
    Background, // 异步后台运行
    Rejected,   // 用户拒绝授权（对标 renderToolUseRejectedMessage）
    Killed,     // 主动停止，区别于执行失败
    Paused,     // 安全边界暂停，保留检查点可续跑，不是终态成功也不是取消
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatEntry {
    #[serde(rename = "type")]
    pub entry_type: ChatEntryType,
    pub content: String,
    #[serde(default)]
    pub input_intent: InputIntent,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    pub timestamp: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<StarToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<StarToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_result: Option<ToolResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_streaming: Option<bool>,
    // 工具确认信息（用于内联确认卡片）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<ToolConfirmation>,
    /// 确认卡对应的 bus correlation id，用于匹配迟到的授权保存回执。
    #[serde(skip)]
    pub confirmation_correlation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// Frozen elapsed ms when reasoning finished — prevents timer from ticking
    /// on completed thinking blocks while new blocks are still streaming.
    #[serde(skip)]
    pub reasoning_finished_elapsed_ms: Option<u128>,
    /// 思考结束时保留最后显示的动画帧；历史恢复时使用默认静态标记。
    #[serde(skip)]
    pub reasoning_finished_marker: Option<String>,
    /// 思考块**开始**的时刻，用于流式期间的实时计时（"Thinking 5s…"）。
    ///
    /// 为什么不能用 `reasoning_finished_elapsed_ms`：那是结束时刻冻结的值，
    /// 流式期间它还是 `None`，于是进行中的思考块没有耗时可显示。而回合级的
    /// `state.thinking_started_at` 也不够用 —— 一轮里可能有多个思考块
    /// （工具调用前后各一个），它们各自的开始时刻不同。
    #[serde(skip)]
    pub reasoning_started_at: Option<std::time::Instant>,
    // Transient welcome header — never persisted to session files
    #[serde(skip)]
    pub is_welcome: bool,

    // 折叠相关字段
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collapsed_entries: Option<Vec<ChatEntry>>, // 折叠的子条目
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_collapsed: Option<bool>, // 是否折叠
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collapse_summary: Option<String>, // 折叠摘要
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>, // 分组 ID

    // Diff 相关字段
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_content: Option<String>, // Diff 内容
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>, // 文件路径

    // 状态相关字段
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<EntryStatus>, // 条目状态
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<f32>, // 进度 (0.0 - 1.0)

    // 每条回复的费用（仅 assistant 条目）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    // 工具执行耗时（毫秒，仅 ToolResult 条目）
    #[serde(skip)]
    pub tool_elapsed_ms: Option<u128>,

    // ============ Agent 任务相关字段 ============
    /// Agent 任务 ID
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_task_id: Option<String>,
    /// Agent 类型（"fork" | "general-purpose" | "worker" ...）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    /// Agent 描述
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_description: Option<String>,
    /// Agent 任务状态
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<AgentTaskStatus>,
    /// Agent 工具使用次数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_tool_use_count: Option<u32>,
    /// Agent Token 使用量
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_tokens: Option<u32>,
    /// Agent 是否完成
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_is_resolved: Option<bool>,
    /// Agent 是否出错
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_is_error: Option<bool>,
    /// Agent 是否异步
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_is_async: Option<bool>,
    /// Agent 最后工具信息
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_last_tool_info: Option<String>,
    /// Agent 内部子消息
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_sub_entries: Option<Vec<ChatEntry>>,
    /// Agent 组的任务 ID 列表（仅 AgentGroup 类型）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_task_ids: Option<Vec<String>>,
    /// Agent 自定义名称（teammate `@name` 显示，对标 renderGroupedAgentToolUse 的 name）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// 后台 Agent 的任务描述（backgrounded 状态下替代 "Done" 显示）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_task_description: Option<String>,
    /// 按任务身份保存原始派单范围；后台启动、分组及历史序列化均保留。
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub agent_delegated_scopes: std::collections::BTreeMap<String, String>,
    // ============================================
}

impl ChatEntry {
    pub fn new(entry_type: ChatEntryType, content: String) -> Self {
        Self {
            entry_type,
            content,
            input_intent: InputIntent::Literal,
            images: Vec::new(),
            timestamp: Utc::now(),
            tool_calls: None,
            tool_call: None,
            tool_result: None,
            is_streaming: None,
            confirmation: None,
            confirmation_correlation_id: None,
            reasoning_content: None,
            reasoning_finished_elapsed_ms: None,
            reasoning_finished_marker: None,
            reasoning_started_at: None,
            is_welcome: false,
            // 新增字段
            collapsed_entries: None,
            is_collapsed: None,
            collapse_summary: None,
            group_id: None,
            diff_content: None,
            file_path: None,
            status: None,
            progress: None,
            cost: None,
            tool_elapsed_ms: None,
            // Agent 任务字段
            agent_task_id: None,
            agent_type: None,
            agent_description: None,
            agent_status: None,
            agent_tool_use_count: None,
            agent_tokens: None,
            agent_is_resolved: None,
            agent_is_error: None,
            agent_is_async: None,
            agent_last_tool_info: None,
            agent_sub_entries: None,
            agent_task_ids: None,
            agent_name: None,
            agent_task_description: None,
            agent_delegated_scopes: std::collections::BTreeMap::new(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::new(ChatEntryType::User, content.into())
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new(ChatEntryType::Assistant, content.into())
    }

    pub fn assistant_with_tool_calls(tool_calls: Vec<StarToolCall>) -> Self {
        let mut entry = Self::new(ChatEntryType::Assistant, String::new());
        entry.tool_calls = Some(tool_calls);
        entry
    }

    pub fn tool_call(content: impl Into<String>, tool_call: StarToolCall) -> Self {
        let mut entry = Self::new(ChatEntryType::ToolCall, content.into());
        entry.tool_call = Some(tool_call);
        entry
    }

    pub fn tool_result(
        content: impl Into<String>,
        tool_call: StarToolCall,
        tool_result: ToolResult,
    ) -> Self {
        let mut entry = Self::new(ChatEntryType::ToolResult, content.into());
        entry.tool_call = Some(tool_call);
        entry.tool_result = Some(tool_result);
        entry
    }

    /// 失败的工具结果在到达时就置为软失败，避免回合中途闪一帧红 又在
    /// Done 后变暗 —— 提级只发生在回合走到 Error（`handle_error_message`）时。
    pub fn with_soft_error_on_failure(mut self, tool_result: &ToolResult) -> Self {
        if !tool_result.success {
            self.status = Some(EntryStatus::SoftError);
        }
        self
    }

    pub fn with_streaming(mut self, is_streaming: bool) -> Self {
        self.is_streaming = Some(is_streaming);
        self
    }

    pub fn with_reasoning(mut self, reasoning: impl Into<String>) -> Self {
        self.reasoning_content = Some(reasoning.into());
        self
    }

    pub fn with_confirmation(mut self, confirmation: ToolConfirmation) -> Self {
        self.confirmation = Some(confirmation);
        self
    }

    pub fn with_welcome(mut self) -> Self {
        self.is_welcome = true;
        self
    }

    // 新增构造函数
    pub fn system_message(content: impl Into<String>) -> Self {
        Self::new(ChatEntryType::SystemMessage, content.into())
    }

    pub fn error_message(content: impl Into<String>) -> Self {
        let mut entry = Self::new(ChatEntryType::ErrorMessage, content.into());
        entry.status = Some(EntryStatus::Error);
        entry
    }

    pub fn diff_block(diff_content: impl Into<String>, file_path: impl Into<String>) -> Self {
        let mut entry = Self::new(ChatEntryType::DiffBlock, String::new());
        entry.diff_content = Some(diff_content.into());
        entry.file_path = Some(file_path.into());
        entry
    }

    pub fn code_block(content: impl Into<String>, language: impl Into<String>) -> Self {
        let mut entry = Self::new(ChatEntryType::CodeBlock, content.into());
        entry.file_path = Some(language.into()); // 复用 file_path 存储语言
        entry
    }

    pub fn progress_message(content: impl Into<String>, progress: f32) -> Self {
        let mut entry = Self::new(ChatEntryType::ProgressMessage, content.into());
        entry.progress = Some(progress.clamp(0.0, 1.0));
        entry.status = Some(EntryStatus::InProgress);
        entry
    }

    pub fn collapsed_group(entries: Vec<ChatEntry>, summary: impl Into<String>) -> Self {
        let mut entry = Self::new(ChatEntryType::CollapsedGroup, String::new());
        entry.collapsed_entries = Some(entries);
        entry.collapse_summary = Some(summary.into());
        entry.is_collapsed = Some(true);
        entry
    }

    pub fn grouped_tool_use(entries: Vec<ChatEntry>, group_id: impl Into<String>) -> Self {
        let mut entry = Self::new(ChatEntryType::GroupedToolUse, String::new());
        entry.collapsed_entries = Some(entries);
        entry.group_id = Some(group_id.into());
        entry
    }

    pub fn with_status(mut self, status: EntryStatus) -> Self {
        self.status = Some(status);
        self
    }

    pub fn with_progress(mut self, progress: f32) -> Self {
        self.progress = Some(progress.clamp(0.0, 1.0));
        self
    }

    pub fn with_file_path(mut self, path: impl Into<String>) -> Self {
        self.file_path = Some(path.into());
        self
    }

    pub fn with_group_id(mut self, id: impl Into<String>) -> Self {
        self.group_id = Some(id.into());
        self
    }

    // ── Agent 任务构造函数 ──

    /// 创建单个 Agent 任务条目
    pub fn agent_task(task_id: impl Into<String>, agent_type: impl Into<String>) -> Self {
        let mut entry = Self::new(ChatEntryType::AgentTask, String::new());
        entry.agent_task_id = Some(task_id.into());
        entry.agent_type = Some(agent_type.into());
        entry.agent_status = Some(AgentTaskStatus::Running);
        entry.agent_tool_use_count = Some(0);
        entry.agent_tokens = Some(0);
        entry.agent_is_resolved = Some(false);
        entry.agent_is_error = Some(false);
        entry.agent_is_async = Some(false);
        entry.agent_sub_entries = Some(Vec::new());
        entry
    }

    /// 创建 Agent 并发任务组条目
    pub fn agent_group(task_ids: Vec<String>) -> Self {
        let mut entry = Self::new(ChatEntryType::AgentGroup, String::new());
        entry.agent_task_ids = Some(task_ids);
        entry
    }

    /// 设置 Agent 描述
    pub fn with_agent_description(mut self, desc: impl Into<String>) -> Self {
        self.agent_description = Some(desc.into());
        self
    }

    /// 设置 Agent 异步状态
    pub fn with_agent_async(mut self, is_async: bool) -> Self {
        self.agent_is_async = Some(is_async);
        self
    }

    /// 设置 Agent 自定义名称（teammate `@name`）
    pub fn with_agent_name(mut self, name: Option<String>) -> Self {
        self.agent_name = name.filter(|s| !s.trim().is_empty());
        self
    }

    /// 设置后台 Agent 的任务描述
    pub fn with_agent_task_description(mut self, desc: Option<String>) -> Self {
        self.agent_task_description = desc.filter(|s| !s.trim().is_empty());
        self
    }

    /// 该 Agent 是否处于「已转入后台」状态（对标 AgentProgressLine 的 isBackgrounded）
    pub fn agent_is_backgrounded(&self) -> bool {
        self.agent_is_async.unwrap_or(false) && self.agent_is_resolved.unwrap_or(false)
    }

    // 辅助方法
    pub fn is_collapsible(&self) -> bool {
        matches!(
            self.entry_type,
            ChatEntryType::CollapsedGroup | ChatEntryType::GroupedToolUse
        )
    }

    pub fn get_status_icon(&self) -> &'static str {
        match &self.status {
            Some(EntryStatus::Success) => "",
            Some(EntryStatus::Error) => "",
            Some(EntryStatus::SoftError) => "",
            Some(EntryStatus::Warning) => "",
            Some(EntryStatus::Cancelled) => "⊘",
            Some(EntryStatus::InProgress) => "●",
            Some(EntryStatus::Pending) => "○",
            _ => "",
        }
    }

    pub fn get_status_color(&self) -> ratatui::style::Color {
        match &self.status {
            Some(EntryStatus::Success) => ratatui::style::Color::Green,
            Some(EntryStatus::Error) => ratatui::style::Color::Red,
            Some(EntryStatus::SoftError) => ratatui::style::Color::DarkGray,
            Some(EntryStatus::Warning) => ratatui::style::Color::Yellow,
            Some(EntryStatus::Cancelled) => ratatui::style::Color::DarkGray,
            Some(EntryStatus::InProgress) => ratatui::style::Color::Blue,
            Some(EntryStatus::Pending) => ratatui::style::Color::DarkGray,
            _ => ratatui::style::Color::White,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StarMessage {
    /// Session metadata for a persisted compression summary. Provider adapters build
    /// their own messages and only receive the role and content of the summary.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_compact_summary: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    pub role: String,
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<StarToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Anthropic-style prompt cache control hint.
    /// When set to `{"type": "ephemeral"}`, this content block will be
    /// cached server-side for reuse across turns, reducing input token
    /// costs by 30-50% for repeated system prompts.
    ///
    /// 这个字段**不参与请求构造** —— 请求侧的断点由两条路径各自打：
    /// Anthropic 走 rig 的 `with_prompt_caching()`，OpenAI 兼容走
    /// `llm::prompt_cache_ext::PromptCacheExt`。所以「provider 不支持」不是
    /// 「静默忽略」，而是「根本没发出去」。
    ///
    /// 它保留下来是为了让 prompt builder 一侧能区分静态段与准静态段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<serde_json::Value>,
}

impl StarMessage {
    pub fn new(role: impl Into<String>, content: impl Into<Option<String>>) -> Self {
        Self {
            is_compact_summary: false,
            role: role.into(),
            content: content.into(),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            cache_control: None,
            images: Vec::new(),
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self::new("system", Some(content.into()))
    }

    pub(crate) fn compact_summary(content: impl Into<String>) -> Self {
        let mut msg = Self::system(content);
        msg.is_compact_summary = true;
        msg
    }

    /// Create a system message with Anthropic-style prompt cache hint.
    /// Marks this content block with `cache_control: {"type": "ephemeral"}`
    /// so it's cached server-side for reuse across turns. Use this for
    /// static system prompt parts (core identity, security policy, etc.).
    pub fn cached_system(content: impl Into<String>) -> Self {
        let mut msg = Self::new("system", Some(content.into()));
        msg.cache_control = Some(serde_json::json!({"type": "ephemeral"}));
        msg
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::new("user", Some(content.into()))
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new("assistant", Some(content.into()))
    }

    pub fn assistant_with_tool_calls(tool_calls: Vec<StarToolCall>) -> Self {
        let mut msg = Self::new("assistant", None::<String>);
        msg.tool_calls = Some(sanitize_tool_call_list(tool_calls));
        msg
    }

    pub fn with_reasoning(mut self, reasoning: impl Into<String>) -> Self {
        self.reasoning_content = Some(reasoning.into());
        self
    }

    pub fn with_cache_control(mut self, cache_control: serde_json::Value) -> Self {
        self.cache_control = Some(cache_control);
        self
    }

    pub fn with_tool_calls(mut self, tool_calls: Vec<StarToolCall>) -> Self {
        self.tool_calls = Some(sanitize_tool_call_list(tool_calls));
        self
    }

    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            is_compact_summary: false,
            role: "tool".to_string(),
            content: Some(content.into()),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
            cache_control: None,
            images: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StarTool {
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: StarToolFunction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StarToolFunction {
    pub name: String,
    pub description: String,
    pub parameters: StarToolParameters,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StarToolParameters {
    #[serde(rename = "type")]
    pub param_type: String,
    pub properties: HashMap<String, serde_json::Value>,
    pub required: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StarToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: StarToolCallFunction,
}

impl StarToolCall {
    /// 仅从 Agent 原始参数取需求范围；不以短描述或其他工具正文冒充派单。
    pub(crate) fn delegated_scope(&self) -> Option<String> {
        if self.function.name != "Agent" {
            return None;
        }
        let args: serde_json::Value = serde_json::from_str(&self.function.arguments).ok()?;
        ["scope", "prompt"].into_iter().find_map(|key| {
            args.get(key)
                .and_then(|value| value.as_str())
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        })
    }

    /// Ensure `function.arguments` is valid JSON.
    /// Attempts simple repairs (trailing commas, unbalanced braces) on invalid input.
    /// Falls back to `"{}"` if repair fails.
    pub fn sanitize_arguments(&mut self) {
        self.function.arguments = sanitize_tool_arguments(&self.function.arguments);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StarToolCallFunction {
    pub name: String,
    pub arguments: String,
}

/// Validate and optionally repair a tool call's arguments JSON string.
///
/// Some providers (e.g., Minimax) reject requests when the conversation
/// history contains a previous tool call with malformed arguments JSON.
/// This function catches and repairs common LLM JSON generation errors
/// before the arguments are serialized back into the API request.
fn sanitize_tool_arguments(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "{}".to_string();
    }

    // Fast path: already valid JSON
    if serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
        return trimmed.to_string();
    }

    // Repair attempt 1: strip trailing commas (common LLM error)
    let no_trailing = trimmed.replace(",}", "}").replace(",]", "]");
    if no_trailing != trimmed && serde_json::from_str::<serde_json::Value>(&no_trailing).is_ok() {
        return no_trailing;
    }

    // Repair attempt 2: balance braces — append missing closing chars
    let (open_braces, close_braces) = count_braces(&no_trailing);
    if open_braces > close_braces {
        let diff = open_braces - close_braces;
        let suffix = "}".repeat(diff);
        let balanced = format!("{}{}", no_trailing, suffix);
        if serde_json::from_str::<serde_json::Value>(&balanced).is_ok() {
            return balanced;
        }
    }

    // Fallback: empty object
    "{}".to_string()
}

fn sanitize_tool_call_list(tool_calls: Vec<StarToolCall>) -> Vec<StarToolCall> {
    tool_calls
        .into_iter()
        .map(|mut tc| {
            tc.sanitize_arguments();
            tc
        })
        .collect()
}

fn count_braces(s: &str) -> (usize, usize) {
    let mut open = 0usize;
    let mut close = 0usize;
    for ch in s.chars() {
        match ch {
            '{' => open += 1,
            '}' => close += 1,
            _ => {}
        }
    }
    (open, close)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StarResponse {
    pub choices: Vec<StarChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<StarUsage>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct StarUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
    /// Cache read tokens (prompt cache hits) — Anthropic/DeepSeek specific
    #[serde(default)]
    pub cache_read_tokens: u32,
    /// Cache creation tokens (prompt cache writes) — Anthropic/DeepSeek specific
    #[serde(default)]
    pub cache_creation_tokens: u32,
    /// Whether the provider explicitly reported cache accounting for this response.
    ///
    /// Zero counters alone cannot distinguish no cache use from an adapter that has no
    /// cache telemetry, so callers must use this provenance flag before warning users.
    #[serde(default)]
    pub cache_telemetry_reported: bool,
}

/// 计算 prompt cache 命中率（0-100）。
///
/// # 为什么不能直接相除
///
/// 两种 provider 的 `prompt_tokens` 语义相反：
///
/// - **Anthropic**：`input_tokens` **不含**缓存读，缓存读是额外的 `cache_read_input_tokens`。
/// - **OpenAI / DeepSeek / 聚合网关**：`prompt_tokens` **已含**缓存命中
///   （`prompt_tokens_details.cached_tokens` 是它的子集）。
///
/// 直接拿 `cache_read / prompt_tokens` 在 Anthropic 侧会算出大于 100% 的值，在
/// OpenAI 侧才是对的。唯一的跨 provider 分母是「输入侧总量」：
///
/// ```text
/// input_side = total_tokens - completion_tokens
/// ```
///
/// Anthropic 侧它恰等于 `input + cache_read + cache_creation`，OpenAI 侧退回
/// `prompt_tokens`。这也是状态栏 `input_context_tokens` 用的同一个表达式。
///
/// provider 没有上报缓存遥测时返回 `None` —— 零计数无法区分「没缓存」和
/// 「这个 adapter 根本不报缓存」，不该编一个命中率出来。
pub fn cache_hit_rate(usage: &StarUsage) -> Option<f64> {
    if !usage.cache_telemetry_reported {
        return None;
    }
    let input_side = usage.total_tokens.saturating_sub(usage.completion_tokens);
    let denominator = if input_side > 0 {
        input_side
    } else if usage.prompt_tokens > 0 {
        usage.prompt_tokens
    } else {
        usage.total_tokens
    };
    if denominator == 0 {
        return None;
    }
    Some((usage.cache_read_tokens as f64 / denominator as f64) * 100.0)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StarChoice {
    pub message: StarMessage,
    pub finish_reason: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SearchParameters {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SearchOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_parameters: Option<SearchParameters>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StreamingChunk {
    pub chunk_type: StreamingChunkType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<StarToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<StarToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_result: Option<ToolResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<StarUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_event: Option<TraceEvent>,
    // ============ 智能化改进 10: 进度信息 ============
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<ToolProgress>, // 工具执行进度信息
    // ============================================
    // ============ UX 改进: 确认信息 ============
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<ToolConfirmation>, // 工具执行确认信息
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    // ============================================
    // ============ Agent 任务 UI ============
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<AgentTaskStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_tool_use_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_is_async: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_is_resolved: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_is_error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_last_tool_info: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_task_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_new_sub_entries: Option<Vec<ChatEntry>>,
    /// 为 true 时子条目是同一任务的完整累计快照；旧生产者缺省为增量。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_sub_entries_is_snapshot: Option<bool>,
    /// 后端报告的终态耗时；旧生产者可以不提供。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_duration_ms: Option<u64>,
    /// 子代理终态/暂停交接包摘要（可操作的完整纯文本，供详情页直接展示与复制）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_handoff_summary: Option<String>,
    // ============================================
}

impl StreamingChunk {
    pub fn new(chunk_type: StreamingChunkType) -> Self {
        Self {
            chunk_type,
            ..Default::default()
        }
    }

    pub fn content(content: impl Into<String>) -> Self {
        Self {
            chunk_type: StreamingChunkType::Content,
            content: Some(content.into()),
            ..Default::default()
        }
    }

    pub fn thinking(content: impl Into<String>) -> Self {
        Self {
            chunk_type: StreamingChunkType::Thinking,
            content: Some(content.into()),
            ..Default::default()
        }
    }

    pub fn text_delta(content: impl Into<String>) -> Self {
        Self {
            chunk_type: StreamingChunkType::TextDelta,
            content: Some(content.into()),
            ..Default::default()
        }
    }

    pub fn reasoning_delta(content: impl Into<String>) -> Self {
        Self {
            chunk_type: StreamingChunkType::ReasoningDelta,
            content: Some(content.into()),
            ..Default::default()
        }
    }

    pub fn assistant_note(content: impl Into<String>) -> Self {
        Self {
            chunk_type: StreamingChunkType::AssistantNote,
            content: Some(content.into()),
            ..Default::default()
        }
    }

    pub fn trace_event(event: impl Into<String>, payload: serde_json::Value) -> Self {
        Self {
            chunk_type: StreamingChunkType::Trace,
            trace_event: Some(TraceEvent {
                event: event.into(),
                payload,
            }),
            ..Default::default()
        }
    }

    pub fn tool_calls(tool_calls: Vec<StarToolCall>) -> Self {
        Self {
            chunk_type: StreamingChunkType::ToolCalls,
            tool_calls: Some(tool_calls),
            ..Default::default()
        }
    }

    pub fn tool_result(tool_call: StarToolCall, tool_result: ToolResult) -> Self {
        Self {
            chunk_type: StreamingChunkType::ToolResult,
            tool_call: Some(tool_call),
            tool_result: Some(tool_result),
            ..Default::default()
        }
    }

    pub fn tool_progress(progress: ToolProgress) -> Self {
        Self {
            chunk_type: StreamingChunkType::ToolProgress,
            progress: Some(progress),
            ..Default::default()
        }
    }

    pub fn with_tool_progress(mut self, progress: ToolProgress) -> Self {
        self.progress = Some(progress);
        self
    }

    pub fn with_content(mut self, content: impl Into<String>) -> Self {
        self.content = Some(content.into());
        self
    }

    pub fn with_reasoning(mut self, reasoning: impl Into<String>) -> Self {
        self.reasoning_content = Some(reasoning.into());
        self
    }

    pub fn done() -> Self {
        Self::new(StreamingChunkType::Done)
    }

    /// 调用失败。`content` 放最终要给用户看的那段文字
    /// （通常是 `llm::error_kind::diagnose` 的输出）。
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            chunk_type: StreamingChunkType::Error,
            content: Some(message.into()),
            ..Default::default()
        }
    }

    /// Agent 任务更新
    pub fn agent_task_update(payload: AgentTaskUpdatePayload) -> Self {
        let originating_tool_call_id = payload.originating_tool_call_id.clone().or_else(|| {
            payload
                .run_id
                .as_ref()
                .and_then(|run| run.originating_tool_call_id.clone())
        });
        // runtime/stream_chunks.rs 不归本任务修改，run_id 借既有 task_description
        // 字段透传到 UI；marker 使用不可见 Unicode 包裹，UI 侧会解码并剥离。
        let identity_marker = payload.run_id.as_ref().map(|_| {
            let value = serde_json::json!({
                "originating_tool_call_id": payload.originating_tool_call_id.clone(),
                "run_id": payload.run_id.clone(),
            });
            format!(
                "\u{2063}starcode-run-identity:{}\u{2064}",
                serde_json::to_string(&value)
                    .unwrap_or_default()
                    .as_bytes()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            )
        });
        Self {
            chunk_type: StreamingChunkType::AgentTaskUpdate,
            agent_task_id: Some(payload.task_id),
            agent_type: Some(payload.agent_type),
            agent_description: Some(payload.description),
            agent_status: Some(payload.status),
            agent_tool_use_count: Some(payload.tool_use_count),
            agent_tokens: Some(payload.tokens),
            agent_duration_ms: payload.duration_ms,
            agent_handoff_summary: payload.handoff_summary,
            agent_is_async: Some(payload.is_async),
            agent_is_resolved: Some(payload.is_resolved),
            agent_is_error: Some(payload.is_error),
            agent_last_tool_info: payload.last_tool_info,
            agent_name: payload.name,
            agent_task_description: match (payload.task_description, identity_marker.clone()) {
                (Some(desc), Some(marker)) => Some(format!("{desc}{marker}")),
                (Some(desc), None) => Some(desc),
                (None, Some(marker)) => Some(marker),
                (None, None) => None,
            },
            agent_sub_entries_is_snapshot: payload.sub_entries_is_snapshot.then_some(true),
            agent_new_sub_entries: if payload.new_sub_entries.is_empty() {
                None
            } else {
                Some(payload.new_sub_entries)
            },
            // 身份编码在既有字段中：runtime/stream_chunks.rs 不归本任务修改，
            // 因此保留旧 `tool_call` 传递链路的同时，让 UI 能恢复 run_id。
            tool_call: originating_tool_call_id.map(|id| StarToolCall {
                id,
                call_type: "function".to_string(),
                function: StarToolCallFunction {
                    name: "AgentTaskNotification".to_string(),
                    arguments: identity_marker.unwrap_or_default(),
                },
            }),
            ..Default::default()
        }
    }
}

/// `AgentTaskUpdate` chunk 的载荷。
///
/// 原先是 11 个位置参数，极易错位；改为具名结构体 + `Default`，
/// 调用方只需填写关心的字段。
#[derive(Debug, Clone, Default)]
pub struct AgentTaskUpdatePayload {
    pub task_id: String,
    /// 用户可见的 Agent 类型标签（对标 `userFacingName`）
    pub agent_type: String,
    pub description: String,
    pub status: AgentTaskStatus,
    pub tool_use_count: u32,
    pub tokens: u32,
    pub is_async: bool,
    pub is_resolved: bool,
    pub is_error: bool,
    /// 最近工具摘要（对标 `extractLastToolInfo`）
    pub last_tool_info: Option<String>,
    /// teammate 自定义名称（`@name`）
    pub name: Option<String>,
    /// 后台运行时替代 "Done" 的描述
    pub task_description: Option<String>,
    /// 后端报告的终态耗时；缺省时使用 UI 观察到的运行区间。
    pub duration_ms: Option<u64>,
    /// 默认是本次新增的子条目；完整快照由 sub_entries_is_snapshot 显式标记。
    pub new_sub_entries: Vec<ChatEntry>,
    /// 同一任务的完整累计 transcript，替换旧正文而不是再次追加。
    pub sub_entries_is_snapshot: bool,
    /// 派生任务的真实工具调用 id；通知必须继承它才能回绑原工具记录。
    pub originating_tool_call_id: Option<String>,
    /// 统一运行身份；用于通知透传与回绑。
    pub run_id: Option<crate::core::run_identity::RunId>,
    /// 子代理终态/暂停交接包摘要（完整 Markdown/纯文本报告，不是进度条目）。
    pub handoff_summary: Option<String>,
}

impl AgentTaskUpdatePayload {
    pub fn new(task_id: impl Into<String>, agent_type: impl Into<String>) -> Self {
        Self {
            task_id: task_id.into(),
            agent_type: agent_type.into(),
            ..Default::default()
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn with_status(mut self, status: AgentTaskStatus) -> Self {
        self.is_resolved = matches!(
            status,
            AgentTaskStatus::Completed
                | AgentTaskStatus::Failed
                | AgentTaskStatus::Rejected
                | AgentTaskStatus::Killed
                | AgentTaskStatus::Paused
                | AgentTaskStatus::Background
        );
        self.is_error = matches!(status, AgentTaskStatus::Failed | AgentTaskStatus::Rejected);
        self.status = status;
        self
    }

    pub fn with_stats(mut self, tool_use_count: u32, tokens: u32) -> Self {
        self.tool_use_count = tool_use_count;
        self.tokens = tokens;
        self
    }

    pub fn with_duration_ms(mut self, duration_ms: u64) -> Self {
        self.duration_ms = Some(duration_ms);
        self
    }

    pub fn with_async(mut self, is_async: bool) -> Self {
        self.is_async = is_async;
        self
    }

    pub fn with_last_tool_info(mut self, info: Option<String>) -> Self {
        self.last_tool_info = info.filter(|s| !s.trim().is_empty());
        self
    }

    pub fn with_name(mut self, name: Option<String>) -> Self {
        self.name = name.filter(|s| !s.trim().is_empty());
        self
    }

    pub fn with_task_description(mut self, desc: Option<String>) -> Self {
        self.task_description = desc.filter(|s| !s.trim().is_empty());
        self
    }

    /// 追加独立事件；同文的不同事件也必须保留。
    pub fn with_sub_entries(mut self, entries: Vec<ChatEntry>) -> Self {
        self.new_sub_entries = entries;
        self.sub_entries_is_snapshot = false;
        self
    }

    /// 提供同一任务的完整累计快照；空快照也表示清空，而不是无更新。
    pub fn with_handoff_summary(mut self, summary: impl Into<String>) -> Self {
        self.handoff_summary = Some(summary.into());
        self
    }

    pub fn with_sub_entries_snapshot(mut self, entries: Vec<ChatEntry>) -> Self {
        self.new_sub_entries = entries;
        self.sub_entries_is_snapshot = true;
        self
    }

    /// 覆盖 `with_status` 推导出的 resolved/error（用于 Running 但已出错等边界）
    pub fn with_resolved(mut self, is_resolved: bool) -> Self {
        self.is_resolved = is_resolved;
        self
    }

    pub fn with_error(mut self, is_error: bool) -> Self {
        self.is_error = is_error;
        self
    }

    /// 绑定派生任务的发起工具调用 id；先写显式 id，避免依赖 run 内嵌字段。
    pub fn with_originating_tool_call_id(
        mut self,
        originating_tool_call_id: Option<String>,
    ) -> Self {
        self.originating_tool_call_id = originating_tool_call_id.filter(|id| !id.trim().is_empty());
        self
    }

    /// 绑定统一运行身份。
    pub fn with_run_id(mut self, run_id: Option<crate::core::run_identity::RunId>) -> Self {
        self.run_id = run_id;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEvent {
    pub event: String,
    #[serde(skip_serializing_if = "serde_json::Value::is_null")]
    pub payload: serde_json::Value,
}

// ============ 工具执行进度信息 ============
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolProgress {
    pub tool_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    pub status: ToolProgressStatus,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<u32>, // 当前进度
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u32>, // 总进度
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ToolProgressStatus {
    Starting,  // 开始执行
    Running,   // 正在执行
    Completed, // 已完成
    Failed,    // 失败
}
// ============ 进度信息结构完成 ============

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StreamingChunkType {
    #[default]
    Content,
    Thinking,
    TextDelta,      // 流式文本块
    ReasoningDelta, // 流式推理块
    AssistantNote,
    Trace,
    ToolCalls,
    ToolResult,
    Done,
    /// 调用失败。必须和 `Content` 分开：以前 `AgentEvent::Error` 被塞成
    /// `Content("[Error] …")`，于是它只是助手回答里的一行字 —— 不触发错误分类、
    /// 不开重试浮层、不清理 processing 状态。走这一路才能变成
    /// `StreamMessage::Error`。
    Error,
    TokenCount,
    // ============ 智能化改进 10: 工具执行进度反馈 ============
    ToolProgress, // 工具执行进度提示
    // ============ 进度反馈类型完成 ============
    // ============ UX 改进: 工具确认 ============
    ToolConfirmation, // 工具执行确认请求
    // ============================================
    // ============ Agent 任务 UI ============
    AgentTaskUpdate, // Agent 任务生命周期更新
    /// 隐式 team 成员快照（ListAgents 列 live teammates）。
    /// `content` 字段携带 `AgentTeamMember` JSON 数组；None 组合仍是合法载荷。
    AgentTeamSnapshot,
    // ============================================
}

// ============ UX 改进: ApprovalMode（审批模式）============
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum ApprovalMode {
    #[default]
    Default, // 默认模式：写操作与命令需要确认，只读工具免确认 (Build)
    AcceptEdits,       // 接受编辑：文件改动与只读命令免确认，其余仍问
    Plan,              // Plan 模式：只读研究/规划，禁止非只读工具
    BypassPermissions, // 全放行（bypassPermissions，旧名 YOLO）
    DontAsk,           // 不问直接拒（dontAsk，CI/headless 用）
    Auto,              // auto 模式：AI 分类器驱动，默认档位
}

impl ApprovalMode {
    /// 档位的**规范 slug** —— 与 `approval_mode_from_str` 的别名口径互通。
    ///
    /// 真源在 policy 侧（[`crate::core::policy::types::ApprovalMode::as_str`]），
    /// 那边带 serde、是 settings 里序列化的那个；session 侧只是转一道。
    /// 两个枚举各写一份字面量时，加档位就会漏掉一处。
    pub fn as_str(&self) -> &'static str {
        crate::core::policy::types::ApprovalMode::from(self.clone()).as_str()
    }

    /// 档位的**显示标签**（面向用户）。
    pub fn label(&self) -> &'static str {
        crate::core::policy::types::ApprovalMode::from(self.clone()).label()
    }

    /// 中文标签（中文界面用）。
    ///
    /// 英文档位名保留在括号里 —— 用户在英文文档、命令行 `--permission-mode`
    /// 里看到的就是那些名字，中文标签不该把它们藏起来。
    pub fn label_zh(&self) -> &'static str {
        crate::core::policy::types::ApprovalMode::from(self.clone()).label_zh()
    }
}

/// session 侧的审批档位 → policy 侧的同名档位。
///
/// 两个枚举是分开的（session 要给 UI 显示，policy 要给规则引擎），
/// 转换只在这里做一次 —— 三个兜底构造点各写一遍 `match` 早晚会漂。
impl From<ApprovalMode> for crate::core::policy::types::ApprovalMode {
    fn from(mode: ApprovalMode) -> Self {
        match mode {
            ApprovalMode::Default => crate::core::policy::types::ApprovalMode::Default,
            ApprovalMode::AcceptEdits => crate::core::policy::types::ApprovalMode::AcceptEdits,
            ApprovalMode::Plan => crate::core::policy::types::ApprovalMode::Plan,
            ApprovalMode::BypassPermissions => {
                crate::core::policy::types::ApprovalMode::BypassPermissions
            }
            ApprovalMode::DontAsk => crate::core::policy::types::ApprovalMode::DontAsk,
            ApprovalMode::Auto => crate::core::policy::types::ApprovalMode::Auto,
        }
    }
}

/// policy 侧的审批档位 → session 侧的同名档位。
impl From<crate::core::policy::types::ApprovalMode> for ApprovalMode {
    fn from(mode: crate::core::policy::types::ApprovalMode) -> Self {
        match mode {
            crate::core::policy::types::ApprovalMode::Default => ApprovalMode::Default,
            crate::core::policy::types::ApprovalMode::AcceptEdits => ApprovalMode::AcceptEdits,
            crate::core::policy::types::ApprovalMode::Plan => ApprovalMode::Plan,
            crate::core::policy::types::ApprovalMode::BypassPermissions => {
                ApprovalMode::BypassPermissions
            }
            crate::core::policy::types::ApprovalMode::DontAsk => ApprovalMode::DontAsk,
            crate::core::policy::types::ApprovalMode::Auto => ApprovalMode::Auto,
        }
    }
}

// ============ UX 改进: ThinkingEffort（思考努力级别）============
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum ThinkingEffort {
    #[default]
    Off, // 禁用思考
    Auto,   // 自动：按每次请求的本地任务特征选择档位
    Low,    // 低努力：快速简单思考
    Medium, // 中等努力：平衡思考
    High,   // 高努力：深度思考
    Xhigh,  // 超高努力：旗舰模型扩展档（对标 OpenAI/Anthropic 的 xhigh）
    Max,    // 最大努力：provider 声明支持才发原词，否则 clamp 降档
}

impl ThinkingEffort {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Auto => "Auto",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::Xhigh => "Xhigh",
            Self::Max => "Max",
        }
    }

    /// 从字符串解析档位（skill frontmatter 的 `effort` 字段用）。
    ///
    /// 取值：`low` / `medium` / `high` / `xhigh` / `max`。
    /// 认 `inherit`（保持当前）—— 返回 `None`。
    pub fn parse_skill_effort(raw: &str) -> Option<Self> {
        match raw.trim().to_lowercase().as_str() {
            "off" | "none" => Some(Self::Off),
            "auto" => Some(Self::Auto),
            "low" => Some(Self::Low),
            "medium" | "default" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    pub fn next(&self) -> Self {
        match self {
            Self::Off => Self::Auto,
            Self::Auto => Self::Low,
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::Xhigh,
            Self::Xhigh => Self::Max,
            Self::Max => Self::Off,
        }
    }

    /// 状态栏/抬头用的档位符号（`constants/figures.ts`：
    /// `EFFORT_LOW='○' EFFORT_MEDIUM='◐' EFFORT_HIGH='●'`）。
    ///
    /// 没有 Off 这一档，所以空心圈在那边是 low；这里 Off 用虚线圈
    /// `◌`，把"关掉"和"低"区分开。Xhigh 是本市面通用刻度之上的旗舰扩展档，
    /// 用实心菱形 `◆` 表示比 `●` 更进一步；Max 是 provider 白名单档（标环
    /// `◇` —— 比 `◆` 更"空"一点，提示它通常会被 clamp 降档）。
    pub fn symbol(&self) -> &'static str {
        match self {
            Self::Off => "◌",
            Self::Auto => "◎",
            Self::Low => "○",
            Self::Medium => "◐",
            Self::High => "●",
            Self::Xhigh => "◆",
            Self::Max => "◇",
        }
    }

    /// 档位的显示标签，例如 `◐ medium`。
    ///
    /// 状态栏、欢迎抬头、`/effort` 回执共用这一份措辞，符号和词才不会各处各样。
    pub fn label(&self) -> String {
        format!("{} {}", self.symbol(), self.as_str())
    }

    /// 一行式档位提示，例如 `◐ medium · /effort`（
    /// `getEffortNotificationText`）。
    ///
    /// Alt+T、`/effort`、命令面板三条路径都用它，措辞才不会各说一套。
    pub fn notification_text(&self) -> String {
        format!("{} · /effort", self.label())
    }
}

// ============ UX 改进: 工具确认相关类型 ============
/// 确认卡的展示来源；不参与权限判定，也不改变授权范围。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConfirmationPresentation {
    /// 自动审批转为人工确认，原始诊断仍保存在 `reason` 中供展开查看。
    #[serde(default)]
    pub auto_fallback: bool,
    /// 工具自身的安全提示，独立于命令展示，不能被自动审批诊断覆盖。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_warning: Option<String>,
    /// 这次批准**不能保存**：运行时不会保存会话级或持久级授权。
    /// 只用于直接读写敏感文件本身（`.env` / `*.pem` / SSH 私钥 /
    /// `.git-credentials`）这类每次必问的确认。界面据此只提供
    /// 「允许一次 / 拒绝」两项并说明原因；旧会话没有该字段时按 `false` 处理。
    #[serde(default)]
    pub one_shot_only: bool,
    /// 一次性确认的说明文案（缺省时使用通用 `ui.confirm.one_shot.notice`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_shot_reason: Option<String>,
    /// 「本会话允许」不可用时的原因。界面仍渲染四项，但该选项禁用并显示原因，
    /// 键盘选择也会跳过它——避免出现「选了没效果」。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_unavailable: Option<String>,
    /// 「总是允许」不可用时的原因（同上，禁用并显示原因）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always_unavailable: Option<String>,
    /// 「总是允许」将要保存的窄规则摘要（敏感动态命中时展示，让用户看清
    /// 保存的到底是什么）。`None` 表示沿用工具级授权，不展示规则。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub always_rule: Option<String>,
}

impl ConfirmationPresentation {
    /// 普通确认是否同时提供「本会话允许 / 总是允许」。
    pub fn grants_available(&self) -> bool {
        self.session_unavailable.is_none() && self.always_unavailable.is_none()
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmationOutcomeState {
    /// 尚未裁决；`outcome` 为 `None` 时的唯一合法状态。
    #[default]
    Pending,
    Queued,
    AllowedOnce,
    AllowedSession,
    AllowedAlways,
    Persisting,
    Persisted,
    PersistFailed,
    Rejected,
    Cancelled,
    Superseded,
    Answered,
    /// 其他写入方提供的自定义文案；只保留文本，不猜测语义。
    Other,
}

impl ConfirmationOutcomeState {
    /// 用户确实点了「允许」才算放行。保存失败/排队/取消都不能穿放行标记。
    pub fn is_allowed_approval(self) -> bool {
        matches!(
            self,
            Self::AllowedOnce | Self::AllowedSession | Self::AllowedAlways | Self::Persisted
        )
    }

    /// 这些结果只复述用户刚选过的权限范围，不占历史行。
    pub fn is_silent_receipt(self) -> bool {
        matches!(
            self,
            Self::AllowedOnce | Self::AllowedSession | Self::AllowedAlways | Self::Persisted
        )
    }

    /// 用户已经做过授权裁决，包括保存失败/提交中这类附带信息。
    /// 用于判断回执是否需要复述待审批标题；不能用于显示成功态。
    pub fn is_approval_receipt(self) -> bool {
        matches!(
            self,
            Self::AllowedOnce
                | Self::AllowedSession
                | Self::AllowedAlways
                | Self::Persisted
                | Self::Persisting
                | Self::PersistFailed
        )
    }
}

/// 权限确认弹窗里的一个选项。数字键 1-4 与渲染顺序一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionOption {
    /// 1：只放行本次调用。
    Once,
    /// 2：本会话允许。一次性确认里 2 号是「拒绝」。
    Session,
    /// 3：总是允许（保存授权）。
    Always,
    /// 4：拒绝。一次性确认里拒绝在 2 号位。
    Deny,
}

impl PermissionOption {
    /// 渲染与数字键使用的编号（1-based）。
    pub fn number(self) -> usize {
        match self {
            Self::Once => 1,
            Self::Session => 2,
            Self::Always => 3,
            Self::Deny => 4,
        }
    }
}

impl ToolConfirmation {
    /// 裁决状态是唯一真相源。展示文案只负责显示，不参与语义判断。
    pub fn resolved_outcome_state(&self) -> ConfirmationOutcomeState {
        self.outcome_state
    }

    /// 本次确认实际显示的选项列表。
    ///
    /// - 一次性确认（`one_shot_only`，直接读写敏感文件）：只有
    ///   「1. 允许一次 / 2. 拒绝」两项；
    /// - 其余确认固定四项（允许一次 / 本会话允许 / 总是允许 / 拒绝），
    ///   某个授权不可用时该选项禁用并给出原因，而不是悄悄消失。
    pub fn permission_options(&self) -> Vec<PermissionOption> {
        if self.presentation.one_shot_only {
            vec![PermissionOption::Once, PermissionOption::Deny]
        } else {
            vec![
                PermissionOption::Once,
                PermissionOption::Session,
                PermissionOption::Always,
                PermissionOption::Deny,
            ]
        }
    }

    /// 选项当前是否可选。禁用项不能被数字键/方向键选中，也不能提交。
    pub fn permission_option_enabled(&self, option: PermissionOption) -> bool {
        if self.presentation.one_shot_only {
            return matches!(option, PermissionOption::Once | PermissionOption::Deny);
        }
        match option {
            PermissionOption::Session => self.presentation.session_unavailable.is_none(),
            PermissionOption::Always => self.presentation.always_unavailable.is_none(),
            PermissionOption::Once | PermissionOption::Deny => true,
        }
    }

    /// 选项被禁用的原因（界面原样显示，说明为什么不能选）。
    pub fn permission_option_disabled_reason(&self, option: PermissionOption) -> Option<&str> {
        if self.presentation.one_shot_only {
            return None;
        }
        match option {
            PermissionOption::Session => self.presentation.session_unavailable.as_deref(),
            PermissionOption::Always => self.presentation.always_unavailable.as_deref(),
            PermissionOption::Once | PermissionOption::Deny => None,
        }
    }

    /// 按数字键/下标取对应的选项。一次性确认只有两项：1 是允许一次、2 是拒绝。
    pub fn permission_option_by_number(&self, number: usize) -> Option<PermissionOption> {
        if self.presentation.one_shot_only {
            return match number {
                1 => Some(PermissionOption::Once),
                2 => Some(PermissionOption::Deny),
                _ => None,
            };
        }
        self.permission_options()
            .into_iter()
            .find(|option| option.number() == number)
    }

    /// 选项在界面上的显示编号（1-based）。一次性确认的拒绝显示为 2 号，
    /// 与 `permission_option_by_number(2)` 对应；其余确认按固定顺序 1-4。
    pub fn permission_option_display_number(&self, option: PermissionOption) -> usize {
        if self.presentation.one_shot_only && option == PermissionOption::Deny {
            return 2;
        }
        option.number()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolConfirmation {
    pub tool_name: String,
    pub operation_type: ConfirmationType,
    pub details: ConfirmationDetails,
    pub is_dangerous: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// 裁决的结构化语义。展示文案仍留在 `outcome`，渲染与后续状态判断
    /// 只读这里，不再对本地化字符串做大小写/子串猜测。
    #[serde(default)]
    pub outcome_state: ConfirmationOutcomeState,
    /// **为什么这次被问** —— 卡片上的一行说明，回应「有时候要同意有时候不用」
    /// 的困惑：用户看得出这次拦截来自哪一层，才不会把几种弹框混成一个谜。
    ///
    /// 由 `pass_gate` 按 `card_source` 填人话，`confirmation_bridge` 透传；
    /// 工具警告可与 Auto 回退原因并存；`None` 表示没有额外的权限层说明。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 老会话没有展示元数据时保留原始原因，不靠本地化文案推断来源。
    #[serde(default)]
    pub presentation: ConfirmationPresentation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ConfirmationType {
    EditFile,        // 编辑文件
    CreateFile,      // 创建文件
    ShellCommand,    // Shell 命令
    DeleteFile,      // 删除文件（极度危险）
    NetworkRequest,  // 网络请求
    Generic,         // 通用请求
    AskUserQuestion, // 向用户提问
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ConfirmationDetails {
    EditFile {
        file_path: String,
        diff: String, // unified diff 格式
        old_lines: usize,
        new_lines: usize,
    },
    CreateFile {
        file_path: String,
        content_preview: String, // 前 20 行预览
    },
    ShellCommand {
        command: String,
        working_dir: String,
        estimated_risk: RiskLevel,
        #[serde(skip_serializing_if = "Option::is_none")]
        diff_preview: Option<String>,
    },
    DeleteFile {
        file_path: String,
    },
    NetworkRequest {
        url: String,
        method: String,
    },
    Generic {
        title: String,
        prompt: String,
    },
    AskUserQuestion {
        /// 一次调用携带的多个问题（`questions` 数组，一次至多 4 个）。
        /// 旧的单问调用在构造时包成单元素数组。
        questions: Vec<AskUserQuestionItem>,
    },
}

/// 向用户提问选项里的一次调用中的一个疑问项。
///
/// 一次 AskUserQuestion 调用可以带多个问题，逐个引导用户
/// 回答；每个问题可以有自己的多选/单选语义和选项集。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskUserQuestionItem {
    pub question: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub options: Vec<AskUserQuestionOption>,
    #[serde(
        default,
        rename = "multiSelect",
        alias = "multi_select",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub multi_select: bool,
    /// 安装意愿的展示元数据；不授予命令执行权限。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation: Option<QuestionInstallation>,
}

/// 安装前必须向用户说明的软件、原因、命令与影响范围。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionInstallation {
    pub packages: Vec<String>,
    pub reason: String,
    pub command: String,
    pub scope: String,
    #[serde(
        default,
        rename = "installOption",
        alias = "install_option",
        skip_serializing_if = "String::is_empty"
    )]
    pub install_option: String,
    #[serde(
        default,
        rename = "skipOption",
        alias = "skip_option",
        skip_serializing_if = "String::is_empty"
    )]
    pub skip_option: String,
}

/// 向用户提问的选项
///
/// `description` 容错默认空串：一些 LLM 只给 label 不给描述，反序列化直接失败
/// 会让整个问题丢掉，比少一段描述更糟。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AskUserQuestionOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum RiskLevel {
    Safe,     // 安全（如 ls, pwd）
    Low,      // 低风险（如 cat, grep）
    Medium,   // 中风险（如 git, npm）
    High,     // 高风险（如 rm, mv）
    Critical, // 极度危险（如 rm -rf, format）
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UserChoice {
    Proceed,     // 继续执行
    Skip,        // 跳过
    AlwaysAllow, // 总是允许（此类操作）
    Cancel,      // 取消
}

/// 多问题回答载荷里单个问题的答案。
///
/// `answers` 记录（问题文本 → 选项 label，
/// 多选用逗号拼接），这里保留数组形式以保留多选语义。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AskUserAnswer {
    pub question: String,
    pub selected: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_input: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ToolConfirmationOutcome {
    ProceedOnce,
    ProceedAlways,
    ProceedAlwaysAndSave,
    Cancel,
    AllowSession,
    /// User answered a question — carries the selected option labels and optional text input.
    UserAnswer {
        answers: Vec<String>,
        text_input: Option<String>,
    },
    /// User answered a multi-question AskUserQuestion call —
    /// one entry per question, carrying each question's own selections.
    /// 结构化 answers（问题 → 答案）。
    UserAnswers {
        answers: Vec<AskUserAnswer>,
    },
}
// ============ 确认类型定义完成 ============

/// 只读"查询类"工具：命中后可免确认直接执行（只读工具集）。
///
/// 名单里也收 **会话内状态管理** 工具（`TodoWrite` / `TaskUpdate` 这族）：
/// 它们改的是进程内任务清单，不碰文件系统、不走网络 —— 每次都被弹确认
/// 会让「记个待办」这种最小操作也要用户点头（日志现场：TodoWrite/TaskUpdate
/// 合计被问了近 20 次，一半还是分类器超时后才问出来的）。
///
/// 名字先归一到**注册名**再比对 —— 策略引擎拿到的是模型原样发出的名字
/// （`read` / `bash` 这类全小写写法都出现过），不归一的话只读工具会因为
/// 大小写不同而被当成"要确认的工具"。
///
/// 只认注册名 —— 旧的下划线写法不是别名，是拼错的名字。
pub fn is_safe_query_tool(tool_name: &str) -> bool {
    matches!(
        crate::core::tools::constants::resolve_registered_tool_name(tool_name),
        "Read"
            | "ReadManyFiles"
            | "LS"
            | "Glob"
            | "Grep"
            | "CodebaseSearch"
            | "ToolSearch"
            | "GhPrComments"
            | "TodoWrite"
            | "TaskGet"
            | "TaskList"
            | "TaskUpdate"
            | "TaskOutput"
            | "TaskStop"
            | "McpListServers"
            | "McpListTools"
            | "McpSearchTools"
            | "McpToolInfo"
            | "McpRefresh"
            // 资源与提示词四件：列/读远端服务器暴露的静态内容，纯读
            // （McpListResources / McpReadResource 的实现层已是 `is_read_only
            // == true`，这里同步口径，让 Plan 档与 Auto 本地白名单同样认得）。
            | "McpListResources"
            | "McpReadResource"
            | "McpListPrompts"
            | "McpGetPrompt"
    )
}

/// 文件改动类工具 —— `acceptEdits` 模式下免确认（读 + 文件编辑）。
pub fn is_file_edit_tool(tool_name: &str) -> bool {
    crate::core::tools::constants::is_edit_tool_name(tool_name)
}

/// Bash 的本地只读判定。审批模式、显式规则和敏感路径检查由调用方处理。
pub fn is_readonly_fs_command(tool_name: &str, args: &serde_json::Value) -> bool {
    tool_name == "Bash"
        && args
            .get("command")
            .and_then(serde_json::Value::as_str)
            .is_some_and(is_readonly_shell_command)
}

/// 审批与风险提示共用命令边界。重定向、动态展开和无法静态分段的语法交回常规审批。
pub(crate) fn is_readonly_shell_command(command: &str) -> bool {
    let command = command.trim();
    if command.is_empty() || command.contains(['>', '<', '$', '`', '\r', '\0']) {
        return false;
    }
    let chain = crate::core::policy::settings_rules::split_shell_segments(command);
    chain.literal
        && chain
            .segments
            .iter()
            .all(|segment| is_readonly_segment(segment))
}

fn is_readonly_segment(segment: &str) -> bool {
    const READONLY_FS_COMMANDS: &[&str] = &[
        "pwd", "ls", "ll", "cat", "head", "tail", "wc", "file", "stat", "find", "fd", "grep", "rg",
        "ag", "tree", "diff", "cmp", "which", "type", "du", "df", "basename", "dirname",
        "realpath", "readlink", "sort", "uniq", "cut", "column",
    ];

    let mut words = segment.split_ascii_whitespace();
    let executable = words.next().unwrap_or_default();
    // 只认内建 echo 的静态输出，例如 git 查询之间的 echo "---"。
    if executable == "echo" {
        return !segment.contains(['\\', '*', '?', '[', ']', '@']);
    }
    // A path-qualified program such as `./ls` can be an arbitrary script.
    // Only bare executable names inherit this local read-only allowlist.
    if executable.contains(['/', '\\']) {
        return false;
    }
    let program = executable.strip_suffix(".exe").unwrap_or(executable);
    if program == "git" {
        return is_readonly_git_command(words);
    }
    if !READONLY_FS_COMMANDS.contains(&program) {
        return false;
    }
    let args: Vec<String> = words
        .map(|arg| arg.replace(['\'', '"', '\\'], "").to_ascii_lowercase())
        .collect();
    is_safe_readonly_args(program, &args)
}

/// Read-only command names still have options that can modify files or spawn
/// another program. Keep those commands on the normal approval path.
fn is_safe_readonly_args(program: &str, args: &[String]) -> bool {
    match program {
        "find" => !args.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "-delete"
                    | "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-fls"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
            )
        }),
        "fd" => !args.iter().any(|arg| {
            arg == "-x"
                || arg.starts_with("-x")
                || arg == "-X"
                || arg == "--exec"
                || arg.starts_with("--exec=")
                || arg == "--exec-batch"
                || arg.starts_with("--exec-batch=")
        }),
        "sort" => !args.iter().any(|arg| {
            arg == "-o"
                || arg.starts_with("-o")
                || arg == "--output"
                || arg.starts_with("--output=")
                || arg == "--compress-program"
                || arg.starts_with("--compress-program=")
                || arg == "--temporary-directory"
                || arg.starts_with("--temporary-directory=")
        }),
        "tree" => !args.iter().any(|arg| {
            arg == "-o"
                || arg.starts_with("-o")
                || arg == "--output"
                || arg.starts_with("--output=")
        }),
        "rg" => !args.iter().any(|arg| {
            arg == "--pre"
                || arg.starts_with("--pre=")
                || arg == "--pre-glob"
                || arg.starts_with("--pre-glob=")
        }),
        "tail" => !args.iter().any(|arg| {
            arg == "-f"
                || arg == "-F"
                || arg.starts_with("--follow")
                || (arg.starts_with('-')
                    && !arg.starts_with("--")
                    && arg[1..].chars().any(|flag| flag == 'f' || flag == 'F'))
        }),
        "uniq" => args.iter().filter(|arg| !arg.starts_with('-')).count() <= 1,
        _ => true,
    }
}

/// `git` 的**只读**子命令。
///
/// `git status` / `git log` / `git diff` 是纯读；`git push` / `git reset --hard`
/// / `git clean -fd` 会写、会删 —— 所以 `git` 不能整条放行，只能按子命令挑。
///
/// 只放行"看"的子命令：`commit`/`push`/`reset`/`clean`/`checkout`/`merge`/
/// `rebase`/`stash`/`tag`/`branch` 一律不放行（`git branch -d` 会删分支）。
const READONLY_GIT_SUBCOMMANDS: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "blame",
    "describe",
    "shortlog",
    "ls-files",
    "rev-parse",
    "cat-file",
    "grep",
    "whatchanged",
    "annotate",
];

/// log / diff / show 可以指定输出文件，grep 还能启动自定义分页器。
fn is_readonly_git_command(mut words: std::str::SplitAsciiWhitespace<'_>) -> bool {
    let Some(subcommand) = words.next() else {
        return false;
    };
    READONLY_GIT_SUBCOMMANDS.contains(&subcommand)
        && words.all(|arg| {
            let arg = arg.replace(['\'', '"', '\\'], "");
            !arg.starts_with("--out")
                && !arg.starts_with("--ext-diff")
                && !arg.starts_with("--textconv")
                && !(subcommand == "grep"
                    && (arg.starts_with("--open-files-in-pager") || arg.starts_with("-O")))
        })
}

/// Model information with provider details
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// 模型的上下文窗口大小（tokens），从 API /models 端点提取（如果提供商返回）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// 模型单次响应的最大输出 token 数（`max_output_tokens` / `maxOutputTokens`）。
    /// 0 表示 provider 未声明 —— 不许猜。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub max_output_tokens: u32,
    /// 模型是否支持 reasoning（provider 显式声明，来自 `reasoning` /
    /// `supportsReasoning` 字段）。缺省时由模型名启发式兜底，声明值优先。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<bool>,
    /// provider 声明支持的 reasoning 档位（`supported_reasoning_levels` /
    /// `reasoning.supportedEfforts`）。空 = provider 没说，档位判定回落启发式。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_efforts: Vec<String>,
    /// 模型是否支持 thinking/reasoning —— UI 展示用，声明值派生
    /// （`supports_reasoning`），缺省走模型名启发式。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_thinking: Option<bool>,
}

fn is_zero(v: &u32) -> bool {
    *v == 0
}

impl ModelInfo {
    pub fn new(id: impl Into<String>, provider: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            provider: provider.into(),
            display_name: None,
            context_window: None,
            max_output_tokens: 0,
            supports_reasoning: None,
            supported_efforts: Vec::new(),
            supports_thinking: None,
        }
    }

    pub fn with_display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = Some(name.into());
        self
    }

    pub fn with_context_window(mut self, ctx: u32) -> Self {
        self.context_window = Some(ctx);
        self
    }

    pub fn with_max_output_tokens(mut self, tokens: u32) -> Self {
        self.max_output_tokens = tokens;
        self
    }

    pub fn with_supports_thinking(mut self, supports: bool) -> Self {
        self.supports_thinking = Some(supports);
        self
    }

    pub fn with_supports_reasoning(mut self, supports: bool) -> Self {
        self.supports_reasoning = Some(supports);
        self
    }

    pub fn with_supported_efforts(mut self, efforts: Vec<String>) -> Self {
        self.supported_efforts = efforts;
        self
    }

    /// Get formatted display string with provider info
    pub fn display(&self) -> String {
        match &self.display_name {
            Some(name) => format!("{} ({})", name, self.provider),
            None => format!("{} ({})", self.id, self.provider),
        }
    }

    /// Get short display string (just model name)
    pub fn short_display(&self) -> String {
        self.display_name.clone().unwrap_or_else(|| self.id.clone())
    }
}

#[cfg(test)]
mod confirmation_outcome_state_tests {
    use super::*;

    fn conf(outcome: Option<&str>) -> ToolConfirmation {
        ToolConfirmation {
            tool_name: "Bash".into(),
            operation_type: ConfirmationType::Generic,
            details: ConfirmationDetails::Generic {
                title: "Permission required: Bash".into(),
                prompt: "ls".into(),
            },
            is_dangerous: false,
            outcome: outcome.map(str::to_string),
            outcome_state: Default::default(),
            reason: None,
            presentation: Default::default(),
        }
    }

    #[test]
    fn explicit_state_wins_over_any_display_text() {
        let mut confirmation = conf(Some("anything at all"));
        confirmation.outcome_state = ConfirmationOutcomeState::Cancelled;
        assert_eq!(
            confirmation.resolved_outcome_state(),
            ConfirmationOutcomeState::Cancelled
        );
    }

    #[test]
    fn display_text_never_infers_semantics() {
        assert_eq!(
            conf(Some("please cancel my subscription")).resolved_outcome_state(),
            ConfirmationOutcomeState::Pending
        );
        assert_eq!(
            conf(Some("Allowed but not really")).resolved_outcome_state(),
            ConfirmationOutcomeState::Pending
        );
        assert_eq!(
            conf(None).resolved_outcome_state(),
            ConfirmationOutcomeState::Pending
        );
    }

    #[test]
    fn outcome_state_survives_serialization() {
        let mut confirmation = conf(Some("anything"));
        confirmation.outcome_state = ConfirmationOutcomeState::AllowedSession;
        let json = serde_json::to_string(&confirmation).unwrap();
        let restored: ToolConfirmation = serde_json::from_str(&json).unwrap();
        assert_eq!(
            restored.resolved_outcome_state(),
            ConfirmationOutcomeState::AllowedSession
        );
    }

    /// `presentation.one_shot_only` 的序列化与旧 JSON 兼容：缺该字段时按
    /// 「非一次性」解析，老会话与旧总线载荷不能因此反序列化失败。
    #[test]
    fn one_shot_only_survives_serialization_and_defaults_for_old_json() {
        let mut confirmation = conf(None);
        confirmation.presentation.one_shot_only = true;
        let json = serde_json::to_string(&confirmation).unwrap();
        let restored: ToolConfirmation = serde_json::from_str(&json).unwrap();
        assert!(restored.presentation.one_shot_only);

        // 旧 JSON：没有 one_shot_only 字段，甚至没有 presentation。
        let mut wire = serde_json::to_value(&confirmation).unwrap();
        wire.as_object_mut().unwrap().remove("presentation");
        let decoded: ToolConfirmation = serde_json::from_value(wire).unwrap();
        assert!(!decoded.presentation.one_shot_only);
        assert!(!decoded.presentation.auto_fallback);

        let mut wire = serde_json::to_value(&confirmation).unwrap();
        let presentation = wire
            .as_object_mut()
            .unwrap()
            .get_mut("presentation")
            .unwrap()
            .as_object_mut()
            .unwrap();
        presentation.remove("one_shot_only");
        let decoded: ToolConfirmation = serde_json::from_value(wire).unwrap();
        assert!(!decoded.presentation.one_shot_only);

        // 旧 JSON 同时缺 auto_fallback 与 tool_warning 时也按非一次性解析。
        let minimal = serde_json::json!({
            "tool_name": "Bash",
            "operation_type": "ShellCommand",
            "details": {"ShellCommand": {
                "command": "ls", "working_dir": ".", "estimated_risk": "Low"
            }},
            "is_dangerous": false,
            "presentation": {}
        });
        let decoded: ToolConfirmation = serde_json::from_value(minimal).unwrap();
        assert!(!decoded.presentation.one_shot_only);
        assert!(!decoded.presentation.auto_fallback);
    }
}

#[cfg(test)]
mod tool_result_display_tests {
    use super::ToolResult;

    #[test]
    fn failed_output_keeps_details_without_losing_or_repeating_the_error() {
        let mut result = ToolResult {
            success: false,
            output: Some("compiler diagnostics".into()),
            error: Some("Exit code: 1".into()),
            data: None,
            llm_content: None,
        };
        assert_eq!(
            result.display_output(),
            "Exit code: 1\ncompiler diagnostics"
        );
        result.output = Some("Exit code: 1\ncompiler diagnostics".into());
        assert_eq!(
            result.display_output(),
            "Exit code: 1\ncompiler diagnostics"
        );
        result.output = Some("  ".into());
        assert_eq!(result.display_output(), "Exit code: 1");
        result.success = true;
        result.output = Some("normal output".into());
        assert_eq!(result.display_output(), "normal output");
    }
}

#[cfg(test)]
mod thinking_effort_tests {
    use super::ApprovalMode;
    use super::ThinkingEffort;

    #[test]
    fn every_gear_has_its_own_symbol() {
        // 四档的符号必须互不相同，否则状态栏上看不出按 Alt+T 到底动没动
        let gears = [
            ThinkingEffort::Off,
            ThinkingEffort::Auto,
            ThinkingEffort::Low,
            ThinkingEffort::Medium,
            ThinkingEffort::High,
            ThinkingEffort::Xhigh,
            ThinkingEffort::Max,
        ];
        let mut symbols: Vec<&str> = gears.iter().map(|g| g.symbol()).collect();
        symbols.sort_unstable();
        symbols.dedup();
        assert_eq!(symbols.len(), gears.len(), "档位符号有重复: {:?}", symbols);
    }

    #[test]
    fn the_notification_points_at_the_command_that_changes_it() {
        // 通知里必须带上 /effort —— 用户看见档位还得知道去哪调
        assert_eq!(ThinkingEffort::Medium.label(), "◐ medium");
        assert_eq!(
            ThinkingEffort::Medium.notification_text(),
            "◐ medium · /effort"
        );
    }

    #[test]
    fn cycling_all_gears_returns_to_the_start() {
        let mut gear = ThinkingEffort::Off;
        for _ in 0..7 {
            gear = gear.next();
        }
        assert!(matches!(gear, ThinkingEffort::Off));
        // 刻度不跳档：High → Xhigh → Max 逐级上升，Max 之后才回到 Off
        assert!(matches!(ThinkingEffort::Off.next(), ThinkingEffort::Auto));
        assert!(matches!(ThinkingEffort::Auto.next(), ThinkingEffort::Low));
        assert!(matches!(ThinkingEffort::High.next(), ThinkingEffort::Xhigh));
        assert!(matches!(ThinkingEffort::Xhigh.next(), ThinkingEffort::Max));
    }

    /// 验证命令统一走 Bash，不再通过旧工具名获得只读豁免。
    #[test]
    fn retired_verification_tools_are_not_safe_queries() {
        for name in ["GetDiagnostics", "RunTests", "Bash"] {
            assert!(!crate::types::is_safe_query_tool(name));
            assert!(!crate::core::tools::constants::is_read_only_tool_name(name));
        }
    }

    /// 审批档位的 slug 必须**唯一** —— 加上 `Auto` 档位之后，
    /// "auto" 这个名字曾经同时指 `Default`（旧显示名）和新的 auto 档位。
    ///
    /// 断言的是"两两不同"，而不是逐个写死期望值：将来再加档位时，
    /// 忘了给新档位一个 slug，这��测试会立刻指出重复的那个。
    #[test]
    fn approval_mode_slugs_are_unique() {
        let modes = [
            ApprovalMode::Default,
            ApprovalMode::AcceptEdits,
            ApprovalMode::Plan,
            ApprovalMode::BypassPermissions,
            ApprovalMode::DontAsk,
            ApprovalMode::Auto,
        ];

        let mut slugs: Vec<&str> = modes.iter().map(|m| m.as_str()).collect();
        let total = slugs.len();
        slugs.sort_unstable();
        slugs.dedup();
        assert_eq!(slugs.len(), total, "审批档位的 slug 必须互不相同");
    }

    /// 显示标签同样必须唯一 —— 同一个词不能指两个档位。
    #[test]
    fn approval_mode_labels_are_unique() {
        let modes = [
            ApprovalMode::Default,
            ApprovalMode::AcceptEdits,
            ApprovalMode::Plan,
            ApprovalMode::BypassPermissions,
            ApprovalMode::DontAsk,
            ApprovalMode::Auto,
        ];

        let mut labels: Vec<&str> = modes.iter().map(|m| m.label()).collect();
        let total = labels.len();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), total, "审批档位的显示标签必须互不相同");
    }

    /// slug 必须能被 `approval_mode_from_str` 解析回来 —— 那是设置项、
    /// 命令行与 `/permissions` 共用的别名口径，两边对不上就有一边失效。
    #[test]
    fn approval_mode_slugs_round_trip_through_the_alias_parser() {
        for mode in [
            ApprovalMode::Default,
            ApprovalMode::AcceptEdits,
            ApprovalMode::Plan,
            ApprovalMode::BypassPermissions,
            ApprovalMode::DontAsk,
            ApprovalMode::Auto,
        ] {
            let policy_mode: crate::core::policy::types::ApprovalMode = mode.clone().into();
            assert_eq!(
                crate::core::policy::approval_mode_from_str(mode.as_str()),
                Some(policy_mode),
                "{} 的 slug 解析不回来",
                mode.as_str()
            );
        }
    }
}

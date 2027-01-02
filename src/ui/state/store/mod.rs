//! ChatState：整个 UI 共享的那一份状态。
//!
//! 本文件只留**状态本体**（结构体 + 主 impl）。周边的小类型在 [`types`]，
//! 待确认队列在 [confirmation]，滚动与索引位移在 [history]。

mod confirmation;
mod history;
mod types;

pub use history::*;
pub use types::*;

#[cfg(test)]
mod tests;

use crate::core::feature_flags::FeatureFlags;
use crate::types::{ChatEntry, ChatEntryType};
use crate::ui::components::virtual_list::VirtualList;
use ratatui::{
    layout::Rect,
    widgets::{ListState, ScrollbarState},
    // text::Line,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;
use tui_textarea::TextArea;

/// 子代理输入的入队回执；不等待子代理回复，也不占用父会话队列。
pub(crate) struct PendingSubagentInput {
    pub task_id: String,
    pub input: crate::types::UserInput,
    pub response: tokio::sync::mpsc::Receiver<Result<(), String>>,
}

/// 对已结束/已暂停子代理的一次续派请求（与运行中实例的 send_input 严格区分）。
pub(crate) struct PendingSubagentResume {
    pub source_task_id: String,
    pub input: crate::types::UserInput,
    pub response: tokio::sync::mpsc::Receiver<Result<String, String>>,
}

/// 磁盘草稿只保存正文和收件人；运行时入队回执绝不能跨进程恢复。
#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedInputDraft {
    #[serde(flatten)]
    input: crate::types::UserInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subagent_input_target: Option<String>,
}

pub struct ChatState {
    pub chat_history: Vec<ChatEntry>,
    pub input: String,
    pub textarea: TextArea<'static>, // Added for multiline input support
    pub input_line_count: usize,     // Cached line count to avoid O(n) scans
    pub scroll: usize,               // Changed from u16 to usize for line-based scrolling
    pub total_rendered_lines: usize, // Track total lines for scrolling bounds
    /// 主会话视图状态在详情打开期间暂存；详情复用 scroll/auto_follow，但不污染主会话。
    pub(crate) saved_main_view_state: Option<(usize, bool, usize, bool)>,
    /// 卡片入口的首帧按实际视口宽度定位到交接报告；选择器入口不使用此锚点。
    pub(crate) pending_teammate_handoff_scroll: bool,
    pub chat_list_state: ListState,
    pub chat_scrollbar_state: ScrollbarState,
    pub expanded_tool_call_ids: HashSet<String>,
    pub expanded_thinking_indices: HashSet<usize>,
    /// 用户对思考块展开状态的**手动干预**记录。
    ///
    /// - `None`：默认折叠；流式中只显示一行最新进展，不铺开完整正文；
    /// - `Some(true)`：用户明确展开，后续增量保持展开；
    /// - `Some(false)`：用户明确收起，连流式预览也不显示。
    pub thinking_manual_override: HashMap<usize, bool>,
    pub complete_task_message_ids: HashSet<u64>,
    pub auto_continued_message_ids: HashSet<u64>,
    pub pending_user_messages: VecDeque<crate::types::UserInput>,
    pub(crate) pending_subagent_input: Option<PendingSubagentInput>,
    pub(crate) pending_subagent_resume: Option<PendingSubagentResume>,
    /// 本会话中已被显式关闭的后台子代理 ID（关闭后绝不通过详情输入复活）。
    pub(crate) closed_subagent_tasks: std::collections::HashSet<String>,
    /// 已尝试定向提交的草稿保留原目标；详情自动关闭后不能误投父代理。
    pub(crate) subagent_input_target: Option<String>,
    /// 普通 `/loop` 的到期快照；独立于用户 steering，空闲时非阻塞派发。
    pub(crate) pending_loop_tasks: crate::runtime::background::LoopTaskQueue,
    pub input_intent: crate::types::InputIntent,
    pub(crate) stashed_prompt: Option<StashedPrompt>,
    pub command_history_path: Option<std::path::PathBuf>,
    /// 已送入运行时的补充消息，以独立 message_id 区分，撤回以回执为准。
    pub steered_user_messages: Vec<(u64, crate::types::UserInput)>,
    // ============ Command History ============
    pub command_history: VecDeque<crate::types::UserInput>,
    pub history_index: Option<usize>,
    pub history_input_snapshot: Option<crate::types::UserInput>,
    // ==========================================
    pub tool_started_at: HashMap<String, Instant>,
    pub tool_call_args_cache: HashMap<String, String>,
    /// 仅主流工具事件可证明回合归属；共享总线转发的 message_id 不是请求身份。
    pub tool_call_message_ids: HashMap<String, u64>,
    pub tool_call_transcript_written: HashSet<String>,
    pub transcript_enabled: bool,
    pub transcript_path: Option<std::path::PathBuf>,
    pub transcript_run_id: String,
    pub transcript_seq: u64,
    pub last_chat_area: Option<Rect>,
    pub last_input_area: Option<Rect>,
    /// 最后一帧后台 Agent selector 的命中区域，供鼠标点击行切换详情。
    pub last_bg_selector_area: Option<Rect>,
    pub last_item_heights: Vec<u16>,
    pub show_command_hints: bool,
    pub command_hints: Vec<String>,
    pub selected_hint: usize,
    pub(crate) plugin_commands: crate::ui::services::plugin_commands::PluginCommandCatalog,
    pub show_mention_hints: bool,
    pub mention_hints: Vec<String>,
    pub selected_mention_hint: usize,
    pub(crate) mention_search: crate::ui::services::mention_search::MentionSearch,
    pub preview_visible: bool,
    pub preview_scroll_state: PreviewScrollState,
    pub preview_last_entry_idx: Option<usize>,
    // ============ UX 改进: 移除 auto_edit_enabled，统一使用 ApprovalMode ============
    // 旧的 auto_edit_enabled 与 ApprovalMode 功能重叠，造成混淆
    // 现在只保留 ApprovalMode 作为统一的审批模式控制
    // ============================================
    pub is_processing: bool,
    pub is_streaming: bool,
    pub processing_started_at: Option<Instant>,
    /// 压缩阶段独立计时，不把整轮耗时或模型连接阶段当成压缩进度。
    pub compaction_started_at: Option<Instant>,
    pub model_wait_started_at: Option<Instant>,
    /// ESC/Ctrl+C 取消流式操作的时间点，用于过渡动画
    pub cancelling_since: Option<Instant>,
    pub processing_time_secs: u64,
    pub token_count: u32,
    pub total_cost: f64,
    /// 每个逻辑请求内已收到的所有真实 provider 响应费用。
    pub response_costs: HashMap<u64, f64>,
    /// 本会话中因没有可靠单价而未计价的模型名（去重、保持出现顺序）。
    /// `/cost` 据此在费用不可用时提示用户到 `model-pricing.json` 配置单价。
    pub unpriced_models: Vec<String>,
    /// 逻辑请求开始时固定的模型，用于避免中途切换模型影响已发出的响应计价。
    pub response_models: HashMap<u64, String>,
    /// 会话创建时刻，用于状态栏展示会话耗时（running duration）
    pub session_started_at: Instant,
    /// Last time a token was received (for stall detection)
    pub last_token_time: Option<Instant>,
    /// When thinking/reasoning started (for thinking duration display)
    pub thinking_started_at: Option<Instant>,
    /// (思考总秒数, 结束时刻)：思考结束后状态行继续显示 `thought for Xs`
    /// （Spinner，每个状态至少驻留 2 秒再消失）。
    pub thinking_finished: Option<(u64, Instant)>,
    pub current_status_line: Option<String>,
    /// 当前重试提示独立于请求阶段；有效输出、终态或取消时清除。
    pub active_retry_status: Option<String>,
    pub available_models: Vec<String>,
    /// 完整的模型信息列表（包含 supports_thinking 等字段）
    pub available_models_info: Vec<crate::types::ModelInfo>,
    pub model_provider_map: std::collections::HashMap<String, String>,
    pub current_model: String,
    /// 当前模型是否支持 thinking/reasoning 功能（从模型列表中获取）
    pub current_model_supports_thinking: Option<bool>,
    pub current_provider_id: Option<String>,
    /// 子代理模型页在导航时加载；渲染不访问磁盘。
    pub subagent_model_settings: crate::core::agents::model_selection::SubagentModelSettings,
    /// 当前缓存属于哪个 provider；加载失败时不得拿旧缓存生成可保存的条目。
    pub subagent_model_settings_provider_id: Option<String>,
    /// 设置页内常驻反馈，空闲时也可见。
    pub subagent_model_notice: Option<String>,
    /// 最近一个回合是否以错误收场。
    ///
    /// 为什么不靠 `content` 开头是不是 `"Error: "`：
    /// 错误条目在 `chat_history` 里就是一条普通 assistant 文本，没有可查询的标记，
    /// 于是"上一轮是不是失败了"这件事谁也答不上来 —— Esc 只能落到 no-op 分支
    /// （`input.rs`），错误浮层又只对可重试错误弹。用户换完 provider 之后唯一
    /// 合理的动作就是"重发一次"，而界面上没有任何键能触发它。
    ///
    /// 置位点只有 `handle_error_message`；正常收尾（`handle_done_message`）和真正
    /// 发起新回合（`enqueue_user_message`）会清掉，所以它精确表示"**当前**这条
    /// 对话正卡在一个失败回合上"。
    pub last_turn_failed: bool,
    pub pending_confirmation: Option<String>,
    pub pending_model_change: Option<PendingModelChange>,
    pub pending_model_provider: Option<String>,
    pub pending_provider_selected_model: Option<String>,
    /// 一次性豁免：provider 刚被配置/切换后，用户紧接着的第一次模型选择
    /// 免 (y/n) 确认 —— 切 provider 本身已是明确意图，选模型是它的延续。
    /// 在 `request_runtime_model_change` 统一消费清零。
    pub waive_next_model_confirmation: bool,
    pub pending_palette_action: Option<crate::ui::state::palette::PaletteAction>,
    pub quick_menu_origin_palette: bool,
    pub quick_menu_back: Option<QuickMenuKind>,
    pub show_help: bool, // 快捷键帮助界面
    pub help_scroll: u16,
    /// 上一帧帮助弹窗所在终端的高度，供按键处理计算滚动边界。
    pub last_help_terminal_height: u16,
    pub auto_follow: bool,
    pub last_chat_height: u16,
    pub last_max_scroll: u16,
    pub next_message_id: u64,
    /// 每一轮流式输出落在 `chat_history` 的哪一条。
    ///
    /// **值可能是悬空的**（== `chat_history.len()`）：工具调用之后、下一段正文
    /// 到达之前，落点就指着"下一条新建的助手条目"（见 `services/stream.rs` 的
    /// ToolCalls 分支）。所以读它的人**必须**先判 `idx < chat_history.len()`，
    /// 直接 `chat_history[idx]` 会 panic（index out of bounds）。
    pub stream_targets: HashMap<u64, usize>,
    pub message_start_indices: HashMap<u64, usize>,
    pub active_message_id: Option<u64>,
    pub awaiting_models: bool,
    /// `awaiting_models` 是在**什么时候**被置位的。
    ///
    /// 存在的唯一理由是给这个标志加一个上限。`awaiting_models` 只有收到
    /// `ModelsList` / `ModelsError` 才会被清掉，而那两条消息由 worker 里一个
    /// `tokio::spawn` 发出 —— 那个 future 一旦 panic，spawn 的 JoinHandle 没人管，
    /// **一条消息都不会发出去**，标志就永远停在 true，模型面板的转圈也就永远
    /// 不停（用户截图里那个 `◎ …`）。
    ///
    /// 所以它不能是个裸 bool：得能问"等够久了吗"。见 `models_loading`。
    pub awaiting_models_since: Option<Instant>,
    /// `available_models` 里那份列表是**什么时候从 API 拉下来的**（可能是上一个进程
    /// 拉的 —— 磁盘缓存见 `agent::model_cache`）。模型面板用它显示"多久之前拉的"。
    ///
    /// 这里刻意存两个量而不是"拉取时刻那个 `Instant`"：
    ///
    /// - `models_listed_at` 是**本进程**观察到这份列表的时刻，永远用得上。
    /// - `models_list_age_at_set` 是那一刻它就已经多老了（0 = 刚拉的）。
    ///
    /// 以前是把 `Instant::now()` 往回减 `age_secs` 得到"拉取时刻"。`Instant` 的
    /// 可回溯范围有限，机器刚重启不到 `age_secs` 秒时 `checked_sub` 直接返回
    /// `None`，于是 `or(Some(now))` 把一份两小时前的缓存显示成"刚拉的"—— 正是这条
    /// 注释要防的事。缓存年龄可以远大于机器已开机时长，所以这个减法在真实使用中
    /// 会经常失效，而不是只��测试里。
    pub models_listed_at: Option<Instant>,
    /// 观察时刻那一刻，列表已经多老了（秒）。见 `models_listed_at`。
    pub models_list_age_at_set: u64,
    pub mcp_ready: bool,
    pub auto_continue_enabled: bool,
    pub auto_continue_remaining: u32,
    // ============ UX 改进: 审批模式状态 ============
    pub approval_mode: crate::types::ApprovalMode,
    /// 仅由 worker acknowledgement 更新的当前生效 thinking 档位。
    pub thinking_effort: crate::types::ThinkingEffort,
    /// UI 发出的下一个 runtime-setting mutation revision。`0` 留给兼容请求。
    pub next_runtime_settings_revision: u64,
    /// 最近一次用户明确请求的语义设置。失败或降级时仍保留 intent。
    pub requested_runtime_settings: Option<crate::runtime::messages::RequestedRuntimeSettings>,
    /// 尚未收到 worker 终态确认的 UI mutations，按发出 revision 排序。
    /// worker 在流式回合结束后按 FIFO 应用；UI 只展示最新 revision 的确认。
    pub pending_runtime_settings: VecDeque<crate::runtime::messages::RuntimeSettingsMutation>,
    /// worker 已确认的完整运行时快照，是 UI 显示 active 状态的唯一来源。
    pub confirmed_runtime_settings: Option<crate::runtime::messages::RuntimeSettingsSnapshot>,
    /// 最近一条可见 runtime acknowledgement，含终态和原因。
    pub last_runtime_settings_ack: Option<crate::runtime::messages::RuntimeSettingsAcknowledgement>,
    /// 用户设置文件写入结果，独立于 worker 是否应用该 mutation。
    pub runtime_settings_persistence: Option<RuntimeSettingsPersistence>,
    /// 欢迎抬头上次渲染时的内容指纹（模型 + 思考档位）。抬头是渲染期现算的，但结果进了
    /// `rendered_cache`，只认 dirty 标记；靠这份指纹在渲染路径上发现内容变了。
    /// 见 `ui::components::welcome_header::refresh_if_stale`。
    pub welcome_header_fingerprint: Option<String>,
    /// /add-dir 追加的工作目录（add-dir：扩展 @ 文件访问范围）
    pub extra_working_dirs: Vec<std::path::PathBuf>,
    /// /fast 快速模式（fast mode：切到轻量模型 + 状态栏指示）
    pub fast_mode: bool,
    /// /network 离线模式（network 开关：拒绝网络请求 + 状态栏指示）
    pub network_offline: bool,
    /// /break-cache 标记：下一条消息强制重建 context（打破隐式缓存延续）
    pub break_cache_next: bool,
    /// fast 开启前的完整模型/provider 选择（关闭时精确恢复）
    pub fast_mode_prev_model: Option<crate::runtime::messages::RuntimeModelSelection>,
    /// 正在等待 runtime acknowledgement 的 /fast 转换。它不能乐观改变 fast mode。
    pub pending_fast_mode_transition: Option<PendingFastModeTransition>,
    /// /poor 省电模式（poor mode）。
    ///
    /// 它只关掉**本地的主动建议**（`proactive_suggestions.enabled`）——
    /// 本仓库没有自动记忆提取任务，也不存在被 poor 门控的后台模型调用，
    /// 所以它不承诺"更省 token"。语义见 `core::poor`。
    pub poor_mode: bool,
    /// 用户对主动建议的**偏好**（`/proactive` 的开关）。
    ///
    /// 与 [`Self::poor_mode`] 分开存：poor 是临时覆盖，这个是「用户本来
    /// 想要的」。poor 关闭时按它恢复 —— 用户先前用 `/proactive off` 关掉的
    /// 主动建议，不会因为一次 `/poor on` + `/poor off` 就被悄悄打开。
    ///
    /// [`Self::proactive_suggestions`] 里的 `enabled` 才是**有效**值，
    /// 由两者合成：`effective = !poor_mode && proactive_preference`。
    pub proactive_preference: bool,
    /// /advisor 顾问模式（每轮结束后附带简短建议）
    pub advisor_mode: bool,
    pub context_window_override: Option<u32>,
    // ============ UX 改进: 工具确认状态 ============
    // 内联确认卡片：存储待确认的工具调用，等待用户响应
    pub pending_tool_calls: Option<Vec<crate::types::StarToolCall>>,
    pub pending_message_id: Option<u64>,
    pub pending_confirmation_entry_idx: Option<usize>, // 确认卡片在 chat_history 中的索引
    pub pending_confirmation_choice: usize,            // 当前选中项：1/2/3
    pub is_awaiting_confirmation: bool,                // 新增：是否处于等待键盘确认状态
    pub pending_tool_call_id: Option<String>,          // 新增：当前等待确认的工具调用ID
    /// 当前等待确认的那次调用在**模型侧**的 tool_call id。
    ///
    /// 和上面的 `pending_tool_call_id` 不是一回事：后者是 bus 的 correlation id，
    /// 回答问题必须用它；这个用来和 `ToolResult` 里的 `tool_call.id` 比对，
    /// 两者混用会导致卡片永远等不到"我这次已经结束了"的信号。
    pub pending_confirmation_originating_id: Option<String>,
    pub pending_question_selections: Vec<usize>, // 多选问题的已选选项索引
    pub pending_other_input: String,             // "Other" 文本输入值
    pub pending_question_other_focused: bool,    // "Other" 输入框是否聚焦
    /// 当前正在回答第几个问题（0-based）。一次 AskUserQuestion 调用可以带
    /// 多个问题，UI 一次只展示一个，答完一题自动推进。
    pub pending_question_index: usize,
    /// 已确认的各题答案，提交检查后整包发送为 `UserAnswers`。
    pub pending_question_answers: Vec<crate::types::AskUserAnswer>,
    /// 每题的光标、勾选、自由输入和输入焦点草稿，切题时保存。
    pub pending_question_drafts: Vec<(usize, Vec<usize>, String, bool)>,
    /// 问答正文的滚动偏移，导航和操作提示固定显示。
    pub pending_question_scroll: usize,
    pub last_confirmation_message_id: Option<u64>,
    /// Tab 切换到反馈输入模式
    pub confirmation_feedback_mode: bool,
    /// 确认时附加的反馈文本
    pub pending_confirmation_feedback: String,
    /// 同时到达、还没轮到回答的确认请求（先进后出：刚被顶下去的那张先答）。
    pub pending_confirmation_queue: VecDeque<QueuedConfirmation>,
    /// 已作废 correlation 的墓碑，防止迟到/重复请求重新变成可批准卡。
    pub cancelled_confirmation_ids: HashSet<String>,
    // ============================================
    // ============ 文本选择和复制功能 ============
    pub text_selection: TextSelection,
    pub copy_status: Option<std::time::Instant>, // 复制状态显示时间
    // ============ 对话内搜索（Ctrl+F）============
    pub chat_search: ChatSearchState,
    // ============ Git Status ============
    pub git_branch: Option<String>,
    pub git_status: Option<String>,
    // ====================================
    // ============ Stats =================
    pub au2_compressed: bool,
    pub token_usage: Option<crate::types::StarUsage>,
    /// 回合累计 token（`↓ Xk tokens`）：本回合逐次 provider 响应的
    /// total_tokens 求和。`token_usage` 是最近一次响应的上下文口径，这个是
    /// 回合口径，两者不混。新回合（UserTurn Start）归零。
    pub turn_tokens: u32,
    // ============ Cache Stats ============
    /// Latest provider-reported cache read tokens (not a session total).
    pub cache_read_tokens: u64,
    /// Latest provider-reported cache creation tokens (not a session total).
    pub cache_creation_tokens: u64,
    /// 已显示过缓存警告的响应和类别，避免同一 usage 被流式重复提示。
    pub(crate) cache_warning_shown: HashSet<(u64, crate::agent::cache_warning::CacheWarningType)>,
    // ============ Rendering Cache ============
    pub rendered_cache: HashMap<usize, (u16, Vec<ratatui::text::Line<'static>>)>,
    /// Virtual-scrolling list with per-entry dirty tracking (tuie-inspired).
    pub virtual_list: VirtualList,
    pub last_terminal_width: u16,
    /// 条目缓存使用的完整调色板，独立于可能被提前清空的文档缓存。
    pub(crate) rendered_theme: Option<crate::ui::themes::Theme>,
    /// 流式条目的“显示指纹”：(reasoning 字符数, content 字符数, 打字机已揭示字符数)。
    ///
    /// 第三项是打字机效果的关键：内容不再增长、但还在逐字揭示时，前两项不变 ——
    /// 少了它，流式条目会在揭示中途判定为“没变”，屏幕停住。
    pub last_rendered_stream_key: HashMap<usize, (usize, usize, usize)>,
    /// 整份聊天文档的扁平行缓存，见 `components::chat_history::DocumentCache`。
    pub document_cache: Option<crate::ui::components::chat_history::DocumentCache>,
    /// 与主历史分离的子代理详情缓存，按任务 LRU 复用。
    pub(crate) teammate_view_cache: crate::ui::components::chat_history::TeammateViewCache,
    /// 打字机显示层：只影响“这一刻露出多少字符”，不改 `entry.content`。
    pub typewriter: crate::ui::state::typewriter::TypewriterState,
    // =========================================
    // ============ Palette State ============
    /// 面板里选中的条目下标 —— 解释成**渲染序**（见
    /// `palette::palette_display_items`，那是渲染与 Enter 共用的唯一定义）。
    ///
    /// 曾经还有一个 `palette_items` 字段存着条目快照，但它只写不读：真正的条目
    /// 每次都现算（`palette_display_items` 现算 + 过滤），快照与它常年不一致，
    /// 读它的代码一旦被加回来就会读到过期数据。这个字段已删。
    pub selected_palette_index: usize,
    pub palette_mode: crate::ui::state::palette::PaletteMode,
    pub palette_history: Vec<crate::ui::state::palette::PaletteMode>,
    pub palette_filter: String,
    /// 面板列表的可视行数（不含搜索框与分组标题行）。
    ///
    /// PageUp/PageDown 按它翻页 —— 此前固定跳 10 行，在 34 行终端上会跳过头，
    /// 在 60 行终端上跳不满，两种都不对。渲染每帧写回（布局记忆，见
    /// `render_palette`），按键处理只读。
    pub palette_visible_rows: usize,
    /// 面板**列表区**在屏幕上的矩形（不含搜索行与边框）。
    ///
    /// 鼠标命中测试要用它：面板开着时滚轮应当滚列表、点击应当选中条目，
    /// 而不是穿过去滚聊天区、拖选聊天文字。
    pub palette_area: Option<Rect>,
    /// 列表**行号 → 条目下标**的映射。
    ///
    /// 列表里混着分组标题行（不可选），所以「第 3 行」不等于「第 3 个条目」。
    /// 渲染时建好这张表，鼠标点选直接查它 —— 免得命中逻辑再实现一遍
    /// 「标题行不占位」这条规则，两边迟早漂。
    pub palette_row_to_item: Vec<usize>,
    // ============ Unified Modal Stack ============
    /// 单一模态栈：替代散落的 show_* bool。栈顶接收按键与渲染。
    pub modal_stack: Vec<crate::ui::state::modal::Modal>,
    // ---- MCP modal data ----
    pub mcp_modal_servers: Vec<crate::ui::state::modal::McpServerRow>,
    pub mcp_modal_index: usize,
    pub mcp_modal_menu_index: usize,
    pub mcp_modal_tools: Vec<crate::core::mcp::types::MCPTool>,
    pub mcp_modal_loading: bool,
    pub mcp_modal_error: Option<String>,
    pub mcp_modal_action_msg: Option<String>,
    // ---- Market modal data ----
    pub market_entries: Vec<crate::core::extensions::types::MarketplaceEntry>,
    pub market_index: usize,
    pub market_query: String,
    pub market_loading: bool,
    pub market_message: Option<String>,
    pub market_confirm: Option<crate::ui::state::modal::MarketConfirm>,
    /// 已安装名集合（extensions 注册表 ∪ plugins 系统），Browse tab 打 用
    pub market_installed_names: std::collections::HashSet<String>,
    /// 已安装项的启用状态（含 plugins），Installed tab 图标与开关用
    pub market_enabled_map: std::collections::HashMap<String, bool>,
    /// 来自 plugins 系统（/plugin install）的条目名，启停/卸载走插件 API
    pub market_plugin_names: std::collections::HashSet<String>,
    // ---- Plugins modal data（/plugin，PluginSettings）----
    pub plugin_discover: Vec<crate::ui::state::modal::DiscoverRow>,
    pub plugin_installed: Vec<crate::core::plugins::ResolvedPlugin>,
    pub plugin_marketplaces: Vec<crate::core::plugins::marketplace::PluginMarketplace>,
    pub plugin_marketplace_counts: std::collections::HashMap<String, usize>,
    pub plugin_errors: Vec<(String, String)>,
    pub plugin_errors_hint: Option<String>,
    pub plugin_index: usize,
    /// Discover tab 实时搜索文本（空 = 不过滤）
    pub plugin_search: String,
    /// Discover tab 勾选待批量安装的插件名（Space 切换，i 批量安装）
    pub plugin_selected: std::collections::HashSet<String>,
    /// 插件详情页（详情视图）：(marketplace, plugin)
    pub plugin_detail: Option<(String, crate::core::plugins::marketplace::MarketplacePlugin)>,
    /// 批量安装进度聚合（批量安装确认页的逐项状态）
    pub plugin_batch_total: usize,
    pub plugin_batch_done: usize,
    pub plugin_loading: bool,
    /// 有插件市场后台操作（经 AgentRequest::PluginOp）在执行中
    pub plugin_op_pending: bool,
    pub plugin_message: Option<String>,
    pub plugin_confirm: Option<crate::ui::state::modal::PluginConfirm>,
    // ============ Status Modal State ============
    // 状态弹窗是否打开由 `modal_stack` 里的 `Modal::StatusModal` 表达
    // （`ChatState::open_status_modal`）。曾经还有一个平行的 `show_status_modal`
    // flag，只被赋 `false`、渲染侧又拿它当门控，于是出现过「看不见的窗口吃掉按键」。
    pub show_provider_menu: bool,
    pub selected_provider_index: usize,
    pub show_session_menu: bool,
    pub selected_session_index: usize,
    pub available_sessions: Vec<crate::utils::session_manager::SessionSummary>,
    pub(crate) session_picker: Option<crate::ui::services::session_list::SessionPicker>,
    // ============ Input Modal State ============
    // 输入框是否打开同样由 `modal_stack` 里的 `Modal::InputModal` 表达
    // （`ChatState::is_input_modal_open`）。平行的 `show_input_modal` flag 已删除：
    // 两个真相源靠 `enter_input_modal`/`exit_input_modal` 手工同步，异步 stream
    // 消息（ModelsList）一打穿就会让「面板画得出来、按键却全被隐形输入框吞掉」。
    pub input_modal_title: String,
    pub input_modal_prompt: String,
    pub input_modal_value: String,
    pub modal_textarea: TextArea<'static>,
    // Context for the input modal to determine action on completion
    pub input_context: Option<crate::ui::state::palette::InputContext>,
    // Providers that are ready to use or have meaningful saved setup.
    // 顺序有意义：新的自定义 provider 在前（`ProviderSettings::order` 降序），
    // provider 面板直接按这个顺序渲染。
    pub configured_providers: Vec<String>,
    /// `configured_providers` 里**没有可用凭证**的那些 id。
    ///
    /// 由 `StreamMessage::ConfiguredProviders` 的处理分支从 provider store 现算
    /// （那个分支本来就是 async，所以能读盘）。Provider 菜单拿它打"no API key"
    /// 标记 —— 有了凭证随时会变，所以必须是现算的，不能存成配置里的字段。
    ///
    /// 注意这与"该不该出现在菜单里"（`provider_is_configured`：有 Base URL 就算
    /// 配好了）是两回事：留空密钥的 provider 依然列出，只是被标出来。见
    /// `providers::provider_has_usable_credentials`。
    pub keyless_providers: Vec<String>,
    /// Agent team 成员的最近快照（`/list-agents` 列 live teammates）。
    ///
    /// 由 `StreamMessage::AgentTeamUpdate` 维护：runtime 在 spawn / 终态 / 收递
    /// 消息后推送。`/agent-mail agents` 读它；快照为空（headless / 还没 spawn
    /// 过命名 agent）时命令给出可操作的指引而不是假装有队伍。
    pub agent_team_snapshot: Option<Vec<crate::runtime::messages::AgentTeamMember>>,
    /// "新增 provider" 单面板表单的编辑状态。`input_context` 是
    /// `ProviderForm` 时它才有效。
    pub provider_form: crate::ui::state::palette::ProviderFormState,
    // ============ Task Panel State ============
    pub task_panel: crate::ui::components::task_panel::TaskPanel,
    // ============ 粘贴状态 ============
    pub paste_in_progress: bool,
    pub paste_end_time: Option<std::time::Instant>,
    pub input_folded: bool,
    /// 内嵌粘贴块列表（每块以占位符 [Pasted text #N +M lines] 或 [Image #N] 存于 textarea）
    pub paste_segments: Vec<PasteSegment>,
    pub pending_clipboard_read: Option<PendingClipboardRead>,
    // ============ App Control ============
    pub should_exit: bool,
    /// 上次按 Ctrl+C 的时间，用于双击退出检测
    pub last_ctrl_c: Option<Instant>,
    /// 正在进行中的多键 chord 前缀（如 `Ctrl+X`）。状态迁移只允许发生在事件处理/tick。
    pub pending_chord: Option<crate::ui::events::keymap::PendingChord>,
    /// `/keybindings keys` 按键探针模式截止时间（在状态栏实时显示收到的 KeyEvent）。
    pub key_probe_until: Option<Instant>,
    /// 上次按 Esc 的时间，用于双击清空输入检测
    pub last_esc_at: Option<Instant>,
    /// 权限对话框：显示"为什么询问此权限"解释区（Ctrl+E 切换）
    pub show_permission_explanation: bool,
    /// 权限对话框：显示工具入参 debug 详情（Ctrl+D 切换）
    pub show_permission_debug: bool,
    /// UI verbose 模式：工具行不截断参数、显示完整路径（palette 可切换）
    pub ui_verbose: bool,
    /// Kill ring — Ctrl+W/U/K 删除的文本循环缓冲，Ctrl+Y 取回、Alt+Y 轮换
    pub kill_ring: std::collections::VecDeque<String>,
    /// yank 时记录 kill_ring 位置（yank-pop 轮换用）
    pub kill_ring_pos: Option<usize>,
    /// 流式条目高度下限（渲染高度只增不减，避免增量 markdown 重排引起整页上下跳动）
    pub streaming_height_floor: std::collections::HashMap<usize, u16>,
    /// 上次 yank 插入的字符数（yank-pop 时先删除再替换）
    pub last_yank_len: usize,
    // ============ Sandbox State ============
    pub sandbox_enabled: bool,
    /// worker 交付的执行侧共享开关；初始化前不能启用。
    pub sandbox_session: Option<crate::core::sandbox::session::SessionSandbox>,
    /// 动画帧计数器 — 每帧 +1，用于旋转指示器和闪烁效果
    pub animation_tick: u64,
    // ============ Smooth Scrolling ============
    /// Scroll velocity for momentum-based scrolling (lines per tick)
    pub scroll_velocity: f64,
    /// Last scroll input time for momentum decay
    pub last_scroll_time: Option<Instant>,
    // ============ Tool Progress ============
    /// Currently executing tool name for spinner display
    pub current_tool_name: Option<String>,
    // ============ Session Persistence ============
    /// 当前恢复的 canonical session 文件名；退出时覆盖它而非创建新的 auto snapshot。
    pub active_session_id: Option<String>,
    pub(crate) pending_session_restore:
        Option<crate::ui::services::session_restore::PendingRestore>,
    pub(crate) session_schedules: crate::ui::services::session_schedules::SessionSchedules,
    pub current_session_title: Option<String>,
    // ============ Permission Rules ============
    pub permission_rules: crate::core::permission_rules::PermissionRuleEngine,
    // ============ Feature Flags ============
    pub feature_flags: FeatureFlags,
    // ============ Proactive Suggestions ============
    pub proactive_suggestions: crate::core::proactive::ProactiveSuggestions,
    pub tools_used: Vec<String>,
    // ============ Remote Settings ============
    pub remote_settings: crate::core::remote_settings::RemoteSettings,
    // ============ Voice Mode ============
    pub voice_config: crate::core::voice::VoiceConfig,
    // ============ Notifications ============
    pub notifications: crate::core::notifications::NotificationManager,
    // ============ Theme System ============
    pub theme_manager: crate::ui::themes::ThemeManager,
    // ============ MDM ============
    pub mdm: crate::core::mdm::MdmManager,
    // ============ Code Structure Index ============
    pub structure_index: Option<crate::core::context::structure_index::StructureIndex>,
    // ============ Highlight/Dialog States ============
    //
    // 这些 `show_*` 曾经各配一个 bool，但窗口早已迁到 `modal_stack` 表达，
    // bool 只剩下声明与初始化、从不写入也从不读取 —— 是一层假状态：任何
    // 「if state.show_xxx 就……」的守卫都会恒为假，而窗口其实开着。
    // 可见性一律看 `modal_stack`（见 `top_modal()` / `is_modal_open()`）。
    pub global_search_state: crate::ui::components::highlight::search::GlobalSearchState,
    /// 全局搜索请求序列号，跨弹窗生命周期单调递增，防止旧结果命中新弹窗。
    next_global_search_request_id: u64,
    pub quick_open_state: crate::ui::components::highlight::quick_open::QuickOpenState,
    pub history_search_state: crate::ui::components::highlight::history::HistorySearchState,
    pub selected_theme_index: usize,
    /// 进入主题选择器前的主题名（Esc 取消时恢复）
    pub theme_picker_prev: Option<String>,
    pub usage_stats: crate::ui::components::highlight::stats::UsageStats,
    pub export_state: crate::ui::components::highlight::export::ExportState,
    pub compression_state: crate::ui::components::highlight::compression::CompressionState,
    // ============ New Feature States ============
    pub context_breakdown: crate::ui::components::highlight::context_viz::TokenBreakdown,
    pub log_selector_state: crate::ui::components::log_selector::LogSelectorState,
    pub diff_preview_scroll: usize,
    pub pending_model_confirmation: bool,
    pub last_code_block_content: Option<String>,
    pub vim_enabled: bool,
    pub vim_state: crate::ui::vim::VimState,
    /// 鼠标捕获是否开着。
    ///
    /// 开着时滚轮以真实滚轮事件到达（不再被终端转成箭头键污染输入历史），
    /// 代价是**终端在整个会话期间不再自己做选区** —— 而本应用只在聊天区实现了
    /// 左键拖选。关掉它原生选区就回来了（滚轮改由终端转成箭头键）。
    /// 启动初值来自 `STARCODE_ENABLE_MOUSE`。
    pub mouse_capture_enabled: bool,
    pub settings_selected_index: usize,
    pub show_scroll_to_bottom: bool,
    pub show_clear_confirmation: bool,
    /// Optional `/clear <name>` label. Applied only after the user confirms, so
    /// cancelling does not create a stray session snapshot.
    pub pending_clear_name: Option<String>,
    pub colorblind_mode: bool,
    pub toast_queue: VecDeque<Toast>,
    pub send_animation_since: Option<Instant>,
    pub draft_path: Option<std::path::PathBuf>,
    /// 恢复冲突/失败时保护原文件，后续自动保存与发送清理都不能覆盖它。
    draft_restore_blocked: bool,
    pub request_clear_screen: bool,
    pub show_paste_confirmation: bool,
    pub pending_paste: Option<String>,
    // ============ Agent 任务追踪 ============
    /// 活跃的 Agent 任务信息
    pub active_agent_tasks: HashMap<String, AgentTaskInfo>,
    /// 每个后台子代理最后一次进度更新的时间（用于失联兜底）。
    ///
    /// 终态通知可能因通道关闭而丢失，任务会永久停在 Running；1Hz 节拍据此
    /// 判断是否「可能已失联」，在界面上提示并提供关闭入口。
    pub(crate) subagent_last_update: HashMap<String, Instant>,
    /// 已判定「可能已失联」的后台子代理 ID；收到新进度时移除。
    pub(crate) stale_subagent_tasks: HashSet<String>,
    /// 当前活跃的 Agent 组 ID
    pub agent_group_id: Option<String>,
    /// 正在聚焦查看的 Agent ID
    pub viewing_agent_task_id: Option<String>,
    /// 后台代理选择器的焦点（对标 background agent selector 的 selectedBgAgentIndex）
    ///
    /// `None` = 焦点在输入框（默认）；`Some(0)` = main 会话行；`Some(n)` = 第 n-1 个后台代理。
    /// 刻意**不从** `viewing_agent_task_id` 推导：参照实现要求两者分离 —— 「光标停在哪一行」
    /// 和「当前正在看谁的输出」是两件事，用户可以边浏览行边保持在某个 agent 的详情里。
    pub bg_agent_selection: Option<usize>,
    /// 全局 transcript 模式开关（Ctrl+O 切换）
    pub is_transcript_mode: bool,
    // ========================================
}

/// 输入框草稿（还没发出去的内容）落盘在哪里。
///
/// 优先级：`STAR_DRAFT_FILE` 显式指定 > 按当前工作目录分桶的
/// `~/.star/drafts/<cwd-hash>.txt`。按项目分桶和命令历史
/// （`history_store`，同为 `<cwd-hash>.json`）一致：在 A 项目敲到一半退出，
/// 不该在 B 项目启动时冒出来当「残留」。
///
/// 单元测试刻意指向临时目录下的独立文件。`save_draft` 在每次输入变化时同步写盘，
/// 而测试用例的输入文本（"queued"、"half typed" 之类）绝不能写进用户真实的草稿 ——
/// 否则下次启动 `restore_draft` 会把它原样填进输入框。
fn resolve_draft_path() -> Option<std::path::PathBuf> {
    if let Ok(path) = std::env::var("STAR_DRAFT_FILE") {
        return Some(std::path::PathBuf::from(path));
    }

    #[cfg(test)]
    {
        // 每次调用一个独立文件：并行测试互不覆盖，也绝不碰用户真实草稿。
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        return Some(std::env::temp_dir().join(format!(
            "starcode-test-draft-{}-{}.txt",
            std::process::id(),
            seq
        )));
    }

    #[allow(unreachable_code)]
    {
        use std::hash::{Hash, Hasher};
        let cwd = std::env::current_dir().ok()?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        cwd.hash(&mut hasher);
        let key = format!("{:016x}", hasher.finish());
        Some(
            crate::core::utils::paths::star_path(&dirs::home_dir()?, "drafts")
                .join(format!("{key}.txt")),
        )
    }
}

impl Default for ChatState {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatState {
    pub fn new() -> Self {
        // 不再同步阻塞获取 git status（大仓库中 git status 可能需要数秒），
        // 由 run_ui_loop 中的 spawn_git_status_loop 后台异步更新
        Self::with_git_info(None)
    }

    /// 模型列表现在**还**在拉吗？
    ///
    /// 超过 [`MODELS_LOADING_DEADLINE`] 就算是"没在拉了"，不管标志本身是不是还挂着。
    /// 宁可提前显示一个空列表 + 一句错误，也不要让转圈永远停不下来 —— 后者让
    /// 整个面板看上去卡死，而且用户没有任何办法从中恢复。
    ///
    /// 上限取 15s：worker 侧活动 provider 的拉取上限是 8s、其余 provider 各 3s
    /// 并发扇出，都留有余量；真的超了就是 worker 那边出问题了，那本来就该显示错误。
    pub fn models_loading(&self) -> bool {
        if !self.awaiting_models {
            return false;
        }
        match self.awaiting_models_since {
            // 超时了就当作没在拉 —— 宁可显示空列表 + 错误，也不要让转圈停不下来。
            Some(since) if since.elapsed() >= MODELS_LOADING_DEADLINE => false,
            _ => true,
        }
    }

    /// 全部仍然算数的 provider id：自定义的（`configured_providers`，由 worker 从
    /// 配置同步过来）+ 内建的。
    ///
    /// 这是"provider 还在不在"的**唯一定义**，UI 侧所有需要按这个判断过滤的地方都
    /// 必须用它 —— 切换请求（`input::resolve_provider_for_model`）和状态栏显示
    /// （`utils::status::current_provider_id`）各有各的推导链，两边判据一旦不一致，
    /// 就会出现"面板写着 Provider A、实际发给 B"，或者"发给一个已删除的 provider、
    /// 被 worker 静默拒绝"。
    ///
    /// 判据本身刻意和 worker 侧 `StarAgent::apply_model_selection` 的校验一致。
    ///
    /// `configured_providers` 尚未加载时（刚启动还没收到 `ConfiguredProviders`）
    /// 它会是空的，此时自定义 provider 全部被当成已死 —— 这比"当成全活着"安全：
    /// 前者退到 `current_provider_id`（那本来就是当前 provider，切换照样生效），
    /// 后者才会把模型发给一个可能不存在的 provider，然后静默失败。
    pub fn live_providers(&self) -> HashSet<String> {
        let mut live: HashSet<String> = self.configured_providers.iter().cloned().collect();
        live.extend(
            crate::core::config::providers::ALL_PROVIDERS
                .iter()
                .map(|p| p.id.to_string()),
        );
        live
    }

    /// 单个 provider 是否仍然算数。见 [`ChatState::live_providers`]。
    pub fn provider_is_live(&self, provider_id: &str) -> bool {
        crate::core::config::providers::get_provider_by_id(provider_id).is_some()
            || self.configured_providers.iter().any(|id| id == provider_id)
    }

    /// 模型列表的年龄（秒）。`None` = 这个会话里还没拿到过列表。
    ///
    /// 拆成"观察时刻 + 当时已多老"来算，全程单调递增，不做任何可能回退的时间减法。
    pub fn models_list_age_secs(&self) -> Option<u64> {
        let since_seen = self.models_listed_at?.elapsed().as_secs();
        Some(self.models_list_age_at_set.saturating_add(since_seen))
    }

    /// 分配一个不在同一进程中复用的全局搜索请求 ID。
    pub fn allocate_global_search_request_id(&mut self) -> u64 {
        let request_id = self.next_global_search_request_id;
        self.next_global_search_request_id = self
            .next_global_search_request_id
            .checked_add(1)
            .expect("global search request ID exhausted");
        request_id
    }

    /// 记下"这份列表是 `age_secs` 秒前拉的"。`None` 表示刚从 API 拉的。
    ///
    /// 只记录、不回推算时刻 —— 见 `models_listed_at` 的说明：`Instant` 未必能回溯
    /// 那么久，回推会把缓存年龄悄悄压成 0。
    pub fn set_models_list_age(&mut self, age_secs: Option<u64>) {
        self.models_listed_at = Some(Instant::now());
        self.models_list_age_at_set = age_secs.unwrap_or(0);
    }

    /// 应用启动时从设置解析出的 poor / 主动建议状态。
    ///
    /// 按启动配置合成有效值：`enabled = !poor && 偏好`。
    /// poor 打开时建议列表必须清空 —— 用户看到的界面要立刻与开关一致，
    /// 不能留着已经"关掉了"的建议卡片。
    ///
    /// `ChatState::new()` 刻意**不**读设置文件：那会让快照测试基线依赖
    /// 运行机器上的真实配置。设置由启动路径（`main.rs` → `run_app`）读好后
    /// 显式调进来。
    pub fn apply_poor_startup(&mut self, startup: crate::core::poor::PoorStartup) {
        self.poor_mode = startup.poor_mode;
        self.proactive_preference = startup.proactive_preference;
        self.proactive_suggestions.enabled = startup.proactive_effective();
        if !self.proactive_suggestions.enabled {
            self.proactive_suggestions.suggestions.clear();
        }
    }

    /// Push a toast notification (auto-dismisses after duration)
    pub fn push_toast(&mut self, message: &str, kind: ToastKind) {
        self.toast_queue.push_back(Toast {
            message: message.to_string(),
            kind,
            created_at: Instant::now(),
            duration_secs: 3,
        });
        // Keep max 5 toasts
        while self.toast_queue.len() > 5 {
            self.toast_queue.pop_front();
        }
    }

    /// 输入草稿绑定的子收件人；不随详情视图切换或目标消失而回退到父代理。
    pub fn input_draft_target(&self) -> Option<&str> {
        self.subagent_input_target.as_deref()
    }

    /// 显式回到草稿收件人的详情。目标不在可用后台任务中时保留绑定并返回 false。
    pub fn restore_input_draft_target_view(&mut self) -> bool {
        let Some(task_id) = self.subagent_input_target.clone() else {
            return false;
        };
        let available = self.active_agent_tasks.get(&task_id).is_some_and(|task| {
            task.is_async
                && matches!(
                    task.status,
                    crate::types::AgentTaskStatus::Running
                        | crate::types::AgentTaskStatus::Background
                )
        });
        if !available {
            return false;
        }
        self.enter_teammate_view(&task_id);
        self.bg_agent_selection = None;
        self.input_intent = crate::types::InputIntent::Literal;
        true
    }

    /// Save current input draft to file. 被拒绝合并的磁盘草稿必须留待用户恢复。
    pub fn save_draft(&self) {
        if self.draft_restore_blocked {
            return;
        }
        if let Some(ref path) = self.draft_path {
            let Ok(mut input) = self.prepared_input() else {
                return;
            };
            if !input.text.trim().is_empty() || !input.images.is_empty() {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let target = self
                    .subagent_input_target
                    .as_ref()
                    .or(self.viewing_agent_task_id.as_ref())
                    .cloned();
                if target.is_some() {
                    input.intent = crate::types::InputIntent::Literal;
                }
                let draft = PersistedInputDraft {
                    input,
                    subagent_input_target: target,
                };
                if let Ok(text) = serde_json::to_string(&draft) {
                    let _ = std::fs::write(path, text);
                }
            } else {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Restore draft from file.
    ///
    /// 同一收件人的草稿排在前，初始化期间敲的内容接在后面；不同收件人绝不合并。
    /// 成功恢复后才删文件，冲突/失败则保护原文件免遭自动保存或发送清理覆盖。
    pub fn restore_draft(&mut self) {
        let Some(path) = self.draft_path.clone() else {
            return;
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.draft_restore_blocked = false;
                return;
            }
            Err(_) => {
                self.block_draft_restore(&crate::core::i18n::t1(
                    "ui.agent.input.draft_restore_failed",
                ));
                return;
            }
        };
        if text.trim().is_empty() {
            if std::fs::remove_file(&path).is_err() {
                self.block_draft_restore(&crate::core::i18n::t1(
                    "ui.agent.input.draft_restore_failed",
                ));
            } else {
                self.draft_restore_blocked = false;
            }
            return;
        }
        let draft = match serde_json::from_str::<PersistedInputDraft>(&text) {
            Ok(draft) => draft,
            // 旧版还支持纯文本。带收件人标记却无法解析的数据不能变成父正文。
            Err(_) if text.contains("\"subagent_input_target\"") => {
                self.block_draft_restore(&crate::core::i18n::t1(
                    "ui.agent.input.draft_restore_failed",
                ));
                return;
            }
            Err(_) => PersistedInputDraft {
                input: text.into(),
                subagent_input_target: None,
            },
        };
        let mut restored = draft.input;
        if draft.subagent_input_target.is_some() {
            restored.intent = crate::types::InputIntent::Literal;
        }
        let current = match self.prepared_input() {
            Ok(current) => current,
            Err(_) => {
                self.block_draft_restore(&crate::core::i18n::t1(
                    "ui.agent.input.draft_restore_failed",
                ));
                return;
            }
        };
        if !current.text.is_empty() || !current.images.is_empty() {
            let current_target = self
                .subagent_input_target
                .as_ref()
                .or(self.viewing_agent_task_id.as_ref());
            if current_target != draft.subagent_input_target.as_ref() {
                self.block_draft_restore(&crate::core::i18n::t1(
                    "ui.agent.input.draft_target_conflict",
                ));
                return;
            }
            restored.text.push('\n');
            restored.text.push_str(&current.text);
            restored.images.extend(current.images);
            restored.intent = crate::types::InputIntent::Literal;
        }
        if std::fs::remove_file(&path).is_err() {
            self.block_draft_restore(&crate::core::i18n::t1(
                "ui.agent.input.draft_restore_failed",
            ));
            return;
        }
        // 图片恢复会同步输入并触发自动保存，不能重新创建已消费的磁盘草稿。
        self.draft_restore_blocked = true;
        self.subagent_input_target = draft.subagent_input_target;
        self.set_user_input(restored);
        self.draft_restore_blocked = false;
    }

    fn block_draft_restore(&mut self, message: &str) {
        self.draft_restore_blocked = true;
        self.push_toast(message, ToastKind::Warning);
    }

    /// 显式丢弃当前输入；正在等待发送回执时拒绝，以免旧回执复活/清除新草稿。
    /// 恢复冲突时只清空输入框，原磁盘草稿仍保留，可随后调用 restore_draft 重试。
    pub fn discard_input_draft(&mut self) -> bool {
        if self.pending_subagent_input.is_some() {
            return false;
        }
        if !self.draft_restore_blocked {
            if let Some(path) = &self.draft_path {
                match std::fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => {
                        self.block_draft_restore(&crate::core::i18n::t1(
                            "ui.agent.input.draft_restore_failed",
                        ));
                        return false;
                    }
                }
            }
        }
        if self.pending_clipboard_read.take().is_some() {
            self.paste_in_progress = false;
            self.paste_end_time = Some(Instant::now());
        }
        self.set_input_text("");
        self.subagent_input_target = None;
        self.history_index = None;
        self.history_input_snapshot = None;
        true
    }

    /// 把输入框整体重设为 `text`（重建 textarea，同步 `input` 与行数计数器）。
    ///
    /// 语义是「设」而不是「追加」：逻辑行数、编辑内容与提交正文必须同步，
    /// 布局再按当前宽度测量软换行后的高度。只动 textarea 会让 `state.input` 留着旧值。
    /// 所有需要整体重设输入框的地方都走这里，免得 textarea 和 `state.input` 走岔。
    pub fn prepared_input(&self) -> Result<crate::types::UserInput, String> {
        let mut input =
            super::prepare_user_input(&self.textarea.lines().join("\n"), &self.paste_segments)?;
        input.intent = self.input_intent;
        Ok(input)
    }

    pub fn save_input_history(&self) {
        if let Some(path) = &self.command_history_path {
            crate::core::config::history_store::save_history_to(path, &self.command_history);
        }
    }

    /// 整体恢复结构化输入，重建编辑历史，旧 undo 不能重新引入命令资格。
    pub fn set_user_input(&mut self, input: crate::types::UserInput) {
        self.set_input_text(&input.text);
        self.input_intent = input.intent;
        crate::ui::events::clipboard_paste::restore_image_attachments(self, input.images);
        self.input = self.textarea.lines().join("\n");
        self.input_line_count = self.textarea.lines().len();
    }

    pub fn set_input_text(&mut self, text: &str) {
        self.input_intent = crate::types::InputIntent::CommandEligible;
        let mut textarea = TextArea::default();
        textarea.set_placeholder_text(crate::ui::utils::text::input_placeholder_text());
        textarea.set_cursor_line_style(ratatui::style::Style::default());
        textarea.set_cursor_render_mode(tui_textarea::CursorRenderMode::Hidden);
        textarea.set_wrap_mode(tui_textarea::WrapMode::WordOrGlyph);
        if !text.is_empty() {
            textarea.insert_str(text);
        }
        self.textarea = textarea;
        self.sync_theme_styles();
        self.input = text.to_string();
        self.input_line_count = text.lines().count().max(1);
        self.input_folded = false;
        self.paste_segments.clear();
    }

    /// Clear saved draft
    pub fn clear_draft(&self) {
        if self.draft_restore_blocked {
            return;
        }
        if let Some(ref path) = self.draft_path {
            let _ = std::fs::remove_file(path);
        }
    }

    fn with_git_info(git_info: Option<(String, String)>) -> Self {
        let (git_branch, git_status) = git_info
            .map(|(b, s)| (Some(b), Some(s)))
            .unwrap_or((None, None));
        let transcript_enabled = crate::ui::utils::transcript::transcript_enabled_from_env();
        let transcript_path = if transcript_enabled {
            crate::ui::utils::transcript::resolve_transcript_path()
        } else {
            None
        };

        let mut textarea = TextArea::default();
        textarea.set_placeholder_text(crate::ui::utils::text::input_placeholder_text());
        // Remove underline from cursor line
        textarea.set_cursor_line_style(ratatui::style::Style::default());
        // 光标由 render_input 交给终端绘制，不在文本缓冲中反色。
        textarea.set_cursor_render_mode(tui_textarea::CursorRenderMode::Hidden);
        textarea.set_wrap_mode(tui_textarea::WrapMode::WordOrGlyph);

        // 抬头占位条目：渲染走 ui::components::welcome_header（从 state 现算，
        // 见 message_render 里的 `is_welcome` 分支），所以 content 只是兜底文案，
        // 界面上并不显示；其余消费者一律按 is_welcome 跳过它。
        let welcome_entry = ChatEntry {
            entry_type: crate::types::ChatEntryType::Assistant,
            content: crate::core::i18n::t1("ui.welcome.message"),
            is_welcome: true,
            ..ChatEntry::new(crate::types::ChatEntryType::Assistant, String::new())
        };

        let mut state = Self {
            chat_history: vec![welcome_entry],
            input: String::new(),
            input_line_count: 1, // textarea always has at least 1 line [""]
            textarea,
            scroll: 0,
            total_rendered_lines: 0,
            saved_main_view_state: None,
            pending_teammate_handoff_scroll: false,
            chat_list_state: ListState::default(),
            chat_scrollbar_state: ScrollbarState::default(),
            expanded_tool_call_ids: HashSet::new(),
            expanded_thinking_indices: HashSet::new(),
            thinking_manual_override: HashMap::new(),
            complete_task_message_ids: HashSet::new(),
            auto_continued_message_ids: HashSet::new(),
            pending_user_messages: VecDeque::new(),
            pending_subagent_input: None,
            pending_subagent_resume: None,
            closed_subagent_tasks: std::collections::HashSet::new(),
            subagent_input_target: None,
            pending_loop_tasks: Default::default(),
            input_intent: crate::types::InputIntent::CommandEligible,
            stashed_prompt: None,
            command_history_path: crate::core::config::history_store::history_file(),
            steered_user_messages: Vec::new(),
            // ============ Command History ============
            command_history: crate::core::config::history_store::load_history(),
            history_index: None,
            history_input_snapshot: None,
            // ==========================================
            tool_started_at: HashMap::new(),
            tool_call_args_cache: HashMap::new(),
            tool_call_message_ids: HashMap::new(),
            tool_call_transcript_written: HashSet::new(),
            transcript_enabled: transcript_enabled && transcript_path.is_some(),
            transcript_path,
            transcript_run_id: format!(
                "run-{}-{}",
                chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ"),
                std::process::id()
            ),
            transcript_seq: 0,
            last_chat_area: None,
            last_input_area: None,
            last_bg_selector_area: None,
            last_item_heights: Vec::new(),
            show_command_hints: false,
            command_hints: Vec::new(),
            selected_hint: 0,
            plugin_commands: Default::default(),
            show_mention_hints: false,
            mention_hints: Vec::new(),
            selected_mention_hint: 0,
            mention_search: Default::default(),
            preview_visible: false,
            preview_scroll_state: PreviewScrollState::default(),
            preview_last_entry_idx: None,
            is_processing: false,
            is_streaming: false,
            processing_started_at: None,
            compaction_started_at: None,
            model_wait_started_at: None,
            cancelling_since: None,
            processing_time_secs: 0,
            token_count: 0,
            turn_tokens: 0,
            total_cost: 0.0,
            response_costs: HashMap::new(),
            unpriced_models: Vec::new(),
            response_models: HashMap::new(),
            session_started_at: Instant::now(),
            last_token_time: None,
            thinking_started_at: None,
            thinking_finished: None,
            current_status_line: None,
            active_retry_status: None,
            available_models: Vec::new(),
            available_models_info: Vec::new(),
            model_provider_map: std::collections::HashMap::new(),
            current_model: String::new(),
            current_model_supports_thinking: None,
            current_provider_id: None,
            subagent_model_settings: Default::default(),
            subagent_model_settings_provider_id: None,
            subagent_model_notice: None,
            last_turn_failed: false,
            pending_confirmation: None,
            pending_model_change: None,
            pending_model_provider: None,
            pending_provider_selected_model: None,
            waive_next_model_confirmation: false,
            pending_palette_action: None,
            quick_menu_origin_palette: false,
            quick_menu_back: None,
            show_help: false,
            help_scroll: 0,
            last_help_terminal_height: 0,
            auto_follow: true,
            last_chat_height: 0,
            last_max_scroll: 0,
            next_message_id: 1,
            stream_targets: HashMap::new(),
            message_start_indices: HashMap::new(),
            active_message_id: None,
            awaiting_models: false,
            awaiting_models_since: None,
            models_listed_at: None,
            models_list_age_at_set: 0,
            mcp_ready: false,
            auto_continue_enabled: false,
            auto_continue_remaining: 0,
            approval_mode: crate::types::ApprovalMode::Default,
            thinking_effort: crate::types::ThinkingEffort::default(),
            next_runtime_settings_revision: 1,
            requested_runtime_settings: None,
            pending_runtime_settings: VecDeque::new(),
            confirmed_runtime_settings: None,
            last_runtime_settings_ack: None,
            runtime_settings_persistence: None,
            welcome_header_fingerprint: None,
            extra_working_dirs: Vec::new(),
            fast_mode: false,
            network_offline: false,
            break_cache_next: false,
            fast_mode_prev_model: None,
            pending_fast_mode_transition: None,
            poor_mode: false,
            proactive_preference: true,
            advisor_mode: false,
            context_window_override: None,
            pending_tool_calls: None,
            pending_message_id: None,
            pending_confirmation_entry_idx: None,
            pending_confirmation_choice: 0,
            is_awaiting_confirmation: false,
            pending_tool_call_id: None,
            pending_confirmation_originating_id: None,
            pending_question_selections: Vec::new(),
            pending_other_input: String::new(),
            pending_question_other_focused: false,
            pending_question_index: 0,
            pending_question_answers: Vec::new(),
            pending_question_drafts: Vec::new(),
            pending_question_scroll: 0,
            confirmation_feedback_mode: false,
            pending_confirmation_feedback: String::new(),
            pending_confirmation_queue: VecDeque::new(),
            cancelled_confirmation_ids: HashSet::new(),
            last_confirmation_message_id: None,
            text_selection: TextSelection::new(),
            chat_search: ChatSearchState::default(),
            copy_status: None,
            git_branch,
            git_status,
            au2_compressed: false,
            token_usage: None,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            cache_warning_shown: HashSet::new(),
            rendered_cache: HashMap::new(),
            virtual_list: VirtualList::new(),
            last_terminal_width: 0,
            rendered_theme: None,
            last_rendered_stream_key: HashMap::new(),
            document_cache: None,
            teammate_view_cache: Default::default(),
            typewriter: crate::ui::state::typewriter::TypewriterState::new(),
            modal_stack: Vec::new(),
            mcp_modal_servers: Vec::new(),
            mcp_modal_index: 0,
            mcp_modal_menu_index: 0,
            mcp_modal_tools: Vec::new(),
            mcp_modal_loading: false,
            mcp_modal_error: None,
            mcp_modal_action_msg: None,
            market_entries: Vec::new(),
            market_index: 0,
            market_query: String::new(),
            market_loading: false,
            market_message: None,
            market_confirm: None,
            market_installed_names: std::collections::HashSet::new(),
            market_enabled_map: std::collections::HashMap::new(),
            market_plugin_names: std::collections::HashSet::new(),
            plugin_discover: Vec::new(),
            plugin_installed: Vec::new(),
            plugin_marketplaces: Vec::new(),
            plugin_marketplace_counts: std::collections::HashMap::new(),
            plugin_errors: Vec::new(),
            plugin_errors_hint: None,
            plugin_index: 0,
            plugin_search: String::new(),
            plugin_selected: std::collections::HashSet::new(),
            plugin_detail: None,
            plugin_batch_total: 0,
            plugin_batch_done: 0,
            plugin_loading: false,
            plugin_op_pending: false,
            plugin_message: None,
            plugin_confirm: None,
            selected_palette_index: 0,
            palette_mode: crate::ui::state::palette::PaletteMode::Main,
            palette_history: Vec::new(),
            palette_filter: String::new(),
            palette_visible_rows: 0,
            palette_area: None,
            palette_row_to_item: Vec::new(),
            show_provider_menu: false,
            selected_provider_index: 0,
            show_session_menu: false,
            selected_session_index: 0,
            available_sessions: Vec::new(),
            session_picker: None,
            input_modal_title: String::new(),
            input_modal_prompt: String::new(),
            input_modal_value: String::new(),
            modal_textarea: TextArea::default(),
            input_context: None,
            configured_providers: Vec::new(),
            keyless_providers: Vec::new(),
            agent_team_snapshot: None,
            provider_form: crate::ui::state::palette::ProviderFormState::new(),
            task_panel: crate::ui::components::task_panel::TaskPanel::new(),
            paste_in_progress: false,
            paste_end_time: None,
            input_folded: false,
            paste_segments: Vec::new(),
            pending_clipboard_read: None,
            should_exit: false,
            last_ctrl_c: None,
            pending_chord: None,
            key_probe_until: None,
            last_esc_at: None,
            show_permission_explanation: false,
            show_permission_debug: false,
            ui_verbose: false,
            kill_ring: std::collections::VecDeque::new(),
            kill_ring_pos: None,
            streaming_height_floor: std::collections::HashMap::new(),
            last_yank_len: 0,
            sandbox_enabled: false,
            sandbox_session: None,
            animation_tick: 0,
            scroll_velocity: 0.0,
            last_scroll_time: None,
            current_tool_name: None,
            active_session_id: None,
            pending_session_restore: None,
            session_schedules: Default::default(),
            current_session_title: None,
            permission_rules: crate::core::permission_rules::PermissionRuleEngine::new(),
            feature_flags: FeatureFlags::new(),
            proactive_suggestions: crate::core::proactive::ProactiveSuggestions::new(),
            tools_used: Vec::new(),
            remote_settings: crate::core::remote_settings::RemoteSettings::new(),
            voice_config: crate::core::voice::VoiceConfig::default(),
            notifications: crate::core::notifications::NotificationManager::new(),
            theme_manager: crate::ui::themes::ThemeManager::new(),
            mdm: crate::core::mdm::MdmManager::new(),
            structure_index: None,
            // ============ Highlight/Dialog States ============
            global_search_state: crate::ui::components::highlight::search::GlobalSearchState::new(),
            next_global_search_request_id: 1,
            quick_open_state: crate::ui::components::highlight::quick_open::QuickOpenState::new(),
            history_search_state:
                crate::ui::components::highlight::history::HistorySearchState::new(),
            selected_theme_index: 0,
            theme_picker_prev: None,
            usage_stats: crate::ui::components::highlight::stats::UsageStats::default(),
            export_state: crate::ui::components::highlight::export::ExportState::new(),
            compression_state:
                crate::ui::components::highlight::compression::CompressionState::default(),
            // ============ New Feature States ============
            context_breakdown:
                crate::ui::components::highlight::context_viz::TokenBreakdown::default(),
            log_selector_state: crate::ui::components::log_selector::LogSelectorState::default(),
            diff_preview_scroll: 0,
            pending_model_confirmation: false,
            last_code_block_content: None,
            vim_enabled: false,
            vim_state: crate::ui::vim::VimState::new(),
            mouse_capture_enabled: !crate::ui::utils::term_recovery::mouse_capture_disabled_by_env(
            ),
            settings_selected_index: 0,
            show_scroll_to_bottom: false,
            show_clear_confirmation: false,
            pending_clear_name: None,
            colorblind_mode: false,
            toast_queue: VecDeque::new(),
            send_animation_since: None,
            draft_path: resolve_draft_path(),
            draft_restore_blocked: false,
            request_clear_screen: false,
            show_paste_confirmation: false,
            pending_paste: None,
            // ============ Agent 任务追踪 ============
            active_agent_tasks: HashMap::new(),
            subagent_last_update: HashMap::new(),
            stale_subagent_tasks: HashSet::new(),
            agent_group_id: None,
            viewing_agent_task_id: None,
            bg_agent_selection: None,
            is_transcript_mode: false,
            // ========================================
        };
        state.sync_theme_styles();
        state
    }

    /// 分配单调 UI revision，并记录请求意图；active 值必须等 worker acknowledgement。
    pub fn begin_runtime_settings_update(
        &mut self,
        model: Option<crate::runtime::messages::RuntimeModelSelection>,
        context_window: Option<crate::core::context_policy::ContextWindowSelection>,
        thinking_effort: Option<crate::types::ThinkingEffort>,
    ) -> crate::runtime::messages::RuntimeSettingsMutation {
        self.begin_runtime_settings_update_with_persistence(
            model,
            context_window,
            thinking_effort,
            crate::runtime::messages::RuntimeSettingsPersistencePolicy::Persistent,
        )
    }

    /// 记录带明确持久化语义的 runtime mutation。会话级变更同样必须占用 revision，
    /// 以保留流式回合结束后的 FIFO 顺序，但不能让 UI 误报设置文件正在写入。
    pub fn begin_runtime_settings_update_with_persistence(
        &mut self,
        model: Option<crate::runtime::messages::RuntimeModelSelection>,
        context_window: Option<crate::core::context_policy::ContextWindowSelection>,
        thinking_effort: Option<crate::types::ThinkingEffort>,
        persistence: crate::runtime::messages::RuntimeSettingsPersistencePolicy,
    ) -> crate::runtime::messages::RuntimeSettingsMutation {
        let ui_revision = self.next_runtime_settings_revision;
        self.next_runtime_settings_revision = self.next_runtime_settings_revision.saturating_add(1);
        let mutation = crate::runtime::messages::RuntimeSettingsMutation {
            ui_revision,
            persistence,
            model,
            context_window,
            thinking_effort,
        };
        let mut requested = self
            .requested_runtime_settings
            .clone()
            .or_else(|| {
                self.confirmed_runtime_settings
                    .as_ref()
                    .map(|snapshot| snapshot.requested.clone())
            })
            .unwrap_or_else(|| crate::runtime::messages::RequestedRuntimeSettings {
                model: crate::runtime::messages::RuntimeModelSelection {
                    model: self.current_model.clone(),
                    provider_id: self.current_provider_id.clone(),
                },
                context_window: self
                    .context_window_override
                    .map(crate::core::context_policy::ContextWindowSelection::Fixed)
                    .unwrap_or_default(),
                thinking_effort: self.thinking_effort.clone(),
            });
        if let Some(model) = mutation.model.clone() {
            requested.model = model;
        }
        if let Some(context_window) = mutation.context_window {
            requested.context_window = context_window;
        }
        if let Some(thinking_effort) = mutation.thinking_effort.clone() {
            requested.thinking_effort = thinking_effort;
        }
        self.requested_runtime_settings = Some(requested);
        self.pending_runtime_settings.push_back(mutation.clone());
        mutation
    }

    /// 移除尚未送达 worker 的 mutation，并从已确认状态重建剩余请求意图。
    /// 不能只删队列：否则 channel 已关闭时 UI 仍会展示一个从未被 worker 接收的请求。
    pub fn discard_runtime_settings_update(&mut self, ui_revision: u64) {
        let previous_len = self.pending_runtime_settings.len();
        self.pending_runtime_settings
            .retain(|pending| pending.ui_revision != ui_revision);
        if self.pending_runtime_settings.len() == previous_len {
            return;
        }

        let fallback_requested = crate::runtime::messages::RequestedRuntimeSettings {
            model: crate::runtime::messages::RuntimeModelSelection {
                model: self.current_model.clone(),
                provider_id: self.current_provider_id.clone(),
            },
            context_window: self
                .context_window_override
                .map(crate::core::context_policy::ContextWindowSelection::Fixed)
                .unwrap_or_default(),
            thinking_effort: self.thinking_effort.clone(),
        };
        let mut requested = self
            .confirmed_runtime_settings
            .as_ref()
            .map(|snapshot| snapshot.requested.clone());
        for mutation in &self.pending_runtime_settings {
            let requested = requested.get_or_insert_with(|| fallback_requested.clone());
            if let Some(model) = mutation.model.clone() {
                requested.model = model;
            }
            if let Some(context_window) = mutation.context_window {
                requested.context_window = context_window;
            }
            if let Some(thinking_effort) = mutation.thinking_effort.clone() {
                requested.thinking_effort = thinking_effort;
            }
        }
        self.requested_runtime_settings = requested;
    }

    /// 主题更新属于状态更新阶段，不在绘制期间重设输入控件。
    pub(crate) fn sync_theme_styles(&mut self) {
        use ratatui::style::Style;
        let theme = self.theme_manager.current();
        for textarea in [&mut self.textarea, &mut self.modal_textarea] {
            textarea.set_style(Style::default().fg(theme.input_fg).bg(theme.input_bg));
            textarea
                .set_selection_style(Style::default().fg(theme.foreground).bg(theme.selection_bg));
            textarea.set_placeholder_style(theme.subtle_style());
        }
        self.modal_textarea
            .set_block(crate::ui::state::modal::modal_textarea_block(theme));
    }

    pub(crate) fn set_theme(&mut self, name: &str) -> bool {
        if !self.theme_manager.set_theme(name) {
            return false;
        }
        self.sync_theme_styles();
        true
    }

    pub(crate) fn next_theme(&mut self) {
        self.theme_manager.next_theme();
        self.sync_theme_styles();
    }

    /// 仅失效布局和绘制缓存，保留已经揭示的正文进度。
    pub fn invalidate_render_cache(&mut self) {
        self.rendered_cache.clear();
        self.last_rendered_stream_key.clear();
        self.streaming_height_floor.clear();
        self.document_cache = None;
        self.teammate_view_cache.clear();
        self.virtual_list.mark_all_dirty();
    }

    /// 替换会话历史时同时清除旧条目绑定的打字机进度。
    pub fn clear_cache(&mut self) {
        self.invalidate_render_cache();
        self.typewriter.reset();
    }

    /// 会话整体重置（`/clear`、恢复检查点、会话恢复）时清空子代理相关状态。
    ///
    /// 子代理任务表按 task_id 累积，若不清理，旧任务的卡片下标会指向新历史中
    /// 不存在的条目，选择器也会继续列出上一个会话的代理。旧任务仍在后台运行时
    /// 还会继续发进度；把它们记入 `closed_subagent_tasks`，让后续更新在入口处
    /// 被丢弃，避免旧任务的新会话里重新建卡。
    pub fn clear_subagent_state(&mut self) {
        for task_id in self.active_agent_tasks.keys() {
            self.closed_subagent_tasks.insert(task_id.clone());
        }
        self.exit_teammate_view();
        self.bg_agent_selection = None;
        self.active_agent_tasks.clear();
        self.subagent_last_update.clear();
        self.stale_subagent_tasks.clear();
        self.teammate_view_cache.clear();
        self.invalidate_render_cache();
    }

    /// 会话切换时立即同步任务隔离键，不等待下一次 1Hz tick。
    /// None 表示开始全新会话，必须分配新键，不能复用上一份清单。
    pub fn set_active_session_id(&mut self, session_id: Option<String>) {
        crate::core::tasks::manager::TaskManager::set_current_session_id(session_id.as_deref());
        self.active_session_id = session_id;
        self.task_panel.cancel_edit();
        self.task_panel.reload();
    }

    /// 推进任务面板的时间相关状态：磁盘自愈、自动显隐、完成后 5 秒收起计时。
    ///
    /// **由事件循环的周期节拍调用，不在渲染里。** 此前这段在 `render_page` 开头，
    /// 于是每帧一次 `current_dir()` + `fs::metadata`（流式时 30 次/秒），而且
    /// 显隐判定会在绘制过程中改 `is_visible` —— 「画没画过」变成了状态的一部分。
    ///
    /// 1Hz 足够：清单变更是 TodoWrite 驱动的，收起计时本身也是秒级。
    pub fn tick_task_panel(&mut self) {
        // 先自愈：磁盘清单比内存新（TodoWrite 被打断、别的进程改了文件等没人
        // 通知面板的路径）就 reload，下面的显隐判定才基于最新数据。
        self.task_panel.reload_if_stale();
        self.task_panel.auto_show_if_needed();
        // is_processing 在 agent 收到 Done 时回落 false（stream.rs）——残留
        // in_progress 的清单在 agent 停下后才能开始 5 秒收起计时
        self.task_panel.check_auto_hide(self.is_processing);
    }

    /// 后台子代理失联兜底：长时间没有进度更新的运行中任务标记为「可能已失联」。
    ///
    /// 终态通知可能因通道关闭而丢失（见 `progress.rs` 的 UI_SINK 说明），
    /// 任务会永久停在 Running。这里按最后更新时间判定，只改界面提示，
    /// 不伪造终态；关闭仍走已有的 `c` 键（`CloseBackgroundAgent`）。
    ///
    /// 返回 `true` 表示标记集合有变化，调用方应重绘。
    pub fn tick_subagent_liveness(&mut self) -> bool {
        let limit = Self::subagent_stall_limit();
        let now = Instant::now();
        let mut changed = false;
        // 已不在任务表里的 ID 清掉，避免集合无限增长。
        self.subagent_last_update
            .retain(|id, _| self.active_agent_tasks.contains_key(id));
        self.stale_subagent_tasks
            .retain(|id| self.active_agent_tasks.contains_key(id));
        for info in self.active_agent_tasks.values() {
            let running = info.is_async
                && matches!(
                    info.status,
                    crate::types::AgentTaskStatus::Running
                        | crate::types::AgentTaskStatus::Background
                );
            let last = self
                .subagent_last_update
                .get(&info.task_id)
                .copied()
                .unwrap_or(info.started_at);
            let stale = running && now.duration_since(last).as_secs() > limit;
            let was_stale = self.stale_subagent_tasks.contains(&info.task_id);
            if stale && !was_stale {
                self.stale_subagent_tasks.insert(info.task_id.clone());
                changed = true;
            } else if !stale && was_stale {
                self.stale_subagent_tasks.remove(&info.task_id);
                changed = true;
            }
        }
        changed
    }

    /// 后台子代理多久没有进度更新就判为「可能已失联」（秒）。
    ///
    /// 复用 `STAR_UI_STALL_SECS`，与主回合的停滞判定保持同一口径；默认 10 分钟。
    fn subagent_stall_limit() -> u64 {
        std::env::var("STAR_UI_STALL_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(600)
    }

    /// 处理独立入队回执并清掉过期 toast。
    ///
    /// 此前这一步在 `render_toasts` 里：绘制过程中删队列元素，意味着「画没画过」
    /// 会改变状态。现在与任务面板一起挂在事件循环的 1Hz 节拍上。
    pub fn expire_toasts(&mut self) {
        // 复用事件循环的 1Hz 节拍；父代理忙碌或没有后续按键时也能收回执。
        crate::ui::app::logic::poll_subagent_input_ack(self);
        let now = std::time::Instant::now();
        self.toast_queue
            .retain(|t| now.duration_since(t.created_at).as_secs() < t.duration_secs);
    }

    /// 思考阶段结束：把进行中的计时器结算成「结束后回顾」状态。
    ///
    /// Spinner 的 `thought for Xs`：思考结束后回顾标签继续
    /// 驻留 2 秒再随 spinner 行消失，而不是思考一结束就瞬间蒸发。
    pub fn end_thinking(&mut self) {
        if let Some(started) = self.thinking_started_at.take() {
            let secs = started.elapsed().as_secs();
            self.thinking_finished = Some((secs, Instant::now()));
        }
    }

    /// 思考块是否展开 —— **唯一的判定入口**。
    ///
    /// 优先级（从高到低）：
    /// 1. transcript 模式：整轮原始输出摊开，所有思考块都展开；
    /// 2. 用户手动干预过：用户说什么就是什么，自动化不许改；
    /// 3. 其余：默认收起成一行收据，流式中由渲染层补一行最新进展。
    pub fn is_thinking_expanded(&self, entry_idx: usize, _is_streaming: bool) -> bool {
        if self.is_transcript_mode {
            return true;
        }
        if let Some(&manual) = self.thinking_manual_override.get(&entry_idx) {
            return manual;
        }
        self.expanded_thinking_indices.contains(&entry_idx)
    }

    /// 折叠态是否显示一行流式摘要。
    ///
    /// 摘要只用于当前正在生成的块；用户明确收起后尊重其选择。完整思考正文
    /// 仍由 [`Self::is_thinking_expanded`] 控制，避免每个增量都把整屏撑开。
    pub fn shows_thinking_preview(&self, entry_idx: usize, is_streaming: bool) -> bool {
        is_streaming
            && !self.is_thinking_expanded(entry_idx, is_streaming)
            && self.thinking_manual_override.get(&entry_idx) != Some(&false)
    }

    /// 用户手动切换某个思考块的展开状态。
    ///
    /// 记录进 `thinking_manual_override` 后，流式增量不会改写用户的展开或
    /// 收起选择 —— 除非整轮 transcript 模式把它强制摊开（那是"看全部原始
    /// 输出"，语义上高于单块偏好）。
    pub fn toggle_thinking_expansion(&mut self, entry_idx: usize) -> bool {
        let is_streaming = self
            .chat_history
            .get(entry_idx)
            .map(|entry| entry.is_streaming == Some(true))
            .unwrap_or(false);
        let currently_expanded = self.is_thinking_expanded(entry_idx, is_streaming);
        if currently_expanded {
            self.expanded_thinking_indices.remove(&entry_idx);
            self.thinking_manual_override.insert(entry_idx, false);
        } else {
            self.expanded_thinking_indices.insert(entry_idx);
            self.thinking_manual_override.insert(entry_idx, true);
        }
        // 只失效被切换的这一条：其余条目的渲染缓存与文档里已排好的行都保留，
        // 下一帧只重渲染它自己再拼回文档。以前这里清空全部缓存，长会话里点一下
        // 就要在 UI 线程同步重算整份会话（实测卡 5–15 秒）。
        self.rendered_cache.remove(&entry_idx);
        self.virtual_list.mark_dirty(entry_idx);
        // 用户折叠是明确的布局意图：流式高度下限随之作废，不许把折叠后的
        // 结尾垫回展开时刻的高度。
        self.streaming_height_floor.remove(&entry_idx);
        currently_expanded
    }

    /// 切换 transcript（verbose 输出）模式，返回切换后的状态。
    ///
    /// `app:toggleTranscript`：transcript 视图是「把这一轮的全部原始
    /// 输出摊开」，所以 thinking 块随之展开／收起，而不是再占用一个独立快捷键。
    /// Ctrl+O 与 `/tui transcript` 共用这里，保证两条入口行为一致。
    ///
    /// 切换后只让真正受 transcript 影响的条目失效（见
    /// `chat_history::transcript_mode_affected_entries`）：普通消息、无关工具块
    /// 的 `rendered_cache` 原样保留，文档层仍按既有逻辑整份重拼，但未受影响
    /// 的条目直接复用缓存行，不再在 UI 线程把整个会话重渲染一遍。
    pub fn toggle_transcript_mode(&mut self) -> bool {
        let was_transcript = self.is_transcript_mode;
        let expanded_before = self.expanded_thinking_indices.clone();
        self.is_transcript_mode = !self.is_transcript_mode;
        if self.is_transcript_mode {
            for (idx, entry) in self.chat_history.iter().enumerate() {
                if entry
                    .reasoning_content
                    .as_ref()
                    .is_some_and(|r| !r.is_empty())
                {
                    self.expanded_thinking_indices.insert(idx);
                }
            }
        } else {
            // 关掉 transcript 时不能把"用户手动展开的块"一起收掉 ——
            // transcript 是"看全部原始输出"，关掉它不等于取消用户对某一块的
            // 展开偏好。手动覆盖过的块保留原状。
            self.expanded_thinking_indices
                .retain(|idx| self.thinking_manual_override.get(idx) == Some(&true));
        }
        // 思考块展开态发生变化的条目（含流式预览开关）。
        let mut expanded_changed: Vec<usize> = self
            .expanded_thinking_indices
            .symmetric_difference(&expanded_before)
            .copied()
            .collect();
        expanded_changed.sort_unstable();
        let affected = crate::ui::components::chat_history::transcript_mode_affected_entries(
            self,
            was_transcript,
            &expanded_changed,
        );
        for idx in affected {
            self.rendered_cache.remove(&idx);
            self.virtual_list.mark_dirty(idx);
            // 展开态变化后，流式高度下限随之作废，避免折叠后的高度被垫回展开时刻。
            self.streaming_height_floor.remove(&idx);
        }
        // 文档缓存的 key 已含 transcript_mode，下一帧必然重拼；保留缓存对象，
        // 让未受影响条目继续复用 rendered_cache，而不是整份重新渲染。
        self.is_transcript_mode
    }

    // ── 后台代理选择器（对标 background agent selector）──────────────────

    /// 选择器保留运行/暂停代理和未关闭的失败交接，支持直接定位组内失败成员。
    ///
    /// 同步子代理、成功和无交接的终态仍只在聊天历史展示；失败入口不挤掉活跃代理。
    /// 按启动时间排序以避免 HashMap 的迭代顺序导致选中行跳动。
    pub fn background_agent_rows(&self) -> Vec<&AgentTaskInfo> {
        let mut rows: Vec<&AgentTaskInfo> = self
            .active_agent_tasks
            .values()
            .filter(|t| {
                t.is_async
                    && !self.closed_subagent_tasks.contains(&t.task_id)
                    && (matches!(
                        t.status,
                        crate::types::AgentTaskStatus::Running
                            | crate::types::AgentTaskStatus::Background
                            | crate::types::AgentTaskStatus::Paused
                    ) || (t.status == crate::types::AgentTaskStatus::Failed
                        && t.agent_type != "BashTask"
                        && t.handoff_summary
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())))
            })
            .collect();
        rows.sort_by_key(|t| t.started_at);
        while rows.len() > MAX_BG_AGENT_ROWS {
            // 超出既有上限时先收起最老的失败交接，不让终态历史挤掉运行/暂停入口。
            let oldest = rows
                .iter()
                .position(|t| t.status == crate::types::AgentTaskStatus::Failed)
                .unwrap_or(0);
            rows.remove(oldest);
        }
        rows
    }

    /// 详情输入仅让位给显式弹窗、确认和导航焦点；父工具审批不能截走子正文。
    pub(crate) fn subagent_input_focused(&self) -> bool {
        self.viewing_agent_task_id.is_some()
            && matches!(
                self.top_modal(),
                None | Some(crate::ui::state::modal::Modal::PermissionConfirm)
            )
            && !self.show_help
            && !self.chat_search.active
            && !self.show_clear_confirmation
            && !self.show_paste_confirmation
            && !self.pending_model_confirmation
            && !self.show_provider_menu
            && !self.show_session_menu
            && self.bg_agent_selection.is_none()
            && !self.task_panel.is_editing()
    }

    /// 进入某个后台代理的详情视图（对标 `enterTeammateView`）。
    ///
    /// 只改 `viewing_agent_task_id`，**不动** `bg_agent_selection` —— 选择器的焦点要留在
    /// 原行上，用户才能连着 ↑/↓ 翻看下一个 agent。
    pub fn enter_teammate_view(&mut self, task_id: &str) {
        if self.viewing_agent_task_id.as_deref() == Some(task_id) {
            return;
        }
        // 剪贴板结果属于发起时的输入目标；切换详情后不能沿用旧目标的读取。
        if self.pending_clipboard_read.take().is_some() {
            self.paste_in_progress = false;
            self.paste_end_time = Some(Instant::now());
        }
        if self.viewing_agent_task_id.is_none() {
            self.saved_main_view_state = Some((
                self.scroll,
                self.auto_follow,
                self.total_rendered_lines,
                self.show_scroll_to_bottom,
            ));
        }
        // 选择器进入详情从任务说明开始，不能继承主会话或上一详情的滚动坐标。
        self.scroll = 0;
        self.auto_follow = false;
        self.total_rendered_lines = 0;
        self.show_scroll_to_bottom = false;
        self.pending_teammate_handoff_scroll = false;
        self.viewing_agent_task_id = Some(task_id.to_string());
        if self.subagent_input_target.is_none() && !self.input.is_empty() {
            self.subagent_input_target = Some(task_id.to_string());
        }
        // 详情文档拥有独立下标和布局 key；切换不丢弃主会话或其他任务的缓存。
        // 清掉旧坐标选区，防止切换后高亮/复制落到另一份文档。
        self.text_selection = TextSelection::new();
    }

    /// 退出详情视图，回到主会话（对标 `exitTeammateView`）。
    pub fn exit_teammate_view(&mut self) {
        if self.viewing_agent_task_id.take().is_some() {
            if self.pending_clipboard_read.take().is_some() {
                self.paste_in_progress = false;
                self.paste_end_time = Some(Instant::now());
            }
            self.text_selection = TextSelection::new();
            self.pending_teammate_handoff_scroll = false;
            if let Some((scroll, auto_follow, total, show_indicator)) =
                self.saved_main_view_state.take()
            {
                self.scroll = scroll;
                self.auto_follow = auto_follow;
                self.total_rendered_lines = total;
                self.show_scroll_to_bottom = show_indicator;
            }
        }
    }

    /// 点击 AgentTask / AgentGroup 条目打开详情视图。
    ///
    /// 分组优先打开仍在运行/暂停的成员；若组内全是已结束成员（成功、失败、Max turns、取消），
    /// 打开第一个可查看的后台子代理记录，让用户能直接读到部分成果与交接报告。
    /// 返回 true 表示视图已切换。
    pub fn open_agent_view_from_entry(&mut self, entry_idx: usize) -> bool {
        let Some(entry) = self.chat_history.get(entry_idx) else {
            return false;
        };
        let ids: Vec<String> = match (&entry.entry_type, entry.agent_task_ids.as_ref()) {
            (ChatEntryType::AgentGroup, Some(ids)) => ids.clone(),
            (ChatEntryType::AgentTask, _) => entry.agent_task_id.clone().into_iter().collect(),
            _ => return false,
        };
        let is_openable =
            |t: &AgentTaskInfo| t.is_async && t.status != crate::types::AgentTaskStatus::Rejected;
        let target = ids
            .iter()
            .filter_map(|id| self.active_agent_tasks.get(id))
            .find(|t| {
                is_openable(t)
                    && matches!(
                        t.status,
                        crate::types::AgentTaskStatus::Running
                            | crate::types::AgentTaskStatus::Background
                    )
            })
            .or_else(|| {
                ids.iter()
                    .filter_map(|id| self.active_agent_tasks.get(id))
                    .find(|t| is_openable(t))
            })
            .map(|t| t.task_id.clone());
        match target {
            Some(task_id) => {
                self.enter_teammate_view(&task_id);
                // 报告锚点由首帧真实宽度换算，避免窄/宽视口复用旧布局的行号。
                self.pending_teammate_handoff_scroll =
                    self.active_agent_tasks.get(&task_id).is_some_and(|info| {
                        !matches!(
                            info.status,
                            crate::types::AgentTaskStatus::Running
                                | crate::types::AgentTaskStatus::Background
                        ) && info
                            .handoff_summary
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                    });
                true
            }
            None => false,
        }
    }

    /// 选区里的纯文本。
    ///
    /// 换算逻辑在 `ui::selection`（与高亮共用一套列宽口径）；这里只负责
    /// "这个条目的渲染行从哪来"。
    pub fn get_selected_text(&self) -> Option<String> {
        let range = crate::ui::selection::SelectionRange::resolve(&self.text_selection)?;
        crate::ui::selection::selected_text(&range, |entry_idx| {
            crate::ui::selection::entry_rendered_lines(self, entry_idx)
        })
    }

    /// 某个工具块当前是展开还是折叠。
    ///
    /// 折叠状态存的是"与默认值相反的翻转位"（`expanded_tool_call_ids`）：
    /// 非编辑类工具（Read/Grep/…）默认**折叠**，编辑类工具（Edit/Write/…）默认
    /// **展开**。这段判断以前在 `tool_render.rs` 里就地算，现在收在这里，读写
    /// 两端同一份。
    ///
    /// 问的是**工具正文**的状态，不是某条 entry 的状态：一次工具调用在历史里
    /// 是两条 entry —— 工具头（ToolCall）和工具体（ToolResult）—— 共享同一个
    /// `tool_call.id` 和同一个翻转位。以前这里按 entry 类型给不同的默认值，
    /// 于是同一个工具的头和身会给出**相反**的答案，拿头部问"正文展开着吗"
    /// 得到的结论是反的。
    pub fn is_tool_expanded(&self, entry: &ChatEntry) -> bool {
        let Some(tc) = entry.tool_call.as_ref() else {
            return true;
        };
        // 走统一归一，避免别名漏判（对标 constants::is_edit_tool_name）
        let is_edit_tool =
            crate::core::tools::constants::is_edit_tool_name(tc.function.name.as_str())
                || crate::core::tools::constants::resolve_registered_tool_name(&tc.function.name)
                    == "TodoWrite";
        is_edit_tool ^ self.expanded_tool_call_ids.contains(&tc.id)
    }

    /// 某个工具块里「工具头」那条 entry 的下标。
    ///
    /// 一个工具块在 `chat_history` 里是两条 entry：工具头（ToolCall）和
    /// 工具体（ToolResult）。收起后要把视口锚回工具头，而工具体可能排在
    /// 很远的地方（确认卡走的是"追加到末尾"那条分支），所以按 `tool_call.id`
    /// 找，而不是按相邻下标猜。
    pub fn tool_header_index(&self, entry_idx: usize) -> Option<usize> {
        let tc = self.chat_history.get(entry_idx)?.tool_call.as_ref()?;
        self.chat_history
            .iter()
            .enumerate()
            .find(|(_, e)| {
                e.entry_type == crate::types::ChatEntryType::ToolCall
                    && e.tool_call.as_ref().map(|t| t.id == tc.id).unwrap_or(false)
            })
            .map(|(i, _)| i)
    }

    /// 某条 entry 顶行在渲染文档里的绝对行号。
    fn entry_top_line(&self, entry_idx: usize) -> Option<usize> {
        let heights = &self.last_item_heights;
        if entry_idx > heights.len() {
            return None;
        }
        Some(heights[..entry_idx].iter().map(|h| *h as usize).sum())
    }

    /// 这个工具块是不是"可折叠"的。
    ///
    /// TodoWrite 的结果是任务清单（TaskList），整份渲染、
    /// 不看展开位 —— 对它做折叠/展开没有意义，点它必须什么都不发生。
    ///
    /// 对**工具头和工具体都生效**：两者共用同一个 `tool_call.id`，
    /// 折叠位是同一份，只堵住一半的话，另一半照样能把位翻掉。
    pub fn tool_block_is_foldable(&self, entry: &ChatEntry) -> bool {
        let Some(tc) = entry.tool_call.as_ref() else {
            return false;
        };
        crate::core::tools::constants::resolve_registered_tool_name(&tc.function.name)
            != "TodoWrite"
    }

    /// 折叠 / 展开一个工具块，返回是否真的切换了。
    ///
    /// 以前 `mouse.rs`（单击工具头）和 `input.rs`（Tab）各写一遍增删逻辑，
    /// 而两边的收尾动作不一样：`input.rs` 会 `virtual_list.mark_dirty`，
    /// `mouse.rs` 不会 —— 靠"缓存里没有这一项"侥幸触发重渲染。
    /// 现在只此一处，切换后统一失效缓存 + 标脏。
    pub fn toggle_tool_expansion(&mut self, entry_idx: usize) -> bool {
        let Some(entry) = self.chat_history.get(entry_idx) else {
            return false;
        };
        let Some(tc) = entry.tool_call.as_ref() else {
            return false;
        };
        // TodoWrite 的清单整份渲染、不看展开位 —— 对它做折叠/展开没有意义。
        // 规则收在这里，鼠标单击与 Tab 走同一条路径，谁都绕不过去。
        if !self.tool_block_is_foldable(entry) {
            return false;
        }
        let tool_id = tc.id.clone();

        if self.expanded_tool_call_ids.contains(&tool_id) {
            self.expanded_tool_call_ids.remove(&tool_id);
        } else {
            self.expanded_tool_call_ids.insert(tool_id.clone());
        }
        // 工具头（ToolCall）和工具体（ToolResult）是**两条** entry，共用同一个
        // tool_call.id —— 折叠位是同一份，展开与否由两条一起决定。
        //
        // 以前只失效被点的那一条：点工具头时工具体还留着旧渲染缓存，
        // 展开/折叠看起来"点了没反应"。这里把同一块的全部条目一起失效。
        for (i, e) in self.chat_history.iter().enumerate() {
            if e.tool_call
                .as_ref()
                .map(|t| t.id == tool_id)
                .unwrap_or(false)
            {
                self.rendered_cache.remove(&i);
                self.virtual_list.mark_dirty(i);
                // 同 thinking 块：用户折叠是明确的布局意图，流式高度下限
                // （`streaming_height_floor`）随之作废，不许把折叠后的
                // 结尾垫回展开时刻的高度。
                self.streaming_height_floor.remove(&i);
            }
        }
        self.anchor_viewport_to_tool(entry_idx);
        true
    }

    /// 把视口锚到这个工具块上。
    ///
    /// 收起正文后，正文下面的内容整体上移 —— 视口停在原处会突然落在**无关的
    /// 内容**上（看着像"点了没反应"）。这里保证工具名那一行始终在眼前：
    ///
    /// - 工具名当前可见 → 视口不动（不打断正在读的内容）
    /// - 工具名已被滚出视口（用户正在正文中间）→ 把工具头拉回视口顶部
    ///
    /// 工具头的**绝对行号**不受这次折叠影响（工具体排在工具头后面），
    /// 所以直接用上一次渲染的行高累加即可。
    ///
    /// 只有**真的要把视口挪走**时才停掉跟随底部：视口不动的话，让新消息
    /// 继续把视口往下带才是用户要的（用户正在流的末尾，点开一个工具看看）。
    fn anchor_viewport_to_tool(&mut self, entry_idx: usize) {
        let Some(header_idx) = self.tool_header_index(entry_idx) else {
            return;
        };
        let Some(header_line) = self.entry_top_line(header_idx) else {
            return;
        };
        // 工具名在工具头 entry 里的行号（前面可能垫了一行分隔空行）。
        let name_row =
            header_line + crate::ui::components::chat_history::leading_blank_rows(self, header_idx);

        let viewport_height = self.last_chat_height as usize;
        if viewport_height == 0 {
            return;
        }
        // 用渲染那一帧的实际视口起点（auto_follow 时 scroll 会被重算）。
        let max_scroll = self.total_rendered_lines.saturating_sub(viewport_height);
        let effective_scroll = if self.auto_follow || self.scroll > max_scroll {
            max_scroll
        } else {
            self.scroll
        };
        let visible = name_row >= effective_scroll
            && name_row < effective_scroll.saturating_add(viewport_height);
        if !visible {
            self.scroll = header_line;
            // 用户刚把视口挪到这一块上，新消息不该再把视口拽走。
            self.auto_follow = false;
        }
    }

    pub fn update_item_height(&mut self, index: usize, height: u16) {
        if index < self.last_item_heights.len() {
            let old_height = self.last_item_heights[index] as usize;
            let new_height = height as usize;

            if new_height != old_height {
                self.last_item_heights[index] = height;
                if new_height > old_height {
                    self.total_rendered_lines += new_height - old_height;
                } else {
                    self.total_rendered_lines -= old_height - new_height;
                }
            }
        } else if index == self.last_item_heights.len() {
            self.last_item_heights.push(height);
            self.total_rendered_lines += height as usize;
        } else {
            // Gap in cache, forced to rebuild or panic?
            // For safety, just clear cache if we get out of sync
            self.invalidate_render_cache();
        }
    }
}

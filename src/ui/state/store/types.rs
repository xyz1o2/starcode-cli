//! ChatState 周边的小类型：粘贴、提示条、待确认队列、会话内搜索、选区等。
//!
//! 它们散在 store.rs 里时，要读 ChatState 的字段定义得先跳过一堆不相干的东西；
//! 拆出来后 state/store/mod.rs 只剩状态本体。

use std::time::Instant;

/// Simple placeholder for preview scroll state (replaces tui-scrollview, unused in rendering)
#[derive(Default, Clone)]
pub struct PreviewScrollState {
    pub scroll: usize,
}

pub const INPUT_FOLD_MIN_LINES: usize = 8;

/// Toast notification type
#[derive(Debug, Clone)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

/// Toast notification — temporary overlay that auto-dismisses
#[derive(Debug, Clone)]
pub struct Toast {
    pub message: String,
    pub kind: ToastKind,
    pub created_at: Instant,
    pub duration_secs: u64,
}

/// 已经到达、但还没轮到回答的确认请求。
///
/// 工具是并发执行的，一次可能同时发出多张确认卡。UI 一次只展示/回答一张，
/// 其余必须排队 —— 丢掉它们等于让对应的门禁永远等一个不会到来的答复，
/// 整轮就卡死在这里。
#[derive(Debug, Clone)]
pub struct QueuedConfirmation {
    pub entry_idx: usize,
    pub message_id: u64,
    /// bus 侧的 correlation id：回答时必须用它。
    pub tool_call_id: String,
    /// 模型侧的 tool call id：工具结束时靠它把卡片收掉。
    pub originating_tool_call_id: Option<String>,
    /// `AskUserQuestion` 的选择项从 0 开始，其余确认卡从 1 开始。
    pub is_ask: bool,
}

/// UI 侧用户设置文件写入的独立结果；它不能代替 worker runtime acknowledgement。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeSettingsPersistence {
    Pending { ui_revision: u64 },
    Saved { ui_revision: u64 },
    Failed { ui_revision: u64, reason: String },
}

/// /fast 尚未收到 worker acknowledgement 的 session-only 转换。只有匹配 revision
/// 的成功 acknowledgement 才能提交 `fast_mode` 与恢复模型；失败则完整丢弃。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFastModeTransition {
    pub ui_revision: u64,
    pub enabled: bool,
    pub previous_model: Option<crate::runtime::messages::RuntimeModelSelection>,
    pub target_model: crate::runtime::messages::RuntimeModelSelection,
}

/// 一次**等待 y/n 确认**的模型切换。
///
/// provider 必须在这里一起存下来，不能等到按 `y` 时再回头推导 —— 那条推导路径
/// （`resolve_provider_for_model`）会去翻磁盘缓存里**所有**桶，包括已被删除的
/// provider，于是把模型发给一个不存在的 provider，切换静默失败。确认框是延迟
/// 的，延迟期间列表和缓存都可能已经变了，只有存下来的归属是可信的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingModelChange {
    pub model: String,
    /// 选项自带的归属；`None` 表示列表没给，回退到推导。
    pub provider_id: Option<String>,
}

/// 剪贴板读取启动时固定目标，防止慢读取把内容插进另一张确认卡。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardTarget {
    Prompt {
        session_id: Option<String>,
        session_started_at: Instant,
        next_message_id: u64,
    },
    Question {
        tool_call_id: String,
        question_index: usize,
    },
    Feedback {
        tool_call_id: String,
    },
}

pub enum ClipboardPayload {
    Image(String, u32, u32),
    Text(String),
}

pub struct PendingClipboardRead {
    pub target: ClipboardTarget,
    pub result: tokio::sync::oneshot::Receiver<Result<ClipboardPayload, String>>,
}

/// 会话内暂存的完整编辑状态；不展开磁盘附件，恢复时仍由发送路径校验。
pub(crate) struct StashedPrompt {
    pub textarea: tui_textarea::TextArea<'static>,
    pub paste_segments: Vec<PasteSegment>,
    pub intent: crate::types::InputIntent,
    pub folded: bool,
}

/// 粘贴块类型
#[derive(Debug, Clone)]
pub enum PasteKind {
    Text,
    Image {
        path: String,
        width: u32,
        height: u32,
    },
    AttachedImage(crate::types::ImageAttachment),
    Files(Vec<String>),
}

/// 粘贴块：多行粘贴内容以缩略形式内嵌在输入框中
#[derive(Debug, Clone)]
pub struct PasteSegment {
    pub id: usize,
    pub content: String,
    pub line_count: usize,
    pub kind: PasteKind,
}

/// 生成文本粘贴占位符格式: [Pasted text #N +M lines]
pub fn format_text_paste_ref(id: usize, line_count: usize) -> String {
    if line_count == 0 {
        format!("[Pasted text #{}]", id)
    } else {
        format!("[Pasted text #{} +{} lines]", id, line_count)
    }
}

/// 生成图片粘贴占位符格式: [Image #N]
pub fn format_image_paste_ref(id: usize) -> String {
    format!("[Image #{}]", id)
}

/// 生成文件粘贴占位符格式: [Files #N]
pub fn format_files_paste_ref(id: usize) -> String {
    format!("[Files #{}]", id)
}

/// 解析粘贴引用行：[Pasted text #N]、[Image #N] 或 [Files #N]。
pub fn parse_paste_reference(line: &str) -> Option<usize> {
    // Match [Pasted text #N +M lines] or [Pasted text #N]
    if let Some(captures) = line.strip_prefix("[Pasted text #") {
        let id_str = captures.split(|c: char| !c.is_ascii_digit()).next()?;
        return id_str.parse::<usize>().ok();
    }
    // Match [Image #N]
    if let Some(captures) = line.strip_prefix("[Image #") {
        let id_str = captures.split(|c: char| !c.is_ascii_digit()).next()?;
        return id_str.parse::<usize>().ok();
    }
    // Match [Files #N]
    if let Some(captures) = line.strip_prefix("[Files #") {
        let id_str = captures.split(|c: char| !c.is_ascii_digit()).next()?;
        return id_str.parse::<usize>().ok();
    }
    None
}

/// 将文本中所有粘贴块占位符展开为实际内容
pub fn expand_paste_segments(text: &str, segments: &[PasteSegment]) -> String {
    if segments.is_empty() {
        return text.to_string();
    }
    let mut result = text.to_string();
    for seg in segments {
        let placeholder = match seg.kind {
            PasteKind::Text => format_text_paste_ref(seg.id, seg.line_count),
            PasteKind::Image { .. } | PasteKind::AttachedImage(_) => format_image_paste_ref(seg.id),
            PasteKind::Files(_) => format_files_paste_ref(seg.id),
        };
        result = result.replace(&placeholder, &seg.content);
    }
    result
}

/// 提交前读取仍被引用的附件；删除占位符即取消附加，不解析 Markdown 路径。
pub fn prepare_user_input(
    text: &str,
    segments: &[PasteSegment],
) -> Result<crate::types::UserInput, String> {
    let mut input = crate::types::UserInput::default();
    let mut expanded = text.to_string();
    for segment in segments {
        let reference = format_image_paste_ref(segment.id);
        if !text.contains(&reference) {
            continue;
        }
        let image = match &segment.kind {
            PasteKind::Image { path, .. } => {
                crate::types::ImageAttachment::from_path(std::path::Path::new(path))?
            }
            PasteKind::AttachedImage(image) => image.clone(),
            _ => continue,
        };
        if input.images.len() >= 8 {
            return Err("A message can contain at most 8 images".into());
        }
        input.images.push(image);
        expanded = expanded.replace(&reference, "[Image]");
    }
    input.text = expand_paste_segments(&expanded, segments);
    Ok(input)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickMenuKind {
    Provider,
    Model,
    Session,
}

/// 对话内搜索状态（Ctrl+F）。
///
/// 与 `GlobalSearchState`（ripgrep 搜文件）**不是一回事**：那个搜工作区里的文件，
/// 这个搜已经发生过的对话 —— 长会话里"刚才那条命令是什么"只能靠它。
///
/// 命中位置用**渲染行号**记录（`rendered_cache` 按 entry 下标展开后的行下标），
/// 不是 entry 下标：滚动、跳转、高亮都以屏幕行为单位，entry 下标在这三件事上都不够用。
#[derive(Debug, Clone, Default)]
pub struct ChatSearchState {
    /// 面板是否打开
    pub active: bool,
    /// 查询串
    pub query: String,
    /// 命中的渲染行号，升序
    pub matches: Vec<usize>,
    /// 当前命中的下标（指向 `matches`）
    pub selected: usize,
    /// 输入光标在 query 里的位置：**字节偏移**，始终落在字符边界上
    /// （不是字符个数）。所有切片/插入前都应先夹到合法边界。
    pub cursor: usize,
    /// 面板出现前的滚动位置，关闭时还原
    pub restore_scroll: usize,
    /// 上一次搜索的结果数，用于"无匹配"提示的翻转
    pub last_result_count: usize,
}

impl ChatSearchState {
    pub fn open(&mut self, current_scroll: usize) {
        if !self.active {
            self.restore_scroll = current_scroll;
        }
        self.active = true;
    }

    pub fn close(&mut self) {
        self.active = false;
        self.query.clear();
        self.matches.clear();
        self.selected = 0;
        self.cursor = 0;
        self.last_result_count = 0;
    }

    pub fn is_empty_query(&self) -> bool {
        self.query.is_empty()
    }

    /// 当前命中的渲染行号。
    pub fn current_match(&self) -> Option<usize> {
        self.matches.get(self.selected).copied()
    }

    /// 跳到下一个/上一个命中，到头则绕回。
    pub fn step(&mut self, forward: bool) -> Option<usize> {
        if self.matches.is_empty() {
            return None;
        }
        self.selected = if forward {
            (self.selected + 1) % self.matches.len()
        } else if self.selected == 0 {
            self.matches.len() - 1
        } else {
            self.selected - 1
        };
        self.current_match()
    }

    /// 用新的查询词重跑搜索。`haystack` 是逐条目的纯文本（与渲染行一一对应）。
    pub fn run(&mut self, haystack: &[String]) {
        self.matches.clear();
        self.selected = 0;
        let needle = self.query.to_lowercase();
        if !needle.is_empty() {
            for (row, text) in haystack.iter().enumerate() {
                if text.to_lowercase().contains(&needle) {
                    self.matches.push(row);
                }
            }
        }
        self.last_result_count = self.matches.len();
    }
}

/// 文本选择状态
#[derive(Debug, Clone)]
pub struct TextSelection {
    /// 选择起始位置 (行索引, 列索引)
    pub start: Option<(usize, usize)>,
    /// 选择结束位置 (行索引, 列索引)  
    pub end: Option<(usize, usize)>,
    /// 是否正在拖拽选择中
    pub is_selecting: bool,
    /// 鼠标按下时的终端坐标；手势判定不能依赖随流式输出变化的内容行号。
    pub mouse_down_position: Option<(u16, u16)>,
    /// 选择开始的聊天项索引
    pub start_entry_idx: Option<usize>,
    /// 选择结束的聊天项索引
    pub end_entry_idx: Option<usize>,
}

impl Default for TextSelection {
    fn default() -> Self {
        Self::new()
    }
}

impl TextSelection {
    pub fn new() -> Self {
        Self {
            start: None,
            end: None,
            is_selecting: false,
            mouse_down_position: None,
            start_entry_idx: None,
            end_entry_idx: None,
        }
    }

    /// 开始选择
    pub fn start_selection(&mut self, entry_idx: usize, row: usize, col: usize) {
        self.start = Some((row, col));
        self.end = Some((row, col));
        self.is_selecting = true;
        self.mouse_down_position = None;
        self.start_entry_idx = Some(entry_idx);
        self.end_entry_idx = Some(entry_idx);
    }

    /// 更新选择结束位置
    pub fn update_selection(&mut self, entry_idx: usize, row: usize, col: usize) {
        if self.is_selecting {
            self.end = Some((row, col));
            self.end_entry_idx = Some(entry_idx);
        }
    }

    /// 结束选择
    pub fn end_selection(&mut self) {
        self.is_selecting = false;
        self.mouse_down_position = None;
    }

    /// 清除选择
    pub fn clear(&mut self) {
        self.start = None;
        self.end = None;
        self.is_selecting = false;
        self.mouse_down_position = None;
        self.start_entry_idx = None;
        self.end_entry_idx = None;
    }

    /// 是否有活动的选择
    pub fn has_selection(&self) -> bool {
        self.start.is_some() && self.end.is_some()
    }

    // 起止 → 范围的换算、以及"某点是否在选区内"的判定，都搬到 `ui::selection`
    // 了（`SelectionRange::resolve` / `SelectionRange::contains`）。以前这两份
    // 逻辑在 store 与 chat_history 各写一遍，列宽口径还不一致。
}

/// 后台代理选择器最多列出的行数（不含 main 行）
pub const MAX_BG_AGENT_ROWS: usize = 8;

/// 思考块流式结束后，延迟多久自动收起成一行收据。
///
/// 业界取值在 0.8s 上下（Backstage 的 `AUTO_COLLAPSE_DELAY_MS`）。
/// 延迟的意义：很多模型是在推理的**最后几句**才写出结论，立刻收起会把
/// 结论藏进"展开才看得见"里 —— 用户正好没看见最关键的那句。
/// Agent 任务追踪信息
#[derive(Debug, Clone)]
pub struct AgentTaskInfo {
    /// 任务 ID
    pub task_id: String,
    /// Agent 类型（"fork" | "general-purpose" | "worker" ...）
    pub agent_type: String,
    /// Agent 描述
    pub description: String,
    /// 任务状态
    pub status: crate::types::AgentTaskStatus,
    /// 工具使用次数
    pub tool_use_count: u32,
    /// Token 使用量
    pub tokens: u32,
    /// 是否异步
    pub is_async: bool,
    /// 是否完成
    pub is_resolved: bool,
    /// 是否出错
    pub is_error: bool,
    /// 最后工具信息
    pub last_tool_info: Option<String>,
    /// teammate 自定义名称（`@name` 显示，对标 renderGroupedAgentToolUse 的 name）
    pub name: Option<String>,
    /// 后台运行时替代 "Done" 的任务描述
    pub task_description: Option<String>,
    /// 开始时间
    pub started_at: Instant,
    /// 完成时间（首次 resolved 时冻结，避免耗时随渲染继续增长）
    pub finished_at: Option<Instant>,
    /// 子消息列表
    pub sub_entries: Vec<crate::types::ChatEntry>,
    /// 在 chat_history 中的位置索引
    pub entry_idx: usize,
    /// 终态或暂停时的完整交接报告（部分成果、证据、未完成项、建议下一步）；进度阶段为 None。
    pub handoff_summary: Option<String>,
}

impl AgentTaskInfo {
    /// 已耗时：完成后取冻结值，未完成时实时计算
    pub fn elapsed(&self) -> std::time::Duration {
        match self.finished_at {
            Some(end) => end.saturating_duration_since(self.started_at),
            None => self.started_at.elapsed(),
        }
    }

    /// 只统计尚无结果的实际调用；双通道重复与结果先到都按调用 ID 归并。
    pub fn running_tool_count(&self) -> usize {
        if !matches!(
            self.status,
            crate::types::AgentTaskStatus::Running | crate::types::AgentTaskStatus::Background
        ) {
            return 0;
        }
        let mut started = std::collections::HashSet::new();
        let mut finished = std::collections::HashSet::new();
        for entry in &self.sub_entries {
            let Some(call) = entry.tool_call.as_ref().filter(|call| !call.id.is_empty()) else {
                continue;
            };
            match entry.entry_type {
                crate::types::ChatEntryType::ToolCall => {
                    started.insert(call.id.as_str());
                }
                crate::types::ChatEntryType::ToolResult => {
                    finished.insert(call.id.as_str());
                }
                _ => {}
            }
        }
        started.difference(&finished).count()
    }

    /// 是否「已转入后台」（对标 AgentProgressLine 的 isBackgrounded）
    pub fn is_backgrounded(&self) -> bool {
        self.is_async && self.is_resolved
    }

    /// 是否为「部分完成」终态（预算/轮数用尽但有实质中间结果）。
    ///
    /// 运行时把 `HandoffStatus::Partial` 映射到 `Failed`，只在摘要里留下
    /// `PARTIAL COMPLETION` 前缀或交接报告的 `partial` 状态；界面据此单独显示，
    /// 不与真正的失败混用。
    pub fn is_partial_completion(&self) -> bool {
        crate::ui::utils::format::is_partial_completion(
            &self.status,
            self.last_tool_info.as_deref(),
            self.handoff_summary.as_deref(),
        )
    }
}

/// 模型列表"还在拉"的最长时间。见 [`ChatState::models_loading`]。
pub const MODELS_LOADING_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);

#[cfg(test)]
mod attachment_tests {
    use super::*;

    #[test]
    fn image_attachment_only_reads_explicit_live_references() {
        let segment = PasteSegment {
            id: 0,
            content: "![Image](/missing.png)".into(),
            line_count: 1,
            kind: PasteKind::Image {
                path: "/missing.png".into(),
                width: 1,
                height: 1,
            },
        };
        let plain =
            prepare_user_input("![Image](/missing.png)", std::slice::from_ref(&segment)).unwrap();
        assert!(plain.images.is_empty());
        assert!(
            prepare_user_input("deleted attachment", std::slice::from_ref(&segment))
                .unwrap()
                .images
                .is_empty()
        );
        assert!(prepare_user_input("[Image #0]", &[segment]).is_err());
    }

    #[test]
    fn image_attachment_can_be_submitted_without_text_or_source_file() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let image = crate::types::ImageAttachment::from_bytes(png.get_ref()).unwrap();
        let segment = PasteSegment {
            id: 0,
            content: "[Image]".into(),
            line_count: 1,
            kind: PasteKind::AttachedImage(image.clone()),
        };
        let input = prepare_user_input("[Image #0]", &[segment]).unwrap();
        assert_eq!(input.images, vec![image]);
        assert_eq!(input.text, "[Image]");
    }
}

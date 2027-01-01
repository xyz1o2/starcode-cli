use crate::{types::ChatEntryType, ui::state::ChatState};
#[cfg(test)]
use ratatui::layout::Rect;
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

/// Apply selection highlight to text lines (Optimized)
///
/// 换算逻辑搬到 `ui::selection` 了 —— 高亮与复制必须用同一套列宽口径，
/// 否则屏幕上高亮的范围和复制出来的文本会不一致。
fn apply_selection_highlight(
    lines: &mut [Line],
    entry_idx: usize,
    line_offset: usize,
    state: &ChatState,
) {
    if !state.text_selection.has_selection() {
        return;
    }

    let Some(range) = crate::ui::selection::SelectionRange::resolve(&state.text_selection) else {
        return;
    };

    // `lines` 是某个条目自己的渲染行，行号要从该条目内的偏移算起。
    let shifted = crate::ui::selection::SelectionRange {
        start: (
            range.start.0,
            range.start.1.saturating_sub(line_offset),
            range.start.2,
        ),
        end: (
            range.end.0,
            range.end.1.saturating_sub(line_offset),
            range.end.2,
        ),
    };
    crate::ui::selection::apply_highlight(lines, &shifted, entry_idx);
}

/// 整份聊天文档的扁平行缓存。
///
/// 聊天区不虚拟化**输出**（每一帧写进 buffer 的只有视口那几十行），但
/// `render_chat_lines` 的产物是“整份会话的每一行”。此前它每帧都被重新拼一遍：
/// 长会话里滚动一格 = 对全部条目做一次深拷贝（`Line` 里的 `Span` 是
/// `Cow<'static, str>`，克隆就是真实分配），帧时间随会话长度线性增长。滚动时
/// 一帧 100ms+，终端上看到的就是卡顿与闪屏。
///
/// 现在这份文档按 [`DocumentKey`] 缓存：只要内容没变（纯滚动、纯选中、空闲重绘），
/// 直接复用同一份 `Rc<Vec<Line>>`，滚动一帧的成本只剩“写视口那几十行”。
///
/// 动画字段（工具呼吸色、思考标记/耗时）不进 [`DocumentKey`]：它们每帧都变，
/// 放进去会让整份文档每帧失效。这里按条目保存动画快照，只有快照变化的那一条
/// 才会重渲染并把行原地拼回 `lines`，其余条目的行与分配都保留。
#[derive(Debug, Clone)]
pub struct DocumentCache {
    pub width: u16,
    pub key: DocumentKey,
    pub lines: std::rc::Rc<Vec<Line<'static>>>,
    pub(crate) animations: Vec<EntryAnimation>,
}

impl DocumentCache {
    pub(crate) fn thinking_marker(&self, entry_idx: usize) -> Option<&'static str> {
        self.animations
            .get(entry_idx)
            .and_then(|animation| animation.thinking_marker)
    }
}

/// 单个条目里会随时间变化、但不改变文档结构的渲染输入。
///
/// 工具运行灯（80ms 呼吸）、思考 spinner 字形与耗时秒数只影响这一条 entry
/// 自己的行；把它们和文档级 [`DocumentKey`] 分开，动画帧就只需要重渲染这一条，
/// 其余条目和整份文档的结构都原样保留。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct EntryAnimation {
    /// 工具行首 ● 的当前颜色（终态也记录，状态变化时一并刷新）。
    tool_color: Option<Color>,
    /// 流式思考块的 spinner 字形。
    thinking_marker: Option<&'static str>,
    /// 流式思考头的耗时秒数（`Thinking Ns…`）。
    thinking_elapsed_secs: Option<u64>,
    /// 取消态会改变思考头/运行灯的样式与文案。
    cancelling: bool,
}

fn entry_animation(
    state: &ChatState,
    entry: &crate::types::ChatEntry,
    hidden: bool,
) -> EntryAnimation {
    if hidden {
        return EntryAnimation::default();
    }
    let theme = state.theme_manager.current();
    let streaming = entry.is_streaming == Some(true);
    let mut animation = EntryAnimation::default();
    match entry.entry_type {
        ChatEntryType::ToolCall => {
            animation.tool_color = Some(super::tool_render::tool_status_color(state, entry, theme));
            animation.cancelling = streaming && state.cancelling_since.is_some();
        }
        ChatEntryType::Assistant => {
            let has_reasoning = entry
                .reasoning_content
                .as_deref()
                .is_some_and(|text| !text.trim().is_empty() && text.trim() != "empty");
            if has_reasoning {
                animation.cancelling = state.cancelling_since.is_some();
                if streaming {
                    animation.thinking_marker = Some(
                        super::common::spinner::get_thinking_marker_frame(state.animation_tick),
                    );
                    if entry.reasoning_finished_elapsed_ms.is_none() {
                        animation.thinking_elapsed_secs = Some(
                            entry
                                .reasoning_started_at
                                .map(|started| started.elapsed().as_secs())
                                .unwrap_or(0),
                        );
                    }
                }
            }
        }
        _ => {}
    }
    animation
}

fn collect_animations(state: &ChatState) -> Vec<EntryAnimation> {
    state
        .chat_history
        .iter()
        .map(|entry| entry_animation(state, entry, entry_is_hidden(state, entry)))
        .collect()
}

/// 子代理详情按任务保存独立缓存，切换时不丢弃其他任务或主历史的渲染结果。
/// 每个任务只保留一份布局；条目增量从最早受影响的位置失效。
#[derive(Debug)]
pub(crate) struct TeammateViewCache(lru::LruCache<String, TeammateDocument>);

impl Default for TeammateViewCache {
    fn default() -> Self {
        Self(lru::LruCache::new(std::num::NonZeroUsize::new(8).unwrap()))
    }
}

impl TeammateViewCache {
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    pub(crate) fn invalidate_from(&mut self, task_id: &str, idx: usize) {
        if let Some(document) = self.0.peek_mut(task_id) {
            document.dirty_from = document.dirty_from.min(idx);
        }
    }
}

#[derive(Debug, PartialEq)]
struct TeammateLayout {
    width: u16,
    theme: crate::ui::themes::Theme,
    transcript: bool,
    verbose: bool,
    expanded_tools: std::collections::HashSet<String>,
    expanded_thinking: bool,
    cancelling: bool,
}

impl TeammateLayout {
    fn of(state: &ChatState, width: u16) -> Self {
        Self {
            width,
            theme: state.theme_manager.current().clone(),
            transcript: state.is_transcript_mode,
            verbose: state.ui_verbose,
            expanded_tools: state.expanded_tool_call_ids.clone(),
            expanded_thinking: state.is_thinking_expanded(usize::MAX, true),
            cancelling: state.cancelling_since.is_some(),
        }
    }
}

#[derive(Debug)]
struct TeammateEntryCache {
    lines: Vec<Line<'static>>,
    // 运行灯、思考标记与耗时可在无正文增量时变化，不能被冻结在缓存中。
    animation: (Option<Color>, Option<&'static str>, u64),
}

fn teammate_animation_key(
    state: &ChatState,
    entry: &crate::types::ChatEntry,
) -> (Option<Color>, Option<&'static str>, u64) {
    if entry.is_streaming != Some(true) {
        return (None, None, 0);
    }
    let color = (entry.entry_type == ChatEntryType::ToolCall).then(|| {
        super::tool_render::tool_status_color(state, entry, state.theme_manager.current())
    });
    let thinking = entry.reasoning_content.is_some();
    let marker =
        thinking.then(|| super::common::spinner::get_thinking_marker_frame(state.animation_tick));
    let elapsed = if thinking {
        entry
            .reasoning_started_at
            .map(|start| start.elapsed().as_secs())
            .unwrap_or(0)
    } else {
        0
    };
    (color, marker, elapsed)
}

#[derive(Debug)]
struct TeammateDocument {
    layout: TeammateLayout,
    header: Vec<Line<'static>>,
    entries: Vec<TeammateEntryCache>,
    lines: std::rc::Rc<Vec<Line<'static>>>,
    dirty_from: usize,
}

fn render_cached_teammate_view(
    state: &mut ChatState,
    width: u16,
) -> Option<std::rc::Rc<Vec<Line<'static>>>> {
    let task_id = state.viewing_agent_task_id.clone()?;
    let layout = TeammateLayout::of(state, width);
    let header = render_teammate_header(state, width)?;
    let info = state.active_agent_tasks.get(&task_id)?;
    // 暂时移出以同时只读 state；放回时仍按真实访问维护 LRU 顺序。
    let mut document = state
        .teammate_view_cache
        .0
        .pop(&task_id)
        .unwrap_or_else(|| TeammateDocument {
            layout: TeammateLayout::of(state, width),
            header: Vec::new(),
            entries: Vec::new(),
            lines: std::rc::Rc::new(Vec::new()),
            dirty_from: 0,
        });
    if document.layout != layout {
        document.entries.clear();
        document.header.clear();
        document.lines = std::rc::Rc::new(Vec::new());
        document.layout = layout;
        document.dirty_from = 0;
    }
    let header_changed = document.header != header;
    let removed_entries = document.entries.len() > info.sub_entries.len();
    let mut changed_entries = Vec::new();
    document.entries.truncate(info.sub_entries.len());
    for (idx, entry) in info.sub_entries.iter().enumerate() {
        let animation = teammate_animation_key(state, entry);
        if idx >= document.entries.len()
            || idx >= document.dirty_from
            || document.entries[idx].animation != animation
        {
            let cached = TeammateEntryCache {
                lines: render_teammate_entry(state, &info.sub_entries, idx, width),
                animation,
            };
            if idx < document.entries.len() {
                if document.entries[idx].lines != cached.lines {
                    changed_entries.push((idx, document.entries[idx].lines.len()));
                }
                document.entries[idx] = cached;
            } else {
                changed_entries.push((idx, 0));
                document.entries.push(cached);
            }
        }
    }
    if header_changed || removed_entries || !changed_entries.is_empty() {
        // 普通帧只有缓存自己持有 Rc；动画/秒级表头仅替换变化的行，
        // 不因一盏运行灯换色而深拷贝整份转录。外部持有旧帧时由 Rc 保证快照不变。
        let lines = std::rc::Rc::make_mut(&mut document.lines);
        if header_changed {
            lines.splice(..document.header.len(), header.iter().cloned());
        }
        let mut row = header.len();
        let mut changed = changed_entries.into_iter().peekable();
        for (idx, entry) in document.entries.iter().enumerate() {
            if changed
                .peek()
                .is_some_and(|(changed_idx, _)| *changed_idx == idx)
            {
                let (_, old_len) = changed.next().unwrap();
                if old_len == entry.lines.len() {
                    lines[row..row + old_len].clone_from_slice(&entry.lines);
                } else {
                    lines.splice(row..row + old_len, entry.lines.iter().cloned());
                }
            }
            row += entry.lines.len();
        }
        lines.truncate(row);
    }
    document.header = header;
    document.dirty_from = usize::MAX;
    // 交接摘要追加在文档末尾；文档缓存只保存 header+entries，末尾摘要按当前状态拼接，
    // 既不污染转录缓存，又保证迟到的终态交接报告立即出现在详情尾部。
    let summary_lines = render_teammate_handoff_summary(info, width);
    let lines = if summary_lines.is_empty() {
        document.lines.clone()
    } else {
        let mut combined = Vec::with_capacity(document.lines.len() + summary_lines.len());
        combined.extend(document.lines.iter().cloned());
        combined.extend(summary_lines);
        std::rc::Rc::new(combined)
    };
    state.teammate_view_cache.0.put(task_id, document);
    if let Some(range) = crate::ui::selection::SelectionRange::resolve(&state.text_selection) {
        let mut selected = (*lines).clone();
        crate::ui::selection::apply_highlight(&mut selected, &range, 0);
        return Some(std::rc::Rc::new(selected));
    }
    Some(lines)
}

/// 判断“这份文档还能不能复用”的指纹。
///
/// 覆盖所有会改变渲染结果、但**不一定**经过 `mark_dirty` 的输入：
/// 条目内容长度、思考内容长度、条目类型、流式标记、展开态、transcript 模式、
/// 主题、选区、以及打字机已揭示的字符数。结构变更（插入/删除/标脏）由
/// [`crate::ui::components::virtual_list::VirtualList::generation`] 兜住。
///
/// 新增“渲染期读的 state 字段”时，必须同步加到这里 —— 否则会得到一份永远不刷新
/// 的旧文档（症状：改了状态，屏幕不动）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentKey {
    width: u16,
    generation: u64,
    history_len: usize,
    content_fingerprint: u64,
    /// 展开中的工具调用 id（排序后整体比较）。
    ///
    /// 只存数量的话，「展开 A 同时收起 B」长度不变会误命中旧文档。
    expanded_tool_calls: Vec<String>,
    /// 展开中的思考块下标（排序后整体比较），理由同上。
    expanded_thinking: Vec<usize>,
    /// 思考块的手动展开覆盖（index → 展开与否）。
    ///
    /// 必须进 key：自动展开/收起的判定不只看 `expanded_thinking_indices`，
    /// 还看这张表（手动意图压过自动化）。表变了而 key 没变 → 屏幕不刷新，
    /// 症状是"点了没反应"。
    thinking_manual_override: Vec<(usize, bool)>,
    transcript_mode: bool,
    todo_panel_visible: bool,
    pending_confirmation_choice: usize,
    confirmation_feedback_mode: bool,
    confirmation_feedback_fingerprint: u64,
    show_permission_explanation: bool,
    show_permission_debug: bool,
    confirmation_outcome_fingerprint: u64,
    theme: crate::ui::themes::Theme,
    selection: Option<crate::ui::selection::SelectionRange>,
    typewriter: Vec<(usize, usize)>,
}

fn fnv_mix(mut hash: u64, value: u64) -> u64 {
    hash ^= value;
    hash = hash.wrapping_mul(0x1000_0000_01b3);
    hash
}

impl DocumentKey {
    fn of(state: &ChatState, width: u16) -> Self {
        let mut fingerprint: u64 = 0xcbf2_9ce4_8422_2325;
        let mut typewriter = Vec::new();
        for (idx, entry) in state.chat_history.iter().enumerate() {
            fingerprint = fnv_mix(fingerprint, entry.entry_type.clone() as u64);
            fingerprint = fnv_mix(fingerprint, entry.content.len() as u64);
            fingerprint = fnv_mix(
                fingerprint,
                entry
                    .reasoning_content
                    .as_ref()
                    .map(|r| r.len())
                    .unwrap_or(0) as u64,
            );
            fingerprint = fnv_mix(fingerprint, u64::from(entry.is_streaming == Some(true)));
            if let Some(confirmation) = &entry.confirmation {
                fingerprint = fnv_mix(
                    fingerprint,
                    confirmation.outcome.as_deref().map(fnv_text).unwrap_or(0),
                );
            }
            if let Some(shown) = state.typewriter.shown(idx) {
                typewriter.push((idx, shown));
            }
        }

        Self {
            width,
            generation: state.virtual_list.generation(),
            history_len: state.chat_history.len(),
            content_fingerprint: fingerprint,
            expanded_tool_calls: {
                let mut ids: Vec<String> = state.expanded_tool_call_ids.iter().cloned().collect();
                // HashSet 迭代顺序不定 → 排序后再进 key，否则同一状态会算出不同的 key。
                ids.sort_unstable();
                ids
            },
            expanded_thinking: {
                let mut indices: Vec<usize> =
                    state.expanded_thinking_indices.iter().copied().collect();
                indices.sort_unstable();
                indices
            },
            thinking_manual_override: {
                let mut overrides: Vec<(usize, bool)> = state
                    .thinking_manual_override
                    .iter()
                    .map(|(idx, expanded)| (*idx, *expanded))
                    .collect();
                // HashMap 迭代顺序不定 → 排序后再进 key，否则同一状态会算出不同的 key。
                overrides.sort_unstable();
                overrides
            },
            transcript_mode: state.is_transcript_mode,
            todo_panel_visible: state.task_panel.is_visible,
            pending_confirmation_choice: state.pending_confirmation_choice,
            confirmation_feedback_mode: state.confirmation_feedback_mode,
            confirmation_feedback_fingerprint: fnv_text(&state.pending_confirmation_feedback),
            show_permission_explanation: state.show_permission_explanation,
            show_permission_debug: state.show_permission_debug,
            confirmation_outcome_fingerprint: state
                .pending_confirmation_entry_idx
                .and_then(|idx| state.chat_history.get(idx))
                .and_then(|entry| entry.confirmation.as_ref())
                .and_then(|confirmation| confirmation.outcome.as_deref())
                .map(fnv_text)
                .unwrap_or(0),
            theme: state.theme_manager.current().clone(),
            selection: crate::ui::selection::SelectionRange::resolve(&state.text_selection),
            typewriter,
        }
    }
}

fn fnv_text(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x1000_0000_01b3)
    })
}

/// Render chat entries into lines for the full-page scrollable document.
///
/// 返回 `Rc` 而不是 `Vec`：内容没变时调用方拿到的是**同一份**文档（引用计数 +1），
/// 不会每帧深拷贝整份会话。要读行内容照常 `&lines[..]` / `lines.len()`。
pub fn render_chat_lines(
    state: &mut ChatState,
    area_width: u16,
) -> std::rc::Rc<Vec<Line<'static>>> {
    let theme = state.theme_manager.current().clone();
    let _theme_scope = crate::ui::themes::ThemeManager::enter_theme(&theme);
    // 外层文档失效后，内层静态条目也必须重着色；主题名相同不代表调色板相同。
    if state.rendered_theme.as_ref() != Some(&theme) {
        state.rendered_cache.clear();
        state.last_rendered_stream_key.clear();
        state.document_cache = None;
        state.virtual_list.mark_all_dirty();
        state.rendered_theme = Some(theme);
    }
    // 子转录使用独立的有界任务缓存，不能复用主历史的条目下标。
    if state.viewing_agent_task_id.is_some() {
        if let Some(lines) = render_cached_teammate_view(state, area_width) {
            return lines;
        }
        state.exit_teammate_view();
    }

    // 清单显隐会切换 Todo 回执/正文，两层缓存必须同时失效。
    if state
        .document_cache
        .as_ref()
        .is_some_and(|cache| cache.key.todo_panel_visible != state.task_panel.is_visible)
    {
        for (idx, entry) in state.chat_history.iter().enumerate() {
            if entry.entry_type == ChatEntryType::GroupedToolUse
                || (entry.entry_type == ChatEntryType::ToolResult
                    && entry.tool_call.as_ref().is_some_and(|call| {
                        crate::core::tools::constants::resolve_registered_tool_name(
                            &call.function.name,
                        ) == "TodoWrite"
                    }))
            {
                state.rendered_cache.remove(&idx);
                state.virtual_list.mark_dirty(idx);
            }
        }
    }
    let animations = collect_animations(state);
    let key = DocumentKey::of(state, area_width);
    if let Some(cache) = &state.document_cache {
        if cache.width == area_width && cache.key == key && cache.animations == animations {
            return cache.lines.clone();
        }
    }

    let lines = build_document(state, area_width, &animations);

    // 重建时已经把最新高度写回 `virtual_list` / `last_item_heights`，
    // 这里再取一次 key：`build_document` 会调用 `resize`（长度变化才会推进代数）。
    let key = DocumentKey::of(state, area_width);
    state.document_cache = Some(DocumentCache {
        width: area_width,
        key,
        lines: lines.clone(),
        animations,
    });
    lines
}

fn build_document(
    state: &mut ChatState,
    area_width: u16,
    animations: &[EntryAnimation],
) -> std::rc::Rc<Vec<Line<'static>>> {
    let history_len = state.chat_history.len();
    let mut previous = state.document_cache.take();
    if history_len == 0 {
        return std::rc::Rc::new(Vec::new());
    }

    state.virtual_list.auto_follow = state.auto_follow;
    state.virtual_list.resize(history_len);

    // 抬头那条条目的内容不来自 `entry.content`，而是渲染期从 state 现算（模型名 +
    // 思考档位）。而 `rendered_cache` 只在条目被标脏时才刷新 —— 所以模型或档位在别处
    // 一改，屏幕上留着的还是旧字符串。这里按内容指纹判一次，比在十几个
    // `current_model = …` 赋值点各插一次 invalidate 可靠。
    super::welcome_header::refresh_if_stale(state);

    // Clear cache if terminal width changed
    if state.last_terminal_width != area_width {
        state.invalidate_render_cache();
        state.last_terminal_width = area_width;
        previous = None;
    }

    // 旧文档里每个条目的行高（在本次循环改写 `last_item_heights` 之前快照）。
    let old_heights = state.last_item_heights.clone();
    // Ensure last_item_heights has correct capacity
    if state.last_item_heights.len() != history_len {
        state.last_item_heights.resize(history_len, 0);
    }

    let selection = crate::ui::selection::SelectionRange::resolve(&state.text_selection);
    // 只有旧文档的结构还对得上时才在原 `Rc<Vec<Line>>` 上原地修补：未变化的条目
    // 行留在原地（不整行克隆），只替换被重渲染条目的区间。选区变化/条目增删/
    // 转录模式切换时退回整份拼接，行为与旧实现一致。
    let can_patch = previous.as_ref().is_some_and(|cache| {
        old_heights.len() == history_len
            && cache.lines.len()
                == old_heights
                    .iter()
                    .map(|height| *height as usize)
                    .sum::<usize>()
            && cache.key.selection == selection
            && cache.key.transcript_mode == state.is_transcript_mode
    });

    // 单次遍历：判定每条是否 stale，重渲染的条目记进 `changes`（或整份拼接）。
    let mut changes: Vec<(usize, usize, usize, Vec<Line<'static>>)> = Vec::new();
    let mut all_lines: Vec<Line<'static>> = Vec::new();
    // 条目 [0, idx) 的累计高度。原先每处理一个脏条目就调一次
    // `virtual_list.prefix_height(idx)`，那是一次 O(n) 遍历 —— 主题/宽度变化触发
    // `mark_all_dirty` 时整份重建退化成 O(n²)，长会话里就是一次肉眼可见的卡顿。
    // 高度按 idx 顺序定稿，所以这里顺序累加即可，O(1) 拿到同一个值。
    let mut running_prefix = 0usize;
    // 旧文档里条目 idx 的起始行号（`old_heights` 的前缀和），原地修补用。
    let mut old_offset = 0usize;
    for idx in 0..history_len {
        let entry = &state.chat_history[idx];
        let represented = entry_is_hidden(state, entry);
        let is_streaming = entry.is_streaming == Some(true) && !represented;
        let reasoning_len = entry
            .reasoning_content
            .as_ref()
            .map(|r| r.len())
            .unwrap_or(0);
        let content_len = entry.content.len();
        // 第三项是打字机已揭示的字符数：内容不再增长、但还在逐字铺开时，
        // 前两项不变，少了它这一帧就会被判成“没变化”，屏幕停在中途。
        let reveal_progress = state.typewriter.shown(idx);
        let current_key = (reasoning_len, content_len, reveal_progress.unwrap_or(0));
        // Done 只结束上游流，打字机可能还在落针；前缀不能提前变成静态缓存。
        // 揭示进度回收时也要重画一次，才能安全退回完成态缓存。
        let has_live_text = is_streaming || (!represented && reveal_progress.is_some());
        // 动画字段只比较条目级快照：无新输出时运行灯/思考标记/耗时变了，
        // 也只重渲染这一条，不再打穿整份文档。
        let animation_changed = previous
            .as_ref()
            .and_then(|cache| cache.animations.get(idx))
            .is_none_or(|cached| cached != &animations[idx]);
        let stale = animation_changed
            || state.virtual_list.is_dirty(idx)
            || !state.rendered_cache.contains_key(&idx)
            || if has_live_text {
                state.virtual_list.item_height(idx) == 0
                    || state
                        .last_rendered_stream_key
                        .get(&idx)
                        .map(|k| *k != current_key)
                        .unwrap_or(true)
            } else {
                state.last_rendered_stream_key.contains_key(&idx)
            };

        if stale {
            let mut lines = render_entry_lines(state, idx, area_width);
            if is_streaming {
                // 高度单调下限：流式期间渲染高度只增不减。
                // 增量 markdown 在段落边界跨越时可能重排导致高度回缩（-N 又 +N），
                // 视口又锚定在底部，会引起整页上下跳动。补空行保持高度稳定。
                let floor = state.streaming_height_floor.get(&idx).copied().unwrap_or(0);
                if (lines.len() as u16) < floor {
                    lines.resize(floor as usize, Line::from(""));
                }
                state
                    .streaming_height_floor
                    .insert(idx, lines.len().min(u16::MAX as usize) as u16);
            } else {
                state.streaming_height_floor.remove(&idx);
            }
            let h = lines.len().min(u16::MAX as usize) as u16;
            let old_height = state.virtual_list.get_height(idx);
            let prefix_height = running_prefix;
            state.virtual_list.set_height(idx, h);
            // 高度变化不能把用户正在看的内容整体推走。auto-follow 时滚动位置
            // 会在 app/mod.rs 按底部重新计算；只有用户主动往上看时，才补偿
            // 位于当前视口上方条目的高度差。
            if !state.auto_follow && prefix_height < state.scroll && old_height != h {
                if h > old_height {
                    state.scroll = state.scroll.saturating_add((h - old_height) as usize);
                } else {
                    state.scroll = state.scroll.saturating_sub((old_height - h) as usize);
                }
            }
            // Ensure last_item_heights has capacity before setting
            while state.last_item_heights.len() <= idx {
                state.last_item_heights.push(0);
            }
            state.last_item_heights[idx] = h;
            if has_live_text {
                state.last_rendered_stream_key.insert(idx, current_key);
            } else {
                state.last_rendered_stream_key.remove(&idx);
            }
            // 流式、落针和完成态共享同一份可选取文本及高度；无变化时仍复用缓存。
            state.rendered_cache.insert(idx, (h, lines.clone()));
            state.virtual_list.clear_dirty(idx);
            if can_patch {
                changes.push((idx, old_offset, old_heights[idx] as usize, lines));
            } else {
                all_lines.extend(lines);
            }
        } else if !can_patch {
            // 未变化条目：整份拼接时才需要克隆进新文档。
            if let Some((_, lines)) = state.rendered_cache.get(&idx) {
                all_lines.extend(lines.clone());
            }
        }
        // 本条目高度已定稿（stale 分支刚写入，非 stale 分支沿用缓存值），
        // 累加进前缀和供下一个条目使用。
        running_prefix += state.virtual_list.get_height(idx) as usize;
        old_offset += old_heights.get(idx).copied().unwrap_or(0) as usize;
    }

    if can_patch {
        let mut cache = previous.unwrap();
        {
            let document = std::rc::Rc::make_mut(&mut cache.lines);
            // 从后往前替换：后面的偏移不受前面增删行数影响。未变化条目的行原地
            // 保留，只有被重渲染的条目需要搬进文档。
            for (idx, offset, old_len, mut new_lines) in changes.into_iter().rev() {
                if selection.is_some() {
                    apply_selection_highlight(&mut new_lines, idx, 0, state);
                }
                document.splice(offset..offset + old_len, new_lines);
            }
        }
        return cache.lines;
    }

    // Apply text selection highlighting to visible entries
    if state.text_selection.has_selection() {
        let mut offset = 0usize;
        for (entry_idx, &height) in state.last_item_heights.iter().enumerate() {
            let h = height as usize;
            if h > 0 && offset + h <= all_lines.len() {
                apply_selection_highlight(&mut all_lines[offset..offset + h], entry_idx, 0, state);
            }
            offset += h;
        }
    }

    // Note: last_item_heights is already set correctly in the loop above
    // Do NOT sync from virtual_list here as it may have stale values

    std::rc::Rc::new(all_lines)
}

/// 曾经的死函数 `render_chat_history` 已于 2026-10-13 删除。**不要在这里找聊天区的渲染逻辑。**
///
/// 它是 `render_chat_lines` + `write_lines_to_buffer` 之前的旧实现，`ui/app/mod.rs`
/// 里真正跑的是那条路径。它内部唯一值得留的逻辑 —— 右侧滚动条与
/// `chat_scrollbar_state` 的更新 —— 也跟着一起落下了，于是长会话里没有任何位置指示。
/// 现在这段逻辑在 `ui/app/mod.rs` 的活路径上（见那里的"滚动条"注释）。
///
/// `#![allow(dead_code)]` 让它能一直躺在树里不被发现：上面那条 bug 就是这么来的。
/// 同类待查对象：`interrupted.rs`（6 个函数零调用）、`global_search.rs`、
/// `theme_picker.rs`、`memory_usage.rs`、`pr_badge.rs`、`cache_pill.rs`。
/// 从主会话中已绑定任务身份的原始派单读取范围，不用短摘要猜测需求。
fn delegated_scope_from_main(state: &ChatState, task_id: &str) -> Option<String> {
    state.chat_history.iter().find_map(|entry| {
        if let Some(scope) = entry.agent_delegated_scopes.get(task_id) {
            return Some(scope.clone());
        }
        if entry.agent_task_id.as_deref() != Some(task_id) {
            return None;
        }
        entry.tool_call.as_ref()?.delegated_scope()
    })
}

/// 渲染后台代理详情：main 的原始需求范围、统计及子转录共用真实聊天绘制路径。
/// 找不到任务时退回主会话；子条目继续复用工具与消息的 block 构造器。
fn render_teammate_header(state: &ChatState, area_width: u16) -> Option<Vec<Line<'static>>> {
    let task_id = state.viewing_agent_task_id.as_deref()?;
    let info = state.active_agent_tasks.get(task_id)?;
    let theme = state.theme_manager.current();

    let label = info.name.as_deref().unwrap_or(info.agent_type.as_str());
    let delegated_scope = delegated_scope_from_main(state, task_id);
    let scope_label = crate::core::i18n::t1("ui.agent.from_main");
    let desc = if delegated_scope.is_some() {
        scope_label.as_str()
    } else {
        info.task_description
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(info.description.as_str())
    };

    // 「部分完成」是运行时的单独终态（界面状态仍映射为 Failed，只靠摘要标记识别），
    // 用警告色和独立标签与真正的失败区分，卡片与选择器保持同一套语义。
    let partial = info.is_partial_completion();
    let status_color = if partial {
        theme.warning
    } else {
        match info.status {
            crate::types::AgentTaskStatus::Running => theme.warning,
            crate::types::AgentTaskStatus::Completed => theme.success,
            crate::types::AgentTaskStatus::Failed | crate::types::AgentTaskStatus::Rejected => {
                theme.error
            }
            crate::types::AgentTaskStatus::Background => theme.info,
            crate::types::AgentTaskStatus::Killed => theme.inactive,
            crate::types::AgentTaskStatus::Paused => theme.warning,
        }
    };
    let status_badge = partial
        .then(|| crate::core::i18n::t1("agent.partial"))
        .unwrap_or_default();

    let hint = "Esc to return";
    // 已完成统计与在途调用分开呈现，不能把正在运行的第一条工具显示成零次活动。
    let completed = crate::core::i18n::t1("ui.agent.tools_completed")
        .replace("{count}", &info.tool_use_count.to_string());
    let running_count = info.running_tool_count();
    let mut stats = format!(
        "{} · {}",
        super::agent_group_render::format_duration(info.elapsed()),
        completed,
    );
    if running_count > 0 {
        let running = crate::core::i18n::t1("ui.agent.tools_running")
            .replace("{count}", &running_count.to_string());
        stats.push_str(&format!(" · {running}"));
    }
    let display_width = crate::ui::utils::render::display_width;
    let fixed = display_width("⏵ ")
        + display_width(label)
        + display_width(" — ")
        + display_width(&stats)
        + display_width(hint)
        + 4;
    let desc_width = (area_width as usize).saturating_sub(fixed);
    let desc_shown = crate::ui::utils::render::truncate_to_display_width(desc, desc_width);

    let mut header = vec![
        Span::styled("⏵ ", Style::default().fg(status_color)),
        Span::styled(
            label.to_string(),
            Style::default()
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if !status_badge.is_empty() {
        header.push(Span::styled(
            format!(" [{status_badge}]"),
            Style::default()
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if !desc_shown.is_empty() {
        header.push(Span::styled(
            format!(" — {}", desc_shown),
            Style::default().fg(theme.foreground),
        ));
    }
    header.push(Span::styled(
        format!(" · {}", stats),
        Style::default().fg(theme.inactive),
    ));
    let used: usize = header
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let hint_width = display_width(hint);
    if (area_width as usize) > used + hint_width + 2 {
        let pad = area_width as usize - used - hint_width - 1;
        header.push(Span::styled(" ".repeat(pad), Style::default()));
    } else {
        header.push(Span::styled("  ", Style::default()));
    }
    header.push(Span::styled(hint, Style::default().fg(theme.inactive)));

    let header_width: usize = header.iter().map(|span| display_width(&span.content)).sum();
    let mut lines = if header_width > area_width as usize {
        // 窄终端优先保留有语义的状态，不能把新增的在途计数裁到屏幕外。
        let title = if status_badge.is_empty() {
            format!("⏵ {label} — {desc}")
        } else {
            format!("⏵ {label} [{status_badge}] — {desc}")
        };
        let mut compact = vec![Line::from(Span::styled(
            crate::ui::utils::render::truncate_to_display_width(&title, area_width as usize),
            Style::default()
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        ))];
        for text in stats.split(" · ").chain(std::iter::once(hint)) {
            for wrapped in crate::ui::utils::text::wrap_detail(text, area_width.max(1) as usize) {
                compact.push(Line::from(Span::styled(
                    wrapped,
                    Style::default().fg(theme.inactive),
                )));
            }
        }
        compact.push(Line::from(""));
        compact
    } else {
        vec![Line::from(header), Line::from("")]
    };

    if let Some(scope) = delegated_scope {
        // 需求范围是调用方原文，完整折行；不能被标题截断或由子代理活动替换。
        for wrapped in crate::ui::utils::text::wrap_detail(
            &scope,
            area_width.saturating_sub(2).max(1) as usize,
        ) {
            lines.push(Line::from(Span::styled(
                format!("  {wrapped}"),
                Style::default().fg(theme.foreground),
            )));
        }
        lines.push(Line::from(""));
    }

    if matches!(
        info.status,
        crate::types::AgentTaskStatus::Failed
            | crate::types::AgentTaskStatus::Killed
            | crate::types::AgentTaskStatus::Paused
            | crate::types::AgentTaskStatus::Completed
    ) {
        if let Some(reason) = info
            .last_tool_info
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "Done")
        {
            let banner_width = area_width.saturating_sub(4).max(10) as usize;
            let banner = crate::ui::utils::text::truncate_display(
                &reason.split_whitespace().collect::<Vec<_>>().join(" "),
                banner_width,
            );
            lines.push(Line::from(Span::styled(
                format!("  {}", banner),
                Style::default().fg(status_color),
            )));
            lines.push(Line::from(""));
        }
    }

    if info.sub_entries.is_empty() {
        let stopped_label = crate::core::i18n::t1("agent.killed");
        let detail = match info.status {
            crate::types::AgentTaskStatus::Failed | crate::types::AgentTaskStatus::Rejected => {
                info.last_tool_info.as_deref().unwrap_or("Task failed")
            }
            crate::types::AgentTaskStatus::Completed => "Task completed without tool calls",
            crate::types::AgentTaskStatus::Killed => stopped_label.as_str(),
            crate::types::AgentTaskStatus::Paused => info
                .last_tool_info
                .as_deref()
                .unwrap_or("Paused — resumable"),
            crate::types::AgentTaskStatus::Running | crate::types::AgentTaskStatus::Background => {
                info.last_tool_info
                    .as_deref()
                    .unwrap_or("Waiting for the first tool call…")
            }
        };
        for wrapped in crate::ui::utils::text::wrap_detail(
            detail,
            area_width.saturating_sub(2).max(1) as usize,
        ) {
            lines.push(Line::from(Span::styled(
                format!("  {}", wrapped),
                Style::default().fg(status_color),
            )));
        }
        return Some(lines);
    }

    Some(lines)
}

/// 在详情页末尾渲染终态/暂停交接报告（含部分成果、证据、未完成项与下一步）。
/// 放在转录之后：用户打开详情默认看到底部，第一眼就是结果与可执行动作，不必向上翻几屏工具调用。
pub(crate) fn render_teammate_handoff_summary(
    info: &crate::ui::state::AgentTaskInfo,
    area_width: u16,
) -> Vec<Line<'static>> {
    let Some(summary) = info
        .handoff_summary
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return Vec::new();
    };
    let theme = crate::ui::themes::ThemeManager::current_theme();
    let wrap = area_width.saturating_sub(4).max(10) as usize;
    let mut lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!(
                "── {} ──",
                crate::core::i18n::t1("ui.agent.handoff_section")
            ),
            Style::default()
                .fg(theme.warning)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    // 交接报告的 reason / partial_result / evidence 来自子代理输出，渲染前
    // 必须过滤控制字符，不能直接把原始文本交给 Markdown 渲染器。
    let clean = crate::ui::utils::text::sanitize_agent_transcript_text(summary);
    lines.extend(crate::utils::markdown_parser::render_markdown_to_lines(
        &clean, wrap,
    ));
    lines.push(Line::from(""));
    lines
}

fn render_teammate_entry(
    state: &ChatState,
    entries: &[crate::types::ChatEntry],
    idx: usize,
    area_width: u16,
) -> Vec<Line<'static>> {
    let sub = &entries[idx];
    if entry_is_hidden(state, sub) {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if entry_leading_blank_rows(state, entries, idx) > 0 {
        lines.push(Line::from(""));
    }
    let blocks = if super::tool_render::is_tool_entry(sub) {
        super::tool_render::render_tool_entry_blocks(
            state,
            sub,
            usize::MAX,
            area_width,
            false,
            false,
            false,
        )
    } else {
        // 子条目不参与主历史的下标、展开态和打字机进度。
        super::message_render::render_non_tool_entry_blocks(
            state,
            sub,
            usize::MAX,
            area_width.saturating_sub(2) as usize,
            true,
        )
    };
    lines.extend(blocks.into_iter().flatten());
    lines
}

pub(crate) fn render_teammate_view(
    state: &ChatState,
    area_width: u16,
) -> Option<Vec<Line<'static>>> {
    let mut lines = render_teammate_header(state, area_width)?;
    let info = state
        .active_agent_tasks
        .get(state.viewing_agent_task_id.as_deref()?)?;
    for idx in 0..info.sub_entries.len() {
        lines.extend(render_teammate_entry(
            state,
            &info.sub_entries,
            idx,
            area_width,
        ));
    }
    lines.extend(render_teammate_handoff_summary(info, area_width));
    Some(lines)
}

/// 这条 entry 前面要不要垫一行空行（0 或 1）。
///
/// 渲染与鼠标命中测试必须用**同一份**判断：工具头渲染出来是
/// `[前导空行] + [● 工具名(参数)]`，两处各算一次的话，命中测试会跟屏幕上
/// 的那一行错开 —— 于是「点工具名」打空，点工具名上面那行空白反而有反应。
///
/// 规则：新工具调用前固定垫一行；同一调用的确认与结果紧随其后。
/// 其他消息除首条外垫一行，Agent 任务条目之间保持连续。
pub fn leading_blank_rows(state: &ChatState, entry_idx: usize) -> usize {
    if entry_is_hidden(state, &state.chat_history[entry_idx]) {
        return 0;
    }
    let Some(previous) = state.chat_history[..entry_idx]
        .iter()
        .rfind(|entry| !entry_is_hidden(state, entry))
    else {
        return 0;
    };
    let current = &state.chat_history[entry_idx];
    entry_pair_blank_rows(current, previous)
}

fn entry_is_hidden(state: &ChatState, entry: &crate::types::ChatEntry) -> bool {
    entry_is_hidden_for(state, entry, state.is_transcript_mode)
}

/// 与 [`entry_is_hidden`] 同义，但 transcript 模式由调用方显式给出。
///
/// transcript 切换时需要用「旧模式下的隐藏判定」找出真正受影响的条目，
/// 而不去动整个 `ChatState`。
fn entry_is_hidden_for(
    state: &ChatState,
    entry: &crate::types::ChatEntry,
    transcript_mode: bool,
) -> bool {
    (!transcript_mode && super::tool_render::is_hidden_task_query(entry))
        || agent_tool_is_represented_for(state, entry, transcript_mode)
}

/// 只有具有真实任务身份和实际进度条目的 Agent 调用才被摘要替代。
/// 完整转录仍保留原始结果；授权拒绝、启动失败等未生成任务的调用始终可见。
fn agent_tool_is_represented_for(
    state: &ChatState,
    entry: &crate::types::ChatEntry,
    transcript_mode: bool,
) -> bool {
    if transcript_mode
        || !matches!(
            entry.entry_type,
            ChatEntryType::ToolCall | ChatEntryType::ToolResult
        )
    {
        return false;
    }
    // 输出查询不是新的命令；仅在查询成功且已有同一 Bash 任务卡片时去掉查询壳。
    // 不把参数里的 task_id 写成来源调用身份，查询失败仍须保留自己的工具块。
    let query_task_id = entry.tool_call.as_ref().and_then(|call| {
        if !matches!(
            crate::core::tools::constants::resolve_registered_tool_name(&call.function.name),
            "BashTaskOutput" | "TaskOutput"
        ) || (entry.entry_type == ChatEntryType::ToolCall
            && entry.status != Some(crate::types::EntryStatus::Success))
            || matches!(
                entry.status,
                Some(
                    crate::types::EntryStatus::Error
                        | crate::types::EntryStatus::SoftError
                        | crate::types::EntryStatus::Warning
                        | crate::types::EntryStatus::Cancelled
                )
            )
            || (entry.entry_type == ChatEntryType::ToolResult
                && !entry
                    .tool_result
                    .as_ref()
                    .is_some_and(|result| result.success))
        {
            return None;
        }
        let args: serde_json::Value = serde_json::from_str(&call.function.arguments).ok()?;
        let task_id = args.get("task_id")?.as_str()?;
        state
            .active_agent_tasks
            .get(task_id)
            .filter(|info| info.agent_type == "BashTask")
            .map(|_| task_id.to_string())
    });
    let Some(task_id) = query_task_id.as_ref().or(entry.agent_task_id.as_ref()) else {
        return false;
    };
    state.active_agent_tasks.get(task_id).is_some_and(|info| {
        state.chat_history.get(info.entry_idx).is_some_and(|task| {
            (task.entry_type == ChatEntryType::AgentTask
                && task.agent_task_id.as_ref() == Some(task_id))
                || (task.entry_type == ChatEntryType::AgentGroup
                    && task
                        .agent_task_ids
                        .as_ref()
                        .is_some_and(|ids| ids.contains(task_id)))
        })
    })
}

/// transcript 模式切换后真正需要重渲染的条目下标。
///
/// transcript 模式只影响以下渲染输入：
/// - [`entry_is_hidden`]：TaskList/TaskGet 查询壳与已被任务卡片替代的 Agent 工具调用；
/// - 前导空行：隐藏条目的出现/消失会改变其后第一条可见条目的间距；
/// - `AgentTask` / `AgentGroup` 卡片（统计、子条目摊开与摘要截断）；
/// - 常驻 Todo 面板下 `TodoWrite` 成功结果的“已更新 N 项”回执；
/// - 思考块展开态（transcript 下强制展开，切换后恢复折叠）。
///
/// 其余条目（普通消息、Bash/Grep/Edit 等工具、欢迎抬头等）的渲染与
/// transcript 无关，切换时保留其 `rendered_cache`，只让受影响条目重渲染。
pub(crate) fn transcript_mode_affected_entries(
    state: &ChatState,
    was_transcript: bool,
    expanded_changed: &[usize],
) -> Vec<usize> {
    let now_transcript = state.is_transcript_mode;
    let entries = &state.chat_history;
    let mut affected = Vec::new();
    let mut previous_old: Option<usize> = None;
    let mut previous_new: Option<usize> = None;
    for (idx, entry) in entries.iter().enumerate() {
        let hidden_old = entry_is_hidden_for(state, entry, was_transcript);
        let hidden_new = entry_is_hidden_for(state, entry, now_transcript);
        let blank_old = if hidden_old {
            0
        } else {
            previous_old
                .map(|prev| entry_pair_blank_rows(entry, &entries[prev]))
                .unwrap_or(0)
        };
        let blank_new = if hidden_new {
            0
        } else {
            previous_new
                .map(|prev| entry_pair_blank_rows(entry, &entries[prev]))
                .unwrap_or(0)
        };
        let entry_affected = hidden_old != hidden_new
            || blank_old != blank_new
            || entry_renders_with_transcript(state, entry, was_transcript, now_transcript)
            || expanded_changed.contains(&idx);
        if entry_affected {
            affected.push(idx);
        }
        if !hidden_old {
            previous_old = Some(idx);
        }
        if !hidden_new {
            previous_new = Some(idx);
        }
    }
    affected
}

/// 该条目的渲染结果是否直接读取 `is_transcript_mode`。
fn entry_renders_with_transcript(
    state: &ChatState,
    entry: &crate::types::ChatEntry,
    was_transcript: bool,
    now_transcript: bool,
) -> bool {
    if was_transcript == now_transcript {
        return false;
    }
    match entry.entry_type {
        ChatEntryType::AgentTask | ChatEntryType::AgentGroup => true,
        ChatEntryType::ToolResult => {
            // 常驻 Todo 面板可见时，TodoWrite 的成功结果在普通模式渲染为回执，
            // transcript 下摊开完整清单。
            entry.tool_call.as_ref().is_some_and(|call| {
                crate::core::tools::constants::resolve_registered_tool_name(&call.function.name)
                    == "TodoWrite"
            }) && entry
                .tool_result
                .as_ref()
                .is_some_and(|result| result.success)
        }
        ChatEntryType::GroupedToolUse => {
            entry
                .collapsed_entries
                .as_deref()
                .is_some_and(|sub_entries| {
                    sub_entries.iter().any(|sub| {
                        entry_is_hidden_for(state, sub, was_transcript)
                            != entry_is_hidden_for(state, sub, now_transcript)
                            || entry_renders_with_transcript(
                                state,
                                sub,
                                was_transcript,
                                now_transcript,
                            )
                    })
                })
        }
        _ => false,
    }
}

/// 主聊天、分组工具与队友转录共用同一套间距，不依赖各工具的输出长度或折叠提示。
fn entry_leading_blank_rows(
    state: &ChatState,
    entries: &[crate::types::ChatEntry],
    entry_idx: usize,
) -> usize {
    let Some(entry) = entries.get(entry_idx) else {
        return 0;
    };
    let Some(prev) = entries[..entry_idx]
        .iter()
        .rfind(|entry| !entry_is_hidden(state, entry))
    else {
        return 0;
    };
    entry_pair_blank_rows(entry, prev)
}

fn entry_pair_blank_rows(entry: &crate::types::ChatEntry, prev: &crate::types::ChatEntry) -> usize {
    // 调用头是新块的起点，确认回执与结果则附属于前面的工具块。
    let is_tool_sequence = matches!(
        entry.entry_type,
        ChatEntryType::ToolResult | ChatEntryType::ToolConfirmation
    ) && super::tool_render::is_tool_entry(prev);
    // Agent 任务条目之间不加空行
    let is_agent_sequence = matches!(
        entry.entry_type,
        ChatEntryType::AgentTask | ChatEntryType::AgentGroup
    ) && matches!(
        prev.entry_type,
        ChatEntryType::AgentTask | ChatEntryType::AgentGroup
    );
    if is_tool_sequence || is_agent_sequence {
        0
    } else {
        1
    }
}

/// 为展开详情补齐整行背板；真实写屏路径只读取 span，不继承 Line 的背景。
///
/// 专用背景为透明时复用主题 surface；只补背景，不改文字、状态色和 diff 高亮。
/// 空行也生成有样式的空格，保证缩进、折行及右侧留白不会露出页面底色。
pub(crate) fn apply_expanded_block_background(
    lines: &mut [Line<'static>],
    width: usize,
    background: Color,
    theme: &crate::ui::themes::theme::Theme,
) {
    let background = if background == Color::Reset {
        theme.user_message_bg
    } else {
        background
    };
    for line in lines {
        line.style = line.style.bg(background);
        for span in &mut line.spans {
            if matches!(span.style.bg, None | Some(Color::Reset)) {
                span.style = span.style.bg(background);
            }
        }
        let padding = width.saturating_sub(line.width());
        if padding > 0 {
            line.spans.push(Span::styled(
                " ".repeat(padding),
                Style::default().bg(background),
            ));
        }
    }
}

/// 渲染单个条目的完整行序列。`pub(crate)`：`store::get_selected_text` 在
/// rendered_cache 缺失时用它兜底重渲染，否则复制会静默失败。
pub(crate) fn render_entry_lines(
    state: &ChatState,
    entry_idx: usize,
    area_width: u16,
) -> Vec<Line<'static>> {
    let _theme_scope = crate::ui::themes::ThemeManager::enter_theme(state.theme_manager.current());
    let entry = &state.chat_history[entry_idx];
    if entry_is_hidden(state, entry) {
        return Vec::new();
    }
    let mut entry_lines: Vec<Line<'static>> = Vec::new();

    let prev_is_tool = entry_idx
        .checked_sub(1)
        .and_then(|i| state.chat_history.get(i))
        .map(super::tool_render::is_tool_entry)
        .unwrap_or(false);

    let prev_is_confirmation = entry_idx
        .checked_sub(1)
        .and_then(|i| state.chat_history.get(i))
        .map(|e| e.entry_type == ChatEntryType::ToolConfirmation)
        .unwrap_or(false);

    let next_is_tool = state
        .chat_history
        .get(entry_idx + 1)
        .map(super::tool_render::is_tool_entry)
        .unwrap_or(false);

    let is_tool = super::tool_render::is_tool_entry(entry);
    let wrap_width = area_width.saturating_sub(2) as usize;

    let mut blocks: Vec<Vec<Line<'static>>> = Vec::new();

    // ── 特殊条目分发 ──
    if entry.entry_type == ChatEntryType::AgentTask {
        blocks.extend(super::agent_task_render::render_agent_task_entry(
            state, entry, area_width, entry_idx,
        ));
    } else if entry.entry_type == ChatEntryType::AgentGroup {
        blocks.extend(super::agent_group_render::render_agent_group(
            state, entry, area_width,
        ));
    } else if entry.entry_type == ChatEntryType::CollapsedGroup {
        blocks.extend(
            super::collapsed_group::render_collapsed_group(state, entry, area_width as usize)
                .into_iter()
                .map(|line| vec![line]),
        );
    } else if entry.entry_type == ChatEntryType::GroupedToolUse {
        // 分组工具调用：展开显示子条目
        if let Some(sub_entries) = &entry.collapsed_entries {
            for (idx, sub) in sub_entries.iter().enumerate() {
                if super::tool_render::is_tool_entry(sub) {
                    if entry_is_hidden(state, sub) {
                        continue;
                    }
                    if entry_leading_blank_rows(state, sub_entries, idx) > 0 {
                        blocks.push(vec![Line::from("")]);
                    }
                    blocks.extend(super::tool_render::render_tool_entry_blocks(
                        state, sub, entry_idx, area_width, false, false, false,
                    ));
                }
            }
        }
    } else if is_tool {
        blocks.extend(super::tool_render::render_tool_entry_blocks(
            state,
            entry,
            entry_idx,
            area_width,
            prev_is_tool,
            next_is_tool,
            prev_is_confirmation,
        ));
    } else {
        blocks.extend(super::message_render::render_non_tool_entry_blocks(
            state, entry, entry_idx, wrap_width, false,
        ));
    }

    for b in blocks {
        entry_lines.extend(b);
    }

    // 间距与鼠标命中共用 leading_blank_rows：新调用分块，确认和结果不拆开。
    if !entry_lines.is_empty() && leading_blank_rows(state, entry_idx) > 0 {
        entry_lines.insert(0, Line::from(""));
    }

    // Coalesce adjacent spans with same style to reduce rendering overhead
    for line in &mut entry_lines {
        if line.spans.len() > 1 {
            let mut new_spans = Vec::with_capacity(line.spans.len());
            let mut current_span: Option<Span> = None;

            for span in line.spans.drain(..) {
                if span.content.is_empty() {
                    continue;
                }

                if let Some(mut curr) = current_span.take() {
                    if curr.style == span.style {
                        // 原地合并：Cow 已持有内容时 to_mut() 不再重新分配整段字符串。
                        curr.content.to_mut().push_str(span.content.as_ref());
                        current_span = Some(curr);
                    } else {
                        // Push previous, start new
                        new_spans.push(curr);
                        current_span = Some(span);
                    }
                } else {
                    current_span = Some(span);
                }
            }
            if let Some(curr) = current_span {
                new_spans.push(curr);
            }
            line.spans = new_spans;
        }
    }

    entry_lines
}

#[cfg(test)]
mod typewriter_cache_tests {
    use super::*;
    use crate::runtime::messages::{StreamMessage, StreamStartKind};
    use crate::ui::services::stream::handle_stream_update;

    async fn finishing_answer(width: u16) -> ChatState {
        let mut state = ChatState::test_fixture();
        state.chat_history.clear();
        state.typewriter.enabled = true;
        state.typewriter.cps = 1.0;
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        for update in [
            StreamMessage::Start {
                message_id: 42,
                kind: StreamStartKind::UserTurn {
                    model: "test".into(),
                },
            },
            StreamMessage::TextDelta {
                message_id: 42,
                content: "完整的中文回答与 **Markdown** 混排。\n\n8. Snapshot tests: `src/ui/test_support`\n\nTAIL_MARKER".into(),
            },
        ] {
            handle_stream_update(&mut state, update, &tx).await.unwrap();
        }
        assert_eq!(state.chat_history.len(), 1);
        // 首次宽度初始化会清空打字机；先固定宽度，只测试流结束后的缓存生命周期。
        state.last_terminal_width = width;
        assert!(state.typewriter.advance(&state.chat_history));
        render_chat_lines(&mut state, width);
        handle_stream_update(&mut state, StreamMessage::Done { message_id: 42 }, &tx)
            .await
            .unwrap();
        assert_eq!(state.chat_history[0].is_streaming, Some(false));
        assert!(state.typewriter.has_pending_reveal(&state.chat_history));
        // 收到 Done 后先画一次，复现完成态缓存保存了正文前缀的时序。
        render_chat_lines(&mut state, width);
        state
    }

    #[tokio::test]
    async fn done_keeps_revealing_text_through_the_real_document_cache() {
        for width in [18, 44, 96] {
            let mut state = finishing_answer(width).await;
            let total = state.chat_history[0].content.chars().count();
            for _ in 0..total {
                assert!(state.typewriter.advance(&state.chat_history));
                let expected = render_entry_lines(&state, 0, width);
                let actual = render_chat_lines(&mut state, width);
                assert_eq!(*actual, expected, "width={width}");
                assert_eq!(state.last_item_heights[0] as usize, actual.len());
                assert_eq!(state.virtual_list.item_height(0) as usize, actual.len());
                if !state.typewriter.has_pending_reveal(&state.chat_history) {
                    break;
                }
            }
            assert!(!state.typewriter.has_pending_reveal(&state.chat_history));
            let lines = render_chat_lines(&mut state, width);
            let area = Rect::new(0, 0, width, lines.len() as u16);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            crate::ui::utils::render::write_lines_to_buffer(&mut buffer, area, &lines, 0);
            let painted: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
            assert!(painted.contains("TAIL_MARKER"), "width={width}");
            let reused = render_chat_lines(&mut state, width);
            assert!(std::rc::Rc::ptr_eq(&lines, &reused));
            // 追平后的下一次 tick 回收进度，缓存仍须保留全文，并恢复稳定复用。
            state.typewriter.advance(&state.chat_history);
            assert_eq!(state.typewriter.shown(0), None);
            let retired = render_chat_lines(&mut state, width);
            assert_eq!(*retired, *lines);
            assert!(!state.last_rendered_stream_key.contains_key(&0));
            let reused = render_chat_lines(&mut state, width);
            assert!(std::rc::Rc::ptr_eq(&retired, &reused));
        }
    }

    #[tokio::test]
    async fn retiring_typewriter_progress_refreshes_the_finished_prefix_cache() {
        let mut state = finishing_answer(44).await;
        state.typewriter.reset();
        let expected = render_entry_lines(&state, 0, 44);
        let actual = render_chat_lines(&mut state, 44);
        assert_eq!(*actual, expected);
        assert!(!state.last_rendered_stream_key.contains_key(&0));
    }

    #[test]
    fn streaming_progress_refreshes_but_unchanged_frames_reuse_the_document() {
        let mut state = ChatState::test_fixture();
        state.chat_history =
            vec![
                crate::types::ChatEntry::assistant("Streaming answer with a tail still arriving")
                    .with_streaming(true),
            ];
        state.last_terminal_width = 44;
        state.typewriter.enabled = true;
        state.typewriter.cps = 1.0;
        state.typewriter.advance(&state.chat_history);
        let first = render_chat_lines(&mut state, 44);
        let unchanged = render_chat_lines(&mut state, 44);
        assert!(std::rc::Rc::ptr_eq(&first, &unchanged));
        state.typewriter.advance(&state.chat_history);
        let advanced = render_chat_lines(&mut state, 44);
        assert_ne!(*first, *advanced);
        assert_eq!(*advanced, render_entry_lines(&state, 0, 44));
        assert!(state.streaming_height_floor.contains_key(&0));
        assert!(!state.virtual_list.is_dirty(0));
    }

    /// 无新输出的长工具也必须穿过文档和条目两层缓存刷新运行灯。
    #[test]
    fn silent_tool_keeps_animating_through_both_chat_caches() {
        use crate::types::{ChatEntry, EntryStatus, StarToolCall, StarToolCallFunction};
        use std::time::{Duration, Instant};

        for width in [24, 44, 96] {
            let mut state = ChatState::test_fixture();
            state.typewriter.enabled = false;
            let call = StarToolCall {
                id: "silent-build".into(),
                call_type: "function".into(),
                function: StarToolCallFunction {
                    name: "Bash".into(),
                    arguments: r#"{"command":"cargo build"}"#.into(),
                },
            };
            state.chat_history = vec![ChatEntry::tool_call("", call).with_streaming(true)];
            state.tool_started_at.insert(
                "silent-build".into(),
                Instant::now() - Duration::from_secs(300),
            );
            let first = render_chat_lines(&mut state, width);
            let first_height = state.last_item_heights.clone();
            let text = |lines: &[Line<'_>]| -> String {
                lines
                    .iter()
                    .flat_map(|line| &line.spans)
                    .map(|span| span.content.as_ref())
                    .collect()
            };
            let first_text = text(&first);
            state.tool_started_at.insert(
                "silent-build".into(),
                Instant::now() - Duration::from_millis(300_800),
            );
            let later = render_chat_lines(&mut state, width);
            assert_ne!(first[0].spans[0].style.fg, later[0].spans[0].style.fg);
            assert_eq!(text(&later), first_text);
            assert_eq!(state.last_item_heights, first_height);
            let area = Rect::new(0, 0, width, later.len() as u16);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            crate::ui::utils::render::write_lines_to_buffer(&mut buffer, area, &later, 0);
            assert_eq!(buffer[(0, 0)].fg, later[0].spans[0].style.fg.unwrap());

            // 取消只改状态而无新输出时，缓存仍须立即变为警告灯。
            state.cancelling_since = Some(Instant::now());
            let cancelling = render_chat_lines(&mut state, width);
            assert_eq!(
                cancelling[0].spans[0].style.fg,
                Some(state.theme_manager.current().warning)
            );
            state.cancelling_since = None;
            state.tool_started_at.clear();
            state.chat_history[0].is_streaming = Some(false);
            state.chat_history[0].status = Some(EntryStatus::Success);
            let done = render_chat_lines(&mut state, width);
            assert_eq!(
                done[0].spans[0].style.fg,
                Some(state.theme_manager.current().tool_success)
            );
            state.animation_tick += 100;
            let reused = render_chat_lines(&mut state, width);
            assert!(std::rc::Rc::ptr_eq(&done, &reused), "终态不再消耗动画重绘");
        }
    }

    #[test]
    fn thinking_header_uses_terminal_background_through_live_chat_writer() {
        use ratatui::style::{Color, Modifier};
        for streaming in [false, true] {
            for theme in [
                crate::ui::themes::Theme::default_dark(),
                crate::ui::themes::Theme::default_light(),
            ] {
                let mut state = ChatState::test_fixture();
                *state.theme_manager.current_mut() = theme;
                state.typewriter.enabled = false;
                state.chat_history = vec![crate::types::ChatEntry::assistant("")
                    .with_reasoning("Checking the implementation")
                    .with_streaming(streaming)];
                let lines = render_chat_lines(&mut state, 96);
                let header = lines
                    .iter()
                    .find(|line| {
                        line.spans.iter().any(|span| {
                            span.content.contains("Thinking") || span.content.contains("Thought")
                        })
                    })
                    .expect("thinking header");
                // 相邻同样式的标记与标签会合并，不能按固定 span 数量识别头部。
                let label = header.spans.first().expect("thinking label");
                assert_eq!(label.style.bg, None);
                assert!(!label.style.add_modifier.contains(Modifier::ITALIC));
                let area = Rect::new(0, 0, 96, 1);
                let mut buffer = ratatui::buffer::Buffer::empty(area);
                buffer.set_style(area, ratatui::style::Style::default().bg(Color::Black));
                crate::ui::utils::render::write_lines_to_buffer(
                    &mut buffer,
                    area,
                    std::slice::from_ref(header),
                    0,
                );
                let label_width = label.width();
                for x in 0..label_width as u16 {
                    assert_eq!(buffer[(x, 0)].bg, Color::Reset);
                    assert!(!buffer[(x, 0)].modifier.contains(Modifier::ITALIC));
                }
            }
        }
    }

    #[test]
    fn layout_changes_preserve_revealed_streaming_text() {
        use crate::types::ChatEntry;
        use crate::ui::events::mouse::try_toggle_on_click;
        let mut state = ChatState::test_fixture();
        state.typewriter.enabled = true;
        state.typewriter.cps = 10.0;
        state.chat_history =
            vec![
                ChatEntry::assistant("Visible answer continues without replay. ".repeat(20))
                    .with_reasoning("Reasoning details")
                    .with_streaming(true),
            ];
        state.typewriter.advance(&state.chat_history);
        let first = state
            .typewriter
            .preview(0, &state.chat_history[0].content)
            .into_owned();
        let shown = state.typewriter.shown(0);
        assert!(shown.is_some_and(|count| count > 0));
        let assert_progress = |state: &mut ChatState, width| {
            render_chat_lines(state, width);
            assert_eq!(state.typewriter.shown(0), shown);
            assert_eq!(
                state.typewriter.preview(0, &state.chat_history[0].content),
                first
            );
        };
        assert_progress(&mut state, 96);
        assert!(try_toggle_on_click(&mut state, 0, 0));
        assert_progress(&mut state, 96);
        state.typewriter.advance(&state.chat_history);
        assert!(state.typewriter.shown(0).unwrap() >= shown.unwrap());
        let shown = state.typewriter.shown(0);
        let preview = state
            .typewriter
            .preview(0, &state.chat_history[0].content)
            .into_owned();
        for _ in 0..2 {
            assert!(try_toggle_on_click(&mut state, 0, 0));
            state.toggle_transcript_mode();
            render_chat_lines(&mut state, 44);
            state.enter_teammate_view("test-agent");
            state.exit_teammate_view();
            render_chat_lines(&mut state, 96);
            assert_eq!(state.typewriter.shown(0), shown);
            assert_eq!(
                state.typewriter.preview(0, &state.chat_history[0].content),
                preview
            );
        }
        state.clear_cache();
        assert_eq!(
            state.typewriter.shown(0),
            None,
            "session reset clears old progress"
        );
    }

    #[test]
    fn thinking_marker_animates_then_freezes_without_a_completion_jump() {
        use crate::types::ChatEntry;
        use crate::ui::components::common::spinner::get_thinking_marker_frame;
        use crate::ui::services::stream::finalize_entry_streaming;

        let marker_of = |lines: &[Line<'_>]| {
            lines
                .iter()
                .flat_map(|line| &line.spans)
                .find_map(|span| span.content.chars().next())
                .unwrap()
        };
        for width in [24, 44, 96] {
            for expanded in [false, true] {
                for tick in [0, 3, 6, 9, 12, 15] {
                    let mut state = ChatState::test_fixture();
                    state.typewriter.enabled = false;
                    state.chat_history = vec![ChatEntry::assistant("")
                        .with_reasoning("Checking the implementation")
                        .with_streaming(true)];
                    state.chat_history[0].reasoning_started_at =
                        Some(std::time::Instant::now() - std::time::Duration::from_secs(5));
                    if expanded {
                        state.expanded_thinking_indices.insert(0);
                    }
                    state.animation_tick = tick;
                    let first = render_chat_lines(&mut state, width);
                    let height = state.last_item_heights.clone();
                    assert_eq!(
                        marker_of(&first).to_string(),
                        get_thinking_marker_frame(tick)
                    );
                    state.animation_tick += 1;
                    let unchanged = render_chat_lines(&mut state, width);
                    assert!(std::rc::Rc::ptr_eq(&first, &unchanged));

                    // 没有新 token 也必须同时穿过文档缓存和条目缓存换帧。
                    state.animation_tick = tick + 3;
                    let animated = render_chat_lines(&mut state, width);
                    let last_marker = marker_of(&animated);
                    assert_ne!(marker_of(&first), last_marker);
                    assert_eq!(last_marker.to_string(), get_thinking_marker_frame(tick + 3));
                    assert_eq!(state.last_item_heights, height);
                    let area = Rect::new(0, 0, width, animated.len() as u16);
                    let mut buffer = ratatui::buffer::Buffer::empty(area);
                    crate::ui::utils::render::write_lines_to_buffer(
                        &mut buffer,
                        area,
                        &animated,
                        0,
                    );
                    assert_eq!(buffer[(0, 0)].symbol(), last_marker.to_string());

                    // 事件循环已推进时钟但尚未绘制：冻结的是屏幕上一帧，
                    // 不能借完成态之名再偷偷换一次字形。
                    state.animation_tick = tick + 6;
                    finalize_entry_streaming(&mut state, 0);
                    let finished = render_chat_lines(&mut state, width);
                    assert_eq!(marker_of(&finished), last_marker);
                    let text: String = finished
                        .iter()
                        .flat_map(|line| &line.spans)
                        .map(|span| span.content.as_ref())
                        .collect();
                    assert!(text.contains("Thought for"), "{text}");
                    state.animation_tick += 100;
                    finalize_entry_streaming(&mut state, 0);
                    let repeated = render_chat_lines(&mut state, width);
                    assert_eq!(marker_of(&repeated), last_marker);
                    let reused = render_chat_lines(&mut state, width);
                    assert!(std::rc::Rc::ptr_eq(&repeated, &reused));

                    // 缓存清空或窗口缩放后也不能退回固定的 ∴。
                    state.animation_tick += 100;
                    let resized = render_chat_lines(&mut state, width + 1);
                    assert_eq!(marker_of(&resized), last_marker);
                }
            }
        }
    }

    #[test]
    fn same_named_palette_changes_refresh_both_chat_caches() {
        use ratatui::style::Color;
        let mut state = ChatState::test_fixture();
        state.typewriter.enabled = false;
        state.chat_history = vec![
            crate::types::ChatEntry::assistant("# Heading\n\nBody `code`").with_streaming(false),
        ];
        let first = render_chat_lines(&mut state, 60);
        let reused = render_chat_lines(&mut state, 60);
        assert!(std::rc::Rc::ptr_eq(&first, &reused));
        let original_name = state.theme_manager.current().name.clone();
        let theme = state.theme_manager.current_mut();
        theme.primary = Color::Rgb(12, 34, 56);
        theme.code_fg = Color::Indexed(146);
        theme.code_bg = Color::Indexed(147);
        assert_eq!(theme.name, original_name);
        let expected_primary = theme.primary;
        let expected_code = theme.code_fg;
        let refreshed = render_chat_lines(&mut state, 60);
        assert!(!std::rc::Rc::ptr_eq(&first, &refreshed));
        assert_ne!(*first, *refreshed);
        assert_eq!(*refreshed, render_entry_lines(&state, 0, 60));
        assert!(refreshed
            .iter()
            .flat_map(|line| &line.spans)
            .any(
                |span| span.content.contains("Heading") && span.style.fg == Some(expected_primary)
            ));
        assert!(refreshed
            .iter()
            .flat_map(|line| &line.spans)
            .any(|span| span.content.contains("code") && span.style.fg == Some(expected_code)));
        let reused = render_chat_lines(&mut state, 60);
        assert!(std::rc::Rc::ptr_eq(&refreshed, &reused));
    }

    #[tokio::test]
    async fn changing_theme_keeps_pending_typewriter_progress() {
        let mut state = finishing_answer(44).await;
        let shown = state.typewriter.shown(0);
        let old = render_chat_lines(&mut state, 44);
        assert!(state.set_theme("light"));
        let refreshed = render_chat_lines(&mut state, 44);
        assert_eq!(state.typewriter.shown(0), shown);
        assert!(state.typewriter.has_pending_reveal(&state.chat_history));
        assert!(!std::rc::Rc::ptr_eq(&old, &refreshed));
        assert_eq!(*refreshed, render_entry_lines(&state, 0, 44));
        let text = |lines: &[Line<'_>]| lines.iter().map(Line::to_string).collect::<Vec<_>>();
        assert_eq!(text(&old), text(&refreshed));
    }

    #[test]
    fn finished_answers_without_pending_progress_keep_a_static_cache() {
        for enabled in [false, true] {
            let mut state = ChatState::test_fixture();
            state.chat_history = vec![crate::types::ChatEntry::assistant(
                "A complete answer without a pending reveal",
            )
            .with_streaming(false)];
            state.typewriter.enabled = enabled;
            let first = render_chat_lines(&mut state, 44);
            assert_eq!(*first, render_entry_lines(&state, 0, 44));
            assert!(!state.last_rendered_stream_key.contains_key(&0));
            assert!(!state.streaming_height_floor.contains_key(&0));
            let unchanged = render_chat_lines(&mut state, 44);
            assert!(std::rc::Rc::ptr_eq(&first, &unchanged));
        }
    }

    /// 展开/折叠一个思考块只失效它自己：其他条目的渲染缓存保留，
    /// 文档在原 `Rc<Vec<Line>>` 上原地修补，未变条目的行不重新分配。
    #[test]
    fn toggling_one_thinking_block_only_rerenders_that_entry() {
        use crate::types::ChatEntry;
        let mut state = ChatState::test_fixture();
        state.typewriter.enabled = false;
        state.chat_history = vec![
            ChatEntry::assistant("plain reply one"),
            ChatEntry::assistant("").with_reasoning("first reasoning line\nsecond reasoning line"),
            ChatEntry::assistant("plain reply two"),
        ];
        let row_of = |lines: &[Line<'_>], needle: &str| {
            lines
                .iter()
                .position(|line| line.to_string().contains(needle))
                .unwrap_or_else(|| panic!("找不到包含 {needle:?} 的行"))
        };
        let before = render_chat_lines(&mut state, 60);
        let document_ptr = std::rc::Rc::as_ptr(&before) as usize;
        let first_row = row_of(&before, "plain reply one");
        let first_ptr = before[first_row].spans[0].content.as_ptr() as usize;
        let third_row = row_of(&before, "plain reply two");
        let third_ptr = before[third_row].spans[0].content.as_ptr() as usize;
        assert!(state.rendered_cache.contains_key(&0));
        assert!(state.rendered_cache.contains_key(&1));
        assert!(state.rendered_cache.contains_key(&2));
        drop(before);

        assert!(!state.toggle_thinking_expansion(1));
        assert!(
            !state.rendered_cache.contains_key(&1),
            "被切换的条目必须失效"
        );
        assert!(
            state.rendered_cache.contains_key(&0) && state.rendered_cache.contains_key(&2),
            "其他条目的渲染缓存必须保留"
        );
        assert!(state.virtual_list.is_dirty(1));
        assert!(
            !state.virtual_list.is_dirty(0) && !state.virtual_list.is_dirty(2),
            "只有被切换的条目被标脏"
        );

        let expanded = render_chat_lines(&mut state, 60);
        assert_eq!(
            std::rc::Rc::as_ptr(&expanded) as usize,
            document_ptr,
            "结构未变时文档应原地修补，而不是重新分配整份 Vec"
        );
        let first_row = row_of(&expanded, "plain reply one");
        assert_eq!(
            expanded[first_row].spans[0].content.as_ptr() as usize,
            first_ptr,
            "前一条目未被重渲染/克隆"
        );
        let third_row = row_of(&expanded, "plain reply two");
        assert_eq!(
            expanded[third_row].spans[0].content.as_ptr() as usize,
            third_ptr,
            "后一条目未被重渲染/克隆"
        );
        let text: String = expanded
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("first reasoning line"), "{text}");
        assert!(text.contains("second reasoning line"), "{text}");
        assert!(text.contains("plain reply two"), "{text}");
        assert!(state.last_item_heights[1] > 2, "展开后的高度必须写回");

        // 再折叠回去：同样只动这一条，高度缩回。
        let expanded_height = state.last_item_heights[1];
        drop(expanded);
        assert!(state.toggle_thinking_expansion(1));
        let collapsed = render_chat_lines(&mut state, 60);
        assert!(state.last_item_heights[1] < expanded_height);
        let text: String = collapsed
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("first reasoning line"), "{text}");
    }

    /// transcript 模式切换只失效真正受影响的条目：隐藏/显示查询壳、
    /// Agent 卡片与思考块展开态会刷新，普通消息与无关工具块的缓存保留。
    #[test]
    fn toggle_transcript_mode_refreshes_affected_entries_and_keeps_unaffected_cache() {
        use crate::types::{ChatEntry, StarToolCall, StarToolCallFunction, ToolResult};
        let make_call = |id: &str, name: &str, args: &str| StarToolCall {
            id: id.into(),
            call_type: "function".into(),
            function: StarToolCallFunction {
                name: name.into(),
                arguments: args.into(),
            },
        };
        let mut state = ChatState::test_fixture();
        state.typewriter.enabled = false;
        state.chat_history = vec![
            ChatEntry::assistant("plain reply one"),
            ChatEntry::assistant("").with_reasoning("first reasoning line\nsecond reasoning line"),
            ChatEntry::tool_call("", make_call("query", "TaskList", "{}")),
            ChatEntry::tool_result(
                "3 tasks",
                make_call("query", "TaskList", "{}"),
                ToolResult {
                    success: true,
                    output: Some("3 tasks".into()),
                    error: None,
                    data: None,
                    llm_content: None,
                },
            ),
            ChatEntry::tool_call("", make_call("bash", "Bash", r#"{"command":"echo hi"}"#)),
            ChatEntry::tool_result(
                "hi",
                make_call("bash", "Bash", r#"{"command":"echo hi"}"#),
                ToolResult {
                    success: true,
                    output: Some("hi".into()),
                    error: None,
                    data: None,
                    llm_content: None,
                },
            ),
            ChatEntry::assistant("plain reply two"),
        ];
        let text = |lines: &[Line<'_>]| {
            lines
                .iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let collapsed = render_chat_lines(&mut state, 60);
        let collapsed_text = text(&collapsed);
        assert!(!collapsed_text.contains("TaskList"), "{collapsed_text}");
        assert!(!collapsed_text.contains("first reasoning line"));
        // 初始渲染后，所有条目都应进入 rendered_cache。
        for idx in 0..state.chat_history.len() {
            assert!(state.rendered_cache.contains_key(&idx), "entry {idx}");
        }
        drop(collapsed);

        assert!(state.toggle_transcript_mode());
        // 受影响：思考块（展开态变化）与 TaskList 查询壳（隐藏 → 可见）。
        assert!(!state.rendered_cache.contains_key(&1), "思考块需重渲染");
        assert!(
            !state.rendered_cache.contains_key(&2),
            "TaskList 调用需重渲染"
        );
        assert!(
            !state.rendered_cache.contains_key(&3),
            "TaskList 结果需重渲染"
        );
        assert!(state.virtual_list.is_dirty(2) && state.virtual_list.is_dirty(3));
        // 未受影响：普通消息与 Bash 工具对保留缓存。
        assert!(state.rendered_cache.contains_key(&0), "普通消息缓存应保留");
        assert!(state.rendered_cache.contains_key(&4), "Bash 调用缓存应保留");
        assert!(state.rendered_cache.contains_key(&5), "Bash 结果缓存应保留");
        assert!(state.rendered_cache.contains_key(&6), "普通消息缓存应保留");
        assert!(!state.virtual_list.is_dirty(0) && !state.virtual_list.is_dirty(4));
        assert!(!state.virtual_list.is_dirty(5) && !state.virtual_list.is_dirty(6));

        let expanded = render_chat_lines(&mut state, 60);
        let expanded_text = text(&expanded);
        assert!(
            expanded_text.contains("TaskList") && expanded_text.contains("first reasoning line"),
            "{expanded_text}"
        );
        assert!(
            expanded_text.contains("plain reply one") && expanded_text.contains("plain reply two")
        );
        // 重渲染后文档与逐条渲染结果一致，且未受影响条目仍复用缓存。
        let rebuilt: Vec<String> = (0..state.chat_history.len())
            .flat_map(|idx| render_entry_lines(&state, idx, 60))
            .map(|line| line.to_string())
            .collect();
        assert_eq!(text(&expanded), rebuilt.join("\n"));

        // 再切回普通模式：查询壳重新隐藏，普通消息缓存继续保留。
        assert!(!state.toggle_transcript_mode());
        assert!(!state.rendered_cache.contains_key(&2));
        assert!(!state.rendered_cache.contains_key(&3));
        assert!(state.rendered_cache.contains_key(&0));
        assert!(state.rendered_cache.contains_key(&4));
        let back = render_chat_lines(&mut state, 60);
        let back_text = text(&back);
        assert!(!back_text.contains("TaskList"), "{back_text}");
        assert!(!back_text.contains("first reasoning line"));
    }

    /// Agent 卡片与 Todo 回执同样受 transcript 模式影响，切换后必须刷新。
    #[test]
    fn toggle_transcript_mode_refreshes_agent_card_and_todo_receipt() {
        use crate::types::{
            ChatEntry, EntryStatus, StarToolCall, StarToolCallFunction, ToolResult,
        };
        let mut state = ChatState::test_fixture();
        state.typewriter.enabled = false;
        let mut card = ChatEntry::agent_task("task-transcript", "Explore")
            .with_agent_description("Locate input handlers");
        card.agent_tool_use_count = Some(12);
        card.agent_tokens = Some(2300);
        card.agent_status = Some(crate::types::AgentTaskStatus::Completed);
        card.agent_is_resolved = Some(true);
        let todo_call = StarToolCall {
            id: "todo".into(),
            call_type: "function".into(),
            function: StarToolCallFunction {
                name: "TodoWrite".into(),
                arguments: r#"{"todos":[{"content":"a","status":"pending"}]}"#.into(),
            },
        };
        let mut todo_result = ChatEntry::tool_result(
            "",
            todo_call,
            ToolResult {
                success: true,
                output: Some("ok".into()),
                error: None,
                data: None,
                llm_content: None,
            },
        );
        todo_result.status = Some(EntryStatus::Success);
        state.chat_history = vec![card, todo_result];
        state.task_panel.is_visible = true;
        let text = |lines: &[Line<'_>]| {
            lines
                .iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let compact = render_chat_lines(&mut state, 80);
        let compact_text = text(&compact);
        assert!(!compact_text.contains("12 tool uses"), "{compact_text}");
        let receipt = crate::core::i18n::t1("ui.tasks.updated").replace("{count}", "1");
        assert!(compact_text.contains(&receipt), "{compact_text}");
        assert!(state.rendered_cache.contains_key(&0));
        assert!(state.rendered_cache.contains_key(&1));
        drop(compact);

        assert!(state.toggle_transcript_mode());
        assert!(!state.rendered_cache.contains_key(&0), "Agent 卡片需重渲染");
        assert!(!state.rendered_cache.contains_key(&1), "Todo 回执需重渲染");

        let transcript = render_chat_lines(&mut state, 80);
        let transcript_text = text(&transcript);
        assert!(
            transcript_text.contains("12 tool uses"),
            "{transcript_text}"
        );
        assert!(transcript_text.contains("2.3k tokens"), "{transcript_text}");
        assert!(!transcript_text.contains(&receipt), "{transcript_text}");
    }

    /// 「展开 A 同时收起 B」时展开集合长度不变（1 → 1），文档 key 必须能区分
    /// 具体条目，不能误命中旧文档。
    #[test]
    fn toggling_two_tool_blocks_with_same_expansion_count_does_not_reuse_stale_document() {
        use crate::types::{ChatEntry, StarToolCall, StarToolCallFunction, ToolResult};
        let make_call = |id: &str| StarToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: StarToolCallFunction {
                name: "Bash".to_string(),
                arguments: r#"{"command":"echo hi"}"#.to_string(),
            },
        };
        let make_result = |id: &str, marker: &str| {
            ChatEntry::tool_result(
                "",
                make_call(id),
                ToolResult {
                    success: true,
                    output: Some(format!("line one\n{marker}\nline three")),
                    error: None,
                    data: None,
                    llm_content: None,
                },
            )
        };
        let mut state = ChatState::test_fixture();
        state.typewriter.enabled = false;
        state.chat_history = vec![
            ChatEntry::tool_call("", make_call("a")),
            make_result("a", "OUTPUT_ALPHA"),
            ChatEntry::tool_call("", make_call("b")),
            make_result("b", "OUTPUT_BETA"),
        ];
        let text = |lines: &[Line<'_>]| {
            lines
                .iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let collapsed = render_chat_lines(&mut state, 80);
        assert!(!text(&collapsed).contains("OUTPUT_ALPHA"));
        assert!(!text(&collapsed).contains("OUTPUT_BETA"));

        assert!(state.toggle_tool_expansion(0));
        let only_a = render_chat_lines(&mut state, 80);
        assert!(text(&only_a).contains("OUTPUT_ALPHA"));
        assert!(!text(&only_a).contains("OUTPUT_BETA"));

        // 同一帧内收起 A、展开 B：expanded_tool_call_ids 长度保持 1。
        assert!(state.toggle_tool_expansion(0));
        assert!(state.toggle_tool_expansion(2));
        assert_eq!(state.expanded_tool_call_ids.len(), 1);
        let only_b = render_chat_lines(&mut state, 80);
        assert!(
            !text(&only_b).contains("OUTPUT_ALPHA"),
            "A 已收起，旧文档不能复用: {}",
            text(&only_b)
        );
        assert!(
            text(&only_b).contains("OUTPUT_BETA"),
            "B 已展开，新内容必须出现: {}",
            text(&only_b)
        );
    }

    /// 工具运行灯换色只重渲染那一条：文档与静态条目的行分配都保持不变。
    #[test]
    fn tool_animation_patches_only_the_animating_entry() {
        use crate::types::{ChatEntry, StarToolCall, StarToolCallFunction};
        use std::time::{Duration, Instant};
        let mut state = ChatState::test_fixture();
        state.typewriter.enabled = false;
        let call = StarToolCall {
            id: "pulse".to_string(),
            call_type: "function".to_string(),
            function: StarToolCallFunction {
                name: "Bash".to_string(),
                arguments: r#"{"command":"sleep 1"}"#.to_string(),
            },
        };
        state.chat_history = vec![
            ChatEntry::assistant("static answer that must not be re-rendered"),
            ChatEntry::tool_call("", call).with_streaming(true),
        ];
        state.tool_started_at.insert(
            "pulse".to_string(),
            Instant::now() - Duration::from_secs(300),
        );
        let tool_color = |lines: &[Line<'_>]| {
            lines
                .iter()
                .flat_map(|line| &line.spans)
                .find(|span| span.content.starts_with("● "))
                .and_then(|span| span.style.fg)
        };

        let first = render_chat_lines(&mut state, 80);
        let document_ptr = std::rc::Rc::as_ptr(&first) as usize;
        let static_ptr = first[0].spans[0].content.as_ptr() as usize;
        let first_color = tool_color(&first);
        let height = state.last_item_heights.clone();
        drop(first);

        // 无新输出，只推进 80ms 呼吸相位。
        state.tool_started_at.insert(
            "pulse".to_string(),
            Instant::now() - Duration::from_millis(300_800),
        );
        let animated = render_chat_lines(&mut state, 80);
        assert_eq!(
            std::rc::Rc::as_ptr(&animated) as usize,
            document_ptr,
            "动画帧不应重新分配整份文档"
        );
        assert_eq!(
            animated[0].spans[0].content.as_ptr() as usize,
            static_ptr,
            "静态条目不应被重渲染/克隆"
        );
        assert_ne!(tool_color(&animated), first_color);
        assert_eq!(state.last_item_heights, height);
        assert!(state.rendered_cache.contains_key(&0));
        assert_eq!(
            *animated,
            render_entry_lines(&state, 0, 80)
                .into_iter()
                .chain(render_entry_lines(&state, 1, 80))
                .collect::<Vec<_>>()
        );
    }
}

#[cfg(test)]
mod markdown_layout_tests {
    use super::*;

    fn markdown_fixture(streaming: bool) -> ChatState {
        let mut state = ChatState::test_fixture();
        state.typewriter.enabled = false;
        assert!(state.theme_manager.set_theme("dark"));
        let content = "```markdown\n# 文档\n**bold** `code`\n```\n\n\
            ```rust\nfn main() {\n\tprintln!(\"中文\");\n}\n```\n\n\
            ```java\nclass Demo {}\n```\n\n\
            ```svg\n<svg><text>图</text></svg>\n```\n\n\
            ```text\n┌─────────┐\n│ 👩‍💻 e\u{301}    │\n└─────────┘\n```";
        state.chat_history =
            vec![crate::types::ChatEntry::assistant(content).with_streaming(streaming)];
        state
    }

    #[test]
    fn fenced_content_survives_the_live_chat_pipeline() {
        for streaming in [false, true] {
            for width in [16, 24, 52, 96] {
                let mut state = markdown_fixture(streaming);
                let lines = render_chat_lines(&mut state, width);
                assert!(lines.iter().all(|line| line.width() <= width as usize));
                let area = Rect::new(0, 0, width, lines.len() as u16);
                let mut buffer = ratatui::buffer::Buffer::empty(area);
                crate::ui::utils::render::write_lines_to_buffer(&mut buffer, area, &lines, 0);
                let cells: Vec<_> = buffer.content.iter().map(|cell| cell.symbol()).collect();
                assert!(
                    cells.contains(&"👩‍💻"),
                    "width={width}, streaming={streaming}"
                );
                assert!(
                    cells.contains(&"e\u{301}"),
                    "width={width}, streaming={streaming}"
                );
                let source: String = lines
                    .iter()
                    .flat_map(|line| &line.spans)
                    .map(|span| span.content.as_ref())
                    .collect();
                // 窄屏会在标签中间换行并补 gutter；忽略装饰空白后仍须保留完整闭合标签。
                let compact: String = source.chars().filter(|ch| !ch.is_whitespace()).collect();
                assert!(
                    compact.contains("</svg>"),
                    "width={width}, streaming={streaming}"
                );
                assert!(source.contains("# 文档"));
            }
        }
    }

    #[test]
    fn snapshot_fenced_markdown_code_and_text_diagram() {
        let mut state = markdown_fixture(false);
        let lines = render_chat_lines(&mut state, 40);
        crate::ui::test_support::assert_render!(
            "fenced_markdown_code_and_text_diagram",
            40,
            31,
            |f| {
                let area = f.area();
                crate::ui::utils::render::write_lines_to_buffer(f.buffer_mut(), area, &lines, 0);
            }
        );
    }
}

#[cfg(test)]
mod teammate_view_tests {
    use super::*;

    fn expanded_backdrop_fixture() -> ChatState {
        use crate::types::{
            ChatEntry, EntryStatus, StarToolCall, StarToolCallFunction, ToolResult,
        };
        let mut state = ChatState::test_fixture();
        let call = StarToolCall {
            id: "backdrop-tool".into(),
            call_type: "function".into(),
            function: StarToolCallFunction {
                name: "Bash".into(),
                arguments: r#"{"command":"cargo check"}"#.into(),
            },
        };
        let mut header = ChatEntry::tool_call("", call.clone());
        header.status = Some(EntryStatus::Success);
        header.is_streaming = Some(false);
        let result = ChatEntry::tool_result(
            "",
            call,
            ToolResult {
                success: true,
                output: Some(
                    "A long tool output line that wraps across narrow screens 中\n\nDone".into(),
                ),
                error: None,
                data: None,
                llm_content: None,
            },
        );
        let mut assistant = ChatEntry::new(ChatEntryType::Assistant, "Plain reply".into());
        assistant.reasoning_content = Some(
            "**Review** the tool output carefully across wrapped lines 中\n\n```rust\nlet ready = true;\n```".into(),
        );
        assistant.reasoning_finished_elapsed_ms = Some(1200);
        state.chat_history = vec![header, result, assistant];
        state.expanded_tool_call_ids.insert("backdrop-tool".into());
        state.expanded_thinking_indices.insert(2);
        state
    }

    #[test]
    fn expanded_single_line_receipt_keeps_chat_background_after_resize() {
        use crate::types::{ChatEntry, StarToolCall, StarToolCallFunction, ToolResult};
        let mut state = ChatState::test_fixture();
        let call = StarToolCall {
            id: "receipt".into(),
            call_type: "function".into(),
            function: StarToolCallFunction {
                name: "SendMessage".into(),
                arguments: r#"{"target":"agent-review","message":"status"}"#.into(),
            },
        };
        let receipt = "Delivered to agent-review";
        state.chat_history = vec![
            ChatEntry::tool_call("", call.clone()),
            ChatEntry::tool_result(
                receipt,
                call,
                ToolResult {
                    success: true,
                    output: Some(receipt.into()),
                    error: None,
                    data: None,
                    llm_content: None,
                },
            ),
        ];
        state.expanded_tool_call_ids.insert("receipt".into());
        // 先窄后宽：多行详情变回单行时，缓存中的整行背板也必须消失。
        for width in [16, 80] {
            let lines = render_chat_lines(&mut state, width);
            let rows = &state.rendered_cache.get(&1).unwrap().1;
            let nonblank: Vec<_> = rows
                .iter()
                .filter(|line| {
                    !crate::ui::utils::text::line_plain_text(line)
                        .trim()
                        .is_empty()
                })
                .collect();
            if width == 16 {
                assert!(nonblank.len() > 1);
                assert!(nonblank.iter().all(|line| line.style.bg.is_some()));
                continue;
            }
            assert_eq!(nonblank.len(), 1);
            assert_eq!(nonblank[0].style.bg, None);
            assert!(nonblank[0].spans.iter().all(|span| span.style.bg.is_none()));
            let area = Rect::new(0, 0, width, lines.len() as u16);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            crate::ui::utils::render::write_lines_to_buffer(&mut buffer, area, &lines, 0);
            assert!(buffer.content.iter().all(|cell| cell.bg == Color::Reset));
        }
    }

    #[test]
    fn expanded_backdrop_preserves_foreground_modifiers_and_diff_backgrounds() {
        let theme = crate::ui::themes::theme::Theme::default_dark();
        let original = Style::default()
            .fg(theme.tool_error)
            .add_modifier(Modifier::BOLD);
        let diff = Style::default().fg(theme.success).bg(theme.diff_added);
        let mut lines = vec![
            Line::from(vec![
                Span::styled("error", original),
                Span::styled("+", diff),
                Span::styled("!", original.bg(Color::Reset)),
            ]),
            Line::from(""),
        ];
        apply_expanded_block_background(&mut lines, 12, theme.tool_bg, &theme);
        assert_eq!(lines[0].spans[0].style, original.bg(theme.user_message_bg));
        assert_eq!(lines[0].spans[1].style, diff);
        assert_eq!(lines[0].spans[2].style, original.bg(theme.user_message_bg));
        assert!(lines.iter().all(|line| line.width() == 12));
        let mut custom = vec![Line::from("custom")];
        apply_expanded_block_background(&mut custom, 12, theme.code_bg, &theme);
        assert_eq!(custom[0].style.bg, Some(theme.code_bg));
        assert!(custom[0]
            .spans
            .iter()
            .all(|span| span.style.bg == Some(theme.code_bg)));
    }

    /// 走真实文档与逐格写屏链路，覆盖全部主题、窄屏、空行、宽字符及滚动裁切。
    #[test]
    fn expanded_backdrop_fills_live_chat_without_tinting_headers_or_plain_text() {
        let mut state = expanded_backdrop_fixture();
        let themes: Vec<_> = state
            .theme_manager
            .list_themes()
            .into_iter()
            .map(str::to_owned)
            .collect();
        for name in themes {
            assert!(state.theme_manager.set_theme(&name));
            for width in [16, 44, 96] {
                state.clear_cache();
                let lines = render_chat_lines(&mut state, width);
                let theme = state.theme_manager.current();
                let tool_bg = if theme.tool_bg == Color::Reset {
                    theme.user_message_bg
                } else {
                    theme.tool_bg
                };
                let thinking_bg = if theme.thinking_bg == Color::Reset {
                    theme.user_message_bg
                } else {
                    theme.thinking_bg
                };
                assert_ne!(tool_bg, theme.background, "{name}");
                assert_ne!(thinking_bg, theme.background, "{name}");
                let thinking_start: usize = state.last_item_heights[..2]
                    .iter()
                    .map(|height| usize::from(*height))
                    .sum();
                let mut tool_rows = 0;
                let mut thinking_rows = 0;
                let mut blank_rows = 0;
                for (row, line) in lines.iter().enumerate() {
                    let area = Rect::new(1, 1, width, 1);
                    let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, width + 2, 3));
                    crate::ui::utils::render::write_lines_to_buffer(&mut buf, area, &lines, row);
                    if let Some(bg) = line.style.bg {
                        let expected = if row < thinking_start {
                            tool_bg
                        } else {
                            thinking_bg
                        };
                        assert_eq!(bg, expected);
                        assert!(line.width() >= width as usize);
                        for x in area.x..area.right() {
                            assert_eq!(
                                buf[(x, 1)].bg,
                                bg,
                                "{name}, width={width}, row={row}, x={x}"
                            );
                        }
                        tool_rows += usize::from(row < thinking_start);
                        thinking_rows += usize::from(row >= thinking_start);
                        blank_rows += usize::from(
                            line.spans.iter().all(|span| span.content.trim().is_empty()),
                        );
                    } else {
                        assert_eq!(buf[(width, 1)].bg, Color::Reset);
                    }
                    assert_eq!(buf[(width + 1, 1)].bg, Color::Reset, "scrollbar column");
                }
                assert!(tool_rows >= 3 && thinking_rows >= 4 && blank_rows >= 2);
                assert_eq!(lines[0].style.bg, None, "tool title");
                assert_eq!(lines.last().unwrap().style.bg, None, "plain reply");
            }
        }
        assert!(state.theme_manager.set_theme("dark"));
    }

    #[test]
    fn collapsed_backdrop_removes_panels_and_keeps_plain_chat_unpainted() {
        let mut state = expanded_backdrop_fixture();
        let expanded = render_chat_lines(&mut state, 44);
        assert!(expanded.iter().any(|line| line.style.bg.is_some()));
        state.toggle_tool_expansion(0);
        state.toggle_thinking_expansion(2);
        let collapsed = render_chat_lines(&mut state, 44);
        assert!(collapsed.iter().all(|line| line.style.bg.is_none()));
        assert!(collapsed
            .iter()
            .flat_map(|line| &line.spans)
            .all(|span| span.style.bg.is_none()));
    }

    #[test]
    fn snapshot_expanded_chat_backdrops() {
        let mut state = expanded_backdrop_fixture();
        assert!(state.theme_manager.set_theme("dark"));
        let lines = render_chat_lines(&mut state, 44);
        crate::ui::test_support::assert_render!("expanded_chat_backdrops", 44, 18, |f| {
            let area = f.area();
            crate::ui::utils::render::write_lines_to_buffer(f.buffer_mut(), area, &lines, 0);
        });
    }

    /// 不同长度、是否有折叠提示，都不能改变相邻工具块之间的一行分隔。
    #[test]
    fn tool_calls_start_new_blocks_while_confirmations_and_results_stay_attached() {
        use crate::types::ChatEntry;
        let mut state = ChatState::test_fixture();
        state.chat_history = [
            ChatEntryType::ToolCall,
            ChatEntryType::ToolConfirmation,
            ChatEntryType::ToolResult,
            ChatEntryType::ToolCall,
            ChatEntryType::ToolResult,
            ChatEntryType::ToolCall,
            ChatEntryType::ToolCall,
            ChatEntryType::Assistant,
            ChatEntryType::ToolCall,
        ]
        .into_iter()
        .map(|kind| ChatEntry::new(kind, "".into()))
        .collect();
        let spacing: Vec<_> = (0..state.chat_history.len())
            .map(|idx| leading_blank_rows(&state, idx))
            .collect();
        assert_eq!(spacing, [0, 0, 0, 1, 0, 1, 1, 1, 1]);
    }

    /// 独立确认卡收起后也不能留下一条空白占位行。
    #[test]
    fn hidden_once_confirmation_has_no_separator_row() {
        use crate::types::{ChatEntry, ConfirmationDetails, ConfirmationType, ToolConfirmation};
        let mut state = ChatState::test_fixture();
        let mut entry = ChatEntry::new(ChatEntryType::ToolConfirmation, String::new());
        entry.confirmation = Some(ToolConfirmation {
            tool_name: "Edit".into(),
            operation_type: ConfirmationType::Generic,
            details: ConfirmationDetails::Generic {
                title: "Edit".into(),
                prompt: "Update src/main.rs".into(),
            },
            is_dangerous: false,
            outcome: Some(crate::core::i18n::t1("ui.confirm.outcome.once")),
            outcome_state: crate::types::ConfirmationOutcomeState::AllowedOnce,
            reason: None,
            presentation: Default::default(),
        });
        state.chat_history = vec![
            ChatEntry::new(ChatEntryType::Assistant, "Ready".into()),
            entry,
        ];
        for width in [24, 44, 96] {
            assert!(render_entry_lines(&state, 1, width).is_empty());
        }
    }

    fn tool_transcript() -> Vec<crate::types::ChatEntry> {
        use crate::types::{
            ChatEntry, EntryStatus, StarToolCall, StarToolCallFunction, ToolResult,
        };
        let mut entries = Vec::new();
        for (id, name, arguments, output, status) in [
            (
                "one",
                "Bash",
                r#"{"command":"pwd"}"#,
                "/project",
                EntryStatus::Success,
            ),
            (
                "two",
                "Bash",
                r#"{"command":"false"}"#,
                "Command exited with code: 1",
                EntryStatus::SoftError,
            ),
            (
                "three",
                "Grep",
                r#"{"pattern":"TODO","path":"."}"#,
                "No matches",
                EntryStatus::Success,
            ),
        ] {
            let call = StarToolCall {
                id: id.into(),
                call_type: "function".into(),
                function: StarToolCallFunction {
                    name: name.into(),
                    arguments: arguments.into(),
                },
            };
            let success = status == EntryStatus::Success;
            let mut header = ChatEntry::tool_call("", call.clone());
            header.status = Some(status.clone());
            header.is_streaming = Some(false);
            entries.push(header);
            let mut result = ChatEntry::tool_result(
                "",
                call,
                ToolResult {
                    success,
                    output: success.then(|| output.into()),
                    error: (!success).then(|| output.into()),
                    data: None,
                    llm_content: None,
                },
            );
            result.status = Some(status);
            entries.push(result);
        }
        entries
    }

    #[test]
    fn hidden_task_queries_leave_no_height_or_spacing_in_main_and_groups() {
        use crate::types::{ChatEntry, StarToolCall, StarToolCallFunction, ToolResult};
        for width in [24, 44, 96] {
            let mut state = ChatState::test_fixture();
            state.typewriter.enabled = false;
            let mut entries = vec![ChatEntry::assistant("before")];
            for name in ["TaskList", "TaskGet"] {
                let call = StarToolCall {
                    id: name.into(),
                    call_type: "function".into(),
                    function: StarToolCallFunction {
                        name: name.into(),
                        arguments: "{}".into(),
                    },
                };
                entries.push(ChatEntry::tool_call("", call.clone()).with_streaming(true));
                entries.push(ChatEntry::tool_result(
                    "3 tasks",
                    call,
                    ToolResult {
                        success: true,
                        output: Some("3 tasks".into()),
                        error: None,
                        data: None,
                        llm_content: None,
                    },
                ));
            }
            entries.push(ChatEntry::assistant("after"));
            state.chat_history = entries;
            let lines = render_chat_lines(&mut state, width);
            assert_eq!(
                lines
                    .iter()
                    .map(|line| line.to_string())
                    .collect::<Vec<_>>(),
                ["before", "", "after"]
            );
            assert_eq!(&state.last_item_heights[1..5], &[0; 4]);
            assert_eq!(leading_blank_rows(&state, 5), 1);
            assert!(std::rc::Rc::ptr_eq(
                &lines,
                &render_chat_lines(&mut state, width)
            ));
            // 保留原始历史，转录中可以恢复查看，而不是从 stream 中删除。
            state.is_transcript_mode = true;
            state.clear_cache();
            let transcript = render_chat_lines(&mut state, width)
                .iter()
                .map(|line| line.to_string())
                .collect::<String>();
            assert!(transcript.contains("TaskList") && transcript.contains("TaskGet"));
            state.is_transcript_mode = false;
            state.chat_history = vec![];
            let mut group = ChatEntry::new(ChatEntryType::GroupedToolUse, "".into());
            group.collapsed_entries = Some(state_chat_queries());
            state.chat_history.push(group);
            assert!(render_entry_lines(&state, 0, width).is_empty());
        }

        fn state_chat_queries() -> Vec<ChatEntry> {
            let call = StarToolCall {
                id: "query".into(),
                call_type: "function".into(),
                function: StarToolCallFunction {
                    name: "TaskList".into(),
                    arguments: "{}".into(),
                },
            };
            vec![
                ChatEntry::tool_call("", call.clone()),
                ChatEntry::tool_result(
                    "3 tasks",
                    call,
                    ToolResult {
                        success: true,
                        output: Some("3 tasks".into()),
                        error: None,
                        data: None,
                        llm_content: None,
                    },
                ),
            ]
        }
    }

    /// 面板显隐切换必须刷新文档与条目缓存，完整转录始终保留原始清单。
    #[test]
    fn todo_panel_toggle_refreshes_both_chat_caches() {
        use crate::types::{ChatEntry, StarToolCall, StarToolCallFunction, ToolResult};
        let mut state = ChatState::test_fixture();
        state.typewriter.enabled = false;
        let call = StarToolCall {
            id: "todo-cache".into(),
            call_type: "function".into(),
            function: StarToolCallFunction {
                name: "TodoWrite".into(),
                arguments: r#"{"todos":[{"content":"TODO_CACHE_SENTINEL","status":"pending"}]}"#
                    .into(),
            },
        };
        state.chat_history = vec![
            ChatEntry::tool_call("", call.clone()).with_streaming(false),
            ChatEntry::tool_result(
                "",
                call,
                ToolResult {
                    success: true,
                    output: None,
                    error: None,
                    data: None,
                    llm_content: None,
                },
            ),
        ];
        for visible in [true, false, true, false] {
            state.task_panel.is_visible = visible;
            let lines = render_chat_lines(&mut state, 60);
            let text = lines
                .iter()
                .map(|line| line.to_string())
                .collect::<String>();
            assert_eq!(text.contains("TODO_CACHE_SENTINEL"), !visible, "{text}");
            assert!(std::rc::Rc::ptr_eq(
                &lines,
                &render_chat_lines(&mut state, 60)
            ));
        }
        state.task_panel.is_visible = true;
        state.is_transcript_mode = true;
        state.clear_cache();
        let text = render_chat_lines(&mut state, 60)
            .iter()
            .map(|line| line.to_string())
            .collect::<String>();
        assert!(text.contains("TODO_CACHE_SENTINEL"));
    }

    #[test]
    fn snapshot_tool_transcript_spacing() {
        let mut state = ChatState::test_fixture();
        state.chat_history = tool_transcript();
        let lines: Vec<_> = (0..state.chat_history.len())
            .flat_map(|idx| render_entry_lines(&state, idx, 60))
            .collect();
        let headers: Vec<_> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                line.spans
                    .first()
                    .is_some_and(|span| span.content.starts_with("● "))
            })
            .map(|(idx, _)| idx)
            .collect();
        assert_eq!(headers.len(), 3);
        for idx in headers.into_iter().skip(1) {
            assert!(lines[idx - 1]
                .spans
                .iter()
                .all(|span| span.content.trim().is_empty()));
            assert!(lines[idx - 2]
                .spans
                .iter()
                .any(|span| !span.content.trim().is_empty()));
        }
        crate::ui::test_support::assert_lines_render!("tool_transcript_spacing", 60, 16, &lines);
    }

    #[test]
    fn grouped_tool_transcript_uses_the_same_spacing_as_main_chat() {
        for width in [24, 44, 96] {
            for expanded in [false, true] {
                let mut state = ChatState::test_fixture();
                state.chat_history = tool_transcript();
                if expanded {
                    state
                        .expanded_tool_call_ids
                        .extend(["one", "two", "three"].into_iter().map(String::from));
                }
                let main: Vec<_> = (0..state.chat_history.len())
                    .flat_map(|idx| render_entry_lines(&state, idx, width))
                    .collect();
                let mut group =
                    crate::types::ChatEntry::new(ChatEntryType::GroupedToolUse, "".into());
                group.collapsed_entries = Some(std::mem::take(&mut state.chat_history));
                state.chat_history.push(group);
                assert_eq!(render_entry_lines(&state, 0, width), main);
            }
        }
    }

    fn cached_teammate_fixture(id: &str) -> crate::ui::state::store::AgentTaskInfo {
        let started_at = std::time::Instant::now();
        crate::ui::state::store::AgentTaskInfo {
            task_id: id.into(),
            agent_type: "Explore".into(),
            description: format!("inspect {id}"),
            status: crate::types::AgentTaskStatus::Completed,
            tool_use_count: 0,
            tokens: 0,
            is_async: true,
            is_resolved: true,
            is_error: false,
            last_tool_info: None,
            name: None,
            task_description: None,
            started_at,
            finished_at: Some(started_at + std::time::Duration::from_millis(1200)),
            sub_entries: vec![crate::types::ChatEntry::assistant("cached response 中文")],
            entry_idx: 0,
            handoff_summary: None,
        }
    }

    #[test]
    fn teammate_cache_reuses_long_documents_across_scroll_and_task_switches() {
        use std::rc::Rc;
        let mut state = ChatState::test_fixture();
        state.typewriter.enabled = false;
        state.chat_history = vec![crate::types::ChatEntry::assistant("main conversation")];
        let main = render_chat_lines(&mut state, 80);
        let generation = state.virtual_list.generation();
        let mut documents = Vec::new();
        for id in ["explore-a", "explore-b", "explore-c"] {
            let mut task = cached_teammate_fixture(id);
            task.sub_entries = (0..120)
                .map(|idx| crate::types::ChatEntry::assistant(format!(
                    "## {id} {idx}\n\nDetails with **markdown** and 中文.\n\n```rust\nlet ready = true;\n```"
                )))
                .collect();
            state.active_agent_tasks.insert(id.into(), task);
            state.enter_teammate_view(id);
            let first = render_chat_lines(&mut state, 80);
            assert_eq!(*first, render_teammate_view(&state, 80).unwrap());
            for scroll in [0, 12, 150, 75] {
                state.scroll = scroll;
                assert!(Rc::ptr_eq(&first, &render_chat_lines(&mut state, 80)));
            }
            documents.push((id, first));
        }
        for (id, lines) in &documents {
            state.enter_teammate_view(id);
            assert!(Rc::ptr_eq(lines, &render_chat_lines(&mut state, 80)));
        }
        state.exit_teammate_view();
        assert_eq!(state.virtual_list.generation(), generation);
        assert!(Rc::ptr_eq(&main, &render_chat_lines(&mut state, 80)));
    }

    #[test]
    fn teammate_cache_tracks_layout_selection_and_bounded_lru() {
        let mut state = ChatState::test_fixture();
        for idx in 0..10 {
            let id = format!("task-{idx}");
            state
                .active_agent_tasks
                .insert(id.clone(), cached_teammate_fixture(&id));
            state.enter_teammate_view(&id);
            render_chat_lines(&mut state, 80);
            if idx == 7 {
                // 访问最旧条目应刷新 LRU，而不是按创建顺序或随机淘汰。
                state.enter_teammate_view("task-0");
                render_chat_lines(&mut state, 80);
            }
        }
        assert_eq!(state.teammate_view_cache.0.len(), 8);
        assert!(state.teammate_view_cache.0.contains("task-0"));
        assert!(!state.teammate_view_cache.0.contains("task-1"));
        assert!(!state.teammate_view_cache.0.contains("task-2"));
        for width in [24, 96, 44] {
            for transcript in [false, true] {
                state.is_transcript_mode = transcript;
                assert_eq!(
                    *render_chat_lines(&mut state, width),
                    render_teammate_view(&state, width).unwrap()
                );
            }
        }
        assert!(state.theme_manager.set_theme("light"));
        let lines = render_chat_lines(&mut state, 44);
        assert_eq!(*lines, render_teammate_view(&state, 44).unwrap());
        state.text_selection.start = Some((0, 0));
        state.text_selection.end = Some((0, 2));
        state.text_selection.start_entry_idx = Some(0);
        state.text_selection.end_entry_idx = Some(0);
        assert_ne!(*render_chat_lines(&mut state, 44), *lines);
        state.enter_teammate_view("task-0");
        assert!(!state.text_selection.has_selection());
        state.clear_cache();
        assert!(state.teammate_view_cache.0.is_empty());
    }

    #[test]
    fn teammate_cache_animates_without_copying_static_transcript_lines() {
        let mut state = ChatState::test_fixture();
        let mut task = cached_teammate_fixture("animated");
        let call = crate::types::StarToolCall {
            id: "live-tool".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "Read".into(),
                arguments: r#"{"file_path":"src/lib.rs"}"#.into(),
            },
        };
        task.sub_entries
            .push(crate::types::ChatEntry::tool_call("", call).with_streaming(true));
        task.sub_entries.push(
            crate::types::ChatEntry::assistant("")
                .with_reasoning("Inspecting the file")
                .with_streaming(true),
        );
        state.active_agent_tasks.insert("animated".into(), task);
        state.enter_teammate_view("animated");
        let first = render_chat_lines(&mut state, 80);
        let static_row = first
            .iter()
            .position(|line| line.to_string().contains("cached response"))
            .unwrap();
        let thinking_label = crate::core::i18n::t1("ui.thinking.in_progress");
        let thinking_row = |lines: &[ratatui::text::Line<'static>]| {
            lines
                .iter()
                .position(|line| line.to_string().contains(&thinking_label))
                .unwrap()
        };
        let first_thinking_row = thinking_row(&first);
        let first_marker = first[first_thinking_row].to_string();
        let static_text_ptr = first[static_row].spans[0].content.as_ptr();
        let document_ptr = std::rc::Rc::as_ptr(&first);
        drop(first);
        state.animation_tick = 9;
        let animated = render_chat_lines(&mut state, 80);
        assert_eq!(std::rc::Rc::as_ptr(&animated), document_ptr);
        assert_eq!(
            animated[static_row].spans[0].content.as_ptr(),
            static_text_ptr
        );
        assert_ne!(
            animated[thinking_row(&animated)].to_string(),
            first_marker,
            "流式思考预览出现后，动画标记仍必须在标题行推进"
        );
        assert_eq!(*animated, render_teammate_view(&state, 80).unwrap());
        drop(animated);
        // 秒级表头更新也不能重排静态正文。
        state
            .active_agent_tasks
            .get_mut("animated")
            .unwrap()
            .tool_use_count = 3;
        let updated = render_chat_lines(&mut state, 80);
        assert_eq!(
            updated[static_row].spans[0].content.as_ptr(),
            static_text_ptr
        );
        assert_eq!(*updated, render_teammate_view(&state, 80).unwrap());
    }

    #[test]
    fn teammate_detail_renders_one_call_header_and_its_result_at_varied_widths() {
        let call = crate::types::StarToolCall {
            id: "detail-read-1".into(),
            call_type: "function".into(),
            function: crate::types::StarToolCallFunction {
                name: "mcp__demo__inspect".into(),
                arguments: r#"{"query":"read the main file"}"#.into(),
            },
        };
        let result = crate::types::ToolResult {
            success: true,
            output: Some("result visible".into()),
            error: None,
            data: None,
            llm_content: None,
        };
        let mut call_entry = crate::types::ChatEntry::tool_call("", call.clone());
        call_entry.status = Some(crate::types::EntryStatus::Success);
        call_entry.is_streaming = Some(false);
        let info = crate::ui::state::store::AgentTaskInfo {
            task_id: "detail-agent".into(),
            agent_type: "Explore".into(),
            description: "inspect a file".into(),
            status: crate::types::AgentTaskStatus::Completed,
            tool_use_count: 1,
            tokens: 0,
            is_async: true,
            is_resolved: true,
            is_error: false,
            last_tool_info: None,
            name: None,
            task_description: None,
            started_at: std::time::Instant::now(),
            finished_at: Some(std::time::Instant::now()),
            sub_entries: vec![
                call_entry,
                crate::types::ChatEntry::tool_result("", call, result),
            ],
            entry_idx: 0,
            handoff_summary: None,
        };
        let mut state = ChatState::test_fixture();
        state.viewing_agent_task_id = Some("detail-agent".into());
        state.active_agent_tasks.insert("detail-agent".into(), info);

        // 只接受同一任务的原始 Agent 派单，不串用其他任务或查询工具的正文。
        let original = |task_id: &str, tool: &str, args: serde_json::Value| {
            let mut entry = crate::types::ChatEntry::tool_call(
                "",
                crate::types::StarToolCall {
                    id: format!("source-{task_id}-{tool}"),
                    call_type: "function".into(),
                    function: crate::types::StarToolCallFunction {
                        name: tool.into(),
                        arguments: args.to_string(),
                    },
                },
            );
            entry.agent_task_id = Some(task_id.into());
            entry
        };
        let scope = "Only verify the sender and receiver. Stop at the receiving handler.";
        state.chat_history = vec![
            original(
                "another-agent",
                "Agent",
                serde_json::json!({"scope":"unrelated scope"}),
            ),
            original(
                "detail-agent",
                "TaskOutput",
                serde_json::json!({"prompt":"query, not a task"}),
            ),
            original(
                "detail-agent",
                "Agent",
                serde_json::json!({
                    "scope": scope,
                    "prompt": "larger prompt with background",
                    "description": "inspect a file",
                }),
            ),
        ];
        assert_eq!(
            delegated_scope_from_main(&state, "detail-agent").as_deref(),
            Some(scope)
        );
        for width in [24, 44, 96] {
            let lines = render_teammate_view(&state, width).expect("teammate detail view");
            let text = lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .map(|span| span.content.as_ref())
                .collect::<String>();
            assert!(text.contains("From main"), "width={width}: {text}");
            let compact_text: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
            let compact_scope: String = scope.chars().filter(|ch| !ch.is_whitespace()).collect();
            assert!(
                compact_text.contains(&compact_scope),
                "scope must remain complete at width={width}: {text}"
            );
            assert!(!text.contains("larger prompt with background"));
            assert!(!text.contains("unrelated scope"));
            assert!(!text.contains("inspect a file"));
            assert_eq!(
                text.matches("demo:inspect").count(),
                1,
                "the call label appears once at width={width}: {text}"
            );
            assert!(
                text.contains("result visible"),
                "tool result remains visible at width={width}: {text}"
            );
        }
        state.chat_history[2] = original(
            "detail-agent",
            "Agent",
            serde_json::json!({
                "scope": "  ", "prompt": "Exact main requirement, not the short label."
            }),
        );
        assert_eq!(
            delegated_scope_from_main(&state, "detail-agent").as_deref(),
            Some("Exact main requirement, not the short label.")
        );
        state.chat_history.clear();
        assert!(delegated_scope_from_main(&state, "detail-agent").is_none());
        let fallback = render_teammate_view(&state, 160).unwrap()[0].to_string();
        assert!(fallback.contains("inspect a file"));
        assert!(!fallback.contains("From main"));
    }

    /// 问题 6：交接报告正文里的控制字符（含 ESC/控制码）在渲染前被过滤。
    #[test]
    fn teammate_handoff_summary_filters_control_characters() {
        let mut info = cached_teammate_fixture("ctrl");
        info.handoff_summary = Some(
            "**Status**: `partial`\n\n**Reason**: bad\u{1b}[31mred\u{1b}[0m \u{7}\n\nline2"
                .to_string(),
        );
        let lines = render_teammate_handoff_summary(&info, 80);
        let text: String = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains('\u{1b}'), "ESC 应被过滤: {text:?}");
        assert!(!text.contains('\u{7}'), "BEL 应被过滤: {text:?}");
        assert!(text.contains("red"), "{text}");
        assert!(text.contains("line2"), "{text}");
    }

    /// 「部分完成」终态：详情页头部显示独立标签，且不显示为失败。
    #[test]
    fn partial_completion_teammate_header_shows_partial_badge() {
        let mut state = ChatState::test_fixture();
        let mut info = cached_teammate_fixture("partial-view");
        info.status = crate::types::AgentTaskStatus::Failed;
        info.last_tool_info = Some(
            "PARTIAL COMPLETION (incomplete — do not report as done): budget exhausted | partial: x"
                .to_string(),
        );
        state.active_agent_tasks.insert("partial-view".into(), info);
        state.viewing_agent_task_id = Some("partial-view".into());
        let lines = render_teammate_header(&state, 100).unwrap();
        let text: String = lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            text.contains(&crate::core::i18n::t1("agent.partial")),
            "{text}"
        );
        assert!(text.contains('['), "部分完成应有独立徽标: {text}");
    }
}

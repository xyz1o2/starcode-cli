use crate::ui::state::ChatState;

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

/// 普通滚轮事件固定移动一行，不随输入频率自动加速；Ctrl 显式切换为三行。
fn wheel_scroll(state: &mut ChatState, direction: i32, turbo: bool) {
    let lines = if turbo { 3 } else { 1 };
    scroll_chat_by_lines(state, lines * direction);
}

pub fn scroll_chat_by_lines(state: &mut ChatState, delta_lines: i32) {
    crate::ui::state::scroll_chat(state, delta_lines);
}

/// 点击聊天区右下角的「↓ New messages」提示条是否命中。
///
/// 矩形与 `app::render_page` 的绘制共用 `scroll_to_bottom_area`，提示条挪位置
/// 时命中区跟着走；否则会出现「看得见却点不动」或者「点到空白也回底」。
fn scroll_indicator_hit(state: &ChatState, col: u16, row: u16) -> bool {
    // 只有 `show_scroll_to_bottom && !auto_follow` 时才画提示条。不画的时候
    // 这一行属于聊天正文，点击必须照常起选区，不能被这里吃掉。
    if !state.show_scroll_to_bottom || state.auto_follow {
        return false;
    }
    let Some(chat_area) = state.last_chat_area else {
        return false;
    };
    let Some(area) = crate::ui::app::scroll_to_bottom_area(chat_area) else {
        return false;
    };
    col >= area.x
        && col < area.x.saturating_add(area.width)
        && row >= area.y
        && row < area.y.saturating_add(area.height)
}

/// 鼠标位置落在**面板列表区**内时，返回那块矩形。
///
/// 面板开着时鼠标事件一律先问这一句：命中就归面板处理，不命中才落回聊天区。
/// 此前完全没有这一层，于是滚轮和点击都穿过了浮在最上层的面板。
fn palette_area_at(state: &ChatState, col: u16, row: u16) -> Option<ratatui::layout::Rect> {
    if !state.is_palette_open() {
        return None;
    }
    let area = state.palette_area?;
    if col < area.x
        || col >= area.x.saturating_add(area.width)
        || row < area.y
        || row >= area.y.saturating_add(area.height)
    {
        return None;
    }
    Some(area)
}

/// 返回鼠标命中的后台 Agent selector 行。
///
/// selector 是布局中的独立区域，必须在聊天区命中之前处理；否则点击底部
/// 的 Explore 会穿透到上一层 chat area，看起来就是“列表能看但点不动”。
fn bg_selector_row_at(state: &ChatState, col: u16, row: u16) -> Option<usize> {
    let area = state.last_bg_selector_area?;
    if col < area.x
        || col >= area.x.saturating_add(area.width)
        || row < area.y
        || row >= area.y.saturating_add(area.height)
    {
        return None;
    }
    let visible_row = row.saturating_sub(area.y) as usize;
    if area.height == 1 {
        return Some(crate::ui::components::bg_agent_selector::selector_window_start(state, 1));
    }
    if visible_row == 0 {
        return Some(0);
    }
    let start = crate::ui::components::bg_agent_selector::selector_window_start(state, area.height);
    Some(start + visible_row)
}

fn activate_bg_selector_row(state: &mut ChatState, row: usize) {
    let task_ids: Vec<String> = state
        .background_agent_rows()
        .iter()
        .map(|info| info.task_id.clone())
        .collect();
    let max_row = task_ids.len();
    let row = row.min(max_row);
    state.bg_agent_selection = Some(row);
    if row == 0 {
        state.exit_teammate_view();
    } else if let Some(task_id) = task_ids.get(row - 1) {
        state.enter_teammate_view(task_id);
    }
}

/// 面板列表的滚轮：把选中项按可见行数翻。
///
/// 滚轮一格翻一屏（`palette_visible_rows`），而不是一行 —— 面板一次能看到
/// 十几行，一格一行的话要滚十几下才走完一遍列表。
fn palette_scroll(state: &mut ChatState, area: ratatui::layout::Rect, direction: i32) {
    let page = state.palette_visible_rows.max(1);
    let total = state.palette_row_to_item.len();
    if total == 0 {
        return;
    }
    let last = total - 1;
    state.selected_palette_index = if direction < 0 {
        state.selected_palette_index.saturating_sub(page)
    } else {
        (state.selected_palette_index + page).min(last)
    };
    let _ = area;
}

/// 面板列表的点击：把选中项移到被点的那一行。
///
/// 列表里混着分组标题行（不可选），所以「第几行」要经 `palette_row_to_item`
/// 换算成「第几个条目」—— 那张表由渲染时建好，和高亮用的是同一套行号。
fn palette_select_at(state: &mut ChatState, col: u16, row: u16) {
    let Some(area) = state.palette_area else {
        return;
    };
    if row < area.y || row >= area.y.saturating_add(area.height) {
        return;
    }
    let line = (row - area.y) as usize;
    let Some(&item_index) = state.palette_row_to_item.get(line) else {
        // 点在分组标题行上：不可选，不动选中项。
        return;
    };
    let _ = col;
    state.selected_palette_index = item_index;
}

fn map_mouse_to_chat_position(
    state: &ChatState,
    mouse_col: u16,
    mouse_row: u16,
) -> Option<(usize, usize, usize)> {
    let area = state.last_chat_area?;

    if mouse_col < area.x
        || mouse_col >= area.x.saturating_add(area.width)
        || mouse_row < area.y
        || mouse_row >= area.y.saturating_add(area.height)
    {
        return None;
    }

    let rel_x = mouse_col.saturating_sub(area.x) as usize;
    let rel_y = mouse_row.saturating_sub(area.y) as usize;

    // Absolute line index in the virtual document
    let abs_line_idx = state.scroll.saturating_add(rel_y);

    if abs_line_idx >= state.total_rendered_lines {
        return None;
    }

    // 详情是单份虚拟文档（选区条目固定为 0），不能查询隐藏主会话的条目高度。
    if state.viewing_agent_task_id.is_some() {
        return Some((0, abs_line_idx, rel_x));
    }

    // Find which entry contains this line
    let mut current_line = 0;
    for (entry_idx, &height) in state.last_item_heights.iter().enumerate() {
        let h = height as usize;
        let next_boundary = current_line + h;

        if abs_line_idx < next_boundary {
            let row_in_item = abs_line_idx - current_line;
            return Some((entry_idx, row_in_item, rel_x));
        }

        current_line = next_boundary;
    }

    None
}

/// 拖选的每一步：视口外自动滚屏 + 钳进视口 + 更新选区终点。
///
/// `Drag(Left)` 与拖选中的 `Moved` 共用这一条路径——后者是同一动作在不支持
/// SGR 鼠标模式（`?1006h`）的终端上的另一种编码（见 `Moved` 分支）。
fn drag_to(state: &mut ChatState, col: u16, row: u16) {
    // 缺少当前按下事件的 Drag 不能更新旧选区，更不能触发视口外自动滚屏。
    if !state.text_selection.is_selecting || state.text_selection.mouse_down_position.is_none() {
        return;
    }
    // Auto-scroll logic when dragging outside viewport (velocity-based)
    if let Some(area) = state.last_chat_area {
        if row < area.y {
            let dist = area.y.saturating_sub(row) as i32;
            let speed = (dist / 2 + 1).min(8);
            scroll_chat_by_lines(state, -speed);
        } else if row >= area.y + area.height {
            let dist = row.saturating_sub(area.y + area.height.saturating_sub(1)) as i32;
            let speed = (dist / 2 + 1).min(8);
            scroll_chat_by_lines(state, speed);
        }
    }

    // Map mouse position (clamped to viewport if necessary)
    let (mut col, mut row) = (col, row);
    if let Some(area) = state.last_chat_area {
        col = col.max(area.x).min(area.x + area.width.saturating_sub(1));
        row = row.max(area.y).min(area.y + area.height.saturating_sub(1));
    }

    move_selection_end_to(state, col, row);
}

/// 把屏幕坐标换算成选区终点并写入（drag_to 与 Up 共用同一套映射与钳制规则）。
///
/// 坐标调用方负责先钳进聊天区。落在内容末尾之下时 `map_mouse_to_chat_position`
/// 会因超出总行数返回 None，此时钳到最后一行，让选区跟随到底而不是冻结在原地。
fn move_selection_end_to(state: &mut ChatState, col: u16, row: u16) {
    if let Some((entry_idx, r, c)) = map_mouse_to_chat_position(state, col, row) {
        state.text_selection.update_selection(entry_idx, r, c);
    } else if state.viewing_agent_task_id.is_some() {
        if state.total_rendered_lines > 0 {
            let rel_x = state
                .last_chat_area
                .map(|a| col.saturating_sub(a.x) as usize)
                .unwrap_or(0);
            state
                .text_selection
                .update_selection(0, state.total_rendered_lines - 1, rel_x);
        }
    } else if let Some((last_idx, &last_h)) = state
        .last_item_heights
        .iter()
        .enumerate()
        .rev()
        .find(|(_, &h)| h > 0)
    {
        let rel_x = state
            .last_chat_area
            .map(|a| col.saturating_sub(a.x) as usize)
            .unwrap_or(0);
        state
            .text_selection
            .update_selection(last_idx, last_h as usize - 1, rel_x);
    }
}

/// 单击（按下到松开未拖动）时的折叠/展开切换，返回是否发生了切换。
/// 判定规则与旧版「Down 即切换」完全一致：
/// - thinking 块：展开时点任意行折叠；折叠时点头部或预览行展开
/// - 工具块：点头部行切换
pub(crate) fn try_toggle_on_click(state: &mut ChatState, entry_idx: usize, row: usize) -> bool {
    // 详情的行号不属于主历史；普通点击只选正文，不穿透卡片、thinking 或工具折叠控件。
    if state.viewing_agent_task_id.is_some() {
        return false;
    }
    let Some(entry) = state.chat_history.get(entry_idx) else {
        return false;
    };

    // Agent 任务条目：点击进详情视图（teammate view）。分组里每行都是一个
    // agent，点组内任意一行都打开组里第一个 async 成员的输出流；Esc 返回。
    // 必须在 thinking / 工具判定**之前**：这两类条目没有 tool_call/reasoning，
    // 落到下面只会 false，点击永远无响应（点 Agent 行看子代理输出）。
    if matches!(
        entry.entry_type,
        crate::types::ChatEntryType::AgentTask | crate::types::ChatEntryType::AgentGroup
    ) {
        return state.open_agent_view_from_entry(entry_idx);
    }

    // Debug: 记录点击信息，帮助诊断"点工具块却展开思考块"的问题
    crate::utils::logging::append_debug_log_line(&format!(
        "[TOGGLE_CLICK] entry_idx={} row={} entry_type={:?} has_reasoning={} reasoning_len={} has_tool_call={} tool_name={:?}",
        entry_idx,
        row,
        entry.entry_type,
        entry.reasoning_content.is_some(),
        entry.reasoning_content.as_ref().map(|s| s.len()).unwrap_or(0),
        entry.tool_call.is_some(),
        entry.tool_call.as_ref().map(|tc| tc.function.name.as_str())
    ));

    if let Some(reasoning) = &entry.reasoning_content {
        // 可见性判定必须与渲染一致：有正文，**或**正在流式（此时正文可能还没到，
        // 但标题行已经在屏幕上）。以前只认"有正文"，于是流式刚开始、正文尚空时
        // 那行"∴ Thinking…"看得见却点不动 —— 点了没反应，用户只会当成卡住。
        let block_visible = !reasoning.is_empty() || entry.is_streaming == Some(true);
        if block_visible {
            // 可见行均可切换；统一入口会记录手动意图，覆盖后续自动展开/收起。
            state.toggle_thinking_expansion(entry_idx);
            state.rendered_cache.remove(&entry_idx);
            // 手动改变布局后清除流式高度下限，避免折叠后保留展开时的空白。
            state.streaming_height_floor.remove(&entry_idx);
            return true;
        }
    }

    // 工具块：点工具名展开/收起；正文展开后点正文里任意一行都收起。
    //
    // 一个工具块在 `chat_history` 里是**两条** entry：工具头（ToolCall，工具名
    // 那一行）和工具体（ToolResult，正文）。两条共用同一个 tool_call.id，
    // 折叠位是同一份 —— 所以从哪一条点都是切同一块。
    //
    // 命中规则与 thinking 块一致（见上）：**展开着时点块内任意一行都收起**。
    // 展开的正文可能有两百行，工具名远在屏幕外 —— 不这样，用户得一路滚回顶部
    // 才收得起来（这正是本次要修的操作痛点）。
    //
    // 折叠着时点正文任意一行（摘要行 / 预览行）都展开；点工具名那一行同样展开。
    let Some(entry) = state.chat_history.get(entry_idx) else {
        return false;
    };
    if entry.tool_call.is_none() {
        return false;
    }
    // TodoWrite 的正文是任务清单，整份渲染、不看展开位 —— 对它做折叠/展开
    // 没有意义，点它必须什么都不发生。
    if !state.tool_block_is_foldable(entry) {
        return false;
    }
    // 工具名那一行的行号：entry 前面可能垫了一行分隔空行（`leading_blank_rows`
    // 与渲染同源），所以工具名不一定是第 0 行 —— 以前按第 0 行判，命中的是
    // 那行看不见的空行，于是"点工具名"没反应、"点工具名上面那行空白"才有反应。
    let first_content_row =
        crate::ui::components::chat_history::leading_blank_rows(state, entry_idx);
    let should_toggle = match entry.entry_type {
        crate::types::ChatEntryType::ToolCall => row == first_content_row,
        crate::types::ChatEntryType::ToolResult => row >= first_content_row,
        _ => false,
    };
    if should_toggle {
        return state.toggle_tool_expansion(entry_idx);
    }

    false
}

/// 模型多选页独占鼠标，避免点击和滚轮穿透到底层聊天区。
fn handle_provider_models_mouse(state: &mut ChatState, m: MouseEvent) -> bool {
    if !crate::ui::components::provider_form::is_provider_form_active(state)
        || !state.provider_form.model_picker.open
    {
        return false;
    }
    let picker = &mut state.provider_form.model_picker;
    let Some(area) = picker.list_area else {
        return true;
    };
    if !area.contains(ratatui::layout::Position::new(m.column, m.row)) {
        return true;
    }
    match m.kind {
        MouseEventKind::ScrollUp => picker.move_cursor(-1),
        MouseEventKind::ScrollDown => picker.move_cursor(1),
        MouseEventKind::Down(MouseButton::Left) => {
            let height = picker.page_size.max(1);
            let start = (picker.cursor / height) * height;
            let row = start + usize::from(m.row - area.y);
            if let Some(&index) = picker.visible_indices().get(row) {
                picker.cursor = row;
                let model = picker.models[index].clone();
                state.provider_form.toggle_model(&model);
            }
        }
        _ => {}
    }
    true
}

pub fn handle_mouse_event(state: &mut ChatState, m: MouseEvent) {
    // 终端鼠标编码差异大（SGR / X10 / RXVT、tmux 转发），左键拖选失效时
    // 先看这条轨迹确认到达的事件种类与坐标，而不是猜映射逻辑。
    // 拖选期间 Moved 频率可达每秒数百条，默认不开，避免写盘开销拖慢渲染。
    if std::env::var("STAR_MOUSE_TRACE").is_ok() {
        crate::utils::logging::append_debug_log_line(&format!(
            "[MOUSE] {:?} at ({},{}) selecting={}",
            m.kind, m.column, m.row, state.text_selection.is_selecting
        ));
    }
    if handle_provider_models_mouse(state, m) {
        state.text_selection.end_selection();
        return;
    }
    // 模态接管鼠标后要终止底层手势，否则被吃掉的 Up 会在关窗后误提交旧选区。
    if matches!(
        state.top_modal(),
        Some(modal) if !matches!(modal, crate::ui::state::modal::Modal::Palette)
    ) {
        state.text_selection.end_selection();
        return;
    }
    // 面板区域沿用自己的点击/滚轮处理，但 Drag 和 Up 同样不能穿透聊天区。
    if palette_area_at(state, m.column, m.row).is_some() {
        state.text_selection.end_selection();
    }
    match m.kind {
        MouseEventKind::ScrollUp => {
            // 面板开着时，滚轮属于**面板列表** —— 长列表（几十个模型）此前
            // 只能靠键盘翻，滚轮穿过去滚的是背后的聊天区。
            if let Some(area) = palette_area_at(state, m.column, m.row) {
                palette_scroll(state, area, -1);
                return;
            }
            // 检查鼠标是否在 input 区域
            if let Some(input_area) = state.last_input_area {
                if m.column >= input_area.x
                    && m.column < input_area.x + input_area.width
                    && m.row >= input_area.y
                    && m.row < input_area.y + input_area.height
                {
                    // 鼠标在 input 区域，不处理滚动事件（避免 textarea 内部滚动）
                    return;
                }
            }
            // 普通滚轮固定一行，快速连续输入也不自动放大步长。
            let turbo = m
                .modifiers
                .contains(crossterm::event::KeyModifiers::CONTROL);
            wheel_scroll(state, -1, turbo);
        }
        MouseEventKind::ScrollDown => {
            if let Some(area) = palette_area_at(state, m.column, m.row) {
                palette_scroll(state, area, 1);
                return;
            }
            // 检查鼠标是否在 input 区域
            if let Some(input_area) = state.last_input_area {
                if m.column >= input_area.x
                    && m.column < input_area.x + input_area.width
                    && m.row >= input_area.y
                    && m.row < input_area.y + input_area.height
                {
                    // 鼠标在 input 区域，不处理滚动事件（避免 textarea 内部滚动）
                    return;
                }
            }
            // 普通滚轮固定一行，快速连续输入也不自动放大步长。
            let turbo = m
                .modifiers
                .contains(crossterm::event::KeyModifiers::CONTROL);
            wheel_scroll(state, 1, turbo);
        }
        MouseEventKind::Down(MouseButton::Left) => {
            // 新按下事件终止旧手势，面板点击和 Shift 原生选区不能沿用聊天选区。
            state.text_selection.clear();
            // Shift+Click bypasses TUI mouse capture to allow native terminal text selection
            if m.modifiers.contains(crossterm::event::KeyModifiers::SHIFT) {
                return;
            }
            // 面板开着时，左键落在面板里就是**选条目**，不是拖选聊天文字。
            // 此前点击直接落到聊天区：面板看着浮在最上层，鼠标却穿过去。
            if palette_area_at(state, m.column, m.row).is_some() {
                palette_select_at(state, m.column, m.row);
                return;
            }
            if let Some(row) = bg_selector_row_at(state, m.column, m.row) {
                activate_bg_selector_row(state, row);
                state.text_selection.clear();
                return;
            }
            // 提示条画在聊天区最底一行的**上层**，但 Down 若不先拦下，就会
            // 落进下面的聊天命中并起选区 —— 表现为点提示条只选中了背后的文字。
            if scroll_indicator_hit(state, m.column, m.row) {
                state.auto_follow = true;
                state.show_scroll_to_bottom = false;
                return;
            }
            if let Some((entry_idx, row, col)) = map_mouse_to_chat_position(state, m.column, m.row)
            {
                // 一律先起选区。thinking / 工具头部的折叠切换延迟到松开且未拖动时
                // 才执行（见 Up 分支的 try_toggle_on_click）。此前 Down 即切换：
                // 1) 按在 thinking 标签上想拖选正文时选区永远起不来；
                // 2) 按下瞬间折叠/展开内容、行号整体位移，正在显示的选区错位，
                //    表现为“拖选总是断”。
                state.text_selection.start_selection(entry_idx, row, col);
                state.text_selection.mouse_down_position = Some((m.column, m.row));
            } else {
                state.text_selection.clear();
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if m.modifiers.contains(crossterm::event::KeyModifiers::SHIFT) {
                state.text_selection.end_selection();
                return;
            }
            drag_to(state, m.column, m.row);
        }
        MouseEventKind::Moved => {
            // Shift 修饰的移动同样交给终端原生选择，取消当前 TUI 手势。
            if m.modifiers.contains(crossterm::event::KeyModifiers::SHIFT) {
                state.text_selection.end_selection();
                return;
            }
            // 拖选进行中，把悬停移动当拖动处理。
            //
            // SGR 鼠标模式（?1006h）下按住左键移动编码为 button 0 + motion，
            // crossterm 解成 Drag(Left)；但不支持 SGR 的终端（老 xterm、部分
            // tmux 配置）把它编码成 button 3 + motion，crossterm 解成 Moved。
            // 事件循环（runtime.rs / mod.rs 的 Moved 过滤）只放行拖选中的 Moved，
            // 其余一律丢弃以避免悬停重绘风暴——所以能进到这里的 Moved 必定是
            // 正在拖选。若这里也忽略，这类终端上选区终点永远停在按下处，
            // 表现为「左键拖选选不中，一拖就失去焦点」。
            if state.text_selection.is_selecting {
                drag_to(state, m.column, m.row);
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if m.modifiers.contains(crossterm::event::KeyModifiers::SHIFT) {
                state.text_selection.end_selection();
                return;
            }
            // 松开必须属于当前手势，不能把保留高亮的旧选区再次写进剪贴板。
            if !state.text_selection.is_selecting {
                return;
            }
            let Some((down_col, down_row)) = state.text_selection.mouse_down_position else {
                return;
            };
            // 单击按终端坐标判定。流式增高、自动滚屏或思考块收起会改变内容
            // 锚点，但鼠标没动就不是拖选；只比较内容锚点会误复制 ∴ Thought。
            let clicked = if down_row == m.row && down_col.abs_diff(m.column) <= 1 {
                state
                    .text_selection
                    .start_entry_idx
                    .zip(state.text_selection.start)
                    .map(|(entry_idx, (row, _))| (entry_idx, row))
            } else {
                None
            };
            // 先用松开位置补一次选区终点，再完成单击/拖选。
            // 终端经常不上报、或在上报途中丢失中间的 Drag 事件（tmux 转发、
            // 非 SGR 鼠标模式、事件被节流/合并），此时终点还停在按下位置，
            // 不补终点就无法复制真正拖选的内容。松开在聊天区之外（输入框、状态栏）
            // 时不外推，保留拖动期间已记下的终点。
            if state.text_selection.is_selecting {
                let inside_chat = match state.last_chat_area {
                    Some(area) => {
                        m.column >= area.x
                            && m.column < area.x + area.width
                            && m.row >= area.y
                            && m.row < area.y + area.height
                    }
                    None => true,
                };
                if inside_chat {
                    move_selection_end_to(state, m.column, m.row);
                }
            }
            // 未拖动或仅有一列抖动时只执行点击，不写剪贴板。
            if let Some((entry_idx, row)) = clicked {
                let _toggled = try_toggle_on_click(state, entry_idx, row);
                state.text_selection.clear();
            } else if crate::ui::selection::SelectionRange::resolve(&state.text_selection)
                .is_some_and(|range| range.start != range.end)
            {
                // 未产生有效选区就到聊天区外松开时，不复制按下的单格。
                // 松开即复制：走 `ui::selection::copy_selection`（和 Ctrl+C 同一个
                // 入口），失败要说给用户听，且**保留选区**好让用户重试（Ctrl+C）。
                // 此前这里只写日志文件，界面上毫无反馈。
                match crate::ui::selection::copy_selection(state) {
                    Ok(()) => {
                        // 刻意**不**清选区：保留高亮，用户能看到复制了哪一段，
                        // 剪贴板被占用时还能按 Ctrl+C 重试。
                        state.current_status_line = Some("Copied".to_string());
                    }
                    Err(e) => {
                        state.current_status_line =
                            Some(format!("Copy failed: {e} — press Ctrl+C to retry"));
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[COPY] failed: {}",
                            e
                        ));
                    }
                }
            }
            state.text_selection.end_selection();
        }
        MouseEventKind::Down(MouseButton::Right) => {
            state.text_selection.clear();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::state::ChatState;
    use ratatui::layout::Rect;

    fn mouse_event(kind: MouseEventKind, col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: col,
            row,
            modifiers: crossterm::event::KeyModifiers::empty(),
        }
    }

    /// 滚动测试用的状态：100 行内容、5 行视口，初始滚到第 50 行。
    fn scrollable_state() -> ChatState {
        let mut state = ChatState::test_fixture();
        state.total_rendered_lines = 100;
        state.last_chat_height = 5;
        state.scroll = 50;
        state
    }

    /// 点击「↓ New messages」提示条 = 回到底部并恢复自动跟随。
    #[test]
    fn clicking_new_messages_indicator_jumps_to_bottom() {
        let chat = Rect::new(0, 0, 80, 24);
        let mut state = ChatState::test_fixture();
        state.last_chat_area = Some(chat);
        // 视口 24 行、内容 30 行：右下角那一行正是提示条的位置。
        state.last_item_heights = vec![30];
        state.total_rendered_lines = 30;
        state.auto_follow = false;
        state.show_scroll_to_bottom = true;
        state.scroll = 0;

        let indicator =
            crate::ui::app::scroll_to_bottom_area(chat).expect("80x24 聊天区应有提示条位置");
        handle_mouse_event(
            &mut state,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                indicator.x + 1,
                indicator.y,
            ),
        );

        assert!(state.auto_follow, "点提示条应恢复自动跟随");
        assert!(!state.show_scroll_to_bottom, "恢复跟随后提示条应消失");
        assert!(
            !state.text_selection.is_selecting,
            "点提示条不应对背后的聊天文字起选区"
        );
    }

    /// 提示条没画出来时（已跟随底部），同一坐标必须照常交给聊天区。
    #[test]
    fn click_falls_through_when_indicator_is_hidden() {
        let chat = Rect::new(0, 0, 80, 24);
        let mut state = ChatState::test_fixture();
        state.last_chat_area = Some(chat);
        state.last_item_heights = vec![30];
        state.total_rendered_lines = 30;
        // auto_follow 时提示条不绘制，点击不能被提示条命中吃掉。
        state.auto_follow = true;
        state.show_scroll_to_bottom = true;
        state.scroll = 0;

        let indicator =
            crate::ui::app::scroll_to_bottom_area(chat).expect("80x24 聊天区应有提示条位置");
        handle_mouse_event(
            &mut state,
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                indicator.x + 1,
                indicator.y,
            ),
        );

        assert!(
            state.text_selection.is_selecting,
            "提示条不可见时点击应落回聊天区起选区"
        );
    }

    #[test]
    fn provider_models_mouse_selects_visible_page_without_scrolling_chat() {
        let mut state = scrollable_state();
        state.enter_input_modal();
        state.input_context = Some(crate::ui::state::palette::InputContext::ProviderForm);
        let picker = &mut state.provider_form.model_picker;
        picker.open = true;
        picker.models = (0..100).map(|i| format!("model-{i}")).collect();
        picker.page_size = 10;
        picker.list_area = Some(Rect::new(5, 5, 30, 10));
        picker.cursor = 20;
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 8, 7),
        );
        assert_eq!(state.provider_form.selected_models(), ["model-22"]);
        assert_eq!(state.provider_form.model_picker.cursor, 22);
        handle_mouse_event(&mut state, mouse_event(MouseEventKind::ScrollDown, 8, 7));
        assert_eq!(state.provider_form.model_picker.cursor, 23);
        assert_eq!(state.scroll, 50);
        handle_mouse_event(&mut state, mouse_event(MouseEventKind::ScrollDown, 1, 1));
        assert_eq!(
            state.scroll, 50,
            "outside clicks must not reach the chat behind the picker"
        );
    }

    #[test]
    fn single_wheel_tick_scrolls_one_line() {
        let mut state = scrollable_state();

        handle_mouse_event(&mut state, mouse_event(MouseEventKind::ScrollDown, 5, 5));
        assert_eq!(state.scroll, 51, "孤立一格只滚 1 行，眼睛跟得住");
        handle_mouse_event(&mut state, mouse_event(MouseEventKind::ScrollUp, 5, 5));
        assert_eq!(state.scroll, 50, "向上也只滚 1 行");
    }

    #[test]
    fn continuous_wheel_ticks_keep_a_one_line_step() {
        let mut state = scrollable_state();
        for step in 1..=12 {
            handle_mouse_event(&mut state, mouse_event(MouseEventKind::ScrollDown, 5, 5));
            assert_eq!(state.scroll, 50 + step, "连续向下第 {step} 格仍为一行");
        }
        for step in 1..=12 {
            handle_mouse_event(&mut state, mouse_event(MouseEventKind::ScrollUp, 5, 5));
            assert_eq!(state.scroll, 62 - step, "连续向上第 {step} 格仍为一行");
        }
    }

    #[test]
    fn ctrl_wheel_is_a_turbo_step() {
        let mut state = scrollable_state();
        let event = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 5,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::CONTROL,
        };

        handle_mouse_event(&mut state, event);
        assert_eq!(state.scroll, 53, "Ctrl 一格直接滚 3 行");
    }

    #[test]
    fn reversing_direction_keeps_a_one_line_step() {
        let mut state = scrollable_state();
        for _ in 0..12 {
            handle_mouse_event(&mut state, mouse_event(MouseEventKind::ScrollDown, 5, 5));
            assert_eq!(state.scroll, 51);
            handle_mouse_event(&mut state, mouse_event(MouseEventKind::ScrollUp, 5, 5));
            assert_eq!(state.scroll, 50, "反向立即移动一行，不累积速度或残留位移");
        }
    }

    #[test]
    fn wheel_step_does_not_depend_on_the_previous_scroll_time() {
        let mut state = scrollable_state();
        for elapsed in [0, 50, 150, 200, 1000] {
            state.scroll = 50;
            state.last_scroll_time =
                Some(std::time::Instant::now() - std::time::Duration::from_millis(elapsed));
            handle_mouse_event(&mut state, mouse_event(MouseEventKind::ScrollDown, 5, 5));
            assert_eq!(state.scroll, 51, "间隔 {elapsed}ms 的步长也必须是一行");
        }
    }

    fn background_task(id: &str) -> crate::ui::state::AgentTaskInfo {
        crate::ui::state::AgentTaskInfo {
            task_id: id.to_string(),
            agent_type: "Explore".to_string(),
            description: format!("research {id}"),
            status: crate::types::AgentTaskStatus::Running,
            tool_use_count: 1,
            tokens: 100,
            is_async: true,
            is_resolved: true,
            is_error: false,
            last_tool_info: None,
            name: None,
            task_description: None,
            started_at: std::time::Instant::now(),
            finished_at: None,
            sub_entries: Vec::new(),
            entry_idx: 0,
            handoff_summary: None,
        }
    }

    #[test]
    fn clicking_a_bottom_explore_row_opens_its_detail_view() {
        let mut state = ChatState::new();
        state
            .active_agent_tasks
            .insert("agent-a".to_string(), background_task("agent-a"));
        state
            .active_agent_tasks
            .insert("agent-b".to_string(), background_task("agent-b"));
        state.last_bg_selector_area = Some(Rect {
            x: 0,
            y: 20,
            width: 80,
            height: 3,
        });

        // row 0 = main，row 1 = agent-a，row 2 = agent-b。
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 22),
        );

        assert_eq!(state.bg_agent_selection, Some(2));
        assert_eq!(state.viewing_agent_task_id.as_deref(), Some("agent-b"));
    }

    #[test]
    fn clicking_scrolled_selector_row_uses_full_agent_index() {
        let mut state = ChatState::new();
        for id in ["agent-a", "agent-b", "agent-c", "agent-d"] {
            state
                .active_agent_tasks
                .insert(id.to_string(), background_task(id));
        }
        state.bg_agent_selection = Some(4);
        state.last_bg_selector_area = Some(Rect {
            x: 0,
            y: 20,
            width: 80,
            height: 2,
        });

        // 焦点在 agent-d 时仅显示 main + agent-d；点击第二行仍映射到完整索引 4。
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 21),
        );

        assert_eq!(state.bg_agent_selection, Some(4));
        assert_eq!(state.viewing_agent_task_id.as_deref(), Some("agent-d"));
        state.bg_agent_selection = None;
        assert_eq!(bg_selector_row_at(&state, 10, 21), Some(4));
        assert_eq!(bg_selector_row_at(&state, 10, 20), Some(0));
        state.last_bg_selector_area.as_mut().unwrap().height = 1;
        assert_eq!(bg_selector_row_at(&state, 10, 20), Some(4));
        state.bg_agent_selection = Some(0);
        assert_eq!(bg_selector_row_at(&state, 10, 20), Some(0));
    }

    #[test]
    fn clicking_bottom_main_row_returns_to_main_view() {
        let mut state = ChatState::new();
        state
            .active_agent_tasks
            .insert("agent-a".to_string(), background_task("agent-a"));
        state.viewing_agent_task_id = Some("agent-a".to_string());
        state.last_bg_selector_area = Some(Rect {
            x: 0,
            y: 20,
            width: 80,
            height: 2,
        });

        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 20),
        );

        assert_eq!(state.bg_agent_selection, Some(0));
        assert!(state.viewing_agent_task_id.is_none());
    }

    /// 测试夹具自带欢迎条目（高 1 行），思考条目在其后（3 行）。
    /// 思考条目占文档第 1..=3 行。
    fn setup_state() -> ChatState {
        crate::ui::selection::take_test_clipboard_writes();
        let mut state = ChatState::test_fixture();
        let mut entry = crate::types::ChatEntry::assistant("");
        entry.reasoning_content = Some("first step\n\nsecond step".to_string());
        state.chat_history.push(entry);
        state.last_chat_area = Some(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        state.last_item_heights = vec![1, 3];
        state.total_rendered_lines = 4;
        // 与合成行高对应的最近绘制结果；首行须有可复制的标题，避免空行掩盖误写。
        state.rendered_cache.insert(
            1,
            (
                80,
                vec![
                    ratatui::text::Line::from("∴ Thought for 14s"),
                    ratatui::text::Line::from("first step"),
                    ratatui::text::Line::from("second step"),
                ],
            ),
        );
        state
    }

    /// 单击 thinking 头部：Down 只起选区不切换；Up（未拖动）才切换。
    /// 此前 Down 即切换会吞掉拖选起点，且按下瞬间行号位移让选区错位。
    #[test]
    fn click_on_thinking_header_toggles_on_up_not_down() {
        let mut state = setup_state();
        let idx = state.chat_history.len() - 1;

        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        assert!(
            !state.expanded_thinking_indices.contains(&idx),
            "Down 不得立即切换"
        );
        assert!(state.text_selection.is_selecting, "按下必须能起选区");

        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 0, 1),
        );
        assert!(state.expanded_thinking_indices.contains(&idx), "单击应展开");
        assert!(!state.text_selection.is_selecting);
        assert!(
            state.text_selection.start.is_none(),
            "单击后的单格选区必须清掉"
        );
    }

    /// 按住拖动不触发切换，且从 thinking 头部起拖也能正常选区。
    #[test]
    fn drag_from_thinking_header_selects_without_toggling() {
        let mut state = setup_state();
        let idx = state.chat_history.len() - 1;

        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 10, 2),
        );
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 10, 2),
        );

        assert!(
            !state.expanded_thinking_indices.contains(&idx),
            "拖动不得触发折叠/展开"
        );
        assert_eq!(state.text_selection.start_entry_idx, Some(idx));
        assert_eq!(state.text_selection.start, Some((0, 0)));
        assert_eq!(state.text_selection.end, Some((1, 10)));
    }

    /// 点击 AgentTask 条目 → 进入该 agent 的详情视图（teammate view）。
    /// 回归（2026-11-13）：此前 agent 条目既无 thinking 也无 tool_call，
    /// `try_toggle_on_click` 对它恒为 false —— 用户点 "Running 5 agents…"
    /// 组里任意一行都没反应，只能靠键盘 ↓+Enter。
    #[test]
    fn click_on_agent_task_entry_opens_teammate_view() {
        let mut state = ChatState::new();
        let entry = crate::types::ChatEntry::agent_task("agent-abc123", "Explore");
        state.chat_history.push(entry);
        state.last_chat_area = Some(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        // ChatState::new() 自带 1 条欢迎条目（高 1 行）；agent 条目在其后。
        state.last_item_heights = vec![1, 3];
        state.total_rendered_lines = 4;

        // 详情视图的数据源是 active_agent_tasks，先放一条 async 任务进去
        state.active_agent_tasks.insert(
            "agent-abc123".to_string(),
            crate::ui::state::store::AgentTaskInfo {
                task_id: "agent-abc123".to_string(),
                agent_type: "Explore".to_string(),
                description: "分析 agent 模块".to_string(),
                status: crate::types::AgentTaskStatus::Running,
                tool_use_count: 0,
                tokens: 0,
                is_async: true,
                is_resolved: false,
                is_error: false,
                last_tool_info: None,
                name: None,
                task_description: None,
                started_at: std::time::Instant::now(),
                finished_at: None,
                sub_entries: Vec::new(),
                entry_idx: 0,
                handoff_summary: None,
            },
        );

        // 单击该条目（Down + Up 未拖动）。欢迎条目占第 0 行，agent 条目第 1 行起。
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 0, 1),
        );
        assert_eq!(
            state.viewing_agent_task_id.as_deref(),
            Some("agent-abc123"),
            "点击 agent 行应进入详情视图"
        );
    }

    /// 点击 AgentGroup 条目 → 打开组内第一个 async 成员。
    #[test]
    fn click_on_agent_group_entry_opens_first_async_member() {
        let mut state = ChatState::new();
        state
            .chat_history
            .push(crate::types::ChatEntry::agent_group(vec![
                "agent-one".to_string(),
                "agent-two".to_string(),
            ]));
        state.last_chat_area = Some(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        // 欢迎条目 1 行 + agent 组条目（5 行：头部 + 2×2 进度行）
        state.last_item_heights = vec![1, 5];
        state.total_rendered_lines = 6;

        for id in ["agent-one", "agent-two"] {
            state.active_agent_tasks.insert(
                id.to_string(),
                crate::ui::state::store::AgentTaskInfo {
                    task_id: id.to_string(),
                    agent_type: "Explore".to_string(),
                    description: format!("任务 {id}"),
                    status: crate::types::AgentTaskStatus::Running,
                    tool_use_count: 0,
                    tokens: 0,
                    is_async: true,
                    is_resolved: false,
                    is_error: false,
                    last_tool_info: None,
                    name: None,
                    task_description: None,
                    started_at: std::time::Instant::now(),
                    finished_at: None,
                    sub_entries: Vec::new(),
                    entry_idx: 0,
                    handoff_summary: None,
                },
            );
        }

        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 0, 1),
        );
        assert_eq!(
            state.viewing_agent_task_id.as_deref(),
            Some("agent-one"),
            "点组应打开第一个 async 成员"
        );
    }

    /// 鼠标/触摸板按下到松开之间的 1 列级抖动不得触发「松开即复制」。
    ///
    /// 真实事故：用户单击 thinking 折叠头（`∴ Thinking…`），Down 在第 5 列、
    /// Up 在第 6 列，旧判定 `s == e` 不成立 → 落进 `has_selection()` 分支 →
    /// `copy_selection` 把 `∴ Thin` 这 6 个字符塞进剪贴板。用户的意图是单击，
    /// 不是复制。
    #[test]
    fn a_one_column_jitter_is_a_click_not_a_copy() {
        let mut state = setup_state();
        let idx = state.chat_history.len() - 1;

        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 1),
        );
        // 松开时向右偏了 1 列——触摸板/鼠标的常规抖动
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 6, 1),
        );

        assert!(
            state.expanded_thinking_indices.contains(&idx),
            "1 列抖动应按单击处理：触发折叠/展开"
        );
        assert!(
            state.text_selection.start.is_none(),
            "抖动选区必须被清掉，不得残留成可复制选区"
        );
    }

    /// 流式滚屏改变内容行号，但鼠标不动时不能触发自动复制。
    #[test]
    fn stationary_click_during_stream_scroll_does_not_copy() {
        let mut state = setup_state();
        let idx = state.chat_history.len() - 1;
        state.current_status_line = Some("unchanged".to_string());
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        state.scroll = 1;
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 0, 1),
        );

        assert!(state.expanded_thinking_indices.contains(&idx));
        assert!(!state.text_selection.has_selection());
        assert_eq!(state.current_status_line.as_deref(), Some("unchanged"));
        assert!(crate::ui::selection::take_test_clipboard_writes().is_empty());
    }

    /// 流式重排跨条目时仍按原点击处理，不复制头部碎片。
    #[test]
    fn click_during_layout_change_does_not_copy() {
        let mut state = setup_state();
        let idx = state.chat_history.len() - 1;
        state.current_status_line = Some("unchanged".to_string());
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        state.last_item_heights = vec![2, 3];
        state.total_rendered_lines = 5;
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 1, 1),
        );

        assert!(state.expanded_thinking_indices.contains(&idx));
        assert!(!state.text_selection.has_selection());
        assert_eq!(state.current_status_line.as_deref(), Some("unchanged"));
        assert!(crate::ui::selection::take_test_clipboard_writes().is_empty());
    }

    /// 没有当前按下动作的松开事件不能再次复制旧选区。
    #[test]
    fn unmatched_release_keeps_old_selection_without_copying() {
        let mut state = setup_state();
        let idx = state.chat_history.len() - 1;
        state.text_selection.start_selection(idx, 0, 0);
        state.text_selection.update_selection(idx, 0, 5);
        state.text_selection.end_selection();
        state.current_status_line = Some("unchanged".to_string());
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 5, 1),
        );

        assert!(state.text_selection.has_selection());
        assert_eq!(state.text_selection.end, Some((0, 5)));
        assert!(state.expanded_thinking_indices.is_empty());
        assert_eq!(state.current_status_line.as_deref(), Some("unchanged"));
        assert!(crate::ui::selection::take_test_clipboard_writes().is_empty());
    }

    /// Shift 原生选区结束后不能遗留 TUI 拖选手势。
    #[test]
    fn shift_release_ends_the_tui_gesture_without_copying() {
        let mut state = setup_state();
        state.current_status_line = Some("unchanged".to_string());
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        let mut release = mouse_event(MouseEventKind::Up(MouseButton::Left), 5, 1);
        release.modifiers = crossterm::event::KeyModifiers::SHIFT;
        handle_mouse_event(&mut state, release);

        assert!(!state.text_selection.is_selecting);
        assert!(state.text_selection.mouse_down_position.is_none());
        assert_eq!(state.current_status_line.as_deref(), Some("unchanged"));
        assert!(crate::ui::selection::take_test_clipboard_writes().is_empty());
    }

    /// 未在聊天区内拖动就到区外松开，不能把按下的单格写进剪贴板。
    #[test]
    fn release_outside_chat_without_drag_does_not_copy() {
        let mut state = setup_state();
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 5, 99),
        );

        assert!(crate::ui::selection::take_test_clipboard_writes().is_empty());
        assert!(!state.text_selection.is_selecting);
        assert!(state.expanded_thinking_indices.is_empty());
    }

    /// 中途交给 Shift 原生选择后，即使松开时 Shift 已释放也不能自动复制。
    #[test]
    fn shift_motion_cancels_tui_gesture_before_unmodified_release() {
        for kind in [
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Moved,
        ] {
            let mut state = setup_state();
            handle_mouse_event(
                &mut state,
                mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
            );
            let mut motion = mouse_event(kind, 8, 1);
            motion.modifiers = crossterm::event::KeyModifiers::SHIFT;
            handle_mouse_event(&mut state, motion);
            handle_mouse_event(
                &mut state,
                mouse_event(MouseEventKind::Up(MouseButton::Left), 8, 1),
            );

            assert!(crate::ui::selection::take_test_clipboard_writes().is_empty());
            assert!(!state.text_selection.is_selecting);
            assert!(state.text_selection.mouse_down_position.is_none());
        }
    }

    /// 模型页吃掉松开事件后必须终止旧手势，关闭它后的孤立 Up 不得复制。
    #[test]
    fn provider_picker_cancels_the_gesture_when_consuming_release() {
        let mut state = setup_state();
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        state.enter_input_modal();
        state.input_context = Some(crate::ui::state::palette::InputContext::ProviderForm);
        state.provider_form.model_picker.open = true;
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 8, 1),
        );
        assert!(!state.text_selection.is_selecting);
        state.exit_input_modal();
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 8, 1),
        );

        assert!(crate::ui::selection::take_test_clipboard_writes().is_empty());
        assert!(state.text_selection.mouse_down_position.is_none());
    }

    /// 非面板模态覆盖聊天区时，松开既不能复制底层文字，也不能遗留手势。
    #[test]
    fn modal_overlay_cancels_the_underlying_chat_gesture() {
        let mut state = setup_state();
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        state.push_modal(crate::ui::state::modal::Modal::StatusModal);
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 8, 1),
        );
        state.pop_modal();
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 8, 1),
        );

        assert!(crate::ui::selection::take_test_clipboard_writes().is_empty());
        assert!(!state.text_selection.is_selecting);
        assert!(state.expanded_thinking_indices.is_empty());
    }

    /// 面板中途覆盖鼠标落点时，不能穿透拖选后把底层 Thought 碎片复制出去。
    #[test]
    fn palette_hit_cancels_the_underlying_chat_gesture() {
        let mut state = setup_state();
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        state.push_modal(crate::ui::state::modal::Modal::Palette);
        state.palette_area = Some(Rect::new(5, 1, 20, 3));
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 8, 1),
        );
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 8, 1),
        );
        state.close_palette();
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 8, 1),
        );

        assert!(crate::ui::selection::take_test_clipboard_writes().is_empty());
        assert!(!state.text_selection.is_selecting);
        assert!(state.expanded_thinking_indices.is_empty());
    }

    /// 丢 Up 后下一次按下已经接管到面板，旧手势不能被后续 Up 重新提交。
    #[test]
    fn provider_picker_press_cancels_a_gesture_with_missing_release() {
        let mut state = setup_state();
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        state.enter_input_modal();
        state.input_context = Some(crate::ui::state::palette::InputContext::ProviderForm);
        state.provider_form.model_picker.open = true;
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 8, 1),
        );
        state.exit_input_modal();
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 8, 1),
        );

        assert!(crate::ui::selection::take_test_clipboard_writes().is_empty());
        assert!(!state.text_selection.is_selecting);
    }

    /// 孤立 Drag 既不能复活旧选区，也不能触发拖选自动滚屏。
    #[test]
    fn unmatched_drag_does_not_scroll_or_copy() {
        let mut state = scrollable_state();
        state.last_chat_area = Some(Rect::new(0, 0, 80, 5));
        crate::ui::selection::take_test_clipboard_writes();
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 8, 10),
        );
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 8, 10),
        );

        assert_eq!(state.scroll, 50);
        assert!(!state.text_selection.is_selecting);
        assert!(crate::ui::selection::take_test_clipboard_writes().is_empty());
    }

    /// 用户明确拖选 Thought 标题时照常复制，不按文字内容做过滤。
    #[test]
    fn deliberate_drag_can_copy_the_thought_header() {
        let mut state = setup_state();
        state.last_item_heights = vec![1, 1];
        state.total_rendered_lines = 2;
        state.rendered_cache.insert(
            1,
            (80, vec![ratatui::text::Line::from("∴ Thought for 14s")]),
        );
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 8, 1),
        );

        assert_eq!(
            crate::ui::selection::take_test_clipboard_writes(),
            ["∴ Thought"]
        );
        assert!(state.text_selection.has_selection());
        assert!(state.expanded_thinking_indices.is_empty());
    }

    /// 真正的拖选（≥2 列位移）仍然走「松开即复制」，不受抖动阈值影响。
    #[test]
    fn a_real_drag_still_selects_for_copy() {
        let mut state = setup_state();

        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 8, 1),
        );
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 8, 1),
        );

        assert!(
            state.expanded_thinking_indices.is_empty(),
            "拖选不得触发折叠/展开"
        );
        assert!(
            state.text_selection.has_selection(),
            "拖选后必须保留选区供复制"
        );
        assert_eq!(state.text_selection.start, Some((0, 0)));
        assert_eq!(state.text_selection.end, Some((0, 8)));
    }

    /// 拖到内容末尾之下（超出总行数）时锚点钳制到最后一行，
    /// 选区跟随到底而不是冻结在原地。
    #[test]
    fn drag_below_content_clamps_to_last_line() {
        let mut state = setup_state();

        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 10, 20),
        );

        assert_eq!(state.text_selection.end_entry_idx, Some(1));
        assert_eq!(state.text_selection.end, Some((2, 10)), "钳到最后一行");
    }

    /// 终端只上报 Down/Up、不上报中间 Drag 事件时（tmux 转发、非 SGR 鼠标
    /// 模式、事件被节流），松开位置只要与按下位置不同就必须算拖选。
    /// 此前 Up 只看 Drag 留下的锚点，终点停在按下处 → start==end 被判成
    /// 单击 → 选区被清空，表现为「左键拖选永远选不中」。
    #[test]
    fn drag_without_motion_events_still_selects() {
        let mut state = setup_state();

        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        // 注意：完全没有 Drag 事件
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 10, 2),
        );

        assert!(
            state.text_selection.has_selection(),
            "缺 Drag 事件时也必须保留选区"
        );
        assert_eq!(state.text_selection.start, Some((0, 0)));
        assert_eq!(state.text_selection.end, Some((1, 10)), "终点取自松开位置");
        assert!(
            state.expanded_thinking_indices.is_empty(),
            "未拖动判定不得因补终点而误触发折叠/展开"
        );
    }

    /// 松开位置落在聊天区之外（输入框/状态栏）时不外推终点，
    /// 保留拖动期间已记下的位置。
    #[test]
    fn release_outside_chat_keeps_last_drag_end() {
        let mut state = setup_state();

        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 5, 2),
        );
        // 松开在第 99 行——远在 24 行高的聊天区之外
        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 5, 99),
        );

        assert!(state.text_selection.has_selection());
        assert_eq!(state.text_selection.end, Some((1, 5)), "终点保持拖动时的值");
    }

    /// 不支持 SGR 鼠标模式（?1006h）的终端把「按住左键移动」编码成
    /// button 3 + motion，crossterm 解成 Moved 而非 Drag(Left)。
    /// 事件循环只放行拖选中的 Moved，处理逻辑必须把它当拖动走，
    /// 否则这类终端上选区终点永远停在按下处——正是「一拖就失去焦点」。
    #[test]
    fn moved_during_selection_is_treated_as_drag() {
        let mut state = setup_state();

        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        // 注意：拖动事件全部以 Moved 形式到达，一个 Drag 都没有
        handle_mouse_event(&mut state, mouse_event(MouseEventKind::Moved, 10, 2));
        handle_mouse_event(&mut state, mouse_event(MouseEventKind::Moved, 15, 3));

        assert!(
            state.text_selection.has_selection(),
            "Moved 必须能推进选区终点"
        );
        assert_eq!(state.text_selection.start, Some((0, 0)));
        assert_eq!(
            state.text_selection.end,
            Some((2, 15)),
            "终点跟随最后一个 Moved"
        );

        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 15, 3),
        );
        assert!(state.text_selection.has_selection());
    }

    /// 没有按下过的纯悬停 Moved 不得起选区——它是无按钮的移动事件。
    #[test]
    fn moved_without_press_does_not_start_selection() {
        let mut state = setup_state();

        handle_mouse_event(&mut state, mouse_event(MouseEventKind::Moved, 10, 2));
        handle_mouse_event(&mut state, mouse_event(MouseEventKind::Moved, 20, 3));

        assert!(
            !state.text_selection.has_selection(),
            "纯悬停 Moved 不得产生选区"
        );
        assert!(state.text_selection.start.is_none());
    }

    /// 拖选中的 Moved 越出聊天区下方时，和 Drag 一样钳到最后一行。
    #[test]
    fn moved_below_content_clamps_like_drag() {
        let mut state = setup_state();

        handle_mouse_event(
            &mut state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 1),
        );
        handle_mouse_event(&mut state, mouse_event(MouseEventKind::Moved, 10, 20));

        assert_eq!(state.text_selection.end_entry_idx, Some(1));
        assert_eq!(
            state.text_selection.end,
            Some((2, 10)),
            "Moved 越界与 Drag 走同一套钳制"
        );
    }

    // ══════════════════════════════════════════════════════════════════════
    // 工具块的展开 / 收起
    //
    // 用户反馈（原文）：「展开工具视图之后要收起它非常难 —— 得一路滚回顶部
    // 去点那个显示出来的工具名」。这里锁住三条规则：
    //   1. 点**看得见的工具名**（不是它上面那行空白）能切换
    //   2. 正文展开着时，点正文里任意一行都能收起（不必滚回顶部）
    //   3. TodoWrite 的任务清单不可折叠，点它什么也不发生
    // ══════════════════════════════════════════════════════════════════════

    fn tool_call_entry(id: &str, name: &str) -> crate::types::ChatEntry {
        crate::types::ChatEntry::tool_call(
            "",
            crate::types::StarToolCall {
                id: id.to_string(),
                call_type: "function".to_string(),
                function: crate::types::StarToolCallFunction {
                    name: name.to_string(),
                    arguments: r#"{"file_path":"app/main.py"}"#.to_string(),
                },
            },
        )
    }

    fn tool_result_entry(id: &str, name: &str, output: &str) -> crate::types::ChatEntry {
        crate::types::ChatEntry::tool_result(
            "",
            crate::types::StarToolCall {
                id: id.to_string(),
                call_type: "function".to_string(),
                function: crate::types::StarToolCallFunction {
                    name: name.to_string(),
                    arguments: r#"{"file_path":"app/main.py"}"#.to_string(),
                },
            },
            crate::types::ToolResult {
                success: true,
                output: Some(output.to_string()),
                error: None,
                data: None,
                llm_content: None,
            },
        )
    }

    /// 一个会话：用户消息 → 助手消息 → 工具头 → 工具体。
    /// 渲染后工具名那一行在文档里的绝对行号由 `tool_header_row` 给出。
    fn tool_block_state() -> ChatState {
        let mut state = ChatState::new();
        state.chat_history = vec![
            crate::types::ChatEntry::user("看看文件"),
            crate::types::ChatEntry::assistant("好"),
            tool_call_entry("t1", "Read"),
            tool_result_entry("t1", "Read", "line A\nline B\nline C"),
        ];
        state.last_chat_area = Some(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        state
    }

    /// 渲染一遍并把渲染结果写回 state（与真实渲染路径同源）。
    fn render(state: &mut ChatState) -> Vec<ratatui::text::Line<'static>> {
        let lines = crate::ui::components::chat_history::render_chat_lines(state, 80);
        state.total_rendered_lines = lines.len();
        lines.as_ref().clone()
    }

    /// 找出含 `needle` 的那一行的绝对行号。
    fn row_containing(lines: &[ratatui::text::Line<'static>], needle: &str) -> usize {
        lines
            .iter()
            .position(|l| {
                let t: String = l
                    .spans
                    .iter()
                    .map(|s| s.content.as_ref().to_string())
                    .collect();
                t.contains(needle)
            })
            .unwrap_or_else(|| panic!("渲染结果里没有 {needle:?} 那一行"))
    }

    /// 工具名按注册名渲染。
    fn tool_header_row(state: &mut ChatState) -> usize {
        let lines = render(state);
        row_containing(&lines, "Read(")
    }

    fn click_at(state: &mut ChatState, row: u16) {
        handle_mouse_event(
            state,
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, row),
        );
        handle_mouse_event(
            state,
            mouse_event(MouseEventKind::Up(MouseButton::Left), 0, row),
        );
    }

    /// 新工具块前的分隔行不能响应点击，实际标题仍能命中正确的调用。
    #[test]
    fn adjacent_tool_separator_and_header_have_distinct_click_targets() {
        let mut state = ChatState::test_fixture();
        state.chat_history = vec![
            tool_call_entry("first", "Read"),
            tool_result_entry("first", "Read", "line A"),
            tool_call_entry("second", "Bash"),
            tool_result_entry("second", "Bash", "done"),
        ];
        state.last_chat_area = Some(Rect::new(0, 0, 80, 24));
        let lines = render(&mut state);
        let header = row_containing(&lines, "Bash");
        assert!(lines[header - 1]
            .spans
            .iter()
            .all(|span| span.content.trim().is_empty()));
        click_at(&mut state, (header - 1) as u16);
        assert!(state.expanded_tool_call_ids.is_empty());
        click_at(&mut state, header as u16);
        assert!(state.expanded_tool_call_ids.contains("second"));
        assert!(!state.expanded_tool_call_ids.contains("first"));
    }

    /// 回归：点**看得见的工具名**那一行能展开。
    ///
    /// 旧实现判的是「entry 的第 0 行」——工具头 entry 渲染出来是
    /// `[前导空行] + [工具名行]`，所以第 0 行是那行看不见的空白。
    /// 于是用户的体验是「点工具名没反应，点工具名上面那行空白才有反应」。
    #[test]
    fn clicking_the_visible_tool_name_toggles_the_block() {
        let mut state = tool_block_state();
        let header_row = tool_header_row(&mut state);

        assert!(!state.expanded_tool_call_ids.contains("t1"), "初始是折叠态");

        click_at(&mut state, header_row as u16);

        assert!(
            state.expanded_tool_call_ids.contains("t1"),
            "点工具名必须能展开（而不是点它上面那行空白）"
        );
    }

    /// 回归：工具名上面那行空白**不是**切换目标。
    ///
    /// 这行是分隔用的空行，点了它什么也不该发生 —— 否则"点工具名没反应"
    /// 这个症状会被"点空白有反应"掩盖过去。
    #[test]
    fn clicking_the_blank_above_the_tool_name_does_nothing() {
        let mut state = tool_block_state();
        let header_row = tool_header_row(&mut state);
        assert!(header_row > 0, "工具名上面应当有一行分隔空行");

        click_at(&mut state, (header_row - 1) as u16);

        assert!(
            !state.expanded_tool_call_ids.contains("t1"),
            "点工具名上面那行空白不得切换"
        );
    }

    /// 回归：正文展开着时，点正文里任意一行都能收起。
    ///
    /// 这条是用户反馈的核心：展开后的正文可能几十上百行，工具名远在屏幕外，
    /// 不这样就得一路滚回顶部才收得起来。
    #[test]
    fn clicking_inside_an_expanded_body_collapses_it() {
        let mut state = tool_block_state();
        let header_row = tool_header_row(&mut state);

        // 先展开（点工具名）
        click_at(&mut state, header_row as u16);
        assert!(state.expanded_tool_call_ids.contains("t1"), "先展开");

        // 重新渲染 —— 真实流程里两次点击之间一定有一帧
        let lines = render(&mut state);
        let body_row = row_containing(&lines, "line B");
        assert!(
            body_row > header_row,
            "正文行必须在工具名下面（body_row={body_row}, header_row={header_row}）"
        );

        // 再点正文中间那一行
        click_at(&mut state, body_row as u16);

        assert!(
            !state.expanded_tool_call_ids.contains("t1"),
            "点正文里任意一行必须能收起，不必滚回工具名"
        );
    }

    /// 回归：折叠着的正文，点它也能展开。
    #[test]
    fn clicking_the_collapsed_summary_expands_it() {
        let mut state = tool_block_state();
        let header_row = tool_header_row(&mut state);

        // 工具体紧跟在工具头后面（工具序列不加空行），摘要行就在它下面
        click_at(&mut state, (header_row + 1) as u16);

        assert!(
            state.expanded_tool_call_ids.contains("t1"),
            "点折叠态的摘要行必须能展开"
        );
    }

    /// 回归：TodoWrite 的任务清单不可折叠 —— 点它什么也不发生。
    ///
    /// 清单整份渲染、不看展开位（TaskList），对它做折叠/展开
    /// 没有意义；真让它翻起来，屏幕上还是同一份清单，纯属骗人。
    #[test]
    fn clicking_a_todowrite_block_does_nothing() {
        let mut state = ChatState::new();
        state.chat_history = vec![
            crate::types::ChatEntry::user("列个计划"),
            tool_call_entry("t2", "TodoWrite"),
            tool_result_entry("t2", "TodoWrite", "ok"),
        ];
        state.last_chat_area = Some(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        let lines = render(&mut state);
        let header_row = row_containing(&lines, "TodoWrite");

        click_at(&mut state, header_row as u16);
        assert!(
            !state.expanded_tool_call_ids.contains("t2"),
            "TodoWrite 不得被折叠/展开"
        );

        click_at(&mut state, (header_row + 1) as u16);
        assert!(
            !state.expanded_tool_call_ids.contains("t2"),
            "TodoWrite 的清单不得被折叠/展开"
        );
    }

    /// 回归：收起之后，工具名那一行必须还在视口里。
    ///
    /// 收起时正文整段消失，下面的内容会上移；视口若停在原处，
    /// 用户看到的是一段毫不相干的内容 —— 像是"点了没反应"。
    #[test]
    fn collapsing_keeps_the_tool_name_in_view() {
        // 正文要够长，长到"用户正在正文中间"时工具名已经滚出视口
        let long_output = (1..=40)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut state = ChatState::new();
        state.chat_history = vec![
            crate::types::ChatEntry::user("看看文件"),
            crate::types::ChatEntry::assistant("好"),
            tool_call_entry("t1", "Read"),
            tool_result_entry("t1", "Read", &long_output),
        ];
        state.last_chat_area = Some(Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        });
        state.last_chat_height = 6;

        let header_row = tool_header_row(&mut state);
        click_at(&mut state, header_row as u16);
        assert!(state.expanded_tool_call_ids.contains("t1"), "先展开");

        // 重新渲染，再把视口滚到正文中间 —— 此刻工具名已滚出视口
        let lines = render(&mut state);
        let body_row = row_containing(&lines, "line 20");
        state.scroll = body_row - 2;
        let screen_row = (body_row - state.scroll) as u16;

        // 点正文里那一行 → 收起
        click_at(&mut state, screen_row);
        assert!(!state.expanded_tool_call_ids.contains("t1"), "已收起");

        // 收起后工具名必须回到视口里
        let scroll = state.scroll;
        let viewport = state.last_chat_height as usize;
        assert!(
            header_row >= scroll && header_row < scroll + viewport,
            "收起后工具名必须仍在视口内（scroll={scroll}, header_row={header_row}）"
        );
    }
}

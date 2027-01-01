//! 命令面板（Ctrl+P）。
//!
//! 本文件只管**调度与渲染**：按 PaletteMode 挑条目、过滤、画框。
//! 条目本身在 [items]，条目描述在 [describe]。
//!
//! # 视觉方向：它是一个终端输入区，不是一个网页弹窗
//!
//! 面板此前照着"模态弹窗"的样式做：圆角双层边框、emoji 图标、四种角色各配
//! 一种颜色、每一行都加粗。五个角色五种颜色意味着**没有重点**；双层边框让
//! 搜索框和外框看起来像两个控件叠在一起；等粗的每一行则让层级消失。
//!
//! 现在按**终端自己的语法**重做：
//!
//! - **层级用缩进**表达，不��颜色。分组标题顶格，分组内的条目缩进 2 列 ——
//!   终端里没有别的东西用缩进表达层级，这一处独占它（见 `INDENT_GROUPED`）。
//! - **只有一处有颜色**：当前选中行（主题的 `selection_bg`）。其余全是同一支
//!   灰阶，靠字重和颜色深浅分层。
//! - **一个边框**。外框即是搜索框的边框，不再套第二层。
//! - **字重只在一处用**：选中项（`BOLD`）。普通项不加粗 —— 12 行全粗等于
//!   12 行都没粗。
//! - **没有 emoji**。`⟳` `＋` `⏳` `●` 这些符号被去掉：其中 `⏳` 是宽字符
//!   （占两列），`＋` `●` `←` 是歧义宽度，在不同终端里对齐各不相同。

pub mod describe;
pub mod items;
mod subagent_models;

use crate::core::config::providers::ALL_PROVIDERS;
use crate::ui::state::{ChatState, PaletteAction, PaletteItem, PaletteMode};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
    Frame,
};
use std::collections::HashSet;
use unicode_width::UnicodeWidthStr;

pub use items::*;

/// 按内容取宽度，并限制在可读范围内；小终端优先服从可用空间。
const PALETTE_MIN_WIDTH: usize = 64;
const PALETTE_MAX_WIDTH: usize = 96;

/// 分组内条目的缩进列数。
///
/// 缩进是这个面板唯一的层级手段：分组标题顶格，它下面的条目缩进两列。
/// 散项（刷新、加 provider、返回）不缩进 —— 它们不属于任何分组。
const INDENT_GROUPED: usize = 2;

/// 描述与标题之间的间隔列数。
///
/// 两列：一个空格会让描述看起来像标题的一部分（"Status Not set"），四列以上
/// 则会在窄面板里挤掉本来放得下的描述。
const DESCRIPTION_GAP: usize = 2;

/// 选中标记占的列数。
///
/// `List::highlight_symbol` 的宽度会从每一行的可用宽度里扣掉 —— 所以算
/// "这一行还剩几列" 时必须把它算进去，否则会以为放得下、实际被右边界切掉
/// 最后一个词（"Config paths, languag"）。
const HIGHLIGHT_SYMBOL_WIDTH: usize = 2;

pub fn palette_item_matches_query(item: &PaletteItem, query_lower: &str) -> bool {
    if query_lower.is_empty() {
        return true;
    }

    if item.label.to_lowercase().contains(query_lower) {
        return true;
    }

    if item.description.to_lowercase().contains(query_lower) {
        return true;
    }

    if let Some(category) = &item.category {
        if category.to_lowercase().contains(query_lower) {
            return true;
        }
    }

    false
}

pub fn get_items(mode: &PaletteMode, state: &ChatState) -> Vec<PaletteItem> {
    match mode {
        PaletteMode::Main => get_main_palette_items_for_state(Some(state)),
        // 过滤词由 `state.palette_filter` 提供（`get_items` 没有 query 参数，
        // 所以这里只出全部条目，真正的过滤统一在 `get_search_items` /
        // `palette_item_matches_query` 里做，和其它模式完全一致）。
        PaletteMode::Command => crate::commands::system::command_palette_items_with_plugins(
            "/",
            state.plugin_commands.candidates(),
        ),
        PaletteMode::Session => get_session_palette_items(),
        PaletteMode::System => get_system_palette_items(),
        PaletteMode::Agent => get_agent_palette_items(),
        PaletteMode::Provider => {
            get_provider_palette_items(&state.configured_providers, &state.keyless_providers)
        }
        PaletteMode::ProviderPopular => get_provider_popular_items(&state.configured_providers),
        PaletteMode::ProviderOther => get_provider_other_items(&state.configured_providers),
        PaletteMode::ProviderLocal => get_provider_local_items(&state.configured_providers),
        PaletteMode::ProviderOptions(pid) => {
            get_provider_options_items(pid, &state.configured_providers)
        }
        PaletteMode::ProviderDelete(provider_id) => get_provider_delete_items(provider_id),
        PaletteMode::Memory => get_memory_palette_items(),
        PaletteMode::AgentMode => get_agent_mode_palette_items(),
        PaletteMode::SubagentModels => subagent_models::settings_items(state),
        PaletteMode::SubagentModelPolicy => subagent_models::policy_items(state),
        PaletteMode::SubagentModelRole { provider_id, role } => {
            subagent_models::role_items(state, provider_id, role)
        }
        PaletteMode::ThinkingEffort => {
            get_thinking_effort_palette_items(&state.thinking_effort, &state.current_model)
        }
        PaletteMode::ContextWindow => get_context_window_palette_items(
            state
                .requested_runtime_settings
                .as_ref()
                .map(|settings| settings.context_window)
                .or_else(|| {
                    state
                        .context_window_override
                        .map(crate::core::context_policy::ContextWindowSelection::Fixed)
                })
                .unwrap_or_default(),
        ),
        PaletteMode::Theme => get_theme_palette_items(state),
        PaletteMode::Model => get_model_palette_items(
            &state.available_models,
            &state.current_model,
            // 走 `models_loading()` 而不是裸标志：worker 那边的回复一旦丢���，
            // 裸标志会永远停在 true，转圈停不下来。
            state.models_loading(),
            &state.model_provider_map,
            state.models_list_age_secs(),
        ),
        PaletteMode::Project => get_project_palette_items(),
        PaletteMode::Integrations => get_integrations_palette_items(),
        PaletteMode::McpManage => get_mcp_manage_palette_items(),
        PaletteMode::Help => get_help_palette_items(),
        PaletteMode::Language => get_language_palette_items(),
        PaletteMode::OutputStyle => get_output_style_palette_items(),
        PaletteMode::Git => get_git_palette_items(),
        PaletteMode::Mcp => vec![],
    }
}

pub fn get_search_items(mode: &PaletteMode, state: &ChatState, query: &str) -> Vec<PaletteItem> {
    if query.trim().is_empty() {
        return get_items(mode, state);
    }

    match mode {
        PaletteMode::Main => get_global_search_palette_items(state),
        PaletteMode::Provider => get_items(mode, state),
        _ => get_items(mode, state),
    }
}

/// 面板这一页是否按分类分组渲染。
///
/// # 搜索时一律平铺
///
/// 全局搜索的结果来自十几个来源（模型、provider、命令、会话……），按来源分组
/// 会把一份**排名列表**切成一堆碎片 —— 搜索要的是排序，不是归类。所以只要
/// 过滤词非空，这一页就平铺：没有分组标题，也没有缩进。
pub fn palette_is_grouped(mode: &PaletteMode, query: &str) -> bool {
    let _ = mode;
    query.trim().is_empty()
}

/// 一个分类标题是不是**在重复页面标题**。
///
/// 主题页的分类叫 "Theme"、页面标题也是 "Theme"；语言页、上下文页同理。
/// 同一个词在一屏里出现两次，用户得读两遍才知道它不是两件事。
///
/// 大小写不敏感 —— 分类名是 i18n 的结果，页面标题是硬编码的英文，
/// "Context Window" 与 "Context window" 指的是同一件事。
fn palette_category_repeats_title(mode: &PaletteMode, category: &str) -> bool {
    category.eq_ignore_ascii_case(&palette_scope(mode, ""))
}

/// 这个分类要不要画标题（以及要不要给它的条目缩进）。
///
/// 缩进的意义是"这一行属于上面那个组"。没有标题就没有组，也就没有缩进 ——
/// 两件事必须一起决定，否则会出现"缩进了却找不到组标题"的悬空缩进。
///
/// 唯一的例外是"分类名与页面标题相同"：页面标题已经在说"这是主题页"，
/// 再画一个 "Theme" 标题只是把同一个词念两遍。
pub fn palette_category_has_header(mode: &PaletteMode, query: &str, category: &str) -> bool {
    palette_is_grouped(mode, query) && !palette_category_repeats_title(mode, category)
}

/// 面板里**真正画出来的顺序**，也是 `selected_palette_index` 唯一该解释的顺序。
///
/// # 为什么必须有这一个函数
///
/// 渲染和按键曾经各自按**不同**的顺序解释 `selected_palette_index`：
///
/// - `render_palette` 先画带 `category` 的条目、再画 `category: None` 的散项，
///   于是 `selectable_indices` 是**渲染序**；
/// - `handle_palette` 的 Enter 直接 `filtered[index]`，是**过滤序**。
///
/// 模型面板正好同时有两种：`⟳ Fetch model list from API` 是 `category: None`
/// 且被 `push_model_refresh_option` 放在**第一位**，其余模型按 provider 分组。
///
/// 于是渲染序 = `[模型…, 刷新]`，过滤序 = `[刷新, 模型…]` —— **同一个下标指向两个
/// 不同的条目**。用户把高亮移到某个模型上按 Enter，触发的是刷新模型列表；列表
/// 重新拉一遍、模型没换，表现就是"这个模型怎么都切不上去"。
///
/// 返回值按渲染序排列，且**只含可选项**（标题行不算），所以
/// `display_items[i]` 就是第 `i` 个可选项 —— 画高亮和响应 Enter 必须都用它。
///
/// # 置顶 / 置底
///
/// Providers 页的刷新与「Add New Provider」置顶，返回项固定压到最后。
/// Models 页只列模型，当前模型保留在所属分组内，刷新状态单独绘制。
pub fn palette_display_items(
    mode: &PaletteMode,
    state: &ChatState,
    query: &str,
) -> Vec<PaletteItem> {
    let query_lower = query.trim().to_lowercase();
    let filtered: Vec<PaletteItem> = get_search_items(mode, state, query)
        .into_iter()
        .filter(|item| palette_item_matches_query(item, &query_lower))
        .collect();

    // 先把置顶/置底项摘出来，剩下的才参与分组。用稳定排序保证同组内的原始
    // 顺序不变（自定义 provider 的 order、模型列表顺序都得原样保留）。
    let mut pinned_top: Vec<PaletteItem> = Vec::new();
    let mut pinned_bottom: Vec<PaletteItem> = Vec::new();
    let mut rest: Vec<PaletteItem> = Vec::new();
    for item in filtered {
        match palette_pin_rank(&item, mode) {
            0 | 1 => pinned_top.push(item),
            3 => pinned_bottom.push(item),
            _ => rest.push(item),
        }
    }
    pinned_top.sort_by_key(|item| palette_pin_rank(item, mode));

    let mut ordered = pinned_top;
    // 分不分组：**只有**渲染器也会画标题时才重排。
    //
    // 两边各算一套就是当初那个 bug 的温床 —— 渲染按 A 排序、Enter 按 B 解释
    // 同一个下标。这里用的 `palette_is_grouped` 与渲染器共用。
    //
    // 注意"某个分类的标题被抑制"（分类名与页面标题相同）不影响**重排**：
    // 重排只是让同分类的条目挨在一起，标题画不画是渲染时逐个分类决定的。
    // 于是主题页虽然不画 "Theme" 标题，条目仍然是连着的一整块。
    if palette_is_grouped(mode, query) {
        let mut groups: Vec<(String, Vec<PaletteItem>)> = Vec::new();
        let mut loose: Vec<PaletteItem> = Vec::new();
        for item in rest {
            match item.category.clone() {
                // `None` 不兜底成 "Other"：否则单条返回项会被提升成一个只含自己的
                // "Other" 分组标题。
                None => loose.push(item),
                Some(category) => match groups.iter_mut().find(|(name, _)| *name == category) {
                    Some((_, items)) => items.push(item),
                    None => groups.push((category, vec![item])),
                },
            }
        }

        for (_, items) in groups {
            ordered.extend(items);
        }
        ordered.extend(loose);
    } else {
        // 搜索时是平铺的：没有分组标题，provider 信息不能跟着消失。
        //
        // 分组视图里 provider 写在**分组标题**上（条目描述里已省掉，避免同一个
        // 词念两遍）；平铺时没有标题，就把 provider 补回描述 —— 否则搜索结果
        // 里只剩一串模型名，用户无从判断哪个属于哪家 provider。
        if matches!(mode, PaletteMode::Model) {
            for item in rest.iter_mut() {
                if item.description.is_empty() {
                    if let Some(category) = &item.category {
                        item.description = category.clone();
                    }
                }
            }
        }
        ordered.extend(rest);
    }

    ordered.extend(pinned_bottom);
    ordered
}

/// 返回模型面板打开时应聚焦的条目：当前模型优先，其次第一个可选项。
///
/// 自动刷新不占可选项；默认焦点跟随当前模型在所属分组中的位置。
pub fn model_selection_index(state: &ChatState) -> usize {
    let items = palette_display_items(&PaletteMode::Model, state, "");
    items
        .iter()
        .position(|item| {
            matches!(
                item.action,
                PaletteAction::SetModel { ref model, .. } if model == &state.current_model
            )
        })
        .unwrap_or_else(|| {
            items
                .iter()
                .position(|item| !matches!(item.action, PaletteAction::RefreshModels))
                .unwrap_or(0)
        })
}

/// 策略页打开时聚焦已保存的选项，不改变其显示顺序。
pub(crate) fn subagent_policy_selection_index(state: &ChatState) -> usize {
    let current = crate::core::agents::model_selection::canonical_model_role(
        &state.subagent_model_settings.default_model,
    )
    .unwrap_or(&state.subagent_model_settings.default_model);
    palette_display_items(&PaletteMode::SubagentModelPolicy, state, "")
        .iter()
        .position(|item| {
            matches!(
                &item.action,
                PaletteAction::SetSubagentModelDefault { model, .. } if model == current
            )
        })
        .unwrap_or(0)
}

/// 全局动作在列表里的位置：0/1 置顶，3 置底，2 跟随原有分组。
///
/// 只在模型/Providers 两页置顶刷新项：全局搜索里它只是一个普通结果，抢到
/// 第一条反而会盖住用户真正在找的命令。
fn palette_pin_rank(item: &PaletteItem, mode: &PaletteMode) -> u8 {
    match (&item.action, mode) {
        (PaletteAction::RefreshModels, PaletteMode::Model | PaletteMode::Provider) => 0,
        (PaletteAction::OpenProviderForm, PaletteMode::Provider) => 1,
        (PaletteAction::Back, _) => 3,
        _ => 2,
    }
}

/// 这个条目是不是"当前正在用的模型"。
///
/// 模型页用它做两件事：把当前模型置顶、给它单独的强调色。两处必须用
/// **同一个**判据 —— 否则会出现"排在最上面却没颜色"或者"有颜色却不在
/// 最上面"这种自相矛盾的面板。
fn palette_item_is_current_model(item: &PaletteItem, current_model: &str) -> bool {
    matches!(
        &item.action,
        PaletteAction::SetModel { model, .. } if model.as_str() == current_model
    )
}

/// 面板标题。
///
/// 标题只说**这是哪一页**，不重复"按 Ctrl+P 打开"—— 面板已经开着了，
/// 把入口键写进标题既占地方，又承诺了一个不总成立的按键（Esc 只在有
/// 历史时才回退，无历史时是关闭面板）。
pub fn palette_title(mode: &PaletteMode, query: &str) -> String {
    format!(" {} ", palette_scope(mode, query))
}

/// 这一页的**名字**（标题栏里那一行）。
///
/// 单独抽出来，是因为"某个分类标题是不是在重复页面标题"这条判断需要它 ——
/// 主题页的分类叫 "Theme"、页面标题也叫 "Theme"，同一个词在一屏里出现两次
/// 就是噪音。
fn palette_scope(mode: &PaletteMode, query: &str) -> String {
    if !query.trim().is_empty() && matches!(mode, PaletteMode::Main) {
        return "Search all".to_string();
    }
    match mode {
        PaletteMode::Main => "Actions",
        PaletteMode::Command => "Commands",
        PaletteMode::Provider => "Providers",
        PaletteMode::Session => "Session",
        PaletteMode::System => "Settings",
        PaletteMode::Agent => "Agent",
        PaletteMode::Memory => "Memory",
        PaletteMode::Git => "Git",
        PaletteMode::Mcp => "MCP",
        PaletteMode::Project => "Project",
        PaletteMode::Integrations => "Integrations",
        PaletteMode::McpManage => "MCP",
        PaletteMode::Help => "Help",
        PaletteMode::Model => "Models",
        PaletteMode::SubagentModels => {
            return crate::core::i18n::t1("palette.subagent.title");
        }
        PaletteMode::SubagentModelPolicy => {
            return crate::core::i18n::t1("palette.subagent.default_strategy");
        }
        PaletteMode::SubagentModelRole { role, .. } => {
            return format!(
                "{} · {}",
                crate::core::i18n::t1("palette.subagent.role_mappings"),
                crate::ui::services::subagent_models::role_label(role)
            );
        }
        PaletteMode::AgentMode => "Approval mode",
        PaletteMode::ThinkingEffort => "Thinking",
        PaletteMode::ContextWindow => "Context window",
        PaletteMode::Theme => "Theme",
        PaletteMode::ProviderPopular => "Popular providers",
        PaletteMode::ProviderOther => "Regional providers",
        PaletteMode::ProviderLocal => "Local providers",
        PaletteMode::ProviderOptions(_) => "Provider setup",
        PaletteMode::ProviderDelete(_) => "Remove provider",
        PaletteMode::Language => "Language",
        PaletteMode::OutputStyle => "Output style",
    }
    .to_string()
}

/// 搜索框的占位符 —— 说的是**这一页能搜什么**，不是"搜索"两个字。
///
/// 此前 Main 页写的是 "Search actions, models, providers"，但 Main 页空输入时
/// 显示的是全部动作（不是搜索结果），标题写着 "Actions"、占位符写着 "Search…"，
/// 两句话描述的是两种不同状态，读者得先猜面板现在是哪种。
pub fn palette_placeholder(mode: &PaletteMode) -> &'static str {
    match mode {
        PaletteMode::Main => "Filter actions",
        PaletteMode::Command => "Filter commands",
        PaletteMode::Provider => "Filter providers",
        PaletteMode::Model => "Filter models",
        PaletteMode::Language => "Filter languages",
        PaletteMode::System => "Filter settings",
        PaletteMode::Memory => "Filter memory actions",
        PaletteMode::Session => "Filter session actions",
        PaletteMode::Theme => "Filter themes",
        PaletteMode::AgentMode => "Filter modes",
        PaletteMode::ThinkingEffort => "Filter levels",
        PaletteMode::ContextWindow => "Filter sizes",
        PaletteMode::OutputStyle => "Filter styles",
        PaletteMode::Help => "Filter commands",
        _ => "Filter",
    }
}

fn get_global_search_palette_items(state: &ChatState) -> Vec<PaletteItem> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();

    push_unique_actionable_items(
        &mut items,
        &mut seen,
        get_main_palette_items_for_state(Some(state))
            .into_iter()
            .filter(|item| !matches!(item.action, PaletteAction::Navigate(_)))
            .collect(),
    );
    push_unique_actionable_items(
        &mut items,
        &mut seen,
        vec![subagent_models::entry(Some(crate::core::i18n::t1(
            "palette.cat.ai",
        )))],
    );
    push_unique_actionable_items(&mut items, &mut seen, get_session_palette_items());
    push_unique_actionable_items(&mut items, &mut seen, get_project_palette_items());
    push_unique_actionable_items(&mut items, &mut seen, get_integrations_palette_items());
    push_unique_actionable_items(&mut items, &mut seen, get_memory_palette_items());
    push_unique_actionable_items(&mut items, &mut seen, get_system_palette_items());
    push_unique_actionable_items(&mut items, &mut seen, get_help_palette_items());
    push_unique_actionable_items(&mut items, &mut seen, get_agent_mode_palette_items());
    push_unique_actionable_items(
        &mut items,
        &mut seen,
        get_all_provider_search_items(&state.configured_providers),
    );

    if !state.available_models.is_empty() {
        push_unique_actionable_items(
            &mut items,
            &mut seen,
            get_model_palette_items(
                &state.available_models,
                &state.current_model,
                // 与 Model 页同口径：走带 15s 死线的 `models_loading()`，
                // 裸标志在 worker 回复丢失时会永远停在 true。
                state.models_loading(),
                &state.model_provider_map,
                state.models_list_age_secs(),
            ),
        );
    }

    items
}

fn get_all_provider_search_items(configured: &[String]) -> Vec<PaletteItem> {
    let builtin_ids: HashSet<&str> = ALL_PROVIDERS.iter().map(|p| p.id).collect();
    // 变量名刻意不叫 `items`：本文件里 `items` 是 `pub mod items`，同名绑定虽然
    // 分属值/模块两个命名空间、不影响 `items::provider_row_is_hidden` 解析，但读
    // 代码时很容易看错。
    let mut provider_items: Vec<PaletteItem> = ALL_PROVIDERS
        .iter()
        .filter(|provider| !items::provider_row_is_hidden(provider.id))
        .map(|provider| build_provider_item_flat(provider, configured))
        .collect();

    // Add custom providers
    for id in configured
        .iter()
        .filter(|id| !builtin_ids.contains(id.as_str()))
    {
        provider_items.push(PaletteItem {
            id: format!("provider_{}", id),
            label: id.clone(),
            description: "Custom provider".to_string(),
            category: Some("Custom".to_string()),
            action: PaletteAction::Navigate(PaletteMode::ProviderOptions(id.clone())),
        });
    }

    provider_items
}

fn is_actionable_item(item: &PaletteItem) -> bool {
    !matches!(item.action, PaletteAction::Back)
}

fn push_unique_actionable_items(
    target: &mut Vec<PaletteItem>,
    seen: &mut HashSet<String>,
    items: Vec<PaletteItem>,
) {
    for item in items.into_iter().filter(is_actionable_item) {
        let key = format!(
            "{}|{}|{}",
            item.label.to_lowercase(),
            item.description.to_lowercase(),
            palette_action_key(&item.action)
        );
        if seen.insert(key) {
            target.push(item);
        }
    }
}

fn palette_action_key(action: &PaletteAction) -> String {
    match action {
        PaletteAction::Navigate(mode) => format!("navigate:{}", palette_mode_key(mode)),
        PaletteAction::ShowStatus => "show_status".to_string(),
        PaletteAction::ShowModelMenu => "show_model_menu".to_string(),
        PaletteAction::ShowProviderMenu => "show_provider_menu".to_string(),
        PaletteAction::ShowSessionMenu => "show_session_menu".to_string(),
        PaletteAction::ExecuteCommand(cmd) => format!("execute:{}", cmd),
        PaletteAction::TypeCommand(cmd) => format!("type:{}", cmd),
        PaletteAction::SelectProvider(provider_id) => format!("provider:{}", provider_id),
        PaletteAction::ToggleFeature(feature) => format!("toggle:{}", feature),
        PaletteAction::Back => "back".to_string(),
        // 去重键必须含 provider：两个 provider 可以合法地提供同名模型，只用
        // 模型名会把其中一条去重掉，另一个就永远选不到（`get_model_palette_items`
        // 里同理，`id` 也带上了 owner）。
        PaletteAction::SetModel { model, provider_id } => match provider_id {
            Some(owner) => format!("model:{}@{}", model, owner),
            None => format!("model:{}", model),
        },
        PaletteAction::SetSubagentModelDefault { provider_id, model } => {
            format!("subagent_default:{provider_id}:{model}")
        }
        PaletteAction::SetSubagentModelRole {
            provider_id,
            role,
            model,
        } => {
            format!("subagent_role:{provider_id}:{role}:{model:?}")
        }
        PaletteAction::InputSubagentModelRole { provider_id, role } => {
            format!("subagent_role_input:{provider_id}:{role}")
        }
        PaletteAction::SetAgentMode(mode) => format!("agent_mode:{}", mode),
        PaletteAction::SetThinkingEffort(effort) => {
            format!("thinking_effort:{}", effort.as_str())
        }
        PaletteAction::SetContextWindow(selection) => {
            format!("context_window:{}", selection.display())
        }
        PaletteAction::InputContextWindow => "input_context_window".to_string(),
        PaletteAction::SetTheme(theme) => format!("theme:{}", theme),
        PaletteAction::SetOutputStyle(style) => format!("output_style:{}", style),
        PaletteAction::ShowLogSelector => "show_log_selector".to_string(),
        PaletteAction::ShowContextViz => "show_context_viz".to_string(),
        PaletteAction::ToggleVimMode => "toggle_vim_mode".to_string(),
        PaletteAction::ToggleMouseCapture => "toggle_mouse_capture".to_string(),
        PaletteAction::ToggleUiVerbose => "toggle_ui_verbose".to_string(),
        PaletteAction::CreatePr => "create_pr".to_string(),
        PaletteAction::ToggleColorblindMode => "toggle_colorblind_mode".to_string(),
        PaletteAction::EditProvider(provider_id) => format!("edit_provider:{}", provider_id),
        PaletteAction::OpenProviderForm => "open_provider_form".to_string(),
        PaletteAction::DeleteProvider(provider_id) => format!("delete_provider:{}", provider_id),
        PaletteAction::ClearProviderKey(provider_id) => {
            format!("clear_provider_key:{}", provider_id)
        }
        PaletteAction::RefreshModels => "refresh_models".to_string(),
        PaletteAction::OpenMcpModal => "open_mcp_modal".to_string(),
        PaletteAction::OpenMarketModal => "open_market_modal".to_string(),
    }
}

fn palette_mode_key(mode: &PaletteMode) -> String {
    match mode {
        PaletteMode::Main => "main".to_string(),
        PaletteMode::Command => "command".to_string(),
        PaletteMode::Provider => "provider".to_string(),
        PaletteMode::Session => "session".to_string(),
        PaletteMode::System => "system".to_string(),
        PaletteMode::Agent => "agent".to_string(),
        PaletteMode::Memory => "memory".to_string(),
        PaletteMode::Git => "git".to_string(),
        PaletteMode::Mcp => "mcp".to_string(),
        PaletteMode::Project => "project".to_string(),
        PaletteMode::Integrations => "integrations".to_string(),
        PaletteMode::McpManage => "mcp_manage".to_string(),
        PaletteMode::Help => "help".to_string(),
        PaletteMode::Model => "model".to_string(),
        PaletteMode::SubagentModels => "subagent_models".to_string(),
        PaletteMode::SubagentModelPolicy => "subagent_policy".to_string(),
        PaletteMode::SubagentModelRole { provider_id, role } => {
            format!("subagent_role:{provider_id}:{role}")
        }
        PaletteMode::AgentMode => "agent_mode".to_string(),
        PaletteMode::ThinkingEffort => "thinking_effort".to_string(),
        PaletteMode::ContextWindow => "context_window".to_string(),
        PaletteMode::Theme => "theme".to_string(),
        PaletteMode::ProviderPopular => "provider_popular".to_string(),
        PaletteMode::ProviderOther => "provider_other".to_string(),
        PaletteMode::ProviderLocal => "provider_local".to_string(),
        PaletteMode::ProviderOptions(provider_id) => format!("provider_options:{}", provider_id),
        PaletteMode::Language => "language".to_string(),
        PaletteMode::OutputStyle => "output_style".to_string(),
        PaletteMode::ProviderDelete(provider_id) => format!("provider_delete:{}", provider_id),
    }
}

pub fn render_palette(f: &mut Frame, area: Rect, state: &mut ChatState) {
    if !state.is_palette_open() {
        return;
    }

    // 与 `/` 浮层（`command_suggestions::render_command_hints_overlay`）取同一套
    // 主题色。之前这里写死 Blue/Gray/Yellow/DarkGray，而 `/` 那边走 theme，
    // 于是同一个应用里两套列表长得不一样，换主题时命令浮层会跟着变、面板不会。
    //
    // `current()` 是借用 `state` 的，而本函数后面还要写 `state.selected_palette_index`，
    // 所以颜色在这里逐个拷出来（`Color` 是 Copy），别把借用带过可变访问。
    let theme = state.theme_manager.current();
    let border_color = theme.border;
    let inactive_color = theme.inactive;
    let foreground_color = theme.foreground;
    let subtle_color = theme.subtle;
    let selection_bg = theme.selection_bg;
    // 当前模型的强调色。同样的理由拷出来：`theme` 借用着 `state`，而渲染
    // 循环里还要读 `state.current_model`。
    let success_color = theme.success;

    // 几何只看未过滤的页面，避免每输入一个字就缩放、移动面板。
    // 空查询复用这份条目，实际列表顺序仍统一由 palette_display_items 定义。
    let query = state.palette_filter.trim();
    let page_items = palette_display_items(&state.palette_mode, state, "");
    let area = palette_rect(area, &state.palette_mode, &page_items);
    let display_items = if query.is_empty() {
        page_items
    } else {
        palette_display_items(&state.palette_mode, state, query)
    };
    f.render_widget(Clear, area);

    // **一个边框**。此前外框套着内框（内框是"Search"），两条同色 hairline 相距
    // 一列，看起来像两个控件叠在一起 —— 而实际只有一个输入框。
    // 现在外框同时承担两件事：它的上边框就是搜索行的位置。
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
        .title(palette_title(&state.palette_mode, &state.palette_filter))
        .title_style(Style::default().fg(inactive_color));
    f.render_widget(block, area);

    // 模型页保留一行不可选的刷新状态，加载与结束时列表位置保持不变。
    let is_model_page = matches!(state.palette_mode, PaletteMode::Model);
    let is_subagent_page = matches!(
        state.palette_mode,
        PaletteMode::SubagentModels
            | PaletteMode::SubagentModelPolicy
            | PaletteMode::SubagentModelRole { .. }
    );
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(if is_subagent_page {
                2
            } else {
                u16::from(is_model_page)
            }),
            Constraint::Min(1),
            Constraint::Length(if is_subagent_page { 3 } else { 0 }),
            Constraint::Length(u16::from(is_subagent_page)),
        ])
        .split(area);
    if is_model_page {
        f.render_widget(
            Paragraph::new(model_refresh_status(state)).style(Style::default().fg(inactive_color)),
            chunks[1],
        );
    }
    if is_subagent_page {
        let notice = state
            .subagent_model_notice
            .clone()
            .unwrap_or_else(|| crate::core::i18n::t1("palette.subagent.hint"));
        let provider = state.current_provider_id.as_deref().unwrap_or("—");
        f.render_widget(
            Paragraph::new(format!(
                "{}\n{notice}",
                crate::core::i18n::t1("palette.subagent.provider").replace("{provider}", provider)
            ))
            .style(Style::default().fg(inactive_color))
            .wrap(Wrap { trim: false }),
            chunks[1],
        );
        let detail = display_items
            .get(
                state
                    .selected_palette_index
                    .min(display_items.len().saturating_sub(1)),
            )
            .map(|item| {
                // 普通项只展示解释；长模型 ID 才在详情区完整换行。
                if display_width(&item.label) + INDENT_GROUPED + HIGHLIGHT_SYMBOL_WIDTH
                    > usize::from(chunks[2].width)
                {
                    format!("{}\n{}", item.label, item.description)
                } else {
                    item.description.clone()
                }
            })
            .unwrap_or_default();
        f.render_widget(
            Paragraph::new(detail)
                .style(Style::default().fg(inactive_color))
                .wrap(Wrap { trim: false }),
            chunks[3],
        );
        f.render_widget(
            Paragraph::new(crate::core::i18n::t1("palette.subagent.keys"))
                .style(Style::default().fg(subtle_color)),
            chunks[4],
        );
    }
    let list_area = chunks[2];

    let is_empty = query.is_empty();

    // 搜索行：空输入时显示这一页能搜什么，有输入时显示输入本身。
    // 末尾画一个**真实的光标**（反显块）—— 此前搜索框是一个纯 `Paragraph`，
    // 输完字看不见插入点在哪，得靠数字符猜。
    let input_text = if is_empty {
        palette_placeholder(&state.palette_mode).to_string()
    } else {
        state.palette_filter.clone()
    };
    let input_style = if is_empty {
        Style::default().fg(subtle_color)
    } else {
        Style::default().fg(foreground_color)
    };

    let mut input_spans = vec![Span::styled(input_text, input_style)];
    // 光标画在文字末尾。空输入时光标落在占位符之后（占位符是提示，不是内容，
    // 但光标得有地方待着，否则这一行看起来不像能输入）。
    input_spans.push(Span::styled(
        " ",
        Style::default()
            .fg(foreground_color)
            .add_modifier(Modifier::REVERSED),
    ));
    f.render_widget(Paragraph::new(Line::from(input_spans)), chunks[0]);

    // 当前模型 id 拷出来：`theme` 借用着 `state`，渲染循环里不能再读 state。
    let current_model = state.current_model.clone();

    let mut list_items: Vec<ListItem> = Vec::new();
    // 列表区的可用列数 —— 决定一行里还塞不塞得下描述。
    // 选中标记（`highlight_symbol`）占掉的开头几列也要扣掉。
    let list_width = (list_area.width as usize).saturating_sub(HIGHLIGHT_SYMBOL_WIDTH);
    let show_command_columns =
        matches!(state.palette_mode, PaletteMode::Command | PaletteMode::Help);
    let command_meta = display_items
        .iter()
        .map(|item| {
            show_command_columns.then(|| {
                crate::commands::system::command_display_for_label(&item.label, &item.description)
            })
        })
        .collect::<Vec<_>>();
    let command_name_width = command_meta
        .iter()
        .filter_map(|meta| meta.as_ref())
        .map(|meta| display_width(&meta.name))
        .max()
        .unwrap_or(12)
        .clamp(10, 26)
        .min(list_width.saturating_sub(4).max(1));
    let command_args_width = if show_command_columns && list_width >= 58 {
        command_meta
            .iter()
            .filter_map(|meta| meta.as_ref())
            .map(|meta| display_width(&meta.arguments))
            .max()
            .unwrap_or(0)
            .min(18)
    } else {
        0
    };
    // `display_items[i]` 对应 `list_items` 里的哪一行（标题行不占位）。
    let mut row_of_item: Vec<usize> = Vec::with_capacity(display_items.len());
    // 反向映射：列表第几行对应第几个条目。鼠标点选用 —— 分组标题行不占位，
    // 所以「第 3 行」不等于「第 3 个条目」。
    let mut item_of_row: Vec<usize> = Vec::with_capacity(display_items.len());
    // 已经发过标题的分组名。置顶/置底的散项可能夹在分组之间，所以不能再用
    // "见过散项就再也不画标题"的老逻辑 —— 只按分类是否变化来决定。
    let mut last_header: Option<String> = None;

    if display_items.is_empty() {
        // 空列表只出一条**不可选**的提示。模型面板加载中时说明原因，而不是
        // 摆一条 action=Back 的"加载中"菜单项让人去选。
        let hint = if is_model_page && query.is_empty() {
            crate::core::i18n::t1("palette.models.empty")
        } else {
            "No matches".to_string()
        };
        list_items.push(ListItem::new(Line::from(Span::styled(
            hint,
            Style::default().fg(subtle_color),
        ))));
    } else {
        for (item_index, item) in display_items.iter().enumerate() {
            // 每个分类**各自**判定要不要画标题。整页一个开关是不行的：主题页
            // 的分类叫 "Theme"、页面标题也叫 "Theme"，同一个词画两遍就是噪音；
            // 而模型页的 "Anthropic" 是有信息量的，必须画。
            //
            // 缩进跟着**分类**走，不是跟着"这次是不是首次出现"走。
            //
            // 这两者必须分开：同一个分类里的第二条（比如 "AI" 组下的 Model 和
            // Providers）不会再画一次标题，但**必须**和第一条一样缩进 ——
            // 否则分组里的第一行缩进、后面几行顶格，读起来像是它们不属于
            // 那个组。
            let mut indented = false;
            if let Some(category) = &item.category {
                // 这个分类**要不要**标题，是分类的属性，与"是不是第一条"无关。
                let wants_header =
                    palette_category_has_header(&state.palette_mode, query, category.as_str());
                indented = wants_header;
                if last_header.as_deref() != Some(category.as_str()) {
                    if wants_header {
                        // 分组标题：顶格、灰、不加粗。
                        //
                        // 此前这里用的是主题的 `primary`（青色）——那让面板上出现了
                        // **两种**强调色：青色标题 + 底色高亮。两个都亮 = 都不亮，
                        // 选中行反而被青色标题压过去。
                        //
                        // 现在标题与描述同属一支灰，标题靠**顶格**和条目靠**缩进**
                        // 区分：颜色只标"次要信息"，唯一的强调色留给选中行。
                        list_items.push(ListItem::new(Line::from(Span::styled(
                            category.clone(),
                            Style::default().fg(inactive_color),
                        ))));
                    }
                    last_header = Some(category.clone());
                }
            }
            // 散项（刷新模型列表、Add New Provider、返回）：顶格 —— 它们不属于
            // 任何分组。

            // 标签不加粗：层级靠缩进和颜色，不靠字重。此前每一行都是 BOLD，
            // 12 行全粗等于 12 行都没粗，反而没有重点。
            //
            // 例外是**当前正在用的模型**：它用 success 色标出来，用户一眼
            // 知道在用哪个。焦点行另有底色，两者叠在一起也不会互相吃掉。
            let label_style = if palette_item_is_current_model(item, &current_model) {
                Style::default()
                    .fg(success_color)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(foreground_color)
            };

            let mut spans = Vec::new();
            if indented {
                spans.push(Span::raw(" ".repeat(INDENT_GROUPED)));
            }
            let label = if show_command_columns {
                crate::ui::utils::text::truncate_display(&item.label, command_name_width)
            } else if is_subagent_page {
                subagent_models::fit_label(
                    &item.label,
                    list_width.saturating_sub(INDENT_GROUPED * usize::from(indented)),
                )
            } else {
                item.label.clone()
            };
            let label_width = display_width(&label);
            spans.push(Span::styled(label, label_style));
            if show_command_columns {
                let padding = command_name_width.saturating_sub(label_width);
                if padding > 0 {
                    spans.push(Span::raw(" ".repeat(padding)));
                }
                if command_args_width > 0 {
                    let arguments = command_meta
                        .get(item_index)
                        .and_then(|meta| meta.as_ref())
                        .map(|meta| {
                            crate::ui::utils::text::truncate_display(
                                &meta.arguments,
                                command_args_width,
                            )
                        })
                        .unwrap_or_default();
                    spans.push(Span::raw(" ".repeat(DESCRIPTION_GAP)));
                    spans.push(Span::styled(
                        format!(
                            "{}{}",
                            arguments,
                            " ".repeat(
                                command_args_width.saturating_sub(display_width(&arguments))
                            )
                        ),
                        Style::default().fg(theme.info),
                    ));
                }
            }

            // 描述要么**完整**显示，要么**整条不显示** —— 不能显示一半。
            //
            // 极窄终端或达到面板宽度上限时，描述可能仍然放不下。
            // 不让 ratatui 把描述切成半个词：次要信息在窄屏上让位给标签。
            let used = if show_command_columns {
                INDENT_GROUPED * usize::from(indented)
                    + command_name_width
                    + if command_args_width > 0 {
                        DESCRIPTION_GAP + command_args_width
                    } else {
                        0
                    }
                    + DESCRIPTION_GAP
            } else {
                INDENT_GROUPED * usize::from(indented)
                    + display_width(item.label.as_str())
                    + DESCRIPTION_GAP
            };
            // 子代理设置页的解释统一放在底部，不与模型 ID 抢占同一行。
            let description_fits = !is_subagent_page
                && !item.description.is_empty()
                && (show_command_columns
                    || used + display_width(item.description.as_str()) <= list_width);
            if description_fits {
                spans.push(Span::raw(" ".repeat(DESCRIPTION_GAP)));
                let description = if show_command_columns {
                    crate::ui::utils::text::truncate_display(
                        &item.description,
                        list_width.saturating_sub(used),
                    )
                } else {
                    item.description.clone()
                };
                spans.push(Span::styled(
                    description,
                    Style::default().fg(inactive_color),
                ));
            }
            // 返回项的按键提示：Esc 与选中它完全等价，写出来才"功能性"。
            // 画成一枚 keycap（反显的小块）而不是普通文字 —— 它是键，不是标签。
            if matches!(item.action, PaletteAction::Back) {
                spans.push(Span::raw(" ".repeat(DESCRIPTION_GAP)));
                spans.push(Span::styled(
                    " Esc ",
                    Style::default()
                        .fg(foreground_color)
                        .bg(subtle_color)
                        .add_modifier(Modifier::BOLD),
                ));
            }

            list_items.push(ListItem::new(Line::from(spans)));
            row_of_item.push(list_items.len() - 1);
            item_of_row.push(item_index);
        }
    }

    let mut list_state = ListState::default();
    if !row_of_item.is_empty() {
        // 越界时**就地钳一下**，但不写回状态。
        //
        // 渲染路径只许写两类状态：布局记忆与记忆化。选中下标是**业务状态** ——
        // 它由按键处理维护。渲染时改它，等于让"画什么"反过来决定"现在选中了
        // 什么"：过滤词一变，条目数一少，渲染就把下标改小，用户再按 Enter
        // 触发的是另一个条目。
        //
        // 钳位本身是必要的（否则 `row_of_item[...]` 会 panic），但它只影响这一帧
        // 画哪一个高亮 —— 下一次按键会把状态带回合法范围。
        let selected = state.selected_palette_index.min(row_of_item.len() - 1);
        list_state.select(Some(row_of_item[selected]));
    }

    // 面板里**唯一**有底色的一处：当前选中行。其余全是同一支灰阶。
    let list = List::new(list_items)
        .highlight_style(
            Style::default()
                .bg(selection_bg)
                .add_modifier(Modifier::BOLD),
        )
        // 高亮符号缩进两列，与分组内的条目对齐 —— 缩进是这个面板的层级语言，
        // 选中标记也得说同一种。
        .highlight_symbol("  ");

    f.render_stateful_widget(list, list_area, &mut list_state);

    // 列表可视行数写回状态，供 PageUp/PageDown 按**实际行数**翻页。
    // 此前固定跳 10 行：34 行终端上跳过头，60 行终端上跳不满。
    state.palette_visible_rows = list_area.height as usize;
    // 命中测试用的几何与行号映射。鼠标滚轮与点选靠它们落在面板而不是
    // 穿过去落到聊天区（见 `events::mouse`）。
    state.palette_area = Some(list_area);
    state.palette_row_to_item = item_of_row;
}

/// 刷新状态与字符动画在同一行，不占用可选择的模型条目。
fn model_refresh_status(state: &ChatState) -> String {
    if state.models_loading() {
        format!(
            "{} {}",
            crate::ui::components::common::spinner::get_spinner_frame(state.animation_tick),
            crate::core::i18n::t1("palette.models.refreshing"),
        )
    } else if state.awaiting_models {
        crate::core::i18n::t1("palette.models.refresh_timeout")
    } else if let Some(age) = format_cache_age(state.models_list_age_secs()) {
        crate::core::i18n::t1("palette.models.cached").replace("{age}", &age)
    } else {
        crate::core::i18n::t1("palette.models.auto_refresh")
    }
}

/// 一段文本在终端里占几列。
///
/// 用显示宽度而不是字节数或字符数：中文是双宽字符，按字符数算会以为
/// "终端无法原生选区" 占 8 列，实际占 16 列 —— 判断"放不放得下"就判错了。
fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// 页面内容决定尺寸，终端只提供上限；items 必须是未过滤的显示顺序。
fn palette_rect(terminal: Rect, mode: &PaletteMode, items: &[PaletteItem]) -> Rect {
    // 与渲染器共用标题/缩进规则：标题被抑制的页不能多算行，散项不消费分组。
    let mut rows = items.len().max(1);
    let mut content_width = display_width(palette_placeholder(mode)) + 1; // 搜索光标
    content_width = content_width.max(display_width(&palette_title(mode, "")));
    let mut last_header: Option<&str> = None;
    for item in items {
        let mut indented = false;
        if let Some(category) = item.category.as_deref() {
            indented = palette_category_has_header(mode, "", category);
            if last_header != Some(category) {
                if indented {
                    rows += 1;
                    content_width = content_width.max(display_width(category));
                }
                last_header = Some(category);
            }
        }
        let mut width = INDENT_GROUPED * usize::from(indented) + display_width(&item.label);
        if !item.description.is_empty() {
            width += DESCRIPTION_GAP + display_width(&item.description);
        }
        if matches!(item.action, PaletteAction::Back) {
            width += DESCRIPTION_GAP + display_width(" Esc ");
        }
        content_width = content_width.max(width + HIGHLIGHT_SYMBOL_WIDTH);
    }

    // 正常留出左右各 2 列、上下各 1 行；过小的终端先让出边距。
    let margin_x = 2.min(terminal.width.saturating_sub(4) / 2);
    let margin_y = 1.min(terminal.height.saturating_sub(4) / 2);
    let available_width = terminal.width.saturating_sub(margin_x * 2);
    let available_height = terminal.height.saturating_sub(margin_y * 2);
    let width = (content_width + 2) // 左右边框
        .clamp(PALETTE_MIN_WIDTH, PALETTE_MAX_WIDTH)
        .min(usize::from(available_width)) as u16;
    let status_rows = match mode {
        PaletteMode::Model => 1,
        PaletteMode::SubagentModels
        | PaletteMode::SubagentModelPolicy
        | PaletteMode::SubagentModelRole { .. } => 6,
        _ => 0,
    };
    let height = (rows + 3 + status_rows) // 搜索、状态与边框
        .min(usize::from(available_height)) as u16;

    Rect::new(
        terminal.x + (terminal.width - width) / 2,
        terminal.y + margin_y + (available_height - height) / 3,
        width,
        height,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::providers::get_provider_by_id;

    fn ids(items: &[PaletteItem]) -> Vec<&str> {
        items.iter().map(|i| i.label.as_str()).collect()
    }

    #[test]
    fn subagent_settings_entry_is_available_on_main_agent_and_global_search() {
        let state = ChatState::test_fixture();
        for items in [
            get_items(&PaletteMode::Main, &state),
            get_items(&PaletteMode::Agent, &state),
            get_search_items(&PaletteMode::Main, &state, "subagent"),
        ] {
            assert!(items.iter().any(|item| matches!(
                item.action,
                PaletteAction::Navigate(PaletteMode::SubagentModels)
            )));
        }
    }

    #[test]
    fn subagent_action_and_mode_keys_include_provider_and_role() {
        let role_mode = |provider: &str| PaletteMode::SubagentModelRole {
            provider_id: provider.into(),
            role: "haiku".into(),
        };
        assert_ne!(
            palette_mode_key(&role_mode("alpha")),
            palette_mode_key(&role_mode("beta"))
        );
        let action = |provider: &str| PaletteAction::SetSubagentModelRole {
            provider_id: provider.into(),
            role: "haiku".into(),
            model: Some("shared-model-name".into()),
        };
        assert_ne!(
            palette_action_key(&action("alpha")),
            palette_action_key(&action("beta"))
        );
        assert!(!palette_title(&PaletteMode::SubagentModels, "")
            .trim()
            .is_empty());
        assert!(!palette_title(&role_mode("alpha"), "").trim().is_empty());
    }

    #[test]
    fn subagent_notice_is_visible_without_mutating_model_or_settings() {
        let mut state = ChatState::test_fixture();
        state.current_provider_id = Some("alpha".into());
        state.current_model = "parent-model".into();
        state.subagent_model_settings_provider_id = Some("alpha".into());
        state.subagent_model_notice = Some("Save failed; previous values unchanged".into());
        state.open_palette(PaletteMode::SubagentModels);
        let original = state.subagent_model_settings.clone();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(96, 28)).unwrap();
        terminal
            .draw(|f| render_palette(f, f.area(), &mut state))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text: String = (0..28)
            .flat_map(|y| (0..96).map(move |x| buffer[(x, y)].symbol()))
            .collect();
        assert!(text.contains("Save failed; previous values unchanged"));
        assert_eq!(state.current_model, "parent-model");
        assert_eq!(state.subagent_model_settings, original);
    }

    #[test]
    fn subagent_tiers_and_model_bindings_are_visible_in_the_rendered_menu() {
        let mut state = ChatState::test_fixture();
        state.current_provider_id = Some("alpha".into());
        state.current_model = "parent-model".into();
        state.subagent_model_settings_provider_id = Some("alpha".into());
        state.subagent_model_settings.default_model = "haiku".into();
        state.subagent_model_settings.roles = [
            ("haiku".into(), "mini-model".into()),
            ("balanced".into(), "mid-model".into()),
            ("powerful".into(), "large-model".into()),
        ]
        .into();
        state.open_palette(PaletteMode::SubagentModels);
        let original = state.subagent_model_settings.clone();
        for width in [80, 120] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            terminal
                .draw(|f| render_palette(f, f.area(), &mut state))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let text: String = (0..24)
                .flat_map(|y| (0..width).map(move |x| buffer[(x, y)].symbol()))
                .collect();
            for (role, model) in [
                ("light", "mini-model"),
                ("balanced", "mid-model"),
                ("powerful", "large-model"),
            ] {
                let label = format!(
                    "{}: {model}",
                    crate::ui::services::subagent_models::role_label(role)
                );
                assert!(text.contains(&label), "width={width}: missing {label}");
            }
            assert!(text.contains(&crate::core::i18n::t1("palette.subagent.role_mappings")));
            assert!(text.contains("Provider: alpha"));
            assert!(!text.contains("[#"));
            for model in ["mini-model", "mid-model", "large-model"] {
                assert_eq!(text.matches(model).count(), 1, "模型不应在概要页重复出现");
            }
            for legacy in ["haiku", "sonnet", "opus"] {
                assert!(
                    !text.contains(legacy),
                    "legacy tier leaked into menu: {legacy}"
                );
            }
            assert_eq!(state.current_model, "parent-model");
            assert_eq!(state.subagent_model_settings, original);
        }
    }

    fn subagent_fixture() -> ChatState {
        let mut state = ChatState::test_fixture();
        state.current_provider_id = Some("local".into());
        state.subagent_model_settings_provider_id = Some("local".into());
        state.subagent_model_settings.default_model = "inherit".into();
        state.subagent_model_settings.roles = [
            ("light".into(), "aws-quick/smart".into()),
            ("balanced".into(), "aws-quick/balanced".into()),
            ("powerful".into(), "aws-quick/advanced".into()),
        ]
        .into();
        state.open_palette(PaletteMode::SubagentModels);
        state
    }

    #[test]
    fn subagent_overview_appearance() {
        let mut state = subagent_fixture();
        crate::ui::test_support::assert_render!("subagent_models_overview", 80, 24, |f| {
            render_palette(f, f.area(), &mut state);
        });
    }

    #[test]
    fn subagent_policy_chinese_appearance() {
        let mut state = subagent_fixture();
        let project = tempfile::tempdir().unwrap();
        crate::core::i18n::reload_for_language(crate::core::i18n::UiLanguage::ZhCN, project.path())
            .unwrap();
        state.palette_mode = PaletteMode::SubagentModelPolicy;
        state.selected_palette_index = 1;
        // 先恢复词典再断言，基线首次生成的 panic 不污染后续测试。
        let rendered = crate::ui::test_support::capture(64, 24, |f| {
            render_palette(f, f.area(), &mut state);
        });
        crate::core::i18n::reset_for_tests();
        crate::ui::test_support::assert_render_named("subagent_models_policy_zh", &rendered);
    }

    #[test]
    fn subagent_policy_initial_focus_tracks_current_and_legacy_tiers() {
        let mut state = subagent_fixture();
        for (policy, expected) in [("auto", 0), ("inherit", 1), ("haiku", 2), ("powerful", 4)] {
            state.subagent_model_settings.default_model = policy.into();
            assert_eq!(subagent_policy_selection_index(&state), expected);
        }
    }

    #[test]
    fn subagent_details_and_geometry_remain_visible_when_filtering() {
        let mut state = subagent_fixture();
        for mode in [
            PaletteMode::SubagentModels,
            PaletteMode::SubagentModelPolicy,
        ] {
            state.palette_mode = mode;
            let selected = if matches!(state.palette_mode, PaletteMode::SubagentModelPolicy) {
                subagent_policy_selection_index(&state)
            } else {
                0
            };
            state.palette_filter.clear();
            let settings = state.subagent_model_settings.clone();
            for (width, height) in [(52, 22), (80, 24)] {
                state.selected_palette_index = selected;
                let rendered = crate::ui::test_support::capture(width, height, |f| {
                    render_palette(f, f.area(), &mut state);
                });
                let area = state.palette_area;
                assert!(rendered.contains("Use the parent model"));
                assert!(rendered.contains("Esc Back"));
                state.palette_filter = "no-such-setting".into();
                state.selected_palette_index = 0;
                let empty = crate::ui::test_support::capture(width, height, |f| {
                    render_palette(f, f.area(), &mut state);
                });
                assert!(empty.contains("No matches"));
                assert_eq!(state.palette_area, area);
                assert_eq!(state.selected_palette_index, 0);
                assert_eq!(state.subagent_model_settings, settings);
                state.palette_filter.clear();
            }
        }
    }

    #[test]
    fn subagent_locale_keys_exist_in_both_languages() {
        let english: serde_json::Value =
            serde_json::from_str(include_str!("../../../../i18n/en-US.json")).unwrap();
        let chinese: serde_json::Value =
            serde_json::from_str(include_str!("../../../../i18n/zh-CN.json")).unwrap();
        let keys = [
            "title",
            "description",
            "hint",
            "default_strategy",
            "provider",
            "keys",
            "auto",
            "auto_desc",
            "inherit",
            "inherit_desc",
            "fixed",
            "fixed_desc",
            "not_bound",
            "tier.light",
            "tier.balanced",
            "tier.powerful",
            "tier.light_desc",
            "tier.balanced_desc",
            "tier.powerful_desc",
            "current",
            "role_mappings",
            "unmapped",
            "input",
            "input_desc",
            "input_title",
            "input_prompt",
            "clear",
            "clear_desc",
            "choose_provider",
            "provider_required",
            "retry",
            "load_failed",
            "save_failed",
            "saved",
            "invalid_model",
        ];
        for suffix in keys {
            let key = format!("palette.subagent.{suffix}");
            for locale in [&english, &chinese] {
                assert!(
                    locale[&key].as_str().is_some_and(|text| !text.is_empty()),
                    "{key}"
                );
            }
        }
    }

    #[test]
    fn model_refresh_status_animates_inline_without_changing_model_rows() {
        let mut state = ChatState::test_fixture();
        state.available_models = vec!["example-model".to_string()];
        state.current_model = "example-model".to_string();
        state.open_palette(PaletteMode::Model);
        state.awaiting_models = true;
        state.awaiting_models_since = Some(std::time::Instant::now());
        state.animation_tick = 0;
        let first = model_refresh_status(&state);
        state.animation_tick = 3;
        let next = model_refresh_status(&state);
        assert_ne!(first, next);
        assert!(first.ends_with(&crate::core::i18n::t1("palette.models.refreshing")));
        assert_eq!(first.lines().count(), 1);

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 24)).unwrap();
        terminal
            .draw(|f| render_palette(f, f.area(), &mut state))
            .unwrap();
        let loading_area = state.palette_area.unwrap();
        let row_text = |y: u16, buffer: &ratatui::buffer::Buffer| -> String {
            (0..90).map(|x| buffer[(x, y)].symbol()).collect()
        };
        let status = row_text(loading_area.y - 1, terminal.backend().buffer());
        assert!(
            status.contains(&next),
            "动画和状态文字必须在同一行：{status}"
        );
        assert!(!status.contains("Fetch model list from API"));
        assert_eq!(
            palette_display_items(&PaletteMode::Model, &state, "").len(),
            1
        );

        state.awaiting_models = false;
        state.awaiting_models_since = None;
        state.set_models_list_age(Some(0));
        terminal
            .draw(|f| render_palette(f, f.area(), &mut state))
            .unwrap();
        assert_eq!(
            state.palette_area,
            Some(loading_area),
            "刷新结束不能让列表跳动"
        );
        assert!(!model_refresh_status(&state).contains("⠙"));
        assert!(model_refresh_status(&state).contains("just now"));

        state.awaiting_models = true;
        state.awaiting_models_since =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(60));
        assert_eq!(
            model_refresh_status(&state),
            crate::core::i18n::t1("palette.models.refresh_timeout")
        );
    }

    /// 回归：高亮画在第几行，Enter 必须触发**同一个**条目。
    ///
    /// 真实事故：用户在模型面板把高亮移到 `opencode-zen/space-bunny-free` 上按
    /// Enter，模型没换 —— 反而把模型列表重新拉了一遍。原因是同一个
    /// `selected_palette_index` 被两边按**不同顺序**解释：
    ///
    /// - `render_palette` 先画带 `category` 的、再画 `category: None` 的散项，
    ///   所以高亮下标是**渲染序**；
    /// - `handle_palette` 的 Enter 直接 `filtered[index]`，是**过滤序**。
    ///
    /// 刷新入口是 `category: None` 的散项，分组逻辑会把它甩到最后。用户要求它
    /// **显示在第一项**，所以 `palette_display_items` 现在显式把它置顶 ——
    /// 不再是"原始 vec 里第一、屏幕上最后"。
    #[test]
    fn the_model_panels_highlight_order_is_the_order_enter_uses() {
        let mut state = ChatState::test_fixture();
        state.palette_mode = PaletteMode::Model;
        state.available_models = [
            "alpha-first",
            "beta-first",
            "alpha-second",
            "beta-current",
            "beta-last",
        ]
        .map(str::to_string)
        .to_vec();
        state.model_provider_map = state
            .available_models
            .iter()
            .map(|model| (model.clone(), model.split('-').next().unwrap().to_string()))
            .collect();
        state.current_model = "beta-current".to_string();

        let display = palette_display_items(&PaletteMode::Model, &state, "");
        assert_eq!(
            ids(&display),
            [
                "alpha-first",
                "alpha-second",
                "beta-current",
                "beta-first",
                "beta-last"
            ],
            "当前模型只在 beta 组内置顶，不移动分组或打乱其它模型"
        );
        assert_eq!(display[2].category.as_deref(), Some("beta"));
        assert!(matches!(
            &display[2].action,
            PaletteAction::SetModel { model, provider_id }
                if model == "beta-current" && provider_id.as_deref() == Some("beta")
        ));
        assert_eq!(model_selection_index(&state), 2);
        assert!(display
            .iter()
            .all(|item| matches!(item.action, PaletteAction::SetModel { .. })));

        let filtered = palette_display_items(&PaletteMode::Model, &state, "beta");
        assert_eq!(ids(&filtered), ["beta-current", "beta-first", "beta-last"]);
        assert!(filtered
            .iter()
            .all(|item| item.category.as_deref() == Some("beta")));
    }

    /// 模型面板没开筛选时，`palette_display_items` 的顺序就是屏幕上的顺序：
    /// 刷新置顶，随后是带 provider 标题的模型。
    #[test]
    fn display_items_are_grouped_then_loose_in_every_palette() {
        let models = vec!["m-a".to_string(), "m-b".to_string()];
        let mut map = std::collections::HashMap::new();
        map.insert("m-a".to_string(), "alpha".to_string());
        map.insert("m-b".to_string(), "beta".to_string());

        let mut state = crate::ui::state::ChatState::test_fixture();
        state.palette_mode = crate::ui::state::PaletteMode::Model;
        state.available_models = models;
        state.model_provider_map = map;

        let display = palette_display_items(&state.palette_mode, &state, "");
        assert!(palette_is_grouped(&state.palette_mode, ""));

        assert_eq!(ids(&display), ["m-a", "m-b"]);
        assert!(display.iter().all(|item| item.category.is_some()));
    }

    /// Main 页的分类标题不得在同一屏里出现两次。
    ///
    /// 回归点：Main 页的条目是**按声明顺序**排的，不是按分类聚拢的 ——
    /// `output_style`（Settings）排在列表末尾，`log_selector`（Workspace）也
    /// 排在后面。于是渲染器若"分类变了就画一次标题"，同屏就会出现第二个
    /// "Settings" 和第二个 "Workspace"。用户会以为面板里有两组同名设置。
    ///
    /// 现在 Main 页的条目先按分类聚拢（`palette_display_items` 重排），每个
    /// 分类只画一次标题。
    #[test]
    fn main_page_never_repeats_a_category_header() {
        let state = crate::ui::state::ChatState::test_fixture();
        let display = palette_display_items(&PaletteMode::Main, &state, "");

        // 每个分类的条目在列表里必须是**连续**的一段 —— 不连续就意味着渲染时
        // 会出现第二个同名标题。
        let mut seen: Vec<&str> = Vec::new();
        for item in &display {
            let Some(category) = item.category.as_deref() else {
                continue;
            };
            if seen.last() != Some(&category) {
                assert!(
                    !seen.contains(&category),
                    "分类 {:?} 在列表里断成了两段 —— 渲染时会出现两个同名标题",
                    category
                );
                seen.push(category);
            }
        }
    }

    /// 分类名与页面标题相同时，那个标题不画。
    ///
    /// 主题页的分类叫 "Theme"、页面标题也叫 "Theme"。同一个词在一屏里出现
    /// 两次，用户得读两遍才知道它不是两件事。
    #[test]
    fn a_category_that_repeats_the_page_title_gets_no_header() {
        assert!(
            !palette_category_has_header(&PaletteMode::Theme, "", "Theme"),
            "主题页不该再画一个 Theme 标题"
        );
        assert!(
            palette_category_has_header(&PaletteMode::Theme, "", "Dark"),
            "别的分类照常画标题"
        );
        assert!(
            palette_category_has_header(&PaletteMode::Model, "", "Anthropic"),
            "模型页的 Anthropic 是有信息量的，必须画"
        );
    }

    /// 搜索时一律平铺：不分组、不缩进。
    ///
    /// 全局搜索的结果来自十几个来源，按来源分组会把一份排名列表切成碎片 ——
    /// 搜索要的是排序，不是归类。
    #[test]
    fn a_filtered_palette_is_flat() {
        assert!(!palette_is_grouped(&PaletteMode::Main, "claude"));
        assert!(palette_is_grouped(&PaletteMode::Main, ""));
    }

    /// Providers 页的顺序：刷新第一、Add New Provider 第二、返回压底。
    #[test]
    fn provider_panel_puts_refresh_and_add_provider_first_and_back_last() {
        let state = crate::ui::state::ChatState::test_fixture();
        let display = palette_display_items(&PaletteMode::Provider, &state, "");

        assert_eq!(
            display.first().map(|i| i.id.as_str()),
            Some("refresh_models"),
            "刷新模型列表必须是 Providers 页的第一项"
        );
        assert_eq!(
            display.get(1).map(|i| i.id.as_str()),
            Some("add_provider"),
            "Add New Provider 必须紧跟在刷新之后"
        );
        assert_eq!(
            display.last().map(|i| i.id.as_str()),
            Some("back"),
            "返回项应当固定压到最后"
        );
        assert!(matches!(
            display.last().map(|i| i.action.clone()),
            Some(PaletteAction::Back)
        ));
        assert!(
            !display.last().unwrap().label.contains(".."),
            "返回项不再带 `..`：{}",
            display.last().unwrap().label
        );
    }

    /// 兼容层是合成实现细节，Providers 页只留 Anthropic。
    #[test]
    fn providers_panel_does_not_list_a_separate_claude_code_row() {
        let items = get_provider_palette_items(&[], &[]);
        assert!(
            items.iter().any(|i| i.id == "provider_anthropic"),
            "Anthropic 必须保留"
        );
        assert!(
            !items.iter().any(|i| i.id == "provider_claude-code"),
            "Claude Code 不该再单独占一行：{:?}",
            ids(&items)
        );
    }

    #[test]
    fn empty_model_list_keeps_current_model_with_its_provider_group() {
        let mut map = std::collections::HashMap::new();
        map.insert("claude-opus-5".to_string(), "claude-code".to_string());

        let items = get_model_palette_items(&[], "claude-opus-5", false, &map, Some(60));

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "claude-opus-5");
        assert_eq!(items[0].category.as_deref(), Some("Anthropic"));
        match &items[0].action {
            PaletteAction::SetModel { model, provider_id } => {
                assert_eq!(model, "claude-opus-5");
                assert_eq!(provider_id.as_deref(), Some("claude-code"));
            }
            other => panic!("预期 SetModel，实际 {:?}", other),
        }
    }

    #[test]
    fn provider_inference_uses_the_shared_prefix_table() {
        for (model, expected) in [
            ("GPT-5", "openai"),
            ("o3-mini", "openai"),
            ("claude-opus-5", "anthropic"),
            ("grok-4", "xai"),
            ("mystery-model", "other"),
        ] {
            assert_eq!(infer_provider_from_model(model), expected, "{model}");
        }
    }

    /// 外部工具加载到的模型在模型面板里归到 Anthropic 分组，但归属不变 ——
    /// 选中时仍然带着兼容层归属，端点与凭证不会被换掉。
    #[test]
    fn claude_code_models_are_grouped_under_anthropic() {
        let models = vec!["claude-opus-5".to_string(), "claude-sonnet-5".to_string()];
        let mut map = std::collections::HashMap::new();
        map.insert("claude-opus-5".to_string(), "claude-code".to_string());
        map.insert("claude-sonnet-5".to_string(), "claude-code".to_string());

        let items = get_model_palette_items(&models, "", false, &map, Some(60));
        let grouped: Vec<&PaletteItem> = items
            .iter()
            .filter(|i| i.id.starts_with("model_"))
            .collect();
        assert_eq!(grouped.len(), 2);
        for item in &grouped {
            assert_eq!(
                item.category.as_deref(),
                Some("Anthropic"),
                "Claude Code 的模型必须并到 Anthropic 分组：{}",
                item.label
            );
        }

        match &grouped[0].action {
            PaletteAction::SetModel { provider_id, .. } => assert_eq!(
                provider_id.as_deref(),
                Some("claude-code"),
                "分组标题变了，真实归属不能跟着变"
            ),
            other => panic!("预期 SetModel，实际 {:?}", other),
        }
    }

    /// 模型面板不该凭空造出 "Other" / "Manual" 之类的分组层级。
    ///
    /// 回归点：`Back`、`Enter model name...`、`Fetch model list from API`
    /// 三项原本要么被兜底进 "Other" 组、要么被塞进 "Manual" 组，于是用户找一个
    /// 模型时得先穿过两个与模型无关的分组标题。现在只剩刷新入口且它 `category: None`，
    /// 渲染时平铺、不带标题，模型分组直接顶上来。
    #[test]
    fn model_panel_keeps_navigation_and_actions_out_of_any_group() {
        let models = vec!["claude-opus-5".to_string(), "deepseek-v4-pro".to_string()];
        let mut map = std::collections::HashMap::new();
        map.insert("claude-opus-5".to_string(), "opencode".to_string());
        map.insert("deepseek-v4-pro".to_string(), "opencode".to_string());

        let items = get_model_palette_items(&models, "claude-opus-5", false, &map, Some(3600));

        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();

        assert!(
            !labels.iter().any(|l| l.contains("Back")),
            "Back 与 Esc 等价，不该占一行：{labels:?}"
        );

        // 关键：不能再出现任何 "Other" / "Manual" 分组。
        for item in &items {
            let cat = item.category.clone().unwrap_or_default();
            assert!(
                cat != "Other" && cat != "Manual",
                "unexpected group {:?} on item {:?}",
                cat,
                item.label
            );
        }

        // 模型仍然带 provider 分组（这是真正有用的标题）。
        assert!(
            items
                .iter()
                .any(|i| i.category.as_deref() == Some("opencode")),
            "models must stay grouped by provider"
        );
    }

    /// 回归：模型选项必须**自带**它的 provider。
    ///
    /// 真实事故：面板里明明显示着 "Provider: yunjunet"，按下 Enter 却切不动 ——
    /// 因为 action 里只带了模型名，provider 得靠事后重新推导，而那条推导会去翻
    /// 磁盘缓存里的残留桶，推到一个已删除的 provider 身上，于是 worker 静默拒绝。
    ///
    /// 选项自带归属之后，这条推导路径对面板选中项**根本不会被调用**。
    #[test]
    fn model_palette_items_carry_their_own_provider() {
        let models = vec!["deepseek-v4.1-flash".to_string()];
        let mut map = std::collections::HashMap::new();
        map.insert("deepseek-v4.1-flash".to_string(), "yunjunet".to_string());

        let items = get_model_palette_items(&models, "", false, &map, Some(60));
        let model_item = items
            .iter()
            .find(|i| i.label == "deepseek-v4.1-flash")
            .expect("应当有这个模型项");

        match &model_item.action {
            PaletteAction::SetModel { model, provider_id } => {
                assert_eq!(model, "deepseek-v4.1-flash");
                assert_eq!(
                    provider_id.as_deref(),
                    Some("yunjunet"),
                    "选项必须带着列表给出的归属，而不是让下游去猜"
                );
            }
            other => panic!("预期 SetModel，实际 {:?}", other),
        }
    }

    /// 分组用的名字猜测（`infer_provider_from_model`，认不出来一律返回
    /// "other"）**绝不能**当成 provider_id 传下去 —— 那会让 worker 以
    /// `Provider 'other' is not configured.` 拒掉一次本来能用的切换。
    #[test]
    fn an_inferred_group_is_never_sent_as_a_provider_id() {
        // 故意不给 map：面板只能靠名字前缀猜分组。
        let models = vec!["deepseek-v4.1-flash".to_string()];
        let items = get_model_palette_items(&models, "", false, &Default::default(), Some(60));

        let model_item = items
            .iter()
            .find(|i| i.label == "deepseek-v4.1-flash")
            .expect("应当有这个模型项");
        match &model_item.action {
            PaletteAction::SetModel { provider_id, .. } => assert_eq!(
                provider_id, &None,
                "按名字猜出来的分组只是标题，不能当成归属发出去"
            ),
            other => panic!("预期 SetModel，实际 {:?}", other),
        }
        // 但分组标题仍然要显示出来（按名字猜的 DeepSeek 组）。
        assert_eq!(model_item.category.as_deref(), Some("DeepSeek"));
    }

    /// 回归：去重键必须是 (provider, model) 这一对。
    ///
    /// 两个 provider 可以合法地提供同名模型（同一个模型名挂在不同 base_url 下，
    /// 为此需要把 profileId 编进选项 value）。只用模型名做键，两条
    /// 会被去重成一个，另一个永远选不到 —— 于是"我明明看到它却选不上"。
    /// 回归：没填密钥的 provider 必须**留在列表里并被标出来**，不能消失。
    ///
    /// 隐藏它，用户明明配了 Base URL 却在面板上凭空少一个分组，只会以为自己没配好。
    /// 而模型列表扇出那边已经跳过它了，这枚标记就是它在界面上唯一的持续可见线索。
    #[test]
    fn a_keyless_provider_is_listed_and_flagged_rather_than_hidden() {
        let configured = vec!["has-key".to_string(), "no-key".to_string()];
        let keyless = vec!["no-key".to_string()];

        let items = get_provider_palette_items(&configured, &keyless);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();

        assert!(
            labels.iter().any(|l| l.starts_with("no-key")),
            "没密钥的 provider 必须仍然出现在列表里：{labels:?}"
        );
        let flagged = items
            .iter()
            .find(|i| i.label.starts_with("no-key"))
            .expect("no-key 应在列表中");
        // 标记写在**描述**里，不在 label 里：label 是名字，混进状态符号
        // （`` / ``）之后就没法直接拿它去 grep 配置了。
        assert!(
            flagged.description.contains("no API key"),
            "必须被标出缺密钥：{}",
            flagged.description
        );
        assert!(
            flagged.description.contains("requests will fail"),
            "说明行要说清后果：{}",
            flagged.description
        );
        assert!(
            !flagged.label.contains("no API key"),
            "label 只放名字，不放状态：{}",
            flagged.label
        );

        let ok = items
            .iter()
            .find(|i| i.label.starts_with("has-key"))
            .expect("has-key 应在列表中");
        assert!(
            !ok.description.contains("no API key"),
            "有密钥的 provider 不该被误标：{}",
            ok.description
        );
    }

    /// 空密钥列表（还没从 worker 收到凭证状态）不能把所有人都标成缺密钥。
    #[test]
    fn an_unknown_credential_state_flags_nobody() {
        let configured = vec!["a".to_string(), "b".to_string()];
        let items = get_provider_palette_items(&configured, &[]);
        assert!(
            items.iter().all(|i| !i.description.contains("no API key")),
            "凭证状态未知时不能瞎标"
        );
    }

    /// 回归：内置 provider 必须有"清空 key"的入口。
    ///
    /// 它没有 Delete（"删掉整项配置"对内置没有意义，它的配置只是 key 和 URL），
    /// 而编辑表单里留空 = "保持原 key"（密钥不预填、不上屏）。所以在这个组合下
    /// **没有任何输入能清掉 key** —— 配错了、过期了、想切回环境变量，都只能去手改
    /// `user-settings.json`。
    #[test]
    fn a_builtin_provider_still_offers_clearing_its_key() {
        let builtin = "openai";
        assert!(
            get_provider_by_id(builtin).is_some(),
            "测试前提：{builtin} 必须是内建 provider"
        );
        // 内建 provider 一般不在 configured 列表里；给一个 configured 的场景，
        // 断言"有 Delete 却没有 Clear"这种不对称已经消失。
        let configured = vec![builtin.to_string()];
        let items = get_provider_options_items(builtin, &configured);
        let has_clear = items
            .iter()
            .any(|i| matches!(i.action, PaletteAction::ClearProviderKey(ref id) if id == builtin));
        assert!(
            has_clear,
            "内建 provider 必须能清空已保存的 key：{:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
    }

    /// 没配置过的 provider 不必给这一项（没什么可清）。
    #[test]
    fn clearing_the_key_is_offered_only_when_the_provider_is_configured() {
        let items = get_provider_options_items("some-unconfigured-gateway", &[]);
        assert!(
            !items
                .iter()
                .any(|i| matches!(i.action, PaletteAction::ClearProviderKey(_))),
            "未配置的 provider 不该显示清空 key"
        );
    }

    /// 自定义 provider 同样要有（它虽然能整体删掉，但"只想换 key"不必删）。
    #[test]
    fn a_custom_configured_provider_also_offers_clearing_its_key() {
        let id = "my-gateway";
        let items = get_provider_options_items(id, &[id.to_string()]);
        assert!(items
            .iter()
            .any(|i| matches!(i.action, PaletteAction::ClearProviderKey(ref x) if x == id)));
    }

    /// 清空 key 不能和"删除 provider"撞成同一个去重键。
    #[test]
    fn clearing_and_deleting_are_distinct_actions() {
        let id = "my-gateway";
        assert_ne!(
            palette_action_key(&PaletteAction::ClearProviderKey(id.to_string())),
            palette_action_key(&PaletteAction::DeleteProvider(id.to_string())),
        );
    }

    #[test]
    fn same_model_name_under_two_providers_gets_distinct_action_keys() {
        let a = PaletteAction::SetModel {
            model: "shared-model".to_string(),
            provider_id: Some("magpie".to_string()),
        };
        let b = PaletteAction::SetModel {
            model: "shared-model".to_string(),
            provider_id: Some("yunjunet".to_string()),
        };
        assert_ne!(
            palette_action_key(&a),
            palette_action_key(&b),
            "同名模型在不同 provider 下必须是两个可区分的选项"
        );
    }

    /// 名字判定为“仅开/关”的模型也必须展示与精细档位模型完全一致的
    /// Off/Low/Medium/High 刻度：UI 不区分厂家差异（请求层负责映射），
    /// 更不能混入独立的 “On” 项打乱档位顺序。
    #[test]
    fn binary_thinking_models_use_the_same_uniform_scale() {
        let binary =
            get_thinking_effort_palette_items(&crate::types::ThinkingEffort::Off, "deepseek-r1");
        let granular =
            get_thinking_effort_palette_items(&crate::types::ThinkingEffort::Off, "claude-opus-5");

        let binary_labels: Vec<String> = binary
            .iter()
            .filter(|i| i.id.starts_with("thinking_"))
            .map(|i| i.label.clone())
            .collect();
        let granular_labels: Vec<String> = granular
            .iter()
            .filter(|i| i.id.starts_with("thinking_"))
            .map(|i| i.label.clone())
            .collect();

        // 两个能力等级的面板完全一致
        assert_eq!(binary_labels, granular_labels);
        // 刻度固定为 Off → Auto → Low → Medium → High → Xhigh → Max，没有 “On”。
        // label 是「符号 + 档位名」；"当前"不在 label 里（写进描述）。
        assert_eq!(
            binary_labels,
            vec![
                "◌ Off",
                "◎ Auto",
                "○ Low",
                "◐ Medium",
                "● High",
                "◆ Xhigh",
                "◇ Max"
            ]
        );
    }

    /// 不支持思考的模型保持提示项，不展示档位。
    #[test]
    fn non_thinking_models_keep_the_unavailable_hint() {
        let items =
            get_thinking_effort_palette_items(&crate::types::ThinkingEffort::Off, "gpt-4o-mini");
        let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
        assert!(ids.contains(&"thinking_unavailable"), "{ids:?}");
        assert!(!ids.contains(&"thinking_high"), "{ids:?}");
    }

    /// 模型面板只有模型，刷新状态不是可选项。
    ///
    /// 回归点：这里曾平铺着 `← Back`、`⌨ Enter model name...` 以及两条加载态
    /// 伪装的菜单项。`← Back` 与 Esc 的实现完全相同（都走
    /// `palette_history.pop()`，空了才关面板），其余三条与"选一个模型"无关 ——
    /// 其中两条状态项甚至能被选中，回车却只是后退。
    #[test]
    fn model_panel_lists_models_and_nothing_else() {
        let models = vec!["claude-opus-5".to_string(), "deepseek-v4-pro".to_string()];
        let mut map = std::collections::HashMap::new();
        map.insert("claude-opus-5".to_string(), "opencode".to_string());
        map.insert("deepseek-v4-pro".to_string(), "opencode".to_string());

        let items = get_model_palette_items(&models, "claude-opus-5", false, &map, Some(3600));
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();

        assert!(
            !labels.iter().any(|l| l.contains("Back")),
            "Back 与 Esc 等价，不该占一行：{labels:?}"
        );
        assert!(
            !labels.iter().any(|l| l.contains("Enter model name")),
            "手动输入模型名入口已移除：{labels:?}"
        );
        assert!(
            labels
                .iter()
                .all(|l| !l.contains("Loading") && !l.contains("Fetching")),
            "加载状态不该是可选条目：{labels:?}"
        );

        assert_eq!(items.len(), models.len());
        assert!(items
            .iter()
            .all(|item| matches!(item.action, PaletteAction::SetModel { .. })));
        assert!(items.iter().all(|item| item.category.is_some()));

        // 模型仍带 provider 分组（这是真正有用的标题）
        assert!(
            items
                .iter()
                .any(|i| i.category.as_deref() == Some("opencode")),
            "models must stay grouped by provider"
        );
    }

    /// 首次刷新期间仍可看到当前模型，状态行不是菜单项。
    #[test]
    fn loading_keeps_the_current_model_without_a_refresh_action() {
        let items = get_model_palette_items(
            &[],
            "claude-opus-5",
            true,
            &std::collections::HashMap::new(),
            None,
        );
        assert_eq!(ids(&items), ["claude-opus-5"]);
        assert_eq!(items[0].category.as_deref(), Some("Anthropic"));
        assert!(matches!(items[0].action, PaletteAction::SetModel { .. }));
        assert!(get_model_palette_items(&[], "", true, &Default::default(), None).is_empty());
    }

    /// API 返回空列表时仍保留当前模型。
    #[test]
    fn an_empty_list_still_offers_a_way_forward() {
        let items = get_model_palette_items(
            &[],
            "claude-opus-5",
            false,
            &std::collections::HashMap::new(),
            None,
        );

        let labels = ids(&items);
        assert_eq!(labels, ["claude-opus-5"]);
        // 当前模型即使不在列表里也要能选回来
        assert!(
            labels.iter().any(|l| l.starts_with("claude-opus-5")),
            "{labels:?}"
        );
    }

    /// 刷新只更新独立状态行，不改变可选模型的行数与顺序。
    #[test]
    fn loading_keeps_model_rows_stable() {
        let idle = get_model_palette_items(
            &["a".to_string()],
            "a",
            false,
            &std::collections::HashMap::new(),
            None,
        );
        let loading = get_model_palette_items(
            &["a".to_string()],
            "a",
            true,
            &std::collections::HashMap::new(),
            None,
        );
        assert_eq!(
            idle.len(),
            loading.len(),
            "加载前后行数必须一致，否则列表跳动：{:?} vs {:?}",
            ids(&idle),
            ids(&loading)
        );
        assert_eq!(ids(&idle), ids(&loading));
        assert!(loading
            .iter()
            .all(|item| matches!(item.action, PaletteAction::SetModel { .. })));
    }

    #[test]
    fn cache_age_shows_up_in_the_refresh_status() {
        let mut state = ChatState::test_fixture();
        state.set_models_list_age(Some(7_200));
        assert!(model_refresh_status(&state).contains("2h ago"));
    }

    #[test]
    fn cache_age_is_written_in_the_biggest_fitting_unit() {
        assert_eq!(format_cache_age(None), None);
        assert_eq!(format_cache_age(Some(0)).unwrap(), "just now");
        assert_eq!(format_cache_age(Some(59)).unwrap(), "just now");
        assert_eq!(format_cache_age(Some(60)).unwrap(), "1m ago");
        assert_eq!(format_cache_age(Some(3_599)).unwrap(), "59m ago");
        assert_eq!(format_cache_age(Some(3_600)).unwrap(), "1h ago");
        assert_eq!(format_cache_age(Some(86_400)).unwrap(), "1d ago");
    }

    /// 主面板搜索列表里模型面板的条目 key 不能撞（撞了会被去重掉一个）。
    #[test]
    fn model_entries_have_distinct_dedup_keys() {
        let items = get_model_palette_items(
            &["a".to_string()],
            "a",
            false,
            &std::collections::HashMap::new(),
            None,
        );
        let mut seen = HashSet::new();
        let mut merged = Vec::new();
        push_unique_actionable_items(&mut merged, &mut seen, items);

        assert!(merged.iter().all(|i| i.id != "refresh_models"));
        assert_eq!(ids(&merged), ["a"]);
        assert_eq!(
            seen.len(),
            merged.len(),
            "去重后条目数应当不变：{:?}",
            merged.iter().map(|i| &i.id).collect::<Vec<_>>()
        );
    }

    /// provider 选项页的"改"只有 Edit Provider 一个入口（旧的 Set API Key +
    /// Set Base URL 两个串行弹窗已下线），删入口只给自定义 provider。
    #[test]
    fn provider_options_page_has_one_edit_entry() {
        // 已配置的内置 provider：直接使用模型，只保留 Edit Provider。
        let items = get_provider_options_items("openai", &["openai".to_string()]);
        assert!(!items.iter().any(
            |i| i.id == "use_provider" || matches!(i.action, PaletteAction::SelectProvider(_))
        ));
        assert_eq!(
            items
                .iter()
                .filter(|i| matches!(i.action, PaletteAction::EditProvider(_)))
                .count(),
            1
        );
        // 内置 provider 不能删
        assert!(!items.iter().any(|i| i.id == "remove_provider"));
    }

    /// 没配置过的 provider：主行就是 Configure This Provider（开表单），
    /// 不再重复列一个作用相同的 Edit Provider 行。
    #[test]
    fn unconfigured_provider_does_not_duplicate_the_edit_entry() {
        let items = get_provider_options_items("openai", &[]);
        assert_eq!(
            items
                .iter()
                .filter(|i| matches!(i.action, PaletteAction::EditProvider(_)))
                .count(),
            1,
            "只有主行开表单，不该列两行同一个动作"
        );
        assert!(items.iter().any(|i| i.id == "configure_provider"));
        assert!(!items.iter().any(|i| i.id == "edit_provider"));
    }

    /// 列表里没配置的 provider 直接开表单，不再走只收 API Key 的旧弹窗。
    #[test]
    fn unconfigured_list_item_opens_the_form() {
        let item = build_provider_item_flat(
            get_provider_by_id("openai").expect("openai 是内置 provider"),
            &[],
        );
        assert!(matches!(item.action, PaletteAction::EditProvider(_)));
    }

    fn layout_item(label: &str, category: Option<&str>) -> PaletteItem {
        PaletteItem {
            id: label.to_string(),
            label: label.to_string(),
            description: String::new(),
            category: category.map(str::to_string),
            action: PaletteAction::ShowStatus,
        }
    }

    #[test]
    fn palette_layout_fits_content_and_caps_width() {
        let items = vec![layout_item("Short action", None)];
        let terminal = Rect::new(10, 5, 200, 60);
        let compact = palette_rect(terminal, &PaletteMode::Main, &items);
        assert_eq!(compact.width, PALETTE_MIN_WIDTH as u16);
        assert_eq!(compact.height, 4);
        assert_eq!(compact.x - terminal.x, (terminal.width - compact.width) / 2);
        assert!(compact.y - terminal.y < (terminal.height - compact.height) / 2);

        let long_items = vec![layout_item(&"model-".repeat(100), None)];
        let wide = palette_rect(terminal, &PaletteMode::Model, &long_items);
        assert_eq!(wide.width, PALETTE_MAX_WIDTH as u16);
        assert_eq!(wide.height, 5); // 搜索、刷新状态、模型与上下边框
    }

    #[test]
    fn palette_layout_counts_only_visible_group_headers() {
        let items = vec![
            layout_item("one", Some("Settings")),
            layout_item("two", Some("Settings")),
            layout_item("three", Some("Other")),
            layout_item("loose", None),
        ];
        let terminal = Rect::new(0, 0, 120, 40);
        // Main 显示两个分组标题；System 的页面标题已是 Settings，只显示 Other。
        assert_eq!(palette_rect(terminal, &PaletteMode::Main, &items).height, 9);
        assert_eq!(
            palette_rect(terminal, &PaletteMode::System, &items).height,
            8
        );
        assert_eq!(palette_rect(terminal, &PaletteMode::Main, &[]).height, 4);
    }

    #[test]
    fn palette_layout_measures_unicode_columns_and_descriptions() {
        let terminal = Rect::new(0, 0, 200, 60);
        let mut item = layout_item(&"模".repeat(32), None);
        assert_eq!(
            palette_rect(terminal, &PaletteMode::Model, &[item.clone()]).width,
            68
        );
        item.description = "description".to_string();
        assert_eq!(
            palette_rect(terminal, &PaletteMode::Model, &[item]).width,
            81
        );
    }

    #[test]
    fn palette_layout_stays_inside_small_and_offset_terminals() {
        let items = vec![layout_item("a long action", Some("Group")); 100];
        for width in [0, 1, 2, 4, 6, 20, 80, 120, 200] {
            for height in [0, 1, 2, 4, 6, 24, 40, 60] {
                let terminal = Rect::new(7, 9, width, height);
                let popup = palette_rect(terminal, &PaletteMode::Main, &items);
                assert!(popup.x >= terminal.x && popup.y >= terminal.y);
                assert!(popup.right() <= terminal.right());
                assert!(popup.bottom() <= terminal.bottom());
                if width >= 8 && height >= 6 {
                    assert!(popup.x >= terminal.x + 2);
                    assert!(popup.right() <= terminal.right() - 2);
                    assert!(popup.y > terminal.y);
                    assert!(popup.bottom() < terminal.bottom());
                }
            }
        }
    }

    #[test]
    fn palette_render_keeps_geometry_stable_while_filtering() {
        let mut state = ChatState::test_fixture();
        state.modal_stack.push(crate::ui::state::Modal::Palette);
        for (width, height) in [(80, 24), (120, 40), (200, 60)] {
            state.palette_filter.clear();
            crate::ui::test_support::capture(width, height, |f| {
                render_palette(f, f.area(), &mut state);
            });
            let initial_area = state.palette_area;
            let initial_rows = state.palette_visible_rows;
            assert!(initial_rows > 0);
            assert!(initial_area.unwrap().width <= PALETTE_MAX_WIDTH as u16 - 2);

            for query in ["model", "no-such-action-987654321"] {
                state.palette_filter = query.to_string();
                let rendered = crate::ui::test_support::capture(width, height, |f| {
                    render_palette(f, f.area(), &mut state);
                });
                assert_eq!(state.palette_area, initial_area);
                assert_eq!(state.palette_visible_rows, initial_rows);
                if query.starts_with("no-such") {
                    assert!(rendered.contains("No matches"));
                    assert!(state.palette_row_to_item.is_empty());
                }
            }
        }
    }

    #[test]
    fn palette_short_page_shrinks_and_long_page_scrolls_to_selection() {
        let mut state = ChatState::test_fixture();
        state.modal_stack.push(crate::ui::state::Modal::Palette);
        state.palette_mode = PaletteMode::Language;
        let page_items = palette_display_items(&state.palette_mode, &state, "");
        let expected = palette_rect(Rect::new(0, 0, 120, 40), &state.palette_mode, &page_items);
        crate::ui::test_support::capture(120, 40, |f| {
            render_palette(f, f.area(), &mut state);
        });
        assert!(expected.height < 20);
        assert_eq!(state.palette_visible_rows, usize::from(expected.height - 3));

        state.palette_mode = PaletteMode::Model;
        state.available_models = (0..100).map(|i| format!("test-model-{i:03}")).collect();
        let page_items = palette_display_items(&state.palette_mode, &state, "");
        state.selected_palette_index = page_items.len() - 1;
        let last_label = page_items.last().unwrap().label.clone();
        let rendered = crate::ui::test_support::capture(80, 24, |f| {
            render_palette(f, f.area(), &mut state);
        });
        assert_eq!(state.palette_visible_rows, 18); // 状态行不计入可选列表高度
        assert!(rendered.contains(&last_label));
        assert_eq!(state.selected_palette_index, page_items.len() - 1);
    }

    /// 面板的**样子**基线。
    ///
    /// 逻辑断言管不了"长什么样"：层级靠缩进、颜色只有一处强调、字重只用在
    /// 选中行 —— 这些都是渲染出来才看得见的。而官方的
    /// `assert_snapshot!(terminal.backend())` 只序列化字符，颜色不进基线
    /// （ratatui#1402），一次"把分组标题改成青色"的重构会静默通过。
    /// 本仓库的基线把每个 cell 的 fg/bg/modifier 都编码进去（见
    /// `ui::test_support::snapshot`），所以改颜色即改基线。
    ///
    /// 终端尺寸取 80x24 —— 常见的小终端档位。验证边距、描述与需要滚动的
    /// 列表，防止回到固定比例下空间利用不足的布局。
    #[test]
    fn palette_main_page_appearance() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.palette_mode = PaletteMode::Main;
        state.modal_stack.push(crate::ui::state::Modal::Palette);

        crate::ui::test_support::assert_render!("palette_main", 80, 24, |f| {
            // 区域先取出来：`f` 已经是可变借用，再调 `f.area()` 会撞上借用检查。
            let area = f.area();
            render_palette(f, area, &mut state);
        });
    }

    #[test]
    fn command_palette_shows_arguments_and_truncates_long_descriptions() {
        crate::core::i18n::reset_for_tests();
        let mut state = ChatState::new();
        state.open_palette(PaletteMode::Command);
        state.palette_filter = "loop".into();
        let loop_rows = crate::ui::test_support::capture(96, 24, |f| {
            render_palette(f, f.area(), &mut state);
        });
        assert!(loop_rows.contains("/loop"));
        assert!(loop_rows.contains("[<interval>]"));

        state.palette_filter = "compact".into();
        let compact_rows = crate::ui::test_support::capture(64, 24, |f| {
            render_palette(f, f.area(), &mut state);
        });
        assert!(compact_rows.contains("/compact"));
        assert!(compact_rows.contains("..."));
    }
}

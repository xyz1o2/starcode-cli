//! Unified modal key dispatch.
//!
//! `handle_modal_key` is called FIRST from `handle_key_event`; when a modal is
//! on the stack it consumes the key. Esc pops one view/modal level, matching
//! 's "Esc goes back one view, closes at the outermost" rule.

use crate::runtime::messages::AgentRequest;
use crate::ui::state::modal::{
    load_mcp_server_rows, load_mcp_tools, set_mcp_server_disabled, MarketTab, McpView, Modal,
    PluginConfirmKind, PluginTab,
};
use crate::ui::state::ChatState;
use crossterm::event::KeyModifiers;
use tokio::sync::mpsc;

type Err = Box<dyn std::error::Error>;

/// 分发给栈顶 modal 的按键处理。
///
/// 返回 `Ok(true)` 表示该键已被消费。
///
/// **全局键先放行。** 各 modal handler 的 `match key.code` 不看修饰键，且结尾
/// 无条件 `Ok(true)` —— 于是 `Ctrl+P` 被当成字符 'p' 打进过滤框，`Ctrl+C` 被吃掉
/// 导致流式输出无法中断，`F1` 被 `_ => {}` 静默吞掉。放行名单由
/// [`keymap::should_pass_to_global`] 从全局绑定注册表推导，与帮助文案同源。
///
/// **这张表必须穷尽 [`Modal`] 的全部变体。** 此前这里是 `match top { … _ => Ok(false) }`：
/// 新加一个变体编译得过、弹窗也画得出来，按键却会静默漏到主输入框 —— 在只读弹窗
/// 上按 Enter 会直接把消息发出去（当时被记在一参考文献里，那份文档现已删除，
/// 教训仍成立）。现在漏写就是编译错误。
pub async fn handle_modal_key(
    state: &mut ChatState,
    key: crossterm::event::KeyEvent,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<bool, Err> {
    let Some(top) = state.top_modal().cloned() else {
        return Ok(false);
    };

    // QuickOpen 把 Enter/Tab/BackTab 都当作"接受选中文件"；但 BackTab 同时是
    // 全局 TogglePlanMode 绑定。若在全局放行之前不先处理，QuickOpen 里按
    // Shift+Tab 会切去 Plan 模式而不插入路径（见 quick_open_acceptance...）。
    if top == Modal::QuickOpen && key.code == crossterm::event::KeyCode::BackTab {
        return handle_quick_open(state, key, agent_tx).await;
    }

    // 输入框叠在别的模态之上打开时未必在栈顶（见 `exit_input_modal` 用 retain
    // 而不是 pop 的原因）。以前这个判断读的是一个平行的 `show_input_modal` flag，
    // 现在它就是栈本身 —— 两个真相源不同步时的「面板看得见、却什么都按不动」
    // 随之消失。
    //
    // 位置在全局键放行**之后**：填 API Key 时按 Ctrl+P 仍能跳去命令面板、Ctrl+C
    // 仍能中断生成，与重构前一致。
    let runtime = super::keymap::current_runtime();
    if super::keymap::should_pass_to_global(&runtime, state, &key) {
        return Ok(false);
    }

    // A visible tool-approval card must receive navigation keys even if an
    // input modal is still present in the stack from the async transition that
    // produced the card. Return false here so the main input dispatcher can
    // route the key through KeyContext::ToolConfirmation.
    if super::key_context::KeyContext::of(state) == super::key_context::KeyContext::ToolConfirmation
    {
        return Ok(false);
    }
    if state.is_input_modal_open() {
        return crate::ui::events::input::handle_input_modal(state, key, agent_tx).await;
    }

    match top {
        Modal::Palette => handle_palette(state, key, agent_tx).await,
        Modal::Mcp { view } => handle_mcp(state, key, view, agent_tx).await,
        Modal::Market { tab } => handle_market(state, key, tab, agent_tx).await,
        Modal::Plugins { tab } => handle_plugins(state, key, tab, agent_tx).await,
        Modal::GlobalSearch => handle_global_search(state, key, agent_tx).await,
        Modal::QuickOpen => handle_quick_open(state, key, agent_tx).await,
        Modal::HistorySearch => handle_history_search(state, key, agent_tx).await,
        // 只读展示型对话框：没有专属按键处理分支，此前它们落进 `_ => Ok(false)`，
        // 按键一路掉到 input.rs 的主 match —— 在这些窗口开着时按 Enter 会**直接把
        // 输入框里的消息发出去**，Esc 也关不掉窗口。这里兜底：Esc/Enter/q 关掉，
        // 其余按键消费掉但不做任何事。
        Modal::UsageStats | Modal::Export | Modal::CompressionStatus | Modal::ContextViz => {
            match key.code {
                crossterm::event::KeyCode::Esc
                | crossterm::event::KeyCode::Enter
                | crossterm::event::KeyCode::Char('q')
                | crossterm::event::KeyCode::Char('Q') => {
                    state.pop_modal();
                }
                _ => {}
            }
            Ok(true)
        }
        // 其余变体在 input.rs 里实现（它们的处理要用到阶梯里的私有辅助函数），
        // 但入口统一在这里，模态栈上的键不会再漏到主输入框。
        Modal::ThemePicker { .. } => Ok(crate::ui::events::input::handle_theme_picker_key(
            state, key,
        )),
        Modal::StatusModal => {
            crate::ui::events::input::handle_status_modal_key(state, key, agent_tx).await
        }
        Modal::LogSelector => {
            crate::ui::events::input::handle_log_selector_key(state, key, agent_tx).await
        }
        Modal::PermissionConfirm => Ok(false),
        // 已在上面提前返回（输入框未必在栈顶）。
        Modal::InputModal => Ok(false),
    }
}

async fn handle_palette(
    state: &mut ChatState,
    key: crossterm::event::KeyEvent,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<bool, Err> {
    use crossterm::event::KeyCode::*;

    if key.code == Enter {
        crate::ui::services::plugin_commands::invalidate_changed_root(state);
    }
    let query = state.palette_filter.trim().to_lowercase();
    // 下标只能解释成"画出来的顺序"：`palette_display_items` 是那一份定义，
    // `render_palette` 用它画高亮，这里用它解析 Enter。两者曾经各按各的顺序
    // 解释 `selected_palette_index`（渲染序 vs 过滤序），模型面板上二者差一条
    // —— 高亮在模型上、Enter 却触发了"刷新模型列表"。
    let display_items =
        crate::ui::components::palette::palette_display_items(&state.palette_mode, state, &query);
    let items_len = display_items.len();
    if matches!(state.palette_mode, crate::ui::state::PaletteMode::Command) {
        if key.code == Enter && state.plugin_commands.palette_selection_lost {
            state.plugin_commands.palette_selection_lost = false;
            return Ok(true);
        }
        state.plugin_commands.palette_selection_lost = false;
    }

    match key.code {
        Esc => {
            if let Some(prev_mode) = state.palette_history.last().cloned() {
                if !crate::ui::services::subagent_models::prepare_navigation(state, &prev_mode)
                    .await
                {
                    return Ok(true);
                }
                state.palette_history.pop();
                if matches!(prev_mode, crate::ui::state::PaletteMode::Model) {
                    crate::ui::services::stream::refresh_models_on_entry(state, agent_tx).await;
                }
                state.palette_mode = prev_mode;
                state.selected_palette_index = 0;
                state.palette_filter.clear();
            } else {
                state.close_palette();
            }
        }
        Char('p') if key.modifiers == KeyModifiers::CONTROL => {
            if items_len > 0 {
                if state.selected_palette_index > 0 {
                    state.selected_palette_index -= 1;
                } else {
                    state.selected_palette_index = items_len - 1;
                }
            }
        }
        Char('n') if key.modifiers == KeyModifiers::CONTROL => {
            if items_len > 0 {
                if state.selected_palette_index < items_len - 1 {
                    state.selected_palette_index += 1;
                } else {
                    state.selected_palette_index = 0;
                }
            }
        }
        Up => {
            if items_len > 0 {
                if state.selected_palette_index > 0 {
                    state.selected_palette_index -= 1;
                } else {
                    state.selected_palette_index = items_len - 1;
                }
            }
        }
        Down => {
            if items_len > 0 {
                if state.selected_palette_index < items_len - 1 {
                    state.selected_palette_index += 1;
                } else {
                    state.selected_palette_index = 0;
                }
            }
        }
        PageUp => {
            if items_len > 0 {
                // 按**实际可视行数**翻页。此前写死 10 行：34 行终端上跳过头
                // （一次跳过三分之一列表），60 行终端上跳不满（翻半屏还剩一半）。
                // `palette_visible_rows` 由渲染每帧写回（布局记忆）。
                let page = state.palette_visible_rows.max(1);
                state.selected_palette_index = state.selected_palette_index.saturating_sub(page);
            }
        }
        PageDown => {
            if items_len > 0 {
                let page = state.palette_visible_rows.max(1);
                state.selected_palette_index =
                    (state.selected_palette_index + page).min(items_len - 1);
            }
        }
        Enter => {
            // 下标要钳进范围再取。
            //
            // 列表可以在**不重置选中项**的情况下变短：模型列表刷新后条目少了、
            // provider 被删了、过滤词变了（`palette_filter` 改动时下标会归零，
            // 但异步到达的 `ModelsList` 不会）。此时 `get(越界下标)` 返回 None，
            // 按 Enter 就**什么都不发生** —— 用户看到的是"这个模型怎么都切不上去"。
            //
            // 钳到最后一项：用户至少能选中一个，而不是敲键无反应。
            let index = state
                .selected_palette_index
                .min(display_items.len().saturating_sub(1));
            if let Some(selected_item) = display_items.get(index) {
                let action = selected_item.action.clone();
                super::input::execute_palette_action(state, action, agent_tx).await?;
            }
        }
        Tab | BackTab => {
            if items_len > 0 {
                if state.selected_palette_index < items_len - 1 {
                    state.selected_palette_index += 1;
                } else {
                    state.selected_palette_index = 0;
                }
            }
        }
        Backspace => {
            state.palette_filter.pop();
            state.selected_palette_index = 0;
        }
        Char(c) if c.is_control() => {
            if c == '\t' && items_len > 0 {
                if state.selected_palette_index < items_len - 1 {
                    state.selected_palette_index += 1;
                } else {
                    state.selected_palette_index = 0;
                }
            }
        }
        Char(c) => {
            // 搜索框里**每一个**字符都必须能打进去。
            //
            // 此前 Providers 页把裸 `e` 劫持成"打开编辑表单"：用户在搜索框里
            // 想打 "openai-compatible" 之类的词，第一个 e 就把表单弹开了 ——
            // 搜索框里唯一不能输入的字母，正好是 provider 名里最常见的那个。
            //
            // 编辑的入口不该藏在搜索框里：面板里本来就有独立的 "Edit Provider"
            // 行（`ProviderOptions` 页），编辑从那里进。搜索框只做搜索。
            state.palette_filter.push(c);
            state.selected_palette_index = 0;
        }
        _ => {}
    }
    Ok(true)
}

async fn handle_mcp(
    state: &mut ChatState,
    key: crossterm::event::KeyEvent,
    view: McpView,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<bool, Err> {
    use crossterm::event::KeyCode::*;

    match view {
        McpView::List => match key.code {
            Esc => {
                state.pop_modal();
            }
            Up | Left => {
                if state.mcp_modal_index > 0 {
                    state.mcp_modal_index -= 1;
                } else if !state.mcp_modal_servers.is_empty() {
                    state.mcp_modal_index = state.mcp_modal_servers.len() - 1;
                }
            }
            Down | Right | Tab => {
                if !state.mcp_modal_servers.is_empty() {
                    state.mcp_modal_index =
                        (state.mcp_modal_index + 1) % state.mcp_modal_servers.len();
                }
            }
            Char('r') | Char('R') => {
                state.mcp_modal_action_msg = None;
                load_mcp_server_rows(state).await;
            }
            Char('n') | Char('N') => {
                state.close_all_modals();
                if !state.input.is_empty() {
                    state.input.push(' ');
                }
                state.input.push_str("/mcp add ");
                crate::ui::services::suggestions::on_input_changed(state);
            }
            Enter => {
                if let Some(row) = state.mcp_modal_servers.get(state.mcp_modal_index).cloned() {
                    state.mcp_modal_menu_index = 0;
                    state.mcp_modal_action_msg = None;
                    state.push_modal(Modal::Mcp {
                        view: McpView::ServerMenu { name: row.name },
                    });
                }
            }
            _ => {}
        },

        McpView::ServerMenu { name } => {
            let row = state
                .mcp_modal_servers
                .iter()
                .find(|r| r.name == name)
                .cloned();
            // needs-auth 服务器多一项 Authenticate（0=tools 1=reconnect 2=toggle
            // [3=auth] [remove] [back]）
            let has_auth = row.as_ref().map(|r| r.needs_auth).unwrap_or(false);
            let auth_idx = if has_auth { Some(3usize) } else { None };
            let remove_idx = if has_auth { 4 } else { 3 };
            let back_idx = if has_auth { 5 } else { 4 };
            let menu_len = back_idx + 1;
            match key.code {
                Esc => {
                    state.pop_modal();
                }
                Up => {
                    if state.mcp_modal_menu_index > 0 {
                        state.mcp_modal_menu_index -= 1;
                    } else {
                        state.mcp_modal_menu_index = menu_len - 1;
                    }
                }
                Down => {
                    state.mcp_modal_menu_index = (state.mcp_modal_menu_index + 1) % menu_len;
                }
                Enter => match state.mcp_modal_menu_index {
                    0 => {
                        // View tools
                        state.mcp_modal_error = None;
                        load_mcp_tools(state, &name).await;
                        state.push_modal(Modal::Mcp {
                            view: McpView::Tools { name },
                        });
                    }
                    1 => {
                        // Reconnect
                        state.mcp_modal_action_msg = Some(format!("Reconnecting {}…", name));
                        let _ = agent_tx.send(AgentRequest::McpRefresh).await;
                        load_mcp_server_rows(state).await;
                        state.mcp_modal_action_msg =
                            Some(format!("Reconnected (reloaded) {}", name));
                    }
                    2 => {
                        // Enable/Disable toggle
                        let disabled = row.map(|r| r.disabled).unwrap_or(false);
                        match set_mcp_server_disabled(&name, !disabled).await {
                            Ok(()) => {
                                state.mcp_modal_action_msg = Some(if disabled {
                                    format!("Enabled {}", name)
                                } else {
                                    format!("Disabled {}", name)
                                });
                                let _ = agent_tx.send(AgentRequest::McpRefresh).await;
                                load_mcp_server_rows(state).await;
                            }
                            Err(e) => state.mcp_modal_action_msg = Some(format!("Error: {}", e)),
                        }
                    }
                    idx if Some(idx) == auth_idx => {
                        // Authenticate：从错误信息提取授权 URL 并打开浏览器
                        // （"Enter to auth"）
                        let url = row
                            .as_ref()
                            .and_then(|r| r.error.as_deref())
                            .and_then(crate::ui::state::modal::extract_oauth_url);
                        match url {
                            Some(u) => match open_url_in_browser(&u).await {
                                Ok(()) => {
                                    state.mcp_modal_action_msg =
                                        Some(format!("Opening auth page: {}", u))
                                }
                                Err(e) => {
                                    state.mcp_modal_action_msg =
                                        Some(format!("Failed to open browser: {} — {}", e, u))
                                }
                            },
                            None => {
                                state.mcp_modal_action_msg =
                                    Some("No auth URL available. Reconnect first.".to_string());
                            }
                        }
                    }
                    idx if idx == remove_idx => {
                        state.push_modal(Modal::Mcp {
                            view: McpView::ConfirmRemove { name },
                        });
                    }
                    _ => {
                        state.pop_modal();
                    }
                },
                _ => {}
            }
        }

        McpView::Tools { .. } => match key.code {
            Esc => {
                state.pop_modal();
                state.mcp_modal_error = None;
            }
            Up => {
                if state.mcp_modal_index > 0 {
                    state.mcp_modal_index -= 1;
                } else if !state.mcp_modal_tools.is_empty() {
                    state.mcp_modal_index = state.mcp_modal_tools.len() - 1;
                }
            }
            Down | Tab => {
                if !state.mcp_modal_tools.is_empty() {
                    state.mcp_modal_index =
                        (state.mcp_modal_index + 1) % state.mcp_modal_tools.len();
                }
            }
            Enter => {
                let name = match view {
                    McpView::Tools { name } => name,
                    _ => String::new(),
                };
                let idx = state.mcp_modal_index;
                state.push_modal(Modal::Mcp {
                    view: McpView::ToolDetail { name, index: idx },
                });
            }
            _ => {}
        },

        McpView::ToolDetail { .. } => {
            if key.code == Esc {
                state.pop_modal();
            }
        }

        McpView::ConfirmRemove { name } => match key.code {
            Esc => {
                state.pop_modal();
            }
            Enter => {
                match crate::commands::mcp::remove_mcp_server(&name).await {
                    Ok(msg) => state.mcp_modal_action_msg = Some(msg),
                    Err(e) => state.mcp_modal_action_msg = Some(format!("Error: {}", e)),
                }
                let _ = agent_tx.send(AgentRequest::McpRefresh).await;
                load_mcp_server_rows(state).await;
                state.pop_modal(); // close ConfirmRemove
            }
            _ => {}
        },
    }
    Ok(true)
}

async fn handle_market(
    state: &mut ChatState,
    key: crossterm::event::KeyEvent,
    tab: MarketTab,
    _agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<bool, Err> {
    use crossterm::event::{KeyCode::*, KeyModifiers};

    // Confirm overlay takes priority
    if state.market_confirm.is_some() {
        match key.code {
            Esc => state.market_confirm = None,
            Enter => {
                let confirm = state.market_confirm.take().unwrap();
                let is_plugin = state.market_plugin_names.contains(&confirm.name);
                let message = if confirm.install {
                    match crate::core::extensions::marketplace::Marketplace::new()
                        .install(&confirm.name)
                        .await
                    {
                        Ok(r) => r.message,
                        Err(e) => format!("Error: {}", e),
                    }
                } else if is_plugin {
                    uninstall_plugin(state, &confirm.name).await
                } else {
                    match crate::core::extensions::marketplace::Marketplace::new()
                        .uninstall(&confirm.name)
                    {
                        Ok(r) => r.message,
                        Err(e) => format!("Error: {}", e),
                    }
                };
                state.market_message = Some(message);
                state.reload_market_entries().await;
            }
            _ => {}
        }
        return Ok(true);
    }

    match key.code {
        Esc => {
            state.market_query.clear();
            state.pop_modal();
        }
        Tab | Right => {
            let new_tab = tab.next();
            state.pop_modal();
            state.push_modal(Modal::Market { tab: new_tab });
            state.market_index = 0;
            state.reload_market_entries().await;
        }
        BackTab | Left => {
            let new_tab = tab.prev();
            state.pop_modal();
            state.push_modal(Modal::Market { tab: new_tab });
            state.market_index = 0;
            state.reload_market_entries().await;
        }
        Up => {
            if state.market_index > 0 {
                state.market_index -= 1;
            } else if !state.market_entries.is_empty() {
                state.market_index = state.market_entries.len() - 1;
            }
        }
        Down => {
            if !state.market_entries.is_empty() {
                state.market_index = (state.market_index + 1) % state.market_entries.len();
            }
        }
        Backspace => {
            if matches!(
                state.top_modal(),
                Some(Modal::Market {
                    tab: MarketTab::Browse
                })
            ) && !state.market_query.is_empty()
            {
                state.market_query.pop();
                state.market_index = 0;
                state.reload_market_entries().await;
            }
        }
        Char('/') => {
            // focus search: '/' is the search prefix itself, no-op marker
        }
        Char('u') | Char('U') if matches!(tab, MarketTab::Installed) => {
            if let Some(entry) = state.market_entries.get(state.market_index) {
                state.market_confirm = Some(crate::ui::state::modal::MarketConfirm {
                    name: entry.name.clone(),
                    install: false,
                });
            }
        }
        Enter => match tab {
            MarketTab::Browse => {
                if let Some(entry) = state.market_entries.get(state.market_index) {
                    let name = entry.name.clone();
                    state.market_confirm = Some(crate::ui::state::modal::MarketConfirm {
                        name,
                        install: true,
                    });
                }
            }
            MarketTab::Installed => {
                // toggle enable/disable（按来源分流：plugins 系统 / extensions 注册表）
                if let Some(entry) = state.market_entries.get(state.market_index).cloned() {
                    let name = entry.name.clone();
                    if state.market_plugin_names.contains(&name) {
                        let current = state.market_enabled_map.get(&name).copied().unwrap_or(true);
                        let cwd = std::env::current_dir()
                            .unwrap_or_else(|_| std::path::PathBuf::from("."));
                        match crate::core::plugins::set_plugin_enabled(&cwd, &name, !current).await
                        {
                            Ok(Some(_)) => {
                                state.market_message = Some(if current {
                                    format!("Disabled plugin {}", name)
                                } else {
                                    format!("Enabled plugin {}", name)
                                });
                            }
                            Ok(None) => {
                                state.market_message = Some(format!("Plugin not found: {}", name));
                            }
                            Err(e) => state.market_message = Some(format!("Error: {}", e)),
                        }
                    } else {
                        use crate::core::extensions::registry::ExtensionRegistryManager;
                        let current = state.market_enabled_map.get(&name).copied().unwrap_or(true);
                        match ExtensionRegistryManager::new().set_enabled(&name, !current) {
                            Ok(()) => {
                                state.market_message = Some(if current {
                                    format!("Disabled {}", name)
                                } else {
                                    format!("Enabled {}", name)
                                });
                            }
                            Err(e) => state.market_message = Some(format!("Error: {}", e)),
                        }
                    }
                    state.reload_market_entries().await;
                }
            }
            MarketTab::Sources => {}
        },
        Char(c)
            if matches!(
                state.top_modal(),
                Some(Modal::Market {
                    tab: MarketTab::Browse
                })
            ) && !c.is_control() =>
        {
            state.market_query.push(c);
            state.market_index = 0;
            state.reload_market_entries().await;
        }
        _ => {}
    }
    let _ = KeyModifiers::NONE;
    Ok(true)
}

/// 通过 plugins 系统卸载插件（`U` 键 / 确认回车），返回结果消息。
async fn uninstall_plugin(_state: &mut ChatState, name: &str) -> String {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    match crate::core::plugins::remove_plugin(&cwd, name).await {
        Ok(true) => format!("Uninstalled plugin {}", name),
        Ok(false) => format!("Plugin not found: {}", name),
        Err(e) => format!("Error: {}", e),
    }
}

/// 跨平台打开 URL（MCP OAuth 授权页等）。
/// Windows: `cmd /c start`（CREATE_NO_WINDOW 防闪控制台）；
/// macOS: `open`；Linux: `xdg-open`。
async fn open_url_in_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        tokio::process::Command::new("cmd")
            .args(["/c", "start", "", url])
            .creation_flags(0x0800_0000)
            .status()
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "macos")]
    {
        tokio::process::Command::new("open")
            .arg(url)
            .status()
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        tokio::process::Command::new("xdg-open")
            .arg(url)
            .status()
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// 发送后台安装操作（scope 已定）：设 pending 提示并经 PluginOp 通道执行。
async fn send_install_op(
    state: &mut ChatState,
    agent_tx: &mpsc::Sender<AgentRequest>,
    plugin: crate::core::plugins::marketplace::MarketplacePlugin,
    scope: &str,
) {
    state.plugin_op_pending = true;
    state.plugin_batch_total = 1;
    state.plugin_batch_done = 0;
    state.plugin_message = Some(format!("Installing plugin {} ({})...", plugin.name, scope));
    state.plugin_detail = None;
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let _ = agent_tx
        .send(AgentRequest::PluginOp {
            project_root: cwd,
            op: crate::runtime::messages::PluginOp::InstallPlugin {
                plugin,
                scope: scope.to_string(),
            },
        })
        .await;
}

/// `/plugin` 管理弹窗：Discover / Installed / Marketplaces / Errors 四 tab。
async fn handle_plugins(
    state: &mut ChatState,
    key: crossterm::event::KeyEvent,
    tab: PluginTab,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<bool, Err> {
    use crate::runtime::messages::PluginOp;
    use crossterm::event::KeyCode::*;

    // 确认浮层优先
    if let Some(confirm) = state.plugin_confirm.clone() {
        // scope 选择浮层（scope 菜单）：u=user / p=project
        if let PluginConfirmKind::InstallScope { plugin } = &confirm.kind {
            match key.code {
                Esc => state.plugin_confirm = None,
                Char('u') | Char('U') => {
                    state.plugin_confirm = None;
                    send_install_op(state, agent_tx, plugin.clone(), "user").await;
                }
                Char('p') | Char('P') => {
                    state.plugin_confirm = None;
                    send_install_op(state, agent_tx, plugin.clone(), "project").await;
                }
                _ => {}
            }
            return Ok(true);
        }

        match key.code {
            Esc => state.plugin_confirm = None,
            Enter => {
                state.plugin_confirm = None;
                // 安装/移除 marketplace 涉及 git clone 或删目录，放后台执行，
                // 完成后经 StreamMessage::PluginOpResult 回填消息并刷新列表
                match confirm.kind {
                    PluginConfirmKind::Install { plugin, scope } => {
                        send_install_op(state, agent_tx, plugin, &scope).await;
                    }
                    PluginConfirmKind::InstallScope { .. } => unreachable!(),
                    PluginConfirmKind::RemoveMarketplace { name } => {
                        state.plugin_op_pending = true;
                        state.plugin_message = Some(format!("Removing marketplace {}...", name));
                        let cwd = std::env::current_dir()
                            .unwrap_or_else(|_| std::path::PathBuf::from("."));
                        let _ = agent_tx
                            .send(AgentRequest::PluginOp {
                                project_root: cwd,
                                op: PluginOp::RemoveMarketplace { name },
                            })
                            .await;
                    }
                    PluginConfirmKind::Uninstall { name } => {
                        let message = uninstall_plugin(state, &name).await;
                        state.plugin_message = Some(message);
                        state.reload_plugins_state().await;
                    }
                }
            }
            _ => {}
        }
        return Ok(true);
    }

    // 插件详情页按键（详情视图）：Esc 返回，Enter/i 安装
    if let Some((mp_name, plugin)) = state.plugin_detail.clone() {
        match key.code {
            Esc => state.plugin_detail = None,
            Enter | Char('i') | Char('I') => {
                state.plugin_confirm = Some(crate::ui::state::modal::PluginConfirm {
                    kind: PluginConfirmKind::InstallScope {
                        plugin: plugin.clone(),
                    },
                });
            }
            _ => {}
        }
        let _ = mp_name;
        return Ok(true);
    }

    let discover_indices =
        matches!(tab, PluginTab::Discover).then(|| state.filtered_discover_indices());
    let list_len = match tab {
        // Discover 用过滤后的数量（搜索框实时过滤）
        PluginTab::Discover => discover_indices.as_ref().map_or(0, |v| v.len()),
        PluginTab::Installed => state.plugin_installed.len(),
        // 行 0 = Add marketplace…
        PluginTab::Marketplaces => state.plugin_marketplaces.len() + 1,
        PluginTab::Errors => state.plugin_errors.len(),
    };

    match key.code {
        Esc => {
            // 搜索模式下 Esc 先清搜索，再按才退出弹窗
            if matches!(tab, PluginTab::Discover) && !state.plugin_search.is_empty() {
                state.plugin_search.clear();
                state.plugin_index = 0;
            } else {
                state.plugin_message = None;
                state.pop_modal();
            }
        }
        Tab => {
            let new_tab = tab.next();
            if let Some(Modal::Plugins { tab: t }) = state.top_modal_mut() {
                *t = new_tab;
            }
            state.plugin_index = 0;
            // 后台操作进行中时保留提示消息（如 "Registering..." / "Installing..."）
            if !state.plugin_op_pending {
                state.plugin_message = None;
            }
            state.reload_plugins_state().await;
        }
        BackTab => {
            let new_tab = tab.prev();
            if let Some(Modal::Plugins { tab: t }) = state.top_modal_mut() {
                *t = new_tab;
            }
            state.plugin_index = 0;
            if !state.plugin_op_pending {
                state.plugin_message = None;
            }
            state.reload_plugins_state().await;
        }
        Up => {
            if list_len > 0 {
                if state.plugin_index > 0 {
                    state.plugin_index -= 1;
                } else {
                    state.plugin_index = list_len - 1;
                }
            }
        }
        Down => {
            if list_len > 0 {
                state.plugin_index = (state.plugin_index + 1) % list_len;
            }
        }
        // Discover tab：Space 勾选/取消当前行（批量安装多选）
        Char(' ') if matches!(tab, PluginTab::Discover) => {
            let indices = state.filtered_discover_indices();
            if let Some(&di) = indices.get(state.plugin_index) {
                if let Some(row) = state.plugin_discover.get(di) {
                    let name = row.plugin.name.clone();
                    if !state.plugin_selected.remove(&name) {
                        state.plugin_selected.insert(name);
                    }
                }
            }
        }
        // Discover tab：i 批量安装已勾选插件（逐个走后台任务）；无勾选时
        // 落入下方 Char(c) 搜索臂作为普通输入
        Char('i') | Char('I')
            if matches!(tab, PluginTab::Discover) && !state.plugin_selected.is_empty() =>
        {
            use crate::runtime::messages::PluginOp;
            let plugins: Vec<_> = state
                .plugin_discover
                .iter()
                .filter(|r| state.plugin_selected.contains(&r.plugin.name))
                .map(|r| r.plugin.clone())
                .collect();
            if !plugins.is_empty() {
                state.plugin_op_pending = true;
                state.plugin_batch_total = plugins.len();
                state.plugin_batch_done = 0;
                state.plugin_message = Some(format!("Installing 0/{} plugins...", plugins.len()));
                let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                for p in plugins {
                    let _ = agent_tx
                        .send(AgentRequest::PluginOp {
                            project_root: cwd.clone(),
                            op: PluginOp::InstallPlugin {
                                plugin: p,
                                scope: "project".to_string(),
                            },
                        })
                        .await;
                }
                state.plugin_selected.clear();
                state.plugin_index = 0;
            }
        }
        // Discover tab：直接输入即搜索（实时过滤），Backspace 删字符
        Char(c) if matches!(tab, PluginTab::Discover) => {
            state.plugin_search.push(c);
            state.plugin_index = 0;
        }
        Backspace if matches!(tab, PluginTab::Discover) => {
            state.plugin_search.pop();
            state.plugin_index = 0;
        }
        Char('a') | Char('A') if matches!(tab, PluginTab::Marketplaces) => {
            open_marketplace_source_input(state);
        }
        // Marketplaces tab：u 更新所选 marketplace（官方走 GCS，其他重 clone）
        Char('u') | Char('U') if matches!(tab, PluginTab::Marketplaces) => {
            if state.plugin_index > 0 {
                if let Some(m) = state
                    .plugin_marketplaces
                    .get(state.plugin_index - 1)
                    .cloned()
                {
                    state.plugin_op_pending = true;
                    state.plugin_message = Some(format!("Updating {}...", m.name));
                    let cwd =
                        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                    let _ = agent_tx
                        .send(AgentRequest::PluginOp {
                            project_root: cwd,
                            op: PluginOp::UpdateMarketplace { name: m.name },
                        })
                        .await;
                }
            }
        }
        // Errors tab：r 重试（刷新重查，瞬态错误重试后即自愈）
        Char('r') | Char('R') if matches!(tab, PluginTab::Errors) => {
            state.plugin_message = Some("Retrying...".to_string());
            state.plugin_errors_hint = None;
            state.reload_plugins_state().await;
        }
        Enter => match tab {
            PluginTab::Discover => {
                // Enter 进插件详情页（版本/作者/安装入口）
                let indices = state.filtered_discover_indices();
                if let Some(&di) = indices.get(state.plugin_index) {
                    if let Some(row) = state.plugin_discover.get(di).cloned() {
                        state.plugin_detail = Some((row.marketplace, row.plugin));
                    }
                }
            }
            PluginTab::Installed => {
                if let Some(p) = state.plugin_installed.get(state.plugin_index).cloned() {
                    let current = p.entry.enabled;
                    let cwd =
                        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                    match crate::core::plugins::set_plugin_enabled(&cwd, &p.entry.name, !current)
                        .await
                    {
                        Ok(Some(_)) => {
                            state.plugin_message = Some(if current {
                                format!("Disabled plugin {}", p.entry.name)
                            } else {
                                format!("Enabled plugin {}", p.entry.name)
                            });
                        }
                        Ok(None) => {
                            state.plugin_message =
                                Some(format!("Plugin not found: {}", p.entry.name));
                        }
                        Err(e) => state.plugin_message = Some(format!("Error: {}", e)),
                    }
                    state.reload_plugins_state().await;
                }
            }
            PluginTab::Marketplaces => {
                if state.plugin_index == 0 {
                    open_marketplace_source_input(state);
                } else if let Some(m) = state
                    .plugin_marketplaces
                    .get(state.plugin_index - 1)
                    .cloned()
                {
                    state.plugin_confirm = Some(crate::ui::state::modal::PluginConfirm {
                        kind: PluginConfirmKind::RemoveMarketplace { name: m.name },
                    });
                }
            }
            PluginTab::Errors => {}
        },
        _ => {}
    }
    Ok(true)
}

/// 全局搜索弹窗键盘处理（GlobalSearchDialog）。
///
/// - Up/Down/Ctrl+P/Ctrl+N: 导航结果
/// - 字符输入: 更新 query 并触发 ripgrep 搜索
/// - Backspace: 删除字符
/// - Enter: 将选中结果的 file:line 插入输入框
/// - Esc: 关闭弹窗
async fn handle_global_search(
    state: &mut ChatState,
    key: crossterm::event::KeyEvent,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<bool, Err> {
    use crossterm::event::{KeyCode::*, KeyModifiers};

    match key.code {
        Esc => {
            state.pop_modal();
            return Ok(true);
        }
        Up if state.global_search_state.results.len() > 1 => {
            state.global_search_state.move_up();
        }
        Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            state.global_search_state.move_up();
        }
        Down if state.global_search_state.results.len() > 1 => {
            state.global_search_state.move_down();
        }
        Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            state.global_search_state.move_down();
        }
        Enter => {
            // Enter 打开外部编辑器（暂无，插入 file:line）
            if let Some(result) = state.global_search_state.selected_result().cloned() {
                let insert = format!("{}:{} ", result.file, result.line_number);
                if !state.input.is_empty() && !state.input.ends_with(' ') {
                    state.input.push(' ');
                }
                state.input.push_str(&insert);
                state.pop_modal();
            }
        }
        Tab => {
            // Tab 插入 mention 格式 @file#Lline
            if let Some(result) = state.global_search_state.selected_result().cloned() {
                let insert = format!("@{}#L{} ", result.file, result.line_number);
                if !state.input.is_empty() && !state.input.ends_with(' ') {
                    state.input.push(' ');
                }
                state.input.push_str(&insert);
                state.pop_modal();
            }
        }
        BackTab => {
            // Shift+Tab 插入纯路径 file:line
            if let Some(result) = state.global_search_state.selected_result().cloned() {
                let insert = format!("{}:{} ", result.file, result.line_number);
                if !state.input.is_empty() && !state.input.ends_with(' ') {
                    state.input.push(' ');
                }
                state.input.push_str(&insert);
                state.pop_modal();
            }
        }
        Backspace => {
            state.global_search_state.query.pop();
            state.global_search_state.selected_index = 0;
            trigger_global_search(state, agent_tx);
        }
        Char(c) if !c.is_control() => {
            state.global_search_state.query.push(c);
            state.global_search_state.selected_index = 0;
            trigger_global_search(state, agent_tx);
        }
        _ => {}
    }
    Ok(true)
}

/// 触发全局搜索：先同步更新界面，再把 ripgrep 交给 worker 后台执行。
///
/// 在 ripgrep 返回前先过滤现有结果，避免空白闪烁。
fn trigger_global_search(state: &mut ChatState, agent_tx: &mpsc::Sender<AgentRequest>) {
    let query = state.global_search_state.query.clone();
    state.global_search_state.cancel_active_request();
    if query.is_empty() {
        state.global_search_state.results.clear();
        state.global_search_state.truncated = false;
        return;
    }

    // 客户端预过滤（filter existing results while rg walks）
    let query_lower = query.to_lowercase();
    state.global_search_state.results.retain(|r| {
        r.content.to_lowercase().contains(&query_lower)
            || r.file.to_lowercase().contains(&query_lower)
    });
    state.global_search_state.selected_index = 0;

    let request_id = state.allocate_global_search_request_id();
    let cancellation = state.global_search_state.begin_request(request_id);
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let request = AgentRequest::RunGlobalSearch {
        request_id,
        query,
        cwd,
        cancellation,
    };
    if agent_tx.try_send(request).is_err() {
        // 队列满或 worker 已退出时绝不能阻塞键盘处理，也不能留下永久 spinner。
        state.global_search_state.cancel_active_request();
    }
}

/// 快速打开弹窗键盘处理（QuickOpenDialog）。
///
/// - Up/Down: 导航文件列表
/// - 字符输入: 更新 query 并触发 fd 搜索
/// - Backspace: 删除字符
/// - Enter: 将选中文件路径插入输入框
/// - Esc: 关闭弹窗
async fn handle_quick_open(
    state: &mut ChatState,
    key: crossterm::event::KeyEvent,
    _agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<bool, Err> {
    use crossterm::event::KeyCode::*;

    match key.code {
        Esc => {
            state.pop_modal();
            return Ok(true);
        }
        Up => {
            state.quick_open_state.move_up();
        }
        Down => {
            state.quick_open_state.move_down();
        }
        Char('p') if key.modifiers == KeyModifiers::CONTROL => {
            state.quick_open_state.move_up();
        }
        Char('n') if key.modifiers == KeyModifiers::CONTROL => {
            state.quick_open_state.move_down();
        }
        Enter | Tab | BackTab => {
            if let Some(file) = state.quick_open_state.selected_file() {
                let separator = if state.input.is_empty() || state.input.ends_with(' ') {
                    ""
                } else {
                    " "
                };
                let prefix = if key.code == Tab { "@" } else { "" };
                let insert = format!("{separator}{prefix}{} ", file.path);
                // 保留追加到末尾的语义，不重建编辑器或清除附件与输入意图。
                state.textarea.cancel_selection();
                state.textarea.move_cursor(tui_textarea::CursorMove::Bottom);
                state.textarea.move_cursor(tui_textarea::CursorMove::End);
                state.textarea.insert_str(insert);
                crate::ui::events::clipboard_paste::sync_input_from_textarea(state);
                state.pop_modal();
            }
        }
        Backspace => {
            state.quick_open_state.query.pop();
            state.quick_open_state.selected_index = 0;
            trigger_quick_open_search(state);
        }
        Char(c) if !c.is_control() => {
            state.quick_open_state.query.push(c);
            state.quick_open_state.selected_index = 0;
            trigger_quick_open_search(state);
        }
        _ => {}
    }
    Ok(true)
}

/// 触发快速打开搜索：同步更新界面，再交给本地后台任务执行。
fn trigger_quick_open_search(state: &mut ChatState) {
    let query = state.quick_open_state.query.clone();
    if query.is_empty() {
        state.quick_open_state.cancel_search();
        state.quick_open_state.files.clear();
        return;
    }

    // 客户端预过滤（filter existing results while fd walks）
    let query_lower = query.to_lowercase();
    state.quick_open_state.files.retain(|f| {
        f.path.to_lowercase().contains(&query_lower) || f.name.to_lowercase().contains(&query_lower)
    });
    state.quick_open_state.selected_index = 0;
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    state.quick_open_state.start_search(query, cwd, 20);
}

/// 历史搜索弹窗键盘处理（HistorySearchDialog）。
///
/// - Up/Down: 导航历史条目
/// - 字符输入: 更新 query 并过滤历史
/// - Backspace: 删除字符
/// - Enter: 将选中历史条目内容填入输入框
/// - Esc: 关闭弹窗
async fn handle_history_search(
    state: &mut ChatState,
    key: crossterm::event::KeyEvent,
    _agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<bool, Err> {
    use crossterm::event::KeyCode::*;

    match key.code {
        Esc => {
            state.pop_modal();
            return Ok(true);
        }
        Up => {
            state.history_search_state.move_up();
        }
        Down => {
            state.history_search_state.move_down();
        }
        Char('p') if key.modifiers == KeyModifiers::CONTROL => {
            state.history_search_state.move_up();
        }
        Char('n') if key.modifiers == KeyModifiers::CONTROL => {
            state.history_search_state.move_down();
        }
        Enter => {
            // 将选中历史条目内容填入输入框
            if let Some(entry) = state
                .history_search_state
                .results
                .get(state.history_search_state.selected_index)
            {
                let input = state
                    .chat_history
                    .iter()
                    .filter(|item| {
                        matches!(
                            item.entry_type,
                            crate::types::ChatEntryType::User
                                | crate::types::ChatEntryType::Assistant
                        )
                    })
                    .nth(entry.index)
                    .map(|item| {
                        if item.entry_type == crate::types::ChatEntryType::User {
                            crate::types::UserInput {
                                text: item.content.clone(),
                                images: item.images.clone(),
                                intent: item.input_intent,
                            }
                        } else {
                            item.content.clone().into()
                        }
                    })
                    .unwrap_or_else(|| entry.content.clone().into());
                state.set_user_input(input);
                state.pop_modal();
            }
        }
        Backspace => {
            state.history_search_state.query.pop();
            state.history_search_state.selected_index = 0;
            refresh_history_search(state);
        }
        Char(c) if !c.is_control() => {
            state.history_search_state.query.push(c);
            state.history_search_state.selected_index = 0;
            refresh_history_search(state);
        }
        _ => {}
    }
    Ok(true)
}

/// 刷新历史搜索结果（从 chat_history 过滤）。
fn refresh_history_search(state: &mut ChatState) {
    let history_tuples: Vec<(String, String)> = state
        .chat_history
        .iter()
        .filter(|e| {
            matches!(
                e.entry_type,
                crate::types::ChatEntryType::User | crate::types::ChatEntryType::Assistant
            )
        })
        .map(|e| {
            let role = match e.entry_type {
                crate::types::ChatEntryType::User => "user".to_string(),
                _ => "assistant".to_string(),
            };
            (role, e.content.clone())
        })
        .collect();
    state.history_search_state.results = crate::ui::components::highlight::history::search_history(
        &history_tuples,
        &state.history_search_state.query,
    );
}

/// 打开输入模态录入 marketplace 来源（git URL / owner/repo / 本地路径）。
fn open_marketplace_source_input(state: &mut ChatState) {
    state.enter_input_modal();
    state.input_modal_title = "Add Marketplace".to_string();
    state.input_modal_prompt =
        "Marketplace source (git URL, owner/repo, or local path):".to_string();
    state.input_modal_value.clear();
    let mut textarea = tui_textarea::TextArea::default();
    textarea.set_cursor_line_style(ratatui::style::Style::default());
    textarea.set_placeholder_text("https://github.com/owner/repo or local path");
    textarea.set_cursor_style(
        ratatui::style::Style::default().add_modifier(ratatui::style::Modifier::REVERSED),
    );
    state.modal_textarea = textarea;
    state.input_context = Some(crate::ui::state::palette::InputContext::MarketplaceSource);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::state::modal::Modal;

    #[tokio::test]
    async fn quick_open_acceptance_keeps_editor_text_intent_and_attachments_in_sync() {
        use crate::types::{ImageAttachment, InputIntent, UserInput};
        use crate::ui::components::highlight::quick_open::FileEntry;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        for (code, modifiers, inserted) in [
            (KeyCode::Enter, KeyModifiers::NONE, "src/example.rs "),
            (KeyCode::Tab, KeyModifiers::NONE, "@src/example.rs "),
            (KeyCode::BackTab, KeyModifiers::SHIFT, "src/example.rs "),
        ] {
            for (draft, intent, with_image) in [
                ("", InputIntent::CommandEligible, false),
                ("review", InputIntent::CommandEligible, false),
                ("/help 检查", InputIntent::Literal, true),
            ] {
                let mut state = ChatState::test_fixture();
                let images = if with_image {
                    vec![ImageAttachment {
                        media_type: "image/png".into(),
                        data: "aW1hZ2U=".into(),
                        width: 1,
                        height: 1,
                    }]
                } else {
                    Vec::new()
                };
                state.set_user_input(UserInput {
                    text: draft.into(),
                    images: images.clone(),
                    intent,
                });
                let before = state.textarea.lines().join("\n");
                let expected = format!(
                    "{before}{}{inserted}",
                    if before.is_empty() || before.ends_with(' ') {
                        ""
                    } else {
                        " "
                    }
                );
                state.open_quick_open();
                state.quick_open_state.files = vec![FileEntry {
                    path: "src/example.rs".into(),
                    name: "example.rs".into(),
                    size: String::new(),
                    modified: String::new(),
                }];
                let (tx, mut rx) = mpsc::channel(1);
                crate::ui::events::input::handle_key_event(
                    &mut state,
                    KeyEvent::new(code, modifiers),
                    &tx,
                    None,
                )
                .await
                .expect("file selection should insert without submitting");

                assert_eq!(state.input, expected, "{code:?} {draft:?}");
                assert_eq!(
                    state.textarea.lines().join("\n"),
                    expected,
                    "{code:?} {draft:?}"
                );
                assert_eq!(state.input_intent, intent);
                assert_eq!(state.prepared_input().unwrap().images, images);
                assert!(state.prepared_input().unwrap().text.ends_with(inserted));
                assert_ne!(state.top_modal(), Some(&Modal::QuickOpen));

                crate::ui::events::input::handle_key_event(
                    &mut state,
                    KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                    &tx,
                    None,
                )
                .await
                .expect("inserted path should remain editable");
                assert_eq!(state.input, format!("{expected}q"));
                assert_eq!(state.input, state.textarea.lines().join("\n"));
                assert_eq!(state.input_intent, intent);
                assert_eq!(state.prepared_input().unwrap().images, images);
                assert!(rx.try_recv().is_err());
                assert!(state.pending_user_messages.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn quick_open_keyboard_search_finds_repository_files_without_fd() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut state = ChatState::test_fixture();
        state.open_quick_open();
        let (tx, _rx) = mpsc::channel(1);
        for ch in "Cargo".chars() {
            crate::ui::events::input::handle_key_event(
                &mut state,
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &tx,
                None,
            )
            .await
            .expect("quick-open query should be accepted");
        }

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if state.quick_open_state.drain_search_results(true) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("quick-open search should finish");

        assert!(state
            .quick_open_state
            .files
            .iter()
            .any(|file| file.path.eq_ignore_ascii_case("Cargo.toml")));
        assert_eq!(state.quick_open_state.query, "Cargo");
        assert_eq!(state.top_modal(), Some(&Modal::QuickOpen));
    }

    #[tokio::test]
    async fn history_search_restores_full_text_instead_of_the_display_summary() {
        use crate::types::{ChatEntry, ChatEntryType, InputIntent};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        for role in [ChatEntryType::User, ChatEntryType::Assistant] {
            let mut state = ChatState::test_fixture();
            state.chat_history.clear();
            state.set_input_text("untouched draft");
            let original = format!("/help {} END-OF-ORIGINAL", "检查长消息 ".repeat(30));
            let mut entry = ChatEntry::new(role.clone(), original.clone());
            entry.input_intent = InputIntent::CommandEligible;
            state.chat_history.push(entry);
            state.open_history_search();
            assert!(!state.history_search_state.results[0]
                .content
                .contains("END-OF-ORIGINAL"));
            let (tx, mut rx) = mpsc::channel(1);

            crate::ui::events::input::handle_key_event(
                &mut state,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &tx,
                None,
            )
            .await
            .expect("history selection should fill the prompt without submitting");

            let restored = state
                .prepared_input()
                .expect("restored text should be available");
            assert_eq!(restored.text, original, "{role:?}");
            assert_eq!(
                restored.intent,
                if role == ChatEntryType::User {
                    InputIntent::CommandEligible
                } else {
                    InputIntent::Literal
                },
                "{role:?}"
            );
            assert_ne!(state.top_modal(), Some(&Modal::HistorySearch));
            assert!(rx.try_recv().is_err());
            assert!(state.pending_user_messages.is_empty());
        }
    }

    #[tokio::test]
    async fn history_search_restores_the_selected_duplicate_entry_and_its_image() {
        let mut state = ChatState::test_fixture();
        let first_image = crate::types::ImageAttachment {
            media_type: "image/png".into(),
            data: "Zmlyc3Q=".into(),
            width: 1,
            height: 1,
        };
        let selected_image = crate::types::ImageAttachment {
            media_type: "image/png".into(),
            data: "c2Vjb25k".into(),
            width: 1,
            height: 1,
        };
        let mut first = crate::types::ChatEntry::new(
            crate::types::ChatEntryType::User,
            "same text [Image]".into(),
        );
        first.images = vec![first_image];
        let mut second = crate::types::ChatEntry::new(
            crate::types::ChatEntryType::User,
            "same text [Image]".into(),
        );
        second.images = vec![selected_image.clone()];
        state.chat_history.extend([first, second]);
        state.open_history_search();
        state.history_search_state.selected_index = 2;
        let (tx, _rx) = mpsc::channel(1);
        let enter = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        );

        assert!(handle_history_search(&mut state, enter, &tx).await.unwrap());
        assert_eq!(state.paste_segments.len(), 1);
        assert_eq!(state.prepared_input().unwrap().images, vec![selected_image]);
        assert_eq!(state.input, "same text [Image #0]");
    }

    /// 每个模态变体都必须**吃掉**按键。
    ///
    /// 这条测试是 `handle_modal_key` 穷尽分发表的兜底：此前 `match` 末尾是
    /// `_ => Ok(false)`，新加的变体编译得过、弹窗也画得出来，按键却落到主输入框
    /// —— 只读弹窗上按 Enter 会直接把消息发出去。这里逐个变体断言「Enter 被消费」。
    ///
    /// 覆盖的是**不依赖外部数据**的那些变体（其余变体需要 marketplace / 会话列表
    /// 等准备数据，但它们同样在穷尽 `match` 里，漏写就是编译错误）。
    #[tokio::test]
    async fn read_only_modals_swallow_enter_instead_of_sending_the_message() {
        let (tx, _rx) = mpsc::channel(16);
        let enter = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        );

        for open in [
            Modal::UsageStats,
            Modal::Export,
            Modal::CompressionStatus,
            Modal::ContextViz,
            Modal::StatusModal,
            Modal::LogSelector,
            Modal::GlobalSearch,
            Modal::QuickOpen,
            Modal::HistorySearch,
            Modal::ThemePicker { prev_theme: None },
        ] {
            let mut state = ChatState::new();
            state.push_modal(open.clone());

            let consumed = handle_modal_key(&mut state, enter, &tx).await.unwrap();

            assert!(
                consumed,
                "{open:?} 开着时按 Enter 必须被消费，不能落到主输入框"
            );
        }
    }
}

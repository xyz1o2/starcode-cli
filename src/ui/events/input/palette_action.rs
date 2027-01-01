//! 命令面板动作的执行（execute_palette_action）。
//!
//! 面板条目选中后真正干活的地方：切模型、切 provider、换主题、开关审批模式……
//!
use super::*;
use crate::ui::services::subagent_models::{self, SettingsEdit};

pub(crate) async fn execute_palette_action(
    state: &mut ChatState,
    action: PaletteAction,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> Result<(), Box<dyn std::error::Error>> {
    if crate::ui::services::session_restore::block_submission(state) {
        return Ok(());
    }
    match action {
        PaletteAction::Navigate(mode) => {
            if !subagent_models::prepare_navigation(state, &mode).await {
                return Ok(());
            }
            if state.palette_mode != mode {
                state.palette_history.push(state.palette_mode.clone());
            }

            if matches!(mode, PaletteMode::Model) {
                crate::ui::services::stream::refresh_models_on_entry(state, agent_tx).await;
            }

            // Entering from the settings modal (ShowStatus closes the palette)
            // must reopen the palette, otherwise navigation appears to do nothing.
            state.pop_modal();
            state.palette_mode = mode;
            state.selected_palette_index =
                if matches!(state.palette_mode, PaletteMode::SubagentModelPolicy) {
                    crate::ui::components::palette::subagent_policy_selection_index(state)
                } else {
                    0
                };
            state.palette_filter.clear();
            if !state.is_palette_open() {
                state.modal_stack.push(crate::ui::state::Modal::Palette);
            }
        }
        PaletteAction::ShowStatus => {
            state.close_palette();
            state.open_status_modal();
        }
        PaletteAction::ShowModelMenu => {
            crate::ui::services::stream::refresh_models_on_entry(state, agent_tx).await;
            state.push_palette_mode(PaletteMode::Model);
            if !state.is_palette_open() {
                state.modal_stack.push(crate::ui::state::Modal::Palette);
            }
            state.selected_palette_index =
                crate::ui::components::palette::model_selection_index(state);
        }
        PaletteAction::RefreshModels => {
            // 显式刷新：跳过内存/磁盘缓存，扇出到所有已配置 provider。
            // 面板留在原地（不 push 历史，否则 Back 会退回自己），只把 "⟳ Fetching..."
            // 的状态刷出来；列表到货后由 StreamMessage::ModelsList 重建 items。
            crate::ui::services::stream::refresh_models_on_entry(state, agent_tx).await;
            if !state.is_palette_open() {
                state.palette_history.clear();
                state.open_palette(crate::ui::state::palette::PaletteMode::Model);
            } else {
                state.palette_mode = crate::ui::state::palette::PaletteMode::Model;
            }
            state.selected_palette_index =
                crate::ui::components::palette::model_selection_index(state);
        }
        PaletteAction::ShowProviderMenu => {
            open_provider_selection_menu(state, None, true);
        }
        PaletteAction::OpenMcpModal => {
            state.close_palette();
            state.open_mcp_modal();
            crate::ui::state::modal::load_mcp_server_rows(state).await;
        }
        PaletteAction::OpenMarketModal => {
            state.open_market_modal().await;
        }
        PaletteAction::ShowSessionMenu => {
            use crate::ui::services::session_list::{self, Target};
            session_list::start(state, Target::QuickMenu { from_palette: true });
        }
        PaletteAction::SetModel { model, provider_id } => {
            // If conversation has history, preserve the existing confirmation gate. Only the
            // eventual worker acknowledgement may change the active model display.
            let has_history = state.chat_history.iter().any(|entry| {
                crate::ui::components::command_feedback::is_session_history_entry(entry)
                    && matches!(
                        entry.entry_type,
                        ChatEntryType::User | ChatEntryType::Assistant
                    )
                    && !entry.content.trim().is_empty()
            });

            if has_history
                && !state.pending_model_confirmation
                && !state.waive_next_model_confirmation
            {
                state.close_palette();
                // 归属随这次意图一起存下。确认框是有延迟的，等按 `y` 时列表和
                // 磁盘缓存都可能已经变了，那时再推导就可能推到一个已被删除的
                // provider 身上（见 `PendingModelChange`）。
                state.pending_model_change = Some(crate::ui::state::store::PendingModelChange {
                    model: model.clone(),
                    provider_id: provider_id.clone(),
                });
                state.pending_model_confirmation = true;
                // 提示本体由状态栏那一行常驻渲染（见 status_line::build_status_lines）——
                // 只写进 `current_status_line` 的话，空闲状态下它根本不显示。
                state.current_status_line =
                    Some(crate::core::i18n::t1("ui.model.confirm_switch").replace("{0}", &model));
                return Ok(());
            }

            state.close_palette();
            state.pending_model_confirmation = false;
            state.waive_next_model_confirmation = false;
            let provider_id = provider_id
                .clone()
                .or_else(|| resolve_provider_for_model(state, &model));
            if request_runtime_model_change(state, model.clone(), provider_id, agent_tx).await {
                state.current_status_line = Some(format!("Switching to model {}…", model));
            }
        }
        PaletteAction::SetSubagentModelDefault { provider_id, model } => {
            subagent_models::save(state, &provider_id, SettingsEdit::Default(model)).await;
        }
        PaletteAction::SetSubagentModelRole {
            provider_id,
            role,
            model,
        } => {
            subagent_models::save(state, &provider_id, SettingsEdit::Role { role, model }).await;
        }
        PaletteAction::InputSubagentModelRole { provider_id, role } => {
            if !subagent_models::guard_provider(state, &provider_id)
                || crate::core::agents::model_selection::canonical_model_role(&role).is_none()
            {
                return Ok(());
            }
            state.input_modal_title = crate::core::i18n::t1("palette.subagent.input_title")
                .replace("{role}", &subagent_models::role_label(&role));
            state.input_modal_prompt = crate::core::i18n::t1("palette.subagent.input_prompt")
                .replace("{provider}", &provider_id);
            state.input_modal_value.clear();
            state.modal_textarea = tui_textarea::TextArea::default();
            state
                .modal_textarea
                .set_cursor_line_style(ratatui::style::Style::default());
            state.modal_textarea.set_cursor_style(
                ratatui::style::Style::default().add_modifier(ratatui::style::Modifier::REVERSED),
            );
            if state.subagent_model_settings_provider_id.as_deref() == Some(&provider_id) {
                if let Some(model) = state.subagent_model_settings.role_model(&role) {
                    state.modal_textarea.insert_str(model);
                }
            }
            state.input_context =
                Some(crate::ui::state::palette::InputContext::SubagentModelRole {
                    provider_id,
                    role,
                });
            // 保留底层 palette 和历史，Esc 仅取消手输，不保存。
            state.enter_input_modal();
        }
        PaletteAction::SetAgentMode(mode) => {
            state.close_palette();
            // 走统一的别名口径（settings `defaultMode` 同源）；面板里既可能发
            // 官方名（`bypassPermissions`）也可能发旧名（`yolo`）的字符串。
            // 认不出的字符串回落到 Default，与旧行为一致。
            let approval_mode = crate::core::policy::approval_mode_from_str(mode.trim())
                .map(crate::types::ApprovalMode::from)
                .unwrap_or(crate::types::ApprovalMode::Default);
            state.approval_mode = approval_mode.clone();
            let _ = agent_tx
                .send(AgentRequest::SetApprovalMode(approval_mode))
                .await;
        }
        PaletteAction::SetContextWindow(selection) => {
            state.close_palette();
            if request_runtime_settings(state, None, Some(selection), None, agent_tx).await {
                state.current_status_line = Some(format!(
                    "Requesting context window {}…",
                    selection.display()
                ));
            }
        }
        PaletteAction::InputContextWindow => {
            state.close_palette();
            state.enter_input_modal();
            state.input_modal_title = "Context Window Size".to_string();
            state.input_modal_prompt =
                "Enter a positive size (e.g. 128k, 1M, 1048576), or auto:".to_string();
            state.input_modal_value = String::new();
            let mut textarea = tui_textarea::TextArea::default();
            textarea.set_cursor_line_style(ratatui::style::Style::default());
            textarea.set_placeholder_text("128k");
            textarea.set_cursor_style(
                ratatui::style::Style::default().add_modifier(ratatui::style::Modifier::REVERSED),
            );
            state.modal_textarea = textarea;
            state.input_context = Some(crate::ui::state::palette::InputContext::ContextWindow);
        }
        PaletteAction::SetThinkingEffort(effort) => {
            state.close_palette();
            if request_runtime_settings(state, None, None, Some(effort.clone()), agent_tx).await {
                state.current_status_line =
                    Some(format!("Requesting {}…", effort.notification_text()));
            }
        }
        PaletteAction::SetTheme(theme_name) => {
            state.close_palette();
            if state.set_theme(&theme_name) {
                state.current_status_line = Some(format!("Theme: {}", theme_name));
                // Persist to user settings
                tokio::spawn(async move {
                    if let Ok(mgr) = crate::core::config::settings_manager::SettingsManager::new() {
                        if let Ok(mut settings) = mgr.load_user_settings().await {
                            settings.ui_language = Some(theme_name); // Reuse ui_language field for now
                            let _ = mgr.save_user_settings(&settings).await;
                        }
                    }
                });
            }
        }
        PaletteAction::Back => {
            if let Some(prev_mode) = state.palette_history.last().cloned() {
                if !subagent_models::prepare_navigation(state, &prev_mode).await {
                    return Ok(());
                }
                state.palette_history.pop();
                if matches!(prev_mode, PaletteMode::Model) {
                    crate::ui::services::stream::refresh_models_on_entry(state, agent_tx).await;
                }
                state.palette_mode = prev_mode;
                state.selected_palette_index = 0;
                state.palette_filter.clear();
            } else {
                state.close_palette();
            }
        }
        PaletteAction::ExecuteCommand(cmd) => {
            state.close_palette();
            state.input = cmd;
            crate::ui::app::logic::enqueue_user_message(state, state.input.clone(), agent_tx)
                .await?;
            state.input.clear();
        }
        PaletteAction::TypeCommand(cmd) => {
            state.close_palette();
            state.set_input_text(&cmd);
            crate::ui::services::suggestions::on_input_changed(state);
        }
        PaletteAction::SelectProvider(provider_id) => {
            state.available_models.clear();
            // 列表被清空了，但模型面板**马上**就要打开（见本分支末尾的
            // `push_palette_mode(Model)`）。不给 `awaiting_models` 置位，那个面板就会
            // 以"空列表 + 没有加载态"的样子弹出来 —— 用户看到的是一片空白、既没有
            // 模型可选、也没有任何说明在加载。按 Enter 挑不了任何东西，体感就是
            // "彻底没反应"。
            //
            // 这条路径以前**没有**置位，而 `submit_provider_form` 那条有 —— 同一个
            // "打开模型面板"的场景，两条路径的表现不一致。
            state.pending_model_provider = Some(provider_id.clone());
            // 切 provider 是明确意图：紧接着的第一次模型选择免 (y/n) 确认
            state.waive_next_model_confirmation = true;
            // 清除模型缓存，因为切换了 provider
            crate::agent::model_list::clear_model_cache();
            let store = crate::core::config::provider_store::ProviderStore::new();
            let selected_model = store.get_selected_model(&provider_id).await.unwrap_or(None);
            state.pending_provider_selected_model = selected_model.clone();
            state.current_provider_id = Some(provider_id.clone());
            if let Some(model) = selected_model.clone() {
                state.current_model = model;
            } else {
                state.current_model.clear();
            }
            if crate::core::config::providers::get_provider_by_id(&provider_id)
                .map(|provider| !provider.requires_api_key)
                .unwrap_or(false)
            {
                register_configured_provider(state, &provider_id);
            }

            let pid = provider_id.clone();
            let tx = agent_tx.clone();
            tokio::spawn(async move {
                let store = crate::core::config::provider_store::ProviderStore::new();
                let _ = store.set_active_provider(&pid).await;

                let api_key = crate::core::config::providers::resolve_runtime_api_key(
                    Some(&pid),
                    store.get_api_key(&pid).await.unwrap_or(None),
                );

                let base_url = crate::core::config::providers::resolve_provider_base_url(
                    &pid,
                    store.get_base_url(&pid).await.unwrap_or(None),
                );

                // Check is_openai_compatible: built-in check first, then custom provider type
                let provider_config = store.load().await.unwrap_or_default();
                let is_openai_compat =
                    crate::core::config::providers::resolve_openai_compatible_mode(
                        &pid,
                        provider_config
                            .providers
                            .get(&pid)
                            .and_then(|s| s.r#type.as_deref()),
                    );

                let _ = tx
                    .send(AgentRequest::UpdateProviderConfig {
                        provider_id: Some(pid.clone()),
                        api_key: api_key.clone(),
                        base_url,
                        is_openai_compatible: is_openai_compat,
                        model: selected_model,
                    })
                    .await;

                let _ = tx.send(AgentRequest::ListModels { force: true }).await;
            });

            crate::ui::app::logic::emit_status_text(
                state,
                0,
                &format!(
                    "{} {}，{}",
                    crate::core::i18n::t1("provider.selected"),
                    provider_id,
                    crate::core::i18n::t1("provider.next_select_model")
                ),
            );
            // 先用磁盘缓存把面板填上：这个 provider 以前拉过的话，一按就是完整列表，
            // 既不用空白闪一下，也不必等网络。缓存按 provider 分桶，切回用过的
            // provider 是秒开。缓存为空才真的进入"加载中"。
            crate::ui::services::stream::seed_models_from_disk_cache(state, &provider_id);
            // 缓存只负责立即展示，切换提供商后仍在后台刷新。
            state.awaiting_models = true;
            state.awaiting_models_since = Some(std::time::Instant::now());
            state.push_palette_mode(PaletteMode::Model);
            if !state.is_palette_open() {
                state.modal_stack.push(crate::ui::state::Modal::Palette);
            }
        }
        PaletteAction::EditProvider(provider_id) => {
            open_provider_form(state, Some(provider_id)).await;
        }
        PaletteAction::OpenProviderForm => {
            open_provider_form(state, None).await;
        }
        PaletteAction::DeleteProvider(provider_id) => {
            delete_custom_provider(state, &provider_id, agent_tx).await;
        }
        PaletteAction::ClearProviderKey(provider_id) => {
            clear_provider_key(state, &provider_id, agent_tx).await;
        }
        PaletteAction::ToggleFeature(feature) => {
            if feature.as_str() == "context_viz" {
                if matches!(
                    state.top_modal(),
                    Some(crate::ui::state::modal::Modal::ContextViz)
                ) {
                    state.pop_modal();
                } else {
                    state.open_context_viz();
                    state.context_breakdown = build_context_breakdown(state);
                }
            }
        }
        PaletteAction::SetOutputStyle(style) => {
            state.close_palette();
            let style_clone = style.clone();
            tokio::spawn(async move {
                if let Ok(mgr) = crate::core::config::settings_manager::SettingsManager::new() {
                    if let Ok(mut settings) = mgr.load_user_settings().await {
                        settings.output_style = Some(style_clone);
                        let _ = mgr.save_user_settings(&settings).await;
                    }
                }
            });
            crate::ui::app::logic::emit_status_text(state, 0, &format!("Output style: {}", style));
        }
        PaletteAction::ShowLogSelector => {
            use crate::ui::services::session_list::{self, Target};
            session_list::start(state, Target::Browser);
        }
        PaletteAction::ShowContextViz => {
            state.close_palette();
            state.open_context_viz();
            state.context_breakdown = build_context_breakdown(state);
        }
        PaletteAction::ToggleVimMode => {
            state.close_palette();
            state.vim_enabled = !state.vim_enabled;
            if state.vim_enabled {
                state.vim_state = crate::ui::vim::VimState::new();
            }
            crate::ui::app::logic::emit_status_text(
                state,
                0,
                &format!("Vim mode: {}", if state.vim_enabled { "ON" } else { "OFF" }),
            );
        }
        PaletteAction::ToggleMouseCapture => {
            state.close_palette();
            // 真的去改终端模式：转义序列直接写 stdout。失败要说真话，
            // 并且把 state 里的标志回滚 —— 否则下次启动会带着错误的初值。
            let want = !state.mouse_capture_enabled;
            match crate::ui::utils::term_recovery::set_mouse_capture(want) {
                Ok(()) => {
                    state.mouse_capture_enabled = want;
                    state.current_status_line = Some(if want {
                        "Mouse capture: ON (terminal text selection unavailable)".to_string()
                    } else {
                        "Mouse capture: OFF (terminal text selection restored; wheel = arrow keys)"
                            .to_string()
                    });
                }
                Err(e) => {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[MOUSE] toggle failed: {}",
                        e
                    ));
                    state.current_status_line = Some(format!("Mouse capture toggle failed: {e}"));
                }
            }
        }
        PaletteAction::ToggleUiVerbose => {
            state.close_palette();
            state.ui_verbose = !state.ui_verbose;
            state.rendered_cache.clear();
            crate::ui::app::logic::emit_status_text(
                state,
                0,
                &format!(
                    "Verbose UI: {}",
                    if state.ui_verbose { "ON" } else { "OFF" }
                ),
            );
        }
        PaletteAction::CreatePr => {
            state.close_palette();
            // Send a message to the agent to create a PR
            let msg = crate::core::i18n::t1("ui.pr.create_request").to_string();
            let message_id = state.next_message_id;
            state.next_message_id += 1;
            state.chat_history.push(crate::types::ChatEntry::new(
                crate::types::ChatEntryType::User,
                msg.clone(),
            ));
            let _ = agent_tx
                .send(crate::runtime::messages::AgentRequest::SendMessage {
                    message_id,
                    message: msg,
                })
                .await;
        }
        PaletteAction::ToggleColorblindMode => {
            state.close_palette();
            state.colorblind_mode = !state.colorblind_mode;
            crate::ui::app::logic::emit_status_text(
                state,
                0,
                &format!(
                    "{}: {}",
                    crate::core::i18n::t1("ui.status.colorblind"),
                    crate::core::i18n::t1(if state.colorblind_mode {
                        "ui.status.colorblind.on"
                    } else {
                        "ui.status.colorblind.off"
                    })
                ),
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod subagent_tests {
    use super::*;
    use crate::ui::state::palette::InputContext;

    fn fixture() -> ChatState {
        let mut state = ChatState::test_fixture();
        state.current_provider_id = Some("alpha".into());
        state.current_model = "parent-model".into();
        state.subagent_model_settings_provider_id = Some("alpha".into());
        state
            .subagent_model_settings
            .roles
            .insert("haiku".into(), "saved-small".into());
        state.open_palette(PaletteMode::SubagentModelRole {
            provider_id: "alpha".into(),
            role: "haiku".into(),
        });
        state.palette_history.push(PaletteMode::SubagentModels);
        state
    }

    async fn open_input(state: &mut ChatState, tx: &mpsc::Sender<AgentRequest>) {
        execute_palette_action(
            state,
            PaletteAction::InputSubagentModelRole {
                provider_id: "alpha".into(),
                role: "haiku".into(),
            },
            tx,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cancel_manual_mapping_keeps_settings_main_model_and_navigation() {
        let mut state = fixture();
        let original = state.subagent_model_settings.clone();
        let (tx, mut rx) = mpsc::channel(4);
        open_input(&mut state, &tx).await;
        assert_eq!(collect_modal_input(&state.modal_textarea), "saved-small");
        state.modal_textarea.insert_str("-edited");
        super::super::tool_approval::handle_input_modal(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &tx,
        )
        .await
        .unwrap();
        assert!(!state.is_input_modal_open());
        assert!(state.is_palette_open());
        assert!(state.input_context.is_none());
        assert_eq!(state.palette_history, vec![PaletteMode::SubagentModels]);
        assert_eq!(state.subagent_model_settings, original);
        assert_eq!(state.current_model, "parent-model");
        assert!(state.requested_runtime_settings.is_none());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn invalid_manual_mapping_retains_input_for_retry_without_runtime_message() {
        let mut state = fixture();
        let original = state.subagent_model_settings.clone();
        let (tx, mut rx) = mpsc::channel(4);
        open_input(&mut state, &tx).await;
        state.modal_textarea = tui_textarea::TextArea::default();
        for _ in 0..2 {
            super::super::tool_approval::handle_input_modal(
                &mut state,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &tx,
            )
            .await
            .unwrap();
            assert!(state.is_input_modal_open());
            assert!(matches!(&state.input_context,
                Some(InputContext::SubagentModelRole { provider_id, role })
                    if provider_id == "alpha" && role == "haiku"));
        }
        assert_eq!(state.subagent_model_settings, original);
        assert_eq!(state.current_model, "parent-model");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn provider_change_rejects_stale_mapping_and_default_actions() {
        let mut state = fixture();
        let original = state.subagent_model_settings.clone();
        let (tx, mut rx) = mpsc::channel(4);
        open_input(&mut state, &tx).await;
        state.current_provider_id = Some("beta".into());
        super::super::tool_approval::handle_input_modal(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &tx,
        )
        .await
        .unwrap();
        for action in [
            PaletteAction::SetSubagentModelDefault {
                provider_id: "alpha".into(),
                model: "opus".into(),
            },
            PaletteAction::SetSubagentModelRole {
                provider_id: "alpha".into(),
                role: "haiku".into(),
                model: None,
            },
        ] {
            execute_palette_action(&mut state, action, &tx)
                .await
                .unwrap();
        }
        assert!(state.is_input_modal_open());
        assert_eq!(state.subagent_model_settings, original);
        assert_eq!(state.current_model, "parent-model");
        assert_eq!(state.current_provider_id.as_deref(), Some("beta"));
        assert!(rx.try_recv().is_err());
    }
}

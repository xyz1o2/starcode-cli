//! 子代理模型设置：导航时加载，保存成功后才更新 UI，不通知主会话运行时。
use crate::core::agents::model_selection::{canonical_model_role, SubagentModelSettings};
use crate::core::config::settings_manager::SettingsManager;
use crate::core::i18n;
use crate::ui::state::{ChatState, PaletteMode};
use std::collections::HashMap;

pub(crate) enum SettingsEdit {
    Default(String),
    Role { role: String, model: Option<String> },
}

pub(crate) fn is_current_provider(state: &ChatState, provider_id: &str) -> bool {
    !provider_id.trim().is_empty() && state.current_provider_id.as_deref() == Some(provider_id)
}

/// 标尺仅表达用户配置的能力档位，不是实测能力、参数规模或价格。
pub(crate) fn role_label(role: &str) -> String {
    let (meter, key) = match canonical_model_role(role) {
        Some("light") => ("[#--]", "palette.subagent.tier.light"),
        Some("balanced") => ("[##-]", "palette.subagent.tier.balanced"),
        Some("powerful") => ("[###]", "palette.subagent.tier.powerful"),
        _ => return role.to_string(),
    };
    format!("{meter} {}", i18n::t1(key))
}

fn notify(state: &mut ChatState, key: &str) {
    let message = i18n::t1(key);
    state.subagent_model_notice = Some(message.clone());
    state.current_status_line = Some(message);
}

pub(crate) fn guard_provider(state: &mut ChatState, provider_id: &str) -> bool {
    if is_current_provider(state, provider_id) {
        return true;
    }
    notify(state, "palette.subagent.provider_required");
    false
}

/// 失败时保留原设置，但使缓存失效，避免把上一个 provider 的映射显示为当前值。
pub(crate) async fn load(state: &mut ChatState) -> bool {
    state.subagent_model_settings_provider_id = None;
    let Some(provider_id) = state
        .current_provider_id
        .clone()
        .filter(|id| !id.trim().is_empty())
    else {
        notify(state, "palette.subagent.provider_required");
        return false;
    };
    let result = async {
        let manager = SettingsManager::new()?;
        let settings = manager.load_user_settings().await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
            settings
                .subagent_models
                .as_ref()
                .and_then(|providers| providers.get(&provider_id))
                .cloned()
                .unwrap_or_default(),
        )
    }
    .await;
    match result {
        Ok(settings) => {
            state.subagent_model_settings = settings;
            state.subagent_model_settings_provider_id = Some(provider_id);
            state.subagent_model_notice = None;
            true
        }
        Err(_) => {
            notify(state, "palette.subagent.load_failed");
            false
        }
    }
}

/// Navigate、Back 与 Esc 共用入口；只有事件处理可读取磁盘。
pub(crate) async fn prepare_navigation(state: &mut ChatState, mode: &PaletteMode) -> bool {
    match mode {
        PaletteMode::SubagentModels => {
            load(state).await;
            true
        }
        PaletteMode::SubagentModelRole { provider_id, role } => {
            if !guard_provider(state, provider_id) || canonical_model_role(role).is_none() {
                return false;
            }
            load(state).await
        }
        _ => true,
    }
}

/// 纯设置变更：只改指定 provider 的指定字段，保留其它 provider 和未知角色。
fn apply_edit(
    providers: &mut Option<HashMap<String, SubagentModelSettings>>,
    provider_id: &str,
    edit: SettingsEdit,
) -> Option<SubagentModelSettings> {
    if provider_id.trim().is_empty() {
        return None;
    }
    let mut updated = providers
        .as_ref()
        .and_then(|entries| entries.get(provider_id))
        .cloned()
        .unwrap_or_default();
    match edit {
        SettingsEdit::Default(model) => {
            if !matches!(model.as_str(), "auto" | "inherit")
                && canonical_model_role(&model).is_none()
            {
                return None;
            }
            updated.default_model = canonical_model_role(&model).unwrap_or(&model).to_string();
        }
        SettingsEdit::Role { role, model } => {
            let role = canonical_model_role(&role)?;
            let model = model
                .as_deref()
                .map(SubagentModelSettings::validate_role_model)
                .transpose()
                .ok()?;
            // 清除同档旧别名，避免取消新绑定后旧配置又悄悄生效。
            updated
                .roles
                .retain(|key, _| canonical_model_role(key) != Some(role));
            if let Some(model) = model {
                updated.roles.insert(role.to_string(), model.to_string());
            }
        }
    }
    providers
        .get_or_insert_with(HashMap::new)
        .insert(provider_id.to_string(), updated.clone());
    Some(updated)
}

pub(crate) async fn save(state: &mut ChatState, provider_id: &str, edit: SettingsEdit) -> bool {
    // 页面/输入框打开后 provider 可能已变；旧动作绝不能重定向到新 provider。
    if !guard_provider(state, provider_id) {
        return false;
    }
    let result = async {
        let manager = SettingsManager::new()?;
        // 不用 UI 快照覆盖磁盘：角色页停留期间其它字段可能已被更新。
        let mut settings = manager.load_user_settings().await?;
        let updated = apply_edit(&mut settings.subagent_models, provider_id, edit)
            .ok_or("invalid subagent model setting")?;
        manager.save_user_settings(&settings).await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(updated)
    }
    .await;
    finish_save(state, provider_id, result)
}

fn finish_save(
    state: &mut ChatState,
    provider_id: &str,
    result: Result<SubagentModelSettings, Box<dyn std::error::Error + Send + Sync>>,
) -> bool {
    match result {
        Ok(updated) => {
            state.subagent_model_settings = updated;
            state.subagent_model_settings_provider_id = Some(provider_id.to_string());
            notify(state, "palette.subagent.saved");
            true
        }
        Err(_) => {
            // 不回显设置文件内容或底层错误，避免泄漏同文件中的凭据。
            notify(state, "palette.subagent.save_failed");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_only_target_provider_and_preserves_other_fields() {
        let mut providers = Some(HashMap::from([
            ("alpha".to_string(), SubagentModelSettings::default()),
            ("beta".to_string(), SubagentModelSettings::default()),
        ]));
        let beta = providers.as_ref().unwrap()["beta"].clone();
        let mapped = apply_edit(
            &mut providers,
            "alpha",
            SettingsEdit::Role {
                role: "haiku".into(),
                model: Some("  actual-small-model  ".into()),
            },
        )
        .unwrap();
        assert_eq!(mapped.roles["light"], "actual-small-model");
        assert_eq!(mapped.default_model, "auto");
        let fixed = apply_edit(
            &mut providers,
            "alpha",
            SettingsEdit::Default("haiku".into()),
        )
        .unwrap();
        assert_eq!(fixed.default_model, "light");
        assert_eq!(fixed.roles, mapped.roles);
        let cleared = apply_edit(
            &mut providers,
            "alpha",
            SettingsEdit::Role {
                role: "haiku".into(),
                model: None,
            },
        )
        .unwrap();
        assert!(cleared.role_model("light").is_none());
        assert_eq!(cleared.default_model, "light");
        assert_eq!(providers.as_ref().unwrap()["beta"], beta);
    }

    #[test]
    fn editing_a_tier_migrates_legacy_keys_and_clearing_removes_both_names() {
        let mut providers = Some(HashMap::from([(
            "alpha".into(),
            SubagentModelSettings {
                default_model: "haiku".into(),
                roles: HashMap::from([
                    ("haiku".into(), "legacy-small".into()),
                    ("light".into(), "new-small".into()),
                    ("sonnet".into(), "middle-model".into()),
                    ("custom-role".into(), "custom-model".into()),
                ]),
            },
        )]));
        let cleared = apply_edit(
            &mut providers,
            "alpha",
            SettingsEdit::Role {
                role: "light".into(),
                model: None,
            },
        )
        .unwrap();
        assert!(cleared.role_model("light").is_none());
        assert!(!cleared.roles.contains_key("haiku"));
        assert!(cleared.resolve(None, "parent").is_err());
        let updated = apply_edit(
            &mut providers,
            "alpha",
            SettingsEdit::Role {
                role: "haiku".into(),
                model: Some("light".into()),
            },
        )
        .unwrap();
        assert_eq!(updated.roles["light"], "light");
        assert!(!updated.roles.contains_key("haiku"));
        assert_eq!(updated.resolve(None, "parent").unwrap(), "light");
        assert_eq!(updated.role_model("balanced"), Some("middle-model"));
        assert_eq!(updated.roles["custom-role"], "custom-model");
        let before = providers.clone();
        assert!(apply_edit(
            &mut providers,
            "alpha",
            SettingsEdit::Role {
                role: "light".into(),
                model: Some("\n".into()),
            }
        )
        .is_none());
        assert_eq!(providers, before);
    }

    #[test]
    fn invalid_edits_do_not_mutate_settings() {
        let mut providers = None;
        for edit in [
            SettingsEdit::Default("unknown".into()),
            SettingsEdit::Role {
                role: "unknown".into(),
                model: Some("model".into()),
            },
            SettingsEdit::Role {
                role: "opus".into(),
                model: Some(" \n ".into()),
            },
        ] {
            assert!(apply_edit(&mut providers, "alpha", edit).is_none());
            assert!(providers.is_none());
        }
    }

    #[test]
    fn failed_save_preserves_state_and_success_commits_only_subagent_settings() {
        let mut state = ChatState::test_fixture();
        state.current_model = "parent-model".into();
        state.current_provider_id = Some("alpha".into());
        state.subagent_model_settings_provider_id = Some("alpha".into());
        let original = state.subagent_model_settings.clone();
        assert!(!finish_save(
            &mut state,
            "alpha",
            Err("simulated write failure".into())
        ));
        assert_eq!(state.subagent_model_settings, original);
        assert_eq!(
            state.subagent_model_settings_provider_id.as_deref(),
            Some("alpha")
        );
        assert!(state.subagent_model_notice.is_some());
        let updated = SubagentModelSettings {
            default_model: "opus".into(),
            roles: HashMap::from([("opus".into(), "actual-large-model".into())]),
        };
        assert!(finish_save(&mut state, "alpha", Ok(updated.clone())));
        assert_eq!(state.subagent_model_settings, updated);
        assert_eq!(state.current_model, "parent-model");
        assert_eq!(state.current_provider_id.as_deref(), Some("alpha"));
        assert!(state.requested_runtime_settings.is_none());
    }

    #[tokio::test]
    async fn missing_or_changed_provider_cannot_save_or_switch_main_model() {
        let mut state = ChatState::test_fixture();
        state.current_model = "parent-model".into();
        let original = state.subagent_model_settings.clone();
        assert!(!save(&mut state, "alpha", SettingsEdit::Default("opus".into())).await);
        state.current_provider_id = Some("beta".into());
        assert!(!save(&mut state, "alpha", SettingsEdit::Default("opus".into())).await);
        assert_eq!(state.subagent_model_settings, original);
        assert_eq!(state.current_model, "parent-model");
        assert_eq!(state.current_provider_id.as_deref(), Some("beta"));
        assert!(state.current_status_line.is_some());
        assert!(state.requested_runtime_settings.is_none());
    }
}

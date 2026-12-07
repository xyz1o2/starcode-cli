//! 子代理模型菜单：仅从已加载的 UI 状态构造条目，不读设置文件。
use crate::core::agents::model_selection::{canonical_model_role, MODEL_ROLES};
use crate::core::i18n;
use crate::ui::services::subagent_models::{is_current_provider, role_label};
use crate::ui::state::{ChatState, PaletteAction, PaletteItem, PaletteMode};
use std::collections::BTreeSet;

fn back() -> PaletteItem {
    PaletteItem {
        id: "back".into(),
        label: i18n::t1("palette.back.label"),
        description: i18n::t1("palette.back.desc.prev"),
        category: None,
        action: PaletteAction::Back,
    }
}

pub(super) fn entry(category: Option<String>) -> PaletteItem {
    PaletteItem {
        id: "subagent_models".into(),
        label: i18n::t1("palette.subagent.title"),
        description: i18n::t1("palette.subagent.description"),
        category,
        action: PaletteAction::Navigate(PaletteMode::SubagentModels),
    }
}

fn loaded_provider(state: &ChatState) -> Option<&str> {
    state
        .subagent_model_settings_provider_id
        .as_deref()
        .filter(|id| is_current_provider(state, id))
}

pub(super) fn settings_items(state: &ChatState) -> Vec<PaletteItem> {
    let mut items = vec![back()];
    let Some(provider_id) = loaded_provider(state) else {
        let has_provider = state
            .current_provider_id
            .as_ref()
            .is_some_and(|id| !id.trim().is_empty());
        items.push(PaletteItem {
            id: "subagent_provider_required".into(),
            label: i18n::t1(if has_provider {
                "palette.subagent.retry"
            } else {
                "palette.subagent.choose_provider"
            }),
            description: i18n::t1(if has_provider {
                "palette.subagent.load_failed"
            } else {
                "palette.subagent.provider_required"
            }),
            category: None,
            action: PaletteAction::Navigate(if has_provider {
                PaletteMode::SubagentModels
            } else {
                PaletteMode::Provider
            }),
        });
        return items;
    };
    let default_category = Some(format!(
        "{} · {}",
        i18n::t1("palette.subagent.default_strategy"),
        provider_id
    ));
    let current_policy = canonical_model_role(&state.subagent_model_settings.default_model)
        .unwrap_or(&state.subagent_model_settings.default_model);
    for model in ["auto", "inherit"].into_iter().chain(MODEL_ROLES) {
        let (label, description) = match model {
            "auto" => (
                i18n::t1("palette.subagent.auto"),
                i18n::t1("palette.subagent.auto_desc"),
            ),
            "inherit" => (
                i18n::t1("palette.subagent.inherit"),
                i18n::t1("palette.subagent.inherit_desc"),
            ),
            role => (
                format!(
                    "{} {}",
                    i18n::t1("palette.subagent.fixed"),
                    role_label(role)
                ),
                state
                    .subagent_model_settings
                    .role_model(role)
                    .map(|model| format!("-> {model}"))
                    .unwrap_or_else(|| i18n::t1("palette.subagent.unmapped")),
            ),
        };
        items.push(PaletteItem {
            id: format!("subagent_default_{model}"),
            label: if current_policy == model {
                format!("{label} *")
            } else {
                label
            },
            description: if current_policy == model {
                format!("{} · {}", i18n::t1("palette.subagent.current"), description)
            } else {
                description
            },
            category: default_category.clone(),
            action: PaletteAction::SetSubagentModelDefault {
                provider_id: provider_id.into(),
                model: model.into(),
            },
        });
    }
    for role in MODEL_ROLES {
        items.push(PaletteItem {
            id: format!("subagent_role_{role}"),
            // 模型 ID 放在主标签内，不因次要描述过长而被整体隐藏。
            label: format!(
                "{} -> {}",
                role_label(role),
                state
                    .subagent_model_settings
                    .role_model(role)
                    .map(str::to_string)
                    .unwrap_or_else(|| i18n::t1("palette.subagent.not_bound"))
            ),
            description: i18n::t1(match role {
                "light" => "palette.subagent.tier.light_desc",
                "balanced" => "palette.subagent.tier.balanced_desc",
                "powerful" => "palette.subagent.tier.powerful_desc",
                _ => unreachable!("MODEL_ROLES only contains the three capability tiers"),
            }),
            category: Some(i18n::t1("palette.subagent.role_mappings")),
            action: PaletteAction::Navigate(PaletteMode::SubagentModelRole {
                provider_id: provider_id.into(),
                role: role.into(),
            }),
        });
    }
    items
}

/// 列表项必须有当前 provider 的明确归属；当前模型与该 provider 已保存的映射
/// 自带归属，即使 API 列表暂时漏掉它们，也仍然可选。
fn candidates(state: &ChatState, provider_id: &str) -> Vec<String> {
    if !is_current_provider(state, provider_id) || loaded_provider(state) != Some(provider_id) {
        return Vec::new();
    }
    let mut models: BTreeSet<String> = state
        .available_models
        .iter()
        .filter(|model| {
            state.model_provider_map.get(*model).map(String::as_str) == Some(provider_id)
        })
        .cloned()
        .collect();
    models.insert(state.current_model.clone());
    models.extend(state.subagent_model_settings.roles.values().cloned());
    models.retain(|model| !model.trim().is_empty());
    models.into_iter().collect()
}

pub(super) fn role_items(state: &ChatState, provider_id: &str, role: &str) -> Vec<PaletteItem> {
    let Some(role) =
        canonical_model_role(role).filter(|_| loaded_provider(state) == Some(provider_id))
    else {
        return settings_items(state);
    };
    let current = state.subagent_model_settings.role_model(role);
    let mut items = vec![
        back(),
        PaletteItem {
            id: format!("subagent_role_input_{role}"),
            label: i18n::t1("palette.subagent.input"),
            description: i18n::t1("palette.subagent.input_desc"),
            category: None,
            action: PaletteAction::InputSubagentModelRole {
                provider_id: provider_id.into(),
                role: role.into(),
            },
        },
        PaletteItem {
            id: format!("subagent_role_clear_{role}"),
            label: i18n::t1("palette.subagent.clear"),
            description: i18n::t1("palette.subagent.clear_desc"),
            category: None,
            action: PaletteAction::SetSubagentModelRole {
                provider_id: provider_id.into(),
                role: role.into(),
                model: None,
            },
        },
    ];
    for model in candidates(state, provider_id) {
        items.push(PaletteItem {
            id: format!("subagent_role_{role}_{provider_id}_{model}"),
            label: model.clone(),
            description: if current == Some(model.as_str()) {
                i18n::t1("palette.subagent.current")
            } else {
                String::new()
            },
            category: Some(format!("{} · {provider_id}", role_label(role))),
            action: PaletteAction::SetSubagentModelRole {
                provider_id: provider_id.into(),
                role: role.into(),
                model: Some(model),
            },
        });
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> ChatState {
        let mut state = ChatState::test_fixture();
        state.current_provider_id = Some("alpha".into());
        state.subagent_model_settings_provider_id = Some("alpha".into());
        state.current_model = "parent-missing-from-list".into();
        state
    }

    #[test]
    fn candidates_filter_unknown_and_foreign_owners_but_keep_saved_models() {
        let mut state = fixture();
        state.available_models = ["alpha-model", "foreign", "unknown", "alpha-model"]
            .map(str::to_string)
            .to_vec();
        state.model_provider_map = [
            ("alpha-model".into(), "alpha".into()),
            ("foreign".into(), "beta".into()),
        ]
        .into();
        state
            .subagent_model_settings
            .roles
            .insert("haiku".into(), "saved-missing-from-list".into());
        assert_eq!(
            candidates(&state, "alpha"),
            [
                "alpha-model",
                "parent-missing-from-list",
                "saved-missing-from-list"
            ]
        );
        assert!(candidates(&state, "beta").is_empty());
        state.current_provider_id = None;
        assert!(candidates(&state, "alpha").is_empty());
    }

    #[test]
    fn policies_and_mappings_never_emit_main_model_actions() {
        let state = fixture();
        let items = settings_items(&state);
        let policies: Vec<_> = items
            .iter()
            .filter_map(|item| match &item.action {
                PaletteAction::SetSubagentModelDefault { provider_id, model } => {
                    assert_eq!(provider_id, "alpha");
                    Some(model.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            policies,
            ["auto", "inherit", "light", "balanced", "powerful"]
        );
        for role in MODEL_ROLES {
            assert!(items.iter().any(|item| matches!(
                &item.action,
                PaletteAction::Navigate(PaletteMode::SubagentModelRole { provider_id, role: r })
                    if provider_id == "alpha" && r == role
            )));
            let mappings = role_items(&state, "alpha", role);
            assert!(mappings.iter().any(|item| matches!(
                &item.action,
                PaletteAction::SetSubagentModelRole { provider_id, role: r, model: None }
                    if provider_id == "alpha" && r == role
            )));
            assert!(mappings
                .iter()
                .all(|item| !matches!(item.action, PaletteAction::SetModel { .. })));
        }
        assert_eq!(state.current_model, "parent-missing-from-list");
    }

    #[test]
    fn tier_rows_show_ascii_levels_and_models_without_legacy_role_names() {
        let mut state = fixture();
        state.subagent_model_settings.default_model = "haiku".into();
        state.subagent_model_settings.roles = [
            ("haiku".into(), "small-model".into()),
            ("balanced".into(), "middle-model".into()),
        ]
        .into();
        let items = settings_items(&state);
        for (role, meter, model) in [
            ("light", "[#--]", "small-model"),
            ("balanced", "[##-]", "middle-model"),
            ("powerful", "[###]", ""),
        ] {
            let item = items
                .iter()
                .find(|item| item.id == format!("subagent_role_{role}"))
                .unwrap();
            assert!(item.label.contains(meter));
            assert!(item.label.contains(" -> "));
            assert!(item.label.contains(model));
            assert!(!item.description.starts_with("palette."));
        }
        assert!(items
            .iter()
            .find(|item| item.id == "subagent_default_light")
            .unwrap()
            .label
            .ends_with(" *"));
        assert!(items.iter().all(|item| {
            ["haiku", "sonnet", "opus"]
                .iter()
                .all(|legacy| !item.label.contains(legacy))
        }));
        let mappings = role_items(&state, "alpha", "light");
        assert!(mappings.iter().any(|item| {
            item.label == "small-model" && item.description == i18n::t1("palette.subagent.current")
        }));
    }

    #[test]
    fn missing_or_stale_provider_settings_offer_no_save_actions() {
        let mut state = fixture();
        for provider in [None, Some("beta".into())] {
            state.current_provider_id = provider;
            assert!(settings_items(&state).iter().all(|item| !matches!(
                item.action,
                PaletteAction::SetSubagentModelDefault { .. }
                    | PaletteAction::SetSubagentModelRole { .. }
                    | PaletteAction::InputSubagentModelRole { .. }
            )));
        }
    }
}

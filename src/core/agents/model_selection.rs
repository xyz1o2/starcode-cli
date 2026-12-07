//! 子代理的模型角色只在当前 provider 内解析，不根据任务名或价格猜测模型。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const MODEL_ROLES: [&str; 3] = ["haiku", "sonnet", "opus"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubagentModelSettings {
    /// auto 由主模型在 Agent.model 中选择；未选择时继承父模型。
    /// 也可设为 inherit、角色名或当前 provider 的真实模型 ID。
    pub default_model: String,
    pub roles: HashMap<String, String>,
}

impl Default for SubagentModelSettings {
    fn default() -> Self {
        Self {
            default_model: "auto".to_string(),
            roles: HashMap::new(),
        }
    }
}

impl SubagentModelSettings {
    /// 每次派生读取当前 provider 的配置，UI 保存后无需重启或重建共享 runner。
    /// 不借用 active_provider_id：它可能与真实调用方的 provider 不同。
    pub async fn load_for_provider(provider_id: Option<&str>) -> Result<Self, String> {
        let Some(provider_id) = provider_id.filter(|id| !id.trim().is_empty()) else {
            return Ok(Self::default());
        };
        let manager = crate::core::config::settings_manager::SettingsManager::new()
            .map_err(|_| "Cannot open subagent model settings".to_string())?;
        let settings = manager.load_user_settings().await.map_err(|_| {
            "Cannot read subagent model settings; fix user settings before launching a subagent"
                .to_string()
        })?;
        Ok(settings
            .subagent_models
            .and_then(|mut providers| providers.remove(provider_id))
            .unwrap_or_default())
    }

    /// 角色映射值是终端真实 ID，不再解析为角色或策略关键字。
    pub fn validate_role_model(model: &str) -> Result<&str, String> {
        let model = model.trim();
        if model.is_empty() || model.chars().any(char::is_control) {
            return Err("Use a nonempty model ID without control characters".to_string());
        }
        Ok(model)
    }

    /// 调用级覆盖（已包含 custom agent 默认）> provider 默认策略 > 父模型。
    /// auto 不启动第二次 LLM 路由；选型由发起 Agent 调用的主模型负责。
    pub fn resolve(&self, requested: Option<&str>, parent_model: &str) -> Result<String, String> {
        let selection = requested
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(self.default_model.trim());
        if selection.is_empty()
            || selection.eq_ignore_ascii_case("auto")
            || selection.eq_ignore_ascii_case("inherit")
        {
            return Ok(parent_model.to_string());
        }
        if let Some(role) = MODEL_ROLES
            .iter()
            .find(|role| selection.eq_ignore_ascii_case(role))
        {
            let model = self.roles.get(*role).ok_or_else(|| {
                format!(
                    "Subagent model role '{role}' is not configured for the current provider. \
                     Configure it in the Subagent models panel, use a real model ID, or use inherit."
                )
            })?;
            return Self::validate_role_model(model).map(str::to_string);
        }
        Self::validate_role_model(selection).map(str::to_string)
    }

    /// 只把非敏感的模型映射告知主模型；不注入配置文件或其他 provider 信息。
    pub fn selection_hint(&self) -> String {
        let configured = MODEL_ROLES
            .iter()
            .filter_map(|role| self.roles.get(*role).map(|model| format!("{role}={model}")))
            .collect::<Vec<_>>();
        format!(
            "Subagent model selection (current provider only): default={}. Configured roles: {}. \
             In auto mode you decide Agent.model based on the delegated task: prefer configured \
             haiku for bounded lookups, sonnet for implementation/review, opus for difficult reasoning. \
             Use only configured roles, a known real model ID, or inherit; do not guess model IDs. \
             When the default is not auto, omit Agent.model to honor the user's fixed policy unless \
             the user explicitly requests an override. An omitted model uses the custom agent's \
             configured model first, then the default policy. Explicit inherit keeps the parent model. No role changes the provider or reduces context. \
             Delegate a focused prompt; do not fork the full conversation unless needed.",
            self.default_model,
            if configured.is_empty() {
                "none (omit model or use inherit)".to_string()
            } else {
                configured.join(", ")
            }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> SubagentModelSettings {
        SubagentModelSettings {
            default_model: "haiku".to_string(),
            roles: HashMap::from([
                ("haiku".to_string(), "small-model".to_string()),
                ("sonnet".to_string(), "balanced-model".to_string()),
            ]),
        }
    }

    #[test]
    fn automatic_selection_is_made_by_the_caller_not_a_type_heuristic() {
        let mut settings = settings();
        settings.default_model = "auto".to_string();
        assert_eq!(settings.resolve(None, "parent").unwrap(), "parent");
        assert_eq!(
            settings.resolve(Some("haiku"), "parent").unwrap(),
            "small-model"
        );
        assert!(settings.selection_hint().contains("haiku=small-model"));
        assert!(settings.selection_hint().contains("you decide Agent.model"));
    }

    #[test]
    fn explicit_model_or_inherit_wins_over_the_default() {
        let settings = settings();
        for (requested, expected) in [
            (None, "small-model"),
            (Some("sonnet"), "balanced-model"),
            (Some(" custom-model "), "custom-model"),
            (Some("INHERIT"), "parent"),
            (Some("auto"), "parent"),
            (Some(" HAIKU "), "small-model"),
        ] {
            assert_eq!(settings.resolve(requested, "parent").unwrap(), expected);
        }
    }

    #[test]
    fn unconfigured_roles_never_fall_back_to_an_expensive_model() {
        let settings = SubagentModelSettings::default();
        assert!(settings
            .resolve(Some("haiku"), "expensive")
            .unwrap_err()
            .contains("not configured"));
        assert_eq!(settings.resolve(None, "parent").unwrap(), "parent");
        assert_eq!(
            settings
                .resolve(Some("claude-haiku-4-5"), "parent")
                .unwrap(),
            "claude-haiku-4-5"
        );
    }

    #[test]
    fn mappings_are_terminal_model_ids_and_reject_empty_or_control_characters() {
        for value in ["", " ", "model\nname"] {
            assert!(
                SubagentModelSettings::validate_role_model(value).is_err(),
                "{value:?}"
            );
        }
        let mut settings = settings();
        for model_id in ["haiku", "SONNET", "opus", "inherit", "auto"] {
            settings.roles.insert("haiku".into(), model_id.into());
            assert_eq!(settings.resolve(None, "parent").unwrap(), model_id);
            assert_eq!(settings.resolve(Some("haiku"), "parent").unwrap(), model_id);
        }
    }

    #[tokio::test]
    async fn provider_settings_are_isolated_reloaded_and_fail_closed() {
        use crate::core::config::settings_manager::{set_test_user_settings_path, SettingsManager};
        struct ResetPath;
        impl Drop for ResetPath {
            fn drop(&mut self) {
                set_test_user_settings_path(None);
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        set_test_user_settings_path(Some(path.clone()));
        let _guard = ResetPath;
        let manager = SettingsManager::new().unwrap();
        let mut user = manager.load_user_settings().await.unwrap();
        user.active_provider_id = Some("other-provider".to_string());
        user.subagent_models = Some(HashMap::from([
            ("current-provider".to_string(), settings()),
            (
                "other-provider".to_string(),
                SubagentModelSettings {
                    default_model: "other-model".to_string(),
                    roles: HashMap::new(),
                },
            ),
        ]));
        manager.save_user_settings(&user).await.unwrap();
        let current = SubagentModelSettings::load_for_provider(Some("current-provider"))
            .await
            .unwrap();
        assert_eq!(current.resolve(None, "parent").unwrap(), "small-model");
        assert_eq!(
            SubagentModelSettings::load_for_provider(Some("unknown-provider"))
                .await
                .unwrap(),
            SubagentModelSettings::default()
        );
        assert_eq!(
            SubagentModelSettings::load_for_provider(None)
                .await
                .unwrap(),
            SubagentModelSettings::default()
        );
        user.subagent_models
            .as_mut()
            .unwrap()
            .get_mut("current-provider")
            .unwrap()
            .roles
            .insert("haiku".to_string(), "new-small-model".to_string());
        manager.save_user_settings(&user).await.unwrap();
        let reloaded = SubagentModelSettings::load_for_provider(Some("current-provider"))
            .await
            .unwrap();
        assert_eq!(reloaded.resolve(None, "parent").unwrap(), "new-small-model");
        // 错误里不回显可能含凭据的配置正文。
        tokio::fs::write(&path, "invalid settings with fake-sensitive-marker")
            .await
            .unwrap();
        let error = SubagentModelSettings::load_for_provider(Some("current-provider"))
            .await
            .unwrap_err();
        assert!(!error.contains("fake-sensitive-marker"));
    }

    #[test]
    fn legacy_and_partial_settings_default_to_auto() {
        let defaults: SubagentModelSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults, SubagentModelSettings::default());
        let value = serde_json::to_value(settings()).unwrap();
        assert_eq!(value["default_model"], "haiku");
    }
}

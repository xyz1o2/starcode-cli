use std::collections::HashSet;
use std::path::PathBuf;
use tokio::fs;

use crate::core::config::json_with_comments::parse_json_with_comments;
use crate::core::config::models::{ProviderConfig, ProviderSettings};
use crate::core::config::settings_manager::UserSettings;
use crate::core::config::storage::Storage;

pub struct ProviderStore {
    global_config_path: PathBuf,
    project_config_path: Option<PathBuf>,
    legacy_config_path: PathBuf,
}

fn normalize_optional_string(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn normalize_api_key(value: Option<String>) -> Option<String> {
    crate::core::config::providers::normalize_api_key_value(value)
}

fn normalize_model_name(value: Option<String>) -> Option<String> {
    normalize_optional_string(value)
}

/// 把任意文本压成一个能当配置 key 的 provider id：小写、非 `[a-z0-9_-]` 的字符
/// 折叠成单个 `-`、首尾不留 `-`。输入是空白时返回 `None`。
fn slugify(value: &str) -> Option<String> {
    let mut result = String::new();
    let mut prev_dash = true; // 开头的 `-` 要跳过，所以先当"上一个已经是 -"
    for ch in value.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            result.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            result.push('-');
            prev_dash = true;
        }
    }
    while result.ends_with('-') {
        result.pop();
    }
    if result.is_empty() {
        None
    } else {
        Some(result)
    }
}

/// 从 URL 里取出 `host[:port]`，再压成 slug。解析不出 host 就返回 `None`。
fn host_slug(url: &str) -> Option<String> {
    let rest = url
        .trim()
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(url.trim());
    // 去掉 path / query，只留 authority
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    slugify(authority)
}

/// 由名称（优先）或 base URL 的 host 派生 provider id。
///
/// 表单里用户只填一次名称，id 不再单独问。名称留空时退回 URL host，
/// 比如 `http://localhost:1234/v1` → `localhost-1234`。两者都没有就给个兜底。
pub fn derive_provider_id(name: &str, base_url: &str) -> String {
    slugify(name)
        .or_else(|| host_slug(base_url))
        .unwrap_or_else(|| "custom-provider".to_string())
}

/// 当前 Unix 秒，用作新 provider 的 `order`。时钟取不到就退回 0（老条目也是 0，
/// 排序时同级，顺序由 HashMap 迭代决定——只在取不到时间这种极端情况下发生）。
fn now_order() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

impl Default for ProviderStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderStore {
    pub fn new() -> Self {
        // Unified Config: Use user-settings.json instead of providers.json
        let global_config_path = Storage::global_star_dir().join("user-settings.json");

        // 项目覆盖只从归一化后的根目录读取，避免子目录里的 `.star` 抢占仓库配置。
        let project_config_path = std::env::current_dir().ok().and_then(|cwd| {
            let project_root = crate::core::utils::paths::resolve_project_root(&cwd);
            [
                crate::core::utils::paths::star_path(&project_root, "provider.jsonc"),
                crate::core::utils::paths::star_path(&project_root, "provider.json"),
                project_root
                    .join(crate::core::utils::paths::STARCODE_DIR)
                    .join("config.json"),
            ]
            .into_iter()
            .find(|path| path.exists())
        });

        Self {
            global_config_path,
            project_config_path,
            legacy_config_path: Storage::global_star_dir().join("providers.json"),
        }
    }

    /// 指定配置文件路径构造 store —— **只给测试用**。
    ///
    /// 端到端测试要真的走一遍「写配置 → 读配置 → 改候选集 → 再读」的完整
    /// 流程（`ProviderSettings` 上的纯函数测不到序列化那一层），但它不能碰
    /// 用户真实的 `~/.star/user-settings.json`，也不能靠改 `HOME` 来隔离 ——
    /// `set_var` 在多线程测试里会漏给同进程里的其它用例。
    ///
    /// 所以这里给一条显式的路径注入口子：测试写自己的临时目录，串行跑，
    /// 互不干扰，也不用动进程环境。
    #[cfg(test)]
    pub(crate) fn with_paths(
        global_config_path: std::path::PathBuf,
        project_config_path: Option<std::path::PathBuf>,
    ) -> Self {
        Self {
            legacy_config_path: global_config_path.with_file_name("providers.json"),
            global_config_path,
            project_config_path,
        }
    }

    pub async fn load(&self) -> Result<ProviderConfig, String> {
        let mut config = ProviderConfig::default();
        let legacy_path = &self.legacy_config_path;
        let mut loaded_from_user_settings = false;

        // 1. Load Global Config (from user-settings.json)
        if self.global_config_path.exists() {
            let content = fs::read_to_string(&self.global_config_path)
                .await
                .map_err(|e| format!("Failed to read global config: {}", e))?;

            // 旧版三个字段均为统一设置的子集；二次宽松解析会吞掉其它设置的类型错误。
            let user_settings = parse_json_with_comments::<UserSettings>(&content).map_err(|_| {
                format!("Failed to parse global config {}: invalid user-settings or provider config", self.global_config_path.display())
            })?;
            if let Some(providers) = user_settings.providers {
                config.providers = providers;
                loaded_from_user_settings = true;
            }
            config.active_provider_id = user_settings.active_provider_id;
            config.active_model = user_settings.active_model;
        }

        // 2. Migration: If no providers loaded from user-settings, try legacy providers.json
        if !loaded_from_user_settings && legacy_path.exists() {
            let content = fs::read_to_string(legacy_path).await.map_err(|e| {
                format!(
                    "Failed to read legacy provider config {}: {e}",
                    legacy_path.display()
                )
            })?;
            {
                let legacy_config =
                    parse_json_with_comments::<ProviderConfig>(&content).map_err(|_| {
                        format!(
                            "Failed to parse legacy provider config {}",
                            legacy_path.display()
                        )
                    })?;
                {
                    // Merge legacy config
                    config.providers = legacy_config.providers;
                    if config.active_provider_id.is_none() {
                        config.active_provider_id = legacy_config.active_provider_id;
                    }
                    if config.active_model.is_none() {
                        config.active_model = legacy_config.active_model;
                    }

                    // Auto-save to user-settings.json to complete migration
                    self.save(&config).await?;

                    // 新配置保存成功后才移走旧文件，失败时保留可恢复来源。
                    fs::rename(legacy_path, legacy_path.with_extension("json.bak"))
                        .await
                        .map_err(|e| {
                            format!(
                                "Failed to archive legacy provider config {}: {e}",
                                legacy_path.display()
                            )
                        })?;
                }
            }
        }

        // 3. Load and Merge Project Config (Overrides Global)
        if let Some(path) = &self.project_config_path {
            if path.exists() {
                let content = fs::read_to_string(path)
                    .await
                    .map_err(|e| format!("Failed to read project config: {}", e))?;

                let project_config =
                    parse_json_with_comments::<ProviderConfig>(&content).map_err(|_| {
                        format!("Failed to parse project provider config {}", path.display())
                    })?;
                {
                    // Merge active_provider_id
                    if let Some(id) = project_config.active_provider_id {
                        config.active_provider_id = Some(id);
                    }

                    // Merge active_model
                    if let Some(model) = project_config.active_model {
                        config.active_model = Some(model);
                    }

                    // Merge providers
                    for (id, settings) in project_config.providers {
                        let entry = config.providers.entry(id).or_insert(ProviderSettings {
                            api_key: None,
                            base_url: None,
                            selected_model: None,
                            default_model: None,
                            models: None,
                            name: None,
                            description: None,
                            r#type: None,
                            order: None,
                        });

                        if let Some(key) = settings.api_key {
                            entry.api_key = Some(key);
                        }
                        if let Some(url) = settings.base_url {
                            entry.base_url = Some(url);
                        }
                        if let Some(model) = settings.selected_model {
                            entry.selected_model = Some(model);
                        }
                        if let Some(models) = settings.models {
                            entry.models = Some(models);
                        }
                        if let Some(name) = settings.name {
                            entry.name = Some(name);
                        }
                        if let Some(desc) = settings.description {
                            entry.description = Some(desc);
                        }
                        if let Some(t) = settings.r#type {
                            entry.r#type = Some(t);
                        }
                    }
                }
            }
        }

        // Normalize active_provider_id if it doesn't match any known provider key.
        let mut needs_save = false;
        if let Some(active) = config.active_provider_id.clone() {
            let has_custom = config.providers.contains_key(&active);
            let has_builtin = crate::core::config::providers::get_provider_by_id(&active).is_some();
            if !has_custom && !has_builtin {
                if let Some(normalized) =
                    crate::core::config::providers::normalize_provider_id(&active)
                {
                    config.active_provider_id = Some(normalized);
                    needs_save = true;
                } else if let Some(key) = config
                    .providers
                    .keys()
                    .find(|k| k.eq_ignore_ascii_case(&active))
                {
                    config.active_provider_id = Some(key.clone());
                    needs_save = true;
                }
            }
        }
        // ── 一次性迁移：给老配置补 `default_model` ──
        //
        // `default_model` 是"候选列表的头"，`selected_model` 是"当前正在用的
        // 模型"。升级前这两个角色由同一个字段兼任，于是用户在 `/models` 面板里
        // 选了列表里的第二项，声明的默认模型就从候选列表里消失了（见
        // `ProviderSettings::default_model` 的注释）。
        //
        // 迁移把老配置里的 `selected_model` 抄一份进 `default_model`，抄完
        // 这个 provider 的列表头就**固定**下来，再也不跟着 `selected_model` 走。
        //
        // 判据是 `default_model` 为空 —— 迁移过一次之后它非空，就不会再跑。
        // 这里**不能**用"读取时回落"代替迁移：回落会让列表头继续跟着
        // `selected_model` 变，等于什么都没修。
        //
        // 迁移**只在内存里做，不落盘**：`load()` 是读操作，让它写文件会让
        // 任何一次"读一下配置"都变成"改一下配置"（连测试跑一遍都会动用户的
        // 配置文件）。真正需要落盘的是下一次写操作 —— 那时 `default_model`
        // 已经在内存里了，会被一起写下去。迁移是幂等的推导，漏写一次不影响
        // 正确性：下次 `load()` 还会再推导一遍。
        for settings in config.providers.values_mut() {
            if settings.default_model.is_none() {
                settings.default_model = normalize_model_name(settings.selected_model.clone());
            }
        }

        if needs_save {
            let _ = self.save(&config).await;
        }

        if let Some(active_provider_id) = config.active_provider_id.clone() {
            // 只给**升级前的老配置**补种一次。
            //
            // 判据必须包含 `models.is_none()`：单看 `selected_model` 为空的话，用户
            // 刚刚手动清空 Models 保存下来，同样是空的，紧接着 `set_active_provider()`
            // → `load()` 又把全局 `active_model` 抄回去 —— 清空操作被静默撤销，
            // 下次打开表单又是原来的模型名。表单保存时总会写出一个 `models` 键
            // （空 map 也算，见 `ProviderSettings::set_candidate_models_from_text`），
            // 所以"用户主动清空"不会被误判成"老配置"。
            let should_migrate_active_model = config
                .providers
                .get(&active_provider_id)
                .map(|settings| {
                    settings.models.is_none()
                        && normalize_model_name(settings.selected_model.clone()).is_none()
                })
                .unwrap_or(false);
            if should_migrate_active_model {
                if let Some(active_model) = normalize_model_name(config.active_model.clone()) {
                    let settings =
                        config
                            .providers
                            .entry(active_provider_id)
                            .or_insert(ProviderSettings {
                                api_key: None,
                                base_url: None,
                                selected_model: None,
                                default_model: None,
                                models: None,
                                name: None,
                                description: None,
                                r#type: None,
                                order: None,
                            });
                    settings.selected_model = Some(active_model.clone());
                    // 补种的同时给候选列表一个头 —— 老配置的列表头就是
                    // `selected_model`，不补的话候选列表会是空的。
                    if settings.default_model.is_none() {
                        settings.default_model = Some(active_model);
                    }
                    let _ = self.save(&config).await;
                }
            }
        }

        Ok(config)
    }

    pub async fn save(&self, config: &ProviderConfig) -> Result<(), String> {
        // We only save to global config (user-settings.json)

        // 1. Read existing UserSettings to preserve other fields
        let mut user_settings = if self.global_config_path.exists() {
            let content = fs::read_to_string(&self.global_config_path)
                .await
                .map_err(|e| format!("Failed to read global config: {}", e))?;
            parse_json_with_comments::<UserSettings>(&content).map_err(|_| {
                format!(
                    "Failed to parse global config {}: refusing to overwrite invalid settings",
                    self.global_config_path.display()
                )
            })?
        } else {
            // Default if not exists
            UserSettings {
                api_key: None,
                base_url: None,
                default_model: None,
                models: None,
                settings_version: Some(2),
                is_openai_compatible: Some(true),
                providers: None,
                active_provider_id: None,
                active_model: None,
                sandbox: None,
                ui_language: None,
                thinking_effort: None,
                output_style: None,
                context_window: None,
                file_filtering: None,
                env: None,
                poor_mode: None,
                proactive_suggestions: None,
                subagent_models: None,
            }
        };

        // 2. Update fields
        user_settings.providers = Some(config.providers.clone());
        user_settings.active_provider_id = config.active_provider_id.clone();
        user_settings.active_model = config.active_model.clone();

        // 3. Save
        let content = serde_json::to_string_pretty(&user_settings)
            .map_err(|e| format!("Failed to serialize user settings: {}", e))?;

        if let Some(parent) = self.global_config_path.parent() {
            fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("Failed to create config directory: {}", e))?;
        }

        fs::write(&self.global_config_path, content)
            .await
            .map_err(|e| format!("Failed to write user settings: {}", e))
    }

    pub async fn get_api_key(&self, provider_id: &str) -> Result<Option<String>, String> {
        let config = self.load().await?;
        Ok(normalize_api_key(
            config
                .providers
                .get(provider_id)
                .and_then(|p| p.api_key.clone()),
        ))
    }

    pub async fn get_base_url(&self, provider_id: &str) -> Result<Option<String>, String> {
        let config = self.load().await?;
        Ok(normalize_optional_string(
            config
                .providers
                .get(provider_id)
                .and_then(|p| p.base_url.clone()),
        ))
    }

    pub async fn set_api_key(&self, provider_id: &str, api_key: &str) -> Result<(), String> {
        let mut config = self.load().await?;
        let settings =
            config
                .providers
                .entry(provider_id.to_string())
                .or_insert(ProviderSettings {
                    api_key: None,
                    base_url: None,
                    selected_model: None,
                    default_model: None,
                    models: None,
                    name: None,
                    description: None,
                    r#type: None,
                    order: None,
                });
        settings.api_key = normalize_api_key(Some(api_key.to_string()));
        self.save(&config).await
    }

    pub async fn set_base_url(&self, provider_id: &str, base_url: &str) -> Result<(), String> {
        let mut config = self.load().await?;
        let settings =
            config
                .providers
                .entry(provider_id.to_string())
                .or_insert(ProviderSettings {
                    api_key: None,
                    base_url: None,
                    selected_model: None,
                    default_model: None,
                    models: None,
                    name: None,
                    description: None,
                    r#type: None,
                    order: None,
                });
        settings.base_url = normalize_optional_string(Some(base_url.to_string()));
        self.save(&config).await
    }

    pub async fn get_selected_model(&self, provider_id: &str) -> Result<Option<String>, String> {
        let config = self.load().await?;
        Ok(normalize_model_name(
            config
                .providers
                .get(provider_id)
                .and_then(|p| p.selected_model.clone()),
        ))
    }

    pub async fn set_selected_model(&self, provider_id: &str, model: &str) -> Result<(), String> {
        let mut config = self.load().await?;
        let settings =
            config
                .providers
                .entry(provider_id.to_string())
                .or_insert(ProviderSettings {
                    api_key: None,
                    base_url: None,
                    selected_model: None,
                    default_model: None,
                    models: None,
                    name: None,
                    description: None,
                    r#type: None,
                    order: None,
                });
        let normalized_model = normalize_model_name(Some(model.to_string()));
        settings.selected_model = normalized_model.clone();
        if config.active_provider_id.as_deref() == Some(provider_id) {
            config.active_model = normalized_model;
        }
        self.save(&config).await
    }

    pub async fn set_active_provider(&self, provider_id: &str) -> Result<(), String> {
        let mut config = self.load().await?;
        config.active_provider_id = Some(provider_id.to_string());
        config.active_model = config
            .providers
            .get(provider_id)
            .and_then(|provider| normalize_model_name(provider.selected_model.clone()));
        self.save(&config).await
    }

    pub async fn set_active_model(&self, model: &str) -> Result<(), String> {
        let mut config = self.load().await?;
        config.active_model = Some(model.to_string());
        if let Some(active_provider_id) = config.active_provider_id.clone() {
            let settings = config
                .providers
                .entry(active_provider_id)
                .or_insert(ProviderSettings {
                    api_key: None,
                    base_url: None,
                    selected_model: None,
                    default_model: None,
                    models: None,
                    name: None,
                    description: None,
                    r#type: None,
                    order: None,
                });
            // 同 `set_active_provider_and_model`：只改当前选中项，不动候选列表。
            // 老配置的 `default_model` 已由 `load()` 的一次性迁移补好。
            settings.selected_model = normalize_model_name(Some(model.to_string()));
        }
        self.save(&config).await
    }

    /// Combined: set both active provider and model in a single load+save cycle
    pub async fn set_active_provider_and_model(
        &self,
        provider_id: &str,
        model: &str,
    ) -> Result<(), String> {
        let mut config = self.load().await?;
        config.active_provider_id = Some(provider_id.to_string());
        config.active_model = Some(model.to_string());
        let settings =
            config
                .providers
                .entry(provider_id.to_string())
                .or_insert(ProviderSettings {
                    api_key: None,
                    base_url: None,
                    selected_model: None,
                    default_model: None,
                    models: None,
                    name: None,
                    description: None,
                    r#type: None,
                    order: None,
                });
        // 只改「当前选中项」，**不动** `default_model` / `models` ——
        // 候选列表是用户声明的，改一次当前选中不该把它改没了。
        //
        // 修复前这里写的是 `selected_model`，而 `selected_model` 同时兼任
        // 「候选列表首项」—— 于是用户在面板里选了第二项，首项（用户声明的默认
        // 模型）就从列表里消失，保存一次之后彻底丢失。
        //
        // 老配置没有 `default_model`：**上面那次 `load()` 已经迁移过了**
        // （见 `load()` 里的一次性迁移），所以这里不需要、也不应该再补种 ——
        // 那会把耦合又装回去。
        settings.selected_model = normalize_model_name(Some(model.to_string()));
        self.save(&config).await
    }

    pub async fn get_active_model(&self) -> Result<Option<String>, String> {
        let config = self.load().await?;
        if let Some(active_provider_id) = config.active_provider_id.as_deref() {
            return Ok(config
                .providers
                .get(active_provider_id)
                .and_then(|provider| normalize_model_name(provider.selected_model.clone())));
        }
        Ok(normalize_model_name(config.active_model))
    }

    pub async fn configured_provider_ids(&self) -> Result<Vec<String>, String> {
        let config = self.load().await?;
        let mut ids = Self::configured_provider_ids_from(&config);

        // 兼容层合成的 provider 不在 store 里，但采纳到配置时它确实可用，
        // 面板必须看得见 —— 否则「模型变量进了提供商」这件事在 UI 上等于没发生。
        //
        // 只加在**这个**入口，不加进 `configured_provider_ids_from`：那个纯函数
        // 是给单测盯着排序用的，让它去读 `~/.claude/settings.json` 就等于让用例
        // 依赖跑测试那台机器上装没装外部工具。
        let virtual_id = crate::core::config::providers::CLAUDE_CODE_PROVIDER_ID;
        if crate::core::config::providers::claude_code_profile_available()
            && !ids.iter().any(|id| id == virtual_id)
        {
            ids.insert(0, virtual_id.to_string());
        }

        Ok(ids)
    }

    /// 已经加载好的配置里，哪些 provider 算数、按什么顺序排。
    ///
    /// 抽成纯函数是为了能直接测排序：`load()` 的路径来自 `Storage::global_star_dir()`
    /// （进程级环境变量），测试去动它会串味，而顺序恰恰是这里最需要盯住的行为。
    pub fn configured_provider_ids_from(config: &ProviderConfig) -> Vec<String> {
        let active_provider_id = config.active_provider_id.as_deref();

        let builtin_ids: HashSet<&str> = crate::core::config::providers::ALL_PROVIDERS
            .iter()
            .map(|p| p.id)
            .collect();

        let is_configured = |id: &str, settings: Option<&ProviderSettings>| {
            crate::core::config::providers::provider_is_configured(id, settings, active_provider_id)
        };

        // 自定义 provider：order 降序（新的在前，老条目 None 当 0 垫底）。
        // 调用方（provider 面板）把整段自定义 provider 放在内置之前，所以"刚加的"
        // 一定排在列表最上面。
        //
        // order 相同时必须再按 id 兜一次底：`config.providers` 是 HashMap，迭代
        // 顺序不确定，`sort_by` 又是稳定排序，所以只按 order 排的话，同 order 的
        // 那批 provider 每次读盘都会换一个顺序 —— 面板上的 provider 列表会自己
        // 跳位。这个列表在每次刷模型时都会重发，跳位会变得非常显眼。
        // 自定义 provider：**只要配置里有这一项就列出来**，哪怕它"没配全"。
        //
        // 以前这里按 `is_configured` 过滤，而对自定义 provider 那个判据是
        // `has_api_key || has_base_url || is_active`。于是"两项都被清空"的 provider
        // 会从面板里彻底消失 —— 但它的配置项还在 `user-settings.json` 里、磁盘缓存
        // 桶也还在，于是模型面板照端不误（端出几十个 `Provider: <僵尸>` 的模型）。
        // **看不见、删不掉、还在往列表里喂数据**，用户只能去手改 JSON。
        //
        // 可见即可删。面板那一侧会根据 `provider_has_usable_credentials` 标出
        // "未配置密钥"，两者配合就不会再产生这种死角。
        let mut custom: Vec<(u64, String)> = config
            .providers
            .iter()
            .filter(|(id, _)| !builtin_ids.contains(id.as_str()))
            .map(|(id, settings)| (settings.order.unwrap_or(0), id.clone()))
            .collect();
        custom.sort_by(|(a, a_id), (b, b_id)| b.cmp(a).then_with(|| a_id.cmp(b_id)));

        // 内置 provider 按声明顺序排，顺序稳定、可预测
        let builtin: Vec<String> = crate::core::config::providers::ALL_PROVIDERS
            .iter()
            .map(|p| p.id.to_string())
            .filter(|id| is_configured(id, config.providers.get(id.as_str())))
            .collect();

        // 两段按是否内置分过桶，不会重叠
        custom
            .into_iter()
            .map(|(_, id)| id)
            .chain(builtin)
            .collect()
    }

    /// 解决 id 冲突：和内置 id 或已存在的自定义 key 撞了就追加 `-2` / `-3` ……
    pub async fn resolve_unique_provider_id(&self, base_id: &str) -> Result<String, String> {
        let config = self.load().await?;
        Ok(resolve_provider_id_conflicts(base_id, &config))
    }

    /// 一次 load+save 写完一个自定义 provider 的全部字段。
    ///
    /// 取代以前散在 UI 代码里的 set_base_url / set_api_key / load-entry-save 三段式：
    /// 那种写法要读写配置三四遍，而且 `order`（新 provider 置顶用的）没法在
    /// 分散的几次调用里原子地塞进去。
    pub async fn add_custom_provider(
        &self,
        provider_id: &str,
        name: Option<&str>,
        provider_type: &str,
        base_url: Option<&str>,
        api_key: Option<&str>,
        default_model: Option<&str>,
    ) -> Result<(), String> {
        let mut config = self.load().await?;
        let settings =
            config
                .providers
                .entry(provider_id.to_string())
                .or_insert(ProviderSettings {
                    api_key: None,
                    base_url: None,
                    selected_model: None,
                    default_model: None,
                    models: None,
                    name: None,
                    description: None,
                    r#type: None,
                    order: None,
                });

        settings.name = normalize_optional_string(name.map(str::to_string));
        settings.r#type = Some(provider_type.to_string());
        settings.base_url = normalize_optional_string(base_url.map(str::to_string));
        settings.api_key = normalize_api_key(api_key.map(str::to_string));
        // 这一步写的是**候选列表的头**（`default_model`），不是"当前选中项"
        // （`selected_model`）。后者由 `set_candidate_models` 一并落盘 ——
        // 用户在 `/models` 面板里选的模型不该被"编辑 provider"这个动作改掉。
        settings.default_model = normalize_model_name(default_model.map(str::to_string));
        // 只有在还没有 order 的情况下打时间戳：重新配置一个已存在的 provider
        // 不该改变它在列表里的位置。
        if settings.order.is_none() {
            settings.order = Some(now_order());
        }

        self.save(&config).await
    }

    /// 把表单里那串模型名写进 `selected_model` + `models`。
    ///
    /// 单独一个方法而不是给 `add_custom_provider` 加参数：那个方法对
    /// `selected_model` 是**整体覆盖**（`normalize_model_name(None)` 会清空），
    /// 而多模型场景需要在写默认项的同时保留 `models` 里手写的
    /// `context_window` / `alias`。两件事混在一个方法里迟早互相踩。
    ///
    /// provider 不存在时返回 `Ok(false)` 而不是报错 —— 那是调用方的顺序问题
    /// （应该先 `add_custom_provider`），不该变成一条吓人的错误信息。
    pub async fn set_candidate_models(
        &self,
        provider_id: &str,
        model_text: &str,
    ) -> Result<bool, String> {
        let mut config = self.load().await?;
        let Some(settings) = config.providers.get_mut(provider_id) else {
            return Ok(false);
        };
        settings.set_candidate_models_from_text(model_text);
        self.save(&config).await.map(|()| true)
    }

    /// provider 声明的候选模型（见 `ProviderSettings::candidate_models`）。
    pub async fn candidate_models(&self, provider_id: &str) -> Result<Vec<String>, String> {
        let config = self.load().await?;
        Ok(config
            .providers
            .get(provider_id)
            .map(|settings| settings.candidate_models())
            .unwrap_or_default())
    }
}

/// `resolve_unique_provider_id` 的纯函数部分，方便单测（不用碰磁盘）。
fn resolve_provider_id_conflicts(base_id: &str, config: &ProviderConfig) -> String {
    let taken = |id: &str| {
        crate::core::config::providers::get_provider_by_id(id).is_some()
            || config.providers.contains_key(id)
    };

    if !taken(base_id) {
        return base_id.to_string();
    }

    for suffix in 2..u64::MAX {
        let candidate = format!("{}-{}", base_id, suffix);
        if !taken(&candidate) {
            return candidate;
        }
    }

    // 几亿个 id 都撞了——实际到不了这里，但函数必须有个终点
    format!("{}-conflict", base_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::models::ProviderConfig;

    #[tokio::test]
    async fn malformed_configs_report_paths_without_content_and_are_not_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let global = root.path().join("user-settings.json");
        let project = root.path().join("project.jsonc");
        let store = ProviderStore::with_paths(global.clone(), Some(project.clone()));
        assert!(store.load().await.unwrap().providers.is_empty());
        let malformed = r#"{"api_key":"private-test-marker", broken}"#;
        fs::write(&global, malformed).await.unwrap();
        let error = store.load().await.unwrap_err();
        assert!(error.contains(&global.display().to_string()));
        assert!(!error.contains("private-test-marker"));
        assert!(store.save(&ProviderConfig::default()).await.is_err());
        assert_eq!(fs::read_to_string(&global).await.unwrap(), malformed);
        fs::write(&global, "{\"providers\":{}}").await.unwrap();
        fs::write(&project, malformed).await.unwrap();
        let error = store.load().await.unwrap_err();
        assert!(error.contains(&project.display().to_string()));
        assert!(!error.contains("private-test-marker"));
        fs::remove_file(&project).await.unwrap();
        fs::write(&store.legacy_config_path, malformed)
            .await
            .unwrap();
        // providers 已在新格式中声明时，不读取过期旧文件。
        assert!(store.load().await.is_ok());
        fs::remove_file(&global).await.unwrap();
        let error = store.load().await.unwrap_err();
        assert!(error.contains("legacy provider config"));
        assert!(!error.contains("private-test-marker"));
        assert_eq!(
            fs::read_to_string(&store.legacy_config_path).await.unwrap(),
            malformed
        );
        fs::remove_file(&store.legacy_config_path).await.unwrap();
        fs::create_dir(&global).await.unwrap();
        assert!(store
            .load()
            .await
            .unwrap_err()
            .contains("Failed to read global config"));
    }

    #[tokio::test]
    async fn invalid_settings_types_cannot_fall_back_to_empty_provider_config() {
        let root = tempfile::tempdir().unwrap();
        let global = root.path().join("user-settings.json");
        let store = ProviderStore::with_paths(global.clone(), None);
        for content in [
            r#"{"api_key":17}"#,
            r#"{"context_window":"invalid"}"#,
            r#"{"providers":{},"env":{"SECRET":"private-test-marker"},"poor_mode":123}"#,
        ] {
            fs::write(&global, content).await.unwrap();
            let error = store.load().await.unwrap_err();
            assert!(error.contains(&global.display().to_string()));
            assert!(!error.contains("private-test-marker"));
            assert!(store
                .resolve_unique_provider_id("new-provider")
                .await
                .is_err());
            assert!(store.save(&ProviderConfig::default()).await.is_err());
            assert_eq!(fs::read_to_string(&global).await.unwrap(), content);
        }
        fs::write(
            &global,
            r#"{"providers":{},"activeProviderId":"openai","activeModel":"legacy-model"}"#,
        )
        .await
        .unwrap();
        let loaded = store.load().await.unwrap();
        assert_eq!(loaded.active_provider_id.as_deref(), Some("openai"));
        assert_eq!(loaded.active_model.as_deref(), Some("legacy-model"));
    }

    #[tokio::test]
    async fn jsonc_and_legacy_provider_configs_still_load() {
        let root = tempfile::tempdir().unwrap();
        let global = root.path().join("user-settings.json");
        let project = root.path().join("project.jsonc");
        let store = ProviderStore::with_paths(global.clone(), Some(project.clone()));
        fs::write(
            &global,
            "// settings\n{\"providers\":{},\"active_model\":\"global\"}",
        )
        .await
        .unwrap();
        fs::write(&project, "/* override */ {\"active_model\":\"project\"}")
            .await
            .unwrap();
        assert_eq!(
            store.load().await.unwrap().active_model.as_deref(),
            Some("project")
        );
        fs::remove_file(&global).await.unwrap();
        fs::remove_file(&project).await.unwrap();
        fs::write(
            &store.legacy_config_path,
            "{\"providers\":{},\"active_model\":\"legacy\"}",
        )
        .await
        .unwrap();
        assert_eq!(
            store.load().await.unwrap().active_model.as_deref(),
            Some("legacy")
        );
    }

    /// RAII guard 复用 providers.rs 的 [`crate::core::config::providers::
    /// ScopedApiKeyEnvRemoval`]：`configured_provider_ids_from` 会把「内建**且
    /// 已配置**」的 provider 附加到列表尾部，而"已配置"可以由
    /// `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` 等真实环境变量成立（产品功能）。
    /// 开发机上这些变量经常设着 —— 断言列表内容必然失败（left 里多出
    /// anthropic/openai）。测试要"这台机器没配过内建 provider"的前提，只能造。
    use crate::core::config::providers::ScopedApiKeyEnvRemoval;

    /// 回归：`configured_provider_ids` 必须在多次调用之间给出**完全相同**的顺序。
    ///
    /// `config.providers` 是 HashMap，同 `order` 的那批 provider 的迭代顺序随机；
    /// 而 `sort_by` 是稳定排序，只按 order 排就等于把随机顺序原样透出来。UI 每次
    /// 刷模型列表都会重发这个列表（provider 名单必须和刚扇出来的模型列表看到同一份
    /// 配置），顺序一抖，面板上的 provider 就会自己跳位。
    #[test]
    fn configured_provider_ids_are_stable_across_repeated_reads() {
        // 摘掉真实的 key 环境变量：否则内建的 anthropic/openai 会因 env 凭证
        // 被判"已配置"、附加进列表尾部，断言必然失败（见 guard 注释）。
        let _env = ScopedApiKeyEnvRemoval::new(&[
            "anthropic".to_string(),
            "claude-code".to_string(),
            "openai".to_string(),
        ]);
        // 三个 provider 同一个 order —— 正好落在"必须靠 id 兜底"的那一档。
        let mut providers = std::collections::HashMap::new();
        for id in ["zeta", "alpha", "mid"] {
            providers.insert(
                id.to_string(),
                ProviderSettings {
                    order: Some(1),
                    api_key: Some("k".to_string()),
                    base_url: Some("http://127.0.0.1:9/v1".to_string()),
                    r#type: Some("openai-compatible".to_string()),
                    ..Default::default()
                },
            );
        }
        let mut config = ProviderConfig::default();
        config.providers = providers;

        let first = ProviderStore::configured_provider_ids_from(&config);
        for _ in 0..8 {
            assert_eq!(
                ProviderStore::configured_provider_ids_from(&config),
                first,
                "同一份配置反复读取必须给出同一个顺序"
            );
        }
        // 而且同 order 时必须按 id 升序，不能是随便什么顺序。
        assert_eq!(
            first,
            vec!["alpha", "mid", "zeta"],
            "order 相同时应按 id 升序兜底"
        );
    }

    /// 回归：刚加的 provider 必须排在最前（`order` 更大），不能被 id 兜底打乱。
    #[test]
    fn a_newer_provider_still_outranks_the_older_ones() {
        // 同上：摘掉内建 provider 的 env 凭证，避免它们被附加进列表尾部。
        let _env = ScopedApiKeyEnvRemoval::new(&[
            "anthropic".to_string(),
            "claude-code".to_string(),
            "openai".to_string(),
        ]);
        let mut providers = std::collections::HashMap::new();
        for (id, order) in [("alpha", 1), ("zeta", 2), ("mid", 1)] {
            providers.insert(
                id.to_string(),
                ProviderSettings {
                    order: Some(order),
                    api_key: Some("k".to_string()),
                    base_url: Some("http://127.0.0.1:9/v1".to_string()),
                    r#type: Some("openai-compatible".to_string()),
                    ..Default::default()
                },
            );
        }
        let mut config = ProviderConfig::default();
        config.providers = providers;

        assert_eq!(
            ProviderStore::configured_provider_ids_from(&config),
            vec!["zeta", "alpha", "mid"],
            "order 降序优先于 id 升序"
        );
    }

    #[test]
    fn derive_id_prefers_the_name() {
        assert_eq!(derive_provider_id("My LM Studio", ""), "my-lm-studio");
        assert_eq!(derive_provider_id("work-api", ""), "work-api");
    }

    #[test]
    fn derive_id_falls_back_to_url_host() {
        // 没有名称时从 URL 取 host[:port]，path/query 不要
        assert_eq!(
            derive_provider_id("", "http://localhost:1234/v1"),
            "localhost-1234"
        );
        assert_eq!(
            derive_provider_id("", "https://api.example.com/chat/completions"),
            "api-example-com"
        );
        assert_eq!(
            derive_provider_id("   ", "https://gateway.io/?x=1"),
            "gateway-io"
        );
    }

    #[test]
    fn derive_id_collapses_junk_characters() {
        // 非 [a-z0-9_-] 折叠成单个 -，首尾不留 -
        assert_eq!(derive_provider_id("My!!!Provider###", ""), "my-provider");
        assert_eq!(derive_provider_id("---weird---", ""), "weird");
        assert_eq!(derive_provider_id("provider_2", ""), "provider_2");
    }

    #[test]
    fn derive_id_has_a_last_resort() {
        assert_eq!(derive_provider_id("", ""), "custom-provider");
    }

    #[test]
    fn conflict_with_builtin_gets_a_suffix() {
        // anthropic 是内置 id，得换个名字
        let config = ProviderConfig::default();
        let resolved = resolve_provider_id_conflicts("anthropic", &config);
        assert_eq!(resolved, "anthropic-2");
    }

    #[test]
    fn conflict_with_existing_custom_gets_next_free_suffix() {
        let mut config = ProviderConfig::default();
        config
            .providers
            .insert("work-api".to_string(), ProviderSettings::default());
        config
            .providers
            .insert("work-api-2".to_string(), ProviderSettings::default());

        assert_eq!(
            resolve_provider_id_conflicts("work-api", &config),
            "work-api-3"
        );
        // 没冲突时原样返回
        assert_eq!(
            resolve_provider_id_conflicts("other-api", &config),
            "other-api"
        );
    }

    #[test]
    fn empty_config_resolves_any_fresh_id() {
        let config = ProviderConfig::default();
        assert_eq!(
            resolve_provider_id_conflicts("fresh-id", &config),
            "fresh-id"
        );
    }

    // ---- 端到端：候选列表 vs 当前选中项（走真实磁盘）----

    /// 迁移的结果必须在下一次**写操作**时落到磁盘。
    ///
    /// `load()` 是读操作，不该写用户的文件；但迁移的结果不能只活在内存里 ——
    /// 否则下次启动又是老配置，列表头又变回 `selected_model`。所以：读的时候
    /// 只在内存里推导，写的时候顺手带出去。
    #[tokio::test]
    async fn the_default_model_migration_lands_on_the_next_write() {
        let dir = std::env::temp_dir().join(format!("star-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("user-settings.json");

        // 写一份**老配置**：没有 default_model
        let legacy = serde_json::json!({
            "providers": {
                "e2e": {
                    "api_key": "k",
                    "base_url": "http://x/v1",
                    "selected_model": "alpha",
                    "models": {},
                    "name": "e2e",
                    "type": "openai-compatible"
                }
            },
            "active_provider_id": "e2e",
            "active_model": "alpha"
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&legacy).unwrap()).expect("write legacy");

        let store = ProviderStore::with_paths(path.clone(), None);

        // 读 —— 不该写盘
        let loaded = store.load().await.expect("load");
        assert_eq!(
            loaded.providers["e2e"].default_model.as_deref(),
            Some("alpha"),
            "读的时候应当已经在内存里推导出列表头"
        );
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            !on_disk.contains("default_model"),
            "load() 是读操作，不该改用户的文件"
        );

        // 写 —— 迁移的结果要跟着落盘
        store
            .set_active_provider_and_model("e2e", "beta")
            .await
            .expect("write");
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(
            after.contains("default_model"),
            "下一次写操作必须把迁移结果落盘: {after}"
        );
        let reloaded: ProviderConfig = serde_json::from_str(&after).expect("config parses back");
        assert_eq!(
            reloaded.providers["e2e"].default_model.as_deref(),
            Some("alpha"),
            "落盘后列表头仍是 alpha —— 当前选中项改了，列表头不该跟着改"
        );
        assert_eq!(
            reloaded.providers["e2e"].selected_model.as_deref(),
            Some("beta"),
            "当前选中项确实改了"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 端到端复现用户报告的场景，全程走真实文件：
    ///
    /// 1. 只配 url + apikey，不配模型；
    /// 2. 在 `/models` 面板里选了 provider 的一个模型（写入 `selected_model`）；
    /// 3. 打开编辑 provider —— Model 字段必须显示这个模型，**不能变成"默认的"**；
    /// 4. 原样保存 —— 候选集不能被这次编辑弄丢。
    ///
    /// 修复前第 3 步会显示成别的（`selected_model` 一度兼任"候选列表首项"，
    /// 而 `models` 里存的又是"除首项之外"，两头对不上）。
    #[tokio::test]
    async fn editing_a_provider_keeps_the_model_the_user_picked() {
        let dir = std::env::temp_dir().join(format!("star-provider-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("user-settings.json");

        let store = ProviderStore::with_paths(path.clone(), None);

        // 1. 只配 url + apikey
        store
            .add_custom_provider(
                "e2e",
                Some("E2E"),
                "openai-compatible",
                Some("http://x/v1"),
                Some("k"),
                None,
            )
            .await
            .expect("provider created");

        // 2. 在模型面板里选了一个模型
        store
            .set_active_provider_and_model("e2e", "alpha")
            .await
            .expect("model selected");

        // 3. 打开编辑表单 —— Model 字段显示的就是用户选的那个
        let settings = store
            .load()
            .await
            .expect("load")
            .providers
            .get("e2e")
            .cloned()
            .expect("provider exists");
        let candidates = settings.candidate_models();
        assert_eq!(
            candidates,
            vec!["alpha".to_string()],
            "编辑表单必须显示用户选中的模型，而不是某个默认值"
        );

        // 4. 原样保存 —— 候选集与当前选中都不该变
        let text = candidates.join(", ");
        store
            .set_candidate_models("e2e", &text)
            .await
            .expect("save models");

        let after = store
            .load()
            .await
            .expect("load")
            .providers
            .get("e2e")
            .cloned()
            .expect("provider exists");
        assert_eq!(
            after.candidate_models(),
            vec!["alpha".to_string()],
            "编辑保存之后候选集必须原样还在"
        );
        // 关键：候选列表头必须仍然是 alpha —— 它既是列表的头，也是当前选中项。
        // 修复前 `selected_model` 兼任两个角色，面板里选中别的模型之后，
        // 列表头就被改写掉了。
        assert_eq!(
            after.default_model.as_deref(),
            Some("alpha"),
            "候选列表的头必须独立于当前选中项"
        );
        assert_eq!(
            after.selected_model.as_deref(),
            Some("alpha"),
            "编辑保存不该改掉当前选中的模型"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 候选列表里有多个模型时，在面板里选了其中一个，**其余的必须还在列表里**。
    ///
    /// 这是用户报告的"编辑 provider 时它把我选中的回显示成默认的了"的另一半 ——
    /// 修复前，首项会在面板选中动作之后从候选列表里消失。
    #[tokio::test]
    async fn picking_one_candidate_does_not_erase_the_others() {
        let dir = std::env::temp_dir().join(format!("star-provider-e2e2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("user-settings.json");

        let store = ProviderStore::with_paths(path.clone(), None);
        store
            .add_custom_provider(
                "e2e",
                Some("E2E"),
                "openai-compatible",
                Some("http://x/v1"),
                Some("k"),
                None,
            )
            .await
            .expect("provider created");
        // 表单里写了两个候选
        store
            .set_candidate_models("e2e", "zeta, alpha")
            .await
            .expect("candidates saved");

        // 面板里选了第二个
        store
            .set_active_provider_and_model("e2e", "alpha")
            .await
            .expect("model selected");

        let settings = store
            .load()
            .await
            .expect("load")
            .providers
            .get("e2e")
            .cloned()
            .expect("provider exists");
        assert_eq!(
            settings.candidate_models(),
            vec!["zeta".to_string(), "alpha".to_string()],
            "面板里选了其中一个之后，其余候选必须还在"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

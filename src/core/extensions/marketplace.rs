/// 扩展市场：只从外部提供的本地索引浏览、搜索和安装扩展，不捆绑默认清单。
/// 同步读取无效或缺失索引时返回空目录；异步安装通过 Git 或 MCP 配置写入完成，
/// 失败以 Result 返回。用户已配置的 MCP 由独立配置发现链路管理，不是市场项目。
///
/// # 索引格式
///
/// 市场索引使用 JSON 描述可安装的外部扩展：
///
/// ```json
/// {
///   "version": 1,
///   "updated_at": "2024-01-01T00:00:00Z",
///   "entries": [
///     {
///       "name": "analyzer",
///       "version": "1.0.0",
///       "description": "Code analysis skill",
///       "type": "skill",
///       "source": "https://github.com/starcode-ai/skills/analyzer",
///       "tags": ["code-analysis"],
///       "downloads": 1000,
///       "stars": 50
///     }
///   ]
/// }
/// ```
use super::registry::ExtensionRegistryManager;
use super::types::*;
use std::path::{Path, PathBuf};

pub struct Marketplace {
    registry: ExtensionRegistryManager,
    index_path: PathBuf,
}

impl Default for Marketplace {
    fn default() -> Self {
        Self::new()
    }
}

impl Marketplace {
    pub fn new() -> Self {
        let marketplace_dir = ExtensionRegistryManager::marketplace_dir();
        Self::with_roots(
            &ExtensionRegistryManager::global_extensions_dir(),
            &marketplace_dir,
        )
    }

    /// 显式指定两个根目录：`extensions_dir` 是安装落点，`marketplace_dir`
    /// 放索引与下载包。单测靠它把安装动作关进临时目录。
    pub fn with_roots(extensions_dir: &Path, marketplace_dir: &Path) -> Self {
        Self {
            registry: ExtensionRegistryManager::with_root(extensions_dir),
            index_path: marketplace_dir.join("index.json"),
        }
    }

    /// 读取外部缓存索引；无有效索引时返回空目录，不产生网络或磁盘写入。
    pub fn load_index(&self) -> MarketplaceIndex {
        // Try to load from cache
        if self.index_path.exists() {
            if let Ok(content) = std::fs::read_to_string(&self.index_path) {
                if let Ok(mut index) = serde_json::from_str::<MarketplaceIndex>(&content) {
                    // 旧缓存仍可能包含已退役的内置模板；只过滤展示，不改写缓存或已安装文件。
                    index.entries.retain(|entry| {
                        entry.extension_type != ExtensionType::Skill
                            || !entry.source.starts_with("builtin:")
                    });
                    return index;
                }
            }
        }

        // 市场只展示外部索引，不把推荐清单或用户配置伪造成可安装项目。
        MarketplaceIndex {
            version: 1,
            updated_at: chrono::Utc::now().to_rfc3339(),
            entries: Vec::new(),
        }
    }

    /// Save the marketplace index to cache
    pub fn save_index(&self, index: &MarketplaceIndex) -> Result<(), String> {
        if let Some(parent) = self.index_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create directory: {}", e))?;
        }
        let json = serde_json::to_string_pretty(index)
            .map_err(|e| format!("Failed to serialize index: {}", e))?;
        std::fs::write(&self.index_path, json)
            .map_err(|e| format!("Failed to write index: {}", e))?;
        Ok(())
    }

    /// Search extensions by query
    pub fn search(&self, query: &str) -> Vec<MarketplaceEntry> {
        let index = self.load_index();
        let query_lower = query.to_lowercase();

        index
            .entries
            .iter()
            .filter(|e| {
                e.name.to_lowercase().contains(&query_lower)
                    || e.description.to_lowercase().contains(&query_lower)
                    || e.tags
                        .iter()
                        .any(|t| t.to_lowercase().contains(&query_lower))
            })
            .cloned()
            .collect()
    }

    /// List all available extensions
    pub fn list_all(&self) -> Vec<MarketplaceEntry> {
        self.load_index().entries
    }

    /// List extensions by type
    pub fn list_by_type(&self, ext_type: &ExtensionType) -> Vec<MarketplaceEntry> {
        self.load_index()
            .entries
            .iter()
            .filter(|e| &e.extension_type == ext_type)
            .cloned()
            .collect()
    }

    /// List featured extensions
    pub fn list_featured(&self) -> Vec<MarketplaceEntry> {
        self.load_index()
            .entries
            .iter()
            .filter(|e| e.featured)
            .cloned()
            .collect()
    }

    /// Install an extension from the marketplace
    pub async fn install(&self, name: &str) -> Result<InstallResult, String> {
        let index = self.load_index();
        let entry = index
            .entries
            .iter()
            .find(|e| e.name == name)
            .ok_or_else(|| format!("Extension '{}' not found in marketplace", name))?;

        match entry.extension_type {
            ExtensionType::Skill => self.install_skill(entry).await,
            ExtensionType::Plugin => self.install_plugin(entry).await,
            ExtensionType::Mcp => self.install_mcp(entry).await,
        }
    }

    /// 从 Git 仓库安装外部技能，保留已安装技能的幂等行为。
    async fn install_skill(&self, entry: &MarketplaceEntry) -> Result<InstallResult, String> {
        let skills_dir = self
            .registry
            .extensions_dir()
            .join("skills")
            .join(&entry.name);

        // Check if already installed
        if self.registry.is_installed(&entry.name) {
            return Ok(InstallResult {
                name: entry.name.clone(),
                extension_type: ExtensionType::Skill,
                success: true,
                message: format!("Skill '{}' is already installed", entry.name),
            });
        }

        self.install_from_git(entry, &skills_dir).await
    }

    /// Install a plugin
    async fn install_plugin(&self, entry: &MarketplaceEntry) -> Result<InstallResult, String> {
        let plugin_dir = self
            .registry
            .extensions_dir()
            .join("plugins")
            .join(&entry.name);

        if self.registry.is_installed(&entry.name) {
            return Ok(InstallResult {
                name: entry.name.clone(),
                extension_type: ExtensionType::Plugin,
                success: true,
                message: format!("Plugin '{}' is already installed", entry.name),
            });
        }

        self.install_from_git(entry, &plugin_dir).await
    }

    /// Install an MCP server
    async fn install_mcp(&self, entry: &MarketplaceEntry) -> Result<InstallResult, String> {
        if self.registry.is_installed(&entry.name) {
            return Ok(InstallResult {
                name: entry.name.clone(),
                extension_type: ExtensionType::Mcp,
                success: true,
                message: format!("MCP server '{}' is already installed", entry.name),
            });
        }

        // For npm-based MCP servers, add to mcp.json
        if entry.source.starts_with("npm:") {
            let pkg = entry.source.strip_prefix("npm:").unwrap_or(&entry.source);
            return self.install_mcp_npm(&entry.name, pkg).await;
        }

        // For git-based MCP servers
        let mcp_dir = self.registry.extensions_dir().join("mcp").join(&entry.name);
        self.install_from_git(entry, &mcp_dir).await
    }

    /// Install from git repository
    async fn install_from_git(
        &self,
        entry: &MarketplaceEntry,
        target_dir: &Path,
    ) -> Result<InstallResult, String> {
        let source = if entry.source.starts_with("builtin:") {
            return Err("Cannot install built-in from git".to_string());
        } else {
            &entry.source
        };

        // Clone the repository
        let output = tokio::process::Command::new("git")
            .args([
                "clone",
                "--depth",
                "1",
                source,
                &target_dir.to_string_lossy(),
            ])
            .output()
            .await
            .map_err(|e| format!("Failed to run git: {}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Git clone failed: {}", stderr));
        }

        // Write manifest
        let manifest = ExtensionManifest {
            name: entry.name.clone(),
            version: entry.version.clone(),
            description: entry.description.clone(),
            author: entry.author.clone(),
            extension_type: entry.extension_type.clone(),
            source: entry.source.clone(),
            installed_at: chrono::Utc::now().timestamp(),
            enabled: true,
            tags: entry.tags.clone(),
            dependencies: Vec::new(),
        };
        let manifest_json = serde_json::to_string_pretty(&manifest)
            .map_err(|e| format!("Failed to serialize manifest: {}", e))?;
        std::fs::write(target_dir.join("manifest.json"), manifest_json)
            .map_err(|e| format!("Failed to write manifest: {}", e))?;

        // Register
        self.registry.register(
            &entry.name,
            entry.extension_type.clone(),
            &entry.source,
            &entry.version,
        )?;

        Ok(InstallResult {
            name: entry.name.clone(),
            extension_type: entry.extension_type.clone(),
            success: true,
            message: format!(
                "{} '{}' installed successfully",
                entry.extension_type, entry.name
            ),
        })
    }

    /// Install MCP server via npm
    async fn install_mcp_npm(&self, name: &str, package: &str) -> Result<InstallResult, String> {
        // Add to .star/mcp.json
        let mcp_config_path =
            crate::core::config::storage::Storage::current_project().project_mcp_config_path();
        let mut config: serde_json::Value = if mcp_config_path.exists() {
            let content = std::fs::read_to_string(&mcp_config_path)
                .map_err(|e| format!("Failed to read mcp.json: {}", e))?;
            serde_json::from_str(&content).unwrap_or(serde_json::json!({}))
        } else {
            serde_json::json!({})
        };

        // Ensure mcpServers object exists
        if config.get("mcpServers").is_none() {
            config["mcpServers"] = serde_json::json!({});
        }

        // Add the server
        config["mcpServers"][name] = serde_json::json!({
            "command": "npx",
            "args": ["-y", package],
            "disabled": false
        });

        // Write back
        let json = serde_json::to_string_pretty(&config)
            .map_err(|e| format!("Failed to serialize config: {}", e))?;
        std::fs::create_dir_all(mcp_config_path.parent().unwrap_or(&PathBuf::from(".")))
            .map_err(|e| format!("Failed to create directory: {}", e))?;
        std::fs::write(&mcp_config_path, json)
            .map_err(|e| format!("Failed to write mcp.json: {}", e))?;

        // Register
        self.registry.register(
            name,
            ExtensionType::Mcp,
            &format!("npm:{}", package),
            "latest",
        )?;

        Ok(InstallResult {
            name: name.to_string(),
            extension_type: ExtensionType::Mcp,
            success: true,
            message: format!(
                "MCP server '{}' installed (package: {}). Restart to activate.",
                name, package
            ),
        })
    }

    /// Uninstall an extension
    pub fn uninstall(&self, name: &str) -> Result<InstallResult, String> {
        let entry = self
            .registry
            .get(name)
            .ok_or_else(|| format!("Extension '{}' not found", name))?;

        let ext_dir = self.registry.extension_dir(name, &entry.extension_type);

        // Remove directory
        if ext_dir.exists() {
            std::fs::remove_dir_all(&ext_dir)
                .map_err(|e| format!("Failed to remove extension directory: {}", e))?;
        }

        // For MCP, also remove from mcp.json
        if entry.extension_type == ExtensionType::Mcp {
            self.remove_mcp_config(name)?;
        }

        // Unregister
        self.registry.unregister(name)?;

        Ok(InstallResult {
            name: name.to_string(),
            extension_type: entry.extension_type,
            success: true,
            message: format!("Extension '{}' uninstalled", name),
        })
    }

    /// Remove MCP server from mcp.json
    fn remove_mcp_config(&self, name: &str) -> Result<(), String> {
        let mcp_config_path =
            crate::core::config::storage::Storage::current_project().project_mcp_config_path();
        if !mcp_config_path.exists() {
            return Ok(());
        }

        let content = std::fs::read_to_string(&mcp_config_path)
            .map_err(|e| format!("Failed to read mcp.json: {}", e))?;
        let mut config: serde_json::Value = serde_json::from_str(&content)
            .map_err(|e| format!("Failed to parse mcp.json: {}", e))?;

        if let Some(servers) = config.get_mut("mcpServers") {
            if let Some(obj) = servers.as_object_mut() {
                obj.remove(name);
            }
        }

        let json = serde_json::to_string_pretty(&config)
            .map_err(|e| format!("Failed to serialize config: {}", e))?;
        std::fs::write(&mcp_config_path, json)
            .map_err(|e| format!("Failed to write mcp.json: {}", e))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marketplace_fixture() -> (tempfile::TempDir, Marketplace) {
        let root = tempfile::tempdir().unwrap();
        let marketplace = Marketplace::with_roots(
            &root.path().join("extensions"),
            &root.path().join("marketplace"),
        );
        (root, marketplace)
    }

    fn entry(name: &str, extension_type: ExtensionType, source: &str) -> MarketplaceEntry {
        MarketplaceEntry {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            description: "Test extension".to_string(),
            author: "test".to_string(),
            extension_type,
            source: source.to_string(),
            tags: vec!["test".to_string()],
            downloads: 12,
            stars: 3,
            featured: true,
        }
    }

    #[test]
    fn missing_index_has_no_default_entries_or_filesystem_side_effects() {
        let (root, marketplace) = marketplace_fixture();
        let index = marketplace.load_index();

        assert_eq!(index.version, 1);
        assert!(index.entries.is_empty());
        assert!(marketplace.list_all().is_empty());
        assert!(marketplace.list_featured().is_empty());
        assert!(marketplace.search("server").is_empty());
        for kind in [
            ExtensionType::Skill,
            ExtensionType::Plugin,
            ExtensionType::Mcp,
        ] {
            assert!(marketplace.list_by_type(&kind).is_empty());
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn cached_index_filters_only_builtin_skills_without_rewriting_cache() {
        let (_root, marketplace) = marketplace_fixture();
        let expected_entries = vec![
            entry(
                "analyzer",
                ExtensionType::Skill,
                "https://example.com/skills.git",
            ),
            entry(
                "external-plugin",
                ExtensionType::Plugin,
                "https://example.invalid/plugin.git",
            ),
            entry("external-mcp", ExtensionType::Mcp, "npm:fixture-server"),
            entry("builtin-plugin", ExtensionType::Plugin, "builtin:plugin"),
            entry("builtin-mcp", ExtensionType::Mcp, "builtin:mcp"),
        ];
        let mut entries: Vec<_> = [
            "analyzer",
            "editor",
            "search",
            "navigator",
            "auto_fix",
            "verify",
        ]
        .into_iter()
        .map(|name| entry(name, ExtensionType::Skill, &format!("builtin:{name}")))
        .collect();
        entries.extend(expected_entries.clone());
        marketplace
            .save_index(&MarketplaceIndex {
                version: 7,
                updated_at: "cached timestamp".to_string(),
                entries,
            })
            .unwrap();
        let cached_bytes = std::fs::read(&marketplace.index_path).unwrap();

        let index = marketplace.load_index();

        assert_eq!(index.version, 7);
        assert_eq!(index.updated_at, "cached timestamp");
        assert_eq!(
            serde_json::to_value(&index.entries).unwrap(),
            serde_json::to_value(&expected_entries).unwrap()
        );
        assert_eq!(marketplace.list_all().len(), expected_entries.len());
        assert_eq!(marketplace.list_featured().len(), expected_entries.len());
        assert_eq!(marketplace.search("analyzer").len(), 1);
        assert_eq!(marketplace.list_by_type(&ExtensionType::Skill).len(), 1);
        assert_eq!(
            std::fs::read(&marketplace.index_path).unwrap(),
            cached_bytes
        );
    }

    #[test]
    fn invalid_cache_falls_back_to_empty_index_without_rewriting_cache() {
        let (_root, marketplace) = marketplace_fixture();
        std::fs::create_dir_all(marketplace.index_path.parent().unwrap()).unwrap();
        for content in ["", "{", "null"] {
            std::fs::write(&marketplace.index_path, content).unwrap();
            let index = marketplace.load_index();
            assert_eq!(index.version, 1);
            assert!(index.entries.is_empty());
            assert_eq!(
                std::fs::read_to_string(&marketplace.index_path).unwrap(),
                content
            );
        }
    }

    #[tokio::test]
    async fn retired_builtin_install_preserves_existing_skill_and_registry() {
        let (_root, marketplace) = marketplace_fixture();
        let skill_dir = marketplace
            .registry
            .extension_dir("analyzer", &ExtensionType::Skill);
        std::fs::create_dir_all(&skill_dir).unwrap();
        let skill_content = "---\nname: analyzer\n---\nUser-modified skill content\n";
        std::fs::write(skill_dir.join("SKILL.md"), skill_content).unwrap();
        marketplace
            .registry
            .register(
                "analyzer",
                ExtensionType::Skill,
                "builtin:analyzer",
                "1.0.0",
            )
            .unwrap();
        marketplace
            .save_index(&MarketplaceIndex {
                version: 1,
                updated_at: "cached timestamp".to_string(),
                entries: vec![entry("analyzer", ExtensionType::Skill, "builtin:analyzer")],
            })
            .unwrap();
        let registry_before = serde_json::to_value(marketplace.registry.load()).unwrap();

        let error = marketplace.install("analyzer").await.unwrap_err();

        assert_eq!(error, "Extension 'analyzer' not found in marketplace");
        assert!(marketplace.list_all().is_empty());
        assert_eq!(
            std::fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(),
            skill_content
        );
        assert_eq!(
            serde_json::to_value(marketplace.registry.load()).unwrap(),
            registry_before
        );
    }

    #[tokio::test]
    async fn git_install_rejects_retired_builtin_sources_without_writing_files() {
        let (root, marketplace) = marketplace_fixture();
        let entry = entry("analyzer", ExtensionType::Skill, "builtin:analyzer");
        let target = root.path().join("clone-target");

        let error = marketplace
            .install_from_git(&entry, &target)
            .await
            .unwrap_err();

        assert_eq!(error, "Cannot install built-in from git");
        assert!(!target.exists());
        assert!(marketplace.registry.list_all().is_empty());
    }
}

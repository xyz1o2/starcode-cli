/// Extension registry — manages installed extensions.
///
/// The registry is stored at `~/.star/extensions/registry.json` and tracks
/// all installed extensions with their metadata.
use super::types::*;
use std::path::{Path, PathBuf};

pub struct ExtensionRegistryManager {
    registry_path: PathBuf,
    extensions_dir: PathBuf,
}

impl Default for ExtensionRegistryManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtensionRegistryManager {
    pub fn new() -> Self {
        Self::with_root(&Self::global_extensions_dir())
    }

    /// 以 `extensions_dir` 为根构造。单测用它指向临时目录 ——
    /// 否则每跑一次测试都会往开发者自己的 `~/.star/extensions/registry.json`
    /// 里写条目，而且测试之间会互相看见对方装的扩展。
    pub fn with_root(extensions_dir: &Path) -> Self {
        Self {
            registry_path: extensions_dir.join("registry.json"),
            extensions_dir: extensions_dir.to_path_buf(),
        }
    }

    /// 本实例的安装根目录。安装流程必须走这里而不是
    /// `global_extensions_dir()`，否则用 `with_root` 构造的实例照样往
    /// `~/.star` 里写。
    pub fn extensions_dir(&self) -> &Path {
        &self.extensions_dir
    }

    /// Get the global extensions directory (~/.star/extensions)
    pub fn global_extensions_dir() -> PathBuf {
        crate::core::utils::paths::star_path(
            &dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")),
            "extensions",
        )
    }

    /// Get the project extensions directory (.star/extensions)
    pub fn project_extensions_dir() -> PathBuf {
        crate::core::utils::paths::star_path(Path::new("."), "extensions")
    }

    /// Get the marketplace directory (~/.star/marketplace)
    pub fn marketplace_dir() -> PathBuf {
        crate::core::utils::paths::star_path(
            &dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")),
            "marketplace",
        )
    }

    /// Load the registry from disk
    pub fn load(&self) -> ExtensionRegistry {
        if !self.registry_path.exists() {
            return ExtensionRegistry::default();
        }
        match std::fs::read_to_string(&self.registry_path) {
            Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
            Err(_) => ExtensionRegistry::default(),
        }
    }

    /// Save the registry to disk
    pub fn save(&self, registry: &ExtensionRegistry) -> Result<(), String> {
        if let Some(parent) = self.registry_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create directory: {}", e))?;
        }
        let json = serde_json::to_string_pretty(registry)
            .map_err(|e| format!("Failed to serialize registry: {}", e))?;
        std::fs::write(&self.registry_path, json)
            .map_err(|e| format!("Failed to write registry: {}", e))?;
        Ok(())
    }

    /// Register a new extension
    pub fn register(
        &self,
        name: &str,
        extension_type: ExtensionType,
        source: &str,
        version: &str,
    ) -> Result<(), String> {
        let mut registry = self.load();

        // Check if already registered
        if registry.extensions.iter().any(|e| e.name == name) {
            return Err(format!("Extension '{}' is already registered", name));
        }

        let entry = ExtensionRegistryEntry {
            name: name.to_string(),
            extension_type,
            source: source.to_string(),
            installed_at: chrono::Utc::now().timestamp(),
            enabled: true,
            version: version.to_string(),
        };

        registry.extensions.push(entry);
        self.save(&registry)
    }

    /// Unregister an extension
    pub fn unregister(&self, name: &str) -> Result<(), String> {
        let mut registry = self.load();
        let original_len = registry.extensions.len();
        registry.extensions.retain(|e| e.name != name);
        if registry.extensions.len() == original_len {
            return Err(format!("Extension '{}' not found", name));
        }
        self.save(&registry)
    }

    /// Set extension enabled/disabled
    pub fn set_enabled(&self, name: &str, enabled: bool) -> Result<(), String> {
        let mut registry = self.load();
        if let Some(entry) = registry.extensions.iter_mut().find(|e| e.name == name) {
            entry.enabled = enabled;
            self.save(&registry)
        } else {
            Err(format!("Extension '{}' not found", name))
        }
    }

    /// Check if an extension is installed
    pub fn is_installed(&self, name: &str) -> bool {
        let registry = self.load();
        registry.extensions.iter().any(|e| e.name == name)
    }

    /// Get extension info
    pub fn get(&self, name: &str) -> Option<ExtensionRegistryEntry> {
        let registry = self.load();
        registry.extensions.iter().find(|e| e.name == name).cloned()
    }

    /// List all extensions of a given type
    pub fn list_by_type(&self, ext_type: &ExtensionType) -> Vec<ExtensionRegistryEntry> {
        let registry = self.load();
        registry
            .extensions
            .iter()
            .filter(|e| &e.extension_type == ext_type)
            .cloned()
            .collect()
    }

    /// List all installed extensions
    pub fn list_all(&self) -> Vec<ExtensionRegistryEntry> {
        let registry = self.load();
        registry.extensions
    }

    /// Get the extension directory for a given extension
    pub fn extension_dir(&self, name: &str, ext_type: &ExtensionType) -> PathBuf {
        let type_dir = match ext_type {
            ExtensionType::Skill => "skills",
            ExtensionType::Plugin => "plugins",
            ExtensionType::Mcp => "mcp",
        };
        self.extensions_dir.join(type_dir).join(name)
    }

    /// Discover extensions from disk that are not in the registry
    pub fn discover_from_disk(&self) -> Vec<ExtensionManifest> {
        let mut discovered = Vec::new();

        for type_dir in &["skills", "plugins", "mcp"] {
            let dir = self.extensions_dir.join(type_dir);
            if !dir.exists() {
                continue;
            }
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let manifest_path = entry.path().join("manifest.json");
                    if manifest_path.exists() {
                        if let Ok(content) = std::fs::read_to_string(&manifest_path) {
                            if let Ok(manifest) =
                                serde_json::from_str::<ExtensionManifest>(&content)
                            {
                                discovered.push(manifest);
                            }
                        }
                    }
                }
            }
        }

        discovered
    }
}

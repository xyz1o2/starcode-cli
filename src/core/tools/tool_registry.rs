use crate::core::tools::constants::canonical_tool_name;
use crate::core::tools::tools::{BaseDeclarativeTool, FunctionDeclaration};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

pub struct ToolRegistry {
    all_known_tools: RwLock<HashMap<String, Arc<dyn BaseDeclarativeTool>>>,
    plugin_tool_names: RwLock<HashSet<String>>,
    generation: AtomicU64,
    cached_function_declarations: RwLock<Option<(u64, Vec<FunctionDeclaration>)>>,
    config: Arc<crate::core::config::Config>,
}

impl ToolRegistry {
    pub fn new(config: Arc<crate::core::config::Config>) -> Self {
        Self {
            all_known_tools: RwLock::new(HashMap::new()),
            plugin_tool_names: RwLock::new(HashSet::new()),
            generation: AtomicU64::new(0),
            cached_function_declarations: RwLock::new(None),
            config,
        }
    }

    /// 子代理继承已有工具实例，但注册映射与 schema 缓存独立。
    /// 后续按子配置重装 Agent/Workflow 等工具时，不能覆盖父或兄弟的 runner。
    pub(crate) fn fork_for_agent(&self, config: Arc<crate::core::config::Config>) -> Self {
        let tools = self
            .all_known_tools
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let plugin_names = self
            .plugin_tool_names
            .read()
            .unwrap_or_else(|e| e.into_inner());
        Self {
            all_known_tools: RwLock::new(tools.clone()),
            plugin_tool_names: RwLock::new(plugin_names.clone()),
            generation: AtomicU64::new(self.generation()),
            cached_function_declarations: RwLock::new(None),
            config,
        }
    }

    pub fn register_tool(&self, tool: Arc<dyn BaseDeclarativeTool>) {
        let mut map = self
            .all_known_tools
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let name = tool.name().to_string();
        map.insert(name.clone(), tool);
        if let Ok(mut plugin_names) = self.plugin_tool_names.write() {
            plugin_names.remove(&name);
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut cache) = self.cached_function_declarations.write() {
            *cache = None;
        }
    }

    pub fn sync_plugin_tools(&self, tools: Vec<Arc<dyn BaseDeclarativeTool>>) -> Vec<String> {
        let mut map = self
            .all_known_tools
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let mut plugin_names = self
            .plugin_tool_names
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let mut skipped = Vec::new();
        let mut seen = HashSet::new();

        for name in plugin_names.iter() {
            map.remove(name);
        }
        plugin_names.clear();

        for tool in tools {
            let name = tool.name().to_string();
            if !seen.insert(name.clone()) {
                skipped.push(name.clone());
                crate::utils::logging::append_debug_log_line(&format!(
                    "[PluginTools] Skip duplicate plugin tool `{}` in same sync batch",
                    name
                ));
                continue;
            }

            let canonical = canonical_tool_name(&name);
            let exact_conflict = map.contains_key(&name);
            let canonical_conflict = canonical != name && map.contains_key(&canonical);
            if exact_conflict || canonical_conflict {
                let conflict_name = if exact_conflict { &name } else { &canonical };
                skipped.push(name.clone());
                crate::utils::logging::append_debug_log_line(&format!(
                    "[PluginTools] Skip plugin tool `{}` because it conflicts with existing tool `{}`",
                    name, conflict_name
                ));
                continue;
            }

            map.insert(name.clone(), tool);
            plugin_names.insert(name);
        }

        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut cache) = self.cached_function_declarations.write() {
            *cache = None;
        }

        skipped
    }

    pub fn get_config(&self) -> Arc<crate::core::config::Config> {
        self.config.clone()
    }

    /// MCP 是完整来源快照；一次换表后再使 schema 缓存失效，保留其它工具。
    pub(crate) fn sync_mcp_tools(&self, tools: Vec<Arc<dyn BaseDeclarativeTool>>) {
        let mut map = self
            .all_known_tools
            .write()
            .unwrap_or_else(|e| e.into_inner());
        map.retain(|name, _| !name.starts_with("mcp__"));
        for tool in tools {
            map.insert(tool.name().to_string(), tool);
        }
        crate::core::tools::tool_search::retain_mcp_discovery(&map.keys().cloned().collect());
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self
            .cached_function_declarations
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Returns all registered tools as (name, description, parameter_schema) tuples
    /// Used by ToolSearchTool to search across all tools.
    pub fn get_all_tool_entries(&self) -> Vec<(String, String, serde_json::Value)> {
        let map = self
            .all_known_tools
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.iter()
            .map(|(name, tool)| {
                (
                    name.clone(),
                    tool.description().to_string(),
                    tool.parameter_schema(),
                )
            })
            .collect()
    }

    pub fn get_tool(&self, name: &str) -> Option<Arc<dyn BaseDeclarativeTool>> {
        let map = self
            .all_known_tools
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.get(name).cloned().or_else(|| {
            let canonical = canonical_tool_name(name);
            map.get(canonical.as_str()).cloned()
        })
    }

    /// 当前可用的 **skill 名字**（`Skill` 工具管着的那批）。
    ///
    /// 自动触发器要用它判断「这个 skill 存不存在」—— 内置 skill 下线后，
    /// 无条件调 `Skill(skill="analyzer")` 只会白跑一轮再报
    /// 「No suitable agent」（现场：ARTEX 的会话里每次分析都触发一次
    /// analyzer skill，然后失败）。
    ///
    /// 拿不到 `Skill` 工具（没注册 / 被禁用）时返回空列表 —— 调用方据此
    /// 判定「一个 skill 都没有」，于是所有 skill 类触发器都不触发。
    pub fn available_skill_names(&self) -> Vec<String> {
        let Some(tool) = self.get_tool("Skill") else {
            return Vec::new();
        };
        match tool.extras() {
            Some(crate::core::tools::tools::ToolExtras::SkillNames(names)) => names,
            None => Vec::new(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn get_function_declarations(&self) -> Vec<FunctionDeclaration> {
        let generation = self.generation();
        if let Ok(cache) = self.cached_function_declarations.read() {
            if let Some((cached_generation, declarations)) = cache.as_ref() {
                if *cached_generation == generation {
                    return declarations.clone();
                }
            }
        }

        let map = self
            .all_known_tools
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let mut declarations = map
            .values()
            .map(|tool| {
                let schema = tool.parameter_schema();
                FunctionDeclaration {
                    name: tool.name().to_string(),
                    description: tool.description().to_string(),
                    parameters: schema.clone(),
                    parameters_json_schema: schema,
                }
            })
            .collect::<Vec<_>>();

        drop(map);

        // 按名称排序：all_known_tools 是 HashMap，迭代顺序随进程随机。
        // 排序后同一套工具在任何一次启动中都序列化成同一段 JSON，
        // 使 tools 数组可复用 prompt 缓存前缀（跨会话亦然）。
        declarations.sort_by(|a, b| a.name.cmp(&b.name));

        if let Ok(mut cache) = self.cached_function_declarations.write() {
            *cache = Some((generation, declarations.clone()));
        }

        declarations
    }
}

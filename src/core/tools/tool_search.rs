//! `ToolSearch`：长尾工具的发现入口。
//!
//! `SearchExtraTools`，补齐三处差距：
//! 1. **分词加权检索**。旧实现拿整条 query 去做子串匹配，"find a tool to create a
//!    git branch" 这类自然语言 query 必然零命中。现在按 token 打分，名称权重 3.0、
//!    描述权重 1.0（与参考设计的字段权重一致）。
//! 2. **返回 JSON Schema**。旧实现只给 name + description，模型发现工具后仍要猜参数。
//!    现在关键词模式为前若干命中附上完整 schema，`select:<name>` 模式返回单个工具的完整定义。
//! 3. **会话粘滞**。命中的工具名记入 [`record_discovered_tools`]，下一条用户消息的
//!    工具短名单会带上它们（见 `agent::tool_routing`）。
//!
//! 不做 `ExecuteExtraTool` 代理层：starcode 的工具执行**不受短名单门控**
//! （`turn_active_tools` 只用于自动触发与 JSON fallback），模型报得出名字就能调用，
//! 所以把 schema 交出去就够了，无需再加一层转发。

use crate::core::config::Config;
use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, ToolInvocation, ToolLocation, ToolResult,
};
use crate::core::tools::ToolRegistry;
use serde::Deserialize;
use std::sync::{Arc, Mutex, OnceLock};

/// 关键词模式下最多为几个命中附带完整 schema。再多会显著膨胀工具结果。
const SCHEMA_DETAIL_LIMIT: usize = 3;
/// 关键词模式默认返回条数。
const DEFAULT_MAX_RESULTS: usize = 10;
/// 粘滞集合上限，超出后裁剪到 [`DISCOVERED_TRIM_TO`]（对标参考设计的 500→400）。
const DISCOVERED_CAP: usize = 500;
const DISCOVERED_TRIM_TO: usize = 400;

#[derive(Debug, Clone, Deserialize)]
pub struct ToolSearchParams {
    pub query: String,
    /// 关键词模式返回条数上限，默认 10。
    #[serde(default)]
    pub max_results: Option<usize>,
}

// ── 会话粘滞集合 ────────────────────────────────────────────────────────
//
// 写入方只有 tool_search；读取方是 agent::tool_routing 的短名单装配。
// 之所以分 live / frozen 两份：短名单每轮都会重算，若直接读 live，模型在第 3 轮
// 发现一个工具就会让第 4 轮的 tools 数组变形，击穿 prompt 缓存前缀。
// frozen 只在每条用户消息开始时刷新，保证同一条消息内 tools 数组逐字节不变。

#[derive(Default)]
struct DiscoveredTools {
    live: Vec<String>,
    frozen: Vec<String>,
}

fn discovered_state() -> &'static Mutex<DiscoveredTools> {
    static STATE: OnceLock<Mutex<DiscoveredTools>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(DiscoveredTools::default()))
}

/// 记录本次会话中被 `ToolSearch` 命中的工具名（按发现顺序，重复项提升到最新）。
pub fn record_discovered_tools(names: &[String]) {
    let Ok(mut state) = discovered_state().lock() else {
        return;
    };
    for name in names {
        state.live.retain(|existing| existing != name);
        state.live.push(name.clone());
    }
    if state.live.len() > DISCOVERED_CAP {
        let drop_count = state.live.len() - DISCOVERED_TRIM_TO;
        state.live.drain(..drop_count);
    }
}

/// 在每条用户消息开始时把 live 快照进 frozen。
/// 同一条消息的所有轮次因此读到同一份粘滞集合，tools 数组保持稳定。
pub fn begin_message_epoch() {
    if let Ok(mut state) = discovered_state().lock() {
        state.frozen = state.live.clone();
    }
}

/// 读取当前消息的粘滞集合快照，最近发现的排在前面。
pub fn discovered_tools_snapshot() -> Vec<String> {
    let Ok(state) = discovered_state().lock() else {
        return Vec::new();
    };
    state.frozen.iter().rev().cloned().collect()
}

/// 撤销能力同时移除 live/frozen 粘滞缓存，避免新会话轮次继续引用旧 schema。
pub(crate) fn retain_mcp_discovery(names: &std::collections::HashSet<String>) {
    if let Ok(mut state) = discovered_state().lock() {
        state
            .live
            .retain(|name| !name.starts_with("mcp__") || names.contains(name));
        state
            .frozen
            .retain(|name| !name.starts_with("mcp__") || names.contains(name));
    }
}

/// 仅供测试使用：清空粘滞集合。
#[cfg(test)]
pub(crate) fn reset_discovered_tools() {
    if let Ok(mut state) = discovered_state().lock() {
        state.live.clear();
        state.frozen.clear();
    }
}

/// 仅供测试使用：粘滞集合是进程级全局状态，触碰它的测试必须先取这把锁串行化
/// （`agent::tool_routing` 的短名单测试也会读它）。
#[cfg(test)]
pub(crate) fn sticky_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let lock = LOCK.get_or_init(|| Mutex::new(()));
    match lock.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

// ── 分词与打分 ──────────────────────────────────────────────────────────

/// 把标识符拆成小写 token：下划线/连字符/非字母数字为分隔符，
/// 同时在 camelCase 边界断开（`CodebaseSearch` → `codebase` + `search`）。
fn tokenize(input: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut prev_lower_or_digit = false;

    for ch in input.chars() {
        if ch.is_alphanumeric() {
            if ch.is_uppercase() && prev_lower_or_digit && !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            current.push(ch.to_ascii_lowercase());
            prev_lower_or_digit = ch.is_lowercase() || ch.is_numeric();
        } else {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            prev_lower_or_digit = false;
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// 检索噪声词：出现在自然语言 query 里但对区分工具毫无帮助。
fn is_stopword(token: &str) -> bool {
    matches!(
        token,
        "a" | "an"
            | "and"
            | "any"
            | "are"
            | "can"
            | "create"
            | "find"
            | "for"
            | "get"
            | "how"
            | "i"
            | "is"
            | "list"
            | "me"
            | "of"
            | "or"
            | "that"
            | "the"
            | "to"
            | "tool"
            | "tools"
            | "use"
            | "want"
            | "what"
            | "with"
    )
}

/// 提取有效 query token：去噪声词、去单字符。
fn query_tokens(query: &str) -> Vec<String> {
    tokenize(query)
        .into_iter()
        .filter(|t| t.len() > 1 && !is_stopword(t))
        .collect()
}

/// 判断 `haystack` 是否包含 `needle` 这个**词**（而非任意子串）。
///
/// 为什么要词边界：短 token 的裸子串匹配会把毫不相干的工具拉进来。
/// `exa` 是 `exact` / `example` / `execute` 的子串 —— 查 "exa" 时，
/// 凡是描述里带 "exact" 的工具全都得分 1.0，真实答案被淹在噪声里。
/// 短 token（≤3 字符）必须落在词边界上才算命中。
fn contains_word(haystack: &str, needle: &str) -> bool {
    // 多字节 needle（中文单字 token 是 3 字节）不做词边界判断：下面按字符边界
    // 步进，且 `haystack[..start]` / `haystack[end..]` 的切点必须落在字符边界上。
    // 直接走子串包含，避免字节步进切在多字节字符中间 panic。
    if needle.len() > 3 || !needle.is_ascii() {
        return haystack.contains(needle);
    }
    let mut from = 0usize;
    while let Some(idx) = haystack[from..].find(needle) {
        let start = from + idx;
        let end = start + needle.len();
        let before_ok = start == 0
            || !haystack[..start]
                .chars()
                .next_back()
                .map(|c| c.is_alphanumeric())
                .unwrap_or(false);
        let after_ok = end == haystack.len()
            || !haystack[end..]
                .chars()
                .next()
                .map(|c| c.is_alphanumeric())
                .unwrap_or(false);
        if before_ok && after_ok {
            return true;
        }
        // 继续找下一个出现位置。needle 是 ASCII，start 落在字符边界，
        // 步进按字符边界前进，不按字节 +1（多字节 haystack 会切在字符中间）。
        from = haystack[start..]
            .char_indices()
            .nth(1)
            .map(|(i, _)| start + i)
            .unwrap_or(haystack.len());
        if from >= haystack.len() {
            break;
        }
    }
    false
}

/// 给单个工具打分。字段权重对齐参考设计：名称 3.0 > 描述 1.0。
fn score_entry(name: &str, description: &str, tokens: &[String]) -> f64 {
    if tokens.is_empty() {
        return 0.0;
    }

    let name_tokens = tokenize(name);
    let name_lower = name.to_lowercase();
    let desc_lower = description.to_lowercase();
    let mut score = 0.0;

    for token in tokens {
        if name_tokens.iter().any(|nt| nt == token) {
            score += 3.0;
        } else if token.len() >= 3 && name_lower.contains(token.as_str()) {
            score += 1.5;
        }
        if contains_word(&desc_lower, token) {
            score += 1.0;
        }
    }
    score
}

// ── 工具实现 ────────────────────────────────────────────────────────────

/// 单条命中：工具名 + 描述 + 完整参数 schema。
struct Hit {
    name: String,
    description: String,
    schema: serde_json::Value,
    /// 完整使用说明正文（`tool-description-*.md` 去掉 frontmatter）。
    /// 仅 `select:<name>` 模式加载 —— 使用说明随 tool result 下发（消息尾部），
    /// 不进系统提示词，不触碰 prompt 缓存前缀。
    usage_body: Option<String>,
}

#[derive(Clone)]
struct SearchFilter {
    recursion_depth: usize,
    core_tools: Option<Vec<String>>,
    exclude_tools: Option<Vec<String>>,
}

pub struct ToolSearchTool {
    registry: Arc<ToolRegistry>,
    filter: Option<SearchFilter>,
}

impl ToolSearchTool {
    /// 保留无配置构造，兼容已有调用的全量发现行为。
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self {
            registry,
            filter: None,
        }
    }

    /// 按当前代理的配置复制过滤快照，不持有可能反向引用注册表的 `Config`。
    pub fn with_config(registry: Arc<ToolRegistry>, config: Arc<Config>) -> Self {
        Self {
            registry,
            filter: Some(SearchFilter {
                recursion_depth: config.recursion_depth,
                core_tools: config.core_tools().map(ToOwned::to_owned),
                exclude_tools: config.exclude_tools().map(ToOwned::to_owned),
            }),
        }
    }

    fn is_tool_visible(&self, name: &str) -> bool {
        let Some(filter) = &self.filter else {
            return true;
        };
        if filter.recursion_depth > 0 && name.eq_ignore_ascii_case("Skill") {
            return false;
        }
        if filter
            .exclude_tools
            .as_deref()
            .is_some_and(|tools| tools.iter().any(|tool| tool.eq_ignore_ascii_case(name)))
        {
            return false;
        }
        filter
            .core_tools
            .as_deref()
            .is_none_or(|tools| tools.iter().any(|tool| tool.eq_ignore_ascii_case(name)))
    }

    // 子代理的注册表仍含父工具，必须在排序或宽松匹配之前过滤。
    fn visible_tool_entries(&self) -> Vec<(String, String, serde_json::Value)> {
        self.registry
            .get_all_tool_entries()
            .into_iter()
            .filter(|(name, _, _)| self.is_tool_visible(name))
            .collect()
    }

    /// `select:<name>` 模式：精确取一个工具（经 `get_tool` 走 canonical 别名解析），
    /// 并动态加载其完整使用说明正文。
    fn select_tool(&self, name: &str) -> Option<Hit> {
        let tool = self.registry.get_tool(name)?;
        if !self.is_tool_visible(tool.name()) {
            return None;
        }
        Some(Hit {
            name: tool.name().to_string(),
            description: tool.description().to_string(),
            schema: tool.parameter_schema(),
            usage_body: crate::core::prompts::tool_descriptions::resolve_tool_body(tool.name()),
        })
    }

    /// `select:<name>` 模式的宽松解析：精确名字找不到时，按"唯一后缀匹配"再试一次。
    ///
    /// 为什么需要：MCP 工具的注册名是 `mcp__<server>__<tool>`，模型却只记得
    /// `<server>` 和 `<tool>` 两段（`select:web_search` / `select:exa`）。
    /// 精确匹配必然落空，于是模型收到 "No such tool" —— 检索其实是对的，
    /// 只是名字没拼全。
    ///
    /// 只在**唯一**匹配时才认：命中多个就说明模型指的是哪一个并不确定，
    /// 这时必须把候选列出来让模型选，而不是替它挑一个。
    fn select_tool_lenient(&self, name: &str) -> SelectOutcome {
        if let Some(hit) = self.select_tool(name) {
            return SelectOutcome::Found(hit);
        }

        let wanted = name.to_lowercase();
        // 折叠下划线后的候选：模型可能照着旧的下划线写法来 select。
        // 只作为兜底，且要求唯一命中 —— 多个候选时仍然列出来让模型选。
        let wanted_folded = wanted.replace('_', "");
        let candidates: Vec<Hit> = self
            .visible_tool_entries()
            .into_iter()
            .filter(|(tool_name, _, _)| {
                let tool_name = tool_name.to_lowercase();
                tool_name == wanted
                    || tool_name.ends_with(&format!("__{}", wanted))
                    || tool_name.ends_with(&format!("_{}", wanted))
                    || tool_name.replace('_', "") == wanted_folded
            })
            .map(|(tool_name, description, schema)| Hit {
                name: tool_name,
                description,
                schema,
                usage_body: None,
            })
            .collect();

        match candidates.len() {
            0 => SelectOutcome::NotFound,
            1 => SelectOutcome::Found(candidates.into_iter().next().unwrap()),
            _ => SelectOutcome::Ambiguous(candidates),
        }
    }

    /// 关键词模式：分词打分，按分数降序、同分按名称升序。
    fn search_ranked(&self, query: &str, max_results: usize) -> Vec<Hit> {
        rank_entries(self.visible_tool_entries(), query, max_results)
    }
}

/// `select:` 模式的解析结果。
enum SelectOutcome {
    /// 唯一命中。
    Found(Hit),
    /// 没有匹配。
    NotFound,
    /// 多个候选 —— 名字不完整，交给模型选。
    Ambiguous(Vec<Hit>),
}

/// 打分与排序的纯函数部分：不依赖 `ToolRegistry`，便于单元测试。
fn rank_entries(
    entries: Vec<(String, String, serde_json::Value)>,
    query: &str,
    max_results: usize,
) -> Vec<Hit> {
    let tokens = query_tokens(query);
    let mut scored: Vec<(f64, Hit)> = Vec::new();
    for (name, description, schema) in entries {
        let score = score_entry(&name, &description, &tokens);
        if score <= 0.0 {
            continue;
        }
        scored.push((
            score,
            Hit {
                name,
                description,
                schema,
                usage_body: None,
            },
        ));
    }
    // 同分按名称排序：get_all_tool_entries 源自 HashMap，迭代顺序随进程随机，
    // 不排序会让同一 query 在不同进程里返回不同顺序。
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.name.cmp(&b.1.name))
    });
    scored.truncate(max_results.max(1));
    scored.into_iter().map(|(_, hit)| hit).collect()
}

impl Clone for ToolSearchTool {
    fn clone(&self) -> Self {
        Self {
            registry: self.registry.clone(),
            filter: self.filter.clone(),
        }
    }
}

/// 识别 `select:<name>` 前缀（大小写不敏感），返回其后的工具名。
fn strip_select_prefix(query: &str) -> Option<&str> {
    const PREFIX: &str = "select:";
    let trimmed = query.trim();
    // `get` 而非切片：query 可能以多字节字符开头，直接切片会在非字符边界 panic。
    if !trimmed.get(..PREFIX.len())?.eq_ignore_ascii_case(PREFIX) {
        return None;
    }
    Some(trimmed[PREFIX.len()..].trim())
}

/// 把 schema 渲染成围栏 JSON 块。schema 缺失或为 null 时返回空串。
fn render_schema(schema: &serde_json::Value) -> String {
    if schema.is_null() {
        return String::new();
    }
    match serde_json::to_string_pretty(schema) {
        Ok(text) => format!("\n```json\n{}\n```", text),
        Err(_) => String::new(),
    }
}

impl BaseDeclarativeTool for ToolSearchTool {
    fn name(&self) -> &str {
        "ToolSearch"
    }

    fn display_name(&self) -> &str {
        "Tool Search"
    }

    fn description(&self) -> &str {
        "Discover tools that are not in the current tool list (built-in long-tail tools and MCP \
         tools). Two query modes: plain keywords (\"rename a git branch\") return a ranked list \
         with JSON schemas for the top matches; `select:<tool_name>` returns the full parameter \
         schema for one tool. Any tool returned here can be called directly by name. \
         MCP server tools are named `mcp__<server>__<tool>`: search by the server name \
         (\"exa\") or the tool name (\"web_search_exa\") and call the full name the result shows; \
         `select:` also accepts the trailing part when it identifies exactly one tool."
    }

    fn kind(&self) -> Kind {
        Kind::Read
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn parameter_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Keywords describing the capability you need, or \
                                    `select:<tool_name>` to fetch one tool's full schema."
                },
                "max_results": {
                    "type": "number",
                    "description": "Maximum number of matches to return in keyword mode \
                                    (default 10)."
                }
            },
            "required": ["query"]
        })
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let params: ToolSearchParams = serde_json::from_value(params)?;
        Ok(Box::new(ToolSearchInvocation {
            tool: self.clone(),
            params,
        }))
    }
}

pub struct ToolSearchInvocation {
    tool: ToolSearchTool,
    params: ToolSearchParams,
}

impl ToolSearchInvocation {
    /// 组装 `select:<name>` 模式的结果。
    fn render_select(outcome: SelectOutcome, wanted: &str) -> ToolResult {
        match outcome {
            SelectOutcome::NotFound => {
                let message = format!(
                    "No tool named `{}` is registered. Retry with plain keywords to search by \
                     capability.",
                    wanted
                );
                ToolResult {
                    llm_content: Some(message.clone()),
                    return_display: Some(format!("No such tool: {}", wanted)),
                    output: message,
                    error: None,
                    data: Some(serde_json::json!({
                        "mode": "select",
                        "matched_tools": [],
                        "total": 0,
                        "query": wanted,
                    })),
                }
            }
            SelectOutcome::Ambiguous(candidates) => {
                // 名字不完整且命中多个：把候选列出来，别替模型挑。
                // MCP 工具的注册名是 `mcp__<server>__<tool>`，模型常常只记得
                // 后半段 —— 猜一个比列出来更糟。
                let names: Vec<String> = candidates.iter().map(|c| c.name.clone()).collect();
                let mut output = format!(
                    "`{}` matches {} registered tools. Use the full name:\n",
                    wanted,
                    candidates.len()
                );
                for name in &names {
                    output.push_str(&format!("- {}\n", name));
                }
                output.push_str(
                    "\nCall one of them directly by its full name, or query \
                                `select:<full_name>` to load its schema.",
                );
                ToolResult {
                    llm_content: Some(output.clone()),
                    return_display: Some(format!("Ambiguous tool name: {}", wanted)),
                    output,
                    error: None,
                    data: Some(serde_json::json!({
                        "mode": "select_ambiguous",
                        "matched_tools": names
                            .iter()
                            .map(|n| serde_json::json!({"name": n}))
                            .collect::<Vec<_>>(),
                        "total": candidates.len(),
                        "query": wanted,
                    })),
                }
            }
            SelectOutcome::Found(hit) => {
                record_discovered_tools(std::slice::from_ref(&hit.name));
                let mut output = format!(
                    "**{}** — {}{}\n\nCall it directly by name; no further discovery step is needed.",
                    hit.name,
                    hit.description,
                    render_schema(&hit.schema)
                );
                if let Some(body) = &hit.usage_body {
                    output.push_str("\n\n--- Usage guide ---\n");
                    output.push_str(body);
                }
                ToolResult {
                    llm_content: Some(output.clone()),
                    return_display: Some(format!("Tool schema: {}", hit.name)),
                    output,
                    error: None,
                    data: Some(serde_json::json!({
                        "mode": "select",
                        "matched_tools": [{
                            "name": hit.name,
                            "description": hit.description,
                            "parameter_schema": hit.schema,
                        }],
                        "total": 1,
                        "query": wanted,
                    })),
                }
            }
        }
    }

    /// 组装关键词模式的结果：前 [`SCHEMA_DETAIL_LIMIT`] 条附完整 schema，其余只给一行摘要。
    fn render_keyword(hits: Vec<Hit>, query: &str) -> ToolResult {
        if hits.is_empty() {
            let message = format!(
                "No tools matched '{}'. Try fewer or more specific keywords, or use \
                 `select:<tool_name>` if you already know the name.",
                query
            );
            return ToolResult {
                llm_content: Some(message.clone()),
                return_display: Some(format!("No tools matched '{}'", query)),
                output: message,
                error: None,
                data: Some(serde_json::json!({
                    "mode": "keyword",
                    "matched_tools": [],
                    "total": 0,
                    "query": query,
                })),
            };
        }

        let names: Vec<String> = hits.iter().map(|hit| hit.name.clone()).collect();
        record_discovered_tools(&names);

        let mut lines = vec![format!(
            "Found {} tool(s) matching '{}':",
            hits.len(),
            query
        )];
        for (index, hit) in hits.iter().enumerate() {
            if index < SCHEMA_DETAIL_LIMIT {
                lines.push(format!(
                    "\n{}. **{}** — {}{}",
                    index + 1,
                    hit.name,
                    hit.description,
                    render_schema(&hit.schema)
                ));
            } else {
                lines.push(format!(
                    "{}. **{}** — {}",
                    index + 1,
                    hit.name,
                    hit.description
                ));
            }
        }
        if hits.len() > SCHEMA_DETAIL_LIMIT {
            lines.push(format!(
                "\nSchemas shown for the first {} match(es). Query `select:<tool_name>` for the \
                 rest, or to load a tool's full usage guide.",
                SCHEMA_DETAIL_LIMIT
            ));
        }
        lines.push(
            "Every tool listed above can be called directly by name. Query \
             `select:<tool_name>` to load its full usage guide."
                .to_string(),
        );

        let output = lines.join("\n");
        ToolResult {
            llm_content: Some(output.clone()),
            return_display: Some(format!("Found {} tool(s) for '{}'", hits.len(), query)),
            output,
            error: None,
            data: Some(serde_json::json!({
                "mode": "keyword",
                "matched_tools": hits
                    .iter()
                    .enumerate()
                    .map(|(index, hit)| {
                        let mut entry = serde_json::json!({
                            "name": hit.name,
                            "description": hit.description,
                        });
                        if index < SCHEMA_DETAIL_LIMIT {
                            entry["parameter_schema"] = hit.schema.clone();
                        }
                        entry
                    })
                    .collect::<Vec<_>>(),
                "total": hits.len(),
                "query": query,
            })),
        }
    }
}

impl ToolInvocation for ToolSearchInvocation {
    fn get_description(&self) -> String {
        format!("Tool search: {}", self.params.query)
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        vec![]
    }

    fn should_confirm_execute(
        &self,
        _abort_signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Option<crate::core::tools::tools::ToolCallConfirmationDetails>,
                        Box<dyn std::error::Error + Send + Sync>,
                    >,
                > + Send,
        >,
    > {
        Box::pin(async move { Ok(None) })
    }

    fn execute(
        &self,
        _signal: Option<&tokio_util::sync::CancellationToken>,
        _update_output: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<ToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let tool = self.tool.clone();
        let query = self.params.query.clone();
        let max_results = self.params.max_results.unwrap_or(DEFAULT_MAX_RESULTS);

        Box::pin(async move {
            // `select:<name>` 走精确查找（名字不完整时退到唯一后缀匹配），
            // 其余一律当关键词处理。
            // 前缀大小写不敏感：模型偶尔会写成 `Select:`。
            if let Some(wanted) = strip_select_prefix(&query) {
                let outcome = tool.select_tool_lenient(wanted);
                return Ok(ToolSearchInvocation::render_select(outcome, wanted));
            }
            let hits = tool.search_ranked(&query, max_results);
            Ok(ToolSearchInvocation::render_keyword(hits, &query))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 粘滞集合是进程级全局状态，触碰它的测试必须串行。
    fn sticky_guard() -> std::sync::MutexGuard<'static, ()> {
        super::sticky_test_guard()
    }

    fn entry(name: &str, description: &str) -> (String, String, serde_json::Value) {
        (
            name.to_string(),
            description.to_string(),
            serde_json::json!({
                "type": "object",
                "properties": { "target": { "type": "string" } },
                "required": ["target"]
            }),
        )
    }

    fn sample_entries() -> Vec<(String, String, serde_json::Value)> {
        vec![
            entry("git_branch", "Create, rename or delete a git branch."),
            entry(
                "GitRewind",
                "Restore the working tree to an earlier checkpoint.",
            ),
            entry(
                "CodebaseSearch",
                "Find code by meaning rather than exact text.",
            ),
            entry("Grep", "Search file contents with a regular expression."),
            entry("cron", "Schedule a recurring prompt."),
        ]
    }

    /// 构造一个指向临时目录的 `Config`（`ToolRegistry` 需要它，但不读它）。
    fn test_config() -> Arc<crate::core::config::Config> {
        // `TempDir::keep` 让目录活到进程结束 —— `Config` 只持有路径，
        // 但临时目录若在此处被 drop，路径就指向了不存在的地方。
        let temp = tempfile::tempdir()
            .expect("create temporary directory")
            .keep();
        let mut params = crate::core::config::ConfigParameters::default();
        params.target_dir = temp.clone();
        params.cwd = temp.clone();
        Arc::new(crate::core::config::Config::new(params))
    }

    /// 一个最小的 MCP 风格工具，用来验证 registry 里的 `mcp__<server>__<tool>`
    /// 名字能被 `select:` 模式解析。
    pub(super) struct FakeMcpTool {
        name: String,
        description: String,
    }

    impl FakeMcpTool {
        pub(super) fn new(name: &str, description: &str) -> Self {
            Self {
                name: name.to_string(),
                description: description.to_string(),
            }
        }
    }

    impl BaseDeclarativeTool for FakeMcpTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn display_name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            &self.description
        }

        fn kind(&self) -> Kind {
            Kind::Read
        }

        fn is_read_only(&self) -> bool {
            true
        }

        fn parameter_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "query": { "type": "string" } },
                "required": ["query"]
            })
        }

        fn create_invocation(
            &self,
            _params: serde_json::Value,
        ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
            unimplemented!("测试辅助工具不执行")
        }
    }

    /// 子代理发现范围取决于自己的配置，父注册表仍可保留全部工具。
    #[test]
    fn child_search_and_select_respect_the_whitelist_without_changing_the_parent() {
        let parent_config = test_config();
        let parent_registry = Arc::new(ToolRegistry::new(parent_config.clone()));
        for name in ["Read", "Write", "Bash", "ToolSearch"] {
            parent_registry.register_tool(Arc::new(FakeMcpTool::new(name, "Test capability.")));
        }
        let mut child_config = (*parent_config).clone();
        child_config.recursion_depth = 1;
        child_config.core_tools = Some(vec!["read".to_string(), "toolsearch".to_string()]);
        child_config.exclude_tools = Some(Vec::new());
        let child_config = Arc::new(child_config);
        let child_registry = Arc::new(parent_registry.fork_for_agent(child_config.clone()));
        let tool = ToolSearchTool::with_config(child_registry, child_config);

        assert!(tool.search_ranked("Write Bash", 10).is_empty());
        // 先过滤再截断：不可见工具即使参与同分排序，也不能挤掉 Read。
        let hits = tool.search_ranked("Read Write Bash", 1);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "Read");
        for name in ["Write", "write", "Bash"] {
            assert!(
                matches!(tool.select_tool_lenient(name), SelectOutcome::NotFound),
                "子代理不得发现 {name}"
            );
        }
        for name in ["Read", "read", "ToolSearch"] {
            assert!(
                matches!(tool.select_tool_lenient(name), SelectOutcome::Found(_)),
                "子代理应能发现 {name}"
            );
        }
        assert_eq!(parent_registry.get_all_tool_entries().len(), 4);
        assert!(parent_registry.get_tool("Write").is_some());
        assert!(parent_registry.get_tool("Bash").is_some());
        let parent_tool = ToolSearchTool::new(parent_registry);
        assert!(matches!(
            parent_tool.select_tool_lenient("Write"),
            SelectOutcome::Found(_)
        ));
    }

    /// 无白名单时保留主代理行为；排除项和子代理 Skill 限制始终生效。
    #[test]
    fn configured_search_applies_exclusions_and_recursion_limits() {
        let base_config = test_config();
        let registry = Arc::new(ToolRegistry::new(base_config.clone()));
        for name in ["Read", "Write", "Skill", "ToolSearch"] {
            registry.register_tool(Arc::new(FakeMcpTool::new(name, "Test capability.")));
        }
        let cases = [
            (
                0,
                None,
                vec![],
                vec!["Read", "Write", "Skill", "ToolSearch"],
            ),
            (0, None, vec!["wRiTe"], vec!["Read", "Skill", "ToolSearch"]),
            (1, None, vec![], vec!["Read", "Write", "ToolSearch"]),
            (
                1,
                Some(vec!["Read", "Write", "Skill", "ToolSearch"]),
                vec!["wRiTe", "ToolSearch"],
                vec!["Read"],
            ),
            (1, Some(vec!["Read"]), vec![], vec!["Read"]),
            (1, Some(vec![]), vec![], vec![]),
        ];
        for (depth, whitelist, exclusions, expected) in cases {
            let mut config = (*base_config).clone();
            config.recursion_depth = depth;
            config.core_tools =
                whitelist.map(|names| names.into_iter().map(String::from).collect());
            config.exclude_tools = Some(exclusions.into_iter().map(String::from).collect());
            let tool = ToolSearchTool::with_config(registry.clone(), Arc::new(config));
            let mut hits: Vec<String> = tool
                .search_ranked("Read Write Skill ToolSearch", 10)
                .into_iter()
                .map(|hit| hit.name)
                .collect();
            hits.sort();
            let mut expected_sorted = expected.clone();
            expected_sorted.sort();
            assert_eq!(hits, expected_sorted, "recursion_depth={depth}");
            for name in ["Read", "Write", "Skill", "ToolSearch"] {
                assert_eq!(
                    matches!(tool.select_tool_lenient(name), SelectOutcome::Found(_)),
                    expected.contains(&name),
                    "recursion_depth={depth}, tool={name}"
                );
            }
        }
    }

    /// 宽松匹配只统计可见候选，避免禁用工具泄漏到歧义列表。
    #[test]
    fn lenient_select_filters_candidates_before_resolving_ambiguity() {
        let mut config = (*test_config()).clone();
        config.recursion_depth = 1;
        config.core_tools = Some(vec![
            "mcp__allowed__search".to_string(),
            "mcp__blocked__search".to_string(),
        ]);
        config.exclude_tools = Some(vec!["mcp__blocked__search".to_string()]);
        let config = Arc::new(config);
        let registry = Arc::new(ToolRegistry::new(config.clone()));
        for name in ["mcp__allowed__search", "mcp__blocked__search"] {
            registry.register_tool(Arc::new(FakeMcpTool::new(name, "Search capability.")));
        }
        let tool = ToolSearchTool::with_config(registry, config);
        match tool.select_tool_lenient("search") {
            SelectOutcome::Found(hit) => assert_eq!(hit.name, "mcp__allowed__search"),
            _ => panic!("过滤后应仅命中允许的 MCP 工具"),
        }
        assert!(matches!(
            tool.select_tool_lenient("mcp__blocked__search"),
            SelectOutcome::NotFound
        ));
    }

    #[test]
    fn tokenize_splits_snake_and_camel_case() {
        assert_eq!(tokenize("git_branch"), vec!["git", "branch"]);
        assert_eq!(tokenize("CodebaseSearch"), vec!["codebase", "search"]);
        assert_eq!(
            tokenize("mcp__server__do_thing"),
            vec!["mcp", "server", "do", "thing"]
        );
    }

    #[test]
    fn stopwords_are_dropped_from_the_query() {
        assert_eq!(
            query_tokens("find a tool to create a git branch"),
            vec!["git", "branch"]
        );
    }

    /// 回归：旧实现拿整条 query 做子串匹配，多词自然语言 query 必然零命中。
    #[test]
    fn natural_language_query_matches_by_token() {
        let hits = rank_entries(sample_entries(), "find a tool to create a git branch", 10);
        assert_eq!(hits.first().map(|h| h.name.as_str()), Some("git_branch"));
    }

    #[test]
    fn name_match_outranks_description_only_match() {
        // "search" 命中 CodebaseSearch 的名称（3.0），只命中 Grep 的描述（1.0）。
        let hits = rank_entries(sample_entries(), "search", 10);
        assert_eq!(
            hits.first().map(|h| h.name.as_str()),
            Some("CodebaseSearch")
        );
        assert!(hits.iter().any(|h| h.name == "Grep"));
    }

    #[test]
    fn zero_score_entries_are_excluded() {
        let hits = rank_entries(sample_entries(), "kubernetes", 10);
        assert!(hits.is_empty());
    }

    #[test]
    fn max_results_caps_the_list() {
        let hits = rank_entries(sample_entries(), "git", 1);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn ranking_is_stable_regardless_of_entry_order() {
        let mut reversed = sample_entries();
        reversed.reverse();
        let forward: Vec<String> = rank_entries(sample_entries(), "git branch", 10)
            .into_iter()
            .map(|h| h.name)
            .collect();
        let backward: Vec<String> = rank_entries(reversed, "git branch", 10)
            .into_iter()
            .map(|h| h.name)
            .collect();
        assert_eq!(forward, backward);
    }

    #[test]
    fn keyword_result_carries_schema_for_top_hits() {
        let _guard = sticky_guard();
        reset_discovered_tools();

        let hits = rank_entries(sample_entries(), "git search cron", 10);
        assert!(
            hits.len() > SCHEMA_DETAIL_LIMIT,
            "need more hits than the schema limit"
        );
        let result = ToolSearchInvocation::render_keyword(hits, "git search cron");

        // 前 SCHEMA_DETAIL_LIMIT 条附 schema，其余只有一行摘要。
        assert_eq!(
            result.output.matches("```json").count(),
            SCHEMA_DETAIL_LIMIT
        );
        let data = result.data.expect("data present");
        assert_eq!(data["mode"], "keyword");
        let matched = data["matched_tools"]
            .as_array()
            .expect("matched_tools array");
        assert!(matched[0].get("parameter_schema").is_some());
        assert!(matched[SCHEMA_DETAIL_LIMIT]
            .get("parameter_schema")
            .is_none());
    }

    #[test]
    fn empty_keyword_result_is_not_an_error() {
        let _guard = sticky_guard();
        reset_discovered_tools();

        let result = ToolSearchInvocation::render_keyword(Vec::new(), "kubernetes");
        assert!(result.error.is_none());
        assert!(result.output.contains("No tools matched"));
        // 零命中不应污染粘滞集合。
        begin_message_epoch();
        assert!(discovered_tools_snapshot().is_empty());
    }

    #[test]
    fn select_mode_returns_the_full_schema() {
        let _guard = sticky_guard();
        reset_discovered_tools();

        let (name, description, schema) = entry("git_branch", "Rename a git branch.");
        let hit = Hit {
            name,
            description,
            schema,
            usage_body: Some("Create or rename branches with `command`.".to_string()),
        };
        let result = ToolSearchInvocation::render_select(SelectOutcome::Found(hit), "git_branch");
        assert!(result.output.contains("```json"));
        assert!(result.output.contains("\"target\""));
        // 动态加载：select 模式必须把使用说明正文带回来。
        assert!(result.output.contains("--- Usage guide ---"));
        assert!(result.output.contains("Create or rename branches"));
        assert_eq!(result.data.expect("data present")["mode"], "select");
    }

    #[test]
    fn select_prefix_is_case_insensitive_and_utf8_safe() {
        assert_eq!(strip_select_prefix("select:git_branch"), Some("git_branch"));
        assert_eq!(
            strip_select_prefix("  Select: git_branch "),
            Some("git_branch")
        );
        assert_eq!(strip_select_prefix("keyword search"), None);
        // 多字节开头不得 panic。
        assert_eq!(strip_select_prefix("查找分支工具"), None);
        assert_eq!(strip_select_prefix("sel"), None);
    }

    #[test]
    fn select_mode_reports_an_unknown_tool_without_erroring() {
        let _guard = sticky_guard();
        reset_discovered_tools();

        let result = ToolSearchInvocation::render_select(SelectOutcome::NotFound, "no_such_tool");
        assert!(result.error.is_none());
        assert!(result.output.contains("no_such_tool"));
        assert_eq!(result.data.expect("data present")["total"], 0);
    }

    /// 回归：`select:<name>` 以前只接受**完整注册名**。MCP 工具的注册名是
    /// `mcp__<server>__<tool>`，模型只记得后半段，于是必然 "No such tool"。
    /// 现在名字不完整时按唯一后缀匹配救回来。
    #[test]
    fn select_mode_resolves_a_partial_mcp_tool_name() {
        let _guard = sticky_guard();
        reset_discovered_tools();

        let registry = Arc::new(crate::core::tools::ToolRegistry::new(test_config()));
        registry.register_tool(Arc::new(
            crate::core::tools::tool_search::tests::FakeMcpTool::new(
                "mcp__exa__web_search_exa",
                "Search the web with Exa.",
            ),
        ));

        let tool = ToolSearchTool::new(registry.clone());
        let outcome = tool.select_tool_lenient("web_search_exa");
        match outcome {
            SelectOutcome::Found(hit) => {
                assert_eq!(hit.name, "mcp__exa__web_search_exa");
            }
            other => panic!(
                "expected a unique match, got {:?}",
                match other {
                    SelectOutcome::NotFound => "not found",
                    SelectOutcome::Ambiguous(_) => "ambiguous",
                    SelectOutcome::Found(_) => unreachable!(),
                }
            ),
        }
    }

    /// 多个候选时**不替模型挑**：把候选列出来让它选。
    #[test]
    fn select_mode_lists_candidates_when_the_name_is_ambiguous() {
        let _guard = sticky_guard();
        reset_discovered_tools();

        let registry = Arc::new(crate::core::tools::ToolRegistry::new(test_config()));
        registry.register_tool(Arc::new(
            crate::core::tools::tool_search::tests::FakeMcpTool::new(
                "mcp__exa__search",
                "Search with Exa.",
            ),
        ));
        registry.register_tool(Arc::new(
            crate::core::tools::tool_search::tests::FakeMcpTool::new(
                "mcp__other__search",
                "Search with something else.",
            ),
        ));

        let tool = ToolSearchTool::new(registry.clone());
        let outcome = tool.select_tool_lenient("search");
        let candidate_count = match &outcome {
            SelectOutcome::Ambiguous(candidates) => candidates.len(),
            _ => panic!("expected ambiguous outcome"),
        };
        assert_eq!(candidate_count, 2);

        let result = ToolSearchInvocation::render_select(outcome, "search");
        assert!(result.output.contains("mcp__exa__search"));
        assert!(result.output.contains("mcp__other__search"));
    }

    /// 回归：短 token 的裸子串匹配会把 "exact" / "example" 当成 "exa" 的命中，
    /// 真实答案被噪声淹没。短 token 必须落在词边界上。
    #[test]
    fn short_tokens_only_match_on_word_boundaries() {
        // "exact" 里的 "exa" 不是词 —— 不得算命中。
        assert!(!contains_word("use the exact string", "exa"));
        assert!(!contains_word("example of usage", "exa"));
        // 独立成词的 "exa" 才算命中。
        assert!(contains_word("exa search", "exa"));
        assert!(contains_word("search with exa.", "exa"));
        // 长 token 仍然是普通子串匹配。
        assert!(contains_word("web_search_exa", "search"));
        // 下划线是词分隔符，所以 "web_search_exa" 里的 "exa" 确实是一个词 ——
        // 这正是 `mcp__exa__web_search_exa` 能被 "exa" 搜到的原因。
        assert!(contains_word("web_search_exa", "exa"));
        assert!(contains_word("mcp__exa__web_search_exa", "exa"));
    }

    /// 回归：多字节短 token（中文单字 3 字节）曾因按字节 +1 步进
    /// 切在多字节字符中间而 panic。多字节 needle 直接走子串包含，不 panic。
    #[test]
    fn multibyte_tokens_never_panic_and_match_by_containment() {
        assert!(contains_word("中文", "中"));
        assert!(contains_word("中文字段", "中"));
        assert!(contains_word("abc中x中", "中"));
        assert!(!contains_word("abc", "中"));
        assert!(contains_word("搜索文件内容", "文件"));
        assert!(contains_word("😀😀😀", "😀"));
        // ASCII 短 token 的单词边界语义保持不变。
        assert!(!contains_word("exact", "exa"));
        assert!(contains_word("exa search", "exa"));
        assert!(contains_word("exa,search", "exa"));
    }

    /// 回归：中文 query 端到端检索不得 panic，且能命中描述里带中文的工具。
    #[test]
    fn chinese_query_ranks_matching_entries_without_panic() {
        let entries = vec![
            entry("Bash", "在终端执行命令，例如运行构建脚本或测试。"),
            entry("Read", "读取文件内容，支持按行范围读取。"),
            entry("Grep", "Search file contents with regex."),
        ];
        let hits = rank_entries(entries, "读取文件", 10);
        assert_eq!(hits.first().map(|h| h.name.as_str()), Some("Read"));
        // 单字中文 token 同样不得 panic。
        let single = rank_entries(sample_entries(), "中", 10);
        assert!(single.is_empty());
    }

    /// 回归：MCP server 名在工具名里（`mcp__exa__web_search_exa`），
    /// 查 "exa" 必须命中它，而不是被 "exact" 之类的噪声挤掉。
    #[test]
    fn a_mcp_server_name_is_searchable() {
        let entries = vec![
            entry(
                "mcp__exa__web_search_exa",
                "Search the web and return page content.",
            ),
            entry("CodebaseSearch", "Find the exact string in the codebase."),
        ];
        let hits = rank_entries(entries, "exa", 10);
        assert_eq!(
            hits.first().map(|h| h.name.as_str()),
            Some("mcp__exa__web_search_exa"),
            "server 名必须能直接搜到"
        );
    }

    /// 缓存稳定性的核心不变量：消息进行中发现的工具不会立刻改变短名单，
    /// 必须等到下一条用户消息调用 begin_message_epoch 才可见。
    #[test]
    fn sticky_set_is_frozen_until_the_next_message_epoch() {
        let _guard = sticky_guard();
        reset_discovered_tools();

        record_discovered_tools(&["git_branch".to_string()]);
        assert!(discovered_tools_snapshot().is_empty());

        begin_message_epoch();
        assert_eq!(discovered_tools_snapshot(), vec!["git_branch".to_string()]);

        // 同一条消息内再发现工具，快照保持不变。
        record_discovered_tools(&["cron".to_string()]);
        assert_eq!(discovered_tools_snapshot(), vec!["git_branch".to_string()]);

        begin_message_epoch();
        assert_eq!(
            discovered_tools_snapshot(),
            vec!["cron".to_string(), "git_branch".to_string()]
        );
    }

    #[test]
    fn sticky_set_dedups_to_newest_and_stays_bounded() {
        let _guard = sticky_guard();
        reset_discovered_tools();

        record_discovered_tools(&["a".to_string(), "b".to_string(), "a".to_string()]);
        begin_message_epoch();
        // 快照最新优先，重复项只留一份。
        assert_eq!(
            discovered_tools_snapshot(),
            vec!["a".to_string(), "b".to_string()]
        );

        let bulk: Vec<String> = (0..DISCOVERED_CAP + 50)
            .map(|i| format!("t{}", i))
            .collect();
        record_discovered_tools(&bulk);
        begin_message_epoch();
        assert_eq!(discovered_tools_snapshot().len(), DISCOVERED_TRIM_TO);
    }
}

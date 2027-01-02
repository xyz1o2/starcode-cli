use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentTerminateMode {
    #[serde(rename = "ERROR")]
    Error,
    #[serde(rename = "TIMEOUT")]
    Timeout,
    #[serde(rename = "GOAL")]
    Goal,
    #[serde(rename = "MAX_TURNS")]
    MaxTurns,
    #[serde(rename = "ABORTED")]
    Aborted,
    #[serde(rename = "ERROR_NO_COMPLETE_TASK_CALL")]
    ErrorNoCompleteTaskCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputObject {
    pub result: String,
    pub terminate_reason: AgentTerminateMode,
}

pub type AgentInputs = HashMap<String, serde_json::Value>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteAgentInputs {
    pub query: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentActivityEvent {
    pub is_subagent_activity_event: bool,
    pub agent_name: String,
    pub event_type: SubagentEventType,
    pub data: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubagentEventType {
    #[serde(rename = "TOOL_CALL_START")]
    ToolCallStart,
    #[serde(rename = "TOOL_CALL_END")]
    ToolCallEnd,
    #[serde(rename = "THOUGHT_CHUNK")]
    ThoughtChunk,
    #[serde(rename = "ERROR")]
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaseAgentDefinition {
    pub name: String,
    pub display_name: Option<String>,
    pub description: String,
    pub input_config: InputConfig,
    pub output_config: Option<OutputConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalAgentDefinition {
    #[serde(flatten)]
    pub base: BaseAgentDefinition,
    pub kind: AgentKind,
    pub prompt_config: PromptConfig,
    pub model_config: ModelConfig,
    pub run_config: RunConfig,
    pub tool_config: Option<ToolConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteAgentDefinition {
    #[serde(flatten)]
    pub base: BaseAgentDefinition,
    pub kind: AgentKind,
    pub agent_card_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentKind {
    #[serde(rename = "local")]
    Local,
    #[serde(rename = "remote")]
    Remote,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AgentDefinition {
    Local(LocalAgentDefinition),
    Remote(RemoteAgentDefinition),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptConfig {
    pub system_prompt: Option<String>,
    pub initial_messages: Option<Vec<Content>>,
    pub query: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Content {
    Text(TextContent),
    FunctionCall(FunctionCallContent),
    FunctionResponse(FunctionResponseContent),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextContent {
    pub role: String,
    pub parts: Vec<Part>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Part {
    Text { text: String },
    InlineData { inline_data: InlineData },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InlineData {
    pub mime_type: String,
    pub data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCallContent {
    pub role: String,
    pub function_call: FunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub args: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionResponseContent {
    pub role: String,
    pub function_response: FunctionResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionResponse {
    pub name: String,
    pub response: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolConfig {
    pub tools: Vec<ToolReference>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolReference {
    String(String),
    Object(FunctionDeclaration),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionDeclaration {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputConfig {
    pub inputs: HashMap<String, InputField>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputField {
    pub description: String,
    pub field_type: FieldType,
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FieldType {
    #[serde(rename = "string")]
    String,
    #[serde(rename = "number")]
    Number,
    #[serde(rename = "boolean")]
    Boolean,
    #[serde(rename = "integer")]
    Integer,
    #[serde(rename = "string[]")]
    StringArray,
    #[serde(rename = "number[]")]
    NumberArray,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputConfig {
    pub output_name: String,
    pub description: String,
    pub schema: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelConfig {
    pub model: String,
    pub temp: f64,
    pub top_p: f64,
    pub thinking_budget: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunConfig {
    pub max_time_minutes: u64,
    pub max_turns: Option<i32>,
}

// ── 多 Agent 编排扩展类型 ────────────────────────────────────────────
// sub-agents.mdx §AgentTool 输入参数 + coordinator-and-swarm.mdx

/// 命名 SubAgent 类型（built-in agent definitions）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum SubagentType {
    GeneralPurpose,
    Explorer,
    Analyzer,
    Editor,
    CodeReviewer,
    Custom(String),
}

impl From<String> for SubagentType {
    fn from(value: String) -> Self {
        Self::from_name(&value).unwrap_or(Self::Custom(value))
    }
}

impl From<SubagentType> for String {
    fn from(value: SubagentType) -> Self {
        value.as_str().to_owned()
    }
}

impl SubagentType {
    /// 序列化用的 slug（与 `#[serde(rename_all = "snake_case")]` 一致）
    pub fn as_str(&self) -> &str {
        match self {
            Self::Custom(name) => name,
            Self::GeneralPurpose => "general_purpose",
            Self::Explorer => "explorer",
            Self::Analyzer => "analyzer",
            Self::Editor => "editor",
            Self::CodeReviewer => "code_reviewer",
        }
    }

    /// 用户可见名称（对标 `AgentTool/UI.tsx::userFacingName`）
    ///
    /// 参考实现把内置的 general-purpose agent 显示为 "Agent"，
    /// 自定义类型则原样显示 slug。
    pub fn user_facing_name(&self) -> &str {
        match self {
            Self::Custom(name) => name,
            Self::GeneralPurpose => "Agent",
            Self::Explorer => "Explore",
            Self::Analyzer => "Analyze",
            Self::Editor => "Edit",
            Self::CodeReviewer => "Review",
        }
    }

    /// 是否为自定义（非内置 general-purpose）类型（对标 `isCustomSubagentType`）
    pub fn is_custom(&self) -> bool {
        !matches!(self, Self::GeneralPurpose)
    }

    /// 把模型 / skill frontmatter 给的任意写法解析成子代理类型。
    ///
    /// 全仓库唯一的别名归一入口：agent 参数归一（tool_executor）和 skill
    /// frontmatter `agent:` 字段（skill.rs）都走这里，各自不再维护别名表。
    /// 归一规则不枚举别名：小写并丢弃 `_`/`-`/空格后，与每个变体自身的 slug
    /// 和展示名比对 —— 精确相等或前缀命中（前缀至少 4 个字符，避免 "ana"
    /// 这类截断猜错方向）。
    /// 未识别返回 None：自定义 agent 的名字由调用方原样透传。
    pub fn from_name(raw: &str) -> Option<Self> {
        let canon = |s: &str| -> String {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect()
        };
        let target = canon(raw);
        if target.len() < 4 {
            return None;
        }
        let normalized = raw.to_ascii_lowercase().replace(['-', ' '], "_");
        if let Some(kind) = match normalized.as_str() {
            "general_purpose" => Some(Self::GeneralPurpose),
            "explorer" => Some(Self::Explorer),
            "analyzer" => Some(Self::Analyzer),
            "editor" => Some(Self::Editor),
            "code_reviewer" => Some(Self::CodeReviewer),
            _ => None,
        } {
            return Some(kind);
        }
        for variant in [
            Self::GeneralPurpose,
            Self::Explorer,
            Self::Analyzer,
            Self::Editor,
            Self::CodeReviewer,
        ] {
            let slug = canon(variant.as_str());
            let display = canon(variant.user_facing_name());
            if slug == target
                || display == target
                || slug.starts_with(&target)
                || display.starts_with(&target)
                || target.starts_with(&slug)
                || target.starts_with(&display)
            {
                return Some(variant);
            }
        }
        None
    }
}

/// `Option<SubagentType>` 的用户可见标签：`None` 代表 fork（继承父上下文）
pub fn agent_type_label(subagent_type: Option<&SubagentType>) -> &str {
    match subagent_type {
        Some(t) => t.user_facing_name(),
        None => "Fork",
    }
}

/// 搜索广度档位（Agent 工具的 `search_breadth` 参数）。
///
/// 三档只影响 Explore 的预算（轮数、请求数、时间、工具调用次数），
/// 不改变模型、provider 或工具集合；`scope` 文字里写了广度但未传该参数时，
/// 由 [`SearchBreadth::from_scope_text`] 作为兜底解析，解析不到按 `Medium`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SearchBreadth {
    Quick,
    #[default]
    Medium,
    VeryThorough,
}

impl SearchBreadth {
    /// 规范名：quick / medium / very_thorough（序列化与提示词共用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Medium => "medium",
            Self::VeryThorough => "very_thorough",
        }
    }

    /// 解析模型/配置给出的任意写法；未识别返回 None，由调用方回退 `Medium`。
    ///
    /// 规则：小写、丢弃 `_`/`-`/空格后做前缀命中（至少 4 个字符），
    /// 避免 "q"/"v" 这类截断猜错方向；"very thorough" 与 "very_thorough" 都归到同一档。
    pub fn from_name(raw: &str) -> Option<Self> {
        let canon = |s: &str| -> String {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect()
        };
        let target = canon(raw);
        if target.len() < 4 {
            return None;
        }
        for (variant, aliases) in [
            (Self::Quick, &["quick", "fast"][..]),
            (Self::Medium, &["medium", "normal", "default"][..]),
            (
                Self::VeryThorough,
                &["verythorough", "thorough", "deep", "exhaustive"][..],
            ),
        ] {
            for alias in aliases {
                let canonical = canon(alias);
                if canonical == target
                    || canonical.starts_with(&target)
                    || target.starts_with(&canonical)
                {
                    return Some(variant);
                }
            }
        }
        None
    }

    /// 从 `scope`/`prompt` 文字里找广度提示；找不到返回 None（调用方按 `Medium`）。
    ///
    /// 只做**独立的词或短语**匹配：命中的短语前后紧邻的字符不能是 ASCII 字母、数字或
    /// 下划线（`is_ascii_alphanumeric() || '_'`）。这样 "quick fix" 这类无关短语不会被
    /// 误判，`EXPLORER_BUDGET_VERY_THOROUGH` / `explorer_budget_very_thorough` /
    /// `very_thoroughly` / `quick_search_count` 这类标识符内部子串也不会命中。
    ///
    /// 优先级：very thorough > quick > medium > 宽范围措辞兜底（→ very_thorough）。
    /// 显式广度短语优先于宽范围措辞：同时写了 "quick search" 与 "trace the whole flow"
    /// 仍按 quick。宽范围兜底只认独立词，不认标识符子串。
    pub fn from_scope_text(text: &str) -> Option<Self> {
        let lowered = text.to_ascii_lowercase();
        // 按边界切出「词」：字母/数字/下划线构成词，其余（空格、连字符、标点）是分隔符。
        // 注意连字符在 "very-thorough" 里是分隔符，所以该短语的两个词都能命中。
        let is_word_char = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let words: Vec<&str> = lowered
            .split(|c: char| !is_word_char(c))
            .filter(|w| !w.is_empty())
            .collect();

        // 短语匹配：needle 的每个词都必须按顺序、连续地作为独立词出现。
        let has_phrase = |needle: &str| -> bool {
            let needle_words: Vec<&str> = needle
                .split(|c: char| !is_word_char(c))
                .filter(|w| !w.is_empty())
                .collect();
            if needle_words.is_empty() {
                return false;
            }
            words
                .windows(needle_words.len())
                .any(|window| window == needle_words.as_slice())
        };

        if has_phrase("very thorough") || has_phrase("very_thorough") || has_phrase("very-thorough")
        {
            return Some(Self::VeryThorough);
        }
        // "quick" 只在搜索语境下才算广度，例如 "quick search"/"quick lookup"。
        if has_phrase("quick search") || has_phrase("quick lookup") || has_phrase("quick scan") {
            return Some(Self::Quick);
        }
        if has_phrase("medium search")
            || has_phrase("medium lookup")
            || has_phrase("search breadth: medium")
        {
            return Some(Self::Medium);
        }
        // 未显式写档位：宽范围/全流程调查措辞按 very_thorough 处理，避免「16 轮就 partial」。
        // 宽范围匹配只在「非路径的 prose token」上进行：`src/pipeline.rs` 这类路径里的
        // `pipeline`、`whole_word` 这类标识符都不能当成调查措辞。中文（及日文共用汉字）
        // 措辞没有空格分词，另行按独立短语匹配，见 `is_broad_scope_text_zh`。
        let (prose_tokens, path_like) = broad_scope_prose_tokens(&lowered);
        if Self::is_broad_scope_text(&lowered, &prose_tokens, path_like) {
            return Some(Self::VeryThorough);
        }
        None
    }

    /// 宽范围调查措辞（未显式写档位时的兜底）。
    ///
    /// `lowered` 是已小写的原文（中文短语匹配用）；`prose_tokens` 是去掉路径 chunk 后、
    /// 按空白切分的 token（保留 `_`/`-` 内部结构，所以 `whole_word` 不会被拆成 `whole`）；
    /// `path_like` 是文本中带 `/` 的路径 chunk 数。
    /// 英文判定信号：
    /// - 明确广度限定词：`entire` / `whole` / `comprehensive` / `exhaustive` / `complete`；
    /// - 流程追踪：`trace` / `flow` / `pipeline` / `walkthrough` / `end-to-end` / `walk-through`，
    ///   或短语 `end to end` / `walk through` / `map out`；
    /// - 调查/审计：`investigate` / `audit` 且伴随多子系统信号（≥2 个路径 chunk）。
    /// 中文信号见 [`Self::is_broad_scope_text_zh`]。
    fn is_broad_scope_text(lowered: &str, prose_tokens: &[String], path_like: usize) -> bool {
        if Self::is_broad_scope_text_en(prose_tokens, path_like) {
            return true;
        }
        Self::is_broad_scope_text_zh(lowered, path_like)
    }

    fn is_broad_scope_text_en(prose_tokens: &[String], path_like: usize) -> bool {
        let has = |needle: &str| prose_tokens.iter().any(|t| t == needle);
        if ["entire", "whole", "comprehensive", "exhaustive", "complete"]
            .iter()
            .any(|n| has(n))
        {
            return true;
        }
        if [
            "trace",
            "flow",
            "pipeline",
            "walkthrough",
            "end-to-end",
            "walk-through",
        ]
        .iter()
        .any(|n| has(n))
        {
            return true;
        }
        // 多词短语：token 已按空白切分，用带空格的连接串匹配。
        let joined = format!(" {} ", prose_tokens.join(" "));
        if joined.contains(" end to end ")
            || joined.contains(" walk through ")
            || joined.contains(" map out ")
        {
            return true;
        }
        if ["investigate", "audit"].iter().any(|n| has(n)) && path_like >= 2 {
            return true;
        }
        false
    }

    /// 中文（以及日文共用汉字）宽范围措辞判定。
    ///
    /// 中文没有空格分词，`broad_scope_prose_tokens` 会把整段中文当成一个 token，
    /// 上面的英文词表对它无效。这里直接对原文做**独立短语**子串匹配：ASCII 标识符与
    /// 路径 chunk 里不含汉字，所以 `src/pipeline.rs`、`EXPLORER_BUDGET_VERY_THOROUGH`
    /// 这类内容不可能命中中文短语，也不需要再按 token 边界过滤。
    ///
    /// 四类信号（与英文规则同构，宁可少误判也不让窄任务升档）：
    /// 1. 流程追踪强信号（单独出现即命中，对应英文 trace/flow/pipeline/walkthrough/end-to-end）：
    ///    `全流程` / `全链路` / `全貌` / `端到端` / `调用链` / `调用关系` / `数据流`；
    /// 2. 流程追踪弱信号（对应英文 trace/flow 的动词用法）：`梳理` / `追踪` / `走查` /
    ///    `通读` / `链路` —— 单独出现不命中，必须满足其一：
    ///    - 同时出现**强调查语境词**（流程/子系统/数据流/入口/项目/仓库/代码库/体系/架构/
    ///      审计/调研/调查/排查）或 ≥2 个路径 chunk；
    ///    - 或同时出现 ≥2 个不同的弱信号（如「梳理……链路」表示跨环节梳理）。
    ///    因此「梳理一下 src/auth.rs 的 login 逻辑」「追踪这个函数的调用者」「通读这个文件」
    ///    「查一下这个模块的链路」这类单文件窄任务只有单个弱信号，不命中；
    ///    注意这里刻意不复用下方 `CONTEXT`：`调用`/`模块` 以及弱信号词自身都太泛，
    ///    会把「追踪这个函数的调用者」「这个模块的链路」误判成宽范围；
    /// 3. 广度限定词（对应英文 entire/whole/comprehensive/complete）：
    ///    `整个` / `整体` / `全部` / `完整` / `全面` / `所有` / `全量` / `全体` / `網羅的` /
    ///    `包括的` 必须同时出现「调查语境词」（流程/模块/子系统/调用/数据流/链路/梳理/追踪/
    ///    走查/通读/审计/调研/调查/排查/分析/入口/项目/仓库/代码库/组件/体系/架构）或
    ///    ≥2 个路径 chunk 才命中 —— 「列出全部函数名」「读整个文件」「整体测试」这类窄任务
    ///    只有限定词、没有调查语境，不命中；
    /// 4. 枚举类限定词 `逐行` / `逐个` / `逐一` / `每一处` / `每一个`：必须伴随流程/结构语境
    ///    （流程/模块/子系统/调用/数据流/链路/梳理/追踪/走查/通读/入口）或 ≥2 个路径 chunk，
    ///    单独的「逐行分析这个函数」「逐一检查警告」不命中；
    /// 5. 调查/审计类 `审计` / `審計` / `调研` / `调查` / `調查` / `排查` / `分析` / `監査` /
    ///    `調査`：与英文 investigate/audit 一致，必须伴随 ≥2 个路径 chunk。
    ///
    /// 注意：强信号里不含 `链路`/`梳理`/`追踪`，避免「查一下这个模块的链路」这类单文件
    /// 任务被无门槛升到 VeryThorough；宽范围措辞仍由 `全链路`/`调用链`/`调用关系` 等覆盖。
    fn is_broad_scope_text_zh(text: &str, path_like: usize) -> bool {
        const FLOW_STRONG: &[&str] = &[
            "全流程",
            "全链路",
            "全貌",
            "端到端",
            "调用链",
            "调用关系",
            "数据流",
        ];
        // 弱信号：单独出现不命中，需强调查语境或 ≥2 路径 chunk 或 ≥2 个弱信号。
        const FLOW_WEAK: &[&str] = &["梳理", "追踪", "走查", "通读", "链路"];
        // 弱信号可搭配的强调查语境词（不含 `调用`/`模块`/弱信号词自身等泛词）。
        const WEAK_CONTEXT: &[&str] = &[
            "流程",
            "子系统",
            "数据流",
            "入口",
            "项目",
            "仓库",
            "代码库",
            "体系",
            "架构",
            "审计",
            "调研",
            "调查",
            "排查",
        ];
        const BREADTH: &[&str] = &[
            "整个",
            "整体",
            "全部",
            "完整",
            "全面",
            "所有",
            "全量",
            "全体",
            "網羅的",
            "包括的",
        ];
        const ENUM_BREADTH: &[&str] = &["逐行", "逐个", "逐一", "每一处", "每一个"];
        // 广度限定词可搭配的调查语境词。
        const CONTEXT: &[&str] = &[
            "流程",
            "模块",
            "子系统",
            "调用",
            "数据流",
            "链路",
            "梳理",
            "追踪",
            "走查",
            "通读",
            "审计",
            "调研",
            "调查",
            "排查",
            "分析",
            "入口",
            "项目",
            "仓库",
            "代码库",
            "组件",
            "体系",
            "架构",
        ];
        // 枚举类限定词只认流程/结构语境，避免「逐行分析这个函数」这类窄任务升档。
        const ENUM_CONTEXT: &[&str] = &[
            "流程",
            "模块",
            "子系统",
            "调用",
            "数据流",
            "链路",
            "梳理",
            "追踪",
            "走查",
            "通读",
            "入口",
        ];
        const INVESTIGATE: &[&str] = &[
            "审计", "審計", "调研", "调查", "調查", "排查", "分析", "監査", "調査",
        ];
        let has_any = |needles: &[&str]| needles.iter().any(|n| text.contains(n));

        if has_any(FLOW_STRONG) {
            return true;
        }
        // 弱信号单独出现不命中，必须满足其一：
        // - 同时出现强调查语境词（WEAK_CONTEXT）或 ≥2 个路径 chunk；
        // - 或同时出现 ≥2 个不同的弱信号（「梳理……链路」表示跨环节梳理）。
        // 这样「梳理一下 src/auth.rs 的 login 逻辑」「追踪这个函数的调用者」「通读这个文件」
        // 「查一下这个模块的链路」这类单文件窄任务不会升档。
        let weak_hits = FLOW_WEAK.iter().filter(|n| text.contains(**n)).count();
        if weak_hits > 0 && (has_any(WEAK_CONTEXT) || path_like >= 2 || weak_hits >= 2) {
            return true;
        }
        if has_any(BREADTH) && (has_any(CONTEXT) || path_like >= 2) {
            return true;
        }
        if has_any(ENUM_BREADTH) && (has_any(ENUM_CONTEXT) || path_like >= 2) {
            return true;
        }
        if has_any(INVESTIGATE) && path_like >= 2 {
            return true;
        }
        false
    }
}

/// 从已小写的文本里提取「非路径 prose token」与路径 chunk 数。
///
/// 规则：
/// - 先按空白切成 chunk，去掉常见句读标点（`,` `;` `:` 括号引号 等）；
/// - 含 `/` 的 chunk 视为路径（如 `src/llm/`、`src/pipeline.rs`），不计入 prose；
///   末尾的 `.` 若是句号则去掉，避免 `flow.` 漏判；
/// - 返回的 token 保留 `_` 与 `-`（`whole_word` 不会变成 `whole`，`end-to-end` 保持整体）。
fn broad_scope_prose_tokens(lowered: &str) -> (Vec<String>, usize) {
    let mut tokens = Vec::new();
    let mut path_like = 0usize;
    for chunk in lowered.split_whitespace() {
        let cleaned = chunk.trim_matches(|c: char| {
            matches!(
                c,
                ',' | ';'
                    | ':'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '"'
                    | '\''
                    | '!'
                    | '?'
                    | '`'
                    | '。'
                    | '，'
                    | '；'
                    | '：'
                    | '（'
                    | '）'
                    | '【'
                    | '】'
            )
        });
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.contains('/') {
            path_like += 1;
            continue;
        }
        let cleaned = cleaned.trim_end_matches('.');
        if cleaned.is_empty() {
            continue;
        }
        tokens.push(cleaned.to_string());
    }
    (tokens, path_like)
}

/// Agent 隔离模式（isolation 参数）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentIsolation {
    None,
    Worktree,
}

/// Agent 执行模式（sync/async/fork 三条路径）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentExecutionMode {
    Sync,
    Async,
    Fork,
}

/// AgentTool 完整输入参数（AgentTool fullInputSchema）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentToolFullInput {
    /// 必填：3-5 词短描述，用于 UI/spinner/通知摘要
    pub description: String,
    /// 必填：完整任务说明
    pub prompt: String,
    /// 命名 Agent 类型（省略时默认 GeneralPurpose 或走 fork）
    pub subagent_type: Option<SubagentType>,
    /// agent 名称，供 SendMessage 按 name 寻址
    pub name: Option<String>,
    /// 隔离模式
    pub isolation: Option<AgentIsolation>,
    /// 模型覆盖
    pub model: Option<String>,
    /// 已结束子代理的上下文来源 ID。
    #[serde(default)]
    pub resume: Option<String>,
    /// 子代理本次调用的思考力度；None 表示由调用方补全继承档位。
    #[serde(default)]
    pub effort: Option<crate::types::ThinkingEffort>,
    /// 搜索广度档位；None 表示未指定，由调用方按 scope 文字兜底或回退 `Medium`。
    #[serde(default)]
    pub search_breadth: Option<SearchBreadth>,
    /// 显式请求后台异步执行
    pub background: Option<bool>,
    /// 最大轮次数
    pub max_rounds: Option<u32>,
    /// 执行器注入的调用方深度，不属于模型参数。
    #[serde(default, rename = "_parent_depth")]
    pub parent_depth: usize,
    /// 总时间预算（秒）；默认 Explorer 180 秒，其他 600 秒。
    #[serde(default)]
    pub time_budget_secs: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 全部别名写法必须落到与旧硬编码表相同的变体 —— 两个调用方
    /// （tool_executor / skill.rs）删表前靠这套用例圈行为。
    #[test]
    fn from_name_covers_every_previous_alias_arm() {
        use SubagentType::*;
        for (raw, expected) in [
            ("general_purpose", GeneralPurpose),
            ("generalpurpose", GeneralPurpose),
            ("general", GeneralPurpose),
            ("general-purpose", GeneralPurpose),
            ("GeneralPurpose", GeneralPurpose),
            ("explorer", Explorer),
            ("explore", Explorer),
            ("Explore", Explorer),
            ("analyzer", Analyzer),
            ("analyze", Analyzer),
            ("editor", Editor),
            ("edit", Editor),
            ("code_reviewer", CodeReviewer),
            ("codereviewer", CodeReviewer),
            ("reviewer", CodeReviewer),
            ("review", CodeReviewer),
            ("Code Reviewer", CodeReviewer),
        ] {
            assert_eq!(
                SubagentType::from_name(raw),
                Some(expected.clone()),
                "{raw:?} 必须归一到 {expected:?}"
            );
        }
    }

    /// 未识别（自定义 agent）或过短截断必须返回 None，调用方才能透传。
    #[test]
    fn from_name_rejects_custom_names_and_short_prefixes() {
        assert_eq!(SubagentType::from_name("my_custom_agent"), None);
        assert_eq!(SubagentType::from_name("ana"), None);
        assert_eq!(SubagentType::from_name(""), None);
    }

    /// 广度文字兜底解析只认独立的词/短语，不命中标识符内部子串。
    ///
    /// 反例：`EXPLORER_BUDGET_VERY_THOROUGH` 里的 `very_thorough` 曾被误判成
    /// VeryThorough 档位（真实模型验证场景 5，导致 Explore 预算被错误提高到 64 请求）。
    #[test]
    fn from_scope_text_rejects_identifier_substrings() {
        for text in [
            "EXPLORER_BUDGET_VERY_THOROUGH",
            "explorer_budget_very_thorough",
            "very_thoroughly",
            "quick_search_count",
            "QUICK_SEARCH",
            "medium_search_count",
        ] {
            assert_eq!(
                SearchBreadth::from_scope_text(text),
                None,
                "{text:?} 是标识符/单词内部子串，不得命中"
            );
        }
    }

    /// 独立的短语/词仍应命中三档，且大小写不敏感。
    #[test]
    fn from_scope_text_matches_standalone_phrases() {
        for (text, expected) in [
            ("very thorough", SearchBreadth::VeryThorough),
            ("very_thorough", SearchBreadth::VeryThorough),
            ("very-thorough", SearchBreadth::VeryThorough),
            ("do a very thorough search", SearchBreadth::VeryThorough),
            ("VERY THOROUGH", SearchBreadth::VeryThorough),
            ("quick search", SearchBreadth::Quick),
            ("quick lookup", SearchBreadth::Quick),
            ("quick scan", SearchBreadth::Quick),
            ("Quick Search", SearchBreadth::Quick),
            ("medium search", SearchBreadth::Medium),
            ("medium lookup", SearchBreadth::Medium),
            ("search breadth: medium", SearchBreadth::Medium),
        ] {
            assert_eq!(
                SearchBreadth::from_scope_text(text),
                Some(expected),
                "{text:?} 应解析为 {expected:?}"
            );
        }
    }

    /// 原有优先级保持不变：very thorough > quick > medium；无关短语与空串不命中。
    #[test]
    fn from_scope_text_keeps_priority_and_ignores_unrelated_phrases() {
        // 同时出现 very thorough 与 quick search 时，very thorough 优先。
        assert_eq!(
            SearchBreadth::from_scope_text("do a very thorough search, not just quick search"),
            Some(SearchBreadth::VeryThorough)
        );
        // quick 与 medium 同时出现时，quick 优先。
        assert_eq!(
            SearchBreadth::from_scope_text("quick search; search breadth: medium"),
            Some(SearchBreadth::Quick)
        );
        // 非搜索语境的词不命中。
        for text in ["quick fix", "a thorough review", "", "no breadth hint here"] {
            assert_eq!(
                SearchBreadth::from_scope_text(text),
                None,
                "{text:?} 不应命中"
            );
        }
    }

    /// 宽范围措辞（trace / 全流程 / entire / whole / pipeline / audit 等）在未显式写档位时
    /// 解析到 very_thorough，避免宽范围 Explore 在 16 轮就撞轮数上限而判 partial。
    #[test]
    fn from_scope_text_maps_broad_scope_wording_to_very_thorough() {
        for text in [
            "Investigate the runtime entry and UI/agent communication flow of this Rust project",
            "Trace entry and UI-agent flow from src/main.rs to src/agent/agent_loop.rs",
            "Trace LLM tools and permissions across src/llm/ and src/core/tools/",
            "Analyze the entire request pipeline end to end",
            "Audit the whole permission chain in src/core/policy/ and src/runtime/",
            "Walk through the full flow of steering messages",
            "Comprehensive survey of the agent loop",
            "Exhaustive review of retries",
            "Map out the tool routing pipeline",
            "Investigate three connected subsystems: src/llm/, src/core/tools/, src/core/policy/",
        ] {
            assert_eq!(
                SearchBreadth::from_scope_text(text),
                Some(SearchBreadth::VeryThorough),
                "{text:?} 是宽范围措辞，应解析为 VeryThorough"
            );
        }
    }

    /// 宽范围兜底不得命中标识符子串（常量名 / 函数名 / 字段名）与窄范围任务。
    #[test]
    fn from_scope_text_broad_scope_does_not_hit_identifiers_or_narrow_tasks() {
        for text in [
            // 标识符内部子串
            "EXPLORER_BUDGET_VERY_THOROUGH",
            "explorer_budget_very_thorough",
            "traced_flow_count",
            "pipeline_config",
            "whole_word",
            "complete_name",
            "src/pipeline.rs",
            // 窄范围/单点任务不应被判成宽范围
            "Read src/auth.rs and report the login function",
            "Locate alpha in a.rs",
            "Find the callers of register_tool",
            "x",
            "",
        ] {
            assert_eq!(
                SearchBreadth::from_scope_text(text),
                None,
                "{text:?} 不应被判成宽范围"
            );
        }
    }

    /// 显式广度短语优先于宽范围措辞：同时写 quick search 与 trace the whole flow 仍按 quick。
    #[test]
    fn explicit_breadth_phrase_wins_over_broad_scope_wording() {
        assert_eq!(
            SearchBreadth::from_scope_text("quick search; trace the whole flow"),
            Some(SearchBreadth::Quick)
        );
        assert_eq!(
            SearchBreadth::from_scope_text(
                "search breadth: medium; investigate the entire pipeline"
            ),
            Some(SearchBreadth::Medium)
        );
    }

    /// 中文宽范围措辞：流程追踪强信号单独命中；广度/枚举限定词需调查语境；
    /// 调查/审计类需 ≥2 个路径 chunk。命中后同样解析到 very_thorough。
    #[test]
    fn from_scope_text_maps_chinese_broad_scope_wording_to_very_thorough() {
        for text in [
            // 流程追踪强信号
            "梳理这个项目从入口到工具执行的全流程",
            "追踪一次请求从入口到渲染的全链路",
            "追踪调用链：入口函数到最后执行",
            "画出工具注册与调用的调用关系图",
            "端到端梳理会话消息的数据流",
            "通读整个 agent 循环，给出架构总结",
            "走查权限确认流程",
            "梳理工具路由与权限检查的链路",
            "了解仓库全貌",
            // 广度限定词 + 调查语境
            "完整梳理这次改造涉及的所有模块",
            "全面分析入口和渲染流程",
            "分析整个项目的入口和工具",
            "调研所有子系统如何协作",
            "找出全部调用该函数的模块",
            "查看整个权限链路的调用关系",
            // 枚举类限定词 + 流程语境
            "逐行通读入口文件的调用流程",
            "逐行走查入口流程",
            "检查每一处调用链",
            // 调查/审计类 + ≥2 路径 chunk
            "审计 src/core/policy/ 和 src/runtime/ 两个子系统",
            "调查 src/llm/ 与 src/core/tools/ 如何协作",
            "分析 src/llm/ 和 src/core/tools/ 的交互",
            "调研 src/agent/ 与 src/runtime/ 的关系",
            // 日文共用汉字
            "コードベース全体を網羅的に調査してください src/llm/ src/core/tools/",
        ] {
            assert_eq!(
                SearchBreadth::from_scope_text(text),
                Some(SearchBreadth::VeryThorough),
                "{text:?} 是中文宽范围措辞，应解析为 VeryThorough"
            );
        }
    }

    /// 中文窄任务、只有限定词没有调查语境、标识符/路径里的 ASCII 内容都不应命中。
    #[test]
    fn from_scope_text_chinese_narrow_tasks_and_identifiers_return_none() {
        for text in [
            // 窄任务
            "找出 parse_config 定义在哪个文件哪一行",
            "修复 quick fix：登录按钮没有反应",
            "列出全部函数名",
            "列出所有公开函数",
            "读整个文件并总结",
            "完整贴出这个函数的代码",
            "逐行分析这个函数",
            "逐一检查这些编译警告",
            "审计这个函数",
            "分析 src/auth.rs 的 login 函数",
            "调查为什么登录失败",
            // 只有 ASCII 标识符/路径，无中文宽范围措辞
            "EXPLORER_BUDGET_VERY_THOROUGH",
            "src/pipeline.rs",
            "查看 src/pipeline.rs 的实现",
            "检查 EXPLORER_BUDGET_VERY_THOROUGH 常量",
            // 中英混排窄任务
            "find the login function in src/auth.rs 并说明作用",
            "",
        ] {
            assert_eq!(
                SearchBreadth::from_scope_text(text),
                None,
                "{text:?} 是窄任务/标识符，不应被判成宽范围"
            );
        }
    }

    /// 中英混排：中文宽范围措辞命中，含路径/标识符的英文部分不干扰；
    /// 显式英文广度短语仍优先于中文宽范围措辞。
    #[test]
    fn chinese_broad_scope_with_identifiers_and_explicit_phrase_priority() {
        assert_eq!(
            SearchBreadth::from_scope_text(
                "梳理 src/pipeline.rs 和 EXPLORER_BUDGET_VERY_THOROUGH 的全流程"
            ),
            Some(SearchBreadth::VeryThorough)
        );
        assert_eq!(
            SearchBreadth::from_scope_text("Trace the 全流程 of messages"),
            Some(SearchBreadth::VeryThorough)
        );
        assert_eq!(
            SearchBreadth::from_scope_text("quick search 全流程"),
            Some(SearchBreadth::Quick)
        );
        assert_eq!(
            SearchBreadth::from_scope_text("search breadth: medium; 全面梳理调用链"),
            Some(SearchBreadth::Medium)
        );
        assert_eq!(
            SearchBreadth::from_scope_text("very thorough: 找出定义"),
            Some(SearchBreadth::VeryThorough)
        );
    }

    /// 中文弱信号词（梳理/追踪/走查/通读/链路）必须伴随调查语境或 ≥2 个路径 chunk，
    /// 不能把单文件窄任务无门槛升到 VeryThorough。
    #[test]
    fn chinese_weak_flow_signals_do_not_upgrade_narrow_tasks() {
        for text in [
            "梳理一下 src/auth.rs 的 login 逻辑",
            "梳理一下 src/auth.rs 的 login 函数",
            "追踪这个函数的调用者",
            "通读这个文件",
            "走查一下这个函数",
            "查一下 src/auth.rs 的链路",
        ] {
            let parsed = SearchBreadth::from_scope_text(text);
            assert!(
                parsed.is_none(),
                "{text:?} 是单文件窄任务，不应被判为 VeryThorough（实际 {parsed:?}）"
            );
        }
        // 弱信号 + 调查语境 / 多路径仍命中。
        for text in [
            "梳理这个项目从入口到工具执行的全流程",
            "追踪整个项目的调用链路",
            "梳理工具路由与权限检查的链路",
            "追踪 src/llm/ 和 src/core/tools/ 之间的调用",
            "通读整个 agent 循环，给出架构总结",
        ] {
            assert_eq!(
                SearchBreadth::from_scope_text(text),
                Some(SearchBreadth::VeryThorough),
                "{text:?} 带调查语境/多路径，应解析为 VeryThorough"
            );
        }
    }
}

/// SubAgent 权限模式（permissionMode）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SubagentPermissionMode {
    #[default]
    AcceptEdits,
    Default,
    BypassPermissions,
    Bubble, // fork 专用：权限上浮到父级
    Plan,   // 只读模式
}

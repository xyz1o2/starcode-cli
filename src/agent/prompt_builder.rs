use crate::core::prompts;
use crate::core::prompts::SystemPrompts;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

// ── Scope-aware editing strategy thresholds ──
/// 1–N files → tight scope (fast path: search → read → replace).
const TIGHT_SCOPE_MAX_FILES: usize = 2;
/// N+1–M files → moderate scope (impact-check → multi_edit).
const MODERATE_SCOPE_MAX_FILES: usize = 5;
/// Filesystem history depth for git context.
const GIT_FILE_HISTORY_DEPTH: usize = 3;
/// Number of recent git changes to pull for context lineage.
const GIT_RECENT_CHANGES_COUNT: usize = 5;

/// Final Override Rules - loaded from file for centralized management.
/// (external dir overrides embedded, cached via loader)
fn final_override_rules() -> String {
    crate::core::prompts::loader::load_prompt("final-override-rules.md")
}

/// Whether Prompt Cache (Anthropic-style cache_control) is enabled.
/// Default: enabled. Set STAR_PROMPT_CACHE_ENABLED=0 to disable.
pub(crate) fn prompt_cache_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("STAR_PROMPT_CACHE_ENABLED")
            .ok()
            .map(|v| {
                let v = v.trim().to_lowercase();
                !(v == "0" || v == "false" || v == "off")
            })
            .unwrap_or(true)
    })
}

// Git 状态放在 user 侧，每轮刷新；只缓存可选的最近提交，不能把
// 「A 不是仓库」缓存 300 秒而错过新建的 B/C 或目录切换。
// STAR_PROMPT_GIT_SNAPSHOT_SECS=0 关闭最近提交缓存。
const GIT_SNAPSHOT_TTL_SECS: u64 = 300;

fn git_snapshot_ttl() -> Duration {
    Duration::from_secs(
        std::env::var("STAR_PROMPT_GIT_SNAPSHOT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(GIT_SNAPSHOT_TTL_SECS),
    )
}

type RecentCommitsCache = HashMap<PathBuf, (Instant, Option<String>)>;

fn git_snapshot_cache() -> &'static Mutex<RecentCommitsCache> {
    static CACHE: OnceLock<Mutex<RecentCommitsCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn cached_recent_commits(cwd: &Path) -> Option<String> {
    let ttl = git_snapshot_ttl();
    if let Ok(cache) = git_snapshot_cache().lock() {
        if let Some((checked_at, commits)) = cache.get(cwd) {
            if checked_at.elapsed() < ttl {
                return commits.clone();
            }
        }
    }

    let mut command = tokio::process::Command::new("git");
    command
        .args(["log", "--oneline", "-5"])
        .current_dir(cwd)
        .kill_on_drop(true);
    crate::agent::worktree::clear_git_repository_env(&mut command);
    let output = tokio::time::timeout(Duration::from_secs(2), command.output())
        .await
        .ok()?
        .ok()?;
    let commits = output
        .status
        .success()
        .then(|| {
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .chars()
                .take(1200)
                .collect::<String>()
        })
        .filter(|s| !s.is_empty());
    if !ttl.is_zero() {
        if let Ok(mut cache) = git_snapshot_cache().lock() {
            if cache.len() >= 32 {
                if let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(path, _)| path.clone())
                {
                    cache.remove(&oldest);
                }
            }
            cache.insert(cwd.to_path_buf(), (Instant::now(), commits.clone()));
        }
    }
    commits
}

// ── System prompt 逃生口（对标 pi 的 SYSTEM.md / APPEND_SYSTEM.md）──
//
// 本项目生成的 system prompt 约 4 万字符（≈1.2 万 token），还没算工具 schema。
// 有的场景（跑评测、接小上下文模型、只想要个纯粹的 shell agent）根本不需要这一整套，
// 但之前没有任何办法绕开它。现在给两个钩子：
//
// - `SYSTEM.md`：**整体替换**生成好的 system prompt；
// - `APPEND_SYSTEM.md`：在生成内容**后面追加**（保留全部内建行为，只加自己的规则）。
//
// 查找顺序：`$STAR_SYSTEM_PROMPT_FILE` / `$STAR_APPEND_SYSTEM_PROMPT_FILE` 指定的路径
// > 项目 `./.star/` > 全局 `~/.star/`。两个钩子可以同时用。
fn read_prompt_override(cwd: &Path, env_key: &str, filename: &str) -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(explicit) = std::env::var(env_key).ok().filter(|v| !v.trim().is_empty()) {
        candidates.push(PathBuf::from(explicit.trim()));
    }
    candidates.push(
        crate::core::config::storage::Storage::new(cwd.to_path_buf())
            .star_dir()
            .join(filename),
    );
    candidates.push(crate::core::config::storage::Storage::global_star_dir().join(filename));

    for path in candidates {
        if let Ok(content) = std::fs::read_to_string(&path) {
            if !content.trim().is_empty() {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[Prompt] Using {} override from {}",
                    filename,
                    path.display()
                ));
                return Some(content.trim().to_string());
            }
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PromptMode {
    /// 运行时目前只构造 Agent/Explorer；Interactive 分支保留给交互式 prompt bundle。
    #[allow(dead_code)]
    Interactive,
    Agent,
    /// 运行时目前用 Agent 承载 plan 模式；显式 Plan 分支保留给 prompt bundle 变体。
    #[allow(dead_code)]
    Plan,
    Explorer,
}

#[derive(Clone, Copy, Debug)]
pub struct PromptFlags {
    pub include_core_identity: bool,
    pub include_security_policy: bool,
    pub include_tool_catalog: bool,
    pub include_recent_git_context: bool,
}

impl PromptFlags {
    pub fn from_env() -> Self {
        static FLAGS: OnceLock<PromptFlags> = OnceLock::new();
        *FLAGS.get_or_init(|| {
            let b = |k: &str, default_val: bool| -> bool {
                env_flag(std::env::var(k).ok(), default_val)
            };
            Self {
                include_core_identity: b("STAR_PROMPT_CORE_IDENTITY", true),
                include_security_policy: b("STAR_PROMPT_SECURITY", true),
                include_tool_catalog: b("STAR_PROMPT_TOOL_CATALOG", true),
                include_recent_git_context: b("STAR_PROMPT_RECENT_GIT_CONTEXT", false),
            }
        })
    }
}

pub struct PromptBuilder;

impl PromptBuilder {
    /// 动态加载 Prompt Bundle：按模式取核心工具的使用说明。
    ///
    /// 刻意**不接收**当轮短名单：指南清单由 `CORE_TOOL_NAMES` 决定，
    /// 正文由 loader 按 mtime 读取；新增工具发现不应改动这份清单。
    fn load_selective_system_prompts(_mode: PromptMode) -> Option<String> {
        let enabled = cached_system_prompts_dir_enabled();

        if !enabled {
            return None;
        }

        let max_chars = cached_system_prompts_max_chars();
        let max_file_chars = cached_system_prompts_max_file_chars();

        // Loader 已按 mtime 缓存每份外部指南；不要再用只含 mode/cap 的
        // bundle 缓存遮住它的热更新和 /break-cache 显式失效。
        let (bundle, dropped) = assemble_core_bundle(
            &Self::core_tool_description_filenames(),
            max_chars,
            max_file_chars,
        );
        if !dropped.is_empty() {
            // 静默截断曾把 toolsearch / write 指南整份丢出系统提示词，
            // 而模型对此毫无线索。cap 太紧时至少留下可诊断的痕迹。
            crate::utils::logging::append_debug_log_line(&format!(
                "[Prompt] Core tool guides dropped by char cap ({max_chars}): {dropped:?}"
            ));
        }

        bundle
    }

    /// Bundle 只收**核心工具**的使用说明正文：
    /// - 模板类文件（scope-strategy / complexity-strategies / token-budget-warning /
    ///   conversation-summary / auto-plan-injection / planner-system 等）都在各自的
    ///   渲染点单独加载，原文进 system 纯属噪音；
    /// - 长尾工具的使用说明由 `ToolSearch` 的 `select:<name>` 模式动态加载，
    ///   随 tool result 下发（消息尾部），不进缓存前缀 —— 若按短名单 active 过滤，
    ///   每发现一个工具 system 前缀就漂移一次，击穿 prompt 缓存。
    ///
    /// 纯函数：只依赖内嵌文件清单与核心工具常量，会话内恒定 → 缓存前缀稳定。
    ///
    /// `pub(crate)`：`prompts::reference_guards` 的测试要复刻它来核验 bundle
    /// 的引用闭包，不复制实现。
    pub(crate) fn core_tool_description_filenames() -> Vec<String> {
        let core_tools: HashSet<String> = crate::agent::tool_routing::CORE_TOOL_NAMES
            .iter()
            .map(|s| s.to_string())
            .collect();

        let mut all_filenames: Vec<String> = SystemPrompts::iter()
            .map(|f| f.to_string())
            .filter(|f| f.ends_with(".md"))
            .collect();
        all_filenames.sort_by(|a, b| {
            let a_lower = a.to_lowercase();
            let b_lower = b.to_lowercase();
            embedded_prompt_dedupe_key(&a_lower)
                .cmp(&embedded_prompt_dedupe_key(&b_lower))
                .then_with(|| {
                    prompt_version_priority(&a_lower).cmp(&prompt_version_priority(&b_lower))
                })
                .then_with(|| a_lower.cmp(&b_lower))
        });

        let mut selected_dedupe_keys = HashSet::new();
        let mut selected: Vec<String> = Vec::new();

        for filename in all_filenames {
            let name = filename.to_lowercase();

            if should_skip_embedded_prompt_file(&name) || !name.starts_with("tool-description-") {
                continue;
            }

            let tool_name_part = name
                .trim_start_matches("tool-description-")
                .trim_end_matches(".md")
                .split('-')
                .next()
                .unwrap_or("");

            // 与工具 schema 描述共用同一映射（tool_descriptions::tool_description_key_map）。
            let is_core =
                crate::core::prompts::tool_descriptions::description_key_matches_active_tools(
                    tool_name_part,
                    &core_tools,
                );
            if !is_core {
                continue;
            }

            let dedupe_key = embedded_prompt_dedupe_key(&name);
            if !selected_dedupe_keys.insert(dedupe_key) {
                continue;
            }
            selected.push(filename);
        }

        selected.sort();
        selected
    }

    /// 第 N 轮起才加载扩展提示包（默认首轮即加载，可用环境变量调回）。
    /// 首轮注入 tool-description bundle，让 agent 一开始就清楚每个工具的用途。
    pub fn include_extended_bundle_for_history_len(history_len: usize) -> bool {
        let min_history = std::env::var("STAR_PROMPT_EXTENDED_BUNDLE_MIN_HISTORY")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        history_len >= min_history || cached_extended_bundle_first_turn_enabled()
    }

    /// Build system messages with prompt cache optimization.
    ///
    /// # 缓存边界：静态块 + 准静态块
    ///
    /// Anthropic 的 prompt cache 是**前缀**缓存，rig 只在 system 数组最后一块上
    /// 打断点（`apply_system_cache_control` → `system.last_mut()`），但**保留**
    /// 既有块上已有的标记。这里于是拆成两条：
    ///
    /// - **静态块**（带 cache_control）：身份 / 模式提示 / 安全策略 / reminders /
    ///   平台信息 / 工具目录 / Core Tool Usage Guides bundle——只在配置或外部
    ///   提示词内容不变时逐字节恒定；
    /// - **准静态块**：调用方显式传入的项目指令 / StarLens / 输出风格 / scope 策略 /
    ///   当日日期 / final override rules——可变，但有自己的缓存断点；变了只失效这一块，
    ///   静态前缀继续命中。
    ///
    /// `__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__` 分界。
    ///
    /// `.star/SYSTEM.md` 可以整体替换这里生成的内容，`.star/APPEND_SYSTEM.md` 可以在
    /// 准静态块后面追加 —— 见 [`read_prompt_override`]。
    ///
    /// If `STAR_PROMPT_CACHE_ENABLED=0`, the messages are plain system messages
    /// without cache_control.
    #[cfg(test)]
    pub fn build_cached_system_messages(
        mode: PromptMode,
        today: &str,
        platform: &str,
        cwd: &str,
        active_files: Option<&[String]>,
        project_context_override: Option<String>,
        is_thinking_model: bool,
        include_extended_bundle: bool,
        output_style: Option<&str>,
    ) -> Vec<crate::types::StarMessage> {
        Self::build_cached_system_messages_with_instruction_mode(
            mode,
            today,
            platform,
            cwd,
            active_files,
            project_context_override,
            is_thinking_model,
            include_extended_bundle,
            output_style,
        )
        .0
    }

    /// 构建 system 消息；第二项保留为“是否启用目录级 scoped 指令”的开关位。
    /// 项目约定文件已改为由模型自行读取，因此这里恒为 `false`（scoped 指令
    /// 发现链路一并停用，避免再次出现硬编码自动加载）。
    pub(crate) fn build_cached_system_messages_with_instruction_mode(
        mode: PromptMode,
        today: &str,
        platform: &str,
        cwd: &str,
        active_files: Option<&[String]>,
        project_context_override: Option<String>,
        is_thinking_model: bool,
        include_extended_bundle: bool,
        output_style: Option<&str>,
    ) -> (Vec<crate::types::StarMessage>, bool) {
        let cwd_path = std::path::Path::new(cwd);

        // SYSTEM.md 整体替换：命中就直接返回，连 git / 扩展包都不用去读。
        if let Some(replacement) =
            read_prompt_override(cwd_path, "STAR_SYSTEM_PROMPT_FILE", "SYSTEM.md")
        {
            let msg = Self::finish_dynamic_message(cwd_path, replacement)
                .expect("SYSTEM.md override 已在 read_prompt_override 校验非空");
            return (vec![msg], false);
        }

        let flags = PromptFlags::from_env();

        // ── 准静态段：进第二条 system 消息（自带缓存断点，不污染静态前缀）──
        // 这些内容会变，但不是每轮都变；放在准静态块里，变的时候只重建这一块的
        // 缓存条目，静态前缀不受影响。
        let mut semi_static_parts: Vec<String> = Vec::new();

        // 项目约定文件不再由代码自动发现/注入：模型开工时先看项目根目录，
        // 自行读取与任务相关的约定文件（STAR.md / STARCODE.md / AGENTS.md /
        // CLAUDE.md 等）。仅保留调用方显式传入的覆盖，供测试与嵌入场景使用。
        if let Some(ctx) = project_context_override {
            semi_static_parts.push(format!("### Project Instructions\n\n{}", ctx));
        }

        // StarLens 系统认知：开工前注入 overview（默认关，STAR_LENS_ENABLED 开启后生效）。
        if crate::core::context::lens_service::is_enabled() {
            let storage = crate::core::config::storage::Storage::new(cwd_path.to_path_buf());
            let max_chars = std::env::var("STAR_LENS_MAX_CHARS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(8000);
            if let Some(ov) =
                crate::core::context::lens_service::overview_for_injection(&storage, max_chars)
            {
                semi_static_parts.push(format!("### System Cognition (StarLens)\n\n{}", ov));
            }
        }

        // Output style: 用户通过 /output-style 设置的响应风格
        if let Some(style) = output_style {
            let instruction = match style {
                "concise" => Some("Respond concisely. Minimize prose; use bullet points and short sentences. Skip explanations unless asked."),
                "verbose" => Some("Provide detailed, thorough explanations. Include reasoning, alternatives, and context for decisions."),
                _ => None, // "default" — no extra instruction
            };
            if let Some(inst) = instruction {
                semi_static_parts.push(format!("### Response Style\n\n{}", inst));
            }
        }

        if let Some(files) = active_files {
            let mut file_history = String::new();
            for file in files {
                if let Some(hist) = crate::core::services::git_service::get_file_history(
                    std::path::Path::new(file),
                    GIT_FILE_HISTORY_DEPTH,
                ) {
                    file_history.push_str(&format!("\n#### History for {}\n{}\n", file, hist));
                }
            }
            if !file_history.is_empty() {
                semi_static_parts.push(format!(
                    "### Active Files Git Context (Insight)\n\n{}",
                    file_history
                ));
            }
        } else if flags.include_recent_git_context {
            if let Some(recent_git) =
                crate::core::services::git_service::get_recent_changes(GIT_RECENT_CHANGES_COUNT)
            {
                semi_static_parts.push(format!(
                    "### Recent Git Context (Context Lineage)\n\n{}",
                    recent_git
                ));
            }
        }

        if let Some(files) = active_files {
            if let Some(scope_strategy) = render_scope_strategy(files.len()) {
                semi_static_parts.push(scope_strategy);
            }
        }

        // Note: Language response is handled by core_identity prompt which instructs
        // the model to respond in the same language as the user's input.

        // ── Static parts (CACHEABLE with cache_control) ──
        // These parts MUST NOT change between turns to maximize cache hits.
        let mut static_parts: Vec<String> = Vec::new();

        if flags.include_core_identity && mode != PromptMode::Explorer {
            static_parts.push(prompts::core_identity::render(is_thinking_model));
        }

        match mode {
            PromptMode::Interactive => {
                static_parts.push(prompts::main_system::render(is_thinking_model));
                maybe_push_key_scenarios(&mut static_parts, is_thinking_model);
            }
            PromptMode::Agent | PromptMode::Plan => {
                static_parts.push(prompts::agent_mode::render(is_thinking_model));
                maybe_push_key_scenarios(&mut static_parts, is_thinking_model);
            }
            PromptMode::Explorer => {
                static_parts.push(crate::core::prompts::loader::load_prompt(
                    "system-prompt-explorer.md",
                ));
            }
        }

        if flags.include_security_policy {
            let sp = prompts::security_policy::render();
            if !sp.trim().is_empty() {
                static_parts.push(sp);
            }
        }

        if mode != PromptMode::Explorer {
            let reminders = prompts::reminders::render(is_thinking_model);
            if !reminders.trim().is_empty() {
                static_parts.push(reminders);
            }
        }

        // Static env info (project path, platform, shell; date lives after the breakpoint)
        let shell = prompts::env_info::detect_shell();
        static_parts.push(prompts::env_info::render_static_env_info(
            platform, cwd, &shell,
        ));

        if flags.include_tool_catalog && mode != PromptMode::Explorer {
            static_parts.push(prompts::tool_catalog::render(is_thinking_model));
        }

        if include_extended_bundle && mode != PromptMode::Explorer {
            if let Some(bundle) = Self::load_selective_system_prompts(mode) {
                if !bundle.trim().is_empty() {
                    static_parts.push(bundle);
                }
            }
        }

        // ── Git 快照：已移出 system ──
        //
        // 它曾经是「准静态段」的一部分，靠 300s TTL 让它在缓存窗口内逐字节稳定。
        // 但 TTL 只保证**窗口内**稳定，窗口一过 `git status` 的文件数一变，
        // 整段 system prompt（约 4 万字符）就要按原价重算 —— 实测在 magpie 上
        // 这会把命中率从 ~99% 打到 ~1%（上游的前缀缓存是 tools → system →
        // messages 的整体，system 一动，tools 断点也一起废掉）。
        //
        // 所以 git 信息现在跟复杂度提示、检索上下文一样，挂在当轮 user 消息上
        // （见 [`PromptBuilder::build_turn_context`]）。日期放在第二条 system，
        // 当工具定义、静态指南与配置不变时，第一条缓存前缀可复用。

        // ── Assemble messages：缓存边界（__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__）──
        //
        // Anthropic 按 breakpoint 做前缀缓存。rig 只会在 system 数组**最后一块**上
        // 打断点，且不会动既有块上已有的标记（`apply_system_cache_control` 只补缺）。
        // 因此：静态段（身份/模式指引/安全策略/reminders/环境信息/工具目录/核心工具指南）
        // 单独成块并打 cache_control，准静态段（STAR.md/输出风格/LENS/scope 等）放第二条。
        // 准静态块里改一个字节，只失效准静态块自己的缓存条目，整个静态前缀继续命中；
        // rig 仍会在末尾补一个断点给准静态块。
        //
        // 旧行为是两段拼成**一条**：rig 的断点落在整体末尾，准静态改动 ==
        // 整个静态前缀（连带 tools 断点）一起失效。
        //
        // final override rules 压在准静态块最后，保持"最后读到"的位置优势。
        let static_content = static_parts.join("\n\n");
        let mut dynamic_parts = semi_static_parts;
        dynamic_parts.push(format!("### Session Date\n\nCurrent date: {today}"));
        dynamic_parts.push(final_override_rules());
        let dynamic_content = dynamic_parts.join("\n\n");

        let mut msgs = vec![Self::cached_static_message(static_content)];
        if let Some(dynamic_msg) = Self::finish_dynamic_message(cwd_path, dynamic_content) {
            msgs.push(dynamic_msg);
        }
        (msgs, false)
    }

    /// 静态块：打 cache_control（缓存按钮），不追加用户覆盖。
    fn cached_static_message(content: String) -> crate::types::StarMessage {
        if prompt_cache_enabled() {
            crate::types::StarMessage::cached_system(content)
        } else {
            crate::types::StarMessage::system(content)
        }
    }

    /// 准静态块：追加 `APPEND_SYSTEM.md`（用户追加覆盖跟动态内容走，一动只失效
    /// 这一块）；为空（无项目指令、无 git 快照、无 output style…）则不发第二条。
    fn finish_dynamic_message(
        cwd: &Path,
        mut content: String,
    ) -> Option<crate::types::StarMessage> {
        if let Some(appended) =
            read_prompt_override(cwd, "STAR_APPEND_SYSTEM_PROMPT_FILE", "APPEND_SYSTEM.md")
        {
            content.push_str("\n\n");
            content.push_str(&appended);
        }
        if content.trim().is_empty() {
            return None;
        }
        Some(if prompt_cache_enabled() {
            crate::types::StarMessage::cached_system(content)
        } else {
            crate::types::StarMessage::system(content)
        })
    }

    /// 构造"当轮上下文"—— 每条用户消息都会变、因此**不能**进 system prompt 的那部分
    ///
    /// 复杂度提示会在 Simple/Medium/Complex 之间来回跳，检索出来的动态上下文更是每问
    /// 一次就换一批。这两样只要放进 system 数组，缓存前缀就每轮都被击穿。做法：
    /// 挂到当轮 user 消息上，用 `<system-reminder>` 包起来。
    ///
    /// **Git 快照也在这里**（原来在 system 里）：`git status` 的文件数每 300s TTL
    /// 就会变一次，一变就击穿整个 system 前缀。放到 user 侧后 system 逐字节恒定。
    ///
    /// 返回 `None` 表示这一轮没有额外上下文，调用方直接发原始输入即可。
    /// 总长度受 `STAR_TURN_CONTEXT_MAX_CHARS` 限制（默认 4000），避免长会话里
    /// 一轮一轮堆积。
    pub fn build_turn_context(
        dynamic_context: Option<&str>,
        complexity_hint: Option<&str>,
        git_snapshot: Option<&str>,
        goals_context: Option<&str>,
    ) -> Option<String> {
        let mut blocks: Vec<String> = Vec::new();

        if let Some(hint) = complexity_hint.map(str::trim).filter(|s| !s.is_empty()) {
            blocks.push(format!(
                "### Task Complexity & Planning Strategy\n\n{}",
                hint
            ));
        }
        if let Some(goals) = goals_context.map(str::trim).filter(|s| !s.is_empty()) {
            blocks.push(goals.to_string());
        }
        if let Some(ctx) = dynamic_context.map(str::trim).filter(|s| !s.is_empty()) {
            blocks.push(format!("### Retrieved Project Context\n\n{}", ctx));
        }
        if let Some(git) = git_snapshot.map(str::trim).filter(|s| !s.is_empty()) {
            blocks.push(git.to_string());
        }

        if blocks.is_empty() {
            return None;
        }

        let max_chars = std::env::var("STAR_TURN_CONTEXT_MAX_CHARS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(4000);

        let mut body = blocks.join("\n\n");
        if body.chars().count() > max_chars {
            let cut = body
                .char_indices()
                .nth(max_chars)
                .map(|(i, _)| i)
                .unwrap_or(body.len());
            body.truncate(cut);
            body.push_str("\n\n... [turn context truncated]");
        }

        Some(format!("<system-reminder>\n{}\n</system-reminder>", body))
    }

    /// 渲染当轮的 git 快照文本（供 [`PromptBuilder::build_turn_context`] 使用）。
    ///
    /// 单独成函数是因为它要读 cwd，而 `build_turn_context` 的其余输入都是纯字符串。
    pub async fn render_git_snapshot(cwd: &Path) -> Option<String> {
        use crate::core::services::git_workspace::{
            format_workspace_git_status, get_workspace_git_status,
        };

        let workspace = match get_workspace_git_status(cwd).await {
            Ok(workspace) => workspace,
            Err(reason) => return Some(format!("# Git Status\nUnavailable: {reason}")),
        };
        if workspace.repositories.is_empty() && workspace.errors.is_empty() && !workspace.truncated
        {
            return None;
        }
        let mut parts = vec![format!(
            "# Git Status\n{}",
            format_workspace_git_status(cwd, &workspace)
        )];
        if !workspace.repositories.is_empty() {
            parts.push("Git repositories are independent. Run Git commands in the named repository (for example, git -C <path> status); never combine their staging or commits.".to_string());
        }
        let canonical_cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let log_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        for repository in &workspace.repositories {
            let label = repository
                .root
                .strip_prefix(&canonical_cwd)
                .ok()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(&repository.root)
                .display();
            let status = &repository.status;
            let working_tree = if status.has_staged || status.has_modified || status.has_untracked {
                "has changes"
            } else {
                "(clean)"
            };
            parts.push(format!(
                "## Repository: {label}\n  Current branch: {}\n  Working tree: {working_tree}",
                status.branch
            ));
            if let Ok(Some(commits)) =
                tokio::time::timeout_at(log_deadline, cached_recent_commits(&repository.root)).await
            {
                parts.push(format!("  Recent commits:\n{commits}"));
            }
        }
        if workspace.truncated {
            parts.push("Repository discovery was limited; specify a narrower directory to inspect remaining repositories.".to_string());
        }
        for (path, reason) in &workspace.errors {
            parts.push(format!(
                "Git status unavailable for {}: {}",
                path.display(),
                reason.chars().take(256).collect::<String>()
            ));
        }
        Some(parts.join("\n\n"))
    }
}

/// 进缓存 system message 的静态段文件（interactive 用 system-prompt.md，
/// Agent/Plan 用 system-prompt-agent-mode.md，两者都要算进引用守卫的输入）。
/// 与各 `render` 函数的加载点一一对应——新增静态段时必须同步更新这里。
/// `reference_guards` 的引用守卫以此为输入。
#[cfg(test)]
pub(crate) const BUNDLE_STATIC_FILE_NAMES: &[&str] = &[
    "system-prompt.md",
    "system-prompt-agent-mode.md",
    "system-prompt-explorer.md",
    "system-prompt-core-identity.md",
    "system-prompt-key-scenarios.md",
    "system-prompt-reminders.md",
    "system-prompt-security-policy.md",
    "system-prompt-tool-guidance.md",
    "system-prompt-task-agent-usage.md",
    "final-override-rules.md",
];

/// 纯函数：按 cap 装填 Core Tool Usage Guides bundle。
///
/// **生产与测试共用同一段装填逻辑**——两份算法曾导致"测试剥掉 frontmatter 后算账、
/// 生产按原文计长"，于是 cap 先撞在生产侧，而 `default_max_chars_covers_all_core_guides`
/// 照常绿灯，`toolsearch` / `write` 两份指南被静默截掉。
///
/// frontmatter（给注册表读的元数据）进模型上下文纯属浪费，这里一律剥掉。
/// 返回 `(bundle, 因 cap 被丢弃的文件)`。
fn assemble_core_bundle(
    files: &[String],
    max_chars: usize,
    max_file_chars: usize,
) -> (Option<String>, Vec<String>) {
    let mut out = String::new();
    out.push_str("\n\n# Core Tool Usage Guides\n");
    let mut dropped: Vec<String> = Vec::new();

    for filename in files {
        let Some(file_content) = crate::core::prompts::loader::try_load_prompt(filename) else {
            continue;
        };
        let body = crate::core::prompts::tool_descriptions::strip_frontmatter(&file_content);
        let start = format!("\n--- START OF {} ---\n", filename);
        let end = format!("\n--- END OF {} ---", filename);
        let available = max_chars.saturating_sub(out.len() + start.len() + end.len());
        if available == 0 || (max_file_chars == 0 && !body.trim().is_empty()) {
            dropped.push(filename.clone());
            continue;
        }
        let limit = max_file_chars.min(available);
        let content = if body.len() > limit {
            let safe_end = body.floor_char_boundary(limit);
            &body[..safe_end]
        } else {
            body
        };
        if content.trim().is_empty() {
            dropped.push(filename.clone());
            continue;
        }
        if body.trim().len() > content.trim().len() {
            dropped.push(format!("{filename} (truncated)"));
        }
        out.push_str(&start);
        out.push_str(content.trim());
        out.push_str(&end);
    }

    let bundle = if out.len() > 100 { Some(out) } else { None };
    (bundle, dropped)
}

fn system_prompts_dir_enabled_from_env(raw: Option<String>) -> bool {
    raw.map(|value| {
        let value = value.trim().to_lowercase();
        !(value == "0" || value == "false" || value == "off")
    })
    .unwrap_or(true)
}

fn cached_system_prompts_dir_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        system_prompts_dir_enabled_from_env(
            std::env::var("STAR_PROMPT_USE_SYSTEM_PROMPTS_DIR").ok(),
        )
    })
}

fn cached_system_prompts_max_chars() -> usize {
    static MAX_CHARS: OnceLock<usize> = OnceLock::new();
    *MAX_CHARS.get_or_init(|| {
        std::env::var("STAR_SYSTEM_PROMPTS_MAX_CHARS")
            .ok()
            .and_then(|v| v.parse().ok())
            // 正文和文件边界标记共同占用预算（见 assemble_core_bundle）。
            // 批读与诊断有独立指南，不能因其加入而挤掉后面的工具发现、写入说明。
            // 默认保留少量余量；小上下文模型仍可通过环境变量显式缩减。
            .unwrap_or(40_000)
    })
}

fn cached_system_prompts_max_file_chars() -> usize {
    static MAX_FILE_CHARS: OnceLock<usize> = OnceLock::new();
    *MAX_FILE_CHARS.get_or_init(|| {
        std::env::var("STAR_SYSTEM_PROMPTS_MAX_FILE_CHARS")
            .ok()
            .and_then(|v| v.parse().ok())
            // 默认由总预算限制，避免独立的固定阈值截断仍能装入 bundle 的指南。
            .unwrap_or_else(cached_system_prompts_max_chars)
    })
}

fn should_skip_embedded_prompt_file(filename: &str) -> bool {
    filename.starts_with("system-prompt-")
}

fn embedded_prompt_dedupe_key(filename: &str) -> String {
    if filename.contains("tool-description-enterplanmode") {
        return "tool-description-enterplanmode".to_string();
    }
    if filename.contains("tool-description-exitplanmode") {
        return "tool-description-exitplanmode".to_string();
    }
    filename.to_string()
}

fn prompt_version_priority(filename: &str) -> u8 {
    if filename.contains("-v2.") {
        0
    } else {
        1
    }
}

fn env_flag(value: Option<String>, default_val: bool) -> bool {
    value
        .map(|v| {
            let normalized = v.trim().to_lowercase();
            !(normalized == "0" || normalized == "false" || normalized == "off")
        })
        .unwrap_or(default_val)
}

fn extended_bundle_first_turn_enabled_from_env(raw: Option<String>) -> bool {
    raw.map(|value| {
        let normalized = value.trim().to_lowercase();
        matches!(normalized.as_str(), "1" | "true" | "on" | "yes")
    })
    .unwrap_or(false)
}

fn cached_extended_bundle_first_turn_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        extended_bundle_first_turn_enabled_from_env(
            std::env::var("STAR_PROMPT_EXTENDED_FIRST_TURN").ok(),
        )
    })
}

/// 从 scope-strategy.md 加载当前文件数的任务策略段落（外部目录可覆盖）。
fn scope_strategy_for(file_count: usize) -> String {
    if file_count == 0 {
        return String::new();
    }
    let template = crate::core::prompts::loader::load_prompt("scope-strategy.md");
    let mut lines = template.lines();
    let section = match file_count {
        1..=TIGHT_SCOPE_MAX_FILES => lines.find(|l| l.starts_with("- **Tight scope**")),
        file_count if file_count <= MODERATE_SCOPE_MAX_FILES => {
            lines.find(|l| l.starts_with("- **Moderate scope**"))
        }
        _ => lines.find(|l| l.starts_with("- **Broad scope**")),
    };
    section
        .map(|s| s.trim_start_matches("- ").to_string())
        .unwrap_or_default()
}

/// 渲染"Context Scope Strategy"段落
fn render_scope_strategy(file_count: usize) -> Option<String> {
    let strategy = scope_strategy_for(file_count);
    if strategy.is_empty() {
        return None;
    }
    Some(format!(
        "### Context Scope Strategy\n\nScope involves {} active file(s). {}",
        file_count, strategy
    ))
}

/// Key Scenarios — 包含具体的工作流示例，帮助模型理解正确的工具使用方式。
/// 默认启用。设置 `STAR_PROMPT_KEY_SCENARIOS=0` 可禁用。
fn maybe_push_key_scenarios(parts: &mut Vec<String>, is_thinking_model: bool) {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    let enabled =
        *ENABLED.get_or_init(|| env_flag(std::env::var("STAR_PROMPT_KEY_SCENARIOS").ok(), true));
    if enabled {
        parts.push(prompts::key_scenarios::render(is_thinking_model));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn workspace_snapshot_keeps_sibling_repositories_separate_and_status_fresh() {
        let parent = tempfile::tempdir().unwrap();
        for (name, branch) in [("B", "backend"), ("C", "frontend")] {
            let root = parent.path().join(name);
            std::fs::create_dir(&root).unwrap();
            let mut command = tokio::process::Command::new("git");
            command.args(["init", "-b", branch]).arg(&root);
            crate::agent::worktree::clear_git_repository_env(&mut command);
            assert!(command.output().await.unwrap().status.success());
        }
        let first = PromptBuilder::render_git_snapshot(parent.path())
            .await
            .unwrap();
        assert!(first.contains("## Repository: B"), "{first}");
        assert!(first.contains("## Repository: C"), "{first}");
        assert!(first.contains("backend"), "{first}");
        assert!(first.contains("frontend"), "{first}");
        assert!(first.contains("repositories are independent"), "{first}");
        std::fs::write(parent.path().join("B/new.txt"), "change").unwrap();
        let changed = PromptBuilder::render_git_snapshot(parent.path())
            .await
            .unwrap();
        assert!(changed.contains("Working tree: has changes"), "{changed}");
        let only_b = PromptBuilder::render_git_snapshot(&parent.path().join("B"))
            .await
            .unwrap();
        assert!(only_b.contains("backend"), "{only_b}");
        assert!(!only_b.contains("frontend"), "{only_b}");
    }

    #[tokio::test]
    async fn workspace_snapshot_for_plain_directory_is_empty() {
        let parent = tempfile::tempdir().unwrap();
        assert!(PromptBuilder::render_git_snapshot(parent.path())
            .await
            .is_none());
    }

    #[test]
    fn project_convention_files_are_not_auto_loaded() {
        struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                for (name, value) in self.0.drain(..) {
                    if let Some(value) = value {
                        std::env::set_var(name, value);
                    } else {
                        std::env::remove_var(name);
                    }
                }
            }
        }
        let names = [
            "STAR_SYSTEM_PROMPT_FILE",
            "STAR_APPEND_SYSTEM_PROMPT_FILE",
            "STAR_CONFIG_DIR",
        ];
        let _restore = RestoreEnv(
            names
                .iter()
                .map(|&name| (name, std::env::var_os(name)))
                .collect(),
        );
        let project = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        std::env::remove_var("STAR_SYSTEM_PROMPT_FILE");
        std::env::remove_var("STAR_APPEND_SYSTEM_PROMPT_FILE");
        std::env::set_var("STAR_CONFIG_DIR", global.path());
        std::fs::create_dir(project.path().join(".star")).unwrap();
        // 约定文件存在也不应被自动注入：模型开工时自行查看目录决定读哪些。
        for name in ["STAR.md", "STARCODE.md", "AGENTS.md", "CLAUDE.md"] {
            std::fs::write(project.path().join(name), format!("{name} rules")).unwrap();
        }
        let cwd = project.path().to_string_lossy();
        let build = |override_context| {
            PromptBuilder::build_cached_system_messages_with_instruction_mode(
                PromptMode::Agent,
                "2026-12-07",
                "linux",
                &cwd,
                None,
                override_context,
                false,
                false,
                None,
            )
        };
        // 自动加载已停用：第二项恒为 false，且约定文件内容不出现在 system 消息里。
        let (messages, automatic) = build(None);
        assert!(!automatic);
        let joined = messages
            .iter()
            .filter_map(|m| m.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");
        for name in [
            "STAR.md rules",
            "STARCODE.md rules",
            "AGENTS.md rules",
            "CLAUDE.md rules",
        ] {
            assert!(
                !joined.contains(name),
                "约定文件 {name:?} 不应被自动注入 system prompt"
            );
        }
        // 调用方显式传入的项目指令仍会进入准静态块。
        let (messages, automatic) = build(Some("explicit rules".into()));
        assert!(!automatic);
        assert!(messages.iter().any(|m| m
            .content
            .as_deref()
            .unwrap_or_default()
            .contains("explicit rules")));
        let system = project.path().join(".star/SYSTEM.md");
        std::fs::write(&system, "replacement prompt").unwrap();
        let (messages, automatic) = build(None);
        assert!(!automatic);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content.as_deref(), Some("replacement prompt"));
        // An empty/unreadable candidate is not an active override.
        std::fs::write(system, " \n ").unwrap();
        let (messages, automatic) = build(None);
        assert!(!automatic);
        assert!(!messages.is_empty());
    }

    #[test]
    fn turn_context_is_none_when_nothing_to_say() {
        assert!(PromptBuilder::build_turn_context(None, None, None, None).is_none());
        assert!(PromptBuilder::build_turn_context(Some("  "), Some("\n"), None, None).is_none());
        assert!(PromptBuilder::build_turn_context(None, None, Some("  "), None).is_none());
    }

    #[test]
    fn turn_context_wraps_blocks_in_system_reminder() {
        let out = PromptBuilder::build_turn_context(
            Some("retrieved doc"),
            Some("plan first"),
            None,
            None,
        )
        .expect("both blocks present");
        assert!(out.starts_with("<system-reminder>"));
        assert!(out.ends_with("</system-reminder>"));
        // 复杂度提示排在检索上下文之前
        let hint_at = out.find("plan first").unwrap();
        let ctx_at = out.find("retrieved doc").unwrap();
        assert!(hint_at < ctx_at);
    }

    /// git 快照必须挂在 user 侧 —— 它进 system 就会每 300s 击穿整个缓存前缀。
    #[test]
    fn turn_context_carries_the_git_snapshot() {
        let out = PromptBuilder::build_turn_context(
            None,
            None,
            Some("# Git Status\n  Current branch: dev-m"),
            None,
        )
        .expect("git snapshot present");
        assert!(out.starts_with("<system-reminder>"));
        assert!(out.contains("Current branch: dev-m"));
    }

    #[test]
    fn explorer_prompt_replaces_editing_and_delegation_guidance() {
        let cwd = tempfile::tempdir().unwrap();
        let msgs = PromptBuilder::build_cached_system_messages(
            PromptMode::Explorer,
            "2026-11-16",
            "linux",
            &cwd.path().to_string_lossy(),
            None,
            Some("project instructions".into()),
            true,
            true,
            None,
        );
        let prompt = msgs
            .iter()
            .filter_map(|m| m.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(prompt.contains("# Explore existing code"));
        assert!(prompt.contains("## Scope discipline"));
        assert!(prompt.contains("within the delegated task"));
        assert!(prompt.contains("Ordinary calls have no parent conversation"));
        assert!(prompt.contains("reserved final turn"));
        assert!(!prompt.contains("at most five candidate files"));
        assert!(prompt.contains("very thorough"));
        assert!(prompt.contains("file_path:line_number"));
        assert!(prompt.contains("project instructions"));
        assert!(!prompt.contains("## Editing"));
        assert!(!prompt.contains("# Core Tool Usage Guides"));
        assert!(!prompt.contains("STAR CLI - AGENT MODE"));
    }

    /// system prompt 里不能再出现 git 段落 —— 它是每 300s 变一次的那一段。
    #[test]
    fn system_prompt_excludes_the_git_snapshot() {
        let cwd = std::env::current_dir().expect("cwd");
        let cwd_str = cwd.to_string_lossy().to_string();
        let msgs = PromptBuilder::build_cached_system_messages(
            PromptMode::Agent,
            "2026-10-24",
            "linux",
            &cwd_str,
            None,
            None,
            true,
            true,
            None,
        );
        for msg in &msgs {
            assert!(
                !msg.content
                    .as_deref()
                    .unwrap_or_default()
                    .contains("# Git Status"),
                "git 快照必须留在 user 侧；它进 system 会击穿整个缓存前缀"
            );
        }
    }

    /// 缓存边界拆成两条：静态前缀与准静态后缀分块，静态块打 cache_control。
    /// 准静态块内容变了（STAR.md/输出风格），静态前缀的缓存条目不该失效。
    #[test]
    fn system_message_is_split_into_static_and_dynamic_at_the_cache_boundary() {
        let cwd = std::env::current_dir().expect("cwd");
        let cwd_str = cwd.to_string_lossy().to_string();
        let msgs = PromptBuilder::build_cached_system_messages(
            PromptMode::Agent,
            "2026-10-24",
            "linux",
            &cwd_str,
            None,
            Some("SENTINEL_DYNAMIC_MARKER_42".to_string()),
            true,
            true,
            None,
        );

        assert_eq!(msgs.len(), 2, "应拆成 [静态块, 准静态块]");
        let static_block = msgs[0].content.as_deref().unwrap_or_default();
        let dynamic_block = msgs[1].content.as_deref().unwrap_or_default();

        assert!(
            !static_block.contains("SENTINEL_DYNAMIC_MARKER_42"),
            "准静态内容（项目指令）漏进了静态前缀"
        );
        assert!(
            dynamic_block.contains("SENTINEL_DYNAMIC_MARKER_42"),
            "准静态块没有带上项目指令"
        );
        assert!(
            static_block.contains("STAR CLI") || static_block.contains("SYSTEM PROMPT"),
            "静态块应包含核心身份段"
        );
        assert!(
            !static_block.contains("2026-10-24"),
            "日期不能进静态缓存前缀"
        );
        assert!(dynamic_block.contains("Current date: 2026-10-24"));
    }

    /// 末位准静态块允许为空（无项目指令/无 git/无 output style…）——
    /// 此时不应发送第二条 system 消息。
    #[test]
    fn empty_dynamic_block_is_omitted() {
        let cwd = std::env::current_dir().expect("cwd");
        let cwd_str = cwd.to_string_lossy().to_string();
        let msgs = PromptBuilder::build_cached_system_messages(
            PromptMode::Agent,
            "2026-10-24",
            "linux",
            &cwd_str,
            None,
            None,
            true,
            true,
            None,
        );
        assert!(!msgs.is_empty(), "至少要有静态块");
        for msg in &msgs {
            assert!(
                !msg.content.as_deref().unwrap_or_default().trim().is_empty(),
                "不该出现空的 system 消息"
            );
        }
    }

    #[test]
    fn turn_context_respects_char_budget() {
        // 不动环境变量：默认上限 4000，直接喂一段更长的进去。
        // （单测并行跑，set_var 会漏给同文件里的其它测试。）
        let long = "x".repeat(9000);
        let out = PromptBuilder::build_turn_context(Some(&long), None, None, None).unwrap();
        assert!(out.contains("turn context truncated"));
        assert!(out.chars().count() < 5000);
    }

    /// 活跃目标块（`/goal`）排在检索上下文之前：模型应先知道"往哪去"，再看
    /// "现在有什么材料"。这个顺序约束对应 agent_run.rs::render_active_goals
    /// 的注入位次。
    #[test]
    fn turn_context_carries_goals_before_retrieved_context() {
        let out = PromptBuilder::build_turn_context(
            Some("retrieved doc"),
            None,
            None,
            Some("## Active Goals (set via /goal)\n\n- **ship it** — 40%"),
        )
        .expect("goals block present");
        assert!(out.contains("Active Goals"));
        assert!(out.contains("ship it"));
        let goals_at = out.find("Active Goals").unwrap();
        let ctx_at = out.find("retrieved doc").unwrap();
        assert!(goals_at < ctx_at, "目标块必须在检索上下文之前");
    }

    /// 空白目标块视同无目标：不被当成有效 block 触发 <system-reminder>。
    #[test]
    fn turn_context_ignores_blank_goals() {
        assert!(PromptBuilder::build_turn_context(None, None, None, Some("  ")).is_none());
    }

    /// Bundle 只收核心工具的使用说明正文：会话内恒定 → 缓存前缀稳定。
    #[test]
    fn bundle_filenames_cover_core_tools_only() {
        let files = PromptBuilder::core_tool_description_filenames();

        assert!(
            files.iter().all(|f| f.starts_with("tool-description-")),
            "bundle 不得混入非工具描述文件：{files:?}"
        );

        let names: Vec<&String> = files.iter().collect();
        for must_have in [
            "tool-description-edit.md",
            "tool-description-grep.md",
            "tool-description-ls.md",
            "tool-description-managetasks.md",
            "tool-description-toolsearch.md",
        ] {
            assert!(
                names.iter().any(|f| *f == must_have),
                "缺少核心工具说明 {must_have}"
            );
        }

        for must_not in ["tool-description-notebookedit.md"] {
            assert!(
                !names.iter().any(|f| *f == must_not),
                "非核心工具说明不应进 bundle：{must_not}"
            );
        }

        // 结果必须确定：两次调用一致（缓存前缀稳定的直接前提）。
        assert_eq!(files, PromptBuilder::core_tool_description_filenames());
    }

    #[test]
    fn limited_bundle_never_exceeds_cap_or_splits_utf8() {
        let files = vec!["tool-description-runagent.md".to_string()];
        let cap = 180;
        let (bundle, dropped) = assemble_core_bundle(&files, cap, cap);
        let bundle = bundle.expect("small bundle should include truncated guide");
        assert!(bundle.len() <= cap, "{} > {cap}", bundle.len());
        assert!(bundle.contains("--- END OF tool-description-runagent.md ---"));
        assert!(dropped.iter().any(|item| item.contains("truncated")));
    }

    /// 回归 F1：bundle 的 15k 字符上限曾按文件名序静默截断尾部，
    /// 把 CodebaseSearch / Write 等核心工具的使用指南整份丢掉，
    /// 而它们给模型的 schema 描述只有 frontmatter 里一行短句。
    /// 这里断言：用**生产同一段装填逻辑**装默认 cap，一份都不许掉。
    #[test]
    fn default_max_chars_covers_all_core_guides() {
        let files = PromptBuilder::core_tool_description_filenames();
        let cap = cached_system_prompts_max_chars();
        let file_cap = cached_system_prompts_max_file_chars();

        let (bundle, dropped) = assemble_core_bundle(&files, cap, file_cap);
        let bundle = bundle.expect("bundle should assemble from core guides");
        assert!(
            bundle.len() <= cap,
            "bundle 超出配置上限：{} > {cap}",
            bundle.len()
        );

        assert!(
            dropped.is_empty(),
            "默认 cap {cap} 装不下全部 {} 份核心指南，被丢弃：{dropped:?}",
            files.len()
        );
        // 2026-11 回归点：装填逻辑曾按含 frontmatter 的原文计长，
        // `tool-description-toolsearch.md` 和 `tool-description-write.md` 被静默截掉。
        for must in [
            "tool-description-toolsearch.md",
            "tool-description-write.md",
            "tool-description-bash.md",
        ] {
            assert!(
                bundle.contains(&format!("--- START OF {must} ---")),
                "bundle 里没有 {must}\n{bundle}"
            );
        }
        // frontmatter（注册表元数据）不该进模型上下文。
        assert!(
            !bundle.contains("<!--"),
            "bundle 里不该出现 frontmatter 注释块"
        );
    }
}
// (appended below the existing tests module via edit)

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

#[path = "project_context_scoped.rs"]
mod scoped;
pub(crate) use scoped::{load_scoped_instructions, ScopedInstructions};

const PROJECT_CONTEXT_CACHE_TTL_SECS: u64 = 30;
/// 注入到 system prompt 的 CLAUDE.md / STAR.md 最大字符数
const DEFAULT_PROJECT_CONTEXT_MAX_CHARS: usize = 8000;

/// `@path` 导入的最大展开深度（对标 Claude Code：imports 不能无限嵌套，
/// CC 用 5 层）。
const MAX_IMPORT_DEPTH: usize = 5;

// ── Context file candidates (priority order) ──
/// AGENTS.md 排在 CLAUDE.md 之后：既认社区正在收敛的 AGENTS.md 标准，
/// 又不改变已有仓库（多数只有 CLAUDE.md）的行为。
const CONTEXT_FILE_CANDIDATES: &[&str] = &["STAR.md", "STARCODE.md", "CLAUDE.md", "AGENTS.md"];
/// 注意：这个列表只服务于「首个命中」路径（`find_context_file_in_dir`），
/// 用于判断目录算不算项目根、以及单文件展示。**实际加载路径走
/// `collect_context_files_in_dir`**，那里会把 `CLAUDE.local.md` 和
/// `.claude/CLAUDE.md` 也一并收进来，且 `AGENTS.md` 受全局判定控制。
const CONTEXT_FILE_LEGACY: &str = ".star/STAR.md";
/// 覆盖文件：某个目录里存在它时，**只用它**，忽略同目录其它候选文件。
/// 用途是在不动团队共享的 CLAUDE.md 的前提下本地改写指令（对标 pi 的 override 语义）。
/// 建议加进 .gitignore。
const CONTEXT_FILE_OVERRIDE: &str = "AGENTS.override.md";

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileFingerprint {
    modified_at: Option<SystemTime>,
    file_len: u64,
}

type ContextFileFingerprint = (PathBuf, Option<FileFingerprint>);

#[derive(Clone)]
struct ProjectContextCacheEntry {
    source_path: Option<PathBuf>,
    max_chars: usize,
    fingerprint: Option<FileFingerprint>,
    checked_at: Instant,
    content: Option<String>,
}

#[derive(Clone)]
struct MultiLevelCacheEntry {
    source_paths: Vec<PathBuf>,
    max_chars: usize,
    // 缺失的导入目标也必须记录，创建文件后才能使缓存失效。
    file_fingerprints: Vec<ContextFileFingerprint>,
    checked_at: Instant,
    merged_content: Option<String>,
}

fn project_context_max_chars() -> usize {
    std::env::var("STAR_PROJECT_CONTEXT_MAX_CHARS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(DEFAULT_PROJECT_CONTEXT_MAX_CHARS)
}

fn project_context_cache() -> &'static Mutex<HashMap<PathBuf, ProjectContextCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, ProjectContextCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn multi_level_cache() -> &'static Mutex<HashMap<PathBuf, MultiLevelCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, MultiLevelCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn project_context_cache_ttl() -> Duration {
    Duration::from_secs(
        std::env::var("STAR_PROJECT_CONTEXT_CACHE_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(PROJECT_CONTEXT_CACHE_TTL_SECS),
    )
}

fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(FileFingerprint {
        modified_at: metadata.modified().ok(),
        file_len: metadata.len(),
    })
}

fn context_files_are_fresh(fingerprints: &[ContextFileFingerprint]) -> bool {
    fingerprints
        .iter()
        .all(|(path, fingerprint)| file_fingerprint(path) == *fingerprint)
}

/// 在目录中查找第一个匹配的上下文文件
///
/// `AGENTS.override.md` 优先于全部候选：存在即独占。
fn find_context_file_in_dir(dir: &Path) -> Option<PathBuf> {
    let override_path = dir.join(CONTEXT_FILE_OVERRIDE);
    if override_path.exists() {
        return Some(override_path);
    }
    for filename in CONTEXT_FILE_CANDIDATES {
        let p = dir.join(filename);
        if p.exists() {
            return Some(p);
        }
    }
    // 检查 legacy 路径
    let legacy = dir.join(CONTEXT_FILE_LEGACY);
    if legacy.exists() {
        return Some(legacy);
    }
    None
}

/// 递归向上查找项目上下文文件（单文件模式，保持向后兼容）
/// 优先顺序: AGENTS.override.md > STAR.md > STARCODE.md > CLAUDE.md > AGENTS.md > .star/STAR.md
pub fn find_project_context_file(start_dir: &Path) -> Option<PathBuf> {
    let mut current = start_dir;
    loop {
        if let Some(found) = find_context_file_in_dir(current) {
            return Some(found);
        }
        match current.parent() {
            Some(p) => current = p,
            None => break,
        }
    }
    None
}

/// 查找项目根目录（包含 .git 或第一个匹配的上下文文件所在的目录）
fn find_project_root(start_dir: &Path) -> Option<PathBuf> {
    let mut current = start_dir;
    loop {
        if current.join(".git").exists() {
            return Some(current.to_path_buf());
        }
        // 如果目录有上下文文件且父目录没有，也视为项目根
        if find_context_file_in_dir(current).is_some() {
            let parent = current.parent();
            let parent_has_context = parent.and_then(find_context_file_in_dir).is_some();
            if !parent_has_context {
                return Some(current.to_path_buf());
            }
        }
        match current.parent() {
            Some(p) => current = p,
            None => break,
        }
    }
    None
}

/// 单个目录内按加载顺序收集**全部**上下文文件（对标 Claude Code）
///
/// 与 `find_context_file_in_dir` 的区别：后者是「首个命中」，只用于判断
/// 「这个目录算不算项目根」和单文件展示；这里必须收全部，因为 CC 是**拼接**
/// 语义而非**遮蔽**语义 —— 一层目录里的 CLAUDE.md 不会让同目录的
/// CLAUDE.local.md 失效。
///
/// 顺序（先加载 → 后加载，即低优先级 → 高优先级）：
///   STAR.md → STARCODE.md → CLAUDE.md → .claude/CLAUDE.md → CLAUDE.local.md
///
/// 两处刻意的偏差，都写在这里以免后来人「修正」回去：
/// 1. `STAR.md` / `STARCODE.md` 是 StarCode 自有指令，排在 `CLAUDE.md` **之前**
///    而不是遮蔽它。旧实现用 first-hit 导致同时存在 STARCODE.md 和 CLAUDE.md 时
///    只读前者，而 CC 会读 CLAUDE.md —— 同一个仓库两边看到不同指令。
/// 2. `AGENTS.md` 的收不收由调用方全局判定（见 `collect_context_files`），
///    CC 的规则是「CWD 或其任一上层存在 CLAUDE.md / CLAUDE.local.md 就不读
///    AGENTS.md」，这是跨目录的全局判断，不是每目录各自决定。
fn collect_context_files_in_dir(dir: &Path, include_agents: bool) -> Vec<PathBuf> {
    // AGENTS.override.md 存在即独占该目录 —— StarCode 既有语义，保留。
    let override_path = dir.join(CONTEXT_FILE_OVERRIDE);
    if override_path.exists() {
        return vec![override_path];
    }

    let mut files = Vec::new();
    for name in ["STAR.md", "STARCODE.md"] {
        let p = dir.join(name);
        if p.exists() {
            files.push(p);
        }
    }
    // CC 原生位置：根目录 CLAUDE.md 与 .claude/CLAUDE.md 等价，两者都收。
    let claude_md = dir.join("CLAUDE.md");
    if claude_md.exists() {
        files.push(claude_md);
    }
    let claude_dir_md = dir.join(".claude").join("CLAUDE.md");
    if claude_dir_md.exists() {
        files.push(claude_dir_md);
    }
    // 个人层：同目录内排在 CLAUDE.md 之后（CC 语义）。
    let claude_local_md = dir.join("CLAUDE.local.md");
    if claude_local_md.exists() {
        files.push(claude_local_md);
    }
    if include_agents {
        let agents_md = dir.join("AGENTS.md");
        if agents_md.exists() {
            files.push(agents_md);
        }
    }
    // legacy：老版本把指令放在 .star/STAR.md
    let legacy = dir.join(CONTEXT_FILE_LEGACY);
    if legacy.exists() {
        files.push(legacy);
    }
    files
}

/// 收集多级上下文文件路径（对标 Claude Code 的 getClaudeMds）
///
/// 加载顺序（CC 语义）：
/// 1. 用户全局：`~/.star/*` 与 `~/.claude/CLAUDE.md`
/// 2. 项目各层目录，**从文件系统根向下到 CWD**
///
/// 关键：CC 是**拼接**不是**覆盖** —— 所有层的内容全部进 context，顺序从根到
/// CWD，越靠近启动目录的越晚读到（因此事实上「最后读的赢」）。
/// 旧实现把 `collect_context_files` 的返回顺序写成「从高到低」但循环实际是
/// CWD 优先，等于反着来。
fn collect_context_files(start_dir: &Path) -> Vec<PathBuf> {
    collect_context_files_with_home(start_dir, dirs::home_dir().as_deref())
}

fn collect_context_files_with_home(start_dir: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut files = Vec::new();

    // 1. 用户全局上下文（最低优先级，最先加载）
    if let Some(home) = home {
        files.extend(collect_context_files_in_dir(&home.join(".star"), true));
        // CC 的用户层。排在 ~/.star/ 之后。
        let user_claude_md = home.join(".claude").join("CLAUDE.md");
        if user_claude_md.exists() {
            files.push(user_claude_md);
        }
        // home 根下的裸文件（~/.CLAUDE.md 等直接放 home 下的）
        for candidate in CONTEXT_FILE_CANDIDATES {
            let p = home.join(candidate);
            if p.exists() {
                files.push(p);
                break;
            }
        }
    }

    // 2. 先把目录链收集出来（CWD → 上层），供 AGENTS.md 的全局判定使用
    let project_root = find_project_root(start_dir);
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut current = start_dir.to_path_buf();
    loop {
        dirs.push(current.clone());
        // 到达项目根就停止向上遍历
        if let Some(ref root) = project_root {
            if current == *root {
                break;
            }
        }
        match current.parent() {
            Some(p) => {
                // 安全检查：防止无限循环
                if p == current {
                    break;
                }
                current = p.to_path_buf();
            }
            None => break,
        }
    }

    // CC 默认语义：只要 CWD 或其任一上层存在 CLAUDE.md / .claude/CLAUDE.md /
    // CLAUDE.local.md，就完全不读 AGENTS.md。注意 `~/.claude/CLAUDE.md`
    // 与 managed CLAUDE.md **不计入**这个判定（上面已在项目目录外处理）。
    let has_claude_md = dirs.iter().any(|d| {
        d.join("CLAUDE.md").exists()
            || d.join(".claude").join("CLAUDE.md").exists()
            || d.join("CLAUDE.local.md").exists()
    });
    let include_agents = !has_claude_md;

    // 3. 从文件系统根向下到 CWD 遍历
    for dir in dirs.iter().rev() {
        for found in collect_context_files_in_dir(dir, include_agents) {
            // 避免重复（同一路径只收集一次）
            if !files.iter().any(|f| f == &found) {
                files.push(found);
            }
        }
    }

    files
}

/// `@path` 导入展开（对标 Claude Code 的 `@imports`）。
///
/// CC 语义：CLAUDE.md 里的 `@path/to/file` 行会把目标文件内容就地展开进
/// context —— 用户用它把过长的一段指令（比如 API 速查）拆成单独文件管理。
/// 之前这里按字面量把 `@path` 原样送进 system prompt，模型只会看到一行
/// 看不懂的引用。
///
/// 展开规则（抄 CC 的既有约定，见官方 memory 文档）：
/// - 相对路径相对**该文件所在目录**解析；`~/` 解析到 home；
/// - `.md(x)` 全文注入；其它扩展名（代码文件）CC 只摘 symbols，这里
///   简化为**整段注入 + 截断到 100 行** —— 语义等价于「有开头有正文」，
///   且不需要 tree-sitter 依赖；
/// - 代码围栏（```）内不展开 —— 那是给人看的示例，不是导入；
/// - 递归：导入的文件里还可以再 `@import`，深度上限 [`MAX_IMPORT_DEPTH`]，
///   超深的行保留原样；
/// - 环检测：同一次展开里已访问过的文件不再展开（避免 a→b→a 死循环）；
/// - 目标不存在 / 读不出来：保留原行（CC 的失败方向也是「当没看见」，
///   不应让一行坏 import 毁掉整个 CLAUDE.md）。
#[cfg(test)]
fn expand_imports(
    content: &str,
    base_dir: &Path,
    seen: &mut HashSet<PathBuf>,
    depth: usize,
) -> String {
    expand_imports_with_fingerprints(content, base_dir, seen, depth, &mut Vec::new())
}

fn expand_imports_with_fingerprints(
    content: &str,
    base_dir: &Path,
    seen: &mut HashSet<PathBuf>,
    depth: usize,
    fingerprints: &mut Vec<ContextFileFingerprint>,
) -> String {
    expand_imports_with_reads(
        content,
        base_dir,
        seen,
        depth,
        fingerprints,
        &mut Vec::new(),
    )
}

/// 动态规则需要比较实际读取的内容，而不只比较 mtime/长度；旧缓存仍保留原指纹语义。
fn expand_imports_with_reads(
    content: &str,
    base_dir: &Path,
    seen: &mut HashSet<PathBuf>,
    depth: usize,
    fingerprints: &mut Vec<ContextFileFingerprint>,
    reads: &mut Vec<(PathBuf, Option<String>)>,
) -> String {
    let mut out = String::with_capacity(content.len());
    let mut in_fence = false;
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if in_fence {
            out.push_str(line);
            out.push('\n');
            continue;
        }

        let Some(target) = import_target_of(trimmed) else {
            out.push_str(line);
            out.push('\n');
            continue;
        };

        let resolved = resolve_import_path(base_dir, target);
        let stop =
            depth >= MAX_IMPORT_DEPTH || seen.contains(&resolved) || !seen.insert(resolved.clone());
        // seen.insert 已把当前文件记下；stop 的三种情况都原样保留该行。
        if stop {
            out.push_str(line);
            out.push('\n');
            continue;
        }

        fingerprints.push((resolved.clone(), file_fingerprint(&resolved)));
        match std::fs::read_to_string(&resolved) {
            Ok(imported) => {
                reads.push((resolved.clone(), Some(imported.clone())));
                let import_dir = resolved.parent().unwrap_or(base_dir);
                let expanded = expand_imports_with_reads(
                    &imported,
                    import_dir,
                    seen,
                    depth + 1,
                    fingerprints,
                    reads,
                );
                // 展开体带一个提醒标签，模型看得见内容来源。
                out.push_str(&format!(
                    "[imported from {}]\n{}\n[/imported from {}]",
                    target,
                    expanded.trim_end(),
                    target
                ));
                out.push('\n');
            }
            Err(_) => {
                reads.push((resolved, None));
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    // 保持「文件以换行结尾」的既有形态；无尾随换行时 trim 掉最后补的那一个。
    if !content.ends_with('\n') {
        while out.ends_with('\n') {
            out.pop();
        }
    }
    out
}

/// 识别一行是不是 `@path` 导入；返回路径部分。
/// 只认行首（允许缩进）以 `@` 开头、后跟非空白内容的行 —— `邮件@foo` 这类
/// 正文里的 `@` 命不中。
fn import_target_of(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('@')?.trim();
    if rest.is_empty() || rest.chars().next()? == '@' {
        return None;
    }
    // 路径部分到第一个空白为止 —— CC 的 `@import` 没有行内注释语法，
    // `@path 之后的多余内容` 取第一个 token，其余原样保留。
    rest.split_whitespace().next()
}

fn resolve_import_path(base_dir: &Path, target: &str) -> PathBuf {
    if let Some(stripped) = target.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(stripped);
        }
    }
    base_dir.join(target)
}

/// 读取并合并多级上下文文件内容
///
/// 合并策略（对标 Claude Code）：
/// - 全部文件内容按 `collect_context_files` 给出的顺序拼接，每段标注来源
/// - 顺序是「文件系统根 → CWD」，所以**越晚出现的（越靠近 CWD）越优先**
/// - 总字符数受 STAR_PROJECT_CONTEXT_MAX_CHARS 限制
/// - 每段先过 `@import` 展开（见 `expand_imports`）
#[cfg(test)]
fn load_and_merge_context_files(files: &[PathBuf]) -> Option<String> {
    load_context_files_with_fingerprints(files, project_context_max_chars(), &mut Vec::new())
}

fn load_context_files_with_fingerprints(
    files: &[PathBuf],
    max_chars: usize,
    fingerprints: &mut Vec<ContextFileFingerprint>,
) -> Option<String> {
    if files.is_empty() {
        return None;
    }

    let mut merged = String::new();
    let mut total_chars = 0usize;
    let separator = "\n\n---\n\n";

    for (i, path) in files.iter().enumerate() {
        fingerprints.push((path.clone(), file_fingerprint(path)));
        let raw = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(_) => continue,
        };

        // `@import` 展开（对标 Claude Code）。跨文件的环检测共享一个 seen：
        // 根文件收了 `@sub.md`、sub.md 又收根文件时，第二次命中走 stop 分支。
        let base_dir = path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let expanded = expand_imports_with_fingerprints(
            &raw,
            &base_dir,
            &mut HashSet::from([path.clone()]),
            0,
            fingerprints,
        );

        let trimmed = expanded.trim();
        if trimmed.is_empty() {
            continue;
        }

        // 计算来源标签
        let source_label = if let Some(home) = dirs::home_dir() {
            if path.starts_with(&home) {
                format!(
                    "User Global ({})",
                    path.file_name().unwrap_or_default().to_string_lossy()
                )
            } else {
                format!(
                    "Project ({})",
                    path.strip_prefix(
                        find_project_root(path.parent().unwrap_or(path))
                            .unwrap_or_else(|| path.parent().unwrap_or(path).to_path_buf())
                    )
                    .unwrap_or(path)
                    .display()
                )
            }
        } else {
            path.display().to_string()
        };

        let section = if i == 0 && files.len() > 1 {
            // 第一个（全局）用标签标注
            format!("[{}]\n{}", source_label, trimmed)
        } else if files.len() > 1 {
            format!("[{}]\n{}", source_label, trimmed)
        } else {
            trimmed.to_string()
        };

        let section_chars = section.chars().count();
        let separator_chars = separator.chars().count();
        let added_chars = if merged.is_empty() {
            section_chars
        } else {
            separator_chars + section_chars
        };

        if total_chars + added_chars > max_chars {
            // 预算与截断统一按 Unicode 字符计量。`section[..safe_end]` 的索引
            // 是 UTF-8 字节，因此这里必须用 `char_indices` 换算。
            let remaining = max_chars.saturating_sub(total_chars);
            if remaining > 100 {
                let separator_budget = if merged.is_empty() {
                    0
                } else {
                    separator_chars
                };
                let notice = format!(
                    "\n\n... [Truncated at {} chars. Set STAR_PROJECT_CONTEXT_MAX_CHARS to adjust.]",
                    max_chars
                );
                let notice_chars = notice.chars().count();
                let section_budget = remaining.saturating_sub(
                    separator_budget.saturating_add(notice_chars),
                );
                if section_budget > 0 {
                    if !merged.is_empty() {
                        merged.push_str(separator);
                    }
                    let safe_end = section
                        .char_indices()
                        .nth(section_budget)
                        .map(|(i, _)| i)
                        .unwrap_or(section.len());
                    merged.push_str(&section[..safe_end]);
                    merged.push_str(&notice);
                }
            }
            break;
        }

        if !merged.is_empty() {
            merged.push_str(separator);
        }
        merged.push_str(&section);
        total_chars += added_chars;
    }

    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

/// 截断过长的项目上下文，保留前 N 字符
fn truncate_project_context(content: String, max_chars: usize) -> String {
    let total_chars = content.chars().count();
    if total_chars <= max_chars {
        return content;
    }
    let notice = format!(
        "\n\n... [Project context truncated to {} chars (total: {}). Set STAR_PROJECT_CONTEXT_MAX_CHARS to adjust.]",
        max_chars,
        total_chars
    );
    let notice_chars = notice.chars().count();
    if notice_chars >= max_chars {
        return content.chars().take(max_chars).collect();
    }
    let content_budget = max_chars - notice_chars;
    let safe_end = content
        .char_indices()
        .nth(content_budget)
        .map(|(i, _)| i)
        .unwrap_or(content.len());
    format!("{}{}", &content[..safe_end], notice)
}

/// 读取项目上下文文件内容（单文件模式，保持向后兼容）
pub fn load_project_context(start_dir: &Path) -> Option<String> {
    load_single_context_file(
        start_dir,
        find_project_context_file(start_dir),
        project_context_max_chars(),
        project_context_cache(),
    )
}

fn load_single_context_file(
    start_dir: &Path,
    source_path: Option<PathBuf>,
    max_chars: usize,
    cache: &Mutex<HashMap<PathBuf, ProjectContextCacheEntry>>,
) -> Option<String> {
    let cache_key = start_dir.to_path_buf();
    let ttl = project_context_cache_ttl();
    let fingerprint = source_path.as_deref().and_then(file_fingerprint);
    let cached = cache
        .lock()
        .ok()
        .and_then(|cache| cache.get(&cache_key).cloned());

    if let Some(entry) = cached {
        if entry.checked_at.elapsed() < ttl
            && entry.source_path == source_path
            && entry.max_chars == max_chars
            && entry.fingerprint == fingerprint
        {
            return entry.content;
        }
    }

    let content = source_path
        .as_deref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .filter(|raw| !raw.trim().is_empty())
        .map(|raw| truncate_project_context(raw, max_chars));

    // 指纹在读取前采集；读取期间发生变化时不缓存这次结果。
    if source_path.as_deref().and_then(file_fingerprint) == fingerprint {
        if let Ok(mut cache) = cache.lock() {
            cache.insert(
                cache_key,
                ProjectContextCacheEntry {
                    source_path,
                    max_chars,
                    fingerprint,
                    checked_at: Instant::now(),
                    content: content.clone(),
                },
            );
        }
    }

    content
}

/// 加载多级合并的项目上下文（对标 Claude Code 的 getClaudeMds）
///
/// 合并顺序：
/// 1. ~/.star/STAR.md (用户全局偏好)
/// 2. /project/STAR.md (项目根 - 团队共享)
/// 3. /project/src/STAR.md (子目录 - 模块特定)
///
/// 后面的级别优先级更高，内容会被合并注入到 system prompt。
pub fn load_merged_project_context(start_dir: &Path) -> Option<String> {
    load_merged_context_files(
        start_dir,
        collect_context_files(start_dir),
        project_context_max_chars(),
        multi_level_cache(),
    )
}

fn load_merged_context_files(
    start_dir: &Path,
    files: Vec<PathBuf>,
    max_chars: usize,
    cache: &Mutex<HashMap<PathBuf, MultiLevelCacheEntry>>,
) -> Option<String> {
    let cache_key = start_dir.to_path_buf();
    let ttl = project_context_cache_ttl();
    let cached = cache
        .lock()
        .ok()
        .and_then(|cache| cache.get(&cache_key).cloned());

    if let Some(entry) = cached {
        if entry.checked_at.elapsed() < ttl
            && entry.source_paths == files
            && entry.max_chars == max_chars
            && context_files_are_fresh(&entry.file_fingerprints)
        {
            return entry.merged_content;
        }
    }

    let mut fingerprints = Vec::new();
    let merged = load_context_files_with_fingerprints(&files, max_chars, &mut fingerprints);

    if context_files_are_fresh(&fingerprints) {
        if let Ok(mut cache) = cache.lock() {
            cache.insert(
                cache_key,
                MultiLevelCacheEntry {
                    source_paths: files,
                    max_chars,
                    file_fingerprints: fingerprints,
                    checked_at: Instant::now(),
                    merged_content: merged.clone(),
                },
            );
        }
    }

    merged
}

/// 获取所有已加载的上下文文件路径（用于 UI 显示和调试）
pub fn get_context_file_paths(start_dir: &Path) -> Vec<PathBuf> {
    collect_context_files(start_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("starcode-ctx-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn agents_md_is_a_recognized_candidate() {
        let dir = tmp_dir("agents");
        std::fs::write(dir.join("AGENTS.md"), "hi").unwrap();
        assert_eq!(find_context_file_in_dir(&dir), Some(dir.join("AGENTS.md")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_md_still_wins_over_agents_md() {
        let dir = tmp_dir("claude-first");
        std::fs::write(dir.join("AGENTS.md"), "a").unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "c").unwrap();
        assert_eq!(find_context_file_in_dir(&dir), Some(dir.join("CLAUDE.md")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn override_file_shadows_every_other_candidate() {
        let dir = tmp_dir("override");
        std::fs::write(dir.join("STAR.md"), "s").unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "c").unwrap();
        std::fs::write(dir.join("AGENTS.override.md"), "o").unwrap();
        assert_eq!(
            find_context_file_in_dir(&dir),
            Some(dir.join("AGENTS.override.md"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 以下覆盖 `collect_context_files_in_dir`：拼接语义，不是遮蔽语义 ──

    #[test]
    fn dir_collects_claude_md_and_local_md_in_cc_order() {
        let dir = tmp_dir("order");
        std::fs::write(dir.join("CLAUDE.md"), "c").unwrap();
        std::fs::write(dir.join("CLAUDE.local.md"), "l").unwrap();
        let got = collect_context_files_in_dir(&dir, false);
        assert_eq!(
            got,
            vec![dir.join("CLAUDE.md"), dir.join("CLAUDE.local.md")],
            "CLAUDE.local.md 必须排在 CLAUDE.md 之后（CC：个人层最后读到）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dot_claude_claude_md_is_collected() {
        let dir = tmp_dir("dot-claude");
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::write(dir.join(".claude").join("CLAUDE.md"), "dc").unwrap();
        assert_eq!(
            collect_context_files_in_dir(&dir, false),
            vec![dir.join(".claude").join("CLAUDE.md")]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn starcode_md_no_longer_shadows_claude_md() {
        // 语义分歧的核心：旧实现 first-hit 时 STARCODE.md 会顶掉 CLAUDE.md，
        // 导致同一个仓库 StarCode 与 CC 读到不同指令。
        let dir = tmp_dir("no-shadow");
        std::fs::write(dir.join("STARCODE.md"), "s").unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "c").unwrap();
        let got = collect_context_files_in_dir(&dir, false);
        assert_eq!(
            got,
            vec![dir.join("STARCODE.md"), dir.join("CLAUDE.md")],
            "STARCODE.md 与 CLAUDE.md 应并列收集，顺序在前者"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn override_file_still_shadows_whole_dir() {
        let dir = tmp_dir("override2");
        std::fs::write(dir.join("CLAUDE.md"), "c").unwrap();
        std::fs::write(dir.join("CLAUDE.local.md"), "l").unwrap();
        std::fs::write(dir.join("AGENTS.override.md"), "o").unwrap();
        assert_eq!(
            collect_context_files_in_dir(&dir, false),
            vec![dir.join("AGENTS.override.md")]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agents_md_gated_by_caller() {
        let dir = tmp_dir("agents-gate");
        std::fs::write(dir.join("AGENTS.md"), "a").unwrap();
        assert_eq!(
            collect_context_files_in_dir(&dir, false),
            Vec::<PathBuf>::new(),
            "include_agents=false 时不应收 AGENTS.md"
        );
        assert_eq!(
            collect_context_files_in_dir(&dir, true),
            vec![dir.join("AGENTS.md")]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── `@import` 展开（对标 Claude Code 的 `@imports`）──

    #[test]
    fn import_expands_markdown_content() {
        let dir = tmp_dir("import-basic");
        std::fs::write(dir.join("api.md"), "API 速查内容").unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "主要指令\n\n@api.md\n\n其余指令").unwrap();
        let expanded = expand_imports(
            &std::fs::read_to_string(dir.join("CLAUDE.md")).unwrap(),
            &dir,
            &mut HashSet::new(),
            0,
        );
        assert!(
            expanded.contains("API 速查内容"),
            "@import 的目标内容应当被就地展开：{expanded}"
        );
        assert!(
            expanded.contains("[imported from api.md]"),
            "展开体应带来源标签：{expanded}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_inside_code_fence_is_left_alone() {
        let dir = tmp_dir("import-fence");
        std::fs::write(dir.join("api.md"), "SHOULD_NOT_APPEAR").unwrap();
        let content = "# 示例\n\n```markdown\n@api.md 这里只是文档示例\n```\n";
        let expanded = expand_imports(content, &dir, &mut HashSet::new(), 0);
        assert!(
            !expanded.contains("SHOULD_NOT_APPEAR"),
            "围栏里的 @path 是给人看的示例，不展开：{expanded}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_cycle_is_broken_not_looped() {
        let dir = tmp_dir("import-cycle");
        std::fs::write(dir.join("a.md"), "@b.md\ncontent-a").unwrap();
        std::fs::write(dir.join("b.md"), "@a.md\ncontent-b").unwrap();
        // 与合并路径同前提：根文件本身先进入 seen。
        let expanded = expand_imports(
            &std::fs::read_to_string(dir.join("a.md")).unwrap(),
            &dir,
            &mut HashSet::from([dir.join("a.md")]),
            0,
        );
        // a → b 时 a.md 已在 seen 里，b 中的 @a.md 原样保留 —— 出现一次失败方向
        // （字面量行）而不是死循环。
        assert_eq!(
            expanded.matches("content-a").count(),
            1,
            "根文件内容只出现一次：{expanded}"
        );
        assert!(expanded.contains("content-b"), "第二层正常展开：{expanded}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_depth_limit_preserves_the_line() {
        let dir = tmp_dir("import-depth");
        // root 展开于深度 0，@d0..@d4 各层依次 1..=5 —— d4 的内容在深度 5 处理，
        // 它的 @d5.md 触顶被原样保留。链长 = MAX_IMPORT_DEPTH + 1 跳才看得到截断。
        let link = [
            ("root.md", "@d0.md"),
            ("d0.md", "@d1.md"),
            ("d1.md", "@d2.md"),
            ("d2.md", "@d3.md"),
            ("d3.md", "@d4.md\nDEPTH4"),
            ("d4.md", "@d5.md\nDEPTH5"),
            ("d5.md", "NEVER5"),
        ];
        for (name, body) in &link {
            std::fs::write(dir.join(name), body).unwrap();
        }
        let expanded = expand_imports(
            &std::fs::read_to_string(dir.join("root.md")).unwrap(),
            &dir,
            &mut HashSet::from([dir.join("root.md")]),
            0,
        );
        assert!(
            expanded.contains("DEPTH4"),
            "深度上限内的链应整链展开：{expanded}"
        );
        assert!(
            expanded.contains("@d5.md"),
            "第 6 跳起原样保留，不再递归：{expanded}"
        );
        assert!(!expanded.contains("NEVER5"), "超深目标不展开：{expanded}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_missing_target_keeps_the_line() {
        let dir = tmp_dir("import-missing");
        let content = "前文\n\n@does-not-exist.md\n\n后文";
        let expanded = expand_imports(content, &dir, &mut HashSet::new(), 0);
        assert!(
            expanded.contains("@does-not-exist.md"),
            "目标不存在保留原行，不让坏 import 毁掉文件：{expanded}"
        );
        assert!(
            expanded.contains("后文"),
            "坏 import 不截断后续内容：{expanded}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct ContextFixture {
        dir: tempfile::TempDir,
        cache: Mutex<HashMap<PathBuf, MultiLevelCacheEntry>>,
        single_file_cache: Mutex<HashMap<PathBuf, ProjectContextCacheEntry>>,
    }

    impl ContextFixture {
        fn path(&self) -> &Path {
            self.dir.path()
        }

        fn load(&self) -> Option<String> {
            self.load_with_budget(DEFAULT_PROJECT_CONTEXT_MAX_CHARS)
        }

        fn load_with_budget(&self, max_chars: usize) -> Option<String> {
            load_merged_context_files(
                self.path(),
                collect_context_files_with_home(self.path(), None),
                max_chars,
                &self.cache,
            )
        }

        fn load_single(&self) -> Option<String> {
            load_single_context_file(
                self.path(),
                find_context_file_in_dir(self.path()),
                DEFAULT_PROJECT_CONTEXT_MAX_CHARS,
                &self.single_file_cache,
            )
        }
    }

    fn cache_fixture() -> ContextFixture {
        let dir = tempfile::tempdir().expect("create isolated context fixture");
        std::fs::create_dir(dir.path().join(".git")).expect("mark fixture as a project root");
        ContextFixture {
            dir,
            cache: Mutex::new(HashMap::new()),
            single_file_cache: Mutex::new(HashMap::new()),
        }
    }

    #[test]
    fn merged_cache_refreshes_when_character_budget_changes() {
        let dir = cache_fixture();
        let content = "x".repeat(300);
        std::fs::write(dir.path().join("CLAUDE.md"), &content).unwrap();
        let limited = dir.load_with_budget(150).unwrap();
        assert!(
            !limited.contains(&content),
            "the initial budget must truncate"
        );
        assert_eq!(dir.load_with_budget(500).as_deref(), Some(content.as_str()));
    }

    #[test]
    fn merged_cache_tracks_unchanged_dependencies() {
        let dir = cache_fixture();
        std::fs::write(dir.path().join("CLAUDE.md"), "@rules.md").unwrap();
        std::fs::write(dir.path().join("rules.md"), "UNCHANGED_IMPORT").unwrap();
        let original = dir.load().unwrap();
        let files = collect_context_files_with_home(dir.path(), None);
        let entry = dir.cache.lock().unwrap()[dir.path()].clone();
        assert_eq!(entry.source_paths, files);
        assert!(context_files_are_fresh(&entry.file_fingerprints));
        assert_eq!(dir.load().as_deref(), Some(original.as_str()));
    }

    #[test]
    fn single_file_cache_refreshes_when_character_budget_changes() {
        let dir = cache_fixture();
        let path = dir.path().join("CLAUDE.md");
        let content = "x".repeat(300);
        std::fs::write(&path, &content).unwrap();
        let cache = Mutex::new(HashMap::new());
        let load =
            |max_chars| load_single_context_file(dir.path(), Some(path.clone()), max_chars, &cache);
        let limited = load(150).unwrap();
        assert!(
            !limited.contains(&content),
            "the initial budget must truncate"
        );
        assert_eq!(load(500).as_deref(), Some(content.as_str()));
    }

    #[test]
    fn merged_cache_refreshes_changed_import() {
        let dir = cache_fixture();
        let rules = dir.path().join("rules.md");
        std::fs::write(dir.path().join("CLAUDE.md"), "@rules.md").unwrap();
        std::fs::write(&rules, "ORIGINAL_IMPORT").unwrap();
        let original = dir.load().unwrap();
        assert!(original.contains("ORIGINAL_IMPORT"), "{original}");

        std::fs::write(&rules, "UPDATED_IMPORT_WITH_NEW_LENGTH").unwrap();
        let updated = dir.load().unwrap();
        assert!(
            updated.contains("UPDATED_IMPORT_WITH_NEW_LENGTH"),
            "{updated}"
        );
        assert!(!updated.contains("ORIGINAL_IMPORT"), "{updated}");
    }

    #[test]
    fn merged_cache_refreshes_changed_nested_import() {
        let dir = cache_fixture();
        std::fs::write(dir.path().join("CLAUDE.md"), "@rules.md").unwrap();
        std::fs::write(dir.path().join("rules.md"), "@nested.md").unwrap();
        let nested = dir.path().join("nested.md");
        std::fs::write(&nested, "ORIGINAL_NESTED_IMPORT").unwrap();
        let original = dir.load().unwrap();
        assert!(original.contains("ORIGINAL_NESTED_IMPORT"), "{original}");

        std::fs::write(&nested, "UPDATED_NESTED_IMPORT_WITH_NEW_LENGTH").unwrap();
        let updated = dir.load().unwrap();
        assert!(
            updated.contains("UPDATED_NESTED_IMPORT_WITH_NEW_LENGTH"),
            "{updated}"
        );
        assert!(!updated.contains("ORIGINAL_NESTED_IMPORT"), "{updated}");
    }

    #[test]
    fn merged_cache_refreshes_when_missing_import_is_created() {
        let dir = cache_fixture();
        std::fs::write(dir.path().join("CLAUDE.md"), "@missing.md").unwrap();
        let original = dir.load().unwrap();
        assert!(original.contains("@missing.md"), "{original}");

        std::fs::write(dir.path().join("missing.md"), "NEWLY_CREATED_IMPORT").unwrap();
        let updated = dir.load().unwrap();
        assert!(updated.contains("NEWLY_CREATED_IMPORT"), "{updated}");
    }

    #[test]
    fn merged_cache_refreshes_when_import_is_deleted() {
        let dir = cache_fixture();
        let rules = dir.path().join("rules.md");
        std::fs::write(dir.path().join("CLAUDE.md"), "@rules.md").unwrap();
        std::fs::write(&rules, "DELETED_IMPORT_CONTENT").unwrap();
        let original = dir.load().unwrap();
        assert!(original.contains("DELETED_IMPORT_CONTENT"), "{original}");

        std::fs::remove_file(rules).unwrap();
        let updated = dir.load().unwrap();
        assert!(!updated.contains("DELETED_IMPORT_CONTENT"), "{updated}");
        assert!(updated.contains("@rules.md"), "{updated}");
    }

    #[test]
    fn merged_cache_discovers_new_local_instructions() {
        let dir = cache_fixture();
        std::fs::write(dir.path().join("CLAUDE.md"), "SHARED_INSTRUCTIONS").unwrap();
        let original = dir.load().unwrap();
        assert!(original.contains("SHARED_INSTRUCTIONS"), "{original}");

        std::fs::write(dir.path().join("CLAUDE.local.md"), "LOCAL_INSTRUCTIONS").unwrap();
        let updated = dir.load().unwrap();
        assert!(updated.contains("SHARED_INSTRUCTIONS"), "{updated}");
        assert!(updated.contains("LOCAL_INSTRUCTIONS"), "{updated}");
        assert!(
            updated.find("SHARED_INSTRUCTIONS") < updated.find("LOCAL_INSTRUCTIONS"),
            "local instructions must follow shared instructions: {updated}"
        );
    }

    #[test]
    fn merged_cache_discovers_override_instructions() {
        let dir = cache_fixture();
        std::fs::write(dir.path().join("CLAUDE.md"), "SHADOWED_INSTRUCTIONS").unwrap();
        let original = dir.load().unwrap();
        assert!(original.contains("SHADOWED_INSTRUCTIONS"), "{original}");

        std::fs::write(
            dir.path().join("AGENTS.override.md"),
            "OVERRIDE_INSTRUCTIONS",
        )
        .unwrap();
        let updated = dir.load().unwrap();
        assert!(updated.contains("OVERRIDE_INSTRUCTIONS"), "{updated}");
        assert!(!updated.contains("SHADOWED_INSTRUCTIONS"), "{updated}");
    }

    #[test]
    fn single_file_cache_discovers_new_instructions_after_empty_load() {
        let dir = cache_fixture();
        assert_eq!(dir.load_single(), None);
        std::fs::write(dir.path().join("CLAUDE.md"), "NEW_INSTRUCTIONS").unwrap();
        assert_eq!(dir.load_single().as_deref(), Some("NEW_INSTRUCTIONS"));
    }

    #[test]
    fn single_file_cache_discovers_higher_priority_instructions() {
        let dir = cache_fixture();
        std::fs::write(dir.path().join("CLAUDE.md"), "ORIGINAL_INSTRUCTIONS").unwrap();
        assert_eq!(dir.load_single().as_deref(), Some("ORIGINAL_INSTRUCTIONS"));
        std::fs::write(
            dir.path().join("AGENTS.override.md"),
            "OVERRIDE_INSTRUCTIONS",
        )
        .unwrap();
        assert_eq!(dir.load_single().as_deref(), Some("OVERRIDE_INSTRUCTIONS"));
    }

    #[test]
    fn merged_cache_removes_deleted_local_instructions() {
        let dir = cache_fixture();
        std::fs::write(dir.path().join("CLAUDE.md"), "SHARED_INSTRUCTIONS").unwrap();
        let local = dir.path().join("CLAUDE.local.md");
        std::fs::write(&local, "LOCAL_INSTRUCTIONS").unwrap();
        assert!(dir.load().unwrap().contains("LOCAL_INSTRUCTIONS"));

        std::fs::remove_file(local).unwrap();
        let updated = dir.load().unwrap();
        assert!(updated.contains("SHARED_INSTRUCTIONS"), "{updated}");
        assert!(!updated.contains("LOCAL_INSTRUCTIONS"), "{updated}");
    }

    #[test]
    fn merged_cache_restores_shared_instructions_after_override_removal() {
        let dir = cache_fixture();
        std::fs::write(dir.path().join("CLAUDE.md"), "SHARED_INSTRUCTIONS").unwrap();
        let override_file = dir.path().join("AGENTS.override.md");
        std::fs::write(&override_file, "OVERRIDE_INSTRUCTIONS").unwrap();
        assert_eq!(dir.load().as_deref(), Some("OVERRIDE_INSTRUCTIONS"));

        std::fs::remove_file(override_file).unwrap();
        assert_eq!(dir.load().as_deref(), Some("SHARED_INSTRUCTIONS"));
    }

    #[test]
    fn single_file_cache_falls_back_after_override_removal() {
        let dir = cache_fixture();
        std::fs::write(dir.path().join("CLAUDE.md"), "SHARED_INSTRUCTIONS").unwrap();
        let override_file = dir.path().join("AGENTS.override.md");
        std::fs::write(&override_file, "OVERRIDE_INSTRUCTIONS").unwrap();
        assert_eq!(dir.load_single().as_deref(), Some("OVERRIDE_INSTRUCTIONS"));

        std::fs::remove_file(override_file).unwrap();
        assert_eq!(dir.load_single().as_deref(), Some("SHARED_INSTRUCTIONS"));
    }

    #[test]
    fn warm_caches_match_cold_loads_when_budgets_shrink_and_grow() {
        let dir = cache_fixture();
        let path = dir.path().join("CLAUDE.md");
        std::fs::write(&path, "项目规则".repeat(100)).unwrap();
        std::fs::write(dir.path().join("CLAUDE.local.md"), "本地规则".repeat(100)).unwrap();

        for max_chars in [8000, 500, 150, 101, 100, 0, 150, 8000] {
            let files = collect_context_files_with_home(dir.path(), None);
            let cold = load_context_files_with_fingerprints(&files, max_chars, &mut Vec::new());
            assert_eq!(dir.load_with_budget(max_chars), cold, "budget={max_chars}");

            let cold = std::fs::read_to_string(&path)
                .ok()
                .map(|content| truncate_project_context(content, max_chars));
            let warm = load_single_context_file(
                dir.path(),
                Some(path.clone()),
                max_chars,
                &dir.single_file_cache,
            );
            assert_eq!(warm, cold, "single-file budget={max_chars}");
        }
    }

    #[test]
    fn merge_budget_counts_unicode_chars_instead_of_utf8_bytes() {
        let dir = tmp_dir("unicode-budget");
        let global = dir.join("GLOBAL.md");
        let local = dir.join("CLAUDE.local.md");
        std::fs::write(&global, "全局规则".repeat(30)).unwrap();
        std::fs::write(&local, "LOCAL_SENTINEL").unwrap();

        // 字符总量明显小于 300，但 UTF-8 字节总量会超过 300。旧实现会在
        // 第一个来源处提前截断，导致更靠近 CWD 的本地指令整段丢失。
        let merged = load_context_files_with_fingerprints(&[global, local], 300, &mut Vec::new())
            .expect("上下文应成功合并");

        assert!(merged.contains("全局规则"), "{merged}");
        assert!(merged.contains("LOCAL_SENTINEL"), "{merged}");
        assert!(!merged.contains("Truncated at"), "{merged}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_path_run_expands_imports_end_to_end() {
        let dir = tmp_dir("import-merge");
        std::fs::write(dir.join("team-rules.md"), "团队规则正文").unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "@team-rules.md").unwrap();
        let merged = load_and_merge_context_files(&[dir.join("CLAUDE.md")]);
        let merged = merged.expect("CLAUDE.md 非空应产出内容");
        assert!(
            merged.contains("团队规则正文"),
            "合并路径里 @import 应已展开：{merged}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

pub mod classification;
pub mod extract;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::UNIX_EPOCH;

pub use extract::{ExtractedMemory, MemoryExtractor, MemoryExtractorConfig, MemoryType};

/// 单次全量重写的 `project.json` 上限：超出后淘汰最久未读的条目。
const MAX_PROJECT_MEMORY_FILES: usize = 512;
/// 文件访问记忆保留天数（按 `last_read` 判断）。
const PROJECT_MEMORY_RETENTION_DAYS: i64 = 30;

/// `.star/memory.md` 的进程内读-改-写锁，供 `/memory add` 与 `MemoryTool` 共用；
/// 写入本身走原子写，跨进程不会留下半截内容。
pub(crate) fn memory_markdown_io_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    &LOCK
}

/// Project memory - knowledge about the current project
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProjectMemory {
    /// File metadata (path -> description)
    pub files: HashMap<String, FileMeta>,
    /// Coding conventions
    pub conventions: Vec<Convention>,
    /// Dependencies between modules
    pub dependencies: HashMap<String, Vec<String>>,
    /// Last updated timestamp
    pub last_updated: i64,
}

/// Metadata about a file
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileMeta {
    /// Brief description of what this file does
    pub description: String,
    /// Key symbols/functions in this file
    pub symbols: Vec<String>,
    /// Last read timestamp
    pub last_read: i64,
    /// Last modified timestamp
    pub last_modified: i64,
    /// Number of times this file was accessed
    pub access_count: u32,
}

/// A coding convention observed in the project
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Convention {
    /// Type of convention (indentation, naming, etc.)
    pub convention_type: String,
    /// The observed pattern
    pub pattern: String,
    /// Confidence level (0.0 - 1.0)
    pub confidence: f64,
    /// Examples where this was observed
    pub examples: Vec<String>,
}

/// User memory - preferences and history
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UserMemory {
    /// User preferences
    pub preferences: HashMap<String, String>,
    /// Feedback history
    pub feedback: Vec<Feedback>,
    /// Coding style observations
    pub coding_style: CodingStyle,
    /// Last updated timestamp
    pub last_updated: i64,
}

/// User feedback
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Feedback {
    /// What the user said
    pub message: String,
    /// Whether it was positive or negative
    pub sentiment: Sentiment,
    /// Timestamp
    pub timestamp: i64,
}

/// Sentiment of feedback
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Sentiment {
    Positive,
    Negative,
    Neutral,
}

/// Observed coding style
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CodingStyle {
    /// Indentation preference (tabs vs spaces)
    pub indentation: Option<String>,
    /// Quote style (single vs double)
    pub quote_style: Option<String>,
    /// Semicolon usage (for JS/TS)
    pub semicolons: Option<bool>,
    /// Naming convention (camelCase, snake_case, etc.)
    pub naming_convention: Option<String>,
    /// Line ending preference
    pub line_endings: Option<String>,
}

/// Error pattern library
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ErrorMemory {
    /// Patterns of errors encountered
    pub patterns: Vec<ErrorPattern>,
    /// Solutions that worked
    pub solutions: HashMap<String, Vec<String>>,
    /// Last updated timestamp
    pub last_updated: i64,
}

/// An error pattern
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorPattern {
    /// Error message pattern (regex or substring)
    pub pattern: String,
    /// Context where this error occurred
    pub context: String,
    /// Solution that worked
    pub solution: String,
    /// How many times this pattern was seen
    pub occurrence_count: u32,
    /// Last seen timestamp
    pub last_seen: i64,
}

/// 进程内串行化 memory 的「读全量 → 改 → 写全量」，避免并发工具调用互相覆盖。
///
/// 写入经 `atomic_file::atomic_write` 落盘：跨进程只会出现最后一次完整写入胜出，
/// 不会留下半截 JSON。
fn memory_io_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn lock_memory_io() -> Result<MutexGuard<'static, ()>, String> {
    memory_io_lock()
        .lock()
        .map_err(|_| "memory io lock poisoned".to_string())
}

fn memory_task_join_error(err: tokio::task::JoinError) -> String {
    format!("memory io task failed: {err}")
}

fn has_windows_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// 统一分隔符、折叠重复 `/`、去掉结尾 `/` 与开头的 `./` 及 Windows `//?/` 前缀。
fn normalize_slash_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().replace('\\', "/").chars() {
        if ch == '/' {
            if !out.ends_with('/') {
                out.push('/');
            }
        } else {
            out.push(ch);
        }
    }
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    if let Some(rest) = out.strip_prefix("//?/") {
        out = rest.to_string();
    }
    while let Some(rest) = out.strip_prefix("./") {
        out = rest.to_string();
    }
    out
}

/// 把 MSYS/Git Bash 形态的盘符路径（`/mnt/h/...`、`/h/...`）映射成 `h:/...`。
///
/// 只在项目根本身是盘符路径时启用，避免把 POSIX 上真实的 `/mnt/...` 误改。
fn convert_msys_drive_path(path: &str, root: &str) -> String {
    if !has_windows_drive(root) {
        return path.to_string();
    }
    let rest = path.strip_prefix("/mnt/").or_else(|| {
        let tail = path.strip_prefix('/')?;
        // 只有单字母盘符段才按 Git Bash 的 `/h/...` 处理。
        tail.split_once('/')
            .map(|(drive, _)| drive)
            .filter(|drive| drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic())
            .map(|_| tail)
    });
    let Some(rest) = rest else {
        return path.to_string();
    };
    let mut segments = rest.splitn(2, '/');
    let Some(drive) = segments.next() else {
        return path.to_string();
    };
    if drive.len() != 1 || !drive.as_bytes()[0].is_ascii_alphabetic() {
        return path.to_string();
    }
    let letter = drive.to_ascii_lowercase();
    match segments.next() {
        Some(tail) if !tail.is_empty() => format!("{letter}:/{tail}"),
        _ => format!("{letter}:/"),
    }
}

fn strip_root_prefix(root: &str, candidate: &str) -> Option<String> {
    let root = root.trim_end_matches('/');
    if root.is_empty() {
        return None;
    }
    let (compared_candidate, compared_root) = if has_windows_drive(root) {
        (candidate.to_ascii_lowercase(), root.to_ascii_lowercase())
    } else {
        (candidate.to_string(), root.to_string())
    };
    let prefix = format!("{compared_root}/");
    if compared_candidate == compared_root {
        return Some(".".to_string());
    }
    if !compared_candidate.starts_with(&prefix) {
        return None;
    }
    let cut = root.len() + 1;
    candidate.get(cut..).map(str::to_string)
}

/// 把工具参数里的路径规范化为相对项目根的 key。
///
/// 同一文件经 `H:\proj\src\a.rs`、`/mnt/h/proj/src/a.rs`、`./src/a.rs` 等写法传入时
/// 归一到 `src/a.rs`；项目外绝对路径只统一分隔符。
fn normalize_memory_key(project_root: &Path, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let root = normalize_slash_path(&project_root.to_string_lossy());
    let normalized = normalize_slash_path(trimmed);
    if normalized.is_empty() {
        return trimmed.to_string();
    }
    let candidate = convert_msys_drive_path(&normalized, &root);
    let looks_absolute = candidate.starts_with('/') || has_windows_drive(&candidate);
    if !looks_absolute {
        return candidate;
    }
    match strip_root_prefix(&root, &candidate) {
        Some(relative) => relative,
        None => candidate,
    }
}

fn merge_file_meta(dst: &mut FileMeta, src: FileMeta) {
    dst.access_count = dst.access_count.saturating_add(src.access_count);
    dst.last_read = dst.last_read.max(src.last_read);
    dst.last_modified = dst.last_modified.max(src.last_modified);
    if dst.description.is_empty() {
        dst.description = src.description;
    }
    for symbol in src.symbols {
        if !dst.symbols.contains(&symbol) {
            dst.symbols.push(symbol);
        }
    }
}

/// 按保留期与条数上限裁剪文件访问记忆；`last_read == 0` 视为未知时间，按未过期保留。
fn prune_project_memory(memory: &mut ProjectMemory, now: i64) {
    let cutoff = now - PROJECT_MEMORY_RETENTION_DAYS * 86_400;
    memory
        .files
        .retain(|_, meta| meta.last_read == 0 || meta.last_read >= cutoff);
    if memory.files.len() <= MAX_PROJECT_MEMORY_FILES {
        return;
    }

    let mut ranked: Vec<(String, i64, u32)> = memory
        .files
        .iter()
        .map(|(key, meta)| (key.clone(), meta.last_read, meta.access_count))
        .collect();
    ranked.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    let evict = memory.files.len() - MAX_PROJECT_MEMORY_FILES;
    for (key, _, _) in ranked.into_iter().take(evict) {
        memory.files.remove(&key);
    }
}

/// Memory manager - handles loading and saving memory
#[derive(Clone)]
pub struct MemoryManager {
    project_root: PathBuf,
    memory_dir: PathBuf,
}

impl MemoryManager {
    /// Create a new memory manager
    pub fn new(project_root: &Path) -> Self {
        let project_root = crate::core::utils::paths::resolve_project_root(project_root);
        let memory_dir = crate::core::utils::paths::star_path(&project_root, "memory");
        Self {
            project_root,
            memory_dir,
        }
    }

    /// Ensure memory directory exists
    fn ensure_dir_sync(&self) -> Result<(), String> {
        std::fs::create_dir_all(&self.memory_dir).map_err(|e| {
            format!(
                "Failed to create memory directory {}: {e}",
                self.memory_dir.display()
            )
        })
    }

    fn read_json_sync<T: DeserializeOwned + Default>(
        path: &Path,
        label: &str,
    ) -> Result<T, String> {
        if !path.exists() {
            return Ok(T::default());
        }
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("Failed to read {label} {}: {e}", path.display()))?;
        serde_json::from_str(&content)
            .map_err(|e| format!("Failed to parse {label} {}: {e}", path.display()))
    }

    fn save_json_sync<T: Serialize>(
        &self,
        file_name: &str,
        value: &T,
        label: &str,
    ) -> Result<(), String> {
        self.ensure_dir_sync()?;
        let path = self.memory_dir.join(file_name);
        let content = serde_json::to_vec_pretty(value)
            .map_err(|e| format!("Failed to serialize {label}: {e}"))?;
        crate::core::utils::atomic_file::atomic_write(&path, &content)
            .map_err(|e| format!("Failed to write {label} {}: {e}", path.display()))
    }

    fn load_project_memory_sync(&self) -> Result<ProjectMemory, String> {
        let path = self.memory_dir.join("project.json");
        let memory: ProjectMemory = Self::read_json_sync(&path, "project memory")?;
        Ok(self.normalize_project_memory(memory))
    }

    fn save_project_memory_sync(&self, memory: &ProjectMemory) -> Result<(), String> {
        let mut memory = self.normalize_project_memory(memory.clone());
        prune_project_memory(&mut memory, chrono::Utc::now().timestamp());
        self.save_json_sync("project.json", &memory, "project memory")
    }

    /// 合并旧版绝对路径 key 到相对路径 key；重复项合并计数与符号。
    fn normalize_project_memory(&self, mut memory: ProjectMemory) -> ProjectMemory {
        let mut merged: HashMap<String, FileMeta> = HashMap::with_capacity(memory.files.len());
        for (key, meta) in memory.files {
            let key = normalize_memory_key(&self.project_root, &key);
            match merged.entry(key) {
                Entry::Vacant(slot) => {
                    slot.insert(meta);
                }
                Entry::Occupied(mut slot) => merge_file_meta(slot.get_mut(), meta),
            }
        }
        memory.files = merged;
        memory
    }

    fn load_user_memory_sync(&self) -> Result<UserMemory, String> {
        let path = self.memory_dir.join("user.json");
        Self::read_json_sync(&path, "user memory")
    }

    fn save_user_memory_sync(&self, memory: &UserMemory) -> Result<(), String> {
        self.save_json_sync("user.json", memory, "user memory")
    }

    fn load_error_memory_sync(&self) -> Result<ErrorMemory, String> {
        let path = self.memory_dir.join("errors.json");
        Self::read_json_sync(&path, "error memory")
    }

    fn save_error_memory_sync(&self, memory: &ErrorMemory) -> Result<(), String> {
        self.save_json_sync("errors.json", memory, "error memory")
    }

    /// Load project memory
    pub async fn load_project_memory(&self) -> Result<ProjectMemory, String> {
        let manager = self.clone();
        tokio::task::spawn_blocking(move || manager.load_project_memory_sync())
            .await
            .map_err(memory_task_join_error)?
    }

    /// Save project memory
    pub async fn save_project_memory(&self, memory: &ProjectMemory) -> Result<(), String> {
        let manager = self.clone();
        let memory = memory.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = lock_memory_io()?;
            manager.save_project_memory_sync(&memory)
        })
        .await
        .map_err(memory_task_join_error)?
    }

    /// Load user memory
    pub async fn load_user_memory(&self) -> Result<UserMemory, String> {
        let manager = self.clone();
        tokio::task::spawn_blocking(move || manager.load_user_memory_sync())
            .await
            .map_err(memory_task_join_error)?
    }

    /// Save user memory
    pub async fn save_user_memory(&self, memory: &UserMemory) -> Result<(), String> {
        let manager = self.clone();
        let memory = memory.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = lock_memory_io()?;
            manager.save_user_memory_sync(&memory)
        })
        .await
        .map_err(memory_task_join_error)?
    }

    /// Load error memory
    pub async fn load_error_memory(&self) -> Result<ErrorMemory, String> {
        let manager = self.clone();
        tokio::task::spawn_blocking(move || manager.load_error_memory_sync())
            .await
            .map_err(memory_task_join_error)?
    }

    /// Save error memory
    pub async fn save_error_memory(&self, memory: &ErrorMemory) -> Result<(), String> {
        let manager = self.clone();
        let memory = memory.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = lock_memory_io()?;
            manager.save_error_memory_sync(&memory)
        })
        .await
        .map_err(memory_task_join_error)?
    }

    /// Record a file access
    pub async fn record_file_access(
        &self,
        file_path: &str,
        description: Option<&str>,
        symbols: Option<Vec<String>>,
    ) -> Result<(), String> {
        let manager = self.clone();
        let raw_path = file_path.to_string();
        let description = description.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            let _guard = lock_memory_io()?;
            let key = normalize_memory_key(&manager.project_root, &raw_path);
            let now = chrono::Utc::now().timestamp();
            let modified = std::fs::metadata(manager.project_root.join(&key))
                .ok()
                .and_then(|meta| meta.modified().ok())
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or(now);

            let mut memory = manager.load_project_memory_sync()?;
            let entry = memory.files.entry(key).or_insert_with(|| FileMeta {
                description: description.clone().unwrap_or_default(),
                symbols: symbols.clone().unwrap_or_default(),
                last_read: now,
                last_modified: modified,
                access_count: 0,
            });

            entry.last_read = now;
            entry.last_modified = modified;
            entry.access_count = entry.access_count.saturating_add(1);
            if let Some(desc) = &description {
                entry.description = desc.clone();
            }
            if let Some(syms) = symbols {
                entry.symbols = syms;
            }

            memory.last_updated = now;
            manager.save_project_memory_sync(&memory)
        })
        .await
        .map_err(memory_task_join_error)?
    }

    /// Record a user feedback
    pub async fn record_feedback(&self, message: &str, sentiment: Sentiment) -> Result<(), String> {
        let manager = self.clone();
        let message = message.to_string();
        tokio::task::spawn_blocking(move || {
            let _guard = lock_memory_io()?;
            let mut memory = manager.load_user_memory_sync()?;
            let now = chrono::Utc::now().timestamp();

            memory.feedback.push(Feedback {
                message,
                sentiment,
                timestamp: now,
            });

            // Keep only last 100 feedback entries
            if memory.feedback.len() > 100 {
                memory.feedback = memory.feedback.split_off(memory.feedback.len() - 100);
            }

            memory.last_updated = now;
            manager.save_user_memory_sync(&memory)
        })
        .await
        .map_err(memory_task_join_error)?
    }

    /// Record an error pattern
    pub async fn record_error(
        &self,
        pattern: &str,
        context: &str,
        solution: &str,
    ) -> Result<(), String> {
        let manager = self.clone();
        let pattern = pattern.to_string();
        let context = context.to_string();
        let solution = solution.to_string();
        tokio::task::spawn_blocking(move || {
            let _guard = lock_memory_io()?;
            let mut memory = manager.load_error_memory_sync()?;
            let now = chrono::Utc::now().timestamp();

            // Check if this pattern already exists
            if let Some(existing) = memory.patterns.iter_mut().find(|p| p.pattern == pattern) {
                existing.occurrence_count = existing.occurrence_count.saturating_add(1);
                existing.last_seen = now;
                existing.solution = solution;
            } else {
                memory.patterns.push(ErrorPattern {
                    pattern,
                    context,
                    solution,
                    occurrence_count: 1,
                    last_seen: now,
                });
            }

            // Keep only last 200 patterns
            if memory.patterns.len() > 200 {
                memory.patterns = memory.patterns.split_off(memory.patterns.len() - 200);
            }

            memory.last_updated = now;
            manager.save_error_memory_sync(&memory)
        })
        .await
        .map_err(memory_task_join_error)?
    }

    /// Update user coding style observation
    pub async fn update_coding_style(&self, style: &CodingStyle) -> Result<(), String> {
        let manager = self.clone();
        let style = style.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = lock_memory_io()?;
            let mut memory = manager.load_user_memory_sync()?;
            let now = chrono::Utc::now().timestamp();

            // Merge style observations
            if let Some(indent) = &style.indentation {
                memory.coding_style.indentation = Some(indent.clone());
            }
            if let Some(quote) = &style.quote_style {
                memory.coding_style.quote_style = Some(quote.clone());
            }
            if let Some(semi) = style.semicolons {
                memory.coding_style.semicolons = Some(semi);
            }
            if let Some(naming) = &style.naming_convention {
                memory.coding_style.naming_convention = Some(naming.clone());
            }
            if let Some(line_end) = &style.line_endings {
                memory.coding_style.line_endings = Some(line_end.clone());
            }

            memory.last_updated = now;
            manager.save_user_memory_sync(&memory)
        })
        .await
        .map_err(memory_task_join_error)?
    }

    /// Get a summary of the memory state
    pub async fn get_summary(&self) -> Result<MemorySummary, String> {
        let project = self.load_project_memory().await?;
        let user = self.load_user_memory().await?;
        let errors = self.load_error_memory().await?;

        Ok(MemorySummary {
            files_tracked: project.files.len(),
            conventions_count: project.conventions.len(),
            feedback_count: user.feedback.len(),
            error_patterns_count: errors.patterns.len(),
            last_updated: project
                .last_updated
                .max(user.last_updated)
                .max(errors.last_updated),
        })
    }
}

/// Summary of memory state
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemorySummary {
    pub files_tracked: usize,
    pub conventions_count: usize,
    pub feedback_count: usize,
    pub error_patterns_count: usize,
    pub last_updated: i64,
}

/// Format memory summary for display
pub fn format_memory_summary(summary: &MemorySummary) -> String {
    format!(
        "Memory: {} files tracked, {} conventions, {} feedback entries, {} error patterns (last updated: {})",
        summary.files_tracked,
        summary.conventions_count,
        summary.feedback_count,
        summary.error_patterns_count,
        chrono::DateTime::from_timestamp(summary.last_updated, 0)
            .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "never".to_string())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_memory_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let manager = MemoryManager::new(dir.path());

        // Record file access
        manager
            .record_file_access(
                "src/main.rs",
                Some("Main entry point"),
                Some(vec!["main".to_string(), "init".to_string()]),
            )
            .await
            .unwrap();

        // Load and verify
        let memory = manager.load_project_memory().await.unwrap();
        assert_eq!(memory.files.len(), 1);
        assert_eq!(memory.files["src/main.rs"].description, "Main entry point");
        assert_eq!(memory.files["src/main.rs"].access_count, 1);
    }

    #[tokio::test]
    async fn test_error_recording() {
        let dir = tempfile::tempdir().unwrap();
        let manager = MemoryManager::new(dir.path());

        // Record error
        manager
            .record_error(
                "string not found",
                "replace operation",
                "re-read file first",
            )
            .await
            .unwrap();

        // Load and verify
        let memory = manager.load_error_memory().await.unwrap();
        assert_eq!(memory.patterns.len(), 1);
        assert_eq!(memory.patterns[0].pattern, "string not found");
        assert_eq!(memory.patterns[0].occurrence_count, 1);
    }

    #[test]
    fn normalizes_native_and_msys_paths_to_relative_keys() {
        let root = Path::new("H:/test/starcode");
        assert_eq!(
            normalize_memory_key(root, r"H:\test\starcode\src\main.rs"),
            "src/main.rs"
        );
        assert_eq!(
            normalize_memory_key(root, "/mnt/h/test/starcode/src/lib.rs"),
            "src/lib.rs"
        );
        assert_eq!(
            normalize_memory_key(root, "/h/test/starcode/Cargo.toml"),
            "Cargo.toml"
        );
        assert_eq!(
            normalize_memory_key(root, "h:/test/starcode/docs/README.md"),
            "docs/README.md"
        );
        assert_eq!(
            normalize_memory_key(root, "./src/core/mod.rs"),
            "src/core/mod.rs"
        );
        assert_eq!(
            normalize_memory_key(root, r"H:\other\file.rs"),
            "H:/other/file.rs"
        );

        let posix_root = Path::new("/tmp/project");
        assert_eq!(
            normalize_memory_key(posix_root, "/tmp/project/src/a.rs"),
            "src/a.rs"
        );
        assert_eq!(
            normalize_memory_key(posix_root, "/tmp/other/a.rs"),
            "/tmp/other/a.rs"
        );
    }

    #[tokio::test]
    async fn migrates_legacy_absolute_keys_and_merges_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let manager = MemoryManager::new(dir.path());
        let memory_dir = dir.path().join(".star").join("memory");
        std::fs::create_dir_all(&memory_dir).unwrap();

        let absolute_key = format!("{}/src/lib.rs", dir.path().display());
        let mut legacy = ProjectMemory::default();
        legacy.files.insert(
            absolute_key.clone(),
            FileMeta {
                description: "from absolute".to_string(),
                symbols: vec!["a".to_string()],
                last_read: 100,
                last_modified: 100,
                access_count: 2,
            },
        );
        legacy.files.insert(
            "src/lib.rs".to_string(),
            FileMeta {
                description: String::new(),
                symbols: vec!["b".to_string()],
                last_read: 200,
                last_modified: 200,
                access_count: 1,
            },
        );
        std::fs::write(
            memory_dir.join("project.json"),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        )
        .unwrap();

        let loaded = manager.load_project_memory().await.unwrap();
        assert_eq!(loaded.files.len(), 1, "绝对路径与相对路径 key 应合并");
        let entry = &loaded.files["src/lib.rs"];
        assert_eq!(entry.access_count, 3);
        assert_eq!(entry.last_read, 200);
        assert_eq!(entry.description, "from absolute");
        let mut symbols = entry.symbols.clone();
        symbols.sort();
        assert_eq!(symbols, vec!["a".to_string(), "b".to_string()]);

        manager
            .record_file_access(&absolute_key, None, None)
            .await
            .unwrap();
        let reloaded = manager.load_project_memory().await.unwrap();
        assert_eq!(reloaded.files.len(), 1);
        assert_eq!(reloaded.files["src/lib.rs"].access_count, 4);
        let raw = std::fs::read_to_string(memory_dir.join("project.json")).unwrap();
        assert!(
            !raw.contains(&absolute_key.replace('\\', "\\\\")),
            "写回后不应再保留绝对路径 key"
        );
    }

    #[test]
    fn prunes_expired_and_excess_file_memory() {
        let now = 1_800_000_000;
        let mut memory = ProjectMemory::default();
        memory.files.insert(
            "old.rs".to_string(),
            FileMeta {
                description: String::new(),
                symbols: Vec::new(),
                last_read: now - 40 * 86_400,
                last_modified: 0,
                access_count: 99,
            },
        );
        memory.files.insert(
            "fresh.rs".to_string(),
            FileMeta {
                description: String::new(),
                symbols: Vec::new(),
                last_read: now,
                last_modified: 0,
                access_count: 1,
            },
        );
        prune_project_memory(&mut memory, now);
        assert!(memory.files.contains_key("fresh.rs"));
        assert!(!memory.files.contains_key("old.rs"), "超过保留期应淘汰");

        let mut capped = ProjectMemory::default();
        for i in 0..(MAX_PROJECT_MEMORY_FILES + 5) {
            capped.files.insert(
                format!("file_{i:04}.rs"),
                FileMeta {
                    description: String::new(),
                    symbols: Vec::new(),
                    last_read: now - i as i64,
                    last_modified: 0,
                    access_count: 1,
                },
            );
        }
        prune_project_memory(&mut capped, now);
        assert_eq!(capped.files.len(), MAX_PROJECT_MEMORY_FILES);
        assert!(
            !capped.files.contains_key("file_0516.rs"),
            "最久未读的应淘汰"
        );
        assert!(capped.files.contains_key("file_0000.rs"), "最近读的应保留");
    }

    #[tokio::test]
    async fn concurrent_file_access_records_do_not_lose_updates() {
        let dir = tempfile::tempdir().unwrap();
        let manager = MemoryManager::new(dir.path());
        let mut handles = Vec::new();
        for _ in 0..16 {
            let manager = manager.clone();
            handles.push(tokio::spawn(async move {
                manager.record_file_access("src/main.rs", None, None).await
            }));
        }
        for handle in handles {
            handle.await.unwrap().unwrap();
        }

        let loaded = manager.load_project_memory().await.unwrap();
        assert_eq!(loaded.files["src/main.rs"].access_count, 16);
        let names: Vec<String> = std::fs::read_dir(dir.path().join(".star").join("memory"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["project.json".to_string()], "不应残留临时文件");
    }
}

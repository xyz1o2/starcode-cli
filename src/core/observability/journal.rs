//! 版本化 Runtime Journal：把一次用户回合的结构化事实写入项目本地 JSONL。
//!
//! 设计约束：
//! - 事件 schema 带 `schema_version`，未知读取方可以按版本演进；每行有稳定的
//!   `event_id = run_id:seq` 作为诊断证据引用。
//! - 写入走独立线程，异步 agent 路径只做 channel send 与 `flush` 确认，不直接阻塞
//!   在文件 I/O 上。写入失败静默丢弃，诊断不依赖“日志一定完整”。
//! - 所有字符串与工具参数在入队前脱敏、截断；不记录完整 prompt/输出/推理正文。
use crate::core::run_identity::RunId;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

pub const JOURNAL_SCHEMA_VERSION: u32 = 1;
pub const JOURNAL_MAX_BYTES: u64 = 5 * 1024 * 1024;
pub const JOURNAL_KEEP_ROTATED: u32 = 3;
const JOURNAL_STRING_LIMIT: usize = 512;

/// 单条 journal 事件。字段命名保持稳定；诊断读取方按 `schema_version` 兼容处理。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JournalEvent {
    pub schema_version: u32,
    pub event_id: String,
    pub ts: String,
    pub seq: u64,
    pub event: String,
    pub run_id: String,
    pub session_id: String,
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub originating_tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u32>,
    #[serde(default)]
    pub data: Value,
}

enum JournalCommand {
    Line(String),
    Flush(mpsc::Sender<()>),
}

struct JournalInner {
    path: PathBuf,
    max_bytes: u64,
    keep_rotated: u32,
    trace_sample_percent: u8,
    trace_seq: AtomicU64,
    tx: Mutex<Option<mpsc::Sender<JournalCommand>>>,
    seq: AtomicU64,
}

/// 可克隆的 journal 句柄。禁用态没有写线程；克隆共享同一序号与写入队列。
#[derive(Clone)]
pub struct RuntimeJournal {
    inner: Option<Arc<JournalInner>>,
}

impl Default for RuntimeJournal {
    fn default() -> Self {
        Self::disabled()
    }
}

impl RuntimeJournal {
    pub fn disabled() -> Self {
        Self { inner: None }
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// 使用默认容量与保留份数写入指定路径。
    pub fn for_path(path: PathBuf) -> Self {
        Self::for_path_with_limits(
            path,
            journal_max_bytes_from_env(),
            journal_keep_rotated_from_env(),
        )
    }

    pub(crate) fn for_path_with_limits(path: PathBuf, max_bytes: u64, keep_rotated: u32) -> Self {
        Self {
            inner: Some(Arc::new(JournalInner {
                path,
                max_bytes,
                keep_rotated,
                trace_sample_percent: trace_sample_percent_from_env(),
                trace_seq: AtomicU64::new(0),
                // 写线程按需启动：只初始化配置但不实际运行回合时不占线程，也不建文件。
                tx: Mutex::new(None),
                seq: AtomicU64::new(0),
            })),
        }
    }

    /// 按项目存储与环境变量构造 journal。`STAR_RUNTIME_JOURNAL=0/false/off` 关闭。
    pub fn from_config(config: &crate::core::config::Config) -> Self {
        if !journal_enabled_from_env() {
            return Self::disabled();
        }
        Self::for_path(resolve_journal_path(config.project_root()))
    }

    /// 仅测试/诊断工具用：按指定项目根解析路径，不读取 `Config`。
    pub fn for_project_root(project_root: &Path) -> Self {
        if !journal_enabled_from_env() {
            return Self::disabled();
        }
        Self::for_path(resolve_journal_path(project_root))
    }

    pub fn path(&self) -> Option<&Path> {
        self.inner.as_ref().map(|inner| inner.path.as_path())
    }

    /// 写入一条已脱敏事件；序号在共享 sink 内单调递增。
    pub fn record(&self, run: &RunId, event: &str, turn: Option<u32>, data: Value) {
        let Some(inner) = &self.inner else {
            return;
        };
        if event == "trace" {
            let trace_seq = inner.trace_seq.fetch_add(1, Ordering::Relaxed) + 1;
            if !should_sample_trace(trace_seq, inner.trace_sample_percent) {
                return;
            }
        }
        let seq = inner.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let journal_event = JournalEvent {
            schema_version: JOURNAL_SCHEMA_VERSION,
            event_id: format!("{}:{}", run.run_id, seq),
            ts: Utc::now().to_rfc3339(),
            seq,
            event: event.to_string(),
            run_id: run.run_id.clone(),
            session_id: run.session_id.clone(),
            agent_id: run.agent_id.clone(),
            parent_run_id: run.parent_run_id.clone(),
            originating_tool_call_id: run.originating_tool_call_id.clone(),
            turn,
            data: sanitize_value(&data),
        };
        let Ok(line) = serde_json::to_string(&journal_event) else {
            return;
        };
        let mut tx = inner
            .tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if tx.is_none() {
            *tx = spawn_writer(inner.path.clone(), inner.max_bytes, inner.keep_rotated);
        }
        if let Some(sender) = tx.as_ref() {
            let _ = sender.send(JournalCommand::Line(line));
        }
    }

    /// 等待写线程确认当前队列已落盘。回合终态与测试使用。
    pub fn flush(&self) {
        let Some(inner) = &self.inner else {
            return;
        };
        let tx = inner
            .tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(tx) = tx else {
            return;
        };
        let (done_tx, done_rx) = mpsc::channel();
        if tx.send(JournalCommand::Flush(done_tx)).is_ok() {
            let _ = done_rx.recv();
        }
    }
}

fn journal_max_bytes_from_env() -> u64 {
    std::env::var("STAR_RUNTIME_JOURNAL_MAX_BYTES")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|value| *value >= 1024)
        .unwrap_or(JOURNAL_MAX_BYTES)
}

fn journal_keep_rotated_from_env() -> u32 {
    std::env::var("STAR_RUNTIME_JOURNAL_KEEP")
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .map(|value| value.min(32))
        .unwrap_or(JOURNAL_KEEP_ROTATED)
}

/// 采样率按百分比表示：100 保留全部 trace，0 丢弃全部 trace。
fn trace_sample_percent_from_env() -> u8 {
    let rate = std::env::var("STAR_RUNTIME_JOURNAL_TRACE_SAMPLE_PERCENT")
        .ok()
        .and_then(|raw| raw.trim().parse::<u8>().ok())
        .unwrap_or(100)
        .min(100);
    rate
}

fn should_sample_trace(trace_seq: u64, sample_percent: u8) -> bool {
    if sample_percent >= 100 {
        return true;
    }
    if sample_percent == 0 {
        return false;
    }
    let current = u128::from(trace_seq) * u128::from(sample_percent) / 100;
    let previous = u128::from(trace_seq.saturating_sub(1)) * u128::from(sample_percent) / 100;
    current > previous
}

/// 解析 `STAR_RUNTIME_JOURNAL` 开关；默认开启，只识别显式关闭值。
pub fn journal_enabled_from_env() -> bool {
    match std::env::var("STAR_RUNTIME_JOURNAL") {
        Ok(raw) => enabled_value(Some(raw.as_str())),
        Err(_) => enabled_value(None),
    }
}

fn enabled_value(raw: Option<&str>) -> bool {
    match raw.map(str::trim) {
        None | Some("") => true,
        Some(value) => !matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
    }
}

/// 解析 journal 路径：`STAR_RUNTIME_JOURNAL_PATH` 优先，相对路径按项目根解析。
pub fn resolve_journal_path(project_root: &Path) -> PathBuf {
    if let Some(raw) = std::env::var_os("STAR_RUNTIME_JOURNAL_PATH") {
        let trimmed = raw.to_string_lossy().trim().to_string();
        if !trimmed.is_empty() {
            let configured = PathBuf::from(trimmed);
            return if configured.is_absolute() {
                configured
            } else {
                project_root.join(configured)
            };
        }
    }
    crate::core::config::storage::Storage::new(project_root.to_path_buf()).runtime_journal_path()
}

/// 按时间顺序返回轮转历史与活跃文件（最老 → 最新）。不存在的文件跳过。
pub fn history_paths(path: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for n in (1..=32u32).rev() {
        let candidate = rotated_name(path, n);
        if candidate.exists() {
            paths.push(candidate);
        }
    }
    if path.exists() {
        paths.push(path.to_path_buf());
    }
    paths
}

/// 轻量确定性失败分类；仅用于诊断聚类，不替代模型/工具自己的错误结构。
pub fn classify_tool_failure(tool_name: &str, message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if has(&[
        "permission",
        "access denied",
        "not allowed",
        "denied",
        "blocked",
    ]) {
        return "permission";
    }
    if has(&["timeout", "timed out", "deadline exceeded"]) {
        return "timeout";
    }
    if has(&["not found", "no such file", "enoent"]) {
        return "not_found";
    }
    if has(&["syntax error", "compile", "compilation", "cannot find"]) {
        return "syntax";
    }
    if has(&["test failed", "assertion", "tests failed"]) {
        return "test_failure";
    }
    if crate::core::tools::constants::resolve_registered_tool_name(tool_name) == "Bash" {
        return "runtime";
    }
    "tool_error"
}

fn rotated_name(path: &Path, n: u32) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

fn spawn_writer(
    path: PathBuf,
    max_bytes: u64,
    keep_rotated: u32,
) -> Option<mpsc::Sender<JournalCommand>> {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("star-runtime-journal".to_string())
        .spawn(move || writer_loop(path, max_bytes, keep_rotated, rx));
    match spawned {
        Ok(_) => Some(tx),
        Err(_) => None,
    }
}

fn writer_loop(
    path: PathBuf,
    max_bytes: u64,
    keep_rotated: u32,
    rx: mpsc::Receiver<JournalCommand>,
) {
    let mut file: Option<File> = None;
    for command in rx {
        match command {
            JournalCommand::Line(line) => {
                if append_line(&path, &line, &mut file, max_bytes, keep_rotated).is_err() {
                    // 单次写失败不应终止写线程；丢弃坏句柄，下一条再尝试重开。
                    file = None;
                }
            }
            JournalCommand::Flush(done) => {
                if let Some(file) = file.as_mut() {
                    let _ = file.flush();
                }
                let _ = done.send(());
            }
        }
    }
}

fn append_line(
    path: &Path,
    line: &str,
    file: &mut Option<File>,
    max_bytes: u64,
    keep_rotated: u32,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let should_rotate = file
        .as_ref()
        .and_then(|handle| handle.metadata().ok())
        .map(|meta| meta.len() >= max_bytes)
        .unwrap_or(false);
    if should_rotate {
        *file = None;
        rotate_chain(path, keep_rotated);
    }
    if file.is_none() {
        *file = Some(OpenOptions::new().create(true).append(true).open(path)?);
    }
    let handle = file
        .as_mut()
        .ok_or_else(|| std::io::Error::other("journal file handle unavailable"))?;
    handle.write_all(line.as_bytes())?;
    handle.write_all(b"\n")?;
    Ok(())
}

/// 滚动链：删最老、`.N-1 → .N`、活跃文件 → `.1`。失败保留现状。
fn rotate_chain(path: &Path, keep: u32) {
    if keep == 0 {
        let _ = std::fs::remove_file(path);
        return;
    }
    let _ = std::fs::remove_file(rotated_name(path, keep));
    for i in (1..keep).rev() {
        let from = rotated_name(path, i);
        let to = rotated_name(path, i + 1);
        let _ = std::fs::remove_file(&to);
        let _ = std::fs::rename(&from, &to);
    }
    let first = rotated_name(path, 1);
    let _ = std::fs::remove_file(&first);
    let _ = std::fs::rename(path, &first);
}

/// 把 `AgentEvent` 的结构化事实映射为 journal 事件。
///
/// 逐 token 增量与最终正文只在事件流/transcript 里存在，不进入 journal；
/// 工具参数经过敏感字段脱敏与截断。外层直接 `yield` 的事件也需要调用本函数
/// 入账，来自 fresh Agent 的桥接事件已由 `Agent::emit_event` 入账，不要重复记录。
pub fn record_agent_event(
    journal: &RuntimeJournal,
    run: &RunId,
    event: &crate::agent::messaging::events::AgentEvent,
    turn: Option<u32>,
) {
    use crate::agent::messaging::events::AgentEvent;
    use serde_json::json;

    match event {
        AgentEvent::Trace { event, payload } => {
            let inferred_turn = turn.or_else(|| {
                payload
                    .get("turn")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
            });
            journal.record(
                run,
                "trace",
                inferred_turn,
                json!({"name": event, "payload": payload}),
            );
        }
        AgentEvent::ToolStarted { tool_call } => {
            journal.record(
                run,
                "tool_started",
                turn,
                json!({
                    "tool": tool_call.function.name,
                    "tool_call_id": tool_call.id,
                    "arguments": sanitized_arguments(&tool_call.function.arguments),
                }),
            );
        }
        AgentEvent::ToolFinished { tool_call, result } => {
            let mut data = serde_json::Map::new();
            data.insert(
                "tool".to_string(),
                Value::String(tool_call.function.name.clone()),
            );
            data.insert(
                "tool_call_id".to_string(),
                Value::String(tool_call.id.clone()),
            );
            data.insert("success".to_string(), Value::Bool(result.success));
            let output_chars = result
                .output
                .as_deref()
                .or(result.llm_content.as_deref())
                .map(|text| text.chars().count())
                .unwrap_or(0);
            data.insert("output_chars".to_string(), json!(output_chars));
            if !result.success {
                let error = result
                    .error
                    .as_deref()
                    .or(result.output.as_deref())
                    .unwrap_or("tool failed");
                data.insert(
                    "error_category".to_string(),
                    Value::String(
                        classify_tool_failure(&tool_call.function.name, error).to_string(),
                    ),
                );
                data.insert(
                    "error".to_string(),
                    Value::String(sanitize_text(error, JOURNAL_STRING_LIMIT)),
                );
            }
            journal.record(run, "tool_finished", turn, Value::Object(data));
        }
        AgentEvent::StatsUpdate {
            token_usage: Some(usage),
        } => {
            let data = serde_json::to_value(usage).unwrap_or(Value::Null);
            journal.record(run, "usage", turn, data);
        }
        AgentEvent::Error(message) => {
            journal.record(run, "error", turn, json!({"message": message}));
        }
        AgentEvent::TextDelta(_)
        | AgentEvent::ReasoningDelta(_)
        | AgentEvent::ToolProgress { .. }
        | AgentEvent::Message(_)
        | AgentEvent::TurnFinished
        | AgentEvent::Done
        | AgentEvent::StatsUpdate { token_usage: None } => {}
    }
}

fn sanitized_arguments(raw: &str) -> String {
    let safe = match serde_json::from_str::<Value>(raw) {
        Ok(value) => serde_json::to_string(&sanitize_value(&value))
            .unwrap_or_else(|_| sanitize_text(raw, JOURNAL_STRING_LIMIT)),
        Err(_) => sanitize_text(raw, JOURNAL_STRING_LIMIT),
    };
    truncate_chars(&safe, JOURNAL_STRING_LIMIT)
}

/// 一次用户回合的 journal 生命周期守卫。
///
/// `start` 立即写入 `run_started`；正常/错误终态必须调用 `finish`；如果流在
/// 完成前被提前 drop，`Drop` 会补记 `cancelled`，保证不会留下无终态的悬空记录。
pub struct RunJournalGuard {
    journal: RuntimeJournal,
    run: RunId,
    started_at: std::time::Instant,
    finished: bool,
}

impl RunJournalGuard {
    pub fn start(
        journal: RuntimeJournal,
        run: RunId,
        model: &str,
        provider_id: Option<&str>,
        working_dir: &Path,
        input_chars: usize,
    ) -> Self {
        let guard = Self {
            journal,
            run,
            started_at: std::time::Instant::now(),
            finished: false,
        };
        guard.journal.record(
            &guard.run,
            "run_started",
            None,
            serde_json::json!({
                "model": model,
                "provider_id": provider_id.unwrap_or(""),
                "working_dir": working_dir.to_string_lossy(),
                "input_chars": input_chars,
            }),
        );
        guard
    }

    pub fn run_id(&self) -> &RunId {
        &self.run
    }

    pub fn finish(mut self, outcome: &str, error: Option<&str>) {
        self.record_finish(outcome, error);
    }

    fn record_finish(&mut self, outcome: &str, error: Option<&str>) {
        if self.finished {
            return;
        }
        self.finished = true;
        let duration_ms = self.started_at.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let mut data = serde_json::Map::new();
        data.insert("outcome".to_string(), Value::String(outcome.to_string()));
        data.insert("duration_ms".to_string(), serde_json::json!(duration_ms));
        let error_category = match error {
            Some(message) if outcome == "error" => classify_tool_failure("run", message),
            _ => outcome,
        };
        data.insert(
            "error_category".to_string(),
            Value::String(error_category.to_string()),
        );
        if let Some(message) = error {
            data.insert(
                "error".to_string(),
                Value::String(sanitize_text(message, JOURNAL_STRING_LIMIT)),
            );
        }
        self.journal
            .record(&self.run, "run_finished", None, Value::Object(data));
        self.journal.flush();
    }
}

impl Drop for RunJournalGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.record_finish("cancelled", Some("stream dropped before completion"));
        }
    }
}

/// 递归脱敏：敏感键的值替换为 `[redacted]`，字符串截断并抹掉常见凭据形态。
pub fn sanitize_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, child) in map {
                if is_sensitive_key(key) {
                    out.insert(key.clone(), Value::String("[redacted]".to_string()));
                } else {
                    out.insert(key.clone(), sanitize_value(child));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize_value).collect()),
        Value::String(text) => Value::String(sanitize_text(text, JOURNAL_STRING_LIMIT)),
        other => other.clone(),
    }
}

/// token 用量字段是诊断必需的非敏感计数，不按凭据键脱敏。
fn is_usage_counter_key(lower: &str) -> bool {
    matches!(
        lower,
        "total_tokens"
            | "prompt_tokens"
            | "completion_tokens"
            | "cached_tokens"
            | "input_tokens"
            | "output_tokens"
            | "reasoning_tokens"
            | "token_usage"
            | "total_token_usage"
            | "tokens_used"
            | "max_tokens"
    )
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    if is_usage_counter_key(&lower) {
        return false;
    }
    [
        "key",
        "token",
        "secret",
        "password",
        "passwd",
        "authorization",
        "cookie",
        "credential",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// 文本脱敏 + 截断。按空白切分 token，抹掉常见密钥形态后以单空格连接。
pub fn sanitize_text(text: &str, limit: usize) -> String {
    let redacted = text
        .split_whitespace()
        .map(|token| {
            let lower = token.to_ascii_lowercase();
            let sensitive = lower.starts_with("sk-")
                || lower.starts_with("bearer")
                || lower.contains("api_key=")
                || lower.contains("apikey=")
                || lower.contains("access_token=")
                || lower.contains("token=")
                || lower.contains("secret=")
                || lower.contains("password=")
                || lower.starts_with("authorization:");
            if sensitive {
                "[redacted]".to_string()
            } else {
                token.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    truncate_chars(&redacted, limit)
}

pub(crate) fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    if limit == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(run_id: &str) -> RunId {
        RunId::root(run_id, "session-test", "lead", None)
    }

    #[test]
    fn enabled_value_defaults_on_and_accepts_explicit_off() {
        assert!(enabled_value(None));
        assert!(enabled_value(Some("")));
        assert!(enabled_value(Some("1")));
        assert!(enabled_value(Some("on")));
        assert!(!enabled_value(Some("0")));
        assert!(!enabled_value(Some("false")));
        assert!(!enabled_value(Some("OFF")));
        assert!(!enabled_value(Some("no")));
    }

    #[test]
    fn trace_sampling_keeps_only_configured_share_and_never_affects_other_events() {
        assert!(should_sample_trace(1, 100));
        assert!(!should_sample_trace(1, 0));
        assert_eq!(
            (1..=100)
                .filter(|seq| should_sample_trace(*seq, 25))
                .count(),
            25
        );
        assert_eq!(
            (1..=100).filter(|seq| should_sample_trace(*seq, 1)).count(),
            1
        );
    }

    #[test]
    fn sanitize_value_redacts_sensitive_keys_and_credentials() {
        let value = json!({
            "api_key": "sk-live-secret",
            "nested": {"access_token": "abc", "command": "curl -H Authorization: Bearer sk-123456"},
            "items": ["sk-abcdef", "safe text"],
            "count": 3
        });
        let sanitized = sanitize_value(&value);
        let rendered = serde_json::to_string(&sanitized).expect("json");
        assert!(!rendered.contains("sk-live-secret"));
        assert!(!rendered.contains("sk-123456"));
        assert!(!rendered.contains("sk-abcdef"));
        assert_eq!(sanitized["api_key"], "[redacted]");
        assert_eq!(sanitized["nested"]["access_token"], "[redacted]");
        assert_eq!(sanitized["count"], 3);
        assert!(rendered.contains("safe text"));
    }

    #[test]
    fn sanitize_text_truncates_on_char_boundaries() {
        let text = "中文".repeat(20);
        let truncated = sanitize_text(&text, 10);
        assert_eq!(truncated.chars().count(), 10);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn journal_records_events_with_stable_evidence_ids_and_reads_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("runtime").join("journal.jsonl");
        let journal = RuntimeJournal::for_path(path.clone());
        assert!(journal.is_enabled());
        let id = run("run-1");
        journal.record(
            &id,
            "run_started",
            None,
            json!({"model": "test-model", "input_chars": 5}),
        );
        journal.record(
            &id,
            "tool_finished",
            None,
            json!({"tool": "Bash", "success": false, "error": "boom"}),
        );
        journal.flush();

        let content = std::fs::read_to_string(&path).expect("journal file");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: JournalEvent = serde_json::from_str(lines[0]).expect("first event");
        let second: JournalEvent = serde_json::from_str(lines[1]).expect("second event");
        assert_eq!(first.schema_version, JOURNAL_SCHEMA_VERSION);
        assert_eq!(first.event_id, "run-1:1");
        assert_eq!(second.event_id, "run-1:2");
        assert_eq!(second.event, "tool_finished");
        assert_eq!(second.run_id, "run-1");
        assert_eq!(second.session_id, "session-test");
    }

    #[test]
    fn journal_rotates_when_file_exceeds_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal.jsonl");
        let journal = RuntimeJournal::for_path_with_limits(path.clone(), 400, 2);
        let id = run("run-rotate");
        for index in 0..8 {
            journal.record(
                &id,
                "trace",
                None,
                json!({"name": "model_request_started", "index": index}),
            );
        }
        journal.flush();

        assert!(path.exists());
        assert!(rotated_name(&path, 1).exists(), "rotation should keep .1");
        let history = history_paths(&path);
        assert!(history.len() >= 2, "history paths: {history:?}");
        let oldest = history.first().expect("oldest");
        let newest = history.last().expect("newest");
        assert_eq!(newest, &path);
        assert!(oldest.to_string_lossy().contains(".1") || oldest.to_string_lossy().contains(".2"));
    }

    #[test]
    fn history_paths_are_chronological_oldest_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal.jsonl");
        std::fs::write(rotated_name(&path, 2), b"old\n").expect("write .2");
        std::fs::write(rotated_name(&path, 1), b"mid\n").expect("write .1");
        std::fs::write(&path, b"new\n").expect("write active");
        let paths = history_paths(&path);
        assert_eq!(
            paths,
            vec![rotated_name(&path, 2), rotated_name(&path, 1), path]
        );
    }

    #[test]
    fn disabled_journal_does_not_create_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal.jsonl");
        let journal = RuntimeJournal::disabled();
        journal.record(&run("run-off"), "run_started", None, json!({}));
        journal.flush();
        assert!(!path.exists());
        assert!(journal.path().is_none());
    }
}

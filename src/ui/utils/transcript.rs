//! TUI 事件转录（`.star/transcript.jsonl`）的写入与容量卫生。
//!
//! 线程模型：前台只把事件投递到 mpsc，由单一线程 `star-transcript-writer`
//! 串行追加；每条事件先序列化成一个完整缓冲再一次 `write_all`，避免分两次
//! 写 JSON 与换行时被其它进程交错。
//!
//! 卫生策略：
//! - 活跃文件超过 [`DEFAULT_TRANSCRIPT_MAX_BYTES`] 时滚动为
//!   `transcript.jsonl.1` … `.N`（保留 [`DEFAULT_TRANSCRIPT_ROTATE_KEEP`] 份）；
//! - 首次打开某路径时清扫 mtime 超过 [`DEFAULT_TRANSCRIPT_RETENTION_DAYS`]
//!   天的旧滚动文件；活跃文件永不按时间删除；
//! - 读取侧（`/doctor`、`/activity` 等）按容错逐行解析，不依赖写入侧补洞。

use crate::types::ApprovalMode;
use crate::ui::state::store::ChatState;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, SystemTime};

pub const TRANSCRIPT_SCHEMA_VERSION: u32 = 2;
pub const DEFAULT_TRANSCRIPT_FILE: &str = "transcript.jsonl";

/// 活跃转录文件的滚动阈值：单文件最多约 8 MiB。
const DEFAULT_TRANSCRIPT_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// 滚动历史保留份数：`.1` … `.3`，最坏约 32 MiB。
const DEFAULT_TRANSCRIPT_ROTATE_KEEP: u32 = 3;
/// 滚动历史的最长保留天数；活跃文件不参与。
const DEFAULT_TRANSCRIPT_RETENTION_DAYS: u64 = 30;

pub fn transcript_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn transcript_enabled_from_env() -> bool {
    static TRANSCRIPT_ENABLED: OnceLock<bool> = OnceLock::new();
    *TRANSCRIPT_ENABLED.get_or_init(|| {
        std::env::var("STAR_TRANSCRIPT")
            .ok()
            .map(|value| {
                let value = value.to_lowercase();
                !(value == "0" || value == "false" || value == "off")
            })
            .unwrap_or(true)
    })
}

pub fn default_transcript_path(project_root: &Path) -> PathBuf {
    crate::core::utils::paths::star_path(
        &crate::core::utils::paths::resolve_project_root(project_root),
        DEFAULT_TRANSCRIPT_FILE,
    )
}

pub fn resolve_transcript_path() -> Option<PathBuf> {
    static TRANSCRIPT_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    TRANSCRIPT_PATH
        .get_or_init(|| {
            if let Ok(path) = std::env::var("STAR_TRANSCRIPT_PATH") {
                let trimmed = path.trim();
                if !trimmed.is_empty() {
                    return Some(PathBuf::from(trimmed));
                }
            }

            std::env::current_dir()
                .ok()
                .map(|cwd| default_transcript_path(&cwd))
        })
        .clone()
}

fn approval_mode_label(mode: &ApprovalMode) -> &'static str {
    mode.as_str()
}

fn current_provider_id(state: &ChatState) -> Option<String> {
    state
        .pending_model_provider
        .clone()
        .or_else(|| state.current_provider_id.clone())
        .or_else(|| state.model_provider_map.get(&state.current_model).cloned())
        .filter(|value| !value.trim().is_empty())
}

fn merge_payload(target: &mut Map<String, Value>, payload: Value) {
    match payload {
        Value::Object(map) => {
            for (key, value) in map {
                target.insert(key, value);
            }
        }
        Value::Null => {}
        other => {
            target.insert("payload".to_string(), other);
        }
    }
}

struct TranscriptWriteRequest {
    path: PathBuf,
    line: Value,
}

fn open_transcript_file(path: &Path) -> Option<File> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    OpenOptions::new().create(true).append(true).open(path).ok()
}

/// 滚动文件命名：`transcript.jsonl` → `transcript.jsonl.1`。
fn rotated_transcript_name(path: &Path, n: u32) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

/// 转录历史文件，按时间从旧到新：`.<keep>` … `.1`、活跃文件。
///
/// 只返回当前存在的普通文件；滚动后读取侧（`/activity`、`/doctor`）用它
/// 串起完整历史，避免旧事件因轮转从统计里消失。
pub fn transcript_history_paths(path: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(DEFAULT_TRANSCRIPT_ROTATE_KEEP as usize + 1);
    for n in (1..=DEFAULT_TRANSCRIPT_ROTATE_KEEP).rev() {
        let candidate = rotated_transcript_name(path, n);
        if candidate.is_file() {
            paths.push(candidate);
        }
    }
    if path.is_file() {
        paths.push(path.to_path_buf());
    }
    paths
}

/// 删除 mtime 超过保留期的旧滚动文件；只认 `<文件名>.<纯数字>`，不碰活跃文件
/// 与用户放在同目录的其它文件。
fn cleanup_expired_transcript_rotations(path: &Path) {
    let (Some(parent), Some(base)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(
        DEFAULT_TRANSCRIPT_RETENTION_DAYS * 86_400,
    )) else {
        return;
    };
    let prefix = format!("{base}.");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        let Some(suffix) = file_name.strip_prefix(&prefix) else {
            continue;
        };
        if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let expired = meta
            .modified()
            .ok()
            .map(|modified| modified < cutoff)
            .unwrap_or(false);
        if expired {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 滚动链：删掉最老一份，`.N-1 → .N`，最后把活跃文件改名为 `.1`。
///
/// 多进程同写一个项目转录时 rename 可能失败（句柄占用/竞争），失败就保留现状，
/// 下一个写入者再尝试 —— 与 `utils::logging::rotate_chain` 同一取舍。
fn rotate_transcript_chain(path: &Path, keep: u32) {
    if keep == 0 {
        return;
    }
    let _ = std::fs::remove_file(rotated_transcript_name(path, keep));
    for i in (1..keep).rev() {
        let from = rotated_transcript_name(path, i);
        let to = rotated_transcript_name(path, i + 1);
        let _ = std::fs::remove_file(&to);
        if std::fs::rename(&from, &to).is_err() {
            // 历史某一份不存在或被占用：跳过，不影响后续滚动。
        }
    }
    let first = rotated_transcript_name(path, 1);
    let _ = std::fs::remove_file(&first);
    let _ = std::fs::rename(path, &first);
}

/// 单个 writer 线程持有的写入缓存：当前文件句柄 + 已做过保留期清扫的路径集合。
#[derive(Default)]
struct TranscriptSink {
    cached: Option<(PathBuf, File)>,
    cleaned: HashSet<PathBuf>,
}

impl TranscriptSink {
    fn reopen(&mut self, path: &Path) {
        self.cached = open_transcript_file(path).map(|file| (path.to_path_buf(), file));
    }

    fn write(&mut self, path: &Path, line: &Value) -> bool {
        self.write_with_limit(path, line, DEFAULT_TRANSCRIPT_MAX_BYTES)
    }

    fn write_with_limit(&mut self, path: &Path, line: &Value, max_bytes: u64) -> bool {
        let Ok(mut buffer) = serde_json::to_vec(line) else {
            return false;
        };
        buffer.push(b'\n');

        let needs_reopen = self
            .cached
            .as_ref()
            .map(|(current_path, _)| current_path != path)
            .unwrap_or(true);
        if needs_reopen {
            self.reopen(path);
        }
        if self.cached.is_none() {
            return false;
        }
        if self.cleaned.insert(path.to_path_buf()) {
            cleanup_expired_transcript_rotations(path);
        }

        // 每次写入前 stat 一次实际大小：其它进程可能已经把这个文件写大，
        // 只按本进程增量估算会在多会话并发时突破上限。
        let current_len = self
            .cached
            .as_ref()
            .and_then(|(_, file)| file.metadata().ok())
            .map(|meta| meta.len())
            .unwrap_or(0);
        let needs_rotate =
            current_len > 0 && current_len.saturating_add(buffer.len() as u64) > max_bytes;
        if needs_rotate {
            // 先关闭自己的句柄，Windows 才能重命名当前活跃文件。
            self.cached = None;
            rotate_transcript_chain(path, DEFAULT_TRANSCRIPT_ROTATE_KEEP);
            self.reopen(path);
            if self.cached.is_none() {
                return false;
            }
        }

        let Some((_, file)) = self.cached.as_mut() else {
            return false;
        };
        if file.write_all(&buffer).is_ok() {
            true
        } else {
            self.cached = None;
            false
        }
    }
}

fn write_transcript_request_sync(path: &Path, line: &Value) {
    let mut sink = TranscriptSink::default();
    let _ = sink.write(path, line);
}

fn transcript_sender() -> &'static mpsc::Sender<TranscriptWriteRequest> {
    static SENDER: OnceLock<mpsc::Sender<TranscriptWriteRequest>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<TranscriptWriteRequest>();
        let _ = std::thread::Builder::new()
            .name("star-transcript-writer".to_string())
            .spawn(move || {
                let mut sink = TranscriptSink::default();
                while let Ok(request) = rx.recv() {
                    if !sink.write(&request.path, &request.line) {
                        write_transcript_request_sync(&request.path, &request.line);
                    }
                }
            });
        tx
    })
}

pub fn build_user_transcript_payload(
    user_content: &str,
    processed_content: &str,
    attached_files: usize,
) -> Value {
    let mut map = Map::new();
    map.insert("content".to_string(), json!(user_content));
    map.insert("attached_files".to_string(), json!(attached_files));

    if processed_content != user_content {
        map.insert("processed_content".to_string(), json!(processed_content));
        map.insert(
            "processed_content_chars".to_string(),
            json!(processed_content.chars().count()),
        );
    }

    Value::Object(map)
}

pub fn build_transcript_event(
    state: &mut ChatState,
    event: &str,
    message_id: Option<u64>,
    payload: Value,
) -> Value {
    state.transcript_seq = state.transcript_seq.saturating_add(1);

    let mut map = Map::new();
    merge_payload(&mut map, payload);

    if let Some(message_id) = message_id {
        map.insert("message_id".to_string(), json!(message_id));
    }

    map.insert(
        "schema_version".to_string(),
        json!(TRANSCRIPT_SCHEMA_VERSION),
    );
    map.insert("run_id".to_string(), json!(state.transcript_run_id.clone()));
    map.insert("seq".to_string(), json!(state.transcript_seq));
    map.insert("ts".to_string(), json!(transcript_now()));
    map.insert("event".to_string(), json!(event));
    map.insert("type".to_string(), json!(event));
    map.insert(
        "approval_mode".to_string(),
        json!(approval_mode_label(&state.approval_mode)),
    );
    map.insert("is_processing".to_string(), json!(state.is_processing));
    map.insert("is_streaming".to_string(), json!(state.is_streaming));
    map.insert("token_count".to_string(), json!(state.token_count));

    if !state.current_model.trim().is_empty() {
        map.insert("model".to_string(), json!(state.current_model.clone()));
    }

    if let Some(provider_id) = current_provider_id(state) {
        map.insert("provider".to_string(), json!(provider_id));
    }

    Value::Object(map)
}

pub fn append_transcript_line(state: &mut ChatState, line: Value) {
    if !state.transcript_enabled {
        return;
    }
    let Some(path) = state.transcript_path.clone() else {
        return;
    };

    let request = TranscriptWriteRequest { path, line };
    if let Err(err) = transcript_sender().send(request) {
        write_transcript_request_sync(&err.0.path, &err.0.line);
    }
}

pub fn append_transcript_event(
    state: &mut ChatState,
    event: &str,
    message_id: Option<u64>,
    payload: Value,
) {
    if !state.transcript_enabled || state.transcript_path.is_none() {
        return;
    }

    let line = build_transcript_event(state, event, message_id, payload);
    append_transcript_line(state, line);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn age_file(path: &Path, days_ago: u64) {
        let file = OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open file for mtime");
        let time = SystemTime::now() - Duration::from_secs(days_ago * 86_400);
        file.set_modified(time).expect("set mtime");
    }

    #[test]
    fn rotates_active_file_when_limit_exceeded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("transcript.jsonl");
        std::fs::write(&path, vec![b'x'; 64]).expect("seed active transcript");

        let mut sink = TranscriptSink::default();
        let line = json!({ "event": "user", "seq": 1 });
        assert!(sink.write_with_limit(&path, &line, 60));

        let active = std::fs::read_to_string(&path).expect("read active");
        assert_eq!(active.lines().count(), 1, "新事件应写入新的活跃文件");
        assert!(
            active.contains("\"event\":\"user\""),
            "活跃文件应包含新事件"
        );
        let rotated = std::fs::read(dir.path().join("transcript.jsonl.1")).expect("read rotated");
        assert_eq!(rotated.len(), 64, "旧内容应整体滚入 .1");
        assert!(rotated.iter().all(|byte| *byte == b'x'));
    }

    #[test]
    fn rotation_chain_keeps_newest_and_drops_oldest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("transcript.jsonl");
        std::fs::write(&path, b"active").expect("seed active");
        for (n, content) in [(1, "one"), (2, "two"), (3, "three")] {
            std::fs::write(rotated_transcript_name(&path, n), content).expect("seed rotation");
        }

        rotate_transcript_chain(&path, 3);

        assert!(!path.exists(), "活跃文件应移出");
        let read = |n: u32| {
            std::fs::read_to_string(rotated_transcript_name(&path, n)).expect("read rotation")
        };
        assert_eq!(read(1), "active");
        assert_eq!(read(2), "one");
        assert_eq!(read(3), "two");
        assert!(!rotated_transcript_name(&path, 4).exists());
    }

    #[test]
    fn append_below_limit_does_not_rotate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("transcript.jsonl");
        let mut sink = TranscriptSink::default();

        assert!(sink.write_with_limit(&path, &json!({ "seq": 1 }), 1024));
        assert!(sink.write_with_limit(&path, &json!({ "seq": 2 }), 1024));

        let active = std::fs::read_to_string(&path).expect("read active");
        assert_eq!(active.lines().count(), 2);
        assert!(!rotated_transcript_name(&path, 1).exists());
    }

    #[test]
    fn cleanup_removes_only_expired_numeric_rotations() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("transcript.jsonl");
        std::fs::write(&path, b"active").expect("seed active");
        let old_rotation = rotated_transcript_name(&path, 1);
        let fresh_rotation = rotated_transcript_name(&path, 2);
        let unrelated = dir.path().join("transcript.jsonl.keep");
        for file in [&old_rotation, &fresh_rotation, &unrelated] {
            std::fs::write(file, b"history").expect("seed rotation");
        }
        age_file(&old_rotation, 40);
        age_file(&path, 40);
        age_file(&unrelated, 40);
        age_file(&fresh_rotation, 1);

        cleanup_expired_transcript_rotations(&path);

        assert!(!old_rotation.exists(), "超过保留期的滚动文件应被清理");
        assert!(fresh_rotation.exists(), "保留期内的滚动文件应保留");
        assert!(path.exists(), "活跃文件不按 mtime 清理");
        assert!(unrelated.exists(), "非纯数字后缀文件不应被误删");
    }

    #[test]
    fn history_paths_list_rotations_oldest_first_then_active() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("transcript.jsonl");
        std::fs::write(&path, b"active").expect("seed active");
        std::fs::write(rotated_transcript_name(&path, 1), b"one").expect("seed .1");
        std::fs::write(rotated_transcript_name(&path, 3), b"three").expect("seed .3");
        // 超过保留份数的编号不属于当前历史，不应被读取。
        std::fs::write(rotated_transcript_name(&path, 9), b"nine").expect("seed .9");

        let history = transcript_history_paths(&path);
        let names: Vec<String> = history
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                "transcript.jsonl.3".to_string(),
                "transcript.jsonl.1".to_string(),
                "transcript.jsonl".to_string(),
            ]
        );

        let missing = dir.path().join("absent.jsonl");
        assert!(transcript_history_paths(&missing).is_empty());
    }
}

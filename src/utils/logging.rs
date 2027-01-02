use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};

use crate::core::utils::paths::current_project_star_dir;

/// 调试日志文件的路径标识（写入方按它选择槽位与轮转上限）。
const DEBUG_CHANNEL: u8 = 0;
/// 代理日志文件的路径标识。
const AGENT_CHANNEL: u8 = 1;
/// 日志队列容量：调用方只做一次非阻塞入队，写盘与轮转都在后台线程完成。
///
/// 稳态下一个 turn 只产生几十行日志，256 足够吸收整轮突发；队列满时宁可丢弃
/// 也不阻塞调用方 —— 日志是诊断信息，不能反过来拖慢 UI / agent 主循环。
const LOG_QUEUE_CAPACITY: usize = 256;
/// 等待队列排空的最长时间；写盘线程卡在慢盘上时不能无限拖住退出流程。
const FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

pub fn is_log_enabled() -> bool {
    static LOG_ENABLED: OnceLock<bool> = OnceLock::new();
    *LOG_ENABLED.get_or_init(|| {
        std::env::var("STAR_LOG_ENABLED")
            .ok()
            .map(|v| {
                let v = v.to_lowercase();
                !(v == "0" || v == "false" || v == "off")
            })
            .unwrap_or(true)
    })
}

fn log_dir() -> PathBuf {
    static LOG_DIR: OnceLock<PathBuf> = OnceLock::new();
    LOG_DIR
        .get_or_init(|| {
            if let Ok(p) = std::env::var("STAR_LOG_DIR") {
                let p = p.trim();
                if !p.is_empty() {
                    return PathBuf::from(p);
                }
            }
            current_project_star_dir().join("logs")
        })
        .clone()
}

pub fn debug_log_path() -> PathBuf {
    static DEBUG_LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
    DEBUG_LOG_PATH
        .get_or_init(|| log_dir().join("starcode_debug.log"))
        .clone()
}

pub fn debug_log_path_display() -> String {
    debug_log_path().to_string_lossy().to_string()
}

pub fn agent_log_path() -> PathBuf {
    static AGENT_LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
    AGENT_LOG_PATH
        .get_or_init(|| log_dir().join("agent.log"))
        .clone()
}

pub fn agent_log_path_display() -> String {
    agent_log_path().to_string_lossy().to_string()
}

pub fn is_log_stderr_enabled() -> bool {
    static LOG_STDERR_ENABLED: OnceLock<bool> = OnceLock::new();
    *LOG_STDERR_ENABLED.get_or_init(|| {
        std::env::var("STAR_LOG_STDERR")
            .ok()
            .map(|v| {
                let v = v.to_lowercase();
                !(v == "0" || v == "false" || v == "off")
            })
            .unwrap_or(false)
    })
}

pub fn is_verbose_debug_logging_enabled() -> bool {
    static VERBOSE_DEBUG_LOGGING_ENABLED: OnceLock<bool> = OnceLock::new();
    *VERBOSE_DEBUG_LOGGING_ENABLED.get_or_init(|| {
        for key in ["STAR_VERBOSE_DEBUG_LOG", "STAR_VERBOSE_LOGGING"] {
            if let Ok(v) = std::env::var(key) {
                let v = v.to_lowercase();
                return !(v == "0" || v == "false" || v == "off");
            }
        }
        false
    })
}

fn idle_worker_log_enabled() -> bool {
    static IDLE_WORKER_LOG_ENABLED: OnceLock<bool> = OnceLock::new();
    *IDLE_WORKER_LOG_ENABLED.get_or_init(|| {
        std::env::var("STAR_LOG_IDLE_WORKER")
            .ok()
            .map(|v| {
                let v = v.to_lowercase();
                !(v == "0" || v == "false" || v == "off")
            })
            .unwrap_or(false)
    })
}

fn should_skip_debug_log_line(line: &str) -> bool {
    if line.starts_with("[DEBUG]") && !is_verbose_debug_logging_enabled() {
        return true;
    }

    if line == "[Worker] Waiting for message on rx..." {
        return !idle_worker_log_enabled();
    }

    false
}

// ============ 容量治理：轮转 + 保留策略 ============
//
// 两次实测教训让这段必须有：
// - watcher 空转 bug 把单文件 `starcode_debug.log` 写到了 2.5 GB
//   （2429 万行），磁盘被一个进程悄悄吃满；
// - 形态是「按会话拆文件 + cleanupPeriodDays 兜底回收」，
//   单文件 -- 对一个常驻 CLI 来说，**必须有硬上限**。
//
// 方案：大小轮转（`log` → `.1` → `.2` → ... → `.N` 链，N 之外丢弃）+
// 启动时按保留天数清理旧文件（`STAR_LOG_RETENTION_DAYS`，默认 30，
// 设 0 关闭清理）。链长 × 单文件上限给出磁盘占用硬顶：debug 日志
// 8 MB × 5 ≈ 40 MB，agent 日志 4 MB × 5 ≈ 20 MB，与当年 2.5 GB 的
// 量级差 60 倍。

/// `starcode_debug.log` 单文件上限。
const DEBUG_LOG_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// `agent.log` 单文件上限（内容更稀疏，给小一点）。
const AGENT_LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// 轮转链长度：保留 `.1` ~ `.N` 共 N 份历史。
const ROTATE_KEEP: u32 = 4;
/// 保留天数默认值（`STAR_LOG_RETENTION_DAYS=0` 关闭清理）。
const DEFAULT_LOG_RETENTION_DAYS: u64 = 30;

/// 每行写出的路径长度。`[2026-10-29 16:22:01.791] ` + 换行，取个整。
const LINE_OVERHEAD_BYTES: u64 = 32;

/// 轮转链的成员名：`starcode_debug.log` → `starcode_debug.log.1`。
fn rotated_name(path: &std::path::Path, n: u32) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{}", n));
    PathBuf::from(name)
}

/// 链式改名：删掉最老的 `.N`，其余依次后移，最后当前文件接上 `.1`。
///
/// 多进程同时rotate 是允许的竞争（两个进程都在写同一项目日志时）：
/// Windows 上持由句柄重命名可能失败 —— 失败就什么都不动，主文件继续
/// 下一次写入时按「继承的大小再超一次阈值」重试。宁可迟到，不丢数据。
fn rotate_chain(path: &std::path::Path, keep: u32) {
    let _ = std::fs::remove_file(rotated_name(path, keep));
    for i in (1..keep).rev() {
        let from = rotated_name(path, i);
        let to = rotated_name(path, i + 1);
        let _ = std::fs::remove_file(&to);
        if std::fs::rename(&from, &to).is_err() {
            // 历史少一份不致命
        }
    }
    let first = rotated_name(path, 1);
    let _ = std::fs::remove_file(&first);
    let _ = std::fs::rename(path, &first);
}

/// 启动时一次性清理过期日志（`cleanupPeriodDays`）。
///
/// 只按**文件名前缀 + mtime**收走写出过的东西：`starcode_debug.log*`、
/// `agent.log*`。死项目目录里 30 天前最后的日志也一起收走 —— 主文件
/// 同样算：正在跑的进程绝不可能让主文件 30 天不写入，不会误伤活会话。
fn cleanup_expired_logs_once() {
    static DONE: OnceLock<()> = OnceLock::new();
    if DONE.set(()).is_err() {
        return;
    }
    let days: u64 = std::env::var("STAR_LOG_RETENTION_DAYS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_LOG_RETENTION_DAYS);
    if days == 0 {
        return;
    }
    let Some(cutoff) =
        std::time::SystemTime::now().checked_sub(std::time::Duration::from_secs(days * 24 * 3600))
    else {
        return;
    };
    let dir = log_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_log_chain = name.starts_with("starcode_debug.log") || name.starts_with("agent.log");
        if !is_log_chain {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if let Ok(modified) = meta.modified() {
            if modified < cutoff {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// 一个日志槽位：懒打开的文件句柄 + 自打开以来的写入量。
struct LogSlot {
    file: Option<File>,
    /// 到阈值触发轮转。**新会话打开文件时继承磁盘上现有大小** ——
    /// 上一次会话留下的巨型文件,哪怕一字节没写也过阈值,绝不让
    /// "旧账清不清得掉"取决于进程活得久不久。
    bytes_written: u64,
}

impl LogSlot {
    fn fresh() -> Self {
        Self {
            file: None,
            bytes_written: 0,
        }
    }
}

/// 单个日志文件的落盘规格。
#[derive(Clone)]
pub(crate) struct LogFileSpec {
    path: PathBuf,
    max_bytes: u64,
}

/// 后台写线程需要的两个日志文件规格。
#[derive(Clone)]
pub(crate) struct LogTargets {
    debug: LogFileSpec,
    agent: LogFileSpec,
}

impl LogTargets {
    fn spec(&self, channel: u8) -> &LogFileSpec {
        if channel == DEBUG_CHANNEL {
            &self.debug
        } else {
            &self.agent
        }
    }
}

/// 两个日志槽位由同一把锁保护，轮转/清理/写入都在锁内按顺序完成。
struct LogWriters {
    debug: LogSlot,
    agent: LogSlot,
}

impl LogWriters {
    fn fresh() -> Self {
        Self {
            debug: LogSlot::fresh(),
            agent: LogSlot::fresh(),
        }
    }

    fn slot(&mut self, channel: u8) -> &mut LogSlot {
        if channel == DEBUG_CHANNEL {
            &mut self.debug
        } else {
            &mut self.agent
        }
    }
}

/// 真正落盘：懒打开文件 + 追加一行 + 到阈值轮转。
///
/// 以前它直接在调用方的全局 `Mutex` 里执行，日志目录在慢盘/网络盘时一次
/// `writeln!` 就能把 UI 或 agent 主循环卡上几十到几百毫秒；现在只由后台写线程
/// 或同步兜底路径调用。
fn append_log_line(path: &Path, slot: &mut LogSlot, line: &str, max_bytes: u64) {
    if slot.file.is_none() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let disk_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let opened = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path);
        let Ok(file) = opened else {
            return;
        };
        slot.file = Some(file);
        slot.bytes_written = disk_size;
    }

    if let Some(file) = slot.file.as_mut() {
        let ts = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let _ = writeln!(file, "[{}] {}", ts, line);
    }
    slot.bytes_written += line.len() as u64 + LINE_OVERHEAD_BYTES;

    if slot.bytes_written >= max_bytes {
        // 到点轮转。先放手再改名:Windows/FAT/网络盘上,持句柄重命名
        // 并不总被允许。轮转失败时旧文件原位不动,下一次写入的
        // 「继承磁盘大小」逻辑会再在阈值上踩一脚,自动重试。
        slot.file = None;
        rotate_chain(path, ROTATE_KEEP);
        // 不在这里重开:懒打开的下一次调用自然接管。成功轮转后
        // 新文件为空,继承到 size 0。
    }
}

/// 队列里的一条消息：日志行或 flush 屏障。
enum LogMessage {
    Line {
        channel: u8,
        line: String,
    },
    /// 写线程按顺序处理到这里时，之前入队的行都已落盘；回一个确认。
    Flush(mpsc::SyncSender<()>),
}

/// 有界队列 + 后台写线程。
///
/// 调用方只做一次非阻塞 `try_send`；队列满或写线程已退出时丢弃并计数，
/// 绝不阻塞调用方。进程退出前用 [`flush`] 把已入队的行落盘。
pub(crate) struct AsyncLogWriter {
    /// 为 `None` 表示已经 `shutdown`，后续入队全部计入丢弃。
    sender: Option<SyncSender<LogMessage>>,
    dropped: Arc<AtomicU64>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl AsyncLogWriter {
    /// 启动后台写线程。`capacity` 是队列长度；`targets` 决定落盘文件与轮转阈值。
    pub(crate) fn spawn(targets: LogTargets, capacity: usize) -> std::io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<LogMessage>(capacity.max(1));
        let dropped = Arc::new(AtomicU64::new(0));
        let worker = std::thread::Builder::new()
            .name("starcode-log-writer".to_string())
            .spawn(move || log_writer_worker(receiver, targets))?;
        Ok(Self {
            sender: Some(sender),
            dropped,
            worker: Some(worker),
        })
    }

    fn enqueue(&self, channel: u8, line: &str) {
        let Some(sender) = &self.sender else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let message = LogMessage::Line {
            channel,
            line: line.to_string(),
        };
        match sender.try_send(message) {
            Ok(()) => {}
            // 队列满：宁可丢日志也不拖慢调用方。
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// 已丢弃的日志行数（队列满或写线程已退出）。
    pub(crate) fn dropped_lines(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// 等待此前入队的行全部落盘。写线程卡在慢盘上时最多等 `FLUSH_TIMEOUT`，
    /// 超时返回 `false`，不会无限阻塞退出流程。
    pub(crate) fn flush(&self) -> bool {
        let Some(sender) = &self.sender else {
            return false;
        };
        // 没有写线程的实例（测试里手工构造）没有可等待的落盘目标。
        if self.worker.is_none() {
            return false;
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel::<()>(1);
        let mut message = LogMessage::Flush(ack_tx);
        let deadline = std::time::Instant::now() + FLUSH_TIMEOUT;
        loop {
            match sender.try_send(message) {
                Ok(()) => break,
                Err(TrySendError::Full(returned)) => {
                    if std::time::Instant::now() >= deadline {
                        return false;
                    }
                    message = returned;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        ack_rx.recv_timeout(remaining).is_ok()
    }
}

impl Drop for AsyncLogWriter {
    /// 断开队列并等待写线程收尾（先尽量 flush）。全局 static 永不 drop，
    /// 这里主要保证测试里的局部实例不会留下悬挂线程。
    fn drop(&mut self) {
        let _ = self.flush();
        self.sender = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn log_writer_worker(receiver: Receiver<LogMessage>, targets: LogTargets) {
    let mut writers = LogWriters::fresh();
    while let Ok(message) = receiver.recv() {
        match message {
            LogMessage::Line { channel, line } => {
                let spec = targets.spec(channel);
                append_log_line(&spec.path, writers.slot(channel), &line, spec.max_bytes);
            }
            LogMessage::Flush(ack) => {
                for slot in [&mut writers.debug, &mut writers.agent] {
                    if let Some(file) = slot.file.as_mut() {
                        let _ = file.flush();
                    }
                }
                let _ = ack.send(());
            }
        }
    }
}

/// 全局写入后端：正常是异步队列；极端情况下（线程创建失败）退回同步写。
enum LogBackend {
    Async(AsyncLogWriter),
    Sync(Mutex<LogWriters>),
}

impl LogBackend {
    fn enqueue(&self, channel: u8, line: &str) {
        match self {
            LogBackend::Async(writer) => writer.enqueue(channel, line),
            LogBackend::Sync(writers) => {
                if let Ok(mut guard) = writers.lock() {
                    let (path, max_bytes) = if channel == DEBUG_CHANNEL {
                        (debug_log_path(), DEBUG_LOG_MAX_BYTES)
                    } else {
                        (agent_log_path(), AGENT_LOG_MAX_BYTES)
                    };
                    append_log_line(&path, guard.slot(channel), line, max_bytes);
                }
            }
        }
    }

    fn flush(&self) -> bool {
        match self {
            LogBackend::Async(writer) => writer.flush(),
            LogBackend::Sync(_) => true,
        }
    }
}

static LOG_BACKEND: OnceLock<LogBackend> = OnceLock::new();

fn log_backend() -> &'static LogBackend {
    LOG_BACKEND.get_or_init(|| {
        // 在任何文件被本进程打开之前做保留清理:既不和自己持有的句柄
        // 打架,也把「清理时刚好有个活进程在写」的窗口压到零。
        cleanup_expired_logs_once();
        let targets = LogTargets {
            debug: LogFileSpec {
                path: debug_log_path(),
                max_bytes: DEBUG_LOG_MAX_BYTES,
            },
            agent: LogFileSpec {
                path: agent_log_path(),
                max_bytes: AGENT_LOG_MAX_BYTES,
            },
        };
        match AsyncLogWriter::spawn(targets, LOG_QUEUE_CAPACITY) {
            Ok(writer) => LogBackend::Async(writer),
            Err(_) => LogBackend::Sync(Mutex::new(LogWriters::fresh())),
        }
    })
}

/// 入队入口：`enabled=false` 等价于 `STAR_LOG_ENABLED=0`，直接丢弃。
///
/// 拆成显式参数是为了让测试能用可控开关验证「关掉时一行都不写」，
/// 而不必去改进程环境变量。
fn submit_line(backend: &LogBackend, enabled: bool, channel: u8, line: &str) {
    if enabled {
        backend.enqueue(channel, line);
    }
}

pub fn append_debug_log_line(line: &str) {
    if !is_log_enabled() || should_skip_debug_log_line(line) {
        return;
    }
    submit_line(log_backend(), true, DEBUG_CHANNEL, line);
}

pub fn append_agent_log_line(line: &str) {
    if !is_log_enabled() {
        return;
    }
    submit_line(log_backend(), true, AGENT_CHANNEL, line);
}

/// 把已经入队的日志行落盘。进程退出（含 `process::exit` 路径）前调用；
/// 从未启用过日志时是 no-op，不会顺手初始化写线程。
pub fn flush() {
    if let Some(backend) = LOG_BACKEND.get() {
        let _ = backend.flush();
    }
}

/// 先落盘异步日志队列，再以 `code` 退出进程。
///
/// `process::exit` 不走栈上析构，`AsyncLogWriter` 的 `Drop` 不会执行；
/// 所有「命令内部直接退出」的路径都必须走这里，否则队列里最后一批
/// agent/调试日志会丢。日志从未初始化时等价于一次纯 `exit`。
pub fn flush_and_exit(code: i32) -> ! {
    flush();
    std::process::exit(code);
}

/// 因队列满或写线程已退出而丢弃的日志行数；日志从未启用时为 0。
pub fn dropped_log_lines() -> u64 {
    match LOG_BACKEND.get() {
        Some(LogBackend::Async(writer)) => writer.dropped_lines(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotated_name_appends_suffix() {
        let p = std::path::Path::new("logs/starcode_debug.log");
        assert_eq!(
            rotated_name(p, 2),
            std::path::PathBuf::from("logs/starcode_debug.log.2")
        );
    }

    #[test]
    fn rotate_chain_shifts_history_and_drops_oldest() {
        let temp = tempfile::tempdir().expect("tempdir");
        let main = temp.path().join("t.log");
        std::fs::write(&main, "current").unwrap();
        std::fs::write(temp.path().join("t.log.1"), "old-1").unwrap();
        std::fs::write(temp.path().join("t.log.2"), "old-2").unwrap();
        std::fs::write(temp.path().join("t.log.3"), "oldest").unwrap();

        rotate_chain(&main, 3);

        assert!(!main.exists(), "current 应改名为 .1");
        assert_eq!(
            std::fs::read_to_string(temp.path().join("t.log.1")).unwrap(),
            "current"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("t.log.2")).unwrap(),
            "old-1"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("t.log.3")).unwrap(),
            "old-2"
        );
        assert!(
            !temp.path().join("t.log.4").exists(),
            "keep=3 时 .4 不该出现,最老的一份直接丢弃"
        );
    }

    #[test]
    fn rotate_chain_tolerates_missing_chain_members() {
        let temp = tempfile::tempdir().expect("tempdir");
        let main = temp.path().join("t.log");
        std::fs::write(&main, "only").unwrap();
        rotate_chain(&main, 4);
        assert!(!main.exists());
        assert_eq!(
            std::fs::read_to_string(temp.path().join("t.log.1")).unwrap(),
            "only"
        );
    }

    fn test_targets(dir: &Path, max_bytes: u64) -> LogTargets {
        LogTargets {
            debug: LogFileSpec {
                path: dir.join("starcode_debug.log"),
                max_bytes,
            },
            agent: LogFileSpec {
                path: dir.join("agent.log"),
                max_bytes,
            },
        }
    }

    #[test]
    fn async_writer_flushes_queued_lines_with_legacy_format() {
        let temp = tempfile::tempdir().expect("tempdir");
        let writer =
            AsyncLogWriter::spawn(test_targets(temp.path(), 1024 * 1024), 64).expect("spawn");
        for idx in 0..10 {
            writer.enqueue(DEBUG_CHANNEL, &format!("debug line {idx}"));
        }
        writer.enqueue(AGENT_CHANNEL, "agent line 0");
        assert!(writer.flush(), "flush 应在队列排空后返回 true");

        let debug = std::fs::read_to_string(temp.path().join("starcode_debug.log")).unwrap();
        let debug_lines: Vec<&str> = debug.lines().collect();
        assert_eq!(debug_lines.len(), 10);
        for (idx, line) in debug_lines.iter().enumerate() {
            // 行格式 `[YYYY-MM-DD HH:MM:SS.mmm] line` 保持不变。
            assert!(
                line.starts_with('[') && line.contains("] debug line "),
                "{line}"
            );
            assert!(line.ends_with(&format!("debug line {idx}")), "{line}");
        }
        let agent = std::fs::read_to_string(temp.path().join("agent.log")).unwrap();
        assert!(agent.contains("] agent line 0"), "{agent}");
    }

    #[test]
    fn async_writer_drops_when_queue_is_full_without_blocking_callers() {
        // 用一个永远不消费的 receiver 模拟写线程卡在慢盘上：
        // 调用方只做一次非阻塞 try_send，队列满后直接计数丢弃。
        let (tx, _rx) = mpsc::sync_channel::<LogMessage>(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let writer = AsyncLogWriter {
            sender: Some(tx),
            dropped: dropped.clone(),
            worker: None,
        };
        let start = std::time::Instant::now();
        for _ in 0..5 {
            writer.enqueue(DEBUG_CHANNEL, "x");
        }
        assert!(
            start.elapsed() < std::time::Duration::from_millis(500),
            "队列满时入队必须是非阻塞的"
        );
        assert_eq!(writer.dropped_lines(), 4);
        assert_eq!(dropped.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn disabled_switch_skips_enqueue_without_touching_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let writer =
            AsyncLogWriter::spawn(test_targets(temp.path(), 1024 * 1024), 8).expect("spawn");
        let backend = LogBackend::Async(writer);
        // enabled=false 等价于 STAR_LOG_ENABLED=0：调用方一行都不应入队。
        submit_line(&backend, false, DEBUG_CHANNEL, "must not be written");
        assert!(backend.flush());
        assert!(!temp.path().join("starcode_debug.log").exists());
        assert!(!temp.path().join("agent.log").exists());
    }

    #[test]
    fn rotation_still_applies_inside_writer_thread() {
        let temp = tempfile::tempdir().expect("tempdir");
        // 阈值设得很小，让第 2 行写完后触发轮转。
        let writer = AsyncLogWriter::spawn(test_targets(temp.path(), 40), 16).expect("spawn");
        for idx in 0..6 {
            writer.enqueue(DEBUG_CHANNEL, &format!("rotation line {idx}"));
        }
        assert!(writer.flush());
        assert!(
            temp.path().join("starcode_debug.log.1").exists(),
            "超过阈值后应由写线程完成轮转"
        );
    }

    /// `flush()` 在日志后端从未初始化时必须是 no-op：既不能 panic，也不能
    /// 顺手启动写线程（`LOG_BACKEND` 由 `OnceLock` 持有，未初始化时保持 None）。
    /// `flush_and_exit` 依赖这一点，退出路径才敢无条件调用。
    #[test]
    fn flush_is_a_noop_before_logging_initializes() {
        let initialized_before = LOG_BACKEND.get().is_some();
        flush();
        assert_eq!(
            LOG_BACKEND.get().is_some(),
            initialized_before,
            "flush 不得初始化写线程"
        );
        if !initialized_before {
            assert_eq!(dropped_log_lines(), 0);
        }
    }

    #[test]
    fn sync_backend_still_writes_when_thread_spawn_falls_back() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut writers = LogWriters::fresh();
        append_log_line(
            &temp.path().join("starcode_debug.log"),
            &mut writers.debug,
            "sync fallback",
            DEBUG_LOG_MAX_BYTES,
        );
        let content = std::fs::read_to_string(temp.path().join("starcode_debug.log")).unwrap();
        assert!(content.contains("] sync fallback"), "{content}");
    }
}

// ============ 增强的日志功能 - 任务追踪和调试 ============

/// 生成任务 ID
pub fn generate_task_id() -> String {
    format!("task_{}", chrono::Local::now().format("%Y%m%d_%H%M%S_%3f"))
}

/// 记录任务启动
pub fn log_task_start(task_id: &str, description: &str) {
    let msg = format!("TASK START [{}]: {}", task_id, description);
    append_debug_log_line(&msg);
}

/// 记录任务完成
pub fn log_task_end(task_id: &str, success: bool) {
    let status = if success { "SUCCESS" } else { "FAILED" };
    let msg = format!("TASK END [{}]: {}", task_id, status);
    append_debug_log_line(&msg);
}

/// 记录 LLM 请求
pub fn log_llm_request(model: &str, msg_count: usize, tool_count: usize) {
    let msg = format!(
        "LLM REQUEST: {} ({} messages, {} tools)",
        model, msg_count, tool_count
    );
    append_debug_log_line(&msg);
}

/// 记录 LLM 响应
pub fn log_llm_response(finish_reason: &str, tokens: usize) {
    let msg = format!(
        "LLM RESPONSE: finish_reason={}, {} tokens",
        finish_reason, tokens
    );
    append_debug_log_line(&msg);
}

/// 记录工具调用
pub fn log_tool_call(tool_name: &str, args: &str) {
    // 按字符截断：参数里带中文（搜索词、写入内容）时字节切片会 panic —— 而这行日志
    // 每次工具调用都会走。
    let preview = crate::utils::string_utils::truncate_with_ellipsis(args, 100);
    let msg = format!("TOOL CALL: {} | {}", tool_name, preview);
    append_debug_log_line(&msg);
}

/// 记录循环检测
pub fn log_loop_detection(loop_type: &str, iteration: u32) {
    let msg = format!("LOOP DETECTION: {} (iter {})", loop_type, iteration);
    append_debug_log_line(&msg);
}

/// 记录阶段进展
pub fn log_phase(phase: &str, status: &str) {
    let msg = format!("[{}] {}", phase, status);
    append_debug_log_line(&msg);
}

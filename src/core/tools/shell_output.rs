//! Bash 文件型输出：stdout/stderr 共用追加文件，内核决定实际 write 的合并顺序。
//!
//! 一个 tokio task 按偏移读取磁盘，经过有界 UTF-8 解码后发往容量 100 的 SharedRx。
//! 不依赖管道 EOF：child 退出后由执行循环或后台 watcher 调用 reader.finish()，继续
//! 消费 rx 至 None，再调用 reader.wait()。转后台只移交 session，不调用 finish。
//! 磁盘保存完整原始字节；reader 错误通过持久终态报告，超限时调用者负责杀进程树。

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::core::tools::bash_tasks::SharedRx;

pub(crate) const SHELL_OUTPUT_LIMIT: u64 = 64 * 1024 * 1024;
const READ_CHUNK: usize = 8 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const CHANNEL_CAPACITY: usize = 100;

type ReaderResult = Result<ReaderReport, Arc<ShellOutputError>>;

#[derive(Debug, Error)]
pub(crate) enum ShellOutputError {
    #[error("Failed to {operation} Bash output at {path}: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("Bash output exceeded the {limit}-byte limit (observed {observed} bytes)")]
    LimitExceeded { limit: u64, observed: u64 },
    #[error("Bash output file shrank from offset {offset} to {size} bytes")]
    FileShrank { offset: u64, size: u64 },
    #[error("Bash output receiver closed before the reader finished")]
    ReceiverClosed,
    #[error("Bash output reader task failed: {0}")]
    ReaderTask(String),
}

fn io_error(operation: &'static str, path: &Path, source: io::Error) -> ShellOutputError {
    ShellOutputError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

/// 私有任务目录由 TempDir 持有，但关闭自动清理，以便 Read 在本进程结束后仍能读取。
/// constructor 使用同步文件操作，应由调用者在 spawn_blocking 中构造。
pub(crate) struct ShellOutputFile {
    _directory: tempfile::TempDir,
    file: File,
    output_path: PathBuf,
    limit: u64,
}

impl ShellOutputFile {
    /// parent 必须是 Storage 解析并创建的绝对项目输出目录，不在模块内猜测 .star 路径。
    pub(crate) fn create(parent: &Path) -> Result<Self, ShellOutputError> {
        Self::create_with_limit(parent, SHELL_OUTPUT_LIMIT)
    }

    fn create_with_limit(parent: &Path, limit: u64) -> Result<Self, ShellOutputError> {
        if !parent.is_absolute() {
            return Err(io_error(
                "create directory for",
                parent,
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "output parent must be absolute",
                ),
            ));
        }
        let prefix = format!("bash-{}-", uuid::Uuid::new_v4().simple());
        let mut directory = tempfile::Builder::new()
            .prefix(&prefix)
            .tempdir_in(parent)
            .map_err(|e| io_error("create directory for", parent, e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .map_err(|e| io_error("protect directory for", directory.path(), e))?;
        }
        let output_path = directory.path().join("merged.txt");
        let mut options = OpenOptions::new();
        options.create_new(true).write(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&output_path)
            .map_err(|e| io_error("create", &output_path, e))?;
        // 仅在构造成功后保留目录；失败时 TempDir 仍负责回收未完成的目录。
        directory.disable_cleanup(true);
        Ok(Self {
            _directory: directory,
            file,
            output_path,
            limit,
        })
    }

    /// 两个句柄来自同一文件，不分别 reopen；先 clone 成功再修改 command。
    pub(crate) fn configure(
        &self,
        command: &mut tokio::process::Command,
    ) -> Result<(), ShellOutputError> {
        let stdout = self
            .file
            .try_clone()
            .map_err(|e| io_error("clone stdout handle for", &self.output_path, e))?;
        let stderr = self
            .file
            .try_clone()
            .map_err(|e| io_error("clone stderr handle for", &self.output_path, e))?;
        command
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        Ok(())
    }

    pub(crate) fn output_path(&self) -> &Path {
        &self.output_path
    }

    /// 只启动一个 reader；调用者须将返回值整体移交给后台 watcher，不要重新从零读取。
    pub(crate) async fn start_reader(&self) -> Result<ShellOutputSession, ShellOutputError> {
        // 与写句柄独立的 open file description，读取 seek 不改变 child 的写偏移。
        let file = tokio::fs::File::open(&self.output_path)
            .await
            .map_err(|e| io_error("open reader for", &self.output_path, e))?;
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let bytes = Arc::new(AtomicU64::new(0));
        let finish = CancellationToken::new();
        let (status_tx, status_rx) = watch::channel(ReaderStatus::Running);
        let task_status = status_tx.clone();
        let mut tail = TailReader {
            file,
            path: self.output_path.clone(),
            tx,
            bytes: bytes.clone(),
            finish: finish.clone(),
            limit: self.limit,
            offset: 0,
            decoder: Utf8Decoder::default(),
        };
        let task = tokio::spawn(async move {
            let result = tail.run().await.map_err(Arc::new);
            // 先释放唯一 sender，使消费者能收至 None，再发布 reader 终态。
            drop(tail);
            task_status.send_replace(match &result {
                Ok(report) => ReaderStatus::Finished(*report),
                Err(error) => ReaderStatus::Failed(error.clone()),
            });
            result
        });
        Ok(ShellOutputSession {
            rx: Arc::new(Mutex::new(rx)),
            bytes,
            reader: ShellOutputReader {
                finish,
                status_tx,
                status_rx,
                task: Some(task),
            },
        })
    }
}

pub(crate) struct ShellOutputSession {
    pub(crate) rx: SharedRx,
    /// 已观察到的磁盘字节数，包括超限字节；不受消费者背压影响。
    pub(crate) bytes: Arc<AtomicU64>,
    pub(crate) reader: ShellOutputReader,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReaderReport {
    pub(crate) bytes: u64,
    /// 非法 UTF-8 片段在文本频道中显式以替代字符表示，磁盘原始字节不变。
    pub(crate) utf8_replacements: u64,
}

#[derive(Clone, Debug)]
pub(crate) enum ReaderStatus {
    Running,
    Finished(ReaderReport),
    Failed(Arc<ShellOutputError>),
}

/// finish 仅发信号，wait 才等待收尾，避免满频道时先等待、后消费造成死锁。
/// Drop 不自动取消；交接前台所有权不会影响 reader。rx 若被全部丢弃则报告 ReceiverClosed。
pub(crate) struct ShellOutputReader {
    finish: CancellationToken,
    status_tx: watch::Sender<ReaderStatus>,
    status_rx: watch::Receiver<ReaderStatus>,
    task: Option<JoinHandle<ReaderResult>>,
}

impl ShellOutputReader {
    /// 放弃前台执行时仅回收本 reader，不影响已落盘的原始输出。
    pub(crate) fn abort(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    /// 必须在 child 退出（取消时先杀进程树并 wait）后调用；后台运行时不调用。
    pub(crate) fn finish(&self) {
        self.finish.cancel();
    }

    /// 非消费式读取终态；错误不会因先前查询而消失，执行者应在 Failed 时杀进程树。
    pub(crate) fn status(&self) -> ReaderStatus {
        self.status_rx.borrow().clone()
    }

    pub(crate) fn limit_exceeded(&self) -> bool {
        matches!(self.status(), ReaderStatus::Failed(error) if matches!(&*error, ShellOutputError::LimitExceeded { .. }))
    }

    /// 调用前先 finish 并消费 rx 至 None，或在另一任务中持续消费 rx。
    /// wait 本身不发送 finish，且 future 被取消时仍保留 JoinHandle 供后续等待。
    pub(crate) async fn wait(&mut self) -> ReaderResult {
        if let Some(task) = self.task.as_mut() {
            let result = task.await;
            self.task = None;
            if let Err(error) = result {
                let error = Arc::new(ShellOutputError::ReaderTask(error.to_string()));
                self.status_tx
                    .send_replace(ReaderStatus::Failed(error.clone()));
                return Err(error);
            }
        }
        match self.status() {
            ReaderStatus::Finished(report) => Ok(report),
            ReaderStatus::Failed(error) => Err(error),
            ReaderStatus::Running => Err(Arc::new(ShellOutputError::ReaderTask(
                "reader stopped without a terminal status".to_string(),
            ))),
        }
    }
}

impl Drop for ShellOutputReader {
    fn drop(&mut self) {
        // 正常转后台是移动所有权而非丢弃；future 被取消时则及时收掉 reader。
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

struct TailReader {
    file: tokio::fs::File,
    path: PathBuf,
    tx: mpsc::Sender<(bool, String)>,
    bytes: Arc<AtomicU64>,
    finish: CancellationToken,
    limit: u64,
    offset: u64,
    decoder: Utf8Decoder,
}

impl TailReader {
    async fn run(&mut self) -> Result<ReaderReport, ShellOutputError> {
        let mut buffer = [0_u8; READ_CHUNK];
        let mut final_size = None;
        loop {
            // 即使频道已满也持续检查文件大小，避免背压掩盖超限并拖延杀进程。
            let size = self
                .file
                .metadata()
                .await
                .map_err(|e| io_error("stat", &self.path, e))?
                .len();
            self.bytes.store(size, Ordering::Relaxed);
            if size > self.limit {
                return Err(ShellOutputError::LimitExceeded {
                    limit: self.limit,
                    observed: size,
                });
            }
            if size < self.offset {
                return Err(ShellOutputError::FileShrank {
                    offset: self.offset,
                    size,
                });
            }
            if final_size.is_none() && self.finish.is_cancelled() {
                // finish 之后只排空这一时刻的文件，不等待继承 fd 的存活孙进程无限追加。
                final_size = Some(size);
            }
            let target = final_size.unwrap_or(size);
            let flush_tail = final_size.is_some() && self.offset == target;
            if flush_tail && self.decoder.pending.is_empty() {
                return Ok(ReaderReport {
                    bytes: self.offset,
                    utf8_replacements: self.decoder.replacements,
                });
            }
            if self.offset == target && !flush_tail {
                tokio::select! {
                    _ = self.finish.cancelled() => {},
                    _ = self.tx.closed() => return Err(ShellOutputError::ReceiverClosed),
                    _ = tokio::time::sleep(POLL_INTERVAL) => {},
                }
                continue;
            }
            // 先预留一个频道槽，再读/解码/推进偏移。取消时不会丢失未发送的 chunk。
            let permit = tokio::select! {
                result = self.tx.reserve() => result.map_err(|_| ShellOutputError::ReceiverClosed)?,
                _ = self.finish.cancelled(), if final_size.is_none() => continue,
                _ = tokio::time::sleep(POLL_INTERVAL) => continue,
            };
            let text = if flush_tail {
                self.decoder.finish()
            } else {
                self.file
                    .seek(io::SeekFrom::Start(self.offset))
                    .await
                    .map_err(|e| io_error("seek", &self.path, e))?;
                let count = (target - self.offset).min(READ_CHUNK as u64) as usize;
                let read = self
                    .file
                    .read(&mut buffer[..count])
                    .await
                    .map_err(|e| io_error("read", &self.path, e))?;
                if read == 0 {
                    return Err(io_error(
                        "read",
                        &self.path,
                        io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "file ended before its observed size",
                        ),
                    ));
                }
                self.offset += read as u64;
                self.decoder.push(&buffer[..read])
            };
            if !text.is_empty() {
                // 所有 chunk 都来自合并文件；不能再假装它们具有独立的 stderr 归属。
                permit.send((true, text));
            }
        }
    }
}

/// 每次输入不超过 READ_CHUNK，跨调用仅保留至多三个 UTF-8 前缀字节。
#[derive(Default)]
struct Utf8Decoder {
    pending: Vec<u8>,
    replacements: u64,
}

impl Utf8Decoder {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut text = String::with_capacity(self.pending.len());
        let mut offset = 0;
        while offset < self.pending.len() {
            match std::str::from_utf8(&self.pending[offset..]) {
                Ok(valid) => {
                    text.push_str(valid);
                    offset = self.pending.len();
                }
                Err(error) => {
                    let valid_end = offset + error.valid_up_to();
                    // valid_up_to 是已验证的边界；lossy 不会替换这一合法前缀。
                    text.push_str(&String::from_utf8_lossy(&self.pending[offset..valid_end]));
                    offset = valid_end;
                    match error.error_len() {
                        Some(invalid_len) => {
                            text.push('\u{fffd}');
                            self.replacements += 1;
                            offset += invalid_len;
                        }
                        None => break,
                    }
                }
            }
        }
        self.pending.drain(..offset);
        text
    }

    fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        // 唯一残余是未完成的字符，显式计数并发送一个替代字符，原始字节仍在磁盘。
        self.pending.clear();
        self.replacements += 1;
        "\u{fffd}".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    async fn drain_and_wait(session: &mut ShellOutputSession) -> (String, ReaderResult) {
        let mut output = String::new();
        while let Some((is_stdout, text)) = session.rx.lock().await.recv().await {
            assert!(is_stdout, "merged output must always use the stdout lane");
            output.push_str(&text);
        }
        (output, session.reader.wait().await)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn same_file_descriptors_keep_interleaved_write_order() {
        let parent = tempfile::tempdir().unwrap();
        let output = ShellOutputFile::create(parent.path()).unwrap();
        let mut command = tokio::process::Command::new("sh");
        output.configure(&mut command).unwrap();
        command
            .arg("-c")
            .arg("printf 'out1'; printf 'err1' >&2; printf 'out2'");
        let mut session = output.start_reader().await.unwrap();
        assert!(command.status().await.unwrap().success());
        session.reader.finish();
        let (text, result) = drain_and_wait(&mut session).await;
        assert_eq!(text, "out1err1out2");
        assert_eq!(result.unwrap().bytes, 12);
        assert_eq!(
            tokio::fs::read(output.output_path()).await.unwrap(),
            text.as_bytes()
        );
    }

    #[test]
    fn utf8_split_across_chunks_preserves_characters_and_bounds_carry() {
        let mut decoder = Utf8Decoder::default();
        let bytes = "a中🦀éz".as_bytes();
        let mut text = String::new();
        for byte in bytes {
            text.push_str(&decoder.push(&[*byte]));
            assert!(
                decoder.pending.len() <= 3,
                "UTF-8 carry must remain bounded"
            );
        }
        text.push_str(&decoder.finish());
        assert_eq!(text, "a中🦀éz");
        assert_eq!(decoder.replacements, 0);
    }

    #[tokio::test]
    async fn final_drain_reads_all_bytes_even_when_more_than_one_channel_fits() {
        let parent = tempfile::tempdir().unwrap();
        let output = ShellOutputFile::create(parent.path()).unwrap();
        let mut session = output.start_reader().await.unwrap();
        let original = "x".repeat(READ_CHUNK * (CHANNEL_CAPACITY + 2));
        tokio::fs::write(output.output_path(), &original)
            .await
            .unwrap();
        session.reader.finish();
        let (text, result) =
            tokio::time::timeout(Duration::from_secs(5), drain_and_wait(&mut session))
                .await
                .expect("finish must drain a full channel without deadlock");
        assert_eq!(text, original);
        assert_eq!(result.unwrap().bytes, original.len() as u64);
        assert!(matches!(session.reader.status(), ReaderStatus::Finished(_)));
    }

    #[tokio::test]
    async fn output_survives_owner_drop_and_reader_continues_until_finish() {
        let parent = tempfile::tempdir().unwrap();
        let output = ShellOutputFile::create(parent.path()).unwrap();
        let path = output.output_path().to_path_buf();
        let mut writer = output.file.try_clone().unwrap();
        let mut session = output.start_reader().await.unwrap();
        drop(output);
        writer.write_all(b"background-tail").unwrap();
        drop(writer);
        session.reader.finish();
        let (text, result) = drain_and_wait(&mut session).await;
        assert_eq!(text, "background-tail");
        assert!(result.is_ok());
        assert_eq!(tokio::fs::read(path).await.unwrap(), b"background-tail");
    }

    #[tokio::test]
    async fn reader_reports_cap_without_waiting_for_a_full_channel_to_drain() {
        let parent = tempfile::tempdir().unwrap();
        let limit = READ_CHUNK as u64 * (CHANNEL_CAPACITY as u64 + 1);
        let output = ShellOutputFile::create_with_limit(parent.path(), limit).unwrap();
        let mut session = output.start_reader().await.unwrap();
        tokio::fs::write(output.output_path(), vec![b'x'; limit as usize])
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while session.rx.lock().await.len() < CHANNEL_CAPACITY {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("reader must fill the bounded channel");
        let mut writer = output.file.try_clone().unwrap();
        writer.write_all(b"!").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !session.reader.limit_exceeded() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("backpressure must not hide the disk cap");
        assert_eq!(session.bytes.load(Ordering::Relaxed), limit + 1);
        let error = session.reader.wait().await.unwrap_err();
        assert!(
            matches!(&*error, ShellOutputError::LimitExceeded { observed, .. } if *observed == limit + 1)
        );
        assert!(
            session.reader.limit_exceeded(),
            "reading an error must not erase it"
        );
        assert!(session.reader.wait().await.is_err());
    }

    #[tokio::test]
    async fn output_at_exact_cap_finishes_successfully() {
        let parent = tempfile::tempdir().unwrap();
        let output = ShellOutputFile::create_with_limit(parent.path(), 3).unwrap();
        tokio::fs::write(output.output_path(), b"abc")
            .await
            .unwrap();
        let mut session = output.start_reader().await.unwrap();
        session.reader.finish();
        let (text, result) = drain_and_wait(&mut session).await;
        assert_eq!(text, "abc");
        assert_eq!(result.unwrap().bytes, 3);
    }

    #[test]
    fn invalid_utf8_is_explicitly_counted_without_losing_valid_text() {
        let mut decoder = Utf8Decoder::default();
        assert_eq!(decoder.push(&[b'a', 0xff, b'b', 0xe4]), "a\u{fffd}b");
        assert_eq!(decoder.finish(), "\u{fffd}");
        assert_eq!(decoder.replacements, 2);
    }

    #[cfg(unix)]
    #[test]
    fn output_file_and_task_directory_have_private_modes() {
        use std::os::unix::fs::PermissionsExt;
        let parent = tempfile::tempdir().unwrap();
        let output = ShellOutputFile::create(parent.path()).unwrap();
        assert_eq!(
            std::fs::metadata(output.output_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(output.output_path().parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
}

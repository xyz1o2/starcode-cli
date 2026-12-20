//! `.star/` 运行期状态文件的原子写入与残留临时文件清扫。
//!
//! 统一约定：
//! - 临时文件写在目标同目录，文件名形如 `<目标名>.<pid>.<序号>.tmp`，避免跨进程
//!   同名碰撞，也避免出现半截 JSON 被别的读者看到；
//! - 写完再 `rename` 替换目标；Windows 上目标被短暂占用时退化为「删目标再 rename」
//!   并保留原错误上下文；
//! - 任何失败都清掉本次临时文件；崩溃遗留的旧临时文件在下一次写入前按 mtime
//!   超过 [`STALE_TMP_AGE`] 清扫。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// 崩溃遗留临时文件的最短保留时间；避免误删其它进程正在写的临时文件。
const STALE_TMP_AGE: Duration = Duration::from_secs(300);

static TMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn tmp_sibling_path(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("atomic write target has no file name: {}", path.display()),
        )
    })?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let seq = TMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(
        "{}.{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        seq
    )))
}

/// 清扫与 `path` 同目标的过期临时文件。
///
/// 只处理 `<目标名>.*.tmp`（以及旧实现的 `<目标名>.tmp`）且 mtime 超过
/// [`STALE_TMP_AGE`] 的普通文件；并发写入者刚创建的临时文件不会被动到。
pub fn cleanup_stale_tmp_siblings(path: &Path) {
    let Some(parent) = path.parent() else {
        return;
    };
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let prefix = format!("{name}.");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        if !file_name.starts_with(&prefix) || !file_name.ends_with(".tmp") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let expired = now
            .duration_since(modified)
            .map(|age| age > STALE_TMP_AGE)
            .unwrap_or(false);
        if expired {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn failed_replace_error(first: io::Error, path: &Path) -> io::Error {
    io::Error::new(
        first.kind(),
        format!("replace {} failed: {first}", path.display()),
    )
}

/// 只有「目标已存在/被占用」类错误才值得删目标重试；其它错误删目标只会扩大损失。
///
/// Windows 上 rename 替换已被打开的目标可能报 `PermissionDenied`、`AlreadyExists`
/// 或共享冲突的原始错误码（32/33，Rust 较新版本映射为 `ResourceBusy`），统一按
/// 原始 OS 错误码兜底；源临时文件缺失（`NotFound`）时删目标无益。
fn should_retry_after_removing_target(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
    ) {
        return true;
    }
    #[cfg(windows)]
    if matches!(
        err.raw_os_error(),
        // ERROR_ACCESS_DENIED / ERROR_SHARING_VIOLATION / ERROR_LOCK_VIOLATION /
        // ERROR_FILE_EXISTS / ERROR_ALREADY_EXISTS
        Some(5 | 32 | 33 | 80 | 183)
    ) {
        return true;
    }
    false
}

/// 同步原子写入：`path` 的父目录不存在时会创建。
pub fn atomic_write(path: &Path, content: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    cleanup_stale_tmp_siblings(path);

    let tmp = tmp_sibling_path(path)?;
    if let Err(err) = std::fs::write(&tmp, content) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }

    if let Err(first) = std::fs::rename(&tmp, path) {
        // Windows 上目标可能存在共享冲突：先删目标再试一次。仍失败则清理临时文件，
        // 并把首次 rename 的错误连同目标路径交回调用方。
        let retry = if should_retry_after_removing_target(&first) {
            match std::fs::remove_file(path) {
                Ok(()) => std::fs::rename(&tmp, path),
                Err(_) => Err(first),
            }
        } else {
            Err(first)
        };
        if let Err(err) = retry {
            let _ = std::fs::remove_file(&tmp);
            return Err(failed_replace_error(err, path));
        }
    }
    Ok(())
}

/// 异步原子写入；供 async 配置/记忆保存路径调用。
///
/// 临时文件写入与 rename 走 tokio 文件接口；过期的崩溃残留通过
/// `spawn_blocking` 做一次尽力清扫，不阻塞异步执行器。
pub async fn atomic_write_async(path: &Path, content: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let cleanup_path = path.to_path_buf();
    // 清扫是尽力而为：读目录失败/任务异常都不应阻止本次写入。
    let _ = tokio::task::spawn_blocking(move || cleanup_stale_tmp_siblings(&cleanup_path)).await;
    let tmp = tmp_sibling_path(path)?;
    if let Err(err) = tokio::fs::write(&tmp, content).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(err);
    }

    if let Err(first) = tokio::fs::rename(&tmp, path).await {
        let retry = if should_retry_after_removing_target(&first) {
            match tokio::fs::remove_file(path).await {
                Ok(()) => tokio::fs::rename(&tmp, path).await,
                Err(_) => Err(first),
            }
        } else {
            Err(first)
        };
        if let Err(err) = retry {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(failed_replace_error(err, path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dump_dir(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read temp dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn sync_write_replaces_existing_without_leaving_tmp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("state.json");
        std::fs::write(&target, b"old").expect("seed target");

        atomic_write(&target, b"new").expect("atomic write");

        assert_eq!(std::fs::read(&target).expect("read target"), b"new");
        assert_eq!(dump_dir(dir.path()), vec!["state.json".to_string()]);
    }

    #[tokio::test]
    async fn async_write_replaces_existing_without_leaving_tmp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("nested").join("state.json");
        atomic_write_async(&target, b"first")
            .await
            .expect("first async write");
        atomic_write_async(&target, b"second")
            .await
            .expect("second async write");

        assert_eq!(std::fs::read(&target).expect("read target"), b"second");
        assert_eq!(
            dump_dir(target.parent().expect("parent")),
            vec!["state.json".to_string()]
        );
    }

    #[test]
    fn cleanup_removes_expired_tmp_siblings_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("project.json");
        std::fs::write(&target, b"{}").expect("seed target");

        let stale = dir.path().join("project.json.999.1.tmp");
        let legacy = dir.path().join("project.json.tmp");
        let fresh = dir.path().join("project.json.999.2.tmp");
        let unrelated = dir.path().join("other.json.999.0.tmp");
        for path in [&stale, &legacy, &fresh, &unrelated] {
            std::fs::write(path, b"partial").expect("seed tmp");
        }
        let old = SystemTime::now() - Duration::from_secs(600);
        for path in [&stale, &legacy] {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .expect("open tmp for mtime");
            file.set_modified(old).expect("set old mtime");
        }

        atomic_write(&target, b"{\"ok\":true}").expect("atomic write");

        assert!(!stale.exists(), "过期临时文件应被清扫");
        assert!(!legacy.exists(), "旧命名残留临时文件应被清扫");
        assert!(fresh.exists(), "刚创建的临时文件不应被误删");
        assert!(unrelated.exists(), "其它目标的临时文件不应被动到");
        assert_eq!(
            std::fs::read(&target).expect("read target"),
            b"{\"ok\":true}"
        );
    }

    #[tokio::test]
    async fn async_write_also_cleans_expired_tmp_siblings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("settings.json");
        std::fs::write(&target, b"{}").expect("seed target");
        let stale = dir.path().join("settings.json.999.1.tmp");
        std::fs::write(&stale, b"partial").expect("seed stale");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&stale)
            .expect("open stale tmp");
        file.set_modified(SystemTime::now() - Duration::from_secs(600))
            .expect("set old mtime");

        atomic_write_async(&target, b"{\"ok\":true}")
            .await
            .expect("async write");

        assert!(!stale.exists(), "异步写也应清扫过期临时文件");
        assert_eq!(
            dump_dir(dir.path()),
            vec!["settings.json".to_string()],
            "不应残留临时文件"
        );
    }
}

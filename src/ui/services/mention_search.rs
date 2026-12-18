/// `@` 补全的后台状态机。
///
/// 单个 blocking 任务同时负责扫描和匹配；快速输入只保存最新请求，不堆积扫描任务。
/// 快照在后台刷新，事件循环只提交请求和接收结果，过时查询/项目结果不会覆盖当前输入。
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::file_search::FileSearchIndex;

const REFRESH_INTERVAL: Duration = Duration::from_millis(750);

struct Completion {
    root: PathBuf,
    revision: u64,
    scan_epoch: u64,
    query: String,
    index: Arc<FileSearchIndex>,
    scanned_at: Instant,
    hints: Vec<String>,
}

pub(crate) struct MentionSearch {
    root: Option<PathBuf>,
    query: Option<String>,
    revision: u64,
    scan_epoch: u64,
    index: Arc<FileSearchIndex>,
    scanned_at: Option<Instant>,
    completed_query: Option<String>,
    task: Option<tokio::task::JoinHandle<()>>,
    sender: tokio::sync::mpsc::UnboundedSender<Completion>,
    receiver: tokio::sync::mpsc::UnboundedReceiver<Completion>,
}

impl Default for MentionSearch {
    fn default() -> Self {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        Self {
            root: None,
            query: None,
            revision: 0,
            scan_epoch: 0,
            index: Arc::default(),
            scanned_at: None,
            completed_query: None,
            task: None,
            sender,
            receiver,
        }
    }
}

impl Drop for MentionSearch {
    fn drop(&mut self) {
        // 已启动的 blocking 任务不能强杀，但不会再启动后续任务，结果队列随状态销毁。
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl MentionSearch {
    /// 返回查询是否改变；不扫描文件，也不在每个键事件中创建后台任务。
    pub(crate) fn request(&mut self, root: PathBuf, query: &str) -> bool {
        let changed_root = self.root.as_ref() != Some(&root);
        if !changed_root && self.query.as_deref() == Some(query) {
            return false;
        }
        if changed_root {
            self.index = Arc::default();
        }
        if changed_root || self.query.is_none() {
            self.scanned_at = None;
            self.scan_epoch = self.scan_epoch.wrapping_add(1);
        }
        self.root = Some(root);
        self.query = Some(query.to_owned());
        self.completed_query = None;
        self.revision = self.revision.wrapping_add(1);
        true
    }

    pub(crate) fn cancel(&mut self) {
        if self.query.take().is_some() {
            self.revision = self.revision.wrapping_add(1);
        }
        self.completed_query = None;
    }

    pub(crate) fn matches(&self, root: &std::path::Path, query: &str) -> bool {
        self.root.as_deref() == Some(root) && self.query.as_deref() == Some(query)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.query.is_some()
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.query.is_some() && (self.task.is_some() || self.completed_query != self.query)
    }

    /// 事件批处理结束后调用；同批中的许多按键最多触发一次最新查询。
    pub(crate) fn poll(&mut self, now: Instant) -> Option<Vec<String>> {
        let mut hints = None;
        if self.task.as_ref().is_some_and(|task| task.is_finished()) {
            self.task = None;
        }
        while let Ok(completion) = self.receiver.try_recv() {
            if self.root.as_ref() != Some(&completion.root)
                || self.scan_epoch != completion.scan_epoch
            {
                continue;
            }
            self.index = completion.index;
            self.scanned_at = Some(completion.scanned_at);
            if self.query.as_ref() == Some(&completion.query)
                && self.revision == completion.revision
            {
                self.completed_query = Some(completion.query);
                hints = Some(completion.hints);
            }
        }
        self.start(now);
        hints
    }

    fn start(&mut self, now: Instant) {
        if self.task.is_some() {
            return;
        }
        let (Some(root), Some(query)) = (self.root.clone(), self.query.clone()) else {
            return;
        };
        let rescan = self
            .scanned_at
            .is_none_or(|at| now.saturating_duration_since(at) >= REFRESH_INTERVAL);
        if !rescan && self.completed_query.as_ref() == Some(&query) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let sender = self.sender.clone();
        let revision = self.revision;
        let scan_epoch = self.scan_epoch;
        let index = self.index.clone();
        let scanned_at = self.scanned_at;
        self.task = Some(runtime.spawn_blocking(move || {
            let (index, scanned_at) = if rescan {
                (Arc::new(FileSearchIndex::scan(&root)), Instant::now())
            } else {
                (index, scanned_at.unwrap_or_else(Instant::now))
            };
            let hints = index.search(&query, &root);
            let _ = sender.send(Completion {
                root,
                revision,
                scan_epoch,
                query,
                index,
                scanned_at,
                hints,
            });
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn results(search: &mut MentionSearch) -> Vec<String> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(hints) = search.poll(Instant::now()) {
                    return hints;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("后台补全应完成")
    }

    #[tokio::test]
    async fn active_query_refreshes_new_files_and_empty_directories_without_typing() {
        let root = tempfile::tempdir().unwrap();
        let mut search = MentionSearch::default();
        search.request(root.path().to_path_buf(), "new");
        assert!(results(&mut search).await.is_empty());
        std::fs::write(root.path().join("new.rs"), "").unwrap();
        std::fs::create_dir(root.path().join("newdir")).unwrap();
        // 推进刷新时刻而非等待墙钟 TTL；同一个查询不需要再次 request。
        search.poll(Instant::now() + REFRESH_INTERVAL);
        assert_eq!(results(&mut search).await, vec!["new.rs", "newdir/"]);
    }

    #[tokio::test]
    async fn rapid_queries_coalesce_and_old_completions_are_discarded() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("alpha.rs"), "").unwrap();
        std::fs::write(root.path().join("beta.rs"), "").unwrap();
        let mut search = MentionSearch::default();
        search.request(root.path().to_path_buf(), "alpha");
        search.poll(Instant::now());
        for query in ["b", "be", "bet", "beta"] {
            search.request(root.path().to_path_buf(), query);
        }
        assert_eq!(results(&mut search).await, vec!["beta.rs"]);
        search.request(root.path().to_path_buf(), "alpha");
        search.poll(Instant::now());
        search.cancel();
        while search.task.is_some() {
            assert!(search.poll(Instant::now()).is_none());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!search.is_pending());
    }

    #[tokio::test]
    async fn reopening_does_not_reuse_a_completion_from_before_dismissal() {
        let root = tempfile::tempdir().unwrap();
        let mut search = MentionSearch::default();
        search.request(root.path().to_path_buf(), "new");
        assert!(results(&mut search).await.is_empty());
        let old = Completion {
            root: root.path().to_path_buf(),
            revision: search.revision,
            scan_epoch: search.scan_epoch,
            query: "new".into(),
            index: search.index.clone(),
            scanned_at: Instant::now(),
            hints: Vec::new(),
        };
        search.cancel();
        std::fs::write(root.path().join("new.rs"), "").unwrap();
        search.request(root.path().to_path_buf(), "new");
        search.sender.send(old).unwrap();
        assert_eq!(results(&mut search).await, vec!["new.rs"]);
    }

    #[tokio::test]
    async fn switching_project_does_not_apply_previous_results() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::write(first.path().join("old.rs"), "").unwrap();
        std::fs::write(second.path().join("new.rs"), "").unwrap();
        let mut search = MentionSearch::default();
        search.request(first.path().to_path_buf(), "");
        search.poll(Instant::now());
        search.request(second.path().to_path_buf(), "");
        assert_eq!(results(&mut search).await, vec!["new.rs"]);
    }
}

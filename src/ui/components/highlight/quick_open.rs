/// Quick open dialog — fuzzy file finder with preview.
///
/// QuickOpenDialog: 三区域布局（搜索框 / 文件列表 / 预览）。
use ratatui::{
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

/// File entry
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub name: String,
    pub size: String,
    pub modified: String,
}

/// 快速打开后台搜索的本地完成消息。
#[derive(Debug)]
struct SearchCompletion {
    generation: u64,
    files: Vec<FileEntry>,
}

/// Quick open state
#[derive(Debug)]
pub struct QuickOpenState {
    pub query: String,
    pub files: Vec<FileEntry>,
    pub selected_index: usize,
    pub preview_content: Option<String>,
    /// 代次计数器跨弹窗生命周期递增，用于丢弃过期搜索结果。
    pub search_generation: u64,
    result_tx: tokio::sync::mpsc::UnboundedSender<SearchCompletion>,
    result_rx: tokio::sync::mpsc::UnboundedReceiver<SearchCompletion>,
    search_task: Option<tokio::task::JoinHandle<()>>,
}

impl Default for QuickOpenState {
    fn default() -> Self {
        Self::new()
    }
}

impl QuickOpenState {
    pub fn new() -> Self {
        let (result_tx, result_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            query: String::new(),
            files: Vec::new(),
            selected_index: 0,
            preview_content: None,
            search_generation: 0,
            result_tx,
            result_rx,
            search_task: None,
        }
    }

    pub fn move_up(&mut self) {
        if self.selected_index > 0 {
            self.selected_index -= 1;
        }
    }

    pub fn move_down(&mut self) {
        if self.selected_index < self.files.len().saturating_sub(1) {
            self.selected_index += 1;
        }
    }

    pub fn selected_file(&self) -> Option<&FileEntry> {
        self.files.get(self.selected_index)
    }

    /// 启动一个新的文件搜索，取消前一个仍在运行的搜索。
    pub fn start_search(&mut self, query: String, cwd: std::path::PathBuf, max_results: usize) {
        self.cancel_search();
        let generation = self.search_generation;
        let result_tx = self.result_tx.clone();
        self.search_task = Some(tokio::spawn(async move {
            // Each keystroke replaces this task. Wait briefly before starting a
            // full project scan so rapid input only scans the settled query.
            tokio::time::sleep(std::time::Duration::from_millis(75)).await;
            let files = search_files(&query, &cwd, max_results).await;
            let _ = result_tx.send(SearchCompletion { generation, files });
        }));
    }

    /// 取消当前搜索并使其结果失效。
    pub fn cancel_search(&mut self) {
        if let Some(task) = self.search_task.take() {
            task.abort();
        }
        self.advance_generation();
    }

    /// 清空可见状态并使所有旧搜索结果失效。
    pub fn reset(&mut self) {
        self.cancel_search();
        self.query.clear();
        self.files.clear();
        self.selected_index = 0;
        self.preview_content = None;
    }

    /// 应用仍属于当前代次的后台结果；非前台时只清空过期队列。
    pub fn drain_search_results(&mut self, is_active: bool) -> bool {
        let mut changed = false;
        while let Ok(completion) = self.result_rx.try_recv() {
            if is_active && completion.generation == self.search_generation {
                self.files = completion.files;
                self.selected_index = 0;
                self.search_task = None;
                changed = true;
            }
        }
        changed
    }

    fn advance_generation(&mut self) {
        self.search_generation = self
            .search_generation
            .checked_add(1)
            .expect("quick open search generation exhausted");
    }
}

/// Search project files with the shared ignore-aware index.
pub async fn search_files(
    query: &str,
    cwd: &std::path::Path,
    max_results: usize,
) -> Vec<FileEntry> {
    if query.is_empty() {
        return Vec::new();
    }

    let query = query.to_owned();
    let cwd = cwd.to_owned();
    tokio::task::spawn_blocking(move || {
        crate::ui::services::file_search::FileSearchIndex::scan(&cwd)
            .search(&query, &cwd)
            .into_iter()
            .filter(|path| !path.ends_with('/'))
            .take(max_results)
            .map(|path| {
                let name = std::path::Path::new(&path)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| path.clone());
                FileEntry {
                    path,
                    name,
                    size: String::new(),
                    modified: String::new(),
                }
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Render quick open dialog
///
/// QuickOpenDialog: 响应式布局 —
/// columns >= 120 时预览在右侧，否则在底部。
pub fn render_quick_open(f: &mut Frame, state: &QuickOpenState, area: Rect) {
    use super::fuzzy_picker;

    f.render_widget(Clear, area);

    // Pane 分割线（Pane Divider）
    // 取当前绘制作用域的主题，所有语义色均来自它
    let theme = crate::ui::themes::theme::ThemeManager::current_theme();
    fuzzy_picker::render_pane_divider(f, area, theme.border);

    // 计算布局（FuzzyPicker 布局）
    let (areas, _preview_pos, _content_area) = fuzzy_picker::compute_layout(area, 120, 5);

    // Search input（SearchBox）
    fuzzy_picker::render_search_input(
        f,
        areas.search,
        "Quick Open",
        &state.query,
        "Type to search files…",
    );

    // File list（FuzzyPicker List + ListItem）
    let match_label = fuzzy_picker::format_match_label(state.files.len(), false, false, "files");
    let files_block = Block::default()
        .title(format!(" Files ({}) ", match_label))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border));

    if state.files.is_empty() {
        let empty_msg = if state.query.is_empty() {
            "Start typing to search…"
        } else {
            "No matching files"
        };
        fuzzy_picker::render_empty_state(f, areas.list, files_block, empty_msg);
    } else {
        fuzzy_picker::render_scrolling_list(
            f,
            areas.list,
            files_block,
            &state.files,
            state.selected_index,
            |file, _is_focused| {
                let path_display =
                    crate::ui::components::highlight::search::truncate_path_middle(&file.path, 50);
                Line::from(vec![Span::styled(
                    path_display,
                    Style::default().fg(theme.foreground),
                )])
            },
        );
    }

    // Preview（FuzzyPicker renderPreview）
    let preview_lines = if let Some(file) = state.selected_file() {
        vec![
            Line::from(Span::styled(
                file.path.clone(),
                Style::default().fg(theme.info),
            )),
            Line::from(Span::styled(
                state
                    .preview_content
                    .as_deref()
                    .unwrap_or("Press Enter to open"),
                crate::ui::themes::theme::muted_style(),
            )),
        ]
    } else {
        vec![]
    };
    let preview = Paragraph::new(preview_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border)),
    );
    f.render_widget(preview, areas.preview);

    // Byline（FuzzyPicker byline）
    fuzzy_picker::render_byline(
        f,
        area,
        &[
            ("↑/↓", "navigate"),
            ("Enter", "open"),
            ("Tab", "mention"),
            ("Shift+Tab", "insert path"),
            ("Esc", "cancel"),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> FileEntry {
        FileEntry {
            path: path.to_string(),
            name: path.to_string(),
            size: String::new(),
            modified: String::new(),
        }
    }

    #[tokio::test]
    async fn quick_open_search_works_without_external_fd_and_uses_project_ignores() {
        let root = tempfile::tempdir().expect("create isolated project");
        std::fs::create_dir_all(root.path().join("src")).expect("create source directory");
        std::fs::write(root.path().join("src/alpha helper.rs"), "").expect("create matching file");
        std::fs::write(root.path().join("src/beta.rs"), "").expect("create non-matching file");
        std::fs::write(root.path().join(".gitignore"), "ignored/\n").expect("write ignore rule");
        std::fs::create_dir_all(root.path().join("ignored")).expect("create ignored directory");
        std::fs::write(root.path().join("ignored/alpha.rs"), "").expect("create ignored match");

        let files = search_files("alpha", root.path(), 20).await;

        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/alpha helper.rs");
        assert_eq!(files[0].name, "alpha helper.rs");
    }

    #[tokio::test]
    async fn replaced_quick_open_query_is_dropped_before_project_scan() {
        let root = tempfile::tempdir().expect("create isolated project");
        std::fs::write(root.path().join("old-query.rs"), "").expect("create old match");
        std::fs::write(root.path().join("new-query.rs"), "").expect("create new match");
        let mut state = QuickOpenState::new();

        state.start_search("old".into(), root.path().into(), 20);
        state.start_search("new".into(), root.path().into(), 20);
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        assert!(state.drain_search_results(true));
        assert_eq!(state.files.len(), 1);
        assert_eq!(state.files[0].path, "new-query.rs");
        assert!(!state.drain_search_results(true));
    }

    #[test]
    fn only_current_active_search_completion_updates_files() {
        let mut state = QuickOpenState::new();
        state.cancel_search();
        let current = state.search_generation;

        state
            .result_tx
            .send(SearchCompletion {
                generation: current - 1,
                files: vec![file("stale.rs")],
            })
            .unwrap();
        state
            .result_tx
            .send(SearchCompletion {
                generation: current,
                files: vec![file("current.rs")],
            })
            .unwrap();

        assert!(state.drain_search_results(true));
        assert_eq!(state.files, vec![file("current.rs")]);

        state
            .result_tx
            .send(SearchCompletion {
                generation: current,
                files: vec![file("hidden.rs")],
            })
            .unwrap();
        assert!(!state.drain_search_results(false));
        assert_eq!(state.files, vec![file("current.rs")]);
    }

    #[test]
    fn reset_invalidates_pre_reopen_searches() {
        let mut state = QuickOpenState::new();
        state.cancel_search();
        let old_generation = state.search_generation;
        state.reset();

        state
            .result_tx
            .send(SearchCompletion {
                generation: old_generation,
                files: vec![file("old.rs")],
            })
            .unwrap();

        assert!(!state.drain_search_results(true));
        assert!(state.files.is_empty());
        assert!(state.search_generation > old_generation);
    }
}

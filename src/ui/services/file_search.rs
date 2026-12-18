/// `@` 文件候选的磁盘快照与纯内存排序。
///
/// 扫描和查询由补全服务的后台任务调用，绘制与按键路径不做磁盘 I/O。
/// Git 清单保留已跟踪文件，统一 walker 补充新文件及空目录；失败时仍可使用 walker。
use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::utils::file_walk::{walk, WalkOptions};

const SCAN_CAP: usize = 50_000;
const HINT_LIMIT: usize = 30;

/// 扫描时归一化路径，避免每次按键复制文件清单及小写字符串。
struct Entry {
    path: String,
    lower_path: String,
    name_start: usize,
    is_dir: bool,
    depth: usize,
    hidden: bool,
}

impl Entry {
    fn new(path: String, is_dir: bool) -> Self {
        let lower_path = path.to_lowercase();
        let name_start = lower_path.rfind('/').map_or(0, |i| i + 1);
        let depth = path.split('/').count();
        let hidden = path.split('/').any(|part| part.starts_with('.'));
        Self {
            path,
            lower_path,
            name_start,
            is_dir,
            depth,
            hidden,
        }
    }

    fn name(&self) -> &str {
        &self.lower_path[self.name_start..]
    }
}

/// 只读快照通过 Arc 在 UI 服务与后台任务之间传递，不使用进程级单槽缓存。
#[derive(Default)]
pub(crate) struct FileSearchIndex {
    entries: Vec<Entry>,
}

impl FileSearchIndex {
    pub(crate) fn scan(root: &Path) -> Self {
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        // walker 同时发现未跟踪文件、空目录及删除/重命名后的实际状态。
        for item in walk(root, &WalkOptions::new()).flatten() {
            if item.path() == root {
                continue;
            }
            let Ok(relative) = item.path().strip_prefix(root) else {
                continue;
            };
            let path = relative.to_string_lossy().replace('\\', "/");
            let is_dir = item.file_type().is_some_and(|kind| kind.is_dir());
            seen.insert(path.clone());
            entries.push(Entry::new(path, is_dir));
            if entries.len() >= SCAN_CAP {
                break;
            }
        }
        // 已跟踪但命中 ignore 的文件仍可引用；Git 失败不影响上述候选。
        if let Some(paths) = git_tracked_files(root) {
            for path in paths {
                if entries.len() >= SCAN_CAP {
                    break;
                }
                if seen.contains(&path) || !root.join(&path).is_file() {
                    continue;
                }
                let mut parent = Path::new(&path).parent();
                while let Some(dir) = parent.filter(|dir| !dir.as_os_str().is_empty()) {
                    let name = dir.to_string_lossy().replace('\\', "/");
                    if seen.insert(name.clone()) {
                        entries.push(Entry::new(name, true));
                    }
                    parent = dir.parent();
                }
                seen.insert(path.clone());
                entries.push(Entry::new(path, false));
            }
        }
        Self { entries }
    }

    pub(crate) fn search(&self, pattern: &str, root: &Path) -> Vec<String> {
        let normalized = pattern.replace('\\', "/");
        if normalized.contains('/') || normalized == "~" {
            if let Some(hints) = search_children(&normalized, root) {
                return hints;
            }
        }
        let query = normalized
            .strip_prefix("./")
            .unwrap_or(&normalized)
            .to_lowercase();
        rank(&self.entries, &query)
    }
}

/// `-z` 保留中文和空格文件名，不将 Git 的路径转义当作真实文件名。
fn git_tracked_files(root: &Path) -> Option<Vec<String>> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z", "--cached"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|chunk| !chunk.is_empty())
            .map(|chunk| String::from_utf8_lossy(chunk).replace('\\', "/"))
            .collect(),
    )
}

fn expand_tilde(pattern: &str) -> String {
    if pattern == "~" || pattern.starts_with("~/") {
        if let Some(home) = dirs::home_dir() {
            return format!(
                "{}/{}",
                home.to_string_lossy().replace('\\', "/"),
                pattern.strip_prefix("~/").unwrap_or("")
            );
        }
    }
    pattern.to_string()
}

/// 明确的目录前缀只列直接子项；后台实时读取，不受全局快照刷新周期影响。
fn search_children(pattern: &str, root: &Path) -> Option<Vec<String>> {
    let expanded = expand_tilde(pattern);
    let slash = expanded.rfind('/')?;
    let (prefix, query) = expanded.split_at(slash + 1);
    let base = if Path::new(prefix).is_absolute() {
        PathBuf::from(prefix)
    } else {
        root.join(prefix)
    };
    if !base.is_dir() {
        return None;
    }
    let entries: Vec<Entry> = walk(&base, &WalkOptions::new().max_depth(1))
        .flatten()
        .filter(|item| item.path() != base)
        .map(|item| {
            Entry::new(
                format!("{prefix}{}", item.file_name().to_string_lossy()),
                item.file_type().is_some_and(|kind| kind.is_dir()),
            )
        })
        .collect();
    Some(rank(&entries, &query.to_lowercase()))
}

/// 匹配等级之间留足间隔，避免目录加权或长度差盖过精确文件名。
fn match_score(text: &str, query: &str) -> Option<i32> {
    if text == query {
        return Some(6000);
    }
    if text.rsplit_once('.').is_some_and(|(stem, _)| stem == query) {
        return Some(5500);
    }
    if text.starts_with(query) {
        return Some(
            5000 - text
                .chars()
                .count()
                .saturating_sub(query.chars().count())
                .min(200) as i32,
        );
    }
    if let Some(pos) = text.find(query) {
        // find 返回字节下标；按字节切片再取前一字符，避免中文路径的字节/字符混用。
        let boundary = text[..pos]
            .chars()
            .next_back()
            .is_some_and(|ch| matches!(ch, '/' | '_' | '-' | '.' | ' '));
        return Some(
            if boundary { 4200 } else { 3800 } - text[..pos].chars().count().min(200) as i32,
        );
    }
    let mut wanted = query.chars().peekable();
    let mut previous = None;
    let mut first = None;
    let mut last = 0;
    let mut consecutive = 0;
    for (position, ch) in text.chars().enumerate() {
        if wanted.peek() != Some(&ch) {
            continue;
        }
        wanted.next();
        first.get_or_insert(position);
        if previous == position.checked_sub(1) && previous.is_some() {
            consecutive += 20;
        }
        previous = Some(position);
        last = position;
        if wanted.peek().is_none() {
            break;
        }
    }
    if wanted.peek().is_some() {
        return None;
    }
    let gap = (last + 1).saturating_sub(first.unwrap_or(0) + query.chars().count());
    Some(2000 + consecutive.min(300) - gap.min(300) as i32 - first.unwrap_or(0).min(200) as i32)
}

fn rank(entries: &[Entry], query: &str) -> Vec<String> {
    let qualified = query.contains('/');
    let first_depth = entries.iter().map(|entry| entry.depth).min().unwrap_or(1);
    let mut matches: Vec<(&Entry, i32)> = entries
        .iter()
        .filter_map(|entry| {
            if query.is_empty() {
                // 全局只列顶层；下钻的候选均为同一深度的直接孩子。
                return (entry.depth == first_depth).then_some((entry, 0));
            }
            let score = if qualified {
                match_score(&entry.lower_path, query)
            } else {
                // 文件名命中必须优于仅在父目录中命中，避免目录名淹没目标文件。
                match (
                    match_score(entry.name(), query),
                    match_score(&entry.lower_path, query),
                ) {
                    (Some(name), path) => Some((name + 1000).max(path.unwrap_or(0))),
                    (None, path) => path.map(|score| score.min(3500)),
                }
            }?;
            Some((entry, score))
        })
        .collect();
    let compare = |a: &(&Entry, i32), b: &(&Entry, i32)| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.hidden.cmp(&b.0.hidden))
            .then_with(|| b.0.is_dir.cmp(&a.0.is_dir))
            .then_with(|| a.0.depth.cmp(&b.0.depth))
            .then_with(|| natural_cmp(&a.0.lower_path, &b.0.lower_path))
            .then_with(|| a.0.path.cmp(&b.0.path))
    };
    // 所有命中参与 top-k，不能在排序前截断，否则靠后的精确命中会被漏掉。
    if matches.len() > HINT_LIMIT {
        matches.select_nth_unstable_by(HINT_LIMIT, compare);
        matches.truncate(HINT_LIMIT);
    }
    matches.sort_unstable_by(compare);
    matches
        .into_iter()
        .map(|(entry, _)| {
            if entry.is_dir {
                format!("{}/", entry.path)
            } else {
                entry.path.clone()
            }
        })
        .collect()
}

/// 路径同分时按自然顺序排列，让 file2 排在 file10 前；不解析整数，避免溢出。
fn natural_cmp(mut left: &str, mut right: &str) -> Ordering {
    while !left.is_empty() && !right.is_empty() {
        let l = left.chars().next().unwrap();
        let r = right.chars().next().unwrap();
        if l.is_ascii_digit() && r.is_ascii_digit() {
            let ln = left.bytes().take_while(u8::is_ascii_digit).count();
            let rn = right.bytes().take_while(u8::is_ascii_digit).count();
            let ld = left[..ln].trim_start_matches('0');
            let rd = right[..rn].trim_start_matches('0');
            let order = ld
                .len()
                .cmp(&rd.len())
                .then_with(|| ld.cmp(rd))
                .then_with(|| ln.cmp(&rn));
            if order != Ordering::Equal {
                return order;
            }
            left = &left[ln..];
            right = &right[rn..];
        } else {
            let order = l.cmp(&r);
            if order != Ordering::Equal {
                return order;
            }
            left = &left[l.len_utf8()..];
            right = &right[r.len_utf8()..];
        }
    }
    left.len().cmp(&right.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(paths: &[(&str, bool)]) -> FileSearchIndex {
        FileSearchIndex {
            entries: paths
                .iter()
                .map(|(path, dir)| Entry::new((*path).into(), *dir))
                .collect(),
        }
    }

    #[test]
    fn exact_names_then_stems_then_prefixes_then_fuzzy_paths() {
        let entries = index(&[
            ("main/helpers.rs", false),
            ("main", true),
            ("src/main.rs", false),
            ("main_utils.rs", false),
            ("src/domain.rs", false),
        ]);
        assert_eq!(
            rank(&entries.entries, "main"),
            vec![
                "main/",
                "src/main.rs",
                "main_utils.rs",
                "src/domain.rs",
                "main/helpers.rs"
            ]
        );
    }

    #[test]
    fn late_exact_match_is_not_lost_after_two_thousand_matches() {
        let mut entries: Vec<Entry> = (0..3000)
            .map(|n| Entry::new(format!("file{n}.rs"), false))
            .collect();
        entries.push(Entry::new("src/file.rs".into(), false));
        let hints = rank(&entries, "file.rs");
        assert_eq!(hints[0], "src/file.rs");
        assert_eq!(hints.len(), HINT_LIMIT);
    }

    #[test]
    fn natural_order_and_unicode_boundaries_are_stable() {
        let entries = index(&[
            ("file10.rs", false),
            ("file2.rs", false),
            ("file1.rs", false),
        ]);
        assert_eq!(
            rank(&entries.entries, "file"),
            vec!["file1.rs", "file2.rs", "file10.rs"]
        );
        assert!(
            match_score("目录/main.rs", "main").unwrap()
                > match_score("目录/xmain.rs", "main").unwrap()
        );
        assert!(match_score("zabxc", "abc").unwrap() > match_score("zaxbxc", "abc").unwrap());
    }

    #[test]
    fn scanning_finds_new_files_empty_dirs_and_removes_deleted_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("old.rs"), "").unwrap();
        let before = FileSearchIndex::scan(root.path());
        std::fs::write(root.path().join("新文件.rs"), "").unwrap();
        std::fs::create_dir(root.path().join("empty")).unwrap();
        std::fs::remove_file(root.path().join("old.rs")).unwrap();
        assert!(before.search("新文件", root.path()).is_empty());
        let after = FileSearchIndex::scan(root.path());
        assert_eq!(after.search("新文件", root.path()), vec!["新文件.rs"]);
        assert_eq!(after.search("empty", root.path()), vec!["empty/"]);
        assert!(after.search("old.rs", root.path()).is_empty());
    }

    #[test]
    fn git_scan_keeps_tracked_ignored_files_and_discovers_untracked_paths() {
        let root = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(root.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--quiet"]);
        std::fs::write(root.path().join(".gitignore"), "*.ignored\n").unwrap();
        std::fs::write(root.path().join("tracked.ignored"), "").unwrap();
        std::fs::write(root.path().join("deleted.rs"), "").unwrap();
        git(&["add", "-f", "tracked.ignored", "deleted.rs"]);
        let before = FileSearchIndex::scan(root.path());
        assert_eq!(
            before.search("tracked.ignored", root.path()),
            vec!["tracked.ignored"]
        );
        std::fs::write(root.path().join("new file.rs"), "").unwrap();
        std::fs::write(root.path().join("untracked.ignored"), "").unwrap();
        std::fs::create_dir(root.path().join("empty")).unwrap();
        std::fs::remove_file(root.path().join("deleted.rs")).unwrap();
        let after = FileSearchIndex::scan(root.path());
        assert_eq!(after.search("new file", root.path()), vec!["new file.rs"]);
        assert_eq!(after.search("empty", root.path()), vec!["empty/"]);
        assert!(after.search("untracked.ignored", root.path()).is_empty());
        assert!(after.search("deleted.rs", root.path()).is_empty());
        assert!(!after
            .search("", root.path())
            .iter()
            .any(|path| path.starts_with(".git/")));
    }

    #[test]
    fn empty_query_only_lists_top_level_with_directories_first() {
        let entries = index(&[
            ("src/lib.rs", false),
            ("Cargo.toml", false),
            ("src", true),
            ("src/ui", true),
        ]);
        assert_eq!(rank(&entries.entries, ""), vec!["src/", "Cargo.toml"]);
    }

    #[test]
    fn drilling_ranks_all_children_before_limiting_and_respects_ignore() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("src")).unwrap();
        for n in 0..600 {
            std::fs::write(root.path().join(format!("src/file{n}.rs")), "").unwrap();
        }
        std::fs::write(root.path().join("src/file.rs"), "").unwrap();
        std::fs::write(root.path().join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(root.path().join("src/ignored.rs"), "").unwrap();
        let hints = search_children("src/file.rs", root.path()).unwrap();
        assert_eq!(hints[0], "src/file.rs");
        assert_eq!(hints.len(), HINT_LIMIT);
        assert!(search_children("src/ignored", root.path())
            .unwrap()
            .is_empty());
    }
}

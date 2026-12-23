//! Bounded, shared workspace discovery; only discovery (including empty results) is cached.
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::{stream, StreamExt};

use super::git_service::{self, GitStatus};
use crate::utils::file_walk::{walk_builder, WalkOptions};

const ROUND_BUDGET: Duration = Duration::from_secs(10);
const DISCOVERY_BUDGET: Duration = Duration::from_secs(4);
const DISCOVERY_TTL: Duration = Duration::from_secs(30);
const CACHE_SCOPES: usize = 32;
const CONCURRENCY: usize = 4;
const QUERY_BUDGET: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default)]
pub struct WorkspaceGitStatus {
    pub repositories: Vec<RepositoryGitStatus>,
    pub truncated: bool,
    pub errors: Vec<(PathBuf, String)>,
}

#[derive(Debug, Clone)]
pub struct RepositoryGitStatus {
    pub root: PathBuf,
    pub status: GitStatus,
}

#[derive(Clone, Copy)]
struct DiscoveryLimits {
    depth: usize,
    entries: usize,
    repositories: usize,
    candidates: usize,
    walk_budget: Duration,
}

impl Default for DiscoveryLimits {
    fn default() -> Self {
        Self {
            depth: 6,
            entries: 4_096,
            repositories: 16,
            candidates: 64,
            walk_budget: Duration::from_secs(2),
        }
    }
}

#[derive(Clone, Default)]
struct Discovery {
    roots: Vec<PathBuf>,
    truncated: bool,
    errors: Vec<(PathBuf, String)>,
}

struct CachedDiscovery {
    scope: PathBuf,
    created_at: Instant,
    discovery: Discovery,
}

#[derive(Default)]
struct DiscoveryCache(VecDeque<CachedDiscovery>);

impl DiscoveryCache {
    fn get(&mut self, scope: &Path, now: Instant) -> Option<Discovery> {
        self.0
            .retain(|entry| now.duration_since(entry.created_at) < DISCOVERY_TTL);
        let index = self.0.iter().position(|entry| entry.scope == scope)?;
        let entry = self.0.remove(index)?;
        let result = entry.discovery.clone();
        self.0.push_front(entry);
        Some(result)
    }

    fn insert(&mut self, scope: PathBuf, discovery: Discovery, now: Instant) {
        self.0.retain(|entry| entry.scope != scope);
        self.0.push_front(CachedDiscovery {
            scope,
            created_at: now,
            discovery,
        });
        self.0.truncate(CACHE_SCOPES);
    }
}

fn discovery_cache() -> &'static Mutex<DiscoveryCache> {
    static CACHE: OnceLock<Mutex<DiscoveryCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(DiscoveryCache::default()))
}

// A timed-out blocking walk cannot be aborted by Tokio. Bound the number of such
// workers globally, and give each one its own deadline plus cooperative cancellation.
fn walk_slots() -> &'static Arc<tokio::sync::Semaphore> {
    static SLOTS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    SLOTS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(CONCURRENCY)))
}

struct CancelWalk(Arc<AtomicBool>);

impl Drop for CancelWalk {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct Candidates {
    paths: BTreeSet<PathBuf>,
    truncated: bool,
    errors: Vec<(PathBuf, String)>,
}

fn scan_candidates(
    scope: &Path,
    limits: DiscoveryLimits,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
) -> Candidates {
    let mut result = Candidates::default();
    let opts = WalkOptions::new()
        .max_depth(limits.depth)
        .follow_links(false)
        .exclude([
            crate::core::utils::paths::GIT_DIR,
            crate::core::utils::paths::NODE_MODULES_DIR,
            crate::core::utils::paths::TARGET_DIR,
            crate::core::utils::paths::STAR_DIR,
        ]);
    if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
        result.truncated = true;
        return result;
    }
    // The ignore walker filters entries internally before filter_entry/next can
    // observe them. Count raw entries instead, then apply the SAME shared ignore
    // configuration. Otherwise a directory full of ignored files evades both
    // the entry budget and cooperative cancellation. The matcher cache is bounded
    // by this walk's entry/depth limits; rebuild it on every discovery.
    let mut matcher = walk_builder(scope, &opts).build_matchers().remove(0);
    let mut walker = walkdir::WalkDir::new(scope)
        .max_depth(limits.depth)
        .follow_links(false)
        .max_open(8)
        .into_iter();
    let mut visited = 0;
    loop {
        if visited >= limits.entries
            || cancelled.load(Ordering::Relaxed)
            || Instant::now() >= deadline
        {
            result.truncated = true;
            break;
        }
        let Some(entry) = walker.next() else {
            break;
        };
        visited += 1;
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                result.errors.push((scope.to_path_buf(), error.to_string()));
                continue;
            }
        };
        if entry.depth() == 0 {
            if limits.depth == 0 {
                result.truncated = true;
            }
            continue;
        }
        let path = entry.path();
        let is_directory = entry.file_type().is_dir();
        let relative = path.strip_prefix(scope).expect("walk remains under scope");
        let (matched, error) = matcher.matched_with_errors(relative, is_directory);
        if let Some(error) = error {
            result.errors.push((path.to_path_buf(), error.to_string()));
        }
        if matched.is_ignore() {
            if is_directory {
                walker.skip_current_dir();
            }
            continue;
        }
        if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
            result.truncated = true;
            break;
        }
        if !is_directory {
            continue;
        }
        // Conservatively report the boundary even if the directory is empty.
        if entry.depth() >= limits.depth {
            result.truncated = true;
        }
        let marker = path.join(crate::core::utils::paths::GIT_DIR);
        match std::fs::symlink_metadata(&marker) {
            Ok(metadata) if metadata.is_symlink() => {
                result
                    .errors
                    .push((path.to_path_buf(), "symlink .git marker skipped".into()));
                continue;
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                result.errors.push((path.to_path_buf(), error.to_string()));
                continue;
            }
        }
        match path.canonicalize() {
            Ok(root) if root.starts_with(scope) => {
                if result.paths.len() >= limits.candidates {
                    result.truncated = true;
                    break;
                }
                result.paths.insert(root);
            }
            Ok(_) => result
                .errors
                .push((path.to_path_buf(), "repository escapes workspace".into())),
            Err(error) => result.errors.push((path.to_path_buf(), error.to_string())),
        }
    }
    result.truncated |= cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline;
    result
}

async fn query_root(path: &Path, budget: Duration) -> Result<PathBuf, String> {
    if budget.is_zero() {
        return Err("repository lookup budget exhausted".into());
    }
    let output = git_service::run_git(path, &["rev-parse", "--show-toplevel"], budget).await?;
    let root = String::from_utf8_lossy(&output.stdout);
    let root = root.trim_end_matches(['\r', '\n']);
    if root.is_empty() {
        return Err("git returned an empty repository root".into());
    }
    tokio::fs::canonicalize(root)
        .await
        .map_err(|error| format!("cannot resolve repository root: {error}"))
}

async fn discover(scope: &Path, limits: DiscoveryLimits, deadline: Instant) -> Discovery {
    if Instant::now() < deadline {
        if let Ok(discovery) = tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            discover_within_budget(scope, limits, deadline),
        )
        .await
        {
            return discovery;
        }
    }
    Discovery {
        truncated: true,
        errors: vec![(
            scope.to_path_buf(),
            "repository discovery budget exhausted".into(),
        )],
        ..Discovery::default()
    }
}

async fn discover_within_budget(
    scope: &Path,
    limits: DiscoveryLimits,
    deadline: Instant,
) -> Discovery {
    let mut result = Discovery::default();
    let main_budget = deadline
        .saturating_duration_since(Instant::now())
        .min(QUERY_BUDGET);
    match tokio::time::timeout(main_budget, query_root(scope, main_budget)).await {
        Ok(Ok(root)) if scope.starts_with(&root) => result.roots.push(root),
        Ok(Ok(_)) => result.errors.push((
            scope.to_path_buf(),
            "repository root is not an ancestor".into(),
        )),
        Ok(Err(error)) if git_service::is_permanently_not_a_repo(&error) => {
            // A plain non-repository is expected, but a broken marker at cwd
            // must be reported just like a broken child repository.
            match tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                tokio::fs::symlink_metadata(scope.join(crate::core::utils::paths::GIT_DIR)),
            )
            .await
            {
                Ok(Err(marker_error)) if marker_error.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => result.errors.push((scope.to_path_buf(), error)),
                Err(_) => {
                    result.truncated = true;
                    result.errors.push((
                        scope.to_path_buf(),
                        "repository marker lookup timed out".into(),
                    ));
                    return result;
                }
            }
        }
        Ok(Err(error)) => result.errors.push((scope.to_path_buf(), error)),
        Err(_) => {
            result.truncated = true;
            result
                .errors
                .push((scope.to_path_buf(), "repository lookup timed out".into()));
        }
    }
    let walk_budget = deadline
        .saturating_duration_since(Instant::now())
        .min(limits.walk_budget);
    let walk_deadline = Instant::now() + walk_budget;
    let permit = match tokio::time::timeout(walk_budget, walk_slots().clone().acquire_owned()).await
    {
        Ok(Ok(permit)) => permit,
        _ => {
            result.truncated = true;
            result.errors.push((
                scope.to_path_buf(),
                "repository discovery worker budget exhausted".into(),
            ));
            return result;
        }
    };
    let cancel = CancelWalk(Arc::new(AtomicBool::new(false)));
    let walk_cancel = cancel.0.clone();
    let walk_scope = scope.to_path_buf();
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        scan_candidates(&walk_scope, limits, walk_deadline, walk_cancel)
    });
    let candidates = match tokio::time::timeout_at(
        tokio::time::Instant::from_std(walk_deadline),
        worker,
    )
    .await
    {
        Ok(Ok(candidates)) => candidates,
        Ok(Err(error)) => {
            result.errors.push((
                scope.to_path_buf(),
                format!("repository walk failed: {error}"),
            ));
            return result;
        }
        Err(_) => {
            result.truncated = true;
            result
                .errors
                .push((scope.to_path_buf(), "repository walk timed out".into()));
            return result;
        }
    };
    result.truncated |= candidates.truncated;
    result.errors.extend(candidates.errors);
    let paths: Vec<_> = candidates.paths.into_iter().collect();
    let mut pending: BTreeSet<_> = paths.iter().cloned().collect();
    let mut checks = stream::iter(paths.into_iter().map(|path| async move {
        let budget = deadline
            .saturating_duration_since(Instant::now())
            .min(QUERY_BUDGET);
        let checked = match tokio::time::timeout(budget, query_root(&path, budget)).await {
            Ok(checked) => checked,
            Err(_) => Err("repository validation timed out".into()),
        };
        (path, checked)
    }))
    .buffer_unordered(CONCURRENCY);
    let mut children = BTreeSet::new();
    while !pending.is_empty() {
        match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), checks.next()).await
        {
            Ok(Some((path, checked))) => {
                pending.remove(&path);
                match checked {
                    Ok(root) if root == path => {
                        if !result.roots.contains(&root) {
                            children.insert(root);
                        }
                    }
                    Ok(_) => result.errors.push((
                        path,
                        "invalid .git marker: resolves to another repository".into(),
                    )),
                    Err(error) => result.errors.push((path, error)),
                }
            }
            Ok(None) => break,
            Err(_) => {
                result.truncated = true;
                break;
            }
        }
    }
    for path in pending {
        result
            .errors
            .push((path, "repository discovery budget exhausted".into()));
    }
    for root in children {
        if result.roots.len() >= limits.repositories {
            result.truncated = true;
            break;
        }
        result.roots.push(root);
    }
    result.errors.sort();
    result
}

/// Discover the containing repository and independent descendants of cwd, never siblings.
/// Discovery has a 30s/32-scope LRU cache; status is always queried again. The
/// entire round has one 10s deadline and at most four concurrent Git processes.
pub async fn get_workspace_git_status(cwd: &Path) -> Result<WorkspaceGitStatus, String> {
    let started = Instant::now();
    let scope = tokio::time::timeout(ROUND_BUDGET, tokio::fs::canonicalize(cwd))
        .await
        .map_err(|_| "workspace path lookup timed out".to_string())?
        .map_err(|error| format!("cannot resolve workspace {}: {error}", cwd.display()))?;
    let deadline = started + ROUND_BUDGET;
    let cached = discovery_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&scope, Instant::now());
    let discovery = match cached {
        Some(discovery) => discovery,
        None => {
            let discovery = discover(
                &scope,
                DiscoveryLimits::default(),
                deadline.min(Instant::now() + DISCOVERY_BUDGET),
            )
            .await;
            discovery_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(scope, discovery.clone(), Instant::now());
            discovery
        }
    };
    Ok(collect_status(discovery, deadline).await)
}

async fn collect_status(discovery: Discovery, deadline: Instant) -> WorkspaceGitStatus {
    let mut workspace = WorkspaceGitStatus {
        truncated: discovery.truncated,
        errors: discovery.errors,
        ..WorkspaceGitStatus::default()
    };
    let roots = discovery.roots;
    let mut pending: BTreeSet<_> = (0..roots.len()).collect();
    let mut successes = Vec::new();
    let mut queries = stream::iter(roots.clone().into_iter().enumerate().map(
        |(index, root)| async move {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let status = tokio::time::timeout(remaining, async {
                // A cached child may have been moved, replaced by a symlink, or
                // lost its marker. Never relabel its ancestor's status as that child.
                let actual = query_root(&root, remaining.min(QUERY_BUDGET)).await?;
                if actual != root {
                    return Err("cached repository root changed; awaiting rediscovery".into());
                }
                git_service::get_git_status(root).await
            })
            .await;
            (index, status)
        },
    ))
    .buffer_unordered(CONCURRENCY);
    while !pending.is_empty() {
        // timeout polls its future first; an already-ready error can otherwise
        // win even with an expired deadline and look like a complete result.
        if Instant::now() >= deadline {
            break;
        }
        match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), queries.next())
            .await
        {
            Ok(Some((index, status))) => {
                pending.remove(&index);
                match status {
                    Ok(Ok(Some(status))) => successes.push((index, status)),
                    Ok(Ok(None)) => workspace
                        .errors
                        .push((roots[index].clone(), "git returned no branch status".into())),
                    Ok(Err(error)) => workspace.errors.push((roots[index].clone(), error)),
                    Err(_) => {
                        workspace.truncated = true;
                        workspace.errors.push((
                            roots[index].clone(),
                            "workspace status budget exhausted".into(),
                        ));
                    }
                }
            }
            Ok(None) => break,
            Err(_) => {
                workspace.truncated = true;
                break;
            }
        }
    }
    workspace.truncated |= !pending.is_empty();
    for index in pending {
        workspace.errors.push((
            roots[index].clone(),
            "workspace status budget exhausted".into(),
        ));
    }
    successes.sort_by_key(|(index, _)| *index);
    workspace.repositories = successes
        .into_iter()
        .map(|(index, status)| RepositoryGitStatus {
            root: roots[index].clone(),
            status,
        })
        .collect();
    workspace.errors.sort();
    workspace
}

fn compact_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() || character == '|' {
                '?'
            } else {
                character
            }
        })
        .collect()
}

fn root_label(cwd: &Path, root: &Path) -> String {
    let path = root
        .strip_prefix(cwd)
        .ok()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| root.file_name().map(Path::new).unwrap_or(root));
    compact_text(&path.to_string_lossy())
}

/// Keep the legacy single containing-repo string; descendants always get labels.
/// Incomplete/error results are visible and must never look like a clean workspace.
pub fn format_workspace_git_status(cwd: &Path, workspace: &WorkspaceGitStatus) -> String {
    let scope = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let single_containing =
        workspace.repositories.len() == 1 && scope.starts_with(&workspace.repositories[0].root);
    let mut parts = Vec::new();
    for repo in &workspace.repositories {
        let mut status = compact_text(&repo.status.branch);
        let flags = format!(
            "{}{}{}",
            if repo.status.has_staged { "+" } else { "" },
            if repo.status.has_modified { "*" } else { "" },
            if repo.status.has_untracked { "?" } else { "" }
        );
        if !flags.is_empty() {
            status.push_str(&format!(" [{flags}]"));
        }
        if !single_containing {
            status = format!("{}:{status}", root_label(&scope, &repo.root));
        }
        parts.push(status);
    }
    if workspace.truncated {
        parts.push("Git truncated".into());
    }
    if !workspace.errors.is_empty() {
        let failed: BTreeSet<_> = workspace
            .errors
            .iter()
            .map(|(path, _)| root_label(&scope, path))
            .collect();
        parts.push(format!(
            "Git errors {} ({})",
            workspace.errors.len(),
            failed.into_iter().take(3).collect::<Vec<_>>().join(",")
        ));
    }
    parts.join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::fs;
    use std::process::Command;

    fn git<I, S>(cwd: &Path, args: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = Command::new("git");
        command.current_dir(cwd).args(args);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                command.env_remove(name);
            }
        }
        command.env("GIT_TERMINAL_PROMPT", "0").env("LC_ALL", "C");
        let output = command.output().expect("git is available");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init(parent: &Path, name: &str, branch: &str) -> PathBuf {
        let root = parent.join(name);
        fs::create_dir_all(&root).unwrap();
        git(&root, ["init", "--quiet", "--initial-branch", branch]);
        root.canonicalize().unwrap()
    }

    fn scan(scope: &Path, limits: DiscoveryLimits) -> Candidates {
        scan_candidates(
            scope,
            limits,
            Instant::now() + Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
        )
    }

    async fn uncached(scope: &Path, limits: DiscoveryLimits) -> WorkspaceGitStatus {
        let scope = scope.canonicalize().unwrap();
        let discovery = discover(&scope, limits, Instant::now() + DISCOVERY_BUDGET).await;
        collect_status(discovery, Instant::now() + ROUND_BUDGET).await
    }

    fn expire(scope: &Path) {
        let mut cache = discovery_cache().lock().unwrap();
        for entry in &mut cache.0 {
            if entry.scope == scope {
                entry.created_at = Instant::now() - DISCOVERY_TTL;
            }
        }
    }

    #[tokio::test]
    async fn discovers_two_children_with_stable_order_and_live_status() {
        let temp = tempfile::tempdir().unwrap();
        let c = init(temp.path(), "C", "dev");
        let b = init(temp.path(), "B", "main");
        let first = get_workspace_git_status(temp.path()).await.unwrap();
        assert_eq!(
            first
                .repositories
                .iter()
                .map(|repo| &repo.root)
                .collect::<Vec<_>>(),
            vec![&b, &c]
        );
        assert!(first.errors.is_empty(), "{:?}", first.errors);
        assert!(!first.truncated);
        assert_eq!(
            format_workspace_git_status(temp.path(), &first),
            "B:main | C:dev"
        );
        fs::write(c.join("untracked.txt"), "new").unwrap();
        let second = get_workspace_git_status(temp.path()).await.unwrap();
        assert!(second.repositories[1].status.has_untracked);
        assert_eq!(
            format_workspace_git_status(temp.path(), &second),
            "B:main | C:dev [?]"
        );
    }

    #[tokio::test]
    async fn empty_cache_expires_and_new_repositories_are_discovered() {
        let temp = tempfile::tempdir().unwrap();
        let scope = temp.path().canonicalize().unwrap();
        let first = get_workspace_git_status(&scope).await.unwrap();
        assert!(first.repositories.is_empty());
        assert!(first.errors.is_empty(), "{:?}", first.errors);
        assert_eq!(format_workspace_git_status(&scope, &first), "");
        let b = init(&scope, "B", "main");
        assert!(get_workspace_git_status(&scope)
            .await
            .unwrap()
            .repositories
            .is_empty());
        expire(&scope);
        let recovered = get_workspace_git_status(&scope).await.unwrap();
        assert_eq!(recovered.repositories[0].root, b);
        assert_eq!(format_workspace_git_status(&scope, &recovered), "B:main");
        init(&scope, "C", "dev");
        expire(&scope);
        assert_eq!(
            get_workspace_git_status(&scope)
                .await
                .unwrap()
                .repositories
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn fake_git_markers_are_errors_and_do_not_hide_valid_repositories() {
        let temp = tempfile::tempdir().unwrap();
        let b = init(temp.path(), "B", "main");
        let initial = get_workspace_git_status(temp.path()).await.unwrap();
        assert_eq!(initial.repositories.len(), 1);
        let fake = temp.path().join("fake");
        fs::create_dir_all(fake.join(".git")).unwrap();
        let fake_file = temp.path().join("fake-file");
        fs::create_dir(&fake_file).unwrap();
        fs::write(fake_file.join(".git"), "gitdir: missing\n").unwrap();
        let fake = fake.canonicalize().unwrap();
        let fake_file = fake_file.canonicalize().unwrap();
        expire(&temp.path().canonicalize().unwrap());
        let workspace = get_workspace_git_status(temp.path()).await.unwrap();
        assert_eq!(workspace.repositories.len(), 1);
        assert_eq!(workspace.repositories[0].root, b);
        assert!(workspace.errors.iter().any(|(path, _)| path == &fake));
        assert!(workspace.errors.iter().any(|(path, _)| path == &fake_file));
        assert!(format_workspace_git_status(temp.path(), &workspace).contains("Git errors 2"));
        let broken_scope = uncached(&fake, DiscoveryLimits::default()).await;
        assert!(!broken_scope.errors.is_empty());
    }

    #[tokio::test]
    async fn real_gitfile_is_validated_without_a_commit() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = tempfile::tempdir().unwrap();
        let linked = temp.path().join("linked");
        fs::create_dir(&linked).unwrap();
        git(
            &linked,
            [
                OsStr::new("init"),
                OsStr::new("--quiet"),
                OsStr::new("--initial-branch=main"),
                OsStr::new("--separate-git-dir"),
                metadata.path().join("git-data").as_os_str(),
            ],
        );
        assert!(linked.join(".git").is_file());
        let workspace = get_workspace_git_status(temp.path()).await.unwrap();
        assert!(workspace.errors.is_empty(), "{:?}", workspace.errors);
        assert_eq!(workspace.repositories.len(), 1);
        assert_eq!(
            workspace.repositories[0].root,
            linked.canonicalize().unwrap()
        );
        assert_eq!(
            format_workspace_git_status(temp.path(), &workspace),
            "linked:main"
        );
    }

    #[tokio::test]
    async fn containing_repository_is_first_and_siblings_are_out_of_scope() {
        let temp = tempfile::tempdir().unwrap();
        let parent = init(temp.path(), "parent", "main");
        let cwd = parent.join("scope");
        fs::create_dir(&cwd).unwrap();
        let nested = init(&cwd, "nested", "dev");
        let sibling = init(&parent, "sibling", "other");
        let workspace = get_workspace_git_status(&cwd).await.unwrap();
        assert_eq!(
            workspace
                .repositories
                .iter()
                .map(|repo| &repo.root)
                .collect::<Vec<_>>(),
            vec![&parent, &nested]
        );
        assert!(!workspace
            .repositories
            .iter()
            .any(|repo| repo.root == sibling));
        assert!(workspace.errors.is_empty(), "{:?}", workspace.errors);
    }

    #[tokio::test]
    async fn ignores_and_hard_exclusions_prune_repository_discovery() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join(".gitignore"), "git-ignored/\n").unwrap();
        fs::write(temp.path().join(".ignore"), "ignored/\n").unwrap();
        fs::write(temp.path().join(".starignore"), "star-ignored/\n").unwrap();
        for name in [
            "git-ignored",
            "ignored",
            "star-ignored",
            "node_modules",
            "target",
            ".star",
        ] {
            init(temp.path(), &format!("{name}/hidden"), "main");
        }
        let visible = init(temp.path(), "visible", "main");
        let workspace = get_workspace_git_status(temp.path()).await.unwrap();
        assert_eq!(workspace.repositories.len(), 1);
        assert_eq!(workspace.repositories[0].root, visible);
        assert!(!workspace.truncated);
        assert!(workspace.errors.is_empty(), "{:?}", workspace.errors);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_cannot_escape_the_scope_or_duplicate_repositories() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let external = init(outside.path(), "external", "other");
        let b = init(temp.path(), "B", "main");
        std::os::unix::fs::symlink(&external, temp.path().join("escape")).unwrap();
        std::os::unix::fs::symlink(&b, temp.path().join("alias")).unwrap();
        std::os::unix::fs::symlink(temp.path(), temp.path().join("loop")).unwrap();
        let workspace = get_workspace_git_status(temp.path()).await.unwrap();
        assert_eq!(workspace.repositories.len(), 1);
        assert_eq!(workspace.repositories[0].root, b);
        assert!(workspace.errors.is_empty(), "{:?}", workspace.errors);
        let alias_status = get_workspace_git_status(&temp.path().join("alias"))
            .await
            .unwrap();
        assert_eq!(alias_status.repositories.len(), 1);
        assert_eq!(
            format_workspace_git_status(&temp.path().join("alias"), &alias_status),
            "main"
        );
    }

    #[tokio::test]
    async fn limits_are_visible_and_repository_count_is_bounded() {
        let temp = tempfile::tempdir().unwrap();
        init(temp.path(), "B", "main");
        init(temp.path(), "C", "dev");
        let scope = temp.path().canonicalize().unwrap();
        let limited = uncached(
            &scope,
            DiscoveryLimits {
                repositories: 1,
                ..DiscoveryLimits::default()
            },
        )
        .await;
        assert_eq!(limited.repositories.len(), 1);
        assert!(limited.truncated);
        assert!(format_workspace_git_status(&scope, &limited).contains("Git truncated"));
        assert!(
            scan(
                &scope,
                DiscoveryLimits {
                    entries: 1,
                    ..DiscoveryLimits::default()
                }
            )
            .truncated
        );
        assert!(
            scan(
                &scope,
                DiscoveryLimits {
                    depth: 1,
                    ..DiscoveryLimits::default()
                }
            )
            .truncated
        );
        assert!(
            scan(
                &scope,
                DiscoveryLimits {
                    candidates: 1,
                    ..DiscoveryLimits::default()
                }
            )
            .truncated
        );
        let timed_out = scan_candidates(
            &scope,
            DiscoveryLimits::default(),
            Instant::now(),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(timed_out.truncated);
        let discovery = Discovery {
            roots: vec![scope.clone()],
            ..Discovery::default()
        };
        let expired = collect_status(discovery, Instant::now()).await;
        assert!(expired.repositories.is_empty());
        assert!(expired.truncated);
        assert_eq!(expired.errors.len(), 1);
    }

    #[test]
    fn ignored_entries_still_exhaust_raw_entry_budget() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join(".ignore"), "*.skip\n").unwrap();
        for index in 0..64 {
            fs::write(temp.path().join(format!("{index}.skip")), "").unwrap();
        }
        let candidates = scan(
            temp.path(),
            DiscoveryLimits {
                entries: 8,
                ..DiscoveryLimits::default()
            },
        );
        assert!(candidates.truncated);
        assert!(candidates.paths.is_empty());
        assert!(candidates.errors.is_empty(), "{:?}", candidates.errors);
    }

    #[tokio::test]
    async fn cancellation_and_expired_discovery_are_visible() {
        let temp = tempfile::tempdir().unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        drop(CancelWalk(cancelled.clone()));
        assert!(cancelled.load(Ordering::Relaxed));
        let candidates = scan_candidates(
            temp.path(),
            DiscoveryLimits::default(),
            Instant::now() + Duration::from_secs(5),
            cancelled,
        );
        assert!(candidates.truncated);
        assert!(candidates.paths.is_empty());
        let discovery = discover(temp.path(), DiscoveryLimits::default(), Instant::now()).await;
        assert!(discovery.truncated);
        assert!(discovery.roots.is_empty());
        assert_eq!(discovery.errors.len(), 1);
    }

    #[tokio::test]
    async fn cached_status_failure_does_not_hide_other_repositories() {
        let temp = tempfile::tempdir().unwrap();
        let b = init(temp.path(), "B", "main");
        let c = init(temp.path(), "C", "dev");
        assert_eq!(
            get_workspace_git_status(temp.path())
                .await
                .unwrap()
                .repositories
                .len(),
            2
        );
        // No .git manipulation is needed: remove only the empty working
        // directory by renaming the entire fixture outside the cached scope.
        let moved = tempfile::tempdir().unwrap();
        fs::rename(&c, moved.path().join("C")).unwrap();
        let workspace = get_workspace_git_status(temp.path()).await.unwrap();
        assert_eq!(workspace.repositories.len(), 1);
        assert_eq!(workspace.repositories[0].root, b);
        assert!(workspace.errors.iter().any(|(path, _)| path == &c));
        assert!(format_workspace_git_status(temp.path(), &workspace).contains("Git errors 1"));
    }

    #[tokio::test]
    async fn cached_child_never_falls_back_to_ancestor_repository() {
        let temp = tempfile::tempdir().unwrap();
        let parent = init(temp.path(), "parent", "main");
        let child = init(&parent, "B", "dev");
        assert_eq!(
            get_workspace_git_status(&parent)
                .await
                .unwrap()
                .repositories
                .len(),
            2
        );
        let moved = tempfile::tempdir().unwrap();
        fs::rename(&child, moved.path().join("B")).unwrap();
        fs::create_dir(&child).unwrap();
        let workspace = get_workspace_git_status(&parent).await.unwrap();
        assert_eq!(workspace.repositories.len(), 1);
        assert_eq!(workspace.repositories[0].root, parent);
        assert!(workspace
            .errors
            .iter()
            .any(|(path, reason)| path == &child && reason.contains("repository root changed")));
    }

    #[test]
    fn cache_is_lru_bounded_and_empty_results_expire() {
        let mut cache = DiscoveryCache::default();
        let now = Instant::now();
        for index in 0..CACHE_SCOPES {
            cache.insert(
                PathBuf::from(format!("scope-{index}")),
                Discovery::default(),
                now,
            );
        }
        assert!(cache.get(Path::new("scope-0"), now).is_some());
        cache.insert(PathBuf::from("extra"), Discovery::default(), now);
        assert_eq!(cache.0.len(), CACHE_SCOPES);
        assert!(cache.get(Path::new("scope-1"), now).is_none());
        assert!(cache.get(Path::new("scope-0"), now).is_some());
        assert!(cache
            .get(Path::new("scope-0"), now + DISCOVERY_TTL)
            .is_none());
    }

    #[test]
    fn format_preserves_legacy_flags_labels_and_visible_failures() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let status = GitStatus {
            branch: "main".into(),
            has_staged: true,
            has_modified: true,
            has_untracked: true,
        };
        let mut workspace = WorkspaceGitStatus {
            repositories: vec![RepositoryGitStatus {
                root: root.clone(),
                status,
            }],
            ..WorkspaceGitStatus::default()
        };
        assert_eq!(format_workspace_git_status(&root, &workspace), "main [+*?]");
        workspace.repositories[0].root = root.join("B");
        workspace.repositories[0].status.has_staged = false;
        workspace.repositories[0].status.has_untracked = false;
        assert_eq!(format_workspace_git_status(&root, &workspace), "B:main [*]");
        workspace.repositories.push(RepositoryGitStatus {
            root: root.join("C"),
            status: GitStatus {
                branch: "dev".into(),
                has_untracked: true,
                ..GitStatus::default()
            },
        });
        assert_eq!(
            format_workspace_git_status(&root, &workspace),
            "B:main [*] | C:dev [?]"
        );
        workspace.truncated = true;
        workspace
            .errors
            .push((root.join("broken"), "failed".into()));
        let rendered = format_workspace_git_status(&root, &workspace);
        assert!(rendered.contains("Git truncated"));
        assert!(rendered.contains("Git errors 1 (broken)"));
        workspace.repositories.clear();
        assert!(!format_workspace_git_status(&root, &workspace).is_empty());
    }
}

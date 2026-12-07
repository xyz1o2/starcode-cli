//! 按实际访问目录加载指令；不递归扫描，不把嵌套 Git 仓库当作边界。
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScopedInstructions {
    pub scope: PathBuf,
    /// 比较完整源内容、导入内容和缺失状态，不依赖 mtime/长度或截断后的正文。
    pub revision: String,
    pub content: String,
    /// 根规则/导入读失败时可以投递降级正文，但绝不能确认这次读取成功。
    pub retry_required: bool,
    pub has_sources: bool,
}

/// 逐个解析已有路径分量（含符号链接），不存在的尾部仍可用于 Write。
/// 不先折叠 `link/..`：这会与操作系统的实际访问路径不同。
fn access_path(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            other => {
                resolved.push(other.as_os_str());
                match std::fs::symlink_metadata(&resolved) {
                    Ok(_) => resolved = std::fs::canonicalize(&resolved).ok()?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
            }
        }
    }
    Some(resolved)
}

/// 返回 A 以下、目标目录以内的祖先链快照；A 与全局基线只参与 AGENTS 选择，绝不重读。
/// 所有候选每次都重新发现和读取，因此没有负缓存，也不会漏掉同长度修改/导入补建。
pub(crate) fn load_scoped_instructions(
    baseline: &Path,
    target: &Path,
    target_is_directory: bool,
) -> Vec<ScopedInstructions> {
    let Some(root) = access_path(baseline) else {
        return Vec::new();
    };
    let Some(target) = access_path(target) else {
        return Vec::new();
    };
    let directory = if target_is_directory {
        target.as_path()
    } else {
        target.parent().unwrap_or(&target)
    };
    if !directory.starts_with(&root) {
        return Vec::new();
    }
    let mut chain = directory
        .ancestors()
        .take_while(|dir| *dir != root)
        .map(Path::to_path_buf)
        .collect::<Vec<_>>();
    chain.reverse();
    // 与既有加载规则一致：可见祖先存在 CLAUDE 时不读 AGENTS。
    let include_agents = !directory.ancestors().any(|dir| {
        dir.join("CLAUDE.md").exists()
            || dir.join(".claude/CLAUDE.md").exists()
            || dir.join("CLAUDE.local.md").exists()
    });
    chain
        .into_iter()
        .map(|scope| {
            let files = collect_context_files_in_dir(&scope, include_agents);
            let mut reads = Vec::new();
            let mut fingerprints = Vec::new();
            let mut sections = Vec::new();
            let mut retry_required = false;
            for source in &files {
                match std::fs::read_to_string(source) {
                    Ok(raw) => {
                        reads.push((source.clone(), Some(raw.clone())));
                        let expanded = expand_imports_with_reads(
                            &raw,
                            source.parent().unwrap_or(&scope),
                            &mut HashSet::from([source.clone()]),
                            0,
                            &mut fingerprints,
                            &mut reads,
                        );
                        sections.push(format!(
                            "[source: {}]\n[scope: {} (this directory and descendants only)]\n{}",
                            source.display(), scope.display(), expanded.trim()
                        ));
                    }
                    Err(_) => {
                        retry_required = true;
                        reads.push((source.clone(), None));
                        sections.push(format!(
                            "[source: {}]\n[scope: {} (this directory and descendants only)]\nRule could not be read; it has NOT been loaded successfully. Retry reading before proceeding.",
                            source.display(), scope.display()
                        ));
                    }
                }
            }
            retry_required |= reads.iter().any(|(_, content)| content.is_none());
            let revision = crate::core::utils::paths::sha256_hex(
                serde_json::to_string(&(&files, &reads)).unwrap_or_default().as_bytes(),
            );
            let body = if files.is_empty() {
                format!("[source: previously delivered directory rules]\n[scope: {} (this directory and descendants only)]\nPreviously delivered rules in this scope are now absent; stop applying their previous contents.", scope.display())
            } else {
                sections.join("\n\n---\n\n")
            };
            ScopedInstructions {
                scope,
                revision,
                content: truncate_project_context(body, project_context_max_chars()),
                retry_required,
                has_sources: !files.is_empty(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_access_chain_through_independent_git_without_sibling_or_baseline() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("B/.git")).unwrap();
        std::fs::create_dir_all(root.join("B/deep")).unwrap();
        std::fs::create_dir_all(root.join("C/.git")).unwrap();
        std::fs::write(root.join("CLAUDE.md"), "BASELINE_NOT_RELOADED").unwrap();
        std::fs::write(root.join("B/CLAUDE.md"), "B_RULE").unwrap();
        std::fs::write(root.join("C/CLAUDE.md"), "SIBLING_NOT_LOADED").unwrap();
        let snapshots = load_scoped_instructions(root, &root.join("B/deep/new.rs"), false);
        assert_eq!(snapshots.len(), 2);
        let text = snapshots
            .iter()
            .map(|s| s.content.as_str())
            .collect::<String>();
        assert!(text.contains("B_RULE"));
        assert!(!text.contains("BASELINE_NOT_RELOADED"));
        assert!(!text.contains("SIBLING_NOT_LOADED"));
        assert!(text.contains("[source:"));
        assert!(text.contains("[scope:"));
        assert!(load_scoped_instructions(root, &root.join("../outside.rs"), false).is_empty());
    }

    #[test]
    fn detects_add_modify_delete_and_import_creation_without_metadata_cache() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join("B")).unwrap();
        let target = root.join("B/a.rs");
        let empty = load_scoped_instructions(root, &target, false).remove(0);
        std::fs::write(root.join("B/CLAUDE.md"), "AAAA\n@extra.md").unwrap();
        let added = load_scoped_instructions(root, &target, false).remove(0);
        assert_ne!(empty.revision, added.revision);
        assert!(added.retry_required);
        std::fs::write(root.join("B/extra.md"), "extra one").unwrap();
        let imported = load_scoped_instructions(root, &target, false).remove(0);
        assert_ne!(added.revision, imported.revision);
        assert!(!imported.retry_required);
        assert!(imported.content.contains("extra one"));
        std::fs::write(root.join("B/extra.md"), "extra two").unwrap();
        let changed = load_scoped_instructions(root, &target, false).remove(0);
        assert_ne!(imported.revision, changed.revision);
        std::fs::write(root.join("B/CLAUDE.md"), "BBBB\n@extra.md").unwrap();
        let same_length = load_scoped_instructions(root, &target, false).remove(0);
        assert_ne!(changed.revision, same_length.revision);
        std::fs::remove_file(root.join("B/CLAUDE.md")).unwrap();
        let deleted = load_scoped_instructions(root, &target, false).remove(0);
        assert_eq!(empty.revision, deleted.revision);
        assert!(!deleted.has_sources);
    }

    #[test]
    fn unreadable_rule_is_never_successfully_loaded() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("B/CLAUDE.md")).unwrap();
        let snapshots = load_scoped_instructions(temp.path(), &temp.path().join("B/a"), false);
        assert!(snapshots[0].retry_required);
        assert!(snapshots[0]
            .content
            .contains("NOT been loaded successfully"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_not_given_in_workspace_rules() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), temp.path().join("escape")).unwrap();
        assert!(
            load_scoped_instructions(temp.path(), &temp.path().join("escape/new/file"), false)
                .is_empty()
        );
        std::fs::create_dir_all(temp.path().join("B/deep")).unwrap();
        std::fs::write(temp.path().join("B/CLAUDE.md"), "INSIDE").unwrap();
        std::os::unix::fs::symlink(temp.path().join("B"), temp.path().join("alias")).unwrap();
        let snapshots =
            load_scoped_instructions(temp.path(), &temp.path().join("alias/deep/new"), false);
        assert!(snapshots[0].content.contains("INSIDE"));
        assert!(
            load_scoped_instructions(temp.path(), &temp.path().join("escape/../new"), false)
                .is_empty()
        );
    }
}

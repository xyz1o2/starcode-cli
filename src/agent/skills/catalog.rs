/// 只读技能目录：按根目录优先级发现定义，以文件系统名称作为调用 ID。
/// 同步入口供工具构造使用，异步入口把相同扫描放到阻塞线程，避免阻塞 UI runtime。
/// 不执行正文中的 shell 或 Git；不可读的目录、条目和文件按缺失处理。
use super::loader::{SkillDefinition, SkillLoader};
use crate::core::config::storage::Storage;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// 异步发现技能，所有路径解析和文件读取均在阻塞线程执行。
pub async fn discover_skills(project_root: &Path) -> Vec<SkillDefinition> {
    let project_root = project_root.to_path_buf();
    tokio::task::spawn_blocking(move || discover_skills_sync(&project_root))
        .await
        .unwrap_or_default()
}

/// 同步发现技能，不创建 runtime，也不执行技能内容。
pub fn discover_skills_sync(project_root: &Path) -> Vec<SkillDefinition> {
    let storage = Storage::new(project_root.to_path_buf());
    discover_from_roots(&storage.skill_roots())
}

/// 根目录顺序决定覆盖关系；目录内按路径排序，结果按调用 ID 排序。
/// disabled 仍占用 ID，调用开关留给消费者筛选，不能让低优先级定义复活。
fn discover_from_roots(roots: &[PathBuf]) -> Vec<SkillDefinition> {
    let mut seen = HashSet::new();
    let mut skills = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            let Some((id, file)) = skill_file(&path) else {
                continue;
            };
            if seen.contains(&id) {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&file) else {
                continue;
            };
            let (metadata, body) = SkillLoader::parse_frontmatter(&content);
            // 不能调用会提前过滤 disabled 的 parse_skill_definition。
            seen.insert(id.clone());
            if metadata.disabled {
                continue;
            }
            skills.push(SkillDefinition {
                name: id,
                description: metadata.description.clone(),
                location: file.to_string_lossy().into_owned(),
                body,
                disabled: metadata.disabled,
                version: metadata.version.clone(),
                metadata,
            });
        }
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

/// 只识别直接子目录的 SKILL.md 与根目录下的 *.skill.md，不递归扫描。
fn skill_file(path: &Path) -> Option<(String, PathBuf)> {
    let name = path.file_name()?.to_str()?;
    let (id, file) = if path.is_dir() {
        (name, path.join("SKILL.md"))
    } else if path.is_file() {
        (name.strip_suffix(".skill.md")?, path.to_path_buf())
    } else {
        return None;
    };
    if id.is_empty() {
        return None;
    }
    Some((id.to_owned(), file))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(root: &Path, relative: &str, content: &str) -> PathBuf {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().expect("skill parent")).expect("create fixture root");
        std::fs::write(&file, content).expect("write fixture skill");
        file
    }

    fn ids(skills: &[SkillDefinition]) -> Vec<&str> {
        skills.iter().map(|skill| skill.name.as_str()).collect()
    }

    #[test]
    fn root_priority_is_first_id_wins_and_results_are_sorted() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        let roots: Vec<_> = (0..5)
            .map(|index| fixture.path().join(index.to_string()))
            .collect();
        for (index, root) in roots.iter().enumerate() {
            for winner in 0..=index {
                write_skill(
                    root,
                    &format!("id-{winner}/SKILL.md"),
                    &format!("---\nname: Display {index}\n---\nroot {index}"),
                );
            }
        }
        write_skill(&roots[0], "z-last/SKILL.md", "last");
        write_skill(&roots[4], "a-first/SKILL.md", "first");

        let skills = discover_from_roots(&roots);
        assert_eq!(
            ids(&skills),
            ["a-first", "id-0", "id-1", "id-2", "id-3", "id-4", "z-last"]
        );
        for index in 0..roots.len() {
            let skill = &skills[index + 1];
            assert_eq!(skill.body, format!("root {index}"));
            assert_eq!(skill.metadata.name, format!("Display {index}"));
        }
        assert_eq!(
            serde_json::to_value(&skills).expect("serialize catalog"),
            serde_json::to_value(discover_from_roots(&roots)).expect("serialize repeated catalog")
        );
    }

    #[test]
    fn disabled_definition_shadows_lower_roots_before_filtering() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        let high = fixture.path().join("high");
        let low = fixture.path().join("low");
        write_skill(&high, "hidden/SKILL.md", "---\ndisabled: true\n---\nhidden");
        write_skill(
            &low,
            "hidden.skill.md",
            "---\nname: Different display\n---\nlow",
        );
        write_skill(&low, "visible/SKILL.md", "visible");

        assert_eq!(ids(&discover_from_roots(&[high, low])), ["visible"]);
    }

    #[test]
    fn unnamed_skills_use_directory_id_without_rewriting_metadata() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        let file = write_skill(
            fixture.path(),
            "no-name/SKILL.md",
            "---\ndescription: No name needed\nversion: 2\n---\nbody",
        );
        let skills = discover_from_roots(&[fixture.path().to_path_buf()]);
        let skill = &skills[0];
        assert_eq!(skill.name, "no-name");
        assert!(skill.metadata.name.is_empty());
        assert_eq!(skill.description, "No name needed");
        assert_eq!(skill.version.as_deref(), Some("2"));
        assert_eq!(Path::new(&skill.location), file.as_path());
        assert_eq!(skill.body, "body");
    }

    #[test]
    fn display_names_neither_replace_ids_nor_deduplicate_different_ids() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        for id in ["second", "first"] {
            write_skill(
                fixture.path(),
                &format!("{id}/SKILL.md"),
                "---\nname: Shared Display Name\n---\nbody",
            );
        }
        let skills = discover_from_roots(&[fixture.path().to_path_buf()]);
        assert_eq!(ids(&skills), ["first", "second"]);
        assert!(skills
            .iter()
            .all(|s| s.metadata.name == "Shared Display Name"));
    }

    #[test]
    fn flat_files_strip_only_the_complete_skill_suffix() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        write_skill(fixture.path(), "flat.skill.md", "flat body");
        write_skill(fixture.path(), "release.v2.skill.md", "versioned body");
        write_skill(fixture.path(), "keep.skill.skill.md", "suffix body");
        write_skill(fixture.path(), ".skill.md", "empty id");
        write_skill(fixture.path(), "SKILL.md", "root file is not a skill");
        write_skill(fixture.path(), "ignored.md", "ignored");
        write_skill(fixture.path(), "nested/deeper/SKILL.md", "not recursive");

        let skills = discover_from_roots(&[fixture.path().to_path_buf()]);
        assert_eq!(ids(&skills), ["flat", "keep.skill", "release.v2"]);
        assert!(skills.iter().all(|s| s.metadata.name.is_empty()));
    }

    #[test]
    fn same_root_duplicate_id_has_a_stable_winner_even_when_disabled() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        write_skill(fixture.path(), "same.skill.md", "flat");
        write_skill(fixture.path(), "same/SKILL.md", "directory");
        let roots = [fixture.path().to_path_buf()];
        let skills = discover_from_roots(&roots);
        assert_eq!(ids(&skills), ["same"]);
        assert_eq!(skills[0].body, "directory");

        write_skill(
            fixture.path(),
            "same/SKILL.md",
            "---\ndisabled: true\n---\noff",
        );
        assert!(discover_from_roots(&roots).is_empty());
    }

    #[test]
    fn invocation_flags_are_preserved_without_filtering_or_fallback() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        let high = fixture.path().join("high");
        let low = fixture.path().join("low");
        for (id, flags, model, user) in [
            ("default", "", true, true),
            ("manual", "disable-model-invocation: true", false, true),
            ("model-only", "user-invocable: false", true, false),
            (
                "neither",
                "disable-model-invocation: true\nuser-invocable: false",
                false,
                false,
            ),
        ] {
            write_skill(
                &high,
                &format!("{id}/SKILL.md"),
                &format!("---\n{flags}\n---\nhigh"),
            );
            write_skill(&low, &format!("{id}/SKILL.md"), "low");
            let skills = discover_from_roots(&[high.clone(), low.clone()]);
            let skill = skills.iter().find(|skill| skill.name == id).expect("skill");
            assert_eq!(skill.metadata.model_may_invoke(), model);
            assert_eq!(skill.metadata.user_may_invoke(), user);
            assert_eq!(skill.body, "high");
        }
        assert_eq!(discover_from_roots(&[high, low]).len(), 4);
    }

    #[test]
    fn missing_roots_and_unreadable_skill_files_are_skipped() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        let root = fixture.path().join("skills");
        let bad = write_skill(&root, "invalid/SKILL.md", "placeholder");
        std::fs::write(bad, [0xff, 0xfe]).expect("write non-UTF-8 fixture");
        write_skill(&root, "valid/SKILL.md", "valid");
        assert_eq!(
            ids(&discover_from_roots(&[
                fixture.path().join("missing"),
                root
            ])),
            ["valid"]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blocking_scan_matches_sync_and_leaves_shell_templates_untouched() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        let marker = fixture.path().join("must-not-exist");
        let body = format!("before !(touch '{}') after $ARGUMENTS", marker.display());
        write_skill(fixture.path(), "readonly/SKILL.md", &body);
        let roots = vec![fixture.path().to_path_buf()];
        let expected = discover_from_roots(&roots);
        let actual = tokio::task::spawn_blocking(move || discover_from_roots(&roots))
            .await
            .expect("blocking scan");
        assert_eq!(
            serde_json::to_value(expected).expect("serialize sync catalog"),
            serde_json::to_value(&actual).expect("serialize blocking catalog")
        );
        assert_eq!(actual[0].body, body);
        assert!(!marker.exists());
    }
}

use crate::commands::execution::{CommandContext, CommandResult};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Serialize, Deserialize)]
struct SkillReloadSnapshot {
    #[serde(default)]
    skills: Vec<String>,
}

fn diff_skill_names(
    previous: &BTreeSet<String>,
    current: &BTreeSet<String>,
) -> (Vec<String>, Vec<String>) {
    let added = current.difference(previous).cloned().collect();
    let removed = previous.difference(current).cloned().collect();
    (added, removed)
}

#[cfg(test)]
async fn skill_names_in_project(cwd: &Path) -> BTreeSet<String> {
    crate::agent::skills::catalog::discover_skills(cwd)
        .await
        .into_iter()
        .map(|skill| skill.name)
        .collect()
}

/// 分类只用于展示；实际扫描和同名覆盖完全交给共享目录。
fn skill_scope(
    skill: &crate::agent::skills::loader::SkillDefinition,
    roots: &[PathBuf; 3],
) -> usize {
    roots
        .iter()
        .position(|root| Path::new(&skill.location).starts_with(root))
        .unwrap_or(3)
}

fn skill_display_name(skill: &crate::agent::skills::loader::SkillDefinition) -> &str {
    if skill.metadata.name.is_empty() {
        &skill.name
    } else {
        &skill.metadata.name
    }
}

fn reload_snapshot_path(star_dir: &Path) -> PathBuf {
    star_dir.join("skills-reload.json")
}

async fn read_reload_snapshot(path: &Path) -> Option<SkillReloadSnapshot> {
    let contents = tokio::fs::read_to_string(path).await.ok()?;
    serde_json::from_str(&contents).ok()
}

async fn write_reload_snapshot(
    path: &Path,
    skills: &BTreeSet<String>,
) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let snapshot = SkillReloadSnapshot {
        skills: skills.iter().cloned().collect(),
    };
    let json = serde_json::to_string_pretty(&snapshot)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    tokio::fs::write(path, json).await
}

/// `/reload-skills` 与 `/skills reload` 使用共享目录重扫，并报告相对上次的增删。
pub async fn reload(ctx: CommandContext<'_>, _args: Vec<String>) -> CommandResult {
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let storage = crate::core::config::storage::Storage::new(cwd.clone());
    let roots = [
        storage.project_skills_dir(),
        crate::core::config::storage::Storage::user_skills_dir(),
        storage.extensions_skills_dir(),
    ];
    let skills = crate::agent::skills::catalog::discover_skills(&cwd).await;
    let mut counts = [0usize; 4];
    for skill in &skills {
        counts[skill_scope(skill, &roots)] += 1;
    }
    let current: BTreeSet<String> = skills.into_iter().map(|skill| skill.name).collect();
    let [project_count, user_count, extension_count, other_count] = counts;

    let snapshot_path = reload_snapshot_path(&storage.star_dir());
    let previous = read_reload_snapshot(&snapshot_path).await;
    let (added, removed) = previous
        .as_ref()
        .map(|snapshot| {
            let previous_names: BTreeSet<String> = snapshot.skills.iter().cloned().collect();
            diff_skill_names(&previous_names, &current)
        })
        .unwrap_or_default();
    let baseline = previous.is_none();
    let write_error = write_reload_snapshot(&snapshot_path, &current)
        .await
        .err()
        .map(|error| error.to_string());

    let mut out = String::from("## Skills reloaded\n\n");
    if baseline {
        out.push_str("- Baseline recorded for the next `/reload-skills` diff.\n");
    } else {
        out.push_str(&format!(
            "- Added since last reload: {}\n- Removed since last reload: {}\n",
            added.len(),
            removed.len()
        ));
    }
    out.push_str(&format!(
        "- Available: {} (project {}, user {}, extension {})\n",
        current.len(),
        project_count,
        user_count,
        extension_count
    ));

    if other_count > 0 {
        out.push_str(
            &crate::core::i18n::t1("cmd.skills.reload_other")
                .replace("{count}", &other_count.to_string()),
        );
    }

    if !added.is_empty() {
        out.push_str("\n**Added**\n");
        for name in &added {
            out.push_str(&format!("- `{}`\n", name));
        }
    }
    if !removed.is_empty() {
        out.push_str("\n**Removed**\n");
        for name in &removed {
            out.push_str(&format!("- `{}`\n", name));
        }
    }

    if current.is_empty() {
        out.push_str(
            "\nNo skills found. Create one with `/skills new <name>` or place a `SKILL.md` under `.star/skills/<name>/`.",
        );
    } else {
        out.push_str("\n**Available skills**\n");
        for name in current.iter().take(100) {
            out.push_str(&format!("- `{}`\n", name));
        }
        if current.len() > 100 {
            out.push_str(&format!("- … and {} more\n", current.len() - 100));
        }
        out.push_str(
            "\nSkill discovery reads disk directly; `/skills list` and `/skills show` reflect this scan.",
        );
    }

    if let Some(error) = write_error {
        out.push_str(&format!(
            "\n\n⚠ Could not persist the reload snapshot: {}",
            error
        ));
    }

    ctx.state
        .chat_history
        .push(crate::types::ChatEntry::assistant(out).with_streaming(false));
    Ok(())
}

#[derive(Subcommand)]
pub enum SkillsCommand {
    /// List all custom skills (project + user)
    List,
    /// 重新扫描技能并报告增删。
    #[command(about = crate::core::i18n::t1("cmd.skills.reload_help"))]
    Reload,
    /// Show a skill's content and metadata
    #[command(arg_required_else_help = true)]
    Show {
        /// Skill name
        name: String,
    },
    /// Create a new custom skill
    #[command(arg_required_else_help = true)]
    New {
        /// Skill name (used as directory name and default skill name)
        name: String,
        /// Short description for the skill
        #[arg(short, long)]
        description: Option<String>,
        /// Create in user skill directory (~/.star/skills) instead of project
        #[arg(long)]
        user: bool,
    },
    /// Delete a custom skill
    #[command(arg_required_else_help = true)]
    Delete {
        /// Skill name
        name: String,
        /// Delete from user directory instead of project
        #[arg(long)]
        user: bool,
    },
    /// List available built-in sub-agents and custom agents
    Agents,
}

pub async fn execute_skills_command(ctx: CommandContext<'_>, cmd: SkillsCommand) -> CommandResult {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let storage = crate::core::config::storage::Storage::new(cwd.clone());
    let project_skills_dir = storage.project_skills_dir();
    let user_skills_dir = crate::core::config::storage::Storage::user_skills_dir();
    // 扩展安装的 skill（marketplace）—— 与 agent 侧用同一套根目录。
    let extension_skills_dir = storage.extensions_skills_dir();

    match cmd {
        SkillsCommand::Reload => reload(ctx, Vec::new()).await,
        SkillsCommand::List => {
            let mut skills = crate::agent::skills::catalog::discover_skills(&cwd).await;
            skills.sort_by(|a, b| a.name.cmp(&b.name));

            if skills.is_empty() {
                ctx.state.chat_history.push(
                    crate::types::ChatEntry::assistant(
                        "No custom skills found.\n\nCreate one with `/skills new <name>` or place a `SKILL.md` under `.star/skills/<name>/`.".to_string()
                    ).with_streaming(false),
                );
                return Ok(());
            }

            let mut lines = vec!["# Custom Skills\n".to_string()];

            let roots = [project_skills_dir, user_skills_dir, extension_skills_dir];
            let headings = [
                "## Project Skills\n".to_string(),
                "## User Skills\n".to_string(),
                "## Extension Skills\n".to_string(),
                crate::core::i18n::t1("cmd.skills.other_heading"),
            ];
            for (scope, heading) in headings.into_iter().enumerate() {
                let group: Vec<_> = skills
                    .iter()
                    .filter(|skill| skill_scope(skill, &roots) == scope)
                    .collect();
                if group.is_empty() {
                    continue;
                }
                lines.push(String::new());
                lines.push(heading);
                for s in group {
                    let desc = if s.description.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", s.description)
                    };
                    let ver = s
                        .version
                        .as_deref()
                        .map(|v| format!(" `v{}`", v))
                        .unwrap_or_default();
                    lines.push(format!("- **{}**{}{}", skill_display_name(s), ver, desc));
                    lines.push(
                        crate::core::i18n::t1("cmd.skills.invocation_id")
                            .replace("{name}", &s.name),
                    );
                    lines.push(format!("  - location: `{}`", s.location));
                }
            }

            ctx.state
                .chat_history
                .push(crate::types::ChatEntry::assistant(lines.join("\n")).with_streaming(false));
            Ok(())
        }

        SkillsCommand::Show { name } => {
            let skill = crate::agent::skills::catalog::discover_skills(&cwd)
                .await
                .into_iter()
                .find(|skill| skill.name == name);

            let msg = match skill {
                None => format!(
                    "⚠️ Skill `{}` not found.\n\nUse `/skills list` to see available skills.",
                    name
                ),
                Some(s) => {
                    let mut lines = vec![format!("# Skill: `{}`\n", s.name)];
                    if skill_display_name(&s) != s.name {
                        lines.push(
                            crate::core::i18n::t1("cmd.skills.display_name")
                                .replace("{name}", skill_display_name(&s)),
                        );
                    }
                    if !s.description.is_empty() {
                        lines.push(format!("**Description:** {}\n", s.description));
                    }
                    if let Some(ver) = s.version.as_deref() {
                        lines.push(format!("**Version:** {}\n", ver));
                    }
                    lines.push(format!("**Location:** `{}`\n", s.location));
                    lines.push("---\n".to_string());
                    lines.push(s.body.clone());
                    lines.join("\n")
                }
            };

            ctx.state
                .chat_history
                .push(crate::types::ChatEntry::assistant(msg).with_streaming(false));
            Ok(())
        }

        SkillsCommand::New {
            name,
            description,
            user,
        } => {
            let safe_name = slugify(&name);
            if safe_name.is_empty() {
                return Err("invalid skill name".to_string());
            }

            let base_dir = if user {
                user_skills_dir.clone()
            } else {
                project_skills_dir.clone()
            };

            let skill_dir = base_dir.join(&safe_name);
            let skill_file = skill_dir.join("SKILL.md");

            if skill_file.exists() {
                return Err(format!(
                    "skill `{}` already exists at {}",
                    safe_name,
                    skill_file.display()
                ));
            }

            tokio::fs::create_dir_all(&skill_dir)
                .await
                .map_err(|e| format!("failed to create skill directory: {}", e))?;

            let desc_str = description
                .as_deref()
                .unwrap_or("Describe what this skill does");
            let content = format!(
                "---\nname: {}\ndescription: {}\nversion: 1.0.0\n---\n\nDescribe the steps or instructions for this skill here.\n\nExample:\n\n1. First step...\n2. Second step...\n",
                safe_name, desc_str
            );

            tokio::fs::write(&skill_file, &content)
                .await
                .map_err(|e| format!("failed to write skill file: {}", e))?;

            let scope = if user { "user" } else { "project" };
            let msg = format!(
                "✅ Created skill `{}`\n\n- scope: {}\n- location: `{}`\n\nEdit the file to add instructions, then invoke with `skill(\"{}\")` or ask the agent to use it.",
                safe_name,
                scope,
                skill_file.display(),
                safe_name
            );

            ctx.state
                .chat_history
                .push(crate::types::ChatEntry::assistant(msg).with_streaming(false));
            Ok(())
        }

        SkillsCommand::Delete { name, user } => {
            let base_dir = if user {
                user_skills_dir.clone()
            } else {
                project_skills_dir.clone()
            };

            let skill_dir = base_dir.join(&name);
            let skill_file_in_dir = skill_dir.join("SKILL.md");
            let skill_file_flat = base_dir.join(format!("{}.skill.md", name));

            if skill_file_in_dir.exists() || skill_dir.exists() {
                if skill_dir.exists() {
                    tokio::fs::remove_dir_all(&skill_dir)
                        .await
                        .map_err(|e| format!("failed to remove skill directory: {}", e))?;
                }
                ctx.state.chat_history.push(
                    crate::types::ChatEntry::assistant(format!(
                        "✅ Deleted skill `{}` (removed `{}`)",
                        name,
                        skill_dir.display()
                    ))
                    .with_streaming(false),
                );
            } else if skill_file_flat.exists() {
                tokio::fs::remove_file(&skill_file_flat)
                    .await
                    .map_err(|e| format!("failed to remove skill file: {}", e))?;
                ctx.state.chat_history.push(
                    crate::types::ChatEntry::assistant(format!(
                        "✅ Deleted skill `{}` (removed `{}`)",
                        name,
                        skill_file_flat.display()
                    ))
                    .with_streaming(false),
                );
            } else {
                ctx.state.chat_history.push(
                    crate::types::ChatEntry::assistant(format!(
                        "⚠️ Skill `{}` not found in {} skills directory.\n\nUse `/skills list` to see available skills.",
                        name,
                        if user { "user" } else { "project" }
                    ))
                    .with_streaming(false),
                );
            }
            Ok(())
        }

        SkillsCommand::Agents => {
            let builtin = vec![
                (
                    "analyzer",
                    "Analyzes code structure, architecture, and patterns",
                ),
                ("editor", "Makes targeted code edits and refactors"),
                (
                    "Grep",
                    "Searches for code, symbols, and content across the project",
                ),
                (
                    "navigator",
                    "Navigates complex codebases to understand structure and flow",
                ),
                (
                    "auto_fix",
                    "Automatically diagnoses and fixes common code issues",
                ),
            ];

            let custom_defs = crate::agent::skills::custom::load_custom_subagent_definitions(&cwd);

            let mut lines = vec!["# Available Skills / Sub-Agents\n".to_string()];

            lines.push("## Built-in Sub-Agents\n".to_string());
            for (id, desc) in &builtin {
                lines.push(format!("- **{}** — {}", id, desc));
            }

            if !custom_defs.is_empty() {
                lines.push(String::new());
                lines.push("## Custom Sub-Agents\n".to_string());
                for def in &custom_defs {
                    let desc = if def.description.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", def.description)
                    };
                    let aliases = if def.aliases.is_empty() {
                        String::new()
                    } else {
                        format!(" _(aliases: {})_", def.aliases.join(", "))
                    };
                    lines.push(format!("- **{}**{}{}", def.id, desc, aliases));
                    lines.push(format!("  - source: `{}`", def.source_path.display()));
                }
            }

            lines.push(String::new());
            lines.push("**Usage:** ask the agent to use a skill, e.g. _\"use the analyzer skill to audit src/auth.rs\"_".to_string());

            ctx.state
                .chat_history
                .push(crate::types::ChatEntry::assistant(lines.join("\n")).with_streaming(false));
            Ok(())
        }
    }
}

pub(crate) fn slugify(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else if c == ' ' {
                '-'
            } else {
                '\0'
            }
        })
        .filter(|&c| c != '\0')
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "starcode-skills-{}-{}-{}",
            label,
            std::process::id(),
            nonce
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn write_skill(root: &Path, name: &str, description: &str) {
        let dir = root.join(name);
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(
            dir.join("SKILL.md"),
            format!(
                "---\nname: {}\ndescription: {}\n---\n\nDo the {} task.\n",
                name, description, name
            ),
        )
        .await
        .unwrap();
    }

    #[test]
    fn reload_diff_is_sorted_and_exact() {
        let previous: BTreeSet<String> = ["alpha", "beta", "old"]
            .into_iter()
            .map(String::from)
            .collect();
        let current: BTreeSet<String> = ["alpha", "beta", "new"]
            .into_iter()
            .map(String::from)
            .collect();

        let (added, removed) = diff_skill_names(&previous, &current);
        assert_eq!(added, vec!["new".to_string()]);
        assert_eq!(removed, vec!["old".to_string()]);
        assert!(diff_skill_names(&current, &current).0.is_empty());
    }

    #[tokio::test]
    async fn reload_scan_detects_real_added_and_removed_skills() {
        let root = unique_temp_dir("scan");
        let skills_dir =
            crate::core::config::storage::Storage::new(root.clone()).project_skills_dir();
        write_skill(&skills_dir, "fixture-reload-alpha", "Alpha skill").await;
        let first: BTreeSet<_> = skill_names_in_project(&root)
            .await
            .into_iter()
            .filter(|name| name.starts_with("fixture-reload-"))
            .collect();
        assert_eq!(
            first,
            ["fixture-reload-alpha".to_string()].into_iter().collect()
        );

        tokio::fs::remove_dir_all(skills_dir.join("fixture-reload-alpha"))
            .await
            .unwrap();
        write_skill(&skills_dir, "fixture-reload-beta", "Beta skill").await;
        let second: BTreeSet<_> = skill_names_in_project(&root)
            .await
            .into_iter()
            .filter(|name| name.starts_with("fixture-reload-"))
            .collect();
        assert_eq!(
            second,
            ["fixture-reload-beta".to_string()].into_iter().collect()
        );

        let (added, removed) = diff_skill_names(&first, &second);
        assert_eq!(added, vec!["fixture-reload-beta".to_string()]);
        assert_eq!(removed, vec!["fixture-reload-alpha".to_string()]);

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[test]
    fn reload_snapshot_lives_under_project_star_dir() {
        let star = Path::new("C:/work/project/.star");
        assert_eq!(
            reload_snapshot_path(star),
            star.join("skills-reload.json"),
            "the diff baseline must stay project-scoped"
        );
    }

    #[tokio::test]
    async fn reload_snapshot_round_trips_for_the_next_diff() {
        let root = unique_temp_dir("snapshot");
        let path = reload_snapshot_path(&root);
        let skills: BTreeSet<String> = ["alpha", "beta"].into_iter().map(String::from).collect();

        write_reload_snapshot(&path, &skills).await.unwrap();
        let snapshot = read_reload_snapshot(&path).await.unwrap();
        let stored: BTreeSet<String> = snapshot.skills.into_iter().collect();
        assert_eq!(stored, skills);

        tokio::fs::write(&path, "{not json").await.unwrap();
        assert!(
            read_reload_snapshot(&path).await.is_none(),
            "a corrupt baseline must fall back to a fresh baseline, not fail the command"
        );

        let _ = tokio::fs::remove_dir_all(&root).await;
    }
}

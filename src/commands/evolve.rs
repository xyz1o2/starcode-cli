//! `/evolve`：查看 Runtime Journal 诊断、提交候选、应用与单步回滚 playbook。
//!
//! 命令只做本地只读诊断和受控 `EvolutionStore` 操作；不调用模型，也不修改
//! 源码、配置、权限、预算、评测集或审计日志。所有输出作为本地命令结果写入
//! 聊天记录，不进入模型上下文。
mod args;
mod render;

use self::args::{parse_propose_args, parse_reject_args, usage_error};
use self::render::{render_candidates, render_diagnose, render_status};
use crate::commands::execution::{CommandContext, CommandResult};
use crate::core::evolution::gate::{
    self, eval_timeout_secs_from_env, render_record, EvalRunner, ProcessEvalRunner,
};
use crate::core::evolution::monitor::{self, render_report as render_monitor_report};
use crate::core::evolution::{CandidateStatus, EvolutionStore};
use crate::core::i18n;
use crate::core::observability::diagnostics::diagnose;
use crate::types::ChatEntry;
use std::path::PathBuf;

pub async fn run(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let mut ctx = ctx;
    let subcommand = args.first().map(String::as_str).unwrap_or("status");
    match subcommand {
        "-h" | "--help" | "help" => {
            push_local_result(&mut ctx, args::usage());
            Ok(())
        }
        "status" => {
            let store = current_store();
            let root = store.project_root().to_path_buf();
            let content = render_status(&root, &store)?;
            push_local_result(&mut ctx, content);
            Ok(())
        }
        "diagnose" => {
            let store = current_store();
            let root = store.project_root().to_path_buf();
            let report = diagnose(&root);
            let content = render_diagnose(&root, &report);
            push_local_result(&mut ctx, content);
            Ok(())
        }
        "list" => {
            let store = current_store();
            let content = render_candidates(&store)?;
            push_local_result(&mut ctx, content);
            Ok(())
        }
        "propose" => {
            let (guidance, reason) = parse_propose_args(&args[1..])?;
            let store = current_store();
            let root = store.project_root().to_path_buf();
            let report = diagnose(&root);
            let candidate = store.propose_with_report(&guidance, &reason, &report)?;
            let content = message(
                "cmd.evolve.propose.success",
                &[
                    ("id", candidate.id.clone()),
                    ("guidance", candidate.guidance.clone()),
                    ("evidence", candidate.evidence.join(", ")),
                ],
            );
            push_local_result(&mut ctx, content);
            Ok(())
        }
        "apply" => {
            let candidate_id = args
                .get(1)
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| usage_error("cmd.evolve.apply.usage"))?;
            let store = current_store();
            let outcome = store.apply(candidate_id)?;
            let content = message(
                "cmd.evolve.apply.success",
                &[
                    ("id", candidate_id.to_string()),
                    ("from", outcome.from_version.to_string()),
                    ("to", outcome.to_version.to_string()),
                    ("rules", outcome.playbook.rules.len().to_string()),
                    (
                        "snapshot",
                        store
                            .snapshot_path(outcome.to_version)
                            .display()
                            .to_string(),
                    ),
                    ("changelog", store.changelog_path().display().to_string()),
                ],
            );
            push_local_result(&mut ctx, content);
            Ok(())
        }
        "rollback" => {
            let store = current_store();
            let outcome = store.rollback()?;
            let content = message(
                "cmd.evolve.rollback.success",
                &[
                    ("from", outcome.from_version.to_string()),
                    ("to", outcome.to_version.to_string()),
                    ("rules", outcome.playbook.rules.len().to_string()),
                    ("summary", outcome.changelog.summary),
                    (
                        "snapshot",
                        store
                            .snapshot_path(outcome.to_version)
                            .display()
                            .to_string(),
                    ),
                ],
            );
            push_local_result(&mut ctx, content);
            Ok(())
        }
        "reflect" => {
            let store = current_store();
            let created = store.reflect()?;
            if created.is_empty() {
                push_local_result(&mut ctx, i18n::t1("cmd.evolve.reflect.none"));
                return Ok(());
            }
            let mut content = message(
                "cmd.evolve.reflect.created",
                &[("count", created.len().to_string())],
            );
            for candidate in &created {
                content.push_str(&message(
                    "cmd.evolve.reflect.item",
                    &[
                        ("id", candidate.id.clone()),
                        ("count", candidate.evidence.len().to_string()),
                        ("guidance", candidate.guidance.clone()),
                    ],
                ));
            }
            content.push_str(&i18n::t1("cmd.evolve.reflect.review"));
            push_local_result(&mut ctx, content);
            Ok(())
        }
        "reject" => {
            let (candidate_id, reason) = parse_reject_args(&args[1..])?;
            let store = current_store();
            let candidate = store.reject(&candidate_id, &reason)?;
            push_local_result(
                &mut ctx,
                message(
                    "cmd.evolve.reject.success",
                    &[
                        ("id", candidate.id),
                        ("reason", candidate.rejection_reason.unwrap_or_default()),
                    ],
                ),
            );
            Ok(())
        }
        "eval" => {
            let candidate_id = args
                .get(1)
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| usage_error("cmd.evolve.eval.usage"))?;
            let store = current_store();
            let root = store.project_root().to_path_buf();
            let Some(manifest) = store.load_manifest()? else {
                push_local_result(&mut ctx, i18n::t1("cmd.evolve.eval.no_manifest"));
                return Ok(());
            };
            let candidate = store.load_candidate(candidate_id)?;
            if candidate.status != CandidateStatus::Proposed {
                push_local_result(
                    &mut ctx,
                    message(
                        "cmd.evolve.eval.not_proposed",
                        &[("id", candidate_id.to_string())],
                    ),
                );
                return Ok(());
            }
            let baseline_rules = store.current_rules()?;
            let runner = ProcessEvalRunner::new(None, eval_timeout_secs_from_env());
            let baseline = runner.run(&manifest, None, &baseline_rules, &root).await?;
            let evaluated = runner
                .run(&manifest, Some(&candidate.guidance), &baseline_rules, &root)
                .await?;
            let gates = gate::decide(&manifest, &baseline, &evaluated);
            let record = gate::build_record(&manifest, &baseline, &evaluated, gates, "process");
            let stored = store.record_evaluation(&candidate.id, record)?;
            let Some(record_rendered) = stored.evaluation.clone() else {
                push_local_result(&mut ctx, i18n::t1("cmd.evolve.eval.not_persisted"));
                return Ok(());
            };
            let content = format!(
                "{}{}",
                render_record(&record_rendered, Some(&manifest)),
                if record_rendered.gates.passed {
                    message("cmd.evolve.eval.pass", &[("id", candidate.id.clone())])
                } else {
                    i18n::t1("cmd.evolve.eval.fail")
                }
            );
            push_local_result(&mut ctx, content);
            Ok(())
        }
        "monitor" => {
            let store = current_store();
            let mut config = monitor::MonitorConfig::from_env();
            let mut check = false;
            let mut version = None;
            let mut index = 1;
            while index < args.len() {
                let arg = args[index].trim();
                match arg {
                    "--check" => {
                        check = true;
                        index += 1;
                    }
                    "--auto-rollback" => {
                        config.auto_rollback = true;
                        index += 1;
                    }
                    "--window" => {
                        let hours = args
                            .get(index + 1)
                            .and_then(|value| value.trim().parse::<i64>().ok())
                            .filter(|value| *value > 0)
                            .ok_or_else(|| i18n::t1("cmd.evolve.monitor.window_invalid"))?;
                        config.post_hours = hours;
                        index += 2;
                    }
                    other if !arg.starts_with('-') => {
                        let parsed = other.trim().parse::<u32>().map_err(|_| {
                            i18n::t1("cmd.evolve.monitor.version_invalid")
                                .replace("{version}", other)
                        })?;
                        version = Some(parsed);
                        index += 1;
                    }
                    other => {
                        return Err(format!(
                            "{}\n\n{}",
                            i18n::t1("cmd.evolve.error.unknown_option").replace("{option}", other),
                            args::usage()
                        ));
                    }
                }
            }
            let version = match version {
                Some(version) => version,
                None => store.load_playbook()?.version,
            };
            let config_for_report = config.clone();
            let report = monitor::report_for_version(&store, version, &config)?;
            let mut content = render_monitor_report(&report, &config_for_report);
            let should_persist = check || config.auto_rollback;
            let rollback = if should_persist {
                monitor::persist_report(&store, &report, &config)?
            } else {
                None
            };
            if let Some(outcome) = rollback {
                content.push_str(&message(
                    "cmd.evolve.monitor.rollback",
                    &[
                        ("from", outcome.from_version.to_string()),
                        ("to", outcome.to_version.to_string()),
                        ("rules", outcome.playbook.rules.len().to_string()),
                    ],
                ));
            } else if report.decision.regressed {
                content.push_str(&if config.auto_rollback {
                    i18n::t1("cmd.evolve.monitor.rollback.already_done")
                } else {
                    i18n::t1("cmd.evolve.monitor.regression")
                });
            }
            push_local_result(&mut ctx, content);
            Ok(())
        }
        other => {
            push_local_result(
                &mut ctx,
                format!(
                    "{}\n\n{}",
                    i18n::t1("cmd.evolve.unknown_subcommand").replace("{command}", other),
                    args::usage()
                ),
            );
            Ok(())
        }
    }
}

fn push_local_result(ctx: &mut CommandContext<'_>, content: impl Into<String>) {
    ctx.state
        .chat_history
        .push(ChatEntry::assistant(content).with_streaming(false));
}

fn message(key: &str, replacements: &[(&str, String)]) -> String {
    let mut message = i18n::t1(key);
    for (name, value) in replacements {
        message = message.replace(&format!("{{{name}}}"), value);
    }
    message
}

fn current_project_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    crate::core::utils::paths::resolve_project_root(&cwd)
}

fn current_store() -> EvolutionStore {
    EvolutionStore::new(current_project_root())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_propose_supports_reason_forms_and_rejects_empty() {
        i18n::reset_for_tests();
        let args = vec![
            "Prefer".to_string(),
            "focused".to_string(),
            "tests".to_string(),
        ];
        let (guidance, reason) = parse_propose_args(&args).expect("parsed");
        assert_eq!(guidance, "Prefer focused tests");
        assert_eq!(reason, i18n::t1("cmd.evolve.propose.default_reason"));

        let args = vec![
            "--reason".to_string(),
            "failure cluster".to_string(),
            "run".to_string(),
            "tests".to_string(),
        ];
        let (guidance, reason) = parse_propose_args(&args).expect("parsed with reason");
        assert_eq!(guidance, "run tests");
        assert_eq!(reason, "failure cluster");

        let args = vec!["run tests".to_string(), "--reason=timeout".to_string()];
        let (_, reason) = parse_propose_args(&args).expect("parsed inline reason");
        assert_eq!(reason, "timeout");

        assert!(parse_propose_args(&[]).is_err());
        assert!(parse_propose_args(&["--unknown".to_string()]).is_err());
        assert!(parse_propose_args(&["run".to_string(), "--reason".to_string()]).is_err());
    }

    #[test]
    fn parse_reject_requires_candidate_and_reason() {
        i18n::reset_for_tests();
        let args = vec![
            "cand-1".to_string(),
            "--reason".to_string(),
            "not useful".to_string(),
        ];
        let (id, reason) = parse_reject_args(&args).expect("parsed");
        assert_eq!(id, "cand-1");
        assert_eq!(reason, "not useful");

        let args = vec!["cand-1".to_string(), "--reason=no".to_string()];
        let (id, reason) = parse_reject_args(&args).expect("parsed inline");
        assert_eq!(id, "cand-1");
        assert_eq!(reason, "no");

        assert!(parse_reject_args(&[]).is_err());
        assert!(parse_reject_args(&["--reason".to_string(), "x".to_string()]).is_err());
        assert!(parse_reject_args(&["cand-1".to_string()]).is_err());
        assert!(parse_reject_args(&["cand-1".to_string(), "--unknown".to_string()]).is_err());
    }

    #[test]
    fn status_and_candidates_render_from_store_and_journal() {
        i18n::reset_for_tests();
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let store = EvolutionStore::new(root);
        let report = crate::core::observability::DiagnosticReport {
            evidence_ids: vec!["run-1:1".to_string()],
            ..Default::default()
        };
        let candidate = store
            .propose_with_report("Run focused tests first", "failure", &report)
            .expect("propose");
        let status = render_status(root, &store).expect("status");
        assert!(status.starts_with("# Evolution Status\n"), "{status}");
        assert!(
            status.contains(&message(
                "cmd.evolve.status.playbook",
                &[("version", "0".to_string()), ("rules", "0".to_string())]
            )),
            "{status}"
        );
        assert!(status.contains(&message(
            "cmd.evolve.status.candidates",
            &[
                ("proposed", "1".to_string()),
                ("applied", "0".to_string()),
                ("rejected", "0".to_string()),
                ("reflected", "0".to_string()),
            ]
        )));
        assert!(status.contains(&i18n::t1("cmd.evolve.status.diagnostics")));

        let list = render_candidates(&store).expect("list");
        assert!(list.contains(&message(
            "cmd.evolve.candidate.item",
            &[
                ("id", candidate.id.clone()),
                ("source", i18n::t1("cmd.evolve.candidate.source.user")),
                ("status", i18n::t1("cmd.evolve.candidate.status.proposed")),
                ("version", String::new()),
                ("evidence", "1".to_string()),
                ("eval", i18n::t1("cmd.evolve.candidate.eval.none")),
                ("rejection", String::new()),
            ]
        )));

        store.apply(&candidate.id).expect("apply");
        let status = render_status(root, &store).expect("status after apply");
        assert!(status.contains(&message(
            "cmd.evolve.status.playbook",
            &[("version", "1".to_string()), ("rules", "1".to_string())]
        )));
        assert!(status.contains(&i18n::t1("cmd.evolve.status.active_rules")));
        assert!(status.contains("Run focused tests first"));
        assert!(status.contains(&i18n::t1("cmd.evolve.status.changelog")));

        let rolled = store.rollback().expect("rollback");
        assert_eq!(rolled.playbook.version, 2);
        let empty_list = render_candidates(&store).expect("empty list");
        assert!(empty_list.contains(&message(
            "cmd.evolve.candidate.item",
            &[
                ("id", candidate.id),
                ("source", i18n::t1("cmd.evolve.candidate.source.user")),
                ("status", i18n::t1("cmd.evolve.candidate.status.applied")),
                ("version", " v1".to_string()),
                ("evidence", "1".to_string()),
                ("eval", i18n::t1("cmd.evolve.candidate.eval.none")),
                ("rejection", String::new()),
            ]
        )));
    }

    #[test]
    fn status_tracks_review_stats_and_candidates_show_source_and_gate() {
        i18n::reset_for_tests();
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let store = EvolutionStore::new(root);
        let report = crate::core::observability::DiagnosticReport {
            evidence_ids: vec!["run-1:1".to_string()],
            ..Default::default()
        };
        let kept = store
            .propose_with_report("Keep this", "r", &report)
            .expect("propose kept");
        let dropped = store
            .propose_with_report("Drop this", "r", &report)
            .expect("propose dropped");
        store.reject(&dropped.id, "noise").expect("reject");

        let status = render_status(root, &store).expect("status");
        assert!(status.contains(&message(
            "cmd.evolve.status.candidates",
            &[
                ("proposed", "1".to_string()),
                ("applied", "0".to_string()),
                ("rejected", "1".to_string()),
                ("reflected", "0".to_string()),
            ]
        )));
        assert!(
            status.contains(&message(
                "cmd.evolve.status.review",
                &[(
                    "review",
                    message(
                        "cmd.evolve.status.review.summary",
                        &[
                            ("percent", "100".to_string()),
                            ("rejected", "1".to_string()),
                            ("decided", "1".to_string()),
                        ]
                    ),
                )]
            )),
            "{status}"
        );

        store.apply(&kept.id).expect("apply kept");
        let status = render_status(root, &store).expect("status after apply");
        assert!(status.contains(&message(
            "cmd.evolve.status.review",
            &[(
                "review",
                message(
                    "cmd.evolve.status.review.summary",
                    &[
                        ("percent", "50".to_string()),
                        ("rejected", "1".to_string()),
                        ("decided", "2".to_string()),
                    ]
                ),
            )]
        )));

        let list = render_candidates(&store).expect("list");
        assert!(list.contains(&message(
            "cmd.evolve.candidate.item",
            &[
                ("id", dropped.id),
                ("source", i18n::t1("cmd.evolve.candidate.source.user")),
                ("status", i18n::t1("cmd.evolve.candidate.status.rejected")),
                ("version", String::new()),
                ("evidence", "1".to_string()),
                ("eval", i18n::t1("cmd.evolve.candidate.eval.none")),
                (
                    "rejection",
                    i18n::t1("cmd.evolve.candidate.rejection").replace("{reason}", "noise"),
                ),
            ]
        )));
        assert!(list.contains(&message(
            "cmd.evolve.candidate.item",
            &[
                ("id", kept.id),
                ("source", i18n::t1("cmd.evolve.candidate.source.user")),
                ("status", i18n::t1("cmd.evolve.candidate.status.applied")),
                ("version", " v1".to_string()),
                ("evidence", "1".to_string()),
                ("eval", i18n::t1("cmd.evolve.candidate.eval.none")),
                ("rejection", String::new()),
            ]
        )));
    }
}

//! `/evolve`：查看 Runtime Journal 诊断、提交候选、应用与单步回滚 playbook。
//!
//! 命令只做本地只读诊断和受控 `EvolutionStore` 操作；不调用模型，也不修改
//! 源码、配置、权限、预算、评测集或审计日志。所有输出作为本地命令结果写入
//! 聊天记录，不进入模型上下文。
use crate::commands::execution::{CommandContext, CommandResult};
use crate::core::evolution::gate::{
    self, eval_timeout_secs_from_env, render_record, EvalRunner, ProcessEvalRunner,
};
use crate::core::evolution::monitor::{self, render_report as render_monitor_report};
use crate::core::evolution::{
    normalize_guidance, render_active_guidance, truncate_chars, CandidateSource, CandidateStatus,
    EvolutionStore,
};
use crate::core::observability::diagnostics::{diagnose, render_compact, render_report};
use crate::core::observability::journal::resolve_journal_path;
use crate::types::ChatEntry;
use std::path::{Path, PathBuf};

const USAGE: &str = concat!(
    "Usage: /evolve [status|diagnose|list|propose|apply|rollback|eval|reflect|reject|monitor]\n",
    "\n",
    "Inspect runtime diagnostics and manage the advisory project playbook.\n",
    "\n",
    "  /evolve                     Same as status\n",
    "  /evolve status              Playbook version, diagnostics summary, candidates\n",
    "  /evolve diagnose            Full deterministic diagnostic report and evidence IDs\n",
    "  /evolve list                List candidates\n",
    "  /evolve propose <guidance> [--reason <text>]\n",
    "                              Create a candidate from current diagnostic evidence\n",
    "  /evolve apply <candidate>   Publish a proposed candidate as a new version\n",
    "  /evolve rollback            Roll back one version (creates a new version)\n",
    "  /evolve reflect             Create evidence-backed candidates from failure clusters\n",
    "  /evolve reject <candidate> --reason <text>\n",
    "                              Reject a proposed candidate (recorded for review stats)\n",
    "  /evolve eval <candidate>    Run the isolated eval gate for a candidate\n",
    "  /evolve monitor [version] [--auto-rollback] [--check]\n",
    "                              Compare a version's runtime window against the baseline\n",
    "  -h, --help                  Show this help\n",
);

pub async fn run(ctx: CommandContext<'_>, args: Vec<String>) -> CommandResult {
    let mut ctx = ctx;
    let subcommand = args.first().map(String::as_str).unwrap_or("status");
    match subcommand {
        "-h" | "--help" | "help" => {
            push_local_result(&mut ctx, USAGE);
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
            let content = format!(
                "Proposed candidate `{}`.\n\nGuidance: {}\nEvidence: {}\n\nApply it with `/evolve apply {}`.\n",
                candidate.id,
                candidate.guidance,
                candidate.evidence.join(", "),
                candidate.id
            );
            push_local_result(&mut ctx, content);
            Ok(())
        }
        "apply" => {
            let candidate_id = args
                .get(1)
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("Usage: /evolve apply <candidate-id>\n\n{USAGE}"))?;
            let store = current_store();
            let outcome = store.apply(candidate_id)?;
            let content = format!(
                "Applied `{candidate_id}`: playbook v{} -> v{} ({} rule(s)).\n\nSnapshot: `{}`\nChangelog: `{}`\n",
                outcome.from_version,
                outcome.to_version,
                outcome.playbook.rules.len(),
                store.snapshot_path(outcome.to_version).display(),
                store.changelog_path().display(),
            );
            push_local_result(&mut ctx, content);
            Ok(())
        }
        "rollback" => {
            let store = current_store();
            let outcome = store.rollback()?;
            let content = format!(
                "Rolled back: playbook v{} -> v{} ({} rule(s)).\n\n{}\nSnapshot: `{}`\n",
                outcome.from_version,
                outcome.to_version,
                outcome.playbook.rules.len(),
                outcome.changelog.summary,
                store.snapshot_path(outcome.to_version).display(),
            );
            push_local_result(&mut ctx, content);
            Ok(())
        }
        "reflect" => {
            let store = current_store();
            let created = store.reflect()?;
            if created.is_empty() {
                push_local_result(
                    &mut ctx,
                    "No reflector candidates. Run at least one recorded session, then retry (duplicates are skipped).\n",
                );
                return Ok(());
            }
            let mut content = format!("Reflector created {} candidate(s):\n\n", created.len());
            for candidate in &created {
                content.push_str(&format!(
                    "- `{}` evidence={} {}\n",
                    candidate.id,
                    candidate.evidence.len(),
                    candidate.guidance
                ));
            }
            content.push_str("\nReview with `/evolve list`, then `/evolve eval <candidate>` before `/evolve apply`.\n");
            push_local_result(&mut ctx, content);
            Ok(())
        }
        "reject" => {
            let (candidate_id, reason) = parse_reject_args(&args[1..])?;
            let store = current_store();
            let candidate = store.reject(&candidate_id, &reason)?;
            push_local_result(
                &mut ctx,
                format!(
                    "Rejected `{}`: {}\n\n`/evolve list` shows the rejection in review stats.\n",
                    candidate.id,
                    candidate.rejection_reason.as_deref().unwrap_or("")
                ),
            );
            Ok(())
        }
        "eval" => {
            let candidate_id = args
                .get(1)
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("Usage: /evolve eval <candidate-id>\n\n{USAGE}"))?;
            let store = current_store();
            let root = store.project_root().to_path_buf();
            let Some(manifest) = store.load_manifest()? else {
                push_local_result(
                    &mut ctx,
                    "No eval manifest found at `/.star/evolution/eval/manifest.json`. \
                     Create a fixed manifest before running the isolated eval gate.\n",
                );
                return Ok(());
            };
            let Some(candidate) = store
                .load_candidate(candidate_id)
                .ok()
                .filter(|candidate| candidate.status == CandidateStatus::Proposed)
            else {
                push_local_result(
                    &mut ctx,
                    format!("Candidate `{candidate_id}` is not proposed; nothing to evaluate.\n"),
                );
                return Ok(());
            };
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
                push_local_result(&mut ctx, "Eval record was not persisted.\n");
                return Ok(());
            };
            let content = format!(
                "{}{}",
                render_record(&record_rendered, Some(&manifest)),
                if record_rendered.gates.passed {
                    format!(
                        "\n\nThe candidate passes the eval gate; apply it with `/evolve apply {}`.\n",
                        candidate.id
                    )
                } else {
                    "\n\nThe candidate failed the eval gate; it cannot be applied until it passes.\n".to_string()
                }
            );
            push_local_result(&mut ctx, content);
            Ok(())
        }
        "monitor" => {
            let store = current_store();
            let mut config = monitor::MonitorConfig::from_env();
            let mut check = false;
            let mut auto_rollback = false;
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
                        auto_rollback = true;
                        config.auto_rollback = true;
                        index += 1;
                    }
                    "--window" => {
                        let hours = args
                            .get(index + 1)
                            .and_then(|value| value.trim().parse::<i64>().ok())
                            .filter(|value| *value > 0)
                            .ok_or_else(|| {
                                "--window requires a positive number of hours".to_string()
                            })?;
                        config.post_hours = hours;
                        index += 2;
                    }
                    other if !arg.starts_with('-') => {
                        let parsed = other
                            .trim()
                            .parse::<u32>()
                            .map_err(|_| format!("invalid playbook version `{other}`"))?;
                        version = Some(parsed);
                        index += 1;
                    }
                    other => {
                        return Err(format!("Unknown option `{other}`.\n\n{USAGE}"));
                    }
                }
            }
            let version = version.unwrap_or_else(|| {
                store
                    .load_playbook()
                    .map(|playbook| playbook.version)
                    .unwrap_or(0)
            });
            let applied_at = store.version_applied_at(version);
            let config_for_report = config.clone();
            let (report, decision) = evaluate_monitor(&store, version, &applied_at, &config)?;
            let mut content = render_monitor_report(&report, &config_for_report);
            if check {
                let mut state = store.load_monitor_state();
                state.history.push(report.clone());
                state.last_checked_version = Some(version);
                state.last_checked_at = report.checked_at.clone();
                store.save_monitor_state(&state)?;
            }
            let mut state = store.load_monitor_state();
            let already_rolled_back = state.last_auto_rollback_from_version == Some(version);
            if decision.regressed && auto_rollback && config.auto_rollback && !already_rolled_back {
                let outcome = store.rollback()?;
                content.push_str(&format!(
                    "\n\nAuto rollback triggered: playbook v{} -> v{} ({} rule(s)).\n",
                    outcome.from_version,
                    outcome.to_version,
                    outcome.playbook.rules.len()
                ));
                state.auto_rollbacks += 1;
                state.last_auto_rollback_from_version = Some(version);
                state.last_checked_version = Some(outcome.to_version);
                store.save_monitor_state(&state)?;
            } else if decision.regressed {
                content.push_str(
                    "\n\nRegression detected. Re-run with `--auto-rollback` (or enable \
                     `STAR_EVOLUTION_MONITOR_AUTO_ROLLBACK=1`) to roll back automatically.\n",
                );
            }
            push_local_result(&mut ctx, content);
            Ok(())
        }
        other => {
            push_local_result(
                &mut ctx,
                format!("Unknown subcommand `{}`.\n\n{}", other, USAGE),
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

/// 计算指定版本在基线窗口与发布后窗口的运行指标，并给出回归判定。
fn evaluate_monitor(
    store: &EvolutionStore,
    version: u32,
    applied_at: &Option<String>,
    config: &monitor::MonitorConfig,
) -> Result<(monitor::MonitorReport, monitor::MonitorDecision), String> {
    let Some(applied_at) = applied_at.as_deref() else {
        let report = monitor::MonitorReport {
            version,
            applied_at: None,
            baseline: None,
            post: None,
            decision: monitor::MonitorDecision {
                regressed: false,
                reasons: vec!["no changelog entry found for this version".to_string()],
            },
            checked_at: chrono::Utc::now().to_rfc3339(),
        };
        let decision = report.decision.clone();
        return Ok((report, decision));
    };
    let applied = chrono::DateTime::parse_from_rfc3339(applied_at)
        .map_err(|error| format!("invalid changelog timestamp {applied_at}: {error}"))?
        .with_timezone(&chrono::Utc);
    let journal = store.journal_path();
    let baseline = monitor::collect_metrics(
        &journal,
        applied - chrono::Duration::hours(config.baseline_hours),
        applied,
        "baseline",
    );
    let post = monitor::collect_metrics(
        &journal,
        applied,
        applied + chrono::Duration::hours(config.post_hours),
        "post",
    );
    let decision = monitor::evaluate_regression(&baseline, &post, config);
    let report = monitor::MonitorReport {
        version,
        applied_at: Some(applied_at.to_string()),
        baseline: Some(baseline),
        post: Some(post),
        decision: decision.clone(),
        checked_at: chrono::Utc::now().to_rfc3339(),
    };
    Ok((report, decision))
}

fn current_project_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    crate::core::utils::paths::resolve_project_root(&cwd)
}

fn current_store() -> EvolutionStore {
    EvolutionStore::new(current_project_root())
}

fn parse_propose_args(args: &[String]) -> Result<(String, String), String> {
    let mut guidance_parts: Vec<String> = Vec::new();
    let mut reason: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].trim();
        if arg == "--reason" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| "--reason requires a value".to_string())?;
            reason = Some(value.clone());
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--reason=") {
            reason = Some(value.to_string());
            index += 1;
            continue;
        }
        if arg.starts_with("--") {
            return Err(format!("Unknown option `{arg}`.\n\n{USAGE}"));
        }
        if !arg.is_empty() {
            guidance_parts.push(arg.to_string());
        }
        index += 1;
    }
    let raw_guidance = guidance_parts.join(" ");
    let guidance = normalize_guidance(&raw_guidance)?;
    let reason = reason
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "manual proposal from /evolve".to_string());
    Ok((guidance, reason))
}

/// 解析 `/evolve reject <candidate-id> --reason <text>`；两种 reason 形态都接受。
fn parse_reject_args(args: &[String]) -> Result<(String, String), String> {
    let mut candidate_id: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].trim();
        if arg == "--reason" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| "--reason requires a value".to_string())?;
            reason = Some(value.clone());
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--reason=") {
            reason = Some(value.to_string());
            index += 1;
            continue;
        }
        if arg.starts_with("--") {
            return Err(format!("Unknown option `{arg}`.\n\n{USAGE}"));
        }
        if !arg.is_empty() {
            candidate_id = Some(arg.to_string());
        }
        index += 1;
    }
    let Some(candidate_id) = candidate_id.filter(|value| !value.is_empty()) else {
        return Err(format!(
            "Usage: /evolve reject <candidate-id> --reason <text>\n\n{USAGE}"
        ));
    };
    let Some(reason) = reason
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    else {
        return Err(format!(
            "Usage: /evolve reject <candidate-id> --reason <text>\n\n{USAGE}"
        ));
    };
    Ok((candidate_id, reason))
}

fn render_status(project_root: &Path, store: &EvolutionStore) -> Result<String, String> {
    let playbook = store.load_playbook()?;
    let report = diagnose(project_root);
    let candidates = store.list_candidates()?;
    let proposed = candidates
        .iter()
        .filter(|candidate| candidate.status == CandidateStatus::Proposed)
        .count();
    let applied = candidates
        .iter()
        .filter(|candidate| candidate.status == CandidateStatus::Applied)
        .count();
    let rejected = candidates
        .iter()
        .filter(|candidate| candidate.status == CandidateStatus::Rejected)
        .count();
    let reflected = candidates
        .iter()
        .filter(|candidate| candidate.source == CandidateSource::Reflect)
        .count();
    // 人工审阅统计：只统计给出过明确结论的候选，误报率 = rejected / (applied + rejected)。
    let decided = applied + rejected;
    let review_stats = if decided == 0 {
        "no review decisions yet".to_string()
    } else {
        format!(
            "{:.0}% rejected ({} rejected / {} decided)",
            rejected as f64 * 100.0 / decided as f64,
            rejected,
            decided
        )
    };

    let mut out = String::from("# Evolution Status\n\n");
    out.push_str(&format!("- Project: `{}`\n", project_root.display()));
    out.push_str(&format!("- Store: `{}`\n", store.root().display()));
    out.push_str(&format!(
        "- Playbook: v{} ({} rule(s))\n",
        playbook.version,
        playbook.rules.len()
    ));
    out.push_str(&format!(
        "- Candidates: {} proposed, {} applied, {} rejected ({} reflector-generated)\n",
        proposed, applied, rejected, reflected
    ));
    out.push_str(&format!("- Review: {review_stats}\n"));
    out.push_str(&format!(
        "- Journal path: `{}`\n",
        resolve_journal_path(project_root).display()
    ));

    out.push_str("\n## Runtime Diagnostics\n");
    out.push_str(&render_compact(&report));
    out.push('\n');

    if !playbook.rules.is_empty() {
        out.push_str("\n## Active Rules (advisory)\n");
        for rule in &playbook.rules {
            out.push_str(&format!("- {rule}\n"));
        }
        if render_active_guidance(project_root).is_none() {
            out.push_str("(active guidance is currently suppressed by rendering limits)\n");
        }
    }

    let recent = store.recent_changelog(5);
    if !recent.is_empty() {
        out.push_str("\n## Recent Changelog\n");
        for entry in recent {
            out.push_str(&format!(
                "- {} v{} -> v{}: {}\n",
                entry.ts, entry.from_version, entry.to_version, entry.summary
            ));
        }
    }

    out.push_str(
        "\nNext: `/evolve diagnose`, `/evolve reflect`, `/evolve propose <guidance> --reason <text>`, \
         `/evolve eval <candidate>`, `/evolve apply <candidate>`, `/evolve monitor --check`\n",
    );
    Ok(out)
}

fn render_diagnose(
    project_root: &Path,
    report: &crate::core::observability::DiagnosticReport,
) -> String {
    let mut out = format!(
        "# Evolution Diagnostics\n\n- Project: `{}`\n\n",
        project_root.display()
    );
    out.push_str(&render_report(report));
    out.push_str(
        "\nProposals must cite current evidence IDs; use `/evolve propose <guidance> --reason <text>` \
         or `/evolve reflect` for evidence-backed candidates. Candidates must pass `/evolve eval` \
         before `/evolve apply` when a manifest exists.\n",
    );
    out
}

fn render_candidates(store: &EvolutionStore) -> Result<String, String> {
    let candidates = store.list_candidates()?;
    if candidates.is_empty() {
        return Ok(format!(
            "No evolution candidates in `{}`.\n",
            store.root().display()
        ));
    }
    let mut out = format!("# Evolution Candidates ({})\n\n", candidates.len());
    for candidate in candidates {
        let status = match candidate.status {
            CandidateStatus::Proposed => "proposed",
            CandidateStatus::Applied => "applied",
            CandidateStatus::Rejected => "rejected",
        };
        let source = match candidate.source {
            CandidateSource::User => "user",
            CandidateSource::Reflect => "reflect",
        };
        let applied_version = candidate
            .applied_version
            .map(|version| format!(" v{version}"))
            .unwrap_or_default();
        let eval = match candidate.evaluation.as_ref() {
            Some(record) if record.gates.passed => " eval=pass".to_string(),
            Some(record) => format!(
                " eval=fail(fail→pass={}, pass→fail={}, safety={})",
                record.gates.fail_to_pass,
                record.gates.zero_pass_to_fail,
                record.gates.safety_failures
            ),
            None => " eval=none".to_string(),
        };
        let rejection = candidate
            .rejection_reason
            .as_deref()
            .map(|reason| format!(" reason=\"{}\"", reason.replace('"', "'")))
            .unwrap_or_default();
        out.push_str(&format!(
            "- `{}` [{}][{}]{} evidence={}{}{}\n",
            candidate.id,
            source,
            status,
            applied_version,
            candidate.evidence.len(),
            eval,
            rejection
        ));
        out.push_str(&format!(
            "  - {}\n",
            truncate_chars(&candidate.guidance, 120)
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_propose_supports_reason_forms_and_rejects_empty() {
        let args = vec![
            "Prefer".to_string(),
            "focused".to_string(),
            "tests".to_string(),
        ];
        let (guidance, reason) = parse_propose_args(&args).expect("parsed");
        assert_eq!(guidance, "Prefer focused tests");
        assert_eq!(reason, "manual proposal from /evolve");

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
        assert!(status.contains("Playbook: v0 (0 rule(s))"));
        assert!(status.contains("1 proposed, 0 applied"));
        assert!(status.contains("Runtime Diagnostics"));

        let list = render_candidates(&store).expect("list");
        assert!(list.contains(&candidate.id));
        assert!(list.contains("[proposed]"));
        assert!(list.contains("evidence=1"));

        store.apply(&candidate.id).expect("apply");
        let status = render_status(root, &store).expect("status after apply");
        assert!(status.contains("Playbook: v1 (1 rule(s))"));
        assert!(status.contains("Active Rules (advisory)"));
        assert!(status.contains("Run focused tests first"));
        assert!(status.contains("Recent Changelog"));

        let rolled = store.rollback().expect("rollback");
        assert_eq!(rolled.playbook.version, 2);
        let empty_list = render_candidates(&store).expect("empty list");
        assert!(empty_list.contains("[applied] v1"));
    }

    #[test]
    fn status_tracks_review_stats_and_candidates_show_source_and_gate() {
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
        assert!(status.contains("1 rejected"));
        assert!(status.contains("100% rejected (1 rejected / 1 decided)"));

        store.apply(&kept.id).expect("apply kept");
        let status = render_status(root, &store).expect("status after apply");
        assert!(status.contains("0% rejected (1 rejected / 2 decided)"));

        let list = render_candidates(&store).expect("list");
        assert!(list.contains("[user][rejected]"));
        assert!(list.contains("reason=\"noise\""));
        assert!(list.contains("[user][applied] v1"));
        assert!(list.contains("eval=none"));
    }
}

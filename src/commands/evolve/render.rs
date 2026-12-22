//! `/evolve` 的状态、诊断和候选列表渲染。

use crate::core::evolution::{
    render_active_guidance, truncate_chars, CandidateSource, CandidateStatus, EvolutionStore,
};
use crate::core::i18n;
use crate::core::observability::diagnostics::{diagnose, render_compact, render_report};
use crate::core::observability::journal::resolve_journal_path;
use std::path::Path;

pub(super) fn render_status(project_root: &Path, store: &EvolutionStore) -> Result<String, String> {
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
        i18n::t1("cmd.evolve.status.review.none")
    } else {
        message(
            "cmd.evolve.status.review.summary",
            &[
                (
                    "percent",
                    format!("{:.0}", rejected as f64 * 100.0 / decided as f64),
                ),
                ("rejected", rejected.to_string()),
                ("decided", decided.to_string()),
            ],
        )
    };

    let mut out = i18n::t1("cmd.evolve.status.title");
    out.push_str(&message(
        "cmd.evolve.status.project",
        &[("path", project_root.display().to_string())],
    ));
    out.push_str(&message(
        "cmd.evolve.status.store",
        &[("path", store.root().display().to_string())],
    ));
    out.push_str(&message(
        "cmd.evolve.status.playbook",
        &[
            ("version", playbook.version.to_string()),
            ("rules", playbook.rules.len().to_string()),
        ],
    ));
    out.push_str(&message(
        "cmd.evolve.status.candidates",
        &[
            ("proposed", proposed.to_string()),
            ("applied", applied.to_string()),
            ("rejected", rejected.to_string()),
            ("reflected", reflected.to_string()),
        ],
    ));
    out.push_str(&message(
        "cmd.evolve.status.review",
        &[("review", review_stats)],
    ));
    out.push_str(&message(
        "cmd.evolve.status.journal",
        &[(
            "path",
            resolve_journal_path(project_root).display().to_string(),
        )],
    ));

    out.push_str(&i18n::t1("cmd.evolve.status.diagnostics"));
    out.push_str(&render_compact(&report));
    out.push('\n');

    if !playbook.rules.is_empty() {
        out.push_str(&i18n::t1("cmd.evolve.status.active_rules"));
        for rule in &playbook.rules {
            out.push_str(&format!("- {rule}\n"));
        }
        if render_active_guidance(project_root).is_none() {
            out.push_str(&i18n::t1("cmd.evolve.status.guidance_hidden"));
        }
    }

    let recent = store.recent_changelog(5);
    if !recent.is_empty() {
        out.push_str(&i18n::t1("cmd.evolve.status.changelog"));
        for entry in recent {
            out.push_str(&message(
                "cmd.evolve.status.changelog_item",
                &[
                    ("ts", entry.ts),
                    ("from", entry.from_version.to_string()),
                    ("to", entry.to_version.to_string()),
                    ("summary", entry.summary),
                ],
            ));
        }
    }

    out.push_str(&i18n::t1("cmd.evolve.status.next"));
    Ok(out)
}

pub(super) fn render_diagnose(
    project_root: &Path,
    report: &crate::core::observability::DiagnosticReport,
) -> String {
    let mut out = message(
        "cmd.evolve.diagnose.title",
        &[("path", project_root.display().to_string())],
    );
    out.push_str(&render_report(report));
    out.push_str(&i18n::t1("cmd.evolve.diagnose.guidance"));
    out
}

pub(super) fn render_candidates(store: &EvolutionStore) -> Result<String, String> {
    let candidates = store.list_candidates()?;
    if candidates.is_empty() {
        return Ok(message(
            "cmd.evolve.candidates.empty",
            &[("path", store.root().display().to_string())],
        ));
    }
    let mut out = message(
        "cmd.evolve.candidates.title",
        &[("count", candidates.len().to_string())],
    );
    for candidate in candidates {
        let status = match candidate.status {
            CandidateStatus::Proposed => i18n::t1("cmd.evolve.candidate.status.proposed"),
            CandidateStatus::Applied => i18n::t1("cmd.evolve.candidate.status.applied"),
            CandidateStatus::Rejected => i18n::t1("cmd.evolve.candidate.status.rejected"),
        };
        let source = match candidate.source {
            CandidateSource::User => i18n::t1("cmd.evolve.candidate.source.user"),
            CandidateSource::Reflect => i18n::t1("cmd.evolve.candidate.source.reflect"),
        };
        let applied_version = candidate
            .applied_version
            .map(|version| format!(" v{version}"))
            .unwrap_or_default();
        let eval = match candidate.evaluation.as_ref() {
            Some(record) if record.gates.passed => i18n::t1("cmd.evolve.candidate.eval.pass"),
            Some(record) => message(
                "cmd.evolve.candidate.eval.fail",
                &[
                    ("fail_to_pass", record.gates.fail_to_pass.to_string()),
                    ("pass_to_fail", record.gates.zero_pass_to_fail.to_string()),
                    ("safety", record.gates.safety_failures.to_string()),
                ],
            ),
            None => i18n::t1("cmd.evolve.candidate.eval.none"),
        };
        let rejection = candidate
            .rejection_reason
            .as_deref()
            .map(|reason| {
                message(
                    "cmd.evolve.candidate.rejection",
                    &[("reason", reason.replace('"', "'"))],
                )
            })
            .unwrap_or_default();
        out.push_str(&message(
            "cmd.evolve.candidate.item",
            &[
                ("id", candidate.id),
                ("source", source),
                ("status", status),
                ("version", applied_version),
                ("evidence", candidate.evidence.len().to_string()),
                ("eval", eval),
                ("rejection", rejection),
            ],
        ));
        out.push_str(&message(
            "cmd.evolve.candidate.guidance",
            &[("guidance", truncate_chars(&candidate.guidance, 120))],
        ));
    }
    Ok(out)
}

fn message(key: &str, replacements: &[(&str, String)]) -> String {
    let mut message = i18n::t1(key);
    for (name, value) in replacements {
        message = message.replace(&format!("{{{name}}}"), value);
    }
    message
}

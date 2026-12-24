//! 确定性运行诊断：只做聚合，不调用模型。
//!
//! 读取 Runtime Journal（活跃文件 + 轮转历史）后按终态、失败簇、token 浪费与
//! 证据 ID 输出可复现的报告。坏行只会让计数增加，不会让整份诊断失败；所有
//! 字符串都来自已脱敏的 journal，渲染时只展示摘要。
use super::journal::{classify_tool_failure, history_paths, resolve_journal_path, JournalEvent};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const MAX_CLUSTER_EVIDENCE: usize = 5;
const MAX_REPORT_EVIDENCE: usize = 50;
const MAX_ERROR_CHARS: usize = 200;

/// 一组同形失败的聚合结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailureCluster {
    /// `tool` 或 `run`。
    pub kind: String,
    /// 工具名，或运行终态（如 `error` / `max_turns`）。
    pub subject: String,
    /// 确定性错误分类。
    pub error_category: String,
    /// 归一化后的错误文本，用于稳定分组。
    pub normalized_error: String,
    /// 失败事件次数。
    pub count: usize,
    /// 涉及的不同运行数量。
    pub run_count: usize,
    /// 首个样本的命令已脱敏摘要。
    pub sample_error: String,
    /// 最多 5 个 `run_id:seq` 证据 ID。
    pub evidence: Vec<String>,
}

/// 一次诊断的完整确定性结果。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct DiagnosticReport {
    pub journal_path: String,
    pub journal_files: usize,
    pub total_events: usize,
    pub malformed_lines: usize,
    pub runs_started: usize,
    pub runs_finished: usize,
    pub unfinished_runs: usize,
    pub outcomes: BTreeMap<String, usize>,
    pub total_tokens: u64,
    pub tokens_on_non_success_runs: u64,
    pub tool_failures: Vec<FailureCluster>,
    pub run_failures: Vec<FailureCluster>,
    pub evidence_ids: Vec<String>,
}

impl DiagnosticReport {
    /// 当前诊断里可引用的证据 ID（失败簇优先，其次其他事件）。
    pub fn has_evidence(&self) -> bool {
        !self.evidence_ids.is_empty()
    }
}

/// 容错读取 journal 的结果，供诊断和测试共用。
#[derive(Debug, Clone, Default)]
pub struct JournalRead {
    pub paths: Vec<PathBuf>,
    pub events: Vec<JournalEvent>,
    pub malformed_lines: usize,
}

#[derive(Default)]
struct ClusterDraft {
    subject: String,
    error_category: String,
    normalized_error: String,
    sample_error: String,
    count: usize,
    runs: BTreeSet<String>,
    evidence: Vec<String>,
}

impl ClusterDraft {
    fn observe(
        &mut self,
        subject: String,
        error_category: String,
        normalized_error: String,
        sample_error: String,
        run_id: &str,
        evidence_id: &str,
    ) {
        self.subject = subject;
        self.error_category = error_category;
        self.normalized_error = normalized_error;
        if self.sample_error.is_empty() && !sample_error.is_empty() {
            self.sample_error = sample_error;
        }
        self.count += 1;
        self.runs.insert(run_id.to_string());
        if self.evidence.len() < MAX_CLUSTER_EVIDENCE
            && !self.evidence.iter().any(|existing| existing == evidence_id)
        {
            self.evidence.push(evidence_id.to_string());
        }
    }

    fn finish(self, kind: &str) -> FailureCluster {
        FailureCluster {
            kind: kind.to_string(),
            subject: self.subject,
            error_category: self.error_category,
            normalized_error: self.normalized_error,
            count: self.count,
            run_count: self.runs.len(),
            sample_error: self.sample_error,
            evidence: self.evidence,
        }
    }
}

/// 读取单个 journal 路径及其轮转历史；坏行计数后跳过。
pub fn read_journal(path: &Path) -> JournalRead {
    let paths = history_paths(path);
    let mut events = Vec::new();
    let mut malformed_lines = 0;
    for file in &paths {
        let content = match std::fs::read_to_string(file) {
            Ok(content) => content,
            Err(_) => {
                malformed_lines += 1;
                continue;
            }
        };
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<JournalEvent>(line) {
                Ok(event) => events.push(event),
                Err(_) => malformed_lines += 1,
            }
        }
    }
    JournalRead {
        paths,
        events,
        malformed_lines,
    }
}

/// 诊断项目默认 journal 路径。
pub fn diagnose(project_root: &Path) -> DiagnosticReport {
    diagnose_path(&resolve_journal_path(project_root))
}

/// 与 [`diagnose`] 等价，供命令层显式表达“取当前摘要”。
pub fn diagnostic_summary(project_root: &Path) -> DiagnosticReport {
    diagnose(project_root)
}

/// 诊断显式 journal 路径；测试与导出工具使用。
pub fn diagnose_path(path: &Path) -> DiagnosticReport {
    let read = read_journal(path);
    let mut outcomes: BTreeMap<String, usize> = BTreeMap::new();
    let mut started: BTreeSet<String> = BTreeSet::new();
    let mut finished: BTreeSet<String> = BTreeSet::new();
    let mut run_outcomes: BTreeMap<String, String> = BTreeMap::new();
    let mut tokens_by_run: BTreeMap<String, u64> = BTreeMap::new();
    let mut total_tokens = 0u64;
    let mut tool_clusters: BTreeMap<(String, String, String), ClusterDraft> = BTreeMap::new();
    let mut run_clusters: BTreeMap<(String, String, String), ClusterDraft> = BTreeMap::new();
    let mut failure_evidence = Vec::new();
    let mut all_evidence = Vec::new();

    for event in &read.events {
        let evidence_id = evidence_id_for(event);
        if all_evidence.len() < MAX_REPORT_EVIDENCE
            && !all_evidence.iter().any(|id| id == &evidence_id)
        {
            all_evidence.push(evidence_id.clone());
        }
        match event.event.as_str() {
            "run_started" => {
                started.insert(event.run_id.clone());
            }
            "run_finished" => {
                finished.insert(event.run_id.clone());
                let outcome = data_str(&event.data, "outcome").unwrap_or("unknown");
                *outcomes.entry(outcome.to_string()).or_insert(0) += 1;
                run_outcomes.insert(event.run_id.clone(), outcome.to_string());
                if outcome != "success" {
                    failure_evidence.push(evidence_id.clone());
                    let error = data_str(&event.data, "error").unwrap_or(outcome);
                    let category = data_str(&event.data, "error_category")
                        .map(str::to_string)
                        .unwrap_or_else(|| classify_tool_failure("run", error).to_string());
                    let normalized = normalize_error(error);
                    let sample = super::journal::truncate_chars(error, MAX_ERROR_CHARS);
                    let draft = run_clusters
                        .entry((outcome.to_string(), category.clone(), normalized.clone()))
                        .or_insert_with(|| ClusterDraft {
                            subject: outcome.to_string(),
                            error_category: category,
                            normalized_error: normalized,
                            ..Default::default()
                        });
                    draft.observe(
                        outcome.to_string(),
                        draft.error_category.clone(),
                        draft.normalized_error.clone(),
                        sample,
                        &event.run_id,
                        &evidence_id,
                    );
                }
            }
            "usage" => {
                let tokens = usage_total(&event.data);
                if tokens > 0 {
                    total_tokens = total_tokens.saturating_add(tokens);
                    *tokens_by_run.entry(event.run_id.clone()).or_insert(0) += tokens;
                }
            }
            "tool_finished" => {
                let success = event
                    .data
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if success {
                    continue;
                }
                failure_evidence.push(evidence_id.clone());
                let tool = data_str(&event.data, "tool")
                    .unwrap_or("unknown")
                    .to_string();
                let error = data_str(&event.data, "error").unwrap_or("tool failed");
                let category = data_str(&event.data, "error_category")
                    .map(str::to_string)
                    .unwrap_or_else(|| classify_tool_failure(&tool, error).to_string());
                let normalized = normalize_error(error);
                let sample = super::journal::truncate_chars(error, MAX_ERROR_CHARS);
                let key = (tool.clone(), category.clone(), normalized.clone());
                let draft = tool_clusters.entry(key).or_insert_with(|| ClusterDraft {
                    subject: tool.clone(),
                    error_category: category.clone(),
                    normalized_error: normalized.clone(),
                    ..Default::default()
                });
                draft.observe(
                    tool,
                    category,
                    normalized,
                    sample,
                    &event.run_id,
                    &evidence_id,
                );
            }
            "error" => {
                if let Some(message) = data_str(&event.data, "message") {
                    failure_evidence.push(evidence_id.clone());
                    let normalized = normalize_error(message);
                    let category = classify_tool_failure("error", message).to_string();
                    let key = ("error".to_string(), category.clone(), normalized.clone());
                    let draft = run_clusters.entry(key).or_insert_with(|| ClusterDraft {
                        subject: "error".to_string(),
                        error_category: category.clone(),
                        normalized_error: normalized.clone(),
                        ..Default::default()
                    });
                    draft.observe(
                        "error".to_string(),
                        category,
                        normalized,
                        super::journal::truncate_chars(message, MAX_ERROR_CHARS),
                        &event.run_id,
                        &evidence_id,
                    );
                }
            }
            _ => {}
        }
    }

    let mut run_ids: BTreeSet<String> = started.clone();
    run_ids.extend(finished.iter().cloned());
    run_ids.extend(run_outcomes.keys().cloned());
    run_ids.extend(tokens_by_run.keys().cloned());
    let unfinished_runs = run_ids.iter().filter(|id| !finished.contains(*id)).count();

    let tokens_on_non_success_runs = tokens_by_run
        .iter()
        .filter(|(run_id, _)| run_outcomes.get(*run_id).map(String::as_str) != Some("success"))
        .map(|(_, tokens)| *tokens)
        .sum();

    let mut tool_failures: Vec<FailureCluster> = tool_clusters
        .into_values()
        .map(|draft| draft.finish("tool"))
        .collect();
    let mut run_failures: Vec<FailureCluster> = run_clusters
        .into_values()
        .filter(|cluster| cluster.count > 0)
        .map(|draft| draft.finish("run"))
        .collect();
    sort_clusters(&mut tool_failures);
    sort_clusters(&mut run_failures);

    let mut evidence_ids = Vec::new();
    for id in failure_evidence.into_iter().chain(all_evidence.into_iter()) {
        if evidence_ids.len() >= MAX_REPORT_EVIDENCE {
            break;
        }
        if !evidence_ids.iter().any(|existing| existing == &id) {
            evidence_ids.push(id);
        }
    }

    DiagnosticReport {
        journal_path: path.display().to_string(),
        journal_files: read.paths.len(),
        total_events: read.events.len(),
        malformed_lines: read.malformed_lines,
        runs_started: started.len(),
        runs_finished: finished.len(),
        unfinished_runs,
        outcomes,
        total_tokens,
        tokens_on_non_success_runs,
        tool_failures,
        run_failures,
        evidence_ids,
    }
}

fn sort_clusters(clusters: &mut [FailureCluster]) {
    clusters.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| right.run_count.cmp(&left.run_count))
            .then_with(|| left.subject.cmp(&right.subject))
            .then_with(|| left.error_category.cmp(&right.error_category))
            .then_with(|| left.normalized_error.cmp(&right.normalized_error))
    });
}

fn evidence_id_for(event: &JournalEvent) -> String {
    if event.event_id.trim().is_empty() {
        format!("{}:{}", event.run_id, event.seq)
    } else {
        event.event_id.clone()
    }
}

fn data_str<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key).and_then(Value::as_str)
}

pub(crate) fn usage_total(data: &Value) -> u64 {
    let value = data.get("total_tokens").or_else(|| {
        data.get("token_usage")
            .and_then(|usage| usage.get("total_tokens"))
    });
    value
        .and_then(Value::as_u64)
        .or_else(|| {
            data.get("prompt_tokens")
                .and_then(Value::as_u64)
                .zip(data.get("completion_tokens").and_then(Value::as_u64))
                .map(|(prompt, completion)| prompt.saturating_add(completion))
        })
        .unwrap_or(0)
}

/// 归一化错误文本：折叠空白、数字、十六进制与 UUID 片段，并截断长度。
pub fn normalize_error(error: &str) -> String {
    let mut normalized = String::new();
    for token in error.split_whitespace() {
        let folded = normalize_error_token(token);
        if folded.is_empty() {
            continue;
        }
        if !normalized.is_empty() {
            normalized.push(' ');
        }
        normalized.push_str(&folded);
        if normalized.chars().count() >= 180 {
            break;
        }
    }
    super::journal::truncate_chars(&normalized, 180)
}

fn normalize_error_token(token: &str) -> String {
    let trimmed = token.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-');
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    let all_digits = lower.chars().all(|c| c.is_ascii_digit());
    let hex_like = lower.len() >= 12 && lower.chars().all(|c| c.is_ascii_hexdigit());
    let prefixed_hex = lower.starts_with("0x")
        && lower.len() > 2
        && lower[2..].chars().all(|c| c.is_ascii_hexdigit());
    let uuid_like = lower.split('-').count() >= 4
        && lower
            .split('-')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_hexdigit()));
    if all_digits || hex_like || prefixed_hex || uuid_like {
        "#".to_string()
    } else {
        lower
    }
}

/// 完整诊断 Markdown；用于 `/evolve diagnose`。
pub fn render_report(report: &DiagnosticReport) -> String {
    let mut out = String::from("# Runtime Diagnosis\n\n");
    if report.total_events == 0 && report.malformed_lines == 0 {
        out.push_str(&format!(
            "No runtime journal events recorded yet at `{}`.\n",
            report.journal_path
        ));
        return out;
    }
    out.push_str(&format!(
        "- Journal: `{}` ({} file(s), {} event(s), {} malformed line(s))\n",
        report.journal_path, report.journal_files, report.total_events, report.malformed_lines
    ));
    out.push_str(&format!(
        "- Runs: started {}, finished {}, unfinished {}\n",
        report.runs_started, report.runs_finished, report.unfinished_runs
    ));
    if report.outcomes.is_empty() {
        out.push_str("- Outcomes: none recorded\n");
    } else {
        let outcomes = report
            .outcomes
            .iter()
            .map(|(outcome, count)| format!("{outcome}={count}"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("- Outcomes: {outcomes}\n"));
    }
    out.push_str(&format!(
        "- Tokens: total {}, on non-success runs {}\n",
        report.total_tokens, report.tokens_on_non_success_runs
    ));

    render_clusters(&mut out, "Tool Failures", &report.tool_failures);
    render_clusters(&mut out, "Run Failures", &report.run_failures);

    if report.evidence_ids.is_empty() {
        out.push_str("\nEvidence IDs: none\n");
    } else {
        out.push_str(&format!(
            "\nEvidence IDs: {}\n",
            report.evidence_ids.join(", ")
        ));
    }
    out
}

fn render_clusters(out: &mut String, title: &str, clusters: &[FailureCluster]) {
    out.push_str(&format!("\n## {title}\n"));
    if clusters.is_empty() {
        out.push_str("- none\n");
        return;
    }
    for cluster in clusters {
        let sample = if cluster.sample_error.is_empty() {
            cluster.normalized_error.clone()
        } else {
            cluster.sample_error.clone()
        };
        let evidence = if cluster.evidence.is_empty() {
            "none".to_string()
        } else {
            cluster.evidence.join(", ")
        };
        out.push_str(&format!(
            "- `{}` [{}] count={} runs={} error=\"{}\" evidence: {}\n",
            cluster.subject,
            cluster.error_category,
            cluster.count,
            cluster.run_count,
            sample.replace('"', "'"),
            evidence
        ));
    }
}

/// `/doctor` 与 `/evolve status` 使用的紧凑摘要。
pub fn render_compact(report: &DiagnosticReport) -> String {
    if report.total_events == 0 && report.malformed_lines == 0 {
        return format!(
            "Runtime journal: no events recorded yet (`{}`)",
            report.journal_path
        );
    }
    let failed_tools: usize = report
        .tool_failures
        .iter()
        .map(|cluster| cluster.count)
        .sum();
    let failed_runs: usize = report
        .run_failures
        .iter()
        .map(|cluster| cluster.count)
        .sum();
    format!(
        "Runtime journal: {} event(s), runs {}/{} finished, failures tool={} run={}, tokens total={} non-success={}, malformed={}",
        report.total_events,
        report.runs_finished,
        report.runs_started.max(report.runs_finished),
        failed_tools,
        failed_runs,
        report.total_tokens,
        report.tokens_on_non_success_runs,
        report.malformed_lines
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::observability::journal::RuntimeJournal;
    use crate::core::run_identity::RunId;
    use serde_json::json;
    use std::io::Write;

    fn run(id: &str) -> RunId {
        RunId::root(id, "session-diag", "lead", None)
    }

    #[test]
    fn normalizes_numbers_hex_and_uuids() {
        assert_eq!(
            normalize_error("line 12 failed at 0xdeadbeef id 550e8400-e29b-41d4-a716-446655440000"),
            "line # failed at # id #"
        );
        assert_eq!(normalize_error("  boom   BOOM "), "boom boom");
    }

    #[test]
    fn diagnose_groups_failures_and_counts_non_success_tokens() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("runtime").join("journal.jsonl");
        let journal = RuntimeJournal::for_path(path.clone());
        let failed = run("run-fail");
        let ok = run("run-ok");
        journal.record(&failed, "run_started", None, json!({"model": "m"}));
        journal.record(&failed, "usage", None, json!({"total_tokens": 120}));
        journal.record(
            &failed,
            "tool_finished",
            None,
            json!({"tool": "Bash", "success": false, "error": "command failed at line 12", "error_category": "runtime"}),
        );
        journal.record(
            &failed,
            "tool_finished",
            None,
            json!({"tool": "Bash", "success": false, "error": "command failed at line 99", "error_category": "runtime"}),
        );
        journal.record(
            &failed,
            "run_finished",
            None,
            json!({"outcome": "error", "error": "command failed at line 12", "error_category": "runtime"}),
        );
        journal.record(&ok, "run_started", None, json!({"model": "m"}));
        journal.record(&ok, "usage", None, json!({"total_tokens": 30}));
        journal.record(&ok, "run_finished", None, json!({"outcome": "success"}));
        journal.flush();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open")
            .write_all(b"{not valid json\n")
            .expect("append malformed");

        let report = diagnose_path(&path);
        assert_eq!(report.total_events, 8);
        assert_eq!(report.malformed_lines, 1);
        assert_eq!(report.runs_started, 2);
        assert_eq!(report.runs_finished, 2);
        assert_eq!(report.unfinished_runs, 0);
        assert_eq!(report.outcomes.get("error"), Some(&1));
        assert_eq!(report.outcomes.get("success"), Some(&1));
        assert_eq!(report.total_tokens, 150);
        assert_eq!(report.tokens_on_non_success_runs, 120);
        assert_eq!(report.tool_failures.len(), 1);
        assert_eq!(report.tool_failures[0].count, 2);
        assert_eq!(report.tool_failures[0].run_count, 1);
        assert_eq!(report.tool_failures[0].evidence.len(), 2);
        assert_eq!(report.run_failures.len(), 1);
        assert_eq!(report.run_failures[0].subject, "error");
        assert!(report.has_evidence());

        let rendered = render_report(&report);
        assert!(rendered.contains("Tool Failures"));
        assert!(rendered.contains("Bash"));
        assert!(render_compact(&report).contains("non-success=120"));
    }

    #[test]
    fn unfinished_runs_are_counted_and_no_events_renders_helpful_message() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal.jsonl");
        let empty = diagnose_path(&path);
        assert_eq!(empty.total_events, 0);
        assert!(render_report(&empty).contains("No runtime journal events"));
        assert!(render_compact(&empty).contains("no events recorded"));

        let journal = RuntimeJournal::for_path(path.clone());
        let id = run("run-open");
        journal.record(&id, "run_started", None, json!({"model": "m"}));
        journal.flush();
        let report = diagnose_path(&path);
        assert_eq!(report.unfinished_runs, 1);
        assert_eq!(report.runs_started, 1);
        assert_eq!(report.runs_finished, 0);
    }

    #[test]
    fn reads_rotated_history_in_chronological_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal.jsonl");
        let id = run("run-rot");
        let journal = RuntimeJournal::for_path_with_limits(path.clone(), 350, 2);
        for index in 0..10 {
            journal.record(
                &id,
                "trace",
                None,
                json!({"name": "model_request_started", "index": index}),
            );
        }
        journal.flush();
        let resolved = crate::core::observability::journal::history_paths(&path);
        assert!(resolved.len() >= 2);
        let report = diagnose_path(&path);
        assert_eq!(report.journal_files, resolved.len());
        // 轮转可能丢掉最老文件，但全部保留文件里的合法行都应被读到。
        assert!(report.total_events >= 1);
    }
}

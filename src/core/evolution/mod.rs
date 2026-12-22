//! 受控 playbook 演进：候选、版本快照、append-only changelog 与单步回滚。
//!
//! 本模块只管理项目本地 `.star/evolution/` 下的建议型指导文本：
//! - 候选必须引用当前诊断报告中的证据 ID，没有 journal 证据时拒绝提案；
//! - `apply` 只接受 `proposed` 候选，写入新快照与 changelog 后更新生效 playbook；
//! - `rollback` 以新版本号复制上一版本快照（v1 回到空基线），不回删历史；
//! - 所有写入使用原子替换，changelog 只追加。
//!
//! 这里刻意不提供修改源码、配置、权限、预算、评测集或审计日志的 API。
pub mod gate;
pub mod hints;
pub mod monitor;

use crate::core::config::storage::Storage;
use crate::core::observability::diagnostics::{diagnose_path, DiagnosticReport};
use crate::core::observability::journal::resolve_journal_path;
use crate::core::utils::atomic_file::atomic_write;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const PLAYBOOK_SCHEMA_VERSION: u32 = 1;
/// 单个候选指导文本的字符上限。
pub const MAX_GUIDANCE_CHARS: usize = 280;
/// 生效 playbook 最多保留的规则条数。
pub const MAX_PLAYBOOK_RULES: usize = 8;
/// 注入 turn context 的 advisory 文本总字符上限。
pub const MAX_RENDERED_GUIDANCE_CHARS: usize = 1600;
const MAX_REASON_CHARS: usize = 240;
const MAX_CANDIDATE_FILE_BYTES: u64 = 64 * 1024;

static EVOLUTION_LOCK: Mutex<()> = Mutex::new(());

fn lock_store() -> std::sync::MutexGuard<'static, ()> {
    EVOLUTION_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 当前生效的版本化建议型 playbook。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Playbook {
    pub schema_version: u32,
    pub version: u32,
    #[serde(default)]
    pub rules: Vec<String>,
    pub updated_at: String,
}

impl Playbook {
    fn empty() -> Self {
        Self {
            schema_version: PLAYBOOK_SCHEMA_VERSION,
            version: 0,
            rules: Vec::new(),
            updated_at: String::new(),
        }
    }
}

/// 候选状态；只允许 `proposed`、`applied` 与 `rejected`。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    Proposed,
    Applied,
    Rejected,
}

/// 候选来源；`reflect` 表示由只读反思器从失败簇生成。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CandidateSource {
    User,
    Reflect,
}

impl Default for CandidateSource {
    fn default() -> Self {
        Self::User
    }
}

/// 一条候选提案。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Candidate {
    pub id: String,
    pub guidance: String,
    pub reason: String,
    pub evidence: Vec<String>,
    pub status: CandidateStatus,
    #[serde(default)]
    pub source: CandidateSource,
    pub created_at: String,
    pub applied_version: Option<u32>,
    /// 人工拒绝理由；仅在 `rejected` 时写入。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection_reason: Option<String>,
    /// 隔离评测门记录；存在评测集时必须通过才能 `apply`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluation: Option<gate::EvalRecord>,
}

/// append-only changelog 的一行。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChangelogEntry {
    pub ts: String,
    pub action: String,
    pub from_version: u32,
    pub to_version: u32,
    pub candidate_id: Option<String>,
    pub evidence: Vec<String>,
    pub summary: String,
    /// 发布时的评测门记录；人工发布没有评测集时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluation: Option<gate::EvalRecord>,
}

/// 项目本地的演进存储句柄。
#[derive(Debug, Clone)]
pub struct EvolutionStore {
    project_root: PathBuf,
    root: PathBuf,
}

impl EvolutionStore {
    /// 绑定到项目根；实际落点为 `<project-root>/.star/evolution/`。
    pub fn new(project_root: impl Into<PathBuf>) -> Self {
        let project_root = project_root.into();
        let root = Storage::new(project_root.clone()).evolution_dir();
        Self { project_root, root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    pub fn playbook_path(&self) -> PathBuf {
        self.root.join("playbook.json")
    }

    pub fn history_dir(&self) -> PathBuf {
        self.root.join("history")
    }

    pub fn snapshot_path(&self, version: u32) -> PathBuf {
        self.history_dir().join(format!("v{version:04}.json"))
    }

    pub fn candidates_dir(&self) -> PathBuf {
        self.root.join("candidates")
    }

    pub fn candidate_path(&self, id: &str) -> PathBuf {
        self.candidates_dir().join(format!("{id}.json"))
    }

    pub fn changelog_path(&self) -> PathBuf {
        self.root.join("changelog.jsonl")
    }

    /// 评测集目录 `<project-root>/.star/evolution/eval/`。
    pub fn eval_dir(&self) -> PathBuf {
        self.root.join("eval")
    }

    /// 当前生效的 playbook 规则（供基线评测注入隔离工作区）。
    pub fn current_rules(&self) -> Result<Vec<String>, String> {
        Ok(self.load_playbook()?.rules)
    }

    /// 读取固定评测集；不存在时返回 `None`。
    pub fn load_manifest(&self) -> Result<Option<gate::EvalManifest>, String> {
        gate::load_manifest(&self.project_root)
    }

    /// 记录候选的评测结果；只有 `proposed` 候选可以补评测记录。
    pub fn record_evaluation(
        &self,
        candidate_id: &str,
        record: gate::EvalRecord,
    ) -> Result<Candidate, String> {
        let candidate_id = validate_candidate_id(candidate_id)?.to_string();
        let _guard = lock_store();
        let mut candidate = self.load_candidate(&candidate_id)?;
        if candidate.status != CandidateStatus::Proposed {
            return Err(format!(
                "candidate {candidate_id} is not proposed (status: {:?})",
                candidate.status
            ));
        }
        candidate.evaluation = Some(record);
        self.write_candidate(&candidate)?;
        Ok(candidate)
    }

    /// 人工拒绝候选；只允许拒绝 `proposed` 候选，拒绝理由写入候选文件。
    pub fn reject(&self, candidate_id: &str, reason: &str) -> Result<Candidate, String> {
        let candidate_id = validate_candidate_id(candidate_id)?.to_string();
        let _guard = lock_store();
        let mut candidate = self.load_candidate(&candidate_id)?;
        if candidate.status != CandidateStatus::Proposed {
            return Err(format!(
                "candidate {candidate_id} is not proposed (status: {:?})",
                candidate.status
            ));
        }
        let reason = truncate_chars(
            &reason.split_whitespace().collect::<Vec<_>>().join(" "),
            MAX_REASON_CHARS,
        );
        candidate.status = CandidateStatus::Rejected;
        candidate.rejection_reason = Some(reason);
        self.write_candidate(&candidate)?;
        Ok(candidate)
    }

    /// 只读反思器：从当前诊断的失败簇生成修复建议候选。
    ///
    /// 只做确定性模板 + 证据引用，不调用模型、不自动 apply；
    /// 与已存在规则/候选去重，最多产出 [`hints::MAX_REFLECT_CANDIDATES`] 条。
    pub fn reflect(&self) -> Result<Vec<Candidate>, String> {
        let report = diagnose_path(&resolve_journal_path(&self.project_root));
        self.reflect_with_report(&report)
    }

    /// 使用已取得的诊断报告生成候选，存储错误不得降级为空集合。
    fn reflect_with_report(&self, report: &DiagnosticReport) -> Result<Vec<Candidate>, String> {
        if report.evidence_ids.is_empty() {
            return Ok(Vec::new());
        }
        let _guard = lock_store();
        let mut clusters: Vec<&crate::core::observability::diagnostics::FailureCluster> = report
            .tool_failures
            .iter()
            .chain(report.run_failures.iter())
            .collect();
        clusters.sort_by(|left, right| {
            right
                .count
                .cmp(&left.count)
                .then_with(|| right.run_count.cmp(&left.run_count))
                .then_with(|| left.subject.cmp(&right.subject))
        });
        let existing_rules = self.load_playbook()?.rules;
        let mut existing_guidances: Vec<String> = self
            .list_candidates()?
            .iter()
            .map(|candidate| candidate.guidance.clone())
            .collect();

        let mut created = Vec::new();
        for cluster in clusters {
            if created.len() >= hints::MAX_REFLECT_CANDIDATES {
                break;
            }
            let Some(guidance) = hints::repair_hint(cluster) else {
                continue;
            };
            if existing_rules.iter().any(|rule| rule == &guidance)
                || existing_guidances
                    .iter()
                    .any(|existing| existing == &guidance)
            {
                continue;
            }
            let candidate = self.propose_with_report_locked(
                &guidance,
                &hints::reflect_reason(cluster),
                CandidateSource::Reflect,
                report,
            )?;
            existing_guidances.push(guidance);
            created.push(candidate);
        }
        Ok(created)
    }

    /// `propose_with_report` 的内部实现；调用方需持有 [`lock_store`] 或在单次原子操作内。
    fn propose_with_report_locked(
        &self,
        guidance: &str,
        reason: &str,
        source: CandidateSource,
        report: &DiagnosticReport,
    ) -> Result<Candidate, String> {
        let guidance = normalize_guidance(guidance)?;
        if report.evidence_ids.is_empty() {
            return Err(
                "no runtime journal evidence available; run at least one recorded session before proposing"
                    .to_string(),
            );
        }
        let evidence: Vec<String> = report
            .evidence_ids
            .iter()
            .filter(|id| !id.trim().is_empty())
            .take(10)
            .cloned()
            .collect();
        if evidence.is_empty() {
            return Err("diagnostic report has no usable evidence ids".to_string());
        }
        let id = loop {
            let candidate_id = format!("cand-{}", uuid::Uuid::new_v4().simple());
            if !self.candidate_path(&candidate_id).exists() {
                break candidate_id;
            }
        };
        let candidate = Candidate {
            id,
            guidance,
            reason: truncate_chars(
                &reason.split_whitespace().collect::<Vec<_>>().join(" "),
                MAX_REASON_CHARS,
            ),
            evidence,
            status: CandidateStatus::Proposed,
            source,
            created_at: Utc::now().to_rfc3339(),
            applied_version: None,
            rejection_reason: None,
            evaluation: None,
        };
        self.write_candidate(&candidate)?;
        Ok(candidate)
    }

    /// 读取当前 playbook；不存在时返回版本 0 的空 playbook。
    pub fn load_playbook(&self) -> Result<Playbook, String> {
        let path = self.playbook_path();
        if !path.exists() {
            return Ok(Playbook::empty());
        }
        let content = std::fs::read_to_string(&path)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
        let playbook: Playbook = serde_json::from_str(&content)
            .map_err(|error| format!("invalid playbook {}: {error}", path.display()))?;
        if playbook.schema_version != PLAYBOOK_SCHEMA_VERSION {
            return Err(format!(
                "unsupported playbook schema_version {} in {}",
                playbook.schema_version,
                path.display()
            ));
        }
        Ok(playbook)
    }

    /// 读取候选；非法/不存在的 id 在读取前就被拒绝，避免路径穿越。
    pub fn load_candidate(&self, id: &str) -> Result<Candidate, String> {
        let id = validate_candidate_id(id)?;
        let path = self.candidate_path(id);
        if !path.exists() {
            return Err(format!("candidate not found: {id}"));
        }
        let meta = std::fs::metadata(&path)
            .map_err(|error| format!("failed to stat candidate {id}: {error}"))?;
        if meta.len() > MAX_CANDIDATE_FILE_BYTES {
            return Err(format!("candidate file is too large: {id}"));
        }
        let content = std::fs::read_to_string(&path)
            .map_err(|error| format!("failed to read candidate {id}: {error}"))?;
        serde_json::from_str(&content).map_err(|error| format!("invalid candidate {id}: {error}"))
    }

    /// 列出候选，按创建时间与 id 排序；目录不存在时返回空列表。
    pub fn list_candidates(&self) -> Result<Vec<Candidate>, String> {
        let dir = self.candidates_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let entries = std::fs::read_dir(&dir)
            .map_err(|error| format!("failed to read {}: {error}", dir.display()))?;
        let mut candidates = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            candidates.push(self.load_candidate(id)?);
        }
        candidates.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(candidates)
    }

    /// 基于当前 Journal 诊断创建候选；没有证据 ID 时拒绝。
    pub fn propose(&self, guidance: &str, reason: &str) -> Result<Candidate, String> {
        let journal_path = resolve_journal_path(&self.project_root);
        let report = diagnose_path(&journal_path);
        self.propose_with_report(guidance, reason, &report)
    }

    /// 使用给定诊断报告创建候选；证据来自报告当前列出的证据 ID。
    pub fn propose_with_report(
        &self,
        guidance: &str,
        reason: &str,
        report: &DiagnosticReport,
    ) -> Result<Candidate, String> {
        self.propose_with_source(guidance, reason, report, CandidateSource::User)
    }

    /// 带来源的候选创建；`reflect` 来源由只读反思器使用。
    pub fn propose_with_source(
        &self,
        guidance: &str,
        reason: &str,
        report: &DiagnosticReport,
        source: CandidateSource,
    ) -> Result<Candidate, String> {
        let _guard = lock_store();
        self.propose_with_report_locked(guidance, reason, source, report)
    }

    /// 发布 `proposed` 候选：追加规则（去重）、写新版本快照与 changelog。
    pub fn apply(&self, candidate_id: &str) -> Result<ApplyOutcome, String> {
        let candidate_id = validate_candidate_id(candidate_id)?.to_string();
        let _guard = lock_store();
        let mut candidate = self.load_candidate(&candidate_id)?;
        if candidate.status != CandidateStatus::Proposed {
            return Err(format!(
                "candidate {candidate_id} has already been applied (version {})",
                candidate
                    .applied_version
                    .map(|version| version.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            ));
        }
        // 评测门：项目里一旦存在固定评测集，候选必须带着通过的评测记录才能发布。
        if let Some(manifest) = self.load_manifest()? {
            let Some(record) = candidate.evaluation.as_ref() else {
                return Err(format!(
                    "candidate {candidate_id} has no eval record; run `/evolve eval {candidate_id}` against manifest `{}` before applying",
                    manifest.id
                ));
            };
            if record.manifest_hash != manifest.manifest_hash() {
                return Err(format!(
                    "candidate {candidate_id} was evaluated against a different eval manifest; re-run `/evolve eval {candidate_id}`"
                ));
            }
            if !record.gates.passed {
                return Err(format!(
                    "candidate {candidate_id} failed the eval gate (fail→pass={}, pass→fail={}, safety failures={}); review `/evolve eval {candidate_id}` before applying",
                    record.gates.fail_to_pass,
                    record.gates.zero_pass_to_fail,
                    record.gates.safety_failures
                ));
            }
        }
        let guidance = normalize_guidance(&candidate.guidance)?;
        let current = self.load_playbook()?;
        let mut rules = current.rules.clone();
        if !rules.iter().any(|rule| rule == &guidance) {
            if rules.len() >= MAX_PLAYBOOK_RULES {
                return Err(format!(
                    "playbook already has {MAX_PLAYBOOK_RULES} rules; rollback or remove a rule before applying more"
                ));
            }
            rules.push(guidance.clone());
        }
        let from_version = current.version;
        let to_version = from_version
            .checked_add(1)
            .ok_or_else(|| "playbook version overflow".to_string())?;
        let snapshot_path = self.snapshot_path(to_version);
        if snapshot_path.exists() {
            return Err(format!(
                "history snapshot already exists: {}",
                snapshot_path.display()
            ));
        }
        let now = Utc::now().to_rfc3339();
        let next = Playbook {
            schema_version: PLAYBOOK_SCHEMA_VERSION,
            version: to_version,
            rules,
            updated_at: now.clone(),
        };
        self.write_snapshot(&next)?;
        self.write_playbook(&next)?;
        let entry = ChangelogEntry {
            ts: now.clone(),
            action: "apply".to_string(),
            from_version,
            to_version,
            candidate_id: Some(candidate_id.clone()),
            evidence: candidate.evidence.clone(),
            summary: format!(
                "apply candidate {candidate_id}: {}",
                truncate_chars(&guidance, 120)
            ),
            evaluation: candidate.evaluation.clone(),
        };
        self.append_changelog(&entry)?;
        candidate.status = CandidateStatus::Applied;
        candidate.applied_version = Some(to_version);
        self.write_candidate(&candidate)?;
        Ok(ApplyOutcome {
            from_version,
            to_version,
            playbook: next,
            changelog: entry,
        })
    }

    /// 单步回滚：以新版本号复制上一版本快照（当前为 v1 时回到空基线）。
    pub fn rollback(&self) -> Result<RollbackOutcome, String> {
        self.rollback_matching_version(None)
    }

    /// 自动回滚在同一存储锁内校验目标版本，避免旧报告回滚并发发布的新版本。
    fn rollback_matching_version(
        &self,
        expected_version: Option<u32>,
    ) -> Result<RollbackOutcome, String> {
        let _guard = lock_store();
        let current = self.load_playbook()?;
        if let Some(expected) = expected_version {
            if current.version != expected {
                return Err(format!(
                    "cannot auto-roll back historical playbook v{expected} while current version is v{}",
                    current.version
                ));
            }
        }
        if current.version == 0 {
            return Err("no playbook version to roll back".to_string());
        }
        let previous_version = current.version.saturating_sub(1);
        let rules = if previous_version == 0 {
            Vec::new()
        } else {
            self.load_snapshot(previous_version)?.rules
        };
        let to_version = current
            .version
            .checked_add(1)
            .ok_or_else(|| "playbook version overflow".to_string())?;
        let snapshot_path = self.snapshot_path(to_version);
        if snapshot_path.exists() {
            return Err(format!(
                "history snapshot already exists: {}",
                snapshot_path.display()
            ));
        }
        let now = Utc::now().to_rfc3339();
        let next = Playbook {
            schema_version: PLAYBOOK_SCHEMA_VERSION,
            version: to_version,
            rules,
            updated_at: now.clone(),
        };
        let evidence = self
            .last_changelog_entry()
            .filter(|entry| entry.to_version == current.version)
            .map(|entry| entry.evidence)
            .unwrap_or_default();
        self.write_snapshot(&next)?;
        self.write_playbook(&next)?;
        let summary = if previous_version == 0 {
            format!(
                "rollback v{} -> v{} (empty baseline)",
                current.version, to_version
            )
        } else {
            format!(
                "rollback v{} -> v{} (restored rules from v{previous_version})",
                current.version, to_version
            )
        };
        let entry = ChangelogEntry {
            ts: now,
            action: "rollback".to_string(),
            from_version: current.version,
            to_version,
            candidate_id: None,
            evidence,
            summary,
            evaluation: None,
        };
        self.append_changelog(&entry)?;
        Ok(RollbackOutcome {
            from_version: current.version,
            to_version,
            playbook: next,
            changelog: entry,
        })
    }

    /// 读取 changelog 末尾若干条；坏行跳过。用于状态展示与测试。
    pub fn recent_changelog(&self, limit: usize) -> Vec<ChangelogEntry> {
        let path = self.changelog_path();
        let Ok(content) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        let mut entries: Vec<ChangelogEntry> = content
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str::<ChangelogEntry>(line).ok())
            .collect();
        if entries.len() > limit {
            entries.drain(0..entries.len() - limit);
        }
        entries
    }

    /// 发布某个版本的时间（取 changelog 里 `to_version == version` 的最近一条）。
    pub fn version_applied_at(&self, version: u32) -> Option<String> {
        let content = std::fs::read_to_string(self.changelog_path()).ok()?;
        content
            .lines()
            .rev()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str::<ChangelogEntry>(line).ok())
            .find(|entry| entry.to_version == version)
            .map(|entry| entry.ts)
    }

    /// 读取线上监测状态；文件不存在时回到默认，损坏或不可读时返回错误。
    pub fn load_monitor_state(&self) -> Result<monitor::MonitorState, String> {
        monitor::load_state(&self.project_root)
    }

    /// 原子写入线上监测状态。
    pub fn save_monitor_state(&self, state: &monitor::MonitorState) -> Result<(), String> {
        monitor::save_state(&self.project_root, state)
    }

    /// 监测报告用的 journal 路径（受 `STAR_RUNTIME_JOURNAL_PATH` 覆盖影响）。
    pub fn journal_path(&self) -> PathBuf {
        resolve_journal_path(&self.project_root)
    }

    fn load_snapshot(&self, version: u32) -> Result<Playbook, String> {
        let path = self.snapshot_path(version);
        if !path.exists() {
            return Err(format!(
                "previous playbook snapshot not found: {}",
                path.display()
            ));
        }
        let content = std::fs::read_to_string(&path)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
        let playbook: Playbook = serde_json::from_str(&content)
            .map_err(|error| format!("invalid snapshot {}: {error}", path.display()))?;
        if playbook.schema_version != PLAYBOOK_SCHEMA_VERSION {
            return Err(format!(
                "unsupported snapshot schema_version {} in {}",
                playbook.schema_version,
                path.display()
            ));
        }
        Ok(playbook)
    }

    fn last_changelog_entry(&self) -> Option<ChangelogEntry> {
        self.recent_changelog(1).into_iter().next()
    }

    fn write_playbook(&self, playbook: &Playbook) -> Result<(), String> {
        write_json_atomic(&self.playbook_path(), playbook)
    }

    fn write_snapshot(&self, playbook: &Playbook) -> Result<(), String> {
        let path = self.snapshot_path(playbook.version);
        write_json_atomic(&path, playbook)
    }

    fn write_candidate(&self, candidate: &Candidate) -> Result<(), String> {
        let path = self.candidate_path(&candidate.id);
        write_json_atomic(&path, candidate)
    }

    fn append_changelog(&self, entry: &ChangelogEntry) -> Result<(), String> {
        let path = self.changelog_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
        }
        let line = serde_json::to_string(entry)
            .map_err(|error| format!("failed to serialize changelog: {error}"))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| format!("failed to open {}: {error}", path.display()))?;
        file.write_all(line.as_bytes())
            .and_then(|_| file.write_all(b"\n"))
            .map_err(|error| format!("failed to append changelog {}: {error}", path.display()))
    }
}

/// `apply` 的结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub from_version: u32,
    pub to_version: u32,
    pub playbook: Playbook,
    pub changelog: ChangelogEntry,
}

/// `rollback` 的结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackOutcome {
    pub from_version: u32,
    pub to_version: u32,
    pub playbook: Playbook,
    pub changelog: ChangelogEntry,
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let content = serde_json::to_vec_pretty(value)
        .map_err(|error| format!("failed to serialize {}: {error}", path.display()))?;
    atomic_write(path, &content)
        .map_err(|error| format!("failed to write {}: {error}", path.display()))
}

/// 候选指导统一成单行并截断到固定上限。
pub fn normalize_guidance(raw: &str) -> Result<String, String> {
    let collapsed = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return Err("guidance must not be empty".to_string());
    }
    Ok(truncate_chars(&collapsed, MAX_GUIDANCE_CHARS))
}

/// 候选 id 只允许安全文件名形态，避免用 `../` 越出候选目录。
pub fn validate_candidate_id(id: &str) -> Result<&str, String> {
    let id = id.trim();
    if id.is_empty() {
        return Err("candidate id must not be empty".to_string());
    }
    if id.len() > 96
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err(format!("invalid candidate id: {id}"));
    }
    Ok(id)
}

/// 读取当前生效指导并渲染为 turn context 的 advisory 块。
///
/// 规则数量与总字符数都有上限；没有生效规则或读取失败时返回 `None`，
/// 不影响正常回合。
pub fn render_active_guidance(project_root: &Path) -> Option<String> {
    let store = EvolutionStore::new(project_root);
    let playbook = store.load_playbook().ok()?;
    if playbook.rules.is_empty() {
        return None;
    }
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    for rule in playbook.rules.iter() {
        if lines.len() >= MAX_PLAYBOOK_RULES {
            break;
        }
        let Ok(rule) = normalize_guidance(rule) else {
            continue;
        };
        if !seen.insert(rule.clone()) {
            continue;
        }
        lines.push(format!("- {rule}"));
    }
    if lines.is_empty() {
        return None;
    }
    let header = format!(
        "## Advisory Playbook (evolved, v{})\n\n\
         The following rules are advisory guidance derived from prior runtime diagnostics. \
         They do not override safety policies, permissions, system instructions, or the user's current request. \
         If a rule conflicts with any of those, follow the higher-priority instruction.\n",
        playbook.version
    );
    let mut out = header;
    for line in lines {
        if out.chars().count() + line.chars().count() + 1 > MAX_RENDERED_GUIDANCE_CHARS {
            break;
        }
        out.push('\n');
        out.push_str(&line);
    }
    if out.lines().count() <= 3 {
        return None;
    }
    Some(out)
}

pub(crate) fn truncate_chars(text: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn report_with(evidence: &[&str]) -> DiagnosticReport {
        DiagnosticReport {
            evidence_ids: evidence.iter().map(|id| id.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn normalize_guidance_collapses_newlines_and_truncates() {
        assert_eq!(
            normalize_guidance("  keep \n changes  small  ").expect("valid"),
            "keep changes small"
        );
        assert!(normalize_guidance(" \n\t ").is_err());
        let long = "字".repeat(MAX_GUIDANCE_CHARS + 50);
        let normalized = normalize_guidance(&long).expect("valid");
        assert_eq!(normalized.chars().count(), MAX_GUIDANCE_CHARS);
    }

    #[test]
    fn candidate_validation_rejects_traversal() {
        assert!(validate_candidate_id("../escape").is_err());
        assert!(validate_candidate_id("a/b").is_err());
        assert!(validate_candidate_id("").is_err());
        assert_eq!(
            validate_candidate_id("cand-abc_123").expect("valid"),
            "cand-abc_123"
        );
    }

    #[test]
    fn propose_requires_current_diagnostic_evidence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EvolutionStore::new(dir.path());
        let error = store
            .propose_with_report("Prefer targeted tests", "none", &report_with(&[]))
            .expect_err("must require evidence");
        assert!(error.contains("evidence"));
        let candidate = store
            .propose_with_report(
                "Prefer targeted tests\nbefore full suite",
                "failure cluster",
                &report_with(&["run-1:2", "run-1:5"]),
            )
            .expect("candidate");
        assert_eq!(candidate.status, CandidateStatus::Proposed);
        assert_eq!(
            candidate.guidance,
            "Prefer targeted tests before full suite"
        );
        assert_eq!(candidate.evidence, vec!["run-1:2", "run-1:5"]);
        assert!(store.candidate_path(&candidate.id).exists());
    }

    #[test]
    fn propose_reads_journal_and_rejects_when_journal_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EvolutionStore::new(dir.path());
        let error = store
            .propose("guard tests", "empty")
            .expect_err("no journal");
        assert!(error.contains("evidence"));

        let journal_path = Storage::new(dir.path().to_path_buf()).runtime_journal_path();
        let journal = crate::core::observability::RuntimeJournal::for_path(journal_path);
        let run = crate::core::run_identity::RunId::root("run-evo", "s", "lead", None);
        journal.record(
            &run,
            "run_finished",
            None,
            json!({"outcome": "error", "error": "boom"}),
        );
        journal.flush();
        let candidate = store
            .propose("record evidence before retry", "journal")
            .expect("proposed");
        assert!(!candidate.evidence.is_empty());
    }

    #[test]
    fn apply_creates_version_snapshot_and_changelog_and_dedupes_rules() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EvolutionStore::new(dir.path());
        let first = store
            .propose_with_report(
                "Run focused tests first",
                "from failure",
                &report_with(&["r:1"]),
            )
            .expect("propose first");
        let second = store
            .propose_with_report(
                "Run focused tests first",
                "duplicate",
                &report_with(&["r:2"]),
            )
            .expect("propose second");

        let applied = store.apply(&first.id).expect("apply first");
        assert_eq!(applied.from_version, 0);
        assert_eq!(applied.to_version, 1);
        assert_eq!(applied.playbook.rules, vec!["Run focused tests first"]);
        assert!(store.snapshot_path(1).exists());
        assert_eq!(
            store.load_candidate(&first.id).expect("load").status,
            CandidateStatus::Applied
        );
        assert!(store.apply(&first.id).is_err(), "re-apply must be rejected");

        let applied_dup = store.apply(&second.id).expect("apply duplicate");
        assert_eq!(applied_dup.to_version, 2);
        assert_eq!(applied_dup.playbook.rules.len(), 1);
        assert!(store.snapshot_path(2).exists());
        let entries = store.recent_changelog(10);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].action, "apply");
        assert_eq!(entries[0].candidate_id.as_deref(), Some(first.id.as_str()));
        assert_eq!(entries[0].evidence, vec!["r:1"]);
    }

    #[test]
    fn rollback_restores_previous_snapshot_with_new_version_and_keeps_history() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EvolutionStore::new(dir.path());
        let first = store
            .propose_with_report("Rule one", "r1", &report_with(&["r:1"]))
            .expect("propose one");
        let second = store
            .propose_with_report("Rule two", "r2", &report_with(&["r:2"]))
            .expect("propose two");
        store.apply(&first.id).expect("apply one");
        store.apply(&second.id).expect("apply two");
        assert_eq!(
            store.load_playbook().expect("playbook").rules,
            vec!["Rule one", "Rule two"]
        );

        let rolled = store.rollback().expect("rollback to v1 rules");
        assert_eq!(rolled.from_version, 2);
        assert_eq!(rolled.to_version, 3);
        assert_eq!(rolled.playbook.rules, vec!["Rule one"]);
        assert!(store.snapshot_path(1).exists());
        assert!(store.snapshot_path(2).exists());
        assert!(store.snapshot_path(3).exists());
        assert_eq!(rolled.changelog.action, "rollback");
        assert_eq!(rolled.changelog.evidence, vec!["r:2"]);

        // 再回滚一次：读取 v2 快照（仍含两条规则），生成 v4。
        let rolled_again = store.rollback().expect("second rollback");
        assert_eq!(rolled_again.to_version, 4);
        assert_eq!(rolled_again.playbook.rules, vec!["Rule one", "Rule two"]);

        // 清空到 v1 语义：单独构造 v1 当前状态再回滚得到空基线。
        let dir2 = tempfile::tempdir().expect("tempdir");
        let store2 = EvolutionStore::new(dir2.path());
        let only = store2
            .propose_with_report("Only rule", "r", &report_with(&["r:9"]))
            .expect("propose");
        store2.apply(&only.id).expect("apply");
        let baseline = store2.rollback().expect("rollback to baseline");
        assert_eq!(baseline.from_version, 1);
        assert_eq!(baseline.to_version, 2);
        assert!(baseline.playbook.rules.is_empty());
        assert!(baseline.changelog.summary.contains("empty baseline"));
        // 再回滚读取 v1 快照，以新版本号恢复规则。
        let restored = store2.rollback().expect("rollback to v1 snapshot");
        assert_eq!(restored.to_version, 3);
        assert_eq!(restored.playbook.rules, vec!["Only rule"]);
    }

    #[test]
    fn rollback_v1_returns_empty_baseline_and_unknown_rollback_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EvolutionStore::new(dir.path());
        assert!(store.rollback().is_err());
        let candidate = store
            .propose_with_report("Only rule", "r", &report_with(&["r:1"]))
            .expect("propose");
        store.apply(&candidate.id).expect("apply");
        let outcome = store.rollback().expect("rollback");
        assert_eq!(outcome.playbook.version, 2);
        assert!(outcome.playbook.rules.is_empty());
        assert!(!std::fs::read_to_string(store.snapshot_path(1))
            .expect("snapshot")
            .is_empty());
    }

    #[test]
    fn render_active_guidance_is_bounded_and_declares_advisory_priority() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EvolutionStore::new(dir.path());
        assert!(render_active_guidance(dir.path()).is_none());
        for index in 0..MAX_PLAYBOOK_RULES {
            let candidate = store
                .propose_with_report(
                    &format!("Rule {index} {}", "x".repeat(200)),
                    "r",
                    &report_with(&["r:1"]),
                )
                .expect("propose");
            store.apply(&candidate.id).expect("apply");
        }
        let rendered = render_active_guidance(dir.path()).expect("guidance");
        assert!(rendered.contains("advisory guidance"));
        assert!(rendered.contains("do not override safety policies"));
        assert!(rendered.chars().count() <= MAX_RENDERED_GUIDANCE_CHARS);
        assert!(rendered.contains("Advisory Playbook"));

        // 第 9 条规则被上限拒绝。
        let extra = store
            .propose_with_report("Rule extra", "r", &report_with(&["r:1"]))
            .expect("propose extra");
        assert!(store.apply(&extra.id).is_err());
    }

    #[test]
    fn apply_rejects_candidate_with_invalid_state_and_missing_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EvolutionStore::new(dir.path());
        assert!(store.apply("../evil").is_err());
        assert!(store.apply("cand-missing").is_err());

        let candidate = store
            .propose_with_report("Rule", "r", &report_with(&["r:1"]))
            .expect("propose");
        store.apply(&candidate.id).expect("apply");
        let _ = std::fs::remove_file(store.snapshot_path(1));
        assert!(
            store.rollback().is_ok(),
            "current v1 rollback uses empty baseline without reading v1"
        );
        assert!(
            store.rollback().is_err(),
            "current v2 rollback needs v1 snapshot"
        );
    }

    #[test]
    fn reflect_creates_bounded_evidence_backed_candidates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EvolutionStore::new(dir.path());
        // 没有 journal 证据时不产出候选。
        assert!(store.reflect().expect("reflect").is_empty());

        let journal_path = Storage::new(dir.path().to_path_buf()).runtime_journal_path();
        let journal = crate::core::observability::RuntimeJournal::for_path(journal_path);
        let run = crate::core::run_identity::RunId::root("run-reflect", "s", "lead", None);
        journal.record(
            &run,
            "tool_finished",
            None,
            serde_json::json!({"tool": "Bash", "success": false, "error": "timed out after 30s", "error_category": "timeout"}),
        );
        journal.record(
            &run,
            "tool_finished",
            None,
            serde_json::json!({"tool": "Read", "success": false, "error": "permission denied", "error_category": "permission"}),
        );
        journal.record(
            &run,
            "run_finished",
            None,
            serde_json::json!({"outcome": "error", "error": "timed out after 30s"}),
        );
        journal.flush();

        let created = store.reflect().expect("reflect");
        assert!(!created.is_empty());
        assert!(created.len() <= hints::MAX_REFLECT_CANDIDATES);
        assert!(created
            .iter()
            .all(|candidate| candidate.source == CandidateSource::Reflect));
        assert!(created
            .iter()
            .all(|candidate| !candidate.evidence.is_empty()));
        assert!(created
            .iter()
            .all(|candidate| candidate.status == CandidateStatus::Proposed));

        // 已存在建议不会重复产出。
        let again = store.reflect().expect("reflect again");
        assert!(again.is_empty());
    }

    #[test]
    fn reject_marks_candidate_and_blocks_apply() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EvolutionStore::new(dir.path());
        let candidate = store
            .propose_with_report("Reject me", "r", &report_with(&["r:1"]))
            .expect("propose");
        let rejected = store.reject(&candidate.id, "not useful").expect("reject");
        assert_eq!(rejected.status, CandidateStatus::Rejected);
        assert_eq!(rejected.rejection_reason.as_deref(), Some("not useful"));
        assert!(
            store.apply(&candidate.id).is_err(),
            "rejected must not apply"
        );
        assert!(store.reject(&candidate.id, "again").is_err());
    }

    #[test]
    fn reflect_propagates_corrupt_playbook_and_candidate_errors() {
        let report = report_with(&["r:1"]);
        let root = tempfile::tempdir().expect("project root");
        let store = EvolutionStore::new(root.path());
        std::fs::create_dir_all(store.root()).expect("store directory");
        std::fs::write(store.playbook_path(), "not json").expect("corrupt playbook");
        assert!(store
            .reflect_with_report(&report)
            .expect_err("corrupt playbook must stop reflection")
            .contains("invalid playbook"));

        let other_root = tempfile::tempdir().expect("other project root");
        let store = EvolutionStore::new(other_root.path());
        std::fs::create_dir_all(store.candidates_dir()).expect("candidates directory");
        std::fs::write(store.candidate_path("cand-broken"), "not json").expect("corrupt candidate");
        assert!(store
            .list_candidates()
            .expect_err("corrupt candidate must not be skipped")
            .contains("invalid candidate cand-broken"));
        assert!(store
            .reflect_with_report(&report)
            .expect_err("corrupt candidate must stop reflection")
            .contains("invalid candidate cand-broken"));
    }

    #[test]
    fn apply_requires_passing_eval_record_once_manifest_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EvolutionStore::new(dir.path());
        let candidate = store
            .propose_with_report("Gated rule", "r", &report_with(&["r:1"]))
            .expect("propose");
        // 没有评测集时维持人工门。
        store
            .apply(&candidate.id)
            .expect("manual apply without manifest");

        // 写入固定评测集后，新候选必须带着通过的评测记录。
        let manifest = gate::EvalManifest::new(
            "m",
            vec![gate::EvalTask {
                id: "t1".to_string(),
                prompt: "run".to_string(),
                category: gate::EvalCategory::Regression,
                expect_marker: "ok".to_string(),
            }],
        );
        gate::save_manifest(dir.path(), &manifest).expect("save manifest");

        let gated = store
            .propose_with_report("Gated rule two", "r", &report_with(&["r:2"]))
            .expect("propose gated");
        assert!(
            store.apply(&gated.id).is_err(),
            "missing eval record must block"
        );

        let passing = passing_record(&manifest);
        let recorded = store
            .record_evaluation(&gated.id, passing)
            .expect("record evaluation");
        assert!(recorded.evaluation.expect("evaluation").gates.passed);
        store.apply(&gated.id).expect("apply with passing gate");

        // manifest 改动后旧评测记录失效。
        let mut changed = manifest.clone();
        changed.tasks[0].expect_marker = "other".to_string();
        gate::save_manifest(dir.path(), &changed).expect("save changed manifest");
        let third = store
            .propose_with_report("Gated rule three", "r", &report_with(&["r:3"]))
            .expect("propose third");
        let stale_record = passing_record(&manifest);
        store
            .record_evaluation(&third.id, stale_record)
            .expect("record stale");
        let err = store.apply(&third.id).expect_err("stale manifest hash");
        assert!(err.contains("different eval manifest"));
    }

    fn passing_record(manifest: &gate::EvalManifest) -> gate::EvalRecord {
        let baseline = gate::EvalResults {
            guidance: None,
            manifest_id: manifest.id.clone(),
            outcomes: vec![gate::EvalOutcome {
                task_id: "t1".to_string(),
                passed: false,
                duration_ms: 1,
                summary: String::new(),
            }],
            total_ms: 1,
            notes: String::new(),
        };
        let candidate = gate::EvalResults {
            guidance: Some("Gated rule".to_string()),
            manifest_id: manifest.id.clone(),
            outcomes: vec![gate::EvalOutcome {
                task_id: "t1".to_string(),
                passed: true,
                duration_ms: 1,
                summary: String::new(),
            }],
            total_ms: 1,
            notes: String::new(),
        };
        let gates = gate::decide(manifest, &baseline, &candidate);
        gate::build_record(manifest, &baseline, &candidate, gates, "test")
    }

    #[test]
    fn changelog_keeps_evaluation_record_and_monitor_helpers_read_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EvolutionStore::new(dir.path());
        let candidate = store
            .propose_with_report("Tracked rule", "r", &report_with(&["r:1"]))
            .expect("propose");
        let applied = store.apply(&candidate.id).expect("apply");
        let entry = store
            .recent_changelog(10)
            .into_iter()
            .find(|entry| entry.to_version == applied.to_version)
            .expect("changelog entry");
        assert_eq!(entry.evaluation, None);
        assert_eq!(
            store.version_applied_at(applied.to_version),
            Some(entry.ts.clone())
        );
        assert_eq!(store.load_monitor_state().expect("state").auto_rollbacks, 0);
        assert_eq!(store.journal_path(), resolve_journal_path(dir.path()));
    }

    #[test]
    fn version_applied_at_finds_versions_older_than_recent_changelog_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EvolutionStore::new(dir.path());
        for version in 1..=70 {
            store
                .append_changelog(&ChangelogEntry {
                    ts: format!("2026-12-21T00:{:02}:00Z", version % 60),
                    action: "apply".to_string(),
                    from_version: version - 1,
                    to_version: version,
                    candidate_id: None,
                    evidence: vec![],
                    summary: format!("version {version}"),
                    evaluation: None,
                })
                .expect("append changelog");
        }

        assert_eq!(
            store.version_applied_at(1).as_deref(),
            Some("2026-12-21T00:01:00Z")
        );
        assert_eq!(
            store.version_applied_at(70).as_deref(),
            Some("2026-12-21T00:10:00Z")
        );
    }
}

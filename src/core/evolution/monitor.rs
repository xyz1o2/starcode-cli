//! 线上监测与自动回滚：发布后按时间窗比较新版本与基线的运行指标。
//!
//! 设计约束：
//! - 指标只来自 Runtime Journal 的确定性聚合，不调用模型；
//! - 回归判定是纯函数 [`evaluate_regression`]，阈值来自 [`MonitorConfig`]（可用环境变量覆盖）；
//! - 自动回滚必须显式开启（`STAR_EVOLUTION_MONITOR_AUTO_ROLLBACK=1` 或命令 `--auto-rollback`），
//!   并且每次触发都写入一条 rollback changelog，历史只追加；
//! - 监测只读 journal 与 changelog，不修改源码、权限、预算、评测集或审计日志。
use crate::core::config::storage::Storage;
use crate::core::observability::diagnostics::read_journal;
use crate::core::observability::journal::JournalEvent;
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const MONITOR_SCHEMA_VERSION: u32 = 1;
/// 默认基线窗口（发布前多久的 journal）。
pub const DEFAULT_BASELINE_HOURS: i64 = 24;
/// 默认发布后窗口（发布后多久的 journal）。
pub const DEFAULT_POST_HOURS: i64 = 24;
/// 窗口内至少需要的运行数，样本太少不做回归判定。
pub const DEFAULT_MIN_RUNS: usize = 10;
/// 允许的最大成功率跌幅（百分比点）。
pub const DEFAULT_MAX_SUCCESS_DROP: f64 = 20.0;
/// 允许的最大失败簇计数增幅（倍数）。
pub const DEFAULT_MAX_FAILURE_GROWTH: f64 = 1.5;
/// 允许的每成功任务 token 增长倍数。
pub const DEFAULT_MAX_TOKEN_GROWTH: f64 = 1.5;
/// 允许的平均回合数增长倍数。
pub const DEFAULT_MAX_TURN_GROWTH: f64 = 1.5;
/// 监测状态里保留的历史报告条数。
pub const MAX_MONITOR_HISTORY: usize = 5;
/// 自动监测的最短检查间隔（秒）。
pub const DEFAULT_CHECK_INTERVAL_SECS: u64 = 60;

static MONITOR_CHECK_LOCK: Mutex<()> = Mutex::new(());

/// 监测阈值配置。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MonitorConfig {
    pub baseline_hours: i64,
    pub post_hours: i64,
    pub min_runs: usize,
    pub max_success_drop: f64,
    pub max_failure_growth: f64,
    pub max_token_growth: f64,
    pub max_turn_growth: f64,
    pub check_interval_secs: u64,
    pub auto_rollback: bool,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            baseline_hours: DEFAULT_BASELINE_HOURS,
            post_hours: DEFAULT_POST_HOURS,
            min_runs: DEFAULT_MIN_RUNS,
            max_success_drop: DEFAULT_MAX_SUCCESS_DROP,
            max_failure_growth: DEFAULT_MAX_FAILURE_GROWTH,
            max_token_growth: DEFAULT_MAX_TOKEN_GROWTH,
            max_turn_growth: DEFAULT_MAX_TURN_GROWTH,
            check_interval_secs: DEFAULT_CHECK_INTERVAL_SECS,
            auto_rollback: false,
        }
    }
}

impl MonitorConfig {
    /// 从环境变量构造；非法值回退到默认，避免监测静默失效。
    pub fn from_env() -> Self {
        let mut config = Self::default();
        config.baseline_hours = env_i64(
            "STAR_EVOLUTION_MONITOR_BASELINE_HOURS",
            config.baseline_hours,
        );
        config.post_hours = env_i64("STAR_EVOLUTION_MONITOR_POST_HOURS", config.post_hours);
        config.min_runs = env_usize("STAR_EVOLUTION_MONITOR_MIN_RUNS", config.min_runs);
        config.max_success_drop = env_f64(
            "STAR_EVOLUTION_MONITOR_MAX_SUCCESS_DROP",
            config.max_success_drop,
        );
        config.max_failure_growth = env_f64(
            "STAR_EVOLUTION_MONITOR_MAX_FAILURE_GROWTH",
            config.max_failure_growth,
        );
        config.max_token_growth = env_f64(
            "STAR_EVOLUTION_MONITOR_MAX_TOKEN_GROWTH",
            config.max_token_growth,
        );
        config.max_turn_growth = env_f64(
            "STAR_EVOLUTION_MONITOR_MAX_TURN_GROWTH",
            config.max_turn_growth,
        );
        config.check_interval_secs = env_u64(
            "STAR_EVOLUTION_MONITOR_CHECK_INTERVAL_SECS",
            config.check_interval_secs,
        );
        config.auto_rollback = env_bool("STAR_EVOLUTION_MONITOR_AUTO_ROLLBACK", false);
        config.baseline_hours = config.baseline_hours.max(1);
        config.post_hours = config.post_hours.max(1);
        config
    }
}

/// 自动监测开关；默认关闭，避免项目每回合都扫描本地 journal。
pub fn monitor_enabled_from_env() -> bool {
    env_bool("STAR_EVOLUTION_MONITOR_ENABLED", false)
}

/// 一个时间窗内的运行指标。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VersionMetrics {
    pub window: String,
    pub from_ts: String,
    pub to_ts: String,
    pub runs: usize,
    pub successes: usize,
    pub success_rate: f64,
    pub tokens_total: u64,
    pub tokens_per_success: f64,
    pub average_turns: f64,
    pub failure_clusters: BTreeMap<String, usize>,
}

/// 监测判定。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MonitorDecision {
    pub regressed: bool,
    pub reasons: Vec<String>,
}

/// 一次版本监测报告。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MonitorReport {
    pub version: u32,
    pub applied_at: Option<String>,
    pub baseline: Option<VersionMetrics>,
    pub post: Option<VersionMetrics>,
    pub decision: MonitorDecision,
    pub checked_at: String,
}

/// 监测状态：记录最近一次检查，避免重复触发自动回滚。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MonitorState {
    pub schema_version: u32,
    pub last_checked_version: Option<u32>,
    pub last_checked_at: String,
    pub auto_rollbacks: usize,
    #[serde(default)]
    pub last_auto_rollback_from_version: Option<u32>,
    pub history: Vec<MonitorReport>,
}

impl Default for MonitorState {
    fn default() -> Self {
        Self {
            schema_version: MONITOR_SCHEMA_VERSION,
            last_checked_version: None,
            last_checked_at: String::new(),
            auto_rollbacks: 0,
            last_auto_rollback_from_version: None,
            history: Vec::new(),
        }
    }
}

/// 纯回归判定：样本不足返回“不判定”，否则按阈值比较。
pub fn evaluate_regression(
    baseline: &VersionMetrics,
    post: &VersionMetrics,
    config: &MonitorConfig,
) -> MonitorDecision {
    let mut reasons = Vec::new();
    if post.runs < config.min_runs || baseline.runs < config.min_runs {
        reasons.push(format!(
            "insufficient samples: baseline={} post={} (min {})",
            baseline.runs, post.runs, config.min_runs
        ));
        return MonitorDecision {
            regressed: false,
            reasons,
        };
    }
    let drop = baseline.success_rate - post.success_rate;
    if drop > config.max_success_drop {
        reasons.push(format!(
            "success rate dropped {drop:.1} points (baseline {:.1} -> post {:.1})",
            baseline.success_rate, post.success_rate
        ));
    }
    let growth = failure_growth(baseline, post);
    if growth > config.max_failure_growth {
        reasons.push(format!(
            "failure clusters grew by {growth:.2}x (baseline {} -> post {})",
            baseline.failure_clusters.values().sum::<usize>(),
            post.failure_clusters.values().sum::<usize>()
        ));
    }
    let token_growth = ratio(baseline.tokens_per_success, post.tokens_per_success);
    if token_growth > config.max_token_growth {
        reasons.push(format!(
            "tokens per success grew by {token_growth:.2}x (baseline {:.1} -> post {:.1})",
            baseline.tokens_per_success, post.tokens_per_success
        ));
    }
    let turn_growth = ratio(baseline.average_turns, post.average_turns);
    if turn_growth > config.max_turn_growth {
        reasons.push(format!(
            "average turns grew by {turn_growth:.2}x (baseline {:.2} -> post {:.2})",
            baseline.average_turns, post.average_turns
        ));
    }
    MonitorDecision {
        regressed: !reasons.is_empty(),
        reasons,
    }
}

/// 在一次回合终态后检查当前 playbook 版本并持久化监测结果。
///
/// 调用方应把此函数放进 `spawn_blocking`。样本不足时照样记录报告，但不触发回滚；
/// 自动回滚按版本去重，同一版本最多触发一次。
pub fn check_latest_version(
    project_root: &Path,
    config: &MonitorConfig,
) -> Result<Option<MonitorReport>, String> {
    let _guard = MONITOR_CHECK_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let store = crate::core::evolution::EvolutionStore::new(project_root);
    let playbook = store.load_playbook()?;
    if playbook.version == 0 {
        return Ok(None);
    }
    let mut state = store.load_monitor_state()?;
    if !check_interval_elapsed(&state, playbook.version, config.check_interval_secs) {
        return Ok(None);
    }
    let report = report_for_version(&store, playbook.version, config)?;
    persist_report_locked(&store, &report, config, &mut state)?;
    Ok(Some(report))
}

/// 为指定 playbook 版本生成监测报告；手动命令和自动触发共用此入口。
pub fn report_for_version(
    store: &crate::core::evolution::EvolutionStore,
    version: u32,
    config: &MonitorConfig,
) -> Result<MonitorReport, String> {
    let Some(applied_at) = store.version_applied_at(version) else {
        return Ok(MonitorReport {
            version,
            applied_at: None,
            baseline: None,
            post: None,
            decision: MonitorDecision {
                regressed: false,
                reasons: vec!["no changelog entry found for this version".to_string()],
            },
            checked_at: Utc::now().to_rfc3339(),
        });
    };
    let applied = applied_at
        .parse::<chrono::DateTime<chrono::Utc>>()
        .map_err(|error| format!("invalid playbook timestamp {applied_at}: {error}"))?;
    let baseline_span = Duration::try_hours(config.baseline_hours)
        .filter(|span| *span > Duration::zero())
        .ok_or_else(|| "invalid monitor baseline window hours".to_string())?;
    let post_span = Duration::try_hours(config.post_hours)
        .filter(|span| *span > Duration::zero())
        .ok_or_else(|| "invalid monitor post window hours".to_string())?;
    let baseline_start = applied
        .checked_sub_signed(baseline_span)
        .ok_or_else(|| "monitor baseline window is out of range".to_string())?;
    let post_end = applied
        .checked_add_signed(post_span)
        .ok_or_else(|| "monitor post window is out of range".to_string())?;
    let now = Utc::now();
    let journal_events = read_journal(&store.journal_path()).events;
    let baseline =
        collect_metrics_from_events(&journal_events, baseline_start, applied, "baseline");
    let post = collect_metrics_from_events(&journal_events, applied, now.min(post_end), "post");
    Ok(MonitorReport {
        version,
        applied_at: Some(applied.to_rfc3339()),
        decision: evaluate_regression(&baseline, &post, config),
        baseline: Some(baseline),
        post: Some(post),
        checked_at: now.to_rfc3339(),
    })
}

/// 持久化报告，并在策略允许时执行一次自动回滚。
pub fn persist_report(
    store: &crate::core::evolution::EvolutionStore,
    report: &MonitorReport,
    config: &MonitorConfig,
) -> Result<Option<crate::core::evolution::RollbackOutcome>, String> {
    let _guard = MONITOR_CHECK_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut state = store.load_monitor_state()?;
    persist_report_locked(store, report, config, &mut state)
}

fn persist_report_locked(
    store: &crate::core::evolution::EvolutionStore,
    report: &MonitorReport,
    config: &MonitorConfig,
    state: &mut MonitorState,
) -> Result<Option<crate::core::evolution::RollbackOutcome>, String> {
    let already_rolled_back = state.last_auto_rollback_from_version == Some(report.version);
    let rollback = if report.decision.regressed && config.auto_rollback && !already_rolled_back {
        let outcome = store.rollback_matching_version(Some(report.version))?;
        state.auto_rollbacks = state.auto_rollbacks.saturating_add(1);
        state.last_auto_rollback_from_version = Some(report.version);
        Some(outcome)
    } else {
        None
    };
    state.last_checked_version = Some(report.version);
    state.last_checked_at = report.checked_at.clone();
    state.history.push(report.clone());
    store.save_monitor_state(state)?;
    Ok(rollback)
}

fn check_interval_elapsed(state: &MonitorState, version: u32, interval_secs: u64) -> bool {
    if state.last_checked_version != Some(version) {
        return true;
    }
    let Some(last) = chrono::DateTime::parse_from_rfc3339(&state.last_checked_at).ok() else {
        return true;
    };
    Utc::now()
        .signed_duration_since(last.with_timezone(&Utc))
        .to_std()
        .map(|elapsed| elapsed.as_secs() >= interval_secs)
        .unwrap_or(false)
}

/// 失败簇计数增幅：基线为 0 时，只要发布后出现失败就视为增长。
fn failure_growth(baseline: &VersionMetrics, post: &VersionMetrics) -> f64 {
    let baseline_total = baseline.failure_clusters.values().sum::<usize>();
    let post_total = post.failure_clusters.values().sum::<usize>();
    if baseline_total == 0 {
        return if post_total == 0 { 1.0 } else { f64::INFINITY };
    }
    post_total as f64 / baseline_total as f64
}

fn ratio(baseline: f64, post: f64) -> f64 {
    if baseline <= 0.0 {
        return if post <= 0.0 { 1.0 } else { f64::INFINITY };
    }
    post / baseline
}

/// 收集时间窗内的运行指标。
pub fn collect_metrics(
    journal_path: &Path,
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
    window: &str,
) -> VersionMetrics {
    let events = read_journal(journal_path).events;
    collect_metrics_from_events(&events, from, to, window)
}

fn collect_metrics_from_events(
    all_events: &[JournalEvent],
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
    window: &str,
) -> VersionMetrics {
    let events: Vec<&JournalEvent> = all_events
        .iter()
        .filter(|event| {
            event
                .ts
                .parse::<chrono::DateTime<chrono::Utc>>()
                .map(|ts| ts >= from && ts < to)
                .unwrap_or(false)
        })
        .collect();
    let mut finished: BTreeMap<String, String> = BTreeMap::new();
    let mut tokens_by_run: BTreeMap<String, u64> = BTreeMap::new();
    let mut turns_by_run: BTreeMap<String, u32> = BTreeMap::new();
    let mut failure_clusters: BTreeMap<String, usize> = BTreeMap::new();

    for event in &events {
        if let Some(turn) = event.turn {
            let max_turn = turns_by_run.entry(event.run_id.clone()).or_insert(0);
            *max_turn = (*max_turn).max(turn);
        }
        if event.event == "run_finished" {
            let outcome = event
                .data
                .get("outcome")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown");
            finished.insert(event.run_id.clone(), outcome.to_string());
        }
        if event.event == "usage" {
            let tokens = crate::core::observability::diagnostics::usage_total(&event.data);
            if tokens > 0 {
                *tokens_by_run.entry(event.run_id.clone()).or_insert(0) += tokens;
            }
        }
    }

    let run_count = finished.len();
    let successes = finished
        .values()
        .filter(|outcome| outcome.as_str() == "success")
        .count();
    let success_rate = if run_count == 0 {
        0.0
    } else {
        successes as f64 / run_count as f64 * 100.0
    };
    let tokens_total: u64 = finished
        .keys()
        .filter_map(|run_id| tokens_by_run.get(run_id))
        .sum();
    let successful_tokens: u64 = finished
        .iter()
        .filter(|(_, outcome)| outcome.as_str() == "success")
        .filter_map(|(run_id, _)| tokens_by_run.get(run_id))
        .sum();
    for (run_id, outcome) in &finished {
        if outcome != "success" {
            let category = events
                .iter()
                .rev()
                .find(|event| event.run_id == *run_id && event.event == "run_finished")
                .map(|event| error_category_of(event))
                .unwrap_or_else(|| "unknown".to_string());
            let cluster = format!("{}:{}", outcome, category);
            *failure_clusters.entry(cluster).or_insert(0) += 1;
        }
    }
    let tokens_per_success = if successes == 0 {
        0.0
    } else {
        successful_tokens as f64 / successes as f64
    };
    let average_turns = if run_count == 0 {
        0.0
    } else {
        finished
            .keys()
            .filter_map(|run_id| turns_by_run.get(run_id))
            .map(|turn| u64::from(*turn))
            .sum::<u64>() as f64
            / run_count as f64
    };
    VersionMetrics {
        window: window.to_string(),
        from_ts: from.to_rfc3339(),
        to_ts: to.to_rfc3339(),
        runs: run_count,
        successes,
        success_rate,
        tokens_total,
        tokens_per_success,
        average_turns,
        failure_clusters,
    }
}

fn error_category_of(event: &JournalEvent) -> String {
    event
        .data
        .get("error_category")
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| "unknown".to_string())
}

/// 读取时间窗内的事件。
pub fn window_events(
    journal_path: &Path,
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
) -> Vec<JournalEvent> {
    read_journal(journal_path)
        .events
        .into_iter()
        .filter(|event| {
            event
                .ts
                .parse::<chrono::DateTime<chrono::Utc>>()
                .map(|ts| ts >= from && ts < to)
                .unwrap_or(false)
        })
        .collect()
}

/// 监测状态文件路径：`<project-root>/.star/evolution/monitor.json`。
pub fn monitor_path(project_root: &Path) -> PathBuf {
    Storage::new(project_root.to_path_buf())
        .evolution_dir()
        .join("monitor.json")
}

/// 读取监测状态；文件不存在时返回默认状态，损坏或不可读时返回错误。
pub fn load_state(project_root: &Path) -> Result<MonitorState, String> {
    let path = monitor_path(project_root);
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MonitorState::default());
        }
        Err(error) => {
            return Err(format!(
                "failed to read monitor state {}: {error}",
                path.display()
            ));
        }
    };
    serde_json::from_str(&content)
        .map_err(|error| format!("invalid monitor state {}: {error}", path.display()))
}

/// 原子写入监测状态；历史只保留最近 [`MAX_MONITOR_HISTORY`] 条。
pub fn save_state(project_root: &Path, state: &MonitorState) -> Result<(), String> {
    let path = monitor_path(project_root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
    }
    let mut trimmed = state.clone();
    if trimmed.history.len() > MAX_MONITOR_HISTORY {
        trimmed
            .history
            .drain(0..trimmed.history.len() - MAX_MONITOR_HISTORY);
    }
    let content = serde_json::to_vec_pretty(&trimmed)
        .map_err(|error| format!("failed to serialize monitor state: {error}"))?;
    crate::core::utils::atomic_file::atomic_write(&path, &content)
        .map_err(|error| format!("failed to write {}: {error}", path.display()))
}

/// 渲染监测报告为 Markdown。
pub fn render_report(report: &MonitorReport, config: &MonitorConfig) -> String {
    let mut out = String::from("# Evolution Monitor\n\n");
    out.push_str(&format!("- Version: v{}\n", report.version));
    out.push_str(&format!(
        "- Applied at: {}\n- Checked at: {}\n",
        report.applied_at.as_deref().unwrap_or("unknown"),
        report.checked_at
    ));
    out.push_str(&format!(
        "- Windows: baseline {}h / post {}h, min runs {}\n",
        config.baseline_hours, config.post_hours, config.min_runs
    ));
    for label in ["Baseline", "Post"] {
        let metrics = if label == "Baseline" {
            report.baseline.as_ref()
        } else {
            report.post.as_ref()
        };
        out.push_str(&format!("\n## {label}\n"));
        match metrics {
            None => out.push_str("- no data in window\n"),
            Some(metrics) => {
                out.push_str(&format!(
                    "- runs={} success={} success_rate={:.1}% tokens={} tokens_per_success={:.1} average_turns={:.2}\n",
                    metrics.runs,
                    metrics.successes,
                    metrics.success_rate,
                    metrics.tokens_total,
                    metrics.tokens_per_success,
                    metrics.average_turns
                ));
                if metrics.failure_clusters.is_empty() {
                    out.push_str("- failure clusters: none\n");
                } else {
                    for (cluster, count) in &metrics.failure_clusters {
                        out.push_str(&format!("- failure cluster `{cluster}`: {count}\n"));
                    }
                }
            }
        }
    }
    out.push_str(&format!(
        "\n## Decision\n\n{}",
        if report.decision.regressed {
            "**regressed**"
        } else {
            "no regression detected"
        }
    ));
    if report.decision.reasons.is_empty() {
        out.push_str(" (no thresholds crossed)");
    }
    out.push('\n');
    for reason in &report.decision.reasons {
        out.push_str(&format!("- {reason}\n"));
    }
    out
}

fn env_i64(name: &str, fallback: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(fallback)
}

fn env_usize(name: &str, fallback: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(fallback)
}

fn env_u64(name: &str, fallback: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(fallback)
}

fn env_f64(name: &str, fallback: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(fallback)
}

fn env_bool(name: &str, fallback: bool) -> bool {
    std::env::var(name)
        .ok()
        .map(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "on"
            )
        })
        .unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use serde_json::json;

    fn metrics(runs: usize, successes: usize, clusters: &[(&str, usize)]) -> VersionMetrics {
        let failure_clusters: BTreeMap<String, usize> = clusters
            .iter()
            .map(|(key, count)| (key.to_string(), *count))
            .collect();
        VersionMetrics {
            window: "w".to_string(),
            from_ts: String::new(),
            to_ts: String::new(),
            runs,
            successes,
            success_rate: if runs == 0 {
                0.0
            } else {
                successes as f64 / runs as f64 * 100.0
            },
            tokens_total: 100,
            tokens_per_success: 10.0,
            average_turns: 2.0,
            failure_clusters,
        }
    }

    #[test]
    fn regression_detection_respects_thresholds_and_samples() {
        let config = MonitorConfig::default();
        let baseline = metrics(20, 18, &[("error:runtime", 2)]);
        let improved = metrics(20, 20, &[("error:runtime", 0)]);
        assert!(!evaluate_regression(&baseline, &improved, &config).regressed);

        let regressed = metrics(20, 10, &[("error:timeout", 10)]);
        let decision = evaluate_regression(&baseline, &regressed, &config);
        assert!(decision.regressed);
        assert!(decision
            .reasons
            .iter()
            .any(|reason| reason.contains("success rate")));
        assert!(decision
            .reasons
            .iter()
            .any(|reason| reason.contains("grew")));

        let mut expensive = improved.clone();
        expensive.tokens_per_success = 40.0;
        expensive.average_turns = 8.0;
        let decision = evaluate_regression(&baseline, &expensive, &config);
        assert!(decision
            .reasons
            .iter()
            .any(|reason| reason.contains("tokens per success")));
        assert!(decision
            .reasons
            .iter()
            .any(|reason| reason.contains("average turns")));

        let small = metrics(3, 3, &[]);
        assert!(!evaluate_regression(&baseline, &small, &config).regressed);
    }

    #[test]
    fn baseline_without_failures_makes_any_new_failure_a_regression() {
        let config = MonitorConfig::default();
        let baseline = metrics(20, 20, &[]);
        let post = metrics(20, 19, &[("error:runtime", 1)]);
        let decision = evaluate_regression(&baseline, &post, &config);
        assert!(decision.regressed);
    }

    #[test]
    fn collect_metrics_reads_journal_window() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal.jsonl");
        let journal = crate::core::observability::RuntimeJournal::for_path(path.clone());
        let run = crate::core::run_identity::RunId::root("r-1", "s", "lead", None);
        journal.record(&run, "run_started", None, json!({"model": "m"}));
        journal.record(&run, "usage", None, json!({"total_tokens": 120}));
        journal.record(
            &run,
            "run_finished",
            None,
            json!({"outcome": "success", "error_category": "success"}),
        );
        journal.flush();
        let now = Utc::now();
        let metrics = collect_metrics(&path, now - Duration::hours(1), now, "post");
        assert_eq!(metrics.runs, 1);
        assert_eq!(metrics.successes, 1);
        assert_eq!(metrics.tokens_total, 120);
        assert!((metrics.success_rate - 100.0).abs() < 0.001);
        assert!(metrics.failure_clusters.is_empty());
    }

    #[test]
    fn collect_metrics_excludes_runs_without_a_finished_event() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal.jsonl");
        let journal = crate::core::observability::RuntimeJournal::for_path(path.clone());
        let finished = crate::core::run_identity::RunId::root("finished", "s", "lead", None);
        let unfinished = crate::core::run_identity::RunId::root("unfinished", "s", "lead", None);
        journal.record(&finished, "run_started", None, json!({}));
        journal.record(&finished, "usage", Some(3), json!({"total_tokens": 100}));
        journal.record(
            &finished,
            "run_finished",
            None,
            json!({"outcome": "success"}),
        );
        journal.record(&unfinished, "run_started", None, json!({}));
        journal.record(&unfinished, "usage", Some(99), json!({"total_tokens": 900}));
        journal.flush();

        let now = Utc::now();
        let metrics = collect_metrics(&path, now - Duration::hours(1), now, "post");
        assert_eq!(metrics.runs, 1);
        assert_eq!(metrics.successes, 1);
        assert_eq!(metrics.tokens_total, 100);
        assert_eq!(metrics.tokens_per_success, 100.0);
        assert_eq!(metrics.average_turns, 3.0);
    }

    #[test]
    fn state_round_trips_and_history_is_bounded() -> Result<(), String> {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = MonitorState::default();
        assert_eq!(load_state(dir.path()).expect("default state"), state);
        for index in 0..(MAX_MONITOR_HISTORY + 2) {
            state.history.push(MonitorReport {
                version: index as u32,
                applied_at: None,
                baseline: None,
                post: None,
                decision: MonitorDecision {
                    regressed: false,
                    reasons: vec![],
                },
                checked_at: String::new(),
            });
        }
        save_state(dir.path(), &state)?;
        let loaded = load_state(dir.path()).expect("saved state");
        assert_eq!(loaded.history.len(), MAX_MONITOR_HISTORY);
        assert_eq!(
            loaded.history.last().expect("last").version,
            (MAX_MONITOR_HISTORY + 1) as u32
        );
        Ok(())
    }

    #[test]
    fn render_report_shows_decision_and_reasons() {
        let report = MonitorReport {
            version: 3,
            applied_at: Some("2026-12-21T00:00:00Z".to_string()),
            baseline: Some(metrics(20, 18, &[("error:runtime", 2)])),
            post: Some(metrics(20, 10, &[("error:timeout", 10)])),
            decision: MonitorDecision {
                regressed: true,
                reasons: vec!["success rate dropped".to_string()],
            },
            checked_at: "2026-12-22T00:00:00Z".to_string(),
        };
        let rendered = render_report(&report, &MonitorConfig::default());
        assert!(rendered.contains("regressed"));
        assert!(rendered.contains("success rate dropped"));
        assert!(rendered.contains("v3"));
    }

    #[test]
    fn check_interval_is_version_scoped_and_handles_large_intervals() {
        let state = MonitorState {
            last_checked_version: Some(4),
            last_checked_at: Utc::now().to_rfc3339(),
            ..MonitorState::default()
        };
        assert!(!check_interval_elapsed(&state, 4, 60));
        assert!(check_interval_elapsed(&state, 5, u64::MAX));
        assert!(!check_interval_elapsed(&state, 4, u64::MAX));
    }

    #[test]
    fn corrupt_monitor_state_returns_an_error() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let path = monitor_path(dir.path());
        std::fs::create_dir_all(path.parent().ok_or("missing monitor parent")?)
            .map_err(|error| error.to_string())?;
        std::fs::write(&path, "not json").map_err(|error| error.to_string())?;
        let error = load_state(dir.path()).expect_err("corrupt state must not reset silently");
        assert!(error.contains("invalid monitor state"));
        Ok(())
    }

    #[test]
    fn auto_rollback_only_targets_current_version_and_runs_once() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let store = crate::core::evolution::EvolutionStore::new(dir.path());
        let evidence = crate::core::observability::DiagnosticReport {
            evidence_ids: vec!["run-1:1".to_string()],
            ..Default::default()
        };
        let candidate = store.propose_with_report("Rollback target", "test", &evidence)?;
        store.apply(&candidate.id)?;

        let config = MonitorConfig {
            auto_rollback: true,
            ..MonitorConfig::default()
        };
        let mut report = MonitorReport {
            version: 0,
            applied_at: None,
            baseline: None,
            post: None,
            decision: MonitorDecision {
                regressed: true,
                reasons: vec!["test regression".to_string()],
            },
            checked_at: Utc::now().to_rfc3339(),
        };
        let error = persist_report(&store, &report, &config)
            .expect_err("historical version must not roll back the current playbook");
        assert!(error.contains("cannot auto-roll back historical playbook v0"));
        assert_eq!(store.load_playbook()?.version, 1);

        report.version = 1;
        let rolled = persist_report(&store, &report, &config)?.expect("current version rolls back");
        assert_eq!(rolled.from_version, 1);
        assert_eq!(store.load_playbook()?.version, 2);
        assert!(persist_report(&store, &report, &config)?.is_none());
        assert_eq!(store.load_playbook()?.version, 2);
        Ok(())
    }

    #[test]
    fn report_rejects_windows_that_overflow_duration_or_timestamp() {
        let root = tempfile::tempdir().expect("project root");
        let store = crate::core::evolution::EvolutionStore::new(root.path());
        let evidence = crate::core::observability::DiagnosticReport {
            evidence_ids: vec!["run:1".to_string()],
            ..Default::default()
        };
        let candidate = store
            .propose_with_report("Rule", "test", &evidence)
            .expect("candidate");
        store.apply(&candidate.id).expect("applied playbook");
        for hours in [0, -1, i64::MAX, 1_000_000_000_000] {
            let config = MonitorConfig {
                baseline_hours: hours,
                ..MonitorConfig::default()
            };
            assert!(report_for_version(&store, 1, &config)
                .expect_err("invalid baseline window must return an error")
                .contains("window"));
            let config = MonitorConfig {
                post_hours: hours,
                ..MonitorConfig::default()
            };
            assert!(report_for_version(&store, 1, &config)
                .expect_err("invalid post window must return an error")
                .contains("window"));
        }
    }
}

//! 运行自省：版本化 Runtime Journal 与确定性诊断。
//!
//! 这两个模块只依赖项目本地 `.star/runtime/`，不做网络上报，也不修改源码、
//! 权限、预算或配置。诊断把 journal 事件聚合为可排序的失败簇与证据 ID，
//! 供 `/evolve` 和 `/doctor` 展示。
pub mod diagnostics;
pub mod journal;

pub use diagnostics::{
    diagnose, diagnose_path, diagnostic_summary, normalize_error, read_journal, render_compact,
    render_report, DiagnosticReport, FailureCluster, JournalRead,
};
pub use journal::{
    classify_tool_failure, history_paths, journal_enabled_from_env, record_agent_event,
    resolve_journal_path, sanitize_text, sanitize_value, JournalEvent, RunJournalGuard,
    RuntimeJournal, JOURNAL_SCHEMA_VERSION,
};

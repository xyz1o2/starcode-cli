//! 失败簇的确定性修复建议模板。
//!
//! 模板只由错误分类与工具名确定性生成，不调用模型、不猜原因：
//! - 每条建议都是单行、截断到 `MAX_GUIDANCE_CHARS` 的 advisory 文本；
//! - 只覆盖诊断层已经聚类出来的失败，不覆盖“看起来智能”的开放式建议；
//! - 建议进入候选前必须引用 journal 证据 ID，与人工提案走同一条入口。
use crate::core::observability::diagnostics::FailureCluster;

/// 一次反思最多产出的候选数量，避免一次刷屏。
pub const MAX_REFLECT_CANDIDATES: usize = 3;

/// 由失败簇生成修复建议；无法给出确定建议时返回 `None`。
pub fn repair_hint(cluster: &FailureCluster) -> Option<String> {
    let hint = match cluster.error_category.as_str() {
        "timeout" => format!(
            "For {tool} steps that time out, split the work into smaller steps and set an explicit timeout before retrying",
            tool = cluster.subject
        ),
        "permission" => format!(
            "For {tool} permission failures, confirm required permissions first instead of retrying the same call",
            tool = cluster.subject
        ),
        "not_found" => format!(
            "Before {tool} calls, locate targets with LS/Glob so missing paths fail fast instead of retrying",
            tool = cluster.subject
        ),
        "syntax" => format!(
            "For {tool} syntax/compile failures, run a targeted check before the full suite and fix the reported location first",
            tool = cluster.subject
        ),
        "test_failure" => format!(
            "For {tool} test failures, reproduce the failing case in isolation before changing broader code",
            tool = cluster.subject
        ),
        "runtime" => format!(
            "For {tool} runtime failures, capture the exit code and check the command before assuming the environment is broken",
            tool = cluster.subject
        ),
        "tool_error" => format!(
            "For {tool} tool errors, inspect the arguments and rerun once with a smaller scope before escalating",
            tool = cluster.subject
        ),
        _ => return None,
    };
    crate::core::evolution::normalize_guidance(&hint).ok()
}

/// 把失败簇转成候选理由，保留分类与样本供人工审阅。
pub fn reflect_reason(cluster: &FailureCluster) -> String {
    format!(
        "reflect: {} [{}] count={} runs={}",
        cluster.subject, cluster.error_category, cluster.count, cluster.run_count
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::observability::diagnostics::FailureCluster;

    fn cluster(category: &str, subject: &str) -> FailureCluster {
        FailureCluster {
            kind: "tool".to_string(),
            subject: subject.to_string(),
            error_category: category.to_string(),
            normalized_error: "boom".to_string(),
            count: 3,
            run_count: 2,
            sample_error: "boom".to_string(),
            evidence: vec!["run-1:2".to_string()],
        }
    }

    #[test]
    fn repair_hint_is_bounded_and_none_for_unknown_categories() {
        let hint = repair_hint(&cluster("timeout", "Bash")).expect("hint");
        assert!(hint.chars().count() <= crate::core::evolution::MAX_GUIDANCE_CHARS);
        assert!(hint.contains("Bash"));
        assert!(repair_hint(&cluster("unknown", "Bash")).is_none());
    }

    #[test]
    fn reflect_reason_keeps_category_and_counts() {
        let reason = reflect_reason(&cluster("timeout", "Bash"));
        assert!(reason.contains("timeout"));
        assert!(reason.contains("count=3"));
        assert!(reason.contains("runs=2"));
    }
}

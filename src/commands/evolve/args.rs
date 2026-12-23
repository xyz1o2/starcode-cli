//! `/evolve` 的参数解析；文案从共享 i18n 词典读取。

use crate::core::evolution::normalize_guidance;
use crate::core::i18n;

pub(super) fn usage() -> String {
    i18n::t1("cmd.evolve.usage")
}

pub(super) fn usage_error(key: &str) -> String {
    format!("{}\n\n{}", i18n::t1(key), usage())
}

pub(super) fn parse_propose_args(args: &[String]) -> Result<(String, String), String> {
    let mut guidance_parts: Vec<String> = Vec::new();
    let mut reason: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].trim();
        if arg == "--reason" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| i18n::t1("cmd.evolve.error.reason_required"))?;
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
            return Err(
                i18n::t1("cmd.evolve.error.unknown_option").replace("{option}", arg)
                    + "\n\n"
                    + &usage(),
            );
        }
        if !arg.is_empty() {
            guidance_parts.push(arg.to_string());
        }
        index += 1;
    }
    let guidance = normalize_guidance(&guidance_parts.join(" "))?;
    let reason = reason
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| i18n::t1("cmd.evolve.propose.default_reason"));
    Ok((guidance, reason))
}

/// 解析 `/evolve reject <candidate-id> --reason <text>`；两种 reason 形态都接受。
pub(super) fn parse_reject_args(args: &[String]) -> Result<(String, String), String> {
    let mut candidate_id: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].trim();
        if arg == "--reason" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| i18n::t1("cmd.evolve.error.reason_required"))?;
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
            return Err(
                i18n::t1("cmd.evolve.error.unknown_option").replace("{option}", arg)
                    + "\n\n"
                    + &usage(),
            );
        }
        if !arg.is_empty() {
            candidate_id = Some(arg.to_string());
        }
        index += 1;
    }
    let candidate_id = candidate_id
        .filter(|value| !value.is_empty())
        .ok_or_else(|| i18n::t1("cmd.evolve.reject.usage"))?;
    let reason = reason
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| i18n::t1("cmd.evolve.reject.usage"))?;
    Ok((candidate_id, reason))
}

//! 工具确认数据构造。
//!
//! 由确认桥接异步调用，负责把工具参数转换为确认协议数据，不依赖 ratatui
//! 或 UI 状态。文件和 git 预览在当前任务中按原顺序等待，不启动后台任务；
//! 参数无效或预览读取失败时保留原有降级展示，不中断确认消息的传递。

use crate::core::i18n;

/// 生成编辑类工具（`Edit` / `SmartEdit`）审批卡里的 diff 预览。
///
/// **不能按行号逐行对比。** 那是位置对齐：插入或删除一行之后，后面所有行
/// 都会"错位"，于是每一行都被标成先删后加 —— 一张几百行的假 diff，实际
/// 只改了几行。这里改成调用真正的匹配与 diff 实现：
///
/// - 匹配走 [`crate::core::tools::edit::calculate_replacement`]，与工具真正
///   落盘时用的规则一致（含 CRLF 归一化，CRLF 文件不再"匹配不上"）；
/// - diff 走 [`crate::core::tools::edit::build_edit_diff`]，两边行尾统一，
///   插入行也不会把后续行带成整片改动。
async fn build_edit_preview_diff(path: &str, old_str: &str, new_str: &str) -> String {
    if path == "unknown" || old_str.is_empty() {
        let raw_preview = old_str.lines().take(6).collect::<Vec<_>>().join("\n");
        let new_preview = new_str.lines().take(6).collect::<Vec<_>>().join("\n");
        let tpl = i18n::t1("ui.confirm.msg.preview_mode");
        return tpl
            .replace("{0}", &raw_preview)
            .replace("{1}", &new_preview);
    }

    let content = match tokio::fs::read_to_string(path).await {
        Ok(content) => content,
        Err(e) => {
            let tpl = i18n::t1("ui.confirm.msg.failed_read");
            return tpl
                .replace("{0}", &e.to_string())
                .replace("{1}", old_str)
                .replace("{2}", new_str);
        }
    };

    let normalized = crate::core::tools::edit::normalize_line_endings(&content);
    let replacement =
        crate::core::tools::edit::calculate_replacement(&normalized, old_str, new_str);

    if replacement.occurrences == 0 {
        return i18n::t1("ui.confirm.msg.no_diff");
    }

    crate::core::tools::edit::build_edit_diff(path, &normalized, &replacement.new_content)
}

pub async fn build_confirmation_from_tool_call(
    tc: &crate::types::StarToolCall,
) -> crate::types::ToolConfirmation {
    // 入口归一：内部只匹配注册名，别名由 constants 统一处理
    let name = crate::core::tools::constants::resolve_registered_tool_name(&tc.function.name);
    let args_value: serde_json::Value =
        serde_json::from_str(&tc.function.arguments).unwrap_or(serde_json::Value::Null);
    let get_str = |keys: &[&str]| -> Option<String> {
        for k in keys {
            if let Some(v) = args_value.get(*k).and_then(|vv| vv.as_str()) {
                return Some(v.to_string());
            }
        }
        None
    };
    let get_u64 = |keys: &[&str]| -> Option<u64> {
        for k in keys {
            if let Some(v) = args_value.get(*k).and_then(|vv| vv.as_u64()) {
                return Some(v);
            }
        }
        None
    };

    match name {
        "ExitPlanMode" => {
            let plan = get_str(&["plan"]).unwrap_or_else(|| i18n::t1("ui.confirm.msg.empty_plan"));
            let preview = if plan.chars().count() > 800 {
                format!("{}...", plan.chars().take(800).collect::<String>())
            } else {
                plan
            };
            crate::types::ToolConfirmation {
                tool_name: "ExitPlanMode".to_string(),
                operation_type: crate::types::ConfirmationType::ShellCommand,
                details: crate::types::ConfirmationDetails::ShellCommand {
                    command: preview,
                    working_dir: std::env::current_dir()
                        .ok()
                        .and_then(|p| p.to_str().map(|s| s.to_string()))
                        .unwrap_or_else(|| ".".to_string()),
                    estimated_risk: crate::types::RiskLevel::Low,
                    diff_preview: None,
                },
                is_dangerous: false,
                outcome: None,
                outcome_state: Default::default(),
                reason: None,
                presentation: Default::default(),
            }
        }
        "Edit" => {
            let path = get_str(&["path", "file_path", "target_file"])
                .unwrap_or_else(|| "unknown".to_string());
            let old_str = get_str(&["old_string", "old_str", "old", "oldString", "old_text"])
                .unwrap_or_default();
            let new_str = get_str(&["new_string", "new_str", "new", "newString", "new_text"])
                .unwrap_or_default();

            let diff = build_edit_preview_diff(&path, &old_str, &new_str).await;

            crate::types::ToolConfirmation {
                tool_name: tc.function.name.clone(),
                operation_type: crate::types::ConfirmationType::EditFile,
                details: crate::types::ConfirmationDetails::EditFile {
                    file_path: path,
                    diff,
                    old_lines: old_str.lines().count(),
                    new_lines: new_str.lines().count(),
                },
                is_dangerous: false,
                outcome: None,
                outcome_state: Default::default(),
                reason: None,
                presentation: Default::default(),
            }
        }
        "SmartEdit" => {
            let path = get_str(&["file_path", "path", "target_file"])
                .unwrap_or_else(|| "unknown".to_string());
            let old_str =
                get_str(&["old_string", "old_str", "old", "old_text"]).unwrap_or_default();
            let new_str =
                get_str(&["new_string", "new_str", "new", "new_text"]).unwrap_or_default();

            let diff = build_edit_preview_diff(&path, &old_str, &new_str).await;

            crate::types::ToolConfirmation {
                tool_name: name.to_string(),
                operation_type: crate::types::ConfirmationType::EditFile,
                details: crate::types::ConfirmationDetails::EditFile {
                    file_path: path,
                    diff,
                    old_lines: old_str.lines().count(),
                    new_lines: new_str.lines().count(),
                },
                is_dangerous: false,
                outcome: None,
                outcome_state: Default::default(),
                reason: None,
                presentation: Default::default(),
            }
        }
        "save_memory" => {
            let fact = get_str(&["fact"]).unwrap_or_else(|| "unknown".to_string());

            // Calculate path
            let path_buf = crate::core::utils::paths::star_path(
                &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
                "memory.md",
            );
            let path = path_buf.to_string_lossy().to_string();

            // Read and generate diff
            let (diff, old_lines_count, new_lines_count) =
                match tokio::fs::read_to_string(&path_buf).await {
                    Ok(content) => {
                        let mut new_content = content.clone();
                        if !new_content.is_empty() && !new_content.ends_with('\n') {
                            new_content.push('\n');
                        }
                        // Note: the timestamp here may be slightly different from actual execution time, but acceptable for preview
                        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
                        let new_line = format!("- [{}] {}\n", now, fact);
                        new_content.push_str(&new_line);

                        let old_lines: Vec<&str> = content.lines().collect();
                        let new_lines: Vec<&str> = new_content.lines().collect();

                        let mut out = String::new();
                        out.push_str(&format!("--- a/{}\n", path));
                        out.push_str(&format!("+++ b/{}\n", path));

                        // Append diff always shows at the end
                        let start_line = old_lines.len();
                        out.push_str(&format!("@@ -{},0 +{},1 @@\n", start_line, start_line + 1));
                        out.push_str(&format!("+{}\n", new_line.trim_end()));

                        (out, old_lines.len(), new_lines.len())
                    }
                    Err(_) => {
                        // File may not exist, treat as new file or first write
                        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
                        let new_line = format!("- [{}] {}\n", now, fact);
                        let out = format!(
                            "--- /dev/null\n+++ b/{}\n@@ -0,0 +1 @@\n+{}",
                            path,
                            new_line.trim_end()
                        );
                        (out, 0, 1)
                    }
                };

            crate::types::ToolConfirmation {
                tool_name: "save_memory".to_string(),
                operation_type: crate::types::ConfirmationType::EditFile,
                details: crate::types::ConfirmationDetails::EditFile {
                    file_path: path,
                    diff,
                    old_lines: old_lines_count,
                    new_lines: new_lines_count,
                },
                is_dangerous: false,
                outcome: None,
                outcome_state: Default::default(),
                reason: None,
                presentation: Default::default(),
            }
        }
        "Bash" | "shell" => {
            let command =
                get_str(&["command", "CommandLine"]).unwrap_or_else(|| "unknown".to_string());
            let working_dir = get_str(&["dir_path", "working_dir"]).unwrap_or_else(|| {
                std::env::current_dir()
                    .ok()
                    .and_then(|p| p.to_str().map(|s| s.to_string()))
                    .unwrap_or_else(|| ".".to_string())
            });
            let risk = crate::agent::policies::tool_gate::estimate_bash_risk(&command);
            let is_dangerous = matches!(
                risk,
                crate::types::RiskLevel::Medium
                    | crate::types::RiskLevel::High
                    | crate::types::RiskLevel::Critical
            );
            // Auto-fetch git diff for commit commands
            let diff_preview = if command.contains("git") && command.contains("commit") {
                let stat_output = tokio::process::Command::new("git")
                    .args(["diff", "--cached", "--stat"])
                    .output()
                    .await;
                let diff_output = tokio::process::Command::new("git")
                    .args(["diff", "--cached"])
                    .output()
                    .await;
                match (stat_output, diff_output) {
                    (Ok(stat), Ok(diff)) => {
                        let stat_text = String::from_utf8_lossy(&stat.stdout).to_string();
                        let diff_text = String::from_utf8_lossy(&diff.stdout).to_string();
                        if stat_text.is_empty() && diff_text.is_empty() {
                            Some(i18n::t1("ui.confirm.git_diff.no_changes"))
                        } else {
                            Some(format!("{}\n{}", stat_text.trim(), diff_text.trim()))
                        }
                    }
                    _ => None,
                }
            } else {
                None
            };
            crate::types::ToolConfirmation {
                tool_name: tc.function.name.clone(),
                operation_type: crate::types::ConfirmationType::ShellCommand,
                details: crate::types::ConfirmationDetails::ShellCommand {
                    command: command.to_string(),
                    working_dir,
                    estimated_risk: risk,
                    diff_preview,
                },
                is_dangerous,
                outcome: None,
                outcome_state: Default::default(),
                reason: None,
                presentation: Default::default(),
            }
        }
        "Write" => {
            let path = get_str(&["path", "file_path", "target_file"])
                .unwrap_or_else(|| "unknown".to_string());
            let content = get_str(&["content"]).unwrap_or_default();
            let preview_lines: Vec<&str> = content.lines().take(20).collect();
            let preview = if content.lines().count() > 20 {
                {
                    let tpl = i18n::t1("ui.confirm.msg.remaining_omitted");
                    tpl.replace("{0}", &preview_lines.join("\n"))
                        .replace("{1}", &(content.lines().count() - 20).to_string())
                }
            } else {
                preview_lines.join("\n")
            };
            crate::types::ToolConfirmation {
                tool_name: name.to_string(),
                operation_type: crate::types::ConfirmationType::CreateFile,
                details: crate::types::ConfirmationDetails::CreateFile {
                    file_path: path,
                    content_preview: preview,
                },
                is_dangerous: false,
                outcome: None,
                outcome_state: Default::default(),
                reason: None,
                presentation: Default::default(),
            }
        }
        "Read" => {
            let path = get_str(&["path", "file_path", "target_file"])
                .unwrap_or_else(|| "unknown".to_string());

            // Read 同时接受 offset/limit 与 start_line/end_line 两种范围写法
            let range = {
                let offset = get_u64(&["offset"]).map(|v| v as usize);
                let limit = get_u64(&["limit"]).map(|v| v as usize);
                match (offset, limit) {
                    (Some(o), Some(l)) => format!(" [offset: {}, limit: {}]", o, l),
                    (Some(o), None) => format!(" [offset: {}]", o),
                    (None, Some(l)) => format!(" [limit: {}]", l),
                    (None, None) => {
                        let start_line = get_u64(&["start_line"]).map(|v| v as usize);
                        let end_line = get_u64(&["end_line"]).map(|v| v as usize);
                        match (start_line, end_line) {
                            (Some(s), Some(e)) => format!(" [{}-{}]", s, e),
                            (Some(s), None) => format!(" [{}-]", s),
                            (None, Some(e)) => format!(" [-{}]", e),
                            (None, None) => String::new(),
                        }
                    }
                }
            };

            crate::types::ToolConfirmation {
                tool_name: name.to_string(),
                operation_type: crate::types::ConfirmationType::ShellCommand,
                details: crate::types::ConfirmationDetails::ShellCommand {
                    command: format!("{} {}{}", name, path, range),
                    working_dir: std::env::current_dir()
                        .ok()
                        .and_then(|p| p.to_str().map(|s| s.to_string()))
                        .unwrap_or_else(|| ".".to_string()),
                    estimated_risk: crate::types::RiskLevel::Low,
                    diff_preview: None,
                },
                is_dangerous: false,
                outcome: None,
                outcome_state: Default::default(),
                reason: None,
                presentation: Default::default(),
            }
        }
        _ => crate::types::ToolConfirmation {
            tool_name: tc.function.name.clone(),
            operation_type: crate::types::ConfirmationType::ShellCommand,
            details: crate::types::ConfirmationDetails::ShellCommand {
                command: {
                    let args_preview = tc.function.arguments.chars().take(240).collect::<String>();
                    {
                        let tpl = i18n::t1("ui.confirm.msg.unknown_tool");
                        tpl.replace("{0}", &tc.function.name)
                            .replace("{1}", &args_preview)
                    }
                },
                working_dir: ".".to_string(),
                estimated_risk: crate::types::RiskLevel::Low,
                diff_preview: None,
            },
            is_dangerous: false,
            outcome: None,
            outcome_state: Default::default(),
            reason: None,
            presentation: Default::default(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ConfirmationDetails, RiskLevel, StarToolCall, StarToolCallFunction};

    fn call(name: &str, args: serde_json::Value) -> StarToolCall {
        StarToolCall {
            id: "preview-test".into(),
            call_type: "function".into(),
            function: StarToolCallFunction {
                name: name.into(),
                arguments: args.to_string(),
            },
        }
    }

    #[tokio::test]
    async fn unknown_tools_keep_invalid_json_and_unicode_preview_limits() {
        for arguments in ["{invalid".to_string(), "界".repeat(241)] {
            let mut tc = call("PluginAction", serde_json::Value::Null);
            tc.function.arguments = arguments.clone();
            let confirmation = build_confirmation_from_tool_call(&tc).await;
            assert_eq!(confirmation.tool_name, "PluginAction");
            assert!(!confirmation.is_dangerous);
            assert!(confirmation.outcome.is_none());
            let ConfirmationDetails::ShellCommand {
                command,
                working_dir,
                estimated_risk,
                diff_preview,
            } = confirmation.details
            else {
                panic!("expected fallback shell details");
            };
            let preview: String = arguments.chars().take(240).collect();
            assert_eq!(
                command,
                i18n::t1("ui.confirm.msg.unknown_tool")
                    .replace("{0}", "PluginAction")
                    .replace("{1}", &preview)
            );
            assert_eq!(working_dir, ".");
            assert!(matches!(estimated_risk, RiskLevel::Low));
            assert!(diff_preview.is_none());
        }
    }

    #[tokio::test]
    async fn edit_alias_precedence_and_six_line_fallback_are_preserved() {
        let old = "a\nb\nc\nd\ne\nf\ng";
        let new = "1\n2\n3\n4\n5\n6\n7";
        for (name, path, file_path) in [
            ("Edit", "unknown", "unused-path"),
            ("SmartEdit", "unused-path", "unknown"),
        ] {
            let tc = call(
                name,
                serde_json::json!({
                    "path": path, "file_path": file_path, "target_file": "unused-target",
                    "old_string": old, "old_str": "ignored", "new_string": new,
                    "new_str": "ignored"
                }),
            );
            let confirmation = build_confirmation_from_tool_call(&tc).await;
            let ConfirmationDetails::EditFile {
                file_path,
                diff,
                old_lines,
                new_lines,
            } = confirmation.details
            else {
                panic!("expected edit preview");
            };
            assert_eq!(file_path, "unknown");
            assert_eq!((old_lines, new_lines), (7, 7));
            assert_eq!(
                diff,
                i18n::t1("ui.confirm.msg.preview_mode")
                    .replace("{0}", "a\nb\nc\nd\ne\nf")
                    .replace("{1}", "1\n2\n3\n4\n5\n6")
            );
        }
        for name in ["Edit", "SmartEdit"] {
            let confirmation = build_confirmation_from_tool_call(&call(
                name,
                serde_json::json!({"old_text": "before", "new_text": "after"}),
            ))
            .await;
            assert!(
                matches!(confirmation.details, ConfirmationDetails::EditFile {
                diff, old_lines: 1, new_lines: 1, ..
            } if diff == i18n::t1("ui.confirm.msg.preview_mode")
                .replace("{0}", "before").replace("{1}", "after"))
            );
        }
    }

    #[tokio::test]
    async fn edit_preview_preserves_crlf_matching_no_match_and_read_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.txt");
        std::fs::write(&path, "first\r\nold\r\nlast\r\n").unwrap();
        let path = path.to_str().unwrap();
        let diff = build_edit_preview_diff(path, "old\n", "new\n").await;
        assert_eq!(
            diff,
            crate::core::tools::edit::build_edit_diff(
                path,
                "first\nold\nlast\n",
                "first\nnew\nlast\n"
            )
        );
        assert_eq!(
            build_edit_preview_diff(path, "absent", "new").await,
            i18n::t1("ui.confirm.msg.no_diff")
        );
        let missing = dir.path().join("missing.txt");
        let error = tokio::fs::read_to_string(&missing).await.unwrap_err();
        assert_eq!(
            build_edit_preview_diff(missing.to_str().unwrap(), "before", "after").await,
            i18n::t1("ui.confirm.msg.failed_read")
                .replace("{0}", &error.to_string())
                .replace("{1}", "before")
                .replace("{2}", "after")
        );
        assert_eq!(
            build_edit_preview_diff(missing.to_str().unwrap(), "", "after").await,
            i18n::t1("ui.confirm.msg.preview_mode")
                .replace("{0}", "")
                .replace("{1}", "after")
        );
    }

    #[tokio::test]
    async fn write_preview_keeps_twenty_line_boundary_and_path_precedence() {
        for count in [0, 20, 21] {
            let lines: Vec<_> = (0..count).map(|n| format!("line {n}")).collect();
            let confirmation = build_confirmation_from_tool_call(&call(
                "Write",
                serde_json::json!({
                    "path": "preferred.txt", "file_path": "ignored.txt",
                    "content": lines.join("\n")
                }),
            ))
            .await;
            let ConfirmationDetails::CreateFile {
                file_path,
                content_preview,
            } = confirmation.details
            else {
                panic!("expected create preview");
            };
            assert_eq!(file_path, "preferred.txt");
            let first_twenty = lines
                .iter()
                .take(20)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            let expected = if count > 20 {
                i18n::t1("ui.confirm.msg.remaining_omitted")
                    .replace("{0}", &first_twenty)
                    .replace("{1}", "1")
            } else {
                first_twenty
            };
            assert_eq!(content_preview, expected);
        }
    }

    #[tokio::test]
    async fn read_ranges_keep_offset_limit_priority_over_line_ranges() {
        for (range, expected) in [
            (serde_json::json!({}), ""),
            (
                serde_json::json!({"offset": 0, "limit": 2, "start_line": 9, "end_line": 12}),
                " [offset: 0, limit: 2]",
            ),
            (
                serde_json::json!({"offset": 3, "start_line": 9}),
                " [offset: 3]",
            ),
            (
                serde_json::json!({"limit": 4, "end_line": 12}),
                " [limit: 4]",
            ),
            (
                serde_json::json!({"start_line": 9, "end_line": 12}),
                " [9-12]",
            ),
            (serde_json::json!({"start_line": 9}), " [9-]"),
            (serde_json::json!({"end_line": 12}), " [-12]"),
        ] {
            let mut args = range;
            args["file_path"] = serde_json::json!("fixture.txt");
            let confirmation = build_confirmation_from_tool_call(&call("Read", args)).await;
            assert!(
                matches!(confirmation.details, ConfirmationDetails::ShellCommand {
                command, estimated_risk: RiskLevel::Low, diff_preview: None, ..
            } if command == format!("Read fixture.txt{expected}"))
            );
        }
    }

    #[tokio::test]
    async fn plan_preview_truncates_at_eight_hundred_characters() {
        for count in [800, 801] {
            let plan = "界".repeat(count);
            let confirmation = build_confirmation_from_tool_call(&call(
                "ExitPlanMode",
                serde_json::json!({"plan": plan}),
            ))
            .await;
            let expected = if count > 800 {
                format!("{}...", "界".repeat(800))
            } else {
                plan
            };
            assert!(
                matches!(confirmation.details, ConfirmationDetails::ShellCommand {
                command, estimated_risk: RiskLevel::Low, diff_preview: None, ..
            } if command == expected)
            );
        }
    }

    #[tokio::test]
    async fn bash_keeps_parameter_priority_and_risk_threshold() {
        for command in ["pwd", "printf hello | wc -c"] {
            let confirmation = build_confirmation_from_tool_call(&call(
                "Bash",
                serde_json::json!({
                    "command": command, "CommandLine": "ignored",
                    "dir_path": "preferred-dir", "working_dir": "ignored-dir"
                }),
            ))
            .await;
            let risk = crate::agent::policies::tool_gate::estimate_bash_risk(command);
            assert_eq!(
                confirmation.is_dangerous,
                matches!(
                    risk,
                    RiskLevel::Medium | RiskLevel::High | RiskLevel::Critical
                )
            );
            assert!(
                matches!(confirmation.details, ConfirmationDetails::ShellCommand {
                command: actual, working_dir, estimated_risk, diff_preview: None
            } if actual == command && working_dir == "preferred-dir"
                && std::mem::discriminant(&estimated_risk) == std::mem::discriminant(&risk))
            );
        }
    }
}

//! AskUserQuestion 参数归一化为确认协议数据。

/// 直接从 AskUserQuestion 的 JSON 参数构建确认数据，不经过通用工具调用构造器。
///
/// 支持两种入参形态（对标 Claude Code）：
/// - `questions` 数组：每项含 `question` / `header` / `options` / `multiSelect`；
/// - 旧形态：顶层单个 `question` + `options` + `multiSelect`，包成单问题数组。
///
/// 两种形态里 `options` 都可能被 LLM 写成 JSON 字符串或逗号分隔的
/// label 串，走 [`parse_options_value`] 统一容错。
pub(super) fn build_ask_user_question_confirmation(
    args: &serde_json::Value,
) -> crate::types::ToolConfirmation {
    use crate::types::{AskUserQuestionItem, ConfirmationDetails, ConfirmationType};

    // 单个原始问题 JSON → 规范化的 AskUserQuestionItem。
    let to_item = |raw: &serde_json::Value| {
        let question = raw
            .get("question")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let header = raw
            .get("header")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let multi_select = raw
            .get("multiSelect")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        AskUserQuestionItem {
            question,
            header,
            options: raw
                .get("options")
                .map(parse_options_value)
                .unwrap_or_default(),
            multi_select,
        }
    };

    let questions: Vec<AskUserQuestionItem> = match args.get("questions") {
        // questions 数组形态——每个元素独立解析。
        Some(serde_json::Value::Array(arr)) => arr.iter().map(to_item).collect(),
        // 单问题形态（兼容旧调用，也是绝大多数调用的现实路径）。
        _ => vec![to_item(args)],
    };

    crate::types::ToolConfirmation {
        tool_name: "AskUserQuestion".to_string(),
        operation_type: ConfirmationType::AskUserQuestion,
        details: ConfirmationDetails::AskUserQuestion { questions },
        is_dangerous: false,
        outcome: None,
        outcome_state: Default::default(),
        reason: None,
        presentation: Default::default(),
    }
}

/// 解析 AskUserQuestion 的 `options` 字段值，容忍三种写法：
/// 1. 正常的对象数组；
/// 2. JSON 字符串（部分 LLM 会把数组序列化成字符串再塞回来）；
/// 3. 逗号分隔的 label 串（如 `"Yes, No"`）——每个 label 生成一个选项。
fn parse_options_value(raw: &serde_json::Value) -> Vec<crate::types::AskUserQuestionOption> {
    use crate::types::AskUserQuestionOption;

    match raw {
        serde_json::Value::Array(items) => items
            .iter()
            .map(|opt| AskUserQuestionOption {
                label: opt
                    .get("label")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                description: opt
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                preview: opt
                    .get("preview")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
            })
            .collect(),
        serde_json::Value::String(s) => {
            let s = s.trim();
            if (s.starts_with('[') && s.ends_with(']')) || (s.starts_with('{') && s.ends_with('}'))
            {
                match serde_json::from_str::<serde_json::Value>(s) {
                    Ok(parsed) => parse_options_value(&parsed),
                    Err(e) => {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[AskUserQuestion] invalid options JSON: {e}"
                        ));
                        Vec::new()
                    }
                }
            } else {
                s.split(',')
                    .map(|label| {
                        let label = label.trim().trim_matches('"').trim();
                        AskUserQuestionOption {
                            label: label.to_string(),
                            description: label.to_string(),
                            preview: None,
                        }
                    })
                    .collect()
            }
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_accept_arrays_json_strings_and_comma_separated_labels() {
        let cases = [
            (
                serde_json::json!([
                    {"label": "Yes", "description": "Continue", "preview": "safe"},
                    {"label": "No"}
                ]),
                vec![("Yes", "Continue", Some("safe")), ("No", "", None)],
            ),
            (
                serde_json::json!("[{\"label\":\"A\",\"description\":\"first\"}]"),
                vec![("A", "first", None)],
            ),
            (
                serde_json::json!(" Yes, \"No\" "),
                vec![("Yes", "Yes", None), ("No", "No", None)],
            ),
        ];

        for (raw, expected) in cases {
            let options = parse_options_value(&raw);
            assert_eq!(
                options
                    .iter()
                    .map(|option| (
                        option.label.as_str(),
                        option.description.as_str(),
                        option.preview.as_deref()
                    ))
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn malformed_and_unexpected_options_fall_back_to_empty() {
        for raw in [
            serde_json::json!("[{invalid JSON]"),
            serde_json::json!(null),
            serde_json::json!(17),
        ] {
            assert!(parse_options_value(&raw).is_empty());
        }
    }

    #[test]
    fn questions_array_and_legacy_single_question_keep_their_shapes() {
        let multi = build_ask_user_question_confirmation(&serde_json::json!({
            "questions": [
                {"question": "Pick one", "header": "Target", "options": [{"label": "A"}, {"label": "B"}], "multiSelect": true},
                {"question": "Pick two", "options": "C, D"}
            ]
        }));
        let crate::types::ConfirmationDetails::AskUserQuestion { questions } = multi.details else {
            panic!("expected question list");
        };
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].header.as_deref(), Some("Target"));
        assert!(questions[0].multi_select);
        assert_eq!(questions[0].options.len(), 2);
        assert_eq!(questions[1].options[1].label, "D");

        let legacy = build_ask_user_question_confirmation(&serde_json::json!({
            "question": "Legacy question", "options": [{"label": "Keep"}, {"label": "Discard"}]
        }));
        let crate::types::ConfirmationDetails::AskUserQuestion { questions } = legacy.details
        else {
            panic!("expected legacy question wrapper");
        };
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].question, "Legacy question");
        assert_eq!(questions[0].options[1].label, "Discard");
        assert!(!questions[0].multi_select);
    }
}

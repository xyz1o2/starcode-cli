//! AskUserQuestion 与工具构造共用参数解析，禁止桥接层猜测或吞掉无效问题。

pub(super) fn build_ask_user_question_confirmation(
    args: &serde_json::Value,
) -> Result<crate::types::ToolConfirmation, Box<dyn std::error::Error + Send + Sync>> {
    use crate::core::tools::ask_user_question::parse_ask_user_questions;
    use crate::types::{ConfirmationDetails, ConfirmationType};

    let questions = parse_ask_user_questions(args.clone())?;
    Ok(crate::types::ToolConfirmation {
        tool_name: "AskUserQuestion".to_string(),
        operation_type: ConfirmationType::AskUserQuestion,
        details: ConfirmationDetails::AskUserQuestion { questions },
        is_dangerous: false,
        outcome: None,
        outcome_state: Default::default(),
        reason: None,
        presentation: Default::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tools::ask_user_question::parse_ask_user_questions;
    use crate::types::ConfirmationDetails;
    use serde_json::json;

    #[test]
    fn bridge_and_tool_share_question_normalization() {
        for raw in [
            json!({"question": "Legacy", "options": ["Keep", "Discard"], "multi_select": true}),
            json!({"questions": json!([
                {"question": "First", "header": "Target", "multiSelect": true,
                 "options": "[{\"label\":\"A\",\"preview\":\"**preview**\"}]"},
                {"question": "Second", "options": "C, D"}
            ]).to_string()}),
            json!({"question": "Free text"}),
        ] {
            let confirmation = build_ask_user_question_confirmation(&raw).unwrap();
            let ConfirmationDetails::AskUserQuestion { questions } = confirmation.details else {
                panic!("expected question list");
            };
            assert_eq!(
                serde_json::to_value(questions).unwrap(),
                serde_json::to_value(parse_ask_user_questions(raw).unwrap()).unwrap()
            );
        }
    }

    #[test]
    fn bridge_rejects_invalid_questions_instead_of_silently_dropping_them() {
        for raw in [
            json!({"questions": []}),
            json!({"questions": "invalid JSON"}),
            json!({"question": " "}),
            json!({"question": "Pick", "options": [{"label": ""}]}),
            json!({"question": "Pick", "options": "[{invalid JSON]"}),
        ] {
            assert!(build_ask_user_question_confirmation(&raw).is_err(), "{raw}");
        }
    }
}

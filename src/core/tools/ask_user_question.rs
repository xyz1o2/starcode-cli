use crate::core::config::Config;
use crate::core::confirmation_bus::MessageBus;
use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, ToolCallConfirmationDetails, ToolInvocation, ToolLocation,
    ToolResult,
};
use crate::types::{AskUserAnswer, AskUserQuestionItem};

/// 把整包答案格式化成给模型的文本与界面摘要。
/// `User has answered your questions: "q"="a, b" ...`。
fn format_user_answers(answers: &[AskUserAnswer]) -> (String, String) {
    let mut llm_content = String::from("User has answered your questions:\n\n");
    for answer in answers {
        let mut parts = answer.selected.clone();
        if let Some(ref text) = answer.text_input {
            if !text.is_empty() {
                parts.push(text.clone());
            }
        }
        llm_content.push_str(&format!(
            "\"{}\"=\"{}\"\n",
            answer.question,
            parts.join(", ")
        ));
    }
    llm_content.push_str("\nYou can now continue with the user's answers in mind.");

    let display = if answers.len() == 1 {
        let a = &answers[0];
        let mut parts = a.selected.clone();
        if let Some(ref text) = a.text_input {
            if !text.is_empty() {
                parts.push(text.clone());
            }
        }
        format!("User answered: {}", parts.join(", "))
    } else {
        format!("User answered {} questions", answers.len())
    };
    (llm_content, display)
}
use crate::types::ToolConfirmationOutcome;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

pub struct AskUserQuestionTool;

/// Tool 和 confirmation bridge 共用的唯一解析入口。
/// schema 推荐每题 2–4 个选项；运行时保留旧接口的自由文本和单选项。
pub(crate) fn parse_ask_user_questions(
    mut params: serde_json::Value,
) -> Result<Vec<AskUserQuestionItem>, Box<dyn std::error::Error + Send + Sync>> {
    let object = params
        .as_object_mut()
        .ok_or("AskUserQuestion parameters must be an object")?;
    let mut raw = if let Some(questions) = object.remove("questions") {
        match questions {
            serde_json::Value::String(raw) => serde_json::from_str(&raw)?,
            questions => questions,
        }
    } else {
        serde_json::json!([params])
    };
    let items = raw.as_array_mut().ok_or("questions must be an array")?;
    if !(1..=4).contains(&items.len()) {
        return Err("AskUserQuestion requires 1-4 questions".into());
    }
    for item in items {
        let item = item
            .as_object_mut()
            .ok_or("each question must be an object")?;
        let options = item
            .entry("options")
            .or_insert_with(|| serde_json::json!([]));
        if let Some(raw) = options.as_str() {
            let raw = raw.trim();
            *options = if raw.starts_with('[') || raw.starts_with('{') {
                // 看起来像 JSON 却损坏时不能悄悄变成一个 label。
                serde_json::from_str(raw)?
            } else if raw.is_empty() {
                serde_json::json!([])
            } else {
                serde_json::Value::Array(
                    raw.split(',')
                        .map(|label| {
                            let label = label.trim().trim_matches('"').trim();
                            serde_json::json!({"label": label, "description": label})
                        })
                        .collect(),
                )
            };
        }
        // 兼容旧 bridge 接受的 label 数组，但不把无效对象静默转成空选项。
        if let Some(options) = options.as_array_mut() {
            for option in options {
                if let Some(label) = option.as_str() {
                    *option = serde_json::json!({"label": label, "description": label});
                }
            }
        }
    }
    let questions: Vec<AskUserQuestionItem> = serde_json::from_value(raw)?;
    let mut seen = HashSet::new();
    for question in &questions {
        if question.question.trim().is_empty() || !seen.insert(question.question.trim()) {
            return Err("questions must have non-empty, unique question text".into());
        }
        let mut labels = HashSet::new();
        for option in &question.options {
            if option.label.trim().is_empty() || !labels.insert(option.label.trim()) {
                return Err("options must have non-empty, unique labels".into());
            }
        }
        if let Some(installation) = &question.installation {
            if installation.packages.is_empty()
                || installation
                    .packages
                    .iter()
                    .any(|name| name.trim().is_empty())
                || installation.reason.trim().is_empty()
                || installation.command.trim().is_empty()
                || installation.scope.trim().is_empty()
                || installation.install_option.trim().is_empty()
                || installation.skip_option.trim().is_empty()
                || installation.install_option == installation.skip_option
                || !question
                    .options
                    .iter()
                    .any(|option| option.label == installation.install_option)
                || !question
                    .options
                    .iter()
                    .any(|option| option.label == installation.skip_option)
                || question.multi_select
                || question.options.len() < 2
            {
                return Err("installation requires packages, reason, command, scope and a single-select question with install/skip options".into());
            }
        }
    }
    Ok(questions)
}

/// 回答按题目原文对应，允许乱序提交，但必须完整、唯一且选项属于该题。
fn validate_user_answers(
    questions: &[AskUserQuestionItem],
    answers: &[AskUserAnswer],
) -> Result<(), String> {
    if answers.len() != questions.len() {
        return Err("every question must be answered exactly once".into());
    }
    let mut seen = HashSet::new();
    for answer in answers {
        let question = questions
            .iter()
            .find(|q| q.question == answer.question)
            .ok_or("answer refers to an unknown question")?;
        if !seen.insert(answer.question.as_str()) {
            return Err("duplicate question in answers".into());
        }
        if !question.multi_select && answer.selected.len() > 1 {
            return Err("single-select question received multiple selections".into());
        }
        if !question.multi_select
            && !answer.selected.is_empty()
            && answer
                .text_input
                .as_ref()
                .is_some_and(|text| !text.trim().is_empty())
        {
            return Err("single-select answer cannot combine an option and custom text".into());
        }
        let mut selected = HashSet::new();
        for label in &answer.selected {
            if !question.options.iter().any(|option| &option.label == label) {
                return Err("answer contains an unknown option label".into());
            }
            if !selected.insert(label.as_str()) {
                return Err("answer contains duplicate selections".into());
            }
        }
        if answer.selected.is_empty()
            && answer
                .text_input
                .as_deref()
                .is_none_or(|text| text.trim().is_empty())
        {
            return Err("answer must include a selection or non-empty custom text".into());
        }
    }
    Ok(())
}

fn interaction_error(error_type: &str, message: impl Into<String>) -> ToolResult {
    let message = message.into();
    ToolResult {
        llm_content: Some(message.clone()),
        return_display: Some(message.clone()),
        output: message.clone(),
        error: Some(crate::core::tools::tools::ToolError {
            error_type: error_type.into(),
            message,
        }),
        data: None,
    }
}

impl AskUserQuestionTool {
    pub fn new(_config: Arc<Config>, _message_bus: Arc<MessageBus>) -> Self {
        Self
    }
}

impl BaseDeclarativeTool for AskUserQuestionTool {
    fn name(&self) -> &str {
        "AskUserQuestion"
    }

    fn display_name(&self) -> &str {
        "Ask User Question"
    }

    fn description(&self) -> &str {
        "Asks the user a question with a set of predefined options. Use this when you need to gather user preferences, clarify ambiguous instructions, or get decisions on implementation choices. The user can select one or more options (multiSelect: true). Users will always be able to select 'Other' to provide custom text input."
    }

    fn kind(&self) -> Kind {
        Kind::Other
    }

    fn requires_user_interaction(&self) -> bool {
        true
    }

    fn requires_invocation_confirmation(&self) -> bool {
        // 授权只能允许调用工具，不能替用户填写本次业务答案。
        true
    }

    fn parameter_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "description": "1-4 questions to ask at once. Each item has question/header/options/multiSelect. When present, top-level question/options are ignored. Use this for multi-step interviews.",
                    "minItems": 1,
                    "maxItems": 4,
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": {"type": "string", "description": "The question to ask."},
                            "header": {"type": "string", "description": "Short header label."},
                            "options": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": 4,
                                "description": "2-4 predefined options.",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": {"type": "string"},
                                        "description": {"type": "string"},
                                        "preview": {"type": "string", "description": "Optional markdown preview for this option."}
                                    },
                                    "required": ["label", "description"]
                                }
                            },
                            "multiSelect": {"type": "boolean", "description": "Allow multiple selections. Defaults to false."},
                            "installation": {
                                "type": "object",
                                "description": "Optional installation details. Use a single-select install/skip question; choosing install still requires the normal tool permission check.",
                                "properties": {
                                    "packages": {"type": "array", "items": {"type": "string"}, "minItems": 1},
                                    "reason": {"type": "string"},
                                    "command": {"type": "string"},
                                    "scope": {"type": "string"},
                                    "installOption": {"type": "string"},
                                    "skipOption": {"type": "string"}
                                },
                                "required": ["packages", "reason", "command", "scope", "installOption", "skipOption"]
                            }
                        },
                        "required": ["question", "options"]
                    }
                },
                "question": {
                    "type": "string",
                    "description": "The question to ask the user (single-question legacy form)."
                },
                "header": {
                    "type": "string",
                    "description": "A header text to display above the question."
                },
                "options": {
                    "type": "array",
                    "description": "A list of predefined options for the user to choose from (single-question legacy form).",
                    "items": {
                        "type": "object",
                        "properties": {
                            "label": {
                                "type": "string",
                                "description": "A short label for this option (e.g., 'Fix all errors')."
                            },
                            "description": {
                                "type": "string",
                                "description": "A longer description of what this option means."
                            },
                            "preview": {
                                "type": "string",
                                "description": "Optional markdown content to preview when this option is focused."
                            }
                        },
                        "required": ["label", "description"]
                    }
                },
                "multiSelect": {
                    "type": "boolean",
                    "description": "If true, the user can select multiple options. Defaults to false (single selection)."
                }
                ,"installation": {
                    "type": "object",
                    "description": "Optional installation details for a dependency question.",
                    "properties": {
                        "packages": {"type": "array", "items": {"type": "string"}, "minItems": 1},
                        "reason": {"type": "string"},
                        "command": {"type": "string"},
                        "scope": {"type": "string"},
                        "installOption": {"type": "string"},
                        "skipOption": {"type": "string"}
                    },
                    "required": ["packages", "reason", "command", "scope", "installOption", "skipOption"]
                }
            },
            "anyOf": [
                {"required": ["questions"]},
                {"required": ["question", "options"]}
            ]
        })
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let questions = parse_ask_user_questions(params)?;
        Ok(Box::new(AskUserQuestionInvocation {
            questions,
            outcome: Arc::new(Mutex::new(None)),
        }))
    }
}

pub struct AskUserQuestionInvocation {
    questions: Vec<AskUserQuestionItem>,
    outcome: Arc<Mutex<Option<ToolConfirmationOutcome>>>,
}

impl AskUserQuestionInvocation {
    fn build_prompt(&self) -> String {
        let mut prompt = String::new();
        for question in &self.questions {
            if let Some(header) = &question.header {
                prompt.push_str(&format!("# {}\n\n", header));
            }
            prompt.push_str(&format!("**{}**\n\n", question.question));
            for (i, option) in question.options.iter().enumerate() {
                prompt.push_str(&format!(
                    "  {}. **{}** — {}\n",
                    i + 1,
                    option.label,
                    option.description
                ));
            }
            if question.multi_select {
                prompt.push_str("\n(You may select multiple options)\n");
            }
            if let Some(installation) = &question.installation {
                prompt.push_str(
                    "\nInstallation details (selection does not grant execution permission):\n",
                );
                prompt.push_str(&format!(
                    "- Packages: {}\n- Reason: {}\n- Command: {}\n- Scope: {}\n- Install option: {}\n- Skip option: {}\n",
                    installation.packages.join(", "),
                    installation.reason,
                    installation.command,
                    installation.scope,
                    installation.install_option,
                    installation.skip_option
                ));
            }
            prompt.push('\n');
        }
        prompt
    }

    fn title(&self) -> String {
        if self.questions.len() > 1 {
            return format!("Questions ({})", self.questions.len());
        }
        let question = &self.questions[0];
        let title = question
            .header
            .as_deref()
            .filter(|h| !h.trim().is_empty())
            .unwrap_or(&question.question);
        crate::utils::string_utils::truncate_with_ellipsis(title, 60)
    }
}

impl ToolInvocation for AskUserQuestionInvocation {
    fn get_description(&self) -> String {
        format!("Ask User: {}", self.title())
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        vec![]
    }

    fn should_confirm_execute(
        &self,
        _abort_signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        Option<ToolCallConfirmationDetails>,
                        Box<dyn std::error::Error + Send + Sync>,
                    >,
                > + Send,
        >,
    > {
        let prompt = self.build_prompt();
        let title = self.title();
        let outcome = self.outcome.clone();
        let selection_mode = if self.questions.len() > 1 {
            "逐题回答"
        } else if self.questions[0].multi_select {
            "多选"
        } else {
            "单选"
        };

        Box::pin(async move {
            Ok(Some(ToolCallConfirmationDetails {
                confirmation_type: crate::core::tools::tools::ConfirmationType::Ask,
                title: format!("{} ({})", title, selection_mode),
                prompt,
                on_confirm: std::sync::Arc::new(move |confirmation_outcome, _feedback| {
                    if let Ok(mut stored) = outcome.lock() {
                        *stored = Some(confirmation_outcome);
                    }
                }),
            }))
        })
    }

    fn execute(
        &self,
        _signal: Option<&tokio_util::sync::CancellationToken>,
        _update_output: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<ToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let stored = self
                .outcome
                .lock()
                .map_err(|e| {
                    Box::new(std::io::Error::other(e.to_string())) as Box<dyn std::error::Error>
                })?
                .clone();
            let answers = match stored {
                Some(ToolConfirmationOutcome::UserAnswers { answers }) => answers,
                Some(ToolConfirmationOutcome::UserAnswer { answers, text_input }) => {
                    if self.questions.len() != 1 {
                        return Ok(interaction_error(
                            "INVALID_USER_ANSWERS",
                            "Legacy UserAnswer is only valid for a single question.",
                        ));
                    }
                    vec![AskUserAnswer {
                        question: self.questions[0].question.clone(),
                        selected: answers,
                        text_input,
                    }]
                }
                Some(ToolConfirmationOutcome::Cancel) => {
                    return Ok(ToolResult {
                        llm_content: Some("User cancelled the question; no answers were collected.".into()),
                        return_display: Some("User cancelled the question.".into()),
                        output: "User cancelled the question.".into(),
                        error: None,
                        data: None,
                    });
                }
                // 无回调或仅有权限批准不等于业务交互完成，也不代表用户拒答。
                _ => return Ok(interaction_error(
                    "INTERACTION_NOT_COMPLETED",
                    "AskUserQuestion interaction not completed: no structured user answers were received. Permission approval is not an answer.",
                )),
            };
            if let Err(reason) = validate_user_answers(&self.questions, &answers) {
                return Ok(interaction_error("INVALID_USER_ANSWERS", reason));
            }
            // 即使客户端乱序提交，也按原提问顺序返回。
            let ordered: Vec<_> = self
                .questions
                .iter()
                .map(|question| {
                    answers
                        .iter()
                        .find(|answer| answer.question == question.question)
                        .unwrap()
                        .clone()
                })
                .collect();
            let (llm_content, display) = format_user_answers(&ordered);
            Ok(ToolResult {
                llm_content: Some(llm_content),
                return_display: Some(display.clone()),
                output: display,
                error: None,
                data: None,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_answers_are_expanded_and_not_left_waiting() {
        let answers = vec![
            AskUserAnswer {
                question: "Pick one".into(),
                selected: vec!["A".into(), "B".into()],
                text_input: Some("plus context".into()),
            },
            AskUserAnswer {
                question: "Custom".into(),
                selected: vec![],
                text_input: Some("my own answer".into()),
            },
        ];
        let (llm, display) = format_user_answers(&answers);
        assert!(llm.contains("User has answered your questions:"));
        assert!(llm.contains("\"Pick one\"=\"A, B, plus context\""));
        assert!(llm.contains("\"Custom\"=\"my own answer\""));
        assert!(!llm.contains("Please wait for the user to reply"));
        assert_eq!(display, "User answered 2 questions");
    }

    #[test]
    fn legacy_params_are_wrapped_into_questions() {
        let questions = parse_ask_user_questions(serde_json::json!({
            "question": "Keep or discard?",
            "options": [{"label": "Keep"}],
            "multiSelect": true
        }))
        .unwrap();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].question, "Keep or discard?");
        assert!(questions[0].multi_select);
        assert_eq!(questions[0].options.len(), 1);
        assert!(
            parse_ask_user_questions(serde_json::json!({"question": "Free text"})).unwrap()[0]
                .options
                .is_empty()
        );
    }

    #[test]
    fn questions_array_takes_precedence_over_legacy_fields() {
        let questions = parse_ask_user_questions(serde_json::json!({
            "question": "ignored", "options": 17, "multiSelect": "ignored",
            "questions": [
                {"question": "First", "options": [{"label": "A"}]},
                {"question": "Second", "options": [{"label": "B"}]}
            ]
        }))
        .unwrap();
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].question, "First");
        assert_eq!(questions[1].question, "Second");
    }

    #[test]
    fn stringified_questions_and_options_are_coerced() {
        let questions_json = serde_json::json!([
            {"question": "Pick one", "header": "Target", "multiSelect": true,
             "options": "[{\"label\":\"A\",\"description\":\"first\",\"preview\":\"# A\"},{\"label\":\"B\"}]"},
            {"question": "Pick two", "multi_select": true, "options": "C, D"}
        ]).to_string();
        let questions =
            parse_ask_user_questions(serde_json::json!({"questions": questions_json})).unwrap();
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].header.as_deref(), Some("Target"));
        assert!(questions[0].multi_select);
        assert!(questions[1].multi_select);
        assert_eq!(questions[0].options[0].preview.as_deref(), Some("# A"));
        assert_eq!(questions[1].options[1].label, "D");
        let legacy = parse_ask_user_questions(serde_json::json!({
            "question": "Legacy", "multi_select": true, "options": "A, B"
        }))
        .unwrap();
        assert!(legacy[0].multi_select);
        assert_eq!(legacy[0].options[1].label, "B");
    }

    #[test]
    fn multi_select_serde_accepts_both_spellings_and_serializes_camel_case() {
        for spelling in ["multiSelect", "multi_select"] {
            let mut raw = serde_json::json!({"question": "Pick", "options": []});
            raw[spelling] = serde_json::json!(true);
            let question: AskUserQuestionItem = serde_json::from_value(raw).unwrap();
            assert!(question.multi_select);
            let wire = serde_json::to_value(question).unwrap();
            assert_eq!(wire["multiSelect"], true);
            assert!(wire.get("multi_select").is_none());
        }
    }

    #[test]
    fn invalid_questions_are_rejected_without_legacy_fallback() {
        for raw in [
            serde_json::json!({}),
            serde_json::json!({"question": "Valid legacy", "questions": []}),
            serde_json::json!({"questions": [
                {"question": "A"}, {"question": "B"}, {"question": "C"},
                {"question": "D"}, {"question": "E"}
            ]}),
            serde_json::json!({"questions": "not JSON"}),
            serde_json::json!({"questions": {"question": "A"}}),
            serde_json::json!({"questions": [null]}),
            serde_json::json!({"question": "  "}),
            serde_json::json!({"questions": [{"question": "Same"}, {"question": " Same "}]}),
            serde_json::json!({"question": "Pick", "options": [{"label": " "}]}),
            serde_json::json!({"question": "Pick", "options": [{"description": "missing label"}]}),
            serde_json::json!({"question": "Pick", "options": [{"label": "A"}, {"label": " A "}]}),
            serde_json::json!({"question": "Pick", "options": "A,,B"}),
            serde_json::json!({"question": "Pick", "options": "[{bad JSON]"}),
            serde_json::json!({"question": "Pick", "options": 17}),
            serde_json::json!({"question": "Pick", "options": null}),
        ] {
            assert!(parse_ask_user_questions(raw.clone()).is_err(), "{raw}");
            assert!(AskUserQuestionTool.create_invocation(raw).is_err());
        }
        let four = (0..4)
            .map(|i| serde_json::json!({"question": format!("Question {i}")}))
            .collect::<Vec<_>>();
        assert_eq!(
            parse_ask_user_questions(serde_json::json!({"questions": four}))
                .unwrap()
                .len(),
            4
        );
    }

    fn invocation(raw: serde_json::Value) -> Box<dyn ToolInvocation> {
        AskUserQuestionTool.create_invocation(raw).unwrap()
    }

    fn answer(question: &str, labels: &[&str], text: Option<&str>) -> AskUserAnswer {
        AskUserAnswer {
            question: question.into(),
            selected: labels.iter().map(|label| (*label).into()).collect(),
            text_input: text.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn normalized_questions_drive_metadata_and_every_prompt() {
        let tool = AskUserQuestionTool;
        assert!(tool.requires_invocation_confirmation());
        assert!(tool.requires_user_interaction());
        assert!(
            tool.parameter_schema()["properties"]["questions"]["items"]["properties"]["options"]
                ["items"]["properties"]
                .get("preview")
                .is_some()
        );
        let single = invocation(serde_json::json!({"questions": [
            {"question": "Actual", "header": "Actual header", "multiSelect": true, "options": ["A"]}
        ]}));
        assert!(single.get_description().contains("Actual header"));
        let details = single.should_confirm_execute(None).await.unwrap().unwrap();
        assert!(details.title.contains("多选"));
        assert!(details.prompt.contains("Actual"));
        let multi = invocation(serde_json::json!({"question": "ignored", "questions": [
            {"question": "First", "header": "One", "options": ["A"]},
            {"question": "Second", "header": "Two", "multiSelect": true, "options": ["B"]}
        ]}));
        let details = multi.should_confirm_execute(None).await.unwrap().unwrap();
        for content in ["First", "Second", "One", "Two", "**A**", "**B**"] {
            assert!(details.prompt.contains(content), "{content}");
        }
        assert!(details.title.contains("2"));
        assert!(!details.prompt.contains("ignored"));
    }

    #[tokio::test]
    async fn missing_or_approval_only_outcomes_are_interaction_errors() {
        for outcome in [
            None,
            Some(ToolConfirmationOutcome::ProceedOnce),
            Some(ToolConfirmationOutcome::AllowSession),
            Some(ToolConfirmationOutcome::ProceedAlways),
            Some(ToolConfirmationOutcome::ProceedAlwaysAndSave),
        ] {
            let call = invocation(serde_json::json!({"question": "Pick", "options": ["A"]}));
            if let Some(outcome) = outcome {
                let details = call.should_confirm_execute(None).await.unwrap().unwrap();
                (details.on_confirm)(outcome, None);
            }
            let result = call.execute(None, None).await.unwrap();
            assert_eq!(
                result.error.unwrap().error_type,
                "INTERACTION_NOT_COMPLETED"
            );
            assert!(!result.output.contains("User did not respond"));
        }
    }

    #[tokio::test]
    async fn user_answers_require_complete_unique_questions_and_valid_selections() {
        let questions = parse_ask_user_questions(serde_json::json!({"questions": [
            {"question": "First", "options": ["A", "B"]},
            {"question": "Second", "multiSelect": true, "options": ["C", "D"]}
        ]}))
        .unwrap();
        let a = answer("First", &["A"], None);
        let b = answer("Second", &["C", "D"], Some("context"));
        assert!(validate_user_answers(&questions, &[b.clone(), a.clone()]).is_ok());
        assert!(validate_user_answers(
            &questions,
            &[answer("First", &[], Some("custom")), b.clone()]
        )
        .is_ok());
        for answers in [
            vec![],
            vec![a.clone()],
            vec![a.clone(), a.clone()],
            vec![a.clone(), b.clone(), b.clone()],
            vec![answer("Unknown", &["A"], None), b.clone()],
            vec![answer("First", &["C"], None), b.clone()],
            vec![answer("First", &["A", "B"], None), b.clone()],
            vec![a.clone(), answer("Second", &["C", "C"], None)],
            vec![a.clone(), answer("Second", &[], Some("  "))],
        ] {
            let call = AskUserQuestionInvocation {
                questions: questions.clone(),
                outcome: Arc::new(Mutex::new(Some(ToolConfirmationOutcome::UserAnswers {
                    answers,
                }))),
            };
            let result = call.execute(None, None).await.unwrap();
            assert_eq!(result.error.unwrap().error_type, "INVALID_USER_ANSWERS");
        }
        let call = AskUserQuestionInvocation {
            questions,
            outcome: Arc::new(Mutex::new(Some(ToolConfirmationOutcome::UserAnswers {
                answers: vec![b, a],
            }))),
        };
        let result = call.execute(None, None).await.unwrap();
        assert!(result.error.is_none());
        let llm = result.llm_content.unwrap();
        assert!(llm.find("First").unwrap() < llm.find("Second").unwrap());
    }

    #[tokio::test]
    async fn legacy_user_answer_is_single_question_only_and_cancel_is_explicit() {
        let outcome = ToolConfirmationOutcome::UserAnswer {
            answers: vec!["A".into()],
            text_input: None,
        };
        for (raw, valid) in [
            (
                serde_json::json!({"question": "Single", "options": ["A"]}),
                true,
            ),
            (
                serde_json::json!({"questions": [{"question": "First", "options": ["A"]}, {"question": "Second"}]}),
                false,
            ),
        ] {
            let call = invocation(raw);
            let details = call.should_confirm_execute(None).await.unwrap().unwrap();
            (details.on_confirm)(outcome.clone(), None);
            assert_eq!(
                call.execute(None, None).await.unwrap().error.is_none(),
                valid
            );
        }
        let call = invocation(serde_json::json!({"question": "Free text"}));
        let details = call.should_confirm_execute(None).await.unwrap().unwrap();
        (details.on_confirm)(
            ToolConfirmationOutcome::UserAnswer {
                answers: vec![],
                text_input: Some("custom".into()),
            },
            None,
        );
        assert!(call.execute(None, None).await.unwrap().error.is_none());
        (details.on_confirm)(ToolConfirmationOutcome::Cancel, None);
        let result = call.execute(None, None).await.unwrap();
        assert!(result.error.is_none());
        assert!(result.output.contains("cancelled"));
    }
}

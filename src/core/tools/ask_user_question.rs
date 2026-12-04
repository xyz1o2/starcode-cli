use crate::core::config::Config;
use crate::core::confirmation_bus::MessageBus;
use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, ToolCallConfirmationDetails, ToolInvocation, ToolLocation,
    ToolResult,
};
use crate::types::{AskUserAnswer, AskUserQuestionItem, AskUserQuestionOption};

/// 把整包答案格式化成给模型的文本与界面摘要。
/// 对标 Claude Code：`User has answered your questions: "q"="a, b" ...`。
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
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskUserQuestionParams {
    // 这两种形态二选一：questions 数组（对标 Claude Code）或顶层单问题（旧形态）。
    #[serde(default)]
    pub questions: Vec<AskUserQuestionItem>,
    #[serde(default)]
    pub question: String,
    #[serde(default)]
    pub header: Option<String>,
    #[serde(default)]
    pub options: Vec<AskUserQuestionOption>,
    #[serde(rename = "multiSelect")]
    #[serde(default)]
    pub multi_select: bool,
}

impl AskUserQuestionParams {
    /// 归一化为一个或多个问题；两种入参形态都收敛到这里。
    fn normalized_questions(&self) -> Vec<AskUserQuestionItem> {
        if !self.questions.is_empty() {
            return self.questions.clone();
        }
        vec![AskUserQuestionItem {
            question: self.question.clone(),
            header: self.header.clone(),
            options: self.options.clone(),
            multi_select: self.multi_select,
        }]
    }
}

pub struct AskUserQuestionTool {
    message_bus: Arc<MessageBus>,
}

/// Pre-process ask_user_question params to handle LLM passing options as JSON string.
/// Some LLMs pass `options` as a JSON string like `"[{\"label\": \"Yes\"}]"` instead
/// of an actual array. This function detects and converts such cases.
/// 把可能被字符串化的 `options` 值还原成数组对象列表。
///
/// 有些调用方会把整个参数对象做一次 JSON.stringify，导致嵌套的 `options`
/// 变成字符串。这里统一容错：优先按 JSON 数组解析，失败则按逗号分隔的
/// label 串生成选项。
fn coerce_options_value(value: &mut serde_json::Value) {
    let Some(options) = value.get_mut("options") else {
        return;
    };
    if !options.is_string() {
        return;
    }
    let raw = options.as_str().unwrap_or("").to_string();
    let parsed = serde_json::from_str::<serde_json::Value>(&raw).unwrap_or_else(|_| {
        let labels: Vec<serde_json::Value> = raw
            .split(',')
            .map(|s| {
                let label = s.trim().trim_matches('"').trim();
                serde_json::json!({"label": label, "description": label})
            })
            .collect();
        serde_json::Value::Array(labels)
    });
    *options = parsed;
}

fn preprocess_ask_user_params(
    params: serde_json::Value,
) -> Result<AskUserQuestionParams, Box<dyn std::error::Error + Send + Sync>> {
    let mut params = params;

    // 整个 questions 数组可能被序列化成 JSON 字符串。
    if let Some(questions) = params.get_mut("questions") {
        if questions.is_string() {
            if let Some(raw) = questions.as_str() {
                if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(raw) {
                    if let Some(arr) = parsed.as_array_mut() {
                        for question in arr.iter_mut() {
                            coerce_options_value(question);
                        }
                    }
                    *questions = parsed;
                }
            }
        } else if questions.is_array() {
            // 数组形态下，每题的 options 也可能被单独字符串化。
            if let Some(arr) = questions.as_array_mut() {
                for question in arr.iter_mut() {
                    coerce_options_value(question);
                }
            }
        }
    }

    // 顶层单问题形态的 options 也可能是字符串。
    coerce_options_value(&mut params);

    Ok(serde_json::from_value(params)?)
}

/// 把顶层单问题形态包成 questions 数组，方便 invocation 统一处理。
fn normalize_params(mut params: AskUserQuestionParams) -> AskUserQuestionParams {
    if params.questions.is_empty() {
        params.questions = vec![AskUserQuestionItem {
            question: params.question.clone(),
            header: params.header.clone(),
            options: params.options.clone(),
            multi_select: params.multi_select,
        }];
    }
    params
}

impl AskUserQuestionTool {
    pub fn new(_config: Arc<Config>, message_bus: Arc<MessageBus>) -> Self {
        Self { message_bus }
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
                                        "description": {"type": "string"}
                                    },
                                    "required": ["label", "description"]
                                }
                            },
                            "multiSelect": {"type": "boolean", "description": "Allow multiple selections. Defaults to false."}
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
        // Pre-process params to handle LLM passing options as JSON string instead of array
        let params = normalize_params(preprocess_ask_user_params(params)?);
        Ok(Box::new(AskUserQuestionInvocation {
            params,
            message_bus: self.message_bus.clone(),
            outcome: Arc::new(Mutex::new(None)),
        }))
    }
}

pub struct AskUserQuestionInvocation {
    params: AskUserQuestionParams,
    message_bus: Arc<MessageBus>,
    outcome: Arc<Mutex<Option<ToolConfirmationOutcome>>>,
}

impl AskUserQuestionInvocation {
    fn format_options_for_display(&self) -> String {
        let mut output = String::new();
        for (i, option) in self.params.options.iter().enumerate() {
            output.push_str(&format!(
                "  {}. **{}** — {}\n",
                i + 1,
                option.label,
                option.description
            ));
        }
        if self.params.multi_select {
            output.push_str("\n(You may select multiple options)\n");
        }
        output
    }

    fn build_prompt(&self) -> String {
        let mut prompt = String::new();

        if let Some(ref header) = self.params.header {
            prompt.push_str(&format!("# {}\n\n", header));
        }

        prompt.push_str(&format!("**{}**\n\n", self.params.question));
        prompt.push_str(&self.format_options_for_display());

        prompt
    }
}

impl ToolInvocation for AskUserQuestionInvocation {
    fn get_description(&self) -> String {
        if let Some(ref header) = self.params.header {
            format!("Ask User: {}", header)
        } else {
            format!(
                "Ask User: {}",
                crate::utils::string_utils::truncate_with_ellipsis(&self.params.question, 60)
            )
        }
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
        let title = self
            .params
            .header
            .clone()
            .unwrap_or_else(|| "Question".to_string());
        let outcome = self.outcome.clone();
        let selection_mode = if self.params.multi_select {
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
        let question = self.params.question.clone();
        let header = self.params.header.clone();
        let options = self.params.options.clone();
        let multi_select = self.params.multi_select;
        let outcome = self.outcome.clone();

        Box::pin(async move {
            let stored = outcome.lock().map_err(|e| {
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    e.to_string(),
                )) as Box<dyn std::error::Error>
            })?;

            match stored.as_ref() {
                Some(ToolConfirmationOutcome::UserAnswer { answers, text_input }) => {
                    // User selected specific options — return them to LLM
                    let mut llm_content = String::new();
                    if let Some(ref h) = header {
                        llm_content.push_str(&format!("## {}\n\n", h));
                    }
                    llm_content.push_str(&format!(
                        "User was asked: **{}**\n\n",
                        question
                    ));

                    if let Some(ref text) = text_input {
                        if !text.is_empty() {
                            llm_content.push_str(&format!("User provided custom input: {}\n\n", text));
                        }
                    }

                    if !answers.is_empty() {
                        llm_content.push_str("User selected:\n");
                        for answer in answers {
                            llm_content.push_str(&format!("- **{}**\n", answer));
                        }
                    }

                    let display = if let Some(ref text) = text_input {
                        if answers.is_empty() {
                            format!("User input: {}", text)
                        } else if answers.len() == 1 {
                            format!("User selected: {} (with input: {})", answers[0], text)
                        } else {
                            format!("User selected {} options (with input: {})", answers.len(), text)
                        }
                    } else if answers.is_empty() {
                        "User submitted no selection.".to_string()
                    } else if answers.len() == 1 {
                        format!("User selected: {}", answers[0])
                    } else {
                        format!("User selected {} options: {}", answers.len(), answers.join(", "))
                    };

                    Ok(ToolResult {
                        llm_content: Some(llm_content),
                        return_display: Some(display.clone()),
                        output: display,
                        error: None,
                        data: None,
                    })
                }
                Some(ToolConfirmationOutcome::UserAnswers { answers }) => {
                    // 多问题场景：UI 逐题收集后整包提交。把每题答案展开给模型。
                    let (llm_content, display) = format_user_answers(answers);
                    Ok(ToolResult {
                        llm_content: Some(llm_content),
                        return_display: Some(display.clone()),
                        output: display,
                        error: None,
                        data: None,
                    })
                }
                Some(ToolConfirmationOutcome::Cancel) => {
                    Ok(ToolResult {
                        llm_content: Some("User cancelled the question. Please continue execution without obtaining additional preference information, or ask again later.".to_string()),
                        return_display: Some("User cancelled the question.".to_string()),
                        output: "User cancelled the question.".to_string(),
                        error: None,
                        data: None,
                    })
                }
                // Legacy confirmation outcomes (ProceedOnce, etc.) — treat as confirmed
                // but without specific answer data
                Some(_) => {
                    let mut llm_content = String::new();
                    if let Some(ref h) = header {
                        llm_content.push_str(&format!("## {}\n\n", h));
                    }
                    llm_content.push_str(&format!(
                        "User was asked: **{}**\n\n",
                        question
                    ));
                    llm_content.push_str("Available options:\n");
                    for (i, opt) in options.iter().enumerate() {
                        llm_content.push_str(&format!(
                            "{}. **{}** — {}\n",
                            i + 1,
                            opt.label,
                            opt.description
                        ));
                    }
                    if multi_select {
                        llm_content.push_str("\n(Multiple selections allowed)\n");
                    }
                    llm_content.push_str("\nPlease wait for the user to reply with their choice in the conversation, then continue execution based on the user's choice.");

                    Ok(ToolResult {
                        llm_content: Some(llm_content),
                        return_display: Some("Question submitted to user, waiting for reply.".to_string()),
                        output: "Question presented to user. Waiting for response.".to_string(),
                        error: None,
                        data: None,
                    })
                }
                None => {
                    Ok(ToolResult {
                        llm_content: Some("User did not respond to the question. Please continue without the user's input.".to_string()),
                        return_display: Some("No response from user.".to_string()),
                        output: "No response from user.".to_string(),
                        error: None,
                        data: None,
                    })
                }
            }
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
        let params: AskUserQuestionParams = serde_json::from_value(serde_json::json!({
            "question": "Keep or discard?",
            "options": [{"label": "Keep", "description": "stay"}, {"label": "Discard", "description": "go"}],
            "multiSelect": true
        }))
        .unwrap();
        let normalized = normalize_params(params);
        assert_eq!(normalized.questions.len(), 1);
        assert_eq!(normalized.questions[0].question, "Keep or discard?");
        assert!(normalized.questions[0].multi_select);
        assert_eq!(normalized.questions[0].options.len(), 2);
    }

    #[test]
    fn questions_array_takes_precedence_over_legacy_fields() {
        let params: AskUserQuestionParams = serde_json::from_value(serde_json::json!({
            "question": "ignored",
            "questions": [
                {"question": "First", "options": [{"label": "A", "description": "a"}]},
                {"question": "Second", "options": [{"label": "B", "description": "b"}]}
            ]
        }))
        .unwrap();
        let normalized = normalize_params(params);
        assert_eq!(normalized.questions.len(), 2);
        assert_eq!(normalized.questions[0].question, "First");
        assert_eq!(normalized.questions[1].question, "Second");
    }

    #[test]
    fn stringified_questions_and_options_are_coerced() {
        // 模拟工具框架把整个 questions 数组做了一次 JSON.stringify，
        // 且每题的 options 也被字符串化的场景。
        let questions_json = serde_json::json!([
            {"question": "Pick one", "header": "Target", "multiSelect": true,
             "options": "[{\"label\":\"A\",\"description\":\"first\"},{\"label\":\"B\",\"description\":\"second\"}]"},
            {"question": "Pick two", "options": "C, D"}
        ])
        .to_string();
        let raw = serde_json::json!({"questions": questions_json});
        let params = preprocess_ask_user_params(raw).unwrap();
        let normalized = normalize_params(params);
        assert_eq!(normalized.questions.len(), 2);
        assert_eq!(normalized.questions[0].question, "Pick one");
        assert_eq!(normalized.questions[0].header.as_deref(), Some("Target"));
        assert!(normalized.questions[0].multi_select);
        assert_eq!(normalized.questions[0].options.len(), 2);
        assert_eq!(normalized.questions[0].options[0].label, "A");
        assert_eq!(normalized.questions[1].options[1].label, "D");
    }
}

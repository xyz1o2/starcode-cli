use crate::types::{StarToolCall, StarToolCallFunction};
use std::collections::HashSet;

/// 仅转换完整的 JSON 工具调用对象；自然语言和未暴露的工具都不是调用请求。
pub(crate) fn json_fallback_extract_tool_call(
    response_text: &str,
    active_tools: &HashSet<String>,
) -> Option<StarToolCall> {
    let json: serde_json::Value = serde_json::from_str(response_text).ok()?;
    let name = json.get("name")?.as_str()?;
    if !active_tools.contains(name) {
        return None;
    }
    let args = json.get("arguments")?;
    if !args.is_object() {
        return None;
    }
    Some(StarToolCall {
        id: format!("call_{}", uuid::Uuid::new_v4().simple()),
        call_type: "function".to_string(),
        function: StarToolCallFunction {
            name: name.to_string(),
            arguments: args.to_string(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active_tools() -> HashSet<String> {
        HashSet::from(["Read".to_string()])
    }

    #[test]
    fn json_fallback_accepts_a_structured_active_tool_call() {
        let call = json_fallback_extract_tool_call(
            r#"{"name":"Read","arguments":{"file_path":"src/lib.rs"}}"#,
            &active_tools(),
        )
        .expect("structured tool call");
        assert_eq!(call.function.name, "Read");
        assert_eq!(call.call_type, "function");
        let args: serde_json::Value = serde_json::from_str(&call.function.arguments).unwrap();
        assert_eq!(args["file_path"], "src/lib.rs");
    }

    #[test]
    fn json_fallback_rejects_prose_and_inactive_tools() {
        for text in [
            "I will read the file.",
            "我会读取文件。",
            r#"{"name":"Bash","arguments":{"command":"pwd"}}"#,
            r#"{"name":"read","arguments":{"file_path":"src/lib.rs"}}"#,
            r#"{"name":"Read"}"#,
            r#"{"name":"Read","arguments":"src/lib.rs"}"#,
            r#"{"name":"Read","arguments":null}"#,
            r#"{"name":"Read","arguments":[]}"#,
        ] {
            assert!(
                json_fallback_extract_tool_call(text, &active_tools()).is_none(),
                "{text}"
            );
        }
    }

    #[test]
    fn json_fallback_assigns_distinct_call_ids() {
        let text = r#"{"name":"Read","arguments":{}}"#;
        let first = json_fallback_extract_tool_call(text, &active_tools()).unwrap();
        let second = json_fallback_extract_tool_call(text, &active_tools()).unwrap();
        assert_ne!(first.id, second.id);
    }
}

use super::{output_truncated_marker, read_all_bounded, PluginToolPermission, ResolvedPluginTool};
use crate::core::tools::{
    BaseDeclarativeTool, ConfirmationType, Kind, ToolCallConfirmationDetails, ToolError,
    ToolInvocation, ToolLocation, ToolResult,
};
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

const DEFAULT_PLUGIN_TOOL_TIMEOUT_SECS: u64 = 180;

/// 插件工具 stdout / stderr 各自最多保留的字节数（1 MiB）。
///
/// 超过上限的输出仍会继续读取并丢弃，避免子进程阻塞在管道写上；
/// 保留的部分末尾会追加 `output_truncated_marker` 标记，提示调用方与模型发生了截断。
const MAX_PLUGIN_TOOL_OUTPUT_BYTES: usize = 1024 * 1024;

pub fn build_plugin_declarative_tools(
    tools: Vec<ResolvedPluginTool>,
) -> Vec<Arc<dyn BaseDeclarativeTool>> {
    tools
        .into_iter()
        .map(|tool| Arc::new(PluginDeclarativeTool::new(tool)) as Arc<dyn BaseDeclarativeTool>)
        .collect()
}

struct PluginDeclarativeTool {
    spec: ResolvedPluginTool,
    description: String,
    display_name: String,
}

impl PluginDeclarativeTool {
    fn new(spec: ResolvedPluginTool) -> Self {
        let description = if spec.description.trim().is_empty() {
            crate::core::i18n::t1("tool.plugin.description.default")
                .replace("{plugin}", &spec.plugin_name)
        } else {
            format!("{} (plugin: {})", spec.description.trim(), spec.plugin_name)
        };

        Self {
            display_name: format!("Plugin Tool: {}", spec.plugin_name),
            spec,
            description,
        }
    }
}

impl BaseDeclarativeTool for PluginDeclarativeTool {
    fn name(&self) -> &str {
        &self.spec.name
    }

    fn display_name(&self) -> &str {
        &self.display_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn kind(&self) -> Kind {
        match self.spec.required_permission {
            PluginToolPermission::ReadOnly => Kind::Read,
            PluginToolPermission::WorkspaceWrite | PluginToolPermission::DangerFullAccess => {
                Kind::Execute
            }
        }
    }

    fn parameter_schema(&self) -> Value {
        self.spec.input_schema.clone()
    }

    fn create_invocation(
        &self,
        params: Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Box::new(PluginToolInvocation {
            spec: self.spec.clone(),
            params,
        }))
    }

    fn is_read_only(&self) -> bool {
        self.spec.required_permission == PluginToolPermission::ReadOnly
    }

    fn permission_cache_identity(&self) -> Option<String> {
        Some(plugin_tool_permission_identity(&self.spec))
    }

    fn normalize_confirmation_outcome(
        &self,
        outcome: crate::types::ToolConfirmationOutcome,
    ) -> crate::types::ToolConfirmationOutcome {
        normalize_plugin_tool_outcome(self.spec.required_permission, outcome)
    }
}

struct PluginToolInvocation {
    spec: ResolvedPluginTool,
    params: Value,
}

impl ToolInvocation for PluginToolInvocation {
    fn get_description(&self) -> String {
        crate::core::i18n::t1("tool.plugin.invocation.description")
            .replace("{tool}", &self.spec.name)
            .replace("{plugin}", &self.spec.plugin_name)
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        let mut locations = vec![ToolLocation {
            path: self.spec.working_dir.clone(),
            location_type: crate::core::tools::tools::LocationType::Execute,
        }];

        let location_type = match self.spec.required_permission {
            PluginToolPermission::ReadOnly => crate::core::tools::tools::LocationType::Read,
            PluginToolPermission::WorkspaceWrite | PluginToolPermission::DangerFullAccess => {
                crate::core::tools::tools::LocationType::Write
            }
        };

        locations.push(ToolLocation {
            path: self.spec.project_root.clone(),
            location_type,
        });
        locations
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
                > + Send
                + '_,
        >,
    > {
        let spec = self.spec.clone();
        let params = self.params.clone();
        Box::pin(async move {
            let confirmation_type = match spec.required_permission {
                PluginToolPermission::DangerFullAccess => ConfirmationType::Danger,
                PluginToolPermission::ReadOnly | PluginToolPermission::WorkspaceWrite => {
                    ConfirmationType::Warning
                }
            };

            Ok(Some(ToolCallConfirmationDetails {
                confirmation_type,
                title: plugin_tool_confirmation_title(&spec),
                prompt: plugin_tool_confirmation_prompt(&spec, &params),
                on_confirm: Arc::new(|_outcome, _feedback| {}),
            }))
        })
    }

    fn execute(
        &self,
        signal: Option<&tokio_util::sync::CancellationToken>,
        _update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<ToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let spec = self.spec.clone();
        let params = self.params.clone();
        let signal = signal.cloned();

        Box::pin(async move {
            if let Some(cancel) = signal.as_ref() {
                if cancel.is_cancelled() {
                    return Ok(plugin_tool_error_result(
                        &spec,
                        "plugin_tool_cancelled",
                        "Plugin tool execution was cancelled before start".to_string(),
                        None,
                        None,
                    ));
                }
            }

            let input_json = match serde_json::to_vec(&params) {
                Ok(input) => input,
                Err(err) => {
                    return Ok(plugin_tool_error_result(
                        &spec,
                        "plugin_tool_invalid_input",
                        format!("Plugin tool input serialization failed: {}", err),
                        None,
                        None,
                    ));
                }
            };

            let input_json_str = String::from_utf8_lossy(&input_json).to_string();
            let mut command = tokio::process::Command::new(&spec.command);
            command
                .args(&spec.args)
                .current_dir(&spec.working_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .env("STAR_PLUGIN_NAME", &spec.plugin_name)
                .env("STAR_PLUGIN_SOURCE", &spec.source)
                .env("STAR_PLUGIN_TOOL_NAME", &spec.name)
                .env("STAR_PLUGIN_TOOL_INPUT", &input_json_str)
                .env("STAR_PLUGIN_ROOT", &spec.working_dir)
                .env("STAR_PLUGIN_PROJECT_ROOT", &spec.project_root)
                .env("STAR_PLUGIN_PERMISSION", spec.required_permission.as_str())
                .env("PAGER", "cat")
                .env("GIT_PAGER", "cat")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("CI", "1");

            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(err) => {
                    return Ok(plugin_tool_error_result(
                        &spec,
                        "plugin_tool_spawn_failed",
                        format!("Plugin tool spawn failed: {}", err),
                        None,
                        None,
                    ));
                }
            };

            if let Some(mut stdin) = child.stdin.take() {
                if let Err(err) = stdin.write_all(&input_json).await {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Ok(plugin_tool_error_result(
                        &spec,
                        "plugin_tool_stdin_failed",
                        format!("Plugin tool stdin write failed: {}", err),
                        None,
                        None,
                    ));
                }
            }

            // 输出读取有界：每个管道最多保留 MAX_PLUGIN_TOOL_OUTPUT_BYTES，
            // 超出部分继续读取并丢弃，避免子进程阻塞在管道写上；被截断时在末尾
            // 追加明确标记，`task_output_text` 再把字节转成 String 交给调用方。
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let stdout_task = tokio::spawn(async move {
                match stdout {
                    Some(mut stdout) => {
                        let (bytes, truncated) =
                            read_all_bounded(&mut stdout, MAX_PLUGIN_TOOL_OUTPUT_BYTES).await;
                        finalize_bounded_output(bytes, truncated, MAX_PLUGIN_TOOL_OUTPUT_BYTES)
                    }
                    None => Vec::new(),
                }
            });
            let stderr_task = tokio::spawn(async move {
                match stderr {
                    Some(mut stderr) => {
                        let (bytes, truncated) =
                            read_all_bounded(&mut stderr, MAX_PLUGIN_TOOL_OUTPUT_BYTES).await;
                        finalize_bounded_output(bytes, truncated, MAX_PLUGIN_TOOL_OUTPUT_BYTES)
                    }
                    None => Vec::new(),
                }
            });

            let timeout = std::time::Duration::from_secs(plugin_tool_timeout_secs());
            let cancelled = async {
                if let Some(signal) = signal.as_ref() {
                    signal.cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::pin!(cancelled);

            let mut timed_out = false;
            let mut was_cancelled = false;
            let status = tokio::select! {
                result = child.wait() => match result {
                    Ok(status) => status,
                    Err(err) => {
                        let stdout = task_output_text(stdout_task).await;
                        let stderr = task_output_text(stderr_task).await;
                        return Ok(plugin_tool_error_result(
                            &spec,
                            "plugin_tool_wait_failed",
                            format!("Plugin tool wait failed: {}", err),
                            Some(stdout),
                            Some(stderr),
                        ));
                    }
                },
                _ = tokio::time::sleep(timeout) => {
                    timed_out = true;
                    let _ = child.kill().await;
                    match child.wait().await {
                        Ok(status) => status,
                        Err(err) => {
                            let stdout = task_output_text(stdout_task).await;
                            let stderr = task_output_text(stderr_task).await;
                            return Ok(plugin_tool_error_result(
                                &spec,
                                "plugin_tool_timeout_wait_failed",
                                format!("Plugin tool cleanup after timeout failed: {}", err),
                                Some(stdout),
                                Some(stderr),
                            ));
                        }
                    }
                },
                _ = &mut cancelled => {
                    was_cancelled = true;
                    let _ = child.kill().await;
                    match child.wait().await {
                        Ok(status) => status,
                        Err(err) => {
                            let stdout = task_output_text(stdout_task).await;
                            let stderr = task_output_text(stderr_task).await;
                            return Ok(plugin_tool_error_result(
                                &spec,
                                "plugin_tool_cancel_wait_failed",
                                format!("Plugin tool cleanup after cancel failed: {}", err),
                                Some(stdout),
                                Some(stderr),
                            ));
                        }
                    }
                }
            };

            let stdout_text = task_output_text(stdout_task).await;
            let stderr_text = task_output_text(stderr_task).await;

            if timed_out {
                return Ok(plugin_tool_error_result(
                    &spec,
                    "plugin_tool_timed_out",
                    crate::core::i18n::t1("tool.plugin.result.timed_out")
                        .replace("{tool}", &spec.name)
                        .replace("{seconds}", &plugin_tool_timeout_secs().to_string()),
                    Some(stdout_text),
                    Some(stderr_text),
                ));
            }

            if was_cancelled {
                return Ok(plugin_tool_error_result(
                    &spec,
                    "plugin_tool_cancelled",
                    crate::core::i18n::t1("tool.plugin.result.cancelled")
                        .replace("{tool}", &spec.name),
                    Some(stdout_text),
                    Some(stderr_text),
                ));
            }

            if !status.success() {
                let message = if !stderr_text.is_empty() {
                    stderr_text.clone()
                } else if !stdout_text.is_empty() {
                    stdout_text.clone()
                } else {
                    format!(
                        "Plugin tool `{}` failed with exit code {:?}",
                        spec.name,
                        status.code()
                    )
                };
                return Ok(plugin_tool_error_result(
                    &spec,
                    "plugin_tool_failed",
                    message,
                    Some(stdout_text),
                    Some(stderr_text),
                ));
            }

            let output = if !stdout_text.is_empty() {
                stdout_text.clone()
            } else if !stderr_text.is_empty() {
                stderr_text.clone()
            } else {
                crate::core::i18n::t1("tool.plugin.result.completed").replace("{tool}", &spec.name)
            };

            Ok(ToolResult {
                llm_content: Some(output.clone()),
                return_display: Some(output.clone()),
                output,
                error: None,
                data: Some(json!({
                    "plugin_name": spec.plugin_name,
                    "source": spec.source,
                    "tool_name": spec.name,
                    "required_permission": spec.required_permission.as_str(),
                    "stdout": stdout_text,
                    "stderr": stderr_text,
                    "exit_code": status.code(),
                })),
            })
        })
    }
}

fn plugin_tool_confirmation_title(spec: &ResolvedPluginTool) -> String {
    match spec.required_permission {
        PluginToolPermission::ReadOnly => {
            crate::core::i18n::t1("tool.plugin.confirmation.title.readonly")
        }
        PluginToolPermission::WorkspaceWrite => {
            crate::core::i18n::t1("tool.plugin.confirmation.title.workspace_write")
        }
        PluginToolPermission::DangerFullAccess => {
            crate::core::i18n::t1("tool.plugin.confirmation.title.full_access")
        }
    }
    .replace("{name}", &spec.name)
}

fn plugin_tool_confirmation_prompt(spec: &ResolvedPluginTool, params: &Value) -> String {
    fn compact_value(value: &Value) -> String {
        match value {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            Value::Null => "null".to_string(),
            Value::Array(items) => {
                if items.is_empty() {
                    "[]".to_string()
                } else {
                    let preview = truncate_chars(
                        &items
                            .iter()
                            .map(compact_value)
                            .collect::<Vec<_>>()
                            .join(", "),
                        160,
                    );
                    crate::core::i18n::t1("tool.plugin.confirmation.array_preview")
                        .replace("{count}", &items.len().to_string())
                        .replace("{preview}", &preview)
                }
            }
            Value::Object(fields) => {
                if fields.is_empty() {
                    "{}".to_string()
                } else {
                    let preview = truncate_chars(
                        &fields
                            .iter()
                            .map(|(key, value)| format!("{key}={}", compact_value(value)))
                            .collect::<Vec<_>>()
                            .join(", "),
                        160,
                    );
                    format!("{{ {preview} }}")
                }
            }
        }
    }

    let risk = match spec.required_permission {
        PluginToolPermission::ReadOnly => {
            crate::core::i18n::t1("tool.plugin.confirmation.risk.readonly")
        }
        PluginToolPermission::WorkspaceWrite => {
            crate::core::i18n::t1("tool.plugin.confirmation.risk.workspace_write")
        }
        PluginToolPermission::DangerFullAccess => {
            crate::core::i18n::t1("tool.plugin.confirmation.risk.full_access")
        }
    };
    let command = truncate_chars(&render_command(&spec.command, &spec.args), 180);
    let input = if params.is_null() {
        crate::core::i18n::t1("tool.plugin.confirmation.no_params")
    } else {
        compact_value(params)
    };

    crate::core::i18n::t1("tool.plugin.confirmation.prompt")
        .replace("{plugin}", &spec.plugin_name)
        .replace("{tool}", &spec.name)
        .replace("{risk}", &risk)
        .replace("{working_dir}", &spec.working_dir.display().to_string())
        .replace("{command}", &command)
        .replace(
            "{grant_policy}",
            &plugin_tool_grant_policy(spec.required_permission),
        )
        .replace("{input}", &truncate_chars(&input, 240))
}

fn plugin_tool_timeout_secs() -> u64 {
    std::env::var("STAR_PLUGIN_TOOL_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_PLUGIN_TOOL_TIMEOUT_SECS)
}

/// 把有界读取的结果整理成最终字节：被截断时在末尾追加明确标记，
/// 让调用方和模型知道输出不完整，而不是悄悄丢掉剩余内容。
fn finalize_bounded_output(bytes: Vec<u8>, truncated: bool, limit: usize) -> Vec<u8> {
    if !truncated {
        return bytes;
    }
    let mut out = bytes;
    out.extend_from_slice(b"\n");
    out.extend_from_slice(output_truncated_marker(limit).as_bytes());
    out
}

async fn task_output_text(task: tokio::task::JoinHandle<Vec<u8>>) -> String {
    let bytes = task.await.unwrap_or_default();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

fn render_command(command: &str, args: &[String]) -> String {
    let mut parts = vec![quote_arg(command)];
    parts.extend(args.iter().map(|arg| quote_arg(arg)));
    parts.join(" ")
}

fn plugin_tool_permission_identity(spec: &ResolvedPluginTool) -> String {
    format!(
        "plugin_tool:{}:{}:{}:{}",
        spec.source,
        spec.name,
        spec.required_permission.as_str(),
        render_command(&spec.command, &spec.args)
    )
}

fn normalize_plugin_tool_outcome(
    permission: PluginToolPermission,
    outcome: crate::types::ToolConfirmationOutcome,
) -> crate::types::ToolConfirmationOutcome {
    match permission {
        PluginToolPermission::ReadOnly => outcome,
        PluginToolPermission::WorkspaceWrite => match outcome {
            crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave => {
                crate::types::ToolConfirmationOutcome::AllowSession
            }
            other => other,
        },
        PluginToolPermission::DangerFullAccess => match outcome {
            crate::types::ToolConfirmationOutcome::AllowSession
            | crate::types::ToolConfirmationOutcome::ProceedAlwaysAndSave => {
                crate::types::ToolConfirmationOutcome::ProceedAlways
            }
            other => other,
        },
    }
}

fn plugin_tool_grant_policy(permission: PluginToolPermission) -> String {
    match permission {
        PluginToolPermission::ReadOnly => {
            crate::core::i18n::t1("tool.plugin.confirmation.grant.readonly")
        }
        PluginToolPermission::WorkspaceWrite => {
            crate::core::i18n::t1("tool.plugin.confirmation.grant.workspace_write")
        }
        PluginToolPermission::DangerFullAccess => {
            crate::core::i18n::t1("tool.plugin.confirmation.grant.full_access")
        }
    }
}

fn quote_arg(value: &str) -> String {
    if value.is_empty() {
        "\"\"".to_string()
    } else if value
        .chars()
        .any(|ch| ch.is_whitespace() || ch == '"' || ch == '\'')
    {
        format!("{:?}", value)
    } else {
        value.to_string()
    }
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        value.to_string()
    } else {
        format!("{}...", value.chars().take(max_chars).collect::<String>())
    }
}

fn plugin_tool_error_result(
    spec: &ResolvedPluginTool,
    error_type: &str,
    message: String,
    stdout: Option<String>,
    stderr: Option<String>,
) -> ToolResult {
    let mut output = message.clone();
    if let Some(stdout) = stdout.as_deref().filter(|text| !text.is_empty()) {
        output.push_str("\n\nstdout:\n");
        output.push_str(stdout);
    }
    if let Some(stderr) = stderr.as_deref().filter(|text| !text.is_empty()) {
        output.push_str("\n\nstderr:\n");
        output.push_str(stderr);
    }

    ToolResult {
        llm_content: Some(output.clone()),
        return_display: Some(output.clone()),
        output,
        error: Some(ToolError {
            error_type: error_type.to_string(),
            message,
        }),
        data: Some(json!({
            "plugin_name": spec.plugin_name,
            "source": spec.source,
            "tool_name": spec.name,
            "required_permission": spec.required_permission.as_str(),
            "stdout": stdout,
            "stderr": stderr,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::i18n::{self, UiLanguage};

    /// 测试会改进程级 i18n 状态：用例串行化并复位，避免污染其它模块的快照。
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct LangGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        _dir: tempfile::TempDir,
    }

    impl Drop for LangGuard {
        fn drop(&mut self) {
            i18n::reset_for_tests();
        }
    }

    fn with_language(lang: UiLanguage) -> LangGuard {
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().expect("temp dir");
        i18n::reload_for_language(lang, dir.path()).expect("reload i18n");
        LangGuard {
            _lock: lock,
            _dir: dir,
        }
    }

    fn has_cjk(text: &str) -> bool {
        text.chars().any(|c| {
            ('\u{4e00}'..='\u{9fff}').contains(&c) || ('\u{3000}'..='\u{303f}').contains(&c)
        })
    }

    fn sample_spec() -> ResolvedPluginTool {
        ResolvedPluginTool {
            name: "lookup".to_string(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
            command: "echo".to_string(),
            args: vec!["ok".to_string()],
            required_permission: PluginToolPermission::ReadOnly,
            source: "local".to_string(),
            plugin_name: "demo".to_string(),
            working_dir: std::path::PathBuf::from("."),
            project_root: std::path::PathBuf::from("."),
        }
    }

    /// 工具描述、invocation 描述、结果与确认预览在英文界面下不得出现中文。
    #[test]
    fn plugin_tool_texts_are_english_in_english_ui() {
        let _guard = with_language(UiLanguage::En);
        let tools = build_plugin_declarative_tools(vec![sample_spec()]);
        let tool = &tools[0];
        assert_eq!(tool.description(), "Tool provided by plugin `demo`.");
        let invocation = tool.create_invocation(json!({})).expect("invocation");
        assert_eq!(
            invocation.get_description(),
            "Run plugin tool `lookup` (plugin: demo)"
        );
        for text in [
            i18n::t1("tool.plugin.result.timed_out"),
            i18n::t1("tool.plugin.result.cancelled"),
            i18n::t1("tool.plugin.result.completed"),
        ] {
            assert!(!has_cjk(&text), "{text}");
        }
        let prompt = plugin_tool_confirmation_prompt(&sample_spec(), &json!({"items": [1, 2]}));
        assert!(prompt.contains("2 item(s): 1, 2"), "{prompt}");
        assert!(!has_cjk(&prompt), "{prompt}");
        assert!(!has_cjk(tool.description()), "{}", tool.description());
        assert!(!has_cjk(&invocation.get_description()));
    }

    /// 中文界面下保持原有中文文案（插件描述 / 执行完成 / 数组预览）。
    #[test]
    fn plugin_tool_texts_stay_chinese_in_chinese_ui() {
        let _guard = with_language(UiLanguage::ZhCN);
        let tools = build_plugin_declarative_tools(vec![sample_spec()]);
        assert_eq!(tools[0].description(), "插件 `demo` 提供的工具。");
        let invocation = tools[0].create_invocation(json!({})).expect("invocation");
        assert_eq!(
            invocation.get_description(),
            "执行插件工具 `lookup` (plugin: demo)"
        );
        assert_eq!(
            i18n::t1("tool.plugin.result.completed").replace("{tool}", "lookup"),
            "插件工具 `lookup` 执行完成。"
        );
        let prompt = plugin_tool_confirmation_prompt(&sample_spec(), &json!({"items": [1, 2]}));
        assert!(prompt.contains("2 项：1, 2"), "{prompt}");
    }

    /// 两种语言下插件工具文案的 key 集合必须一致（直接读仓库里的两份词典）。
    #[test]
    fn plugin_tool_dictionaries_have_identical_keys() {
        fn keys_of(lang: &str, prefix: &str) -> std::collections::BTreeSet<String> {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("i18n")
                .join(format!("{lang}.json"));
            let text = std::fs::read_to_string(&path).expect("read dictionary");
            let json: serde_json::Value = serde_json::from_str(&text).expect("parse dictionary");
            json.as_object()
                .expect("dictionary object")
                .keys()
                .filter(|key| key.starts_with(prefix))
                .cloned()
                .collect()
        }

        let en = keys_of("en-US", "tool.plugin.");
        let zh = keys_of("zh-CN", "tool.plugin.");
        assert_eq!(en, zh);
        assert!(en.len() >= 6, "{en:?}");
    }
}

#[cfg(test)]
mod plugin_tool_output_bound_tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    /// 测试会起真实子进程并串行运行（lib 测试本来就是单线程）。
    fn run<T>(fut: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Runtime::new().expect("rt").block_on(fut)
    }

    /// 把一组参数打包成 `PluginToolInvocation` 方便直接调用 `execute`。
    fn invocation_for(
        command: &str,
        args: &[&str],
        working_dir: &std::path::Path,
    ) -> PluginToolInvocation {
        PluginToolInvocation {
            spec: ResolvedPluginTool {
                name: "flood".to_string(),
                description: String::new(),
                input_schema: json!({"type": "object"}),
                command: command.to_string(),
                args: args.iter().map(|s| s.to_string()).collect(),
                required_permission: PluginToolPermission::ReadOnly,
                source: "local".to_string(),
                plugin_name: "demo".to_string(),
                working_dir: working_dir.to_path_buf(),
                project_root: working_dir.to_path_buf(),
            },
            params: json!({}),
        }
    }

    /// 正常小输出不被截断、内容完整。
    #[test]
    fn plugin_tool_small_output_is_complete_and_unmarked() {
        let tmp = tempfile::tempdir().expect("tmp");
        #[cfg(windows)]
        let (command, args): (&str, Vec<&str>) = ("cmd", vec!["/C", "echo", "hello-plugin"]);
        #[cfg(not(windows))]
        let (command, args): (&str, Vec<&str>) = ("echo", vec!["hello-plugin"]);

        let invocation = invocation_for(command, &args, tmp.path());
        let result = run(invocation.execute(None, None)).expect("execute ok");
        let output = result.output;
        assert!(output.contains("hello-plugin"), "output: {output}");
        assert!(
            !output.contains("truncated"),
            "small output must not carry a truncation marker: {output}"
        );
        assert!(
            result.error.is_none(),
            "small successful output must not be an error"
        );
    }

    /// 持续输出大量数据时，stdout 有界读取、读回不超过上限且带截断标记，
    /// 同时子进程不会因管道写满而卡住。
    #[test]
    fn plugin_tool_flood_output_is_bounded_and_marked() {
        let tmp = tempfile::tempdir().expect("tmp");
        // 先确认 flood 命令能跑通，并拿到它产生的数据量。
        #[cfg(windows)]
        let (command, args): (&str, Vec<&str>) = (
            "cmd",
            vec![
                "/C",
                "for /L %i in (1,1,20000) do @echo AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            ],
        );
        #[cfg(not(windows))]
        let (command, args): (&str, Vec<&str>) = (
            "sh",
            vec!["-c", "yes AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA | head -c 2000000"],
        );

        let invocation = invocation_for(command, &args, tmp.path());
        // 外层 30s 只是保险：子进程若因管道写满卡住，测试也不会挂死。
        let result = run(async {
            tokio::time::timeout(Duration::from_secs(30), invocation.execute(None, None)).await
        })
        .expect("execute must finish within 30s")
        .expect("execute ok");

        // stdout 被截断时必须带标记；小输出测试已经覆盖了不截断的情况。
        let marker = output_truncated_marker(MAX_PLUGIN_TOOL_OUTPUT_BYTES);
        let output = result.output;
        assert!(
            output.contains(&marker) || output.contains("truncated"),
            "flood output should be marked truncated, got tail: {:?}",
            output.chars().rev().take(80).collect::<String>()
        );
        // 读回的有效内容不应超过上限太多（仅保留上限 + 标记长度）。
        let limit = MAX_PLUGIN_TOOL_OUTPUT_BYTES + 1 + marker.len();
        assert!(
            output.len() <= limit,
            "output should stay near the limit ({limit} bytes), got {} bytes",
            output.len()
        );
    }

    /// `read_all_bounded`：读满上限后停止保存但继续排空，写端不会被管道阻塞。
    #[test]
    fn read_all_bounded_truncates_and_drains() {
        let (bytes, truncated) = run(async {
            let (mut writer, mut reader) = tokio::io::duplex(64);
            let writer_task = tokio::spawn(async move {
                for _ in 0..200 {
                    writer.write_all(&[b'x'; 64]).await.expect("write");
                }
                writer.shutdown().await.expect("shutdown");
            });
            let (bytes, truncated) = read_all_bounded(&mut reader, 128).await;
            writer_task
                .await
                .expect("writer must not be blocked by the reader");
            (bytes, truncated)
        });
        assert_eq!(bytes.len(), 128);
        assert!(bytes.iter().all(|b| *b == b'x'));
        assert!(truncated);

        let (bytes, truncated) = run(async {
            let mut small: &[u8] = b"hello";
            read_all_bounded(&mut small, 128).await
        });
        assert_eq!(bytes, b"hello");
        assert!(!truncated);
    }
}

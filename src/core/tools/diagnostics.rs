/// 项目诊断后端：阻塞检查器在线程池运行，逐项报告命令与范围。
/// 每次调用都执行检查器，由其原生增量构建复用产物；执行或解析失败不得记为验证通过。
use crate::core::tools::constants::ToolName;
use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, ToolError, ToolInvocation, ToolLocation, ToolResult,
};
use crate::core::utils::paths::{make_relative, shorten_path};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetDiagnosticsParams {
    pub uri: Option<String>,
}

pub struct GetDiagnosticsTool {
    config: Arc<crate::core::config::Config>,
}

impl GetDiagnosticsTool {
    pub fn new(config: Arc<crate::core::config::Config>) -> Self {
        Self { config }
    }
}

impl BaseDeclarativeTool for GetDiagnosticsTool {
    fn name(&self) -> &str {
        ToolName::GetDiagnostics.as_str()
    }

    fn display_name(&self) -> &str {
        "Get Diagnostics"
    }

    fn description(&self) -> &str {
        "Get language diagnostics (errors, warnings) from the project. Supports Rust (cargo check), Node.js (eslint), and Python (pylint) automatically. Returns a list of diagnostics with file paths, line numbers, and messages."
    }

    fn kind(&self) -> Kind {
        Kind::Read
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn can_update_output(&self) -> bool {
        true
    }

    fn parameter_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "uri": {"type": "string", "description": "Optional file path substring to filter returned diagnostics. Checkers still run against the project root; this does not narrow verification scope."}
            }
        })
    }

    fn create_invocation(
        &self,
        params: Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Box::new(GetDiagnosticsInvocation {
            config: self.config.clone(),
            params: serde_json::from_value(params)?,
        }))
    }
}

pub struct GetDiagnosticsInvocation {
    config: Arc<crate::core::config::Config>,
    params: GetDiagnosticsParams,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum Checker {
    Rust,
    Eslint,
    Pylint,
}

impl Checker {
    fn available(self, root: &Path) -> bool {
        match self {
            Self::Rust => which::which("cargo").is_ok(),
            Self::Eslint => {
                let local = root.join("node_modules/.bin");
                if cfg!(windows) {
                    (local.join("eslint").is_file() || local.join("eslint.cmd").is_file())
                        && which::which("npx.cmd").is_ok()
                } else {
                    local.join("eslint").is_file()
                }
            }
            Self::Pylint => which::which("pylint").is_ok(),
        }
    }

    fn supports(self, path: &Path) -> bool {
        let name = path
            .file_name()
            .and_then(|v| v.to_str())
            .unwrap_or_default();
        let extension = path
            .extension()
            .and_then(|v| v.to_str())
            .unwrap_or_default();
        match self {
            Self::Rust => extension == "rs" || matches!(name, "Cargo.toml" | "Cargo.lock"),
            Self::Eslint => {
                matches!(
                    extension,
                    "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts"
                ) || name == "package.json"
                    || name.starts_with("eslint.config.")
                    || name.starts_with(".eslintrc")
            }
            Self::Pylint => {
                extension == "py"
                    || matches!(name, "pyproject.toml" | "requirements.txt" | ".pylintrc")
            }
        }
    }

    fn command(self, root: &Path) -> Command {
        let mut command = match self {
            Self::Rust => {
                let mut command = Command::new("cargo");
                // 复用已构建产物，避免 GetDiagnostics 每次都做完整编译。
                // `--message-format=json` 保留结构化解析；check 不产出最终二进制。
                command.args(["check", "--message-format=json"]);
                if root.join("Cargo.lock").is_file() {
                    command.arg("--locked");
                }
                command
            }
            Self::Eslint => eslint_command(root, cfg!(windows)),
            Self::Pylint => {
                let mut command = Command::new("pylint");
                command.args([".", "--output-format=json", "--recursive=y"]);
                command
            }
        };
        command.current_dir(root);
        command
    }
}

/// Unix 直接执行已有本地 shim，避免 npx 启动与包解析开销；Windows 保留原有 cmd 路径。
fn eslint_command(root: &Path, windows: bool) -> Command {
    if windows {
        let mut command = Command::new("cmd");
        command.args([
            "/C",
            "npx",
            "--no-install",
            "eslint",
            ".",
            "--format",
            "json",
        ]);
        command
    } else {
        let mut command = Command::new(root.join("node_modules/.bin/eslint"));
        command.args([".", "--format", "json"]);
        command
    }
}

fn detected_checkers(root: &Path) -> Vec<Checker> {
    let mut checkers = Vec::new();
    if root.join("Cargo.toml").is_file() {
        checkers.push(Checker::Rust);
    }
    if root.join("package.json").is_file() {
        checkers.push(Checker::Eslint);
    }
    if root.join("requirements.txt").is_file() || root.join("pyproject.toml").is_file() {
        checkers.push(Checker::Pylint);
    }
    checkers
}

/// 能力探测只读文件与 PATH，不运行检查器；纯资源编辑不触发全项目检查。
pub(crate) fn supports_automatic_check(root: &Path, edited_paths: &[PathBuf]) -> bool {
    detected_checkers(root).into_iter().any(|checker| {
        checker.available(root) && edited_paths.iter().any(|path| checker.supports(path))
    })
}

/// 命令信息只用于展示，不拼接回 shell；空格参数保留可见边界。
fn command_display(command: &Command) -> String {
    std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|arg| {
            let arg = arg.to_string_lossy();
            if arg.chars().any(char::is_whitespace) {
                format!("{arg:?}")
            } else {
                arg.into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn elapsed_millis(elapsed: Duration) -> u64 {
    elapsed.as_millis().min(u64::MAX as u128) as u64
}

fn elapsed_display(elapsed_ms: u64) -> String {
    if elapsed_ms < 1000 {
        format!("{elapsed_ms}ms")
    } else {
        format!("{:.2}s", elapsed_ms as f64 / 1000.0)
    }
}

fn scope_display(root: &Path, filter: Option<&str>) -> String {
    let mut scope = crate::core::i18n::t1("tool.diagnostics.scope")
        .replace("{root}", &root.to_string_lossy());
    if let Some(filter) = filter {
        scope.push('\n');
        scope.push_str(
            &crate::core::i18n::t1("tool.diagnostics.filter").replace("{filter}", filter),
        );
    }
    scope
}

fn check_display(checker: Checker, status: Option<CheckStatus>, command: &str, elapsed_ms: u64) -> String {
    let template = match status {
        Some(_) => crate::core::i18n::t1("tool.diagnostics.summary"),
        None => crate::core::i18n::t1("tool.diagnostics.running"),
    };
    template
        .replace("{checker}", &format!("{checker:?}"))
        .replace("{status}", &status.map(|status| format!("{status:?}")).unwrap_or_default())
        .replace("{elapsed}", &elapsed_display(elapsed_ms))
        .replace("{command}", command)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum CheckStatus {
    Passed,
    Issues,
    Failed,
    Unavailable,
}

#[derive(Debug, Serialize)]
struct CheckReport {
    checker: Checker,
    command: String,
    elapsed_ms: u64,
    status: CheckStatus,
    diagnostics: Vec<String>,
    detail: String,
}

#[derive(Deserialize)]
struct CargoMessage {
    reason: String,
    message: Option<DiagnosticMessage>,
    success: Option<bool>,
}

#[derive(Deserialize)]
struct DiagnosticMessage {
    message: String,
    level: String,
    spans: Vec<DiagnosticSpan>,
}

#[derive(Deserialize)]
struct DiagnosticSpan {
    file_name: String,
    line_start: u64,
    column_start: u64,
    is_primary: bool,
}

#[derive(Deserialize)]
struct EslintFile {
    #[serde(rename = "filePath")]
    file_path: String,
    messages: Vec<EslintMessage>,
}

#[derive(Deserialize)]
struct EslintMessage {
    #[serde(rename = "ruleId")]
    rule_id: Option<String>,
    severity: u8,
    message: String,
    #[serde(default)]
    line: u64,
    #[serde(default)]
    column: u64,
}

#[derive(Deserialize)]
struct PylintMessage {
    #[serde(rename = "type")]
    msg_type: String,
    path: String,
    line: u64,
    column: u64,
    message: String,
    symbol: String,
}

fn parse_checker_output(
    checker: Checker,
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
    filter: Option<&str>,
    root: &Path,
) -> CheckReport {
    let mut report = CheckReport {
        checker,
        command: command_display(&checker.command(root)),
        elapsed_ms: 0,
        status: CheckStatus::Failed,
        diagnostics: Vec::new(),
        detail: String::new(),
    };
    let mut issue_count = 0;
    let parsed = (|| -> Result<bool, serde_json::Error> {
        match checker {
            Checker::Rust => {
                let mut finished = None;
                for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
                    let msg: CargoMessage = serde_json::from_str(line)?;
                    if msg.reason == "build-finished" {
                        finished = msg.success;
                    }
                    if msg.reason != "compiler-message" {
                        continue;
                    }
                    if let Some(dm) = msg.message {
                        if !matches!(dm.level.as_str(), "error" | "warning") {
                            continue;
                        }
                        issue_count += 1;
                        if filter.is_some_and(|filter| {
                            !dm.spans.iter().any(|span| {
                                span.file_name.contains(filter) || filter.contains(&span.file_name)
                            })
                        }) {
                            continue;
                        }
                        let location = dm
                            .spans
                            .iter()
                            .find(|span| span.is_primary)
                            .or(dm.spans.first())
                            .map(|span| {
                                format!(
                                    "{}:{}:{}",
                                    span.file_name, span.line_start, span.column_start
                                )
                            })
                            .unwrap_or_else(|| "unknown".into());
                        report.diagnostics.push(format!(
                            "[RUST] [{}] {} - {}",
                            dm.level.to_uppercase(),
                            location,
                            dm.message
                        ));
                    }
                }
                Ok((exit_code == Some(0) && finished == Some(true))
                    || (exit_code.is_some_and(|code| code != 0)
                        && issue_count > 0
                        && finished == Some(false)))
            }
            Checker::Eslint => {
                let files: Vec<EslintFile> = serde_json::from_str(stdout)?;
                for file in files {
                    for msg in file.messages.into_iter().filter(|msg| msg.severity > 0) {
                        issue_count += 1;
                        if filter.is_some_and(|filter| !file.file_path.contains(filter)) {
                            continue;
                        }
                        let path = make_relative(Path::new(&file.file_path), root);
                        let severity = if msg.severity == 2 {
                            "ERROR"
                        } else {
                            "WARNING"
                        };
                        report.diagnostics.push(format!(
                            "[ESLINT] [{severity}] {}:{}:{} - {} ({})",
                            path.display(),
                            msg.line,
                            msg.column,
                            msg.message,
                            msg.rule_id.unwrap_or_default()
                        ));
                    }
                }
                Ok(exit_code == Some(0) || (exit_code == Some(1) && issue_count > 0))
            }
            Checker::Pylint => {
                let messages: Vec<PylintMessage> = serde_json::from_str(stdout)?;
                issue_count = messages.len();
                for msg in messages {
                    if filter.is_some_and(|filter| !msg.path.contains(filter)) {
                        continue;
                    }
                    report.diagnostics.push(format!(
                        "[PYLINT] [{}] {}:{}:{} - {} ({})",
                        msg.msg_type.to_uppercase(),
                        msg.path,
                        msg.line,
                        msg.column,
                        msg.message,
                        msg.symbol
                    ));
                }
                Ok(exit_code == Some(0)
                    || (exit_code.is_some_and(|code| (1..32).contains(&code)) && issue_count > 0))
            }
        }
    })();
    match parsed {
        Ok(true) => {
            report.status = if issue_count > 0 {
                CheckStatus::Issues
            } else {
                CheckStatus::Passed
            };
            report.detail = if issue_count > 0 {
                format!("{issue_count} diagnostic(s) reported before filtering.")
            } else {
                "Check completed successfully with no diagnostics.".into()
            };
        }
        result => {
            let reason = match result {
                Err(error) => format!("Could not parse checker output: {error}"),
                _ => "Checker did not complete successfully.".into(),
            };
            let stderr: String = stderr.chars().take(2000).collect();
            report.detail = format!("{reason} Exit code: {exit_code:?}. {stderr}");
        }
    }
    report
}

fn run_diagnostics_with(
    root: &Path,
    filter: Option<&str>,
    update_output: Option<&(dyn Fn(String) + Send + Sync)>,
    mut run: impl FnMut(Checker) -> std::io::Result<Output>,
) -> ToolResult {
    let started = Instant::now();
    let scope = scope_display(root, filter);
    let reports = detected_checkers(root)
        .into_iter()
        .map(|checker| {
            let check_started = Instant::now();
            let command = command_display(&checker.command(root));
            if !checker.available(root) {
                return CheckReport {
                    checker,
                    status: CheckStatus::Unavailable,
                    diagnostics: Vec::new(),
                    detail: "Checker is not installed locally; no check was run.".into(),
                };
            }
            match run(checker) {
                Ok(output) => parse_checker_output(
                    checker,
                    output.status.code(),
                    &String::from_utf8_lossy(&output.stdout),
                    &String::from_utf8_lossy(&output.stderr),
                    filter,
                    root,
                ),
                Err(error) => CheckReport {
                    checker,
                    status: CheckStatus::Failed,
                    diagnostics: Vec::new(),
                    detail: format!("Could not execute checker: {error}"),
                },
            }
        })
        .collect::<Vec<_>>();
    let status = if reports.is_empty()
        || reports
            .iter()
            .any(|report| report.status == CheckStatus::Unavailable)
    {
        CheckStatus::Unavailable
    } else if reports
        .iter()
        .any(|report| report.status == CheckStatus::Failed)
    {
        CheckStatus::Failed
    } else if reports
        .iter()
        .any(|report| report.status == CheckStatus::Issues)
    {
        CheckStatus::Issues
    } else {
        CheckStatus::Passed
    };
    let output = if reports.is_empty() {
        "Verification was not run: no supported project checker was detected.".to_string()
    } else {
        reports
            .iter()
            .map(|report| {
                let mut text = format!(
                    "{:?}: {:?}. {}",
                    report.checker, report.status, report.detail
                );
                for diagnostic in &report.diagnostics {
                    text.push('\n');
                    text.push_str(diagnostic);
                }
                text
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    ToolResult {
        output,
        llm_content: None,
        return_display: None,
        error: matches!(status, CheckStatus::Failed | CheckStatus::Unavailable).then(|| ToolError {
            error_type: "verification_incomplete".into(),
            message: "Verification did not complete for all detected checkers; do not claim a clean build.".into(),
        }),
        data: Some(json!({"verification_status":status,"checks":reports})),
    }
}

impl ToolInvocation for GetDiagnosticsInvocation {
    fn get_description(&self) -> String {
        if let Some(uri) = &self.params.uri {
            let relative_path = make_relative(Path::new(uri), &self.config.target_dir());
            format!(
                "Checking diagnostics for {}",
                shorten_path(&relative_path.to_string_lossy(), 80)
            )
        } else {
            "Checking diagnostics for project".to_string()
        }
    }

    fn tool_locations(&self) -> Vec<ToolLocation> {
        self.params
            .uri
            .as_ref()
            .map(|uri| ToolLocation {
                path: PathBuf::from(uri),
                location_type: crate::core::tools::tools::LocationType::Read,
            })
            .into_iter()
            .collect()
    }

    fn execute(
        &self,
        _abort_signal: Option<&tokio_util::sync::CancellationToken>,
        _update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<ToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let root = self.config.target_dir().to_path_buf();
        let filter = self.params.uri.clone();
        let cache_key = diagnostics_cache_key(&root, filter.as_deref());
        Box::pin(async move {
            if let Some(result) = cached_diagnostics(&cache_key) {
                return Ok(result);
            }
            let result = tokio::task::spawn_blocking(move || {
                run_diagnostics_with(&root, filter.as_deref(), |checker| {
                    checker.command(&root).output()
                })
            })
            .await
            .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)?;
            remember_diagnostics(cache_key, &result);
            Ok(result)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_cache_key_tracks_source_changes() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("src")).unwrap();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let source = root.path().join("src/lib.rs");
        std::fs::write(&source, "fn a() {}\n").unwrap();
        let before = diagnostics_cache_key(root.path(), None);
        std::fs::write(&source, "fn a() { let n = 1; let _ = n; }\n").unwrap();
        let after = diagnostics_cache_key(root.path(), None);
        assert_ne!(before, after);
    }

    #[test]
    fn cached_diagnostics_restore_status_and_error() {
        let root = tempfile::tempdir().unwrap();
        let result = run_diagnostics_with(root.path(), None, |_| panic!("no checker should run"));
        let key = format!("{}|cache-roundtrip", root.path().display());
        remember_diagnostics(key.clone(), &result);
        let cached = cached_diagnostics(&key).expect("cache hit");
        assert_eq!(cached.output, result.output);
        assert_eq!(cached.data, result.data);
        assert_eq!(cached.error.is_some(), result.error.is_some());
    }

    #[test]
    fn unsupported_svg_does_not_trigger_a_project_cargo_check() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("Cargo.toml"), "[package]\n").unwrap();
        assert!(!supports_automatic_check(root.path(), &["logo.svg".into()]));
        assert!(!supports_automatic_check(root.path(), &[]));
    }

    #[test]
    fn no_checker_is_unverified_not_a_clean_build() {
        let root = tempfile::tempdir().unwrap();
        let result = run_diagnostics_with(root.path(), None, |_| panic!("no checker should run"));
        assert_eq!(
            result.data.as_ref().unwrap()["verification_status"],
            "unavailable"
        );
        assert!(result.error.is_some());
        assert!(!result.output.contains("clean"));
    }

    #[test]
    fn fake_checker_results_distinguish_clean_issues_execution_and_parse_failures() {
        let clean = parse_checker_output(
            Checker::Rust,
            Some(0),
            "{\"reason\":\"build-finished\",\"success\":true}\n",
            "",
            None,
            Path::new("/fixture"),
        );
        assert_eq!(clean.status, CheckStatus::Passed);
        let failed = parse_checker_output(
            Checker::Rust,
            Some(101),
            "",
            "failed to fetch dependency",
            None,
            Path::new("/fixture"),
        );
        assert_eq!(failed.status, CheckStatus::Failed);
        let malformed = parse_checker_output(
            Checker::Eslint,
            Some(0),
            "not json",
            "",
            None,
            Path::new("/fixture"),
        );
        assert_eq!(malformed.status, CheckStatus::Failed);
        let empty = parse_checker_output(
            Checker::Eslint,
            Some(0),
            "[]",
            "",
            None,
            Path::new("/fixture"),
        );
        assert_eq!(empty.status, CheckStatus::Passed);
        let issue = parse_checker_output(
            Checker::Pylint,
            Some(2),
            r#"[{"type":"error","path":"a.py","line":1,"column":0,"message":"undefined name","symbol":"undefined-variable"}]"#,
            "",
            None,
            Path::new("/fixture"),
        );
        assert_eq!(issue.status, CheckStatus::Issues);
        let filtered = parse_checker_output(
            Checker::Pylint,
            Some(2),
            r#"[{"type":"error","path":"a.py","line":1,"column":0,"message":"undefined name","symbol":"undefined-variable"}]"#,
            "",
            Some("b.py"),
            Path::new("/fixture"),
        );
        assert_eq!(
            filtered.status,
            CheckStatus::Issues,
            "filtering diagnostics must not turn a failed check into clean"
        );
    }
}

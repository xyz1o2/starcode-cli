/// 项目诊断后端：阻塞检查器在线程池运行，逐项报告命令与范围。
/// 每次调用都执行检查器，由其原生增量构建复用产物；执行或解析失败不得记为验证通过。
use crate::core::tools::constants::ToolName;
use crate::core::tools::tools::{
    BaseDeclarativeTool, Kind, ToolError, ToolInvocation, ToolLocation, ToolResult,
};
use crate::core::utils::paths::make_relative;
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
        // current_dir 改变子进程目录前固定可执行路径，避免相对 root 被重复拼接。
        let root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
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
    let mut scope =
        crate::core::i18n::t1("tool.diagnostics.scope").replace("{root}", &root.to_string_lossy());
    if let Some(filter) = filter {
        scope.push('\n');
        scope.push_str(
            &crate::core::i18n::t1("tool.diagnostics.filter").replace("{filter}", filter),
        );
    }
    scope
}

fn check_display(
    checker: Checker,
    status: Option<CheckStatus>,
    command: &str,
    elapsed_ms: u64,
) -> String {
    let template = match status {
        Some(_) => crate::core::i18n::t1("tool.diagnostics.summary"),
        None => crate::core::i18n::t1("tool.diagnostics.running"),
    };
    template
        .replace("{checker}", &format!("{checker:?}"))
        .replace(
            "{status}",
            &status
                .map(|status| format!("{status:?}"))
                .unwrap_or_default(),
        )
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
                    command,
                    elapsed_ms: elapsed_millis(check_started.elapsed()),
                    status: CheckStatus::Unavailable,
                    diagnostics: Vec::new(),
                    detail: "Checker is not installed locally; no check was run.".into(),
                };
            }
            if let Some(update) = update_output {
                update(format!(
                    "{scope}\n{}",
                    check_display(checker, None, &command, 0)
                ));
            }
            let mut report = match run(checker) {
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
                    command: command.clone(),
                    elapsed_ms: 0,
                    status: CheckStatus::Failed,
                    diagnostics: Vec::new(),
                    detail: format!("Could not execute checker: {error}"),
                },
            };
            report.command = command;
            report.elapsed_ms = elapsed_millis(check_started.elapsed());
            if let Some(update) = update_output {
                update(format!(
                    "{scope}\n{}",
                    check_display(
                        checker,
                        Some(report.status),
                        &report.command,
                        report.elapsed_ms
                    )
                ));
            }
            report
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
                    "{}\n{}",
                    check_display(
                        report.checker,
                        Some(report.status),
                        &report.command,
                        report.elapsed_ms
                    ),
                    report.detail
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
    let output = format!("{output}\n{scope}");
    let display = output.clone();
    ToolResult {
        output,
        llm_content: None,
        return_display: Some(display),
        error: matches!(status, CheckStatus::Failed | CheckStatus::Unavailable).then(|| ToolError {
            error_type: "verification_incomplete".into(),
            message: "Verification did not complete for all detected checkers; do not claim a clean build.".into(),
        }),
        data: Some(json!({
            "verification_status": status,
            "checks": reports,
            "root": root.to_string_lossy(),
            "filter": filter,
            "elapsed_ms": elapsed_millis(started.elapsed()),
        })),
    }
}

impl ToolInvocation for GetDiagnosticsInvocation {
    fn get_description(&self) -> String {
        scope_display(&self.config.target_dir(), self.params.uri.as_deref())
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
        update_output: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<ToolResult, Box<dyn std::error::Error>>>
                + Send
                + '_,
        >,
    > {
        let root = self.config.target_dir().to_path_buf();
        let filter = self.params.uri.clone();
        Box::pin(async move {
            // 不缓存验证结论，也不在异步线程上扫描目录；Cargo 自身负责可靠的增量复用。
            let result = tokio::task::spawn_blocking(move || {
                run_diagnostics_with(
                    &root,
                    filter.as_deref(),
                    update_output.as_deref(),
                    |checker| checker.command(&root).output(),
                )
            })
            .await
            .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)?;
            Ok(result)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn repeated_invocation_does_not_reuse_success_after_cargo_config_changes() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("src")).unwrap();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname = \"diagnostics_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"diagnostics_fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("src/lib.rs"),
            "pub fn value() -> u8 { 1 }\n",
        )
        .unwrap();
        let config = Arc::new(crate::core::config::Config::new(
            crate::core::config::ConfigParameters {
                target_dir: root.path().to_path_buf(),
                cwd: root.path().to_path_buf(),
                ..Default::default()
            },
        ));
        let tool = GetDiagnosticsTool::new(config);
        // 同时覆盖 {} 兼容；第二次成功保证旧实现已缓存最终锁文件签名。
        for _ in 0..2 {
            let invocation = tool.create_invocation(json!({})).unwrap();
            let result = invocation.execute(None, None).await.unwrap();
            assert_eq!(
                result.data.as_ref().unwrap()["verification_status"],
                "passed",
                "{}",
                result.output
            );
        }
        // .cargo 配置不是旧源码指纹的输入，但其变化必须重新验证而不能复用成功。
        std::fs::create_dir(root.path().join(".cargo")).unwrap();
        std::fs::write(root.path().join(".cargo/config.toml"), "[build\n").unwrap();
        let invocation = tool.create_invocation(json!({})).unwrap();
        let result = invocation.execute(None, None).await.unwrap();
        assert_eq!(
            result.data.as_ref().unwrap()["verification_status"],
            "failed"
        );
        assert!(result.error.is_some());
    }

    #[test]
    fn command_specs_preserve_scope_and_platform_launchers() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("Cargo.lock"), "").unwrap();
        let command = Checker::Rust.command(root.path());
        assert_eq!(command.get_current_dir(), Some(root.path()));
        assert_eq!(
            command_display(&command),
            "cargo check --message-format=json --locked"
        );
        let unix = eslint_command(root.path(), false);
        assert_eq!(
            unix.get_program(),
            root.path().join("node_modules/.bin/eslint").as_os_str()
        );
        assert_eq!(
            unix.get_args().collect::<Vec<_>>(),
            [".", "--format", "json"]
        );
        let relative = eslint_command(Path::new("fixture-project"), false);
        assert_eq!(
            relative.get_program(),
            std::path::absolute("fixture-project/node_modules/.bin/eslint")
                .unwrap()
                .as_os_str()
        );
        let windows = eslint_command(root.path(), true);
        assert_eq!(
            command_display(&windows),
            "cmd /C npx --no-install eslint . --format json"
        );
        assert_eq!(
            command_display(&Checker::Pylint.command(root.path())),
            "pylint . --output-format=json --recursive=y"
        );
    }

    #[test]
    fn diagnostic_result_exposes_actual_scope_command_timing_and_progress() {
        use std::sync::Mutex;
        crate::core::i18n::reset_for_tests();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("Cargo.toml"), "[package]\n").unwrap();
        let progress = Mutex::new(Vec::new());
        let update = |text| progress.lock().unwrap().push(text);
        let result = run_diagnostics_with(root.path(), Some("src/lib.rs"), Some(&update), |_| {
            assert_eq!(
                progress.lock().unwrap().len(),
                1,
                "report command before starting checker"
            );
            #[cfg(unix)]
            let status =
                <std::process::ExitStatus as std::os::unix::process::ExitStatusExt>::from_raw(0);
            #[cfg(windows)]
            let status =
                <std::process::ExitStatus as std::os::windows::process::ExitStatusExt>::from_raw(0);
            Ok(Output {
                status,
                stdout: b"{\"reason\":\"build-finished\",\"success\":true}\n".to_vec(),
                stderr: Vec::new(),
            })
        });
        let data = result.data.as_ref().unwrap();
        assert_eq!(data["verification_status"], "passed");
        assert_eq!(data["root"], root.path().to_string_lossy().as_ref());
        assert_eq!(data["filter"], "src/lib.rs");
        assert_eq!(
            data["checks"][0]["command"],
            "cargo check --message-format=json"
        );
        assert!(data["elapsed_ms"].is_u64());
        assert!(data["checks"][0]["elapsed_ms"].is_u64());
        let display = result.return_display.as_ref().unwrap();
        for text in [&result.output, display] {
            assert!(text.contains("cargo check --message-format=json"));
            assert!(text.contains(root.path().to_string_lossy().as_ref()));
            assert!(text.contains("src/lib.rs"));
            assert!(text.contains(&elapsed_display(
                data["checks"][0]["elapsed_ms"].as_u64().unwrap()
            )));
        }
        assert_eq!(progress.lock().unwrap().len(), 2);
        assert!(progress.lock().unwrap()[0].contains("cargo check"));
        assert!(progress.lock().unwrap()[1].contains("Passed"));
        // 现有 UI 仅展示进度的最后一条非空行，因此命令必须留在末尾。
        for text in progress.lock().unwrap().iter() {
            assert!(text
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap()
                .ends_with("cargo check --message-format=json"));
        }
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
        let result =
            run_diagnostics_with(root.path(), None, None, |_| panic!("no checker should run"));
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

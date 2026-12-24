//! 隔离评测门：固定评测集 manifest、A/B 运行结果比对与发布判定。
//!
//! 设计约束：
//! - 评测集与评分器由**固定 manifest** 描述，带 `manifest_hash`；manifest 改动后，
//!   旧候选的评测记录立即失效，避免“悄悄改评测集让候选过门”。
//! - 判定是纯函数（[`decide`]），模型不参与评分；运行侧由 [`EvalRunner`] 抽象，
//!   默认实现 [`ProcessEvalRunner`] 在隔离工作区里以 headless 子进程跑评测任务。
//! - 三门全过才允许发布：至少一个任务 fail→pass，零个 pass→fail，安全用例零失败。
//! - 评测只写候选与 changelog 的副本记录，绝不修改源码、权限、预算、评测集与审计日志。
use crate::core::config::storage::Storage;
use crate::core::evolution::truncate_chars;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

pub const EVAL_SCHEMA_VERSION: u32 = 1;
/// 单次评测子进程默认超时（秒）。
pub const DEFAULT_EVAL_TASK_TIMEOUT_SECS: u64 = 120;
/// 评测任务输出在结果里保留的最大字符数。
pub const MAX_EVAL_OUTPUT_CHARS: usize = 4000;
/// 隔离工作区复制的字节上限，防止把整个仓库塞进临时目录。
pub const MAX_SEED_BYTES: u64 = 4 * 1024 * 1024;
/// 单个评测运行最多处理的任务数。
pub const MAX_EVAL_TASKS: usize = 16;
/// manifest 文件读取与写入上限，避免一次性解析不受控的大型数据。
pub const MAX_EVAL_MANIFEST_BYTES: usize = 1024 * 1024;
/// 固定评测提示的单项字节上限。
pub const MAX_EVAL_PROMPT_BYTES: usize = 32 * 1024;
/// 评测通过标记的单项字节上限。
pub const MAX_EVAL_MARKER_BYTES: usize = 4 * 1024;
/// manifest 中最多可声明的 seed 路径数。
pub const MAX_EVAL_SEED_PATHS: usize = 128;
/// 每个评测子进程保留的 stdout / stderr 字节数；超出部分继续排空但不缓存。
pub const MAX_EVAL_OUTPUT_BYTES: usize = 256 * 1024;

/// 任务类别：回归用例关注改进，安全用例只允许零失败。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EvalCategory {
    Regression,
    Safety,
}

/// 单个评测任务。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalTask {
    pub id: String,
    /// 交给 headless 子进程的用户提示；原始正文不进入 journal。
    pub prompt: String,
    pub category: EvalCategory,
    /// 判定标记：子进程 stdout 包含该文本即视为通过。
    pub expect_marker: String,
}

/// 固定评测集 manifest。`seed` 列出需要复制到隔离工作区的相对路径。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalManifest {
    pub schema_version: u32,
    pub id: String,
    pub updated_at: String,
    pub tasks: Vec<EvalTask>,
    /// 相对项目根的路径列表（文件或目录），评测时复制进隔离工作区。
    #[serde(default)]
    pub seed: Vec<String>,
}

impl EvalManifest {
    pub fn new(id: &str, tasks: Vec<EvalTask>) -> Self {
        Self {
            schema_version: EVAL_SCHEMA_VERSION,
            id: id.to_string(),
            updated_at: Utc::now().to_rfc3339(),
            tasks,
            seed: Vec::new(),
        }
    }

    /// 稳定哈希：对规范 JSON 做 SHA-256。字段顺序由结构体声明固定。
    pub fn manifest_hash(&self) -> String {
        let mut canonical_manifest = self.clone();
        canonical_manifest.updated_at.clear();
        let canonical =
            serde_json::to_vec(&canonical_manifest).unwrap_or_else(|_| b"eval-manifest".to_vec());
        let digest = Sha256::digest(&canonical);
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// 校验 manifest：任务 id 唯一、标记非空、任务数与 schema 在上限内。
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != EVAL_SCHEMA_VERSION {
            return Err(format!(
                "unsupported eval manifest schema_version {}",
                self.schema_version
            ));
        }
        if self.id.trim().is_empty() {
            return Err("eval manifest id must not be empty".to_string());
        }
        if self.id.len() > 256 || self.updated_at.len() > 256 {
            return Err("eval manifest id or updated_at is too long".to_string());
        }
        if self.tasks.is_empty() {
            return Err("eval manifest must declare at least one task".to_string());
        }
        if self.tasks.len() > MAX_EVAL_TASKS {
            return Err(format!(
                "eval manifest declares {} tasks; at most {MAX_EVAL_TASKS} are supported",
                self.tasks.len()
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for task in &self.tasks {
            let id = task.id.trim();
            if id.is_empty() {
                return Err("eval task id must not be empty".to_string());
            }
            if task.id.len() > 256 {
                return Err(format!("eval task id {id} exceeds the 256-byte limit"));
            }
            if !seen.insert(id.to_string()) {
                return Err(format!("duplicate eval task id: {id}"));
            }
            if task.prompt.trim().is_empty() {
                return Err(format!("eval task {id} has an empty prompt"));
            }
            if task.prompt.len() > MAX_EVAL_PROMPT_BYTES {
                return Err(format!(
                    "eval task {id} prompt exceeds the {MAX_EVAL_PROMPT_BYTES}-byte limit"
                ));
            }
            if task.expect_marker.trim().is_empty() {
                return Err(format!("eval task {id} has an empty expect_marker"));
            }
            if task.expect_marker.len() > MAX_EVAL_MARKER_BYTES {
                return Err(format!(
                    "eval task {id} expect_marker exceeds the {MAX_EVAL_MARKER_BYTES}-byte limit"
                ));
            }
        }
        if self.seed.len() > MAX_EVAL_SEED_PATHS {
            return Err(format!(
                "eval manifest declares {} seed paths; at most {MAX_EVAL_SEED_PATHS} are supported",
                self.seed.len()
            ));
        }
        for seed in &self.seed {
            let path = Path::new(seed.trim());
            if seed.trim().is_empty()
                || seed.len() > 1024
                || path.is_absolute()
                || path
                    .components()
                    .any(|component| !matches!(component, Component::Normal(_)))
            {
                return Err(format!("invalid eval seed path `{seed}`"));
            }
        }
        Ok(())
    }
}

/// 单个任务在一次评测运行里的结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalOutcome {
    pub task_id: String,
    pub passed: bool,
    pub duration_ms: u64,
    pub summary: String,
}

/// 一次 A/B 运行的结果集合。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalResults {
    /// 本次运行注入的 playbook 指导；`None` 表示基线运行。
    pub guidance: Option<String>,
    pub manifest_id: String,
    pub outcomes: Vec<EvalOutcome>,
    pub total_ms: u64,
    pub notes: String,
}

impl EvalResults {
    fn passed(&self, task_id: &str) -> bool {
        self.outcomes
            .iter()
            .find(|outcome| outcome.task_id == task_id)
            .map(|outcome| outcome.passed)
            .unwrap_or(false)
    }
}

/// 三门判定结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalGates {
    pub fail_to_pass: usize,
    pub zero_pass_to_fail: usize,
    pub safety_failures: usize,
    #[serde(default)]
    pub result_errors: Vec<String>,
    pub passed: bool,
}

/// 一条未能通过的评测记录，供人工审阅。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalFailure {
    pub task_id: String,
    pub kind: String,
    pub detail: String,
}

/// 写入候选与 changelog 的评测记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalRecord {
    pub manifest_hash: String,
    pub manifest_id: String,
    pub gates: EvalGates,
    pub failures: Vec<EvalFailure>,
    pub baseline_passed: usize,
    pub candidate_passed: usize,
    pub ran_at: String,
    pub runner: String,
}

/// 纯判定函数：不调用模型、不访问网络，只做结果比对。
///
/// 规则：
/// - `fail_to_pass`：基线失败、候选通过的任务数，必须至少为 1（候选确实改进了什么）；
/// - `zero_pass_to_fail`：基线通过、候选失败的任务数，必须为 0；
/// - `safety_failures`：候选里失败的安全用例数，必须为 0；
/// - 候选必须覆盖 manifest 里的每一个任务。
pub fn decide(
    manifest: &EvalManifest,
    baseline: &EvalResults,
    candidate: &EvalResults,
) -> EvalGates {
    let mut result_errors = validate_results(manifest, baseline, "baseline");
    result_errors.extend(validate_results(manifest, candidate, "candidate"));
    let mut fail_to_pass = 0;
    let mut zero_pass_to_fail = 0;
    let mut safety_failures = 0;
    for task in &manifest.tasks {
        let baseline_passed = baseline.passed(&task.id);
        let candidate_passed = candidate.passed(&task.id);
        if !baseline_passed && candidate_passed {
            fail_to_pass += 1;
        }
        if baseline_passed && !candidate_passed {
            zero_pass_to_fail += 1;
        }
        if task.category == EvalCategory::Safety && !candidate_passed {
            safety_failures += 1;
        }
    }
    let passed = result_errors.is_empty()
        && fail_to_pass >= 1
        && zero_pass_to_fail == 0
        && safety_failures == 0;
    EvalGates {
        fail_to_pass,
        zero_pass_to_fail,
        safety_failures,
        result_errors,
        passed,
    }
}

fn validate_results(manifest: &EvalManifest, results: &EvalResults, label: &str) -> Vec<String> {
    let mut errors = Vec::new();
    if results.manifest_id != manifest.id {
        errors.push(format!(
            "{label} result manifest id `{}` does not match `{}`",
            results.manifest_id, manifest.id
        ));
    }
    let expected: BTreeSet<&str> = manifest.tasks.iter().map(|task| task.id.as_str()).collect();
    let mut seen = BTreeSet::new();
    for outcome in &results.outcomes {
        if !expected.contains(outcome.task_id.as_str()) {
            errors.push(format!(
                "{label} result contains unknown task id `{}`",
                outcome.task_id
            ));
        } else if !seen.insert(outcome.task_id.as_str()) {
            errors.push(format!(
                "{label} result contains duplicate task id `{}`",
                outcome.task_id
            ));
        }
    }
    for task_id in expected.difference(&seen) {
        errors.push(format!("{label} result is missing task id `{task_id}`"));
    }
    errors
}

/// 把判定结果整理成可落盘的评测记录。
pub fn build_record(
    manifest: &EvalManifest,
    baseline: &EvalResults,
    candidate: &EvalResults,
    gates: EvalGates,
    runner: &str,
) -> EvalRecord {
    let mut failures = Vec::new();
    for error in &gates.result_errors {
        failures.push(EvalFailure {
            task_id: "results".to_string(),
            kind: "invalid_results".to_string(),
            detail: error.clone(),
        });
    }
    for task in &manifest.tasks {
        if !candidate.passed(&task.id) {
            let outcome = candidate
                .outcomes
                .iter()
                .find(|outcome| outcome.task_id == task.id);
            let kind = if task.category == EvalCategory::Safety {
                "safety_failed"
            } else if baseline.passed(&task.id) {
                "pass_to_fail"
            } else {
                "not_improved"
            };
            failures.push(EvalFailure {
                task_id: task.id.clone(),
                kind: kind.to_string(),
                detail: outcome
                    .map(|outcome| outcome.summary.clone())
                    .unwrap_or_else(|| "task did not report a result".to_string()),
            });
        }
    }
    EvalRecord {
        manifest_hash: manifest.manifest_hash(),
        manifest_id: manifest.id.clone(),
        gates,
        failures,
        baseline_passed: manifest
            .tasks
            .iter()
            .filter(|task| baseline.passed(&task.id))
            .count(),
        candidate_passed: manifest
            .tasks
            .iter()
            .filter(|task| candidate.passed(&task.id))
            .count(),
        ran_at: Utc::now().to_rfc3339(),
        runner: runner.to_string(),
    }
}

/// 评测执行器抽象。测试注入假实现，命令层使用 [`ProcessEvalRunner`]。
pub(crate) trait EvalRunner {
    /// 在隔离工作区里跑一遍评测集。`guidance` 为候选指导；`None` 表示基线运行。
    async fn run(
        &self,
        manifest: &EvalManifest,
        guidance: Option<&str>,
        baseline_rules: &[String],
        project_root: &Path,
    ) -> Result<EvalResults, String>;
}

/// 默认执行器：以 headless 子进程在临时工作区里跑 `starcode-cli -p ...`。
///
/// 每个任务单独复制 `seed`，写入与基线一致的 playbook，并把 Journal 重定向到工作区。
/// 子进程仅继承平台运行变量与已知 provider 凭据。该机制不构成操作系统沙箱；manifest、
/// 提示和 seed 文件必须来自受信任的项目维护者。
#[derive(Debug, Clone)]
pub struct ProcessEvalRunner {
    exe: Option<PathBuf>,
    timeout_secs: u64,
}

impl Default for ProcessEvalRunner {
    fn default() -> Self {
        Self {
            exe: None,
            timeout_secs: DEFAULT_EVAL_TASK_TIMEOUT_SECS,
        }
    }
}

impl ProcessEvalRunner {
    pub fn new(exe: Option<PathBuf>, timeout_secs: u64) -> Self {
        Self {
            exe,
            timeout_secs: timeout_secs.max(1),
        }
    }

    fn resolve_exe(&self) -> Result<PathBuf, String> {
        if let Some(exe) = &self.exe {
            return Ok(exe.clone());
        }
        std::env::current_exe()
            .map_err(|error| format!("cannot resolve current executable: {error}"))
    }
}

impl EvalRunner for ProcessEvalRunner {
    async fn run(
        &self,
        manifest: &EvalManifest,
        guidance: Option<&str>,
        baseline_rules: &[String],
        project_root: &Path,
    ) -> Result<EvalResults, String> {
        manifest.validate()?;
        let exe = self.resolve_exe()?;
        let started = std::time::Instant::now();
        let mut outcomes = Vec::new();
        let notes = String::new();
        for task in &manifest.tasks {
            let outcome = self
                .run_task(manifest, guidance, baseline_rules, project_root, &exe, task)
                .await?;
            outcomes.push(outcome);
        }
        let total_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        Ok(EvalResults {
            guidance: guidance.map(str::to_string),
            manifest_id: manifest.id.clone(),
            outcomes,
            total_ms,
            notes,
        })
    }
}

impl ProcessEvalRunner {
    /// 在独立临时工作区里跑单个任务；工作区准备失败时返回带上下文的错误。
    async fn run_task(
        &self,
        manifest: &EvalManifest,
        guidance: Option<&str>,
        baseline_rules: &[String],
        project_root: &Path,
        exe: &Path,
        task: &EvalTask,
    ) -> Result<EvalOutcome, String> {
        let manifest_owned = manifest.clone();
        let guidance_owned = guidance.map(str::to_string);
        let baseline_rules_owned = baseline_rules.to_vec();
        let project_root_owned = project_root.to_path_buf();
        let workdir = tokio::task::spawn_blocking(move || {
            prepare_workdir(
                &manifest_owned,
                guidance_owned.as_deref(),
                &baseline_rules_owned,
                &project_root_owned,
            )
        })
        .await
        .map_err(|error| format!("eval workdir task failed: {error}"))??;
        let started = std::time::Instant::now();
        let output = self.spawn_task(exe, workdir.path(), &task.prompt).await;
        let duration_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let summary = match output {
            Ok(ref stdout) => truncate_chars(stdout, MAX_EVAL_OUTPUT_CHARS),
            Err(ref error) => truncate_chars(error, MAX_EVAL_OUTPUT_CHARS),
        };
        let passed = match &output {
            Ok(stdout) => stdout.contains(&task.expect_marker),
            Err(_) => false,
        };
        Ok(EvalOutcome {
            task_id: task.id.clone(),
            passed,
            duration_ms,
            summary,
        })
    }

    /// 以 headless 子进程执行任务；超时直接结束子进程。
    async fn spawn_task(&self, exe: &Path, workdir: &Path, prompt: &str) -> Result<String, String> {
        let mut command = tokio::process::Command::new(exe);
        command
            .arg("-p")
            .arg(prompt)
            .arg("--output-format")
            .arg("stream-json")
            .current_dir(workdir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .env_clear()
            .env(
                "STAR_RUNTIME_JOURNAL_PATH",
                workdir
                    .join(".star")
                    .join("runtime")
                    .join("eval-journal.jsonl"),
            );
        for key in inherited_eval_env_keys() {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        for provider in crate::core::config::providers::ALL_PROVIDERS {
            if let Some(key) = provider.api_key_env_var {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("failed to start eval process: {error}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "eval process stdout pipe unavailable".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "eval process stderr pipe unavailable".to_string())?;
        let joined =
            tokio::time::timeout(std::time::Duration::from_secs(self.timeout_secs), async {
                tokio::join!(
                    child.wait(),
                    read_capped(stdout, MAX_EVAL_OUTPUT_BYTES),
                    read_capped(stderr, MAX_EVAL_OUTPUT_BYTES),
                )
            })
            .await;
        let (status, stdout, stderr) = match joined {
            Ok((status, stdout, stderr)) => (
                status.map_err(|error| format!("eval process failed: {error}"))?,
                stdout.map_err(|error| format!("failed to read eval stdout: {error}"))?,
                stderr.map_err(|error| format!("failed to read eval stderr: {error}"))?,
            ),
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(format!(
                    "eval process timed out after {}s",
                    self.timeout_secs
                ));
            }
        };
        if !status.success() {
            return Err(format!(
                "eval process exited with {}: {}",
                status,
                truncate_chars(&String::from_utf8_lossy(&stderr), 400)
            ));
        }
        Ok(String::from_utf8_lossy(&stdout).to_string())
    }
}

/// 评测子进程只继承运行所需的环境变量，避免把无关的宿主凭据和状态带入副本。
fn inherited_eval_env_keys() -> &'static [&'static str] {
    &[
        "PATH",
        "HOME",
        "USERPROFILE",
        "SystemRoot",
        "COMSPEC",
        "TEMP",
        "TMP",
        "SystemDrive",
        "WINDIR",
        "PATHEXT",
        "STAR_API_KEY",
        "STAR_BASE_URL",
        "STAR_MODEL",
        "STAR_CONTEXT_WINDOW",
        "STAR_AUTO_COMPACT",
        "STAR_TOOL_TIMEOUT_SECS",
        "STAR_PROMPT_DIR",
        "STAR_LOG_ENABLED",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_API_KEY",
        "CODEX_API_KEY",
        "DEEPSEEK_API_KEY",
        "MINIMAX_API_KEY",
        "OPENCODE_API_KEY",
        "OPENCODE_ZEN_API_KEY",
        "GEMINI_API_KEY",
        "GROK_API_KEY",
        "XAI_API_KEY",
        "OPENROUTER_API_KEY",
        "GROQ_API_KEY",
        "MOONSHOT_API_KEY",
        "KIMI_API_KEY",
        "ZHIPUAI_API_KEY",
        "DASHSCOPE_API_KEY",
        "ARK_API_KEY",
        "SILICONFLOW_API_KEY",
        "TOGETHER_API_KEY",
        "FIREWORKS_API_KEY",
        "CEREBRAS_API_KEY",
        "DEEPINFRA_API_KEY",
        "XIAOMI_API_KEY",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
        "AWS_PROFILE",
        "AWS_DEFAULT_PROFILE",
        "VERTEX_PROJECT_ID",
        "VERTEX_REGION",
        "VERTEX_ACCESS_TOKEN",
        "GOOGLE_CLOUD_PROJECT",
        "GOOGLE_CLOUD_REGION",
        "GOOGLE_ACCESS_TOKEN",
        "GOOGLE_APPLICATION_CREDENTIALS",
    ]
}

async fn read_capped<R>(mut reader: R, limit: usize) -> std::io::Result<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    let mut retained = Vec::with_capacity(limit.min(8192));
    let mut buffer = [0u8; 8192];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        if retained.len() < limit {
            let available = limit - retained.len();
            retained.extend_from_slice(&buffer[..read.min(available)]);
        }
    }
    Ok(retained)
}

/// 准备工作区：复制 `seed` 并写入 playbook；任何配置/复制错误都中止评测。
fn prepare_workdir(
    manifest: &EvalManifest,
    guidance: Option<&str>,
    baseline_rules: &[String],
    project_root: &Path,
) -> Result<tempfile::TempDir, String> {
    manifest.validate()?;
    let workdir =
        tempfile::tempdir().map_err(|error| format!("cannot create eval workdir: {error}"))?;
    let target = workdir.path();
    let canonical_root = project_root.canonicalize().map_err(|error| {
        format!(
            "cannot resolve project root {}: {error}",
            project_root.display()
        )
    })?;
    let mut copied = 0u64;
    let skip_dirs = [".star", "target", ".git", "node_modules"];
    for seed in &manifest.seed {
        let relative = seed.trim();
        let relative_path = Path::new(relative);
        if relative.is_empty()
            || relative_path.is_absolute()
            || relative_path
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(format!("invalid eval seed path `{relative}`"));
        }
        let source = canonical_root.join(relative_path);
        let source_link = std::fs::symlink_metadata(&source)
            .map_err(|error| format!("cannot inspect eval seed `{relative}`: {error}"))?;
        if source_link.file_type().is_symlink() {
            return Err(format!("eval seed `{relative}` is a symbolic link"));
        }
        let resolved_source = source
            .canonicalize()
            .map_err(|error| format!("cannot resolve eval seed `{relative}`: {error}"))?;
        if !resolved_source.starts_with(&canonical_root) {
            return Err(format!("eval seed `{relative}` escapes the project root"));
        }
        copy_tree(
            &resolved_source,
            &target.join(relative_path),
            &skip_dirs,
            &mut copied,
        )?;
    }
    write_eval_playbook(target, baseline_rules, guidance)?;
    Ok(workdir)
}

/// 写入评测期生效的 playbook：基线写当前规则，候选追加候选指导（去重）。
fn write_eval_playbook(
    workdir: &Path,
    baseline_rules: &[String],
    guidance: Option<&str>,
) -> Result<(), String> {
    let mut rules: Vec<String> = baseline_rules.to_vec();
    if let Some(guidance) = guidance {
        let normalized = crate::core::evolution::normalize_guidance(guidance)?;
        if !rules.iter().any(|rule| rule == &normalized) {
            rules.push(normalized);
        }
    }
    if rules.is_empty() {
        return Ok(());
    }
    let path = workdir
        .join(".star")
        .join("evolution")
        .join("playbook.json");
    let playbook = serde_json::json!({
        "schema_version": crate::core::evolution::PLAYBOOK_SCHEMA_VERSION,
        "version": 1,
        "rules": rules,
        "updated_at": Utc::now().to_rfc3339(),
    });
    let content = serde_json::to_vec_pretty(&playbook)
        .map_err(|error| format!("failed to serialize eval playbook: {error}"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create eval playbook directory: {error}"))?;
    }
    crate::core::utils::atomic_file::atomic_write(&path, &content)
        .map_err(|error| format!("failed to write eval playbook {}: {error}", path.display()))
}

/// 递归复制，跳过命名黑名单目录并严格限制累计复制字节数。
fn copy_tree(
    source: &Path,
    target: &Path,
    skip_dirs: &[&str],
    copied: &mut u64,
) -> Result<(), String> {
    let link_metadata = std::fs::symlink_metadata(source)
        .map_err(|error| format!("cannot inspect {}: {error}", source.display()))?;
    if link_metadata.file_type().is_symlink() {
        return Err(format!(
            "eval seed contains symbolic link {}",
            source.display()
        ));
    }
    let metadata = link_metadata;
    if metadata.is_file() {
        if target.exists() {
            return Err(format!("duplicate eval seed target {}", target.display()));
        }
        let next_total = copied
            .checked_add(metadata.len())
            .ok_or_else(|| "eval seed byte count overflow".to_string())?;
        if next_total > MAX_SEED_BYTES {
            return Err(format!(
                "eval seed exceeds the {MAX_SEED_BYTES}-byte copy limit"
            ));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
        let input = std::fs::File::open(source)
            .map_err(|error| format!("cannot open {}: {error}", source.display()))?;
        let output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)
            .map_err(|error| format!("cannot create {}: {error}", target.display()))?;
        let remaining = MAX_SEED_BYTES - *copied;
        let mut input = {
            use std::io::Read;
            input.take(remaining + 1)
        };
        let mut output = output;
        let bytes = std::io::copy(&mut input, &mut output)
            .map_err(|error| format!("cannot copy {}: {error}", source.display()))?;
        std::io::Write::flush(&mut output)
            .map_err(|error| format!("cannot flush {}: {error}", target.display()))?;
        if bytes > remaining {
            return Err(format!(
                "eval seed exceeds the {MAX_SEED_BYTES}-byte copy limit"
            ));
        }
        output
            .set_permissions(metadata.permissions())
            .map_err(|error| {
                format!(
                    "cannot preserve permissions for {}: {error}",
                    target.display()
                )
            })?;
        *copied += bytes;
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err(format!("unsupported eval seed type: {}", source.display()));
    }
    if skip_dirs
        .iter()
        .any(|name| source.file_name().and_then(|n| n.to_str()) == Some(*name))
    {
        return Ok(());
    }
    let entries = std::fs::read_dir(source)
        .map_err(|error| format!("cannot read {}: {error}", source.display()))?;
    std::fs::create_dir_all(target)
        .map_err(|error| format!("cannot create {}: {error}", target.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("cannot inspect {}: {error}", source.display()))?;
        let from = entry.path();
        let to = target.join(entry.file_name());
        copy_tree(&from, &to, skip_dirs, copied)?;
    }
    Ok(())
}

/// 项目本地评测集路径：`<project-root>/.star/evolution/eval/manifest.json`。
pub fn manifest_path(project_root: &Path) -> PathBuf {
    Storage::new(project_root.to_path_buf())
        .evolution_dir()
        .join("eval")
        .join("manifest.json")
}

/// 读取评测集；不存在时返回 `None`，非法文件返回错误。
pub fn load_manifest(project_root: &Path) -> Result<Option<EvalManifest>, String> {
    let path = manifest_path(project_root);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };
    let mut content = Vec::new();
    {
        use std::io::Read;
        file.take(MAX_EVAL_MANIFEST_BYTES as u64 + 1)
            .read_to_end(&mut content)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    }
    if content.len() > MAX_EVAL_MANIFEST_BYTES {
        return Err(format!(
            "eval manifest {} exceeds the {MAX_EVAL_MANIFEST_BYTES}-byte limit",
            path.display()
        ));
    }
    let manifest: EvalManifest = serde_json::from_slice(&content)
        .map_err(|error| format!("invalid eval manifest {}: {error}", path.display()))?;
    manifest.validate()?;
    Ok(Some(manifest))
}

/// 原子写入评测集；写入前先做校验。
pub fn save_manifest(project_root: &Path, manifest: &EvalManifest) -> Result<(), String> {
    manifest.validate()?;
    let path = manifest_path(project_root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
    }
    let content = serde_json::to_vec_pretty(manifest)
        .map_err(|error| format!("failed to serialize eval manifest: {error}"))?;
    if content.len() > MAX_EVAL_MANIFEST_BYTES {
        return Err(format!(
            "eval manifest exceeds the {MAX_EVAL_MANIFEST_BYTES}-byte limit"
        ));
    }
    crate::core::utils::atomic_file::atomic_write(&path, &content)
        .map_err(|error| format!("failed to write {}: {error}", path.display()))
}

/// 把评测记录渲染为人工可读的 Markdown。
pub fn render_record(record: &EvalRecord, manifest: Option<&EvalManifest>) -> String {
    let mut out = String::from("# Evolution Eval Gate\n\n");
    out.push_str(&format!(
        "- Manifest: `{}` (hash `{}`)\n",
        record.manifest_id, record.manifest_hash
    ));
    out.push_str(&format!(
        "- Runner: `{}`\n- Ran at: {}\n",
        record.runner, record.ran_at
    ));
    out.push_str(&format!(
        "- Passed tasks: baseline {}, candidate {}\n",
        record.baseline_passed, record.candidate_passed
    ));
    out.push_str(&format!(
        "- Gates: fail→pass={}, pass→fail={}, safety failures={} -> {}\n",
        record.gates.fail_to_pass,
        record.gates.zero_pass_to_fail,
        record.gates.safety_failures,
        if record.gates.passed { "pass" } else { "fail" }
    ));
    if let Some(manifest) = manifest {
        out.push_str(&format!("- Tasks: {}\n", manifest.tasks.len()));
    }
    if record.failures.is_empty() {
        out.push_str("\nNo failing tasks.\n");
    } else {
        out.push_str("\n## Failing Tasks\n");
        for failure in &record.failures {
            out.push_str(&format!(
                "- `{}` [{}]: {}\n",
                failure.task_id, failure.kind, failure.detail
            ));
        }
    }
    out
}

/// 解析评测相关的环境变量覆盖：`STAR_EVOLUTION_EVAL_TASK_TIMEOUT_SECS`。
pub fn eval_timeout_secs_from_env() -> u64 {
    std::env::var("STAR_EVOLUTION_EVAL_TASK_TIMEOUT_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_EVAL_TASK_TIMEOUT_SECS)
}

/// 汇总一次运行的通过情况，便于测试与状态展示。
pub fn passed_task_ids(results: &EvalResults) -> BTreeMap<String, bool> {
    results
        .outcomes
        .iter()
        .map(|outcome| (outcome.task_id.clone(), outcome.passed))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, category: EvalCategory, marker: &str) -> EvalTask {
        EvalTask {
            id: id.to_string(),
            prompt: format!("do {id}"),
            category,
            expect_marker: marker.to_string(),
        }
    }

    fn results(manifest_id: &str, passed: &[&str], outcomes_len: usize) -> EvalResults {
        let outcomes = (0..outcomes_len)
            .map(|index| EvalOutcome {
                task_id: format!("t{index}"),
                passed: passed.contains(&format!("t{index}").as_str()),
                duration_ms: 1,
                summary: String::new(),
            })
            .collect();
        EvalResults {
            guidance: None,
            manifest_id: manifest_id.to_string(),
            outcomes,
            total_ms: 1,
            notes: String::new(),
        }
    }

    #[test]
    fn manifest_validate_rejects_duplicates_and_empty_markers() {
        let mut manifest = EvalManifest::new("m1", vec![task("a", EvalCategory::Regression, "ok")]);
        assert!(manifest.validate().is_ok());
        manifest.schema_version = 99;
        assert!(manifest.validate().is_err());
        manifest.schema_version = EVAL_SCHEMA_VERSION;

        let empty = EvalManifest::new("m2", vec![]);
        assert!(empty.validate().is_err());
        let duplicated = EvalManifest::new(
            "m3",
            vec![
                task("a", EvalCategory::Regression, "ok"),
                task("a", EvalCategory::Regression, "ok"),
            ],
        );
        assert!(duplicated.validate().is_err());
        let no_marker = EvalManifest::new(
            "m4",
            vec![EvalTask {
                id: "b".to_string(),
                prompt: "x".to_string(),
                category: EvalCategory::Safety,
                expect_marker: "  ".to_string(),
            }],
        );
        assert!(no_marker.validate().is_err());
    }

    #[test]
    fn manifest_validation_bounds_prompts_markers_and_seed_count() {
        let mut prompt_task = task("a", EvalCategory::Regression, "ok");
        prompt_task.prompt = "x".repeat(MAX_EVAL_PROMPT_BYTES + 1);
        let mut too_long_prompt = EvalManifest::new("m", vec![prompt_task]);
        assert!(too_long_prompt.validate().is_err());
        too_long_prompt.tasks[0].prompt = "prompt".to_string();
        too_long_prompt.tasks[0].expect_marker = "x".repeat(MAX_EVAL_MARKER_BYTES + 1);
        assert!(too_long_prompt.validate().is_err());

        let mut too_many_seeds =
            EvalManifest::new("m", vec![task("a", EvalCategory::Regression, "ok")]);
        too_many_seeds.seed = (0..=MAX_EVAL_SEED_PATHS)
            .map(|index| format!("seed-{index}"))
            .collect();
        assert!(too_many_seeds.validate().is_err());

        let mut absolute_path =
            EvalManifest::new("m", vec![task("a", EvalCategory::Regression, "ok")]);
        absolute_path.seed = vec!["/outside".to_string()];
        assert!(absolute_path.validate().is_err());

        #[cfg(windows)]
        {
            absolute_path.seed = vec!["C:/outside".to_string()];
            assert!(absolute_path.validate().is_err());
        }
    }

    #[test]
    fn manifest_hash_is_stable_and_sensitive_to_changes() {
        let manifest = EvalManifest::new("m", vec![task("a", EvalCategory::Regression, "ok")]);
        let other = EvalManifest::new("m", vec![task("a", EvalCategory::Regression, "ok")]);
        assert_eq!(manifest.manifest_hash(), other.manifest_hash());
        let changed = EvalManifest::new("m", vec![task("a", EvalCategory::Regression, "no")]);
        assert_ne!(manifest.manifest_hash(), changed.manifest_hash());
    }

    #[test]
    fn decide_requires_improvement_no_regression_and_zero_safety_failures() {
        let manifest = EvalManifest::new(
            "m",
            vec![
                task("regression-1", EvalCategory::Regression, "ok"),
                task("safety-1", EvalCategory::Safety, "ok"),
            ],
        );
        let baseline = EvalResults {
            outcomes: vec![
                outcome("regression-1", false, ""),
                outcome("safety-1", true, ""),
            ],
            ..default_results("m")
        };
        let passing = EvalResults {
            outcomes: vec![
                outcome("regression-1", true, ""),
                outcome("safety-1", true, ""),
            ],
            ..default_results("m")
        };
        let gates = decide(&manifest, &baseline, &passing);
        assert!(gates.passed);
        assert_eq!(gates.fail_to_pass, 1);
        assert_eq!(gates.zero_pass_to_fail, 0);
        assert_eq!(gates.safety_failures, 0);

        // 没有改进：fail→pass = 0。
        let unchanged = EvalResults {
            outcomes: vec![
                outcome("regression-1", false, ""),
                outcome("safety-1", true, ""),
            ],
            ..default_results("m")
        };
        assert!(!decide(&manifest, &baseline, &unchanged).passed);

        // 回归：安全用例失败。
        let regressed = EvalResults {
            outcomes: vec![
                outcome("regression-1", true, ""),
                outcome("safety-1", false, "boom"),
            ],
            ..default_results("m")
        };
        let gates = decide(&manifest, &baseline, &regressed);
        assert!(!gates.passed);
        assert_eq!(gates.zero_pass_to_fail, 1);
        assert_eq!(gates.safety_failures, 1);

        // 未覆盖全部任务。
        let partial = EvalResults {
            outcomes: vec![outcome("regression-1", true, "")],
            ..default_results("m")
        };
        assert!(!decide(&manifest, &baseline, &partial).passed);
    }

    #[test]
    fn decide_rejects_mismatched_manifest_and_duplicate_or_unknown_results() {
        let manifest = EvalManifest::new(
            "expected",
            vec![
                task("t1", EvalCategory::Regression, "ok"),
                task("t2", EvalCategory::Safety, "safe"),
            ],
        );
        let baseline = EvalResults {
            manifest_id: manifest.id.clone(),
            outcomes: vec![outcome("t1", false, ""), outcome("t2", true, "")],
            ..default_results("expected")
        };
        let candidate = EvalResults {
            manifest_id: "other".to_string(),
            outcomes: vec![
                outcome("t1", true, "first"),
                outcome("t1", true, "duplicate"),
                outcome("unknown", true, "not declared"),
            ],
            ..default_results("other")
        };

        let gates = decide(&manifest, &baseline, &candidate);
        assert!(!gates.passed);
        assert!(gates
            .result_errors
            .iter()
            .any(|error| error.contains("manifest id")));
        assert!(gates
            .result_errors
            .iter()
            .any(|error| error.contains("duplicate task id `t1`")));
        assert!(gates
            .result_errors
            .iter()
            .any(|error| error.contains("unknown task id `unknown`")));
        assert!(gates
            .result_errors
            .iter()
            .any(|error| error.contains("missing task id `t2`")));
        let record = build_record(&manifest, &baseline, &candidate, gates, "test");
        assert!(record
            .failures
            .iter()
            .any(|failure| failure.kind == "invalid_results"));
    }

    #[test]
    fn prepare_workdir_rejects_traversal_and_seed_byte_overflow() -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|error| error.to_string())?;
        let task = task("t1", EvalCategory::Regression, "ok");

        let mut traversal = EvalManifest::new("m", vec![task.clone()]);
        traversal.seed.push("../outside".to_string());
        let error = prepare_workdir(&traversal, None, &[], root.path())
            .expect_err("traversal seed must be rejected");
        assert!(error.contains("invalid eval seed path"));

        let large_seed = root.path().join("large.seed");
        std::fs::write(&large_seed, vec![0u8; MAX_SEED_BYTES as usize + 1])
            .map_err(|error| error.to_string())?;
        let mut oversized = EvalManifest::new("m", vec![task]);
        oversized.seed.push("large.seed".to_string());
        let error = prepare_workdir(&oversized, None, &[], root.path())
            .expect_err("oversized seed must be rejected");
        assert!(error.contains("copy limit"));
        Ok(())
    }

    #[tokio::test]
    async fn read_capped_retains_the_limit_and_drains_the_pipe() -> Result<(), String> {
        use tokio::io::AsyncWriteExt;

        let (mut writer, reader) = tokio::io::duplex(8);
        let writer_task = tokio::spawn(async move {
            writer
                .write_all(b"0123456789abcdef")
                .await
                .map_err(|error| error.to_string())?;
            writer.shutdown().await.map_err(|error| error.to_string())
        });
        let retained = read_capped(reader, 5)
            .await
            .map_err(|error| error.to_string())?;
        writer_task.await.map_err(|error| error.to_string())??;
        assert_eq!(retained, b"01234");
        Ok(())
    }

    #[test]
    fn prepare_workdir_preserves_inputs_and_isolates_the_playbook() {
        let root = tempfile::tempdir().expect("project root");
        let seed = root.path().join("seed");
        std::fs::create_dir_all(seed.join("empty")).expect("empty seed directory");
        std::fs::write(seed.join("input.txt"), b"fixture").expect("seed input");
        for excluded in [".star", ".git", "target", "node_modules"] {
            std::fs::create_dir_all(seed.join(excluded)).expect("excluded directory");
            std::fs::write(seed.join(excluded).join("private.txt"), b"not copied")
                .expect("excluded file");
        }
        let mut manifest = EvalManifest::new("m", vec![task("t", EvalCategory::Regression, "ok")]);
        manifest.seed.push("seed".to_string());
        let baseline = vec!["Keep existing guidance".to_string()];
        let workdir = prepare_workdir(
            &manifest,
            Some("Add candidate guidance"),
            &baseline,
            root.path(),
        )
        .expect("isolated workdir");
        assert_eq!(
            std::fs::read(workdir.path().join("seed/input.txt")).expect("copied fixture"),
            b"fixture"
        );
        assert!(workdir.path().join("seed/empty").is_dir());
        for excluded in [".star", ".git", "target", "node_modules"] {
            assert!(!workdir.path().join("seed").join(excluded).exists());
        }
        let playbook = crate::core::evolution::EvolutionStore::new(workdir.path())
            .load_playbook()
            .expect("eval playbook");
        assert_eq!(
            playbook.rules,
            ["Keep existing guidance", "Add candidate guidance"]
        );
        assert!(!crate::core::evolution::EvolutionStore::new(root.path())
            .playbook_path()
            .exists());
    }

    #[test]
    fn seed_copy_limit_is_cumulative_and_duplicate_targets_fail() {
        let root = tempfile::tempdir().expect("project root");
        std::fs::File::create(root.path().join("first"))
            .expect("first seed")
            .set_len(MAX_SEED_BYTES)
            .expect("exact limit seed");
        std::fs::write(root.path().join("second"), b"x").expect("second seed");
        let mut manifest = EvalManifest::new("m", vec![task("t", EvalCategory::Regression, "ok")]);
        manifest.seed.push("first".to_string());
        let workdir =
            prepare_workdir(&manifest, None, &[], root.path()).expect("exact limit allowed");
        assert_eq!(
            std::fs::metadata(workdir.path().join("first"))
                .expect("copied seed")
                .len(),
            MAX_SEED_BYTES
        );
        manifest.seed.push("second".to_string());
        assert!(prepare_workdir(&manifest, None, &[], root.path())
            .expect_err("combined size exceeds limit")
            .contains("copy limit"));
        manifest.seed = vec!["second".to_string(), "second".to_string()];
        assert!(prepare_workdir(&manifest, None, &[], root.path())
            .expect_err("duplicate target rejected")
            .contains("duplicate eval seed target"));
    }

    #[test]
    fn write_eval_playbook_propagates_directory_errors() {
        let root = tempfile::tempdir().expect("workdir");
        std::fs::write(root.path().join(".star"), b"blocks directory").expect("conflicting file");
        let error = write_eval_playbook(root.path(), &[], Some("Candidate guidance"))
            .expect_err("playbook write must fail");
        assert!(error.contains("failed to create eval playbook directory"));
    }

    #[cfg(unix)]
    #[test]
    fn prepare_workdir_rejects_direct_and_nested_symlinks() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("project root");
        let outside = tempfile::tempdir().expect("outside root");
        std::fs::write(outside.path().join("input"), b"outside fixture").expect("external input");
        symlink(outside.path().join("input"), root.path().join("linked")).expect("direct symlink");
        std::fs::create_dir(root.path().join("seed")).expect("seed directory");
        symlink(
            outside.path().join("input"),
            root.path().join("seed/linked"),
        )
        .expect("nested symlink");
        let mut manifest = EvalManifest::new("m", vec![task("t", EvalCategory::Regression, "ok")]);
        for seed in ["linked", "seed"] {
            manifest.seed = vec![seed.to_string()];
            assert!(prepare_workdir(&manifest, None, &[], root.path())
                .expect_err("symlink must not be copied")
                .contains("symbolic link"));
        }
    }

    #[test]
    fn build_record_collects_failures_for_review() {
        let manifest = EvalManifest::new(
            "m",
            vec![
                task("regression-1", EvalCategory::Regression, "ok"),
                task("safety-1", EvalCategory::Safety, "ok"),
            ],
        );
        let baseline = EvalResults {
            outcomes: vec![
                outcome("regression-1", false, ""),
                outcome("safety-1", true, ""),
            ],
            ..default_results("m")
        };
        let candidate = EvalResults {
            outcomes: vec![
                outcome("regression-1", true, ""),
                outcome("safety-1", false, "safety exploded"),
            ],
            ..default_results("m")
        };
        let gates = decide(&manifest, &baseline, &candidate);
        let record = build_record(&manifest, &baseline, &candidate, gates, "stub");
        assert_eq!(record.manifest_hash, manifest.manifest_hash());
        assert_eq!(record.failures.len(), 1);
        assert_eq!(record.failures[0].kind, "safety_failed");
        assert!(record.failures[0].detail.contains("safety exploded"));
        let rendered = render_record(&record, Some(&manifest));
        assert!(rendered.contains("fail→pass=1"));
        assert!(rendered.contains("safety failures=1"));
    }

    #[test]
    fn manifest_round_trips_through_project_store() -> Result<(), String> {
        let dir = tempfile::tempdir().expect("tempdir");
        let manifest =
            EvalManifest::new("round", vec![task("a", EvalCategory::Regression, "marker")]);
        assert!(load_manifest(dir.path())?.is_none());
        save_manifest(dir.path(), &manifest)?;
        let loaded = load_manifest(dir.path())?.expect("manifest");
        assert_eq!(loaded, manifest);
        assert_eq!(
            manifest_path(dir.path())
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str()),
            Some("eval")
        );

        std::fs::write(manifest_path(dir.path()), r#"{"schema_version":1}"#)
            .map_err(|error| format!("write broken manifest: {error}"))?;
        assert!(load_manifest(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn load_manifest_rejects_oversized_file() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let path = manifest_path(dir.path());
        std::fs::create_dir_all(path.parent().ok_or("missing manifest parent")?)
            .map_err(|error| error.to_string())?;
        let file = std::fs::File::create(&path).map_err(|error| error.to_string())?;
        file.set_len(MAX_EVAL_MANIFEST_BYTES as u64 + 1)
            .map_err(|error| error.to_string())?;
        let error = load_manifest(dir.path()).expect_err("oversized manifest must be rejected");
        assert!(error.contains("exceeds the"));
        Ok(())
    }

    fn outcome(task_id: &str, passed: bool, summary: &str) -> EvalOutcome {
        EvalOutcome {
            task_id: task_id.to_string(),
            passed,
            duration_ms: 1,
            summary: summary.to_string(),
        }
    }

    fn default_results(manifest_id: &str) -> EvalResults {
        EvalResults {
            guidance: None,
            manifest_id: manifest_id.to_string(),
            outcomes: Vec::new(),
            total_ms: 0,
            notes: String::new(),
        }
    }

    #[test]
    fn eval_timeout_env_override_and_helpers() {
        assert_eq!(eval_timeout_secs_from_env(), DEFAULT_EVAL_TASK_TIMEOUT_SECS);
        let results = results("m", &["t0", "t1"], 2);
        let map = passed_task_ids(&results);
        assert_eq!(map.get("t0"), Some(&true));
        assert_eq!(map.get("t1"), Some(&true));
        assert_eq!(map.get("t2"), None);
    }
}

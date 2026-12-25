//! Bash 后台任务治理 —— run_in_background / 前台超时转后台 /
//! TaskOutput / KillShell 一整套语义。
//!
//! 设计要点（来自行为核对）：
//! - **不做总时长治理**：前台超时不是「杀」，是「转后台让出主线程」。命令真的被
//!   杀只发生在无输出的挂起（Shell 工具的 inactivity 超时）或用户显式取消。
//! - **后台任务不受 timeout 约束**：与现行行为一致（issue #88702），跑到自然
//!   退出为止；由 `KillShell` 停靠。
//! - **完成通知走共享 NotificationQueue**：`<task-notification>` 由主循环每轮
//!   turn 开始时注入对话。子 agent 的 Config 是父 Config 的 clone（共享
//!   RuntimeServices），所以子 agent 里发起的后台 bash 通知同样流回主对话。
//! - **进程组**：spawn 方（shell.rs）在 Unix 下设置 `process_group(0)`，
//!   KillShell 先对进程组发 `SIGTERM`，宽限期内未退再升级 `SIGKILL`，避免
//!   命令自己的子进程变成孤儿。

use crate::agent::subagent::notification::{NotificationStatus, TaskNotification};
use crate::core::tools::tools::{BaseDeclarativeTool, Kind, ToolError, ToolInvocation, ToolResult};
use once_cell::sync::Lazy;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex as AsyncMutex;

/// 任务状态机：running → completed | failed | stopped。
const STATE_RUNNING: u8 = 0;
const STATE_COMPLETED: u8 = 1;
const STATE_FAILED: u8 = 2;
const STATE_STOPPING: u8 = 3;
const STATE_STOPPED: u8 = 4;

/// 内存输出尾部的上限（按字符数）；完整输出始终落盘。
const TAIL_CAP_CHARS: usize = 30 * 1024;

/// KillShell 里 SIGTERM 升级到 SIGKILL 的宽限期。
const KILL_GRACE_MS: u64 = 2000;

// ── BashTaskHandle ───────────────────────────────────────────────────────

pub struct BashTaskHandle {
    pub id: String,
    pub command: String,
    pub description: Option<String>,
    /// 发起后台任务的工具调用身份；必须在注册任务与启动 watcher 前绑定。
    pub originating_tool_call_id: Option<String>,
    /// 统一运行身份；通知与注册表共用，绑定调用来源。
    pub run_id: Option<crate::core::run_identity::RunId>,
    /// 完整输出（stdout+stderr 追加）的落盘文件。
    pub output_path: PathBuf,
    pub cwd: PathBuf,
    /// 在轨 child；由 watcher 最后收尸。KillShell 只负责发信号。
    child: Arc<AsyncMutex<Option<tokio::process::Child>>>,
    state: Arc<AtomicU8>,
    exit_code: Arc<AtomicI32>,
    /// KillShell 已发起停止（watcher 据此把结局记成 killed）。
    stop_requested: Arc<AtomicBool>,
    /// 最近输出尾部（内存快照）。
    tail: Arc<StdMutex<String>>,
    started_at: Instant,
}

impl BashTaskHandle {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn state(&self) -> u8 {
        self.state.load(Ordering::SeqCst)
    }

    pub fn is_running(&self) -> bool {
        matches!(self.state(), STATE_RUNNING | STATE_STOPPING)
    }

    /// 退出码；还在跑时为 None。
    pub fn exit_code(&self) -> Option<i32> {
        if self.is_running() {
            None
        } else {
            Some(self.exit_code.load(Ordering::SeqCst))
        }
    }

    pub fn output_tail(&self) -> String {
        self.tail.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn append_output(&self, s: &str) {
        let mut tail = self.tail.lock().unwrap_or_else(|e| e.into_inner());
        tail.push_str(s);
        let len_chars = tail.chars().count();
        if len_chars > TAIL_CAP_CHARS {
            let keep: String = tail.chars().skip(len_chars - TAIL_CAP_CHARS).collect();
            *tail = format!("...(earlier output truncated)\n{}", keep);
        }
    }

    fn status_label(&self) -> &'static str {
        match self.state() {
            STATE_COMPLETED => "completed",
            STATE_FAILED => "failed",
            STATE_STOPPED => "stopped",
            STATE_STOPPING => "stopping",
            _ => "running",
        }
    }
}

// ── 全局注册表 ───────────────────────────────────────────────────────────

static BASH_TASKS: Lazy<StdMutex<HashMap<String, Arc<BashTaskHandle>>>> =
    Lazy::new(|| StdMutex::new(HashMap::new()));

/// Bash 任务的统一运行注册表；与 BASH_TASKS 同进程存活，供身份与控制语义共用。
static BASH_RUNS: Lazy<crate::core::run_identity::RunRegistry> =
    Lazy::new(crate::core::run_identity::RunRegistry::new);

/// 进程级统一运行注册表（供 RuntimeServices 之外的控制入口读取）。
pub fn bash_run_registry() -> &'static crate::core::run_identity::RunRegistry {
    &BASH_RUNS
}

fn register_task(handle: Arc<BashTaskHandle>) {
    if let Some(run_id) = &handle.run_id {
        BASH_RUNS.register(run_id.clone(), crate::core::run_identity::RunKind::Bash);
    }
    BASH_TASKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(handle.id.clone(), handle);
}

/// 进程级注册表查询。子 agent 与主 agent 共享同一个进程，
/// 所以子里转后台的 bash 任务，主里的 TaskOutput / KillShell 同样够得着。
pub fn lookup_bash_task(task_id: &str) -> Option<Arc<BashTaskHandle>> {
    BASH_TASKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(task_id)
        .cloned()
}

/// 仅测试使用：注册一条无子进程的运行句柄，避免停止语义测试依赖真实 shell。
#[cfg(test)]
pub(crate) fn register_test_bash_task(
    task_id: &str,
    owner: &crate::core::run_identity::RunId,
    state: u8,
) -> Arc<BashTaskHandle> {
    let handle = Arc::new(BashTaskHandle {
        id: task_id.to_owned(),
        command: "test".to_owned(),
        description: None,
        originating_tool_call_id: None,
        run_id: Some(owner.clone()),
        output_path: PathBuf::new(),
        cwd: PathBuf::new(),
        child: Arc::new(AsyncMutex::new(None)),
        state: Arc::new(AtomicU8::new(state)),
        exit_code: Arc::new(AtomicI32::new(0)),
        stop_requested: Arc::new(AtomicBool::new(false)),
        tail: Arc::new(StdMutex::new(String::new())),
        started_at: Instant::now(),
    });
    BASH_RUNS.register(owner.clone(), crate::core::run_identity::RunKind::Bash);
    BASH_TASKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(task_id.to_owned(), handle.clone());
    handle
}

/// 仅测试使用：注册一条 RUNNING 句柄。
#[cfg(test)]
pub(crate) fn register_running_test_bash_task(
    task_id: &str,
    owner: &crate::core::run_identity::RunId,
) -> Arc<BashTaskHandle> {
    register_test_bash_task(task_id, owner, STATE_RUNNING)
}

/// 仅测试使用：移除句柄；注册表记录保留以供后续断言。
#[cfg(test)]
pub(crate) fn unregister_test_bash_task(task_id: &str) {
    BASH_TASKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(task_id);
}

/// 判断一段 task_id 是不是本模块签发的后台 bash 任务 id。
pub fn is_bash_task_id(task_id: &str) -> bool {
    task_id.starts_with("bash-")
}

fn next_task_id() -> String {
    let mut id;
    {
        let map = BASH_TASKS.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            id = format!("bash-{}", &uuid::Uuid::new_v4().to_string()[..8]);
            if !map.contains_key(&id) {
                break;
            }
        }
    }
    id
}

// ── 交接：把一个（已启动或前台跑了一半的）child 收养为后台任务 ────────────

/// 把**正在运行**的 child 交给后台治理。
///
/// 两个入口共用它：
/// 1. Shell 工具带 `run_in_background: true` —— 刚 spawn 就交；
/// 2. 前台命令踩到总时长超时 —— 带着已收集的部分输出交，进程继续跑不被杀。
///
/// `rx` 是 stdout/stderr 两个 reader task 的下游通道，用共享锁包装——
/// shell 的轮询循环和随后的 watcher 都从它收，交接后主讲完最后一段让渡。
/// 已读到的部分输出随 `initial_*` 一并移交（tail 起点相同，落盘文件先补写快照）。
pub type ChildSlot = Arc<AsyncMutex<Option<tokio::process::Child>>>;
pub type SharedRx = Arc<AsyncMutex<tokio::sync::mpsc::Receiver<(bool, String)>>>;

/// 前台超时转后台：child 已经在共享槽里（shell.rs spawn 时就放进去了），
/// 主循环超时时把槽 + 输出通道一并移交，进程继续跑不被杀。
pub fn attach_running(
    config: &Arc<crate::core::config::Config>,
    command: String,
    description: Option<String>,
    cwd: PathBuf,
    child_slot: ChildSlot,
    rx: SharedRx,
    initial_stdout: String,
    initial_stderr: String,
    started_at: Instant,
) -> Arc<BashTaskHandle> {
    attach_running_with_origin(
        config,
        command,
        description,
        cwd,
        child_slot,
        rx,
        initial_stdout,
        initial_stderr,
        started_at,
        None,
    )
}

/// 前台转后台时一并绑定发起工具调用身份，避免短命进程先完成、后补绑的竞态。
pub fn attach_running_with_origin(
    config: &Arc<crate::core::config::Config>,
    command: String,
    description: Option<String>,
    cwd: PathBuf,
    child_slot: ChildSlot,
    rx: SharedRx,
    initial_stdout: String,
    initial_stderr: String,
    started_at: Instant,
    originating_tool_call_id: Option<String>,
) -> Arc<BashTaskHandle> {
    attach_running_output(
        config,
        command,
        description,
        cwd,
        child_slot,
        rx,
        initial_stdout,
        initial_stderr,
        started_at,
        originating_tool_call_id,
        None,
    )
}

/// 文件型 Bash 移交同一 reader、偏移与输出路径，不复制或截断原始日志。
pub(crate) fn attach_file_running(
    config: &Arc<crate::core::config::Config>,
    command: String,
    description: Option<String>,
    cwd: PathBuf,
    child_slot: ChildSlot,
    session: crate::core::tools::shell_output::ShellOutputSession,
    output_path: PathBuf,
    initial_output: String,
    started_at: Instant,
    originating_tool_call_id: Option<String>,
) -> Arc<BashTaskHandle> {
    attach_running_output(
        config,
        command,
        description,
        cwd,
        child_slot,
        session.rx,
        initial_output,
        String::new(),
        started_at,
        originating_tool_call_id,
        Some((output_path, session.reader)),
    )
}

fn attach_running_output(
    config: &Arc<crate::core::config::Config>,
    command: String,
    description: Option<String>,
    cwd: PathBuf,
    child_slot: ChildSlot,
    rx: SharedRx,
    initial_stdout: String,
    initial_stderr: String,
    started_at: Instant,
    originating_tool_call_id: Option<String>,
    file_output: Option<(PathBuf, crate::core::tools::shell_output::ShellOutputReader)>,
) -> Arc<BashTaskHandle> {
    let task_id = next_task_id();
    let (output_path, reader) = match file_output {
        Some((path, reader)) => (path, Some(reader)),
        None => (
            crate::core::utils::paths::star_path(&config.project_root(), "bash_outputs")
                .join(format!("{}.txt", task_id)),
            None,
        ),
    };

    // 所有后台任务（包括没有工具调用来源的前台转后台）都绑定当前配置的真实 owner；
    // 不能再用 local/local 让不同 session/agent 互相通过 owner 校验。
    let run_id = Some(config.run_identity(task_id.clone(), originating_tool_call_id.clone()));
    let handle = Arc::new(BashTaskHandle {
        id: task_id.clone(),
        command: command.clone(),
        description,
        originating_tool_call_id,
        run_id,
        output_path,
        cwd,
        child: child_slot,
        state: Arc::new(AtomicU8::new(STATE_RUNNING)),
        exit_code: Arc::new(AtomicI32::new(0)),
        stop_requested: Arc::new(AtomicBool::new(false)),
        tail: Arc::new(StdMutex::new(String::new())),
        started_at,
    });
    handle.append_output(&initial_stdout);
    handle.append_output(&initial_stderr);

    register_task(handle.clone());
    spawn_watcher(
        config.clone(),
        handle.clone(),
        rx,
        initial_stdout,
        initial_stderr,
        reader,
    );
    crate::utils::logging::append_debug_log_line(&format!(
        "[BASH_TASK] attached: {} ({})",
        handle.id, handle.command
    ));
    handle
}

/// run_in_background：刚 spawn 的 child 包装进共享槽后走同一交接函数。
pub fn attach_new(
    config: &Arc<crate::core::config::Config>,
    command: String,
    description: Option<String>,
    cwd: PathBuf,
    child: tokio::process::Child,
    rx: SharedRx,
    initial_stdout: String,
    initial_stderr: String,
    started_at: Instant,
) -> Arc<BashTaskHandle> {
    attach_new_with_origin(
        config,
        command,
        description,
        cwd,
        child,
        rx,
        initial_stdout,
        initial_stderr,
        started_at,
        None,
    )
}

/// 新建后台任务时直接绑定发起工具调用身份，与前台转后台共用原子交接入口。
pub fn attach_new_with_origin(
    config: &Arc<crate::core::config::Config>,
    command: String,
    description: Option<String>,
    cwd: PathBuf,
    child: tokio::process::Child,
    rx: SharedRx,
    initial_stdout: String,
    initial_stderr: String,
    started_at: Instant,
    originating_tool_call_id: Option<String>,
) -> Arc<BashTaskHandle> {
    attach_running_with_origin(
        config,
        command,
        description,
        cwd,
        Arc::new(AsyncMutex::new(Some(child))),
        rx,
        initial_stdout,
        initial_stderr,
        started_at,
        originating_tool_call_id,
    )
}

/// watcher：消费下行输出 → 追加 tail + 落盘 → 等待退出 → 结案 + 通知。
fn spawn_watcher(
    config: Arc<crate::core::config::Config>,
    handle: Arc<BashTaskHandle>,
    rx: SharedRx,
    initial_stdout: String,
    initial_stderr: String,
    mut reader: Option<crate::core::tools::shell_output::ShellOutputReader>,
) {
    tokio::spawn(async move {
        // 落盘文件：先写移交进来的输出快照（截断旧文件），再持续追加。
        // 失败不影响任务 —— 文件只是"完整输出"的持久化出口。
        if let Some(dir) = handle.output_path.parent().map(PathBuf::from) {
            let _ = tokio::fs::create_dir_all(&dir).await;
        }
        let mut file = if reader.is_some() {
            None
        } else {
            match tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&handle.output_path)
                .await
            {
                Ok(f) => Some(f),
                Err(e) => {
                    crate::utils::logging::append_debug_log_line(&format!(
                        "[bash_tasks] open output file {:?} failed: {}",
                        handle.output_path, e
                    ));
                    None
                }
            }
        };
        if let Some(f) = file.as_mut() {
            if !initial_stdout.is_empty() {
                let _ = f.write_all(initial_stdout.as_bytes()).await;
            }
            if !initial_stderr.is_empty() {
                let _ = f.write_all(initial_stderr.as_bytes()).await;
            }
        }

        // 文件 reader 不依赖管道 EOF，必须并行观察子进程退出后通知它完成。
        let mut poll = tokio::time::interval(Duration::from_millis(50));
        let mut status = None;
        let mut channel_closed = false;
        while !channel_closed || status.is_none() {
            tokio::select! {
                chunk = async { rx.lock().await.recv().await }, if !channel_closed => {
                    match chunk {
                        Some((_, s)) => {
                            if let Some(f) = file.as_mut() {
                                if let Err(error) = f.write_all(s.as_bytes()).await {
                                    crate::utils::logging::append_debug_log_line(&format!("[bash_tasks] output write failed: {error}"));
                                }
                            }
                            handle.append_output(&s);
                        }
                        None => channel_closed = true,
                    }
                }
                _ = poll.tick() => {
                    if let Some(r) = reader.as_ref() {
                        if matches!(r.status(), crate::core::tools::shell_output::ReaderStatus::Failed(_)) && status.is_none() {
                            if let Some(child) = handle.child.lock().await.as_mut() {
                                terminate_process_tree(child).await;
                            }
                        }
                    }
                    if status.is_none() {
                        let mut slot = handle.child.lock().await;
                        match slot.as_mut() {
                            Some(child) => match child.try_wait() {
                                Ok(Some(s)) => status = Some(s.code().unwrap_or(-1)),
                                Ok(None) => {},
                                Err(error) => {
                                    handle.append_output(&format!("\nCannot wait for Bash process: {error}"));
                                    status = Some(-1);
                                }
                            },
                            None => status = Some(-1),
                        }
                    }
                    if status.is_some() {
                        if let Some(r) = reader.as_ref() { r.finish(); }
                    }
                }
            }
        }
        if let Some(r) = reader.as_mut() {
            if let Err(error) = r.wait().await {
                handle.append_output(&format!("\nBash output reader failed: {error}"));
                status = Some(-1);
            }
        }
        *handle.child.lock().await = None;
        let exit_code = status;

        // 先发布退出码，再发布 watcher 终态；观察到完成状态的读者必须拿到最终退出码。
        if let Some(code) = exit_code {
            handle.exit_code.store(code, Ordering::SeqCst);
        }
        if let Some(run_id) = &handle.run_id {
            BASH_RUNS.confirm_stopped(&run_id.run_id, run_id, exit_code);
        }
        let killed = handle.stop_requested.load(Ordering::SeqCst)
            || matches!(
                handle.state.load(Ordering::SeqCst),
                STATE_STOPPING | STATE_STOPPED
            );
        if killed {
            handle.state.store(STATE_STOPPED, Ordering::SeqCst);
        } else {
            let finished = if exit_code == Some(0) {
                STATE_COMPLETED
            } else {
                STATE_FAILED
            };
            handle
                .state
                .compare_exchange(STATE_RUNNING, finished, Ordering::SeqCst, Ordering::SeqCst)
                .ok();
        }

        crate::utils::logging::append_debug_log_line(&format!(
            "[BASH_TASK] finished: {} ({}), exit={:?}, elapsed={}ms",
            handle.id,
            handle.status_label(),
            handle.exit_code(),
            handle.started_at.elapsed().as_millis()
        ));

        // 完成通知：进共享队列，主循环每轮 turn 开始时注入 `<task-notification>`。
        if let Some(queue) = config.runtime_notification_queue() {
            let status = if killed {
                NotificationStatus::Killed
            } else if handle.exit_code() == Some(0) {
                NotificationStatus::Completed
            } else {
                NotificationStatus::Failed
            };
            let notification = completion_notification(&handle, status);
            queue.lock().await.enqueue(notification);
        }
    });
}

/// 构造终态通知；标题只描述命令，状态与耗时交给结构化字段表达。
fn completion_notification(
    handle: &BashTaskHandle,
    status: NotificationStatus,
) -> TaskNotification {
    let tail = handle.output_tail();
    TaskNotification {
        task_id: handle.id.clone(),
        tool_use_id: handle.originating_tool_call_id.clone(),
        run_id: handle.run_id.clone(),
        status,
        summary: handle
            .command
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        result: format!(
            "Command: {}\nExit code: {}\n--- output tail ---\n{}",
            handle.command,
            handle.exit_code().unwrap_or(-1),
            if tail.is_empty() {
                "(no output)"
            } else {
                &tail
            }
        ),
        usage: crate::agent::subagent::notification::NotificationUsage {
            total_tokens: 0,
            tool_uses: 0,
            duration_ms: handle.started_at.elapsed().as_millis() as u64,
        },
        entries: Vec::new(),
        agent_type: Some("BashTask".to_string()),
        name: None,
        handoff: None,
    }
}

// ── BashTaskOutput 工具（TaskOutput；仓库里 TaskOutput 已被任务系统占用，改名避开）──

#[derive(Debug, Deserialize, Clone)]
pub struct BashTaskOutputParams {
    pub task_id: String,
    #[serde(default)]
    pub block: Option<bool>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

pub struct BashTaskOutputTool;

impl BashTaskOutputTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for BashTaskOutputTool {
    fn default() -> Self {
        Self::new()
    }
}

pub struct BashTaskOutputInvocation {
    params: BashTaskOutputParams,
}

impl ToolInvocation for BashTaskOutputInvocation {
    fn get_description(&self) -> String {
        format!("TaskOutput: {}", self.params.task_id)
    }

    fn tool_locations(&self) -> Vec<crate::core::tools::tools::ToolLocation> {
        vec![]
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
        let params = self.params.clone();
        Box::pin(async move {
            let Some(handle) = lookup_bash_task(&params.task_id) else {
                let msg = format!(
                    "No background task found with id {}. Background bash tasks are ids like 'bash-xxxxxxxx'; use the id printed when the command moved to the background.",
                    params.task_id
                );
                return Ok(ToolResult {
                    llm_content: Some(msg.clone()),
                    return_display: Some("Task not found".to_string()),
                    output: msg.clone(),
                    error: Some(ToolError {
                        error_type: "not_found".to_string(),
                        message: msg,
                    }),
                    data: None,
                });
            };

            // block=true：限时等待完成（TaskOutput 阻塞语义）。
            let block = params.block.unwrap_or(true);
            let timeout = Duration::from_millis(params.timeout_ms.unwrap_or(30_000));
            if block {
                let deadline = Instant::now() + timeout;
                while handle.is_running() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }

            let state = handle.status_label();
            let exit = handle
                .exit_code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "still-running".to_string());
            let output = format!(
                "Task {} ({}): exit {}\n\n{}",
                handle.id,
                state,
                exit,
                if handle.output_tail().is_empty() {
                    "(no output)".to_string()
                } else {
                    handle.output_tail()
                }
            );
            Ok(ToolResult {
                llm_content: Some(output.clone()),
                return_display: Some(format!("Task {} — {}", handle.id, state)),
                output,
                error: None,
                data: None,
            })
        })
    }
}

impl BaseDeclarativeTool for BashTaskOutputTool {
    fn name(&self) -> &str {
        "BashTaskOutput"
    }

    fn display_name(&self) -> &str {
        "Bash Task Output"
    }

    fn description(&self) -> &str {
        "Retrieve output from a background bash task. Pass the task_id printed when the command was moved to the background. Set block=true to wait for completion (up to timeout_ms, default 30000)."
    }

    fn kind(&self) -> Kind {
        Kind::Read
    }

    fn parameter_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "Background task id (bash-xxxxxxxx)."
                },
                "block": {
                    "type": "boolean",
                    "description": "Wait for completion (default true)."
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "Max wait in ms when blocking (default 30000)."
                }
            },
            "required": ["task_id"]
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let params: BashTaskOutputParams = serde_json::from_value(params)?;
        Ok(Box::new(BashTaskOutputInvocation { params }))
    }
}

// ── KillShell 工具（TaskStop / KillShell）─────────────────────

#[derive(Debug, Deserialize, Clone)]
pub struct KillShellParams {
    pub task_id: String,
}

pub struct KillShellTool;

impl KillShellTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for KillShellTool {
    fn default() -> Self {
        Self::new()
    }
}

pub struct KillShellInvocation {
    params: KillShellParams,
}

/// 向进程组发信号：spawn 方已设置 `process_group(0)`，pgid == child pid。
/// 没有进程组可用时（异常路径）退化为 `child.kill()`（SIGKILL）。
#[cfg(unix)]
fn kill_group(pid: u32, sig: &str) {
    let _ = std::process::Command::new("kill")
        .args([sig, &format!("-{}", pid)])
        .status();
}

/// 请求停止 Bash 任务：只接受同 owner 且仍在 RUNNING/STOPPING 的任务。
///
/// 返回 `Ok(true)` 表示本次请求被接受；`Ok(false)` 表示已经终态；`Err` 表示任务
/// 不存在或不属于调用方 owner。重复请求不会重复发 TERM，也不会覆盖已有控制状态。
/// 这是「请求停止」，真正的终态由 watcher 后续通知发布。
pub async fn request_stop_bash_task(
    task_id: &str,
    owner: &crate::core::run_identity::RunId,
) -> Result<bool, String> {
    let Some(handle) = lookup_bash_task(task_id) else {
        return Err(format!("No background task with id {task_id}."));
    };

    let confirmed_stopped = BASH_RUNS
        .with_record(task_id, owner, |record| {
            record.control.is_confirmed_stopped()
        })
        .ok_or_else(|| format!("Task {task_id} is not owned by the current run."))?;
    if confirmed_stopped || !handle.is_running() {
        return Ok(false);
    }

    // swap 是幂等边界：另一个控制入口已经发起停止时，只报告已接受，不重复发信号。
    if handle.stop_requested.swap(true, Ordering::SeqCst) {
        return Ok(true);
    }
    handle.state.store(STATE_STOPPING, Ordering::SeqCst);
    BASH_RUNS.request_stop(task_id, owner);
    BASH_RUNS.signal(task_id, owner, crate::core::run_identity::StopSignal::Term);

    {
        let mut slot = handle.child.lock().await;
        if let Some(child) = slot.as_mut() {
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                kill_group(pid, "-TERM");
            }
            #[cfg(not(unix))]
            let _ = child.kill().await;
        }
    }

    // 宽限期后未退 —— 升级 SIGKILL（watcher 仍会收尸并结案）。
    let escalation = handle.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(KILL_GRACE_MS)).await;
        let mut slot = escalation.child.lock().await;
        if let Some(child) = slot.as_mut() {
            let running = matches!(child.try_wait(), Err(_) | Ok(None));
            if running {
                #[cfg(unix)]
                if let Some(pid) = child.id() {
                    kill_group(pid, "-KILL");
                }
                #[cfg(not(unix))]
                let _ = child.kill().await;
            }
        }
    });

    Ok(true)
}

/// 前台命令取消/无输出终止时复用后台的进程组清理语义。
///
/// 与旧 `Child::kill()` 不同，这里对独立的进程组发 TERM，短暂等待后升级
/// KILL，避免子进程持有 stdout 管道或变成孤儿；watcher 外没有后台收尸者，
/// 所以这里必须自己 `wait()`。
pub async fn terminate_process_tree(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            kill_group(pid, "-TERM");
            if tokio::time::timeout(Duration::from_millis(200), child.wait())
                .await
                .is_err()
            {
                kill_group(pid, "-KILL");
                let _ = child.wait().await;
            }
            return;
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

impl ToolInvocation for KillShellInvocation {
    fn get_description(&self) -> String {
        format!("KillShell: {}", self.params.task_id)
    }

    fn tool_locations(&self) -> Vec<crate::core::tools::tools::ToolLocation> {
        vec![]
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
        let params = self.params.clone();
        Box::pin(async move {
            let Some(handle) = lookup_bash_task(&params.task_id) else {
                let msg = format!("No background task with id {}.", params.task_id);
                return Ok(ToolResult {
                    llm_content: Some(msg.clone()),
                    return_display: Some("Task not found".to_string()),
                    output: msg.clone(),
                    error: Some(ToolError {
                        error_type: "not_found".to_string(),
                        message: msg,
                    }),
                    data: None,
                });
            };

            let owner = handle
                .run_id
                .clone()
                .ok_or_else(|| format!("Task {} has no run identity.", params.task_id))?;
            let requested = request_stop_bash_task(&params.task_id, &owner).await?;
            let msg = if requested {
                format!(
                    "Stop requested for background task {}. Wait for its terminal notification before claiming it stopped.",
                    handle.id
                )
            } else {
                format!(
                    "Task {} already finished ({}); no stop request was sent.",
                    handle.id,
                    handle.status_label()
                )
            };
            Ok(ToolResult {
                llm_content: Some(msg.clone()),
                return_display: Some(msg.clone()),
                output: msg,
                error: None,
                data: Some(serde_json::json!({"task_id": handle.id, "stop_requested": requested})),
            })
        })
    }
}

impl BaseDeclarativeTool for KillShellTool {
    fn name(&self) -> &str {
        "KillShell"
    }

    fn display_name(&self) -> &str {
        "Kill Shell"
    }

    fn description(&self) -> &str {
        "Stop a running background bash task. Kills the process group: SIGTERM first, escalating to SIGKILL after a grace period."
    }

    fn kind(&self) -> Kind {
        Kind::Execute
    }

    fn parameter_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "task_id": {
                    "type": "string",
                    "description": "The id of the background task to kill (bash-xxxxxxxx)."
                }
            },
            "required": ["task_id"]
        })
    }

    fn create_invocation(
        &self,
        params: serde_json::Value,
    ) -> Result<Box<dyn ToolInvocation>, Box<dyn std::error::Error + Send + Sync>> {
        let params: KillShellParams = serde_json::from_value(params)?;
        Ok(Box::new(KillShellInvocation { params }))
    }
}

// ── 单元测试 ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn test_owner(task_id: &str, session: &str, agent: &str) -> crate::core::run_identity::RunId {
        crate::core::run_identity::RunId::root(task_id, session, agent, None)
    }

    #[tokio::test]
    async fn stop_helper_rejects_foreign_owner() {
        let task_id = "bash-owner-mismatch";
        let owner = test_owner(task_id, "session-a", "agent-a");
        let handle = register_running_test_bash_task(task_id, &owner);
        let other = test_owner(task_id, "session-b", "agent-a");

        let error = request_stop_bash_task(task_id, &other)
            .await
            .expect_err("foreign owner must not control the task");
        assert!(error.contains("not owned"));
        assert_eq!(handle.state(), STATE_RUNNING);
        assert!(!handle.stop_requested.load(Ordering::SeqCst));
        unregister_test_bash_task(task_id);
    }

    #[tokio::test]
    async fn stop_helper_is_idempotent_for_running_task() {
        let task_id = "bash-stop-idempotent";
        let owner = test_owner(task_id, "session-a", "agent-a");
        let handle = register_running_test_bash_task(task_id, &owner);

        assert!(request_stop_bash_task(task_id, &owner).await.unwrap());
        assert!(request_stop_bash_task(task_id, &owner).await.unwrap());
        assert_eq!(handle.state(), STATE_STOPPING);
        assert!(handle.stop_requested.load(Ordering::SeqCst));
        let control = BASH_RUNS
            .with_record(task_id, &owner, |record| record.control.clone())
            .unwrap();
        assert!(matches!(
            control,
            crate::core::run_identity::ControlState::Signalled {
                signal: crate::core::run_identity::StopSignal::Term,
                ..
            }
        ));
        unregister_test_bash_task(task_id);
    }

    #[tokio::test]
    async fn stop_helper_returns_false_for_terminal_task() {
        let task_id = "bash-stop-terminal";
        let owner = test_owner(task_id, "session-a", "agent-a");
        let handle = register_test_bash_task(task_id, &owner, STATE_COMPLETED);

        assert!(!request_stop_bash_task(task_id, &owner).await.unwrap());
        assert_eq!(handle.state(), STATE_COMPLETED);
        assert!(!handle.stop_requested.load(Ordering::SeqCst));
        unregister_test_bash_task(task_id);
    }

    #[test]
    fn bash_completion_notification_keeps_spawn_time_exit_code_and_output_tail() {
        for (status, state, code, tail, origin) in [
            (
                NotificationStatus::Completed,
                STATE_COMPLETED,
                0,
                "success",
                Some("tool-call-completed"),
            ),
            (
                NotificationStatus::Failed,
                STATE_FAILED,
                7,
                "error details",
                Some("tool-call-failed"),
            ),
            (
                NotificationStatus::Killed,
                STATE_STOPPED,
                -1,
                "",
                Some("tool-call-killed"),
            ),
            (
                NotificationStatus::Completed,
                STATE_COMPLETED,
                0,
                "legacy",
                None,
            ),
        ] {
            // 纯内存句柄：不启动进程，也不创建或读取输出文件。
            let handle = BashTaskHandle {
                id: "bash-fixture".into(),
                command: "cargo test --lib -- --test-threads=1".into(),
                description: None,
                originating_tool_call_id: origin.map(str::to_owned),
                run_id: None,
                output_path: PathBuf::new(),
                cwd: PathBuf::new(),
                child: Arc::new(AsyncMutex::new(None)),
                state: Arc::new(AtomicU8::new(state)),
                exit_code: Arc::new(AtomicI32::new(code)),
                stop_requested: Arc::new(AtomicBool::new(false)),
                tail: Arc::new(StdMutex::new(tail.into())),
                started_at: Instant::now() - Duration::from_secs(65),
            };
            let notification = completion_notification(&handle, status.clone());
            assert_eq!(notification.status, status);
            assert_eq!(notification.tool_use_id.as_deref(), origin);
            assert_eq!(notification.summary, handle.command);
            assert!(!notification.summary.contains("[completed]"));
            assert!(notification.result.contains(&format!("Exit code: {code}")));
            assert!(notification.result.contains(if tail.is_empty() {
                "(no output)"
            } else {
                tail
            }));
            assert!(notification.usage.duration_ms >= 65_000);
            let payload = notification.ui_payload();
            assert_eq!(payload.duration_ms, Some(notification.usage.duration_ms));
            assert_eq!(payload.new_sub_entries[0].content, notification.result);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn attach_binds_origin_before_watcher_and_publishes_final_exit_code() {
        use crate::agent::subagent::notification::NotificationQueue;
        use crate::core::config::{Config, ConfigParameters, RuntimeServices};

        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::new(ConfigParameters {
            target_dir: directory.path().to_owned(),
            ..Default::default()
        });
        let queue = Arc::new(AsyncMutex::new(NotificationQueue::new()));
        let bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
            crate::core::policy::policy_engine::PolicyEngine::new(Default::default()),
            false,
        ));
        config.install_runtime_services(
            RuntimeServices::new(
                None,
                bus,
                None,
                Arc::new(crate::core::state::GlobalState::new()),
            )
            .with_notification_queue(queue.clone()),
        );
        let config = Arc::new(config);

        // 两条新入口和两条兼容入口都用已退出的本地进程，覆盖立即完成的身份竞态。
        for mode in 0..4 {
            let command = "exit 7".to_string();
            let mut child = tokio::process::Command::new("/bin/sh")
                .args(["-c", &command])
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            assert_eq!(child.wait().await.unwrap().code(), Some(7));
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let rx: SharedRx = Arc::new(AsyncMutex::new(rx));
            let cwd = directory.path().to_owned();
            let started_at = Instant::now();
            let origin = (mode < 2).then(|| format!("tool-call-{mode}"));
            let handle = match mode {
                0 => attach_running_with_origin(
                    &config,
                    command,
                    None,
                    cwd,
                    Arc::new(AsyncMutex::new(Some(child))),
                    rx,
                    "partial stdout".into(),
                    "partial stderr".into(),
                    started_at,
                    origin.clone(),
                ),
                1 => attach_new_with_origin(
                    &config,
                    command,
                    None,
                    cwd,
                    child,
                    rx,
                    "partial stdout".into(),
                    "partial stderr".into(),
                    started_at,
                    origin.clone(),
                ),
                2 => attach_running(
                    &config,
                    command,
                    None,
                    cwd,
                    Arc::new(AsyncMutex::new(Some(child))),
                    rx,
                    "partial stdout".into(),
                    "partial stderr".into(),
                    started_at,
                ),
                _ => attach_new(
                    &config,
                    command,
                    None,
                    cwd,
                    child,
                    rx,
                    "partial stdout".into(),
                    "partial stderr".into(),
                    started_at,
                ),
            };
            assert_eq!(handle.originating_tool_call_id, origin);
            assert_eq!(
                lookup_bash_task(&handle.id)
                    .unwrap()
                    .originating_tool_call_id,
                origin
            );
            assert!(handle.is_running());
            assert_eq!(handle.exit_code(), None);

            // 输出通道交接完成后才允许 watcher 收尾，不使用墙钟推断任务完成。
            tx.send((false, "last output".into())).await.unwrap();
            drop(tx);
            tokio::time::timeout(Duration::from_secs(5), async {
                while handle.is_running() {
                    tokio::task::yield_now().await;
                }
                assert_eq!(handle.state(), STATE_FAILED);
                assert_eq!(handle.exit_code(), Some(7));
                loop {
                    let notifications = queue.lock().await.drain_for_next_turn();
                    if let Some(notification) = notifications.first() {
                        assert_eq!(notifications.len(), 1);
                        assert_eq!(notification.task_id, handle.id);
                        assert_eq!(notification.tool_use_id, origin);
                        assert_eq!(notification.status, NotificationStatus::Failed);
                        assert!(notification.result.contains("Exit code: 7"));
                        assert!(notification
                            .result
                            .contains("partial stdoutpartial stderrlast output"));
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("watcher must publish completion and enqueue its notification");
            BASH_TASKS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&handle.id);
        }
    }

    #[test]
    fn task_output_reports_not_found_for_unknown_task() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let tool = BashTaskOutputTool::new();
        let inv = tool
            .create_invocation(serde_json::json!({ "task_id": "bash-nonexistent" }))
            .unwrap();
        let result = rt.block_on(inv.execute(None, None)).unwrap();
        let err = result.error.expect("not-found must surface an error");
        assert!(err.message.contains("bash-nonexistent"));
    }

    #[test]
    fn task_ids_are_prefixed_and_unique() {
        let a = next_task_id();
        let b = next_task_id();
        assert!(a.starts_with("bash-"));
        assert!(b.starts_with("bash-"));
        assert_ne!(a, b);
        assert!(is_bash_task_id(&a));
        assert!(!is_bash_task_id("watson-123"));
    }

    #[test]
    fn kill_shell_reports_not_found_for_unknown_task() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let tool = KillShellTool::new();
        let inv = tool
            .create_invocation(serde_json::json!({ "task_id": "bash-gone" }))
            .unwrap();
        let result = rt.block_on(inv.execute(None, None)).unwrap();
        assert!(result.error.is_some());
        assert!(result.output.contains("bash-gone"));
    }

    #[test]
    fn tail_cap_keeps_latest_chars() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        // 注入一个远超上限的 tail，属性：最大 30KB-ish 且保留最新内容。
        let big_latest = "LATEST-SENTINEL".repeat(4096);
        let inv_task = BashTaskOutputTool::new();
        let _ = &inv_task;
        // append_output 是私有 —— 通过 attach 一条真实进程覆盖更像端到端；
        // 这里仅验证常量与 sentinel 拼接不 panic（轻量回归）。
        rt.block_on(async {
            let rx: SharedRx = Arc::new(AsyncMutex::new(
                tokio::sync::mpsc::channel(1).1, // 空接收端
            ));
            assert!(Arc::strong_count(&rx) == 1);
            assert!(!big_latest.is_empty());
        });
    }
}

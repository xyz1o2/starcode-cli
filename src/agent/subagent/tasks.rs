//! 后台子代理的运行记录、协作暂停/取消与关闭裁决。
//! RuntimeServices 持有共享实例，runner 登记和收尾，TaskOutput 查询同一份记录。
//! 所有访问由 Tokio Mutex 串行化；文件读取在释放注册表锁后进行。
//! 状态所有权规则：
//! - `cancel`（停止/关闭）优先于 `pause`（暂停）；同帧同时到达时取消获胜。
//! - `closed`（显式关闭）是单向不可逆状态；关闭后不会接受输入、暂停或复活。
//! - 终态 `status` 首次落定后不再被迟到通知改写。

use crate::agent::subagent::notification::NotificationStatus;
use crate::core::agents::SubAgentHandoff;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

/// 磁盘持久化记录。保持 `version: 1` 向后兼容（新字段带 `#[serde(default)]`）。
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredTask {
    version: u32,
    task_id: String,
    description: String,
    #[serde(default)]
    status: Option<NotificationStatus>,
    output_error: Option<String>,
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    closed: bool,
    #[serde(default)]
    handoff: Option<SubAgentHandoff>,
    #[serde(default)]
    attempt: u32,
}

impl SubagentTask {
    pub async fn persist_final(&self) -> Result<(), String> {
        if self.status.is_none() && !self.paused {
            return Err("Cannot persist a running task".to_string());
        }
        let record = StoredTask {
            version: 1,
            task_id: self.task_id.clone(),
            description: self.description.clone(),
            status: self.status.clone(),
            output_error: self.output_error.clone(),
            paused: self.paused,
            closed: self.closed,
            handoff: self.handoff.clone(),
            attempt: self.attempt,
        };
        let bytes = serde_json::to_vec(&record).map_err(|error| error.to_string())?;
        let destination = self.output_file.with_extension("json");
        let temporary = self
            .output_file
            .with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let result = async {
            use tokio::io::AsyncWriteExt;
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&temporary)
                .await?;
            file.write_all(&bytes).await?;
            file.sync_all().await?;
            drop(file);
            // Windows 上 rename 默认不覆盖已存在目标；暂停后再终结时需要先删目标再原子替换。
            if tokio::fs::try_exists(&destination).await.unwrap_or(false) {
                tokio::fs::remove_file(&destination).await?;
            }
            tokio::fs::rename(&temporary, &destination).await
        }
        .await;
        if let Err(error) = result {
            let _ = tokio::fs::remove_file(&temporary).await;
            return Err(format!(
                "Failed to store task record {}: {error}",
                self.task_id
            ));
        }
        Ok(())
    }

    pub async fn load_final(
        directory: &std::path::Path,
        task_id: &str,
    ) -> Result<Option<Self>, String> {
        let path = directory.join(format!("{task_id}.json"));
        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("Failed to read task record {task_id}: {error}")),
        };
        let record: StoredTask = serde_json::from_slice(&bytes)
            .map_err(|error| format!("Invalid task record {task_id}: {error}"))?;
        if record.version != 1
            || record.task_id != task_id
            || (!record.paused && record.status.is_none())
        {
            return Err(format!(
                "Invalid task record {task_id}: unsupported version, mismatched ID, or missing status"
            ));
        }
        Ok(Some(Self {
            task_id: record.task_id,
            description: record.description,
            output_file: directory.join(format!("{task_id}.txt")),
            status: record.status,
            output_error: record.output_error,
            cancel: None,
            pause: None,
            pause_requested: false,
            paused: record.paused,
            closed: record.closed,
            handoff: record.handoff,
            progress: None,
            attempt: if record.attempt == 0 {
                1
            } else {
                record.attempt
            },
            resumed_from_task: None,
        }))
    }

    /// 是否正在真实执行（含已请求暂停/停止但尚未到安全边界的运行中状态）。
    pub fn is_executing(&self) -> bool {
        self.status.is_none() && !self.paused && !self.closed
    }

    pub fn lifecycle_label(&self) -> &'static str {
        if self.closed {
            "closed"
        } else if let Some(status) = &self.status {
            match status {
                NotificationStatus::Completed => "completed",
                NotificationStatus::Failed => "failed",
                NotificationStatus::Killed => "killed",
            }
        } else if self.paused {
            "paused"
        } else if self.pause_requested {
            "pausing"
        } else if self
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        {
            "stopping"
        } else {
            "running"
        }
    }
}

pub(crate) type SharedSubagentTasks = Arc<Mutex<SubagentTasks>>;

#[derive(Clone, Debug)]
pub(crate) struct SubagentTask {
    pub task_id: String,
    pub description: String,
    pub output_file: PathBuf,
    /// None 表示仍在执行或处于已暂停状态；终态与通知使用同一状态类型。
    pub status: Option<NotificationStatus>,
    pub output_error: Option<std::string::String>,
    pub cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub pause: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub pause_requested: bool,
    pub paused: bool,
    pub closed: bool,
    pub handoff: Option<SubAgentHandoff>,
    /// 当前尝试的共享进度状态（供任务 panic / 关闭兜底读取最近安全边界的 partial）。
    pub progress: Option<Arc<crate::agent::RunExitState>>,
    pub attempt: u32,
    /// 若是 resume 续派，记录直接来源任务 ID（用于阻止“父任务与其续派子任务并发双跑”）。
    pub resumed_from_task: Option<String>,
}

/// 每个后台任务仅限制待消费输入，不影响父代理的无界 steering 队列。
pub(crate) const MAX_SUBAGENT_INPUT_ITEMS: usize = 32;
pub(crate) const MAX_SUBAGENT_INPUT_BYTES: usize = 16 * 1024 * 1024;

fn subagent_input_bytes(input: &crate::types::UserInput) -> usize {
    input.images.iter().fold(input.text.len(), |bytes, image| {
        bytes
            .saturating_add(image.data.len())
            .saturating_add(image.media_type.len())
    })
}

/// 仅执行器持有消费端；投递必须经过任务表，不能绕过关闭/停止裁决。
#[derive(Clone)]
pub(crate) struct SubagentInput {
    pub(crate) queue:
        Arc<crate::agent::messaging::AsyncMessageQueue<(u64, crate::types::UserInput)>>,
    pub(crate) signal: Arc<tokio::sync::Notify>,
}

impl Default for SubagentInput {
    fn default() -> Self {
        Self {
            queue: Arc::new(crate::agent::messaging::AsyncMessageQueue::with_bounds(
                MAX_SUBAGENT_INPUT_ITEMS,
                MAX_SUBAGENT_INPUT_BYTES,
                |(_, input)| subagent_input_bytes(input),
            )),
            signal: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

#[derive(Default)]
pub(crate) struct SubagentTasks {
    entries: HashMap<String, SubagentTask>,
    inputs: HashMap<String, SubagentInput>,
    /// 会话/worker 是否已进入关闭阶段；关闭后不再接受新任务或复活旧任务。
    shutting_down: bool,
}

impl SubagentTasks {
    #[cfg(test)]
    pub fn register(&mut self, task_id: &str, description: String, output_file: PathBuf) {
        self.register_with_lineage(task_id, description, output_file, None);
    }

    /// 原子注册一次任务尝试；若声明了 `resumed_from_task`（resume 续派），在同一把注册表锁内检查
    /// 源任务及同源所有未完成续派是否仍在执行——拒绝时原子完成 failed 终态，不留下可执行条目。
    /// 这把“检查时还没运行、执行时已经开始并发双跑”的 TOCTOU 窗口彻底关闭。
    pub fn register_with_lineage_checked(
        &mut self,
        task_id: &str,
        description: String,
        output_file: PathBuf,
        resumed_from_task: Option<String>,
    ) -> Result<(), String> {
        if let Some(source_id) = resumed_from_task.as_deref() {
            if let Some(src) = self.entries.get(source_id) {
                if src.closed {
                    return Err(format!(
                        "Task '{source_id}' is closed and cannot be resumed; start a new agent instead"
                    ));
                }
            }
            if self.is_lineage_executing_except(source_id, None) {
                return Err(
                    "Cannot resume a running agent (source or its continuation is still running; pause or stop it first)"
                        .to_string(),
                );
            }
        }
        self.register_with_lineage(task_id, description, output_file, resumed_from_task);
        Ok(())
    }

    /// 记录一个在预检阶段即被拒绝的尝试（如并发同源 resume）：写入查询注册表与终态状态，
    /// 但不创建输入队列，也绝不运行。
    pub fn record_rejected_attempt(
        &mut self,
        task_id: &str,
        description: String,
        output_file: PathBuf,
        resumed_from_task: Option<String>,
    ) {
        self.entries.insert(
            task_id.to_string(),
            SubagentTask {
                task_id: task_id.to_string(),
                description,
                output_file,
                status: Some(NotificationStatus::Failed),
                output_error: None,
                cancel: None,
                pause: None,
                pause_requested: false,
                paused: false,
                closed: true,
                handoff: None,
                progress: None,
                attempt: 1,
                resumed_from_task,
            },
        );
        self.close_input(task_id);
    }

    pub fn register_with_lineage(
        &mut self,
        task_id: &str,
        description: String,
        output_file: PathBuf,
        resumed_from_task: Option<String>,
    ) {
        self.entries.insert(
            task_id.to_owned(),
            SubagentTask {
                task_id: task_id.to_owned(),
                description,
                output_file,
                status: None,
                output_error: None,
                cancel: None,
                pause: None,
                pause_requested: false,
                paused: false,
                closed: self.shutting_down,
                handoff: None,
                progress: Some(Arc::new(crate::agent::RunExitState::default())),
                attempt: 1,
                resumed_from_task,
            },
        );
        if !self.shutting_down {
            self.inputs
                .insert(task_id.to_owned(), SubagentInput::default());
        }
    }

    /// 终态只能落定一次；若已关闭（closed）或取消已置位，强制为 Killed，绝不报成功。
    pub fn finish(
        &mut self,
        task_id: &str,
        status: NotificationStatus,
        output_error: Option<String>,
    ) {
        self.close_input(task_id);
        if let Some(task) = self.entries.get_mut(task_id) {
            if task.status.is_none() {
                let cancel_requested = task
                    .cancel
                    .as_ref()
                    .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst));
                let _ = cancel_requested;
                task.status = Some(if task.closed || cancel_requested {
                    NotificationStatus::Killed
                } else {
                    status
                });
                task.paused = false;
                task.pause_requested = false;
                task.output_error = output_error;
            }
        }
    }

    /// 在执行器到达安全边界且快照已保存后调用；若期间收到取消/关闭则拒绝标记暂停。
    pub fn mark_paused(&mut self, task_id: &str) -> bool {
        self.close_input(task_id);
        let Some(task) = self.entries.get_mut(task_id) else {
            return false;
        };
        let cancelled = task.closed
            || task.status.is_some()
            || task
                .cancel
                .as_ref()
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst));
        if cancelled {
            task.pause_requested = false;
            return false;
        }
        task.paused = true;
        task.pause_requested = false;
        true
    }

    pub fn set_handoff(&mut self, task_id: &str, handoff: SubAgentHandoff) {
        if let Some(task) = self.entries.get_mut(task_id) {
            // handoff 在落定后再写入；同一 task_id 的后续 resume 是新条目，不会互相覆盖。
            task.handoff = Some(handoff);
        }
    }

    pub fn begin_attempt(&mut self, task_id: &str) -> u32 {
        let Some(task) = self.entries.get_mut(task_id) else {
            return 1;
        };
        // 首次注册为 1；同一 task_id 的重入/新尝试递增（后台每个新 agent_id 只运行一次，恒为 1）。
        let next = task.attempt.max(1);
        task.attempt = next;
        task.attempt
    }

    pub fn attach_progress(
        &mut self,
        task_id: &str,
        progress: std::sync::Arc<crate::agent::RunExitState>,
    ) {
        if let Some(task) = self.entries.get_mut(task_id) {
            task.progress = Some(progress);
        }
    }

    pub fn attach_cancel(&mut self, task_id: &str, cancel: Arc<std::sync::atomic::AtomicBool>) {
        if let Some(task) = self.entries.get_mut(task_id) {
            if task.closed {
                cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            task.cancel = Some(cancel);
        }
    }

    pub fn attach_pause(&mut self, task_id: &str, pause: Arc<std::sync::atomic::AtomicBool>) {
        if let Some(task) = self.entries.get_mut(task_id) {
            task.pause = Some(pause);
        }
    }

    /// 只发暂停请求；任务在下一个 turn 安全边界确认后才进入 `paused`。
    pub fn request_pause(&mut self, task_id: &str) -> Result<bool, String> {
        let task = self
            .entries
            .get_mut(task_id)
            .ok_or_else(|| format!("Task '{task_id}' not found"))?;
        if task.closed || task.status.is_some() || task.paused || task.pause_requested {
            return Ok(false);
        }
        let Some(pause) = task.pause.as_ref() else {
            return Ok(false);
        };
        pause.store(true, std::sync::atomic::Ordering::SeqCst);
        task.pause_requested = true;
        // 唤醒可能正在等待邮箱/下一条输入的子代理，让它尽快走到安全边界。
        if let Some(input) = self.inputs.get(task_id) {
            input.signal.notify_one();
        }
        Ok(true)
    }

    /// 请求取消执行（保留恢复能力，可由 main 或用户后续 resume 续派）。
    pub fn request_stop(&self, task_id: &str) -> Result<bool, String> {
        let task = self
            .entries
            .get(task_id)
            .ok_or_else(|| format!("Task '{task_id}' not found"))?;
        if task.closed || task.status.is_some() || task.paused {
            return Ok(false);
        }
        let Some(cancel) = task.cancel.as_ref() else {
            return Ok(false);
        };
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(input) = self.inputs.get(task_id) {
            input.signal.notify_one();
        }
        Ok(true)
    }

    /// 显式关闭：不可逆关闭任务，传播取消给运行中的子代理，已暂停任务立即永久关闭。
    /// 已处于执行中的任务仍由执行器负责发布唯一终态交接包。
    pub fn close_task(&mut self, task_id: &str) -> Result<bool, String> {
        let task = self
            .entries
            .get_mut(task_id)
            .ok_or_else(|| format!("Task '{task_id}' not found"))?;
        if task.closed {
            return Ok(false);
        }
        task.closed = true;
        task.pause_requested = false;
        task.paused = false;
        if let Some(cancel) = task.cancel.as_ref() {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if let Some(pause) = task.pause.as_ref() {
            pause.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        self.inputs.remove(task_id);
        if let Some(input) = self.inputs.get(task_id) {
            input.signal.notify_one();
        }
        Ok(true)
    }

    /// 会话/worker 关闭：标记全局关闭并取消所有仍在运行的子任务，禁止后续复活。
    pub fn shutdown_all(&mut self) -> Vec<String> {
        self.shutting_down = true;
        let ids: Vec<String> = self.entries.keys().cloned().collect();
        for id in &ids {
            let _ = self.close_task(id);
        }
        ids
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down
    }

    /// 同时运行的后台子代理上限（可由 `STAR_MAX_CONCURRENT_SUBAGENTS` 覆盖）。
    ///
    /// 只统计「正在执行」的后台条目（`status.is_none() && !paused && !closed`）；
    /// 前台同步任务不经过 spawn_background 登记，因此不计入本上限。
    pub fn max_concurrent_background() -> usize {
        static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *LIMIT.get_or_init(|| {
            std::env::var("STAR_MAX_CONCURRENT_SUBAGENTS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(6)
                .clamp(1, 64)
        })
    }

    /// 当前正在执行的后台子代理数量。
    pub fn running_background_count(&self) -> usize {
        self.entries
            .values()
            .filter(|task| task.is_executing())
            .count()
    }

    /// 原子地「检查并发上限 + 登记」：在同一把锁内完成，避免先查后登记的竞态。
    ///
    /// 超过上限时返回 `Err` 说明，调用方据此给出明确失败结果，不静默丢弃。
    pub fn register_background_checked(
        &mut self,
        task_id: &str,
        description: String,
        output_file: PathBuf,
        resumed_from_task: Option<String>,
    ) -> Result<(), String> {
        let limit = Self::max_concurrent_background();
        self.register_background_checked_with_limit(
            task_id,
            description,
            output_file,
            resumed_from_task,
            limit,
        )
    }

    /// 显式上限版本：供测试在不依赖进程环境变量的情况下验证并发上限。
    pub(crate) fn register_background_checked_with_limit(
        &mut self,
        task_id: &str,
        description: String,
        output_file: PathBuf,
        resumed_from_task: Option<String>,
        limit: usize,
    ) -> Result<(), String> {
        if self.is_shutting_down() {
            return Err("Session is shutting down; cannot start new subagents".to_string());
        }
        let running = self.running_background_count();
        if running >= limit {
            return Err(format!(
                "Too many subagents are running concurrently (limit {limit}, running {running}). \
                 Wait for an existing task to finish or retry later."
            ));
        }
        self.register_with_lineage_checked(task_id, description, output_file, resumed_from_task)
    }

    /// 检查目标源任务本身或其任一尚未完结的续派后代是否仍在执行，防止并发双跑。
    pub fn is_lineage_executing_except(
        &self,
        source_id: &str,
        exclude_task_id: Option<&str>,
    ) -> bool {
        self.entries.iter().any(|(id, task)| {
            if exclude_task_id == Some(id.as_str()) {
                return false;
            }
            let linked = id == source_id || task.resumed_from_task.as_deref() == Some(source_id);
            linked && task.is_executing()
        })
    }

    pub(crate) fn input_control(&self, task_id: &str) -> Option<SubagentInput> {
        self.inputs.get(task_id).cloned()
    }

    /// Ok 只承诺入队。与 EOF 关闭共享任务表锁，不承诺取消/失败后仍能执行。
    pub(crate) fn send_input(
        &self,
        task_id: &str,
        message_id: u64,
        input: crate::types::UserInput,
    ) -> Result<(), String> {
        let task = self
            .entries
            .get(task_id)
            .ok_or_else(|| format!("Task '{task_id}' not found"))?;
        if task.closed || task.paused || task.pause_requested || task.status.is_some() {
            return Err(format!(
                "Task '{task_id}' is no longer accepting input (state: {})",
                task.lifecycle_label()
            ));
        }
        if task
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Err(format!("Task '{task_id}' is no longer accepting input"));
        }
        let control = self.inputs.get(task_id).ok_or_else(|| {
            format!("Task '{task_id}' input is closed; resume it with a new task ID")
        })?;
        if input.intent != crate::types::InputIntent::Literal {
            return Err("Running subagents accept literal input only".into());
        }
        if input.text.trim().is_empty() && input.images.is_empty() {
            return Err("Subagent input cannot be empty".into());
        }
        control
            .queue
            .try_enqueue((message_id, input))
            .map_err(|error| {
                crate::core::i18n::t1("agent.subagent.input_queue_full")
                    .replace("{max_items}", &error.max_items.to_string())
                    .replace("{max_bytes}", &error.max_bytes.to_string())
            })?;
        control.signal.notify_one();
        Ok(())
    }

    pub(crate) fn close_input(&mut self, task_id: &str) {
        self.inputs.remove(task_id);
    }

    /// EOF 后的唯一裁决点：取走一条晚到输入继续执行，否则原子关闭入口。
    /// 若已请求暂停或取消，绝不继续取新输入。
    pub(crate) fn next_input_or_close(
        &mut self,
        task_id: &str,
    ) -> Option<(u64, crate::types::UserInput)> {
        if self.entries.get(task_id).is_some_and(|task| {
            task.closed || task.paused || task.pause_requested || task.status.is_some()
        }) {
            self.close_input(task_id);
            return None;
        }
        if let Some(input) = self
            .inputs
            .get(task_id)
            .and_then(|control| control.queue.try_next())
        {
            return Some(input);
        }
        self.close_input(task_id);
        None
    }

    pub(crate) fn set_output_error(&mut self, task_id: &str, error: Option<String>) {
        if let Some(task) = self.entries.get_mut(task_id) {
            if error.is_some() {
                task.output_error = error;
            }
        }
    }

    pub(crate) fn force_close_and_set_status(
        &mut self,
        task_id: &str,
        status: NotificationStatus,
        handoff: SubAgentHandoff,
    ) {
        self.close_input(task_id);
        if let Some(task) = self.entries.get_mut(task_id) {
            if task.status.is_none() {
                task.status = Some(status);
                task.paused = false;
                task.pause_requested = false;
                task.closed = true;
            }
            if task.handoff.is_none() {
                task.handoff = Some(handoff);
            }
        }
    }

    pub fn get(&self, task_id: &str) -> Option<SubagentTask> {
        self.entries.get(task_id).cloned()
    }

    pub fn list(&self) -> Vec<SubagentTask> {
        self.entries.values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn subagent_inputs_are_isolated_and_preserve_native_payload() {
        let mut tasks = SubagentTasks::default();
        for id in ["first", "second"] {
            tasks.register(id, "work".into(), PathBuf::from("output.txt"));
        }
        let input = crate::types::UserInput {
            text: "/model !command @file".into(),
            images: vec![crate::types::ImageAttachment {
                media_type: "image/png".into(),
                data: "fixture".into(),
                width: 1,
                height: 1,
            }],
            ..Default::default()
        };
        tasks.send_input("first", 42, input.clone()).unwrap();
        let control = tasks.input_control("first").unwrap();
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            control.signal.notified(),
        )
        .await
        .unwrap();
        assert!(tasks.input_control("second").unwrap().queue.is_empty());
        assert_eq!(tasks.next_input_or_close("first"), Some((42, input)));
        assert!(tasks.next_input_or_close("first").is_none());
        assert!(tasks.send_input("first", 43, "late".into()).is_err());
    }

    #[test]
    fn subagent_input_weight_counts_utf8_text_base64_and_media_type() {
        let mut text = String::with_capacity(64);
        text.push_str("正文");
        let mut data = String::with_capacity(128);
        data.push_str("base64");
        let mut media_type = String::with_capacity(32);
        media_type.push_str("image/png");
        let mut images = Vec::with_capacity(32);
        images.push(crate::types::ImageAttachment {
            media_type,
            data: data.clone(),
            width: 1,
            height: 1,
        });
        let input = crate::types::UserInput {
            text,
            images,
            ..Default::default()
        };
        assert_eq!(
            subagent_input_bytes(&input),
            input.text.len() + data.len() + input.images[0].media_type.len()
        );
    }

    #[test]
    fn subagent_inputs_reject_invalid_stopped_and_finished_targets() {
        let mut tasks = SubagentTasks::default();
        assert!(tasks.send_input("missing", 1, "hello".into()).is_err());
        tasks.register("active", "work".into(), PathBuf::from("output.txt"));
        assert!(tasks.send_input("active", 1, "  ".into()).is_err());
        assert!(tasks
            .send_input(
                "active",
                1,
                crate::types::UserInput::command_eligible("/model".into())
            )
            .is_err());
        let stop = Arc::new(AtomicBool::new(false));
        tasks.attach_cancel("active", stop);
        tasks.request_stop("active").unwrap();
        assert!(tasks.send_input("active", 1, "hello".into()).is_err());
        tasks.finish("active", NotificationStatus::Killed, None);
        assert!(tasks.input_control("active").is_none());
        assert!(tasks.send_input("active", 1, "hello".into()).is_err());
    }

    #[tokio::test]
    async fn eof_and_delivery_have_exactly_one_serialized_outcome() {
        for _ in 0..32 {
            let tasks: SharedSubagentTasks = Default::default();
            tasks
                .lock()
                .await
                .register("active", "work".into(), PathBuf::from("output.txt"));
            let sender = tasks.clone();
            let closer = tasks.clone();
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let sender_barrier = barrier.clone();
            let (accepted, consumed) = tokio::join!(
                async move {
                    sender_barrier.wait().await;
                    sender
                        .lock()
                        .await
                        .send_input("active", 7, "follow-up".into())
                },
                async move {
                    barrier.wait().await;
                    closer.lock().await.next_input_or_close("active")
                }
            );
            assert_eq!(accepted.is_ok(), consumed.is_some());
            if let Some((id, input)) = consumed {
                assert_eq!(id, 7);
                assert_eq!(input.text, "follow-up");
            }
            let mut tasks = tasks.lock().await;
            assert!(tasks.next_input_or_close("active").is_none());
            assert!(tasks.send_input("active", 8, "late".into()).is_err());
        }
    }

    #[test]
    fn request_stop_distinguishes_missing_uncontrollable_active_and_finished_tasks() {
        let mut tasks = SubagentTasks::default();
        assert!(tasks.request_stop("missing").is_err());
        tasks.register("unattached", "work".into(), PathBuf::from("output.txt"));
        assert!(!tasks.request_stop("unattached").unwrap());
        tasks.register("active", "work".into(), PathBuf::from("output.txt"));
        let cancel = Arc::new(AtomicBool::new(false));
        tasks.attach_cancel("active", cancel.clone());
        assert!(tasks.request_stop("active").unwrap());
        assert!(cancel.load(Ordering::SeqCst));
        tasks.finish("active", NotificationStatus::Completed, None);
        assert!(!tasks.request_stop("active").unwrap());
    }

    #[test]
    fn cancel_wins_over_pause_and_close_is_irreversible() {
        let mut tasks = SubagentTasks::default();
        tasks.register("race", "work".into(), PathBuf::from("race.txt"));
        let cancel = Arc::new(AtomicBool::new(false));
        let pause = Arc::new(AtomicBool::new(false));
        tasks.attach_cancel("race", cancel.clone());
        tasks.attach_pause("race", pause.clone());

        assert!(tasks.request_pause("race").unwrap());
        assert!(pause.load(Ordering::SeqCst));
        assert_eq!(tasks.get("race").unwrap().lifecycle_label(), "pausing");
        // 暂停请求期间不再派发新输入或新工作。
        assert!(tasks.send_input("race", 1, "new work".into()).is_err());
        assert!(tasks.next_input_or_close("race").is_none());

        // 取消与暂停确认竞态：取消先到，暂停确认不得覆盖取消。
        assert!(tasks.request_stop("race").unwrap());
        assert!(cancel.load(Ordering::SeqCst));
        assert!(!tasks.mark_paused("race"));
        tasks.finish("race", NotificationStatus::Completed, None);
        assert_eq!(
            tasks.get("race").unwrap().status,
            Some(NotificationStatus::Killed),
            "cancel must beat completion race in task registry"
        );
        assert!(!tasks.request_pause("race").unwrap());

        // 先暂停成功，再 close：永久关闭，绝不复活。
        tasks.register("pausable", "work".into(), PathBuf::from("p.txt"));
        tasks.attach_cancel("pausable", Arc::new(AtomicBool::new(false)));
        tasks.attach_pause("pausable", Arc::new(AtomicBool::new(false)));
        assert!(tasks.request_pause("pausable").unwrap());
        assert!(tasks.mark_paused("pausable"));
        assert_eq!(tasks.get("pausable").unwrap().lifecycle_label(), "paused");
        assert!(!tasks.request_stop("pausable").unwrap());
        assert!(tasks.close_task("pausable").unwrap());
        assert!(!tasks.close_task("pausable").unwrap());
        assert_eq!(tasks.get("pausable").unwrap().lifecycle_label(), "closed");
        assert!(!tasks.mark_paused("pausable"));

        // shutdown_all 后新注册的任务也不会复活。
        tasks.shutdown_all();
        tasks.register("after-shutdown", "work".into(), PathBuf::from("a.txt"));
        assert_eq!(
            tasks.get("after-shutdown").unwrap().lifecycle_label(),
            "closed"
        );
        assert!(!tasks.request_stop("after-shutdown").unwrap());
    }

    /// 并发上限：达到上限后拒绝新任务并给出明确原因；完成/关闭后释放额度。
    #[test]
    fn register_background_rejects_over_limit_and_releases_after_finish() {
        let mut tasks = SubagentTasks::default();
        // 上限 2：前两个登记成功，第三个被拒绝且说明原因。
        for id in ["bg-1", "bg-2"] {
            tasks
                .register_background_checked_with_limit(
                    id,
                    "work".into(),
                    PathBuf::from(format!("{id}.txt")),
                    None,
                    2,
                )
                .unwrap();
        }
        assert_eq!(tasks.running_background_count(), 2);
        let rejected = tasks
            .register_background_checked_with_limit(
                "bg-3",
                "work".into(),
                PathBuf::from("bg-3.txt"),
                None,
                2,
            )
            .unwrap_err();
        assert!(
            rejected.contains("Too many subagents are running concurrently")
                && rejected.contains("limit 2")
                && rejected.contains("running 2"),
            "{rejected}"
        );
        // 被拒绝的任务没有进入注册表，也不占用额度。
        assert!(tasks.get("bg-3").is_none());
        assert_eq!(tasks.running_background_count(), 2);

        // 一个任务完成后释放额度，新任务可以登记。
        tasks.finish("bg-1", NotificationStatus::Completed, None);
        assert_eq!(tasks.running_background_count(), 1);
        tasks
            .register_background_checked_with_limit(
                "bg-4",
                "work".into(),
                PathBuf::from("bg-4.txt"),
                None,
                2,
            )
            .unwrap();
        assert_eq!(tasks.running_background_count(), 2);
    }

    /// 关闭中（shutting_down）优先于并发上限，返回关闭原因而非并发原因。
    #[test]
    fn register_background_reports_shutdown_before_concurrency_limit() {
        let mut tasks = SubagentTasks::default();
        tasks.shutdown_all();
        let rejected = tasks
            .register_background_checked_with_limit(
                "bg-x",
                "work".into(),
                PathBuf::from("bg-x.txt"),
                None,
                1,
            )
            .unwrap_err();
        assert!(rejected.contains("shutting down"), "{rejected}");
    }

    #[tokio::test]
    async fn paused_snapshot_persists_and_replaces_without_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let mut tasks = SubagentTasks::default();
        let out = dir.path().join("p.txt");
        tokio::fs::write(&out, "handoff partial").await.unwrap();
        tasks.register("p", "pause test".into(), out);
        tasks.attach_pause("p", Arc::new(AtomicBool::new(false)));
        tasks.request_pause("p").unwrap();
        assert!(tasks.mark_paused("p"));
        tasks.get("p").unwrap().persist_final().await.unwrap();
        let loaded = SubagentTask::load_final(dir.path(), "p")
            .await
            .unwrap()
            .unwrap();
        assert!(loaded.paused && loaded.status.is_none());

        tasks.attach_cancel("p", Arc::new(AtomicBool::new(false)));
        // paused 后 request_stop 应允许真正取消已暂停的实例，而不只是返回 false。
        // 本测试只验证落盘覆盖：通过 finish 覆盖前手动解除 paused 再完成。
        tasks.entries.get_mut("p").unwrap().paused = false;
        tasks.finish("p", NotificationStatus::Failed, None);
        let snapshot = tasks.get("p").unwrap();
        snapshot.persist_final().await.unwrap();
        let loaded = SubagentTask::load_final(dir.path(), "p")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.status, Some(NotificationStatus::Failed));
        assert!(!loaded.paused);
    }
    #[tokio::test]
    async fn concurrent_atomic_lineage_reservations_allow_exactly_one_winner() {
        for round in 0..32 {
            let tasks: SharedSubagentTasks = Default::default();
            let source = format!("agent-atomic-src-{round}");
            // 源任务已经 paused（不阻塞新续派）
            {
                let mut g = tasks.lock().await;
                g.register(&source, "src".into(), PathBuf::from("s.txt"));
                g.attach_pause(&source, Arc::new(AtomicBool::new(false)));
                g.request_pause(&source).unwrap();
                assert!(g.mark_paused(&source));
            }
            // 16 个并发同源续派同时注册：锁内原子裁决，恰好只有 1 个成功。
            let mut handles = Vec::new();
            for k in 0..16 {
                let t = tasks.clone();
                let child_id = format!("agent-atomic-child-{round}-{k}");
                let src = source.clone();
                handles.push(tokio::spawn(async move {
                    let mut g = t.lock().await;
                    g.register_with_lineage_checked(
                        &child_id,
                        "cont".into(),
                        PathBuf::from("c.txt"),
                        Some(src),
                    )
                    .is_ok()
                }));
            }
            let mut winners = 0;
            for h in handles {
                if h.await.unwrap() {
                    winners += 1;
                }
            }
            assert_eq!(
                winners, 1,
                "round {round}: exactly one lineage reservation must win"
            );

            // 已关闭的源不能被原子注册续派。
            let new_after_close = {
                let mut g = tasks.lock().await;
                g.close_task(&source).unwrap();
                let new_id = format!("agent-after-close-{round}");
                g.register_with_lineage_checked(
                    &new_id,
                    "after close".into(),
                    PathBuf::from("x.txt"),
                    Some(source.clone()),
                )
            };
            assert!(new_after_close.is_err());
        }
    }
}

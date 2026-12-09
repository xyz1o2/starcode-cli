use crate::core::permissions::SessionPermissionManager;
use crate::types::ToolResult;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;

#[derive(Debug, Clone)]
pub struct ReadFileState {
    pub content: String,
    pub timestamp: u128,             // Milliseconds timestamp
    pub file_system_timestamp: u128, // File system mtime
}

#[derive(Debug, Clone)]
pub struct FileSnapshot {
    pub content: String,
    pub timestamp: u128,
    pub hash: String, // SHA256 hash for detailed change tracking
}

/// ============ P1.1 改进：完善 execution_state 机制 ============
/// 追踪文件操作的完整生命周期
#[derive(Debug, Clone)]
pub struct FileOperationState {
    /// 文件是否已被读取
    pub was_read: bool,
    /// 最后一次读取的快照
    pub last_read_snapshot: Option<FileSnapshot>,
    /// 文件是否已被修改（通过本工具）
    pub was_modified: bool,
    /// 修改历史（用于验证）
    pub modification_count: u32,
}

impl Default for FileOperationState {
    fn default() -> Self {
        Self {
            was_read: false,
            last_read_snapshot: None,
            was_modified: false,
            modification_count: 0,
        }
    }
}

/// ============ P1.1 改进：execution_state 机制扩展 ============
/// 会话级别的执行状态追踪
#[derive(Debug, Clone)]
pub struct ExecutionState {
    /// 已读文件及其状态
    pub file_states: HashMap<String, FileOperationState>,
    /// 已执行的 shell 命令
    pub executed_commands: Vec<CommandExecution>,
    /// 会话创建的对象（文件、目录等）
    pub created_objects: HashMap<String, ObjectMetadata>,
}

#[derive(Debug, Clone)]
pub struct CommandExecution {
    pub command: String,
    pub timestamp: u128,
    pub exit_code: Option<i32>,
    pub output: String,
}

#[derive(Debug, Clone)]
pub struct ObjectMetadata {
    pub object_type: String, // "file" | "directory" | "notebook" | etc.
    pub path: String,
    pub created_at: u128,
}

impl ExecutionState {
    pub fn new() -> Self {
        Self {
            file_states: HashMap::new(),
            executed_commands: Vec::new(),
            created_objects: HashMap::new(),
        }
    }

    /// 标记文件已被读取
    pub fn mark_file_read(&mut self, path: String, snapshot: FileSnapshot) {
        let entry = self.file_states.entry(path).or_default();
        entry.was_read = true;
        entry.last_read_snapshot = Some(snapshot);
    }

    /// 标记文件已被修改
    pub fn mark_file_modified(&mut self, path: String) {
        if let Some(state) = self.file_states.get_mut(&path) {
            state.was_modified = true;
            state.modification_count += 1;
        } else {
            let mut new_state = FileOperationState::default();
            new_state.was_modified = true;
            new_state.modification_count = 1;
            self.file_states.insert(path, new_state);
        }
    }

    /// 检查文件是否已被读取
    pub fn was_file_read(&self, path: &str) -> bool {
        self.file_states
            .get(path)
            .map(|s| s.was_read)
            .unwrap_or(false)
    }

    /// 注册创建的对象
    pub fn register_created_object(&mut self, path: String, object_type: String) {
        let metadata = ObjectMetadata {
            object_type,
            path: path.clone(),
            created_at: current_timestamp_ms(),
        };
        self.created_objects.insert(path, metadata);
    }

    /// 检查对象是否由本会话创建
    pub fn was_object_created(&self, path: &str) -> bool {
        self.created_objects.contains_key(path)
    }
}

impl Default for ExecutionState {
    fn default() -> Self {
        Self::new()
    }
}

/// 获取当前时间戳（毫秒）
pub fn current_timestamp_ms() -> u128 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[derive(Debug, Clone)]
pub struct CachedToolResult {
    pub result: ToolResult,
    pub timestamp: u128,
}

#[derive(Debug, Clone)]
pub struct GlobalState {
    pub read_file_state: Arc<RwLock<HashMap<String, ReadFileState>>>,
    pub tool_cache: Arc<RwLock<HashMap<String, CachedToolResult>>>,
    /// ============ P1.1 改进：会话级执行状态 ============
    pub execution_state: Arc<RwLock<ExecutionState>>,
    /// Current UI message id for file-history checkpoint association.
    /// Set by the runtime layer at the start of each user message round;
    /// read by write tools (write_file / edit / multi_edit) inside `execute`
    /// before calling `checkpoint_manager::track_edit`. None when the tool
    /// runs outside a message context (e.g. tests, headless).
    pub current_message_id: Arc<RwLock<Option<u64>>>,
    /// 会话级权限授予（"Allow for session" / "Always allow" 的内存态）。
    ///
    /// 必须活在运行时共享状态里：`Agent::run_stream` 每条用户消息都会新建一个
    /// `Agent` → 新 `ToolExecutor`，如果管理器跟着 executor 走，用户上一轮点过的
    /// "Allow for session" 到下一轮就没了，于是同一个命令反复弹确认。
    permission_managers: Arc<Mutex<HashMap<PathBuf, Arc<SessionPermissionManager>>>>,
    /// auto 档位的 LLM 分类器读到的对话上下文。
    ///
    /// 分类器要判断"这次调用是不是用户要的"，就得看见对话。放在共享状态里是
    /// 因为分类器跑在 `PolicyEngine`（策略层）里，而对话在 `Agent` 里 ——
    /// 两者之间没有直接引用，这些按 policy identity 分域的槽位是两者的桥。
    /// `None` 专属主代理，子代理只读取自己的槽位，不回退到其他代理。
    ///
    /// 每轮开始时由运行时写入最新摘要；分类器每次判定都重新读。
    auto_mode_transcripts: Arc<RwLock<HashMap<Option<String>, String>>>,
}

impl GlobalState {
    pub fn new() -> Self {
        Self {
            read_file_state: Arc::new(RwLock::new(HashMap::new())),
            tool_cache: Arc::new(RwLock::new(HashMap::new())),
            execution_state: Arc::new(RwLock::new(ExecutionState::new())),
            current_message_id: Arc::new(RwLock::new(None)),
            permission_managers: Arc::new(Mutex::new(HashMap::new())),
            auto_mode_transcripts: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// 写入主代理的 auto 分类上下文，保留无身份接口的兼容性。
    pub async fn set_auto_mode_transcript(&self, transcript: Option<String>) {
        self.set_auto_mode_transcript_for(None, transcript).await;
    }

    /// 写入指定身份的上下文；`None` 摘要只清除该身份，不影响其他代理。
    pub async fn set_auto_mode_transcript_for(
        &self,
        policy_identity: Option<&str>,
        transcript: Option<String>,
    ) {
        let mut transcripts = self.auto_mode_transcripts.write().await;
        let identity = policy_identity.map(str::to_owned);
        if let Some(transcript) = transcript {
            transcripts.insert(identity, transcript);
        } else {
            transcripts.remove(&identity);
        }
    }

    /// 读出主代理的 auto 分类上下文。
    pub async fn auto_mode_transcript(&self) -> Option<String> {
        self.auto_mode_transcript_for(None).await
    }

    /// 严格按身份读取，不回退到主代理或其他子代理的摘要。
    pub async fn auto_mode_transcript_for(&self, policy_identity: Option<&str>) -> Option<String> {
        self.auto_mode_transcripts
            .read()
            .await
            .get(&policy_identity.map(str::to_owned))
            .cloned()
    }

    /// 同步读出主代理的 auto 分类上下文。
    pub fn try_auto_mode_transcript(&self) -> Option<String> {
        self.try_auto_mode_transcript_for(None)
    }

    /// 同步按身份读取；同步 provider 无法等待锁，争用时只返回缺失，不跨域回退。
    pub fn try_auto_mode_transcript_for(&self, policy_identity: Option<&str>) -> Option<String> {
        self.auto_mode_transcripts
            .try_read()
            .ok()
            .and_then(|g| g.get(&policy_identity.map(str::to_owned)).cloned())
    }

    /// 取得运行时共享的会话权限管理器。
    ///
    /// 返回指定项目授权文件对应的会话权限管理器。
    ///
    /// 父代理与子代理共享相同路径时共享授权；不同 worktree 使用不同槽，
    /// 避免首次初始化的路径把后续代理错误地绑定到父项目。
    pub fn session_permission_manager(
        &self,
        persist_path: PathBuf,
    ) -> Arc<SessionPermissionManager> {
        let mut managers = self
            .permission_managers
            .lock()
            .expect("permission manager map lock poisoned");
        managers
            .entry(persist_path.clone())
            .or_insert_with(|| Arc::new(SessionPermissionManager::with_persistence(persist_path)))
            .clone()
    }

    /// Read the current message id (best-effort; None if not in a message round).
    pub async fn current_message_id(&self) -> Option<u64> {
        *self.current_message_id.read().await
    }

    /// Set the current message id at the start of a user message round.
    pub async fn set_current_message_id(&self, id: Option<u64>) {
        *self.current_message_id.write().await = id;
    }
}

impl Default for GlobalState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::GlobalState;
    use std::sync::Arc;

    #[tokio::test]
    async fn auto_transcripts_are_shared_but_strictly_scoped_by_identity() {
        let state = GlobalState::new();
        let clone = state.clone();
        state.set_auto_mode_transcript(Some("main".into())).await;
        for (identity, transcript) in [("child-a", "a"), ("child-b", "b"), ("", "empty-id")] {
            clone
                .set_auto_mode_transcript_for(Some(identity), Some(transcript.into()))
                .await;
        }
        for (identity, expected) in [
            (None, Some("main")),
            (Some("child-a"), Some("a")),
            (Some("child-b"), Some("b")),
            (Some(""), Some("empty-id")),
            (Some("missing"), None),
        ] {
            assert_eq!(
                state.auto_mode_transcript_for(identity).await.as_deref(),
                expected
            );
            assert_eq!(
                state.try_auto_mode_transcript_for(identity).as_deref(),
                expected
            );
        }
        clone
            .set_auto_mode_transcript_for(Some("child-a"), Some("updated-a".into()))
            .await;
        clone
            .set_auto_mode_transcript_for(Some("child-b"), None)
            .await;
        state.set_auto_mode_transcript(None).await;
        assert_eq!(clone.auto_mode_transcript().await, None);
        assert_eq!(clone.try_auto_mode_transcript(), None);
        assert_eq!(state.auto_mode_transcript_for(Some("child-b")).await, None);
        assert_eq!(
            state
                .auto_mode_transcript_for(Some("child-a"))
                .await
                .as_deref(),
            Some("updated-a")
        );
    }

    #[tokio::test]
    async fn auto_transcript_lock_contention_returns_missing_without_blocking() {
        let state = GlobalState::new();
        state.set_auto_mode_transcript(Some("main".into())).await;
        let _guard = state.auto_mode_transcripts.write().await;
        assert_eq!(state.try_auto_mode_transcript(), None);
        assert_eq!(state.try_auto_mode_transcript_for(Some("child")), None);
    }

    #[test]
    fn permission_managers_are_shared_per_grant_path_not_across_worktrees() {
        let state = GlobalState::new();
        let parent = std::path::PathBuf::from("/tmp/star-parent/.star/permission_grants.json");
        let child = std::path::PathBuf::from("/tmp/star-child/.star/permission_grants.json");

        let parent_manager = state.session_permission_manager(parent.clone());
        let same_parent_manager = state.session_permission_manager(parent);
        let child_manager = state.session_permission_manager(child);

        assert!(Arc::ptr_eq(&parent_manager, &same_parent_manager));
        assert!(!Arc::ptr_eq(&parent_manager, &child_manager));
    }
}

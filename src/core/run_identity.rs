//! 统一运行身份与控制语义。
//!
//! 这是全工具运行监督第一阶段的地基：给 Bash、子代理、MCP、Skill 派生的长运行工作
//! 一个可追踪的身份，并把「停止请求」「已发信号」「确认退出」拆成不同事实。
//!
//! 边界：本模块只描述事实和关联，不执行任何控制动作，也不把后台化当成成功或授权。
//! 控制动作由确定性控制层根据能力声明校验后执行；远端结果未知时不得宣称已停止。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 统一运行身份。字段对应调研文档§4.3 的最小关联集合。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RunId {
    /// 本次运行唯一 id。
    pub run_id: String,
    /// 所属会话；用于 owner/session 隔离。
    pub session_id: String,
    /// 发起 agent；父子任务共享同一 agent 时用于归属判定。
    pub agent_id: String,
    /// 发起的工具调用 id；通知必须继承它才能配对到原调用。
    pub originating_tool_call_id: Option<String>,
    /// 父运行 id；用于停止传播与依赖等待。
    pub parent_run_id: Option<String>,
}

impl RunId {
    /// 新建根运行（无父）。
    pub fn root(
        run_id: impl Into<String>,
        session_id: impl Into<String>,
        agent_id: impl Into<String>,
        originating_tool_call_id: Option<String>,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            session_id: session_id.into(),
            agent_id: agent_id.into(),
            originating_tool_call_id,
            parent_run_id: None,
        }
    }

    /// 派生子运行，保留 session/agent 归属并绑定父 id。
    pub fn child(
        &self,
        run_id: impl Into<String>,
        originating_tool_call_id: Option<String>,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            session_id: self.session_id.clone(),
            agent_id: self.agent_id.clone(),
            originating_tool_call_id,
            parent_run_id: Some(self.run_id.clone()),
        }
    }

    /// 是否属于同一 owner（session + agent 都必须一致）。
    pub fn same_owner(&self, other: &Self) -> bool {
        self.session_id == other.session_id && self.agent_id == other.agent_id
    }
}

/// 停止信号的不同阶段。发信号不等于进程退出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopSignal {
    /// 协作取消请求（不保证对方响应）。
    Cooperative,
    /// TERM 信号。
    Term,
    /// KILL 信号。
    Kill,
}

/// 控制状态：把「请求停止」与「确认停止」拆开，避免把信号当成终态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlState {
    /// 正常运行，未请求停止。
    Running,
    /// 已请求取消/停止，但尚未确认。
    StopRequested { requested_ms: u64 },
    /// 已发出信号，等待确认。
    Signalled {
        signal: StopSignal,
        signalled_ms: u64,
    },
    /// 已确认退出，附带真实退出码。
    ConfirmedStopped {
        stopped_ms: u64,
        exit_code: Option<i32>,
    },
    /// 远端结果未知：不能宣称已停止，也不能盲目重试。
    RemoteUnknown { since_ms: u64 },
}

impl ControlState {
    /// 是否已确认停止。只有这个事实才允许展示为「已停止」。
    pub fn is_confirmed_stopped(&self) -> bool {
        matches!(self, Self::ConfirmedStopped { .. })
    }

    /// 是否已发出任何停止请求（包括信号）。
    pub fn stop_requested(&self) -> bool {
        matches!(
            self,
            Self::StopRequested { .. } | Self::Signalled { .. } | Self::ConfirmedStopped { .. }
        )
    }
}

/// 运行类别；不同类别的控制能力不同，由 adapter 提供而非模型自称。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunKind {
    Bash,
    SubAgent,
    Mcp,
    Skill,
}

/// 一条运行记录。控制状态单独存放，不与展示/等待方式混用。
#[derive(Debug, Clone)]
pub struct RunRecord {
    pub id: RunId,
    pub kind: RunKind,
    pub control: ControlState,
    pub started_at: Instant,
}

impl RunRecord {
    pub fn new(id: RunId, kind: RunKind) -> Self {
        Self {
            id,
            kind,
            control: ControlState::Running,
            started_at: Instant::now(),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis().min(u64::MAX as u128) as u64
    }

    fn request_stop(&mut self) -> bool {
        if self.control.stop_requested() {
            return false;
        }
        self.control = ControlState::StopRequested {
            requested_ms: self.elapsed_ms(),
        };
        true
    }

    fn signal(&mut self, signal: StopSignal) {
        self.control = ControlState::Signalled {
            signal,
            signalled_ms: self.elapsed_ms(),
        };
    }

    fn confirm_stopped(&mut self, exit_code: Option<i32>) {
        self.control = ControlState::ConfirmedStopped {
            stopped_ms: self.elapsed_ms(),
            exit_code,
        };
    }

    fn mark_remote_unknown(&mut self) {
        if self.control.is_confirmed_stopped() {
            return;
        }
        self.control = ControlState::RemoteUnknown {
            since_ms: self.elapsed_ms(),
        };
    }
}

/// 共享运行注册表。跨 invocation 存活，位于 RuntimeServices 生命周期内。
#[derive(Clone, Default)]
pub struct RunRegistry {
    inner: Arc<Mutex<HashMap<String, RunRecord>>>,
}

impl RunRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一条运行；同 run_id 重复注册忽略。
    pub fn register(&self, id: RunId, kind: RunKind) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .entry(id.run_id.clone())
            .or_insert_with(|| RunRecord::new(id, kind));
    }

    /// 仅当 owner 匹配时返回记录的可变引用，防止跨 session 控制。
    pub fn with_record<R>(
        &self,
        run_id: &str,
        owner: &RunId,
        f: impl FnOnce(&RunRecord) -> R,
    ) -> Option<R> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let record = inner.get(run_id)?;
        if !record.id.same_owner(owner) {
            return None;
        }
        Some(f(record))
    }

    fn mutate(&self, run_id: &str, owner: &RunId, f: impl FnOnce(&mut RunRecord) -> bool) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match inner.get_mut(run_id) {
            Some(record) if record.id.same_owner(owner) => f(record),
            _ => false,
        }
    }

    /// 请求停止：只在未请求过时写入，不重复消耗信号预算。
    /// 返回 true 表示本次调用真的产生了状态变化。
    pub fn request_stop(&self, run_id: &str, owner: &RunId) -> bool {
        self.mutate(run_id, owner, |record| {
            if record.control.stop_requested() {
                return false;
            }
            record.request_stop();
            true
        })
    }

    /// 记录已发信号（协作取消 / TERM / KILL）。
    pub fn signal(&self, run_id: &str, owner: &RunId, signal: StopSignal) -> bool {
        self.mutate(run_id, owner, |record| {
            record.signal(signal);
            true
        })
    }

    /// 确认退出，写入真实退出码。
    pub fn confirm_stopped(&self, run_id: &str, owner: &RunId, exit_code: Option<i32>) -> bool {
        self.mutate(run_id, owner, |record| {
            record.confirm_stopped(exit_code);
            true
        })
    }

    /// 远端结果未知：不宣称停止，留给确定性策略处理。
    pub fn mark_remote_unknown(&self, run_id: &str, owner: &RunId) -> bool {
        self.mutate(run_id, owner, |record| {
            record.mark_remote_unknown();
            true
        })
    }

    /// 子运行 id 列表（用于停止传播）。
    pub fn children_of(&self, parent_run_id: &str) -> Vec<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .values()
            .filter(|record| record.id.parent_run_id.as_deref() == Some(parent_run_id))
            .map(|record| record.id.run_id.clone())
            .collect()
    }

    /// 移除已确认停止的记录（清理）；未确认的不能静默移除。
    pub fn cleanup(&self, run_id: &str, owner: &RunId) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match inner.get(run_id) {
            Some(record)
                if record.control.is_confirmed_stopped() && record.id.same_owner(owner) =>
            {
                inner.remove(run_id).is_some()
            }
            _ => false,
        }
    }

    /// 正常完成时移除记录；与 cleanup 不同，不要求已进入停止终态。
    pub fn forget(&self, run_id: &str, owner: &RunId) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match inner.get(run_id) {
            Some(record) if record.id.same_owner(owner) => inner.remove(run_id).is_some(),
            _ => false,
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 确定性控制能力声明。动作是否可执行由 adapter 提供，不因模型自称支持而成立。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunCapabilities {
    pub managed_background: bool,
    pub cooperative_cancel: bool,
    pub process_signal: bool,
    pub confirm_stopped: bool,
}

impl RunCapabilities {
    /// 普通本地进程：可后台、可发信号、可确认退出。
    pub fn local_process() -> Self {
        Self {
            managed_background: true,
            cooperative_cancel: true,
            process_signal: true,
            confirm_stopped: true,
        }
    }

    /// 普通工具（无控制句柄）：全部不支持，只能观察。
    pub fn plain_tool() -> Self {
        Self::default()
    }

    /// 校验动作是否允许；不支持的动作返回 false，绝不降级成另一种动作。
    pub fn supports(&self, action: ControlAction) -> bool {
        match action {
            ControlAction::Background => self.managed_background,
            ControlAction::CooperativeCancel => self.cooperative_cancel,
            ControlAction::Term | ControlAction::Kill => self.process_signal,
            ControlAction::ConfirmStopped => self.confirm_stopped,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlAction {
    Background,
    CooperativeCancel,
    Term,
    Kill,
    ConfirmStopped,
}

/// 停止宽限期；与 KillShell 的现有语义保持一致。
pub const KILL_GRACE: Duration = Duration::from_secs(2);

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(id: &str) -> RunId {
        RunId::root(id, "session-1", "agent-1", Some(format!("tool-{id}")))
    }

    #[test]
    fn run_id_child_keeps_owner_and_binds_parent() {
        let root = owner("root");
        let child = root.child("child", Some("tool-child".into()));
        assert_eq!(child.parent_run_id.as_deref(), Some("root"));
        assert!(root.same_owner(&child));
        assert_eq!(
            child.originating_tool_call_id.as_deref(),
            Some("tool-child")
        );

        let different = RunId::root("other", "session-2", "agent-1", None);
        assert!(!root.same_owner(&different));
    }

    #[test]
    fn stop_request_and_confirmed_stop_are_distinct_facts() {
        let mut record = RunRecord::new(owner("r"), RunKind::Bash);
        assert!(!record.control.stop_requested());
        assert!(!record.control.is_confirmed_stopped());

        record.request_stop();
        assert!(record.control.stop_requested());
        assert!(!record.control.is_confirmed_stopped());

        record.signal(StopSignal::Term);
        assert!(!record.control.is_confirmed_stopped());

        record.confirm_stopped(Some(0));
        assert!(record.control.is_confirmed_stopped());
        assert_eq!(
            record.control,
            ControlState::ConfirmedStopped {
                stopped_ms: record.control.clone().confirmed_ms(),
                exit_code: Some(0),
            }
        );
    }

    #[test]
    fn remote_unknown_is_not_stopped() {
        let mut record = RunRecord::new(owner("r"), RunKind::Mcp);
        record.mark_remote_unknown();
        assert!(!record.control.is_confirmed_stopped());
        assert!(!record.control.stop_requested());
    }

    #[test]
    fn registry_is_owner_scoped_and_dedups_stop() {
        let registry = RunRegistry::new();
        let id = owner("r");
        registry.register(id.clone(), RunKind::Bash);

        let stranger = RunId::root("r", "session-2", "agent-1", None);
        assert!(registry.with_record("r", &stranger, |_| ()).is_none());
        assert!(registry.with_record("r", &id, |_| ()).is_some());

        assert!(registry.request_stop("r", &id));
        // 重复请求不覆盖首次时间，也不重复消耗预算。
        assert!(!registry.request_stop("r", &id));
        assert!(!registry.request_stop("r", &stranger));
        assert!(registry.signal("r", &id, StopSignal::Kill));
        assert!(!registry.signal("r", &stranger, StopSignal::Kill));
        assert!(registry.confirm_stopped("r", &id, Some(-1)));
        assert!(registry.cleanup("r", &id));
        assert!(registry.is_empty());
    }

    #[test]
    fn cleanup_refuses_unconfirmed_runs() {
        let registry = RunRegistry::new();
        let id = owner("r");
        registry.register(id.clone(), RunKind::Bash);
        assert!(!registry.cleanup("r", &id));
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn children_follow_parent_and_capabilities_gate_actions() {
        let registry = RunRegistry::new();
        let parent = owner("parent");
        registry.register(parent.clone(), RunKind::Bash);
        let child = parent.child("child", None);
        registry.register(child, RunKind::Bash);
        assert_eq!(registry.children_of("parent"), vec!["child".to_string()]);

        let local = RunCapabilities::local_process();
        assert!(local.supports(ControlAction::Background));
        assert!(local.supports(ControlAction::Kill));
        let plain = RunCapabilities::plain_tool();
        assert!(!plain.supports(ControlAction::Background));
        assert!(!plain.supports(ControlAction::Kill));
    }

    impl ControlState {
        fn confirmed_ms(&self) -> u64 {
            match self {
                Self::ConfirmedStopped { stopped_ms, .. } => *stopped_ms,
                _ => 0,
            }
        }
    }
}

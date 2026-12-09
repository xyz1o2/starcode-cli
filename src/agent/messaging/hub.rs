//! AgentRouter Hub：进程内 agent 间互通的寻址与邮箱（Phase 1 核心）。
//!
//! 对标 Claude Code 的 teammateMailbox + SendMessageTool：
//! - 每个身份（lead / 后台 worker / fork）一个 mailbox；
//! - `deliver` 三路寻址：name、agent_id、`"*"` 广播；
//! - 无死信：目标未注册时返回 [`DeliveryError::UnknownTarget`]，绝不静默成功。
//!
//! 消费侧（agent_loop 每轮 turn 开头 drain → user-role XML 注入）见
//! `docs/agent-messaging-design.zh-CN.md` §4/§5。接线状态同文档 §6。

use futures::FutureExt;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::Mutex;

/// 单个 mailbox 的消息上限（对齐 swarm/mailbox.rs 的 MAX_RETAINED_MESSAGES 缩水版：
/// 进程内互通不需要 1000 条，顶住一篇长对话的开销即可）。
const MAX_MAILBOX_MESSAGES: usize = 64;

/// lead（主 agent）的固定身份键。
pub const LEAD_IDENTITY: &str = "lead";

// ── AgentMessage ─────────────────────────────────────────────────────────

/// 消息类型（与 `core::swarm::mailbox::MessageType` 对齐的子集：
/// v1 只接线“互通”需要的四个，其余等 swarm 工作流起来再扩）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubMessageType {
    PlainText,
    TaskAssignment,
    PlanApprovalRequest,
    PermissionRequest,
}

impl Default for HubMessageType {
    fn default() -> Self {
        Self::PlainText
    }
}

impl HubMessageType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PlainText => "plain_text",
            Self::TaskAssignment => "task_assignment",
            Self::PlanApprovalRequest => "plan_approval_request",
            Self::PermissionRequest => "permission_request",
        }
    }
}

/// 一条 agent → agent 的消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMessage {
    pub id: String,
    /// 发送者身份（worker name / agent_id / "lead"）
    pub from: String,
    /// 接收者身份（广播时与 mailbox 键一致）
    pub to: String,
    #[serde(default)]
    pub message_type: HubMessageType,
    pub content: String,
    /// UI 短摘要（对标 SendMessage 的 REQUIRED summary）
    pub summary: String,
    pub timestamp_ms: u128,
}

impl AgentMessage {
    pub fn new(
        from: impl Into<String>,
        content: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
            from: from.into(),
            to: String::new(),
            message_type: HubMessageType::PlainText,
            content: content.into(),
            summary: summary.into(),
            timestamp_ms: now_ms(),
        }
    }

    /// 序列化为 user-role 注入用的 XML（对标 `<task-notification>` 风格）。
    pub fn to_xml(&self) -> String {
        format!(
            "<agent-message from=\"{}\" to=\"{}\" type=\"{}\" summary=\"{}\" id=\"{}\">\n{}\n</agent-message>",
            self.from, self.to, self.message_type.as_str(), self.summary, self.id, self.content
        )
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

// ── 注册表 ───────────────────────────────────────────────────────────────

/// 一个已注册 agent 的寻址信息。
#[derive(Debug, Clone)]
pub struct AgentEntry {
    /// 稳定 ID（如 "agent-a1b2c3"）
    pub agent_id: String,
    /// 可读名（可为空；fork 是 "fork-xxxx"，coordinator worker 可空）
    pub name: Option<String>,
    pub status: AgentStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentStatus {
    Running,
    Completed,
}

/// 投递结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// 单播送达
    Delivered {
        message_id: String,
        mailbox_key: String,
    },
    /// 广播送达（返回收到消息的 agent 数与身份键列表）
    Broadcast { delivered_to: Vec<String> },
    /// 无此目标 —— 显式失败，绝不写死信
    UnknownTarget { to: String },
    /// 目标已停止接收或邮箱已满；本地明确拒绝，不转发到其他会话。
    Rejected { to: String, reason: String },
}

// ── AgentRouter ──────────────────────────────────────────────────────────

/// 进程级路由/邮箱管理器。外层套 `Arc<Mutex<>>` 使用
/// （与 `NotificationQueue` 的接线方式一致）。
#[derive(Default)]
pub struct AgentRouter {
    /// agent_id / name → 身份键（身份键 = name 优先，否则 agent_id）
    aliases: HashMap<String, String>,
    /// 身份键 → 注册信息
    entries: HashMap<String, AgentEntry>,
    /// 身份键 → mailbox
    mailboxes: HashMap<String, VecDeque<AgentMessage>>,
    /// UI 在初始化时接入；所有真实投递入口共用这一到信信号。
    wakeup: Option<MailWakeupSignal>,
    /// 与实际循环共用取消标志，停止请求一旦提交就拒绝新邮件。
    stop_flags: HashMap<String, Arc<std::sync::atomic::AtomicBool>>,
}

impl AgentRouter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 取得 UI 与实际投递共用的信号；listener 关闭也不影响进程内消息唤醒。
    pub fn wakeup_signal(&mut self) -> MailWakeupSignal {
        let signal = self
            .wakeup
            .get_or_insert_with(MailWakeupSignal::new)
            .clone();
        if self.pending_count(LEAD_IDENTITY) > 0 {
            signal.notify_mail();
        }
        signal
    }

    /// 注册一个 agent。`name` 非空时 name 与 agent_id 都解析到同一身份键。
    /// lead 用 `register_entry(LEAD_IDENTITY, …)` 直接以 "lead" 作键注册即可。
    pub fn register_entry(
        &mut self,
        identity: impl Into<String>,
        agent_id: impl Into<String>,
        name: Option<String>,
    ) {
        let identity = identity.into();
        let agent_id = agent_id.into();
        // 同名新任务接管身份时移除旧 ID，避免旧任务收尾注销新任务。
        self.aliases.retain(|_, target| target != &identity);
        self.aliases.insert(agent_id.clone(), identity.clone());
        if let Some(n) = name
            .as_ref()
            .filter(|n| !n.trim().is_empty() && n.as_str() != agent_id)
        {
            self.aliases.insert(n.clone(), identity.clone());
        }
        // 同名任务重新注册是新的运行生命周期，不能继承旧任务的终态。
        let status = AgentStatus::Running;
        self.entries.insert(
            identity.clone(),
            AgentEntry {
                agent_id,
                name,
                status,
            },
        );
        self.mailboxes.entry(identity).or_default();
    }

    /// 注销（终态后调用；mailbox 保留，让迟到消息落进可见的空箱而不是复活一个幽灵）。
    pub fn unregister(&mut self, agent_id: &str) {
        if let Some(identity) = self.aliases.get(agent_id).cloned() {
            if let Some(entry) = self.entries.get_mut(&identity) {
                entry.status = AgentStatus::Completed;
            }
            self.aliases.retain(|_, v| v != &identity);
        }
    }

    /// 绑定同一个运行实例的取消标志，不另起停止机制。
    pub fn bind_stop_flag(&mut self, identity: &str, flag: Arc<std::sync::atomic::AtomicBool>) {
        self.stop_flags.insert(identity.to_owned(), flag);
    }

    /// 完成前在同一把路由锁下检查邮箱并关闭寻址，消除最后一次检查后的投递窗口。
    pub fn close_if_idle(&mut self, identity: &str) -> bool {
        if self.pending_count(identity) > 0 {
            return false;
        }
        if identity != LEAD_IDENTITY {
            self.close_mailbox(identity);
        }
        true
    }

    /// 无论成功、失败或取消，都关闭本次子任务的接收入口。
    pub fn close_mailbox(&mut self, identity: &str) {
        if let Some(entry) = self.entries.get_mut(identity) {
            entry.status = AgentStatus::Completed;
        }
        self.aliases.retain(|_, target| target != identity);
        self.stop_flags.remove(identity);
    }

    fn rejection_reason(&self, identity: &str) -> Option<String> {
        if self
            .stop_flags
            .get(identity)
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        {
            Some(crate::core::i18n::t1("agent.mail.stopping"))
        } else if self.pending_count(identity) >= MAX_MAILBOX_MESSAGES {
            Some(crate::core::i18n::t1("agent.mail.full"))
        } else {
            None
        }
    }

    /// 解析寻址串（name / agent_id / "lead"）→ 身份键。
    pub fn resolve(&self, to: &str) -> Option<String> {
        self.aliases.get(to).cloned()
    }

    /// 已注册身份键列表（broadcast 用）。
    pub fn registered_identities(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.status == AgentStatus::Running)
            .map(|(identity, _)| identity.clone())
            .collect()
    }

    /// 列出所有已注册的可读名（供 SendMessage 构建错误提示 / UI 展示）。
    pub fn registered_names(&self) -> Vec<String> {
        self.entries
            .values()
            .filter(|entry| entry.status == AgentStatus::Running)
            .filter_map(|e| e.name.clone())
            .filter(|n| !n.is_empty())
            .collect()
    }

    /// 全部注册项的 (身份键, AgentEntry) 列表（team 快照用）。
    pub fn registered_entries(&self) -> Vec<(String, AgentEntry)> {
        self.entries
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// 可被**外部**寻址的目标全集（发现信标名册 / 跨机 `name@peer` 路由用）。
    ///
    /// 与 `registered_names()` 的差别：这里同时给出身份键与全部别名（agent_id、
    /// name），因为远端发来的 `to` 走的是 `resolve` 的别名表 —— 只报 name 会让
    /// 远端按 agent_id 寻址时落进 UnknownTarget。输出稳定排序，便于信标比对。
    pub fn addressable_targets(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.status == AgentStatus::Running)
            .map(|(identity, _)| identity.clone())
            .collect();
        for (alias, target) in &self.aliases {
            if self
                .entries
                .get(target)
                .is_some_and(|entry| entry.status == AgentStatus::Running)
            {
                out.push(alias.clone());
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// 投递一条消息。`from_identity` 用于广播时排除发送者自己。
    pub fn deliver(
        &mut self,
        mut message: AgentMessage,
        to: &str,
        from_identity: &str,
    ) -> Delivery {
        // 广播
        if to == "*" {
            let mut delivered_to = Vec::new();
            let identities = self.registered_identities();
            for identity in &identities {
                if identity == from_identity || self.rejection_reason(identity).is_some() {
                    continue;
                }
                let mut m = message.clone();
                m.to = identity.clone();
                self.push(identity.clone(), m);
                delivered_to.push(identity.clone());
            }
            return Delivery::Broadcast { delivered_to };
        }

        // 单播
        let Some(identity) = self.resolve(to) else {
            return Delivery::UnknownTarget { to: to.to_string() };
        };
        if let Some(reason) = self.rejection_reason(&identity) {
            return Delivery::Rejected {
                to: to.to_owned(),
                reason: reason.to_owned(),
            };
        }
        message.to = identity.clone();
        let message_id = message.id.clone();
        self.push(identity.clone(), message);
        Delivery::Delivered {
            message_id,
            mailbox_key: identity,
        }
    }

    /// 排出某身份的所有待处理消息（读后即清，与 NotificationQueue.drain 语义一致）。
    pub fn drain(&mut self, identity: &str) -> Vec<AgentMessage> {
        if identity == LEAD_IDENTITY {
            if let Some(signal) = &self.wakeup {
                signal.clear();
            }
        }
        self.mailboxes
            .get_mut(identity)
            .map(|mailbox| std::mem::take(mailbox).into())
            .unwrap_or_default()
    }

    /// 某身份的未读数（UI 徽标 / 测试用）。
    pub fn pending_count(&self, identity: &str) -> usize {
        self.mailboxes.get(identity).map(|m| m.len()).unwrap_or(0)
    }

    fn push(&mut self, identity: String, message: AgentMessage) {
        if identity == LEAD_IDENTITY {
            if let Some(signal) = &self.wakeup {
                signal.notify_mail();
            }
        }
        let mailbox = self.mailboxes.entry(identity).or_default();
        mailbox.push_back(message);
    }
}

/// 线程安全句柄（接线时挂到 RuntimeServices / SendMessage 工具 / agent_loop）。
pub type SharedAgentRouter = Arc<Mutex<AgentRouter>>;

/// hub 的到信唤醒信号（IdleNotification 联动，设计文档 §6 Phase 6）。
///
/// 背景：`agent_loop` 只在 turn 开头 drain mailbox —— lead 正**空闲**时，
/// worker / 远端进程发来的消息要等到下一次用户输入才会被消费。这个信号让
/// UI 事件循环（或外部 harness 的轮询层）在空收到信时主动唤醒 agent。
///
/// 用法：`notify` 由 [`AgentMailbox::deliver_unwrapped`]（及进程内一切
/// `router.lock().deliver(...)` 的封装路径）触发；消费方 `notified().await`。
/// 语义对齐 tokio `Notify`：多次投递只留一次唤醒 —— 消费方醒来后应该
/// `pending_count` 实查，而不是假设有一条。
#[derive(Clone, Default)]
pub struct MailWakeupSignal {
    inner: Arc<tokio::sync::Notify>,
}

impl MailWakeupSignal {
    pub fn new() -> Self {
        Self::default()
    }

    /// 有信落入寄存时触发。
    pub fn notify_mail(&self) {
        // UI 以 tick 轮询，投递时通常没有 waiter，必须保留一次待消费许可。
        self.inner.notify_one();
    }

    /// 消费完邮箱后清掉已经保留的唤醒许可，避免下一轮空转。
    pub fn clear(&self) {
        let _ = self.inner.notified().now_or_never();
    }

    /// 等下一次到信。
    pub async fn wait_mail(&self) {
        self.inner.notified().await;
    }
}

/// hub + 唤醒信号的成对封装：`AgentMessage` 投递方（SendMessage 工具、
/// RemoteBridge 入站）走它的 `deliver`，投进裸 router 之后顺手 notify。
#[derive(Clone)]
pub struct AgentMailbox {
    pub router: SharedAgentRouter,
    pub wakeup: MailWakeupSignal,
}

impl AgentMailbox {
    pub fn new() -> Self {
        Self {
            router: new_shared_router(),
            wakeup: MailWakeupSignal::new(),
        }
    }

    pub fn from_router(router: SharedAgentRouter) -> Self {
        Self {
            router,
            wakeup: MailWakeupSignal::new(),
        }
    }

    /// 投递并按需唤醒（目标/广播含 lead 时）。
    pub async fn deliver(&self, msg: AgentMessage, to: &str, from: &str) -> Delivery {
        let delivery = self.router.lock().await.deliver(msg, to, from);
        // 只有投给 lead 才需要唤醒 UI —— worker 在自己的 turn 循环里，
        // 活跃时 turn 开头就会 drain；空闲 worker 的消费由后续阶段接。
        let should_wake = matches!(
            delivery,
            Delivery::Delivered { ref mailbox_key, .. }
                if mailbox_key == LEAD_IDENTITY
        ) || matches!(delivery, Delivery::Broadcast { .. });
        if should_wake {
            self.wakeup.notify_mail();
        }
        delivery
    }
}

impl Default for AgentMailbox {
    fn default() -> Self {
        Self::new()
    }
}

pub fn new_shared_router() -> SharedAgentRouter {
    Arc::new(Mutex::new(AgentRouter::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicast_by_name_and_agent_id_reach_the_same_mailbox() {
        let mut router = AgentRouter::new();
        router.register_entry("researcher", "agent-aaa111", Some("researcher".to_string()));

        let msg = AgentMessage::new(LEAD_IDENTITY, "换用 tokio::spawn", "调度建议");
        assert!(matches!(
            router.deliver(msg.clone(), "researcher", LEAD_IDENTITY),
            Delivery::Delivered { .. }
        ));
        assert!(matches!(
            router.deliver(msg, "agent-aaa111", LEAD_IDENTITY),
            Delivery::Delivered { .. }
        ));
        assert_eq!(router.pending_count("researcher"), 2);

        let drained = router.drain("researcher");
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].from, LEAD_IDENTITY);
        assert_eq!(router.pending_count("researcher"), 0);
    }

    #[test]
    fn unknown_target_is_explicit_not_a_dead_letter() {
        let mut router = AgentRouter::new();
        let msg = AgentMessage::new(LEAD_IDENTITY, "在吗", "寻呼");
        assert_eq!(
            router.deliver(msg, "ghost", LEAD_IDENTITY),
            Delivery::UnknownTarget {
                to: "ghost".to_string()
            }
        );
    }

    #[test]
    fn broadcast_reaches_registered_agents_but_not_sender() {
        let mut router = AgentRouter::new();
        router.register_entry(
            LEAD_IDENTITY,
            "lead-session",
            Some(LEAD_IDENTITY.to_string()),
        );
        router.register_entry("w1", "agent-111111", Some("w1".to_string()));
        router.register_entry("w2", "agent-222222", Some("w2".to_string()));

        let msg = AgentMessage::new("w1", "我这边完成了", "w1 完成");
        match router.deliver(msg, "*", "w1") {
            Delivery::Broadcast { delivered_to } => {
                // registry 是 HashMap，广播顺序不保证 —— 断集合不断序。
                let mut got = delivered_to.clone();
                got.sort();
                assert_eq!(got, vec![LEAD_IDENTITY.to_string(), "w2".to_string()]);
            }
            other => panic!("expected broadcast, got {:?}", other),
        }
        assert_eq!(router.pending_count("w1"), 0); // 不回环发给自己
        assert_eq!(router.pending_count("w2"), 1);
        assert_eq!(router.pending_count(LEAD_IDENTITY), 1);
    }

    #[test]
    fn unregister_marks_completed_but_keeps_mailbox() {
        let mut router = AgentRouter::new();
        router.register_entry("w1", "agent-111111", Some("w1".to_string()));
        router.deliver(
            AgentMessage::new(LEAD_IDENTITY, "迟到的消息", "补发"),
            "w1",
            LEAD_IDENTITY,
        );

        router.unregister("agent-111111");
        // 旧 agent_id 不再解析
        assert_eq!(
            router.deliver(
                AgentMessage::new(LEAD_IDENTITY, "再发", "重试"),
                "agent-111111",
                LEAD_IDENTITY
            ),
            Delivery::UnknownTarget {
                to: "agent-111111".to_string()
            }
        );
        // 已投递的消息仍在箱内，drain 不丢
        assert_eq!(router.pending_count("w1"), 1);
    }

    #[test]
    fn completed_agents_do_not_receive_broadcasts_and_reused_names_start_running() {
        let mut router = AgentRouter::new();
        router.register_entry("worker", "old-id", Some("worker".into()));
        router.unregister("old-id");
        assert!(router.registered_names().is_empty());
        assert_eq!(
            router.deliver(
                AgentMessage::new("lead", "update", "broadcast"),
                "*",
                "lead",
            ),
            Delivery::Broadcast {
                delivered_to: vec![]
            }
        );
        assert_eq!(router.pending_count("worker"), 0);
        router.register_entry("worker", "new-id", Some("worker".into()));
        // 旧任务迟到的终态不能注销重用同名的新任务。
        router.unregister("old-id");
        assert_eq!(router.resolve("new-id").as_deref(), Some("worker"));
        assert!(router.registered_identities().contains(&"worker".into()));
        assert_eq!(
            router.registered_entries()[0].1.status,
            AgentStatus::Running
        );
    }

    #[test]
    fn overlapping_names_keep_task_mailboxes_and_cleanup_independent() {
        let mut router = AgentRouter::new();
        router.register_entry("id-1", "id-1", Some("worker".into()));
        router.register_entry("id-2", "id-2", Some("worker".into()));
        router.deliver(AgentMessage::new("lead", "first", "update"), "id-1", "lead");
        router.deliver(
            AgentMessage::new("lead", "latest", "update"),
            "worker",
            "lead",
        );
        assert_eq!(router.drain("id-1")[0].content, "first");
        assert_eq!(router.drain("id-2")[0].content, "latest");
        router.unregister("id-1");
        assert_eq!(router.resolve("worker").as_deref(), Some("id-2"));
        assert_eq!(router.resolve("id-2").as_deref(), Some("id-2"));
    }

    #[test]
    fn mailbox_cap_rejects_new_messages_without_discarding_unread_mail() {
        let mut router = AgentRouter::new();
        router.register_entry("w1", "agent-111111", Some("w1".to_string()));
        for i in 0..MAX_MAILBOX_MESSAGES {
            assert!(matches!(
                router.deliver(
                    AgentMessage::new(LEAD_IDENTITY, format!("m{i}"), "update"),
                    "w1",
                    LEAD_IDENTITY,
                ),
                Delivery::Delivered { .. }
            ));
        }
        assert!(matches!(
            router.deliver(
                AgentMessage::new(LEAD_IDENTITY, "overflow", "update"),
                "w1",
                LEAD_IDENTITY,
            ),
            Delivery::Rejected { .. }
        ));
        assert_eq!(router.pending_count("w1"), MAX_MAILBOX_MESSAGES);
        assert_eq!(router.drain("w1").first().unwrap().content, "m0");
    }

    #[test]
    fn stopping_and_atomic_close_never_accept_unconsumable_mail() {
        let mut router = AgentRouter::new();
        router.register_entry("worker", "worker", None);
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        router.bind_stop_flag("worker", flag.clone());
        assert!(matches!(
            router.deliver(
                AgentMessage::new("lead", "update", "update"),
                "worker",
                "lead"
            ),
            Delivery::Delivered { .. }
        ));
        assert!(!router.close_if_idle("worker"));
        assert_eq!(router.drain("worker").len(), 1);
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            router.deliver(
                AgentMessage::new("lead", "late", "update"),
                "worker",
                "lead"
            ),
            Delivery::Rejected { .. }
        ));
        assert!(router.close_if_idle("worker"));
        assert!(matches!(
            router.deliver(
                AgentMessage::new("lead", "ended", "update"),
                "worker",
                "lead"
            ),
            Delivery::UnknownTarget { .. }
        ));
    }

    #[tokio::test]
    async fn real_router_delivery_retains_idle_wakeup_and_drain_clears_it() {
        use futures::FutureExt;
        let mut router = AgentRouter::new();
        router.register_entry(LEAD_IDENTITY, "lead-session", Some(LEAD_IDENTITY.into()));
        let signal = router.wakeup_signal();
        router.deliver(
            AgentMessage::new("worker", "answer", "report"),
            LEAD_IDENTITY,
            "worker",
        );
        assert!(signal.wait_mail().now_or_never().is_some());
        assert!(signal.wait_mail().now_or_never().is_none());
        router.deliver(
            AgentMessage::new("worker", "next", "report"),
            LEAD_IDENTITY,
            "worker",
        );
        assert_eq!(router.drain(LEAD_IDENTITY).len(), 2);
        assert!(signal.wait_mail().now_or_never().is_none());
        assert!(router.close_if_idle(LEAD_IDENTITY));
        assert!(router.resolve(LEAD_IDENTITY).is_some());
    }

    #[test]
    fn message_xml_has_task_notification_style() {
        let msg = AgentMessage::new("researcher", "正文", "摘要");
        let xml = msg.to_xml();
        assert!(xml.starts_with("<agent-message from=\"researcher\""));
        assert!(xml.contains("type=\"plain_text\""));
        assert!(xml.ends_with("</agent-message>"));
    }

    /// Phase 6 IdleNotification 联动：投给 lead / 广播触发唤醒信号，
    /// 投给普通 worker 不触发（worker 在自己的 turn 循环里，活跃时
    /// turn 开头自然 drain；空闲 worker 的唤醒是后续阶段的事）。
    #[tokio::test]
    async fn mailbox_wakeup_fires_for_lead_and_broadcast_only() {
        let mailbox = AgentMailbox::new();
        mailbox.router.lock().await.register_entry(
            LEAD_IDENTITY,
            "lead-s",
            Some(LEAD_IDENTITY.to_string()),
        );
        mailbox
            .router
            .lock()
            .await
            .register_entry("w1", "agent-111", Some("w1".to_string()));

        // 投给 w1 → 不唤醒
        let msg = AgentMessage::new(LEAD_IDENTITY, "给 worker 的活", "派工");
        mailbox.deliver(msg, "w1", LEAD_IDENTITY).await;
        let woke = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            mailbox.wakeup.wait_mail(),
        )
        .await;
        assert!(woke.is_err(), "投给普通 worker 不该触发 lead 的唤醒信号");

        // 投给 lead → 唤醒。先订阅再投递（Notify 的 notified() 若在 notify_waiters
        // 之后才挂靠会错过上一次通知），等待带超时防挂死。
        let waiter = mailbox.wakeup.clone();
        let waiter_task = tokio::spawn(async move {
            let _guard = waiter.inner.notified();
            _guard.await
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let msg = AgentMessage::new("w1", "worker 回话", "汇报");
        mailbox.deliver(msg, LEAD_IDENTITY, "w1").await;
        let woke = tokio::time::timeout(std::time::Duration::from_millis(500), waiter_task).await;
        assert!(woke.is_ok(), "投给 lead 必须触发唤醒信号");
        mailbox.router.lock().await.drain(LEAD_IDENTITY);
        assert_eq!(mailbox.router.lock().await.pending_count(LEAD_IDENTITY), 0);
    }
}

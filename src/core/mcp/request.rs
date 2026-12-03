//! MCP 请求控制链路：显式 request id、独立取消发送、迟到结果隔离。
//!
//! 本模块不承诺"取消等于远端停止"：协议取消成功只表示已经发出
//! `notifications/cancelled`，远端是否真正停止必须通过执行状态另行确认。

use crate::core::mcp::transport::Transport;
use crate::core::mcp::types::{McpError, McpJsonRpcError};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockWriteGuard};
use tokio::sync::{oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::{timeout, Duration};

pub type RequestId = u64;

const DEFAULT_CANCEL_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const CANCELLATION_METHOD: &str = "notifications/cancelled";

/// 取消能力来自 initialize 结果；显式关闭或无法协商时都不能静默当作支持。
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancellationSupport {
    Supported = 0,
    Unsupported = 1,
    Unknown = 2,
}

impl CancellationSupport {
    /// 从 initialize 响应解析取消能力。
    ///
    /// 服务端显式声明 `cancellation.supported = false` 或 tasks 取消关闭时返回
    /// `Unsupported`；只完成协议版本协商但没有更细声明时按基础协议取消支持处理；
    /// 完全没有协商信息时返回 `Unknown`，调用方仍须按不支持处理。
    pub fn from_initialize_result(result: &Value) -> Self {
        let Some(capabilities) = result.get("capabilities") else {
            return Self::Unknown;
        };

        if let Some(flag) = capabilities.get("cancellation") {
            match flag {
                Value::Bool(true) => return Self::Supported,
                Value::Bool(false) => return Self::Unsupported,
                Value::Object(map) => {
                    if let Some(supported) = map.get("supported") {
                        match supported.as_bool() {
                            Some(true) => return Self::Supported,
                            Some(false) => return Self::Unsupported,
                            None => {}
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some(tasks) = capabilities.get("tasks") {
            if tasks.get("cancellation").and_then(Value::as_bool) == Some(false) {
                return Self::Unsupported;
            }
            if let Some(requests) = tasks.get("requests") {
                if requests.get("cancellation").and_then(Value::as_bool) == Some(false) {
                    return Self::Unsupported;
                }
            }
        }

        if result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .is_some()
        {
            return Self::Supported;
        }

        Self::Unknown
    }

    pub fn allows_cancel(self) -> bool {
        matches!(self, Self::Supported)
    }
}

/// 远端结果的可知部分。协议取消后仍默认 `Unknown`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteOutcome {
    Unknown,
    Completed,
    Failed(String),
}

/// 单个请求的生命周期状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestStatus {
    InFlight,
    CancelSending,
    /// 协议取消已发出；`remote` 说明远端最终结果是否已知。
    ProtocolCancelled {
        remote: RemoteOutcome,
    },
    /// 尝试取消但协议或能力不支持；原请求仍在继续。
    Unsupported,
    Completed,
    Failed(String),
    Unavailable {
        remote: RemoteOutcome,
        reason: String,
    },
}

/// 取消调用方的返回语义。绝不把"已发出取消"伪装成"远端已停止"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    Sent {
        id: RequestId,
        status: RequestStatus,
    },
    Unsupported {
        id: RequestId,
    },
    AlreadyCompleted {
        id: RequestId,
    },
    NotFound {
        id: RequestId,
    },
    Unavailable {
        id: RequestId,
        reason: String,
    },
}

/// 列表变更等通知的共享标记，由响应读取任务写入，调用方取走后清零。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NotificationFlags {
    pub tool_list_changed: bool,
    pub resource_list_changed: bool,
    pub prompt_list_changed: bool,
}

#[derive(Debug, Default)]
pub struct NotificationState {
    tool: AtomicBool,
    resource: AtomicBool,
    prompt: AtomicBool,
}

impl NotificationState {
    pub fn observe(&self, message: &Value) {
        if message.get("id").is_some() {
            return;
        }
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return;
        };
        let normalized = method.to_lowercase();
        if normalized.contains("tools")
            && normalized.contains("list")
            && normalized.contains("changed")
        {
            self.tool.store(true, Ordering::SeqCst);
        }
        if normalized.contains("resources")
            && normalized.contains("list")
            && normalized.contains("changed")
        {
            self.resource.store(true, Ordering::SeqCst);
        }
        if normalized.contains("prompts")
            && normalized.contains("list")
            && normalized.contains("changed")
        {
            self.prompt.store(true, Ordering::SeqCst);
        }
        if method == "notifications/message" {
            if let Some(params) = message.get("params") {
                let level = params
                    .get("level")
                    .and_then(Value::as_str)
                    .unwrap_or("info");
                let data = params.get("data");
                let logger = params
                    .get("logger")
                    .and_then(Value::as_str)
                    .unwrap_or("mcp");
                crate::utils::logging::append_debug_log_line(&format!(
                    "[MCP:{}:{}] {:?}",
                    logger, level, data
                ));
            }
        }
    }

    pub fn take(&self) -> NotificationFlags {
        NotificationFlags {
            tool_list_changed: self.tool.swap(false, Ordering::SeqCst),
            resource_list_changed: self.resource.swap(false, Ordering::SeqCst),
            prompt_list_changed: self.prompt.swap(false, Ordering::SeqCst),
        }
    }
}

struct PendingRequest {
    respond: oneshot::Sender<Result<Value, McpError>>,
    status: watch::Sender<RequestStatus>,
}

#[derive(Default)]
struct RequestRegistry {
    pending: Mutex<HashMap<RequestId, PendingRequest>>,
    status: RwLock<HashMap<RequestId, RequestStatus>>,
    late_responses: AtomicUsize,
    notifications: Arc<NotificationState>,
}

impl RequestRegistry {
    fn new(notifications: Arc<NotificationState>) -> Self {
        Self {
            notifications,
            ..Self::default()
        }
    }

    fn pending(&self) -> MutexGuard<'_, HashMap<RequestId, PendingRequest>> {
        self.pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn status_write(&self) -> RwLockWriteGuard<'_, HashMap<RequestId, RequestStatus>> {
        self.status
            .write()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn insert(
        &self,
        id: RequestId,
        respond: oneshot::Sender<Result<Value, McpError>>,
        status: watch::Sender<RequestStatus>,
    ) {
        self.pending()
            .insert(id, PendingRequest { respond, status });
        self.set_status(id, RequestStatus::InFlight);
    }

    fn claim(&self, id: RequestId) -> Option<PendingRequest> {
        self.pending().remove(&id)
    }

    fn set_status(&self, id: RequestId, status: RequestStatus) {
        self.status_write().insert(id, status);
    }

    fn get_status(&self, id: RequestId) -> Option<RequestStatus> {
        self.status
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(&id)
            .cloned()
    }

    fn mark_unsupported(&self, id: RequestId) {
        if let Some(pending) = self.pending().get(&id) {
            let _ = pending.status.send(RequestStatus::Unsupported);
        }
        self.set_status(id, RequestStatus::Unsupported);
    }

    fn route(&self, message: Value) {
        let Some(id) = message.get("id").and_then(Value::as_u64) else {
            self.notifications.observe(&message);
            return;
        };

        let Some(pending) = self.pending().remove(&id) else {
            // 已取消、已完成或从未注册的 id：只记录事实，绝不再次交付。
            self.record_late(id, &message);
            return;
        };

        let outcome = match message.get("error") {
            Some(error) => Err(Box::new(McpJsonRpcError {
                code: error.get("code").and_then(Value::as_i64),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("未指定的 JSON-RPC 错误")
                    .to_string(),
                data: error.get("data").cloned(),
            }) as McpError),
            None => Ok(message
                .get("result")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}))),
        };

        let status = match &outcome {
            Ok(_) => RequestStatus::Completed,
            Err(error) => RequestStatus::Failed(error.to_string()),
        };
        self.set_status(id, status.clone());
        let _ = pending.status.send(status);
        let _ = pending.respond.send(outcome);
    }

    fn record_late(&self, id: RequestId, message: &Value) {
        self.late_responses.fetch_add(1, Ordering::SeqCst);
        let remote = match message.get("error") {
            Some(error) => RemoteOutcome::Failed(
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("远端返回错误")
                    .to_string(),
            ),
            None => RemoteOutcome::Completed,
        };
        let mut statuses = self.status_write();
        if let Some(RequestStatus::ProtocolCancelled { remote: slot }) = statuses.get_mut(&id) {
            if *slot == RemoteOutcome::Unknown {
                *slot = remote;
            }
        }
    }

    fn fail(&self, id: RequestId, reason: String) {
        let pending = self.pending().remove(&id);
        let status = RequestStatus::Unavailable {
            remote: RemoteOutcome::Unknown,
            reason: reason.clone(),
        };
        self.set_status(id, status.clone());
        if let Some(pending) = pending {
            let _ = pending.status.send(status);
            let _ = pending.respond.send(Err(reason.into()));
        }
    }

    fn fail_all(&self, reason: &str) {
        let ids: Vec<RequestId> = self.pending().keys().copied().collect();
        for id in ids {
            self.fail(id, reason.to_string());
        }
    }

    fn late_responses(&self) -> usize {
        self.late_responses.load(Ordering::SeqCst)
    }
}

/// 调用方持有的请求句柄。`wait` 只能消费一次，迟到结果不会重复交付。
#[derive(Debug)]
pub struct RequestHandle {
    id: RequestId,
    completion: oneshot::Receiver<Result<Value, McpError>>,
    status: watch::Receiver<RequestStatus>,
}

impl RequestHandle {
    pub fn id(&self) -> RequestId {
        self.id
    }

    pub fn status(&self) -> RequestStatus {
        self.status.borrow().clone()
    }

    pub fn subscribe_status(&self) -> watch::Receiver<RequestStatus> {
        self.status.clone()
    }

    pub async fn wait(self) -> Result<Value, McpError> {
        self.completion
            .await
            .unwrap_or_else(|_| Err("请求控制通道已关闭；远端结果未知".into()))
    }
}

/// 一个连接共享一个控制器：单一读取任务负责按 id 路由，发送和取消各自独立 future。
pub struct RequestController {
    transport: Arc<dyn Transport>,
    registry: Arc<RequestRegistry>,
    cancellation_support: Arc<AtomicU8>,
    cancel_timeout: Duration,
    reader: Mutex<Option<JoinHandle<()>>>,
    first_send: Arc<Notify>,
}

impl RequestController {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self::with_cancel_timeout(transport, DEFAULT_CANCEL_SEND_TIMEOUT)
    }

    pub fn with_cancel_timeout(transport: Arc<dyn Transport>, cancel_timeout: Duration) -> Self {
        let notifications = Arc::new(NotificationState::default());
        let registry = Arc::new(RequestRegistry::new(Arc::clone(&notifications)));
        let first_send = Arc::new(Notify::new());

        Self {
            transport,
            registry,
            cancellation_support: Arc::new(AtomicU8::new(CancellationSupport::Unknown as u8)),
            cancel_timeout,
            reader: Mutex::new(None),
            first_send,
        }
    }

    /// 读取任务延迟到第一次注册请求时再启动：调用方需要先 `transport.start()`。
    /// 已结束的读取任务会在下一次请求时重建，避免 once-only 的竞态永久击穿控制器。
    fn ensure_reader(&self) {
        let mut guard = self
            .reader
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if guard.as_ref().map_or(false, |handle| !handle.is_finished()) {
            return;
        }

        let reader_transport = Arc::clone(&self.transport);
        let reader_registry = Arc::clone(&self.registry);
        let reader_first_send = Arc::clone(&self.first_send);
        *guard = Some(tokio::spawn(async move {
            // 第一次真正发送完成前不读取：避免某些传输在“尚未写入”时把空缓冲
            // 报告成关闭，也保证响应到来时读取任务已经在位。
            reader_first_send.notified().await;
            loop {
                match reader_transport.receive().await {
                    Ok(Some(message)) => reader_registry.route(message),
                    Ok(None) => {
                        reader_registry.fail_all("MCP 传输已关闭；远端结果未知");
                        break;
                    }
                    Err(error) => {
                        reader_registry
                            .fail_all(&format!("接收 MCP 响应失败: {}；远端结果未知", error));
                        break;
                    }
                }
            }
        }));
    }

    pub fn set_cancellation_support(&self, support: CancellationSupport) {
        self.cancellation_support
            .store(support as u8, Ordering::SeqCst);
    }

    pub fn cancellation_support(&self) -> CancellationSupport {
        match self.cancellation_support.load(Ordering::SeqCst) {
            0 => CancellationSupport::Supported,
            1 => CancellationSupport::Unsupported,
            _ => CancellationSupport::Unknown,
        }
    }

    pub fn notification_state(&self) -> &Arc<NotificationState> {
        &self.registry.notifications
    }

    /// 注册请求并把发送放进独立 future；因此发送被阻塞时也能拿到句柄并发起取消。
    pub fn begin_request(&self, mut message: Value) -> Result<RequestHandle, McpError> {
        let object = message.as_object_mut().ok_or("JSON-RPC 请求必须是对象")?;
        self.ensure_reader();
        let id = self.next_id();
        object.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
        object.insert("id".to_string(), json!(id));

        let (respond, completion) = oneshot::channel();
        let (status, status_rx) = watch::channel(RequestStatus::InFlight);
        self.registry.insert(id, respond, status);

        let transport = Arc::clone(&self.transport);
        let registry = Arc::clone(&self.registry);
        let first_send = Arc::clone(&self.first_send);
        let outgoing = message.clone();
        tokio::spawn(async move {
            if let Err(error) = transport.send(outgoing).await {
                registry.fail(id, format!("请求发送失败: {}；远端结果未知", error));
            }
            first_send.notify_one();
        });

        Ok(RequestHandle {
            id,
            completion,
            status: status_rx,
        })
    }

    fn next_id(&self) -> RequestId {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        NEXT_ID.fetch_add(1, Ordering::SeqCst)
    }

    /// 通过独立控制发送路径取消请求；返回语义严格区分协议取消与远端停止。
    pub async fn cancel_request(&self, id: RequestId) -> CancelOutcome {
        let current = match self.registry.get_status(id) {
            Some(status) => status,
            None => return CancelOutcome::NotFound { id },
        };
        match current {
            RequestStatus::Unsupported => return CancelOutcome::Unsupported { id },
            RequestStatus::Completed
            | RequestStatus::Failed(_)
            | RequestStatus::ProtocolCancelled { .. }
            | RequestStatus::Unavailable { .. }
            | RequestStatus::CancelSending => return CancelOutcome::AlreadyCompleted { id },
            RequestStatus::InFlight => {}
        }

        if !self.cancellation_support().allows_cancel() {
            self.registry.mark_unsupported(id);
            return CancelOutcome::Unsupported { id };
        }

        let Some(pending) = self.registry.claim(id) else {
            return CancelOutcome::AlreadyCompleted { id };
        };

        let _ = pending.status.send(RequestStatus::CancelSending);
        self.registry.set_status(id, RequestStatus::CancelSending);

        let notification = json!({
            "jsonrpc": "2.0",
            "method": CANCELLATION_METHOD,
            "params": {
                "requestId": id,
                "reason": "starcode 运行时取消"
            }
        });

        let send_result = timeout(
            self.cancel_timeout,
            self.transport.send_control(notification),
        )
        .await;
        let (status, respond_error): (RequestStatus, McpError) = match send_result {
            Ok(Ok(())) => (
                RequestStatus::ProtocolCancelled {
                    remote: RemoteOutcome::Unknown,
                },
                "请求已取消；远端物理停止未知".into(),
            ),
            Ok(Err(error)) => {
                let reason = format!("取消通知发送失败: {}；远端状态未知", error);
                (
                    RequestStatus::Unavailable {
                        remote: RemoteOutcome::Unknown,
                        reason: reason.clone(),
                    },
                    reason.into(),
                )
            }
            Err(_) => {
                let reason = "取消通知发送超时；远端状态未知".to_string();
                (
                    RequestStatus::Unavailable {
                        remote: RemoteOutcome::Unknown,
                        reason: reason.clone(),
                    },
                    reason.into(),
                )
            }
        };

        self.registry.set_status(id, status.clone());
        let _ = pending.status.send(status.clone());
        let _ = pending.respond.send(Err(respond_error));

        match status {
            RequestStatus::ProtocolCancelled { .. } => CancelOutcome::Sent { id, status },
            RequestStatus::Unavailable { reason, .. } => CancelOutcome::Unavailable { id, reason },
            _ => CancelOutcome::Unavailable {
                id,
                reason: "取消状态异常；远端状态未知".into(),
            },
        }
    }

    pub fn request_status(&self, id: RequestId) -> Option<RequestStatus> {
        self.registry.get_status(id)
    }

    pub fn late_responses(&self) -> usize {
        self.registry.late_responses()
    }

    pub fn shutdown(&self) {
        self.registry.fail_all("MCP 连接已关闭；远端结果未知");
        if let Ok(mut guard) = self.reader.lock() {
            if let Some(task) = guard.take() {
                task.abort();
            }
        }
    }
}

impl Drop for RequestController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::collections::VecDeque;
    use tokio::sync::Notify;

    #[derive(Clone)]
    struct ScriptedTransport {
        sent: Arc<Mutex<Vec<Value>>>,
        inbox: Arc<Mutex<VecDeque<Value>>>,
        notify: Arc<Notify>,
        auto_reply: Arc<AtomicBool>,
        block_send: Arc<AtomicBool>,
        block_control: Arc<AtomicBool>,
        fail_control: Arc<AtomicBool>,
        closed: Arc<AtomicBool>,
    }

    impl ScriptedTransport {
        fn new() -> Self {
            Self {
                sent: Arc::new(Mutex::new(Vec::new())),
                inbox: Arc::new(Mutex::new(VecDeque::new())),
                notify: Arc::new(Notify::new()),
                auto_reply: Arc::new(AtomicBool::new(true)),
                block_send: Arc::new(AtomicBool::new(false)),
                block_control: Arc::new(AtomicBool::new(false)),
                fail_control: Arc::new(AtomicBool::new(false)),
                closed: Arc::new(AtomicBool::new(false)),
            }
        }

        fn enqueue(&self, message: Value) {
            self.inbox
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push_back(message);
            self.notify.notify_one();
        }

        fn sent_messages(&self) -> Vec<Value> {
            self.sent
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        }
    }

    #[async_trait]
    impl Transport for ScriptedTransport {
        async fn start(&self) -> Result<(), McpError> {
            Ok(())
        }

        async fn send(&self, message: Value) -> Result<(), McpError> {
            while self.block_send.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            self.sent
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(message.clone());
            if self.auto_reply.load(Ordering::SeqCst) {
                self.enqueue(json!({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {"echo": message["id"]}
                }));
            }
            Ok(())
        }

        async fn send_control(&self, message: Value) -> Result<(), McpError> {
            while self.block_control.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            if self.fail_control.load(Ordering::SeqCst) {
                return Err("控制通道故障".into());
            }
            self.sent
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(message);
            Ok(())
        }

        async fn receive(&self) -> Result<Option<Value>, McpError> {
            loop {
                let next = self
                    .inbox
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .pop_front();
                if let Some(message) = next {
                    return Ok(Some(message));
                }
                if self.closed.load(Ordering::SeqCst) {
                    return Ok(None);
                }
                self.notify.notified().await;
            }
        }

        async fn close(&self) -> Result<(), McpError> {
            self.closed.store(true, Ordering::SeqCst);
            self.notify.notify_waiters();
            Ok(())
        }
    }

    fn controller(transport: Arc<ScriptedTransport>) -> RequestController {
        RequestController::with_cancel_timeout(transport, Duration::from_millis(200))
    }

    #[tokio::test]
    async fn request_ids_pair_interleaved_responses() {
        let transport = Arc::new(ScriptedTransport::new());
        transport.auto_reply.store(false, Ordering::SeqCst);
        let requests = controller(Arc::clone(&transport));

        let first = requests.begin_request(json!({"method": "first"})).unwrap();
        let second = requests.begin_request(json!({"method": "second"})).unwrap();
        assert_ne!(first.id(), second.id(), "每个请求必须有独立 id");

        transport.enqueue(json!({"jsonrpc": "2.0", "id": second.id(), "result": "second"}));
        transport.enqueue(json!({"jsonrpc": "2.0", "id": first.id(), "result": "first"}));

        assert_eq!(second.wait().await.unwrap(), json!("second"));
        assert_eq!(first.wait().await.unwrap(), json!("first"));
    }

    #[tokio::test]
    async fn unsupported_cancellation_is_explicit_and_request_continues() {
        let initialize = json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {"cancellation": {"supported": false}}
        });
        assert_eq!(
            CancellationSupport::from_initialize_result(&initialize),
            CancellationSupport::Unsupported
        );

        let transport = Arc::new(ScriptedTransport::new());
        let requests = controller(Arc::clone(&transport));
        requests.set_cancellation_support(CancellationSupport::Unsupported);
        let handle = requests.begin_request(json!({"method": "long"})).unwrap();

        assert_eq!(
            requests.cancel_request(handle.id()).await,
            CancelOutcome::Unsupported { id: handle.id() }
        );
        assert_eq!(handle.status(), RequestStatus::Unsupported);
        let result = handle.wait().await.unwrap();
        assert_eq!(result["echo"], json!(result["echo"].as_u64().unwrap()));
    }

    #[tokio::test]
    async fn cancelled_request_ignores_late_response() {
        let transport = Arc::new(ScriptedTransport::new());
        transport.auto_reply.store(false, Ordering::SeqCst);
        let requests = controller(Arc::clone(&transport));
        requests.set_cancellation_support(CancellationSupport::Supported);
        let handle = requests.begin_request(json!({"method": "long"})).unwrap();
        let id = handle.id();

        match requests.cancel_request(id).await {
            CancelOutcome::Sent { status, .. } => assert_eq!(
                status,
                RequestStatus::ProtocolCancelled {
                    remote: RemoteOutcome::Unknown
                }
            ),
            other => panic!("取消应已发出协议通知: {:?}", other),
        }
        let error = handle.wait().await.unwrap_err();
        assert!(
            error.to_string().contains("远端物理停止未知"),
            "协议取消不能宣称远端已停止: {}",
            error
        );

        transport.enqueue(json!({"jsonrpc": "2.0", "id": id, "result": "late"}));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(requests.late_responses(), 1);
        assert_eq!(
            requests.request_status(id),
            Some(RequestStatus::ProtocolCancelled {
                remote: RemoteOutcome::Completed
            })
        );
    }

    #[tokio::test]
    async fn cancel_uses_independent_path_when_request_send_is_blocked() {
        let transport = Arc::new(ScriptedTransport::new());
        transport.auto_reply.store(false, Ordering::SeqCst);
        transport.block_send.store(true, Ordering::SeqCst);
        let requests = controller(Arc::clone(&transport));
        requests.set_cancellation_support(CancellationSupport::Supported);

        let handle = requests.begin_request(json!({"method": "long"})).unwrap();
        let id = handle.id();
        assert!(matches!(
            requests.cancel_request(id).await,
            CancelOutcome::Sent { .. }
        ));
        let error = handle.wait().await.unwrap_err();
        assert!(error.to_string().contains("远端物理停止未知"));

        let messages = transport.sent_messages();
        assert!(
            messages
                .iter()
                .any(|message| message["method"] == CANCELLATION_METHOD),
            "取消必须走独立控制发送"
        );
        transport.block_send.store(false, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn transport_close_marks_remote_unknown() {
        let transport = Arc::new(ScriptedTransport::new());
        transport.auto_reply.store(false, Ordering::SeqCst);
        let requests = controller(Arc::clone(&transport));
        let handle = requests.begin_request(json!({"method": "long"})).unwrap();
        let id = handle.id();

        transport.close().await.unwrap();
        let error = handle.wait().await.unwrap_err();
        assert!(
            error.to_string().contains("远端结果未知"),
            "连接断开不能宣称调用已停止: {}",
            error
        );
        assert!(matches!(
            requests.request_status(id),
            Some(RequestStatus::Unavailable {
                remote: RemoteOutcome::Unknown,
                ..
            })
        ));
    }
}

/// 流式回合内并发处理确认总线、UI 控制和输出，不启动重叠的 main turn。
/// 取消只影响当前 main；独立后台任务仍由定向 stop 控制。必须排空旧流并交还
/// 原生上下文才能发送 Done 或重试；UI 通道关闭不影响 agent 的最终收尾。
use crate::agent::messaging::AsyncMessageQueue;
use crate::agent::StarAgent;
use crate::core::confirmation_bus::types::Message;
use crate::runtime::messages::{AgentRequest, StreamMessage};
use crate::runtime::session::{
    DeferredRuntimeActions, StreamingRequestContext, StreamingRequestOutcome,
};
use crate::utils::logging::append_debug_log_line;
use futures::stream::StreamExt;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, Notify};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{StreamingChunk, ToolConfirmationOutcome};
    use futures::FutureExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    struct Harness {
        tx: mpsc::Sender<StreamMessage>,
        rx: mpsc::Receiver<AgentRequest>,
        bus_rx: Option<broadcast::Receiver<Message>>,
        abort: Arc<AtomicBool>,
        queue: Arc<AsyncMessageQueue<(u64, crate::types::UserInput)>>,
        signal: Arc<Notify>,
        bus: Arc<crate::core::confirmation_bus::MessageBus>,
        model: crate::agent::model_switch::ModelSwitchCell,
        deferred: DeferredRuntimeActions,
        hook_once_ledger: crate::core::hooks::runner::OnceLedger,
    }

    impl Harness {
        fn new() -> (
            Self,
            mpsc::Sender<AgentRequest>,
            mpsc::Receiver<StreamMessage>,
        ) {
            let (tx, events) = mpsc::channel(64);
            let (requests, rx) = mpsc::channel(32);
            let bus = Arc::new(crate::core::confirmation_bus::MessageBus::new(
                crate::core::policy::PolicyEngine::new(Default::default()),
                false,
            ));
            (
                Self {
                    tx,
                    rx,
                    bus_rx: Some(bus.subscribe()),
                    bus,
                    abort: Arc::new(AtomicBool::new(false)),
                    queue: Arc::new(AsyncMessageQueue::new()),
                    signal: Arc::new(Notify::new()),
                    model: crate::agent::model_switch::new_cell(),
                    deferred: DeferredRuntimeActions::default(),
                    hook_once_ledger: crate::core::hooks::runner::OnceLedger::new(),
                },
                requests,
                events,
            )
        }

        fn context(&mut self) -> StreamingSessionContext<'_> {
            StreamingSessionContext {
                mcp_control: None,
                tx: &self.tx,
                rx: &mut self.rx,
                bus_rx: &mut self.bus_rx,
                message_id: 7,
                user_message: "simulated",
                images: &[],
                input_intent: crate::types::InputIntent::Literal,
                current_model_snapshot: "test",
                project_root: None,
                hook_once_ledger: &self.hook_once_ledger,
                abort_flag: &self.abort,
                steering_queue: &self.queue,
                steering_signal: &self.signal,
                message_bus: &self.bus,
                model_switch_cell: &self.model,
            }
        }
    }

    type ChunkResult = Result<StreamingChunk, Box<dyn std::error::Error + Send + Sync>>;

    fn native_child_input() -> crate::types::UserInput {
        crate::types::UserInput {
            text: "/literal !body @child".into(),
            intent: crate::types::InputIntent::Literal,
            images: vec![crate::types::ImageAttachment {
                media_type: "image/png".into(),
                data: "child-image".into(),
                width: 2,
                height: 3,
            }],
        }
    }

    async fn child_input_fixture() -> (
        crate::agent::subagent::tasks::SharedSubagentTasks,
        crate::agent::subagent::tasks::SubagentInput,
        Arc<AtomicBool>,
    ) {
        let tasks = Arc::new(tokio::sync::Mutex::new(
            crate::agent::subagent::tasks::SubagentTasks::default(),
        ));
        let cancel = Arc::new(AtomicBool::new(false));
        let control = {
            let mut registry = tasks.lock().await;
            registry.register("child", "native input".into(), "unused.txt".into());
            registry.attach_cancel("child", cancel.clone());
            registry.input_control("child").unwrap()
        };
        (tasks, control, cancel)
    }

    #[tokio::test]
    async fn streaming_subagent_input_preserves_native_payload_without_touching_parent() {
        let (mut h, requests, mut events) = Harness::new();
        let (tasks, control, cancel) = child_input_fixture().await;
        let parent_queue = h.queue.clone();
        parent_queue.enqueue((99, "parent only".into())).unwrap();
        let parent_signal = h.signal.clone();
        let parent_abort = h.abort.clone();
        let (chunks, stream) = mpsc::channel::<ChunkResult>(2);
        let driver = tokio::spawn(async move {
            let mut deferred = std::mem::take(&mut h.deferred);
            drain_stream(
                tokio_stream::wrappers::ReceiverStream::new(stream),
                &mut deferred,
                &mut h.context(),
                Some(tasks),
            )
            .await
        });
        let input = native_child_input();
        let (response, mut reply) = mpsc::channel(1);
        // AgentRequest 的 Clone 不应丢失输入或回执通道。
        requests
            .send(
                AgentRequest::SendSubagentInput {
                    task_id: "child".into(),
                    message_id: 42,
                    input: input.clone(),
                    response,
                }
                .clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), reply.recv())
                .await
                .expect("运行中应立即回执")
                .unwrap(),
            Ok(())
        );
        assert_eq!(control.queue.try_next(), Some((42, input)));
        assert!(control.queue.try_next().is_none());
        tokio::time::timeout(Duration::from_secs(2), control.signal.notified())
            .await
            .expect("仅唤醒目标子代理");
        assert_eq!(parent_queue.try_next(), Some((99, "parent only".into())));
        assert!(parent_queue.try_next().is_none());
        assert!(parent_signal.notified().now_or_never().is_none());
        assert!(!parent_abort.load(Ordering::SeqCst));
        assert!(!cancel.load(Ordering::SeqCst));
        assert!(events.try_recv().is_err(), "定向输入不产生父会话事件");
        assert!(!driver.is_finished(), "定向输入不结束父流");
        drop(chunks);
        assert!(matches!(
            driver.await.unwrap(),
            StreamAttemptResult::Finished(StreamingSessionResult::Completed)
        ));
        assert!(matches!(
            next_event(&mut events).await,
            StreamMessage::Done { message_id: 7 }
        ));
    }

    #[tokio::test]
    async fn retry_wait_routes_subagent_input_before_backoff_without_parent_steering() {
        let (mut h, requests, mut events) = Harness::new();
        let (tasks, control, cancel) = child_input_fixture().await;
        let parent_queue = h.queue.clone();
        parent_queue.enqueue((99, "parent only".into())).unwrap();
        let parent_signal = h.signal.clone();
        let parent_abort = h.abort.clone();
        let driver = tokio::spawn(async move {
            let mut deferred = std::mem::take(&mut h.deferred);
            wait_for_stream_retry(
                &mut h.context(),
                &mut deferred,
                Some(tasks),
                crate::llm::error_kind::LlmErrorKind::Network,
                0,
                60_000,
            )
            .await
        });
        let input = native_child_input();
        let (response, mut reply) = mpsc::channel(1);
        requests
            .send(AgentRequest::SendSubagentInput {
                task_id: "child".into(),
                message_id: 43,
                input: input.clone(),
                response,
            })
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), reply.recv())
                .await
                .expect("子代理输入不能排在重试退避之后")
                .unwrap(),
            Ok(())
        );
        assert_eq!(control.queue.try_next(), Some((43, input)));
        assert!(control.queue.try_next().is_none());
        tokio::time::timeout(Duration::from_secs(2), control.signal.notified())
            .await
            .expect("重试期间仍唤醒子代理");
        assert_eq!(parent_queue.try_next(), Some((99, "parent only".into())));
        assert!(parent_queue.try_next().is_none());
        assert!(parent_signal.notified().now_or_never().is_none());
        assert!(!parent_abort.load(Ordering::SeqCst));
        assert!(!cancel.load(Ordering::SeqCst));
        assert!(!driver.is_finished(), "子代理输入不跳过父流的退避");
        requests.send(AgentRequest::Abort).await.unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), driver)
                .await
                .expect("父代理 Abort 仍及时生效")
                .unwrap(),
            Some(StreamingSessionResult::Completed)
        ));
        assert!(parent_abort.load(Ordering::SeqCst));
        assert!(!cancel.load(Ordering::SeqCst));
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, StreamMessage::Done { .. }));
        }
    }

    #[tokio::test]
    async fn subagent_input_receipt_never_blocks_on_full_or_closed_channel() {
        let (mut h, _requests, mut events) = Harness::new();
        let (tasks, control, cancel) = child_input_fixture().await;
        let mut deferred = std::mem::take(&mut h.deferred);
        for (message_id, closed) in [(44, false), (45, true)] {
            let (response, mut reply) = mpsc::channel(1);
            if closed {
                reply.close();
            } else {
                response.try_send(Err("occupied".into())).unwrap();
            }
            let outcome = tokio::time::timeout(
                Duration::from_secs(2),
                crate::runtime::session::handle_streaming_request(
                    &mut deferred,
                    Some(AgentRequest::SendSubagentInput {
                        task_id: "child".into(),
                        message_id,
                        input: native_child_input(),
                        response,
                    }),
                    h.context().request_context(Some(tasks.clone())),
                ),
            )
            .await
            .expect("回执背压不能阻塞输入控制面");
            assert_eq!(outcome, StreamingRequestOutcome::Continue);
            assert_eq!(
                control.queue.try_next(),
                Some((message_id, native_child_input()))
            );
        }
        assert!(control.queue.try_next().is_none());
        assert!(h.queue.try_next().is_none());
        assert!(!h.abort.load(Ordering::SeqCst));
        assert!(!cancel.load(Ordering::SeqCst));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn subagent_input_reports_missing_registry_unknown_and_stopped_targets() {
        let (mut h, _requests, mut events) = Harness::new();
        let (tasks, control, cancel) = child_input_fixture().await;
        let mut deferred = std::mem::take(&mut h.deferred);
        for scenario in ["registry", "unknown", "stopped"] {
            if scenario == "stopped" {
                assert!(tasks.lock().await.request_stop("child").unwrap());
            }
            let (response, mut reply) = mpsc::channel(1);
            assert_eq!(
                crate::runtime::session::handle_streaming_request(
                    &mut deferred,
                    Some(AgentRequest::SendSubagentInput {
                        task_id: if scenario == "unknown" {
                            "missing"
                        } else {
                            "child"
                        }
                        .into(),
                        message_id: 46,
                        input: native_child_input(),
                        response,
                    }),
                    h.context().request_context(if scenario == "registry" {
                        None
                    } else {
                        Some(tasks.clone())
                    }),
                )
                .await,
                StreamingRequestOutcome::Continue
            );
            assert!(matches!(reply.try_recv(), Ok(Err(error)) if !error.is_empty()));
        }
        assert!(control.queue.try_next().is_none());
        assert!(h.queue.try_next().is_none());
        assert!(!h.abort.load(Ordering::SeqCst));
        assert!(cancel.load(Ordering::SeqCst));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn abort_drains_context_once_and_keeps_targeted_control_responsive() {
        let (mut h, requests, mut events) = Harness::new();
        let abort = h.abort.clone();
        let queue = h.queue.clone();
        let mut replies = h.bus.subscribe();
        let (tasks, control, child_abort) = child_input_fixture().await;
        let (chunks, stream) = mpsc::channel::<ChunkResult>(8);
        let synced = Arc::new(AtomicBool::new(false));
        let sync_marker = synced.clone();
        let driver = tokio::spawn(async move {
            let mut deferred = std::mem::take(&mut h.deferred);
            let stream = tokio_stream::wrappers::ReceiverStream::new(stream).chain(
                futures::stream::poll_fn(move |_| {
                    sync_marker.store(true, Ordering::SeqCst);
                    std::task::Poll::Ready(None::<ChunkResult>)
                }),
            );
            drain_stream(stream, &mut deferred, &mut h.context(), Some(tasks)).await
        });
        requests.send(AgentRequest::Abort).await.unwrap();
        assert!(matches!(
            next_event(&mut events).await,
            StreamMessage::AssistantNote { .. }
        ));
        assert!(abort.load(Ordering::SeqCst));
        assert!(
            !child_abort.load(Ordering::SeqCst),
            "main 取消不能隐式停止子任务"
        );
        let (response, mut input_reply) = mpsc::channel(1);
        requests
            .send(AgentRequest::SendSubagentInput {
                task_id: "child".into(),
                message_id: 48,
                input: native_child_input(),
                response,
            })
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), input_reply.recv())
                .await
                .expect("父代理取消后的 drain 仍需及时投递子代理输入")
                .unwrap(),
            Ok(())
        );
        assert_eq!(control.queue.try_next(), Some((48, native_child_input())));
        assert!(control.queue.try_next().is_none());
        assert!(queue.try_next().is_none());
        assert!(!child_abort.load(Ordering::SeqCst));
        assert!(!driver.is_finished());
        requests.send(AgentRequest::Abort).await.unwrap();
        requests
            .send(AgentRequest::StopBackgroundAgent {
                task_id: "child".into(),
            })
            .await
            .unwrap();
        assert!(matches!(
            next_event(&mut events).await,
            StreamMessage::BackgroundAgentStopResult {
                result: Ok(true),
                ..
            }
        ));
        assert!(child_abort.load(Ordering::SeqCst));
        requests
            .send(AgentRequest::ConfirmTool {
                tool_call_id: "confirm-child".into(),
                outcome: ToolConfirmationOutcome::Cancel,
                feedback: None,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(msg) = replies.recv().await {
                if let Message::ToolConfirmationResponse(response) = msg {
                    assert_eq!(response.correlation_id, "confirm-child");
                    assert!(!response.confirmed);
                    return;
                }
            }
            panic!("确认总线不能在收尾期间关闭");
        })
        .await
        .unwrap();
        requests
            .send(AgentRequest::SendMessage {
                message_id: 8,
                message: "next turn".into(),
            })
            .await
            .unwrap();
        requests
            .send(AgentRequest::EmitStatus("draining".into()))
            .await
            .unwrap();
        let mut saw_cancellation = false;
        let mut saw_status = false;
        for _ in 0..2 {
            match next_event(&mut events).await {
                StreamMessage::Trace {
                    message_id: 7,
                    event,
                    payload,
                } => {
                    assert!(!saw_cancellation, "取消审批事件不能重复");
                    assert_eq!(event, "tool_confirmation_cancelled");
                    assert_eq!(
                        payload,
                        serde_json::json!({"correlation_id": "confirm-child"})
                    );
                    saw_cancellation = true;
                }
                StreamMessage::StatusUpdate {
                    message_id: 7,
                    status,
                } => {
                    assert!(!saw_status, "状态更新不能重复");
                    assert_eq!(status, "draining");
                    saw_status = true;
                }
                other => panic!("收尾期间收到意外事件：{other:?}"),
            }
        }
        assert!(saw_cancellation, "取消审批必须通知 UI 清理对应卡片");
        assert!(saw_status, "收尾期间状态更新必须保持可用");
        assert!(!driver.is_finished(), "收尾期间不能启动新的 main turn");
        chunks.send(Ok(StreamingChunk::done())).await.unwrap();
        chunks
            .send(Ok(StreamingChunk::content("late tail")))
            .await
            .unwrap();
        assert!(matches!(
            next_event(&mut events).await,
            StreamMessage::Content { .. }
        ));
        assert_no_event(&mut events).await;
        assert!(!synced.load(Ordering::SeqCst));
        drop(chunks);
        assert!(matches!(
            next_event(&mut events).await,
            StreamMessage::Done { message_id: 7 }
        ));
        assert!(synced.load(Ordering::SeqCst));
        assert!(matches!(
            driver.await.unwrap(),
            StreamAttemptResult::Finished(StreamingSessionResult::Completed)
        ));
        assert_eq!(queue.try_next().unwrap().0, 8);
        assert!(queue.try_next().is_none());
        assert!(
            events.try_recv().is_err(),
            "重复 Abort/Done marker 不能重复发布终态"
        );
    }

    #[tokio::test]
    async fn shutdown_and_closed_queue_drain_without_losing_done_or_spinning() {
        for shutdown in [false, true] {
            let (mut h, requests, mut events) = Harness::new();
            // 确认总线已经关闭也不能让 select 在慢收尾时自旋。
            let (bus_tx, bus_rx) = broadcast::channel(1);
            h.bus_rx = Some(bus_rx);
            drop(bus_tx);
            let (chunks, stream) = mpsc::channel::<ChunkResult>(4);
            let (response, _response_rx) = mpsc::channel(1);
            let (duplicate_response, mut duplicate_rx) = mpsc::channel(1);
            if shutdown {
                requests
                    .send(AgentRequest::Shutdown { response })
                    .await
                    .unwrap();
                requests
                    .send(AgentRequest::Shutdown {
                        response: duplicate_response,
                    })
                    .await
                    .unwrap();
                requests
                    .send(AgentRequest::StopBackgroundAgent {
                        task_id: "missing".into(),
                    })
                    .await
                    .unwrap();
            }
            drop(requests);
            let driver = tokio::spawn(async move {
                let mut deferred = std::mem::take(&mut h.deferred);
                let stream = tokio_stream::wrappers::ReceiverStream::new(stream);
                drain_stream(stream, &mut deferred, &mut h.context(), None).await
            });
            if shutdown {
                assert!(matches!(
                    next_event(&mut events).await,
                    StreamMessage::BackgroundAgentStopResult { .. }
                ));
                assert!(matches!(duplicate_rx.try_recv(), Ok(Err(_))));
            }
            assert_no_event(&mut events).await;
            assert!(!driver.is_finished());
            drop(chunks);
            assert!(matches!(
                next_event(&mut events).await,
                StreamMessage::Done { message_id: 7 }
            ));
            assert!(
                matches!(driver.await.unwrap(), StreamAttemptResult::Finished(result)
                if result == if shutdown { StreamingSessionResult::Shutdown }
                             else { StreamingSessionResult::WorkerClosed })
            );
            assert!(events.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn all_stream_endings_drain_and_publish_exactly_one_terminal_or_retry() {
        for ending in ["eof", "done", "error", "failure", "failure_with_tail"] {
            let (mut h, _requests, mut events) = Harness::new();
            let (chunks, stream) = mpsc::channel::<ChunkResult>(8);
            match ending {
                "done" => {
                    chunks.send(Ok(StreamingChunk::done())).await.unwrap();
                    chunks.send(Ok(StreamingChunk::done())).await.unwrap();
                }
                "error" => chunks
                    .send(Ok(StreamingChunk::error("simulated")))
                    .await
                    .unwrap(),
                "failure" | "failure_with_tail" => {
                    chunks
                        .send(Err(std::io::Error::other("connection reset").into()))
                        .await
                        .unwrap();
                    if ending == "failure_with_tail" {
                        chunks
                            .send(Ok(StreamingChunk::content("late output")))
                            .await
                            .unwrap();
                    }
                }
                _ => {}
            }
            let driver = tokio::spawn(async move {
                let mut deferred = std::mem::take(&mut h.deferred);
                drain_stream(
                    tokio_stream::wrappers::ReceiverStream::new(stream),
                    &mut deferred,
                    &mut h.context(),
                    None,
                )
                .await
            });
            if matches!(ending, "error" | "failure_with_tail") {
                assert!(!matches!(
                    next_event(&mut events).await,
                    StreamMessage::Done { .. }
                ));
            }
            assert_no_event(&mut events).await;
            assert!(!driver.is_finished());
            drop(chunks);
            match driver.await.unwrap() {
                StreamAttemptResult::Finished(StreamingSessionResult::Completed) => {
                    assert!(matches!(
                        next_event(&mut events).await,
                        StreamMessage::Done { message_id: 7 }
                    ));
                }
                StreamAttemptResult::Failed { chunk_count, .. } => {
                    assert!(matches!(ending, "failure" | "failure_with_tail"));
                    assert_eq!(chunk_count, u64::from(ending == "failure_with_tail"));
                }
                _ => panic!("unexpected stream ending"),
            }
            assert!(events.try_recv().is_err());
        }
    }

    async fn next_event(events: &mut mpsc::Receiver<StreamMessage>) -> StreamMessage {
        tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("模拟收尾不能阻塞控制请求")
            .expect("事件通道仍有效")
    }

    #[tokio::test]
    async fn retry_wait_handles_control_requests_without_waiting_for_backoff() {
        crate::core::i18n::reset_for_tests();
        for scenario in ["abort", "shutdown", "closed", "flag", "ordinary"] {
            let (mut h, requests, mut events) = Harness::new();
            let mut deferred = std::mem::take(&mut h.deferred);
            match scenario {
                "abort" => requests.send(AgentRequest::Abort).await.unwrap(),
                "shutdown" => {
                    let (response, _rx) = mpsc::channel(1);
                    requests
                        .send(AgentRequest::Shutdown { response })
                        .await
                        .unwrap();
                }
                "ordinary" => requests
                    .send(AgentRequest::StopBackgroundAgent {
                        task_id: "missing".into(),
                    })
                    .await
                    .unwrap(),
                "flag" => h.abort.store(true, Ordering::SeqCst),
                _ => {}
            }
            let _requests = if scenario == "closed" {
                drop(requests);
                None
            } else {
                Some(requests)
            };
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                wait_for_stream_retry(
                    &mut h.context(),
                    &mut deferred,
                    None,
                    crate::llm::error_kind::LlmErrorKind::Network,
                    0,
                    if scenario == "ordinary" { 10 } else { 60_000 },
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("{scenario}: 控制请求必须及时处理"));
            assert!(match scenario {
                "closed" => matches!(result, Some(StreamingSessionResult::WorkerClosed)),
                "shutdown" => matches!(result, Some(StreamingSessionResult::Shutdown)),
                "ordinary" => result.is_none(),
                _ => matches!(result, Some(StreamingSessionResult::Completed)),
            });
            if matches!(scenario, "abort" | "shutdown" | "flag") {
                assert!(h.abort.load(Ordering::SeqCst));
            }
            let mut saw_stop = false;
            while let Ok(event) = events.try_recv() {
                assert!(
                    !matches!(event, StreamMessage::Done { .. }),
                    "Done 只由会话拥有者发布"
                );
                saw_stop |= matches!(event, StreamMessage::BackgroundAgentStopResult { .. });
            }
            assert_eq!(saw_stop, scenario == "ordinary");
        }
    }

    #[tokio::test]
    async fn shutdown_barrier_rejects_later_context_work_without_dropping_replies() {
        let (mut h, _requests, mut events) = Harness::new();
        let (tasks, control, cancel) = child_input_fixture().await;
        h.queue.enqueue((99, "parent only".into())).unwrap();
        let mut deferred = std::mem::take(&mut h.deferred);
        let (response, mut shutdown_reply) = mpsc::channel(1);
        assert_eq!(
            crate::runtime::session::handle_streaming_request(
                &mut deferred,
                Some(AgentRequest::Shutdown { response }),
                h.context().request_context(None),
            )
            .await,
            StreamingRequestOutcome::Shutdown
        );
        let (response, mut subtask_reply) = mpsc::channel(1);
        assert_eq!(
            crate::runtime::session::handle_streaming_request(
                &mut deferred,
                Some(AgentRequest::RunSubtask {
                    task: "must not launch".into(),
                    description: "test".into(),
                    response,
                }),
                h.context().request_context(None),
            )
            .await,
            StreamingRequestOutcome::Continue
        );
        assert!(matches!(subtask_reply.try_recv(), Ok(Err(_))));
        for full_reply in [false, true] {
            let (response, mut input_reply) = mpsc::channel(1);
            if full_reply {
                response.try_send(Ok(())).unwrap();
            }
            assert_eq!(
                tokio::time::timeout(
                    Duration::from_secs(2),
                    crate::runtime::session::handle_streaming_request(
                        &mut deferred,
                        Some(AgentRequest::SendSubagentInput {
                            task_id: "child".into(),
                            message_id: 47,
                            input: native_child_input(),
                            response,
                        }),
                        h.context().request_context(Some(tasks.clone())),
                    ),
                )
                .await
                .expect("Shutdown 后必须拒绝输入且不能等待回执容量"),
                StreamingRequestOutcome::Continue
            );
            if !full_reply {
                assert!(
                    matches!(input_reply.try_recv(), Ok(Err(error)) if error.contains("Shutdown"))
                );
            }
        }
        assert!(control.queue.try_next().is_none());
        assert!(control.signal.notified().now_or_never().is_none());
        assert_eq!(h.queue.try_next(), Some((99, "parent only".into())));
        assert!(h.queue.try_next().is_none());
        assert!(!cancel.load(Ordering::SeqCst));
        let (response, mut save_reply) = mpsc::channel(1);
        crate::runtime::session::handle_streaming_request(
            &mut deferred,
            Some(AgentRequest::SaveSession {
                id: "unused".into(),
                history: Vec::new(),
                last_usage: None,
                response,
            }),
            h.context().request_context(None),
        )
        .await;
        assert!(matches!(save_reply.try_recv(), Ok(Err(_))));
        assert!(matches!(
            shutdown_reply.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(events.try_recv().is_err(), "Shutdown handler 不能提前 Done");
    }

    async fn assert_no_event(events: &mut mpsc::Receiver<StreamMessage>) {
        assert!(
            tokio::time::timeout(Duration::from_millis(25), events.recv())
                .await
                .is_err()
        );
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum StreamingSessionResult {
    Completed,
    WorkerClosed,
    Shutdown,
}

/// 退避时仍消费 UI 请求，否则 Abort 只能排在 sleep 后面，无法及时取消重试。
/// 此处没有活跃流，终态由调用方统一发布。
async fn wait_for_stream_retry(
    context: &mut StreamingSessionContext<'_>,
    deferred: &mut DeferredRuntimeActions,
    subagent_tasks: Option<crate::agent::subagent::tasks::SharedSubagentTasks>,
    kind: crate::llm::error_kind::LlmErrorKind,
    attempt: u32,
    delay_ms: u64,
) -> Option<StreamingSessionResult> {
    let tx = context.tx;
    let message_id = context.message_id;
    let waiting = crate::llm::retry::wait_interruptible(
        std::time::Duration::from_millis(delay_ms),
        Some(context.abort_flag.as_ref()),
        |remaining| {
            let _ = tx.try_send(StreamMessage::RetryStatus {
                message_id,
                status: crate::llm::retry::waiting_status(kind, attempt, remaining),
            });
        },
    );
    tokio::pin!(waiting);
    loop {
        let outcome = tokio::select! {
            // 同时就绪时先处理取消，不能抢先发出下一次请求。
            biased;
            request = context.rx.recv() => {
                crate::runtime::session::handle_streaming_request(
                    deferred,
                    request,
                    context.request_context(subagent_tasks.clone()),
                ).await
            }
            completed = &mut waiting => {
                return if completed { None } else { Some(StreamingSessionResult::Completed) };
            }
        };
        return Some(match outcome {
            StreamingRequestOutcome::Continue => continue,
            StreamingRequestOutcome::Return => StreamingSessionResult::WorkerClosed,
            StreamingRequestOutcome::Shutdown => StreamingSessionResult::Shutdown,
            StreamingRequestOutcome::Abort | StreamingRequestOutcome::Break => {
                StreamingSessionResult::Completed
            }
        });
    }
}

pub struct StreamingSessionContext<'a> {
    pub mcp_control: Option<crate::core::config::Config>,
    pub tx: &'a mpsc::Sender<StreamMessage>,
    pub rx: &'a mut mpsc::Receiver<AgentRequest>,
    pub bus_rx: &'a mut Option<broadcast::Receiver<Message>>,
    pub message_id: u64,
    pub user_message: &'a str,
    pub input_intent: crate::types::InputIntent,
    pub images: &'a [crate::types::ImageAttachment],
    pub current_model_snapshot: &'a str,
    pub project_root: Option<&'a Path>,
    pub hook_once_ledger: &'a crate::core::hooks::runner::OnceLedger,
    pub abort_flag: &'a Arc<std::sync::atomic::AtomicBool>,
    pub steering_queue: &'a Arc<AsyncMessageQueue<(u64, crate::types::UserInput)>>,
    pub steering_signal: &'a Arc<Notify>,
    pub message_bus: &'a Arc<crate::core::confirmation_bus::MessageBus>,
    /// 运行中切模型的交接槽（见 `agent::model_switch`）。
    pub model_switch_cell: &'a crate::agent::model_switch::ModelSwitchCell,
}

impl StreamingSessionContext<'_> {
    fn request_context(
        &self,
        subagent_tasks: Option<crate::agent::subagent::tasks::SharedSubagentTasks>,
    ) -> StreamingRequestContext<'_> {
        StreamingRequestContext {
            mcp_control: self.mcp_control.clone(),
            tx: self.tx,
            message_id: self.message_id,
            user_message: self.user_message,
            current_model_snapshot: self.current_model_snapshot,
            project_root: self.project_root,
            hook_once_ledger: self.hook_once_ledger,
            abort_flag: self.abort_flag,
            steering_queue: self.steering_queue,
            steering_signal: self.steering_signal,
            message_bus: self.message_bus,
            subagent_tasks,
            model_switch_cell: self.model_switch_cell,
        }
    }
}

/// 单次流的结果；错误也必须先排空旧流，才允许创建下一条流。
enum StreamAttemptResult {
    Finished(StreamingSessionResult),
    Failed { error: String, chunk_count: u64 },
}

/// 收尾期间继续响应确认、定向停止、设置等请求。新输入仍进入 steering 队列。
/// Done chunk 只是上游标记，EOF 和流释放后才发送一次 Done；关闭的队列与总线
/// 会被移出 select，避免慢清理期间反复读取 None 或 Closed 形成忙循环。
async fn drain_stream<S>(
    mut stream: S,
    deferred: &mut DeferredRuntimeActions,
    context: &mut StreamingSessionContext<'_>,
    subagent_tasks: Option<crate::agent::subagent::tasks::SharedSubagentTasks>,
) -> StreamAttemptResult
where
    S: futures::Stream<
            Item = Result<crate::types::StreamingChunk, Box<dyn std::error::Error + Send + Sync>>,
        > + Unpin,
{
    let mut requests_open = true;
    let mut shutdown_requested = false;
    let mut cancelled = false;
    let mut chunk_count = 0;
    let mut failure = None;
    let mut error_chunk_seen = false;
    loop {
        tokio::select! {
            bus_message = async {
                match &mut *context.bus_rx {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match bus_message {
                    Ok(msg) => {
                        crate::runtime::confirmation_bridge::relay_confirmation_bus_message(
                            context.tx, context.message_id, msg,
                        ).await;
                    }
                    Err(broadcast::error::RecvError::Closed) => *context.bus_rx = None,
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                }
            }
            request = context.rx.recv(), if requests_open => {
                match crate::runtime::session::handle_streaming_request(
                    deferred,
                    request,
                    context.request_context(subagent_tasks.clone()),
                ).await {
                    StreamingRequestOutcome::Continue => {}
                    StreamingRequestOutcome::Break | StreamingRequestOutcome::Abort => {
                        cancelled = true;
                    }
                    StreamingRequestOutcome::Return => {
                        requests_open = false;
                        cancelled = true;
                    }
                    StreamingRequestOutcome::Shutdown => {
                        shutdown_requested = true;
                        cancelled = true;
                    }
                }
            }
            chunk = stream.next() => {
                match chunk {
                    Some(Ok(chunk)) => {
                        if matches!(chunk.chunk_type, crate::types::StreamingChunkType::Done) {
                            // handle_stream_chunk 的 Done 分支会提前发布，故在此截留。
                            continue;
                        }
                        chunk_count += 1;
                        let is_tool = matches!(chunk.chunk_type,
                            crate::types::StreamingChunkType::ToolCalls |
                            crate::types::StreamingChunkType::ToolResult
                        );
                        error_chunk_seen |= matches!(
                            chunk.chunk_type, crate::types::StreamingChunkType::Error
                        );
                        // Error 按原协议转发，但不能因此丢弃仍在交还上下文的流。
                        crate::runtime::stream_chunks::handle_stream_chunk(
                            context.tx, context.message_id, chunk,
                        ).await;
                        if is_tool {
                            tokio::task::yield_now().await;
                        }
                    }
                    Some(Err(error)) => {
                        if failure.is_none() {
                            failure = Some(error.to_string());
                        }
                    }
                    None => break,
                }
            }
        }
    }
    // 显式释放流与 agent 独占借用，再对 UI 宣布本回合完成。
    drop(stream);
    if !cancelled
        && !context.abort_flag.load(std::sync::atomic::Ordering::SeqCst)
        && !error_chunk_seen
    {
        if let Some(error) = failure {
            return StreamAttemptResult::Failed { error, chunk_count };
        }
    }
    let _ = context
        .tx
        .send(StreamMessage::Done {
            message_id: context.message_id,
        })
        .await;
    StreamAttemptResult::Finished(if shutdown_requested {
        StreamingSessionResult::Shutdown
    } else if !requests_open {
        StreamingSessionResult::WorkerClosed
    } else {
        StreamingSessionResult::Completed
    })
}

/// 流式失败与初始化失败共用重试预算；开始下一次请求前先完整释放旧流。
/// drain_stream 的成功/取消路径负责 Done，其他路径在本函数出口统一负责。
pub async fn run_streaming_session(
    agent: &mut StarAgent,
    deferred: &mut DeferredRuntimeActions,
    mut context: StreamingSessionContext<'_>,
) -> StreamingSessionResult {
    append_debug_log_line(&format!(
        "[Worker] Starting agent stream: id={}, msg_len={}",
        context.message_id,
        context.user_message.len()
    ));
    if let Some(gs) = agent.runtime_global_state() {
        gs.set_current_message_id(Some(context.message_id)).await;
    }
    context.mcp_control = Some(agent.runtime_config());
    let mut retry_policy = crate::runtime::stream_retry::StreamRetryPolicy::default();
    let result = loop {
        // 在 agent 被流独占借用之前取得共享任务注册表。
        let subagent_tasks = agent.runtime_subagent_tasks();
        let (error, chunk_count) = match agent
            .process_user_input_stream(crate::types::UserInput {
                text: context.user_message.to_string(),
                images: context.images.to_vec(),
                intent: context.input_intent,
            })
            .await
        {
            Ok(stream) => {
                match drain_stream(stream, deferred, &mut context, subagent_tasks.clone()).await {
                    StreamAttemptResult::Finished(result) => return result,
                    StreamAttemptResult::Failed { error, chunk_count } => (error, chunk_count),
                }
            }
            Err(error) => (error.to_string(), 0),
        };
        // 外部设置的取消也不能触发下一次 provider request。
        if context.abort_flag.load(std::sync::atomic::Ordering::SeqCst) {
            break StreamingSessionResult::Completed;
        }
        append_debug_log_line(&format!(
            "[Worker] Stream failed after {chunk_count} chunks: {error}"
        ));
        match retry_policy.decide(&error, chunk_count) {
            crate::runtime::stream_retry::StreamFailureDecision::Retry {
                kind,
                attempt,
                delay_ms,
                waiting_status,
                retrying_status,
            } => {
                let _ = context
                    .tx
                    .send(StreamMessage::RetryStatus {
                        message_id: context.message_id,
                        status: waiting_status,
                    })
                    .await;
                if let Some(result) = wait_for_stream_retry(
                    &mut context,
                    deferred,
                    subagent_tasks,
                    kind,
                    attempt,
                    delay_ms,
                )
                .await
                {
                    break result;
                }
                let _ = context
                    .tx
                    .send(StreamMessage::RetryStatus {
                        message_id: context.message_id,
                        status: retrying_status,
                    })
                    .await;
            }
            crate::runtime::stream_retry::StreamFailureDecision::GiveUp(diagnosis) => {
                let _ = context
                    .tx
                    .send(StreamMessage::Error {
                        message_id: context.message_id,
                        error: diagnosis,
                    })
                    .await;
                break StreamingSessionResult::Completed;
            }
        }
    };
    let _ = context
        .tx
        .send(StreamMessage::Done {
            message_id: context.message_id,
        })
        .await;
    result
}

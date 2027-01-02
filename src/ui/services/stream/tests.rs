//! handle_stream_update 的测试。

#[test]
fn removing_hidden_main_entry_does_not_clamp_detail_scroll_or_total() {
    let mut state = ChatState::test_fixture();
    state.chat_history = vec![
        ChatEntry::assistant("main a"),
        ChatEntry::assistant("main b"),
    ];
    state.virtual_list.resize(2);
    state.virtual_list.set_height(0, 2);
    state.virtual_list.set_height(1, 2);
    state.scroll = 54;
    state.auto_follow = false;
    state.total_rendered_lines = 100;
    state.enter_teammate_view("child");
    state.scroll = 365;
    state.total_rendered_lines = 400;
    super::index_shift::remove_chat_entry_and_shift_indices(&mut state, 0);
    assert_eq!((state.scroll, state.total_rendered_lines), (365, 400));
    state.exit_teammate_view();
    assert_eq!((state.scroll, state.auto_follow), (54, false));
}

#[tokio::test]
async fn compaction_command_animation_lasts_until_done_or_error_including_noop() {
    for outcome in ["compressed", "noop", "error"] {
        let mut state = ChatState::test_fixture();
        let (agent_tx, mut agent_rx) = mpsc::channel(4);
        crate::commands::handle_command(
            "compact",
            Vec::new(),
            crate::commands::execution::CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap();
        let AgentRequest::Compress { message_id, .. } = agent_rx.try_recv().unwrap() else {
            panic!("expected compression request");
        };
        let started = state.compaction_started_at;
        assert!(started.is_some());
        handle_stream_update(
            &mut state,
            StreamMessage::Start {
                message_id,
                kind: StreamStartKind::Operation,
            },
            &agent_tx,
        )
        .await
        .unwrap();
        assert_eq!(state.compaction_started_at, started);
        handle_stream_update(
            &mut state,
            StreamMessage::StatusUpdate {
                message_id,
                status: "waiting for summarizer".into(),
            },
            &agent_tx,
        )
        .await
        .unwrap();
        let label = i18n::t1("ui.compaction.working");
        let lines = crate::ui::components::status_line::processing_spinner_line(&state, 80);
        assert!(crate::ui::utils::text::line_plain_text(&lines[1]).contains(&label));
        if outcome == "error" {
            handle_stream_update(
                &mut state,
                StreamMessage::Error {
                    message_id,
                    error: "summarizer unavailable".into(),
                },
                &agent_tx,
            )
            .await
            .unwrap();
        } else if outcome == "compressed" {
            handle_stream_update(
                &mut state,
                StreamMessage::Content {
                    message_id,
                    content: "Context compacted".into(),
                },
                &agent_tx,
            )
            .await
            .unwrap();
        }
        handle_stream_update(&mut state, StreamMessage::Done { message_id }, &agent_tx)
            .await
            .unwrap();
        assert!(state.compaction_started_at.is_none(), "{outcome}");
        assert!(!state.is_processing && !state.is_streaming, "{outcome}");
        assert!(crate::ui::components::status_line::processing_spinner_line(&state, 80).is_empty());
        assert_eq!(state.last_turn_failed, outcome == "error");
    }
}

#[tokio::test]
async fn compaction_animation_is_cleared_by_interrupt_and_by_a_new_turn() {
    for control_c in [false, true] {
        let mut state = ChatState::test_fixture();
        let (agent_tx, mut agent_rx) = mpsc::channel(4);
        crate::commands::handle_command(
            "compact",
            Vec::new(),
            crate::commands::execution::CommandContext {
                state: &mut state,
                agent_tx: &agent_tx,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            agent_rx.try_recv(),
            Ok(AgentRequest::Compress { .. })
        ));
        let key = if control_c {
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('c'),
                crossterm::event::KeyModifiers::CONTROL,
            )
        } else {
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Esc,
                crossterm::event::KeyModifiers::NONE,
            )
        };
        crate::ui::events::input::handle_key_event(&mut state, key, &agent_tx, None)
            .await
            .unwrap();
        assert!(matches!(agent_rx.try_recv(), Ok(AgentRequest::Abort)));
        assert!(state.compaction_started_at.is_none());
        assert!(!state.is_processing);
        assert!(crate::ui::components::status_line::processing_spinner_line(&state, 80).is_empty());
    }
    let mut state = ChatState::test_fixture();
    let (agent_tx, _agent_rx) = mpsc::channel(4);
    state.compaction_started_at = Some(Instant::now());
    state.active_message_id = Some(1);
    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id: 2,
            kind: StreamStartKind::UserTurn {
                model: "fixture-model".into(),
            },
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert!(state.compaction_started_at.is_none());
}

#[tokio::test]
async fn workspace_git_status_updates_display_and_clears_stale_branch() {
    let mut state = ChatState::test_fixture();
    let (agent_tx, _agent_rx) = mpsc::channel(4);
    let summary = "B:main [*] | C:dev [?]";
    handle_stream_update(
        &mut state,
        StreamMessage::UpdateGitStatus {
            cwd: crate::core::utils::paths::current_dir_cached().clone(),
            status: summary.into(),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert_eq!(state.git_branch.as_deref(), Some(summary));
    assert_eq!(state.git_status.as_deref(), Some(summary));
    let rendered = crate::ui::components::status_line::build_status_lines(&state, 160)
        .into_iter()
        .flat_map(|line| line.spans)
        .map(|span| span.content.into_owned())
        .collect::<String>();
    assert!(rendered.contains(summary), "{rendered}");
    handle_stream_update(
        &mut state,
        StreamMessage::UpdateGitStatus {
            cwd: crate::core::utils::paths::current_dir_cached().clone(),
            status: String::new(),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert!(state.git_branch.is_none());
    assert!(state.git_status.is_none());
}

#[tokio::test]
async fn workspace_git_status_discards_queued_results_from_previous_directory() {
    let mut state = ChatState::test_fixture();
    state.git_branch = Some("current".into());
    state.git_status = Some("current".into());
    let previous = tempfile::tempdir().unwrap();
    let (agent_tx, _agent_rx) = mpsc::channel(4);
    // 模拟旧目录结果在 /cd 完成后才被 UI 消费；不改进程级 cwd。
    for status in ["old-branch [*]", ""] {
        handle_stream_update(
            &mut state,
            StreamMessage::UpdateGitStatus {
                cwd: previous.path().to_path_buf(),
                status: status.into(),
            },
            &agent_tx,
        )
        .await
        .unwrap();
        assert_eq!(state.git_branch.as_deref(), Some("current"));
        assert_eq!(state.git_status.as_deref(), Some("current"));
    }
}

fn bash_card_text(state: &ChatState, entry_idx: usize) -> String {
    let entry = &state.chat_history[entry_idx];
    let blocks = if entry.entry_type == ChatEntryType::AgentGroup {
        crate::ui::components::agent_group_render::render_agent_group(state, entry, 120)
    } else {
        crate::ui::components::agent_task_render::render_agent_task_entry(
            state, entry, 120, entry_idx,
        )
    };
    blocks
        .into_iter()
        .flatten()
        .map(|line| {
            line.spans
                .into_iter()
                .map(|span| span.content.into_owned())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn agent_run_identity_decodes_originating_tool_call_id() {
    let value = serde_json::json!({
        "originating_tool_call_id": "tool-call-7",
    });
    let encoded = value
        .to_string()
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let marker = format!("\u{2063}starcode-run-identity:{encoded}\u{2064}");
    let identity =
        super::decode_agent_run_identity(&marker).expect("identity marker should decode");
    assert_eq!(identity.tool_call_id, "tool-call-7");
}

#[tokio::test]
async fn bash_notifications_render_real_duration_and_results_in_standalone_and_group_cards() {
    use crate::agent::subagent::notification::{
        NotificationStatus, NotificationUsage, TaskNotification,
    };
    use crate::types::{AgentTaskStatus, StreamingChunk};

    let mut state = ChatState::test_fixture();
    state.chat_history.clear();
    let (agent_tx, _agent_rx) = mpsc::channel(4);
    let (stream_tx, mut stream_rx) = mpsc::channel(4);
    for (id, status, expected_status, label, exit_code, output) in [
        (
            "bash-ok",
            NotificationStatus::Completed,
            AgentTaskStatus::Completed,
            crate::core::i18n::t1("agent.done"),
            0,
            "SUCCESS-END",
        ),
        (
            "bash-fail",
            NotificationStatus::Failed,
            AgentTaskStatus::Failed,
            crate::core::i18n::t1("agent.failed"),
            7,
            "FAILURE-END",
        ),
        (
            "bash-stop",
            NotificationStatus::Killed,
            AgentTaskStatus::Killed,
            crate::core::i18n::t1("agent.killed"),
            -1,
            "STOP-END",
        ),
    ] {
        let call_id = format!("{id}-call");
        let call = StarToolCall {
            id: call_id.clone(),
            call_type: "function".into(),
            function: StarToolCallFunction {
                name: "Bash".into(),
                arguments: r#"{"command":"cargo test"}"#.into(),
            },
        };
        state
            .chat_history
            .push(ChatEntry::tool_call("", call.clone()).with_streaming(true));
        handle_tool_result_message(
            &mut state,
            42,
            call,
            ToolResult {
                success: true,
                output: Some(format!("Background task {id}")),
                error: None,
                data: Some(serde_json::json!({"task_id": id})),
                llm_content: None,
            },
        );
        let call_idx = state
            .chat_history
            .iter()
            .position(|entry| {
                entry.entry_type == ChatEntryType::ToolCall
                    && entry.tool_call.as_ref().is_some_and(|tc| tc.id == call_id)
            })
            .unwrap();
        assert!(
            !crate::ui::components::chat_history::render_entry_lines(&state, call_idx, 80)
                .is_empty()
        );
        let notification = TaskNotification {
            task_id: id.into(),
            tool_use_id: Some(call_id.clone()),
            run_id: None,
            status,
            summary: "cargo test".into(),
            result: format!(
                "Command: cargo test\nExit code: {exit_code}\n--- output tail ---\n{output}"
            ),
            usage: NotificationUsage {
                total_tokens: 0,
                tool_uses: 0,
                duration_ms: 4321,
            },
            entries: Vec::new(),
            agent_type: Some("BashTask".into()),
            name: None,
            handoff: None,
        };
        let payload = notification.ui_payload();
        assert!(payload.last_tool_info.is_none());
        assert_eq!(payload.new_sub_entries.len(), 1);
        let chunk = StreamingChunk::agent_task_update(payload);
        // 同时覆盖可选字段的序列化与真实 runtime 转发路径。
        let chunk = serde_json::from_value(serde_json::to_value(chunk).unwrap()).unwrap();
        crate::runtime::stream_chunks::handle_stream_chunk(&stream_tx, 42, chunk).await;
        handle_stream_update(&mut state, stream_rx.recv().await.unwrap(), &agent_tx)
            .await
            .unwrap();
        let info = &state.active_agent_tasks[id];
        assert_eq!(info.status, expected_status);
        assert_eq!(info.elapsed(), std::time::Duration::from_millis(4321));
        for (idx, entry) in state.chat_history.iter().enumerate() {
            if matches!(
                entry.entry_type,
                ChatEntryType::ToolCall | ChatEntryType::ToolResult
            ) && entry
                .tool_call
                .as_ref()
                .is_some_and(|call| call.id == call_id)
            {
                assert_eq!(entry.agent_task_id.as_deref(), Some(id));
                assert!(
                    crate::ui::components::chat_history::render_entry_lines(&state, idx, 80)
                        .is_empty()
                );
            }
        }
        let entry_idx = info.entry_idx;
        let frozen_start = info.started_at;
        let frozen_end = info.finished_at;
        let collapsed = bash_card_text(&state, entry_idx);
        assert!(collapsed.contains("Bash"), "{collapsed}");
        assert!(!collapsed.contains("BashTask"), "{collapsed}");
        assert!(collapsed.contains("cargo test"), "{collapsed}");
        assert!(collapsed.contains("4.3s"), "{collapsed}");
        let expand_hint = if state.chat_history[entry_idx].entry_type == ChatEntryType::AgentGroup {
            crate::core::i18n::t1("agent.bash.group_expand")
        } else {
            crate::core::i18n::t1("agent.bash.expand")
        };
        assert!(collapsed.contains(&expand_hint), "{collapsed}");
        assert!(!collapsed.contains("bash [completed]"));
        assert!(!collapsed.contains("0ms"));
        if expected_status == AgentTaskStatus::Failed {
            assert!(collapsed.contains(output), "{collapsed}");
            assert!(
                collapsed.contains(&format!("Exit code: {exit_code}")),
                "{collapsed}"
            );
        } else {
            assert!(!collapsed.contains(output));
        }

        state.is_transcript_mode = true;
        let expanded = bash_card_text(&state, entry_idx);
        assert!(expanded.contains(&label), "{expanded}");
        assert!(
            expanded.contains(&format!("Exit code: {exit_code}")),
            "{expanded}"
        );
        assert!(expanded.contains(output), "{expanded}");
        assert!(expanded.contains("4.3s"), "{expanded}");
        assert_eq!(state.active_agent_tasks[id].started_at, frozen_start);
        assert_eq!(state.active_agent_tasks[id].finished_at, frozen_end);
        state.is_transcript_mode = false;
    }
    let idx = state.active_agent_tasks["bash-ok"].entry_idx;
    assert_eq!(
        state.chat_history[idx].entry_type,
        ChatEntryType::AgentGroup
    );
    state.is_transcript_mode = true;
    let expanded = bash_card_text(&state, idx);
    for output in ["SUCCESS-END", "FAILURE-END", "STOP-END"] {
        assert!(expanded.contains(output), "{expanded}");
    }
}

/// 后台进程可在启动结果转发前结束，迟到的结果也必须归属到已有任务卡片。
#[tokio::test]
async fn bash_launch_result_after_terminal_notification_stays_linked_to_task() {
    use crate::types::{AgentTaskStatus, AgentTaskUpdatePayload, StreamingChunk};

    let mut state = ChatState::test_fixture();
    state.chat_history.clear();
    let call = StarToolCall {
        id: "bash-call".into(),
        call_type: "function".into(),
        function: StarToolCallFunction {
            name: "Bash".into(),
            arguments: r#"{"command":"cargo test","run_in_background":true}"#.into(),
        },
    };
    state
        .chat_history
        .push(ChatEntry::tool_call("", call.clone()).with_streaming(true));
    let (agent_tx, _agent_rx) = mpsc::channel(4);
    let (stream_tx, mut stream_rx) = mpsc::channel(4);
    let payload = AgentTaskUpdatePayload::new("bash-task", "BashTask")
        .with_description("cargo test")
        .with_status(AgentTaskStatus::Completed)
        .with_async(true)
        .with_originating_tool_call_id(Some(call.id.clone()));
    let chunk = StreamingChunk::agent_task_update(payload);
    crate::runtime::stream_chunks::handle_stream_chunk(&stream_tx, 42, chunk).await;
    handle_stream_update(&mut state, stream_rx.recv().await.unwrap(), &agent_tx)
        .await
        .unwrap();

    handle_tool_result_message(
        &mut state,
        42,
        call.clone(),
        ToolResult {
            success: true,
            output: Some("Background task bash-task".into()),
            error: None,
            data: Some(serde_json::json!({"task_id": "bash-task"})),
            llm_content: None,
        },
    );
    let entries: Vec<_> = state
        .chat_history
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.tool_call.as_ref().is_some_and(|tc| tc.id == call.id))
        .collect();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].1.entry_type, ChatEntryType::ToolResult);
    for (idx, entry) in entries {
        assert_eq!(entry.agent_task_id.as_deref(), Some("bash-task"));
        assert!(!entry.is_streaming.unwrap_or(false));
        assert!(
            crate::ui::components::chat_history::render_entry_lines(&state, idx, 80).is_empty()
        );
    }
    assert_eq!(
        state.active_agent_tasks["bash-task"].status,
        AgentTaskStatus::Completed
    );
    state.is_transcript_mode = true;
    let result_idx = state
        .chat_history
        .iter()
        .position(|entry| entry.entry_type == ChatEntryType::ToolResult)
        .unwrap();
    assert!(
        !crate::ui::components::chat_history::render_entry_lines(&state, result_idx, 80).is_empty()
    );
}

#[test]
fn bash_output_queries_share_the_task_card_without_hiding_errors_or_transcripts() {
    let notify = |state: &mut ChatState, task_id: &str| {
        handle_agent_task_update(
            state,
            AgentTaskUpdateArgs {
                task_id: task_id.into(),
                agent_type: "BashTask".into(),
                description: "cargo test".into(),
                status: crate::types::AgentTaskStatus::Failed,
                tool_use_count: 0,
                tokens: 0,
                duration_ms: Some(4321),
                is_async: true,
                is_resolved: true,
                is_error: true,
                last_tool_info: None,
                name: None,
                task_description: None,
                new_sub_entries: Vec::new(),
                sub_entries_is_snapshot: false,
                handoff_summary: None,
            },
        );
    };
    for tool_name in ["BashTaskOutput", "TaskOutput"] {
        for notification_first in [false, true] {
            for grouped in [false, true] {
                for success in [false, true] {
                    let mut state = ChatState::test_fixture();
                    state.chat_history.clear();
                    if grouped {
                        notify(&mut state, "bash-sibling");
                    }
                    if notification_first {
                        notify(&mut state, "bash-target");
                    }
                    let call = StarToolCall {
                        id: "output-query-call".into(),
                        call_type: "function".into(),
                        function: StarToolCallFunction {
                            name: tool_name.into(),
                            arguments: r#"{"task_id":"bash-target","block":true}"#.into(),
                        },
                    };
                    let call_idx = state.chat_history.len();
                    state
                        .chat_history
                        .push(ChatEntry::tool_call("", call.clone()).with_streaming(true));
                    // 等待中的查询不是成功回执，即使已有任务卡也不能提前吞掉。
                    assert!(!crate::ui::components::chat_history::render_entry_lines(
                        &state, call_idx, 80,
                    )
                    .is_empty());
                    handle_tool_result_message(
                        &mut state,
                        42,
                        call.clone(),
                        ToolResult {
                            success,
                            output: Some("QUERY-OUTPUT".into()),
                            error: (!success).then(|| "QUERY-ERROR".into()),
                            data: None,
                            llm_content: None,
                        },
                    );
                    let result_idx = call_idx + 1;
                    let following_idx = state.chat_history.len();
                    state
                        .chat_history
                        .push(ChatEntry::assistant("FOLLOWING-TEXT"));
                    let _ = crate::ui::components::chat_history::render_chat_lines(&mut state, 80);
                    if !notification_first {
                        assert!(state.last_item_heights[call_idx] > 0);
                        assert!(state.last_item_heights[result_idx] > 0);
                        state.streaming_height_floor.insert(call_idx, 12);
                        state.last_rendered_stream_key.insert(call_idx, (0, 0, 0));
                        notify(&mut state, "bash-target");
                        for idx in [call_idx, result_idx, following_idx] {
                            assert!(!state.rendered_cache.contains_key(&idx));
                            assert!(state.virtual_list.is_dirty(idx));
                        }
                        assert!(!state.streaming_height_floor.contains_key(&call_idx));
                        assert!(!state.last_rendered_stream_key.contains_key(&call_idx));
                    }
                    let task_idx = state.active_agent_tasks["bash-target"].entry_idx;
                    // 并组只在最近一条聊天条目就是子代理卡片时发生：两次通知之间
                    // 若已插入查询的调用/结果或主代理回复，则另起新卡而不是并入旧组。
                    assert_eq!(
                        state.chat_history[task_idx].entry_type,
                        if grouped && notification_first {
                            ChatEntryType::AgentGroup
                        } else {
                            ChatEntryType::AgentTask
                        },
                    );
                    let _ = crate::ui::components::chat_history::render_chat_lines(&mut state, 80);
                    for idx in [call_idx, result_idx] {
                        assert_eq!(state.last_item_heights[idx] == 0, success);
                        // 查询的调用 ID 不冒充来源 Bash 调用，也不改变其原始身份。
                        assert_eq!(state.chat_history[idx].agent_task_id, None);
                        assert_eq!(
                            state.chat_history[idx].tool_call.as_ref().unwrap().id,
                            call.id
                        );
                    }
                    assert!(state.last_item_heights[following_idx] > 0);
                    let count = state.chat_history.len();
                    notify(&mut state, "bash-target");
                    assert_eq!(state.chat_history.len(), count);
                    state.is_transcript_mode = true;
                    state.clear_cache();
                    let text: String =
                        crate::ui::components::chat_history::render_chat_lines(&mut state, 80)
                            .iter()
                            .flat_map(|line| &line.spans)
                            .map(|span| span.content.as_ref())
                            .collect();
                    assert!(text.contains(tool_name), "{text}");
                    assert!(
                        text.contains(if success {
                            "QUERY-OUTPUT"
                        } else {
                            "QUERY-ERROR"
                        }),
                        "{text}"
                    );
                    assert!(text.contains("FOLLOWING-TEXT"), "{text}");
                }
            }
        }
    }
}

#[tokio::test]
async fn bash_terminal_without_duration_or_results_does_not_invent_zero_ms_or_expand_hint() {
    use crate::types::{AgentTaskStatus, AgentTaskUpdatePayload, StreamingChunk};
    let mut state = ChatState::test_fixture();
    let (agent_tx, _agent_rx) = mpsc::channel(4);
    let (stream_tx, mut stream_rx) = mpsc::channel(4);
    for id in ["bash-empty-a", "bash-empty-b"] {
        let chunk = StreamingChunk::agent_task_update(
            AgentTaskUpdatePayload::new(id, "BashTask")
                .with_description("cargo test")
                .with_status(AgentTaskStatus::Completed)
                .with_async(true),
        );
        // 旧生产者省略新增字段时仍能解码。
        let json = serde_json::to_value(chunk).unwrap();
        assert!(json.get("agent_duration_ms").is_none());
        assert!(json.get("agent_sub_entries_is_snapshot").is_none());
        let chunk = serde_json::from_value(json).unwrap();
        crate::runtime::stream_chunks::handle_stream_chunk(&stream_tx, 42, chunk).await;
        handle_stream_update(&mut state, stream_rx.recv().await.unwrap(), &agent_tx)
            .await
            .unwrap();
        let info = &state.active_agent_tasks[id];
        assert!(info.elapsed().is_zero());
        let idx = info.entry_idx;
        let collapsed = bash_card_text(&state, idx);
        assert!(!collapsed.contains("0ms"), "{collapsed}");
        assert!(!collapsed.contains("()"), "{collapsed}");
        assert!(!collapsed.contains("ctrl+o"), "{collapsed}");
        state.is_transcript_mode = true;
        let expanded = bash_card_text(&state, idx);
        assert!(
            expanded.contains(&crate::core::i18n::t1("agent.done")),
            "{expanded}"
        );
        state.is_transcript_mode = false;
    }
}

#[tokio::test]
async fn retry_status_survives_request_phases_and_clears_on_usable_output() {
    let (tx, _rx) = mpsc::channel(4);
    let mut state = ChatState::test_fixture();
    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id: 42,
            kind: StreamStartKind::UserTurn {
                model: "test".into(),
            },
        },
        &tx,
    )
    .await
    .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::RetryStatus {
            message_id: 42,
            status: "Retry 1/3 in 2s — Network Error".into(),
        },
        &tx,
    )
    .await
    .unwrap();
    for event in [
        "provider_request_started",
        "provider_response_headers",
        "provider_first_byte",
        "model_first_chunk",
    ] {
        handle_stream_update(
            &mut state,
            StreamMessage::Trace {
                message_id: 42,
                event: event.into(),
                payload: serde_json::json!({}),
            },
            &tx,
        )
        .await
        .unwrap();
        assert!(state.active_retry_status.is_some(), "{event}");
    }
    for update in [
        StreamMessage::TextDelta {
            message_id: 42,
            content: " \n".into(),
        },
        StreamMessage::ReasoningDelta {
            message_id: 42,
            content: "".into(),
        },
        StreamMessage::Thinking {
            message_id: 42,
            content: " ".into(),
        },
        StreamMessage::Content {
            message_id: 42,
            content: "".into(),
        },
        StreamMessage::ToolCalls {
            message_id: 42,
            tool_calls: vec![],
        },
    ] {
        handle_stream_update(&mut state, update, &tx).await.unwrap();
        assert!(state.active_retry_status.is_some());
    }
    for update in [
        StreamMessage::TextDelta {
            message_id: 42,
            content: "answer".into(),
        },
        StreamMessage::ReasoningDelta {
            message_id: 42,
            content: "reasoning".into(),
        },
        StreamMessage::Thinking {
            message_id: 42,
            content: "thinking".into(),
        },
        StreamMessage::Content {
            message_id: 42,
            content: "answer".into(),
        },
        StreamMessage::ToolCalls {
            message_id: 42,
            tool_calls: vec![agent_tool_call()],
        },
    ] {
        handle_stream_update(&mut state, StreamMessage::Trace {
            message_id: 42, event: "agent_status".into(), payload: serde_json::json!({
                "phase": "llm_retry", "status": "retrying", "message": "Retrying 2/3 — Thinking Timeout",
            }),
        }, &tx).await.unwrap();
        assert_eq!(
            state.active_retry_status.as_deref(),
            Some("Retrying 2/3 — Thinking Timeout")
        );
        handle_stream_update(&mut state, update, &tx).await.unwrap();
        assert!(state.active_retry_status.is_none());
    }
}

#[tokio::test]
async fn retry_status_finishes_and_late_progress_cannot_revive_it() {
    let (tx, _rx) = mpsc::channel(4);
    for terminal in [
        StreamMessage::Done { message_id: 42 },
        StreamMessage::Error {
            message_id: 42,
            error: "connection refused".into(),
        },
    ] {
        let mut state = ChatState::test_fixture();
        handle_stream_update(
            &mut state,
            StreamMessage::Start {
                message_id: 42,
                kind: StreamStartKind::UserTurn {
                    model: "test".into(),
                },
            },
            &tx,
        )
        .await
        .unwrap();
        state.active_retry_status = Some("retry".into());
        handle_stream_update(&mut state, terminal, &tx)
            .await
            .unwrap();
        assert!(state.active_retry_status.is_none());
        handle_stream_update(
            &mut state,
            StreamMessage::RetryStatus {
                message_id: 42,
                status: "late retry".into(),
            },
            &tx,
        )
        .await
        .unwrap();
        handle_stream_update(
            &mut state,
            StreamMessage::Trace {
                message_id: 42,
                event: "agent_status".into(),
                payload: serde_json::json!({
                    "phase": "llm_retry", "status": "retrying", "message": "late retry",
                }),
            },
            &tx,
        )
        .await
        .unwrap();
        assert!(state.active_retry_status.is_none());
        handle_stream_update(
            &mut state,
            StreamMessage::Start {
                message_id: 43,
                kind: StreamStartKind::UserTurn {
                    model: "test".into(),
                },
            },
            &tx,
        )
        .await
        .unwrap();
        state.active_retry_status = Some("new retry".into());
        handle_stream_update(
            &mut state,
            StreamMessage::TextDelta {
                message_id: 42,
                content: "late output".into(),
            },
            &tx,
        )
        .await
        .unwrap();
        assert_eq!(state.active_retry_status.as_deref(), Some("new retry"));
        for late_terminal in [
            StreamMessage::Done { message_id: 41 },
            StreamMessage::Error {
                message_id: 41,
                error: "late failure".into(),
            },
        ] {
            handle_stream_update(&mut state, late_terminal, &tx)
                .await
                .unwrap();
            assert_eq!(state.active_retry_status.as_deref(), Some("new retry"));
            assert_eq!(state.active_message_id, Some(43));
            assert!(state.is_processing);
        }
        handle_stream_update(
            &mut state,
            StreamMessage::Start {
                message_id: 44,
                kind: StreamStartKind::UserTurn {
                    model: "test".into(),
                },
            },
            &tx,
        )
        .await
        .unwrap();
        assert!(state.active_retry_status.is_none());
        state.cancelling_since = Some(Instant::now());
        handle_stream_update(
            &mut state,
            StreamMessage::RetryStatus {
                message_id: 44,
                status: "cancelled retry".into(),
            },
            &tx,
        )
        .await
        .unwrap();
        assert!(state.active_retry_status.is_none());
        state.cancelling_since = None;
        state.is_awaiting_confirmation = true;
        handle_stream_update(
            &mut state,
            StreamMessage::RetryStatus {
                message_id: 44,
                status: "hidden by approval".into(),
            },
            &tx,
        )
        .await
        .unwrap();
        assert!(state.active_retry_status.is_none());
    }
}

#[tokio::test]
async fn background_stop_result_reports_success_finished_and_failure() {
    let (agent_tx, _agent_rx) = mpsc::channel(2);
    let mut state = ChatState::test_fixture();
    for (result, expected) in [
        (
            Ok(true),
            crate::core::i18n::t1("agent.stop.requested").replace("{task}", "agent-a"),
        ),
        (
            Ok(false),
            crate::core::i18n::t1("agent.stop.not_cancellable").replace("{task}", "agent-a"),
        ),
        (
            Err("registry unavailable".to_string()),
            crate::core::i18n::t1("agent.stop.failed")
                .replace("{task}", "agent-a")
                .replace("{error}", "registry unavailable"),
        ),
    ] {
        state.toast_queue.clear();
        handle_stream_update(
            &mut state,
            StreamMessage::BackgroundAgentStopResult {
                task_id: "agent-a".into(),
                result,
            },
            &agent_tx,
        )
        .await
        .unwrap();
        assert_eq!(state.toast_queue.len(), 1);
        assert_eq!(state.toast_queue[0].message, expected);
    }
}

#[tokio::test]
async fn text_deltas_clear_completed_analysis_and_preserve_repeated_text() {
    let mut state = ChatState::test_fixture();
    state.chat_history.clear();
    state
        .chat_history
        .push(ChatEntry::assistant("").with_streaming(true));
    state.stream_targets.insert(42, 0);
    state.current_status_line = Some("Status: Analyzing task complexity...".into());
    let (tx, _rx) = mpsc::channel(4);
    for content in ["正文段落。", "正文段落。"] {
        handle_stream_update(
            &mut state,
            StreamMessage::TextDelta {
                message_id: 42,
                content: content.into(),
            },
            &tx,
        )
        .await
        .unwrap();
    }
    assert!(state.current_status_line.is_none());
    assert_eq!(state.chat_history[0].content, "正文段落。正文段落。");
    state.current_status_line = Some("Waiting for approval".into());
    clear_stale_retry_status(&mut state);
    assert_eq!(
        state.current_status_line.as_deref(),
        Some("Waiting for approval")
    );
}

async fn assert_stream_output_preserves_inserted_entries(output: StreamMessage, task_count: usize) {
    let mut state = ChatState::test_fixture();
    state.chat_history.clear();
    let (tx, _rx) = mpsc::channel(4);
    for update in [
        StreamMessage::Start {
            message_id: 42,
            kind: StreamStartKind::UserTurn {
                model: "test".into(),
            },
        },
        StreamMessage::Content {
            message_id: 42,
            content: "Before tool".into(),
        },
        StreamMessage::ToolCalls {
            message_id: 42,
            tool_calls: vec![agent_tool_call()],
        },
    ] {
        handle_stream_update(&mut state, update, &tx).await.unwrap();
    }
    let occupied_idx = state.chat_history.len();
    assert_eq!(state.stream_targets.get(&42), Some(&occupied_idx));
    assert_eq!(state.chat_history[0].is_streaming, Some(false));
    if task_count == 0 {
        // 模拟用户消息占用 ToolCalls 预留给下一段助手输出的位置。
        state.chat_history.push(ChatEntry::user("Inserted user"));
    } else {
        for i in 0..task_count {
            handle_stream_update(
                &mut state,
                StreamMessage::AgentTaskUpdate {
                    message_id: 42,
                    originating_tool_call_id: Some("agent-call".into()),
                    task_id: format!("worker-{i}"),
                    agent_type: "Explore".into(),
                    description: "scan".into(),
                    status: crate::types::AgentTaskStatus::Running,
                    tool_use_count: 1,
                    tokens: 12,
                    is_async: true,
                    is_resolved: false,
                    is_error: false,
                    last_tool_info: Some("Reading config".into()),
                    name: None,
                    task_description: None,
                    duration_ms: None,
                    new_sub_entries: Vec::new(),
                    sub_entries_is_snapshot: false,
                    handoff_summary: None,
                },
                &tx,
            )
            .await
            .unwrap();
        }
    }
    let expected_type = match task_count {
        0 => ChatEntryType::User,
        1 => ChatEntryType::AgentTask,
        _ => ChatEntryType::AgentGroup,
    };
    assert_eq!(state.chat_history[occupied_idx].entry_type, expected_type);
    assert_eq!(state.stream_targets.get(&42), Some(&occupied_idx));
    let before = state.chat_history.clone();
    let reasoning = matches!(
        &output,
        StreamMessage::ReasoningDelta { .. } | StreamMessage::Thinking { .. }
    );
    let assistant_idx = state.chat_history.len();
    for _ in 0..2 {
        handle_stream_update(&mut state, output.clone(), &tx)
            .await
            .unwrap();
    }
    for (idx, prior) in before.iter().enumerate() {
        let entry = &state.chat_history[idx];
        assert_eq!(entry.content, prior.content, "{expected_type:?} content");
        assert_eq!(
            entry.reasoning_content, prior.reasoning_content,
            "{expected_type:?} reasoning"
        );
        assert_eq!(entry.reasoning_started_at, prior.reasoning_started_at);
        assert_eq!(entry.is_streaming, prior.is_streaming);
        assert_eq!(entry.entry_type, prior.entry_type);
    }
    assert_eq!(state.chat_history.len(), assistant_idx + 1);
    assert_eq!(state.stream_targets.get(&42), Some(&assistant_idx));
    let entry = &state.chat_history[assistant_idx];
    assert_eq!(entry.entry_type, ChatEntryType::Assistant);
    assert_eq!(entry.is_streaming, Some(true));
    assert_eq!(entry.content, if reasoning { "" } else { "AfterAfter" });
    assert_eq!(
        entry.reasoning_content.as_deref(),
        reasoning.then_some("AfterAfter")
    );
    assert_eq!(entry.reasoning_started_at.is_some(), reasoning);
    for task in state.active_agent_tasks.values() {
        assert_eq!(task.entry_idx, occupied_idx);
        assert_eq!(task.tool_use_count, 1);
        assert_eq!(task.tokens, 12);
    }
    // 后续正文仍接在同一助手块；Done 必须照常冻结 reasoning 并结束 streaming。
    handle_stream_update(
        &mut state,
        StreamMessage::TextDelta {
            message_id: 42,
            content: " tail".into(),
        },
        &tx,
    )
    .await
    .unwrap();
    assert_eq!(state.chat_history.len(), assistant_idx + 1);
    assert_eq!(
        state.chat_history[assistant_idx].content,
        if reasoning {
            " tail"
        } else {
            "AfterAfter tail"
        }
    );
    state.auto_continue_enabled = false;
    handle_stream_update(&mut state, StreamMessage::Done { message_id: 42 }, &tx)
        .await
        .unwrap();
    let entry = &state.chat_history[assistant_idx];
    assert_eq!(entry.is_streaming, Some(false));
    assert_eq!(entry.reasoning_finished_elapsed_ms.is_some(), reasoning);
    assert!(state.complete_task_message_ids.contains(&42));
}

#[tokio::test]
async fn content_stream_output_preserves_inserted_entries() {
    for task_count in [1, 2, 0] {
        assert_stream_output_preserves_inserted_entries(
            StreamMessage::Content {
                message_id: 42,
                content: "After".into(),
            },
            task_count,
        )
        .await;
    }
}

#[tokio::test]
async fn text_delta_stream_output_preserves_inserted_entries() {
    for task_count in [1, 2, 0] {
        assert_stream_output_preserves_inserted_entries(
            StreamMessage::TextDelta {
                message_id: 42,
                content: "After".into(),
            },
            task_count,
        )
        .await;
    }
}

#[tokio::test]
async fn reasoning_delta_stream_output_preserves_inserted_entries() {
    for task_count in [1, 2, 0] {
        assert_stream_output_preserves_inserted_entries(
            StreamMessage::ReasoningDelta {
                message_id: 42,
                content: "After".into(),
            },
            task_count,
        )
        .await;
    }
}

#[tokio::test]
async fn thinking_stream_output_preserves_inserted_entries() {
    for task_count in [1, 2, 0] {
        assert_stream_output_preserves_inserted_entries(
            StreamMessage::Thinking {
                message_id: 42,
                content: "After".into(),
            },
            task_count,
        )
        .await;
    }
}

#[tokio::test]
async fn stream_output_only_reuses_last_streaming_assistant() {
    for output in [
        StreamMessage::Content {
            message_id: 42,
            content: "After".into(),
        },
        StreamMessage::TextDelta {
            message_id: 42,
            content: "After".into(),
        },
        StreamMessage::ReasoningDelta {
            message_id: 42,
            content: "After".into(),
        },
        StreamMessage::Thinking {
            message_id: 42,
            content: "After".into(),
        },
    ] {
        for scenario in [
            "streaming",
            "finished",
            "user_after",
            "other_target",
            "missing",
        ] {
            let mut state = ChatState::test_fixture();
            state.chat_history.clear();
            let (tx, _rx) = mpsc::channel(4);
            handle_stream_update(
                &mut state,
                StreamMessage::Start {
                    message_id: 42,
                    kind: StreamStartKind::UserTurn {
                        model: "test".into(),
                    },
                },
                &tx,
            )
            .await
            .unwrap();
            if scenario != "missing" {
                state.chat_history.push(
                    ChatEntry::assistant("Before")
                        .with_streaming(scenario != "finished")
                        .with_reasoning("Prior"),
                );
            }
            match scenario {
                "user_after" => state.chat_history.push(ChatEntry::user("Inserted user")),
                "other_target" => {
                    state.stream_targets.insert(42, 1);
                }
                "missing" => {
                    state.stream_targets.remove(&42);
                }
                _ => {}
            }
            let before = state.chat_history.clone();
            let expected_idx = if scenario == "streaming" {
                0
            } else {
                state.chat_history.len()
            };
            let reasoning = matches!(
                &output,
                StreamMessage::ReasoningDelta { .. } | StreamMessage::Thinking { .. }
            );
            for _ in 0..2 {
                handle_stream_update(&mut state, output.clone(), &tx)
                    .await
                    .unwrap();
            }
            if scenario == "missing" {
                assert!(state.chat_history.is_empty());
                assert!(!state.stream_targets.contains_key(&42));
                continue;
            }
            if scenario != "streaming" {
                for (entry, prior) in state.chat_history.iter().zip(&before) {
                    assert_eq!(entry.content, prior.content, "{scenario}");
                    assert_eq!(
                        entry.reasoning_content, prior.reasoning_content,
                        "{scenario}"
                    );
                    assert_eq!(entry.is_streaming, prior.is_streaming, "{scenario}");
                }
            }
            assert_eq!(state.stream_targets.get(&42), Some(&expected_idx));
            assert_eq!(state.chat_history.len(), expected_idx + 1, "{scenario}");
            let entry = &state.chat_history[expected_idx];
            assert_eq!(entry.entry_type, ChatEntryType::Assistant);
            assert_eq!(entry.is_streaming, Some(true));
            let (expected_content, expected_reasoning) = match (scenario == "streaming", reasoning)
            {
                (true, false) => ("BeforeAfterAfter", Some("Prior")),
                (true, true) => ("Before", Some("PriorAfterAfter")),
                (false, false) => ("AfterAfter", None),
                (false, true) => ("", Some("AfterAfter")),
            };
            assert_eq!(entry.content, expected_content, "{scenario}");
            assert_eq!(
                entry.reasoning_content.as_deref(),
                expected_reasoning,
                "{scenario}"
            );
        }
    }
}

#[tokio::test]
async fn tool_only_response_clears_completed_analysis() {
    let mut state = ChatState::test_fixture();
    state.chat_history.clear();
    state
        .chat_history
        .push(ChatEntry::assistant("").with_streaming(true));
    state.stream_targets.insert(42, 0);
    state.current_status_line = Some("Analyzing task complexity...".into());
    let (tx, _rx) = mpsc::channel(4);
    let calls = StreamMessage::ToolCalls {
        message_id: 42,
        tool_calls: vec![agent_tool_call()],
    };

    handle_stream_update(&mut state, calls.clone(), &tx)
        .await
        .unwrap();
    assert!(!state
        .current_status_line
        .as_deref()
        .is_some_and(|status| status.contains("Analyzing task complexity")));
    assert!(state
        .chat_history
        .iter()
        .any(|entry| entry.entry_type == ChatEntryType::ToolCall));

    state.current_status_line = Some("Waiting for approval".into());
    handle_stream_update(&mut state, calls, &tx).await.unwrap();
    assert_eq!(
        state.current_status_line.as_deref(),
        Some("Waiting for approval")
    );
}

#[tokio::test]
async fn withdrawal_waits_for_runtime_and_preserves_draft_and_history() {
    let mut state = ChatState::test_fixture();
    state.chat_history.clear();
    let mut entry = ChatEntry::user("pending requirement");
    entry.group_id = Some("user-message:42".into());
    state.chat_history.push(entry);
    state
        .chat_history
        .push(ChatEntry::assistant("still working"));
    state
        .steered_user_messages
        .push((42, "pending requirement".into()));
    state.textarea.insert_str("draft");
    crate::ui::events::clipboard_paste::sync_input_from_textarea(&mut state);
    let (tx, _rx) = mpsc::channel(4);

    handle_stream_update(
        &mut state,
        StreamMessage::MessageWithdrawal {
            message_id: 42,
            withdrawn: false,
        },
        &tx,
    )
    .await
    .unwrap();
    assert_eq!(state.chat_history[0].content, "pending requirement");
    assert_eq!(state.input, "draft");

    state
        .steered_user_messages
        .push((42, "pending requirement".into()));
    handle_stream_update(
        &mut state,
        StreamMessage::MessageWithdrawal {
            message_id: 42,
            withdrawn: true,
        },
        &tx,
    )
    .await
    .unwrap();
    assert_eq!(state.chat_history.len(), 1);
    assert_eq!(state.chat_history[0].content, "still working");
    assert_eq!(state.input, "pending requirement\ndraft");
    assert!(state.steered_user_messages.is_empty());
}

#[tokio::test]
async fn image_attachment_survives_steering_withdrawal_and_resubmission() {
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 3)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let image = crate::types::ImageAttachment::from_bytes(png.get_ref()).unwrap();
    let mut state = ChatState::test_fixture();
    state.is_processing = true;
    state.current_model = "vision-test".into();
    let (tx, mut rx) = mpsc::channel(8);
    crate::ui::app::logic::enqueue_user_input(
        &mut state,
        crate::types::UserInput {
            text: "look at this".into(),
            images: vec![image.clone()],
            intent: crate::types::InputIntent::Literal,
        },
        &tx,
    )
    .await
    .unwrap();
    let AgentRequest::SendUserInput { message_id, input } = rx.recv().await.unwrap() else {
        panic!("expected attachment request")
    };
    assert_eq!(input.images, vec![image.clone()]);
    assert_eq!(
        state.chat_history.last().unwrap().images,
        vec![image.clone()]
    );
    state.textarea.insert_str("existing draft");
    handle_stream_update(
        &mut state,
        StreamMessage::MessageWithdrawal {
            message_id,
            withdrawn: true,
        },
        &tx,
    )
    .await
    .unwrap();
    let restored =
        crate::ui::state::prepare_user_input(&state.input, &state.paste_segments).unwrap();
    assert_eq!(restored.images, vec![image]);
    assert!(restored.text.contains("look at this"));
    assert!(restored.text.contains("existing draft"));
    assert!(!state
        .chat_history
        .iter()
        .any(|entry| entry.entry_type == ChatEntryType::User));
}

use super::*;
use crate::types::StarToolCallFunction;

/// 打开模型面板前应先用磁盘缓存把列表填上，而不是先画一个假 loading。
///
/// 回归点：列表为空时 UI 立刻置 `awaiting_models`，用户每次开面板都被闪一下
/// "Loading models..."，可 `ListModels { force: false }` 走的是便宜路径，
/// 命中磁盘缓存时几乎立刻返回 —— 那个转圈状态并不代表任何真实的网络等待。
#[test]
fn seeding_from_disk_cache_fills_the_list_before_any_request() {
    let path = std::env::temp_dir().join(format!(
        "star-seed-models-{}-seedtest.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);

    let cached = vec![
        crate::types::ModelInfo::new("space-bunny-free", "opencode"),
        crate::types::ModelInfo::new("deepseek-v4-pro", "opencode"),
    ];
    crate::agent::model_cache::save_to_path(&path, "opencode", &cached);

    let mut state = ChatState::new();
    assert!(
        state.available_models.is_empty(),
        "precondition: list starts empty"
    );

    let hit = crate::agent::model_cache::load_from_path(&path, "opencode")
        .expect("cache written a moment ago must load");
    apply_models_to_state(&mut state, &hit.models, Some(hit.age_secs));

    assert_eq!(
        state.available_models,
        vec![
            "space-bunny-free".to_string(),
            "deepseek-v4-pro".to_string()
        ],
        "panel must be able to render a real list immediately"
    );
    assert_eq!(
        state.model_provider_map.get("deepseek-v4-pro"),
        Some(&"opencode".to_string()),
        "provider map must be populated too"
    );
    // 有缓存可显示时就不该再标 loading，否则又会闪一下假转圈；
    // 面板上的 "List cached Xh ago" 也依赖这个年龄。
    assert!(
        state.models_list_age_secs().is_some(),
        "cache age must be recorded so the panel can say how old the list is"
    );

    let _ = std::fs::remove_file(&path);
}

/// 已有列表时不该被磁盘缓存覆盖 —— 用户刚拉过的新列表比旧缓存新。
#[test]
fn seeding_never_overwrites_an_existing_list() {
    let path = std::env::temp_dir().join(format!(
        "star-seed-models-{}-nooverwrite.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    crate::agent::model_cache::save_to_path(
        &path,
        "opencode",
        &[crate::types::ModelInfo::new("stale-model", "opencode")],
    );

    let mut state = ChatState::new();
    apply_models_to_state(
        &mut state,
        &[crate::types::ModelInfo::new("fresh-model", "opencode")],
        None,
    );

    assert!(
        !seed_models_from_disk_cache(&mut state, "opencode"),
        "seeding must report no-op when a list is already present, \
             and must not consult the real user cache file in a test"
    );
    assert_eq!(state.available_models, vec!["fresh-model".to_string()]);

    let _ = std::fs::remove_file(&path);
}

/// 配置就绪的会话收到启动预取的模型列表，不能自动弹模型选择面板。
///
/// 回归点：启动时 runtime 会对 worker 发一次非强制的 ListModels 预取（把
/// 真实上下文窗口喂给压缩策略），结果一到就命中 ModelsList 分支的
/// fallback —— 此前它不看 `current_model` 是否已有值，无条件 `open_palette`
/// —— 表现为「一启动就弹设置弹窗」，配置明明是好的。
#[tokio::test]
async fn startup_prefetch_does_not_open_the_model_palette_when_model_is_set() {
    let mut state = ChatState::new();
    state.current_model = "glowp/glm-5.3-flash".to_string();
    let (agent_tx, _agent_rx) = mpsc::channel(1);

    handle_stream_update(
        &mut state,
        StreamMessage::ModelsList {
            models: vec![crate::types::ModelInfo::new("glowp/glm-5.3-flash", "glowp")],
            cache_age_secs: Some(3600),
        },
        &agent_tx,
    )
    .await
    .unwrap();

    assert!(
        !state.is_palette_open(),
        "configured session must not get a model palette popped up on startup"
    );
    assert_eq!(
        state.current_model, "glowp/glm-5.3-flash",
        "prefetch must not clear the configured model"
    );
}

/// fallback 仍要服务它的本职场景：provider 切换后模型待选（current_model 为
/// 空），列表一到就该把 Model 面板摆到用户面前。
#[tokio::test]
async fn provider_switch_awaiting_model_still_opens_the_palette() {
    let mut state = ChatState::new();
    state.current_model = String::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);

    handle_stream_update(
        &mut state,
        StreamMessage::ModelsList {
            models: vec![crate::types::ModelInfo::new("new-model", "other-provider")],
            cache_age_secs: None,
        },
        &agent_tx,
    )
    .await
    .unwrap();

    assert!(
        state.is_palette_open(),
        "empty current_model means the user is mid provider switch; palette must open"
    );
    assert!(
        matches!(
            state.palette_mode,
            crate::ui::state::palette::PaletteMode::Model
        ),
        "the auto-opened palette must be in Model mode"
    );
}

fn agent_tool_call() -> StarToolCall {
    StarToolCall {
        id: "agent-call".to_string(),
        call_type: "function".to_string(),
        function: StarToolCallFunction {
            name: "Agent".to_string(),
            arguments: r#"{"description":"scan"}"#.to_string(),
        },
    }
}

fn async_agent_launch_result() -> ToolResult {
    ToolResult {
        success: true,
        output: Some(String::new()),
        error: None,
        data: Some(serde_json::json!({
            "status": "async_launched",
            "agent_id": "worker-1",
            "agent_type": "Explore",
            "description": "scan",
        })),
        llm_content: None,
    }
}

fn runtime_acknowledgement(
    ui_revision: u64,
    outcome: crate::core::context_policy::RuntimeSettingOutcome,
    requested_context: crate::core::context_policy::ContextWindowSelection,
    effective_tokens: u32,
) -> RuntimeSettingsAcknowledgement {
    use crate::core::context_policy::{ContextWindowSource, ResolvedContextPolicy};
    use crate::runtime::messages::{
        ActiveRuntimeSettings, RequestedRuntimeSettings, RuntimeModelSelection,
        RuntimeSettingsSnapshot,
    };

    let policy = ResolvedContextPolicy {
        selection: requested_context,
        nominal_tokens: requested_context.as_fixed().unwrap_or(effective_tokens),
        effective_tokens,
        source: ContextWindowSource::FixedSelection,
        outcome,
        reason: (outcome == crate::core::context_policy::RuntimeSettingOutcome::Degraded)
            .then(|| "provider cap".to_string()),
        pre_send_threshold: effective_tokens * 80 / 100,
        budget_nudge_threshold: effective_tokens * 90 / 100,
        compact_max_tokens: effective_tokens * 75 / 100,
        compact_target_tokens: effective_tokens / 2,
    };
    let model = RuntimeModelSelection {
        model: "test-model".to_string(),
        provider_id: Some("test-provider".to_string()),
    };
    RuntimeSettingsAcknowledgement {
        ui_revision,
        outcome,
        snapshot: RuntimeSettingsSnapshot {
            runtime_revision: ui_revision,
            requested: RequestedRuntimeSettings {
                model: model.clone(),
                context_window: requested_context,
                thinking_effort: crate::types::ThinkingEffort::Medium,
            },
            active: ActiveRuntimeSettings {
                model,
                context_policy: policy,
                thinking_effort: crate::types::ThinkingEffort::Medium,
            },
        },
        reason: None,
    }
}

fn confirmed_context_tokens(state: &ChatState) -> u32 {
    state
        .confirmed_runtime_settings
        .as_ref()
        .expect("confirmed runtime settings")
        .active
        .context_policy
        .effective_tokens
}

/// 回归：模型切换失败时状态栏必须**指名道姓**。
///
/// 真实事故：用户在模型面板选了模型，什么都没发生，状态栏也没给出任何线索 ——
/// 只在日志深处有一条没人会看的记录。原来的文案是泛泛的
/// "Runtime settings not applied"，用户看不出是模型没切过去，更看不出为什么。
///
/// 判据用 worker 报回来的 `requested` vs `active`：切换没成时前者停在用户选的
/// 模型、后者仍是原来的那个。
#[tokio::test]
async fn a_failed_model_switch_says_which_model_and_why() {
    use crate::core::context_policy::{ContextWindowSelection, RuntimeSettingOutcome};

    crate::core::i18n::reset_for_tests();
    let mut state = ChatState::test_fixture();
    let selection = ContextWindowSelection::default();

    // requested = 用户选的 deepseek；active = 仍然生效的旧模型 —— 切换没成。
    let mut ack = runtime_acknowledgement(1, RuntimeSettingOutcome::Failed, selection, 100_000);
    ack.reason = Some("Provider 'magpie' is not configured.".to_string());
    ack.snapshot.requested.model.model = "deepseek-v4.1-flash".to_string();
    ack.snapshot.requested.model.provider_id = Some("magpie".to_string());
    ack.snapshot.active.model.model = "some-other-model".to_string();
    ack.snapshot.active.model.provider_id = Some("yunjunet".to_string());

    apply_runtime_settings_acknowledgement(&mut state, ack);

    let line = state.current_status_line.expect("失败必须留下状态栏文案");
    assert!(
        line.contains("deepseek-v4.1-flash"),
        "必须点名没切过去的那个模型：{line}"
    );
    assert!(line.contains("magpie"), "必须给出原因：{line}");
}

/// 反向：切换成功（requested == active）时不该被说成"模型切换失败"。
/// context / thinking 之类设置出问题仍走原来那条泛化文案。
#[tokio::test]
async fn a_failed_context_setting_is_not_reported_as_a_model_switch_failure() {
    use crate::core::context_policy::{ContextWindowSelection, RuntimeSettingOutcome};

    let mut state = ChatState::new();
    let mut ack = runtime_acknowledgement(
        1,
        RuntimeSettingOutcome::Failed,
        ContextWindowSelection::default(),
        100_000,
    );
    ack.reason = Some("Context window size must be greater than zero.".to_string());

    apply_runtime_settings_acknowledgement(&mut state, ack);

    let line = state.current_status_line.expect("失败必须留下状态栏文案");
    assert!(
        !line.contains("test-model"),
        "模型其实没变，不该被说成模型切换失败：{line}"
    );
    assert!(line.contains("Runtime settings not applied"), "{line}");
}

#[tokio::test]
async fn initial_runtime_acknowledgement_hydrates_active_settings() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let acknowledgement = runtime_acknowledgement(
        0,
        crate::core::context_policy::RuntimeSettingOutcome::Applied,
        crate::core::context_policy::ContextWindowSelection::Fixed(1_000_000),
        1_000_000,
    );

    handle_stream_update(
        &mut state,
        StreamMessage::RuntimeSettingsAcknowledged(acknowledgement),
        &agent_tx,
    )
    .await
    .unwrap();

    assert_eq!(state.current_model, "test-model");
    assert_eq!(state.thinking_effort, crate::types::ThinkingEffort::Medium);
    assert_eq!(
        state
            .confirmed_runtime_settings
            .as_ref()
            .expect("initial snapshot")
            .active
            .context_policy
            .effective_tokens,
        1_000_000
    );
}

#[tokio::test]
async fn configured_providers_update_metadata_without_overwriting_confirmed_runtime_state() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let acknowledgement = runtime_acknowledgement(
        0,
        crate::core::context_policy::RuntimeSettingOutcome::Applied,
        crate::core::context_policy::ContextWindowSelection::Fixed(1_000_000),
        1_000_000,
    );
    handle_stream_update(
        &mut state,
        StreamMessage::RuntimeSettingsAcknowledged(acknowledgement),
        &agent_tx,
    )
    .await
    .unwrap();
    let confirmed = state.confirmed_runtime_settings.clone();
    let model = state.current_model.clone();
    let provider = state.current_provider_id.clone();
    let effort = state.thinking_effort.clone();

    handle_stream_update(
        &mut state,
        StreamMessage::ConfiguredProviders(vec!["disk-provider".to_string()]),
        &agent_tx,
    )
    .await
    .unwrap();

    assert!(state
        .configured_providers
        .iter()
        .any(|provider| provider == "disk-provider"));
    assert_eq!(state.current_model, model);
    assert_eq!(state.current_provider_id, provider);
    assert_eq!(state.thinking_effort, effort);
    assert_eq!(state.confirmed_runtime_settings, confirmed);
}

#[test]
fn acknowledgement_keeps_newer_pending_intent() {
    let mut state = ChatState::new();
    state.begin_runtime_settings_update(
        None,
        Some(crate::core::context_policy::ContextWindowSelection::Fixed(
            1_000_000,
        )),
        None,
    );
    state.begin_runtime_settings_update(
        None,
        Some(crate::core::context_policy::ContextWindowSelection::Fixed(
            2_000_000,
        )),
        None,
    );

    apply_runtime_settings_acknowledgement(
        &mut state,
        runtime_acknowledgement(
            1,
            crate::core::context_policy::RuntimeSettingOutcome::Applied,
            crate::core::context_policy::ContextWindowSelection::Fixed(1_000_000),
            1_000_000,
        ),
    );

    assert_eq!(state.pending_runtime_settings.len(), 1);
    assert_eq!(
        state
            .requested_runtime_settings
            .as_ref()
            .expect("latest requested intent")
            .context_window,
        crate::core::context_policy::ContextWindowSelection::Fixed(2_000_000)
    );
    assert!(state.confirmed_runtime_settings.is_none());
}

#[test]
fn rejected_acknowledgement_preserves_requested_intent_and_active_snapshot() {
    let mut state = ChatState::new();
    apply_runtime_settings_acknowledgement(
        &mut state,
        runtime_acknowledgement(
            0,
            crate::core::context_policy::RuntimeSettingOutcome::Applied,
            crate::core::context_policy::ContextWindowSelection::Fixed(200_000),
            200_000,
        ),
    );
    let mutation = state.begin_runtime_settings_update(
        None,
        Some(crate::core::context_policy::ContextWindowSelection::Fixed(
            2_000_000,
        )),
        None,
    );
    state.runtime_settings_persistence = Some(RuntimeSettingsPersistence::Pending {
        ui_revision: mutation.ui_revision,
    });

    apply_runtime_settings_acknowledgement(
        &mut state,
        runtime_acknowledgement(
            mutation.ui_revision,
            crate::core::context_policy::RuntimeSettingOutcome::Rejected,
            crate::core::context_policy::ContextWindowSelection::Fixed(200_000),
            200_000,
        ),
    );

    assert!(state.pending_runtime_settings.is_empty());
    assert_eq!(
        state
            .requested_runtime_settings
            .as_ref()
            .expect("preserved requested intent")
            .context_window,
        crate::core::context_policy::ContextWindowSelection::Fixed(2_000_000)
    );
    assert_eq!(confirmed_context_tokens(&state), 200_000);
    assert!(state.runtime_settings_persistence.is_none());
}

#[test]
fn degraded_acknowledgement_preserves_requested_capacity_and_active_limit() {
    let mut state = ChatState::new();
    let mutation = state.begin_runtime_settings_update(
        None,
        Some(crate::core::context_policy::ContextWindowSelection::Fixed(
            2_000_000,
        )),
        None,
    );

    apply_runtime_settings_acknowledgement(
        &mut state,
        runtime_acknowledgement(
            mutation.ui_revision,
            crate::core::context_policy::RuntimeSettingOutcome::Degraded,
            crate::core::context_policy::ContextWindowSelection::Fixed(2_000_000),
            1_000_000,
        ),
    );

    let snapshot = state
        .confirmed_runtime_settings
        .as_ref()
        .expect("degraded active snapshot");
    assert_eq!(
        snapshot.requested.context_window.as_fixed(),
        Some(2_000_000)
    );
    assert_eq!(snapshot.active.context_policy.effective_tokens, 1_000_000);
    assert_eq!(
        state
            .requested_runtime_settings
            .as_ref()
            .expect("requested state")
            .context_window,
        crate::core::context_policy::ContextWindowSelection::Fixed(2_000_000)
    );
    assert_eq!(
        state
            .last_runtime_settings_ack
            .as_ref()
            .map(|ack| ack.outcome),
        Some(crate::core::context_policy::RuntimeSettingOutcome::Degraded)
    );
}

#[test]
fn stale_persistence_and_legacy_acknowledgement_cannot_overwrite_revisioned_state() {
    let mut state = ChatState::new();
    let mutation = state.begin_runtime_settings_update(
        None,
        Some(crate::core::context_policy::ContextWindowSelection::Fixed(
            1_000_000,
        )),
        None,
    );
    apply_runtime_settings_acknowledgement(
        &mut state,
        runtime_acknowledgement(
            mutation.ui_revision,
            crate::core::context_policy::RuntimeSettingOutcome::Applied,
            crate::core::context_policy::ContextWindowSelection::Fixed(1_000_000),
            1_000_000,
        ),
    );
    apply_runtime_settings_persistence(&mut state, mutation.ui_revision, None);
    assert!(matches!(
        state.runtime_settings_persistence,
        Some(RuntimeSettingsPersistence::Saved { ui_revision: 1 })
    ));

    apply_runtime_settings_persistence(&mut state, 0, Some("old failure".to_string()));
    apply_runtime_settings_acknowledgement(
        &mut state,
        runtime_acknowledgement(
            0,
            crate::core::context_policy::RuntimeSettingOutcome::Applied,
            crate::core::context_policy::ContextWindowSelection::Fixed(200_000),
            200_000,
        ),
    );

    assert_eq!(confirmed_context_tokens(&state), 1_000_000);
    assert!(matches!(
        state.runtime_settings_persistence,
        Some(RuntimeSettingsPersistence::Saved { ui_revision: 1 })
    ));
}

#[test]
fn persistence_result_does_not_change_confirmed_runtime_settings() {
    let mut state = ChatState::new();
    let mutation = state.begin_runtime_settings_update(
        None,
        Some(crate::core::context_policy::ContextWindowSelection::Fixed(
            1_000_000,
        )),
        None,
    );
    apply_runtime_settings_acknowledgement(
        &mut state,
        runtime_acknowledgement(
            mutation.ui_revision,
            crate::core::context_policy::RuntimeSettingOutcome::Applied,
            crate::core::context_policy::ContextWindowSelection::Fixed(1_000_000),
            1_000_000,
        ),
    );
    let snapshot = state.confirmed_runtime_settings.clone();

    apply_runtime_settings_persistence(
        &mut state,
        mutation.ui_revision,
        Some("disk full".to_string()),
    );

    assert_eq!(state.confirmed_runtime_settings, snapshot);
    assert!(matches!(
        state.runtime_settings_persistence,
        Some(RuntimeSettingsPersistence::Failed { ui_revision: 1, ref reason })
            if reason == "disk full"
    ));
}

#[test]
fn fast_transition_commits_only_on_matching_successful_acknowledgement() {
    use crate::runtime::messages::RuntimeModelSelection;
    use crate::ui::state::store::PendingFastModeTransition;

    let mut state = ChatState::new();
    let mutation = state.begin_runtime_settings_update_with_persistence(
        Some(RuntimeModelSelection {
            model: "fast-model".to_string(),
            provider_id: Some("fast-provider".to_string()),
        }),
        None,
        None,
        crate::runtime::messages::RuntimeSettingsPersistencePolicy::SessionOnly,
    );
    state.pending_fast_mode_transition = Some(PendingFastModeTransition {
        ui_revision: mutation.ui_revision,
        enabled: true,
        previous_model: Some(RuntimeModelSelection {
            model: "original-model".to_string(),
            provider_id: Some("original-provider".to_string()),
        }),
        target_model: RuntimeModelSelection {
            model: "fast-model".to_string(),
            provider_id: Some("fast-provider".to_string()),
        },
    });

    apply_runtime_settings_acknowledgement(
        &mut state,
        runtime_acknowledgement(
            mutation.ui_revision,
            crate::core::context_policy::RuntimeSettingOutcome::Applied,
            crate::core::context_policy::ContextWindowSelection::Fixed(200_000),
            200_000,
        ),
    );

    assert!(state.fast_mode);
    assert_eq!(
        state.fast_mode_prev_model,
        Some(RuntimeModelSelection {
            model: "original-model".to_string(),
            provider_id: Some("original-provider".to_string()),
        })
    );
    assert!(state.pending_fast_mode_transition.is_none());
}

#[test]
fn superseded_fast_transition_clears_only_its_transition_and_keeps_newer_intent() {
    use crate::runtime::messages::RuntimeModelSelection;
    use crate::ui::state::store::PendingFastModeTransition;

    let mut state = ChatState::new();
    let fast = state.begin_runtime_settings_update_with_persistence(
        Some(RuntimeModelSelection {
            model: "fast-model".to_string(),
            provider_id: Some("fast-provider".to_string()),
        }),
        None,
        None,
        crate::runtime::messages::RuntimeSettingsPersistencePolicy::SessionOnly,
    );
    state.pending_fast_mode_transition = Some(PendingFastModeTransition {
        ui_revision: fast.ui_revision,
        enabled: true,
        previous_model: Some(RuntimeModelSelection {
            model: "original-model".to_string(),
            provider_id: Some("original-provider".to_string()),
        }),
        target_model: RuntimeModelSelection {
            model: "fast-model".to_string(),
            provider_id: Some("fast-provider".to_string()),
        },
    });
    let newer = state.begin_runtime_settings_update_with_persistence(
        None,
        Some(crate::core::context_policy::ContextWindowSelection::Fixed(
            1_000_000,
        )),
        None,
        crate::runtime::messages::RuntimeSettingsPersistencePolicy::SessionOnly,
    );

    apply_runtime_settings_acknowledgement(
        &mut state,
        runtime_acknowledgement(
            fast.ui_revision,
            crate::core::context_policy::RuntimeSettingOutcome::Superseded,
            crate::core::context_policy::ContextWindowSelection::Fixed(200_000),
            200_000,
        ),
    );

    assert!(!state.fast_mode);
    assert!(state.fast_mode_prev_model.is_none());
    assert!(state.pending_fast_mode_transition.is_none());
    assert_eq!(state.pending_runtime_settings.len(), 1);
    assert_eq!(
        state
            .pending_runtime_settings
            .front()
            .map(|mutation| mutation.ui_revision),
        Some(newer.ui_revision)
    );
    assert_eq!(
        state
            .requested_runtime_settings
            .as_ref()
            .expect("newer requested intent")
            .context_window,
        crate::core::context_policy::ContextWindowSelection::Fixed(1_000_000)
    );
    assert!(state.confirmed_runtime_settings.is_none());
}

#[test]
fn failed_fast_transition_keeps_existing_fast_mode_and_restore_target() {
    use crate::runtime::messages::RuntimeModelSelection;
    use crate::ui::state::store::PendingFastModeTransition;

    let mut state = ChatState::new();
    state.fast_mode = true;
    state.fast_mode_prev_model = Some(RuntimeModelSelection {
        model: "original-model".to_string(),
        provider_id: Some("original-provider".to_string()),
    });
    let mutation = state.begin_runtime_settings_update_with_persistence(
        Some(RuntimeModelSelection {
            model: "new-fast-model".to_string(),
            provider_id: Some("fast-provider".to_string()),
        }),
        None,
        None,
        crate::runtime::messages::RuntimeSettingsPersistencePolicy::SessionOnly,
    );
    state.pending_fast_mode_transition = Some(PendingFastModeTransition {
        ui_revision: mutation.ui_revision,
        enabled: false,
        previous_model: None,
        target_model: RuntimeModelSelection {
            model: "original-model".to_string(),
            provider_id: Some("original-provider".to_string()),
        },
    });

    apply_runtime_settings_acknowledgement(
        &mut state,
        runtime_acknowledgement(
            mutation.ui_revision,
            crate::core::context_policy::RuntimeSettingOutcome::Failed,
            crate::core::context_policy::ContextWindowSelection::Fixed(200_000),
            200_000,
        ),
    );

    assert!(state.fast_mode);
    assert_eq!(
        state.fast_mode_prev_model,
        Some(RuntimeModelSelection {
            model: "original-model".to_string(),
            provider_id: Some("original-provider".to_string()),
        })
    );
    assert!(state.pending_fast_mode_transition.is_none());
}

#[test]
fn stale_acknowledgement_cannot_commit_a_fast_transition() {
    use crate::runtime::messages::RuntimeModelSelection;
    use crate::ui::state::store::PendingFastModeTransition;

    let mut state = ChatState::new();
    let newer = state.begin_runtime_settings_update_with_persistence(
        None,
        Some(crate::core::context_policy::ContextWindowSelection::Fixed(
            1_000_000,
        )),
        None,
        crate::runtime::messages::RuntimeSettingsPersistencePolicy::SessionOnly,
    );
    state.pending_fast_mode_transition = Some(PendingFastModeTransition {
        ui_revision: newer.ui_revision,
        enabled: true,
        previous_model: None,
        target_model: RuntimeModelSelection {
            model: "fast-model".to_string(),
            provider_id: Some("fast-provider".to_string()),
        },
    });
    state.last_runtime_settings_ack = Some(runtime_acknowledgement(
        newer.ui_revision,
        crate::core::context_policy::RuntimeSettingOutcome::Applied,
        crate::core::context_policy::ContextWindowSelection::Fixed(200_000),
        200_000,
    ));

    apply_runtime_settings_acknowledgement(
        &mut state,
        runtime_acknowledgement(
            newer.ui_revision.saturating_sub(1),
            crate::core::context_policy::RuntimeSettingOutcome::Applied,
            crate::core::context_policy::ContextWindowSelection::Fixed(200_000),
            200_000,
        ),
    );

    assert!(!state.fast_mode);
    assert_eq!(
        state
            .pending_fast_mode_transition
            .as_ref()
            .map(|transition| transition.ui_revision),
        Some(newer.ui_revision)
    );
}

#[test]
fn sync_agent_results_use_real_identity_and_keep_original_transcript() {
    for success in [true, false] {
        let mut state = ChatState::test_fixture();
        state.chat_history.clear();
        let call = agent_tool_call();
        state
            .chat_history
            .push(ChatEntry::tool_call("Agent", call.clone()).with_streaming(true));
        let mut other = call.clone();
        other.id = "another-call-with-same-description".into();
        state
            .chat_history
            .push(ChatEntry::tool_call("Agent", other));
        state.streaming_height_floor.insert(0, 12);
        handle_agent_task_update(
            &mut state,
            AgentTaskUpdateArgs {
                duration_ms: None,
                task_id: "worker-1".into(),
                agent_type: "Explore".into(),
                description: "scan".into(),
                status: if success {
                    crate::types::AgentTaskStatus::Completed
                } else {
                    crate::types::AgentTaskStatus::Failed
                },
                tool_use_count: 2,
                tokens: 400,
                is_async: false,
                is_resolved: true,
                is_error: !success,
                last_tool_info: Some("short reason".into()),
                name: None,
                task_description: None,
                new_sub_entries: Vec::new(),
                sub_entries_is_snapshot: false,
                handoff_summary: None,
            },
        );
        agent_task::bind_agent_tool_call(&mut state, &call.id, "worker-1");
        assert!(crate::ui::components::chat_history::render_entry_lines(&state, 0, 80).is_empty());
        assert!(!state.streaming_height_floor.contains_key(&0));
        assert_eq!(state.chat_history[1].agent_task_id, None);
        handle_tool_result_message(
            &mut state,
            1,
            call.clone(),
            ToolResult {
                success,
                output: Some("FULL_ORIGINAL_RESULT".into()),
                error: (!success).then(|| "FULL_ORIGINAL_ERROR".into()),
                data: Some(
                    serde_json::json!({"agent_id":"worker-1", "status": if success {"sync_completed"} else {"failed"}}),
                ),
                llm_content: None,
            },
        );
        for (idx, entry) in state.chat_history.iter().enumerate() {
            if matches!(
                entry.entry_type,
                ChatEntryType::ToolCall | ChatEntryType::ToolResult
            ) && entry.tool_call.as_ref().is_some_and(|c| c.id == call.id)
            {
                assert_eq!(entry.agent_task_id.as_deref(), Some("worker-1"));
                assert!(
                    crate::ui::components::chat_history::render_entry_lines(&state, idx, 80)
                        .is_empty()
                );
            }
        }
        let _ = crate::ui::components::chat_history::render_chat_lines(&mut state, 80);
        assert_eq!(state.last_item_heights[0], 0);
        state.is_transcript_mode = true;
        state.clear_cache();
        let text: String = crate::ui::components::chat_history::render_chat_lines(&mut state, 80)
            .iter()
            .flat_map(|line| &line.spans)
            .map(|span| span.content.as_ref())
            .collect();
        assert!(text.contains("FULL_ORIGINAL"), "{text}");
    }
}

#[test]
fn agent_without_task_record_remains_visible_and_shell_groups_stay_separate() {
    let mut state = ChatState::test_fixture();
    state.chat_history.clear();
    state
        .chat_history
        .push(ChatEntry::tool_call("Agent", agent_tool_call()));
    agent_task::bind_agent_tool_call(&mut state, "agent-call", "missing-task");
    assert!(!crate::ui::components::chat_history::render_entry_lines(&state, 0, 80).is_empty());
    for (id, kind) in [
        ("agent-a", "Explore"),
        ("bash-a", "BashTask"),
        ("agent-b", "Explore"),
        ("bash-b", "BashTask"),
    ] {
        handle_agent_task_update(
            &mut state,
            AgentTaskUpdateArgs {
                duration_ms: None,
                task_id: id.into(),
                agent_type: kind.into(),
                description: "same title".into(),
                status: crate::types::AgentTaskStatus::Running,
                tool_use_count: 0,
                tokens: 0,
                is_async: true,
                is_resolved: false,
                is_error: false,
                last_tool_info: None,
                name: None,
                task_description: None,
                new_sub_entries: Vec::new(),
                sub_entries_is_snapshot: false,
                handoff_summary: None,
            },
        );
    }
    assert_eq!(
        state.active_agent_tasks["agent-a"].entry_idx,
        state.active_agent_tasks["agent-b"].entry_idx
    );
    assert_eq!(
        state.active_agent_tasks["bash-a"].entry_idx,
        state.active_agent_tasks["bash-b"].entry_idx
    );
    assert_ne!(
        state.active_agent_tasks["agent-a"].entry_idx,
        state.active_agent_tasks["bash-a"].entry_idx
    );
}

#[test]
fn async_launch_result_does_not_reset_progress_or_resurrect_finished_agent() {
    for status in [
        crate::types::AgentTaskStatus::Running,
        crate::types::AgentTaskStatus::Completed,
    ] {
        let mut state = ChatState::test_fixture();
        state.chat_history.clear();
        state
            .chat_history
            .push(ChatEntry::tool_call("Agent", agent_tool_call()));
        handle_agent_task_update(
            &mut state,
            AgentTaskUpdateArgs {
                duration_ms: None,
                task_id: "worker-1".to_string(),
                agent_type: "Explore".to_string(),
                description: "scan".to_string(),
                status: status.clone(),
                tool_use_count: 3,
                tokens: 400,
                is_async: true,
                is_resolved: false,
                is_error: false,
                last_tool_info: None,
                name: None,
                task_description: None,
                new_sub_entries: Vec::new(),
                sub_entries_is_snapshot: false,
                handoff_summary: None,
            },
        );
        handle_tool_result_message(
            &mut state,
            1,
            agent_tool_call(),
            async_agent_launch_result(),
        );
        let info = &state.active_agent_tasks["worker-1"];
        assert_eq!(info.status, status);
        assert_eq!(info.tool_use_count, 3);
        assert_eq!(info.tokens, 400);
        assert_eq!(
            state.background_agent_rows().is_empty(),
            status == crate::types::AgentTaskStatus::Completed,
        );
    }
}

/// 覆盖真实后台启动分支：调用壳删除、单任务升级成组和进度重放均不能丢失原始范围。
#[tokio::test]
async fn delegated_scope_survives_background_launch_grouping_and_terminal_replay() {
    use crate::types::{AgentTaskStatus, AgentTaskUpdatePayload};

    for launch_status in ["async_launched", "fork_launched"] {
        for snapshot_first in [false, true] {
            let mut state = ChatState::test_fixture();
            let scope = "只核实发送点与接收点。\n到 handler 为止，不进入 provider。";
            let prompt = "Exact main requirement; stop at the receiving handler.";
            for (id, args, expected) in [
                (
                    "worker-1",
                    serde_json::json!({"scope": scope, "prompt": "unused background"}),
                    scope,
                ),
                (
                    "worker-2",
                    serde_json::json!({"scope": "  ", "prompt": prompt}),
                    prompt,
                ),
            ] {
                let mut call = agent_tool_call();
                call.id = format!("source-{id}");
                call.function.arguments = args.to_string();
                state
                    .chat_history
                    .push(ChatEntry::tool_call("", call.clone()));
                if snapshot_first {
                    apply_agent_payload(
                        &mut state,
                        AgentTaskUpdatePayload::new(id, "Explore")
                            .with_status(AgentTaskStatus::Running)
                            .with_description("short label")
                            .with_async(true),
                    )
                    .await;
                }
                let mut result = async_agent_launch_result();
                result.data.as_mut().unwrap()["status"] = launch_status.into();
                result.data.as_mut().unwrap()["agent_id"] = id.into();
                handle_tool_result_message(&mut state, 42, call, result);
                assert!(
                    state
                        .chat_history
                        .iter()
                        .all(|entry| entry.tool_call.is_none()),
                    "后台启动后原始调用壳已被删除"
                );
                let info = &state.active_agent_tasks[id];
                assert_eq!(
                    state.chat_history[info.entry_idx]
                        .agent_delegated_scopes
                        .get(id)
                        .map(String::as_str),
                    Some(expected)
                );
            }
            let idx = state.active_agent_tasks["worker-1"].entry_idx;
            assert_eq!(idx, state.active_agent_tasks["worker-2"].entry_idx);
            assert_eq!(
                state.chat_history[idx].entry_type,
                ChatEntryType::AgentGroup
            );
            assert_eq!(state.chat_history[idx].agent_delegated_scopes.len(), 2);

            for status in [
                AgentTaskStatus::Running,
                AgentTaskStatus::Completed,
                AgentTaskStatus::Completed,
            ] {
                apply_agent_payload(
                    &mut state,
                    AgentTaskUpdatePayload::new("worker-1", "Explore")
                        .with_status(status)
                        .with_description("changed summary")
                        .with_task_description(Some("changed task description".into()))
                        .with_async(true)
                        .with_sub_entries_snapshot(vec![ChatEntry::assistant("progress")]),
                )
                .await;
                assert_eq!(
                    state.chat_history[idx].agent_delegated_scopes["worker-1"],
                    scope
                );
            }
            // 新字段可往返保存；旧历史没有该字段仍然可以读取。
            let mut json = serde_json::to_value(&state.chat_history[idx]).unwrap();
            let restored: ChatEntry = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(
                restored.agent_delegated_scopes,
                state.chat_history[idx].agent_delegated_scopes
            );
            state.chat_history[idx] = restored;
            json.as_object_mut()
                .unwrap()
                .remove("agent_delegated_scopes");
            assert!(serde_json::from_value::<ChatEntry>(json)
                .unwrap()
                .agent_delegated_scopes
                .is_empty());

            for (id, expected, excluded) in
                [("worker-1", scope, prompt), ("worker-2", prompt, scope)]
            {
                state.viewing_agent_task_id = Some(id.into());
                for width in [24, 44, 96] {
                    let lines =
                        crate::ui::components::chat_history::render_teammate_view(&state, width)
                            .unwrap();
                    let text: String = lines
                        .iter()
                        .flat_map(|line| &line.spans)
                        .flat_map(|span| span.content.chars())
                        .filter(|ch| !ch.is_whitespace())
                        .collect();
                    let compact = |s: &str| {
                        s.chars()
                            .filter(|ch| !ch.is_whitespace())
                            .collect::<String>()
                    };
                    assert!(text.contains(&compact(expected)), "width={width}: {text}");
                    assert!(
                        !text.contains(&compact(excluded)),
                        "不能串用另一个任务的范围"
                    );
                    assert!(text.contains("Frommain"), "width={width}: {text}");
                }
            }
        }
    }
}

#[test]
fn async_agent_launch_remaps_indices_before_follow_up_updates() {
    let mut state = ChatState::new();
    state.chat_history.clear();
    state.chat_history.push(ChatEntry::assistant("before"));
    state
        .chat_history
        .push(ChatEntry::tool_call("Agent", agent_tool_call()).with_streaming(true));
    state
        .chat_history
        .push(ChatEntry::new(ChatEntryType::ToolConfirmation, String::new()).with_streaming(false));
    state
        .chat_history
        .push(ChatEntry::assistant("after").with_streaming(true));
    state.stream_targets.insert(42, 3);
    state.message_start_indices.insert(42, 1);
    state.pending_confirmation_entry_idx = Some(2);
    state.preview_last_entry_idx = Some(3);
    state.chat_list_state.select(Some(3));
    state.expanded_thinking_indices.insert(3);
    state.last_item_heights = vec![5, 7, 11, 13];
    state.virtual_list.resize(4);
    for (idx, height) in [5, 7, 11, 13].into_iter().enumerate() {
        state.virtual_list.set_height(idx, height);
    }
    state.total_rendered_lines = state.virtual_list.total_lines();
    state.rendered_cache.insert(1, (7, Vec::new()));
    state.rendered_cache.insert(3, (13, Vec::new()));
    state.last_rendered_stream_key.insert(3, (1, 2, 3));
    state.streaming_height_floor.insert(3, 13);

    handle_tool_result_message(
        &mut state,
        42,
        agent_tool_call(),
        async_agent_launch_result(),
    );

    assert_eq!(state.chat_history.len(), 4);
    assert_eq!(state.stream_targets.get(&42), Some(&4));
    assert_eq!(state.message_start_indices.get(&42), Some(&1));
    assert_eq!(state.pending_confirmation_entry_idx, Some(1));
    assert_eq!(state.preview_last_entry_idx, Some(2));
    assert_eq!(state.chat_list_state.selected(), Some(2));
    assert_eq!(
        state.expanded_thinking_indices,
        std::collections::HashSet::from([2])
    );
    assert_eq!(state.last_item_heights, vec![5, 11, 13]);
    assert_eq!(state.virtual_list.len(), 3);
    assert_eq!(state.total_rendered_lines, 29);
    assert!(!state.rendered_cache.contains_key(&1));
    assert!(state.rendered_cache.contains_key(&2));
    assert_eq!(state.last_rendered_stream_key.get(&2), Some(&(1, 2, 3)));
    assert_eq!(state.streaming_height_floor.get(&2), Some(&13));
    assert_eq!(state.active_agent_tasks["worker-1"].entry_idx, 3);
    assert_eq!(state.chat_history[3].entry_type, ChatEntryType::AgentTask);

    handle_content_message(&mut state, 42, " updated");
    assert_eq!(state.chat_history[4].content, " updated");
    assert_eq!(state.chat_history[2].content, "after");

    handle_agent_task_update(
        &mut state,
        AgentTaskUpdateArgs {
            duration_ms: None,
            task_id: "worker-1".to_string(),
            agent_type: "Explore".to_string(),
            description: "scan".to_string(),
            status: crate::types::AgentTaskStatus::Running,
            tool_use_count: 1,
            tokens: 12,
            is_async: true,
            is_resolved: false,
            is_error: false,
            last_tool_info: Some("Reading config".to_string()),
            name: None,
            task_description: Some("scan".to_string()),
            new_sub_entries: Vec::new(),
            sub_entries_is_snapshot: false,
            handoff_summary: None,
        },
    );

    assert_eq!(state.active_agent_tasks["worker-1"].entry_idx, 3);
    assert_eq!(state.chat_history[3].agent_tool_use_count, Some(1));
    assert_eq!(
        state.chat_history[3].agent_last_tool_info.as_deref(),
        Some("Reading config")
    );
}

#[test]
fn tool_result_insert_before_agent_keeps_progress_on_its_own_card() {
    let mut state = ChatState::test_fixture();
    state.chat_history.clear();
    let mut call = agent_tool_call();
    call.function.name = "Read".into();
    state
        .chat_history
        .push(ChatEntry::tool_call("Read", call.clone()).with_streaming(true));
    handle_agent_task_update(
        &mut state,
        AgentTaskUpdateArgs {
            duration_ms: None,
            task_id: "worker-1".into(),
            agent_type: "Explore".into(),
            description: "scan".into(),
            status: crate::types::AgentTaskStatus::Running,
            tool_use_count: 0,
            tokens: 0,
            is_async: true,
            is_resolved: false,
            is_error: false,
            last_tool_info: None,
            name: None,
            task_description: None,
            new_sub_entries: Vec::new(),
            sub_entries_is_snapshot: false,
            handoff_summary: None,
        },
    );
    assert_eq!(state.active_agent_tasks["worker-1"].entry_idx, 1);
    handle_tool_result_message(
        &mut state,
        42,
        call,
        ToolResult {
            success: true,
            output: Some("read ok".into()),
            error: None,
            data: None,
            llm_content: None,
        },
    );
    assert_eq!(state.chat_history[1].entry_type, ChatEntryType::ToolResult);
    assert_eq!(state.active_agent_tasks["worker-1"].entry_idx, 2);
    handle_agent_task_update(
        &mut state,
        AgentTaskUpdateArgs {
            duration_ms: None,
            task_id: "worker-1".into(),
            agent_type: "Explore".into(),
            description: "scan".into(),
            status: crate::types::AgentTaskStatus::Running,
            tool_use_count: 1,
            tokens: 12,
            is_async: true,
            is_resolved: false,
            is_error: false,
            last_tool_info: Some("Reading config".into()),
            name: None,
            task_description: None,
            new_sub_entries: Vec::new(),
            sub_entries_is_snapshot: false,
            handoff_summary: None,
        },
    );
    assert_eq!(state.chat_history[2].agent_tool_use_count, Some(1));
    assert_eq!(
        state.chat_history[2].agent_task_id.as_deref(),
        Some("worker-1")
    );
    assert_eq!(state.chat_history[1].entry_type, ChatEntryType::ToolResult);
}

async fn apply_agent_payload(state: &mut ChatState, payload: crate::types::AgentTaskUpdatePayload) {
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let (stream_tx, mut stream_rx) = mpsc::channel(1);
    let chunk = crate::types::StreamingChunk::agent_task_update(payload);
    // 同时覆盖序列化与 runtime/UI 透传，防止快照标志在中间层丢失。
    let value = serde_json::to_value(chunk).unwrap();
    let chunk = serde_json::from_value(value).unwrap();
    crate::runtime::stream_chunks::handle_stream_chunk(&stream_tx, 42, chunk).await;
    handle_stream_update(state, stream_rx.recv().await.unwrap(), &agent_tx)
        .await
        .unwrap();
}

/// 走真实更新入口，确保详情缓存覆盖乱序结果、重复增量、等长快照和清空。
#[tokio::test]
async fn teammate_cache_refreshes_for_incremental_results_and_snapshot_replacement() {
    use crate::types::{AgentTaskStatus, AgentTaskUpdatePayload};
    use crate::ui::components::chat_history::{render_chat_lines, render_teammate_view};

    let mut state = ChatState::test_fixture();
    let call = StarToolCall {
        id: "cached-call".into(),
        call_type: "function".into(),
        function: StarToolCallFunction {
            name: "Read".into(),
            arguments: r#"{"file_path":"src/lib.rs"}"#.into(),
        },
    };
    let update = || {
        AgentTaskUpdatePayload::new("cached-agent", "Explore").with_status(AgentTaskStatus::Running)
    };
    apply_agent_payload(
        &mut state,
        update().with_sub_entries(vec![
            ChatEntry::assistant("original"),
            ChatEntry::tool_call("", call.clone()).with_streaming(true),
            ChatEntry::assistant("later text"),
        ]),
    )
    .await;
    // 冻结抬头时间，使重复回放的缓存复用断言不依赖墙钟。
    let info = state.active_agent_tasks.get_mut("cached-agent").unwrap();
    info.started_at = std::time::Instant::now() + std::time::Duration::from_secs(60);
    state.enter_teammate_view("cached-agent");
    state.expanded_tool_call_ids.insert(call.id.clone());
    let first = render_chat_lines(&mut state, 80);
    assert_eq!(*first, render_teammate_view(&state, 80).unwrap());
    let result = ChatEntry::tool_result(
        "",
        call.clone(),
        ToolResult {
            success: true,
            output: Some("completed result".into()),
            error: None,
            data: None,
            llm_content: None,
        },
    );
    apply_agent_payload(&mut state, update().with_sub_entries(vec![result.clone()])).await;
    let completed = render_chat_lines(&mut state, 80);
    assert_eq!(*completed, render_teammate_view(&state, 80).unwrap());
    assert_ne!(*first, *completed);
    assert!(completed
        .iter()
        .any(|line| line.to_string().contains("completed result")));
    // 重复结果不应清空或重建已经匹配的正文。
    apply_agent_payload(&mut state, update().with_sub_entries(vec![result])).await;
    assert!(std::rc::Rc::ptr_eq(
        &completed,
        &render_chat_lines(&mut state, 80)
    ));

    // 任务在未被查看时更新，切回后仍必须刷新对应缓存。
    state.exit_teammate_view();
    for text in ["new text", "new body"] {
        apply_agent_payload(
            &mut state,
            update().with_sub_entries_snapshot(vec![ChatEntry::assistant(text)]),
        )
        .await;
        state.enter_teammate_view("cached-agent");
        let lines = render_chat_lines(&mut state, 80);
        assert_eq!(*lines, render_teammate_view(&state, 80).unwrap());
        assert!(lines.iter().any(|line| line.to_string().contains(text)));
        state.exit_teammate_view();
    }
    apply_agent_payload(&mut state, update().with_sub_entries_snapshot(Vec::new())).await;
    state.enter_teammate_view("cached-agent");
    let empty = render_chat_lines(&mut state, 80);
    assert_eq!(*empty, render_teammate_view(&state, 80).unwrap());
    assert!(!empty
        .iter()
        .any(|line| line.to_string().contains("new body")));
}

/// 计数经过真实 chunk/runtime/UI 通道：在途调用不能被已完成次数的零值掩盖。
#[tokio::test]
async fn teammate_header_distinguishes_running_tools_from_completed_results() {
    use crate::types::{AgentTaskStatus, AgentTaskUpdatePayload};

    let mut state = ChatState::test_fixture();
    let call = |id: &str| StarToolCall {
        id: id.into(),
        call_type: "function".into(),
        function: StarToolCallFunction {
            name: "Bash".into(),
            arguments: r#"{"command":"cargo check"}"#.into(),
        },
    };
    let a = call("running-a");
    let b = call("running-b");
    let header = |state: &ChatState| {
        crate::ui::components::chat_history::render_teammate_view(state, 160).unwrap()[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    };
    for _ in 0..2 {
        apply_agent_payload(
            &mut state,
            AgentTaskUpdatePayload::new("live-count", "Explore")
                .with_status(AgentTaskStatus::Running)
                .with_stats(0, 0)
                .with_sub_entries(vec![ChatEntry::tool_call("", a.clone())]),
        )
        .await;
    }
    state.viewing_agent_task_id = Some("live-count".into());
    assert_eq!(
        state.active_agent_tasks["live-count"].running_tool_count(),
        1
    );
    assert!(header(&state).contains("Tools completed: 0 · Tools running: 1"));
    for width in [24, 44, 96] {
        let lines =
            crate::ui::components::chat_history::render_teammate_view(&state, width).unwrap();
        let text = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.contains("Tools running: 1"), "width={width}: {text}");
        assert!(text.contains("Esc to return"), "width={width}: {text}");
        // 工具正文使用自身换行策略；这里只约束工具块之前的标题与提示。
        for line in lines.iter().take_while(|line| !line.spans.is_empty()) {
            assert!(line.width() <= width as usize, "width={width}: {line:?}");
        }
    }

    apply_agent_payload(
        &mut state,
        AgentTaskUpdatePayload::new("live-count", "Explore")
            .with_status(AgentTaskStatus::Running)
            .with_sub_entries(vec![ChatEntry::tool_call("", b.clone())]),
    )
    .await;
    assert_eq!(
        state.active_agent_tasks["live-count"].running_tool_count(),
        2
    );

    let result = ToolResult {
        success: false,
        output: None,
        error: Some("command failed".into()),
        data: None,
        llm_content: None,
    };
    // 后发调用先结束，失败结果同样结束一次在途调用；重放不能再增加次数。
    for _ in 0..2 {
        apply_agent_payload(
            &mut state,
            AgentTaskUpdatePayload::new("live-count", "Explore")
                .with_status(AgentTaskStatus::Running)
                .with_stats(1, 0)
                .with_sub_entries(vec![ChatEntry::tool_result("", b.clone(), result.clone())]),
        )
        .await;
    }
    assert_eq!(
        state.active_agent_tasks["live-count"].running_tool_count(),
        1
    );
    assert!(header(&state).contains("Tools completed: 1 · Tools running: 1"));

    apply_agent_payload(
        &mut state,
        AgentTaskUpdatePayload::new("live-count", "Explore")
            .with_status(AgentTaskStatus::Running)
            .with_stats(2, 0)
            .with_sub_entries(vec![ChatEntry::tool_result("", a.clone(), result.clone())]),
    )
    .await;
    assert_eq!(
        state.active_agent_tasks["live-count"].running_tool_count(),
        0
    );
    assert!(header(&state).contains("Tools completed: 2"));
    assert!(!header(&state).contains("Tools running:"));

    // 结果先于调用到达时，不得把迟到的开始事件恢复成在途状态。
    apply_agent_payload(
        &mut state,
        AgentTaskUpdatePayload::new("live-count", "Explore")
            .with_status(AgentTaskStatus::Running)
            .with_stats(3, 0)
            .with_sub_entries(vec![
                ChatEntry::tool_result("", call("early-result"), result),
                ChatEntry::tool_call("", call("early-result")),
                ChatEntry::tool_call("", call("cancelled")),
            ]),
    )
    .await;
    assert_eq!(
        state.active_agent_tasks["live-count"].running_tool_count(),
        1
    );

    // 取消后未返回结果的调用不再显示为正在运行。
    apply_agent_payload(
        &mut state,
        AgentTaskUpdatePayload::new("live-count", "Explore")
            .with_status(AgentTaskStatus::Killed)
            .with_stats(1, 0),
    )
    .await;
    assert_eq!(
        state.active_agent_tasks["live-count"].running_tool_count(),
        0
    );
    assert!(!header(&state).contains("Tools running:"));
    assert!(header(&state).contains("Tools completed: 3"));
}

#[tokio::test]
async fn agent_transcript_snapshot_replaces_deltas_and_replay_is_idempotent() {
    use crate::agent::subagent::notification::{
        NotificationStatus, NotificationUsage, TaskNotification,
    };
    use crate::types::{AgentTaskStatus, AgentTaskUpdatePayload};

    let mut state = ChatState::test_fixture();
    let text = "same wording from independent events";
    for _ in 0..2 {
        apply_agent_payload(
            &mut state,
            AgentTaskUpdatePayload::new("snapshot-agent", "Explore")
                .with_status(AgentTaskStatus::Running)
                .with_async(true)
                .with_sub_entries(vec![ChatEntry::assistant(text)]),
        )
        .await;
    }
    assert_eq!(
        state.active_agent_tasks["snapshot-agent"].sub_entries.len(),
        2
    );
    let notification = TaskNotification {
        task_id: "snapshot-agent".into(),
        tool_use_id: None,
        run_id: None,
        status: NotificationStatus::Completed,
        summary: "inspect".into(),
        result: text.into(),
        usage: NotificationUsage {
            total_tokens: 42,
            tool_uses: 1,
            duration_ms: 1200,
        },
        entries: vec![ChatEntry::assistant(text), ChatEntry::assistant(text)],
        agent_type: Some("Explore".into()),
        name: None,
        handoff: None,
    };
    for _ in 0..2 {
        apply_agent_payload(&mut state, notification.ui_payload()).await;
        let info = &state.active_agent_tasks["snapshot-agent"];
        assert_eq!(info.sub_entries.len(), 2);
        assert!(info.sub_entries.iter().all(|entry| entry.content == text));
        assert_eq!(info.tokens, 42);
        assert_eq!(info.elapsed(), std::time::Duration::from_millis(1200));
        assert_eq!(
            state.chat_history[info.entry_idx]
                .agent_sub_entries
                .as_ref()
                .unwrap()
                .len(),
            2
        );
    }
    apply_agent_payload(
        &mut state,
        AgentTaskUpdatePayload::new("another-agent", "Explore")
            .with_sub_entries_snapshot(vec![ChatEntry::assistant(text)]),
    )
    .await;
    assert_eq!(
        state.active_agent_tasks["snapshot-agent"].sub_entries.len(),
        2
    );
    assert_eq!(
        state.active_agent_tasks["another-agent"].sub_entries.len(),
        1
    );
}

#[tokio::test]
async fn agent_transcript_snapshot_repairs_out_of_order_tools_and_can_clear_mirror() {
    use crate::types::{AgentTaskStatus, AgentTaskUpdatePayload, EntryStatus};
    let call = StarToolCall {
        id: "snapshot-call".into(),
        call_type: "function".into(),
        function: StarToolCallFunction {
            name: "Read".into(),
            arguments: "{}".into(),
        },
    };
    let snapshot = vec![
        ChatEntry::tool_result(
            "result",
            call.clone(),
            ToolResult {
                success: false,
                output: None,
                error: Some("failed".into()),
                data: None,
                llm_content: None,
            },
        ),
        ChatEntry::assistant("same"),
        ChatEntry::tool_call("", call),
        ChatEntry::assistant("same"),
    ];
    let mut state = ChatState::test_fixture();
    for _ in 0..2 {
        apply_agent_payload(
            &mut state,
            AgentTaskUpdatePayload::new("snapshot-tools", "Explore")
                .with_status(AgentTaskStatus::Completed)
                .with_sub_entries_snapshot(snapshot.clone()),
        )
        .await;
        let entries = &state.active_agent_tasks["snapshot-tools"].sub_entries;
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].entry_type, ChatEntryType::ToolCall);
        assert_eq!(entries[0].status, Some(EntryStatus::SoftError));
        assert_eq!(entries[1].entry_type, ChatEntryType::ToolResult);
        assert_eq!(entries[2].content, "same");
        assert_eq!(entries[3].content, "same");
    }
    apply_agent_payload(
        &mut state,
        AgentTaskUpdatePayload::new("snapshot-tools", "Explore")
            .with_status(AgentTaskStatus::Completed)
            .with_sub_entries_snapshot(Vec::new()),
    )
    .await;
    let info = &state.active_agent_tasks["snapshot-tools"];
    assert!(info.sub_entries.is_empty());
    assert!(state.chat_history[info.entry_idx]
        .agent_sub_entries
        .as_ref()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn agent_terminal_replay_preserves_specific_failure_and_accumulated_stats() {
    use crate::types::{AgentTaskStatus, AgentTaskUpdatePayload};
    let mut state = ChatState::test_fixture();
    apply_agent_payload(
        &mut state,
        AgentTaskUpdatePayload::new("failed-replay", "Explore")
            .with_status(AgentTaskStatus::Failed)
            .with_stats(3, 120)
            .with_async(true)
            .with_last_tool_info(Some("SubAgent failed: unavailable".into()))
            .with_sub_entries(vec![ChatEntry::assistant("progress survives")]),
    )
    .await;
    let finished_at = state.active_agent_tasks["failed-replay"].finished_at;
    for reason in [Some("Failed".into()), None] {
        apply_agent_payload(
            &mut state,
            AgentTaskUpdatePayload::new("failed-replay", "Explore")
                .with_status(AgentTaskStatus::Failed)
                .with_stats(0, 0)
                .with_last_tool_info(reason)
                .with_duration_ms(2400),
        )
        .await;
        let info = &state.active_agent_tasks["failed-replay"];
        assert_eq!(
            info.last_tool_info.as_deref(),
            Some("SubAgent failed: unavailable")
        );
        assert_eq!(info.tool_use_count, 3);
        assert_eq!(info.tokens, 120);
        assert_eq!(info.finished_at, finished_at);
        assert_eq!(info.elapsed(), std::time::Duration::from_millis(2400));
        assert_eq!(info.sub_entries.len(), 1);
        assert_eq!(
            state.chat_history[info.entry_idx].agent_last_tool_info,
            info.last_tool_info
        );
    }
}

#[tokio::test]
async fn failed_agent_notification_enriches_generic_reason_and_preserves_progress() {
    use crate::agent::subagent::notification::{
        NotificationStatus, NotificationUsage, TaskNotification,
    };
    use crate::types::{AgentTaskStatus, AgentTaskUpdatePayload};

    let mut state = ChatState::test_fixture();
    apply_agent_payload(
        &mut state,
        AgentTaskUpdatePayload::new("failed-notification", "Explore")
            .with_status(AgentTaskStatus::Failed)
            .with_last_tool_info(Some("Failed".into()))
            .with_sub_entries(vec![ChatEntry::assistant("collected evidence")]),
    )
    .await;
    let notification = TaskNotification {
        task_id: "failed-notification".into(),
        tool_use_id: None,
        run_id: None,
        status: NotificationStatus::Failed,
        summary: "inspect".into(),
        result: "SubAgent failed: unavailable".into(),
        usage: NotificationUsage {
            total_tokens: 0,
            tool_uses: 0,
            duration_ms: 42,
        },
        entries: Vec::new(),
        agent_type: Some("Explore".into()),
        name: None,
        handoff: None,
    };
    for _ in 0..2 {
        apply_agent_payload(&mut state, notification.ui_payload()).await;
        let info = &state.active_agent_tasks["failed-notification"];
        assert_eq!(
            info.last_tool_info.as_deref(),
            Some(notification.result.as_str())
        );
        assert_eq!(info.sub_entries.len(), 1);
        assert_eq!(info.sub_entries[0].content, "collected evidence");
    }
}

#[test]
fn teammate_tool_results_stay_paired_by_call_id_across_updates() {
    use crate::types::{ChatEntry, ChatEntryType, EntryStatus, StarToolCall, StarToolCallFunction};

    let call = |id: &str| StarToolCall {
        id: id.into(),
        call_type: "function".into(),
        function: StarToolCallFunction {
            name: "Read".into(),
            arguments: format!(r#"{{"file_path":"{id}.rs"}}"#),
        },
    };
    let result = |success, output: &str| ToolResult {
        success,
        output: Some(output.into()),
        error: (!success).then(|| output.into()),
        data: None,
        llm_content: None,
    };
    let update = |new_sub_entries| AgentTaskUpdateArgs {
        duration_ms: None,
        task_id: "paired-agent".into(),
        agent_type: "Explore".into(),
        description: "inspect files".into(),
        status: crate::types::AgentTaskStatus::Running,
        tool_use_count: 2,
        tokens: 0,
        is_async: true,
        is_resolved: false,
        is_error: false,
        last_tool_info: None,
        name: None,
        task_description: None,
        new_sub_entries,
        sub_entries_is_snapshot: false,
        handoff_summary: None,
    };

    let mut state = ChatState::test_fixture();
    handle_agent_task_update(
        &mut state,
        update(vec![
            ChatEntry::tool_call("", call("call-a")),
            ChatEntry::tool_call("", call("call-b")),
            ChatEntry::assistant("interleaved progress"),
        ]),
    );
    handle_agent_task_update(
        &mut state,
        update(vec![
            ChatEntry::tool_call("replayed call", call("call-a")),
            ChatEntry::tool_result("result B", call("call-b"), result(false, "B failed")),
            ChatEntry::tool_result("result A", call("call-a"), result(true, "A ok")),
            ChatEntry::tool_result("duplicate B", call("call-b"), result(false, "B failed")),
        ]),
    );

    let info = &state.active_agent_tasks["paired-agent"];
    let transcript: Vec<_> = info
        .sub_entries
        .iter()
        .filter_map(|entry| {
            let call = entry.tool_call.as_ref()?;
            Some((entry.entry_type.clone(), call.id.as_str()))
        })
        .collect();
    assert_eq!(
        transcript,
        vec![
            (ChatEntryType::ToolCall, "call-a"),
            (ChatEntryType::ToolResult, "call-a"),
            (ChatEntryType::ToolCall, "call-b"),
            (ChatEntryType::ToolResult, "call-b"),
        ],
        "并发结果应贴回各自调用，重复结果不得产生额外条目"
    );
    assert!(info
        .sub_entries
        .iter()
        .any(|entry| entry.content == "interleaved progress"));
    assert_eq!(
        info.sub_entries[2].status,
        Some(EntryStatus::SoftError),
        "失败结果应在对应子代理工具调用上显式标记"
    );
    let mirror = state.chat_history[info.entry_idx]
        .agent_sub_entries
        .as_ref()
        .expect("standalone agent history mirrors its transcript");
    assert_eq!(mirror.len(), info.sub_entries.len());
    assert_eq!(
        mirror[3].tool_call.as_ref().map(|call| call.id.as_str()),
        Some("call-b")
    );
}

#[test]
fn teammate_result_arriving_before_call_is_repaired_without_losing_text() {
    use crate::types::{ChatEntry, ChatEntryType, StarToolCall, StarToolCallFunction};

    let call = StarToolCall {
        id: "late-call".into(),
        call_type: "function".into(),
        function: StarToolCallFunction {
            name: "Grep".into(),
            arguments: "{}".into(),
        },
    };
    let update = |new_sub_entries| AgentTaskUpdateArgs {
        duration_ms: None,
        task_id: "late-agent".into(),
        agent_type: "Explore".into(),
        description: "search".into(),
        status: crate::types::AgentTaskStatus::Running,
        tool_use_count: 1,
        tokens: 0,
        is_async: true,
        is_resolved: false,
        is_error: false,
        last_tool_info: None,
        name: None,
        task_description: None,
        new_sub_entries,
        sub_entries_is_snapshot: false,
        handoff_summary: None,
    };
    let mut state = ChatState::test_fixture();
    let mut result = ChatEntry::tool_result(
        "found match",
        call.clone(),
        ToolResult {
            success: true,
            output: Some("found match".into()),
            error: None,
            data: None,
            llm_content: None,
        },
    );
    result.status = Some(crate::types::EntryStatus::Success);
    handle_agent_task_update(
        &mut state,
        update(vec![result, ChatEntry::assistant("progress survives")]),
    );
    handle_agent_task_update(&mut state, update(vec![ChatEntry::tool_call("", call)]));

    let entries = &state.active_agent_tasks["late-agent"].sub_entries;
    assert_eq!(entries[0].entry_type, ChatEntryType::ToolCall);
    assert_eq!(entries[1].entry_type, ChatEntryType::ToolResult);
    assert_eq!(entries[2].content, "progress survives");
}

#[test]
fn completed_background_agent_returns_to_main_and_keeps_history() {
    let mut state = ChatState::test_fixture();
    let task_id = "explorer-1";
    let update = |status, new_sub_entries| AgentTaskUpdateArgs {
        duration_ms: None,
        task_id: task_id.to_string(),
        agent_type: "Explore".to_string(),
        description: "Inspect UI".to_string(),
        status,
        tool_use_count: 2,
        tokens: 42,
        is_async: true,
        is_resolved: true,
        is_error: false,
        last_tool_info: None,
        name: None,
        task_description: None,
        new_sub_entries,
        sub_entries_is_snapshot: false,
        handoff_summary: None,
    };
    handle_agent_task_update(
        &mut state,
        update(crate::types::AgentTaskStatus::Running, Vec::new()),
    );
    let entry_idx = state.active_agent_tasks[task_id].entry_idx;
    assert_eq!(state.background_agent_rows().len(), 1);
    assert_eq!(
        crate::ui::components::bg_agent_selector::selector_height(&state),
        2,
    );

    state.enter_teammate_view(task_id);
    state.bg_agent_selection = Some(1);
    state.auto_follow = false;
    let report = crate::types::ChatEntry::assistant("UI findings");
    handle_agent_task_update(
        &mut state,
        update(crate::types::AgentTaskStatus::Completed, vec![report]),
    );

    assert!(state.viewing_agent_task_id.is_none());
    assert!(state.bg_agent_selection.is_none());
    assert!(state.auto_follow);
    assert!(state.background_agent_rows().is_empty());
    assert_eq!(
        crate::ui::components::bg_agent_selector::selector_height(&state),
        0,
    );
    let info = &state.active_agent_tasks[task_id];
    assert_eq!(info.entry_idx, entry_idx);
    assert_eq!(info.sub_entries[0].content, "UI findings");
    assert_eq!(
        state.chat_history[entry_idx].agent_status,
        Some(crate::types::AgentTaskStatus::Completed)
    );
}

#[test]
fn failed_background_agent_shows_reason_after_detail_is_closed() {
    let mut state = ChatState::test_fixture();
    let task_id = "failed-explorer";
    let update = |status, reason: Option<&str>| AgentTaskUpdateArgs {
        duration_ms: None,
        task_id: task_id.to_string(),
        agent_type: "Explore".to_string(),
        description: "Inspect UI".to_string(),
        status,
        tool_use_count: 0,
        tokens: 0,
        is_async: true,
        is_resolved: true,
        is_error: reason.is_some(),
        last_tool_info: reason.map(str::to_string),
        name: None,
        task_description: None,
        new_sub_entries: Vec::new(),
        sub_entries_is_snapshot: false,
        handoff_summary: None,
    };
    handle_agent_task_update(
        &mut state,
        update(crate::types::AgentTaskStatus::Running, None),
    );
    state.enter_teammate_view(task_id);
    handle_agent_task_update(
        &mut state,
        update(
            crate::types::AgentTaskStatus::Failed,
            Some("SubAgent failed: unavailable"),
        ),
    );
    assert!(state.viewing_agent_task_id.is_none());
    let entry = &state.chat_history[state.active_agent_tasks[task_id].entry_idx];
    assert_eq!(
        entry.agent_status,
        Some(crate::types::AgentTaskStatus::Failed)
    );
    assert_eq!(
        entry.agent_last_tool_info.as_deref(),
        Some("SubAgent failed: unavailable")
    );
    let blocks = crate::ui::components::agent_task_render::render_agent_task_entry(
        &state,
        entry,
        64,
        state.active_agent_tasks[task_id].entry_idx,
    );
    let text = blocks
        .iter()
        .flat_map(|block| block.iter())
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(text.contains("SubAgent failed: unavailable"), "{text}");
    assert!(!text.contains("Waiting for the first tool call"), "{text}");
}

#[test]
fn terminal_agent_does_not_hide_other_running_agents() {
    let mut state = ChatState::test_fixture();
    let update = |task_id: &str, status| AgentTaskUpdateArgs {
        duration_ms: None,
        task_id: task_id.to_string(),
        agent_type: "Explore".to_string(),
        description: task_id.to_string(),
        status,
        tool_use_count: 0,
        tokens: 0,
        is_async: true,
        is_resolved: false,
        is_error: false,
        last_tool_info: None,
        name: None,
        task_description: None,
        new_sub_entries: Vec::new(),
        sub_entries_is_snapshot: false,
        handoff_summary: None,
    };
    handle_agent_task_update(
        &mut state,
        update("first", crate::types::AgentTaskStatus::Running),
    );
    handle_agent_task_update(
        &mut state,
        update("second", crate::types::AgentTaskStatus::Running),
    );
    state.enter_teammate_view("second");
    state.bg_agent_selection = Some(2);
    handle_agent_task_update(
        &mut state,
        update("first", crate::types::AgentTaskStatus::Failed),
    );

    assert_eq!(state.viewing_agent_task_id.as_deref(), Some("second"));
    assert!(state.bg_agent_selection.is_none());
    let rows = state.background_agent_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].task_id, "second");
    assert_eq!(
        crate::ui::components::bg_agent_selector::selector_height(&state),
        2
    );
}

#[test]
fn late_background_launch_result_cannot_resurrect_completed_agent() {
    let update = |status| AgentTaskUpdateArgs {
        duration_ms: None,
        task_id: "fast-agent".to_string(),
        agent_type: "Explore".to_string(),
        description: "Quick scan".to_string(),
        status,
        tool_use_count: 0,
        tokens: 0,
        is_async: true,
        is_resolved: true,
        is_error: false,
        last_tool_info: None,
        name: None,
        task_description: None,
        new_sub_entries: Vec::new(),
        sub_entries_is_snapshot: false,
        handoff_summary: None,
    };
    for terminal in [
        crate::types::AgentTaskStatus::Completed,
        crate::types::AgentTaskStatus::Killed,
    ] {
        let mut state = ChatState::test_fixture();
        handle_agent_task_update(&mut state, update(crate::types::AgentTaskStatus::Running));
        handle_agent_task_update(&mut state, update(terminal.clone()));
        let finished_at = state.active_agent_tasks["fast-agent"].finished_at;
        assert!(finished_at.is_some());
        for late in [
            crate::types::AgentTaskStatus::Background,
            crate::types::AgentTaskStatus::Running,
        ] {
            handle_agent_task_update(&mut state, update(late));
        }
        let info = &state.active_agent_tasks["fast-agent"];
        assert_eq!(info.status, terminal);
        assert_eq!(info.finished_at, finished_at);
        assert!(state.background_agent_rows().is_empty());
        let payload = crate::types::AgentTaskUpdatePayload::new("fast-agent", "Explore")
            .with_status(terminal);
        assert!(payload.is_resolved);
        assert!(!payload.is_error);
    }
}

#[tokio::test]
async fn reasoning_delta_refreshes_stream_liveness() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let message_id = 7;
    state.stream_targets.insert(message_id, 0);
    state.last_token_time = Some(std::time::Instant::now() - std::time::Duration::from_secs(31));

    handle_stream_update(
        &mut state,
        StreamMessage::ReasoningDelta {
            message_id,
            content: "Checking the implementation".to_string(),
        },
        &agent_tx,
    )
    .await
    .unwrap();

    let elapsed = state.last_token_time.unwrap().elapsed();
    assert!(elapsed < std::time::Duration::from_secs(1));
    assert_eq!(
        state
            .chat_history
            .last()
            .unwrap()
            .reasoning_content
            .as_deref(),
        Some("Checking the implementation")
    );
}

#[tokio::test]
async fn empty_reasoning_delta_does_not_create_thought_entry() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let message_id = 8;
    state.stream_targets.insert(message_id, 0);
    let history_len = state.chat_history.len();

    handle_stream_update(
        &mut state,
        StreamMessage::ReasoningDelta {
            message_id,
            content: "   ".to_string(),
        },
        &agent_tx,
    )
    .await
    .unwrap();

    assert_eq!(state.chat_history.len(), history_len);
    assert!(state.thinking_started_at.is_none());
}

/// 思考流式期间保持折叠，只显示最新一行进展；完整正文需要用户展开。
#[tokio::test]
async fn streaming_reasoning_uses_compact_preview_and_keeps_full_text_collapsed() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let message_id = 21;
    state.stream_targets.insert(message_id, 0);

    handle_stream_update(
        &mut state,
        StreamMessage::ReasoningDelta {
            message_id,
            content: "first reasoning step\nlatest progress".to_string(),
        },
        &agent_tx,
    )
    .await
    .unwrap();

    let idx = state.chat_history.len() - 1;
    assert!(
        !state.is_thinking_expanded(idx, true),
        "推理正文流进来时不能自动铺开整个思考块"
    );
    assert!(state.shows_thinking_preview(idx, true));
    fn render_entry(state: &ChatState, idx: usize) -> String {
        crate::ui::components::message_render::render_non_tool_entry_blocks(
            state,
            &state.chat_history[idx],
            idx,
            80,
            false,
        )
        .into_iter()
        .flatten()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
    }
    let rendered = render_entry(&state, idx);
    assert!(rendered.contains("latest progress"), "{rendered}");
    assert!(
        !rendered.contains("first reasoning step"),
        "折叠态只允许一行预览，不能把未经展开的完整思考铺进正文：{rendered}"
    );
    assert!(
        state.chat_history[idx].reasoning_started_at.is_some(),
        "必须记录计时起点，否则进行中的块显示不出耗时"
    );

    // 用户点开后才显示完整正文。
    assert!(!state.toggle_thinking_expansion(idx));
    assert!(state.is_thinking_expanded(idx, true));
    let expanded = render_entry(&state, idx);
    assert!(expanded.contains("first reasoning step"), "{expanded}");

    // 用户明确收起后，后续增量也不能再用预览或展开状态绕过选择。
    assert!(state.toggle_thinking_expansion(idx));
    handle_stream_update(
        &mut state,
        StreamMessage::ReasoningDelta {
            message_id,
            content: "\nnext step".into(),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert!(!state.is_thinking_expanded(idx, true));
    assert!(!state.shows_thinking_preview(idx, true));
    assert_eq!(
        state.chat_history[idx].reasoning_content.as_deref(),
        Some("first reasoning step\nlatest progress\nnext step")
    );
}

/// 思考结束只冻结耗时；没有用户展开意图时，它从一开始就保持一行收据。
#[tokio::test]
async fn a_finished_thinking_block_freezes_timing_without_expanding() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let message_id = 22;
    state.stream_targets.insert(message_id, 0);

    handle_stream_update(
        &mut state,
        StreamMessage::ReasoningDelta {
            message_id,
            content: "reasoning".to_string(),
        },
        &agent_tx,
    )
    .await
    .unwrap();

    let idx = state.chat_history.len() - 1;
    crate::ui::services::stream::finalize_entry_streaming(&mut state, idx);

    assert!(
        state.chat_history[idx]
            .reasoning_finished_elapsed_ms
            .is_some(),
        "思考结束必须冻结耗时（否则标签停在进行态）"
    );
    assert!(
        !state.is_thinking_expanded(idx, false),
        "思考结束仍保持默认的一行收据"
    );
    assert!(!state.shows_thinking_preview(idx, false));
}

/// 工具调用把一轮 assistant 收尾；下一段思考必须落到新的条目，不能继续
/// 追加到上一轮的展开块里。
#[tokio::test]
async fn reasoning_after_tool_call_gets_its_own_collapsed_block() {
    let mut state = ChatState::new();
    state.chat_history.clear();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let message_id = 23;
    state.stream_targets.insert(message_id, 0);

    handle_stream_update(
        &mut state,
        StreamMessage::ReasoningDelta {
            message_id,
            content: "plan before tool".into(),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    let first_idx = state.chat_history.len() - 1;

    handle_stream_update(
        &mut state,
        StreamMessage::ToolCalls {
            message_id,
            tool_calls: vec![agent_tool_call()],
        },
        &agent_tx,
    )
    .await
    .unwrap();

    handle_stream_update(
        &mut state,
        StreamMessage::ReasoningDelta {
            message_id,
            content: "plan after tool".into(),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    let second_idx = state.chat_history.len() - 1;

    assert!(second_idx > first_idx);
    assert_eq!(
        state.chat_history[first_idx].reasoning_content.as_deref(),
        Some("plan before tool")
    );
    assert_eq!(
        state.chat_history[second_idx].reasoning_content.as_deref(),
        Some("plan after tool")
    );
    assert_eq!(state.chat_history[first_idx].is_streaming, Some(false));
    assert_eq!(state.chat_history[second_idx].is_streaming, Some(true));
    assert!(!state.is_thinking_expanded(second_idx, true));
    assert!(state.shows_thinking_preview(second_idx, true));
}

#[tokio::test]
async fn warning_notes_are_transient_but_errors_remain_in_chat() {
    let mut state = ChatState::new();
    state.chat_history.clear();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let warning = "Warning: SubAgent `Trace` finished with max_turns";
    handle_stream_update(
        &mut state,
        StreamMessage::AssistantNote {
            message_id: 24,
            content: warning.into(),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert!(state.chat_history.is_empty());
    assert_eq!(state.current_status_line.as_deref(), Some(warning));

    handle_stream_update(
        &mut state,
        StreamMessage::AssistantNote {
            message_id: 24,
            content: "Error: upstream rejected the request".into(),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert_eq!(state.chat_history.len(), 1);
    assert_eq!(
        state.chat_history[0].content,
        "Error: upstream rejected the request"
    );
}

#[tokio::test]
async fn active_tool_output_and_results_preserve_parallel_lifecycle() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let message_id = 9;
    state.stream_targets.insert(message_id, 0);
    let first = StarToolCall {
        id: "call-a".to_string(),
        call_type: "function".to_string(),
        function: StarToolCallFunction {
            name: "Read".to_string(),
            arguments: "{}".to_string(),
        },
    };
    let second = StarToolCall {
        id: "call-b".to_string(),
        call_type: "function".to_string(),
        function: StarToolCallFunction {
            name: "Bash".to_string(),
            arguments: "{}".to_string(),
        },
    };

    handle_stream_update(
        &mut state,
        StreamMessage::ToolCalls {
            message_id,
            tool_calls: vec![first.clone(), second.clone()],
        },
        &agent_tx,
    )
    .await
    .unwrap();
    state.last_token_time = Some(Instant::now() - std::time::Duration::from_secs(31));

    handle_stream_update(
        &mut state,
        StreamMessage::ToolOutput {
            message_id,
            tool_call_id: second.id.clone(),
            output: "still running".to_string(),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert!(state.last_token_time.unwrap().elapsed() < std::time::Duration::from_secs(1));

    let success = ToolResult {
        success: true,
        output: None,
        error: None,
        data: None,
        llm_content: None,
    };
    handle_tool_result_message(&mut state, message_id, first.clone(), success.clone());
    assert!(!state.tool_started_at.contains_key(&first.id));
    assert!(state.tool_started_at.contains_key(&second.id));
    assert_eq!(state.current_tool_name.as_deref(), Some("Bash"));
    assert!(state.chat_history.iter().any(|entry| {
        entry.tool_call.as_ref().map(|call| call.id.as_str()) == Some(second.id.as_str())
            && entry.is_streaming == Some(true)
    }));

    handle_tool_result_message(&mut state, message_id, second.clone(), success);
    assert!(state.tool_started_at.is_empty());
    assert_eq!(state.current_tool_name, None);
}

#[tokio::test]
async fn global_search_results_apply_only_to_open_current_request() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    state.open_global_search();
    state.global_search_state.begin_request(7);

    handle_stream_update(
        &mut state,
        StreamMessage::GlobalSearchResults {
            request_id: 7,
            results: vec![crate::runtime::messages::GlobalSearchMatch {
                file: "src/lib.rs".to_string(),
                line_number: 3,
                content: "needle".to_string(),
                score: 0,
            }],
            truncated: false,
        },
        &agent_tx,
    )
    .await
    .unwrap();

    assert_eq!(state.global_search_state.results.len(), 1);
    assert_eq!(state.global_search_state.results[0].file, "src/lib.rs");
    assert!(!state.global_search_state.is_searching);

    state.global_search_state.begin_request(8);
    handle_stream_update(
        &mut state,
        StreamMessage::GlobalSearchResults {
            request_id: 7,
            results: Vec::new(),
            truncated: true,
        },
        &agent_tx,
    )
    .await
    .unwrap();

    assert_eq!(state.global_search_state.active_request_id, Some(8));
    assert_eq!(state.global_search_state.results.len(), 1);
    assert!(!state.global_search_state.truncated);

    state.pop_modal();
    handle_stream_update(
        &mut state,
        StreamMessage::GlobalSearchResults {
            request_id: 8,
            results: Vec::new(),
            truncated: true,
        },
        &agent_tx,
    )
    .await
    .unwrap();

    assert_eq!(state.global_search_state.results.len(), 1);
    assert!(!state.global_search_state.truncated);
}

#[tokio::test]
async fn confirmation_feedback_draft_resets_for_new_request_and_matching_result() {
    let mut state = ChatState::test_fixture();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    state.viewing_agent_task_id = Some("explore-active".into());
    state.bg_agent_selection = Some(1);
    state.auto_follow = false;
    state.show_scroll_to_bottom = true;
    state.confirmation_feedback_mode = true;
    state.pending_confirmation_feedback = "stale draft".to_string();
    let confirmation = crate::types::ToolConfirmation {
        tool_name: "Bash".to_string(),
        operation_type: crate::types::ConfirmationType::Generic,
        details: crate::types::ConfirmationDetails::Generic {
            title: "Confirm".to_string(),
            prompt: "Continue?".to_string(),
        },
        is_dangerous: false,
        outcome: None,
        outcome_state: Default::default(),
        reason: None,
        presentation: Default::default(),
    };

    handle_stream_update(
        &mut state,
        StreamMessage::ToolConfirmationRequest {
            message_id: 1,
            tool_call_id: "corr-1".to_string(),
            originating_tool_call_id: Some("call-1".to_string()),
            confirmation,
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert!(!state.confirmation_feedback_mode);
    assert!(state.pending_confirmation_feedback.is_empty());
    assert!(state.viewing_agent_task_id.is_none());
    assert!(state.bg_agent_selection.is_none());
    assert!(state.auto_follow);
    assert!(!state.show_scroll_to_bottom);
    assert!(state.is_awaiting_confirmation);
    assert_eq!(state.pending_tool_call_id.as_deref(), Some("corr-1"));
    assert_eq!(
        state.pending_confirmation_originating_id.as_deref(),
        Some("call-1")
    );

    state.confirmation_feedback_mode = true;
    state.pending_confirmation_feedback = "result draft".to_string();
    handle_tool_result_message(
        &mut state,
        1,
        agent_tool_call(),
        ToolResult {
            success: true,
            output: None,
            error: None,
            data: None,
            llm_content: None,
        },
    );
    assert!(state.confirmation_feedback_mode);
    assert_eq!(state.pending_confirmation_feedback, "result draft");

    handle_tool_result_message(
        &mut state,
        1,
        StarToolCall {
            id: "call-1".to_string(),
            ..agent_tool_call()
        },
        ToolResult {
            success: true,
            output: None,
            error: None,
            data: None,
            llm_content: None,
        },
    );
    assert!(!state.confirmation_feedback_mode);
    assert!(state.pending_confirmation_feedback.is_empty());
}

/// 回归：工具结束了，等待确认的卡片必须跟着收掉。
///
/// 之前这里比的是 `pending_tool_call_id`（bus 的 correlation id，UUID）和
/// `tool_call.id`（模型侧 id），两个命名空间永远比不相等。于是确认过期 /
/// 执行失败之后 `is_awaiting_confirmation` 一直为真：按键全被喂给一张已经
/// 没有接收者的卡片，提示框也打不了字，后面每一次确认请求都会被当成
/// "已有一张卡"而被顶掉。
#[tokio::test]
async fn tool_result_for_the_awaited_call_clears_the_pending_confirmation() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);

    handle_stream_update(
        &mut state,
        StreamMessage::ToolConfirmationRequest {
            message_id: 1,
            tool_call_id: "corr-1".to_string(),
            originating_tool_call_id: Some("call-1".to_string()),
            confirmation: shell_confirmation("grep -n 604800 dump.sql"),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert!(state.is_awaiting_confirmation);

    // 别的工具先结束，不该动这张卡。
    handle_tool_result_message(
        &mut state,
        1,
        StarToolCall {
            id: "call-other".to_string(),
            ..agent_tool_call()
        },
        ToolResult {
            success: true,
            output: None,
            error: None,
            data: None,
            llm_content: None,
        },
    );
    assert!(state.is_awaiting_confirmation, "无关工具的结果不该收掉卡片");

    handle_tool_result_message(
        &mut state,
        1,
        StarToolCall {
            id: "call-1".to_string(),
            ..agent_tool_call()
        },
        ToolResult {
            success: false,
            output: None,
            error: Some("Confirmation timeout or error".to_string()),
            data: None,
            llm_content: None,
        },
    );
    assert!(
        !state.is_awaiting_confirmation,
        "自己那次调用的结果必须收掉卡片"
    );
    assert!(state.pending_tool_call_id.is_none());
    assert!(state.pending_confirmation_originating_id.is_none());
}

/// 回归：新的确认请求不许把用户正在看的那张卡换成别的命令。
///
/// 之前是把旧卡的内容就地替换成新请求：用户照着刚读到的那条命令按"1"，
/// 批准到的却是另一条命令 —— 门控拦不住的不是命令，是"用户批准的那一条"
/// 和"实际执行的那一条"之间的对应关系。
#[tokio::test]
async fn a_new_confirmation_never_retargets_a_pending_card() {
    let mut state = ChatState::test_fixture();
    let (agent_tx, _agent_rx) = mpsc::channel(1);

    handle_stream_update(
        &mut state,
        StreamMessage::ToolConfirmationRequest {
            message_id: 1,
            tool_call_id: "corr-1".to_string(),
            originating_tool_call_id: Some("call-1".to_string()),
            confirmation: shell_confirmation("grep -n 604800 dump.sql"),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    let first_idx = state
        .pending_confirmation_entry_idx
        .expect("第一张卡应当是待确认状态");

    handle_stream_update(
        &mut state,
        StreamMessage::ToolConfirmationRequest {
            message_id: 1,
            tool_call_id: "corr-2".to_string(),
            originating_tool_call_id: Some("call-2".to_string()),
            confirmation: shell_confirmation("ls -la /mnt/d/ai-workspace"),
        },
        &agent_tx,
    )
    .await
    .unwrap();

    // 旧卡必须原样保留，继续等待用户回答。
    let first = &state.chat_history[first_idx];
    let first_prompt = match &first.confirmation.as_ref().expect("确认卡").details {
        crate::types::ConfirmationDetails::Generic { prompt, .. } => prompt.clone(),
        other => panic!("期望 Generic 确认卡，实际 {other:?}"),
    };
    assert!(
        first_prompt.contains("grep -n 604800"),
        "旧卡的内容不能被新请求换掉：{first_prompt}"
    );
    assert!(
        first
            .confirmation
            .as_ref()
            .expect("确认卡")
            .outcome
            .is_none(),
        "正在等待回答的卡片不能因并发请求被改成排队状态"
    );
    assert_eq!(
        state.pending_confirmation_queue.len(),
        1,
        "新请求必须排队，不能抢占当前卡"
    );

    // 当前用户正在看的请求仍是唯一可回答项；新请求另起卡并排队。
    assert_eq!(state.pending_tool_call_id.as_deref(), Some("corr-1"));
    assert_eq!(
        state.pending_confirmation_originating_id.as_deref(),
        Some("call-1")
    );
    assert_eq!(state.pending_confirmation_entry_idx, Some(first_idx));
    let queued = state
        .pending_confirmation_queue
        .front()
        .expect("second request is queued");
    assert_eq!(queued.tool_call_id, "corr-2");
    assert_eq!(queued.originating_tool_call_id.as_deref(), Some("call-2"));

    // 回答完当前卡后才激活队首。
    state.clear_pending_confirmation();
    assert!(state.is_awaiting_confirmation);
    assert_eq!(state.pending_tool_call_id.as_deref(), Some("corr-2"));
    assert_ne!(state.pending_confirmation_entry_idx, Some(first_idx));
    assert!(
        state.chat_history[state.pending_confirmation_entry_idx.expect("queued entry")]
            .confirmation
            .as_ref()
            .expect("确认卡")
            .outcome
            .is_none(),
        "激活后的卡必须恢复成可回答状态"
    );
}

/// 三张并发确认卡必须一张不漏地问完。
///
/// 工具批量执行时每张卡背后都有一个门禁在等答复；UI 一次只问一张，
/// 其余必须排队。旧实现把被顶下去的卡标成 superseded 后直接丢弃，
/// 那些门禁就永远等不到答复 —— 整轮卡在 "Canoodling..."。
#[tokio::test]
async fn concurrent_confirmations_are_asked_in_turn_without_losing_any() {
    let mut state = ChatState::test_fixture();
    let (agent_tx, _agent_rx) = mpsc::channel(1);

    for i in 1..=3 {
        handle_stream_update(
            &mut state,
            StreamMessage::ToolConfirmationRequest {
                message_id: 1,
                tool_call_id: format!("corr-{i}"),
                originating_tool_call_id: Some(format!("call-{i}")),
                confirmation: shell_confirmation(&format!("echo {i}")),
            },
            &agent_tx,
        )
        .await
        .unwrap();
    }

    assert_eq!(state.pending_tool_call_id.as_deref(), Some("corr-1"));
    assert_eq!(
        state.pending_confirmation_queue.len(),
        2,
        "后续请求必须按 FIFO 排队，不能丢"
    );

    let mut asked = Vec::new();
    while state.is_awaiting_confirmation {
        asked.push(state.pending_tool_call_id.clone().unwrap_or_default());
        state.clear_pending_confirmation();
    }

    assert_eq!(
        asked,
        vec!["corr-1", "corr-2", "corr-3"],
        "当前确认先处理，随后按到达顺序处理排队项"
    );
    assert!(state.pending_confirmation_queue.is_empty());
}

/// 排队中的请求如果先等到工具结果（中断/取消），必须从队列摘掉，
/// 不能再被激活成一张没有接收者的卡。
#[tokio::test]
async fn a_tool_result_removes_its_queued_confirmation() {
    let mut state = ChatState::test_fixture();
    let (agent_tx, _agent_rx) = mpsc::channel(1);

    for i in 1..=2 {
        handle_stream_update(
            &mut state,
            StreamMessage::ToolConfirmationRequest {
                message_id: 1,
                tool_call_id: format!("corr-{i}"),
                originating_tool_call_id: Some(format!("call-{i}")),
                confirmation: shell_confirmation(&format!("echo {i}")),
            },
            &agent_tx,
        )
        .await
        .unwrap();
    }
    assert_eq!(state.pending_confirmation_queue.len(), 1);

    handle_tool_result_message(
        &mut state,
        1,
        StarToolCall {
            id: "call-2".to_string(),
            ..agent_tool_call()
        },
        ToolResult {
            success: false,
            output: None,
            error: Some("cancelled".to_string()),
            data: None,
            llm_content: None,
        },
    );

    assert!(
        state.pending_confirmation_queue.is_empty(),
        "已经有结果的请求不该继续排队"
    );
    assert_eq!(
        state.pending_tool_call_id.as_deref(),
        Some("corr-1"),
        "排队项的工具结果不能替换当前正在等待回答的请求"
    );
}

#[tokio::test]
async fn persistence_receipt_updates_only_the_matching_confirmation_card() {
    let mut state = ChatState::test_fixture();
    let (tx, _rx) = mpsc::channel(4);
    for (correlation_id, origin_id) in [
        ("corr-active", "call-active"),
        ("corr-queued", "call-queued"),
    ] {
        handle_stream_update(
            &mut state,
            StreamMessage::ToolConfirmationRequest {
                message_id: 7,
                tool_call_id: correlation_id.to_string(),
                originating_tool_call_id: Some(origin_id.to_string()),
                confirmation: shell_confirmation("echo approval"),
            },
            &tx,
        )
        .await
        .unwrap();
    }
    let queued_idx = state.pending_confirmation_queue.front().unwrap().entry_idx;
    assert_eq!(
        state.chat_list_state.selected(),
        state.pending_confirmation_entry_idx,
        "排队卡不应抢占 active 卡的视口焦点"
    );

    let answered_idx = state.pending_confirmation_entry_idx.unwrap();
    state.chat_history[answered_idx]
        .confirmation
        .as_mut()
        .unwrap()
        .outcome = Some(crate::core::i18n::t1("ui.confirm.outcome.persisting"));
    state.chat_history[answered_idx]
        .confirmation
        .as_mut()
        .unwrap()
        .outcome_state = crate::types::ConfirmationOutcomeState::Persisting;
    state.clear_pending_confirmation();
    assert_eq!(state.pending_confirmation_entry_idx, Some(queued_idx));
    for persisted in [true, false] {
        handle_stream_update(
            &mut state,
            StreamMessage::ToolApprovalRecorded {
                correlation_id: "corr-active".to_string(),
                originating_tool_call_id: Some("call-active".to_string()),
                persisted,
                requested_persist: true,
                error: (!persisted).then(|| "disk is read-only".to_string()),
            },
            &tx,
        )
        .await
        .unwrap();
        assert_eq!(state.pending_tool_call_id.as_deref(), Some("corr-queued"));
        assert!(state.chat_history[queued_idx]
            .confirmation
            .as_ref()
            .unwrap()
            .outcome
            .is_none());
        let outcome = state.chat_history[answered_idx]
            .confirmation
            .as_ref()
            .unwrap()
            .outcome
            .as_ref()
            .unwrap();
        if persisted {
            assert_eq!(
                outcome,
                &crate::core::i18n::t1("ui.confirm.outcome.persisted")
            );
        } else {
            assert!(outcome.contains("disk is read-only"));
            assert!(!outcome.contains(&crate::core::i18n::t1("ui.confirm.outcome.persisted")));
        }
    }
}

/// 截图回归：审批不是成功，失败输出也不能只剩退出码。
#[tokio::test]
async fn approved_bash_failure_preserves_output_and_failure_marker() {
    let mut state = ChatState::test_fixture();
    state.chat_history.clear();
    let (tx, _rx) = mpsc::channel(4);
    let call = StarToolCall {
        id: "bash-failure".into(),
        call_type: "function".into(),
        function: crate::types::StarToolCallFunction {
            name: "Bash".into(),
            arguments: r#"{"command":"git status --porcelain && grep missing changes.txt"}"#.into(),
        },
    };
    state
        .chat_history
        .push(ChatEntry::tool_call("", call.clone()).with_streaming(true));
    handle_stream_update(
        &mut state,
        StreamMessage::ToolConfirmationRequest {
            message_id: 7,
            tool_call_id: "approval-7".into(),
            originating_tool_call_id: Some(call.id.clone()),
            confirmation: shell_confirmation("git status --porcelain && grep missing changes.txt"),
        },
        &tx,
    )
    .await
    .expect("confirmation should reach UI");
    state.chat_history[1]
        .confirmation
        .as_mut()
        .expect("approval card")
        .outcome = Some(crate::core::i18n::t1("ui.confirm.outcome.once"));
    state.chat_history[1]
        .confirmation
        .as_mut()
        .expect("approval card")
        .outcome_state = crate::types::ConfirmationOutcomeState::AllowedOnce;
    state.clear_pending_confirmation();
    let result = ToolResult {
        success: false,
        output: Some(" M src/main.rs\nstderr: no matching entry".into()),
        error: Some("Exit code: 1".into()),
        data: None,
        llm_content: None,
    };
    handle_tool_result_message(&mut state, 7, call.clone(), result.clone());
    handle_tool_result_message(&mut state, 7, call.clone(), result);
    state.stream_targets.insert(7, state.chat_history.len());
    handle_stream_update(
        &mut state,
        StreamMessage::ToolCalls {
            message_id: 7,
            tool_calls: vec![call],
        },
        &tx,
    )
    .await
    .expect("late start event should be harmless");
    assert_eq!(state.chat_history[0].is_streaming, Some(false));
    assert_eq!(state.chat_history[0].status, Some(EntryStatus::SoftError));
    assert_eq!(
        state.chat_history.len(),
        3,
        "duplicate transport results stay idempotent"
    );
    let lines: Vec<_> = (0..state.chat_history.len())
        .flat_map(|idx| crate::ui::components::chat_history::render_entry_lines(&state, idx, 92))
        .collect();
    let text: String = lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        crate::ui::components::chat_history::render_entry_lines(&state, 1, 92).is_empty(),
        "单次放行不应留下回执或空白行"
    );
    assert!(!text.contains("Allowed once"), "{text}");
    assert!(text.contains("src/main.rs"), "{text}");
    assert!(text.contains("no matching entry"), "{text}");
    crate::assert_lines_render!("approved_bash_failure", 92, 8, &lines);
}

#[tokio::test]
async fn approved_multi_edit_history_shows_target_without_once_receipt() {
    let mut state = ChatState::test_fixture();
    state.chat_history.clear();
    let (tx, _rx) = mpsc::channel(4);
    let call = StarToolCall {
        id: "multi-edit-screenshot".into(),
        call_type: "function".into(),
        function: crate::types::StarToolCallFunction {
            name: "MultiEdit".into(),
            arguments: serde_json::json!({"edits": [{
                "file_path": "src/UddTaskController.java",
                "old_string": "before", "new_string": "after"
            }]})
            .to_string(),
        },
    };
    state
        .chat_history
        .push(ChatEntry::tool_call("", call.clone()).with_streaming(true));
    handle_stream_update(
        &mut state,
        StreamMessage::ToolConfirmationRequest {
            message_id: 8,
            tool_call_id: "multi-edit-approval".into(),
            originating_tool_call_id: Some(call.id.clone()),
            confirmation: crate::types::ToolConfirmation {
                tool_name: "MultiEdit".into(),
                operation_type: crate::types::ConfirmationType::Generic,
                details: crate::types::ConfirmationDetails::Generic {
                    title: "Permission required: MultiEdit".into(),
                    prompt: "Approval required\n\nsrc/UddTaskController.java".into(),
                },
                is_dangerous: true,
                outcome: None,
                outcome_state: Default::default(),
                reason: None,
                presentation: Default::default(),
            },
        },
        &tx,
    )
    .await
    .expect("receive confirmation");
    state.chat_history[1]
        .confirmation
        .as_mut()
        .expect("approval card")
        .outcome = Some(crate::core::i18n::t1("ui.confirm.outcome.once"));
    state.chat_history[1]
        .confirmation
        .as_mut()
        .expect("approval card")
        .outcome_state = crate::types::ConfirmationOutcomeState::AllowedOnce;
    state.clear_pending_confirmation();
    handle_tool_result_message(
        &mut state,
        8,
        call,
        ToolResult {
            success: true,
            output: Some("Successfully modified 1 files: UddTaskController.java".into()),
            error: None,
            data: None,
            llm_content: None,
        },
    );
    let lines: Vec<_> = (0..state.chat_history.len())
        .flat_map(|idx| crate::ui::components::chat_history::render_entry_lines(&state, idx, 92))
        .collect();
    let text: String = lines
        .iter()
        .flat_map(|line| &line.spans)
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains("UddTaskController.java"), "{text}");
    assert!(
        !text.contains(&crate::core::i18n::t1("ui.confirm.outcome.once")),
        "{text}"
    );
    assert!(!text.contains("no path provided"), "{text}");
    assert!(!text.contains("Permission required"), "{text}");
    assert!(!state.is_awaiting_confirmation);
    assert_eq!(state.chat_history[0].is_streaming, Some(false));
    crate::assert_lines_render!("approved_multi_edit_targets", 92, 6, &lines);
}

#[tokio::test]
async fn confirmation_rejected_question_releases_waiter_once_without_stealing_focus() {
    use crate::types::{ConfirmationDetails, ConfirmationOutcomeState, ConfirmationType};
    let mut state = ChatState::test_fixture();
    let (tx, mut rx) = mpsc::channel(4);
    handle_stream_update(
        &mut state,
        StreamMessage::ToolConfirmationRequest {
            message_id: 1,
            tool_call_id: "valid-approval".into(),
            originating_tool_call_id: None,
            confirmation: shell_confirmation("Requires approval"),
        },
        &tx,
    )
    .await
    .unwrap();
    let active_idx = state.pending_confirmation_entry_idx;
    state.pending_confirmation_feedback = "keep this draft".into();
    let mut confirmation = shell_confirmation("Invalid question");
    confirmation.tool_name = "AskUserQuestion".into();
    confirmation.operation_type = ConfirmationType::AskUserQuestion;
    confirmation.details = ConfirmationDetails::AskUserQuestion { questions: vec![] };
    confirmation.outcome = Some("Invalid AskUserQuestion: expected 1-4 questions".into());
    confirmation.outcome_state = ConfirmationOutcomeState::Rejected;
    for _ in 0..2 {
        handle_stream_update(
            &mut state,
            StreamMessage::ToolConfirmationRequest {
                message_id: 0,
                tool_call_id: "invalid-question".into(),
                originating_tool_call_id: Some("child-question".into()),
                confirmation: confirmation.clone(),
            },
            &tx,
        )
        .await
        .unwrap();
    }
    assert!(matches!(rx.try_recv().unwrap(), AgentRequest::ConfirmTool {
        tool_call_id, outcome: crate::types::ToolConfirmationOutcome::Cancel, feedback: Some(reason),
    } if tool_call_id == "invalid-question" && reason.contains("1-4 questions")));
    assert!(rx.try_recv().is_err(), "重复失败卡不能重复答复 waiter");
    assert!(state.is_awaiting_confirmation);
    assert_eq!(
        state.pending_tool_call_id.as_deref(),
        Some("valid-approval")
    );
    assert_eq!(state.pending_confirmation_entry_idx, active_idx);
    assert_eq!(state.chat_list_state.selected(), active_idx);
    assert_eq!(state.pending_confirmation_feedback, "keep this draft");
    assert!(state.pending_confirmation_queue.is_empty());
    state.cancel_confirmation_by_correlation_id("invalid-question", "cancelled");
    let rejected_entries: Vec<_> = state
        .chat_history
        .iter()
        .filter(|entry| entry.confirmation_correlation_id.as_deref() == Some("invalid-question"))
        .collect();
    assert_eq!(rejected_entries.len(), 2);
    for entry in rejected_entries {
        let rejected = entry.confirmation.as_ref().unwrap();
        assert_eq!(rejected.outcome_state, ConfirmationOutcomeState::Rejected);
        assert_eq!(rejected.outcome, confirmation.outcome);
    }
    let active = state.chat_history[active_idx.unwrap()]
        .confirmation
        .as_ref()
        .unwrap();
    assert_eq!(active.outcome_state, ConfirmationOutcomeState::Pending);
    assert!(active.outcome.is_none());
}

#[tokio::test]
async fn confirmation_terminal_cleanup_is_scoped_and_idempotent() {
    use crate::types::ConfirmationOutcomeState as Outcome;
    for failed in [false, true] {
        for background_first in [false, true] {
            let mut state = ChatState::test_fixture();
            state.approval_mode = crate::types::ApprovalMode::Auto;
            let (tx, mut rx) = mpsc::channel(16);
            handle_stream_update(
                &mut state,
                StreamMessage::Start {
                    message_id: 81,
                    kind: StreamStartKind::Operation,
                },
                &tx,
            )
            .await
            .unwrap();
            handle_stream_update(
                &mut state,
                StreamMessage::ToolCalls {
                    message_id: 81,
                    tool_calls: ["main-1", "main-2"]
                        .into_iter()
                        .map(|id| StarToolCall {
                            id: id.to_string(),
                            ..agent_tool_call()
                        })
                        .collect(),
                },
                &tx,
            )
            .await
            .unwrap();
            state
                .tool_call_message_ids
                .insert("other-tool".to_string(), 82);
            let mut requests = vec![
                ("corr-main-1", Some("main-1"), 81),
                ("corr-main-2", Some("main-2"), 81),
                // 共享 bus 给后台卡也附带主 message_id，不能据此取消。
                ("corr-background", Some("background-tool"), 81),
                ("corr-unknown", None, 81),
                ("corr-other-message", Some("other-tool"), 82),
            ];
            if background_first {
                requests.rotate_right(3);
            }
            for (corr, origin, message_id) in requests {
                handle_stream_update(
                    &mut state,
                    StreamMessage::ToolConfirmationRequest {
                        message_id,
                        tool_call_id: corr.to_string(),
                        originating_tool_call_id: origin.map(str::to_string),
                        confirmation: shell_confirmation("MCP still requires explicit approval"),
                    },
                    &tx,
                )
                .await
                .unwrap();
            }
            state.pending_confirmation_feedback = "keep background draft".to_string();
            let terminal = if failed {
                StreamMessage::Error {
                    message_id: 81,
                    error: "StreamTimeout".to_string(),
                }
            } else {
                StreamMessage::Done { message_id: 81 }
            };
            handle_stream_update(&mut state, terminal, &tx)
                .await
                .unwrap();
            let mut cancelled = Vec::new();
            while let Ok(request) = rx.try_recv() {
                let AgentRequest::ConfirmTool {
                    tool_call_id,
                    outcome,
                    ..
                } = request
                else {
                    panic!("terminal cleanup must only send a rejection");
                };
                assert!(matches!(
                    outcome,
                    crate::types::ToolConfirmationOutcome::Cancel
                ));
                cancelled.push(tool_call_id);
            }
            cancelled.sort();
            assert_eq!(cancelled, ["corr-main-1", "corr-main-2"]);
            for entry in state
                .chat_history
                .iter()
                .filter(|entry| entry.confirmation.is_some())
            {
                let confirmation = entry.confirmation.as_ref().unwrap();
                let corr = entry.confirmation_correlation_id.as_deref().unwrap();
                if corr.starts_with("corr-main") {
                    assert_eq!(confirmation.outcome_state, Outcome::Cancelled);
                    assert!(confirmation.outcome.is_some());
                } else {
                    assert!(matches!(
                        confirmation.outcome_state,
                        Outcome::Pending | Outcome::Queued
                    ));
                }
            }
            assert!(state.is_awaiting_confirmation);
            assert_eq!(
                state.pending_tool_call_id.as_deref(),
                Some("corr-background")
            );
            assert_eq!(state.pending_confirmation_queue.len(), 2);
            if background_first {
                assert_eq!(state.pending_confirmation_feedback, "keep background draft");
            }
            let history_len = state.chat_history.len();
            for update in [
                StreamMessage::Done { message_id: 81 },
                StreamMessage::Error {
                    message_id: 81,
                    error: "duplicate".to_string(),
                },
            ] {
                handle_stream_update(&mut state, update, &tx).await.unwrap();
            }
            assert_eq!(state.chat_history.len(), history_len);
            assert_eq!(
                state.pending_tool_call_id.as_deref(),
                Some("corr-background")
            );
            assert_eq!(state.pending_confirmation_queue.len(), 2);
            assert_eq!(state.last_turn_failed, failed);
            assert!(
                rx.try_recv().is_err(),
                "duplicate terminal cannot issue more decisions"
            );
        }
    }
}

#[tokio::test]
async fn confirmation_terminal_cleanup_releases_current_card_and_keeps_history_terminal() {
    use crate::types::ConfirmationOutcomeState as Outcome;
    let mut state = ChatState::test_fixture();
    let (tx, mut rx) = mpsc::channel(4);
    state
        .tool_call_message_ids
        .insert("main-tool".to_string(), 91);
    handle_stream_update(
        &mut state,
        StreamMessage::ToolConfirmationRequest {
            message_id: 91,
            tool_call_id: "corr-main".to_string(),
            originating_tool_call_id: Some("main-tool".to_string()),
            confirmation: shell_confirmation("requires explicit approval"),
        },
        &tx,
    )
    .await
    .unwrap();
    let idx = state.pending_confirmation_entry_idx.unwrap();
    handle_stream_update(&mut state, StreamMessage::Done { message_id: 91 }, &tx)
        .await
        .unwrap();
    assert_eq!(
        state.chat_history[idx]
            .confirmation
            .as_ref()
            .unwrap()
            .outcome_state,
        Outcome::Cancelled
    );
    assert!(!state.is_awaiting_confirmation);
    assert!(state.pending_tool_call_id.is_none());
    assert!(state.pending_message_id.is_none());
    assert!(state.pending_confirmation_entry_idx.is_none());
    assert!(!state
        .modal_stack
        .iter()
        .any(|modal| matches!(modal, crate::ui::state::modal::Modal::PermissionConfirm)));
    assert!(matches!(
        rx.try_recv().unwrap(),
        AgentRequest::ConfirmTool {
            outcome: crate::types::ToolConfirmationOutcome::Cancel,
            ..
        }
    ));
}

#[tokio::test]
async fn confirmation_cancel_trace_is_correlation_scoped_and_late_requests_stay_cancelled() {
    use crate::types::ConfirmationOutcomeState as Outcome;
    let mut state = ChatState::test_fixture();
    let (tx, mut rx) = mpsc::channel(4);
    for corr in ["active", "queued", "next"] {
        handle_stream_update(
            &mut state,
            StreamMessage::ToolConfirmationRequest {
                message_id: 1,
                tool_call_id: corr.to_string(),
                originating_tool_call_id: None,
                confirmation: shell_confirmation("requires approval"),
            },
            &tx,
        )
        .await
        .unwrap();
    }
    for corr in ["queued", "queued", "active", "late"] {
        handle_stream_update(
            &mut state,
            StreamMessage::Trace {
                message_id: 999, // 通知不依赖主流 message_id，只按 correlation 对应。
                event: "tool_confirmation_cancelled".to_string(),
                payload: serde_json::json!({"correlation_id": corr}),
            },
            &tx,
        )
        .await
        .unwrap();
    }
    assert_eq!(state.pending_tool_call_id.as_deref(), Some("next"));
    assert!(state.pending_confirmation_queue.is_empty());
    handle_stream_update(
        &mut state,
        StreamMessage::ToolConfirmationRequest {
            message_id: 1,
            tool_call_id: "late".to_string(),
            originating_tool_call_id: None,
            confirmation: shell_confirmation("already cancelled"),
        },
        &tx,
    )
    .await
    .unwrap();
    assert_eq!(
        state
            .chat_history
            .last()
            .unwrap()
            .confirmation
            .as_ref()
            .unwrap()
            .outcome_state,
        Outcome::Cancelled
    );
    assert_eq!(state.pending_tool_call_id.as_deref(), Some("next"));
    assert_eq!(
        state.chat_list_state.selected(),
        state.pending_confirmation_entry_idx
    );
    assert!(state.pending_confirmation_queue.is_empty());
    assert!(
        rx.try_recv().is_err(),
        "backend cancellation cannot become a new approval"
    );
    // 已有用户裁决不能被迟到取消重写。
    let idx = state.pending_confirmation_entry_idx.unwrap();
    let confirmation = state.chat_history[idx].confirmation.as_mut().unwrap();
    confirmation.outcome = Some("Allowed once".to_string());
    confirmation.outcome_state = Outcome::AllowedOnce;
    state.clear_pending_confirmation();
    state.cancel_confirmation_by_correlation_id("next", "late cancel");
    assert_eq!(
        state.chat_history[idx]
            .confirmation
            .as_ref()
            .unwrap()
            .outcome_state,
        Outcome::AllowedOnce
    );
}

#[tokio::test]
async fn confirmation_late_request_needs_tool_evidence_not_terminal_message_id() {
    use crate::types::ConfirmationOutcomeState as Outcome;
    let mut state = ChatState::test_fixture();
    let (tx, mut rx) = mpsc::channel(4);
    state.complete_task_message_ids.insert(100);
    state
        .tool_call_message_ids
        .insert("finished-main".to_string(), 100);
    for (corr, origin) in [
        ("late-main", "finished-main"),
        ("background", "unknown-background"),
    ] {
        handle_stream_update(
            &mut state,
            StreamMessage::ToolConfirmationRequest {
                message_id: 100,
                tool_call_id: corr.to_string(),
                originating_tool_call_id: Some(origin.to_string()),
                confirmation: shell_confirmation("still fail closed"),
            },
            &tx,
        )
        .await
        .unwrap();
    }
    let confirmation_state = |correlation_id| {
        state
            .chat_history
            .iter()
            .find(|entry| entry.confirmation_correlation_id.as_deref() == Some(correlation_id))
            .and_then(|entry| entry.confirmation.as_ref())
            .unwrap()
            .outcome_state
            .clone()
    };
    assert_eq!(confirmation_state("late-main"), Outcome::Cancelled);
    assert_eq!(state.pending_tool_call_id.as_deref(), Some("background"));
    assert_eq!(confirmation_state("background"), Outcome::Pending);
    assert!(
        matches!(rx.try_recv().unwrap(), AgentRequest::ConfirmTool { tool_call_id, outcome: crate::types::ToolConfirmationOutcome::Cancel, .. } if tool_call_id == "late-main")
    );
    assert!(rx.try_recv().is_err());
}

fn shell_confirmation(command: &str) -> crate::types::ToolConfirmation {
    crate::types::ToolConfirmation {
        tool_name: "Bash".to_string(),
        operation_type: crate::types::ConfirmationType::Generic,
        details: crate::types::ConfirmationDetails::Generic {
            title: "Permission required: Bash".to_string(),
            prompt: format!("`Bash` needs approval before it can run.\n\n{command}"),
        },
        is_dangerous: true,
        outcome: None,
        outcome_state: Default::default(),
        reason: None,
        presentation: Default::default(),
    }
}

#[tokio::test]
async fn cache_warnings_are_transient_deduplicated_and_do_not_touch_history() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let history_len = state.chat_history.len();
    let costly_cache_write = crate::types::StarUsage {
        prompt_tokens: 900,
        completion_tokens: 10,
        total_tokens: 910,
        cache_read_tokens: 100,
        cache_creation_tokens: 20_000,
        cache_telemetry_reported: true,
    };

    handle_stream_update(
        &mut state,
        StreamMessage::TokenCount {
            message_id: 41,
            tokens: 910,
            usage: Some(costly_cache_write.clone()),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert_eq!(state.toast_queue.len(), 1);
    assert!(matches!(state.toast_queue[0].kind, ToastKind::Warning));
    assert_eq!(state.chat_history.len(), history_len);

    handle_stream_update(
        &mut state,
        StreamMessage::TokenCount {
            message_id: 41,
            tokens: 910,
            usage: Some(costly_cache_write),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert_eq!(state.toast_queue.len(), 1);

    handle_stream_update(
        &mut state,
        StreamMessage::TokenCount {
            message_id: 41,
            tokens: 1_010,
            usage: Some(crate::types::StarUsage {
                prompt_tokens: 100,
                completion_tokens: 10,
                total_tokens: 1_010,
                cache_read_tokens: 900,
                cache_creation_tokens: 30_000,
                cache_telemetry_reported: true,
            }),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert_eq!(state.toast_queue.len(), 1);
    assert_eq!(state.chat_history.len(), history_len);
}

#[tokio::test]
async fn latest_provider_usage_replaces_prior_response_and_unknown_cache_clears_counters() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let message_id = 43;
    let first = crate::types::StarUsage {
        prompt_tokens: 900,
        completion_tokens: 10,
        total_tokens: 910,
        cache_read_tokens: 800,
        cache_creation_tokens: 50,
        cache_telemetry_reported: true,
    };
    let second = crate::types::StarUsage {
        prompt_tokens: 20,
        completion_tokens: 5,
        total_tokens: 25,
        cache_read_tokens: 999,
        cache_creation_tokens: 999,
        cache_telemetry_reported: false,
    };

    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id,
            kind: StreamStartKind::UserTurn {
                model: "gpt-4o".to_string(),
            },
        },
        &agent_tx,
    )
    .await
    .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::TokenCount {
            message_id,
            tokens: first.total_tokens,
            usage: Some(first.clone()),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::TokenCount {
            message_id,
            tokens: second.total_tokens,
            usage: Some(second.clone()),
        },
        &agent_tx,
    )
    .await
    .unwrap();

    assert_eq!(state.token_count, 25);
    let usage = state.token_usage.expect("latest usage");
    assert_eq!(usage.prompt_tokens, 20);
    assert_eq!(usage.completion_tokens, 5);
    assert_eq!(usage.total_tokens, 25);
    assert!(!usage.cache_telemetry_reported);
    assert_eq!(state.cache_read_tokens, 0);
    assert_eq!(state.cache_creation_tokens, 0);
    let expected = crate::ui::utils::cost::compute_response_cost(&first, "gpt-4o")
        .expect("gpt-4o has pricing")
        + crate::ui::utils::cost::compute_response_cost(&second, "gpt-4o")
            .expect("gpt-4o has pricing");
    assert_eq!(state.response_costs.get(&message_id), Some(&expected));
}

#[tokio::test]
async fn operation_start_preserves_latest_provider_usage_and_cache_counters() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let usage = crate::types::StarUsage {
        prompt_tokens: 100,
        completion_tokens: 10,
        total_tokens: 110,
        cache_read_tokens: 40,
        cache_creation_tokens: 3,
        cache_telemetry_reported: true,
    };
    state.token_count = usage.total_tokens;
    state.token_usage = Some(usage.clone());
    state.cache_read_tokens = usage.cache_read_tokens as u64;
    state.cache_creation_tokens = usage.cache_creation_tokens as u64;

    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id: 44,
            kind: StreamStartKind::Operation,
        },
        &agent_tx,
    )
    .await
    .unwrap();

    assert_eq!(state.token_count, 110);
    let restored = state.token_usage.as_ref().expect("usage is preserved");
    assert_eq!(restored.total_tokens, usage.total_tokens);
    assert_eq!(restored.cache_read_tokens, usage.cache_read_tokens);
    assert_eq!(restored.cache_creation_tokens, usage.cache_creation_tokens);
    assert!(restored.cache_telemetry_reported);
    assert_eq!(state.cache_read_tokens, 40);
    assert_eq!(state.cache_creation_tokens, 3);
}

#[tokio::test]
async fn new_request_keeps_usage_as_baseline_while_compression_stats_preserve_it() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let usage = crate::types::StarUsage {
        prompt_tokens: 100,
        completion_tokens: 10,
        total_tokens: 110,
        cache_read_tokens: 40,
        cache_creation_tokens: 3,
        cache_telemetry_reported: true,
    };
    state.token_count = usage.total_tokens;
    state.token_usage = Some(usage.clone());
    state.cache_read_tokens = usage.cache_read_tokens as u64;
    state.cache_creation_tokens = usage.cache_creation_tokens as u64;

    handle_stream_update(
        &mut state,
        StreamMessage::StatsUpdate {
            au2_compressed: true,
            token_usage: Some(crate::types::StarUsage {
                total_tokens: 9_999,
                ..Default::default()
            }),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert_eq!(state.token_usage.as_ref().unwrap().total_tokens, 110);
    assert_eq!(state.cache_read_tokens, 40);

    state.cache_warning_shown.insert((
        1,
        crate::agent::cache_warning::CacheWarningType::HighCreationCost,
    ));
    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id: 44,
            kind: StreamStartKind::UserTurn {
                model: "test-model".to_string(),
            },
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert_eq!(state.token_count, 0);
    // 上一回合用量保留为本回合基线，直到下次 TokenCount 整体替换：
    // 真实 usage 只在回合末到达，清空它会让 UI 退回字符数估算并横跳。
    assert_eq!(state.token_usage.as_ref().unwrap().total_tokens, 110);
    assert_eq!(state.cache_read_tokens, 40);
    assert_eq!(state.cache_creation_tokens, 3);
    assert!(state.cache_warning_shown.is_empty());
}

#[tokio::test]
async fn token_count_accumulates_turn_totals_per_provider_response() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let message_id = 47;
    let first = crate::types::StarUsage {
        prompt_tokens: 100,
        completion_tokens: 20,
        total_tokens: 120,
        ..Default::default()
    };
    let second = crate::types::StarUsage {
        prompt_tokens: 200,
        completion_tokens: 30,
        total_tokens: 230,
        ..Default::default()
    };

    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id,
            kind: StreamStartKind::UserTurn {
                model: "gpt-4o".to_string(),
            },
        },
        &agent_tx,
    )
    .await
    .unwrap();
    for usage in [&first, &second] {
        handle_stream_update(
            &mut state,
            StreamMessage::TokenCount {
                message_id,
                tokens: usage.total_tokens,
                usage: Some((*usage).clone()),
            },
            &agent_tx,
        )
        .await
        .unwrap();
    }

    // 回合累计口径：逐响应 total_tokens 求和，工具循环每完成一轮涨一格。
    assert_eq!(state.turn_tokens, first.total_tokens + second.total_tokens);
    // token_usage 保持「最近一次响应」的上下文口径，不能被累加污染。
    assert_eq!(
        state.token_usage.as_ref().map(|u| u.total_tokens),
        Some(second.total_tokens)
    );
}

#[tokio::test]
async fn user_turn_start_resets_turn_cumulative_tokens_but_operation_start_does_not() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    state.turn_tokens = 350;

    // 子操作的 Start（hook / 注入请求）不属于新回合，累计不得清零。
    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id: 48,
            kind: StreamStartKind::Operation,
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert_eq!(state.turn_tokens, 350);

    // 新用户回合开始：↓ 计数只统计本回合，归零等第一条 provider 响应回来。
    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id: 49,
            kind: StreamStartKind::UserTurn {
                model: "gpt-4o".to_string(),
            },
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert_eq!(state.turn_tokens, 0);
}

#[tokio::test]
async fn terminal_messages_settle_accumulated_cost_once_and_ignore_late_usage() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let message_id = 45;
    let first = crate::types::StarUsage {
        prompt_tokens: 100,
        completion_tokens: 20,
        total_tokens: 120,
        ..Default::default()
    };
    let second = crate::types::StarUsage {
        prompt_tokens: 200,
        completion_tokens: 30,
        total_tokens: 230,
        ..Default::default()
    };
    let late = crate::types::StarUsage {
        prompt_tokens: 999,
        completion_tokens: 999,
        total_tokens: 1_998,
        ..Default::default()
    };

    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id,
            kind: StreamStartKind::UserTurn {
                model: "gpt-4o".to_string(),
            },
        },
        &agent_tx,
    )
    .await
    .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::TextDelta {
            message_id,
            content: "answer".to_string(),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    for usage in [&first, &second] {
        handle_stream_update(
            &mut state,
            StreamMessage::TokenCount {
                message_id,
                tokens: usage.total_tokens,
                usage: Some((*usage).clone()),
            },
            &agent_tx,
        )
        .await
        .unwrap();
    }

    let expected = crate::ui::utils::cost::compute_response_cost(&first, "gpt-4o")
        .expect("gpt-4o has pricing")
        + crate::ui::utils::cost::compute_response_cost(&second, "gpt-4o")
            .expect("gpt-4o has pricing");
    handle_stream_update(&mut state, StreamMessage::Done { message_id }, &agent_tx)
        .await
        .unwrap();
    assert_eq!(state.total_cost, expected);
    assert_eq!(
        state.chat_history.last().and_then(|entry| entry.cost),
        Some(expected)
    );
    assert!(state.complete_task_message_ids.contains(&message_id));
    assert!(!state.response_costs.contains_key(&message_id));
    assert!(!state.response_models.contains_key(&message_id));

    handle_stream_update(&mut state, StreamMessage::Done { message_id }, &agent_tx)
        .await
        .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::TokenCount {
            message_id,
            tokens: late.total_tokens,
            usage: Some(late),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert_eq!(state.total_cost, expected);
    assert_eq!(state.token_count, second.total_tokens);
}

#[tokio::test]
async fn error_settles_accumulated_cost_once() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let message_id = 46;
    let usage = crate::types::StarUsage {
        prompt_tokens: 100,
        completion_tokens: 20,
        total_tokens: 120,
        ..Default::default()
    };
    let expected = crate::ui::utils::cost::compute_response_cost(&usage, "gpt-4o")
        .expect("gpt-4o has pricing");

    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id,
            kind: StreamStartKind::UserTurn {
                model: "gpt-4o".to_string(),
            },
        },
        &agent_tx,
    )
    .await
    .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::TokenCount {
            message_id,
            tokens: usage.total_tokens,
            usage: Some(usage),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::Error {
            message_id,
            error: "invalid API key".to_string(),
        },
        &agent_tx,
    )
    .await
    .unwrap();

    assert_eq!(state.total_cost, expected);
    assert_eq!(
        state.chat_history.last().and_then(|entry| entry.cost),
        Some(expected)
    );
    assert!(state.complete_task_message_ids.contains(&message_id));
    handle_stream_update(&mut state, StreamMessage::Done { message_id }, &agent_tx)
        .await
        .unwrap();
    assert_eq!(state.total_cost, expected);
}

#[tokio::test]
async fn auto_continue_retains_accumulated_cost_for_same_message_id() {
    let mut state = ChatState::new();
    let (agent_tx, mut agent_rx) = mpsc::channel(1);
    let message_id = 47;
    let first = crate::types::StarUsage {
        prompt_tokens: 100,
        completion_tokens: 20,
        total_tokens: 120,
        ..Default::default()
    };
    let second = crate::types::StarUsage {
        prompt_tokens: 50,
        completion_tokens: 10,
        total_tokens: 60,
        ..Default::default()
    };
    state.auto_continue_enabled = true;
    state.auto_continue_remaining = 1;

    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id,
            kind: StreamStartKind::UserTurn {
                model: "gpt-4o".to_string(),
            },
        },
        &agent_tx,
    )
    .await
    .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::TextDelta {
            message_id,
            content: "working".to_string(),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::ToolCalls {
            message_id,
            tool_calls: vec![StarToolCall {
                id: "call-1".to_string(),
                call_type: "function".to_string(),
                function: StarToolCallFunction {
                    name: "Read".to_string(),
                    arguments: "{}".to_string(),
                },
            }],
        },
        &agent_tx,
    )
    .await
    .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::TokenCount {
            message_id,
            tokens: first.total_tokens,
            usage: Some(first.clone()),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    handle_stream_update(&mut state, StreamMessage::Done { message_id }, &agent_tx)
        .await
        .unwrap();
    let AgentRequest::SendMessage {
        message_id: continued_id,
        ..
    } = agent_rx.recv().await.expect("auto-continue request")
    else {
        panic!("expected auto-continue request");
    };
    assert_eq!(continued_id, message_id);
    assert_eq!(state.total_cost, 0.0);
    assert!(state.response_costs.contains_key(&message_id));

    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id,
            kind: StreamStartKind::UserTurn {
                model: "different-model".to_string(),
            },
        },
        &agent_tx,
    )
    .await
    .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::TextDelta {
            message_id,
            content: " final".to_string(),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::TokenCount {
            message_id,
            tokens: second.total_tokens,
            usage: Some(second.clone()),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    handle_stream_update(&mut state, StreamMessage::Done { message_id }, &agent_tx)
        .await
        .unwrap();

    let expected = crate::ui::utils::cost::compute_response_cost(&first, "gpt-4o")
        .expect("gpt-4o has pricing")
        + crate::ui::utils::cost::compute_response_cost(&second, "gpt-4o")
            .expect("gpt-4o has pricing");
    assert_eq!(state.total_cost, expected);
    assert!(!state.response_costs.contains_key(&message_id));
    assert!(!state.response_models.contains_key(&message_id));
}

#[tokio::test]
async fn reported_zero_cache_telemetry_replaces_prior_cache_counters() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    state.cache_read_tokens = 500;
    state.cache_creation_tokens = 250;

    handle_stream_update(
        &mut state,
        StreamMessage::TokenCount {
            message_id: 42,
            tokens: 100,
            usage: Some(crate::types::StarUsage {
                prompt_tokens: 100,
                total_tokens: 100,
                cache_telemetry_reported: true,
                ..Default::default()
            }),
        },
        &agent_tx,
    )
    .await
    .unwrap();

    assert_eq!(state.cache_read_tokens, 0);
    assert_eq!(state.cache_creation_tokens, 0);
}

/// 流式期间中插条目（工具块等）不得清掉进行中的拖选：
/// 锚点索引自适应 +1，选区保住（此前直接 clear，表现为“拖选总是断”）。
#[test]
fn insert_shifts_selection_anchors_instead_of_clearing() {
    let mut state = crate::ui::state::ChatState::new();
    state.text_selection.start_selection(1, 0, 0);
    state.text_selection.update_selection(2, 3, 7);

    shift_index_caches_after_insert(&mut state, 2);

    assert_eq!(state.text_selection.start_entry_idx, Some(1));
    assert_eq!(state.text_selection.end_entry_idx, Some(3));
    assert_eq!(state.text_selection.end, Some((3, 7)));
    assert!(state.text_selection.is_selecting, "拖选进行中不得被打断");
}

/// 插入点在选区之前：两个锚点都要 +1。
#[test]
fn insert_before_selection_shifts_both_anchors() {
    let mut state = crate::ui::state::ChatState::new();
    state.text_selection.start_selection(2, 1, 0);
    state.text_selection.update_selection(4, 0, 5);

    shift_index_caches_after_insert(&mut state, 1);

    assert_eq!(state.text_selection.start_entry_idx, Some(3));
    assert_eq!(state.text_selection.end_entry_idx, Some(5));
}

/// 删除条目：锚点命中被删条目才清除，否则索引自适应 -1 保住选区。
#[test]
fn removal_keeps_selection_unless_anchor_entry_is_removed() {
    let mut state = crate::ui::state::ChatState::new();
    // 占位条目撑出足够的长度，避免触发 pos >= len 早退保护
    while state.chat_history.len() < 5 {
        state.chat_history.push(ChatEntry::assistant("pad"));
    }
    state.text_selection.start_selection(1, 0, 0);
    state.text_selection.update_selection(3, 2, 4);

    remove_chat_entry_and_shift_indices(&mut state, 2);
    assert_eq!(state.text_selection.start_entry_idx, Some(1));
    assert_eq!(state.text_selection.end_entry_idx, Some(2));

    remove_chat_entry_and_shift_indices(&mut state, 1);
    assert!(
        state.text_selection.start.is_none(),
        "锚点条目被删时选区必须清除"
    );
}

/// 模型调用失败**不弹模态** —— 无论错误种类。
///
/// 错误信息已经落在两个地方：聊天记录里的一条 Error 条目（原始错误全文）
/// 与状态栏的一行精简提示。用户要的动作也不需要模态承载：
/// 重发 → 输入框按 Esc；换 provider → Ctrl+P → Providers。
///
/// 浮层唯一多出来的东西是"抢焦点"：它打断正在输入的下一条消息，
/// 而错误并没有因为多了个模态而更容易被看到。
///
/// 这条测试同时锁住两件事：**不弹模态**，且**错误不丢**。
#[tokio::test]
async fn a_model_failure_never_opens_a_modal_but_stays_visible() {
    let localized_error = i18n::t1("ui.status.error").replace(
        "{error}",
        "The model call failed.\n\nResponseError: Response contained no choices",
    );
    for (message_id, error) in [
        (
            90,
            "error sending request for url (https://api.example.com/v1)",
        ),
        (91, "401 Unauthorized"),
        (94, localized_error.as_str()),
        (
            93,
            "Error: The model call failed.\n\nResponseError: Response contained no choices",
        ),
        (
            92,
            "The model call failed.\n\nOriginal error: Provider error: rig deepseek stream",
        ),
    ] {
        let mut state = ChatState::test_fixture();
        let (agent_tx, _agent_rx) = mpsc::channel(1);

        handle_stream_update(
            &mut state,
            StreamMessage::Start {
                message_id,
                kind: StreamStartKind::UserTurn {
                    model: "gpt-4o".to_string(),
                },
            },
            &agent_tx,
        )
        .await
        .unwrap();
        handle_stream_update(
            &mut state,
            StreamMessage::Error {
                message_id,
                error: error.to_string(),
            },
            &agent_tx,
        )
        .await
        .unwrap();

        assert!(
            state.modal_stack.is_empty(),
            "模型失败不该弹模态（error={error:?}），实际栈：{:?}",
            state.modal_stack
        );
        let label = i18n::t1("ui.status.error");
        let prefix = label.split("{error}").next().unwrap_or("");
        let content = &state.chat_history.last().unwrap().content;
        assert!(
            !content.starts_with(&format!("{prefix}{prefix}")),
            "错误前缀只能添加一次"
        );
        // 错误仍要完整可见，并且 Esc 仍能重发上一条。
        assert!(
            content.starts_with(prefix) && content.contains(error),
            "错误必须留在聊天记录里（error={error:?}）"
        );
        assert!(
            state.last_turn_failed,
            "Esc 重发的判据必须置位（error={error:?}）"
        );
    }
}

// ── 软失败 / 回合终结性门控：工具失败不终结回合时只灰化，回合 Error 才提级红 ──

/// 失败的工具结果到达时应置为 SoftError，正常 Done 收尾后保持软失败。
///
///之前失败结果一律红 ：模型自己重试就能修好的工具报错（比如一次 Grep 空手而归、
/// Bash 退出码非零）会在流水里挂满红灯，视觉上和"回合失败了"分不开。
#[tokio::test]
async fn failed_tool_results_arrive_soft_and_stay_soft_on_normal_done() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let message_id = 71;

    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id,
            kind: StreamStartKind::UserTurn {
                model: "gpt-4o".to_string(),
            },
        },
        &agent_tx,
    )
    .await
    .unwrap();

    handle_tool_result_message(
        &mut state,
        message_id,
        StarToolCall {
            id: "call-1".to_string(),
            ..agent_tool_call()
        },
        ToolResult {
            success: false,
            output: None,
            error: Some("bash exited with code 1".to_string()),
            data: None,
            llm_content: None,
        },
    );

    let entry = state
        .chat_history
        .iter()
        .find(|e| e.entry_type == ChatEntryType::ToolResult)
        .expect("failed result must create a ToolResult entry");
    assert_eq!(
        entry.status,
        Some(EntryStatus::SoftError),
        "失败结果到达时应为软失败，而不是红 "
    );

    // 回合正常收尾：软失败保持灰化，不提级。
    handle_stream_update(&mut state, StreamMessage::Done { message_id }, &agent_tx)
        .await
        .unwrap();
    let entry = state
        .chat_history
        .iter()
        .find(|e| e.entry_type == ChatEntryType::ToolResult)
        .unwrap();
    assert_eq!(
        entry.status,
        Some(EntryStatus::SoftError),
        "正常 Done 不该把软失败提级成红 "
    );
}

/// 回合走到 Error（终结性失败）时，本回合的软失败全部提级回红 ——
/// 用户需要一眼看到是哪些工具坏了。
#[tokio::test]
async fn turn_error_promotes_soft_tool_failures_back_to_red() {
    let mut state = ChatState::new();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let message_id = 72;

    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id,
            kind: StreamStartKind::UserTurn {
                model: "gpt-4o".to_string(),
            },
        },
        &agent_tx,
    )
    .await
    .unwrap();

    handle_tool_result_message(
        &mut state,
        message_id,
        StarToolCall {
            id: "call-1".to_string(),
            ..agent_tool_call()
        },
        ToolResult {
            success: false,
            output: None,
            error: Some("connection reset".to_string()),
            data: None,
            llm_content: None,
        },
    );
    assert!(
        state
            .chat_history
            .iter()
            .any(|e| e.status == Some(EntryStatus::SoftError)),
        "前置条件：失败结果先以软失败落库"
    );

    handle_stream_update(
        &mut state,
        StreamMessage::Error {
            message_id,
            error: "stream failed".to_string(),
        },
        &agent_tx,
    )
    .await
    .unwrap();

    let entry = state
        .chat_history
        .iter()
        .find(|e| e.entry_type == ChatEntryType::ToolResult)
        .unwrap();
    assert_eq!(
        entry.status,
        Some(EntryStatus::Error),
        "回合终结性失败必须把本回合的软失败提级回红 "
    );
}

/// auto_compact Trace 除 toast 外，必须往对话区插一条 `Context compacted: …`
/// 的可见提示行 —— toast 一闪而过，而"上下文被压缩过"是用户必须知道的事。
#[tokio::test]
async fn auto_compact_trace_inserts_a_visible_chat_line() {
    let mut state = ChatState::test_fixture();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let before = state.chat_history.len();

    handle_stream_update(
        &mut state,
        StreamMessage::Trace {
            message_id: 1,
            event: "auto_compact".to_string(),
            payload: serde_json::json!({
                "on": true,
                "tokens_before": 120000u64,
                "tokens_after": 50000u64,
                "strategy": "auto_compact",
            }),
        },
        &agent_tx,
    )
    .await
    .unwrap();

    assert!(state.chat_history.len() > before, "必须插入一条可见条目");
    let line = &state.chat_history[state.chat_history.len() - 1];
    assert!(
        line.content
            .contains("Context compacted: 120000 → 50000 tokens (auto_compact)"),
        "提示行必须带压缩前后 token 数与策略：{:?}",
        line.content
    );

    // 相邻重复的 Trace 不再插第二条
    handle_stream_update(
        &mut state,
        StreamMessage::Trace {
            message_id: 1,
            event: "auto_compact".to_string(),
            payload: serde_json::json!({
                "on": true,
                "tokens_before": 120000u64,
                "tokens_after": 50000u64,
                "strategy": "auto_compact",
            }),
        },
        &agent_tx,
    )
    .await
    .unwrap();
    assert_eq!(
        state.chat_history.len(),
        before + 1,
        "相邻重复提示只保留一条"
    );
    assert_eq!(
        state.toast_queue.back().unwrap().message,
        "Context compacted"
    );

    // 不等待真实时钟：完成提示到期，聊天中的结果仍保留。
    for toast in &mut state.toast_queue {
        toast.created_at = std::time::Instant::now() - std::time::Duration::from_secs(4);
    }
    state.expire_toasts();
    assert!(state.toast_queue.is_empty());
    assert_eq!(state.chat_history.len(), before + 1);
}

/// 中文完成提示覆盖无计数和后续压缩事件，原有用量不被覆盖。
#[tokio::test]
async fn auto_compact_feedback_is_localized_and_keeps_usage() {
    struct ResetLanguage;
    impl Drop for ResetLanguage {
        fn drop(&mut self) {
            i18n::reset_for_tests();
        }
    }
    let _reset_language = ResetLanguage;
    let mut state = ChatState::test_fixture();
    let root = tempfile::tempdir().unwrap();
    i18n::reload_for_language(i18n::UiLanguage::ZhCN, root.path()).unwrap();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    state.token_usage = Some(crate::types::StarUsage {
        prompt_tokens: 100,
        total_tokens: 110,
        cache_read_tokens: 40,
        ..Default::default()
    });
    state.cache_read_tokens = 40;
    for (payload, expected) in [
        (
            serde_json::json!({"on": true, "strategy": "predictive"}),
            "上下文已压缩（predictive）",
        ),
        (
            serde_json::json!({"on": true, "tokens_before": 120000, "tokens_after": 50000, "strategy": "auto_compact"}),
            "上下文已压缩：120000 → 50000 tokens（auto_compact）",
        ),
    ] {
        let before = state.chat_history.len();
        for _ in 0..2 {
            handle_stream_update(
                &mut state,
                StreamMessage::Trace {
                    message_id: 1,
                    event: "auto_compact".into(),
                    payload: payload.clone(),
                },
                &agent_tx,
            )
            .await
            .unwrap();
        }
        assert_eq!(state.chat_history.len(), before + 1);
        assert_eq!(state.chat_history.last().unwrap().content, expected);
        assert_eq!(state.toast_queue.back().unwrap().message, "上下文已压缩");
        assert_eq!(state.token_usage.as_ref().unwrap().total_tokens, 110);
        assert_eq!(state.cache_read_tokens, 40);
    }
    handle_stream_update(
        &mut state,
        StreamMessage::StatsUpdate {
            au2_compressed: true,
            token_usage: None,
        },
        &agent_tx,
    )
    .await
    .unwrap();
    let footer: String = crate::ui::components::status_line::build_status_lines(&state, 180)
        .iter()
        .flat_map(|line| &line.spans)
        .map(|span| span.content.as_ref())
        .collect();
    assert!(!footer.contains("[COMPACTED]"));
    assert_eq!(state.token_usage.as_ref().unwrap().total_tokens, 110);
}

#[tokio::test]
async fn phase_accuracy_reasoning_clears_analysis_and_retry_only_on_visible_output() {
    let (tx, _rx) = mpsc::channel(4);
    for status in [
        "Status: Analyzing task complexity...",
        "Status: Provider Error — retrying now (1/3)",
    ] {
        let mut state = ChatState::test_fixture();
        state.active_message_id = Some(42);
        state.stream_targets.insert(42, state.chat_history.len());
        state.current_status_line = Some(status.into());
        let waiting_since = Instant::now();
        state.model_wait_started_at = Some(waiting_since);
        let before = state.chat_history.len();
        handle_stream_update(
            &mut state,
            StreamMessage::ReasoningDelta {
                message_id: 42,
                content: " \n".into(),
            },
            &tx,
        )
        .await
        .unwrap();
        assert_eq!(state.current_status_line.as_deref(), Some(status));
        assert_eq!(state.model_wait_started_at, Some(waiting_since));
        assert_eq!(state.chat_history.len(), before);

        handle_stream_update(
            &mut state,
            StreamMessage::ReasoningDelta {
                message_id: 42,
                content: "Compare the branches.".into(),
            },
            &tx,
        )
        .await
        .unwrap();
        assert!(state.current_status_line.is_none(), "{status}");
        assert!(state.model_wait_started_at.is_none());
        assert_eq!(
            state
                .chat_history
                .last()
                .unwrap()
                .reasoning_content
                .as_deref(),
            Some("Compare the branches.")
        );
    }
}

#[tokio::test]
async fn phase_accuracy_reasoning_preserves_approval_and_error_status() {
    let (tx, _rx) = mpsc::channel(4);
    for (status, awaiting, failed) in [
        ("Waiting for approval", true, false),
        ("Error: provider unavailable", false, true),
    ] {
        let mut state = ChatState::test_fixture();
        state.active_message_id = Some(42);
        state.is_awaiting_confirmation = awaiting;
        state.last_turn_failed = failed;
        state.stream_targets.insert(42, state.chat_history.len());
        state.current_status_line = Some(status.into());
        handle_stream_update(
            &mut state,
            StreamMessage::ReasoningDelta {
                message_id: 42,
                content: "Late reasoning".into(),
            },
            &tx,
        )
        .await
        .unwrap();
        assert_eq!(state.current_status_line.as_deref(), Some(status));
    }
}

#[tokio::test]
async fn phase_accuracy_model_traces_replace_analysis_and_follow_request_boundaries() {
    let (tx, _rx) = mpsc::channel(4);
    let mut state = ChatState::test_fixture();
    state.active_message_id = Some(42);
    state.is_processing = true;
    state.current_status_line = Some("Status: Analyzing task complexity...".into());
    for (event, expected, waiting) in [
        (
            "model_request_preparing",
            Some(i18n::t1("ui.status.model_prepare")),
            false,
        ),
        (
            "model_request_started",
            Some(i18n::t1("ui.status.model_wait_no_ms")),
            true,
        ),
        ("model_first_chunk", None, false),
    ] {
        handle_stream_update(
            &mut state,
            StreamMessage::Trace {
                message_id: 42,
                event: event.into(),
                payload: serde_json::json!({}),
            },
            &tx,
        )
        .await
        .unwrap();
        assert_eq!(
            state.current_status_line.as_deref(),
            expected.as_deref(),
            "{event}"
        );
        assert_eq!(state.model_wait_started_at.is_some(), waiting, "{event}");
        let spinner: String =
            crate::ui::components::status_line::processing_spinner_line(&state, 180)
                .iter()
                .flat_map(|line| &line.spans)
                .map(|span| span.content.as_ref())
                .collect();
        assert!(!spinner.contains("Analyzing task complexity"), "{spinner}");
        for ready in [
            i18n::t1("ui.status.model_ready").replace("{ms}", "0"),
            i18n::t1("ui.status.model_ready_no_ms"),
        ] {
            assert!(
                !spinner.contains(ready.trim_start_matches("Status: ")),
                "首片段通知不能成为常驻阶段：{spinner}"
            );
        }
    }
}

#[tokio::test]
async fn phase_accuracy_first_chunk_preserves_unrelated_current_status() {
    let (tx, _rx) = mpsc::channel(4);
    for status in ["Running Read", "Error: tool failed"] {
        let mut state = ChatState::test_fixture();
        state.active_message_id = Some(42);
        state.current_status_line = Some(status.into());
        handle_stream_update(
            &mut state,
            StreamMessage::Trace {
                message_id: 42,
                event: "model_first_chunk".into(),
                payload: serde_json::json!({}),
            },
            &tx,
        )
        .await
        .unwrap();
        assert_eq!(state.current_status_line.as_deref(), Some(status));
    }
}

#[tokio::test]
async fn phase_accuracy_preparing_clears_previous_request_wait_clock() {
    let (tx, _rx) = mpsc::channel(4);
    let mut state = ChatState::test_fixture();
    state.active_message_id = Some(42);
    state.model_wait_started_at = Some(Instant::now());
    handle_stream_update(
        &mut state,
        StreamMessage::Trace {
            message_id: 42,
            event: "model_request_preparing".into(),
            payload: serde_json::json!({}),
        },
        &tx,
    )
    .await
    .unwrap();
    assert!(state.model_wait_started_at.is_none());
}

#[tokio::test]
async fn phase_accuracy_late_reasoning_cannot_mutate_the_current_turn() {
    let (tx, _rx) = mpsc::channel(4);
    let mut state = ChatState::test_fixture();
    state.active_message_id = Some(43);
    state.stream_targets.insert(42, state.chat_history.len());
    state.current_status_line = Some("Status: Analyzing task complexity...".into());
    let last_token = state.last_token_time;
    let before = state.chat_history.len();
    handle_stream_update(
        &mut state,
        StreamMessage::ReasoningDelta {
            message_id: 42,
            content: "Old turn reasoning".into(),
        },
        &tx,
    )
    .await
    .unwrap();
    assert_eq!(
        state.current_status_line.as_deref(),
        Some("Status: Analyzing task complexity...")
    );
    assert_eq!(state.last_token_time, last_token);
    assert_eq!(state.chat_history.len(), before);
}

#[tokio::test]
async fn phase_accuracy_model_traces_preserve_newer_turn_approval_and_errors() {
    let (tx, _rx) = mpsc::channel(4);
    for (active_id, awaiting, failed, completed) in [
        (43, false, false, false),
        (42, true, false, false),
        (42, false, true, false),
        (42, false, false, true),
    ] {
        for event in [
            "model_request_preparing",
            "model_request_started",
            "provider_request_started",
            "provider_response_headers",
            "provider_first_byte",
            "model_first_chunk",
            "agent_status",
        ] {
            let mut state = ChatState::test_fixture();
            state.active_message_id = Some(active_id);
            state.is_awaiting_confirmation = awaiting;
            state.last_turn_failed = failed;
            if completed {
                state.complete_task_message_ids.insert(42);
            }
            state.current_status_line = Some("Keep the current status".into());
            let waiting_since = Instant::now();
            state.model_wait_started_at = Some(waiting_since);
            let last_token = state.last_token_time;
            handle_stream_update(
                &mut state,
                StreamMessage::Trace {
                    message_id: 42,
                    event: event.into(),
                    payload: serde_json::json!({"message": "Analyzing task complexity..."}),
                },
                &tx,
            )
            .await
            .unwrap();
            assert_eq!(
                state.current_status_line.as_deref(),
                Some("Keep the current status"),
                "{event}, active={active_id}"
            );
            assert_eq!(state.model_wait_started_at, Some(waiting_since), "{event}");
            assert_eq!(state.last_token_time, last_token, "{event}");
        }
    }
}

#[tokio::test]
async fn phase_accuracy_empty_agent_status_does_not_advance_activity() {
    let (tx, _rx) = mpsc::channel(4);
    let mut state = ChatState::test_fixture();
    state.active_message_id = Some(42);
    state.last_token_time = None;
    state.current_status_line = Some("Status: preparing model request".into());
    handle_stream_update(
        &mut state,
        StreamMessage::Trace {
            message_id: 42,
            event: "agent_status".into(),
            payload: serde_json::json!({"message": " \n"}),
        },
        &tx,
    )
    .await
    .unwrap();
    assert!(state.last_token_time.is_none());
    assert_eq!(
        state.current_status_line.as_deref(),
        Some("Status: preparing model request")
    );
}

/// 回合以 `Done` 收尾时，有本轮主工具归属证据的未答确认必须作废。
/// 后台确认可能沿用主 message_id，不能仅凭该字段清理。
#[tokio::test]
async fn done_releases_an_unanswered_confirmation_and_restores_typing() {
    use crate::runtime::messages::StreamStartKind;
    let mut state = ChatState::test_fixture();
    let (tx, mut rx) = mpsc::channel(8);
    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id: 7,
            kind: StreamStartKind::UserTurn {
                model: "test-model".to_string(),
            },
        },
        &tx,
    )
    .await
    .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::ToolCalls {
            message_id: 7,
            tool_calls: vec![StarToolCall {
                id: "call-stuck".to_string(),
                ..agent_tool_call()
            }],
        },
        &tx,
    )
    .await
    .unwrap();
    handle_stream_update(
        &mut state,
        StreamMessage::ToolConfirmationRequest {
            message_id: 7,
            tool_call_id: "corr-stuck".to_string(),
            originating_tool_call_id: Some("call-stuck".to_string()),
            confirmation: shell_confirmation("sleep 100"),
        },
        &tx,
    )
    .await
    .unwrap();
    assert!(state.is_awaiting_confirmation);

    handle_stream_update(&mut state, StreamMessage::Done { message_id: 7 }, &tx)
        .await
        .unwrap();

    assert!(
        !state.is_awaiting_confirmation,
        "回合已结束，没人回答的确认卡不能继续占着键盘"
    );
    for ch in "abc".chars() {
        crate::ui::events::input::handle_key_event(
            &mut state,
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char(ch),
                crossterm::event::KeyModifiers::NONE,
            ),
            &tx,
            None,
        )
        .await
        .unwrap();
    }
    assert_eq!(state.input, "abc");
    // 终态只向 worker 发送一次精确拒绝；普通字符不能成为卡片裁决。
    assert!(matches!(rx.try_recv().unwrap(), AgentRequest::ConfirmTool {
        tool_call_id,
        outcome: crate::types::ToolConfirmationOutcome::Cancel,
        ..
    } if tool_call_id == "corr-stuck"));
    assert!(rx.try_recv().is_err());
}

/// 用户真批准过的回合不受影响：批准本身已经清掉等待态，随后的 `Done`
/// 只是收尾，不该误伤下一张正在排队、仍然有效的卡。
#[tokio::test]
async fn approval_then_done_keeps_the_tool_turn_intact() {
    use crate::runtime::messages::StreamStartKind;
    let mut state = ChatState::test_fixture();
    let (tx, mut rx) = mpsc::channel(8);
    for update in [
        StreamMessage::Start {
            message_id: 7,
            kind: StreamStartKind::UserTurn {
                model: "test-model".to_string(),
            },
        },
        StreamMessage::ToolConfirmationRequest {
            message_id: 7,
            tool_call_id: "corr-ok".to_string(),
            originating_tool_call_id: Some("call-ok".to_string()),
            confirmation: shell_confirmation("echo ok"),
        },
    ] {
        handle_stream_update(&mut state, update, &tx).await.unwrap();
    }
    // 用户按 1（允许一次）并回车。
    for code in [
        crossterm::event::KeyCode::Char('1'),
        crossterm::event::KeyCode::Enter,
    ] {
        crate::ui::events::input::handle_key_event(
            &mut state,
            crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE),
            &tx,
            None,
        )
        .await
        .unwrap();
    }
    assert!(!state.is_awaiting_confirmation);
    match rx.try_recv().expect("approval must reach the worker") {
        crate::runtime::messages::AgentRequest::ConfirmTool { outcome, .. } => {
            assert_eq!(outcome, crate::types::ToolConfirmationOutcome::ProceedOnce)
        }
        other => panic!("unexpected request: {other:?}"),
    }

    // 工具执行完的 `Done`。
    handle_stream_update(&mut state, StreamMessage::Done { message_id: 7 }, &tx)
        .await
        .unwrap();
    assert!(!state.is_awaiting_confirmation);
    assert_eq!(
        state
            .chat_history
            .iter()
            .filter(|entry| entry.confirmation.is_some())
            .count(),
        1,
        "已批准的那张卡留在历史里，不该被收尾动到"
    );
}

/// 问题 3：`/clear` 清空子代理任务表后，旧任务进度不再复活到新会话。
#[test]
fn clear_subagent_state_drops_old_task_updates_and_clears_views() {
    let mut state = ChatState::test_fixture();
    let update = |task_id: &str, status| AgentTaskUpdateArgs {
        duration_ms: None,
        task_id: task_id.to_string(),
        agent_type: "Explore".to_string(),
        description: "inspect".to_string(),
        status,
        tool_use_count: 1,
        tokens: 10,
        is_async: true,
        is_resolved: false,
        is_error: false,
        last_tool_info: None,
        name: None,
        task_description: None,
        new_sub_entries: Vec::new(),
        sub_entries_is_snapshot: false,
        handoff_summary: None,
    };
    handle_agent_task_update(
        &mut state,
        update("old-task", crate::types::AgentTaskStatus::Running),
    );
    state.enter_teammate_view("old-task");
    state.bg_agent_selection = Some(1);
    state.clear_subagent_state();
    assert!(state.active_agent_tasks.is_empty());
    assert!(state.closed_subagent_tasks.contains("old-task"));
    assert!(state.viewing_agent_task_id.is_none());
    assert!(state.bg_agent_selection.is_none());
    // 旧任务后续进度被丢弃：既不建卡，也不复活。
    let history_len = state.chat_history.len();
    handle_agent_task_update(
        &mut state,
        update("old-task", crate::types::AgentTaskStatus::Running),
    );
    assert!(state.active_agent_tasks.is_empty());
    assert_eq!(
        state.chat_history.len(),
        history_len,
        "旧任务更新不能再建卡"
    );
}

/// 问题 4：删除聊天条目时，下标等于被删位置的任务标记为「卡片已不存在」，
/// 大于的减 1；读取处忽略哨兵。
#[test]
fn remove_chat_entry_marks_deleted_card_and_shifts_later_indices() {
    let mut state = ChatState::test_fixture();
    state.chat_history = vec![
        ChatEntry::assistant("a"),
        ChatEntry::assistant("b"),
        ChatEntry::assistant("c"),
    ];
    for (id, idx) in [("before", 0usize), ("at", 1), ("after", 2)] {
        let mut info = crate::ui::state::store::AgentTaskInfo {
            task_id: id.to_string(),
            agent_type: "Explore".to_string(),
            description: id.to_string(),
            status: crate::types::AgentTaskStatus::Running,
            tool_use_count: 0,
            tokens: 0,
            is_async: true,
            is_resolved: false,
            is_error: false,
            last_tool_info: None,
            name: None,
            task_description: None,
            started_at: std::time::Instant::now(),
            finished_at: None,
            sub_entries: Vec::new(),
            entry_idx: idx,
            handoff_summary: None,
        };
        info.entry_idx = idx;
        state.active_agent_tasks.insert(id.to_string(), info);
    }
    super::index_shift::remove_chat_entry_and_shift_indices(&mut state, 1);
    assert_eq!(state.active_agent_tasks["before"].entry_idx, 0);
    assert_eq!(state.active_agent_tasks["at"].entry_idx, usize::MAX);
    assert_eq!(state.active_agent_tasks["after"].entry_idx, 1);
}

/// 问题 5：并组只在最近一条聊天条目是子代理卡片时发生；
/// 中间隔着对话不并组，时钟回拨（条目时间戳晚于当前时间）也不并组。
#[test]
fn grouping_requires_recent_card_and_rejects_clock_rollback() {
    let mut state = ChatState::test_fixture();
    state.chat_history.clear();
    let update = |task_id: &str| AgentTaskUpdateArgs {
        duration_ms: None,
        task_id: task_id.to_string(),
        agent_type: "Explore".to_string(),
        description: "inspect".to_string(),
        status: crate::types::AgentTaskStatus::Running,
        tool_use_count: 0,
        tokens: 0,
        is_async: true,
        is_resolved: false,
        is_error: false,
        last_tool_info: None,
        name: None,
        task_description: None,
        new_sub_entries: Vec::new(),
        sub_entries_is_snapshot: false,
        handoff_summary: None,
    };
    handle_agent_task_update(&mut state, update("a"));
    // 中间插入一条用户消息：下一个子代理不能并进前一个的组。
    state.chat_history.push(ChatEntry::user("interruption"));
    handle_agent_task_update(&mut state, update("b"));
    let a_idx = state.active_agent_tasks["a"].entry_idx;
    let b_idx = state.active_agent_tasks["b"].entry_idx;
    assert_ne!(a_idx, b_idx, "中间隔着对话时不能并组");
    // 时钟回拨：卡片时间戳晚于当前时间，差值 `elapsed_ms < 0` 也不能并组。
    let mut state = ChatState::test_fixture();
    state.chat_history.clear();
    handle_agent_task_update(&mut state, update("c"));
    if let Some(entry) = state.chat_history.get_mut(0) {
        entry.timestamp = chrono::Utc::now() + chrono::Duration::seconds(30);
    }
    handle_agent_task_update(&mut state, update("d"));
    assert_ne!(
        state.active_agent_tasks["c"].entry_idx, state.active_agent_tasks["d"].entry_idx,
        "时钟回拨时不能并组"
    );
}

/// 问题 5：单张卡片优先从任务表取数，查不到时回退到条目自身字段。
#[test]
fn single_card_reads_task_table_first_and_falls_back_to_entry() {
    let mut state = ChatState::test_fixture();
    let mut entry = ChatEntry::agent_task("task-x", "Explore").with_agent_description("from entry");
    entry.agent_status = Some(crate::types::AgentTaskStatus::Running);
    entry.agent_is_resolved = Some(false);
    // 任务表里同 ID 的记录状态已变为 Completed，单张卡片应显示任务表状态。
    let mut info = crate::ui::state::store::AgentTaskInfo {
        task_id: "task-x".to_string(),
        agent_type: "Explore".to_string(),
        description: "from task table".to_string(),
        status: crate::types::AgentTaskStatus::Completed,
        tool_use_count: 3,
        tokens: 99,
        is_async: true,
        is_resolved: true,
        is_error: false,
        last_tool_info: None,
        name: None,
        task_description: None,
        started_at: std::time::Instant::now(),
        finished_at: Some(std::time::Instant::now()),
        sub_entries: Vec::new(),
        entry_idx: 0,
        handoff_summary: None,
    };
    info.entry_idx = 0;
    state.active_agent_tasks.insert("task-x".to_string(), info);
    let text: String =
        crate::ui::components::agent_task_render::render_agent_task_entry(&state, &entry, 80, 0)
            .iter()
            .flatten()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
    assert!(text.contains("from task table"), "{text}");
    assert!(!text.contains("from entry"), "{text}");

    // 任务表查不到时回退到条目自身字段（会话恢复后仍能显示）。
    state.active_agent_tasks.clear();
    let text: String =
        crate::ui::components::agent_task_render::render_agent_task_entry(&state, &entry, 80, 0)
            .iter()
            .flatten()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
    assert!(text.contains("from entry"), "{text}");
}

/// 问题 7：后台子代理长时间无进度更新时标记为「可能已失联」，新进度清除标记。
#[test]
fn stale_subagent_is_marked_and_cleared_by_new_progress() {
    let mut state = ChatState::test_fixture();
    let mut info = crate::ui::state::store::AgentTaskInfo {
        task_id: "stale-1".to_string(),
        agent_type: "Explore".to_string(),
        description: "inspect".to_string(),
        status: crate::types::AgentTaskStatus::Running,
        tool_use_count: 0,
        tokens: 0,
        is_async: true,
        is_resolved: false,
        is_error: false,
        last_tool_info: None,
        name: None,
        task_description: None,
        started_at: std::time::Instant::now() - std::time::Duration::from_secs(700),
        finished_at: None,
        sub_entries: Vec::new(),
        entry_idx: 0,
        handoff_summary: None,
    };
    info.started_at = std::time::Instant::now() - std::time::Duration::from_secs(700);
    state.active_agent_tasks.insert("stale-1".to_string(), info);
    // 没有最后更新时间时回退到 started_at，超过默认 600s 阈值应判为失联。
    assert!(state.tick_subagent_liveness());
    assert!(state.stale_subagent_tasks.contains("stale-1"));
    // 收到新进度后清除标记。
    handle_agent_task_update(
        &mut state,
        AgentTaskUpdateArgs {
            duration_ms: None,
            task_id: "stale-1".to_string(),
            agent_type: "Explore".to_string(),
            description: "inspect".to_string(),
            status: crate::types::AgentTaskStatus::Running,
            tool_use_count: 1,
            tokens: 1,
            is_async: true,
            is_resolved: false,
            is_error: false,
            last_tool_info: Some("working".to_string()),
            name: None,
            task_description: None,
            new_sub_entries: Vec::new(),
            sub_entries_is_snapshot: false,
            handoff_summary: None,
        },
    );
    assert!(!state.stale_subagent_tasks.contains("stale-1"));
}

/// 问题 8：Done 处理里 start_idx 越过末尾时按无工具处理，不 panic。
#[tokio::test]
async fn done_message_with_truncated_history_does_not_panic() {
    let mut state = ChatState::test_fixture();
    let (agent_tx, _agent_rx) = mpsc::channel::<AgentRequest>(4);
    state.chat_history = vec![ChatEntry::user("hi"), ChatEntry::assistant("ok")];
    state.stream_targets.insert(11, 1);
    // 回合进行中历史被截断：start_idx 超过 len。
    state.message_start_indices.insert(11, 99);
    handle_stream_update(
        &mut state,
        StreamMessage::Done { message_id: 11 },
        &agent_tx,
    )
    .await
    .unwrap();
    assert!(state.is_processing == false);
}

/// 「部分完成」终态：卡片显示独立标签，与失败区分。
#[test]
fn partial_completion_card_shows_its_own_label() {
    let state = ChatState::test_fixture();
    let mut entry =
        ChatEntry::agent_task("partial-1", "Explore").with_agent_description("scan repo");
    entry.agent_status = Some(crate::types::AgentTaskStatus::Failed);
    entry.agent_is_resolved = Some(true);
    entry.agent_last_tool_info = Some(
        "PARTIAL COMPLETION (incomplete — do not report as done): budget exhausted | partial: found X"
            .to_string(),
    );
    let text: String =
        crate::ui::components::agent_task_render::render_agent_task_entry(&state, &entry, 100, 0)
            .iter()
            .flatten()
            .map(crate::ui::utils::text::line_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
    let partial_label = crate::core::i18n::t1("agent.partial");
    let failed_label = crate::core::i18n::t1("agent.failed");
    assert!(text.contains(&partial_label), "应显示部分完成标签: {text}");
    assert!(!text.contains(&failed_label), "不应显示失败标签: {text}");
    // 英文前缀已被剥掉，原因保留。
    assert!(!text.contains("PARTIAL COMPLETION"), "{text}");
    assert!(text.contains("budget exhausted"), "{text}");
}

/// 未知模型未计价时记下模型名（去重），`/cost` 据此提示去 model-pricing.json 配单价。
#[tokio::test]
async fn unknown_model_usage_records_unpriced_model_without_inventing_cost() {
    struct ConfigDirGuard(Option<std::ffi::OsString>);
    impl Drop for ConfigDirGuard {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => std::env::set_var("STAR_CONFIG_DIR", value),
                None => std::env::remove_var("STAR_CONFIG_DIR"),
            }
        }
    }

    let config_dir = tempfile::tempdir().expect("temp config dir");
    let _guard = ConfigDirGuard(std::env::var_os("STAR_CONFIG_DIR"));
    std::env::set_var("STAR_CONFIG_DIR", config_dir.path());

    let mut state = ChatState::test_fixture();
    let (agent_tx, _agent_rx) = mpsc::channel(1);
    let message_id = 77;
    let usage = crate::types::StarUsage {
        prompt_tokens: 100,
        completion_tokens: 20,
        total_tokens: 120,
        ..Default::default()
    };

    handle_stream_update(
        &mut state,
        StreamMessage::Start {
            message_id,
            kind: StreamStartKind::UserTurn {
                model: "my-gateway/unknown-model".to_string(),
            },
        },
        &agent_tx,
    )
    .await
    .unwrap();
    for _ in 0..2 {
        handle_stream_update(
            &mut state,
            StreamMessage::TokenCount {
                message_id,
                tokens: usage.total_tokens,
                usage: Some(usage.clone()),
            },
            &agent_tx,
        )
        .await
        .unwrap();
    }
    handle_stream_update(&mut state, StreamMessage::Done { message_id }, &agent_tx)
        .await
        .unwrap();

    assert_eq!(state.total_cost, 0.0);
    assert!(!state.response_costs.contains_key(&message_id));
    assert_eq!(
        state.unpriced_models,
        vec!["my-gateway/unknown-model".to_string()]
    );
}

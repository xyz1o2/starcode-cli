/// UI Runtime — Main event loop and terminal management.
///
/// # Architecture
///
/// This module implements the core UI event loop with the following design:
///
/// ## Threading Model
/// - **Main thread (tokio)**: Runs the UI loop, renders frames, processes keyboard events
/// - **Key reader thread**: Dedicated `std::thread` reading from `/dev/tty` via crossterm
/// - **Agent worker**: Tokio task processing LLM requests
/// - **Watchdog**: Daemon thread monitoring UI responsiveness
///
/// ## Event Flow
/// ```text
/// /dev/tty → [Key Reader Thread] → mpsc channel → [UI Loop] → handle_key_event
/// [Agent Worker] → mpsc channel → [UI Loop] → handle_stream_update → terminal.draw
/// ```
///
/// ## Frame Budget
/// - Idle: ~30 FPS (33ms per frame)
/// - Streaming: Adaptive 20-30 FPS based on message rate
/// - Stream messages processed in 8ms batches to prevent input lag
///
/// ## Error Recovery
/// - Terminal initialization: 3 retries with exponential backoff
/// - Keyboard thread death: Detected via AtomicBool, shows error message
/// - Watchdog: Detects ANR (>5s unresponsive), logs warnings
///
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::prelude::CrosstermBackend;
use ratatui::Terminal as RatatuiTerminal;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use crate::core::utils::watchdog::Watchdog;
use crate::runtime::messages::{AgentRequest, StreamMessage};
use crate::ui::events::clipboard_paste::{
    detect_file_paths, insert_file_paste_block, insert_paste_block, maybe_auto_fold_input,
    sync_input_from_textarea,
};
use crate::ui::state::{modal::Modal, ChatState};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// UI 事件循环是否已接管终端渲染。
///
/// panic hook 拆终端（离开 alternate screen、关 raw mode）是有副作用的：后台
/// tokio 线程或阻塞池里的 panic 只会让那一个任务失败，UI 循环还在正常渲染，
/// 这时候拆了终端，紧随其后的 panic 信息就会打到乱掉的画面上。所以运行期
/// 只有渲染线程 panic 才拆。
///
/// 但初始化阶段不一样：`init_terminal()` 在阻塞池线程上 enter alternate screen
/// + raw mode，此时任何线程 panic 都没有别的代码会清理终端（`run_app` 的等待
/// 循环只处理 oneshot 结果，不兜底未捕获的 panic），用户会面对一个残留 alt
/// screen 的乱码终端。所以"UI 循环尚未接管"时，任何线程的 panic 都拆。
static UI_LOOP_STARTED: AtomicBool = AtomicBool::new(false);

/// 是否正处于绘制错误边界内。
///
/// 渲染线程在 `draw_frame_atomically` 内 panic 会被 `catch_unwind` 捕获并恢复；
/// panic hook 必须据此不拆终端，否则捕获到也无法继续绘制。
static RENDER_GUARD_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 绘制边界捕获到的最近一次 panic 位置，用于判断是否「同一处连续失败」。
static RENDER_PANIC_LOCATION: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// 同一处绘制 panic 连续出现多少次后放弃恢复并退出界面。
const MAX_CONSECUTIVE_RENDER_FAILURES: u32 = 3;

/// 连续绘制失败记录：上一次失败位置与连续次数。成功绘制时清零。
static RENDER_FAILURE_STREAK: std::sync::Mutex<(Option<String>, u32)> =
    std::sync::Mutex::new((None, 0));

fn render_guard_active() -> bool {
    RENDER_GUARD_ACTIVE.load(Ordering::SeqCst)
}

fn record_render_failure(location: &str) -> u32 {
    let mut streak = RENDER_FAILURE_STREAK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let count = if streak.0.as_deref() == Some(location) {
        streak.1.saturating_add(1)
    } else {
        1
    };
    *streak = (Some(location.to_string()), count);
    count
}

fn reset_render_failure_streak() {
    let mut streak = RENDER_FAILURE_STREAK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *streak = (None, 0);
}

fn terminal_owned_by_ui_loop() -> bool {
    UI_LOOP_STARTED.load(Ordering::Relaxed)
}

/// UI processing 看门狗的静默上限（秒）。
///
/// 此前写死 30s —— 那是**模型出首 token 的正常等待量级**，不是"agent 死了"的
/// 量级：agent 侧自己的下限就是 `STAR_LLM_TIMEOUT`（默认 120s）的整段请求，
/// 首轮还要叠上冷缓存与���下文重建。于是每逢一个慢回合，UI 在第 30 秒就把
/// `is_processing` 清掉、spinner 停转、并写下 "Done (timeout)" —— 而 agent
/// 还在干活。用户看到的就是"计时器还在走、界面上什么都没有"，等第一个 chunk
/// 到达时所有内容又整块冒出来。
///
/// 现在只保留它真正的用途：agent 侧彻底失联（既没有 Done 也没有 Error）时把 UI
/// 救回来。阈值取到 10 分钟，与确认窗口同量级，且可由 `STAR_UI_STALL_SECS` 覆盖。
fn ui_stall_limit_secs() -> u64 {
    std::env::var("STAR_UI_STALL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(600)
}

/// 返回需要因流输出停滞而结束 UI processing 的秒数。
///
/// 已登记的工具仍由执行器和 `ToolResult` 负责生命周期，不能被纯 UI 空闲计时误判为完成。
fn stalled_processing_secs_without_active_tool(state: &ChatState) -> Option<u64> {
    if !state.is_processing || !state.tool_started_at.is_empty() {
        return None;
    }

    let stall_secs = state.last_token_time?.elapsed().as_secs();
    (stall_secs > ui_stall_limit_secs()).then_some(stall_secs)
}

mod anchor;
mod key;
mod terminal_title;

use anchor::*;
use key::*;

#[cfg(test)]
mod tests;

/// 空闲时的周期重绘节拍：1Hz。
///
/// 只用来兜住「没有事件但 UI 仍会随时间变化」的情况 —— 状态栏耗时秒数、令牌
/// 告警衰减、任务面板的 `reload_if_stale()` fs 轮询。真实的事件驱动重绘不受它影响。
const PERIODIC_TICK_INTERVAL: Duration = Duration::from_millis(1000);
/// 当前是否有动画在跑，决定 `animation_tick` 要不要推进。
///
/// `animation_tick` 驱动 spinner 字形、shimmer 光带、颜色脉动、工具调用 ● 闪烁、
/// 任务面板 spinner（见 `components/status_line/mod.rs`、`tool_render.rs`、
/// `task_panel.rs`）。只要这一帧它会变，帧内容就必然变，dirty 检查就永远不成立 ——
/// 所以空闲时必须**停住**这个计数器，否则「没变化就不重绘」形同虚设。
///
/// 任务面板可见**不算**在动画：它的 spinner 由 `agent_active` 单独门控
/// （`task_panel.rs`），agent 停下时渲染的是静止的 `●`，与 `animation_tick` 无关。
/// 计进来只会让开着面板的空闲会话重新变成 30Hz 重绘。
fn is_animating(state: &ChatState) -> bool {
    // 处理中：状态栏 spinner + shimmer + 颜色脉动 + thinking 透明度
    state.is_processing
        // 流式输出中：token 计数脉动、工具调用 ● 闪烁、打字机揭示
        || state.is_streaming
        // 模型列表在后台刷新时也要推进同行 spinner，不能依赖聊天输出或按键。
        || (state.is_palette_open()
            && matches!(state.palette_mode, crate::ui::state::PaletteMode::Model)
            && state.models_loading())
        // 平滑滚动的惯性尚未停下
        || state.scroll_velocity.abs() > f64::EPSILON
        // 打字机还有没铺完的正文（流结束后的"落针"阶段）。
        // 不算进来的话，收尾那一下没人推进 —— 剩下的字永远差一截。
        || state.typewriter.has_pending_reveal(&state.chat_history)
}

/// 把一帧包进终端的同步输出（DEC private mode 2026）里提交。
///
/// # 为什么需要
///
/// ratatui 的 `draw` 把这一帧的 diff 写进 stdout，但**一帧在终端上什么时候生效**
/// 由终端决定。没有同步输出时，终端可以把一次大幅重排（滚动 3 行 → 整屏内容都变）
/// 拆成多次可见刷新，用户看到的就是"闪一下"。`ESC[?2026h` … `ESC[?2026l` 之间的
/// 输出会被终端缓存，直到收到结束标记才整体显示 —— 一帧要么全上，要么全没上。
///
/// Windows Terminal、iTerm2、kitty、WezTerm、foot 都支持；不支持的终端按私有模式
/// 的通用规则忽略这两个序列，行为与不加时完全一致。
///
/// `STAR_TERM_SYNC=0` 关闭（排障用：怀疑同步输出与某些终端/多路复用器不兼容时）。
fn draw_frame_atomically(
    terminal: &mut RatatuiTerminal<CrosstermBackend<std::io::Stdout>>,
    state: &mut ChatState,
) -> std::io::Result<bool> {
    use std::io::Write;

    static SYNC_ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let enabled = *SYNC_ENABLED.get_or_init(|| {
        !matches!(
            std::env::var("STAR_TERM_SYNC").as_deref(),
            Ok("0") | Ok("off") | Ok("false")
        )
    });

    if enabled {
        let mut out = std::io::stdout();
        out.write_all(b"\x1b[?2026h")?;
        out.flush()?;
    }

    // 绘制错误边界：绘制代码 panic 时捕获并恢复，而不是让整个界面退出。
    let drawn: std::io::Result<bool> = {
        RENDER_GUARD_ACTIVE.store(true, Ordering::SeqCst);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if state.request_clear_screen {
                clear_without_cursor_query(terminal)?;
                state.request_clear_screen = false;
            }
            terminal.draw(|f| super::draw_ui(f, state)).map(|_| ())
        }));
        RENDER_GUARD_ACTIVE.store(false, Ordering::SeqCst);
        match result {
            Ok(Ok(())) => {
                reset_render_failure_streak();
                Ok(false)
            }
            Ok(Err(error)) => {
                reset_render_failure_streak();
                Err(error)
            }
            Err(_) => {
                let location = RENDER_PANIC_LOCATION
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.take())
                    .unwrap_or_else(|| "<unknown>".to_string());
                let count = record_render_failure(&location);
                crate::utils::logging::append_debug_log_line(&format!(
                    "[UI] render panic recovered ({count}/{MAX_CONSECUTIVE_RENDER_FAILURES}) at {location}"
                ));
                // 恢复路径保持简单：丢弃渲染缓存、退出详情视图、给一行提示。
                state.invalidate_render_cache();
                state.exit_teammate_view();
                state.current_status_line =
                    Some(crate::core::i18n::t1("ui.status.render_recovered").to_string());
                if count >= MAX_CONSECUTIVE_RENDER_FAILURES {
                    Err(std::io::Error::other(format!(
                        "render panicked repeatedly at {location}"
                    )))
                } else {
                    Ok(true)
                }
            }
        }
    };

    if enabled {
        let mut out = std::io::stdout();
        out.write_all(b"\x1b[?2026l")?;
        out.flush()?;
    }

    drawn
}

/// 清屏后把差分基线切换为空屏，不读取会与键盘线程竞争的终端光标回复。
fn clear_without_cursor_query<B: ratatui::backend::Backend>(
    terminal: &mut RatatuiTerminal<B>,
) -> Result<(), B::Error> {
    terminal.backend_mut().clear()?;
    terminal.get_frame().buffer_mut().reset();
    terminal.swap_buffers();
    Ok(())
}

fn should_draw_ui(
    dirty: bool,
    key_events: usize,
    animating: bool,
    elapsed: Duration,
    frame: Duration,
) -> bool {
    dirty && (key_events > 0 || !animating || elapsed >= frame)
}

/// 处理一条流消息；单条消息失败不再结束整个界面。
///
/// `handle_stream_update` 只有在 `Done` / `Error` 收尾时可能失败（把排队输入
/// 重新发给 worker 的通道已关闭）。失败时记录日志并在状态栏提示一行，然后继续
/// 处理后续消息；只有终端写入失败这类无法继续的错误才由调用方向上返回。
///
/// 返回 `true` 表示需要重绘。
async fn handle_stream_update_safely(
    state: &mut ChatState,
    message: StreamMessage,
    agent_tx: &mpsc::Sender<AgentRequest>,
) -> bool {
    match crate::ui::services::stream::handle_stream_update(state, message, agent_tx).await {
        Ok(()) => true,
        Err(error) => {
            let detail = error.to_string();
            crate::utils::logging::append_debug_log_line(&format!(
                "[UI] stream message failed: {detail}"
            ));
            state.current_status_line = Some(
                crate::core::i18n::t1("ui.status.stream_message_failed")
                    .replace("{error}", &detail),
            );
            true
        }
    }
}

enum UiWakeup {
    Tick,
    Key(Option<crossterm::event::Event>),
    Stream(Option<StreamMessage>),
}

async fn wait_for_ui_activity(
    keys: &mut mpsc::Receiver<crossterm::event::Event>,
    stream: &mut mpsc::Receiver<StreamMessage>,
    wait: Duration,
    key_closed: bool,
    stream_closed: bool,
) -> UiWakeup {
    tokio::select! {
        _ = tokio::time::sleep(wait) => UiWakeup::Tick,
        event = keys.recv(), if !key_closed => UiWakeup::Key(event),
        message = stream.recv(), if !stream_closed => UiWakeup::Stream(message),
    }
}

/// 启动专用键盘读取线程；crossterm 的 poll/read 在 WSL2 的 stdin 上不可靠。
fn spawn_key_reader_thread() -> std::io::Result<(
    mpsc::Receiver<crossterm::event::Event>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
)> {
    let (key_tx, key_rx) = mpsc::channel::<crossterm::event::Event>(256);
    let key_thread_alive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let key_thread_alive_clone = key_thread_alive.clone();
    std::thread::Builder::new()
        .name("crossterm-key-reader".into())
        .spawn(move || {
            crate::utils::logging::append_debug_log_line(
                "[KEY_THREAD] Started (crossterm + use-dev-tty)",
            );
            loop {
                match crossterm::event::read() {
                    Ok(ev) => match key_tx.blocking_send(ev) {
                        Ok(()) => {}
                        Err(_) => {
                            crate::utils::logging::append_debug_log_line(
                                "[KEY_THREAD] send FAILED (receiver dropped)",
                            );
                            break;
                        }
                    },
                    Err(e) => {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[KEY_THREAD] read error: {}",
                            e
                        ));
                        // On some terminals, read() can fail transiently (e.g. SIGWINCH).
                        // Brief sleep before retrying to avoid tight error loop.
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
            }
            key_thread_alive_clone.store(false, std::sync::atomic::Ordering::Relaxed);
            crate::utils::logging::append_debug_log_line("[KEY_THREAD] Exiting");
        })?;
    Ok((key_rx, key_thread_alive))
}

#[allow(unused_assignments)]
pub async fn run_ui_loop(
    terminal: &mut RatatuiTerminal<CrosstermBackend<std::io::Stdout>>,
    state: &mut ChatState,
    agent_tx: mpsc::Sender<AgentRequest>,
    mut rx: mpsc::Receiver<StreamMessage>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut last_processed_key_time: Option<Instant> = None;

    // Initialize Watchdog (check every 1s, alert after 5s)
    let watchdog = Watchdog::default();
    watchdog.spawn();

    let (mut key_rx, key_thread_alive) = spawn_key_reader_thread()?;

    // Frame rate control (~30 FPS idle, ~24 FPS streaming)
    // Streaming at 24fps (42ms) for smoother text flow; adaptive when content changes rapidly.
    let target_framerate = Duration::from_millis(33);
    let target_framerate_streaming_base = Duration::from_millis(42); // 24fps base
    let target_framerate_streaming_fast = Duration::from_millis(33); // 30fps when rapid changes
    let target_framerate_streaming_slow = Duration::from_millis(50); // 20fps when idle
    let mut last_draw;
    let mut needs_redraw;
    let mut stream_msg_count: u64 = 0;
    let mut last_stream_rate_check = Instant::now();
    let mut stream_msgs_per_sec: f64 = 0.0;

    // 尾部 async 等待期间收到的输入事件。空闲时循环改为「阻塞等输入」而不是
    // 空转轮询（见循环末尾），被唤醒时先把事件存这里，下一轮开头统一处理。
    let mut pending_key_events: std::collections::VecDeque<crossterm::event::Event> =
        std::collections::VecDeque::new();

    // 周期重绘节拍（1Hz）。空闲时「无事件」不代表「无变化」——状态栏的耗时秒数、
    // 令牌告警的衰减、任务面板的 fs 轮询都随时间走。1Hz 足够，且把空屏重绘
    // 从 30Hz 降到 1Hz。
    let mut last_periodic_tick = Instant::now();
    // 键盘通道一旦关闭，`recv()` 会立刻返回 None —— 必须置位改走定时轮询，
    // 否则循环变成满载自旋。见循环末尾的等待逻辑。
    let mut key_channel_closed = false;
    let mut stream_channel_closed = false;
    let mut terminal_title = terminal_title::TerminalTitle::new(Instant::now());

    // `/loop` 与 `/remote` 的轮询通道。I/O 在独立任务里做（见
    // `runtime::background::spawn_schedule_pollers`），事件循环只在收到结果时回写
    // `ChatState` —— 状态因此始终只在一个任务里被改，不需要跨任务加锁。
    let (bg_events_tx, mut bg_events_rx) =
        mpsc::channel::<crate::runtime::background::BackgroundEvent>(16);

    // Initial load of configured providers and current model (non-blocking)
    let _ = agent_tx.try_send(AgentRequest::LoadConfiguredProviders);
    // AgentMail 入站 listener（默认关，`STAR_AGENT_MAIL_ENABLED=1` 才起）。
    // request-response: worker 起好 listener 回传绑定地址 + 到信唤醒信号
    // （Phase 6 IdleNotification 联动用）；peers 留给 /agent-mail 命令查询。
    let (mail_result_tx, mut mail_result_rx) = tokio::sync::mpsc::channel::<
        Result<crate::runtime::messages::InitAgentMailResult, String>,
    >(4);
    let _ = agent_tx.try_send(AgentRequest::InitAgentMail {
        response: mail_result_tx.clone(),
    });
    let mut agent_mail_wakeup: Option<crate::agent::messaging::MailWakeupSignal> = None;
    // Trigger async MCP server initialization — loads .star/mcp.json,
    // connects to servers, and registers tools in the background.
    let _ = agent_tx.try_send(AgentRequest::McpRefresh);
    let ui_cwd = crate::core::utils::paths::current_dir_cached().clone();

    // Initial draw
    let _recovered = draw_frame_atomically(terminal, state)?;
    last_draw = Instant::now();
    needs_redraw = false;

    crate::runtime::background::spawn_git_status_loop(agent_tx.clone(), ui_cwd.clone());
    crate::runtime::background::spawn_schedule_pollers(
        ui_cwd.clone(),
        bg_events_tx,
        Duration::from_secs(1),
    );

    let mut keymap_reloader = crate::ui::events::keymap::KeymapReloader::init();
    crate::utils::logging::append_debug_log_line("[UI] Event loop started");
    loop {
        // Check exit flag
        if state.should_exit {
            break Ok(());
        }

        // Process ALL pending keyboard/mouse events FIRST (non-blocking).
        // This ensures keyboard input is responsive even if other operations are slow.
        // Drain up to 64 events per iteration to prevent infinite loops on rapid input.
        const MAX_KEY_EVENTS_PER_TICK: usize = 64;
        let mut key_event_count = 0;
        loop {
            // 用户已确认退出时不再等待恢复回执；收尾阶段会跳过不匹配的快照。
            if state.should_exit || key_event_count >= MAX_KEY_EVENTS_PER_TICK {
                break;
            }
            // 先取尾部 async 等待时已经收到的事件，再取键盘线程新投递的。
            let ev = match pending_key_events.pop_front() {
                Some(ev) => ev,
                None => match key_rx.try_recv() {
                    Ok(ev) => ev,
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        crate::utils::logging::append_debug_log_line(
                            "[KEY_RX] channel disconnected",
                        );
                        break;
                    }
                },
            };
            {
                key_event_count += 1;
                match ev {
                    Event::Key(key) => {
                        if key.kind != KeyEventKind::Release {
                            let (norm_code, norm_mods) = normalize_key(key.code, key.modifiers);
                            let norm_key = crossterm::event::KeyEvent {
                                code: norm_code,
                                modifiers: norm_mods,
                                ..key
                            };
                            crate::ui::events::input::handle_key_event(
                                state,
                                norm_key,
                                &agent_tx,
                                last_processed_key_time,
                            )
                            .await?;
                            last_processed_key_time = Some(Instant::now());
                            needs_redraw = true;
                        }
                    }
                    Event::Mouse(m) => {
                        // 鼠标捕获开启时 Moved（悬停）事件高频产生，
                        // 不处理也不触发重绘，避免重绘风暴。
                        // 但拖选进行中的 Moved 必须放行：不支持 SGR 鼠标模式
                        // （?1006h）的终端把「按住左键移动」编码成 button 3 +
                        // motion，crossterm 解成 Moved 而非 Drag(Left)，
                        // 一律丢弃会导致这类终端上左键拖选完全失效。
                        let is_move = matches!(m.kind, crossterm::event::MouseEventKind::Moved);
                        if !is_move || state.text_selection.is_selecting {
                            crate::ui::events::mouse::handle_mouse_event(state, m);
                            needs_redraw = true;
                        }
                    }
                    Event::Paste(pasted_text) => {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[BRACKETED_PASTE] Received {} chars",
                            pasted_text.len()
                        ));
                        // Handle bracketed paste event from supported terminals
                        state.paste_in_progress = true;
                        state.paste_end_time = Some(Instant::now());

                        // 与按键路由一致：当前确认卡优先于背后的输入模态。
                        if crate::ui::events::clipboard_paste::paste_confirmation_text(
                            state,
                            &pasted_text,
                        ) {
                            // 当前确认卡已接收正文。
                        } else if crate::ui::events::key_context::KeyContext::of(state)
                            == crate::ui::events::key_context::KeyContext::ToolConfirmation
                        {
                            // 确认卡状态尚未就绪时不能把内容写到背后的输入框。
                        } else if crate::ui::services::provider_models::paste(state, &pasted_text) {
                            // 多选页粘贴进入搜索，非文本字段直接忽略。
                        } else if state.is_input_modal_open() {
                            let normalized = pasted_text.replace("\r\n", "\n").replace('\r', "\n");
                            state.modal_textarea.insert_str(&normalized);
                            state.input_modal_value =
                                crate::ui::events::clipboard_paste::collect_modal_input(
                                    &state.modal_textarea,
                                );
                        } else if state.is_palette_open() {
                            for c in pasted_text.chars() {
                                if !c.is_control() {
                                    state.palette_filter.push(c);
                                }
                            }
                            state.selected_palette_index = 0;
                        } else if matches!(
                            crate::ui::events::clipboard_paste::clipboard_target(state),
                            Some(crate::ui::state::ClipboardTarget::Prompt { .. })
                        ) {
                            // Bracketed paste 模式下 Ctrl+V 发出的是 Event::Paste，
                            // 不会到达 handle_paste 的 Key 分支。剪贴板只有图片时
                            // 这个事件携带空文本，必须在这里补发图片读取，否则
                            // 图片永远进不来。
                            //
                            // 有文本时保持原样直接插入：读图片在 WSL2/SSH 上可能
                            // 挂起，文本粘贴不该为此付代价。
                            if pasted_text.trim().is_empty()
                                && crate::ui::events::input::start_clipboard_read(state)
                            {
                                // 图片读取已异步发起，结果由 poll_clipboard_read 处理。
                            } else if let Some(file_paths) = detect_file_paths(&pasted_text) {
                                insert_file_paste_block(state, file_paths);
                            } else {
                                insert_paste_block(state, pasted_text);
                                if state.paste_segments.is_empty() {
                                    maybe_auto_fold_input(state);
                                }
                            }
                            sync_input_from_textarea(state);
                            crate::ui::services::suggestions::on_input_changed(state);
                        }
                        needs_redraw = true;
                    }
                    Event::Resize(_, _) => {
                        // 下一次 Terminal::draw 会自动 resize 并重算布局，无需每帧 clear。
                        needs_redraw = true;
                    }
                    _ => {}
                }
            }
        }

        if crate::ui::services::suggestions::poll_mention_hints(state) {
            needs_redraw = true;
        }
        if crate::ui::services::plugin_commands::poll(state) {
            needs_redraw = true;
        }
        if crate::ui::services::session_list::poll(state).await {
            needs_redraw = true;
        }
        if !state.should_exit && crate::ui::services::session_restore::poll(state, &agent_tx).await
        {
            needs_redraw = true;
        }

        // Local Quick Open searches never await the modal key handler. Drain their
        // completions here so a slow `fd` walk cannot hold up terminal input.
        let quick_open_active = matches!(state.top_modal(), Some(Modal::QuickOpen));
        if state
            .quick_open_state
            .drain_search_results(quick_open_active)
        {
            needs_redraw = true;
        }

        // 不再在任务面板显隐时 terminal.clear()。
        //
        // 1. 闪屏：ratatui 的 Terminal::clear() 发 ClearType::All 并重置后缓冲，
        //    下一次 draw 要重绘 100% 的 cell。而 task_panel.is_visible 是在渲染过程中
        //    被改的（app/mod.rs 的 auto_show_if_needed / check_auto_hide），所以每条
        //    TodoWrite、每次完成 5 秒后的自动隐藏，都会全屏黑闪一次。
        // 2. 卡顿：Terminal::clear() 内部先发 DSR(ESC[6n) 阻塞等光标位置回复，而键盘
        //    读取线程此刻正在同一个 stdin 上 crossterm::event::read()，回复会被它吃掉，
        //    于是 DSR 要等 crossterm 超时（最长约 2 秒）。
        //
        // CJK 残影原本就是靠 render_page 里的 cell.reset() 处理的，不依赖这一步。

        // Pet the watchdog at the start of each loop iteration
        watchdog.pet();

        // Check keyboard reader thread health — if it died, input is permanently broken.
        // This is a fatal condition since the user can't type anything.
        if !key_thread_alive.load(std::sync::atomic::Ordering::Relaxed) {
            crate::utils::logging::append_debug_log_line("[UI] Key reader thread died, exiting");
            state.current_status_line =
                Some("Input thread crashed. Press Ctrl+C to exit.".to_string());
            // Don't break immediately — let the user see the message and Ctrl+C.
            // The ctrl_c handler in the select below will catch it.
        }

        if crate::ui::events::clipboard_paste::poll_clipboard_read(state) {
            needs_redraw = true;
        }

        if crate::ui::services::suggestions::expire_paste_guard(state) {
            needs_redraw = true;
        }

        // 取消宽限期到期后的收尾（1.5s）。**这是业务状态机，不在渲染里做** ——
        // 此前 `render_chat_lines` 里有第二份实现（`chat_history.rs`），渲染一遍
        // 就把流式状态消化掉了。两份实现的条件还不一样：渲染那份只要
        // `cancelling_since` 有值就执行，且**顺带清每条 entry 的 is_streaming
        // 标记**（事件循环那份没做这件事 —— 取消后没有 Done 到达，标记会永远
        // 留着、界面一直转圈）。现在合成一处。
        if state.is_streaming
            && state
                .cancelling_since
                .map(|t| t.elapsed() > Duration::from_millis(1500))
                .unwrap_or(false)
        {
            state.is_streaming = false;
            state.active_retry_status = None;
            state.is_processing = false;
            state.compaction_started_at = None;
            state.cancelling_since = None;
            state.current_tool_name = None;
            state.end_thinking();
            state.last_token_time = None;
            // 取消后不会有 Done 到来，entry 上的流式标记得在这里清掉
            let mut partial_kept = false;
            for entry in state.chat_history.iter_mut() {
                if entry.is_streaming == Some(true) {
                    entry.is_streaming = Some(false);
                    partial_kept |= !entry.content.trim().is_empty();
                }
            }
            state.rendered_cache.clear();
            // 中断提示行（"Interrupted · What should I do instead?"）。
            //
            // 位置就在这里：这是**唯一**知道"用户刚按了 Esc"的地方（Done 在取消后
            // 不会到来）。没有它，用户只看到输入框恢复可用，不知道刚才那半句话算不算数。
            crate::ui::components::interrupted::push_interrupted_notice(state, partial_kept);
            // 中断后排队中的确认请求也失效了，必须先清队列再清当前卡，
            // 否则 clear 会把一张没人在等的卡重新激活。
            state.discard_pending_confirmation_queue(&crate::core::i18n::t1(
                "ui.confirm.cancelled_interrupt",
            ));
            // Clear confirmation state to unblock queued messages
            state.clear_pending_confirmation();

            // 用户刚按下 Esc 打断，这时候把排队的输入自动发出去等于没打断成功。
            // 取消时的 `handleQueuedCommandOnCancel`：
            // 把排队内容取回输入框，改词还是删掉交给用户决定。
            if !state.pending_user_messages.is_empty() {
                let n = state.pending_user_messages.len();
                crate::ui::events::input::restore_queued_messages_to_input(state);
                state.current_status_line = Some(format!(
                    "Cancelled · {} queued message{} moved back to the prompt",
                    n,
                    if n == 1 { "" } else { "s" }
                ));
            }
        }

        // 超时保护：流输出停滞时恢复 UI。仍有已登记工具则等待 ToolResult、
        // Done/Error、取消或执行器自身超时，不把 UI 空闲误报成完成。
        if let Some(stall_secs) = stalled_processing_secs_without_active_tool(state) {
            crate::utils::logging::append_debug_log_line(&format!(
                "[STALL] no stream activity for {}s, releasing the UI spinner",
                stall_secs
            ));
            state.active_retry_status = None;
            state.is_processing = false;
            state.compaction_started_at = None;
            state.is_streaming = false;
            state.current_tool_name = None;
            state.end_thinking();
            // 不能写 "Done"：走到这里只说明 UI 没等到信号，agent 是否还在跑
            // 并不知道。谎报完成正是"界面上什么都不剩"的最后一环。
            state.current_status_line = Some(
                crate::core::i18n::t1("ui.status.stalled").replace("{0}", &stall_secs.to_string()),
            );
        }

        // 后台轮询结果：`/loop` 与 `/remote` 的 I/O 跑在独立任务里（见
        // `runtime::background::spawn_schedule_pollers`），这里只负责回写状态。
        //
        // 此前是两个各带 500ms 超时的 `await` 直接写在循环里，每秒各一次：慢盘/
        // 网络盘上循环会整个停在超时里，键盘线程投递的事件要等它返回才被处理。
        while !state.should_exit && state.pending_session_restore.is_none() {
            let Ok(event) = bg_events_rx.try_recv() else {
                break;
            };
            if crate::runtime::background::apply_background_event(state, &agent_tx, event).await {
                needs_redraw = true;
            }
        }

        needs_redraw |= crate::ui::services::provider_models::poll(state);
        needs_redraw |= crate::ui::services::session_schedules::poll(state, &agent_tx);
        needs_redraw |= crate::runtime::background::poll_loop_tasks(state, &agent_tx);

        // Only draw if needed or enough time passed.
        // Adaptive framerate during streaming: faster when content changes rapidly.
        let framerate = if state.is_streaming {
            if stream_msgs_per_sec > 20.0 {
                target_framerate_streaming_fast // 30fps — rapid content changes
            } else if stream_msgs_per_sec > 5.0 {
                target_framerate_streaming_base // 24fps — moderate streaming
            } else {
                target_framerate_streaming_slow // 20fps — slow/idle streaming
            }
        } else {
            target_framerate
        };

        // ── 重绘门控 ──
        //
        // 此前条件是 `needs_redraw || last_draw.elapsed() > framerate`，而循环尾部
        // 会睡满剩余帧预算，所以下一轮 `elapsed() > framerate` **恒为真** ——
        // `needs_redraw` 形同虚设，空屏也以 30fps 全量重绘。加上 animation_tick
        // 曾在 draw_ui 内部自增（帧内容必变），这就是闪屏与满载 CPU 的来源。
        //
        // 现在只在三种情况下重绘：
        //   1. needs_redraw —— 有输入/流式消息/状态变更（由各处理分支置位）
        //   2. 有动画在跑   —— animation_tick 会推进，帧内容必然变
        //   3. 1Hz 节拍到期 —— 覆盖纯时间驱动的 UI（耗时秒数、告警衰减、fs 轮询）
        let animating = is_animating(state);
        if last_periodic_tick.elapsed() >= PERIODIC_TICK_INTERVAL {
            last_periodic_tick = Instant::now();
            // 任务面板的磁盘自愈与自动显隐、toast 的过期清理挂在这个节拍上，
            // 而不是每帧一次（见 `ChatState::tick_task_panel` / `expire_toasts`）。
            state.tick_task_panel();
            state.expire_toasts();
            // 后台子代理失联兜底：长时间没有进度更新时标记「可能已失联」，
            // 避免选择器里那一行永久显示运行中。
            if state.tick_subagent_liveness() {
                needs_redraw = true;
            }
            if keymap_reloader.reload_if_changed() {
                crate::utils::logging::append_debug_log_line("[Keymap] Hot-reloaded keymap files");
            }
            needs_redraw = true;
        }
        if animating {
            // 动画时钟由事件循环推进，不再由 draw_ui 自增。空闲时停住，
            // 帧内容才会真正稳定下来。
            state.animation_tick = state.animation_tick.wrapping_add(1);
            // 打字机：按时间推进已经收到的流式文本的“露出进度”。
            // 按字段拆借，避免整份 `&state` 与 `&mut state.typewriter` 冲突。
            if state.typewriter.advance(&state.chat_history) {
                needs_redraw = true;
            }
            needs_redraw = true;
        }
        // 多键 chord 等待超时清理（状态迁移放在事件循环 update 侧，绝不在 render 中做）。
        if state
            .pending_chord
            .as_ref()
            .is_some_and(|p| p.started_at.elapsed() >= crate::ui::events::keymap::CHORD_TIMEOUT)
        {
            state.pending_chord = None;
            needs_redraw = true;
        }
        if state
            .key_probe_until
            .is_some_and(|t| std::time::Instant::now() >= t)
        {
            state.key_probe_until = None;
            needs_redraw = true;
        }

        // ── Non-blocking stream message processing ──
        // Process stream messages in batches with a time budget to prevent
        // blocking keyboard input. Each batch has a max duration of 8ms.
        // This ensures the UI remains responsive even during heavy streaming.
        let stream_budget = Duration::from_millis(8);
        let stream_start = Instant::now();
        let mut stream_batch_count = 0u32;
        const MAX_STREAM_BATCH: u32 = 10;

        while stream_batch_count < MAX_STREAM_BATCH && stream_start.elapsed() < stream_budget {
            match rx.try_recv() {
                Ok(msg) => {
                    if handle_stream_update_safely(state, msg, &agent_tx).await {
                        needs_redraw = true;
                    }
                    stream_msg_count += 1;
                    stream_batch_count += 1;
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    stream_channel_closed = true;
                    crate::utils::logging::append_debug_log_line("[STREAM] channel disconnected");
                    // Show error to user when worker disconnects unexpectedly
                    if state.is_streaming || state.is_processing {
                        state.current_status_line =
                            Some("Worker disconnected — press Enter to retry".to_string());
                        state.is_streaming = false;
                        state.active_retry_status = None;
                        state.is_processing = false;
                        state.end_thinking();
                        needs_redraw = true;
                    }
                    break;
                }
            }
        }

        // worker 退出以后后台发送者可能仍持有流的 Sender。先处理缓冲中的确认，
        // 只有真正收不到确认时才保留旧会话并报告失败。
        if state.pending_session_restore.is_some()
            && (stream_channel_closed || (agent_tx.is_closed() && rx.is_empty()))
        {
            needs_redraw |= crate::ui::services::session_restore::worker_disconnected(state);
        }
        if state.should_exit {
            break Ok(());
        }

        // Update streaming message rate
        if stream_batch_count > 0 {
            let rate_elapsed = last_stream_rate_check.elapsed().as_secs_f64();
            if rate_elapsed >= 0.5 {
                stream_msgs_per_sec = stream_msg_count as f64 / rate_elapsed;
                stream_msg_count = 0;
                last_stream_rate_check = Instant::now();
            }
        }

        // 标题动画独立节流；任务结束立即恢复，不把空闲聊天区变成动画重绘。
        if let Some(title) = terminal_title.update(state, Instant::now()) {
            let _ =
                crossterm::execute!(terminal.backend_mut(), crossterm::terminal::SetTitle(title));
        }

        // 先处理流消息再绘制，避免已收到的正文多等一轮。
        if should_draw_ui(
            needs_redraw,
            key_event_count,
            is_animating(state),
            last_draw.elapsed(),
            framerate,
        ) {
            let _recovered = draw_frame_atomically(terminal, state)?;
            last_draw = Instant::now();
            needs_redraw = false;
        }

        // ── 等待下一次输入 / 下一帧 ──
        //
        // 空闲且无动画时改为**阻塞等输入事件**，而不是睡一个帧预算再空转一轮 ——
        // 后者配合「恒为真的重绘门」等于 30Hz 满载轮询。
        // 有动画时仍按帧预算节流，让 spinner 保持目标帧率。
        let wait = if state.mention_search.is_pending() {
            // 本地补全的结果队列不经过 agent channel，等待期间按帧消费完成结果。
            framerate
        } else if needs_redraw || is_animating(state) {
            framerate.saturating_sub(last_draw.elapsed())
        } else {
            PERIODIC_TICK_INTERVAL.saturating_sub(last_periodic_tick.elapsed())
        };
        let wait = wait.min(terminal_title.time_until_next_frame(Instant::now()));
        let wait = if state.pending_chord.is_some() {
            // 50ms 粒度足够及时清掉过期 chord 提示，又不会忙等。
            wait.min(Duration::from_millis(50))
        } else if state.key_probe_until.is_some() {
            wait.min(Duration::from_millis(200))
        } else {
            wait
        };
        if !wait.is_zero() {
            match wait_for_ui_activity(
                &mut key_rx,
                &mut rx,
                wait,
                key_channel_closed,
                stream_channel_closed,
            )
            .await
            {
                UiWakeup::Tick => {}
                UiWakeup::Key(Some(event)) => pending_key_events.push_back(event),
                UiWakeup::Key(None) => key_channel_closed = true,
                UiWakeup::Stream(Some(message)) => {
                    if handle_stream_update_safely(state, message, &agent_tx).await {
                        needs_redraw = true;
                    }
                    stream_msg_count += 1;
                }
                UiWakeup::Stream(None) => {
                    stream_channel_closed = true;
                    if state.is_streaming || state.is_processing {
                        state.current_status_line =
                            Some("Worker disconnected — press Enter to retry".to_string());
                        state.is_streaming = false;
                        state.active_retry_status = None;
                        state.is_processing = false;
                        state.end_thinking();
                        needs_redraw = true;
                    }
                }
            }
        }

        // ── AgentMail 到信唤醒（Phase 6 IdleNotification 联动）──
        //
        // 收到 worker 回传的 wakeup 信号后，空闲期间被到信唤醒时给 agent
        // 注入一条消费提示（与 apply_loop_tasks 的注入路径同构）：下一轮
        // turn 开头的 hub drain 会把 mailbox 内容真正推进对话。没有信
        // （Notify 竞态丢失）也不投 —— next turn 会自然 drain。
        if agent_mail_wakeup.is_none() {
            if let Ok(Ok(result)) = mail_result_rx.try_recv() {
                match result.bound {
                    Some(bound) => {
                        crate::utils::logging::append_debug_log_line(&format!(
                            "[AgentMail] UI armed wakeup (listener on {})",
                            bound
                        ));
                    }
                    None => {
                        crate::utils::logging::append_debug_log_line(
                            "[AgentMail] listener not started (disabled or unsafe config)",
                        );
                    }
                }
                agent_mail_wakeup = Some(result.wakeup);
            }
        }
        if let Some(signal) = agent_mail_wakeup.as_ref().filter(|_| {
            !state.should_exit
                && state.pending_session_restore.is_none()
                && !state.is_processing
                && state.pending_user_messages.is_empty()
        }) {
            let woke =
                tokio::time::timeout(std::time::Duration::from_millis(0), signal.wait_mail())
                    .await
                    .is_ok();
            if woke && !state.is_processing && state.pending_user_messages.is_empty() {
                // 让 agent 知道有 agent 来信可消费（主动唤醒 / 空闲注入）。
                let message = concat!(
                    "[AgentMail] 有一条 agent 间消息已进入本会话的 mailbox，",
                    "请处理它或查看摘要。"
                )
                .to_string();
                let message_id = state.next_message_id;
                state.next_message_id += 1;
                let _ = agent_tx
                    .send(AgentRequest::SendMessage {
                        message_id,
                        message,
                    })
                    .await;
                needs_redraw = true;
            }
        }
    }
}

/// Initialize terminal with robust error recovery.
///
/// The cursor position timeout ("could not be read within a normal duration") occurs when
/// `RatatuiTerminal::new()` sends ANSI DSR (Device Status Report) queries but the terminal
/// doesn't respond in time. This happens on:
/// - WSL2/Windows Terminal with slow PTY
/// - SSH connections with high latency
/// - tmux/screen sessions intercepting DSR
/// - Non-interactive or redirected stdin/stdout
///
/// This function implements a multi-stage initialization with fallbacks:
/// 1. Clean up any residual terminal state
/// 2. Enable raw mode and enter alternate screen
/// 3. Flush pending input bytes
/// 4. Wait for terminal to stabilize
/// 5. Create Terminal with retry + exponential backoff
fn init_terminal() -> Result<
    ratatui::Terminal<ratatui::prelude::CrosstermBackend<std::io::Stdout>>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    use crossterm::execute;
    use crossterm::terminal::{
        disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
    };
    use ratatui::prelude::CrosstermBackend;
    use ratatui::Terminal as RatatuiTerminal;
    use std::io::{stdout, Write};

    // Stage 1: Clean slate — disable raw mode and leave alternate screen
    // This handles the case where a previous session crashed without cleanup.
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), LeaveAlternateScreen);
    // 键盘增强协议栈是**终端侧全局状态**：上一次会话若在推栈后崩溃没弹，用户
    // 的 shell 会继续收到 CSI-u 编码的按键（回车/方向键全部失效）。这里无条件
    // 弹一次，栈空时终端忽略该序列。
    crate::ui::utils::term_recovery::pop_keyboard_enhancement();

    // Reset terminal state: disable bracketed paste, switch to main screen, show cursor
    let _ = crossterm::execute!(stdout(), crossterm::event::DisableBracketedPaste);
    let _ = stdout().write_all(b"\x1b[?1049l"); // switch to main screen
    let _ = stdout().write_all(b"\x1b[?25h"); // show cursor
    let _ = stdout().write_all(b"\x1b[0m"); // reset attributes
    let _ = stdout().flush();

    // Stage 2: Enable raw mode
    crate::utils::logging::append_debug_log_line("[TERM] calling enable_raw_mode...");
    enable_raw_mode().map_err(|e| {
        crate::utils::logging::append_debug_log_line(&format!(
            "[TERM] enable_raw_mode() FAILED: {}",
            e
        ));
        e
    })?;
    crate::utils::logging::append_debug_log_line("[TERM] enable_raw_mode() succeeded");

    // Stage 3: Enter alternate screen, enable bracketed paste and mouse capture
    execute!(stdout(), EnterAlternateScreen)?;
    // 保存原始标题到终端标题栈；事件循环驱动标题动画，cleanup_terminal() 弹栈恢复。
    // xterm 系标题栈序列（Windows Terminal / iTerm2 / Alacritty / 多数 Linux 终端均支持）；
    // 不支持的终端会静默忽略这两条转义序列，不影响其余初始化。
    let _ = stdout().write_all(b"\x1b[22;0t");
    let _ = crossterm::execute!(stdout(), crossterm::terminal::SetTitle("⠋ starcode-cli"));
    let _ = crossterm::execute!(stdout(), crossterm::event::EnableBracketedPaste);
    // kitty 键盘协议：Esc 不再需要 crossterm 靠超时判定（立即到达），Shift+Enter /
    // Ctrl+Enter 变成可区分的组合键。必须在 raw mode 与 alternate screen 就位之后
    // 推 —— 之前推的话，这期间的按键会以未解析的 CSI-u 形态漏进来。
    // `STARCODE_KITTY_KEYS=0` 可关；cleanup_terminal 负责弹栈。
    crate::ui::utils::term_recovery::push_keyboard_enhancement();
    // 默认启用鼠标捕获：滚轮以真实鼠标事件到达，直接滚动聊天区，
    // 不再经终端转成 Up/Down 箭头键污染输入历史。
    //
    // **代价要说清楚**：终端一旦开始接收鼠标上报，整个会话期间就不再自己做选区
    // —— 而本应用只实现了「聊天区内的左键拖选」。仓库里曾有一处注释声称
    // 「Shift+Click 仍可用终端原生选择」，**那是错的**：没有任何终端会因修饰键
    // 豁免鼠标上报，Shift 拖选时应用不处理、终端也不处理，两条路都断。
    //
    // 用户可以用 `/mouse` 或 Settings 里的 Mouse Capture 关掉捕获（关掉后终端原生
    // 选区恢复，滚轮由终端转成箭头键，聊天区仍能滚）；`STARCODE_ENABLE_MOUSE=0`
    // 可以在启动前定死。
    if !crate::ui::utils::term_recovery::mouse_capture_disabled_by_env() {
        let _ = crossterm::execute!(stdout(), crossterm::event::EnableMouseCapture);
    }
    let _ = stdout().flush();

    // Stage 4: Drain any pending input bytes.
    // Stale bytes in the input buffer (e.g. from a previous crashed session or
    // fast pasted input) can confuse the DSR response parser and cause timeouts.
    crate::utils::logging::append_debug_log_line("[TERM] draining pending input...");
    while crossterm::event::poll(std::time::Duration::from_millis(0))? {
        let _ = crossterm::event::read();
    }

    // Stage 5: Wait for terminal to stabilize.
    // The delay allows the terminal emulator to process the mode switches
    // and be ready to respond to DSR queries. 80ms is conservative enough
    // for most terminals including WSL2 and SSH.
    std::thread::sleep(std::time::Duration::from_millis(80));

    // Stage 6: Create Terminal with retry.
    // RatatuiTerminal::new() internally sends DSR (ESC [ 6 n) and waits for CPR response.
    // If it fails, retry with increasing delays.
    let max_retries = 3;
    let mut last_err = None;
    for attempt in 0..max_retries {
        let backend = CrosstermBackend::new(stdout());
        match RatatuiTerminal::new(backend) {
            Ok(t) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[TERM] Terminal::new succeeded on attempt {}",
                    attempt + 1
                ));
                return Ok(t);
            }
            Err(e) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[TERM] Terminal::new failed attempt {}/{}: {}",
                    attempt + 1,
                    max_retries,
                    e
                ));
                last_err = Some(e);
                // Exponential backoff: 100ms, 200ms, 400ms
                let delay = std::time::Duration::from_millis(100 * (1 << attempt));
                std::thread::sleep(delay);

                // Re-drain input before retry
                while crossterm::event::poll(std::time::Duration::from_millis(0))? {
                    let _ = crossterm::event::read();
                }
            }
        }
    }

    // All retries failed — try one last time with raw stdin approach
    crate::utils::logging::append_debug_log_line(
        "[TERM] All retries failed, attempting fallback...",
    );
    Err(Box::new(last_err.unwrap_or_else(|| {
        std::io::Error::other("Terminal initialization failed after all retries")
    })))
}

/// 把输入框内容整体重设为 `text`（而不是追加）。
///
/// 初始化等待期间要把 early_input 的快照反复镜像进真正的输入框，
/// 追加语义会越写越长，所以这里按 repo 既有做法重建一个 TextArea 并补回样式。
fn sync_textarea(state: &mut ChatState, text: &str) {
    state.set_input_text(text);
}

/// 捕获线程停止后的最终快照才是完整输入，不能依赖上一次定时预览。
fn restore_startup_input(
    state: &mut ChatState,
    initial_message: &str,
    early_input: &crate::types::UserInput,
) {
    if !initial_message.is_empty() {
        sync_textarea(state, initial_message);
    } else {
        state.set_user_input(early_input.clone());
        state.restore_draft();
    }
}

/// Robust terminal cleanup — safe to call multiple times.
/// Handles partial initialization states (e.g. raw mode enabled but alt screen not entered).
pub(crate) fn cleanup_terminal() {
    use std::io::Write;
    // 日志改为异步写之后，所有退出路径（含 panic hook、early_input 的 exit(130)）
    // 都会经过这里；先把已入队的日志落盘，再拆终端。
    crate::utils::logging::flush();
    // Best-effort: ignore individual errors since we're cleaning up
    // 从标题栈弹出，恢复 init_terminal() 进入前保存的原始标题。
    // 本函数可能被多次调用（见上方文档注释）；多弹一次标题栈在主流终端上是
    // 无害的 no-op（栈空时忽略），不会抛错也不会显示错误标题。
    let _ = std::io::stdout().write_all(b"\x1b[23;0t");
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableBracketedPaste);
    // 弹键盘增强协议栈。必须在这里（panic hook 也走这条路）：漏弹一次，用户
    // 回到的 shell 就再也认不出回车和方向键。无条件执行，栈空时终端忽略。
    crate::ui::utils::term_recovery::pop_keyboard_enhancement();
    let _ = std::io::stdout().write_all(b"\x1b[?25h"); // show cursor
    let _ = std::io::stdout().write_all(b"\x1b[0m"); // reset attributes
    let _ = std::io::stdout().flush();
    // Leave alternate screen first, then disable raw mode
    // (disabling raw mode first can cause issues if alt screen is still active)
    let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::LeaveAlternateScreen);
    if crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
    let _ = crossterm::execute!(std::io::stdout(), crossterm::cursor::Show);
}

/// 安装 panic hook：把 panic 记进 debug log，并在必要时拆掉终端。
///
/// 拆终端（离开 alternate screen、关 raw mode）是有副作用的：后台 tokio 线程或
/// 阻塞池里的 panic 只会让那一个任务失败，UI 循环还在正常渲染；这时候拆了终端，
/// 紧随其后的 panic 信息就会打到乱掉的画面上——用户看到的是"排版乱了"，而不是
/// 任何有用的报错。典型来源是抓网页：readability-rust 会在畸形标签名上 `unwrap()`
/// panic（见 core::tools::readability_safe，那里的 catch_unwind 能挡住展开，但
/// 挡不住 hook 先跑一遍）。所以运行期只有渲染线程 panic 才拆。
///
/// 渲染线程的 panic 在绘制错误边界（`draw_frame_atomically`）内会被 `catch_unwind`
/// 捕获并恢复，此时 hook **不能**拆终端，否则界面无法继续绘制。只有错误边界之外
/// 的渲染线程 panic 才拆终端。
///
/// 初始化阶段是例外：`init_terminal()` 已在阻塞池线程上 enter alternate screen +
/// raw mode，而 UI 循环还没接管，任何线程 panic 都没有别的代码会清理终端。所以
/// "UI 循环尚未接管"时（`UI_LOOP_STARTED` 为 false）一律拆。这就是 hook 必须在
/// `init_terminal()` 之前安装的原因。
///
/// `run_app` 由 `#[tokio::main]` 的 block_on 直接驱动，跑在主线程上且不会迁移，
/// 所以这里拿到的就是渲染线程的 id。
fn install_panic_hook() {
    let render_thread = std::thread::current().id();
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let thread = std::thread::current();
        let is_render_thread = thread.id() == render_thread;
        // 直接 downcast，不去写 PanicHookInfo/PanicInfo 的类型名（两者随 rustc 版本改名）
        let payload = panic_info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| panic_info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<non-string panic payload>".to_string());
        let location = panic_info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "<unknown>".to_string());
        if is_render_thread && render_guard_active() {
            if let Ok(mut slot) = RENDER_PANIC_LOCATION.lock() {
                *slot = Some(location.clone());
            }
        }
        crate::utils::logging::append_debug_log_line(&format!(
            "[UI] panic on thread '{}'{}{} at {}: {}",
            thread.name().unwrap_or("<unnamed>"),
            if is_render_thread { " (render)" } else { "" },
            if !terminal_owned_by_ui_loop() {
                " (init)"
            } else {
                ""
            },
            panic_info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_else(|| "<unknown>".to_string()),
            payload,
        ));

        // 绘制错误边界内：panic 会被 catch_unwind 捕获并恢复，此时既不能拆终端，
        // 也不能让默认 hook 把 panic 文本写进 alternate screen（会把画面打乱）。
        if is_render_thread && render_guard_active() {
            return;
        }
        if is_render_thread || !terminal_owned_by_ui_loop() {
            cleanup_terminal();
            original_hook(panic_info);
        }
    }));
}

pub async fn run_app(
    init_rx: tokio::sync::oneshot::Receiver<
        Result<
            (
                crate::agent::StarAgent,
                std::sync::Arc<crate::core::config::Config>,
            ),
            String,
        >,
    >,
    initial_message: String,
    initial_history: Vec<crate::types::ChatEntry>,
    initial_usage: Option<crate::types::StarUsage>,
    initial_session_id: Option<String>,
    poor_startup: crate::core::poor::PoorStartup,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::ui::services::worker::agent_worker;
    use crossterm::execute;
    use crossterm::terminal::{disable_raw_mode, LeaveAlternateScreen};
    use std::io::stdout;

    // ── panic hook 必须在进 alternate screen 之前装好 ──
    //
    // `init_terminal()` 紧接着就会 enable raw mode + enter alternate screen。
    // hook 要是装在它之后，这中间的任何 panic（含 init_terminal 自己在阻塞
    // 池线程上的 panic）都只能走到默认 hook，把 backtrace 打进 alternate
    // screen 的缓冲区，随后没人拆终端，用户看到一屏乱码。
    install_panic_hook();

    // ── 终端初始化（在独立线程执行，避免阻塞 tokio 运行时）──
    let terminal_result = tokio::task::spawn_blocking(init_terminal).await?;

    let mut terminal = match terminal_result {
        Ok(t) => t,
        Err(e) => {
            let _ = disable_raw_mode();
            let _ = execute!(stdout(), LeaveAlternateScreen);
            eprintln!("Terminal initialization failed: {}", e);
            eprintln!("   This usually means the terminal does not support DSR queries.");
            eprintln!("   Try using a modern terminal (iTerm2, Windows Terminal, Alacritty).");
            crate::utils::logging::flush();
            std::process::exit(1);
        }
    };

    // ── 直接进主界面 ──
    //
    // 以前这里是 splash 启动画面 + 两块手搓的 "Loading..." 文本页。现在
    // `ChatState::new()` 提前到初始化之前构造（它不依赖 Config，只读历史文件），
    // 于是等待期间画的就是真正的主界面：抬头、空的对话区、真的输入框。
    // 初始化进度改为走状态行，而不是另起一个页面。
    let mut state = ChatState::new();
    state.auto_follow = true;
    // `/poor` 与主动建议的持久化状态在**这里**落地，而不是 `ChatState::new()`
    // 里读磁盘：new() 读真实配置会让快照基线依赖运行机器。
    state.apply_poor_startup(poor_startup);
    state.virtual_list.mark_all_dirty();
    state.current_status_line = Some(crate::core::i18n::t1("ui.init.loading").to_string());
    let _recovered = draw_frame_atomically(&mut terminal, &mut state)?;

    // ── 启动早期输入捕获 ──
    super::early_input::start_capturing();

    // ── 等待后台初始化完成（同时响应键盘输入和 Ctrl+C）──
    let mut init_rx = init_rx;
    let mut last_preview = crate::types::UserInput::command_eligible(String::new());
    let early_input_text;
    let (agent, config) = loop {
        tokio::select! {
            result = &mut init_rx => {
                match result {
                    Ok(Ok(pair)) => {
                        early_input_text = super::early_input::consume_early_input();
                        break pair;
                    }
                    Ok(Err(e)) => {
                        super::early_input::stop_capturing();
                        cleanup_terminal();
                        eprintln!("{}", e);
                        std::process::exit(1);
                    }
                    Err(_) => {
                        super::early_input::stop_capturing();
                        cleanup_terminal();
                        eprintln!("Init task crashed");
                        std::process::exit(1);
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                super::early_input::stop_capturing();
                cleanup_terminal();
                std::process::exit(0);
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {
                let preview = super::early_input::peek_early_input();
                if preview != last_preview {
                    // 把早期输入镜像进真正的输入框，用户看到的就是自己在主界面里打字
                    state.set_user_input(preview.clone());
                    last_preview = preview;
                }
                let _recovered = draw_frame_atomically(&mut terminal, &mut state)?;
            }
        }
    };

    // ── 初始化完成，进入事件循环 ──

    #[cfg(windows)]
    let win32_guard = crate::ui::win32::CtrlCGuard::install();

    // hook 已在进 alternate screen 之前装好（见上面的 install_panic_hook 调用），
    // 这里只是把"由谁负责拆终端"的判据从初始化阶段翻到 UI 循环。
    UI_LOOP_STARTED.store(true, Ordering::Relaxed);

    let (agent_tx, agent_rx) = mpsc::channel::<AgentRequest>(100);
    let (ui_tx, ui_rx) = mpsc::channel::<StreamMessage>(100);

    // 初始化完成：移除加载提示；model/provider/effort/context 的 active 显示只能等
    // worker 初始 acknowledgement，不能从 Config 或设置文件提前猜测。
    state.current_status_line = None;

    // 抬头由 `ChatState::new()` 建的那条 is_welcome 条目承载，渲染期现算
    // （见 ui::components::welcome_header）。这里不再另塞一条，否则主界面
    // 顶部会出现两个欢迎块。
    state.virtual_list.mark_all_dirty();

    // runtime setting 的 active 显示一律等 worker 发送初始 acknowledgement；这里不能
    // 再从 settings 文件提前写 UI 字段，否则短暂显示的值会绕开实际 provider capability。

    // 恢复快照中的 display transcript 和最近一次 provider usage；欢迎块仍归当前
    // TUI 生命周期所有，不能从旧 session 覆盖。
    restore_initial_session_state(
        &mut state,
        initial_history,
        initial_usage,
        initial_session_id,
    );
    state.auto_follow = true;

    // 等待期间早期输入已镜像进 textarea，这里统一按最终文本重设一次，
    // 不能再 insert_str —— 那会把已经显示出来的内容再追加一遍。
    //
    // `--message` 指定的内容是用户显式给的，优先；没有它时恢复草稿，
    // 草稿在前、初始化期间敲的早期输入接在后面（见 `restore_draft`）。
    restore_startup_input(&mut state, &initial_message, &early_input_text);

    // Worker owns the canonical protocol transcript. Retain both its lifecycle sender and
    // join handle so exit persistence and SessionEnd complete before restoring the terminal.
    let lifecycle_tx = agent_tx.clone();
    let worker_handle = tokio::spawn(async move {
        agent_worker(agent, agent_rx, ui_tx).await;
    });

    // 启动即预热模型能力目录（对标「模型长上下文长度需要自动设置」）：
    //
    // `1.05M` 这类真实上下文窗口来自 provider `/models` 的声明，而此前只有用户
    // **打开过模型面板**才会入库（`AgentRequest::ListModels` 路径）。不点面板的话，
    // worker 的上下文策略停在 built-in fallback（200K），压缩阈值整体收窄 ——
    // 一个 1M 窗口的模型会在六分之五的寿命里按 200K 谈压缩。
    //
    // 这里在 worker 起来后立即发一次非强制的 ListModels：磁盘缓存命中几乎零成本；
    // 结果到达后 control_requests 里会顺带按目录重算上下文策略并把 ack 发回 UI
    // （见 ListModels 分支的 oneshot 段注释）。
    if (agent_tx
        .send(AgentRequest::ListModels { force: false })
        .await)
        .is_err()
    {
        crate::utils::logging::append_debug_log_line(
            "[Worker] Startup ListModels prefetch dropped: worker closed",
        );
    }

    // Run UI loop
    let res = run_ui_loop(&mut terminal, &mut state, agent_tx, ui_rx).await;

    // 正常路径按序保存原生上下文并执行 SessionEnd；退出专属总预算覆盖入队、
    // 回执与 join，避免 worker 失联时永远无法恢复终端，不影响运行中的审批等待。
    let saved_session_id = finish_worker_on_exit(
        persist_session_on_exit(&config, &state, &lifecycle_tx),
        worker_handle,
        Duration::from_secs(10),
    )
    .await;
    drop(lifecycle_tx);

    // Cleanup
    #[cfg(windows)]
    drop(win32_guard);
    cleanup_terminal();

    // Print resume hint after terminal is restored
    if let Some(id) = saved_session_id {
        println!("\nSession saved. To resume:");
        // 用本次实际启动用的命令名（sc / starcode / starcode-cli 是同一个二进制）
        println!(
            "  {} --resume {}",
            crate::utils::invocation::program_name(),
            id
        );
    }

    res
}

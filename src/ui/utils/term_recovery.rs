/// Terminal recovery utilities for graceful degradation.
///
/// Provides strategies for recovering from terminal errors without crashing.
/// Common scenarios:
/// - Cursor position timeout (DSR not responded)
/// - Raw mode failures
/// - Alternate screen failures
/// - Write errors to stdout
use std::io::Write;
use std::time::{Duration, Instant};

/// Terminal health state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermHealth {
    /// Terminal is functioning normally
    Healthy,
    /// Terminal has degraded capabilities (e.g. no alternate screen)
    Degraded,
    /// Terminal is unresponsive or broken
    Broken,
}

/// 是否被环境变量显式关闭了鼠标捕获（STARCODE_ENABLE_MOUSE=0/false/off）。
pub fn mouse_capture_disabled_by_env() -> bool {
    std::env::var("STARCODE_ENABLE_MOUSE")
        .map(|v| v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off"))
        .unwrap_or(false)
}

/// 是否被环境变量显式关闭了键盘增强协议（STARCODE_KITTY_KEYS=0/false/off）。
///
/// 关掉后终端继续发 legacy 编码：Esc 仍然有歧义（crossterm 要等一小段时间才能
/// 断定「这是 Esc 而不是某个序列的前半截」），Shift+Enter 也退化成普通 Enter。
/// 排障用 —— 怀疑某个终端/多路复用器对 CSI > Ps u 处理不当时设成 0。
pub fn keyboard_enhancement_disabled_by_env() -> bool {
    std::env::var("STARCODE_KITTY_KEYS")
        .map(|v| v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off"))
        .unwrap_or(false)
}

/// 请求终端进入 **kitty 键盘协议**（CSI > Ps u，crossterm 0.29 已内建解析）。
///
/// # 为什么值得开
///
/// legacy 编码下终端把 Esc 与 `ESC [` 开头的序列挤在同一个字节流里，应用只能靠
/// 超时猜「这是 Esc 还是方向键的前半截」——代价是每次 Esc 都晚一拍，而 Esc 恰好
/// 是打断模型回合最需要即时的那个键。开启 `DISAMBIGUATE_ESCAPE_CODES` 后终端
/// 直接给出无歧义编码，Esc 立即到达；同时 Shift+Enter / Ctrl+Enter 变成可区分的
/// 组合键，输入框才真正有条件支持「Shift+Enter 换行」（见
/// `events::input` 的 Enter 分支）。
///
/// `REPORT_EVENT_TYPES` 让终端上报按下/松开/重复三类事件，松开事件由事件循环
/// 统一过滤（`key.kind != KeyEventKind::Release`），换来的是按键重复不再靠
/// 终端的重复率猜测。
///
/// # 失败与兼容
///
/// 不支持的终端按「未知 CSI 序列」忽略，行为与不开完全一致；tmux 等多路复用器
/// 也会吞掉它。所以这里是 best-effort，写失败不报错。
///
/// **必须配对弹出**：进程异常退出而没弹栈，用户的外层 shell 会开始收到 CSI-u
/// 编码的按键（回车、方向键全部失效）。`init_terminal` 的「clean slate」阶段与
/// `cleanup_terminal` 都会无条件弹一次，panic hook 也走 `cleanup_terminal`。
pub fn push_keyboard_enhancement() {
    if keyboard_enhancement_disabled_by_env() {
        return;
    }
    use crossterm::event::{KeyboardEnhancementFlags, PushKeyboardEnhancementFlags};
    let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES;
    let _ = crossterm::execute!(std::io::stdout(), PushKeyboardEnhancementFlags(flags));
    let _ = std::io::stdout().flush();
}

/// 弹出键盘增强协议栈（best-effort，无条件执行）。
///
/// 无条件是因为它同时承担「上一次会话崩溃后的恢复」：栈是终端侧的全局状态，
/// 与本进程是否推过无关。栈空时终端忽略该序列。
pub fn pop_keyboard_enhancement() {
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::PopKeyboardEnhancementFlags
    );
    let _ = std::io::stdout().flush();
}

/// 按默认开启的策略（重新）启用鼠标捕获。
///
/// 恢复流程中 `disable_raw_mode` 会还原初始控制台模式，连带丢失 Windows
/// 控制台的鼠标输入标志——不补启用的话滚轮会再次被终端转成箭头键。
/// 启用/禁用鼠标捕获，结果落到 stdout。
///
/// 切换走转义序列而不经过 ratatui：`Terminal` 不持有这层状态，而命令侧
/// （`/mouse`、Settings 弹窗）也拿不到 `&mut Terminal`。
///
/// 代价要记清楚：捕获开着时**终端在整个会话期间不再自己做选区**，而本应用只在
/// 聊天区实现了左键拖选；关掉后原生选区恢复，滚轮改由终端转成箭头键。
pub fn set_mouse_capture(enabled: bool) -> Result<(), String> {
    let result = if enabled {
        crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture)
    } else {
        crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture)
    };
    result.map_err(|e| e.to_string())
}

/// 按默认开启的策略（重新）启用鼠标捕获。
///
/// 恢复流程中 `disable_raw_mode` 会还原初始控制台模式，连带丢失 Windows
/// 控制台的鼠标输入标志——不补启用的话滚轮会再次被终端转成箭头键。
pub fn reenable_mouse_capture() {
    if mouse_capture_disabled_by_env() {
        return;
    }
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture);
}

/// Attempt to recover terminal to a usable state.
/// Returns the health status after recovery attempt.
pub fn attempt_recovery() -> TermHealth {
    use std::io::stdout;

    // Step 1: Try to reset terminal state
    let _ = stdout().write_all(b"\x1b[0m"); // reset attributes
    let _ = stdout().write_all(b"\x1b[?25h"); // show cursor
    let _ = crossterm::execute!(stdout(), crossterm::event::DisableBracketedPaste);
    let _ = stdout().flush();

    // Step 2: Check if raw mode is still functional
    let health = if crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
        // Raw mode is on — try to disable and re-enable
        let _ = crossterm::terminal::disable_raw_mode();
        std::thread::sleep(Duration::from_millis(20));
        if crossterm::terminal::enable_raw_mode().is_ok() {
            TermHealth::Healthy
        } else {
            // Re-enable failed — terminal is degraded
            TermHealth::Degraded
        }
    } else {
        // Step 3: Try to enable raw mode
        if crossterm::terminal::enable_raw_mode().is_ok() {
            TermHealth::Healthy
        } else {
            TermHealth::Degraded
        }
    };

    reenable_mouse_capture();
    health
}

/// Check if the terminal can respond to a simple query within timeout.
pub fn check_terminal_responsive(timeout: Duration) -> bool {
    // Try to poll with zero timeout — if this fails, terminal is broken
    crossterm::event::poll(timeout).unwrap_or(false)
}

/// Safe terminal draw with error recovery.
/// If the draw fails, attempts recovery and retries once.
pub fn safe_draw<F>(
    terminal: &mut ratatui::Terminal<ratatui::prelude::CrosstermBackend<std::io::Stdout>>,
    mut draw_fn: F,
) -> Result<(), Box<dyn std::error::Error>>
where
    F: FnMut(&mut ratatui::Frame<'_>),
{
    match terminal.draw(&mut draw_fn) {
        Ok(_) => Ok(()),
        Err(e) => {
            crate::utils::logging::append_debug_log_line(&format!(
                "[TERM_RECOVERY] Draw failed: {}, attempting recovery",
                e
            ));
            // Attempt recovery
            let health = attempt_recovery();
            match health {
                TermHealth::Healthy | TermHealth::Degraded => {
                    // Retry the draw
                    terminal.draw(&mut draw_fn)?;
                    Ok(())
                }
                TermHealth::Broken => Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    format!("Terminal is broken, draw failed: {}", e),
                ))),
            }
        }
    }
}

/// Duration since an instant, clamped to avoid overflow.
pub fn elapsed_clamped(since: Instant) -> Duration {
    since.elapsed()
}

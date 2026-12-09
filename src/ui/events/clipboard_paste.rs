use std::time::Instant;
use tui_textarea::TextArea;

use crate::ui::state::ChatState;
use arboard::Clipboard;
use image::ImageFormat;
use std::fs;

/// Maximum image dimensions (matching Claude Code's IMAGE_MAX_WIDTH/HEIGHT)
const IMAGE_MAX_WIDTH: u32 = 2000;
const IMAGE_MAX_HEIGHT: u32 = 2000;
/// Maximum file size in bytes (5MB, matching Claude Code's API limit)
const IMAGE_MAX_SIZE_BYTES: u64 = 5 * 1024 * 1024 / 4 * 3;

pub(crate) fn save_clipboard_image() -> Option<(String, u32, u32)> {
    // WSL 优先走 Windows 剪贴板桥：arboard 在 WSL 里连的是 X11/Wayland 的
    // 剪贴板，而 Windows 侧复制的图片进不了那个世界 —— 用户复制截图后
    // Ctrl+V 永远拿到的是空。powershell.exe 的 `Get-Clipboard -Format Image`
    // 读的是 Windows 自己的剪贴板，才是对的源。失败再回落 arboard。
    #[cfg(target_os = "linux")]
    if crate::core::prompts::env_info::is_wsl() {
        if let Some(result) = save_clipboard_image_wsl() {
            return Some(result);
        }
    }

    let mut clipboard = Clipboard::new()
        .map_err(|error| log_clipboard_error("arboard initialization", &error.to_string()))
        .ok()?;
    let image_data = clipboard
        .get_image()
        .map_err(|error| log_clipboard_error("arboard image read", &error.to_string()))
        .ok()?;
    let width = u32::try_from(image_data.width).ok()?;
    let height = u32::try_from(image_data.height).ok()?;
    let img = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(
        width,
        height,
        image_data.bytes.into_owned(),
    )?;

    save_pasted_image(image::DynamicImage::ImageRgba8(img))
}

/// 两条剪贴板来源共用解码后的图片处理，保存前验证尺寸和编码体积。
fn save_pasted_image(img: image::DynamicImage) -> Option<(String, u32, u32)> {
    let storage = crate::core::config::storage::Storage::new(std::env::current_dir().ok()?);
    save_pasted_image_in(img, &storage.star_dir().join("images"))
}

fn save_pasted_image_in(
    img: image::DynamicImage,
    images_dir: &std::path::Path,
) -> Option<(String, u32, u32)> {
    use std::io::{Cursor, Write};

    if img.width() == 0 || img.height() == 0 {
        return None;
    }
    let img = if img.width() > IMAGE_MAX_WIDTH || img.height() > IMAGE_MAX_HEIGHT {
        img.resize(
            IMAGE_MAX_WIDTH,
            IMAGE_MAX_HEIGHT,
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        img
    };
    let mut encoded = Cursor::new(Vec::new());
    img.write_to(&mut encoded, ImageFormat::Png).ok()?;
    let extension = if encoded.get_ref().len() as u64 > IMAGE_MAX_SIZE_BYTES {
        encoded = Cursor::new(Vec::new());
        // JPEG 编码器不接受 RGBA；显式转 RGB 后再检查体积。
        image::DynamicImage::ImageRgb8(img.to_rgb8())
            .write_to(&mut encoded, ImageFormat::Jpeg)
            .ok()?;
        "jpg"
    } else {
        "png"
    };
    if encoded.get_ref().len() as u64 > IMAGE_MAX_SIZE_BYTES {
        return None;
    }
    fs::create_dir_all(images_dir).ok()?;
    let path = images_dir.join(format!("image_{}.{}", uuid::Uuid::new_v4(), extension));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .ok()?;
    if file.write_all(encoded.get_ref()).is_err() {
        drop(file);
        let _ = fs::remove_file(&path);
        return None;
    }
    Some((
        path.to_string_lossy().into_owned(),
        img.width(),
        img.height(),
    ))
}

/// 剪贴板错误只写文件日志，不把剪贴板正文打印到终端。
fn log_clipboard_error(stage: &str, error: &str) {
    crate::utils::logging::append_debug_log_line(&format!("[PASTE] {stage}: {error}"));
}

/// WSL 可以关闭 Windows PATH 注入；优先 PATH，缺失时使用系统安装路径。
#[cfg(any(target_os = "linux", test))]
fn resolve_wsl_powershell(
    search_path: Option<&std::ffi::OsStr>,
    system_path: &std::path::Path,
) -> Option<std::path::PathBuf> {
    search_path
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("powershell.exe"))
        .chain(std::iter::once(system_path.to_path_buf()))
        .find(|path| path.is_file())
}

/// wslpath 遵循发行版的 automount 配置，不假定 Windows 总挂载在 /mnt/c。
#[cfg(target_os = "linux")]
fn wsl_powershell_path() -> Option<std::path::PathBuf> {
    let system_path = std::process::Command::new("wslpath")
        .args([
            "-u",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        ])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|path| std::path::PathBuf::from(path.trim()))
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| {
            std::path::PathBuf::from(
                "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe",
            )
        });
    resolve_wsl_powershell(std::env::var_os("PATH").as_deref(), &system_path)
}

/// WSL 下通过 STA PowerShell 读取 Windows 图片，解码后保存到项目状态目录。
///
/// 返回 None 表示 Windows 侧没有图片（或桥失败）——调用方回落 arboard。
/// 剪贴板里是文本时不输出图片路径，同样走回落。
#[cfg(target_os = "linux")]
fn save_clipboard_image_wsl() -> Option<(String, u32, u32)> {
    use std::process::Command;

    let powershell = wsl_powershell_path().or_else(|| {
        log_clipboard_error("WSL bridge", "Windows PowerShell executable not found");
        None
    })?;
    let win_temp = Command::new(powershell)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            "$ErrorActionPreference = 'Stop'; \
             [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
             Add-Type -AssemblyName System.Windows.Forms; \
             $img = [System.Windows.Forms.Clipboard]::GetImage(); \
             if ($img) { \
               $p = Join-Path $env:TEMP ('starcode_clip_' + [guid]::NewGuid().ToString() + '.png'); \
               try { $img.Save($p, [System.Drawing.Imaging.ImageFormat]::Png); Write-Output $p } \
               finally { $img.Dispose() } \
             }",
        ])
        .output()
        .map_err(|error| log_clipboard_error("WSL bridge launch", &error.to_string()))
        .ok()?;
    if !win_temp.status.success() {
        log_clipboard_error(
            "WSL bridge",
            &format!("PowerShell exited with {}", win_temp.status),
        );
        return None;
    }
    let stdout = String::from_utf8_lossy(&win_temp.stdout);
    if stdout.trim().is_empty() {
        log_clipboard_error("WSL bridge", "Windows clipboard has no image");
        return None;
    }
    let path = windows_clipboard_path(stdout.trim()).or_else(|| {
        log_clipboard_error("WSL bridge", "Invalid clipboard image path");
        None
    })?;
    let decoded = image::open(&path);
    // 只清理本次桥创建的唯一临时文件。
    let _ = fs::remove_file(&path);
    let image = decoded
        .map_err(|error| log_clipboard_error("WSL image decode", &error.to_string()))
        .ok()?;
    save_pasted_image(image).or_else(|| {
        log_clipboard_error("WSL image save", "Image encoding or storage failed");
        None
    })
}

/// Windows 临时路径按实际盘符映射到 WSL 挂载点。
///
/// 只在 WSL 图片桥里调用；Windows 原生构建不编译那条路径。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn windows_clipboard_path(path: &str) -> Option<std::path::PathBuf> {
    let normalized = path.replace('\\', "/");
    let bytes = normalized.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || &bytes[1..3] != b":/" {
        return None;
    }
    let name = normalized.rsplit('/').next()?;
    if !name.starts_with("starcode_clip_") || !name.ends_with(".png") {
        return None;
    }
    Some(std::path::PathBuf::from(format!(
        "/mnt/{}/{}",
        (bytes[0] as char).to_ascii_lowercase(),
        &normalized[3..]
    )))
}

pub(crate) fn clipboard_target(state: &ChatState) -> Option<crate::ui::state::ClipboardTarget> {
    use crate::ui::events::key_context::KeyContext;
    use crate::ui::state::ClipboardTarget;
    if KeyContext::of(state) == KeyContext::ToolConfirmation {
        if state.viewing_agent_task_id.is_some()
            || state.subagent_input_target.is_some()
            || state.pending_subagent_input.is_some()
        {
            return None;
        }
        let tool_call_id = state.pending_tool_call_id.clone()?;
        let is_question = state
            .pending_confirmation_entry_idx
            .and_then(|idx| state.chat_history.get(idx))
            .and_then(|entry| entry.confirmation.as_ref())
            .is_some_and(|confirmation| {
                matches!(
                    confirmation.details,
                    crate::types::ConfirmationDetails::AskUserQuestion { .. }
                )
            });
        return Some(if is_question {
            ClipboardTarget::Question {
                tool_call_id,
                question_index: state.pending_question_index,
            }
        } else {
            ClipboardTarget::Feedback { tool_call_id }
        });
    }
    if !matches!(
        crate::ui::events::key_context::KeyContext::of(state),
        crate::ui::events::key_context::KeyContext::TextInput
            | crate::ui::events::key_context::KeyContext::Vim
            | crate::ui::events::key_context::KeyContext::TaskPanel
            | crate::ui::events::key_context::KeyContext::SuggestionOverlay
            | crate::ui::events::key_context::KeyContext::BgAgentSelector
    ) {
        return None;
    }
    Some(ClipboardTarget::Prompt {
        session_id: state.active_session_id.clone(),
        session_started_at: state.session_started_at,
        next_message_id: state.next_message_id,
    })
}

/// 确认卡的文本粘贴与 Ctrl+V 共用目标；不把内容漏进背后的主输入框。
pub(crate) fn paste_confirmation_text(state: &mut ChatState, text: &str) -> bool {
    use crate::ui::state::ClipboardTarget;
    if crate::ui::events::key_context::KeyContext::of(state)
        == crate::ui::events::key_context::KeyContext::ToolConfirmation
        && (state.viewing_agent_task_id.is_some()
            || state.subagent_input_target.is_some()
            || state.pending_subagent_input.is_some())
    {
        state.push_toast(
            &crate::core::i18n::t1("ui.agent.input.approval_paste"),
            crate::ui::state::ToastKind::Warning,
        );
        return true;
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    match clipboard_target(state) {
        Some(ClipboardTarget::Question { question_index, .. }) => {
            let question = state
                .pending_confirmation_entry_idx
                .and_then(|idx| state.chat_history.get(idx))
                .and_then(|entry| entry.confirmation.as_ref())
                .and_then(|confirmation| match &confirmation.details {
                    crate::types::ConfirmationDetails::AskUserQuestion { questions } => questions
                        .get(question_index)
                        .map(|question| (question.options.len(), question.question.clone())),
                    _ => None,
                });
            let Some((other_idx, question_text)) = question else {
                // 检查页没有输入目标，仍消费粘贴，不能泄漏到背后的主输入框。
                return true;
            };
            state
                .pending_question_answers
                .retain(|answer| answer.question != question_text);
            state.pending_question_scroll = 0;
            state.pending_confirmation_choice = other_idx;
            state.pending_question_other_focused = true;
            state.pending_other_input.push_str(&normalized);
        }
        Some(ClipboardTarget::Feedback { .. }) => {
            state.confirmation_feedback_mode = true;
            state.pending_confirmation_feedback.push_str(&normalized);
        }
        _ => return false,
    }
    if let Some(idx) = state.pending_confirmation_entry_idx {
        state.rendered_cache.remove(&idx);
        state.virtual_list.mark_dirty(idx);
    }
    true
}

/// 事件循环取回后台剪贴板结果；读取期间继续处理键盘和模型消息。
pub(crate) fn poll_clipboard_read(state: &mut ChatState) -> bool {
    use crate::ui::state::{ClipboardPayload, ClipboardTarget};
    use tokio::sync::oneshot::error::TryRecvError;
    let Some(pending) = state.pending_clipboard_read.as_mut() else {
        return false;
    };
    let result = match pending.result.try_recv() {
        Ok(result) => result,
        Err(TryRecvError::Empty) => return false,
        Err(TryRecvError::Closed) => Err("Clipboard reader stopped".to_string()),
    };
    let target = state.pending_clipboard_read.take().unwrap().target;
    state.paste_in_progress = false;
    state.paste_end_time = Some(Instant::now());
    if clipboard_target(state).as_ref() != Some(&target) {
        state.push_toast(
            &crate::core::i18n::t1("ui.paste.target_changed"),
            crate::ui::state::ToastKind::Info,
        );
        return true;
    }
    match result {
        Ok(ClipboardPayload::Image(path, width, height)) => {
            if matches!(target, ClipboardTarget::Prompt { .. }) {
                insert_image_paste_block(state, path, width, height);
                sync_input_from_textarea(state);
                crate::ui::services::suggestions::on_input_changed(state);
            } else {
                insert_image_paste_block(state, path, width, height);
                sync_input_from_textarea(state);
                state.push_toast(
                    &crate::core::i18n::t1("ui.image.saved_to_prompt"),
                    crate::ui::state::ToastKind::Info,
                );
            }
        }
        Ok(ClipboardPayload::Text(text)) => {
            if !paste_confirmation_text(state, &text) {
                if let Some(paths) = detect_file_paths(&text) {
                    insert_file_paste_block(state, paths);
                } else if text.trim().is_empty() {
                    // 图片读取失败且文本为空：不要静默无反馈。
                    state.push_toast(
                        "Clipboard has no readable image or text (unsupported terminal?)",
                        crate::ui::state::ToastKind::Info,
                    );
                } else {
                    insert_paste_block(state, text);
                    maybe_auto_fold_input(state);
                }
                sync_input_from_textarea(state);
                crate::ui::services::suggestions::on_input_changed(state);
            }
        }
        Err(error) => {
            crate::utils::logging::append_debug_log_line(&format!("[PASTE] {error}"));
            state.push_toast(
                &crate::core::i18n::t1("ui.paste.failed"),
                crate::ui::state::ToastKind::Error,
            );
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::messages::AgentRequest;
    use crate::ui::events::input::handle_key_event;
    use crate::ui::state::{AgentTaskInfo, ClipboardPayload, PendingClipboardRead};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::time::Duration;
    use tokio::sync::mpsc;

    fn selector_paste_fixture() -> ChatState {
        let mut state = ChatState::test_fixture();
        state.current_model = "test-model".into();
        for (index, task_id) in ["task-a", "task-b"].into_iter().enumerate() {
            state.active_agent_tasks.insert(
                task_id.into(),
                AgentTaskInfo {
                    task_id: task_id.into(),
                    agent_type: "Explore".into(),
                    description: task_id.into(),
                    status: crate::types::AgentTaskStatus::Running,
                    tool_use_count: 0,
                    tokens: 0,
                    is_async: true,
                    is_resolved: false,
                    is_error: false,
                    last_tool_info: None,
                    name: None,
                    task_description: None,
                    started_at: state.session_started_at + Duration::from_millis(index as u64),
                    finished_at: None,
                    sub_entries: Vec::new(),
                    entry_idx: 0,
                },
            );
        }
        state.bg_agent_selection = Some(1);
        state
    }

    async fn clipboard_key(
        state: &mut ChatState,
        tx: &mpsc::Sender<AgentRequest>,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) {
        tokio::time::timeout(
            Duration::from_millis(200),
            handle_key_event(state, KeyEvent::new(code, modifiers), tx, None),
        )
        .await
        .expect("粘贴和选择器按键不能等待 worker")
        .unwrap();
    }

    fn ready_clipboard(state: &mut ChatState, payload: ClipboardPayload) {
        let target = clipboard_target(state).expect("input target");
        let (tx, result) = tokio::sync::oneshot::channel();
        assert!(tx.send(Ok(payload)).is_ok());
        state.pending_clipboard_read = Some(PendingClipboardRead { target, result });
        state.paste_in_progress = true;
    }

    #[test]
    fn large_paste_is_inline_without_confirmation_and_preserves_content() {
        for text in [
            "@@ -1,2 +1,3 @@\r\n正文\r\n".repeat(60),
            "长段落文本 @@: ".repeat(PASTE_CHAR_THRESHOLD),
        ] {
            let mut state = ChatState::test_fixture();
            state.set_input_text("中文前缀后缀");
            state.textarea.move_cursor(tui_textarea::CursorMove::Head);
            for _ in "中文前缀".chars() {
                state
                    .textarea
                    .move_cursor(tui_textarea::CursorMove::Forward);
            }
            ready_clipboard(&mut state, ClipboardPayload::Text(text.clone()));
            assert!(poll_clipboard_read(&mut state));
            assert!(!state.show_paste_confirmation);
            assert!(state.pending_paste.is_none());
            let normalized = text.replace("\r\n", "\n");
            let reference = crate::ui::state::format_text_paste_ref(0, normalized.lines().count());
            assert_eq!(state.input, format!("中文前缀{reference}后缀"));
            assert_eq!(state.input_line_count, 1);
            assert_eq!(state.textarea.cursor(), (0, 4 + reference.chars().count()));
            let prepared = state.prepared_input().unwrap();
            assert_eq!(prepared.text, format!("中文前缀{normalized}后缀"));
            assert_eq!(prepared.intent, crate::types::InputIntent::Literal);
        }
    }

    #[test]
    fn shell_prefix_preserves_intent_when_pasting_command() {
        for prefix in ["!", "! ", "!!", "  !! ", "\n ! ", "!echo "] {
            for text in [
                "echo shell-paste".to_string(),
                "echo shell-paste\n".repeat(60),
            ] {
                for asynchronous in [false, true] {
                    let mut state = ChatState::test_fixture();
                    state.set_input_text(prefix);
                    if asynchronous {
                        ready_clipboard(&mut state, ClipboardPayload::Text(text.clone()));
                        assert!(poll_clipboard_read(&mut state));
                    } else {
                        insert_paste_block(&mut state, text.clone());
                        sync_input_from_textarea(&mut state);
                    }
                    let prepared = state.prepared_input().unwrap();
                    assert_eq!(prepared.text, format!("{prefix}{text}"));
                    assert_eq!(prepared.intent, crate::types::InputIntent::CommandEligible);
                }
            }
        }
    }

    #[test]
    fn shell_prefix_preserves_intent_when_pasting_file_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("attachment.txt");
        fs::write(&path, "attachment").unwrap();
        let path = path.to_string_lossy().into_owned();
        for asynchronous in [false, true] {
            let mut state = ChatState::test_fixture();
            state.set_input_text("!cat ");
            if asynchronous {
                ready_clipboard(&mut state, ClipboardPayload::Text(path.clone()));
                assert!(poll_clipboard_read(&mut state));
            } else {
                insert_file_paste_block(&mut state, vec![path.clone()]);
                sync_input_from_textarea(&mut state);
            }
            let prepared = state.prepared_input().unwrap();
            assert_eq!(prepared.text, format!("!cat {path}"));
            assert_eq!(prepared.intent, crate::types::InputIntent::CommandEligible);
        }
    }

    #[test]
    fn paste_preserves_only_shell_prefix_before_insertion_or_selection() {
        use crate::types::InputIntent::{CommandEligible, Literal};
        use tui_textarea::CursorMove;

        for (text, intent, cursor, selection_end, expected) in [
            ("!echo old", CommandEligible, (0, 0), None, Literal),
            ("!echo old", CommandEligible, (0, 0), Some((0, 1)), Literal),
            (" !echo old", CommandEligible, (0, 0), Some((0, 2)), Literal),
            (
                "!echo old",
                CommandEligible,
                (0, 1),
                Some((0, 9)),
                CommandEligible,
            ),
            (
                "!echo old",
                CommandEligible,
                (0, 9),
                Some((0, 1)),
                CommandEligible,
            ),
            ("!echo old", Literal, (0, 9), None, Literal),
            ("/help ", CommandEligible, (0, 6), None, Literal),
            ("![image]", CommandEligible, (0, 8), None, Literal),
            ("正文", CommandEligible, (0, 2), None, Literal),
            ("", CommandEligible, (0, 0), None, Literal),
        ] {
            for files in [false, true] {
                let mut state = ChatState::test_fixture();
                state.set_user_input(crate::types::UserInput {
                    text: text.into(),
                    intent,
                    images: Vec::new(),
                });
                state
                    .textarea
                    .move_cursor(CursorMove::Jump(cursor.0, cursor.1));
                if let Some(end) = selection_end {
                    state.textarea.start_selection();
                    state.textarea.move_cursor(CursorMove::Jump(end.0, end.1));
                }
                if files {
                    insert_file_paste_block(&mut state, vec!["/tmp/attachment.txt".into()]);
                } else {
                    insert_paste_block(&mut state, "!echo pasted".into());
                }
                sync_input_from_textarea(&mut state);
                assert_eq!(state.prepared_input().unwrap().intent, expected, "text={text:?}, cursor={cursor:?}, selection_end={selection_end:?}, files={files}");
            }
        }
    }

    #[test]
    fn shell_paste_in_subagent_detail_remains_literal() {
        let mut state = selector_paste_fixture();
        state.set_input_text("!");
        state.enter_teammate_view("task-a");
        insert_paste_block(&mut state, "echo child-input".into());
        sync_input_from_textarea(&mut state);
        assert_eq!(state.subagent_input_target.as_deref(), Some("task-a"));
        let prepared = state.prepared_input().unwrap();
        assert_eq!(prepared.text, "!echo child-input");
        assert_eq!(prepared.intent, crate::types::InputIntent::Literal);
    }

    #[tokio::test]
    async fn typed_shell_prefix_with_paste_executes_locally_on_enter() {
        let _project = crate::ui::test_support::TestProject::new();
        for prefix in ["!", "!!"] {
            for asynchronous in [false, true] {
                let mut state = ChatState::test_fixture();
                state.approval_mode = crate::types::ApprovalMode::Default;
                state.chat_history.clear();
                let (tx, mut rx) = mpsc::channel(8);
                for c in prefix.chars() {
                    handle_key_event(
                        &mut state,
                        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
                        &tx,
                        None,
                    )
                    .await
                    .unwrap();
                }
                let command = "echo shell-paste-executed";
                if asynchronous {
                    ready_clipboard(&mut state, ClipboardPayload::Text(command.into()));
                    assert!(poll_clipboard_read(&mut state));
                } else {
                    insert_paste_block(&mut state, command.into());
                    sync_input_from_textarea(&mut state);
                }
                state.paste_end_time =
                    Some(Instant::now() - Duration::from_millis(PASTE_ENTER_GUARD_MS + 1));
                tokio::time::timeout(
                    Duration::from_secs(10),
                    handle_key_event(
                        &mut state,
                        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                        &tx,
                        None,
                    ),
                )
                .await
                .expect("local echo must finish")
                .unwrap();
                assert!(state.input.is_empty());
                assert!(state.pending_user_messages.is_empty());
                assert_eq!(
                    state.chat_history.last().unwrap().content.trim(),
                    "shell-paste-executed"
                );
                if prefix == "!" {
                    assert!(
                        matches!(rx.try_recv().unwrap(), AgentRequest::AppendContext { content }
                        if content.contains("shell-paste-executed"))
                    );
                }
                assert!(
                    rx.try_recv().is_err(),
                    "Shell input must not be sent to the model"
                );
            }
        }
    }

    #[test]
    fn mixed_inline_pastes_prepare_without_added_newlines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.png");
        image::DynamicImage::new_rgb8(1, 1).save(&path).unwrap();
        let image = crate::types::ImageAttachment::from_path(&path).unwrap();
        let mut state = ChatState::test_fixture();
        state.set_input_text("前后");
        state.textarea.move_cursor(tui_textarea::CursorMove::Back);
        let text = "原始段落\n".repeat(60);
        insert_paste_block(&mut state, text.clone());
        insert_image_paste_block(&mut state, path.to_string_lossy().into_owned(), 1, 1);
        insert_file_paste_block(&mut state, vec!["/tmp/a.txt".into(), "/tmp/b.txt".into()]);
        state.textarea.insert_str("续写");
        sync_input_from_textarea(&mut state);
        assert_eq!(
            state.input,
            "前[Pasted text #0 +60 lines][Image #1][Files #2]续写后"
        );
        assert_eq!(state.input_line_count, 1);
        let prepared = state.prepared_input().unwrap();
        assert_eq!(
            prepared.text,
            format!("前{text}[Image]/tmp/a.txt\n/tmp/b.txt续写后")
        );
        assert_eq!(prepared.images, vec![image]);
    }

    #[test]
    fn image_paste_preserves_running_status() {
        let mut state = ChatState::test_fixture();
        state.current_status_line = Some("Waiting for provider".into());
        insert_image_paste_block(&mut state, "/tmp/image.png".into(), 686, 411);
        assert_eq!(
            state.current_status_line.as_deref(),
            Some("Waiting for provider")
        );
        assert_eq!(state.paste_segments.len(), 1);
    }

    #[test]
    fn clipboard_result_does_not_cross_sessions_or_submissions() {
        let mut state = ChatState::test_fixture();
        ready_clipboard(&mut state, ClipboardPayload::Text("old clipboard".into()));
        state.active_session_id = Some("another-session".into());
        assert!(poll_clipboard_read(&mut state));
        assert!(state.input.is_empty());
        assert!(state.pending_clipboard_read.is_none());

        ready_clipboard(&mut state, ClipboardPayload::Text("old draft".into()));
        state.next_message_id += 1;
        assert!(poll_clipboard_read(&mut state));
        assert!(state.input.is_empty());
    }

    #[test]
    fn subagent_detail_paste_never_changes_parent_approval() {
        for residual in [false, true] {
            let mut state = ChatState::test_fixture();
            state.set_input_text("child draft");
            state.enter_teammate_view("task");
            if residual {
                state.exit_teammate_view();
            }
            state.is_awaiting_confirmation = true;
            state.pending_tool_call_id = Some("parent-tool".into());
            state.pending_confirmation_feedback = "parent feedback".into();
            state.ensure_permission_modal();
            assert!(clipboard_target(&state).is_none());
            assert!(paste_confirmation_text(&mut state, "must not reach parent"));
            assert_eq!(state.pending_confirmation_feedback, "parent feedback");
            assert_eq!(state.prepared_input().unwrap().text, "child draft");
            state.open_palette(crate::ui::state::PaletteMode::Main);
            assert!(!paste_confirmation_text(&mut state, "modal text"));
            assert_eq!(state.pending_confirmation_feedback, "parent feedback");
        }
    }

    #[test]
    fn subagent_detail_switch_discards_pending_clipboard_result() {
        let mut state = ChatState::test_fixture();
        ready_clipboard(&mut state, ClipboardPayload::Text("main clipboard".into()));
        state.enter_teammate_view("task-a");
        assert!(state.pending_clipboard_read.is_none());
        assert!(!poll_clipboard_read(&mut state));
        state.paste_end_time = None;
        ready_clipboard(
            &mut state,
            ClipboardPayload::Text("task-a clipboard".into()),
        );
        state.enter_teammate_view("task-b");
        assert!(state.pending_clipboard_read.is_none());
        assert!(!poll_clipboard_read(&mut state));
        ready_clipboard(
            &mut state,
            ClipboardPayload::Text("task-b clipboard".into()),
        );
        state.exit_teammate_view();
        assert!(state.pending_clipboard_read.is_none());
        assert!(!poll_clipboard_read(&mut state));
        assert!(state.input.is_empty());
        assert!(!state.paste_in_progress);
    }

    #[tokio::test]
    async fn completed_selector_paste_keeps_subagent_recipient_after_leaving_detail() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("attachment.txt");
        fs::write(&file_path, "attachment").unwrap();
        let image_path = dir.path().join("image.png");
        image::DynamicImage::new_rgb8(1, 1)
            .save(&image_path)
            .unwrap();

        for asynchronous in [false, true] {
            for selected in [0, 1, 2] {
                for payload in [
                    ClipboardPayload::Text("/model another".into()),
                    ClipboardPayload::Text("!not-a-shell-command".into()),
                    ClipboardPayload::Text("@CLAUDE.md".into()),
                    ClipboardPayload::Text("task-a clipboard\n".repeat(60)),
                    ClipboardPayload::Text(file_path.to_string_lossy().into_owned()),
                    ClipboardPayload::Image(image_path.to_string_lossy().into_owned(), 1, 1),
                ] {
                    let mut state = selector_paste_fixture();
                    state.is_processing = true;
                    state.is_streaming = true;
                    state.active_message_id = Some(77);
                    let parent_history = format!("{:?}", state.chat_history);
                    let (tx, mut rx) = mpsc::channel(8);
                    clipboard_key(&mut state, &tx, KeyCode::Enter, KeyModifiers::NONE).await;
                    assert_eq!(state.viewing_agent_task_id.as_deref(), Some("task-a"));
                    assert_eq!(state.bg_agent_selection, Some(1));
                    if selected != 1 {
                        let code = if selected == 0 {
                            KeyCode::Up
                        } else {
                            KeyCode::Down
                        };
                        clipboard_key(&mut state, &tx, code, KeyModifiers::NONE).await;
                    }
                    assert!(state.subagent_input_target.is_none());
                    let expected = match &payload {
                        ClipboardPayload::Text(text) => crate::types::UserInput {
                            text: text.clone(),
                            images: Vec::new(),
                            intent: crate::types::InputIntent::Literal,
                        },
                        ClipboardPayload::Image(path, ..) => crate::types::UserInput {
                            text: "[Image]".into(),
                            images: vec![crate::types::ImageAttachment::from_path(
                                std::path::Path::new(path),
                            )
                            .unwrap()],
                            intent: crate::types::InputIntent::Literal,
                        },
                    };
                    if asynchronous {
                        // 注入读取结果，真实 Ctrl+V 复用待读取项，不访问系统剪贴板。
                        ready_clipboard(&mut state, payload);
                        clipboard_key(&mut state, &tx, KeyCode::Char('v'), KeyModifiers::CONTROL)
                            .await;
                        assert!(state.paste_in_progress);
                        assert!(state.input.is_empty());
                        assert!(poll_clipboard_read(&mut state));
                    } else {
                        // Event::Paste 的文本/文件走 insert*；空文本触发的图片仍异步读取。
                        match payload {
                            ClipboardPayload::Text(text) => {
                                if let Some(paths) = detect_file_paths(&text) {
                                    insert_file_paste_block(&mut state, paths);
                                } else {
                                    insert_paste_block(&mut state, text);
                                }
                            }
                            ClipboardPayload::Image(path, width, height) => {
                                insert_image_paste_block(&mut state, path, width, height);
                            }
                        }
                        sync_input_from_textarea(&mut state);
                    }
                    assert!(state.pending_clipboard_read.is_none());
                    assert!(!state.paste_in_progress);
                    assert!(state.bg_agent_selection.is_none());
                    assert_eq!(state.subagent_input_target.as_deref(), Some("task-a"));
                    assert_eq!(state.prepared_input().unwrap(), expected);

                    // 再次聚焦选择器导航到 main，不能用直接退出视图代替。
                    state.bg_agent_selection = Some(selected);
                    for _ in 0..selected {
                        clipboard_key(&mut state, &tx, KeyCode::Up, KeyModifiers::NONE).await;
                    }
                    clipboard_key(&mut state, &tx, KeyCode::Enter, KeyModifiers::NONE).await;
                    assert!(state.viewing_agent_task_id.is_none());
                    assert_eq!(state.bg_agent_selection, Some(0));
                    clipboard_key(&mut state, &tx, KeyCode::Esc, KeyModifiers::NONE).await;
                    assert!(state.bg_agent_selection.is_none());
                    // 越过粘贴保护窗口，确保阻止发送的是收件人绑定而非时间门。
                    state.paste_end_time =
                        Some(Instant::now() - Duration::from_millis(PASTE_ENTER_GUARD_MS + 1));
                    clipboard_key(&mut state, &tx, KeyCode::Enter, KeyModifiers::NONE).await;
                    assert!(rx.try_recv().is_err(), "不能提交父消息或父 steering");
                    assert!(state.pending_subagent_input.is_none());
                    assert_eq!(state.subagent_input_target.as_deref(), Some("task-a"));
                    assert_eq!(state.prepared_input().unwrap(), expected);
                    assert_eq!(format!("{:?}", state.chat_history), parent_history);
                    assert!(state.pending_user_messages.is_empty());
                    assert!(state.steered_user_messages.is_empty());
                    assert!(state.command_history.is_empty());
                    assert!(state.is_processing && state.is_streaming);
                    assert_eq!(state.active_message_id, Some(77));
                    assert_eq!(state.next_message_id, 1);
                    assert!(!state.is_palette_open());
                }
            }
        }
    }

    #[test]
    fn insert_pastes_preserve_existing_recipient_and_main_image_intent() {
        for existing in [false, true] {
            for kind in ["text", "files", "image"] {
                let mut state = selector_paste_fixture();
                if existing {
                    state.set_input_text("existing draft");
                    state.subagent_input_target = Some("original-task".into());
                    state.enter_teammate_view("task-a");
                }
                match kind {
                    "text" => insert_paste_block_confirmed(&mut state, "/model another".into()),
                    "files" => {
                        insert_file_paste_block(&mut state, vec!["/tmp/attachment.txt".into()])
                    }
                    "image" => insert_image_paste_block(&mut state, "/tmp/image.png".into(), 1, 1),
                    _ => unreachable!(),
                }
                assert!(state.bg_agent_selection.is_none());
                assert_eq!(
                    state.subagent_input_target.as_deref(),
                    existing.then_some("original-task")
                );
                assert_eq!(
                    state.input_intent,
                    if existing || kind != "image" {
                        crate::types::InputIntent::Literal
                    } else {
                        crate::types::InputIntent::CommandEligible
                    }
                );
            }
        }
    }

    #[test]
    fn selector_clipboard_result_does_not_claim_modal_or_parent_approval() {
        for context in ["palette", "input-modal", "approval"] {
            for payload in [
                ClipboardPayload::Text("child clipboard".into()),
                ClipboardPayload::Image("/tmp/image.png".into(), 1, 1),
            ] {
                let mut state = selector_paste_fixture();
                state.enter_teammate_view("task-a");
                ready_clipboard(&mut state, payload);
                match context {
                    "palette" => state.open_palette(crate::ui::state::PaletteMode::Main),
                    "input-modal" => state.enter_input_modal(),
                    "approval" => {
                        state.is_awaiting_confirmation = true;
                        state.pending_tool_call_id = Some("parent-tool".into());
                        state.ensure_permission_modal();
                    }
                    _ => unreachable!(),
                }
                state.pending_confirmation_feedback = "parent feedback".into();
                assert!(clipboard_target(&state).is_none());
                assert!(poll_clipboard_read(&mut state));
                assert!(state.pending_clipboard_read.is_none());
                assert!(state.input.is_empty());
                assert!(state.paste_segments.is_empty());
                assert!(state.subagent_input_target.is_none());
                assert_eq!(
                    state.input_intent,
                    crate::types::InputIntent::CommandEligible
                );
                assert_eq!(state.pending_confirmation_feedback, "parent feedback");
                assert_eq!(collect_modal_input(&state.modal_textarea), "");
                assert!(state.palette_filter.is_empty());
            }
        }
    }

    #[test]
    fn parent_approval_clipboard_keeps_text_target_and_image_prompt_semantics() {
        for payload in [
            ClipboardPayload::Text(" feedback".into()),
            ClipboardPayload::Image("/tmp/image.png".into(), 1, 1),
        ] {
            let mut state = selector_paste_fixture();
            state.is_awaiting_confirmation = true;
            state.pending_tool_call_id = Some("parent-tool".into());
            state.pending_confirmation_feedback = "parent".into();
            state.ensure_permission_modal();
            let is_text = matches!(&payload, ClipboardPayload::Text(_));
            ready_clipboard(&mut state, payload);
            assert!(poll_clipboard_read(&mut state));
            assert!(state.subagent_input_target.is_none());
            assert!(state.viewing_agent_task_id.is_none());
            assert_eq!(state.bg_agent_selection, Some(1));
            assert_eq!(
                state.input_intent,
                crate::types::InputIntent::CommandEligible
            );
            assert_eq!(state.input, if is_text { "" } else { "[Image #0]" });
            assert_eq!(
                state.pending_confirmation_feedback,
                if is_text { "parent feedback" } else { "parent" }
            );
            assert!(state.is_awaiting_confirmation);
        }
    }

    #[test]
    fn empty_selector_paste_does_not_bind_subagent_recipient() {
        for failed in [false, true] {
            let mut state = ChatState::test_fixture();
            state.enter_teammate_view("task-a");
            state.bg_agent_selection = Some(0);
            insert_paste_block(&mut state, String::new());
            assert!(state.subagent_input_target.is_none());
            ready_clipboard(&mut state, ClipboardPayload::Text(" \r\n\t".into()));
            if failed {
                let pending = state.pending_clipboard_read.take().unwrap();
                let (tx, result) = tokio::sync::oneshot::channel();
                assert!(tx.send(Err("clipboard unavailable".into())).is_ok());
                state.pending_clipboard_read = Some(PendingClipboardRead {
                    target: pending.target,
                    result,
                });
            }

            assert!(poll_clipboard_read(&mut state));
            assert!(state.input.is_empty());
            assert!(state.paste_segments.is_empty());
            assert!(state.subagent_input_target.is_none());
            assert_eq!(
                state.input_intent,
                crate::types::InputIntent::CommandEligible
            );
        }
    }

    #[test]
    fn resetting_prompt_discards_pending_clipboard() {
        let mut state = ChatState::test_fixture();
        ready_clipboard(&mut state, ClipboardPayload::Text("old draft".into()));
        reset_main_textarea(&mut state);
        assert!(!poll_clipboard_read(&mut state));
        assert!(!state.paste_in_progress);
        assert!(state.input.is_empty());
    }

    #[test]
    fn pasted_question_text_selects_other_without_touching_prompt() {
        let mut state = ChatState::test_fixture();
        let mut entry = crate::types::ChatEntry::new(
            crate::types::ChatEntryType::ToolConfirmation,
            String::new(),
        );
        entry.confirmation = Some(crate::types::ToolConfirmation {
            tool_name: "AskUserQuestion".into(),
            operation_type: crate::types::ConfirmationType::AskUserQuestion,
            details: crate::types::ConfirmationDetails::AskUserQuestion {
                questions: vec![crate::types::AskUserQuestionItem {
                    question: "Choose".into(),
                    header: None,
                    options: vec![crate::types::AskUserQuestionOption {
                        label: "Default".into(),
                        description: String::new(),
                        preview: None,
                    }],
                    multi_select: false,
                }],
            },
            is_dangerous: false,
            outcome: None,
            outcome_state: Default::default(),
            reason: None,
            presentation: Default::default(),
        });
        let idx = state.chat_history.len();
        state.chat_history.push(entry);
        state.is_awaiting_confirmation = true;
        state.pending_tool_call_id = Some("question-1".into());
        state.pending_confirmation_entry_idx = Some(idx);
        state.pending_confirmation_choice = 0;
        state
            .pending_question_answers
            .push(crate::types::AskUserAnswer {
                question: "Choose".into(),
                selected: vec!["Default".into()],
                text_input: None,
            });

        assert!(paste_confirmation_text(&mut state, "custom\r\nanswer"));
        assert_eq!(state.pending_confirmation_choice, 1);
        assert!(state.pending_question_other_focused);
        assert_eq!(state.pending_other_input, "custom\nanswer");
        assert!(state.pending_question_answers.is_empty());
        assert!(state.input.is_empty());
        state.pending_question_index = 1; // review
        assert!(paste_confirmation_text(&mut state, "not a question"));
        assert_eq!(state.pending_other_input, "custom\nanswer");
        assert!(state.input.is_empty());
    }

    #[test]
    fn clipboard_image_files_are_unique_and_resized() {
        let dir = tempfile::tempdir().unwrap();
        let image = image::DynamicImage::new_rgba8(2400, 1200);
        let (first, width, height) = save_pasted_image_in(image.clone(), dir.path()).unwrap();
        let (second, _, _) = save_pasted_image_in(image, dir.path()).unwrap();
        assert_ne!(first, second);
        assert_eq!((width, height), (2000, 1000));
        let decoded = image::open(first).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (width, height));
        assert!(fs::metadata(second).unwrap().len() <= IMAGE_MAX_SIZE_BYTES);
    }

    #[test]
    fn wsl_powershell_falls_back_when_windows_path_is_not_inherited() {
        let dir = tempfile::tempdir().unwrap();
        let linux_bin = dir.path().join("bin");
        fs::create_dir(&linux_bin).unwrap();
        let system_path = dir.path().join("powershell.exe");
        fs::write(&system_path, b"").unwrap();
        let search_path = std::env::join_paths([&linux_bin]).unwrap();

        assert_eq!(
            resolve_wsl_powershell(Some(&search_path), &system_path),
            Some(system_path.clone())
        );
        assert_eq!(
            resolve_wsl_powershell(None, &system_path),
            Some(system_path)
        );
    }

    #[test]
    fn wsl_powershell_prefers_path_and_handles_missing_installation() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let preferred = bin.join("powershell.exe");
        fs::write(&preferred, b"").unwrap();
        let system_path = dir.path().join("missing.exe");
        let search_path = std::env::join_paths([&bin]).unwrap();

        assert_eq!(
            resolve_wsl_powershell(Some(&search_path), &system_path),
            Some(preferred)
        );
        assert_eq!(resolve_wsl_powershell(None, &system_path), None);
    }

    #[test]
    fn windows_clipboard_path_uses_actual_drive() {
        assert_eq!(
            windows_clipboard_path(r"D:\Temp\starcode_clip_example.png"),
            Some(std::path::PathBuf::from(
                "/mnt/d/Temp/starcode_clip_example.png"
            ))
        );
        assert!(windows_clipboard_path(r"D:\Temp\other.png").is_none());
        assert!(windows_clipboard_path("/tmp/starcode_clip_example.png").is_none());
    }
}

/// 检测文本是否全部为已存在的绝对路径，是则返回路径列表
pub(crate) fn detect_file_paths(text: &str) -> Option<Vec<String>> {
    let non_empty: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.is_empty() || non_empty.len() > 20 {
        return None;
    }
    let valid: Vec<String> = non_empty
        .iter()
        .filter_map(|line| {
            let t = line.trim();
            let p = std::path::Path::new(t);
            if p.is_absolute() && p.exists() {
                Some(t.to_string())
            } else {
                None
            }
        })
        .collect();
    if valid.len() == non_empty.len() {
        Some(valid)
    } else {
        None
    }
}

/// 撤回或重试时直接恢复已保存的图片内容，不依赖原临时文件。
pub(crate) fn restore_image_attachments(
    state: &mut ChatState,
    images: Vec<crate::types::ImageAttachment>,
) {
    if images.is_empty() {
        return;
    }
    let intent = state.input_intent;
    let existing_segments = std::mem::take(&mut state.paste_segments);
    let mut text = state.textarea.lines().join("\n");
    let offset = existing_segments.len();
    let mut segments = existing_segments;
    for (index, image) in images.into_iter().enumerate() {
        let id = offset + index;
        let reference = crate::ui::state::format_image_paste_ref(id);
        if let Some(marker) = text.find("[Image]") {
            text.replace_range(marker..marker + "[Image]".len(), &reference);
        } else {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&reference);
        }
        segments.push(crate::ui::state::PasteSegment {
            id,
            content: "[Image]".to_string(),
            line_count: 1,
            kind: crate::ui::state::PasteKind::AttachedImage(image),
        });
    }
    state.set_input_text(&text);
    state.input_intent = intent;
    state.paste_segments = segments;
    sync_input_from_textarea(state);
}

/// 在实际插入正文时固定草稿收件人，供异步剪贴板与括号粘贴共用。
fn bind_pasted_prompt_target(state: &mut ChatState) {
    if !matches!(
        clipboard_target(state),
        Some(crate::ui::state::ClipboardTarget::Prompt { .. })
    ) {
        // 显式弹窗或父审批拥有目标时，不因背后仍显示子代理而改绑草稿。
        return;
    }
    if state.subagent_input_target.is_none() {
        // 选择器的焦点行只是导航位置；收件人来自正在查看的详情，而非 selection。
        state.subagent_input_target = state.viewing_agent_task_id.clone();
    }
    if state.subagent_input_target.is_some() {
        state.input_intent = crate::types::InputIntent::Literal;
    }
    // 粘贴正文与开始打字一样，结束选择器导航；下一次 Enter 属于输入框。
    state.bg_agent_selection = None;
}

/// 创建图片粘贴块（始终创建，无行数限制）
pub(crate) fn insert_image_paste_block(
    state: &mut ChatState,
    path: String,
    width: u32,
    height: u32,
) {
    bind_pasted_prompt_target(state);
    let content = format!("![Image]({})", path);
    let id = state.paste_segments.len();
    let placeholder = crate::ui::state::format_image_paste_ref(id);
    state.paste_segments.push(crate::ui::state::PasteSegment {
        id,
        content,
        line_count: 1,
        kind: crate::ui::state::PasteKind::Image {
            path: path.clone(),
            width,
            height,
        },
    });
    state.textarea.insert_str(&placeholder);
    state.push_toast(
        &format!(
            "{} · {}×{}",
            crate::core::i18n::t1("paste.image"),
            width,
            height
        ),
        crate::ui::state::ToastKind::Info,
    );
}

/// 只检查插入点（或选区起点）之前的内容，不能让粘贴替换前缀后获得执行资格。
fn update_text_paste_intent(state: &mut ChatState) {
    let (row, col) = state
        .textarea
        .selection_range()
        .map(|(start, _)| start)
        .unwrap_or_else(|| state.textarea.cursor());
    let lines = state.textarea.lines();
    let mut prefix = lines[..row].join("\n");
    if row > 0 {
        prefix.push('\n');
    }
    prefix.extend(lines[row].chars().take(col));
    state.input_intent = state.input_intent.after_text_paste(&prefix);
}

/// 创建文件路径粘贴块
pub(crate) fn insert_file_paste_block(state: &mut ChatState, paths: Vec<String>) {
    if !paths.is_empty() {
        bind_pasted_prompt_target(state);
    }
    update_text_paste_intent(state);
    let content = paths.join("\n");
    let id = state.paste_segments.len();
    let placeholder = crate::ui::state::format_files_paste_ref(id);
    let names: Vec<String> = paths
        .iter()
        .map(|p| {
            std::path::Path::new(p)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(p.as_str())
                .to_string()
        })
        .collect();
    let count = paths.len();
    state.paste_segments.push(crate::ui::state::PasteSegment {
        id,
        content,
        line_count: count,
        kind: crate::ui::state::PasteKind::Files(paths),
    });
    state.textarea.insert_str(&placeholder);
    state.current_status_line = Some(format!(
        "{} {} {}",
        crate::core::i18n::t1("paste.files"),
        count,
        crate::core::i18n::t1("paste.file_paths")
    ));
    let _ = names;
}

pub(super) const PASTE_ENTER_GUARD_MS: u64 = 350;
pub(super) const RAPID_PASTE_KEY_INTERVAL_MS: u64 = 60;
/// Character count threshold — long single-line pastes also become paste blocks
/// (matching Claude Code's PASTE_THRESHOLD = 800 with margin)
pub(crate) const PASTE_CHAR_THRESHOLD: usize = 1000;

pub(super) fn reset_main_textarea(state: &mut ChatState) {
    // 清空或提交草稿后，旧剪贴板结果不能重新填回输入框。
    if state
        .pending_clipboard_read
        .as_ref()
        .is_some_and(|pending| {
            matches!(
                &pending.target,
                crate::ui::state::ClipboardTarget::Prompt { .. }
            )
        })
    {
        state.pending_clipboard_read = None;
        state.paste_in_progress = false;
        state.paste_end_time = None;
    }
    state.input_intent = crate::types::InputIntent::CommandEligible;
    state.textarea = TextArea::default();
    state.textarea.set_placeholder_text("Type a message...");
    state
        .textarea
        .set_cursor_line_style(ratatui::style::Style::default());
    state
        .textarea
        .set_cursor_render_mode(tui_textarea::CursorRenderMode::Hidden);
    state
        .textarea
        .set_wrap_mode(tui_textarea::WrapMode::WordOrGlyph);
    state.input.clear();
    state.input_line_count = 0;
    state.input_folded = false;
    state.paste_segments.clear();
}

pub(crate) fn sync_input_from_textarea(state: &mut ChatState) {
    state.input_line_count = state.textarea.lines().len();
    state.input = state.textarea.lines().join("\n");
    if state.input.is_empty() && state.input_intent == crate::types::InputIntent::Literal {
        // 完整删除正文时清掉 textarea 的 undo 历史，不能撤销后恢复为可执行命令。
        // 粘贴段本身仍保留：删除占位符只是取消本次引用，已有测试和后续粘贴
        // 逻辑需要它继续作为不可见的段记录存在。
        let segments = std::mem::take(&mut state.paste_segments);
        reset_main_textarea(state);
        state.paste_segments = segments;
    }
    if state.input_line_count < crate::ui::state::INPUT_FOLD_MIN_LINES {
        state.input_folded = false;
    }
    // Auto-save draft
    state.save_draft();
}

pub(crate) fn collect_modal_input(textarea: &TextArea<'_>) -> String {
    textarea.lines().join("\n")
}

pub(super) fn normalize_modal_api_key(value: &str) -> String {
    value.chars().filter(|c| !c.is_whitespace()).collect()
}

pub(super) fn normalize_modal_base_url(value: &str) -> String {
    value.chars().filter(|c| !c.is_whitespace()).collect()
}

pub(crate) fn maybe_auto_fold_input(state: &mut ChatState) {
    state.input_line_count = state.textarea.lines().len();
    if state.paste_segments.is_empty()
        && state.input_line_count >= crate::ui::state::INPUT_FOLD_MIN_LINES
    {
        state.input_folded = true;
    }
}

pub(crate) fn insert_paste_block(state: &mut ChatState, text: String) {
    let normalized = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace("\u{2028}", "\n")
        .replace("\u{2029}", "\n");
    let line_count = normalized.lines().count();

    if !normalized.is_empty() {
        bind_pasted_prompt_target(state);
        update_text_paste_intent(state);
    }
    let is_large = line_count >= crate::ui::state::INPUT_FOLD_MIN_LINES
        || normalized.len() >= PASTE_CHAR_THRESHOLD;
    if is_large {
        let id = state.paste_segments.len();
        state.paste_segments.push(crate::ui::state::PasteSegment {
            id,
            content: normalized.clone(),
            line_count,
            kind: crate::ui::state::PasteKind::Text,
        });
        let placeholder = crate::ui::state::format_text_paste_ref(id, line_count);
        state.textarea.insert_str(&placeholder);
        state.current_status_line = Some(format!(
            "{} #{}: {} {}",
            crate::core::i18n::t1("paste.block"),
            id + 1,
            line_count,
            crate::core::i18n::t1("paste.lines_with_hint")
        ));
    } else {
        state.textarea.insert_str(&normalized);
    }
}

/// 兼容旧确认状态；所有粘贴共用免确认的插入路径。
pub(crate) fn insert_paste_block_confirmed(state: &mut ChatState, text: String) {
    insert_paste_block(state, text);
}

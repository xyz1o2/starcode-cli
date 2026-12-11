//! 按键注册表 —— 全局绑定���**唯一定义处**。
//!
//! # 为什么要有这张表
//!
//! 在此之前，全局按键散落在 `input.rs` 的 25 层 `if` 阶梯里，每处写成
//! `if key.modifiers.contains(CONTROL) && matches!(key.code, Char('x'))`，
//! 而帮助弹窗 (`help_popup.rs`) 是**手抄**的第二份清单。两份清单已经漂移出
//! 多处不一致（Tab 被帮助说成「补全」、实际是「折叠工具」；`Ctrl+Shift+F` /
//! `Ctrl+Shift+P` / `Ctrl+R` 根本没列）。
//!
//! 现在：绑定只有 [`GlobalBinding`] 一处定义，帮助文案与「哪些键在 modal 里
//! 仍然生效」都由它生成，杜绝第三份副本。
//!
//! 键位分工上刻意区分两个搜索：[`GlobalBinding::GlobalSearch`]（`Ctrl+Shift+F`）
//! 搜仓库里的文件，[`GlobalBinding::SearchChat`]（`Ctrl+F`）搜已经发生的对话。
//! 长会话里"刚才那条命令是什么"只有后者能回答，两者不能共用一个键。
//!
//! # 与 modal 层的关系
//!
//! 各 modal handler 的 `match key.code` **不看修饰键**，`Ctrl+C` 会被当成
//! `Char('c')` 打进过滤框。`modal_input::is_global_key` 据此把全局键从 modal 层
//! 放行 —— 那份白名单同样由本表生成（[`binding_for`]），保证两处不会各写一套。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// 全局绑定。**每个键只应在此出现一次**；新增绑定请连同帮助文案一起加。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalBinding {
    /// Ctrl+P — 开关命令面板
    TogglePalette,
    /// Ctrl+O — 切换 transcript / 详细输出
    ToggleTranscript,
    /// Ctrl+T — 切换任务面板
    ToggleTasks,
    /// Ctrl+Shift+F — 全局搜索（搜仓库文件）
    GlobalSearch,
    /// Ctrl+F — 对话内搜索（搜已发生的对话，与上面那个不是一回事）
    SearchChat,
    /// Ctrl+Shift+P — 快速打开文件
    QuickOpen,
    /// Ctrl+R — 历史搜索
    HistorySearch,
    /// Ctrl+S — 暂存、恢复或交换输入草稿
    StashPrompt,
    /// Ctrl+G — 将保留的子代理草稿转交主会话（不发送）
    DraftToMain,
    /// Ctrl+C — 复制选区 / 中断生成 / 连按两次退出
    CopyOrInterrupt,
    /// Ctrl+D — 退出
    Exit,
    /// Ctrl+L — 清屏
    ClearScreen,
    /// Ctrl+V — 粘贴
    Paste,
    /// Alt+Shift+Backspace — 撤回最近尚未消费的补充消息
    WithdrawMessage,
    /// F1 — 帮助
    ToggleHelp,
    /// Shift+Tab — 循环切换权限模式
    TogglePlanMode,
    /// Alt+P — 折叠/展开长输入
    FoldInput,
    /// Alt+T — 循环思考深度
    CycleThinking,
    /// Alt+Shift+T — 切换主题
    CycleTheme,
}

impl GlobalBinding {
    /// 帮助弹窗里展示的键名。
    pub fn label(&self) -> &'static str {
        match self {
            Self::TogglePalette => "Ctrl+P",
            Self::ToggleTranscript => "Ctrl+O",
            Self::ToggleTasks => "Ctrl+T",
            Self::GlobalSearch => "Ctrl+Shift+F",
            Self::SearchChat => "Ctrl+F",
            Self::QuickOpen => "Ctrl+Shift+P",
            Self::HistorySearch => "Ctrl+R",
            Self::StashPrompt => "Ctrl+S",
            Self::DraftToMain => "Ctrl+G",
            Self::CopyOrInterrupt => "Ctrl+C",
            Self::Exit => "Ctrl+D",
            Self::ClearScreen => "Ctrl+L",
            Self::Paste => "Ctrl+V / Ctrl+Alt+V",
            Self::WithdrawMessage => "Alt+Shift+Backspace",
            Self::ToggleHelp => "F1",
            Self::TogglePlanMode => "Shift+Tab",
            Self::FoldInput => "Alt+P",
            Self::CycleThinking => "Alt+T",
            Self::CycleTheme => "Alt+Shift+T",
        }
    }
}

/// 带帮助文案的注册表条目。
pub struct BindingDoc {
    pub binding: GlobalBinding,
    /// 帮助文案在 i18n 词典里的 key，由 `i18n::t1` 在渲染时填充。
    pub key: &'static str,
}

/// 帮助弹窗「控制」一节的内容，**由注册表生成**。
///
/// 新增全局绑定只需在 [`GLOBAL_BINDINGS`] 里加一行，帮助弹窗自动跟上。
pub const GLOBAL_BINDINGS: &[BindingDoc] = &[
    BindingDoc {
        binding: GlobalBinding::TogglePalette,
        key: "ui.help.key.toggle_palette",
    },
    BindingDoc {
        binding: GlobalBinding::ToggleTasks,
        key: "ui.help.key.toggle_tasks",
    },
    BindingDoc {
        binding: GlobalBinding::ToggleTranscript,
        key: "ui.help.key.toggle_transcript",
    },
    BindingDoc {
        binding: GlobalBinding::GlobalSearch,
        key: "ui.help.key.global_search",
    },
    BindingDoc {
        binding: GlobalBinding::SearchChat,
        key: "ui.help.key.search_chat",
    },
    BindingDoc {
        binding: GlobalBinding::QuickOpen,
        key: "ui.help.key.quick_open",
    },
    BindingDoc {
        binding: GlobalBinding::HistorySearch,
        key: "ui.help.key.history_search",
    },
    BindingDoc {
        binding: GlobalBinding::StashPrompt,
        key: "ui.help.key.stash_prompt",
    },
    BindingDoc {
        binding: GlobalBinding::DraftToMain,
        key: "ui.help.key.draft_to_main",
    },
    BindingDoc {
        binding: GlobalBinding::CopyOrInterrupt,
        key: "ui.help.key.copy_or_interrupt",
    },
    BindingDoc {
        binding: GlobalBinding::ClearScreen,
        key: "ui.help.key.clear_screen",
    },
    BindingDoc {
        binding: GlobalBinding::Paste,
        key: "ui.help.key.paste",
    },
    BindingDoc {
        binding: GlobalBinding::WithdrawMessage,
        key: "ui.help.key.withdraw_message",
    },
    BindingDoc {
        binding: GlobalBinding::ToggleHelp,
        key: "ui.help.key.toggle_help",
    },
    BindingDoc {
        binding: GlobalBinding::Exit,
        key: "ui.help.key.exit",
    },
    BindingDoc {
        binding: GlobalBinding::TogglePlanMode,
        key: "ui.help.key.toggle_plan_mode",
    },
    BindingDoc {
        binding: GlobalBinding::FoldInput,
        key: "ui.help.key.fold_input",
    },
    BindingDoc {
        binding: GlobalBinding::CycleThinking,
        key: "ui.help.key.cycle_thinking",
    },
    BindingDoc {
        binding: GlobalBinding::CycleTheme,
        key: "ui.help.key.cycle_theme",
    },
];

/// 把一个按键事件映射到全局绑定。
///
/// `None` 表示该键不是全局绑定，交给当前 modal / 输入框处理。
pub fn binding_for(key: &KeyEvent) -> Option<GlobalBinding> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    if ctrl && alt {
        // 部分终端截获 Ctrl+V；备用组合键仍走同一粘贴处理路径。
        return match key.code {
            KeyCode::Char('v') | KeyCode::Char('V') => Some(GlobalBinding::Paste),
            _ => None,
        };
    }

    if ctrl {
        let b = match key.code {
            KeyCode::Char('p') if !shift => GlobalBinding::TogglePalette,
            KeyCode::Char('o') => GlobalBinding::ToggleTranscript,
            KeyCode::Char('t') => GlobalBinding::ToggleTasks,
            KeyCode::Char('f') if shift => GlobalBinding::GlobalSearch,
            KeyCode::Char('f') => GlobalBinding::SearchChat,
            KeyCode::Char('p') if shift => GlobalBinding::QuickOpen,
            KeyCode::Char('r') => GlobalBinding::HistorySearch,
            KeyCode::Char('s') if !shift => GlobalBinding::StashPrompt,
            KeyCode::Char('g') if !shift => GlobalBinding::DraftToMain,
            KeyCode::Char('c') => GlobalBinding::CopyOrInterrupt,
            KeyCode::Char('d') => GlobalBinding::Exit,
            KeyCode::Char('l') => GlobalBinding::ClearScreen,
            KeyCode::Char('v') => GlobalBinding::Paste,
            _ => return None,
        };
        return Some(b);
    }

    if alt {
        return match key.code {
            KeyCode::Backspace if shift => Some(GlobalBinding::WithdrawMessage),
            KeyCode::Char('p') | KeyCode::Char('P') => Some(GlobalBinding::FoldInput),
            // Alt+T 循环思考深度；Alt+Shift+T 切主题。两者共用 Alt+T 前缀，
            // 用 shift 位区分（此前是靠 `ch.is_uppercase()` 判断字符大小写，
            // 对非字母键和部分终端的 shift 映射并不可靠）。
            KeyCode::Char('t') | KeyCode::Char('T') => Some(if shift {
                GlobalBinding::CycleTheme
            } else {
                GlobalBinding::CycleThinking
            }),
            _ => None,
        };
    }

    match key.code {
        KeyCode::F(1) => Some(GlobalBinding::ToggleHelp),
        KeyCode::BackTab => Some(GlobalBinding::TogglePlanMode),
        _ => None,
    }
}

/// 在 modal 打开时仍然必须生效的全局键。
///
/// modal handler 的 `match key.code` 不看修饰键，也没有「按下的键已被消费」
/// 的概念，任何没显式匹配的键都会被它当成输入字符或直接丢弃。这里由注册表
/// 推导出一张放行名单 —— 与 [`binding_for`] 同源，不会再各写一套而漂移。
///
/// 刻意**不含** `Esc` / `↑` / `↓` / `Enter`：那是 modal 自己的语义。
///
/// [`state/modal.rs`](crate::ui::state::modal) 里那些只读展示型对话框
/// （UsageStats / Export / CompressionStatus / ContextViz）也会放行这批键，
/// 它们内部没有任何交互，放行无副作用。
pub fn is_global_key(key: &KeyEvent) -> bool {
    binding_for(key).is_some()
}

// ───────────────────────── 建议浮层的动作 ─────────────────────────

/// 建议浮层（provider / session 菜单、命令与 @ 补全）的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiAction {
    SelectPrev,
    SelectNext,
    AcceptSuggestion,
    AcceptCompletion,
}

/// 建议浮层的按键映射。
///
/// 与全局注册表是两回事：这些键只在建议浮层可见时才有意义。
pub fn map_key(state: &crate::ui::state::ChatState, key: &KeyEvent) -> Option<UiAction> {
    let overlay = state.show_provider_menu
        || state.show_session_menu
        || state.show_mention_hints
        || state.mention_search.is_pending()
        || state.show_command_hints;
    match key.code {
        KeyCode::Up if overlay => Some(UiAction::SelectPrev),
        KeyCode::Down if overlay => Some(UiAction::SelectNext),
        // Shift+Enter 留给输入框换行：浮层开着时它也不能被「采纳建议」吃掉，
        // 否则「想换行却发出了消息」。不带 SHIFT 的 Enter 行为不变。
        KeyCode::Enter if overlay && !key.modifiers.contains(KeyModifiers::SHIFT) => {
            Some(UiAction::AcceptSuggestion)
        }
        KeyCode::Tab | KeyCode::Char('\t')
            if state.show_mention_hints
                || state.mention_search.is_pending()
                || state.show_command_hints =>
        {
            Some(UiAction::AcceptCompletion)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn plain_char_is_not_a_global_binding() {
        assert_eq!(
            binding_for(&key(KeyCode::Char('a'), KeyModifiers::NONE)),
            None
        );
    }

    #[test]
    fn shift_enter_never_accepts_a_suggestion() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.show_command_hints = true;
        state.command_hints = vec!["/help - Show help".into()];

        // 浮层开着：普通 Enter 仍然采纳建议。
        assert_eq!(
            map_key(&state, &key(KeyCode::Enter, KeyModifiers::NONE)),
            Some(UiAction::AcceptSuggestion)
        );
        // Shift+Enter 留给输入框换行，不能被「采纳建议」吃掉 —— 否则想换行却发了消息。
        assert_eq!(
            map_key(&state, &key(KeyCode::Enter, KeyModifiers::SHIFT)),
            None
        );
        // 没有浮层时两者都不属于浮层键。
        state.show_command_hints = false;
        state.command_hints.clear();
        assert_eq!(
            map_key(&state, &key(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
        assert_eq!(
            map_key(&state, &key(KeyCode::Enter, KeyModifiers::SHIFT)),
            None
        );
    }

    #[test]
    fn ctrl_s_stash_does_not_claim_shift_or_alt_variants() {
        assert_eq!(
            binding_for(&key(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            Some(GlobalBinding::StashPrompt)
        );
        for modifiers in [
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            KeyModifiers::NONE,
        ] {
            assert_ne!(
                binding_for(&key(KeyCode::Char('s'), modifiers)),
                Some(GlobalBinding::StashPrompt)
            );
        }
    }

    #[test]
    fn ctrl_f_and_ctrl_shift_f_are_distinct() {
        assert_eq!(
            binding_for(&key(
                KeyCode::Char('f'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            Some(GlobalBinding::GlobalSearch)
        );
        // Ctrl+F 搜对话，Ctrl+Shift+F 搜仓库文件 —— 两个不同的东西，不能共用一个键
        assert_eq!(
            binding_for(&key(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            Some(GlobalBinding::SearchChat)
        );
    }

    #[test]
    fn ctrl_p_and_ctrl_shift_p_are_distinct() {
        assert_eq!(
            binding_for(&key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            Some(GlobalBinding::TogglePalette)
        );
        assert_eq!(
            binding_for(&key(
                KeyCode::Char('p'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            Some(GlobalBinding::QuickOpen)
        );
    }

    #[test]
    fn alt_t_splits_by_shift_not_by_char_case() {
        assert_eq!(
            binding_for(&key(KeyCode::Char('t'), KeyModifiers::ALT)),
            Some(GlobalBinding::CycleThinking)
        );
        assert_eq!(
            binding_for(&key(KeyCode::Char('T'), KeyModifiers::ALT)),
            Some(GlobalBinding::CycleThinking),
            "大写 T 不应被当成切主题"
        );
        assert_eq!(
            binding_for(&key(
                KeyCode::Char('t'),
                KeyModifiers::ALT | KeyModifiers::SHIFT
            )),
            Some(GlobalBinding::CycleTheme)
        );
    }

    #[test]
    fn modal_navigation_keys_are_not_global() {
        // Esc / 方向键 / Enter 必须留给 modal 自己
        for code in [
            KeyCode::Esc,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Tab,
            KeyCode::Backspace,
        ] {
            assert_eq!(
                binding_for(&key(code, KeyModifiers::NONE)),
                None,
                "{code:?} 不该是全局键"
            );
        }
    }

    #[test]
    fn clipboard_paste_has_a_terminal_fallback_binding() {
        for code in [KeyCode::Char('v'), KeyCode::Char('V')] {
            assert_eq!(
                binding_for(&key(code, KeyModifiers::CONTROL | KeyModifiers::ALT)),
                Some(GlobalBinding::Paste)
            );
        }
        assert_eq!(
            binding_for(&key(
                KeyCode::Char('x'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )),
            None
        );
    }

    #[test]
    fn withdrawal_does_not_override_alt_backspace_word_deletion() {
        assert_eq!(
            binding_for(&key(KeyCode::Backspace, KeyModifiers::ALT)),
            None
        );
        assert_eq!(
            binding_for(&key(
                KeyCode::Backspace,
                KeyModifiers::ALT | KeyModifiers::SHIFT
            )),
            Some(GlobalBinding::WithdrawMessage)
        );
    }

    #[test]
    fn registry_labels_are_unique() {
        let mut labels: Vec<&str> = GLOBAL_BINDINGS.iter().map(|b| b.binding.label()).collect();
        labels.sort_unstable();
        let before = labels.len();
        labels.dedup();
        assert_eq!(before, labels.len(), "绑定键名重复");
    }

    #[test]
    fn registry_covers_every_documented_binding() {
        // 帮助文案必须覆盖全部已定义绑定，否则又会出现「有键没文档」的漂移
        let mut in_registry: Vec<GlobalBinding> =
            GLOBAL_BINDINGS.iter().map(|b| b.binding).collect();
        in_registry.sort_by_key(|b| b.label());
        let mut declared = vec![
            GlobalBinding::TogglePalette,
            GlobalBinding::ToggleTranscript,
            GlobalBinding::ToggleTasks,
            GlobalBinding::GlobalSearch,
            GlobalBinding::SearchChat,
            GlobalBinding::QuickOpen,
            GlobalBinding::HistorySearch,
            GlobalBinding::StashPrompt,
            GlobalBinding::DraftToMain,
            GlobalBinding::CopyOrInterrupt,
            GlobalBinding::Exit,
            GlobalBinding::ClearScreen,
            GlobalBinding::Paste,
            GlobalBinding::WithdrawMessage,
            GlobalBinding::ToggleHelp,
            GlobalBinding::TogglePlanMode,
            GlobalBinding::FoldInput,
            GlobalBinding::CycleThinking,
            GlobalBinding::CycleTheme,
        ];
        declared.sort_by_key(|b| b.label());
        assert_eq!(in_registry, declared);
    }
}

//! 按键注册表、chord（`Ctrl+X` 前缀）与用户 keymap 覆盖 —— 全局快捷键的**唯一真相源**。
//!
//! # 架构与线程模型
//!
//! - 静态注册表 [`GLOBAL_BINDINGS`] 定义每个 [`GlobalBinding`] 的 action id、默认键序列
//!   和帮助文案 key。默认绑定里同时包含单键（如 `Ctrl+P`）和 `Ctrl+X` 前缀序列
//!   （如 `Ctrl+X P`），后者用来绕开 VS Code / 多路复用器对 `Ctrl+P` 的截获。
//! - 进程级有效快照 [`RUNTIME_KEYMAP`]（`OnceLock<RwLock<Arc<KeymapRuntime>>>`）在 UI
//!   事件循环启动时、文件 mtime 变化时、以及 `/keybindings check` 时重建。UI 只在
//!   单一线程处理键盘，读写锁不会跨 `.await` 持有；`binding_for` 等薄封装读取当前快照，
//!   而测试与纯逻辑使用 [`binding_for_in`] 显式传入快照，避免并行测试相互污染。
//! - chord 进行中的状态（[`PendingChord`]）挂在 `ChatState` 上（TEA 单一状态所有权），
//!   超时清理由事件处理与 UI tick 推进，绝不在 `render_*` 中修改。
//!
//! # 覆盖语义与错误处理
//!
//! 用户配置写入 `~/.star/settings.json` / `.star/settings.local.json` 的 `"keymap"`
//! 或 `~/.star/keybindings.json`（后者支持 `{ "bindings": { ... } }` 或直接 map）。
//! 高优先级层**按 action id 整体替换**该动作的完整绑定集合；`null` / `"none"` / `""`
//! / `[]` 表示彻底解绑该动作（解绑后 `Ctrl+P` 等键落回输入框/列表本地行为）。
//! 非法键位（如裸可打印字符、`Ctrl+C`、`Ctrl+D`、`Ctrl+M`、`Ctrl+I`）拒绝并保留该动作
//! 上一层有效值，同时记录 warning 供 `/keybindings` 与 `/doctor` 展示。配置解析错误
//! 只记录日志与 warning，不 panic。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

/// chord 前缀（默认 `Ctrl+X`）的等待超时。
pub const CHORD_TIMEOUT: Duration = Duration::from_millis(1000);
/// 用户 keymap 默认前缀字符串（可在用户配置里用完整 chord 表达，但默认只支持此前缀）。
pub const LEADER_KEY_SPEC: &str = "ctrl+x";

/// 全局绑定。**每个动作只应在此出现一次**；新增绑定请连同帮助文案一起加。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GlobalBinding {
    /// Ctrl+P / Ctrl+X P — 开关命令面板
    TogglePalette,
    /// Ctrl+O / Ctrl+X Ctrl+O — 切换 transcript / 详细输出
    ToggleTranscript,
    /// Ctrl+T / Ctrl+X T — 切换任务面板
    ToggleTasks,
    /// Ctrl+Shift+F / Ctrl+X F — 全局搜索（搜仓库文件）
    GlobalSearch,
    /// Ctrl+F / Ctrl+X Shift+F — 对话内搜索（搜已发生的对话）
    SearchChat,
    /// Ctrl+Shift+P / Ctrl+X Shift+P / Ctrl+X O — 快速打开文件
    QuickOpen,
    /// Ctrl+R / Ctrl+X R — 历史搜索
    HistorySearch,
    /// Ctrl+S / Ctrl+X S — 暂存、恢复或交换输入草稿
    StashPrompt,
    /// Ctrl+G / Ctrl+X G — 将保留的子代理草稿转交主会话（不发送）
    DraftToMain,
    /// Ctrl+C — 复制选区 / 中断生成 / 连按两次退出
    CopyOrInterrupt,
    /// Ctrl+D — 退出
    Exit,
    /// Ctrl+L / Ctrl+X L — 清屏
    ClearScreen,
    /// Ctrl+V / Ctrl+Alt+V — 粘贴
    Paste,
    /// Alt+Shift+Backspace — 撤回最近尚未消费的补充消息
    WithdrawMessage,
    /// F1 / Ctrl+X H — 帮助
    ToggleHelp,
    /// Shift+Tab — 循环切换权限模式
    TogglePlanMode,
    /// Alt+P / Ctrl+X Z — 折叠/展开长输入
    FoldInput,
    /// Alt+T — 循环思考深度
    CycleThinking,
    /// Alt+Shift+T — 切换主题
    CycleTheme,
}

impl GlobalBinding {
    /// 帮助弹窗里的默认键名（不含用户覆盖，用户有效键名请用 [`KeymapRuntime::display_label`]）。
    pub fn label(&self) -> &'static str {
        self.default_direct_label()
    }

    fn default_direct_label(&self) -> &'static str {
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

    /// 配置文件与 `/keybindings` 中使用的稳定 action id。
    pub fn action_id(&self) -> &'static str {
        match self {
            Self::TogglePalette => "app:palette",
            Self::QuickOpen => "app:quickOpen",
            Self::ToggleTranscript => "app:transcript",
            Self::ToggleTasks => "app:tasks",
            Self::GlobalSearch => "app:globalSearch",
            Self::SearchChat => "app:chatSearch",
            Self::HistorySearch => "app:historySearch",
            Self::StashPrompt => "app:stash",
            Self::DraftToMain => "app:draftToMain",
            Self::CopyOrInterrupt => "app:interrupt",
            Self::Exit => "app:exit",
            Self::ClearScreen => "app:clearScreen",
            Self::Paste => "app:paste",
            Self::WithdrawMessage => "app:withdraw",
            Self::ToggleHelp => "app:help",
            Self::TogglePlanMode => "app:cycleMode",
            Self::FoldInput => "app:foldInput",
            Self::CycleThinking => "app:thinking",
            Self::CycleTheme => "app:theme",
        }
    }

    pub fn from_action_id(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        ALL_BINDINGS
            .iter()
            .copied()
            .find(|b| b.action_id().to_ascii_lowercase() == normalized)
    }

    fn default_chords(&self) -> Vec<Vec<KeyStroke>> {
        // 用内部解析（常量字符串保证合法）。
        let specs: &[&str] = match self {
            Self::TogglePalette => &["ctrl+x p", "ctrl+x ctrl+p"],
            Self::ToggleTranscript => &["ctrl+x ctrl+o"],
            Self::ToggleTasks => &["ctrl+x t"],
            Self::GlobalSearch => &["ctrl+x f"],
            Self::SearchChat => &["ctrl+x shift+f"],
            Self::QuickOpen => &["ctrl+x shift+p", "ctrl+x o"],
            Self::HistorySearch => &["ctrl+x r"],
            Self::StashPrompt => &["ctrl+x s"],
            Self::DraftToMain => &["ctrl+x g"],
            Self::ClearScreen => &["ctrl+x l"],
            Self::ToggleHelp => &["ctrl+x h", "ctrl+x ?"],
            Self::FoldInput => &["ctrl+x z"],
            _ => &[],
        };
        specs
            .iter()
            .filter_map(|s| parse_chord_spec(s).ok())
            .collect()
    }

    fn default_direct_strokes(&self) -> Vec<Vec<KeyStroke>> {
        match self {
            Self::TogglePalette => vec![stroke_seq("ctrl+p")],
            Self::ToggleTranscript => vec![stroke_seq("ctrl+o")],
            Self::ToggleTasks => vec![stroke_seq("ctrl+t")],
            Self::GlobalSearch => vec![stroke_seq("ctrl+shift+f")],
            Self::SearchChat => vec![stroke_seq("ctrl+f")],
            Self::QuickOpen => vec![stroke_seq("ctrl+shift+p")],
            Self::HistorySearch => vec![stroke_seq("ctrl+r")],
            Self::StashPrompt => vec![stroke_seq("ctrl+s")],
            Self::DraftToMain => vec![stroke_seq("ctrl+g")],
            Self::CopyOrInterrupt => vec![stroke_seq("ctrl+c")],
            Self::Exit => vec![stroke_seq("ctrl+d")],
            Self::ClearScreen => vec![stroke_seq("ctrl+l")],
            Self::Paste => vec![stroke_seq("ctrl+v"), stroke_seq("ctrl+alt+v")],
            Self::WithdrawMessage => vec![stroke_seq("alt+shift+backspace")],
            Self::ToggleHelp => vec![stroke_seq("f1")],
            Self::TogglePlanMode => vec![stroke_seq("shift+tab")],
            Self::FoldInput => vec![stroke_seq("alt+p")],
            Self::CycleThinking => vec![stroke_seq("alt+t")],
            Self::CycleTheme => vec![stroke_seq("alt+shift+t")],
        }
    }

    pub fn default_bindings(&self) -> Vec<Vec<KeyStroke>> {
        let mut v = self.default_direct_strokes();
        v.extend(self.default_chords());
        v
    }
}

pub const ALL_BINDINGS: &[GlobalBinding] = &[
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

/// 带帮助文案的注册表条目。
pub struct BindingDoc {
    pub binding: GlobalBinding,
    /// 帮助文案在 i18n 词典里的 key，由 `i18n::t1` 在渲染时填充。
    pub key: &'static str,
}

/// 帮助弹窗「控制」一节的内容，**由注册表生成**。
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

// ───────────────────────── 键位语法解析与匹配 ─────────────────────────

/// 一个单步按键。`ctrl`/`alt`/`shift`/`super` 修饰键必须**精确匹配**（不混入多余修饰键），
/// 这样 `ctrl+p` 永远不会误吞 `ctrl+shift+p`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyStroke {
    pub code: KeyCode,
    pub modifiers: KeyModifiers,
}

fn stroke_seq(spec: &str) -> Vec<KeyStroke> {
    parse_chord_spec(spec).unwrap_or_default()
}

/// 解析单个 stroke，如 `"ctrl+x"`、`"alt+shift+p"`、`"f1"`、`"?"`。
pub fn parse_stroke_spec(spec: &str) -> Result<KeyStroke, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("Empty key spec".to_string());
    }
    if trimmed.contains("  ") || trimmed.starts_with(' ') {
        return Err(format!("Malformed whitespace in key spec `{spec}`"));
    }
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut sup = false;
    let parts: Vec<&str> = trimmed.split('+').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err(format!("Trailing or doubled `+` in key spec `{spec}`"));
    }
    let key_part = parts[parts.len() - 1];
    for modifier in &parts[..parts.len() - 1] {
        match modifier.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ctrl = true,
            "alt" | "opt" | "option" | "meta" => alt = true,
            "shift" => shift = true,
            "super" | "cmd" | "command" | "win" => sup = true,
            other => return Err(format!("Unknown modifier `{other}` in key spec `{spec}`")),
        }
    }

    let lower = key_part.to_ascii_lowercase();
    let named = match lower.as_str() {
        "enter" | "return" => Some(KeyCode::Enter),
        "esc" | "escape" => Some(KeyCode::Esc),
        "tab" => Some(KeyCode::Tab),
        "backtab" => Some(KeyCode::BackTab),
        "space" => Some(KeyCode::Char(' ')),
        "up" => Some(KeyCode::Up),
        "down" => Some(KeyCode::Down),
        "left" => Some(KeyCode::Left),
        "right" => Some(KeyCode::Right),
        "backspace" => Some(KeyCode::Backspace),
        "delete" | "del" => Some(KeyCode::Delete),
        "home" => Some(KeyCode::Home),
        "end" => Some(KeyCode::End),
        "pageup" => Some(KeyCode::PageUp),
        "pagedown" => Some(KeyCode::PageDown),
        _ => None,
    };
    let code = if let Some(c) = named {
        c
    } else if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
        if (1..=12).contains(&n) {
            KeyCode::F(n)
        } else {
            return Err(format!("Unsupported function key `{key_part}`"));
        }
    } else {
        let mut chars = key_part.chars();
        match (chars.next(), chars.next()) {
            (Some(ch), None) if !ch.is_control() => KeyCode::Char(ch.to_ascii_lowercase()),
            _ => return Err(format!("Unrecognized key `{key_part}` in `{spec}`")),
        }
    };

    // BackTab 本质上就是 Shift+Tab（runtime normalize_key 会把 Tab+SHIFT 归一成 BackTab+NONE）。
    let mut modifiers = KeyModifiers::empty();
    if ctrl {
        modifiers |= KeyModifiers::CONTROL;
    }
    if alt {
        modifiers |= KeyModifiers::ALT;
    }
    if shift && !matches!(code, KeyCode::BackTab) {
        modifiers |= KeyModifiers::SHIFT;
    }
    if sup {
        modifiers |= KeyModifiers::SUPER;
    }
    Ok(KeyStroke { code, modifiers })
}

/// 解析多步 chord（空格分隔，最多 2 步）。
pub fn parse_chord_spec(spec: &str) -> Result<Vec<KeyStroke>, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("Empty chord spec".to_string());
    }
    let steps: Vec<&str> = trimmed.split_whitespace().collect();
    if steps.len() > 2 {
        return Err(format!("Chord `{spec}` has more than 2 strokes"));
    }
    steps.iter().map(|s| parse_stroke_spec(s)).collect()
}

/// 终端上的等价按键匹配：处理 `BackTab`、大小写 `Char`、以及 Kitty 协议下可能的额外修饰位。
pub fn stroke_matches(key: &KeyEvent, stroke: &KeyStroke) -> bool {
    let code_matches = match (key.code, stroke.code) {
        (KeyCode::Char(a), KeyCode::Char(b)) => {
            // 显式 shift+letter 时要求字符或 shift 位对得上；普通 ctrl+letter 忽略大小写位差异
            if stroke.modifiers.contains(KeyModifiers::SHIFT) {
                a.eq_ignore_ascii_case(&b) || a.to_ascii_uppercase() == b
            } else {
                a.eq_ignore_ascii_case(&b)
            }
        }
        (KeyCode::BackTab, KeyCode::Tab) | (KeyCode::Tab, KeyCode::BackTab) => true,
        (a, b) => a == b,
    };
    if !code_matches {
        return false;
    }

    if stroke.modifiers.contains(KeyModifiers::SHIFT) {
        let shift_ok =
            key.modifiers.contains(KeyModifiers::SHIFT) || matches!(key.code, KeyCode::BackTab);
        if !shift_ok {
            return false;
        }
    } else if key.modifiers.contains(KeyModifiers::SHIFT) && !matches!(key.code, KeyCode::BackTab) {
        return false;
    }

    let key_ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let key_alt = key.modifiers.contains(KeyModifiers::ALT);
    let key_sup = key.modifiers.contains(KeyModifiers::SUPER);
    key_ctrl == stroke.modifiers.contains(KeyModifiers::CONTROL)
        && key_alt == stroke.modifiers.contains(KeyModifiers::ALT)
        && key_sup == stroke.modifiers.contains(KeyModifiers::SUPER)
}

/// 单个事件的规范化比较（用于 chord 步骤相等判定，不受 Kitty event state 影响）。
fn chord_step_eq(a: KeyStroke, b: &KeyStroke) -> bool {
    let ka = KeyEvent::new(a.code, a.modifiers);
    let kb = KeyEvent::new(b.code, b.modifiers);
    stroke_matches(&ka, b) || stroke_matches(&kb, &a)
}

impl KeyStroke {
    pub fn display(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if self.modifiers.contains(KeyModifiers::CONTROL) {
            parts.push("Ctrl");
        }
        if self.modifiers.contains(KeyModifiers::ALT) {
            parts.push("Alt");
        }
        if self.modifiers.contains(KeyModifiers::SHIFT) {
            parts.push("Shift");
        }
        if self.modifiers.contains(KeyModifiers::SUPER) {
            parts.push("Super");
        }
        let key_name = match self.code {
            KeyCode::Char(' ') => "Space".to_string(),
            KeyCode::Char(c) => c.to_ascii_uppercase().to_string(),
            KeyCode::Enter => "Enter".to_string(),
            KeyCode::Esc => "Esc".to_string(),
            KeyCode::Tab => "Tab".to_string(),
            KeyCode::BackTab => return "Shift+Tab".to_string(),
            KeyCode::Backspace => "Backspace".to_string(),
            KeyCode::Delete => "Delete".to_string(),
            KeyCode::Up => "Up".to_string(),
            KeyCode::Down => "Down".to_string(),
            KeyCode::Left => "Left".to_string(),
            KeyCode::Right => "Right".to_string(),
            KeyCode::Home => "Home".to_string(),
            KeyCode::End => "End".to_string(),
            KeyCode::PageUp => "PgUp".to_string(),
            KeyCode::PageDown => "PgDn".to_string(),
            KeyCode::F(n) => format!("F{n}"),
            other => format!("{other:?}"),
        };
        format!("{}+{}", parts.join("+"), key_name)
            .trim_start_matches('+')
            .to_string()
    }
}

pub fn format_chord(strokes: &[KeyStroke]) -> String {
    strokes
        .iter()
        .map(KeyStroke::display)
        .collect::<Vec<_>>()
        .join(" ")
}

/// 硬保留键：用户 keymap 不允许占用（中断/退出/与 Enter、Tab、Esc 同字节）。
fn is_hard_reserved(stroke: &KeyStroke) -> bool {
    let ctrl = stroke.modifiers.contains(KeyModifiers::CONTROL);
    let alt = stroke.modifiers.contains(KeyModifiers::ALT);
    let sup = stroke.modifiers.contains(KeyModifiers::SUPER);
    if ctrl && !alt && !sup {
        if let KeyCode::Char(c) = stroke.code {
            if matches!(c, 'c' | 'd' | 'm' | 'i' | '[') {
                return true;
            }
        }
    }
    false
}

/// 校验用户配置的 chord 是否安全合法。
pub fn validate_user_chord(strokes: &[KeyStroke]) -> Result<(), String> {
    if strokes.is_empty() || strokes.len() > 2 {
        return Err("A binding must have 1 or 2 keystrokes".to_string());
    }
    for s in strokes {
        if is_hard_reserved(s) {
            return Err(format!(
                "{} is reserved (interrupt/exit/Enter/Tab/Esc alias)",
                s.display()
            ));
        }
        let has_mod = s
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        let non_char = !matches!(s.code, KeyCode::Char(_));
        if !has_mod && !non_char {
            return Err(format!(
                "Bare printable key {} would intercept text input",
                s.display()
            ));
        }
    }
    // 前缀不能是裸可打印字符，也不能是 ESC/Enter/Tab。
    let first = &strokes[0];
    if matches!(
        first.code,
        KeyCode::Esc | KeyCode::Enter | KeyCode::Tab | KeyCode::BackTab
    ) {
        return Err(format!("{} cannot start a chord", first.display()));
    }
    Ok(())
}

// ───────────────────────── 运行时快照与用户配置加载 ─────────────────────────

/// 解析后的完整快捷键映射快照（不可变，用 `Arc` 共享给只读查询）。
#[derive(Debug, Clone)]
pub struct KeymapRuntime {
    /// action -> 有序 chord 列表（先匹配多步前缀，再匹配单键，保持顺序确定）。
    pub bindings: Vec<(GlobalBinding, Vec<Vec<KeyStroke>>)>,
    pub warnings: Vec<String>,
    pub sources: Vec<String>,
}

impl KeymapRuntime {
    pub fn built_in() -> Self {
        let bindings = ALL_BINDINGS
            .iter()
            .map(|b| (*b, b.default_bindings()))
            .collect();
        Self {
            bindings,
            warnings: Vec::new(),
            sources: Vec::new(),
        }
    }

    pub fn sequences_for(&self, binding: GlobalBinding) -> &[Vec<KeyStroke>] {
        self.bindings
            .iter()
            .find(|(b, _)| *b == binding)
            .map(|(_, seqs)| seqs.as_slice())
            .unwrap_or(&[])
    }

    pub fn is_unbound(&self, binding: GlobalBinding) -> bool {
        self.sequences_for(binding).is_empty()
    }

    /// 帮助弹窗里的键位标签（默认显示前两个非 chord 或前两个绑定，避免塞爆帮助栏）。
    pub fn display_label(&self, binding: GlobalBinding) -> String {
        if binding == GlobalBinding::Paste {
            return binding.label().to_string();
        }
        let seqs = self.sequences_for(binding);
        if seqs.is_empty() {
            return "(unbound)".to_string();
        }
        let single: Vec<String> = seqs
            .iter()
            .filter(|s| s.len() == 1)
            .map(|s| format_chord(s))
            .collect();
        let multi: Vec<String> = seqs
            .iter()
            .filter(|s| s.len() > 1)
            .map(|s| format_chord(s))
            .collect();
        if single.is_empty() {
            return multi.into_iter().take(2).collect::<Vec<_>>().join(" / ");
        }
        let mut out = single.join(" / ");
        if let Some(first_chord) = multi.first() {
            out.push_str(&format!(" / {first_chord}"));
        }
        out
    }

    /// 单键精确匹配（不触发 chord 前缀状态）。
    pub fn single_key_binding(&self, key: &KeyEvent) -> Option<GlobalBinding> {
        let mut found = None;
        for (binding, seqs) in &self.bindings {
            for seq in seqs {
                if seq.len() == 1 && stroke_matches(key, &seq[0]) {
                    found = Some(*binding);
                }
            }
        }
        found
    }

    pub fn is_single_bound(&self, key: &KeyEvent) -> bool {
        self.single_key_binding(key).is_some()
    }

    /// 当前按键是否可能是某个两步 chord 的起始前缀。
    pub fn is_chord_prefix(&self, key: &KeyEvent) -> bool {
        for (_, seqs) in &self.bindings {
            for seq in seqs {
                if seq.len() == 2 && stroke_matches(key, &seq[0]) {
                    return true;
                }
            }
        }
        false
    }
}

impl Default for KeymapRuntime {
    fn default() -> Self {
        Self::built_in()
    }
}

static RUNTIME_KEYMAP: OnceLock<RwLock<Arc<KeymapRuntime>>> = OnceLock::new();

fn runtime_cell() -> &'static RwLock<Arc<KeymapRuntime>> {
    RUNTIME_KEYMAP.get_or_init(|| RwLock::new(Arc::new(KeymapRuntime::built_in())))
}

/// 仅供测试临时注入进程级快照（lib 测试单线程运行，测试结束必须恢复 `built_in()`）。
#[cfg(test)]
pub(crate) fn set_runtime_for_test(runtime: KeymapRuntime) {
    if let Ok(mut guard) = runtime_cell().write() {
        *guard = Arc::new(runtime);
    }
}

pub fn current_runtime() -> Arc<KeymapRuntime> {
    runtime_cell()
        .read()
        .map(|guard| Arc::clone(&guard))
        .unwrap_or_else(|_| Arc::new(KeymapRuntime::built_in()))
}

fn set_runtime(next: KeymapRuntime) -> Arc<KeymapRuntime> {
    let arc = Arc::new(next);
    if let Ok(mut guard) = runtime_cell().write() {
        *guard = Arc::clone(&arc);
    }
    arc
}

// ── 配置文件合并 ──

/// 一个 keymap 配置来源文件（已合并出候选 `keymap` 表）。
#[derive(Debug, Clone)]
pub struct KeymapSourceFile {
    pub path: PathBuf,
    pub exists: bool,
    pub keymap: Option<Value>,
}

impl KeymapSourceFile {
    fn read(path: PathBuf) -> Self {
        let Ok(text) = fs::read_to_string(&path) else {
            return Self {
                path,
                exists: false,
                keymap: None,
            };
        };
        match crate::core::config::json_with_comments::parse_json_with_comments::<Value>(&text) {
            Ok(value) => {
                // keybindings.json 支持 { "bindings": {...} } 或直接 map；settings 里由调用方给 keymap 字段
                let keymap = if path.file_name().is_some_and(|n| n == "keybindings.json") {
                    match value.get("bindings") {
                        Some(b) => Some(b.clone()),
                        None if value.is_object() => Some(value.clone()),
                        None => None,
                    }
                } else {
                    value.get("keymap").cloned()
                };
                Self {
                    path,
                    exists: true,
                    keymap,
                }
            }
            Err(err) => {
                crate::utils::logging::append_debug_log_line(&format!(
                    "[Keymap] Skipping unparsable {}: {err}",
                    path.display()
                ));
                Self {
                    path,
                    exists: true,
                    keymap: Some(Value::String(format!("__parse_error__:{err}"))),
                }
            }
        }
    }
}

pub fn global_keybindings_path() -> PathBuf {
    crate::core::config::storage::Storage::global_star_dir().join("keybindings.json")
}

/// 按低 → 高优先级列出候选来源：全局 settings → 全局 keybindings.json → 项目 settings.local.json。
/// 刻意不读可提交进仓库的 `.star/settings.json`（避免 clone 仓库就改掉用户的本地按键习惯）。
pub fn candidate_keymap_files(cwd: &Path) -> Vec<PathBuf> {
    let mut files = vec![
        crate::core::config::storage::Storage::global_settings_path(),
        global_keybindings_path(),
    ];
    let project = crate::core::config::storage::Storage::new(cwd.to_path_buf()).star_dir();
    files.push(project.join("settings.local.json"));
    files
}

fn parse_binding_value(value: &Value) -> Result<Option<Vec<Vec<KeyStroke>>>, String> {
    match value {
        Value::Null => Ok(Some(Vec::new())),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("null") {
                Ok(Some(Vec::new()))
            } else {
                parse_chord_spec(t).map(|c| Some(vec![c]))
            }
        }
        Value::Array(items) => {
            if items.is_empty() {
                return Ok(Some(Vec::new()));
            }
            let mut out = Vec::new();
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err("Binding array items must be strings".to_string());
                };
                let chord = parse_chord_spec(s)?;
                out.push(chord);
            }
            Ok(Some(out))
        }
        _ => Err("Binding value must be a string, array of strings, or null".to_string()),
    }
}

/// 从给定的来源列表构建有效快照（显式传入 sources 以便测试完全不碰真实磁盘全局配置）。
pub fn build_runtime_from_sources(sources: &[KeymapSourceFile]) -> KeymapRuntime {
    let mut runtime = KeymapRuntime::built_in();
    for source in sources {
        let Some(value) = &source.keymap else {
            continue;
        };
        runtime.sources.push(source.path.display().to_string());
        let Value::Object(map) = value else {
            runtime.warnings.push(format!(
                "{}: keymap must be a JSON object mapping action IDs to key specs",
                source.path.display()
            ));
            continue;
        };
        for (raw_id, raw_spec) in map {
            if raw_id.starts_with('$') {
                continue;
            }
            let Some(binding) = GlobalBinding::from_action_id(raw_id) else {
                runtime.warnings.push(format!(
                    "{}: unknown keymap action `{raw_id}`",
                    source.path.display()
                ));
                continue;
            };
            let parsed = match parse_binding_value(raw_spec) {
                Ok(Some(seqs)) => seqs,
                Ok(None) => continue,
                Err(err) => {
                    runtime.warnings.push(format!(
                        "{}: {raw_id}: {err} (keeping previous bindings)",
                        source.path.display()
                    ));
                    continue;
                }
            };
            let mut invalid: Option<String> = None;
            for seq in &parsed {
                if let Err(err) = validate_user_chord(seq) {
                    invalid = Some(err);
                    break;
                }
            }
            if let Some(err) = invalid {
                runtime.warnings.push(format!(
                    "{}: {raw_id}: {err} (keeping previous bindings)",
                    source.path.display()
                ));
                continue;
            }
            // 非空列表内部同 key 查重。
            let mut seen: Vec<&Vec<KeyStroke>> = Vec::new();
            for seq in &parsed {
                if seen.iter().any(|prev| {
                    seq.len() == prev.len()
                        && seq
                            .iter()
                            .zip(prev.iter())
                            .all(|(a, b)| chord_step_eq(*a, b))
                }) {
                    runtime.warnings.push(format!(
                        "{}: {raw_id} contains duplicate binding {}",
                        source.path.display(),
                        format_chord(seq)
                    ));
                } else {
                    seen.push(seq);
                }
            }

            let mut next = Vec::new();
            for (b, old_seqs) in runtime.bindings.drain(..) {
                if b == binding {
                    next.push((b, parsed.clone()));
                } else {
                    // 同键冲突检测（单键之间），提示并保留原属动作；用户若想把某键交给新动作，
                    // 应当先解绑旧动作（文档写明），这里不静默吞掉旧动作。
                    next.push((b, old_seqs));
                }
            }
            // 检测跨动作冲突：把被占用的键报告出来（如果是单键冲突且属于非保留动作，从高优先用户覆盖原则让新动作赢）。
            if !parsed.is_empty() {
                let new_singles: Vec<&Vec<KeyStroke>> =
                    parsed.iter().filter(|s| s.len() == 1).collect();
                for (b, seqs) in next.iter_mut() {
                    if *b == binding {
                        continue;
                    }
                    let before = seqs.len();
                    seqs.retain(|seq| {
                        !(seq.len() == 1
                            && new_singles.iter().any(|ns| chord_step_eq(seq[0], &ns[0])))
                    });
                    if seqs.len() != before {
                        runtime.warnings.push(format!(
                            "{}: {} reassigned from {} to {} (chord prefix shortcuts kept unless shadowed)",
                            source.path.display(),
                            format_chord(new_singles[0]),
                            b.action_id(),
                            binding.action_id()
                        ));
                    }
                }
            }
            runtime.bindings = next;
        }
    }
    runtime
}

/// 磁盘扫描（文件系统 I/O，调用方在 UI 线程每秒一次做 mtime 检查或手动 `/keybindings check`）。
pub fn load_runtime_from_disk(cwd: &Path) -> KeymapRuntime {
    let sources: Vec<KeymapSourceFile> = candidate_keymap_files(cwd)
        .into_iter()
        .map(KeymapSourceFile::read)
        .collect();
    build_runtime_from_sources(&sources)
}

fn tracked_files_fingerprint(cwd: &Path) -> Vec<(PathBuf, bool, Option<SystemTime>, u64)> {
    candidate_keymap_files(cwd)
        .into_iter()
        .map(|p| {
            let meta = fs::metadata(&p).ok();
            let exists = meta.is_some();
            let mtime = meta.as_ref().and_then(|m| m.modified().ok());
            let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            (p, exists, mtime, len)
        })
        .collect()
}

/// 进程级 keymap 热重载管理器（只在 UI 事件循环线程调用）。
pub struct KeymapReloader {
    cwd: PathBuf,
    last_fingerprint: Vec<(PathBuf, bool, Option<SystemTime>, u64)>,
}

impl KeymapReloader {
    pub fn init() -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let runtime = load_runtime_from_disk(&cwd);
        for w in &runtime.warnings {
            crate::utils::logging::append_debug_log_line(&format!("[Keymap] {w}"));
        }
        set_runtime(runtime);
        Self {
            last_fingerprint: tracked_files_fingerprint(&cwd),
            cwd,
        }
    }

    /// 若任一受管配置文件 mtime/大小变化则重载。返回是否发生了重载。
    pub fn reload_if_changed(&mut self) -> bool {
        let now = tracked_files_fingerprint(&self.cwd);
        if now == self.last_fingerprint {
            return false;
        }
        self.last_fingerprint = now;
        self.reload_now();
        true
    }

    pub fn reload_now(&mut self) -> Arc<KeymapRuntime> {
        let runtime = load_runtime_from_disk(&self.cwd);
        for w in &runtime.warnings {
            crate::utils::logging::append_debug_log_line(&format!("[Keymap] {w}"));
        }
        self.last_fingerprint = tracked_files_fingerprint(&self.cwd);
        set_runtime(runtime)
    }
}

/// 立即重载一次并返回快照（供 `/keybindings check` 调用）。
pub fn reload_from_disk_now() -> Arc<KeymapRuntime> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let runtime = load_runtime_from_disk(&cwd);
    for w in &runtime.warnings {
        crate::utils::logging::append_debug_log_line(&format!("[Keymap] {w}"));
    }
    set_runtime(runtime)
}

// ───────────────────────── 纯查询接口（保留原有调用路径） ─────────────────────────

/// 在显式快照里查询单键绑定（不含两步 chord 完成态）。
pub fn binding_for_in(runtime: &KeymapRuntime, key: &KeyEvent) -> Option<GlobalBinding> {
    runtime.single_key_binding(key)
}

/// 使用当前进程快照查询单键绑定。
pub fn binding_for(key: &KeyEvent) -> Option<GlobalBinding> {
    let runtime = current_runtime();
    binding_for_in(&runtime, key)
}

/// 判断按键是否应该穿透 modal 进入全局分发（modal_input 的唯一放行入口）。
///
/// 完全由当前有效 keymap 快照决定：用户解绑 `app:palette` 后 `Ctrl+P` 不再放行，
/// 会落进 modal 自己的 `Ctrl+P` 列表上移导航；默认绑定时 `Ctrl+P` 在任意 modal 中
/// 都能一致地开关命令面板。单键 `Ctrl+N` 默认没绑全局动作，因此自然留给 modal 本地导航。
pub fn should_pass_to_global(
    runtime: &KeymapRuntime,
    _state: &crate::ui::state::ChatState,
    key: &KeyEvent,
) -> bool {
    binding_for_in(runtime, key).is_some()
}

// ───────────────────────── chord 状态机（纯逻辑，状态存 ChatState） ─────────────────────────

/// 挂在 `ChatState` 上的 chord 等待状态。
#[derive(Debug, Clone)]
pub struct PendingChord {
    /// 已完成的前缀步（如 `[Ctrl+X]`）。
    pub prefix: Vec<KeyStroke>,
    pub started_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChordOutcome {
    /// 该键不是 chord 相关，交还给正常分发流程。
    PassThrough,
    /// 该键开启了 chord 或延长了 chord 前缀，已被消费。
    Started(Vec<KeyStroke>),
    /// 多步 chord 完成，执行目标全局动作。
    Matched(GlobalBinding),
    /// 用户在 chord 中途按了无法续接的键：取消 chord，把当前键交还正常分发（不泄漏前缀字符）。
    CancelledPassThrough,
    /// 用户用 Esc 显式取消了 chord（消费 Esc，避免误触输入框清空）。
    CancelledSwallow,
}

pub fn is_chordable_context(state: &crate::ui::state::ChatState) -> bool {
    use crate::ui::events::key_context::KeyContext;
    !matches!(
        KeyContext::of(state),
        KeyContext::ToolConfirmation | KeyContext::InlineConfirm | KeyContext::ModelConfirm
    )
}

/// 处理进入 `handle_key_event` 的按键（在 Ctrl+C 中断处理之后调用）。
///
/// `pending` 由调用方从 `ChatState.pending_chord` 取出并传回，保证状态推进在 TEA 事件侧。
pub fn resolve_chord_step(
    runtime: &KeymapRuntime,
    state: &crate::ui::state::ChatState,
    key: &KeyEvent,
    pending: &mut Option<PendingChord>,
) -> ChordOutcome {
    // 清理超时（惰性判定 + 事件循环 tick 主动清理双保险）。
    if pending
        .as_ref()
        .is_some_and(|p| p.started_at.elapsed() >= CHORD_TIMEOUT)
    {
        *pending = None;
    }

    let Some(active) = pending.as_ref() else {
        if is_chordable_context(state)
            && runtime.is_chord_prefix(key)
            // Ctrl+C / Esc 永远不当 chord 前缀
            && !matches!(key.code, KeyCode::Esc)
        {
            *pending = Some(PendingChord {
                prefix: vec![KeyStroke {
                    code: key.code,
                    modifiers: key.modifiers,
                }],
                started_at: Instant::now(),
            });
            return ChordOutcome::Started(
                pending
                    .as_ref()
                    .map(|p| p.prefix.clone())
                    .unwrap_or_default(),
            );
        }
        return ChordOutcome::PassThrough;
    };

    // 已有 pending chord：
    if key.code == KeyCode::Esc {
        *pending = None;
        return ChordOutcome::CancelledSwallow;
    }
    if matches!(
        binding_for_in(runtime, key),
        Some(GlobalBinding::CopyOrInterrupt)
    ) {
        // Ctrl+C 不能因 chord 卡住：取消 chord 并把 Ctrl+C 交回中断逻辑。
        *pending = None;
        return ChordOutcome::CancelledPassThrough;
    }

    let mut candidate = active.prefix.clone();
    candidate.push(KeyStroke {
        code: key.code,
        modifiers: key.modifiers,
    });

    let mut exact: Option<GlobalBinding> = None;
    let mut longer_prefix = false;
    for (binding, seqs) in &runtime.bindings {
        for seq in seqs {
            if seq.len() < candidate.len() {
                continue;
            }
            let matches_prefix = seq[..candidate.len()]
                .iter()
                .zip(candidate.iter())
                .all(|(a, b)| chord_step_eq(*a, b));
            if !matches_prefix {
                continue;
            }
            if seq.len() == candidate.len() {
                exact = Some(*binding);
            } else {
                longer_prefix = true;
            }
        }
    }

    if let Some(action) = exact {
        *pending = None;
        return ChordOutcome::Matched(action);
    }
    if longer_prefix && candidate.len() < 2 {
        *pending = Some(PendingChord {
            prefix: candidate.clone(),
            started_at: Instant::now(),
        });
        return ChordOutcome::Started(candidate);
    }

    // 不匹配 chord：取消前缀。对于前缀是 Ctrl+X 这种可打印控制字符的键，直接丢弃前缀、
    // 当前键交还正常处理（例如 Ctrl+X 后按 Enter 应当提交输入，不应吞掉 Enter）。
    *pending = None;
    ChordOutcome::CancelledPassThrough
}

// ───────────────────────── 建议浮层动作（保留原接口，补 Ctrl+P/N 导航） ─────────────────────────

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
/// `Ctrl+P` 刻意**不**在这里消费 —— 它保持全局面板开关（开关一致性比局部上下键更重要，
/// 否则补全列表弹出时 Ctrl+P 会“时灵时不灵”）；chord `Ctrl+X P` 同样随时可用。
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

/// `/keybindings init` 写出的模板内容（带注释，走 JSONC 解析器）。
pub const DEFAULT_KEYBINDINGS_TEMPLATE: &str = r#"{
  // StarCode user keybindings.
  // Map action IDs to a key string, an array of alternatives, or null to unbind.
  // A non-null value REPLACES all default bindings of that action (include "ctrl+p" etc. if you still want them).
  // Multi-step chords use "ctrl+x <key>" (e.g. "ctrl+x p").
  // Reserved keys that cannot be rebound: ctrl+c, ctrl+d, ctrl+m, ctrl+i, ctrl+[ and bare printable letters.
  //
  // Examples:
  // "app:palette": ["ctrl+p", "ctrl+x p", "alt+k"],
  // "app:quickOpen": ["ctrl+x shift+p", "alt+o"],
  // Unbind Ctrl+P so it moves the cursor up in the editor instead:
  // "app:palette": null,
  "bindings": {}
}
"#;

/// 列出所有动作及其有效绑定，供 `/keybindings` 与 `/doctor` 输出。
pub fn render_effective_table(runtime: &KeymapRuntime) -> String {
    let mut out = String::from("| Action ID | Effective bindings |\n|---|---|\n");
    for binding in ALL_BINDINGS {
        let seqs = runtime.sequences_for(*binding);
        let label = if seqs.is_empty() {
            "*(unbound)*".to_string()
        } else {
            seqs.iter()
                .map(|s| format!("`{}`", format_chord(s)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!("| `{}` | {} |\n", binding.action_id(), label));
    }
    out
}

/// 把收到的 KeyEvent 转成人类可读的诊断描述（用于 `/keybindings keys` 探针与状态栏提示）。
pub fn describe_key_event(key: &KeyEvent) -> String {
    format!("{:?} + {:?} ({:?})", key.code, key.modifiers, key.kind)
}

/// 供测试构造 KeymapRuntime（不污染全局进程状态）。
#[cfg(test)]
pub(crate) fn runtime_with_overrides(
    overrides: &std::collections::BTreeMap<String, Value>,
) -> KeymapRuntime {
    let source = KeymapSourceFile {
        path: PathBuf::from("memory:/keybindings.json"),
        exists: true,
        keymap: Some(Value::Object(overrides.clone().into_iter().collect())),
    };
    build_runtime_from_sources(&[source])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    fn plain(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        key(code, mods)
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

        assert_eq!(
            map_key(&state, &key(KeyCode::Enter, KeyModifiers::NONE)),
            Some(UiAction::AcceptSuggestion)
        );
        assert_eq!(
            map_key(&state, &key(KeyCode::Enter, KeyModifiers::SHIFT)),
            None
        );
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
    fn ctrl_p_is_left_to_global_registry_even_when_suggestions_visible() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.show_command_hints = true;
        state.command_hints = vec!["/help - Show help".into(), "/model - Model".into()];
        assert_eq!(
            map_key(&state, &key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            None,
            "Ctrl+P 必须留给全局注册表开关命令面板，不能被建议浮层截走"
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
    fn default_labels_are_unique() {
        let mut labels: Vec<&str> = GLOBAL_BINDINGS
            .iter()
            .map(|b| b.binding.default_direct_label())
            .collect();
        labels.sort_unstable();
        let before = labels.len();
        labels.dedup();
        assert_eq!(before, labels.len(), "默认绑定键名重复");
    }

    #[test]
    fn registry_covers_every_declared_binding() {
        let mut in_registry: Vec<GlobalBinding> =
            GLOBAL_BINDINGS.iter().map(|b| b.binding).collect();
        in_registry.sort();
        let mut declared = ALL_BINDINGS.to_vec();
        declared.sort();
        assert_eq!(in_registry, declared);
    }

    #[test]
    fn default_keymap_has_ctrl_x_p_for_palette_and_ctrl_x_shift_p_for_quick_open() {
        let rt = KeymapRuntime::built_in();
        assert_eq!(
            binding_for_in(&rt, &key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            Some(GlobalBinding::TogglePalette)
        );
        assert!(rt.is_chord_prefix(&key(KeyCode::Char('x'), KeyModifiers::CONTROL)));

        let state = crate::ui::state::ChatState::test_fixture();
        let mut pending = None;
        let first = plain(KeyCode::Char('x'), KeyModifiers::CONTROL);
        let out1 = resolve_chord_step(&rt, &state, &first, &mut pending);
        assert!(matches!(out1, ChordOutcome::Started(_)));
        assert!(pending.is_some());

        let second = plain(KeyCode::Char('p'), KeyModifiers::NONE);
        let out2 = resolve_chord_step(&rt, &state, &second, &mut pending);
        assert_eq!(out2, ChordOutcome::Matched(GlobalBinding::TogglePalette));
        assert!(pending.is_none());

        // Ctrl+X Shift+P
        let mut pending = None;
        assert!(matches!(
            resolve_chord_step(&rt, &state, &first, &mut pending),
            ChordOutcome::Started(_)
        ));
        let sp = plain(
            KeyCode::Char('P'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        // 第二步是普通 'P'（不带 Ctrl，因为 Ctrl+X 已松开）
        let out = resolve_chord_step(
            &rt,
            &state,
            &plain(KeyCode::Char('P'), KeyModifiers::SHIFT),
            &mut pending,
        );
        assert_eq!(out, ChordOutcome::Matched(GlobalBinding::QuickOpen));
        let _ = sp;

        // Ctrl+X O 也打开 QuickOpen
        let mut pending = None;
        resolve_chord_step(&rt, &state, &first, &mut pending);
        assert_eq!(
            resolve_chord_step(
                &rt,
                &state,
                &plain(KeyCode::Char('o'), KeyModifiers::NONE),
                &mut pending
            ),
            ChordOutcome::Matched(GlobalBinding::QuickOpen)
        );
    }

    #[test]
    fn user_override_replaces_all_bindings_for_that_action_and_null_unbinds() {
        let mut overrides = BTreeMap::new();
        overrides.insert("app:palette".to_string(), Value::String("alt+k".into()));
        let rt = runtime_with_overrides(&overrides);
        assert_eq!(
            binding_for_in(&rt, &key(KeyCode::Char('k'), KeyModifiers::ALT)),
            Some(GlobalBinding::TogglePalette)
        );
        // 默认的 Ctrl+P 和 Ctrl+X P 都被整体替换掉了（其他动作的 Ctrl+X 前缀仍然存在，
        // 但 Ctrl+X P 不再解析到 TogglePalette）。
        assert_eq!(
            binding_for_in(&rt, &key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            None
        );
        let state = crate::ui::state::ChatState::test_fixture();
        let mut pending = None;
        resolve_chord_step(
            &rt,
            &state,
            &key(KeyCode::Char('x'), KeyModifiers::CONTROL),
            &mut pending,
        );
        assert_ne!(
            resolve_chord_step(
                &rt,
                &state,
                &key(KeyCode::Char('p'), KeyModifiers::NONE),
                &mut pending,
            ),
            ChordOutcome::Matched(GlobalBinding::TogglePalette)
        );

        let mut overrides = BTreeMap::new();
        overrides.insert("app:palette".to_string(), Value::Null);
        let rt2 = runtime_with_overrides(&overrides);
        assert_eq!(
            binding_for_in(&rt2, &key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            None
        );
    }

    #[test]
    fn reserved_or_bare_keys_are_rejected_and_keep_previous_value() {
        let mut overrides = BTreeMap::new();
        overrides.insert("app:palette".to_string(), Value::String("ctrl+c".into()));
        overrides.insert("app:tasks".to_string(), Value::String("q".into()));
        let rt = runtime_with_overrides(&overrides);
        assert_eq!(
            rt.warnings.len(),
            2,
            "两条非法覆盖都应产生 warning: {:#?}",
            rt.warnings
        );
        assert_eq!(
            binding_for_in(&rt, &key(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            Some(GlobalBinding::TogglePalette)
        );
        assert_eq!(
            binding_for_in(&rt, &key(KeyCode::Char('t'), KeyModifiers::CONTROL)),
            Some(GlobalBinding::ToggleTasks)
        );
    }

    #[test]
    fn chord_cancels_on_esc_and_expires_after_timeout() {
        let rt = KeymapRuntime::built_in();
        let state = crate::ui::state::ChatState::test_fixture();
        let mut pending = None;
        let ctrl_x = plain(KeyCode::Char('x'), KeyModifiers::CONTROL);
        resolve_chord_step(&rt, &state, &ctrl_x, &mut pending);
        assert!(pending.is_some());

        let out = resolve_chord_step(
            &rt,
            &state,
            &plain(KeyCode::Esc, KeyModifiers::NONE),
            &mut pending,
        );
        assert_eq!(out, ChordOutcome::CancelledSwallow);
        assert!(pending.is_none());

        // 超时过期：1.1 秒前的 chord 不再吞键，新键直接 PassThrough（或作为新的前缀）。
        pending = Some(PendingChord {
            prefix: vec![KeyStroke {
                code: KeyCode::Char('x'),
                modifiers: KeyModifiers::CONTROL,
            }],
            started_at: Instant::now() - Duration::from_millis(1100),
        });
        let out = resolve_chord_step(
            &rt,
            &state,
            &plain(KeyCode::Enter, KeyModifiers::NONE),
            &mut pending,
        );
        assert_eq!(out, ChordOutcome::PassThrough);
        assert!(pending.is_none());
    }

    #[test]
    fn chords_are_not_started_in_tool_confirmation() {
        let rt = KeymapRuntime::built_in();
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.is_awaiting_confirmation = true;
        let mut pending = None;
        let out = resolve_chord_step(
            &rt,
            &state,
            &plain(KeyCode::Char('x'), KeyModifiers::CONTROL),
            &mut pending,
        );
        assert_eq!(out, ChordOutcome::PassThrough);
        assert!(pending.is_none());
    }

    #[test]
    fn project_checked_in_settings_json_is_not_a_keymap_source() {
        let files = candidate_keymap_files(Path::new("/tmp/some-project"));
        for p in files {
            assert_ne!(
                p.file_name().and_then(|n| n.to_str()),
                Some("settings.json").filter(|_| p.components().any(|c| c.as_os_str() == ".star")
                    && !p.starts_with(crate::core::config::storage::Storage::global_star_dir())),
                "可提交的 .star/settings.json 不应成为 keymap 来源"
            );
        }
    }
}

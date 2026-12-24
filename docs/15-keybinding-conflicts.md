# Chapter 15 Shortcut Conflict Resolution and Keymap Configuration

> Status: Living document (written in English by explicit user request; this intentionally overrides the Chinese-body convention in `docs/README.md` §1.5). This chapter specifies only the solution, configuration contract, and acceptance checks for shortcut conflicts. Scope date: 2026-12-24.

## 15.1 Problem Boundary: Two Distinct Layers

A "shortcut is intercepted by an upper layer" report splits into two failure modes that require different fixes:

1. **Out-of-process interception (the keystroke never reaches StarCode's stdin).**
   - VS Code / Cursor / Windsurf integrated terminal: `workbench.action.quickOpen` (`Ctrl+P`, `Ctrl+Shift+P`) and `workbench.action.showCommands` (`Ctrl+Shift+P`) are in VS Code's default `terminal.integrated.commandsToSkipShell` list, so VS Code handles them even when the terminal pane has focus.
   - Terminal multiplexers (`tmux` prefix `Ctrl+B`, GNU screen `Ctrl+A`, Zellij pane mode `Ctrl+P`) consume the prefix before forwarding input to the pane.
   - Terminal emulators or the OS intercept shortcuts (for example Windows Terminal command palette bindings or macOS Spotlight).
   - **No application-level protocol or handler can reclaim a key that never reaches stdin.** Kitty keyboard protocol improves key encoding fidelity (Shift+Enter, Ctrl+Enter, Esc disambiguation) but does not bypass VS Code or tmux.

2. **In-process interception (the key reaches `handle_key_event` but an earlier layer consumes it).**
   - A modal dialog or inline confirmation handles the key before the global registry runs.
   - The global registry runs before suggestion overlays or the textarea and shadows local navigation keys (for example `Ctrl+P` for previous suggestion or previous input line).
   - Hard-coded bindings have no fallback when an outer layer swallows one of them.

StarCode's solution addresses both layers: **multiple default bindings with a `Ctrl+X` leader fallback, context-aware resolution, user-configurable keymaps with unbinding, and built-in terminal conflict release plus key diagnostics.**

## 15.2 Default Binding Strategy and the `Ctrl+X` Leader

StarCode keeps its existing direct shortcuts for muscle memory, adds leader-chord alternatives that do not collide with readline editing keys or VS Code workbench commands, and resolves chords centrally before normal handlers can consume their keystrokes.

### Default global bindings and alternatives

| Action (`GlobalBinding`) | Direct binding(s) | Default `Ctrl+X` chord alternative |
| --- | --- | --- |
| `TogglePalette` | `Ctrl+P` | `Ctrl+X P` (and `Ctrl+X Ctrl+P`) |
| `QuickOpen` | `Ctrl+Shift+P` | `Ctrl+X Shift+P` (and `Ctrl+X O`) |
| `ToggleTranscript` | `Ctrl+O` | `Ctrl+X Ctrl+O` |
| `ToggleTasks` | `Ctrl+T` | `Ctrl+X T` |
| `GlobalSearch` | `Ctrl+Shift+F` | `Ctrl+X F` |
| `SearchChat` | `Ctrl+F` | `Ctrl+X Shift+F` |
| `HistorySearch` | `Ctrl+R` | `Ctrl+X R` |
| `StashPrompt` | `Ctrl+S` | `Ctrl+X S` |
| `DraftToMain` | `Ctrl+G` | `Ctrl+X G` |
| `ClearScreen` | `Ctrl+L` | `Ctrl+X L` |
| `FoldInput` | `Alt+P` | `Ctrl+X Z` |
| `ToggleHelp` | `F1` | `Ctrl+X H` or `Ctrl+X ?` |

`Ctrl+X` itself retains its legacy single-press behavior (cut selected text) when no chord follows within the timeout: after pressing `Ctrl+X`, the next non-chord keystroke is delivered as normal input (so `Ctrl+X x` cuts/delivers as before when `x` is not bound), and pressing `Ctrl+X` alone followed by timeout or `Esc`/`Ctrl+C` cancels cleanly without leaking a literal `'x'` or firing a command. When a `Ctrl+X` chord completes, the prefix and completing keystroke are both consumed and never inserted into the textarea.

### Non-negotiable invariants

- `Ctrl+C` (copy selection / interrupt / double-press exit), `Ctrl+D` (exit), and `Ctrl+BackTab` (`Shift+Tab`, cycle approval mode when no dialog is exclusive) are never intercepted by chord waiting. Starting a chord must never prevent the user from interrupting a running agent turn.
- `Esc` or `Ctrl+C` while a chord prefix is pending cancels the pending chord instead of matching a binding. The cancellation key is consumed (does not insert text or trigger `chat:cancel`), except that interrupt safety is preserved by never entering chord state from exclusive tool-approval prompts.
- A pending chord expires after **1000 ms** of inactivity. On expiry, the next key is handled normally without chord state. Timeout expiration is evaluated in `ChatState` state transitions (input handling and the UI event-loop tick), never inside `render_*` (TEA rule).

## 15.3 Context-Aware Resolution

Flat "hardcoded global key first in some places, modal first in others" was StarCode's internal inconsistency: depending on which modal was open, `Ctrl+P` either toggled the palette, navigated search results, or got swallowed. The resolved policy is **one deterministic rule for whether `Ctrl+P` belongs to global dispatch**, with `Ctrl+X` chords intercepted before everything except `Ctrl+C`.

### Resolution order in `handle_key_event`

1. **`Ctrl+C` (Copy / Interrupt / Exit)** is checked first and always runs: it also clears any `pending_chord` so a chord can never delay interrupting a running turn.
2. **Key-probe mode (`/keybindings keys`)**: when active (5 s deadline or until `Esc`), `handle_key_event` formats and displays the raw `KeyEvent` via `current_status_line` and `push_toast`, consumes the key, and never mutates `textarea`, `palette_filter`, or executes bindings. `Esc` exits probe mode.
3. **`Ctrl+X` / chord interceptor** (`resolve_chord_step` against `state.pending_chord`):
   - Consumes a chord prefix (`Ctrl+X`) and its completing key (`Ctrl+X P`, `Ctrl+X Shift+P`, etc.) **before** modal handlers and single-key global bindings run. This is why `Ctrl+X P` works inside `InputModal`, `Palette`, `QuickOpen`, `GlobalSearch`, and suggestion overlays alike, and never types `'x'` or `'p'` into any field.
   - `Esc` while a chord is pending cancels and consumes `Esc` (no accidental draft-clearing side effects).
   - Non-matching second key cancels the chord and passes the second key through normal handling (e.g. `Ctrl+X` then `Enter` still submits). Neither `'x'` nor the prefix leaks into the textarea.
   - Chords do **not** start in exclusive `ToolConfirmation`, `InlineConfirm`, or `ModelConfirm` contexts so decision keys keep priority; `Ctrl+X` there falls through to the local context.
   - Timeout: 1000 ms, cleared both lazily inside `resolve_chord_step` and actively in the UI event-loop update phase (never in `render_*`), with UI loop `wait` capped to 50 ms while a chord is pending.
4. **Suggestion overlay local keys** (`Up`/`Down`/`Enter`/`Tab` via `map_key`): unchanged. `Ctrl+P` and `Ctrl+N` are deliberately **not** bound in `map_key` so `Ctrl+P` never changes behavior depending on whether an autocomplete popup happens to be visible.
5. **Modal stack pass-through** (`modal_input::handle_modal_key`):
   - Uses `keymap::should_pass_to_global(&runtime, state, key)` backed by the **current** effective runtime snapshot (not hardcoded `binding_for` ignoring user overrides).
   - When `Ctrl+P` is bound to `app:palette` (the default), pressing `Ctrl+P` in any modal passes through to `TogglePalette`: inside `Modal::Palette` it closes the palette; in other modals it switches to the command palette. It never leaks `'p'` into a modal filter box.
   - `Ctrl+N` has no default global binding, so it reaches the modal's local handler: list modals (`Palette`, `QuickOpen`, `GlobalSearch`, `HistorySearch`) all support `Ctrl+P`/`Ctrl+N` for selection up/down **when `Ctrl+P` is unbound via user keymap** (and `Ctrl+N` moves down out of the box). Users who prefer list-navigation `Ctrl+P` simply unbind `"app:palette": null`.
   - Other non-reserved global bindings (`Ctrl+O`, `Ctrl+T`, `Ctrl+Shift+F`, `Ctrl+S`, `Ctrl+G`, `F1`, `Alt+P` chords, etc.) pass through modals as before.
6. **Main input (`TextInput` / `Vim`)**: single-key global bindings resolve via `binding_for` (current snapshot), falling through to `handle_text_input` when unbound. With `app:palette` unbound, `Ctrl+P` reaches tui-textarea's `CursorMove::Up`.

## 15.4 User Keymap Configuration

Users can override or unbind bindings without editing source. Keymap settings live in `settings.json` under the top-level `"keymap"` key, or in a dedicated `keybindings.json`.

### File locations and precedence (low → high)

1. Built-in defaults (including `Ctrl+X` chords).
2. Global settings file: `~/.star/settings.json` (or `$STAR_CONFIG_DIR/settings.json`), field `"keymap"`.
3. Global dedicated file: `~/.star/keybindings.json` (or `$STAR_CONFIG_DIR/keybindings.json`). Format is `{ "bindings": { ... } }` or a direct map of action IDs to binding specs. Hot-reloaded by mtime check on the UI loop tick.
4. Project local settings (personal, git-ignored layer only): `.star/settings.local.json`, field `"keymap"`. Checked-in `.star/settings.json` is **not** trusted to remap user interface shortcuts (same trust principle as `defaultMode` in `settings_rules.rs`).

Higher layers merge **per action ID**. **Override semantics are complete replacement for that action:**
- A non-null string or non-empty array of strings **replaces the entire binding set** (direct keys and chords) for that action. Users who want `Ctrl+P` and `Alt+K` together write `["ctrl+p", "alt+k"]`.
- `null`, `"none"`, `""`, or `[]` **unbinds all bindings** for that action, returning its keys to local context handling (for example unbinding `app:palette` lets `Ctrl+P` reach tui-textarea for cursor-up).

### Schema

`"keymap"` is an object mapping an action ID to a binding spec:

```json
{
  "keymap": {
    "app:palette": ["ctrl+p", "ctrl+x p", "alt+k"],
    "app:quickOpen": ["ctrl+x shift+p", "alt+o"],
    "app:foldInput": "ctrl+x z"
  }
}
```

**Every `GlobalBinding` has a string action ID:**

| Action ID | `GlobalBinding` |
| --- | --- |
| `app:palette` | `TogglePalette` |
| `app:quickOpen` | `QuickOpen` |
| `app:transcript` | `ToggleTranscript` |
| `app:tasks` | `ToggleTasks` |
| `app:globalSearch` | `GlobalSearch` |
| `app:chatSearch` | `SearchChat` |
| `app:historySearch` | `HistorySearch` |
| `app:stash` | `StashPrompt` |
| `app:draftToMain` | `DraftToMain` |
| `app:interrupt` | `CopyOrInterrupt` |
| `app:exit` | `Exit` |
| `app:clearScreen` | `ClearScreen` |
| `app:paste` | `Paste` |
| `app:withdraw` | `WithdrawMessage` |
| `app:help` | `ToggleHelp` |
| `app:cycleMode` | `TogglePlanMode` |
| `app:foldInput` | `FoldInput` |
| `app:thinking` | `CycleThinking` |
| `app:theme` | `CycleTheme` |

### Key spec syntax

- Modifiers separated by `+`: `ctrl` (`control`), `alt` (`opt`, `option`, `meta`), `shift`, `super` (`cmd`, `meta` super where Kitty reports it — for portable shortcuts prefer `ctrl`/`alt`).
- Keys: single ASCII character (`a`–`z`, digits, punctuation) or named keys `enter`/`return`, `esc`/`escape`, `tab`, `space`, `up`, `down`, `left`, `right`, `backspace`, `delete`, `home`, `end`, `pageup`, `pagedown`, `f1`–`f12`.
- Chords are separated by spaces, with `ctrl+x` as the supported leader prefix by default: `"ctrl+x p"`, `"ctrl+x shift+p"`. Non-`ctrl+x` multi-stroke prefixes are supported by the generic chord matcher up to 2 strokes with a 1000 ms timeout, provided the prefix is a modified non-text key.
- **Explicit modifier matching:** `ctrl+p` matches only `CONTROL` (not `CONTROL|SHIFT` and not `CONTROL|ALT`), matching Claude Code and Gemini CLI semantics and preventing `Ctrl+Shift+P` from triggering `Ctrl+P`. Case of the letter is folded (`ctrl+P` == `ctrl+p` when shift is not specified). Legacy terminals sometimes deliver `Ctrl+Shift+P` as uppercase `Char('P')` with `CONTROL` only — the matcher accepts that for explicit `ctrl+shift+p` bindings.

### Validation and conflict handling

Loaded keymaps are validated into an immutable runtime snapshot; diagnostics are logged to `.star/logs/starcode_debug.log` and surfaced by `/keybindings`:

- **Hard-reserved keys rejected in user specs:** `ctrl+c`, `ctrl+d` (interrupt/exit safety), `ctrl+m` (= Enter in legacy encoding), `ctrl+i` (= Tab). Exception: an explicit entry for `app:interrupt` / `app:exit` may keep defaults.
- **Printable bare keys rejected** unless prefixed with `alt`/`ctrl`/`super`: a plain letter cannot be a global shortcut that breaks typing. Bare non-character keys like `f1`–`f12` are allowed.
- **Within the same effective scope, later/higher-priority bindings win** deterministically and a conflict warning is recorded naming both action IDs and the key spec.
- Prefix vs single-key collisions: if `ctrl+x` is configured both as a complete single-stroke binding and as a chord prefix, the chord definition wins and the single-key binding is reported as shadowed.

## 15.5 Terminal-Level Release Configuration (Out-of-Process Conflicts)

`/terminal-setup` and `/doctor` detect the terminal environment (`TERM_PROGRAM`, `TMUX`, `VSCODE_*`) and provide exact, copy-pasteable release instructions (and an optional guided apply with `.bak` backup for user `settings.json`).

### VS Code / Cursor / Windsurf integrated terminal

Preferred method (scoped to terminal integration, preserves VS Code shortcuts outside the terminal): add to VS Code `settings.json`:

```json
{
  "terminal.integrated.commandsToSkipShell": [
    "-workbench.action.quickOpen",
    "-workbench.action.quickOpenPreviousEditor",
    "-workbench.action.showCommands"
  ]
}
```

The `-` prefix removes a command from the skip list for that setting scope. Note: VS Code's `commandsToSkipShell` is merged per item across user/workspace settings; removing a default command from the skip list passes `Ctrl+P` to the terminal while keeping other workbench commands skipped. If a user-specific `commandsToSkipShell` array is not present, or if the key is still captured by an extension keybinding, use VS Code `keybindings.json` with `when` scoped to `terminalFocus`:

```json
[
  {
    "key": "ctrl+p",
    "command": "-workbench.action.quickOpen",
    "when": "terminalFocus"
  },
  {
    "key": "ctrl+shift+p",
    "command": "-workbench.action.showCommands",
    "when": "terminalFocus"
  }
]
```

This avoids modifying global VS Code behavior outside terminal focus. Do **not** bind `workbench.action.terminal.sendSequence` to arbitrary Ctrl chords when native pass-through suffices; `sendSequence` is only needed when VS Code/terminal transforms the chord.

### tmux / screen

- `tmux` itself does not bind `Ctrl+P` by default, but a user's custom `bind-key -n C-p ...` or plugin (e.g. vim-tmux-navigator, session switchers) intercepts root-table `C-p` (`-n` binds without prefix). Diagnosis: run `tmux list-keys | grep -E 'C-p|C-x'` (outside StarCode shell escaping, run via bash).
- Solutions:
  - Use the `Ctrl+X` chord alternative or a custom `keymap` binding that is not bound in tmux's root (`-n`) or prefix table.
  - If tmux uses `Ctrl+X` as its own prefix (uncommon, default is `Ctrl+B`), set StarCode leader chords to another prefix or `unbind-key -n C-x` in `~/.tmux.conf`.
  - Ensure tmux passes extended keys if using Kitty CSI-u features (`set -g extended-keys on` and `set -as terminal-features ',xterm*:extkeys'`), though basic `Ctrl+X <key>` chords work over legacy encoding without extended keys.

### macOS Option / Meta

`Alt+P` (FoldInput) may be delivered as a literal character (such as `π`) on macOS terminals without "Option as Meta" enabled. Use `Ctrl+X Z` or `/keybindings` to bind an alternative. StarCode enables Kitty keyboard protocol best-effort (`DISAMBIGUATE_ESCAPE_CODES | REPORT_EVENT_TYPES`), which makes `Alt`/`Shift` modifiers reliable on supporting terminals.

## 15.6 Diagnostics, Help, and Slash Command Integration

1. **`/keybindings` (existing command, upgraded):**
   - Always prints the **effective** keymap table from the live registry (action ID, direct/chord bindings, action description), replacing the hand-written stale markdown table in `src/commands/parity/core.rs`.
   - `/keybindings` with no arguments opens the help overlay and prints the effective keymap summary plus the global keybindings file path (`~/.star/keybindings.json`).
   - Subcommands:
     - `/keybindings` (or `/keybindings list`) — open help overlay and show effective table, active overrides/warnings, config paths, and terminal interception hints if running in VS Code/tmux.
     - `/keybindings check` — re-read config from disk immediately (hot reload), print validation warnings/errors and effective bindings.
     - `/keybindings init` — create `~/.star/keybindings.json` (or `$STAR_CONFIG_DIR/keybindings.json`) with a commented example template if absent (never overwrites an existing file).
     - `/keybindings keys` — enter a 5-second **keystroke probe** mode: shows a toast/status banner ("Press keys to inspect raw KeyEvent; Esc finishes"), and echoes the exact decoded `KeyEvent` (`code`, `modifiers`, `kind`) of each pressed key via `push_toast`. Pressing `Esc` exits probe mode. If pressing `Ctrl+P` produces no toast output in probe mode, the key was intercepted outside the process (VS Code / tmux / OS); if it appears, StarCode received it and the active context's keymap decides its action. This distinguishes the two failure layers empirically.
   - Four touchpoints rule for command changes (`src/commands/system.rs`, topic implementation, `src/commands/mod.rs`, non-`Pending` category): `keybindings` is already declared with `category: "Config"` and wired in `mod.rs` to `parity::keybindings`. Update its description to `"View, customize, or diagnose key bindings"`.

2. **Help overlay (`src/ui/components/help_popup.rs`):**
   - Continues to derive its "Control" section from `GLOBAL_BINDINGS`, but displays effective labels from the active keymap snapshot (for example `Ctrl+P / Ctrl+X P` by default, or the user's custom binding) instead of hardcoded `label()` strings.

3. **`/terminal-setup` (`src/commands/compat.rs`):**
   - Extends its existing shell-integration output with a **Keyboard shortcut conflicts** section tailored to `TERM_PROGRAM` and `TMUX`:
     - Under VS Code/Cursor/Windsurf: explains that `Ctrl+P` and `Ctrl+Shift+P` are skipped to the workbench by default, shows the exact `commandsToSkipShell` and `keybindings.json` snippets, and mentions `/keybindings keys` plus `Ctrl+X P`.
     - Under `TMUX`: shows `tmux list-keys` check command and `-n` root-table note, and mentions `Ctrl+X P` and custom keymap.
     - General: mentions `~/.star/keybindings.json` and `/keybindings init`.

4. **`/doctor` (`src/commands/doctor.rs::build_report`):**
   - Adds a `## Keybinding & Terminal Conflicts` section (shared by CLI `starcode doctor` and TUI `/doctor`) containing: detected terminal (`TERM_PROGRAM`, `TMUX`, kitty keyboard enhancement state), risk flags for `Ctrl+P` / `Ctrl+Shift+P`, effective non-default overrides/warnings from keymap files, and the terminal release snippets.

## 15.7 Code Map (Integration Points)

- `src/ui/events/keymap.rs`
  - Key spec parser (`KeyStroke { code: KeyCode, modifiers: KeyModifiers }`), chord representation (`Vec<KeyStroke>`, 1 or 2 strokes), `KeymapConfig` loader & validator, runtime snapshot (`Arc<RwLock<KeymapRuntime>>` or global `OnceLock<RwLock<...>>` for the process-wide UI keymap, reloaded by `/keybindings check` and file-mtime polling in the UI loop).
  - Pure resolver functions taking an explicit `&KeymapRuntime` so unit tests inject data without touching global process state (`binding_for_in(runtime, key)`, plus thin global wrappers `binding_for`, `is_global_key`, `is_global_key_for_state` preserving existing call sites).
  - Context-aware modal pass-through helper `should_pass_to_global(state, key)` replacing the flat `is_global_key` check in `modal_input::handle_modal_key`, so modal `Ctrl+P`/`Ctrl+N` navigation is honored while `Ctrl+X` chords pass through.
  - `map_key` intentionally does not bind `Ctrl+P`/`Ctrl+N`, keeping `Ctrl+P` consistently global.
- `src/ui/events/input/mod.rs`
  - Chord interceptor state on `ChatState` (`pending_chord: Option<(Vec<KeyStroke>, Instant)>` or in `KeymapRuntime`? **Must be per-`ChatState`** on `ChatState` to respect TEA single-state ownership and avoid cross-test races). A `tick_chord_timeout` method on `ChatState` (called in the UI loop alongside `tick_thinking_collapse`, plus checked at the start of `handle_key_event`) clears expired chords in state transitions.
  - In `handle_key_event`: chord interception runs after `Ctrl+C` copy/interrupt handling and before `handle_modal_key` / global binding dispatch, with guards: never start chords when `KeyContext::of(state)` is `ToolConfirmation` or `InlineConfirm` or `ModelConfirm`; never swallow `Ctrl+C` or `Esc` (they cancel pending chord).
  - Suggestion overlay (`KeyContext::SuggestionOverlay`) resolves `Ctrl+P`/`Ctrl+N` navigation before global `Ctrl+P` palette dispatch (chords like `Ctrl+X P` still open the palette).
- `src/ui/events/modal_input.rs`
  - Uses context-aware pass-through (`should_pass_to_global`).
  - Palette `Ctrl+P` closes palette when filter/history are empty, otherwise `move_up`; `Ctrl+N` moves down. GlobalSearch/QuickOpen/HistorySearch `Ctrl+P`/`Ctrl+N` navigate their lists.
- `src/ui/state/store/mod.rs`
  - Fields: `pub pending_chord: Option<(Vec<String>, std::time::Instant)>` (string-formatted chord steps for display and comparison) and `pub key_probe_until: Option<std::time::Instant>` for `/keybindings keys` probe mode.
- `src/ui/app/runtime/mod.rs`
  - On tick: checks chord timeout expiry and periodic keymap file mtime check; wakes up within 100 ms when a chord is pending (`wait` duration cap) so timeout clears promptly and redraws the hint.
  - Renders chord-pending hint in the always-visible status line area (`status_line` / footer) — not only the processing spinner — so the user sees `Ctrl+X … (Esc to cancel)` immediately on press.
- `src/commands/parity/core.rs` (`keybindings`), `src/commands/compat.rs` (`terminal_setup`), `src/commands/doctor.rs` (`build_report`).
- `i18n/en-US.json` and `i18n/zh-CN.json`: new keys for chord hint, probe hint/results, and new help descriptions if labels change. Slash command output text uses English per repository convention (`CLAUDE.md`).

## 15.8 Acceptance Criteria and Verification

1. **No out-of-process overclaiming:** documentation and command outputs explicitly state that Kitty protocol and in-app keymaps cannot override VS Code skip-shell or tmux root bindings; only terminal release config or a different StarCode binding solves those.
2. **`Ctrl+X P` works in default environments** from main input, with suggestion overlay open, inside `GlobalSearch`/`QuickOpen`/`InputModal`, and toggles the command palette open and closed.
3. **No text leakage from chords:** `Ctrl+X P` inserts neither `'x'` nor `'p'` into `state.input` or `textarea.lines()`; pressing `Ctrl+X` then an unbound non-chord key (like `'x'`) either performs legacy cut or falls through cleanly, with no stray literal `'x'`.
4. **Interrupt safety:** `Ctrl+C` during a pending chord cancels the chord and still sends `AgentRequest::Abort`; chords are not started in tool-approval prompts.
5. **Context behavior:**
   - With a suggestion overlay visible, `Ctrl+P` opens the command palette consistently (never types `'p'` into input).
   - In `GlobalSearch`, `QuickOpen`, and `InputModal`, `Ctrl+P` (default bound to `app:palette`) opens/toggles the command palette and never types `'p'` into a filter or secret field; `Ctrl+N` moves selection down in list modals. When `app:palette` is unbound via user keymap, `Ctrl+P` inside list modals moves selection up (`Ctrl+N` moves down).
   - With no overlay/modal active and `app:palette` unbound via user keymap, `Ctrl+P` is delivered to tui-textarea (cursor up) rather than being swallowed.
6. **User overrides & unbinding:**
   - Binding `"app:palette": ["alt+k"]` makes `Alt+K` toggle palette (when no exclusive dialog is active) and replaces all default bindings of `app:palette` (so `Ctrl+P` is no longer a global binding and reaches tui-textarea instead). Writing `["ctrl+p", "ctrl+x p", "alt+k"]` keeps both defaults and adds `Alt+K`.
   - `"app:palette": null` (or `[]`, `"none"`) unbinds all bindings for that action completely.
   - Reserved keys (`ctrl+c`, `ctrl+d`, `ctrl+m`, `ctrl+i`, bare printable letters) in user specs are rejected with a warning and ignored (defaults for that action are kept).
   - Project `.star/settings.json` cannot override keymap; `.star/settings.local.json` can.
7. **Diagnostics:**
   - `/keybindings keys` echoes `KeyEvent` debug info for keys received and exits on `Esc`.
   - `/terminal-setup` and `/doctor` output VS Code `commandsToSkipShell` / `keybindings.json` snippets under `TERM_PROGRAM=vscode`, and tmux guidance under `TMUX`.
8. **Verification gates:**

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo test --lib ui::events::keymap -- --test-threads=1
cargo test --lib ui::events::input -- --test-threads=1
cargo test --lib commands:: -- --test-threads=1
cargo test --lib core::i18n -- --test-threads=1
cargo test --lib -- --test-threads=1
```

# StarCode CLI

**[English](#english) · [简体中文](./README.md)**

<p align="center">
  <img src="https://img.shields.io/badge/version-0.4.0-blue" alt="version">
  <img src="https://img.shields.io/badge/rust-2021-orange" alt="rust edition">
  <img src="https://img.shields.io/badge/license-PolyForm--Noncommercial--1.0.0-blue" alt="license">
  <img src="https://img.shields.io/badge/platform-cross--platform-lightgrey" alt="platform">
</p>

## English

A conversational AI coding agent that runs in your terminal — written in 100% Rust, modeled on Claude Code. Built on ratatui 0.30 + crossterm + tokio, and talks to OpenAI-compatible and Anthropic-style providers.

### Features

- **Multi-Provider** — OpenAI, Anthropic, and any OpenAI-compatible endpoint. Per-provider credentials with a provider store, switchable at runtime.
- **Interactive TUI** — streaming responses, diffs, syntax highlighting, themes, mouse support, `@` file-mention completion, and clipboard image paste (`Ctrl+V`, or `Ctrl+Alt+V` when the terminal intercepts it).
- **Headless & Integration Mode** — `-p` runs a single prompt and returns JSONL, plain text, or a `stream-json` event stream; `mcp serve` exposes read-only retrieval tools to external harnesses.
- **Rich Toolchain** — file read/write/precise edit, notebooks, shell with background tasks, ripgrep search, AST-aware codebase search, project/repo maps, git insight, sub-agents, todos and task management, workflows, cron, git worktrees, MCP servers.
- **Permissions** — `auto` (the default) combines local guardrails with an independent AI safety classifier; `default`, `acceptEdits`, `plan`, `bypassPermissions` and `dontAsk` give finer control.
- **Project Context** — instructions are picked up and merged from `STAR.md` / `STARCODE.md` / `CLAUDE.md` / `AGENTS.md` in your project and parent directories, with `@path` imports.
- **Sessions** — save, resume, and manage conversation history.
- **Internationalization** — English and Chinese UI.
- **Cross-Platform** — Linux, macOS, and Windows.

### Installation

#### Pre-built Binaries (Recommended)

**Linux / WSL / macOS**

```bash
curl -fsSL https://raw.githubusercontent.com/xyz1o2/starcode-cli/dev-m/install-binary.sh | sh
```

**Windows** (PowerShell)

```powershell
irm https://raw.githubusercontent.com/xyz1o2/starcode-cli/dev-m/install-binary.ps1 | iex
```

The script detects your platform, downloads the matching archive from the latest release, verifies its SHA-256 checksum against `SHA256SUMS.txt`, and installs `starcode-cli` into `~/.cargo/bin` (Windows: `%USERPROFILE%\.cargo\bin`) with the `sc` / `starcode` aliases next to it.

| Platform          | Archive                                                        |
| ----------------- | -------------------------------------------------------------- |
| Linux x86_64      | `x86_64-unknown-linux-gnu`, or `x86_64-unknown-linux-musl` (static — also runs on Alpine) |
| Linux ARM64       | `aarch64-unknown-linux-gnu`, or `aarch64-unknown-linux-musl` (static) |
| macOS Intel       | `x86_64-apple-darwin`                                          |
| macOS Apple Silicon | `aarch64-apple-darwin`                                       |
| Windows x64       | `x86_64-pc-windows-msvc.zip`                                   |
| Windows ARM64     | `aarch64-pc-windows-msvc.zip`                                  |

> **WSL:** the script installs into the Linux side — `~/.cargo/bin` lands on the WSL `PATH`, not the Windows one.

If `~/.cargo/bin` is not on your `PATH` yet:

```bash
echo 'export PATH="$HOME/.cargo/bin:$PATH"' >> ~/.bashrc   # zsh: ~/.zshrc
```

To pin a specific version instead of latest, download its archive from the [Releases](https://github.com/xyz1o2/starcode-cli/releases) page, extract it, and put `starcode-cli` (`starcode-cli.exe` on Windows) on your `PATH`.

#### From Source

```bash
git clone https://github.com/xyz1o2/starcode-cli.git
cd starcode-cli

./install.sh          # Windows: .\install.ps1 or .\install.bat
```

`install.sh` builds **one** binary (`starcode-cli`) and symlinks two aliases next to it in `~/.cargo/bin`, so all three start the same program:

```bash
sc              # short form
starcode
starcode-cli
```

> Note: `cargo build --release` on its own only gives you the `starcode-cli` name — the `sc` / `starcode` aliases are created by the install script.

> **WSL note:** if a brand-new terminal says `cargo 不在 PATH` (cargo not on PATH) right after a Rust install succeeded, run `source ~/.cargo/env` or add `$HOME/.cargo/bin` to PATH — rustup only wires the PATH for future shells via your rc files.

#### Using Cargo

```bash
cargo install --git https://github.com/xyz1o2/starcode-cli.git starcode-cli
```

### Quick Start

#### 1. Set up your API key

```bash
# Option 1: Environment variable
export STAR_API_KEY="your-api-key"

# Option 2: Config file (see "Configuration" below)

# Option 3: One-off CLI flag
sc -k "your-api-key"
```

#### 2. Start an interactive session

```bash
sc                                    # interactive TUI
sc "Explain the structure of this project"   # with an initial message
```

#### 3. Go headless for scripting

```bash
sc -p "What files are in the current directory?"
sc -p "List all Rust files" --output-format text
sc -p "Fix the failing tests" --output-format stream-json   # full event stream for external harnesses
```

### Configuration

Credentials and model settings resolve in this order (first wins): in-session override → CLI flag → `STAR_*` env vars → `ANTHROPIC_*` env vars → provider store → user settings file.

#### User settings — `~/.star/user-settings.json`

```jsonc
{
  "apiKey": "your-api-key",
  "baseUrl": "https://api.openai.com/v1",
  "defaultModel": "gpt-5",
  "isOpenAICompatible": true,
  "uiLanguage": "en",            // "en" | "zh"
  "thinkingEffort": "medium",
  "outputStyle": "default",
  "contextWindow": 200000
}
```

#### Project settings — `.star/settings.json`

Searched from the current directory **upwards** to the project root (`.jsonc` with comments is supported). This is where shared, checked-in configuration lives. Global settings live at `~/.star/settings.json`.

#### Environment variables

| Variable                 | Purpose                            |
| ------------------------ | ---------------------------------- |
| `STAR_API_KEY`           | API key                            |
| `STAR_BASE_URL`          | Custom API base URL                |
| `STAR_MODEL`             | Default model                      |
| `STAR_CONTEXT_WINDOW`    | Context window size                |
| `STAR_AUTO_COMPACT`      | Auto-compaction switch             |
| `STAR_LLM_TIMEOUT`       | LLM request timeout                |
| `STAR_TOOL_TIMEOUT_SECS` | Tool execution timeout             |
| `STAR_PROMPT_DIR`        | Custom system-prompt directory     |
| `STAR_LOG_DIR`           | Relocate the log directory         |
| `STAR_LOG_ENABLED`       | Set to `0` to disable file logging |

#### Project instructions

StarCode merges instructions from the project root and parent directories, in this order: `STAR.md`, `STARCODE.md`, `CLAUDE.md`, `.claude/CLAUDE.md`, `CLAUDE.local.md`, and (when no `CLAUDE.md` is present) `AGENTS.md`. `AGENTS.override.md` in a directory replaces the other candidates in that directory. `@path` lines in instruction files are expanded in place with the imported file's contents (with a recursion depth limit). Total injected context is capped at 8000 characters by default (`STAR_PROJECT_CONTEXT_MAX_CHARS` overrides it). `starcode init` scaffolds a minimal `AGENTS.md` offline; use the interactive `/init` for full project analysis.

### Commands

#### Interactive mode

```bash
starcode                              # start interactive session
starcode -d /path/to/project          # working directory
starcode -c                           # continue the most recent session (--continue)
starcode --resume                     # resume the latest session
starcode --resume <session-id>        # resume a specific session
starcode --permission-mode acceptEdits   # file edits run without asking
starcode --dangerously-skip-permissions   # skip all prompts (dangerous!)
```

#### Headless mode

```bash
starcode -p "Your prompt here"
starcode -p "Your prompt" --output-format jsonl         # default: one final chat entry per line
starcode -p "Your prompt" --output-format text          # plain text
starcode -p "Your prompt" --output-format stream-json   # one event per line, ending with result
starcode -p "Your prompt" --max-turns 50 --max-tool-rounds 400
```

#### Subcommands

```bash
starcode init                          # scaffold a minimal AGENTS.md offline (use interactive /init for full analysis)
starcode doctor                        # diagnose config, credentials, toolchain, logs
starcode mcp add <name> --command <cmd> --args "<args>"   # register an MCP server
starcode mcp install <npm-package>     # install and register an npm MCP server
starcode mcp list                      # list configured servers
starcode mcp remove <name>             # remove a server
starcode git commit-and-push           # AI-generated commit message and push
```

#### Permission modes

```bash
starcode --permission-mode auto        # default: safe ops run free, dangerous ones still ask
starcode --permission-mode default     # read-only tools run free; writes and commands ask
starcode --permission-mode acceptEdits # also run file edits and read-only shell commands
starcode --permission-mode plan        # read-only; plans before touching anything
starcode --permission-mode dontAsk     # never prompt; anything that would ask is denied (CI/headless)
starcode --permission-mode bypassPermissions  # run everything without asking (dangerous!)
```

`auto`, `default`, `acceptEdits`, `plan`, `bypassPermissions` and `dontAsk` are
first-class modes. `yolo` is an accepted alias for `bypassPermissions`, and
`--approval-mode` is an alias for `--permission-mode`. `Shift+Tab` cycles through
the common modes in the TUI. An explicit `deny` rule in `settings.json` beats
every mode, including `bypassPermissions`; an explicit `ask` rule still forces a
prompt in every mode except `bypassPermissions` (under `dontAsk` it becomes a
denial).

`auto` is the default. Read-only tools run without a prompt; anything the local
guardrails cannot judge goes to an **AI safety classifier** that decides
allow / deny / ask, with the conversation as context. `sudo`, `rm -rf /`,
`curl … | bash`, `git push --force` and writes to system paths are blocked
locally and never reach the model. If the classifier is unavailable, unsure, or
the model contradicts itself, the action falls back to asking you. Untrusted
folders fall back to `default`.

| Env | Effect |
|---|---|
| `STAR_AUTO_MODE_CLASSIFIER=0` | Disable the classifier; keep local guardrails only |
| `STAR_AUTO_MODE_CLASSIFIER_MODEL` | Model to classify with (default: the configured `small_fast_model`) |
| `STAR_AUTO_MODE_CLASSIFIER_TIMEOUT` | Per-call timeout in seconds (default: 10) |
| `STAR_AUTO_MODE_CLASSIFIER_BREAKER_THRESHOLD` | Consecutive failures before the circuit breaker opens (default: 3) |
| `STAR_AUTO_MODE_CLASSIFIER_BREAKER_COOLDOWN` | Breaker cooldown in seconds (default: 60) |

`/permissions classifier` shows how many calls were allowed, denied, or escalated
to you.

#### Slash commands in the TUI

300+ slash commands are available, grouped into Automation, Tools, Session, Config, Security, Git, Debug, MCP, Memory, and more. Type `/` to browse them, and `/help` for the full list. Type `@` to complete and reference workspace files.

### Built-in Tools

| Tool                                                  | What it does                                                                          |
| ----------------------------------------------------- | ------------------------------------------------------------------------------------- |
| `Read` / `ReadManyFiles` / `Write` / `Edit` / `MultiEdit` / `SmartEdit` | File reading and precise editing (SmartEdit repairs malformed edits with an LLM pass) |
| `NotebookRead` / `NotebookEdit`                       | Jupyter notebook support                                                              |
| `Bash` / `BashTaskOutput` / `KillShell`               | Shell execution and background shell session management                               |
| `Grep` / `Glob` / `LS` / `LSP`                        | ripgrep-backed search, file patterns, directory listing, and LSP                      |
| `CodebaseSearch` / `ProjectMap` / `RepoMap` / `NextEdit` | AST-aware lexical search over the codebase (BM25-style + RRF fusion, not embedding) and code navigation |
| `Agent` / `SendMessage`                               | Spawn and steer sub-agents                                                            |
| `TodoWrite` / `TaskList` / `TaskGet` / `TaskUpdate` / `TaskOutput` / `TaskStop` | Todo and task management                                                              |
| `AskUserQuestion`                                     | Ask the user a question and wait for the answer                                       |
| `EnterPlanMode` / `ExitPlanMode`                      | Plan-mode control                                                                     |
| `EnterWorktree` / `ExitWorktree`                      | Isolated git worktrees                                                                |
| `WebSearch` / `WebFetch`                              | Web search and page fetching                                                          |
| `GitInsight` / `GitRewind` / `GitCommitAttribution` / `GitAutofixPr` / `GitPrSubscribe` / `GhPrComments` / `SuggestPr` | Git history, rewind, and GitHub PR context                                            |
| `CronCreate` / `CronList` / `CronDelete`              | Scheduled tasks                                                                       |
| `BackgroundTask` / `ScheduleWakeup` / `RemoteTrigger` / `Wait` / `Monitor` | Background and deferred execution                                                     |
| `Memory` / `Skill` / `ToolSearch` / `WorkflowTool` / `SelfConfig` / `Snip` / `Brief` | Persistent agent memory, skill invocation, tool discovery, workflows, and self-config  |
| `McpListServers` / `McpListTools` / `McpToolInfo` / `McpSearchTools` / `McpRefresh` / `McpRestartServer` / `McpListResources` / `McpReadResource` / `McpListPrompts` / `McpGetPrompt` / `McpAuth` | MCP server, tool, resource, and prompt management                                     |

Plus any tools contributed by configured MCP servers.

For verification, the agent reads project instructions and build/test/lint configuration,
selects commands relevant to the changed scope, and runs them through `Bash`. No language
or check-before-test order is imposed. It reports commands, actual exit codes, scope, and
checks not run with reasons; unavailable or unfinished checks are not passes.

### MCP Support

StarCode supports the Model Context Protocol for extensible toolchains:

```bash
starcode mcp add filesystem --command npx --args "-y @modelcontextprotocol/server-filesystem /path/to/dir"
starcode mcp install @modelcontextprotocol/server-memory
starcode mcp list
starcode mcp status
starcode mcp remove filesystem
```

Import/export (Windsurf format), `mcp refresh`, and `mcp tools|desc|schema [server]`
for discovered tools are also available.

`starcode mcp serve` exposes a narrow read-only MCP server (`search_code` and
`trace_call_chain`) for external harnesses; it is not the full agent tool set.
Outbound MCP calls use cancellable request handles with a 60-second default
timeout; an in-flight request can be cancelled by id via `notifications/cancelled`.

### Development

```bash
cargo check --all-targets      # fastest correctness gate — use while iterating
cargo build --release          # → target/release/starcode-cli
cargo test --workspace --lib -- --test-threads=1   # unit tests live inside src/; gates in CLAUDE.md
cargo fmt --all -- --check     # blocking CI gate; see CLAUDE.md for the authoritative gate list
cargo clippy --workspace --all-targets   # advisory only; large pre-existing warning backlog, no -D warnings in CI
```

Building needs `cmake`, `pkg-config`, and a C compiler, because `rustls` defaults
to `aws-lc-rs`, which compiles C and assembly:

```bash
sudo apt-get install -y cmake pkg-config build-essential
```

Releases are tag-driven — bump `version` in `Cargo.toml`, then
`git tag vX.Y.Z && git push origin main --tags` (see the `release.yml` workflow).

#### Project structure

```
starcode-cli/
├── src/
│   ├── main.rs         # process entry
│   ├── lib.rs          # library root
│   ├── entry.rs        # CLI parsing, subcommands, headless path, TUI bootstrap
│   ├── agent/          # agent core, turn loop, compaction, tool routing, model fallback
│   ├── commands/       # slash commands, CLI subcommands, and dispatch
│   ├── core/           # config, tools, policy, context engine, confirmation bus, i18n
│   ├── llm/            # LLM clients, streaming, and retries
│   ├── runtime/        # UI ↔ Agent protocol and the runtime seam
│   ├── tools/          # heavier tool implementations (search, smart edit, git, lsp)
│   ├── types/          # shared types
│   ├── ui/             # terminal UI (ratatui): state, components, services, events
│   └── utils/          # logging, paths, project context, misc
├── i18n/               # translations
├── scripts/            # TUI/PTY regression scripts
├── .github/workflows/  # ci.yml (check/test/build) + release.yml (tag → multi-platform release)
├── docs/               # alignment baselines and design docs (claude-code-alignment.md, etc.)
├── install.sh / .ps1 / .bat        # build and install from source
├── install-binary.sh / .ps1        # pre-built binary installer (README's recommended entry)
└── Cargo.toml
```

#### Debugging the TUI

You can't `println!` from a TUI. File logging is **on by default** and writes to `.star/logs/starcode_debug.log` and `.star/logs/agent.log`. Set `STAR_LOG_DIR` to relocate them, or `STAR_LOG_ENABLED=0` to disable. If the app starts but the loading screen never clears, `starcode doctor` reports what's wrong without launching the TUI.

### Troubleshooting

**API key not found** — `echo $STAR_API_KEY`, check `~/.star/user-settings.json`, or run `starcode doctor`.

**Build fails** — make sure Rust is installed (`rustc --version`), then `rustup update` and `cargo clean && cargo build --release`.

**Stuck on the loading screen** — startup failures don't crash, they hang the loading view. Check `.star/logs/agent.log` for `[INIT]` breadcrumbs, or run `starcode doctor`.

### Contributing

1. Fork the repository
2. Create a feature branch (`git checkout -b feature/amazing-feature`)
3. Commit your changes (`git commit -m 'Add amazing feature'`)
4. Push to the branch (`git push origin feature/amazing-feature`)
5. Open a Pull Request

### Acknowledgments

- Built with [Rust](https://www.rust-lang.org/)
- Terminal UI powered by [Ratatui](https://github.com/ratatui/ratatui)
- LLM integration via [Rig](https://github.com/0xPlaygrounds/rig)
- MCP support following the [Model Context Protocol](https://modelcontextprotocol.io/)

### Support

- [Report Issues](https://github.com/xyz1o2/starcode-cli/issues)
- [Discussions](https://github.com/xyz1o2/starcode-cli/discussions)

### License

[PolyForm Noncommercial 1.0.0](./LICENSE)

---

<p align="center">
  Made by <a href="https://github.com/xyz1o2">xyz1o2</a>
</p>

<p align="center">
  <a href="https://github.com/xyz1o2/starcode-cli/stargazers">
    <img src="https://img.shields.io/github/stars/xyz1o2/starcode-cli?style=social" alt="Stars">
  </a>
  <a href="https://github.com/xyz1o2/starcode-cli/network/members">
    <img src="https://img.shields.io/github/forks/xyz1o2/starcode-cli?style=social" alt="Forks">
  </a>
</p>

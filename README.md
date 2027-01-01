# StarCode CLI

**[English](./README.md) · [简体中文](./README.zh-CN.md)**

<p align="center">
  <img src="https://img.shields.io/badge/version-0.4.0-blue" alt="version">
  <img src="https://img.shields.io/badge/rust-2021-orange" alt="rust edition">
  <img src="https://img.shields.io/badge/license-PolyForm--Noncommercial--1.0.0-blue" alt="license">
  <img src="https://img.shields.io/badge/platform-cross--platform-lightgrey" alt="platform">
</p>

![StarCode CLI TUI](./image.png)

## English

A terminal TUI conversational AI coding assistant — written in 100% Rust, built on ratatui 0.30 + crossterm + tokio, and supporting OpenAI-compatible and Anthropic-style model providers.

### Features

- **Multi-Provider** — Supports OpenAI, Anthropic, and any compatible third-party endpoint; manages multiple credential sets and can switch models at runtime.
- **Interactive TUI** — Streaming output, diff preview, syntax highlighting, multiple themes, mouse support, `@` file-mention completion, and clipboard image paste (`Ctrl+V`, or `Ctrl+Alt+V` when the terminal intercepts it).
- **Headless & Integration Mode** — `-p` runs a single prompt and returns JSONL / plain text / a `stream-json` event stream; `mcp serve` exposes read-only retrieval tools.
- **Rich Toolchain** — File read/write and precise editing, Notebook, shell and background tasks, ripgrep search, AST-aware codebase search, project/repo maps, Git insights, subagents, todos and task management, workflows, scheduled tasks, git worktrees, and MCP servers.
- **Permissions** — The default `auto` mode combines local guardrails with an independent AI safety classifier; `default`, `acceptEdits`, `plan`, `bypassPermissions`, and `dontAsk` provide finer-grained control.
- **Subagents** — Supports Explore and other subagents.
- **Project Conventions** — The model inspects the project root and reads the convention files relevant to the task (`STAR.md`, `STARCODE.md`, `AGENTS.md`, `CLAUDE.md`, README, build/test configuration); no convention file is auto-loaded or injected.
- **Session Management** — Save, resume, and manage conversation history.
- **Internationalization** — Chinese and English UI display.
- **Cross-Platform** — Linux, macOS, and Windows.

### Installation

#### Pre-built Binaries (Recommended)

**Option 1: Package managers (TBD)**

npm / bun / brew / cargo installation is not available yet; please use the install script below for now.

**Option 2: Install script**

**Linux / WSL / macOS**

```bash
curl -fsSL https://raw.githubusercontent.com/xyz1o2/starcode-cli/sc-dev-m/install-binary.sh | sh
```

**Windows** (PowerShell)

```powershell
irm https://raw.githubusercontent.com/xyz1o2/starcode-cli/sc-dev-m/install-binary.ps1 | iex
```

The script detects your platform, verifies the release package, and installs `starcode-cli` into `~/.cargo/bin` (creating the `sc` / `starcode` aliases as well).

#### From Source (Development)

```bash
git clone https://github.com/xyz1o2/starcode-cli.git
cd starcode-cli

./install.sh          # Windows: .\install.ps1 or .\install.bat
```

#### Install via Cargo

```bash
cargo install --git https://github.com/xyz1o2/starcode-cli.git starcode-cli
```

### Contributing

1. Fork this repository
2. Create a feature branch (`git checkout -b feature/amazing-feature`)
3. Commit your changes (`git commit -m 'Add amazing feature'`)
4. Push the branch (`git push origin feature/amazing-feature`)
5. Open a Pull Request

### Acknowledgments

- Built with [Rust](https://www.rust-lang.org/)
- Terminal UI powered by [Ratatui](https://github.com/ratatui/ratatui)
- LLM integration via [Rig](https://github.com/0xPlaygrounds/rig)
- MCP support follows [Model Context Protocol](https://modelcontextprotocol.io/)

### Support

- [Issue Tracker](https://github.com/xyz1o2/starcode-cli/issues)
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

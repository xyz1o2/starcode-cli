# StarCode CLI

**[简体中文](#简体中文) · [English](./README.en.md)**

<p align="center">
  <img src="https://img.shields.io/badge/version-0.4.0-blue" alt="version">
  <img src="https://img.shields.io/badge/rust-2021-orange" alt="rust edition">
  <img src="https://img.shields.io/badge/license-PolyForm--Noncommercial--1.0.0-blue" alt="license">
  <img src="https://img.shields.io/badge/platform-cross--platform-lightgrey" alt="platform">
</p>

## 简体中文

一个跑在终端里的对话式 AI 编程助手 —— 100% Rust 编写，对标 Claude Code。基于 ratatui 0.30 + crossterm + tokio，支持 OpenAI 兼容与 Anthropic 风格的各类模型提供商。

### 特性

- **多模型提供商** —— 支持 OpenAI、Anthropic 及任意 OpenAI 兼容端点；provider store 管理多套凭证，运行时可切换模型。
- **交互式 TUI** —— 流式输出、diff 预览、语法高亮、多套主题、鼠标操作、`@` 文件提及补全，支持从剪贴板粘贴图片（`Ctrl+V`，终端占用该组合键时用 `Ctrl+Alt+V`）。
- **无头与集成模式** —— `-p` 单次提问输出 JSONL / 纯文本 / `stream-json` 事件流；`mcp serve` 对外暴露只读检索工具。
- **丰富工具链** —— 文件读写与精确编辑、Notebook、Shell 与后台任务、ripgrep 搜索、AST 感知的代码库搜索、项目/仓库地图、Git 洞察、子 Agent、待办与任务管理、工作流、定时任务、git worktree、MCP 服务器。
- **权限系统** —— 默认 `auto` 档位用本地护栏加独立 AI 安全分类器裁决；`default`、`acceptEdits`、`plan`、`bypassPermissions`、`dontAsk` 提供更细粒度控制。
- **项目上下文** —— 自动读取并合并项目及上层目录中的 `STAR.md` / `STARCODE.md` / `CLAUDE.md` / `AGENTS.md`，支持 `@path` 导入。
- **会话管理** —— 保存、恢复和管理对话历史。
- **国际化** —— 支持中文和英文界面。
- **跨平台** —— Linux、macOS、Windows。

### 安装

#### 预编译二进制（推荐）

**Linux / WSL / macOS**

```bash
curl -fsSL https://raw.githubusercontent.com/xyz1o2/starcode-cli/dev-m/install-binary.sh | sh
```

**Windows**（PowerShell）

```powershell
irm https://raw.githubusercontent.com/xyz1o2/starcode-cli/dev-m/install-binary.ps1 | iex
```

脚本会自动识别平台，从最新 Release 下载对应的压缩包，用 `SHA256SUMS.txt` 校验 SHA-256，然后把 `starcode-cli` 装进 `~/.cargo/bin`（Windows: `%USERPROFILE%\.cargo\bin`），并在旁边建好 `sc` / `starcode` 别名。

| 平台 | 压缩包 |
| ---- | ------ |
| Linux x86_64 | `x86_64-unknown-linux-gnu`，或 `x86_64-unknown-linux-musl`（静态，Alpine 也能跑） |
| Linux ARM64 | `aarch64-unknown-linux-gnu`，或 `aarch64-unknown-linux-musl`（静态） |
| macOS Intel | `x86_64-apple-darwin` |
| macOS Apple Silicon | `aarch64-apple-darwin` |
| Windows x64 | `x86_64-pc-windows-msvc.zip` |
| Windows ARM64 | `aarch64-pc-windows-msvc.zip` |

> **WSL**：脚本装的是 Linux 侧 —— `~/.cargo/bin` 进的是 WSL 的 `PATH`，不是 Windows 的。

`~/.cargo/bin` 不在 `PATH` 里时：

```bash
echo 'export PATH="$HOME/.cargo/bin:$PATH"' >> ~/.bashrc   # zsh: ~/.zshrc
```

想锁定特定版本而不是最新：去 [Releases](https://github.com/xyz1o2/starcode-cli/releases) 页面下载对应压缩包，解压后把 `starcode-cli`（Windows 为 `starcode-cli.exe`）放到 `PATH` 上即可。

#### 从源码安装

```bash
git clone https://github.com/xyz1o2/starcode-cli.git
cd starcode-cli

./install.sh          # Windows: .\install.ps1 或 .\install.bat
```

`install.sh` 只构建**一个**二进制（`starcode-cli`），然后在 `~/.cargo/bin` 里建立两个符号链接别名，所以下面三个名字启动的是同一个程序：

```bash
sc              # 简写
starcode
starcode-cli
```

> 注意：直接 `cargo build --release` 只会得到 `starcode-cli` 这个名字，`sc` / `starcode` 别名由安装脚本创建。

> **WSL 提示**：装完 Rust 后新开终端如果提示 `cargo 不在 PATH`，执行 `source ~/.cargo/env`，或把 `$HOME/.cargo/bin` 加进 PATH —— rustup 只会往 rc 文件里写新终端用的 PATH，当前会话需要手动 source。

#### 通过 Cargo 安装

```bash
cargo install --git https://github.com/xyz1o2/starcode-cli.git starcode-cli
```

### 快速开始

#### 1. 配置 API Key

```bash
# 方式一：环境变量
export STAR_API_KEY="your-api-key"

# 方式二：配置文件（见下方「配置」）

# 方式三：一次性 CLI 参数
sc -k "your-api-key"
```

#### 2. 启动交互式会话

```bash
sc                                    # 交互式 TUI
sc "解释一下这个项目的结构"                    # 带初始消息启动
```

#### 3. 无头模式（脚本化）

```bash
sc -p "当前目录下有哪些文件？"
sc -p "列出所有 Rust 文件" --output-format text
sc -p "修复失败的测试" --output-format stream-json   # 完整事件流，供外部 harness 使用
```

### 配置

凭证与模型设置按以下优先级解析（前者优先）：会话内覆盖 → CLI 参数 → `STAR_*` 环境变量 → `ANTHROPIC_*` 环境变量 → provider store → 用户配置文件。

#### 用户配置 —— `~/.star/user-settings.json`

```jsonc
{
  "apiKey": "your-api-key",
  "baseUrl": "https://api.openai.com/v1",
  "defaultModel": "gpt-5",
  "isOpenAICompatible": true,
  "uiLanguage": "zh",            // "en" | "zh"
  "thinkingEffort": "medium",
  "outputStyle": "default",
  "contextWindow": 200000
}
```

#### 项目配置 —— `.star/settings.json`

从当前目录**向上**逐级查找到项目根目录（支持带注释的 `.jsonc`）。共享的、需要纳入版本管理的配置放这里。全局配置位于 `~/.star/settings.json`。

#### 环境变量

| 变量 | 用途 |
| --- | --- |
| `STAR_API_KEY` | API 密钥 |
| `STAR_BASE_URL` | 自定义 API 基础 URL |
| `STAR_MODEL` | 默认模型 |
| `STAR_CONTEXT_WINDOW` | 上下文窗口大小 |
| `STAR_AUTO_COMPACT` | 自动压缩开关 |
| `STAR_LLM_TIMEOUT` | LLM 请求超时 |
| `STAR_TOOL_TIMEOUT_SECS` | 工具执行超时 |
| `STAR_PROMPT_DIR` | 自定义系统提示词目录 |
| `STAR_LOG_DIR` | 重定位日志目录 |
| `STAR_LOG_ENABLED` | 设为 `0` 关闭文件日志 |

#### 项目指令

StarCode 会合并项目根目录及上层目录中的指令，顺序为 `STAR.md`、`STARCODE.md`、`CLAUDE.md`、`.claude/CLAUDE.md`、`CLAUDE.local.md`，以及（不存在 `CLAUDE.md` 时的）`AGENTS.md`。某目录中的 `AGENTS.override.md` 存在时会独占该目录。指令文件里的 `@path` 行会就地展开为被导入文件的内容（带递归深度限制）。注入总长度默认封顶 8000 字符，可通过 `STAR_PROJECT_CONTEXT_MAX_CHARS` 调整。执行 `starcode init` 可离线生成最小 `AGENTS.md`；完整的项目分析请使用交互式 `/init`。

### 命令

#### 交互模式

```bash
starcode                              # 启动交互式会话
starcode -d /path/to/project          # 指定工作目录
starcode -c                           # 继续最近一次会话（--continue）
starcode --resume                     # 恢复最近一次会话
starcode --resume <session-id>        # 恢复指定会话
starcode --permission-mode acceptEdits   # 文件编辑免确认
starcode --dangerously-skip-permissions   # 跳过所有权限提示（危险！）
```

#### 无头模式

```bash
starcode -p "你的提问"
starcode -p "你的提问" --output-format jsonl        # 默认：每行一条最终对话条目
starcode -p "你的提问" --output-format text         # 纯文本
starcode -p "你的提问" --output-format stream-json  # 每行一条事件，末尾是 result
starcode -p "你的提问" --max-turns 50 --max-tool-rounds 400
```

#### 子命令

```bash
starcode init                          # 离线生成最小 AGENTS.md（完整分析用交互式 /init）
starcode doctor                        # 诊断配置、凭证、工具链、日志
starcode mcp add <名称> --command <命令> --args "<参数>"   # 注册 MCP 服务器
starcode mcp install <npm 包名>        # 安装并注册 npm 上的 MCP 服务器
starcode mcp list                      # 列出已配置的服务器
starcode mcp remove <名称>             # 移除服务器
starcode git commit-and-push           # AI 生成提交信息并推送
```

#### 权限模式

```bash
starcode --permission-mode auto        # 默认：安全操作免确认，危险操作仍询问
starcode --permission-mode default     # 只读工具免确认，写入与命令执行前询问
starcode --permission-mode acceptEdits # 文件编辑与只读 Shell 命令也免确认
starcode --permission-mode plan        # 只读，先规划再动手
starcode --permission-mode dontAsk     # 不弹任何确认，本该询问的一律直接拒绝（CI/headless）
starcode --permission-mode bypassPermissions  # 跳过所有权限（危险！）
```

`auto`、`default`、`acceptEdits`、`plan`、`bypassPermissions`、`dontAsk` 都是正式档位；`yolo` 只是 `bypassPermissions` 的别名，`--approval-mode` 是 `--permission-mode` 的别名。`Shift+Tab` 可在 TUI 中循环切换常用模式。`settings.json` 中显式的 `deny` 规则优先于所有模式（包括 `bypassPermissions`）；显式 `ask` 规则除 `bypassPermissions` 外仍会要求确认（在 `dontAsk` 下转为拒绝）。

`auto` 是默认档位：只读工具免确认；本地护栏判不了的调用交给 **AI 安全分类器**
裁决（结合对话上下文判断这次操作是不是用户要的）。`sudo`、`rm -rf /`、
`curl … | bash`、`git push --force` 与系统路径写入由本地规则直接拦下，根本不会
送到模型。分类器不可用、判不准、或模型自相矛盾时，一律退回弹确认。
不受信任的目录退回 `default`。

| 环境变量 | 作用 |
|---|---|
| `STAR_AUTO_MODE_CLASSIFIER=0` | 关掉分类器，只留本地护栏 |
| `STAR_AUTO_MODE_CLASSIFIER_MODEL` | 分类用的模型（默认取已配置的 `small_fast_model`） |
| `STAR_AUTO_MODE_CLASSIFIER_TIMEOUT` | 单次分类超时（秒，默认 10） |
| `STAR_AUTO_MODE_CLASSIFIER_BREAKER_THRESHOLD` | 连续失败多少次后熔断（默认 3） |
| `STAR_AUTO_MODE_CLASSIFIER_BREAKER_COOLDOWN` | 熔断冷却时间（秒，默认 60） |

`/permissions classifier` 可以看到放行 / 拒绝 / 升级给用户的次数统计。

#### TUI 内的斜杠命令

内置 300 余条斜杠命令，涵盖 Automation、Tools、Session、Config、Security、Git、Debug、MCP、Memory 等分类。输入 `/` 浏览，`/help` 查看完整列表。输入 `@` 可补全并引用工作区文件。

### 内置工具

| 工具 | 功能 |
| --- | --- |
| `Read` / `ReadManyFiles` / `Write` / `Edit` / `MultiEdit` / `SmartEdit` | 文件读取与精确编辑（SmartEdit 会对格式错误的编辑做一次 LLM 修复） |
| `NotebookRead` / `NotebookEdit` | Jupyter Notebook 支持 |
| `Bash` / `BashTaskOutput` / `KillShell` | Shell 执行与后台 Shell 会话管理 |
| `Grep` / `Glob` / `LS` / `LSP` | 基于 ripgrep 的搜索、文件模式匹配、目录浏览与 LSP |
| `CodebaseSearch` / `ProjectMap` / `RepoMap` / `NextEdit` | 基于 AST 的代码库词法搜索（BM25 风格 + RRF 融合，非语义/embedding）与代码导航 |
| `Agent` / `SendMessage` | 派生并驱动子 Agent |
| `TodoWrite` / `TaskList` / `TaskGet` / `TaskUpdate` / `TaskOutput` / `TaskStop` | 待办与任务管理 |
| `AskUserQuestion` | 向用户提问并等待回答 |
| `EnterPlanMode` / `ExitPlanMode` | Plan 模式控制 |
| `EnterWorktree` / `ExitWorktree` | 隔离的 git worktree |
| `WebSearch` / `WebFetch` | 网络搜索与网页抓取 |
| `GitInsight` / `GitRewind` / `GitCommitAttribution` / `GitAutofixPr` / `GitPrSubscribe` / `GhPrComments` / `SuggestPr` | Git 历史、回退与 GitHub PR 上下文 |
| `CronCreate` / `CronList` / `CronDelete` | 定时任务 |
| `BackgroundTask` / `ScheduleWakeup` / `RemoteTrigger` / `Wait` / `Monitor` | 后台与延迟执行 |
| `Memory` / `Skill` / `ToolSearch` / `WorkflowTool` / `SelfConfig` / `Snip` / `Brief` | 持久化 Agent 记忆、技能调用、工具发现、工作流与自配置 |
| `McpListServers` / `McpListTools` / `McpToolInfo` / `McpSearchTools` / `McpRefresh` / `McpRestartServer` / `McpListResources` / `McpReadResource` / `McpListPrompts` / `McpGetPrompt` / `McpAuth` | MCP 服务器、工具、资源与提示词管理 |

再加上已配置的 MCP 服务器贡献的工具。

验证时，Agent 先读取项目说明及构建、测试、lint 配置，再按改动范围选择命令通过 `Bash` 执行，不预设语言或强制先 check 后 test。如实报告实际命令、退出码、验证范围及未执行项与原因；工具不可用或命令未结束不能算通过。

### MCP 支持

StarCode 通过 Model Context Protocol 扩展能力：

```bash
starcode mcp add filesystem --command npx --args "-y @modelcontextprotocol/server-filesystem /path/to/dir"
starcode mcp install @modelcontextprotocol/server-memory
starcode mcp list
starcode mcp status
starcode mcp remove filesystem
```

此外还支持 `mcp import <配置文件>` / `mcp export <路径>` 与 Windsurf 格式互转、`mcp refresh`、`mcp tools|desc|schema [服务器]` 查看工具发现结果。

`starcode mcp serve` 只对外暴露两个只读工具（`search_code` 和 `trace_call_chain`），并非完整 Agent 工具集。出站 MCP 调用使用可取消的请求句柄，默认超时 60 秒；运行中请求可通过 `notifications/cancelled` 按 id 取消。

### 开发

```bash
cargo check --all-targets      # 最快的正确性检查，迭代时用这个
cargo build --release          # → target/release/starcode-cli
cargo test --workspace --lib -- --test-threads=1   # 单元测试都在 src/ 内；门禁以 CLAUDE.md 为准
cargo fmt --all -- --check     # CI 硬门禁；门禁以 CLAUDE.md 为准
cargo clippy --workspace --all-targets   # 非阻塞建议；存量警告较多，CI 不带 -D warnings
```

构建需要 `cmake`、`pkg-config` 和 C 编译器，因为 `rustls` 默认使用会编译 C 与汇编的 `aws-lc-rs`：

```bash
sudo apt-get install -y cmake pkg-config build-essential
```

发布由 tag 驱动：先在 `Cargo.toml` 中提升 `version`，再执行 `git tag vX.Y.Z && git push origin main --tags`（详情见 `release.yml` 工作流）。

#### 项目结构

```
starcode-cli/
├── src/
│   ├── main.rs         # 进程入口
│   ├── lib.rs          # 库根
│   ├── entry.rs        # CLI 解析、子命令、无头路径与 TUI 引导
│   ├── agent/          # Agent 内核、对话回环、压缩、工具路由、模型回退
│   ├── commands/       # 斜杠命令、CLI 子命令及其分发
│   ├── core/           # 配置、工具、策略、上下文引擎、确认总线、i18n
│   ├── llm/            # LLM 客户端、流式与重试
│   ├── runtime/        # UI ↔ Agent 协议与运行时接缝
│   ├── tools/          # 较重的工具实现（搜索、智能编辑、git、lsp）
│   ├── types/          # 共享类型
│   ├── ui/             # 终端 UI（ratatui）：状态、组件、服务、事件
│   └── utils/          # 日志、路径、项目上下文、杂项
├── i18n/               # 翻译
├── scripts/            # TUI/PTY 回归脚本
├── .github/workflows/  # ci.yml（检查/测试/构建）+ release.yml（tag → 多平台发布）
├── docs/               # 对齐基线与设计文档（claude-code-alignment.md 等）
├── install.sh / .ps1 / .bat        # 从源码构建安装
├── install-binary.sh / .ps1        # 预编译二进制下载安装（README 推荐入口）
└── Cargo.toml
```

#### 调试 TUI

TUI 里没法 `println!`。文件日志**默认开启**，写入 `.star/logs/starcode_debug.log` 和 `.star/logs/agent.log`。用 `STAR_LOG_DIR` 重定位，或 `STAR_LOG_ENABLED=0` 关闭。如果程序起来了但加载界面一直不消失，`starcode doctor` 可以在不启动 TUI 的情况下报告问题所在。

### 常见问题

**找不到 API Key** —— `echo $STAR_API_KEY`、检查 `~/.star/user-settings.json`，或执行 `starcode doctor`。

**编译失败** —— 确认已安装 Rust（`rustc --version`），然后 `rustup update` 与 `cargo clean && cargo build --release`。

**卡在加载界面** —— 启动失败不会崩溃，而是让加载界面卡住。查看 `.star/logs/agent.log` 里的 `[INIT]` 记录，或执行 `starcode doctor`。

### 参与贡献

1. Fork 本仓库
2. 创建特性分支（`git checkout -b feature/amazing-feature`）
3. 提交更改（`git commit -m 'Add amazing feature'`）
4. 推送分支（`git push origin feature/amazing-feature`）
5. 发起 Pull Request

### 致谢

- 使用 [Rust](https://www.rust-lang.org/) 构建
- 终端 UI 由 [Ratatui](https://github.com/ratatui/ratatui) 驱动
- LLM 集成通过 [Rig](https://github.com/0xPlaygrounds/rig)
- MCP 支持遵循 [Model Context Protocol](https://modelcontextprotocol.io/)

### 支持

- [问题反馈](https://github.com/xyz1o2/starcode-cli/issues)
- [讨论区](https://github.com/xyz1o2/starcode-cli/discussions)

### 许可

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

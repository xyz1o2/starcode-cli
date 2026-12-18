# StarCode CLI

**[简体中文](#简体中文) · [English](./README.en.md)**

<p align="center">
  <img src="https://img.shields.io/badge/version-0.4.0-blue" alt="version">
  <img src="https://img.shields.io/badge/rust-2021-orange" alt="rust edition">
  <img src="https://img.shields.io/badge/license-PolyForm--Noncommercial--1.0.0-blue" alt="license">
  <img src="https://img.shields.io/badge/platform-cross--platform-lightgrey" alt="platform">
</p>

![alt text](image.png)
## 简体中文

终端 TUI  对话式 AI 编程助手 —— 100% Rust 编写  基于 ratatui 0.30 + crossterm + tokio，支持 OpenAI 兼容与 Anthropic 风格的各类模型提供商。

### 特性

- **多模型提供商** —— 支持 OpenAI、Anthropic 及任意兼容第三方端点；管理多套凭证，运行时可切换模型。
- **交互式 TUI** —— 流式输出、diff 预览、语法高亮、多套主题、鼠标操作、`@` 文件提及补全，支持从剪贴板粘贴图片（`Ctrl+V`，终端占用该组合键时用 `Ctrl+Alt+V`）。
- **无头与集成模式** —— `-p` 单次提问输出 JSONL / 纯文本 / `stream-json` 事件流；`mcp serve` 对外暴露只读检索工具。
- **丰富工具链** —— 文件读写与精确编辑Shell 与后台任务、ripgrep 搜索、AST 感知的代码库搜索、项目/仓库地图、Git 洞察、子 Agent、待办与任务管理、工作流、定时任务、git worktree、MCP 服务器。
- **权限系统** —— 默认 `auto` 档位用本地护栏加独立 AI 安全分类器裁决；`default`、`acceptEdits`、`plan`、`bypassPermissions`、`dontAsk` 提供更细粒度控制。
- 支持 Explore  subagent
- **项目上下文** —— 自动读取并合并项目及上层目录中的 `STAR.md` / `STARCODE.md` / `CLAUDE.md` / `AGENTS.md`，支持 `@path` 导入。
- **会话管理** —— 保存、恢复和管理对话历史。
- **国际化** —— 支持中文和英文界面显示。
- **跨平台** —— Linux、macOS、Windows。




### 安装


从源码安装方式(开发)

**windowns / Linux / WSL / macOS**

**windowns / Linux / WSL / macOS**

```bash
curl -fsSL https://raw.githubusercontent.com/xyz1o2/starcode-cli/sc-dev-m/install-binary.sh | sh
```

**Windows**（PowerShell）

```powershell
irm https://raw.githubusercontent.com/xyz1o2/starcode-cli/sc-dev-m/install-binary.ps1 | iex
```



#### 拉编译二进制（推荐）
1.
npm bun  brew cargo  待定


2.
**windowns / Linux / WSL / macOS**

```bash
curl -fsSL https://raw.githubusercontent.com/xyz1o2/starcode-cli/sc-dev-m/install-binary.sh | sh
```

**Windows**（PowerShell）

```powershell
irm https://raw.githubusercontent.com/xyz1o2/starcode-cli/sc-dev-m/install-binary.ps1 | iex
```
 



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

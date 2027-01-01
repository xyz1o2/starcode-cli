/// Command system core module
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct SlashCommand {
    pub name: &'static str,
    pub alt_names: &'static [&'static str],
    pub description: &'static str,
    pub category: &'static str,
    pub sub_commands: &'static [SlashCommand],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandDisplay {
    pub name: String,
    pub arguments: String,
    pub description: String,
    pub category: &'static str,
}

/// `format_help` 打印的分类白名单，**顺序即 /help 的展示顺序**。
///
/// 这个列表是承重的：`ALL_COMMANDS` 里 category 不在其中的命令会被 `/help` 静默跳过 ——
/// 命令能用、能补全，但用户永远看不到。所以它被提到模块常量，好让下面的测试守住这条不变量。
pub const HELP_CATEGORIES: &[&str] = &[
    "General",
    "Configuration",
    "Config",
    "Tools",
    "Session",
    "MCP",
    "Git",
    "Security",
    "Automation",
    "Utility",
    "Memory",
    "Debug",
];

/// All available commands
pub const ALL_COMMANDS: &[SlashCommand] = &[
    // === 核心交互 (Core Interaction) ===
    SlashCommand {
        name: "chat",
        alt_names: &[],
        description: "Session management",
        category: "Session",
        sub_commands: &[
            SlashCommand {
                name: "save",
                alt_names: &[],
                description: "Save current session",
                category: "Session",
                sub_commands: &[],
            },
            SlashCommand {
                name: "resume",
                alt_names: &["load"],
                description: "Restore saved session",
                category: "Session",
                sub_commands: &[],
            },
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "List available session tags",
                category: "Session",
                sub_commands: &[],
            },
            SlashCommand {
                name: "delete",
                alt_names: &[],
                description: "Delete session checkpoint",
                category: "Session",
                sub_commands: &[],
            },
            SlashCommand {
                name: "share",
                alt_names: &[],
                description: "Export session to file",
                category: "Session",
                sub_commands: &[],
            },
        ],
    },
    // 下面九条早先被误写在 `/chat` 的 sub_commands 里，但 `chat::run` 只认
    // save/resume/list/delete/share —— 既让 `/chat export` 之类补全出一个会报
    // "Unknown subcommand" 的路径，又因为 `format_help` 只遍历顶层而在 /help 里隐身。
    // 它们在 `handle_command` 里本来就是顶层分派，声明位置跟着修正到顶层。
    SlashCommand {
        name: "export",
        alt_names: &[],
        description: "Export conversation to markdown file or clipboard",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "import",
        alt_names: &[],
        description: "Preview or import config from Codex, Gemini CLI, or Cursor",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "rename",
        alt_names: &[],
        description: "Rename the current session",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "rewind",
        alt_names: &["checkpoint"],
        description: "List file-history snapshots, or revert: /rewind [latest|<id>]",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "diff",
        alt_names: &[],
        description: "Show uncommitted git changes",
        category: "Git",
        sub_commands: &[],
    },
    SlashCommand {
        name: "files",
        alt_names: &[],
        description: "List files read/edited this session",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "ext",
        alt_names: &["extension"],
        description: "Extension marketplace (list/install/search)",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "voice",
        alt_names: &[],
        description: "Voice settings (lang/rate/volume)",
        category: "Configuration",
        sub_commands: &[],
    },
    SlashCommand {
        name: "teleport",
        alt_names: &["tp"],
        description: "Connect to a remote session",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "buddy",
        alt_names: &[],
        description: "Buddy mode (enable/disable/encourage/celebrate)",
        category: "Utility",
        sub_commands: &[],
    },
    SlashCommand {
        name: "share",
        alt_names: &[],
        description: "Export current session to a markdown file",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "clear",
        alt_names: &["new", "reset"],
        description: "Clear chat history",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "copy",
        alt_names: &[],
        description: "Copy last reply to clipboard",
        category: "Utility",
        sub_commands: &[],
    },
    SlashCommand {
        name: "help",
        alt_names: &["?"],
        description: "Show help information",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "exit",
        alt_names: &[],
        description: "Exit application",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "init",
        alt_names: &[],
        description: "Analyze the repository to create or improve project guidance (/init --help)",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "plan",
        alt_names: &[],
        description: "Enter plan mode",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "loop",
        alt_names: &[],
        description: "Schedule /loop [interval] [prompt]; fixed local fallback without interval (/loop --help)",
        category: "Automation",
        sub_commands: &[
            SlashCommand {
                name: "add",
                alt_names: &[],
                description: "Run a prompt on a schedule",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "Show tasks and next run times",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "remove",
                alt_names: &[],
                description: "Delete a task by name",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "pause",
                alt_names: &[],
                description: "Pause future runs without interrupting the current turn",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "resume",
                alt_names: &[],
                description: "Resume a task after a full interval",
                category: "Automation",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "goal-loop",
        alt_names: &[],
        description: "Loop the agent on a goal until it is done",
        category: "Automation",
        sub_commands: &[
            SlashCommand {
                name: "start",
                alt_names: &[],
                description: "Start looping on a goal (id prefix or new title)",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "List goal loops",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "stop",
                alt_names: &[],
                description: "Remove a goal loop by name",
                category: "Automation",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "agents",
        alt_names: &[],
        description: "Subagent definition management",
        category: "Automation",
        sub_commands: &[
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "List available agent definitions",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "create",
                alt_names: &[],
                description: "Create agent definition (frontmatter + prompt)",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "edit",
                alt_names: &[],
                description: "Edit existing agent definition",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "delete",
                alt_names: &[],
                description: "Delete agent definition (supports project/user)",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "add",
                alt_names: &[],
                description: "Import agent definition file to project",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "remove",
                alt_names: &[],
                description: "Delete project agent definition",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "team",
                alt_names: &[],
                description: "Agent Teams parallel orchestration",
                category: "Automation",
                sub_commands: &[
                    SlashCommand {
                        name: "list",
                        alt_names: &[],
                        description: "List team built-in members",
                        category: "Automation",
                        sub_commands: &[],
                    },
                    SlashCommand {
                        name: "run",
                        alt_names: &[],
                        description: "Execute multi-agent parallel task",
                        category: "Automation",
                        sub_commands: &[],
                    },
                    SlashCommand {
                        name: "save",
                        alt_names: &[],
                        description: "Save team preset",
                        category: "Automation",
                        sub_commands: &[],
                    },
                    SlashCommand {
                        name: "show",
                        alt_names: &[],
                        description: "Show team preset details",
                        category: "Automation",
                        sub_commands: &[],
                    },
                    SlashCommand {
                        name: "remove",
                        alt_names: &[],
                        description: "Delete team preset",
                        category: "Automation",
                        sub_commands: &[],
                    },
                    SlashCommand {
                        name: "apply",
                        alt_names: &[],
                        description: "Apply team run artifacts",
                        category: "Automation",
                        sub_commands: &[],
                    },
                    SlashCommand {
                        name: "runs",
                        alt_names: &[],
                        description: "View team run history",
                        category: "Automation",
                        sub_commands: &[],
                    },
                    SlashCommand {
                        name: "show-run",
                        alt_names: &[],
                        description: "Show single team run details",
                        category: "Automation",
                        sub_commands: &[],
                    },
                    SlashCommand {
                        name: "clean",
                        alt_names: &[],
                        description: "Clean team run artifacts and worktree",
                        category: "Automation",
                        sub_commands: &[],
                    },
                ],
            },
        ],
    },
    SlashCommand {
        name: "plugin",
        alt_names: &[],
        description: "Plugin management (no args: open marketplace UI)",
        category: "Automation",
        sub_commands: &[
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "List installed plugins",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "inspect",
                alt_names: &[],
                description: "Inspect a plugin in detail",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "validate",
                alt_names: &[],
                description: "Validate plugin runtime manifests",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "install",
                alt_names: &[],
                description: "Install plugin from local or Git source",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "remove",
                alt_names: &[],
                description: "Remove plugin",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "enable",
                alt_names: &[],
                description: "Enable an installed plugin",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "disable",
                alt_names: &[],
                description: "Disable an installed plugin",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "update",
                alt_names: &[],
                description: "Update installed plugins",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "run",
                alt_names: &[],
                description: "Run a plugin-provided slash command",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "hooks",
                alt_names: &[],
                description: "List plugin-provided hooks",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "commands",
                alt_names: &[],
                description: "List plugin-provided slash commands",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "tools",
                alt_names: &[],
                description: "List plugin-provided agent tools",
                category: "Automation",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "skills",
        alt_names: &[],
        description: "Skill management (custom SKILL.md + built-in sub-agents)",
        category: "Automation",
        sub_commands: &[
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "List all custom Skills",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "agents",
                alt_names: &[],
                description: "List built-in and custom sub-agents",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "show",
                alt_names: &[],
                description: "Show Skill content",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "new",
                alt_names: &[],
                description: "Create new custom Skill",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "delete",
                alt_names: &[],
                description: "Delete custom Skill",
                category: "Automation",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "skill-doctor",
        alt_names: &[],
        description: "Validate project skill files and report authoring issues",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "agent-mail",
        alt_names: &[],
        description: "Agent-to-agent mail status and peer probe",
        category: "Automation",
        sub_commands: &[
            SlashCommand {
                name: "status",
                alt_names: &[],
                description: "Show listener / peers configuration",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "probe",
                alt_names: &[],
                description: "Probe each peer's well-known agent-mail card",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "agents",
                alt_names: &[],
                description: "List implicit-team members and unread mail",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "discover",
                alt_names: &[],
                description: "List LAN peers seen via multicast beacons",
                category: "Automation",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "remote",
        alt_names: &[],
        description: "Remote control protocol and inbox",
        category: "Automation",
        sub_commands: &[
            SlashCommand {
                name: "status",
                alt_names: &[],
                description: "View remote inbox status",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "send",
                alt_names: &[],
                description: "Write a remote request (debug)",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "protocol",
                alt_names: &[],
                description: "Show remote protocol format",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "drain",
                alt_names: &[],
                description: "Manually consume remote inbox",
                category: "Automation",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "connect",
        alt_names: &[],
        description: "Connect MCP service",
        category: "MCP",
        sub_commands: &[],
    },
    // === Context and Memory ===
    SlashCommand {
        name: "provider",
        alt_names: &[],
        description: "Manage model providers",
        category: "Config",
        sub_commands: &[
            SlashCommand {
                name: "select",
                alt_names: &[],
                description: "Select provider (optional API Key)",
                category: "Config",
                sub_commands: &[],
            },
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "List available providers",
                category: "Config",
                sub_commands: &[],
            },
            SlashCommand {
                name: "set-key",
                alt_names: &[],
                description: "Set provider API Key",
                category: "Config",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "memory",
        alt_names: &["remember"],
        description: "Manage project memory",
        category: "Memory",
        sub_commands: &[
            SlashCommand {
                name: "show",
                alt_names: &[],
                description: "Show current memory",
                category: "Memory",
                sub_commands: &[],
            },
            SlashCommand {
                name: "add",
                alt_names: &[],
                description: "Add memory",
                category: "Memory",
                sub_commands: &[],
            },
            SlashCommand {
                name: "refresh",
                alt_names: &[],
                description: "Refresh memory",
                category: "Memory",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "compact",
        alt_names: &[],
        description: "Clear conversation history but keep a summary in context",
        category: "Utility",
        sub_commands: &[],
    },
    SlashCommand {
        name: "resume",
        alt_names: &[],
        description: "Browse and restore previous sessions",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "restore",
        alt_names: &[],
        description: "Revert to the most recent file-history snapshot (= /undo)",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "undo",
        alt_names: &[],
        description: "Revert files to the most recent file-history snapshot",
        category: "Session",
        sub_commands: &[],
    },
    // === Tools and Status ===
    SlashCommand {
        name: "tools",
        alt_names: &[],
        description: "List available tools",
        category: "Tools",
        sub_commands: &[
            SlashCommand {
                name: "desc",
                alt_names: &[],
                description: "Show tool detailed description",
                category: "Tools",
                sub_commands: &[],
            },
            SlashCommand {
                name: "nodesc",
                alt_names: &[],
                description: "Hide tool description",
                category: "Tools",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "stats",
        alt_names: &[],
        description: "Show session statistics",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "cost",
        alt_names: &["tokens", "usage"],
        description: "Show token usage and cost info",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "review",
        alt_names: &[],
        description: "Initiate code review task (read-only)",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "code-review",
        alt_names: &[],
        description: "Strict code review for correctness, bugs, and security",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "security-review",
        alt_names: &[],
        description: "Security audit for the current changes",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "simplify",
        alt_names: &[],
        description: "Code simplification and efficiency review",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "run",
        alt_names: &[],
        description: "Launch and drive the project app",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "verify",
        alt_names: &[],
        description: "Drive the real app or service and verify the change with evidence",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "lint",
        alt_names: &[],
        description: "Run linting/static analysis",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "tasks",
        alt_names: &["todos"],
        description: "Show and manage project tasks",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "workflows",
        alt_names: &[],
        description: "List project workflow definitions",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "context",
        alt_names: &[],
        description: "Show context stats (messages, tokens)",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        // 主名用带连字符的 `pr-comments`，下划线写法留作别名；
        // 两者在 `handle_command` 里本来就分派到同一个 `compat::pr_comments`。
        name: "pr-comments",
        alt_names: &["pr_comments"],
        description: "Pull GitHub PR comments (requires gh CLI)",
        category: "Git",
        sub_commands: &[],
    },
    SlashCommand {
        name: "prs",
        alt_names: &[],
        description: "List open GitHub pull requests (requires gh CLI)",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "bug",
        alt_names: &[],
        description: "Generate bug report template and diagnostic context",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "status",
        alt_names: &[],
        description: "Show application status",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "terminal-setup",
        alt_names: &[],
        description: "Show terminal and shortcut-conflict setup suggestions",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "vim",
        alt_names: &[],
        description: "Vim mode entry (compat)",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "mouse",
        alt_names: &[],
        description: "Toggle mouse capture (off restores terminal text selection)",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "sandbox",
        alt_names: &[],
        description: "Sandbox mode management",
        category: "Security",
        sub_commands: &[
            SlashCommand {
                name: "on",
                alt_names: &[],
                description: "Enable sandbox isolation",
                category: "Security",
                sub_commands: &[],
            },
            SlashCommand {
                name: "off",
                alt_names: &[],
                description: "Disable sandbox isolation",
                category: "Security",
                sub_commands: &[],
            },
            SlashCommand {
                name: "status",
                alt_names: &[],
                description: "Show sandbox status",
                category: "Security",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "permissions",
        alt_names: &[],
        description: "View permission rules or switch approval mode",
        category: "Security",
        sub_commands: &[
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "Show active rules, sources and mode",
                category: "Security",
                sub_commands: &[],
            },
            SlashCommand {
                name: "allow",
                alt_names: &[],
                description: "Run a matching tool call without asking",
                category: "Security",
                sub_commands: &[],
            },
            SlashCommand {
                name: "ask",
                alt_names: &[],
                description: "Always confirm a matching tool call",
                category: "Security",
                sub_commands: &[],
            },
            SlashCommand {
                name: "deny",
                alt_names: &[],
                description: "Never run a matching tool call",
                category: "Security",
                sub_commands: &[],
            },
            SlashCommand {
                name: "remove",
                alt_names: &[],
                description: "Delete a rule from settings.local.json",
                category: "Security",
                sub_commands: &[],
            },
            SlashCommand {
                name: "reload",
                alt_names: &[],
                description: "Re-read permission rules from disk",
                category: "Security",
                sub_commands: &[],
            },
            SlashCommand {
                name: "deny-log",
                alt_names: &[],
                description: "Show denied tool calls",
                category: "Security",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "fewer-permission-prompts",
        alt_names: &[],
        description: "Suggest a safe project allowlist from recent read-only tool calls",
        category: "Security",
        sub_commands: &[],
    },
    SlashCommand {
        name: "hooks",
        alt_names: &[],
        description: "Hook management and testing",
        category: "Security",
        sub_commands: &[
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "List configured hooks",
                category: "Security",
                sub_commands: &[],
            },
            SlashCommand {
                name: "add",
                alt_names: &[],
                description: "Add hook (supports blocking)",
                category: "Security",
                sub_commands: &[],
            },
            SlashCommand {
                name: "remove",
                alt_names: &[],
                description: "Remove hook",
                category: "Security",
                sub_commands: &[],
            },
            SlashCommand {
                name: "run",
                alt_names: &[],
                description: "Manually execute event hooks",
                category: "Security",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "mcp",
        alt_names: &[],
        description: "MCP server management",
        category: "MCP",
        sub_commands: &[
            SlashCommand {
                name: "add",
                alt_names: &[],
                description: "Add MCP server (stdio/http/sse)",
                category: "MCP",
                sub_commands: &[],
            },
            SlashCommand {
                name: "install",
                alt_names: &[],
                description: "Install new MCP server (npm package)",
                category: "MCP",
                sub_commands: &[],
            },
            SlashCommand {
                name: "remove",
                alt_names: &[],
                description: "Remove MCP server",
                category: "MCP",
                sub_commands: &[],
            },
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "List MCP servers",
                category: "MCP",
                sub_commands: &[],
            },
            SlashCommand {
                name: "status",
                alt_names: &[],
                description: "Check MCP connection status and tool count",
                category: "MCP",
                sub_commands: &[],
            },
            SlashCommand {
                name: "tools",
                alt_names: &[],
                description: "List MCP server tools (can specify server)",
                category: "MCP",
                sub_commands: &[],
            },
            SlashCommand {
                name: "desc",
                alt_names: &[],
                description: "List MCP server and tool descriptions",
                category: "MCP",
                sub_commands: &[],
            },
            SlashCommand {
                name: "schema",
                alt_names: &[],
                description: "List MCP server and tool schemas",
                category: "MCP",
                sub_commands: &[],
            },
            SlashCommand {
                name: "refresh",
                alt_names: &[],
                description: "Restart all MCP servers",
                category: "MCP",
                sub_commands: &[],
            },
            SlashCommand {
                name: "import",
                alt_names: &[],
                description: "Import MCP servers from config file",
                category: "MCP",
                sub_commands: &[],
            },
            SlashCommand {
                name: "export",
                alt_names: &[],
                description: "Export MCP servers to config file",
                category: "MCP",
                sub_commands: &[],
            },
        ],
    },
    // === Configuration ===
    SlashCommand {
        name: "models",
        alt_names: &["model"],
        description: "Switch model",
        category: "Configuration",
        sub_commands: &[
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "List available models",
                category: "Configuration",
                sub_commands: &[],
            },
            SlashCommand {
                name: "use",
                alt_names: &[],
                description: "Select a model by name",
                category: "Configuration",
                sub_commands: &[],
            },
            SlashCommand {
                name: "help",
                alt_names: &[],
                description: "Show model command help",
                category: "Configuration",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "lang",
        alt_names: &[],
        description: "View or switch UI language (auto / en / zh-CN)",
        category: "Configuration",
        sub_commands: &[
            SlashCommand {
                name: "auto",
                alt_names: &[],
                description: "Follow system language",
                category: "Configuration",
                sub_commands: &[],
            },
            SlashCommand {
                name: "en",
                alt_names: &[],
                description: "Switch to English",
                category: "Configuration",
                sub_commands: &[],
            },
            SlashCommand {
                name: "zh-CN",
                alt_names: &[],
                description: "Switch to Simplified Chinese",
                category: "Configuration",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "theme",
        alt_names: &[],
        description: "Switch UI theme (reserved)",
        category: "Configuration",
        sub_commands: &[],
    },
    SlashCommand {
        name: "login",
        alt_names: &[],
        description: "Write API login config (api key/base url/model)",
        category: "Configuration",
        sub_commands: &[],
    },
    SlashCommand {
        name: "logout",
        alt_names: &[],
        description: "Clear login info (default: only API key)",
        category: "Configuration",
        sub_commands: &[],
    },
    // === Misc ===
    SlashCommand {
        name: "about",
        alt_names: &["version"],
        description: "Show version info",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "commit-and-push",
        alt_names: &[],
        description: "AI commit and push to remote",
        category: "Git",
        sub_commands: &[],
    },
    // `/eval` 的声明随 eval harness 一起删除（2026-10-13）。
    // 它留着的时候 `/help` 与 `/` 补全都列着它，输入却报 Unknown command ——
    // `is_declared_pending()` 只认 `category: "Pending"`，所以没有任何东西会提醒。
    // 保留一条"看得见但打不开"的命令比不声明更糟。
    // === Debug ===
    SlashCommand {
        name: "test",
        alt_names: &[],
        description: "运行内置功能测试",
        category: "Debug",
        sub_commands: &[],
    },
    SlashCommand {
        name: "doctor",
        // Official alias.
        alt_names: &["checkup"],
        description: "诊断环境与配置问题",
        category: "Debug",
        sub_commands: &[],
    },
    SlashCommand {
        name: "evolve",
        alt_names: &[],
        description: "Inspect runtime diagnostics and manage the advisory playbook",
        category: "Debug",
        sub_commands: &[],
    },
    // === New compat commands ===
    SlashCommand {
        name: "bashes",
        alt_names: &[],
        description: "Show recent bash history",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "feedback",
        alt_names: &[],
        description: "Feedback template with version info",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "upgrade",
        alt_names: &[],
        description: "Check for version upgrades",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "ide",
        alt_names: &[],
        description: "IDE integration information",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "forget",
        alt_names: &[],
        description: "Remove memory entries by keyword",
        category: "Memory",
        sub_commands: &[],
    },
    // `/todos` 的声明并到 `tasks` 的 alt_names 里（两者在 `handle_command` 里都分派到
    // `compat::tasks`）。独立声明会让它在 /help 和补全里各出现两次。
    SlashCommand {
        name: "index",
        alt_names: &[],
        description: "Show index status or trigger reindex",
        category: "Tools",
        sub_commands: &[
            SlashCommand {
                name: "status",
                alt_names: &[],
                description: "Show current index status",
                category: "Tools",
                sub_commands: &[],
            },
            SlashCommand {
                name: "rebuild",
                alt_names: &[],
                description: "Trigger full reindex",
                category: "Tools",
                sub_commands: &[],
            },
        ],
    },
    // === Git Subcommands ===
    SlashCommand {
        name: "git",
        alt_names: &[],
        description: "Git operations",
        category: "Git",
        sub_commands: &[
            SlashCommand {
                name: "status",
                alt_names: &[],
                description: "Show git status",
                category: "Git",
                sub_commands: &[],
            },
            SlashCommand {
                name: "log",
                alt_names: &[],
                description: "Show git log",
                category: "Git",
                sub_commands: &[],
            },
            SlashCommand {
                name: "diff",
                alt_names: &[],
                description: "Show git diff",
                category: "Git",
                sub_commands: &[],
            },
            SlashCommand {
                name: "branch",
                alt_names: &[],
                description: "Branch management (list/create/delete/switch)",
                category: "Git",
                sub_commands: &[],
            },
            SlashCommand {
                name: "merge",
                alt_names: &[],
                description: "Merge branch",
                category: "Git",
                sub_commands: &[],
            },
            SlashCommand {
                name: "rebase",
                alt_names: &[],
                description: "Rebase branch",
                category: "Git",
                sub_commands: &[],
            },
            SlashCommand {
                name: "stash",
                alt_names: &[],
                description: "Stash management (list/save/pop/apply/drop/clear)",
                category: "Git",
                sub_commands: &[],
            },
            SlashCommand {
                name: "tag",
                alt_names: &[],
                description: "Tag management (list/create/delete)",
                category: "Git",
                sub_commands: &[],
            },
            SlashCommand {
                name: "blame",
                alt_names: &[],
                description: "File blame",
                category: "Git",
                sub_commands: &[],
            },
        ],
    },
    // === Config Subcommands ===
    SlashCommand {
        name: "config",
        // Official alias: `/settings` opens the same command.
        alt_names: &["settings"],
        description: "Configuration management",
        category: "Config",
        sub_commands: &[
            SlashCommand {
                name: "show",
                alt_names: &[],
                description: "Show current config",
                category: "Config",
                sub_commands: &[],
            },
            SlashCommand {
                name: "get",
                alt_names: &[],
                description: "Show one config value",
                category: "Config",
                sub_commands: &[],
            },
            SlashCommand {
                name: "lang",
                alt_names: &["language"],
                description: "View or switch UI language",
                category: "Config",
                sub_commands: &[],
            },
            SlashCommand {
                name: "help",
                alt_names: &[],
                description: "Show the /config usage",
                category: "Config",
                sub_commands: &[],
            },
            SlashCommand {
                name: "set",
                alt_names: &[],
                description: "Set config value (key value or key=value)",
                category: "Config",
                sub_commands: &[],
            },
            SlashCommand {
                name: "reset",
                alt_names: &[],
                description: "Reset preferences (keeps credentials)",
                category: "Config",
                sub_commands: &[],
            },
            SlashCommand {
                name: "export",
                alt_names: &[],
                description: "Export a redacted config snapshot",
                category: "Config",
                sub_commands: &[],
            },
            SlashCommand {
                name: "import",
                alt_names: &[],
                description: "Import config from file",
                category: "Config",
                sub_commands: &[],
            },
        ],
    },
    // === Session Subcommands ===
    SlashCommand {
        name: "session",
        alt_names: &[],
        description: "Session management",
        category: "Session",
        sub_commands: &[
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "List sessions",
                category: "Session",
                sub_commands: &[],
            },
            SlashCommand {
                name: "resume",
                alt_names: &[],
                description: "Resume session by ID",
                category: "Session",
                sub_commands: &[],
            },
            SlashCommand {
                name: "delete",
                alt_names: &[],
                description: "Delete session by ID",
                category: "Session",
                sub_commands: &[],
            },
            SlashCommand {
                name: "export",
                alt_names: &[],
                description: "Export session to file",
                category: "Session",
                sub_commands: &[],
            },
            SlashCommand {
                name: "title",
                alt_names: &[],
                description: "Set session title",
                category: "Session",
                sub_commands: &[],
            },
        ],
    },
    // === Debug Subcommands ===
    SlashCommand {
        name: "debug",
        alt_names: &[],
        description: "Debug and diagnostics",
        category: "Debug",
        sub_commands: &[
            SlashCommand {
                name: "log",
                alt_names: &[],
                description: "Toggle debug logging",
                category: "Debug",
                sub_commands: &[],
            },
            SlashCommand {
                name: "tokens",
                alt_names: &[],
                description: "Show token usage details",
                category: "Debug",
                sub_commands: &[],
            },
            SlashCommand {
                name: "tools",
                alt_names: &[],
                description: "Show tool call history",
                category: "Debug",
                sub_commands: &[],
            },
            SlashCommand {
                name: "state",
                alt_names: &[],
                description: "Show internal state",
                category: "Debug",
                sub_commands: &[],
            },
            SlashCommand {
                name: "perf",
                alt_names: &[],
                description: "Show performance metrics",
                category: "Debug",
                sub_commands: &[],
            },
        ],
    },
    // === Agent Subcommands ===
    SlashCommand {
        name: "agent",
        alt_names: &[],
        description: "Agent management",
        category: "Automation",
        sub_commands: &[
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "List available agents",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "switch",
                alt_names: &[],
                description: "Switch to named agent",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "create",
                alt_names: &[],
                description: "Create new agent",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "delete",
                alt_names: &[],
                description: "Delete agent",
                category: "Automation",
                sub_commands: &[],
            },
        ],
    },
    // === Workflow Subcommands ===
    SlashCommand {
        name: "workflow",
        alt_names: &[],
        description: "Workflow management",
        category: "Automation",
        sub_commands: &[
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "List workflows",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "run",
                alt_names: &[],
                description: "Run workflow by name",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "create",
                alt_names: &[],
                description: "Create new workflow",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "edit",
                alt_names: &[],
                description: "Edit existing workflow",
                category: "Automation",
                sub_commands: &[],
            },
        ],
    },
    // === Extended Utility Commands ===
    SlashCommand {
        name: "paste",
        alt_names: &[],
        description: "Paste from clipboard",
        category: "Utility",
        sub_commands: &[],
    },
    SlashCommand {
        name: "clear-screen",
        alt_names: &[],
        description: "Clear screen",
        category: "Utility",
        sub_commands: &[],
    },
    SlashCommand {
        name: "cost-breakdown",
        alt_names: &[],
        description: "Show cost breakdown",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "model-info",
        alt_names: &[],
        description: "Show/switch model info",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "provider-info",
        alt_names: &[],
        description: "Show/switch provider info",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "temperature",
        alt_names: &[],
        description: "Show/set temperature",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "token-count",
        alt_names: &[],
        description: "Show token count",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "undo-edit",
        alt_names: &[],
        description: "Undo last edit",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "redo-edit",
        alt_names: &[],
        description: "Redo last edit",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "pending-diff",
        alt_names: &[],
        description: "Show pending changes",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "code-review-ext",
        alt_names: &[],
        description: "Review code changes",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "run-tests",
        alt_names: &[],
        description: "Run tests",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "run-lint",
        alt_names: &[],
        description: "Run linter",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "run-format",
        alt_names: &[],
        description: "Run formatter",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "gen-docs",
        alt_names: &[],
        description: "Generate documentation",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "explain-code",
        alt_names: &[],
        description: "Explain code",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "suggest-refactor",
        alt_names: &[],
        description: "Suggest refactoring",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "suggest-optimize",
        alt_names: &[],
        description: "Suggest optimizations",
        category: "Tools",
        sub_commands: &[],
    },
    // === 命令集（parity） ===
    // 这一段最初只是声明（category = "Pending"，执行时返回"未实现"提示），
    // 现已全部接到 parity.rs / extended.rs 的真实实现并归入对应分类。
    // 新增声明但还没实现的命令，仍可先写 category = "Pending"：
    // `is_declared_pending` 会据此走 mod.rs 里的占位分支。
    SlashCommand {
        name: "add-dir",
        alt_names: &[],
        description: "Add an extra working directory to the session",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "cd",
        alt_names: &[],
        description: "Move this session to a new working directory, keeping the conversation",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "branch",
        alt_names: &[],
        description: "Branch the current conversation and switch into the new branch",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "list-agents",
        alt_names: &[],
        description: "List subagents and background agents with their status",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "subtask",
        alt_names: &[],
        description: "Fork this conversation into a background subagent",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "subagent",
        alt_names: &["sa"],
        description: "Control a background subagent: status|pause|resume|stop|close|converge <task_id> [prompt]",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "reload-skills",
        alt_names: &[],
        description: "Rescan project and user skills and report added or removed ones",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "team-onboarding",
        alt_names: &[],
        description: "Build a team onboarding guide from recent local history",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "autocompact",
        alt_names: &[],
        description: "Show or set the automatic compaction threshold",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "attach",
        alt_names: &[],
        description: "Attach a file to the next message",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "effort",
        alt_names: &[],
        description: "Set reasoning effort (low/medium/high)",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "env",
        alt_names: &[],
        description: "Show effective environment variables and diagnostics",
        category: "Debug",
        sub_commands: &[],
    },
    SlashCommand {
        name: "lens",
        alt_names: &[],
        description: "StarLens code cognition: build the index or show drift status",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "fast",
        alt_names: &[],
        description: "Toggle fast/low-latency mode",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "network",
        alt_names: &[],
        description: "Toggle offline mode (refuse network requests)",
        category: "Config",
        sub_commands: &[],
    },
    // === 别名 / 补齐命令（command gaps） ===
    SlashCommand {
        name: "continue",
        alt_names: &[],
        description: "Continue the most recent session (same as --continue)",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "quit",
        alt_names: &[],
        description: "Exit the application (alias of /exit)",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "hist",
        alt_names: &[],
        description: "Browse input history (alias of /history)",
        category: "Utility",
        sub_commands: &[],
    },
    SlashCommand {
        name: "mem",
        alt_names: &[],
        description: "Show session memory (alias of /memory)",
        category: "Memory",
        sub_commands: &[],
    },
    SlashCommand {
        name: "mstore",
        alt_names: &[],
        description: "Show memory stores (alias of /memory-stores)",
        category: "Memory",
        sub_commands: &[],
    },
    SlashCommand {
        name: "allowed-tools",
        alt_names: &[],
        description: "Manage allowed tools (alias of /permissions)",
        category: "Security",
        sub_commands: &[],
    },
    SlashCommand {
        name: "watch-pr",
        alt_names: &[],
        description: "Watch a pull request (alias of /subscribe-pr)",
        category: "Git",
        sub_commands: &[],
    },
    SlashCommand {
        name: "api",
        alt_names: &[],
        description: "Configure provider API (alias of /provider)",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "app",
        alt_names: &[],
        description: "Open the desktop app (alias of /desktop)",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "ios",
        alt_names: &[],
        description: "Show iOS companion app info (alias of /mobile)",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "android",
        alt_names: &[],
        description: "Show Android companion app info (alias of /mobile)",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "who",
        alt_names: &[],
        description: "Show connected peers (alias of /peers)",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "cron",
        alt_names: &[],
        description: "Manage scheduled triggers (alias of /schedule)",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "rc",
        alt_names: &[],
        description: "Remote control client (alias of /remote-control)",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "rcs",
        alt_names: &[],
        description: "Remote control server (alias of /remote-control)",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "color",
        alt_names: &[],
        description: "Switch color scheme (alias of /theme)",
        category: "Configuration",
        sub_commands: &[],
    },
    SlashCommand {
        name: "detach",
        alt_names: &[],
        description: "Detach the running task into a background job",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "schedule",
        alt_names: &[],
        description: "Schedule one-shot or recurring triggers",
        category: "Automation",
        sub_commands: &[
            SlashCommand {
                name: "add",
                alt_names: &[],
                description: "Add a scheduled trigger",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "list",
                alt_names: &[],
                description: "List scheduled triggers",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "remove",
                alt_names: &[],
                description: "Remove a scheduled trigger",
                category: "Automation",
                sub_commands: &[],
            },
        ],
    },
    SlashCommand {
        name: "triggers",
        alt_names: &[],
        description: "List scheduled triggers (alias of /schedule list)",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "commit",
        alt_names: &[],
        description: "Generate an AI commit message and commit (alias of /commit-and-push)",
        category: "Git",
        sub_commands: &[],
    },
    SlashCommand {
        name: "commit-push-pr",
        alt_names: &[],
        description: "Commit, push and open a pull request",
        category: "Git",
        sub_commands: &[],
    },
    SlashCommand {
        name: "remote-env",
        alt_names: &[],
        description: "Show remote session environment variables",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "pipes",
        alt_names: &[],
        description: "List background pipes and remote connections",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "pipe-status",
        alt_names: &[],
        description: "Show status of a background pipe",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "break-cache",
        alt_names: &[],
        description: "Break the prompt cache and force a fresh context",
        category: "Debug",
        sub_commands: &[],
    },
    SlashCommand {
        name: "autofix-pr",
        alt_names: &[],
        description: "Create a PR and run an automated fix loop",
        category: "Git",
        sub_commands: &[],
    },
    SlashCommand {
        name: "thinkback-play",
        alt_names: &[],
        description: "Replay the last chain of thought (alias of /think-back play)",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "force-snip",
        alt_names: &[],
        description: "Force a context snip/compaction now",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "remote-control-server",
        alt_names: &[],
        description: "Start the remote control server",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "fork",
        alt_names: &[],
        description: "Fork the current conversation into a new session",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "summary",
        alt_names: &[],
        description: "Summarize the current conversation",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "recap",
        alt_names: &["away", "catchup"],
        description: "Recap this session (actions taken, files changed)",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "release-notes",
        alt_names: &[],
        description: "Show release notes for the current version",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "history",
        alt_names: &[],
        description: "Browse input history",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "mode",
        alt_names: &[],
        description: "Switch permission mode (plan/auto/bypass)",
        category: "Security",
        sub_commands: &[],
    },
    SlashCommand {
        name: "output-style",
        alt_names: &[],
        description: "Set output style (concise/detailed)",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "tag",
        alt_names: &[],
        description: "Tag the current session",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "keybindings",
        alt_names: &[],
        description: "View, customize, or diagnose key bindings",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "reload-plugins",
        alt_names: &[],
        description: "Reload plugins",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "statusline",
        alt_names: &[],
        description: "Configure the status line",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "poor",
        alt_names: &[],
        // 只有这一句是真的：poor 关掉的是**本地的主动建议**。
        // 旧的描述写着 "skip memory extraction and prompt suggestions" ——
        // 记忆抽取在本仓库根本没有生产消费者，而 prompt suggestions 是本地
        // 规则（不发模型请求），所以那句话承诺了两件兑现不了的事。
        description: "Toggle poor mode (turns off proactive suggestions)",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "install-github-app",
        alt_names: &[],
        description: "Install the GitHub app for this repository",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "install-slack-app",
        alt_names: &[],
        description: "Install the Slack app",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "subscribe-pr",
        alt_names: &[],
        description: "Subscribe to PR updates",
        category: "Git",
        sub_commands: &[],
    },
    // `/pr-comments` 的声明上移到了 Git 组的那一条（带 `pr_comments` 别名），这里不再重复。
    SlashCommand {
        name: "extra-usage",
        alt_names: &[],
        description: "Show extra usage and billing info",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "rate-limit-options",
        alt_names: &[],
        description: "Show rate limit options",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "privacy-settings",
        alt_names: &[],
        description: "Privacy settings",
        category: "Security",
        sub_commands: &[],
    },
    SlashCommand {
        name: "mobile",
        alt_names: &[],
        description: "Connect a mobile device",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "desktop",
        alt_names: &[],
        description: "Connect the desktop app",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "remote-control",
        alt_names: &[],
        description: "Control this session from another device",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "onboarding",
        alt_names: &[],
        description: "Run onboarding",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "web-setup",
        alt_names: &[],
        description: "Set up web integrations",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "web-tools",
        alt_names: &[],
        description: "Manage web tools",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "chrome",
        alt_names: &[],
        description: "Connect the Chrome browser",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "issue",
        alt_names: &[],
        description: "Create and manage issues",
        category: "Git",
        sub_commands: &[],
    },
    SlashCommand {
        name: "job",
        alt_names: &[],
        description: "Manage background jobs",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "peers",
        alt_names: &[],
        description: "Show connected peers",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "passes",
        alt_names: &[],
        description: "Manage passes",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "monitor",
        alt_names: &[],
        description: "Monitor background activity",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "daemon",
        alt_names: &[],
        description: "Manage the background daemon",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "skill-search",
        alt_names: &[],
        description: "Search skills in the skill store",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "skill-learning",
        alt_names: &[],
        description: "Learn a skill interactively",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "skill-store",
        alt_names: &[],
        description: "Browse the skill store",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "memory-stores",
        alt_names: &[],
        description: "Manage shared memory stores",
        category: "Memory",
        sub_commands: &[],
    },
    SlashCommand {
        name: "local-memory",
        alt_names: &[],
        description: "Manage local memory stores",
        category: "Memory",
        sub_commands: &[],
    },
    SlashCommand {
        name: "local-vault",
        alt_names: &[],
        description: "Manage the local vault",
        category: "Security",
        sub_commands: &[],
    },
    SlashCommand {
        name: "vault",
        alt_names: &[],
        description: "Manage remote vaults",
        category: "Security",
        sub_commands: &[],
    },
    SlashCommand {
        name: "heapdump",
        alt_names: &[],
        description: "Dump heap for debugging",
        category: "Debug",
        sub_commands: &[],
    },
    SlashCommand {
        name: "debug-tool-call",
        alt_names: &[],
        description: "Debug a tool call",
        category: "Debug",
        sub_commands: &[],
    },
    SlashCommand {
        name: "perf-issue",
        alt_names: &[],
        description: "Report a performance issue",
        category: "Debug",
        sub_commands: &[],
    },
    SlashCommand {
        name: "claim-main",
        alt_names: &[],
        description: "Claim the main branch (internal)",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "bridge-kick",
        alt_names: &[],
        description: "Kick the bridge connection (internal)",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "init-verifiers",
        alt_names: &[],
        description: "Initialize verifiers",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "insights",
        alt_names: &[],
        description: "Show usage insights",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "advisor",
        alt_names: &[],
        description: "Toggle advisor mode",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "brief",
        alt_names: &[],
        description: "Generate a project brief",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "btw",
        alt_names: &[],
        description: "Ask an off-topic question in a side channel",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "goal",
        alt_names: &[],
        description: "Set, view or clear the project-persistent compatibility goal (/goal --help)",
        category: "Automation",
        sub_commands: &[
            SlashCommand {
                name: "view",
                alt_names: &[],
                description: "View only the explicitly set current goal (local alias)",
                category: "Automation",
                sub_commands: &[],
            },
            SlashCommand {
                name: "clear",
                alt_names: &["stop", "off", "reset", "none", "cancel"],
                description: "Clear only the current goal; use clear all to cancel all unfinished goals",
                category: "Automation",
                sub_commands: &[SlashCommand {
                    name: "all",
                    alt_names: &[],
                    description: "Cancel all unfinished goals without deleting completed or cancelled history",
                    category: "Automation",
                    sub_commands: &[],
                }],
            },
        ],
    },
    SlashCommand {
        name: "autonomy",
        alt_names: &[],
        description: "Toggle the autonomy panel",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "coordinator",
        alt_names: &[],
        description: "Switch coordinator mode",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "proactive",
        alt_names: &[],
        description: "Toggle proactive suggestions",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "artifacts",
        alt_names: &[],
        description: "Browse generated artifacts",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "think-back",
        alt_names: &[],
        description: "Replay thinking traces",
        category: "Session",
        sub_commands: &[],
    },
    SlashCommand {
        name: "stickers",
        alt_names: &[],
        description: "Send a sticker",
        category: "General",
        sub_commands: &[],
    },
    SlashCommand {
        name: "tui",
        alt_names: &[],
        description: "Toggle TUI enhancements panel",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "ultraplan",
        alt_names: &[],
        description: "Run ultraplan (deep planning)",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "ultrareview",
        alt_names: &[],
        description: "Run ultrareview (deep code review)",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "weekly-report",
        alt_names: &[],
        description: "Generate a weekly report",
        category: "Tools",
        sub_commands: &[],
    },
    SlashCommand {
        name: "agents-platform",
        alt_names: &[],
        description: "Open the agents platform view",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "assistant",
        alt_names: &[],
        description: "Open the assistant view",
        category: "Config",
        sub_commands: &[],
    },
    SlashCommand {
        name: "send",
        alt_names: &[],
        description: "Send a message to a peer session",
        category: "Automation",
        sub_commands: &[],
    },
    SlashCommand {
        name: "torch",
        alt_names: &[],
        description: "Run internal diagnostics",
        category: "Debug",
        sub_commands: &[],
    },
];

/// 是否为"已声明待实现"命令（命令集占位）。
/// 实现某命令后把它在 ALL_COMMANDS 里的 category 从 "Pending" 改掉即可。
pub fn is_declared_pending(name: &str) -> bool {
    ALL_COMMANDS
        .iter()
        .any(|c| c.name == name && c.category == "Pending")
}

/// Bare subcommand-style commands should do something useful instead of
/// printing a clap "subcommand required" error. opens a manager for
/// these; our text-mode equivalent is the read-only listing (or memory view).
pub(crate) fn default_subcommand_args(name: &str, args: Vec<String>) -> Vec<String> {
    if !args.is_empty() {
        return args;
    }
    let default = match name {
        "memory" => "show",
        "agents" | "hooks" | "skills" => "list",
        _ => return args,
    };
    vec![default.to_string()]
}

/// 命令解析结果
#[derive(Debug, Clone)]
pub struct ParsedCommand {
    pub path: Vec<String>,
    pub args: String,
}

/// 解析命令路径
/// 输入: "/chat save my-tag"
/// 输出: ParsedCommand { command: chat.save, path: ["chat", "save"], args: "my-tag" }
pub fn parse_command(input: &str) -> Option<ParsedCommand> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }

    let without_slash = &trimmed[1..];
    let parts: Vec<&str> = without_slash.split_whitespace().collect();
    if parts.is_empty() {
        return None;
    }

    let mut current_commands = ALL_COMMANDS;
    let mut found_command: Option<&'static SlashCommand> = None;
    let mut path = Vec::new();
    let mut consumed_parts = 0;

    for (idx, part) in parts.iter().enumerate() {
        // 先尝试主名称匹配
        let mut matched = current_commands.iter().find(|cmd| cmd.name == *part);

        // 如果主名称没匹配，尝试别名
        if matched.is_none() {
            matched = current_commands.iter().find(|cmd| {
                // goal 清除别名仅接受无参数形式，避免 stop all 被规范化为批量取消。
                let goal_clear_with_args = path.first().is_some_and(|name| name == "goal")
                    && cmd.name == "clear"
                    && idx + 1 < parts.len();
                cmd.alt_names.contains(part) && !goal_clear_with_args
            });
        }

        if let Some(cmd) = matched {
            found_command = Some(cmd);
            path.push(cmd.name.to_string());
            consumed_parts = idx + 1;

            if cmd.sub_commands.is_empty() {
                break;
            }
            current_commands = cmd.sub_commands;
        } else {
            break;
        }
    }

    found_command
        .map(|_cmd| {
            // Keep the *original* remainder instead of re-joining split words.
            // Re-joining collapsed runs of spaces and kept quotes attached, so
            // `/memory add "fact  with  spaces"` could never reach the command
            // intact even though treats the trailing text as arguments.
            let args = remainder_after_words(without_slash, consumed_parts).to_string();
            ParsedCommand { path, args }
        })
        .or_else(|| resolve_unique_prefix(without_slash))
}

/// 前缀唯一化兜底（部分命令名也能解析）。
///
/// 精确匹配失败时（用户敲 `/mem` 就回车），在**顶层**命令表里找名字以该
/// 片段为前缀的命令：唯一命中直接解析成它，多个命中保持 None（提交路径
/// 会给出 "did you mean" 提示，浮层照常列出候选）。只处理第一个片段 ——
/// 子命令层级的前缀歧义交给浮层选择，不在这里猜。
fn resolve_unique_prefix(input: &str) -> Option<ParsedCommand> {
    let first = input.split_whitespace().next()?;
    let matches: Vec<&SlashCommand> = ALL_COMMANDS
        .iter()
        .filter(|cmd| cmd.name.starts_with(first))
        .collect();
    match matches.as_slice() {
        [cmd] => Some(ParsedCommand {
            path: vec![cmd.name.to_string()],
            args: remainder_after_words(input, 1).to_string(),
        }),
        _ => None,
    }
}

/// Return the substring after the first `words` whitespace-delimited words,
/// preserving the original spacing and quoting of the remainder.
fn remainder_after_words(input: &str, words: usize) -> &str {
    let mut remaining = input;
    for _ in 0..words {
        remaining = remaining.trim_start();
        match remaining.find(char::is_whitespace) {
            Some(index) => remaining = &remaining[index..],
            None => return "",
        }
    }
    remaining.trim_start()
}

/// Split command arguments the way a shell would for the common cases:
/// whitespace separates tokens, single/double quotes group text, and an empty
/// quoted string is a real (empty) argument. Backslashes are left alone so
/// Windows paths such as `C:\work\file.rs` survive.
///
/// A quote in the middle of a word only opens a quoted section when a matching
/// closing quote exists. Natural-language args such as `/memory add don't
/// forget users' notes` therefore keep their apostrophes instead of treating
/// the rest of the line as an unterminated shell quote.
pub fn split_command_args(args: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut token_started = false;

    for (index, ch) in args.char_indices() {
        match quote {
            Some(delimiter) if ch == delimiter => {
                quote = None;
                token_started = true;
            }
            Some(_) => {
                current.push(ch);
                token_started = true;
            }
            None if ch == '\'' || ch == '"' => {
                let rest = &args[index + ch.len_utf8()..];
                let previous = current.chars().next_back();
                // An apostrophe inside a word is almost always a contraction
                // (`don't`, `user's`) rather than the start of a quoted arg.
                // Allow it only after an assignment/separator, or at token start.
                let can_open = ch == '"'
                    || previous.is_none()
                    || matches!(previous, Some('=') | Some(':') | Some(','));
                if rest.contains(ch) && (!token_started || can_open) {
                    quote = Some(ch);
                } else {
                    // No closing quote: keep it as literal text instead of
                    // swallowing the rest of the line.
                    current.push(ch);
                }
                token_started = true;
            }
            None if ch.is_whitespace() => {
                if token_started {
                    result.push(std::mem::take(&mut current));
                    token_started = false;
                }
            }
            None => {
                current.push(ch);
                token_started = true;
            }
        }
    }

    if token_started {
        result.push(current);
    }
    result
}

/// Convert a parsed command into the argument vector `handle_command` expects.
///
/// Subcommand path segments (`config set`) are arguments too, because dispatch
/// only looks at `path[0]`. The raw trailing text is quote-aware.
pub fn parsed_command_args(parsed: &ParsedCommand) -> Vec<String> {
    let mut args = parsed.path[1..].to_vec();
    args.extend(split_command_args(&parsed.args));
    args
}

/// Resolve a command path (`["config", "set"]`) against `ALL_COMMANDS`.
///
/// Both canonical names and aliases are accepted at every level, so
/// `/help new` finds `clear` and `/help ?` finds `help`.
pub(crate) fn find_command_path(
    parts: &[String],
) -> Option<(&'static SlashCommand, Vec<&'static str>)> {
    if parts.is_empty() {
        return None;
    }

    let mut current = ALL_COMMANDS;
    let mut found = None;
    let mut path = Vec::new();

    for part in parts {
        let matched = current.iter().find(|cmd| {
            cmd.name.eq_ignore_ascii_case(part)
                || cmd
                    .alt_names
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(part))
        })?;
        found = Some(matched);
        path.push(matched.name);
        current = matched.sub_commands;
    }

    found.map(|cmd| (cmd, path))
}

pub(crate) fn canonical_command_name(name: &str) -> String {
    let name = name.trim().trim_start_matches('/');
    ALL_COMMANDS
        .iter()
        .find(|command| {
            command.name.eq_ignore_ascii_case(name)
                || command
                    .alt_names
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(name))
        })
        .map(|command| command.name.to_string())
        .unwrap_or_else(|| name.to_string())
}

pub(crate) fn command_display_for_label(label: &str, fallback_description: &str) -> CommandDisplay {
    let name = label.trim();
    let parts = name
        .trim_start_matches('/')
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>();
    if let Some((command, path)) = find_command_path(&parts) {
        let path = path.join(" ");
        let arguments = declared_arguments(&path, command).unwrap_or_default();
        return CommandDisplay {
            name: name.to_string(),
            arguments,
            description: command_description(command),
            category: command.category,
        };
    }
    CommandDisplay {
        name: name.to_string(),
        arguments: String::new(),
        description: fallback_description
            .replace(['\r', '\n'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        category: "Automation",
    }
}

pub(crate) fn category_label(category: &str) -> String {
    let key = match category {
        "General" => "ui.command.category.general",
        "Configuration" => "ui.command.category.configuration",
        "Config" => "ui.command.category.config",
        "Tools" => "ui.command.category.tools",
        "Session" => "ui.command.category.session",
        "MCP" => "ui.command.category.mcp",
        "Git" => "ui.command.category.git",
        "Security" => "ui.command.category.security",
        "Automation" => "ui.command.category.automation",
        "Utility" => "ui.command.category.utility",
        "Memory" => "ui.command.category.memory",
        "Debug" => "ui.command.category.debug",
        _ => return category.to_string(),
    };
    crate::core::i18n::t1(key)
}

pub(crate) fn help_command_groups() -> Vec<(&'static str, Vec<&'static SlashCommand>)> {
    let categorized = get_categorized_commands();
    HELP_CATEGORIES
        .iter()
        .filter_map(|category| {
            categorized
                .get(category)
                .map(|commands| (*category, commands.clone()))
        })
        .collect()
}

/// Detailed help for one command. Previously `/help <command>` ignored the
/// argument and just reopened the palette, so there was no way to ask what a
/// command does or which subcommands it has.
pub(crate) fn render_command_help(cmd: &SlashCommand, path: &[&str]) -> String {
    let usage_path = if path.is_empty() {
        cmd.name.to_string()
    } else {
        path.join(" ")
    };
    let mut lines = vec![
        format!("# /{}", usage_path),
        String::new(),
        cmd.description.to_string(),
        String::new(),
        format!("**Category:** {}", cmd.category),
        format!(
            "**Usage:** `/{}{}`",
            usage_path,
            if cmd.sub_commands.is_empty() {
                " [args]"
            } else {
                " <subcommand>"
            }
        ),
    ];

    if !cmd.alt_names.is_empty() {
        lines.push(format!(
            "**Aliases:** {}",
            cmd.alt_names
                .iter()
                .map(|alias| format!("`/{}`", alias))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    if !cmd.sub_commands.is_empty() {
        lines.push(String::new());
        lines.push("**Subcommands:**".to_string());
        for sub in cmd.sub_commands {
            lines.push(format!(
                "- `/{} {}` — {}",
                usage_path, sub.name, sub.description
            ));
        }
    }

    lines.join("\n")
}

fn format_command_hint(prefix: &str, cmd: &SlashCommand) -> String {
    format!("{}{} - {}", prefix, cmd.name, cmd.description)
}

/// 按当前输入算出「该补全哪些命令」——命中前缀 + 已排序的候选列表。
///
/// 内联浮层（`get_command_hints`）和命令面板（`command_palette_items`）共用这一份，
/// 否则两条入口会给出不同的排序或不同的子命令层级。返回的 `prefix` 是已消费路径
/// 拼出的完整前缀（`/mcp ` 之类），候选里的 `cmd` 只需要接在它后面。
fn command_candidates(input: &str) -> (String, Vec<&'static SlashCommand>) {
    if !input.starts_with('/') {
        return (String::new(), Vec::new());
    }

    let without_slash = &input[1..];
    let parts: Vec<&str> = without_slash.split_whitespace().collect();

    if parts.is_empty() {
        // 显示所有顶级命令
        return ("/".to_string(), ALL_COMMANDS.iter().collect());
    }

    // 解析已输入的命令路径
    let mut current_commands = ALL_COMMANDS;
    let mut consumed = 0;

    for (idx, part) in parts.iter().enumerate() {
        // Mirror parse_command: aliases are real command spellings, so
        // `/remember ` must descend into memory's subcommands too.
        let matched = current_commands
            .iter()
            .find(|cmd| cmd.name == *part || cmd.alt_names.iter().any(|alias| alias == part));

        if let Some(cmd) = matched {
            consumed = idx + 1;
            if !cmd.sub_commands.is_empty() {
                current_commands = cmd.sub_commands;
            } else {
                // Leaf command: no sub-commands exist.
                // Whether there is more text after it (arguments) or it is an
                // exact match, there are no further completions to offer.
                return (String::new(), Vec::new());
            }
        } else {
            break;
        }
    }

    let prefix = if consumed > 0 {
        format!("/{} ", parts[..consumed].join(" "))
    } else {
        "/".to_string()
    };
    let partial = parts.get(consumed).unwrap_or(&"");
    let partial_lower = partial.to_lowercase();

    // 加权 fuzzy 匹配排序（fuse.js 权重）：
    // 精确名 1000 > 前缀 800 > 名称分段 600 > alias 500/450 > 子序列 300 > 描述词 100
    let mut scored: Vec<(i32, &'static SlashCommand)> = current_commands
        .iter()
        .filter_map(|cmd| fuzzy_score(cmd, &partial_lower).map(|s| (s, cmd)))
        .collect();
    if partial.is_empty() {
        scored.sort_by_key(|(_, cmd)| {
            HELP_CATEGORIES
                .iter()
                .position(|category| *category == cmd.category)
                .unwrap_or(usize::MAX)
        });
    } else {
        scored.sort_by(|a, b| b.0.cmp(&a.0));
    }

    (prefix, scored.into_iter().map(|(_, cmd)| cmd).collect())
}

/// 命令面板（Ctrl+P 同款窗口）里的命令条目。
///
/// 按 [`crate::ui::state::PaletteItem`] 产出，好让 `/` 和 Ctrl+P 共用同一个窗口、
/// 同一套配色和同一个选中行为——以前 `/` 是一块贴在输入框上方的小浮层，颜色和
/// 选中态都跟面板对不上，两套列表看着像两个应用。
///
/// 这里带上 `category`，面板才会按分类渲染出分组标题；`Pending` 分组是刻意保留的：
/// 它如实告诉用户哪些命令声明了但还没实现。
pub fn command_palette_items(input: &str) -> Vec<crate::ui::state::PaletteItem> {
    let (prefix, candidates) = command_candidates(input);
    if candidates.is_empty() {
        return Vec::new();
    }
    candidates
        .into_iter()
        .map(|cmd| {
            let full = format!("{}{}", prefix, cmd.name);
            crate::ui::state::PaletteItem {
                id: format!("command_{}", full.replace(' ', "_")),
                label: full.clone(),
                description: cmd.description.to_string(),
                category: Some(cmd.category.to_string()),
                // Enter 回填输入框并补一个空格，由用户接着敲参数再回车执行。
                action: crate::ui::state::PaletteAction::TypeCommand(format!("{} ", full)),
            }
        })
        .collect()
}

/// 参数占位的声明式表：`命令路径` → `参数说明`。
///
/// 以前这张表写死在 `command_argument_hint` 的 match 里，提示文案、浮层和输入框
/// 内联灰字各自维护一份。声明搬到数据后，新增命令只需加一行，三条提示路径
/// （浮层、`command_usage`、插件弱提示）共用同一份真相源。
const ARGUMENT_HINTS: &[(&str, &str)] = &[
    ("resume", "[session]"),
    ("chat resume", "[session]"),
    ("chat save", "[name]"),
    ("chat share", "[name]"),
    ("chat delete", "<session>"),
    ("goal", "[<condition>|view|clear [all]]"),
    ("loop", "[<interval>] [<prompt...>]"),
    ("loop add", "<name> <minutes> <prompt...>"),
    ("loop remove", "<name>"),
    ("loop pause", "<name>"),
    ("loop resume", "<name>"),
    ("models", "[list|use|<name>|help]"),
];

/// 沿输入解析命中的最深命令节点，返回（`a b` 形式的路径，节点）。
///
/// 别名与大小写折叠沿用原逻辑：`/remember ` 也要能下钻到 memory 的子命令。
fn resolve_command_node(input: &str) -> Option<(String, &'static SlashCommand)> {
    let mut current = ALL_COMMANDS;
    let mut path = Vec::new();
    let mut matched = None;
    for part in input.strip_prefix('/')?.split_whitespace() {
        let Some(cmd) = current.iter().find(|cmd| {
            cmd.name.eq_ignore_ascii_case(part)
                || cmd
                    .alt_names
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(part))
        }) else {
            break;
        };
        path.push(cmd.name);
        matched = Some(cmd);
        if cmd.sub_commands.is_empty() {
            break;
        }
        current = cmd.sub_commands;
    }
    matched.map(|cmd| (path.join(" "), cmd))
}

/// 声明表优先；未声明的父命令退化为子命令清单，叶子命令没有参数提示。
fn declared_arguments(path: &str, cmd: &SlashCommand) -> Option<String> {
    if let Some((_, arguments)) = ARGUMENT_HINTS.iter().find(|(name, _)| *name == path) {
        return Some((*arguments).to_string());
    }
    if cmd.sub_commands.is_empty() {
        return None;
    }
    Some(format!(
        "[{}]",
        cmd.sub_commands
            .iter()
            .map(|child| child.name)
            .collect::<Vec<_>>()
            .join("|")
    ))
}

/// 完整命令名的用法串，例如 `/loop add <name> <minutes> <prompt...>`。
///
/// 输入框内联灰字提示直接消费它（去掉已输入前缀后接在光标后），所以提示内容
/// 不再由渲染层各自拼装。
pub fn command_usage(input: &str) -> Option<String> {
    let (path, cmd) = resolve_command_node(input)?;
    Some(match declared_arguments(&path, cmd) {
        Some(arguments) => format!("/{path} {arguments}"),
        None => format!("/{path}"),
    })
}

/// 命令名完整后显示最近匹配节点的用法，参数和子命令都只是说明，不进入默认选中列表。
pub fn command_argument_hint(input: &str) -> Option<String> {
    let (path, cmd) = resolve_command_node(input)?;
    let detail = if path == "resume" || path == "chat resume" {
        crate::core::i18n::t1("ui.command.resume_hint")
    } else {
        cmd.description.to_string()
    };
    let usage = command_usage(input)?;
    Some(
        crate::core::i18n::t1("ui.command.argument_hint")
            .replace("{usage}", &usage)
            .replace("{detail}", &detail)
            .replace("{command}", &path),
    )
}

/// 插件候选只保留展示元数据，不携带可执行载荷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PluginCommandCandidate {
    pub name: String,
    pub description: String,
}

// 分发表仍接受但静态发现表未声明的兼容入口，不能被插件候选冒名。
const LEGACY_DISPATCH_NAMES: &[&str] = &[
    "agent-create",
    "agent-delete",
    "agent-list",
    "agent-switch",
    "compact-ext",
    "config-export",
    "config-ext",
    "config-import",
    "config-reset",
    "config-set",
    "config-show",
    "debug-log",
    "debug-perf",
    "debug-state",
    "debug-tokens",
    "debug-tools",
    "deep-link",
    "feature-flags",
    "git-blame",
    "git-branch",
    "git-diff",
    "git-log",
    "git-merge",
    "git-rebase",
    "git-stash",
    "git-status",
    "git-tag",
    "mdm",
    "notifications",
    "remote-settings",
    "session-delete",
    "session-export",
    "session-list",
    "session-resume",
    "session-title",
    "suggestions",
    "wiki",
    "workflow-create",
    "workflow-edit",
    "workflow-list",
    "workflow-run",
];

/// 与提交分流保持一致：内置精确名、别名、唯一前缀和兼容入口均不能被插件占用。
pub(crate) fn can_dispatch_plugin_command(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.chars().any(char::is_whitespace)
        && !LEGACY_DISPATCH_NAMES.contains(&name)
        && parse_command(&format!("/{name}")).is_none()
}

fn usable_plugin_candidates(plugins: &[PluginCommandCandidate]) -> Vec<&PluginCommandCandidate> {
    let mut counts = HashMap::new();
    for plugin in plugins {
        *counts.entry(plugin.name.as_str()).or_insert(0usize) += 1;
    }
    plugins
        .iter()
        .filter(|plugin| {
            counts.get(plugin.name.as_str()) == Some(&1)
                && can_dispatch_plugin_command(&plugin.name)
        })
        .collect()
}

/// 插件命令名完整后也只显示说明，沿用内置命令的弱提示文案。
pub(crate) fn command_argument_hint_with_plugins(
    input: &str,
    plugins: &[PluginCommandCandidate],
) -> Option<String> {
    command_argument_hint(input).or_else(|| {
        let name = input.strip_prefix('/')?.split_whitespace().next()?;
        let usable = usable_plugin_candidates(plugins);
        let plugin = usable.iter().find(|plugin| plugin.name == name)?;
        Some(
            crate::core::i18n::t1("ui.command.argument_hint")
                .replace("{usage}", &format!("/{name}"))
                .replace("{detail}", &plugin.description.replace(['\r', '\n'], " "))
                .replace("{command}", name),
        )
    })
}

pub(crate) fn get_command_hints_with_plugins(
    input: &str,
    plugins: &[PluginCommandCandidate],
) -> Vec<String> {
    command_palette_items_with_plugins(input, plugins)
        .into_iter()
        .map(|item| format!("{} - {}", item.label, item.description))
        .collect()
}

pub(crate) fn command_palette_items_with_plugins(
    input: &str,
    plugins: &[PluginCommandCandidate],
) -> Vec<crate::ui::state::PaletteItem> {
    let Some(query) = input.strip_prefix('/') else {
        return Vec::new();
    };
    let usable = usable_plugin_candidates(plugins);
    if query
        .split_whitespace()
        .next()
        .is_some_and(|name| usable.iter().any(|plugin| plugin.name == name))
    {
        // 动态命令是叶子；再次 Enter 必须落到提交，参数也不能被补全覆盖。
        return Vec::new();
    }
    let mut items = command_palette_items(input);
    if !query.is_empty() && query.chars().any(char::is_whitespace) {
        return items;
    }
    let query = query.to_lowercase();
    let mut dynamic: Vec<_> = usable
        .into_iter()
        .filter_map(|plugin| {
            fuzzy_score_parts(&plugin.name, &[], &plugin.description, &query).map(|score| {
                (
                    score,
                    crate::ui::state::PaletteItem {
                        id: format!("plugin_command_{}", plugin.name),
                        label: format!("/{}", plugin.name),
                        description: plugin.description.replace(['\r', '\n'], " "),
                        category: Some("Automation".to_string()),
                        action: crate::ui::state::PaletteAction::TypeCommand(format!(
                            "/{} ",
                            plugin.name
                        )),
                    },
                )
            })
        })
        .collect();
    dynamic.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.label.cmp(&b.1.label)));
    // 静态项保持既有排序与优先级；动态项内部复用相同评分。
    items.extend(dynamic.into_iter().map(|(_, item)| item));
    items
}

/// 获取命令补全提示
pub fn get_command_hints(input: &str) -> Vec<String> {
    let (prefix, candidates) = command_candidates(input);
    if candidates.is_empty() && !prefix.is_empty() {
        return Vec::new();
    }
    candidates
        .into_iter()
        .map(|cmd| format_command_hint(&prefix, cmd))
        .collect()
}

/// 加权 fuzzy 评分；None 表示不匹配。权重fuse.js 配置
/// （commandName 3 > name-parts/aliases 2 > description words 0.5）。
pub(crate) fn fuzzy_score(cmd: &SlashCommand, query: &str) -> Option<i32> {
    fuzzy_score_parts(cmd.name, cmd.alt_names, cmd.description, query)
}

fn fuzzy_score_parts(name: &str, aliases: &[&str], description: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let name = name.to_lowercase();
    let q = query.to_lowercase();

    if name == q {
        return Some(1000);
    }
    if name.starts_with(&q) {
        return Some(800 - (name.len().saturating_sub(q.len())) as i32);
    }
    // 名称分段：按 - _ / 空格及 camelCase 边界拆分
    let name_parts: Vec<String> = split_name_parts(&name);
    if name_parts.iter().any(|p| p.starts_with(&q)) {
        return Some(600);
    }
    // alias 精确 > alias 前缀
    for a in aliases {
        let a = a.to_lowercase();
        if a == q {
            return Some(500);
        }
        if a.starts_with(&q) {
            return Some(450);
        }
    }
    // 名称子序列匹配（越紧凑分越高）
    if let Some(gaps) = subsequence_gaps(&q, &name) {
        return Some(300 - (gaps as i32).min(200));
    }
    // 描述词前缀
    if description
        .to_lowercase()
        .split_whitespace()
        .any(|w| w.starts_with(&q))
    {
        return Some(100);
    }
    None
}

/// 按 - _ / 空格及 camelCase 边界拆分命令名
fn split_name_parts(name: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    for ch in name.chars() {
        if ch == '-' || ch == '_' || ch == '/' || ch == ' ' {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            prev_lower = false;
        } else if ch.is_uppercase() && prev_lower {
            // camelCase 边界
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            current.push(ch.to_ascii_lowercase());
            prev_lower = false;
        } else {
            current.push(ch.to_ascii_lowercase());
            prev_lower = ch.is_lowercase() || ch.is_ascii_digit();
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// 子序列匹配：q 是否为 name 的子序列，返回 Some(跳过的字符数) 或 None
fn subsequence_gaps(q: &str, name: &str) -> Option<usize> {
    let mut qi = q.chars().peekable();
    let mut gaps = 0usize;
    for ch in name.chars() {
        if qi.peek() == Some(&ch) {
            qi.next();
        } else if qi.peek().is_some() {
            gaps += 1;
        }
    }
    if qi.peek().is_none() {
        Some(gaps)
    } else {
        None
    }
}

/// 获取命令分类视图
pub fn get_categorized_commands() -> HashMap<&'static str, Vec<&'static SlashCommand>> {
    let mut categorized: HashMap<&'static str, Vec<&'static SlashCommand>> = HashMap::new();

    for cmd in ALL_COMMANDS {
        categorized.entry(cmd.category).or_default().push(cmd);
    }

    categorized
}

/// 命令的**本地化**描述。
///
/// `SlashCommand::description` 是 `&'static str`，没法直接放 `i18n::t1(...)`
/// 的结果（词典在运行时才装载）。把整张表改成 `String` 改动太大 ——
/// 所以只给需要本地化的命令开一个例外，其余命令照旧用静态串。
///
/// 目前只有 `/poor` 与 `/proactive` 走这条路：它们的描述曾经**承诺了兑现
/// 不了的事**（"skip memory extraction"），文案得跟着行为一起改，而改了
/// 就该跟着界面语言一起变。
pub fn command_description(cmd: &SlashCommand) -> String {
    match cmd.name {
        "poor" => crate::core::i18n::t1("cmd.poor.description"),
        "proactive" => crate::core::i18n::t1("cmd.proactive.description"),
        "evolve" => crate::core::i18n::t1("cmd.evolve.description"),
        _ => cmd.description.to_string(),
    }
}

/// 格式化帮助信息
pub fn format_help() -> String {
    let mut help_text = format!("{}\n\n", crate::core::i18n::t1("ui.command.help.title"));

    for (category, commands) in help_command_groups() {
        help_text.push_str(&format!("{}:\n", category_label(category)));
        let rows = commands
            .into_iter()
            .map(|command| {
                let display = command_display_for_label(&format!("/{}", command.name), "");
                let invocation = if display.arguments.is_empty() {
                    format!("/{}", command.name)
                } else {
                    format!("/{} {}", command.name, display.arguments)
                };
                (invocation, display.description)
            })
            .collect::<Vec<_>>();
        let column_width = rows
            .iter()
            .map(|(invocation, _)| crate::ui::utils::render::display_width(invocation))
            .max()
            .unwrap_or(18)
            .clamp(18, 48);
        for (invocation, description) in rows {
            let padding =
                column_width.saturating_sub(crate::ui::utils::render::display_width(&invocation));
            let description = crate::ui::utils::text::truncate_display(&description, 96);
            help_text.push_str(&format!(
                "  {}{}  {}\n",
                invocation,
                " ".repeat(padding),
                description
            ));
        }
        help_text.push('\n');
    }

    help_text.push_str(&crate::core::i18n::t1("ui.command.help.tip"));
    help_text.push('\n');

    help_text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evolve_description_uses_localized_dictionary_entry() {
        crate::core::i18n::reset_for_tests();
        let evolve = ALL_COMMANDS
            .iter()
            .find(|command| command.name == "evolve")
            .expect("evolve command is declared");
        let description = command_description(evolve);
        assert!(!description.starts_with("cmd.evolve.description"));
        assert_ne!(description, evolve.description);
    }

    fn dynamic_command(name: &str, description: &str) -> PluginCommandCandidate {
        PluginCommandCandidate {
            name: name.to_string(),
            description: description.to_string(),
        }
    }

    #[test]
    fn loop_completion_explains_arguments_and_actions() {
        crate::core::i18n::reset_for_tests();

        assert!(command_argument_hint("/loop")
            .unwrap()
            .contains("[<interval>] [<prompt...>]"));
        assert!(command_argument_hint("/goal")
            .unwrap()
            .contains("[<condition>|view|clear [all]]"));
        for (input, expected) in [
            ("/goal", vec![]),
            ("/goal view", vec!["view"]),
            ("/goal stop", vec!["clear"]),
            ("/goal clear all", vec!["clear", "all"]),
            ("/goal stop all", vec!["stop", "all"]),
            ("/goal off all", vec!["off", "all"]),
            ("/goal reset all", vec!["reset", "all"]),
            ("/goal none all", vec!["none", "all"]),
            ("/goal cancel all", vec!["cancel", "all"]),
            ("/loop", vec![]),
            ("/loop 5m check", vec!["5m", "check"]),
        ] {
            let parsed = parse_command(input).unwrap();
            assert_eq!(parsed_command_args(&parsed), expected, "{input}");
        }
        let hints = get_command_hints("/loop ");
        assert_eq!(
            hints,
            [
                "/loop add - Run a prompt on a schedule",
                "/loop list - Show tasks and next run times",
                "/loop remove - Delete a task by name",
                "/loop pause - Pause future runs without interrupting the current turn",
                "/loop resume - Resume a task after a full interval",
            ]
        );
        let add_hint = command_argument_hint("/loop add").unwrap();
        assert!(
            add_hint.contains("<name> <minutes> <prompt...>"),
            "{add_hint}"
        );
        let remove_hint = command_argument_hint("/loop remove").unwrap();
        assert!(remove_hint.contains("<name>"), "{remove_hint}");
    }

    #[test]
    fn dynamic_plugin_completion_appears_in_hints_and_palette() {
        let plugins = [dynamic_command("fixture-check", "Inspect fixture metadata")];
        let hints = get_command_hints_with_plugins("/fixture-c", &plugins);
        assert_eq!(hints, ["/fixture-check - Inspect fixture metadata"]);
        let palette = command_palette_items_with_plugins("/fixture-c", &plugins);
        assert_eq!(palette.len(), 1);
        assert_eq!(palette[0].label, "/fixture-check");
        assert_eq!(palette[0].description, "Inspect fixture metadata");
        assert!(matches!(
            &palette[0].action,
            crate::ui::state::PaletteAction::TypeCommand(command) if command == "/fixture-check "
        ));
        assert!(get_command_hints_with_plugins("/", &plugins)
            .iter()
            .any(|hint| hint.starts_with("/fixture-check - ")));
    }

    #[test]
    fn dynamic_plugin_completion_respects_executable_names_and_ambiguity() {
        let plugins = [
            dynamic_command("compact", "Do not shadow an alias"),
            dynamic_command("help", "Do not shadow a builtin"),
            dynamic_command("mem", "Do not shadow unique-prefix dispatch"),
            dynamic_command("git-status", "Do not shadow a legacy dispatcher"),
            dynamic_command("fixture-clash", "First ambiguous provider"),
            dynamic_command("fixture-clash", "Second ambiguous provider"),
            dynamic_command("fixture-safe", "Safe plugin command"),
        ];
        let hints = get_command_hints_with_plugins("/", &plugins);
        assert!(!hints.iter().any(|hint| hint.contains("Do not shadow")));
        assert!(!hints.iter().any(|hint| hint.contains("ambiguous provider")));
        assert!(hints
            .iter()
            .any(|hint| hint.starts_with("/fixture-safe - ")));
        let palette = command_palette_items_with_plugins("/", &plugins);
        assert!(!palette.iter().any(|item| item.label == "/fixture-clash"));
        assert!(palette.iter().any(|item| item.label == "/fixture-safe"));
    }

    #[test]
    fn dynamic_plugin_completion_reserves_every_literal_dispatch_arm() {
        let source = include_str!("mod.rs");
        let body = source
            .split("async fn dispatch_command(")
            .nth(1)
            .unwrap()
            .split("\n}\n")
            .next()
            .unwrap();
        for line in body.lines().filter(|line| line.starts_with("        \"")) {
            let pattern = line
                .split("=>")
                .next()
                .unwrap()
                .split(" if ")
                .next()
                .unwrap();
            for name in pattern.split('"').skip(1).step_by(2) {
                let plugin = dynamic_command(name, "Must not shadow dispatcher");
                assert!(usable_plugin_candidates(&[plugin]).is_empty(), "{name}");
            }
        }
    }

    #[test]
    fn dynamic_plugin_completion_preserves_leaves_arguments_and_command_levels() {
        let plugins = [
            dynamic_command("fixture-check", "Inspect fixture metadata"),
            dynamic_command("fixture-child", "Related command"),
        ];
        for input in [
            "/fixture-check",
            "/fixture-check ",
            "/fixture-check --path \"a b\"",
            "/mcp fixture-c",
            "/zzzzzzzzzz",
        ] {
            assert!(
                get_command_hints_with_plugins(input, &plugins).is_empty(),
                "{input}"
            );
            assert!(
                command_palette_items_with_plugins(input, &plugins).is_empty(),
                "{input}"
            );
        }
    }

    #[test]
    fn plugin_subcommands_match_the_executable_clap_commands() {
        let executable =
            <crate::commands::plugin::PluginCommand as clap::Subcommand>::augment_subcommands(
                clap::Command::new("plugin"),
            );
        let expected: std::collections::BTreeSet<_> = executable
            .get_subcommands()
            .map(|command| command.get_name())
            .collect();
        let plugin = ALL_COMMANDS
            .iter()
            .find(|command| command.name == "plugin")
            .expect("plugin command is declared");
        let declared: std::collections::BTreeSet<_> = plugin
            .sub_commands
            .iter()
            .map(|command| command.name)
            .collect();
        assert_eq!(
            declared, expected,
            "executable plugin commands must be discoverable"
        );
    }

    #[test]
    fn plugin_runtime_entry_points_appear_in_completion_and_help() {
        let hints = get_command_hints("/plugin ");
        let palette = command_palette_items("/plugin ");
        let (plugin, path) =
            find_command_path(&["plugin".to_string()]).expect("plugin command is declared");
        let help = render_command_help(plugin, &path);
        for name in [
            "inspect", "validate", "enable", "disable", "update", "run", "hooks", "commands",
            "tools",
        ] {
            let command = format!("/plugin {name}");
            assert!(
                hints
                    .iter()
                    .any(|hint| hint.starts_with(&format!("{command} - "))),
                "missing hint: {command}"
            );
            assert!(
                palette.iter().any(|item| item.label == command),
                "missing palette entry: {command}"
            );
            assert!(
                help.contains(&format!("`{command}`")),
                "missing help: {command}"
            );
        }
    }

    #[test]
    fn plugin_run_preserves_arguments_without_completing_them() {
        for input in [
            "/plugin run",
            "/plugin run custom-check --fix",
            "/plugin commands example-plugin",
        ] {
            assert!(get_command_hints(input).is_empty(), "input={input}");
            assert!(command_palette_items(input).is_empty(), "input={input}");
        }
        let parsed = parse_command("/plugin run custom-check --fix").expect("plugin run parses");
        assert_eq!(parsed.path, vec!["plugin", "run"]);
        assert_eq!(
            parsed_command_args(&parsed),
            vec!["run", "custom-check", "--fix"]
        );
    }

    /// `format_help` 只遍历 `HELP_CATEGORIES` 白名单，分类拼错的命令会从 /help 里消失
    /// （命令仍可用、仍能补全，只是没人找得到）。这条断言把那种静默丢失变成编译后立刻失败。
    #[test]
    fn every_top_level_command_lands_in_a_help_category() {
        let orphans: Vec<&str> = ALL_COMMANDS
            .iter()
            .filter(|c| !HELP_CATEGORIES.contains(&c.category))
            .map(|c| c.name)
            .collect();
        assert!(
            orphans.is_empty(),
            "these commands have a category /help never prints: {:?}",
            orphans
        );
    }

    /// 顶层命令名与别名必须全局唯一：`handle_command` 是一个 `match name`，
    /// 重名的第二个分支永远不会被执行，而声明里看不出这一点；`/help` 与补全也会把
    /// 同一个名字列两遍。
    #[test]
    fn top_level_names_and_aliases_are_unique() {
        let mut seen: HashMap<&str, &str> = HashMap::new();
        let mut clashes: Vec<String> = Vec::new();
        for cmd in ALL_COMMANDS {
            for label in std::iter::once(cmd.name).chain(cmd.alt_names.iter().copied()) {
                if let Some(prev) = seen.insert(label, cmd.name) {
                    clashes.push(format!(
                        "`{}`: claimed by `{}` and `{}`",
                        label, prev, cmd.name
                    ));
                }
            }
        }
        assert!(
            clashes.is_empty(),
            "duplicate command labels ({}):\n  {}",
            clashes.len(),
            clashes.join("\n  ")
        );
    }

    /// 声明在 `ALL_COMMANDS` 却没有 dispatch 的命令会出现在 `/help` 与补全里，
    /// 输入时却报 `Unknown command`。这里嵌入顶层 dispatch 源码做静态检查：
    /// 每个名字（或别名）都必须出现在一个非注释、带 `=>` 的 match 行里。
    #[test]
    fn every_top_level_command_has_a_dispatch_literal() {
        const DISPATCH_SOURCE: &str = include_str!("mod.rs");
        let missing: Vec<&str> = ALL_COMMANDS
            .iter()
            .filter(|command| {
                let labels = std::iter::once(command.name).chain(command.alt_names.iter().copied());
                !labels.into_iter().any(|label| {
                    let literal = format!("\"{}\"", label);
                    DISPATCH_SOURCE.lines().any(|line| {
                        let trimmed = line.trim_start();
                        !trimmed.starts_with("//")
                            && line.contains(&literal)
                            && (line.contains("=>") || line.contains("simple_command_wrapper"))
                    })
                })
            })
            .map(|command| command.name)
            .collect();
        assert!(
            missing.is_empty(),
            "declared but not dispatched in commands/mod.rs: {:?}",
            missing
        );
    }

    /// 曾经被误放进 `/chat` 的 sub_commands 里的那批命令必须留在顶层：`chat::run`
    /// 只认 save/resume/list/delete/share，放在那里既补全出死路径又在 /help 里隐身。
    #[test]
    fn commands_dispatched_at_top_level_are_declared_at_top_level() {
        for name in [
            "export", "rename", "rewind", "diff", "files", "ext", "voice", "teleport", "buddy",
            "network", "schedule", "detach", "commit",
        ] {
            assert!(
                ALL_COMMANDS
                    .iter()
                    .any(|c| c.name == name || c.alt_names.contains(&name)),
                "`/{}` dispatches at top level but is not declared in ALL_COMMANDS",
                name
            );
        }
    }

    /// 裸 `/memory`、`/agents`、`/hooks`、`/skills` 在外部工具里都会打开
    /// 对应的管理界面，至少不能掉进 clap 的 "subcommand required" 报错。
    #[test]
    fn bare_subcommand_commands_get_a_safe_default() {
        assert_eq!(
            default_subcommand_args("memory", Vec::new()),
            vec!["show".to_string()]
        );
        for name in ["agents", "hooks", "skills"] {
            assert_eq!(
                default_subcommand_args(name, Vec::new()),
                vec!["list".to_string()],
                "{name}"
            );
        }
        assert_eq!(
            default_subcommand_args("agents", vec!["create".to_string()]),
            vec!["create".to_string()],
            "explicit args must pass through untouched"
        );
        assert!(
            default_subcommand_args("model", Vec::new()).is_empty(),
            "commands without a default stay untouched"
        );
    }

    /// 主要 `/` 指令必须都能被解析到，而且别名要落到真实 handler
    /// 对应的规范名上。否则补全里看得见、输入后却报 Unknown command。
    #[test]
    fn main_claude_code_commands_resolve_to_canonical_names() {
        let cases = [
            ("/help", "help"),
            ("/clear", "clear"),
            ("/new", "clear"),
            ("/reset", "clear"),
            ("/compact", "compact"),
            ("/config", "config"),
            ("/settings", "config"),
            ("/model", "models"),
            ("/permissions", "permissions"),
            ("/memory", "memory"),
            ("/init", "init"),
            ("/status", "status"),
            ("/cost", "cost"),
            ("/usage", "cost"),
            ("/context", "context"),
            ("/doctor", "doctor"),
            ("/checkup", "doctor"),
            ("/evolve", "evolve"),
            ("/review", "review"),
            ("/plan", "plan"),
            ("/resume", "resume"),
            ("/export", "export"),
            ("/import", "import"),
            ("/rewind", "rewind"),
            ("/agents", "agents"),
            ("/hooks", "hooks"),
            ("/skills", "skills"),
            ("/plugin", "plugin"),
            ("/theme", "theme"),
            ("/login", "login"),
            ("/logout", "logout"),
            ("/add-dir", "add-dir"),
            ("/cd", "cd"),
            ("/branch", "branch"),
            ("/list-agents", "list-agents"),
            ("/reload-skills", "reload-skills"),
            ("/autocompact", "autocompact"),
            ("/todos", "tasks"),
            ("/continue", "continue"),
            ("/fork", "fork"),
            ("/recap", "recap"),
            ("/summary", "summary"),
            ("/output-style", "output-style"),
            ("/effort", "effort"),
            ("/fast", "fast"),
            ("/goal", "goal"),
            ("/insights", "insights"),
            ("/tui", "tui"),
            ("/bug", "bug"),
            ("/feedback", "feedback"),
            ("/release-notes", "release-notes"),
            ("/statusline", "statusline"),
            ("/pr-comments", "pr-comments"),
            ("/security-review", "security-review"),
            ("/simplify", "simplify"),
            ("/run", "run"),
            ("/tasks", "tasks"),
            ("/workflows", "workflows"),
            ("/bashes", "bashes"),
            ("/lint", "lint"),
            ("/upgrade", "upgrade"),
            ("/ide", "ide"),
            ("/teleport", "teleport"),
            ("/sandbox", "sandbox"),
            ("/schedule", "schedule"),
            ("/tag", "tag"),
            ("/keybindings", "keybindings"),
            ("/reload-plugins", "reload-plugins"),
            ("/env", "env"),
            ("/history", "history"),
            ("/mode", "mode"),
            ("/quit", "quit"),
            ("/copy", "copy"),
            ("/diff", "diff"),
            ("/files", "files"),
            ("/rename", "rename"),
            ("/mcp", "mcp"),
        ];

        for (input, canonical) in cases {
            let parsed =
                parse_command(input).unwrap_or_else(|| panic!("`{input}` is not recognized"));
            assert_eq!(
                parsed.path.first().map(String::as_str),
                Some(canonical),
                "`{input}` must dispatch as `/{canonical}`"
            );
        }
    }

    /// 部分命令名的前缀唯一化：`/comp` + Enter 应解析成 `/compact`，
    /// 而不是报 Unknown command。
    #[test]
    fn partial_command_names_resolve_by_unique_prefix() {
        // /comp 在顶层命令里是唯一前缀（compact）
        let parsed = parse_command("/comp focus on API").expect("unique prefix must resolve");
        assert_eq!(parsed.path, vec!["compact".to_string()]);
        assert_eq!(parsed.args, "focus on API");

        // 无参形态
        let parsed = parse_command("/comp").expect("unique prefix must resolve");
        assert_eq!(parsed.path, vec!["compact".to_string()]);
        assert_eq!(parsed.args, "");

        // /mem 是已声明的独立命令（alias of /memory），精确匹配优先于前缀
        let parsed = parse_command("/mem").expect("exact match must win");
        assert_eq!(parsed.path, vec!["mem".to_string()]);

        // 多个命中（前缀歧义）：不猜，交给浮层选择 / "did you mean" 提示
        assert!(
            parse_command("/re").is_none(),
            "ambiguous prefix must not guess"
        );
        // 完全不匹配：同样 None
        assert!(parse_command("/zzz").is_none());
    }

    #[test]
    fn unique_prefix_preserves_raw_argument_spacing() {
        for tail in [
            r#""focus  on API" """#,
            "\"focus\ton API\"\t''",
            "",
            "plain  words",
        ] {
            let full = parse_command(&format!("/compact {tail}")).expect("完整命令应解析");
            let prefix = parse_command(&format!("/comp {tail}")).expect("唯一前缀应解析");
            assert_eq!(prefix.path, full.path);
            assert_eq!(prefix.args, full.args, "原始参数必须保留：{tail:?}");
            assert_eq!(parsed_command_args(&prefix), parsed_command_args(&full));
        }
    }

    /// `/branch` is now a top-level conversation command, while `/git branch`
    /// must keep resolving to the nested Git command instead of being shadowed.
    #[test]
    fn conversation_branch_does_not_shadow_git_branch() {
        let conversation = parse_command("/branch try-a-different-approach").unwrap();
        assert_eq!(
            conversation.path,
            vec!["branch".to_string()],
            "`/branch` must dispatch to the conversation branch command"
        );

        let git = parse_command("/git branch").unwrap();
        assert_eq!(
            git.path,
            vec!["git".to_string(), "branch".to_string()],
            "`/git branch` must keep resolving to the nested Git command"
        );
    }

    /// 把命令名之后的原文当作参数；引号要成组，多个空格不能被压平。
    #[test]
    fn command_arguments_preserve_quotes_and_spacing() {
        assert_eq!(
            split_command_args("one  two"),
            vec!["one".to_string(), "two".to_string()]
        );
        assert_eq!(
            split_command_args("\"fact  with  spaces\" tail"),
            vec!["fact  with  spaces".to_string(), "tail".to_string()]
        );
        assert_eq!(
            split_command_args("'single quoted' C:\\work\\file.rs"),
            vec!["single quoted".to_string(), "C:\\work\\file.rs".to_string()]
        );
        assert_eq!(
            split_command_args("\"\""),
            vec![String::new()],
            "an explicitly empty argument must not disappear"
        );
        assert_eq!(
            split_command_args("unclosed \"rest of text"),
            vec![
                "unclosed".to_string(),
                "\"rest".to_string(),
                "of".to_string(),
                "text".to_string()
            ],
            "an unmatched quote must stay literal instead of eating the line"
        );
        assert_eq!(
            split_command_args("don't break the user's API"),
            vec![
                "don't".to_string(),
                "break".to_string(),
                "the".to_string(),
                "user's".to_string(),
                "API".to_string()
            ],
            "apostrophes in contractions and possessives are not shell quotes"
        );
        assert_eq!(
            split_command_args("output=\"two words\""),
            vec!["output=two words".to_string()],
            "quoted values still group, including after ="
        );

        let parsed = parse_command("/config set model gpt-5").unwrap();
        assert_eq!(parsed.path, vec!["config", "set"]);
        assert_eq!(parsed.args, "model gpt-5");
        assert_eq!(
            parsed_command_args(&parsed),
            vec!["set".to_string(), "model".to_string(), "gpt-5".to_string()]
        );

        let parsed = parse_command("/memory add \"fact  with  spaces\"").unwrap();
        assert_eq!(
            parsed_command_args(&parsed),
            vec!["add".to_string(), "fact  with  spaces".to_string()],
            "memory text must reach the writer exactly as typed"
        );

        let parsed = parse_command("/export \"my notes.md\"").unwrap();
        assert_eq!(parsed.path, vec!["export"]);
        assert_eq!(
            parsed_command_args(&parsed),
            vec!["my notes.md".to_string()]
        );
    }

    /// 补全和解析必须用同一套别名规则：`/remember ` 是 `/memory` 的别名，
    /// 应该继续提示 show/add/refresh，而不是把 "remember" 当模糊搜索词。
    #[test]
    fn completion_descends_through_aliases() {
        let (prefix, candidates) = command_candidates("/remember ");
        assert_eq!(prefix, "/remember ");
        let names: Vec<&str> = candidates.iter().map(|cmd| cmd.name).collect();
        assert!(names.contains(&"add"), "got: {names:?}");
        assert!(names.contains(&"show"), "got: {names:?}");

        let (prefix, candidates) = command_candidates("/config ");
        assert_eq!(prefix, "/config ");
        let names: Vec<&str> = candidates.iter().map(|cmd| cmd.name).collect();
        assert!(names.contains(&"get"), "got: {names:?}");
        assert!(names.contains(&"set"), "got: {names:?}");
    }

    /// 子命令路径也要按别名解析，`/help new` 才能看到 `/clear` 的说明，
    /// `/config set` 也才能被 `/help config set` 找到。
    #[test]
    fn command_paths_follow_aliases_and_subcommands() {
        let parts = vec!["new".to_string()];
        let (command, path) = find_command_path(&parts).expect("alias resolves");
        assert_eq!(command.name, "clear");
        assert_eq!(path, vec!["clear"]);

        let parts = vec!["config".to_string(), "set".to_string()];
        let (command, path) = find_command_path(&parts).expect("nested subcommand resolves");
        assert_eq!(command.name, "set");
        assert_eq!(path, vec!["config", "set"]);

        let parts = vec![
            "config".to_string(),
            "definitely-not-a-subcommand".to_string(),
        ];
        assert!(find_command_path(&parts).is_none());
        assert!(find_command_path(&[]).is_none());
    }

    /// `category: "Pending"` 是"已声明未实现"的哨兵；本轮补齐后不应再有残留。
    #[test]
    fn no_command_is_left_marked_pending() {
        let pending: Vec<&str> = ALL_COMMANDS
            .iter()
            .filter(|c| c.category == "Pending")
            .map(|c| c.name)
            .collect();
        assert!(pending.is_empty(), "still marked Pending: {:?}", pending);
    }

    /// 声明了却没有 dispatch 的命令会**静默失败**：`is_declared_pending()` 只认
    /// `category: "Pending"`，一条 `category: "Automation"` 的悬空声明既出现在
    /// `/help` 与补全里，输入时又报 `Unknown command` —— `/eval` 就是这么烂掉的。
    ///
    /// 这个断言只能靠人维护白名单（没有反射能证明某个 `match` 分支存在），
    /// 但它至少保证"白名单里的都真的接上了"，新增悬空声明时会在这里提醒补名单。
    #[test]
    fn known_dangling_declarations_are_gone() {
        // 历史上出现过的悬空声明：声明在 ALL_COMMANDS，handler 已随子系统删除
        assert!(
            !ALL_COMMANDS.iter().any(|c| c.name == "eval"),
            "`/eval` 仍被声明但没有 handler，/help 与补全会把它列出来",
        );
    }

    /// `/agent-mail`（Phase 5.4b）：声明必须指向真实 handler —— `commands/mod.rs`
    /// 的 match 里有 `"agent-mail" => parity::agent_mail` 分支，且它的子命令
    /// `status` / `probe` / `agents` / `discover` 能被 handler 消化。
    /// 防 /eval 式悬空回归。
    #[test]
    fn agent_mail_is_declared_and_dispatched() {
        let cmd = ALL_COMMANDS
            .iter()
            .find(|c| c.name == "agent-mail")
            .expect("`/agent-mail` should be declared in ALL_COMMANDS (Phase 5.4b)");
        assert_eq!(cmd.category, "Automation");
        // format_help 只打印 HELP_CATEGORIES 里的分类（§ 模块顶注释：承重白名单）。
        assert!(
            HELP_CATEGORIES.contains(&cmd.category),
            "category '{}' is not in HELP_CATEGORIES — the command would be invisible in /help",
            cmd.category
        );
        let sub_names: Vec<&str> = cmd.sub_commands.iter().map(|s| s.name).collect();
        assert_eq!(sub_names, vec!["status", "probe", "agents", "discover"]);
    }

    #[test]
    fn command_display_rows_expose_arguments_and_localized_categories() {
        let loop_row = command_display_for_label("/loop", "fallback");
        assert_eq!(loop_row.name, "/loop");
        assert!(!loop_row.arguments.is_empty());
        assert_eq!(loop_row.category, "Automation");
        assert_eq!(
            category_label("Session"),
            crate::core::i18n::t1("ui.command.category.session")
        );

        let plugin = command_display_for_label("/fixture-check", "Inspect local fixture metadata");
        assert_eq!(plugin.category, "Automation");
        assert!(plugin.arguments.is_empty());
        assert!(plugin
            .description
            .contains("Inspect local fixture metadata"));
    }

    #[test]
    fn formatted_help_lists_every_declared_command_by_category() {
        let help = format_help();
        for command in ALL_COMMANDS {
            assert!(
                help.contains(&format!("/{}", command.name)),
                "{} missing from /help",
                command.name
            );
        }
        for category in HELP_CATEGORIES {
            assert!(help.contains(&format!("{}:", category_label(category))));
        }
    }
}

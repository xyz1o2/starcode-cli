use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct TerminalSetup {
    pub shell: ShellType,
    pub config_path: String,
    pub integration_installed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ShellType {
    Bash,
    Zsh,
    Fish,
    PowerShell,
    Cmd,
}

impl TerminalSetup {
    pub fn detect() -> Self {
        let shell = if cfg!(target_os = "windows") {
            if std::env::var("PSModulePath").is_ok() {
                ShellType::PowerShell
            } else {
                ShellType::Cmd
            }
        } else {
            match std::env::var("SHELL").as_deref() {
                Ok(s) if s.contains("zsh") => ShellType::Zsh,
                Ok(s) if s.contains("fish") => ShellType::Fish,
                Ok(s) if s.contains("bash") => ShellType::Bash,
                _ => ShellType::Bash,
            }
        };

        let config_path = Self::get_config_path(&shell);

        Self {
            shell,
            config_path,
            integration_installed: false,
        }
    }

    fn get_config_path(shell: &ShellType) -> String {
        match shell {
            ShellType::Bash => dirs::home_dir()
                .map(|p| p.join(".bashrc").to_string_lossy().to_string())
                .unwrap_or_else(|| "~/.bashrc".to_string()),
            ShellType::Zsh => dirs::home_dir()
                .map(|p| p.join(".zshrc").to_string_lossy().to_string())
                .unwrap_or_else(|| "~/.zshrc".to_string()),
            ShellType::Fish => dirs::home_dir()
                .map(|p| {
                    p.join(".config")
                        .join("fish")
                        .join("config.fish")
                        .to_string_lossy()
                        .to_string()
                })
                .unwrap_or_else(|| "~/.config/fish/config.fish".to_string()),
            ShellType::PowerShell => "$PROFILE".to_string(),
            ShellType::Cmd => String::new(),
        }
    }

    pub fn install_integration(&mut self) -> Result<(), String> {
        let integration_code = match self.shell {
            ShellType::Bash | ShellType::Zsh => {
                r#"
# StarCode CLI integration
starcode() {
    command starcode "$@"
}
"#
            }
            ShellType::Fish => {
                r#"
# StarCode CLI integration
function starcode
    command starcode $argv
end
"#
            }
            ShellType::PowerShell => {
                r#"
# StarCode CLI integration
function starcode { & starcode.exe @args }
"#
            }
            ShellType::Cmd => return Ok(()),
        };

        if self.config_path.is_empty() {
            return Ok(());
        }

        let path = PathBuf::from(&self.config_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create config directory: {}", e))?;
        }

        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        if existing.contains("# StarCode CLI integration") {
            self.integration_installed = true;
            return Ok(());
        }

        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("Failed to open config file: {}", e))?;

        file.write_all(integration_code.as_bytes())
            .map_err(|e| format!("Failed to write integration: {}", e))?;

        self.integration_installed = true;
        Ok(())
    }

    pub fn uninstall_integration(&mut self) -> Result<(), String> {
        if self.config_path.is_empty() {
            return Ok(());
        }

        let path = PathBuf::from(&self.config_path);
        let existing = std::fs::read_to_string(&path).unwrap_or_default();

        if !existing.contains("# StarCode CLI integration") {
            self.integration_installed = false;
            return Ok(());
        }

        let lines: Vec<&str> = existing.lines().collect();
        let mut new_content = String::new();
        let mut in_integration = false;

        for line in &lines {
            if line.contains("# StarCode CLI integration") {
                in_integration = true;
                continue;
            }

            if in_integration {
                if line.trim().is_empty() && !new_content.ends_with("\n\n") {
                    in_integration = false;
                }
                continue;
            }

            new_content.push_str(line);
            new_content.push('\n');
        }

        std::fs::write(&path, new_content)
            .map_err(|e| format!("Failed to update config file: {}", e))?;

        self.integration_installed = false;
        Ok(())
    }

    pub fn get_setup_instructions(&self) -> String {
        match self.shell {
            ShellType::Bash => {
                format!(
                    "Add to {}:\n  eval \"$(starcode init bash)\"",
                    self.config_path
                )
            }
            ShellType::Zsh => {
                format!(
                    "Add to {}:\n  eval \"$(starcode init zsh)\"",
                    self.config_path
                )
            }
            ShellType::Fish => {
                format!(
                    "Add to {}:\n  starcode init fish | source",
                    self.config_path
                )
            }
            ShellType::PowerShell => {
                "Add to $PROFILE:\n  Invoke-Expression (starcode init powershell)".to_string()
            }
            ShellType::Cmd => "CMD is not supported. Use PowerShell instead.".to_string(),
        }
    }

    pub fn get_shell_name(&self) -> &str {
        match self.shell {
            ShellType::Bash => "bash",
            ShellType::Zsh => "zsh",
            ShellType::Fish => "fish",
            ShellType::PowerShell => "powershell",
            ShellType::Cmd => "cmd",
        }
    }

    pub fn get_init_script(&self) -> String {
        match self.shell {
            ShellType::Bash | ShellType::Zsh => {
                r#"# StarCode CLI init script
_starcode_init() {
    local cur="${COMP_WORDS[COMP_CWORD]}"
    COMPREPLY=($(compgen -W "help clear exit about status chat resume restore mcp memory provider stats cost review terminal-setup vim login logout" -- "$cur"))
}
complete -F _starcode_init starcode
"#
                .to_string()
            }
            ShellType::Fish => {
                r#"# StarCode CLI init script
complete -c starcode -f
complete -c starcode -n '__fish_use_subcommand' -a 'help' -d 'Show help'
complete -c starcode -n '__fish_use_subcommand' -a 'clear' -d 'Clear screen'
complete -c starcode -n '__fish_use_subcommand' -a 'exit' -d 'Exit'
complete -c starcode -n '__fish_use_subcommand' -a 'about' -d 'About'
complete -c starcode -n '__fish_use_subcommand' -a 'status' -d 'Status'
complete -c starcode -n '__fish_use_subcommand' -a 'chat' -d 'Start chat'
complete -c starcode -n '__fish_use_subcommand' -a 'mcp' -d 'MCP commands'
complete -c starcode -n '__fish_use_subcommand' -a 'memory' -d 'Memory commands'
complete -c starcode -n '__fish_use_subcommand' -a 'config' -d 'Configuration'
"#
                .to_string()
            }
            ShellType::PowerShell => {
                r#"# StarCode CLI init script
Register-ArgumentCompleter -CommandName starcode -ScriptBlock {
    param($wordToComplete, $commandAst, $cursorPosition)
    $commands = @('help', 'clear', 'exit', 'about', 'status', 'chat', 'resume', 'restore', 'mcp', 'memory', 'provider', 'stats', 'cost', 'review', 'terminal-setup', 'vim', 'login', 'logout', 'config', 'model', 'tools')
    $commands | Where-Object { $_ -like "$wordToComplete*" } | ForEach-Object { [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }
}
"#
                .to_string()
            }
            ShellType::Cmd => String::new(),
        }
    }
}

/// 终端快捷键冲突的针对性放行指引（供 `/terminal-setup`、`/doctor` 与 `/keybindings` 共用）。
///
/// 明确区分两类占用：VS Code 的 `commandsToSkipShell` 与 tmux `-n` root 表属于**进程外截获**，
/// 应用内 keymap 和 Kitty 键盘协议都无法从外层手里抢回这些按键，只能放行外层或换绑定。
pub fn keybinding_conflict_guide(
    term_program: Option<&str>,
    tmux_present: bool,
    inside_ssh: bool,
) -> String {
    let mut out = String::from("## Keyboard Shortcut Conflicts\n\n");
    let term_label = term_program.unwrap_or("(unknown)");
    out.push_str(&format!(
        "Detected terminal: `{term_program_display}`{tmux_label}\n\n",
        term_program_display = term_label,
        tmux_label = if tmux_present {
            " · **inside tmux** (`TMUX` set)"
        } else {
            ""
        }
    ));
    if inside_ssh {
        out.push_str("Remote SSH session detected: VS Code keybindings live on the **local** client machine, not on this remote host.\n\n");
    }

    out.push_str(
        "StarCode binds `Ctrl+X` chord alternatives so a swallowed `Ctrl+P` never blocks core features:\n         - Command palette: `Ctrl+P` or `Ctrl+X P` (or `/` on an empty prompt)\n         - Quick open file: `Ctrl+Shift+P` or `Ctrl+X Shift+P` (or `Ctrl+X O`)\n\n",
    );

    let term_l = term_program.unwrap_or("").to_ascii_lowercase();
    let is_vscode_family = matches!(
        term_l.as_str(),
        "vscode" | "cursor" | "windsurf" | "vscodium" | "code"
    ) || std::env::var_os("VSCODE_GIT_ASKPASS_MAIN").is_some();
    if is_vscode_family || tmux_present {
        // 在典型冲突终端下把完整片段放在最前面。
    }

    if is_vscode_family {
        out.push_str(
            "### VS Code / Cursor / Windsurf integrated terminal\n\n             VS Code skips `workbench.action.quickOpen` (`Ctrl+P`, `Ctrl+Shift+P`) and `workbench.action.showCommands`\n             (`Ctrl+Shift+P`) to the workbench by default, **even when the terminal is focused**. The key never reaches StarCode.\n\n             **Option A — `settings.json` (preferred, removes these commands from the skip list):**\n             ```json\n             {\n               \"terminal.integrated.commandsToSkipShell\": [\n                 \"-workbench.action.quickOpen\",\n                 \"-workbench.action.quickOpenPreviousEditor\",\n                 \"-workbench.action.showCommands\"\n               ]\n             }\n             ```\n\n             **Option B — `keybindings.json` (scoped to terminal focus only):**\n             ```json\n             [\n               { \"key\": \"ctrl+p\", \"command\": \"-workbench.action.quickOpen\", \"when\": \"terminalFocus\" },\n               { \"key\": \"ctrl+shift+p\", \"command\": \"-workbench.action.showCommands\", \"when\": \"terminalFocus\" }\n             ]\n             ```\n\n             Over Remote SSH, edit these files on your **local** VS Code client.\n\n",
        );
    } else {
        out.push_str(
            "### If running in VS Code / Cursor / Windsurf\n\n             Integrated terminals skip `Ctrl+P` / `Ctrl+Shift+P` to Quick Open by default (`commandsToSkipShell`).\n             Run `/terminal-setup` inside that IDE terminal (or see `docs/15-keybinding-conflicts.md` §15.5) for the\n             exact `commandsToSkipShell` / `keybindings.json` release snippets.\n\n",
        );
    }

    if tmux_present {
        out.push_str(
            "### tmux multiplexer\n\n             tmux does not bind `Ctrl+P` by default, but plugins or custom config can bind root-table keys without prefix:\n             1. Check what tmux intercepts before your shell sees it: `tmux list-keys | grep -iE 'C-p|C-x'`\n             2. Look especially for `bind-key -n C-p ...` (`-n` = no prefix required). Prefix-table bindings only trigger after the tmux prefix (default `Ctrl+B`).\n             3. Either remove/rebind that tmux entry in `~/.tmux.conf` and run `tmux source-file ~/.tmux.conf`, or use `Ctrl+X` chords / a custom `keymap` binding.\n             4. If your tmux prefix itself is `Ctrl+X`, use `unbind-key -n C-x` or remap StarCode bindings via `/keybindings`.\n\n",
        );
    } else {
        out.push_str(
            "### If running inside tmux / screen / Zellij\n\n             Multiplexers intercept their prefix (`Ctrl+B` in tmux, `Ctrl+A` in screen) or custom `-n` root bindings.\n             Check with `tmux list-keys | grep -iE 'C-p|C-x'` or use `Ctrl+X` chord alternatives.\n\n",
        );
    }

    out.push_str(
        "### Customizing and diagnosing inside StarCode\n\n         - Config files (high priority last): `~/.star/settings.json` (`\"keymap\"`), `~/.star/keybindings.json`, `.star/settings.local.json` (`\"keymap\"`).\n         - A binding value replaces all defaults for that action (`[\"ctrl+p\", \"alt+k\"]`); use `null` or `[]` to unbind.\n         - `/keybindings` shows the effective keymap; `/keybindings init` creates a commented `keybindings.json` template.\n         - `/keybindings keys` opens a live raw-key probe: if pressing `Ctrl+P` prints nothing there, an outer layer\n           (VS Code, tmux, OS) swallowed it. Press `Esc` to leave the probe.\n",
    );
    out
}

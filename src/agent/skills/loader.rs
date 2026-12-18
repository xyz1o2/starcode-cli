use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::time::Duration;
use tokio::fs;

use crate::core::config::storage::Storage;

const SHELL_EXEC_TIMEOUT: Duration = Duration::from_secs(5);

/// Argument definition for a skill
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SkillArgument {
    pub name: String,
    pub description: String,
    pub required: bool,
    pub default: Option<String>,
}

/// Full metadata parsed from SKILL.md frontmatter
///
/// 字段语义对齐 Claude Code（<https://code.claude.com/docs/en/skills>），
/// 尤其是两个正交的调用开关：
///
/// | frontmatter | 用户可调 | 模型可自动调 |
/// |---|---|---|
/// | （默认） | | |
/// | `disable-model-invocation: true` | | |
/// | `user-invocable: false` | | |
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    pub when_to_use: Option<String>,
    /// 自定义代理工具白名单；None 表示继承父级。
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub memory: Option<String>,
    #[serde(default)]
    pub max_turns: Option<u32>,
    /// 自定义代理限定的执行 hooks，不进入全局项目 hooks 配置。
    #[serde(skip)]
    pub hooks: Vec<crate::core::hooks::store::ManagedHook>,
    /// 本轮免确认放行的工具（调用 skill 的那一轮有效，下条消息即清）。
    pub allowed_tools: Vec<String>,
    /// 本轮从可用池移除的工具。
    pub disallowed_tools: Vec<String>,
    pub argument_hint: Option<String>,
    pub arguments: Vec<SkillArgument>,
    pub model: Option<String>,
    pub context: Option<String>,
    pub effort: Option<String>,
    /// `context: fork` 时的子代理类型（默认 general-purpose）。
    pub agent: Option<String>,
    /// `context: fork` 时是否后台运行（默认 true）。
    pub background: Option<bool>,
    /// `!cmd` 块用的 shell（bash / powershell）。
    pub shell: Option<String>,
    pub paths: Vec<String>,
    pub disabled: bool,
    /// 模型不得自动调用这个 skill（用户仍可显式调用）。
    pub disable_model_invocation: bool,
    /// 用户不可显式调用（仅模型可用）。
    pub user_invocable: bool,
    pub version: Option<String>,
    /// SPDX 许可表达式或许可证名（官方 SKILL.md frontmatter `license`）。
    /// 纯元数据，不参与行为；serde 默认忽略未知字段，所以旧缓存/旧文件不受影响。
    pub license: Option<String>,
}

impl SkillMetadata {
    /// 这个 skill 是否允许模型自动调用。
    ///
    /// `disable-model-invocation: true` → 不得自动调用。
    pub fn model_may_invoke(&self) -> bool {
        !self.disable_model_invocation
    }

    /// 这个 skill 是否允许用户显式调用。
    ///
    /// `user-invocable: false` → 不可显式调用。默认 true。
    pub fn user_may_invoke(&self) -> bool {
        self.user_invocable
    }

    /// 是否跑在隔离子代理里（`context: fork`）。
    pub fn is_forked(&self) -> bool {
        self.context
            .as_deref()
            .map(|c| c.trim().eq_ignore_ascii_case("fork"))
            .unwrap_or(false)
    }

    /// fork 是否后台运行（默认 true —— 与 Claude Code 一致）。
    pub fn fork_in_background(&self) -> bool {
        self.background.unwrap_or(true)
    }
}

/// `SkillMetadata` 的默认值。
///
/// **手写而不是 derive** —— `user_invocable` 的默认必须是 `true`
/// （Claude Code 语义：默认用户可调），而 `bool` 的 derive 默认是 `false`。
/// 用 derive 的话，「没写 `user-invocable`」会被当成「用户不可调」，
/// 把用户的 skill 全部藏起来 —— 那是**静默失效**，最难查。
impl Default for SkillMetadata {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            when_to_use: None,
            tools: None,
            memory: None,
            max_turns: None,
            hooks: Vec::new(),
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
            argument_hint: None,
            arguments: Vec::new(),
            model: None,
            context: None,
            effort: None,
            agent: None,
            background: None,
            shell: None,
            paths: Vec::new(),
            disabled: false,
            disable_model_invocation: false,
            user_invocable: true,
            version: None,
            license: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillDefinition {
    pub name: String,
    pub description: String,
    pub location: String,
    pub body: String,
    pub disabled: bool,
    pub version: Option<String>,
    pub metadata: SkillMetadata,
}

pub struct SkillLoader;

impl SkillLoader {
    /// 从指定目录加载所有 SKILL.md
    pub async fn load_skills_from_dir(dir: &Path) -> Vec<SkillDefinition> {
        let mut skills = Vec::new();

        if !dir.exists() {
            return skills;
        }

        let mut read_dir = match fs::read_dir(dir).await {
            Ok(rd) => rd,
            Err(_) => return skills,
        };

        while let Ok(Some(entry)) = read_dir.next_entry().await {
            let path = entry.path();
            if path.is_dir() {
                let skill_file = path.join("SKILL.md");
                if skill_file.exists() {
                    if let Some(skill) = Self::load_skill_from_file(&skill_file).await {
                        skills.push(skill);
                    }
                }
            } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.ends_with(".skill.md") {
                    if let Some(skill) = Self::load_skill_from_file(&path).await {
                        skills.push(skill);
                    }
                }
            }
        }

        skills
    }

    /// 从 GitHub 加载 Skill (通过 git clone，支持缓存)
    pub async fn load_skill_from_github(
        repo_url: &str,
        path_in_repo: Option<&str>,
        approval: &dyn crate::core::tools::tools::CommandApproval,
        signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Option<SkillDefinition>, String> {
        let cache_base = Storage::global_star_dir().join("skills_cache");
        Self::load_git_skill_at(repo_url, path_in_repo, &cache_base, approval, signal).await
    }

    async fn load_git_skill_at(
        repo_url: &str,
        path_in_repo: Option<&str>,
        cache_base: &Path,
        approval: &dyn crate::core::tools::tools::CommandApproval,
        signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Option<SkillDefinition>, String> {
        let hash = crate::core::utils::paths::sha256_hex(repo_url.as_bytes());
        let cache_dir = cache_base.join(&hash);

        let (command, cwd) = if cache_dir.exists() {
            ("git pull --ff-only".to_owned(), cache_dir.clone())
        } else {
            (
                format!(
                    "git clone --depth 1 -- {} {}",
                    shell_quote(repo_url),
                    shell_quote(&cache_dir.to_string_lossy())
                ),
                cache_base.to_path_buf(),
            )
        };
        let approved = approval.approve_command(&command, &cwd, signal).await?;
        fs::create_dir_all(&cache_base)
            .await
            .map_err(|error| error.to_string())?;
        approved
            .execute(std::time::Duration::from_secs(60), signal)
            .await?;

        let mut skill_path = cache_dir.clone();
        if let Some(p) = path_in_repo {
            skill_path.push(p);
        }

        if skill_path.is_dir() {
            skill_path.push("SKILL.md");
        }

        Ok(Self::load_skill_from_file(&skill_path).await)
    }

    pub async fn load_skill_from_file(path: &Path) -> Option<SkillDefinition> {
        let content = fs::read_to_string(path).await.ok()?;
        Self::parse_skill_definition(&content, &path.to_string_lossy())
    }

    pub fn parse_skill_definition(content: &str, location: &str) -> Option<SkillDefinition> {
        let (metadata, body) = Self::parse_frontmatter(content);

        if metadata.disabled {
            return None;
        }

        Some(SkillDefinition {
            name: if metadata.name.is_empty() {
                "unknown".to_string()
            } else {
                metadata.name.clone()
            },
            description: metadata.description.clone(),
            location: location.to_string(),
            body,
            disabled: metadata.disabled,
            version: metadata.version.clone(),
            metadata,
        })
    }

    /// Full frontmatter parser supporting YAML arrays and nested fields
    pub fn parse_frontmatter(content: &str) -> (SkillMetadata, String) {
        let mut meta = SkillMetadata::default();
        let mut body = content.to_string();

        let Some(after_first) = content.strip_prefix("---") else {
            return (meta, body);
        };

        let Some(end_idx) = after_first.find("---") else {
            return (meta, body);
        };

        let yaml_str = &after_first[..end_idx];
        body = after_first[end_idx + 3..].trim().to_string();

        let lines: Vec<&str> = yaml_str.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            let trimmed = line.trim();

            if trimmed.is_empty() || trimmed.starts_with('#') {
                i += 1;
                continue;
            }

            // Detect indented array items (part of a multi-line list)
            // Handled by the parent key's parser below

            if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim().to_string();
                let value = v.trim();

                // Check if this key starts a YAML array (next lines are indented items)
                if value.is_empty() {
                    if key == "hooks" {
                        i += 1;
                        meta.hooks = parse_custom_hooks(&lines, &mut i);
                        continue;
                    }
                    // Collect indented array items
                    let mut items = Vec::new();
                    i += 1;
                    while i < lines.len() {
                        let next = lines[i];
                        let next_trimmed = next.trim();
                        if next_trimmed.is_empty() {
                            i += 1;
                            continue;
                        }
                        // Array item starts with "- "
                        if next_trimmed.starts_with("- ") {
                            let item = next_trimmed
                                .trim_start_matches("- ")
                                .trim()
                                .trim_matches('"')
                                .trim_matches('\'')
                                .to_string();
                            items.push(item);
                            i += 1;
                        } else if next.starts_with("  ") || next.starts_with("\t") {
                            // Still indented but not an array item — skip
                            i += 1;
                        } else {
                            break;
                        }
                    }

                    match key.as_str() {
                        "allowed-tools" | "allowed_tools" => meta.allowed_tools = items,
                        "disallowed-tools" | "disallowed_tools" | "disallowedTools" => {
                            meta.disallowed_tools = items
                        }
                        "paths" => meta.paths = items,
                        "tools" | "tool" => meta.tools = Some(items),
                        "arguments" => {
                            // Parse structured arguments from collected items
                            // Each item might be "name: value" or we parse them as argument blocks
                            meta.arguments = parse_argument_items(&lines, &mut i, &items);
                        }
                        _ => {
                            // For unknown keys with arrays, just skip
                        }
                    }
                    continue;
                }

                // Scalar value
                let cleaned = value
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_string();

                match key.as_str() {
                    "name" => meta.name = cleaned,
                    "description" => meta.description = cleaned,
                    "when_to_use" | "when-to-use" => meta.when_to_use = Some(cleaned),
                    "argument_hint" | "argument-hint" => meta.argument_hint = Some(cleaned),
                    "model" => meta.model = Some(cleaned),
                    "memory" => meta.memory = Some(cleaned),
                    "maxTurns" | "max-turns" => meta.max_turns = cleaned.parse().ok(),
                    "context" => meta.context = Some(cleaned),
                    "effort" => meta.effort = Some(cleaned),
                    "agent" => meta.agent = Some(cleaned),
                    "shell" => meta.shell = Some(cleaned),
                    "background" => meta.background = Some(is_truthy(&cleaned)),
                    "disabled" => meta.disabled = is_truthy(&cleaned),
                    // 调用闸门（Claude Code 语义）：默认两个都允许。
                    "disable-model-invocation" | "disable_model_invocation" => {
                        meta.disable_model_invocation = is_truthy(&cleaned)
                    }
                    "user-invocable" | "user_invocable" => {
                        // 默认 true —— 只有显式写成假值才禁用。
                        meta.user_invocable = !is_falsy(&cleaned);
                    }
                    "version" => meta.version = Some(cleaned),
                    "license" => meta.license = Some(cleaned),
                    "allowed-tools" | "allowed_tools" => {
                        // Inline array like: allowed-tools: Bash, Read, Write
                        meta.allowed_tools = parse_inline_csv(&cleaned);
                    }
                    "tools" | "tool" => {
                        meta.tools = Some(parse_inline_csv(&cleaned));
                    }
                    "disallowed-tools" | "disallowed_tools" | "disallowedTools" => {
                        meta.disallowed_tools = parse_inline_csv(&cleaned);
                    }
                    "paths" => {
                        meta.paths = parse_inline_csv(&cleaned);
                    }
                    _ => {}
                }
            }

            i += 1;
        }

        (meta, body)
    }

    /// Perform parameter substitution on skill body content.
    /// Supports `$1`, `$2`, ... for positional args and `${argName}` for named args.
    pub fn substitute_parameters(
        body: &str,
        positional_args: &[String],
        named_args: &HashMap<String, String>,
    ) -> String {
        let mut result = body.to_string();

        // Replace ${argName} first (named args)
        for (name, value) in named_args {
            let placeholder = format!("${{{}}}", name);
            result = result.replace(&placeholder, value);
        }

        // Replace bare `$name` (CC 的具名参数写法：`arguments: [issue]` → `$issue`)。
        //
        // 只替换**声明过的**参数名 —— 否则会顺手把正文里的 shell 变量
        // （`$PATH`、`$HOME`）和 CC 自己的 `$ARGUMENTS` 也换掉。
        //
        // 边界：参数名必须是**完整**的标识符（后面不能再跟字母/数字/下划线），
        // 否则 `$issue_id` 会被 `$issue` 截胡。
        for (name, value) in named_args {
            let mut replaced = String::with_capacity(result.len());
            let mut rest = result.as_str();
            while let Some(start) = rest.find('$') {
                replaced.push_str(&rest[..start]);
                let after = &rest[start + 1..];
                let name_len = name.len();
                if after.len() >= name_len && after[..name_len] == *name {
                    // 后面不能紧跟标识符字符 —— `$issue_id` 不该被 `$issue` 命中。
                    let next = after[name_len..].chars().next();
                    let is_word_char = next
                        .map(|c| c.is_ascii_alphanumeric() || c == '_')
                        .unwrap_or(false);
                    if !is_word_char {
                        replaced.push_str(value);
                        rest = &after[name_len..];
                        continue;
                    }
                }
                // 不是本参数：原样输出 `$`，继续往后找。
                replaced.push('$');
                rest = after;
            }
            replaced.push_str(rest);
            result = replaced;
        }

        // Replace $1, $2, ... (positional args, 1-indexed)
        //
        // 同样要避开 `$10` 被 `$1` 截胡：`$1` 后面紧跟数字时不替换。
        for (i, arg) in positional_args.iter().enumerate() {
            let placeholder = format!("${}", i + 1);
            let mut replaced = String::with_capacity(result.len());
            let mut rest = result.as_str();
            while let Some(start) = rest.find('$') {
                replaced.push_str(&rest[..start]);
                let after = &rest[start + 1..];
                if after.starts_with(&placeholder[1..]) {
                    let next = after[placeholder.len() - 1..].chars().next();
                    let is_digit = next.map(|c| c.is_ascii_digit()).unwrap_or(false);
                    if !is_digit {
                        replaced.push_str(arg);
                        rest = &after[placeholder.len() - 1..];
                        continue;
                    }
                }
                replaced.push('$');
                rest = after;
            }
            replaced.push_str(rest);
            result = replaced;
        }

        result
    }

    /// Check if a skill should be activated based on its `paths` patterns
    /// and the current file paths being worked on.
    /// Returns true if the skill has no paths constraint (always active)
    /// or if any file path matches any pattern.
    pub fn should_activate_skill(skill_paths: &[String], file_paths: &[String]) -> bool {
        if skill_paths.is_empty() {
            return true;
        }

        for pattern in skill_paths {
            let Ok(glob_pattern) = glob::Pattern::new(pattern) else {
                continue;
            };
            for file_path in file_paths {
                if glob_pattern.matches(file_path) {
                    return true;
                }
            }
        }

        false
    }

    /// 渲染 skill 正文：执行 `!cmd` 块 + 参数替换。
    ///
    /// `shell` 字段决定 `!cmd` 用哪个 shell（CC：`bash`（默认）或 `powershell`）。
    /// `shell: 0` 表示把 shell 整个关掉 —— `!cmd` 块原样保留成文本，
    /// 不执行。
    ///
    /// `arguments` 字段定义具名位置参数：`$name` 会被替换成对应的位置参数，
    /// `$ARGUMENTS` 是全部参数的原始串（CC 的约定）。
    pub fn render_skill_prompt(skill: &SkillDefinition) -> String {
        let shell_disabled = skill
            .metadata
            .shell
            .as_deref()
            .map(|s| s.trim() == "0")
            .unwrap_or(false);

        let body = if shell_disabled {
            // shell 关掉：`!cmd` 不执行，原样留着（模型能看到那是什么命令）。
            skill.body.clone()
        } else {
            execute_shell_in_prompt_with(&skill.body, skill.metadata.shell.as_deref())
        };

        body
    }

    /// 目录技能使用零基位置参数：`$0` / `$ARGUMENTS[0]`、具名参数和 `$ARGUMENTS`。
    /// 单次扫描原模板，参数值不会再次被当作占位符解释；不改变 custom agent 的旧替换接口。
    /// 没有占位符时附加参数，避免普通技能正文吞掉用户传入的任务。
    pub fn substitute_skill_arguments(
        body: &str,
        declarations: &[SkillArgument],
        positional: &[String],
    ) -> String {
        let all = positional.join(" ");
        let mut result = String::with_capacity(body.len() + all.len());
        let mut rest = body;
        let mut substituted = false;
        while let Some(start) = rest.find('$') {
            result.push_str(&rest[..start]);
            let after = &rest[start + 1..];
            let indexed = after.strip_prefix("ARGUMENTS[").and_then(|tail| {
                let end = tail.find(']')?;
                let digits = &tail[..end];
                (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
                    .then_some((digits, "ARGUMENTS[".len() + end + 1))
            });
            let digits = after.bytes().take_while(u8::is_ascii_digit).count();
            let shorthand = (digits > 0
                && !after[digits..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
            .then_some((&after[..digits], digits));
            if let Some((digits, consumed)) = indexed.or(shorthand) {
                if let Some(value) = digits.parse::<usize>().ok().and_then(|i| positional.get(i)) {
                    result.push_str(value);
                }
                rest = &after[consumed..];
                substituted = true;
                continue;
            }
            if let Some(tail) = after.strip_prefix("ARGUMENTS") {
                result.push_str(&all);
                rest = tail;
                substituted = true;
                continue;
            }
            let named = declarations
                .iter()
                .enumerate()
                .find_map(|(index, declaration)| {
                    let name = &declaration.name;
                    if name.is_empty() || name.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    let braced = format!("{{{name}}}");
                    if after.starts_with(&braced) {
                        return Some((index, braced.len()));
                    }
                    let tail = after.strip_prefix(name)?;
                    (!tail.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '['))
                        .then_some((index, name.len()))
                });
            if let Some((index, consumed)) = named {
                if let Some(value) = positional.get(index) {
                    result.push_str(value);
                }
                rest = &after[consumed..];
                substituted = true;
                continue;
            }
            result.push('$');
            rest = after;
        }
        result.push_str(rest);
        if !substituted && !all.is_empty() {
            result.push_str("\n\nARGUMENTS: ");
            result.push_str(&all);
        }
        result
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// 只从原始模板识别执行块；执行结果与用户参数都不会再次参与识别。
#[derive(Debug, Clone)]
pub(crate) struct PreparedSkillPrompt {
    body: String,
    commands: Vec<(
        std::ops::Range<usize>,
        crate::core::tools::tools::ApprovedCommand,
    )>,
}

impl PreparedSkillPrompt {
    pub(crate) async fn prepare(
        skill: &SkillDefinition,
        cwd: &Path,
        approval: &dyn crate::core::tools::tools::CommandApproval,
        signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Self, String> {
        let mut commands = Vec::new();
        if skill
            .metadata
            .shell
            .as_deref()
            .is_none_or(|shell| shell.trim() != "0")
        {
            let mut offset = 0;
            while let Some(start) = skill.body[offset..].find("!(") {
                let start = offset + start;
                let after = start + 2;
                if let Some(end) = find_matching_paren(&skill.body[after..]) {
                    let command = &skill.body[after..after + end];
                    let command = if skill
                        .metadata
                        .shell
                        .as_deref()
                        .is_some_and(|shell| shell.eq_ignore_ascii_case("powershell"))
                    {
                        format!("powershell -NoProfile -Command {}", shell_quote(command))
                    } else {
                        command.to_owned()
                    };
                    let approved = approval.approve_command(&command, cwd, signal).await?;
                    offset = after + end + 1;
                    commands.push((start..offset, approved));
                } else {
                    offset = after;
                }
            }
        }
        Ok(Self {
            body: skill.body.clone(),
            commands,
        })
    }

    pub(crate) async fn render(
        &self,
        signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<String, String> {
        // 限制整个模板注入的命令输出；模板自己的正文不占用子进程配额。
        const COMMAND_OUTPUT_BUDGET: usize = 128 * 1024;
        let mut remaining = COMMAND_OUTPUT_BUDGET;
        let mut output = String::new();
        let mut offset = 0;
        for (range, command) in &self.commands {
            output.push_str(&self.body[offset..range.start]);
            let captured = command.execute(SHELL_EXEC_TIMEOUT, signal).await?;
            let keep = captured.floor_char_boundary(remaining.min(captured.len()));
            output.push_str(&captured[..keep]);
            if keep < captured.len() && remaining > 0 {
                output.push_str("\n[Skill command output truncated]\n");
                remaining = 0;
            } else {
                remaining -= keep;
            }
            offset = range.end;
        }
        output.push_str(&self.body[offset..]);
        Ok(output)
    }
}

/// 执行一条 shell 命令，返回合并后的 stdout/stderr。
///
/// `powershell: true` 时走 `powershell -Command`（Windows）；
/// 否则走 `sh -c`。
fn execute_single_shell_with(cmd: &str, powershell: bool) -> String {
    let mut command = std::process::Command::new(if powershell { "powershell" } else { "sh" });
    if powershell {
        command.arg("-Command");
    } else {
        command.arg("-c");
    }
    let mut child = match command
        .arg(cmd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return format!("[shell error: failed to spawn: {}]", e),
    };

    let deadline = std::time::Instant::now() + SHELL_EXEC_TIMEOUT;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = String::new();
                let mut stderr = String::new();
                if let Some(ref mut out) = child.stdout {
                    let _ = out.read_to_string(&mut stdout);
                }
                if let Some(ref mut err) = child.stderr {
                    let _ = err.read_to_string(&mut stderr);
                }

                let mut result = stdout;
                if !stderr.is_empty() {
                    if !result.is_empty() {
                        result.push('\n');
                    }
                    result.push_str(&format!("[stderr]\n{}", stderr));
                }
                if !status.success() {
                    if !result.is_empty() {
                        result.push('\n');
                    }
                    result.push_str(&format!("[exit code: {}]", status.code().unwrap_or(-1)));
                }
                return result;
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return format!(
                        "[shell error: command timed out after {}s]",
                        SHELL_EXEC_TIMEOUT.as_secs()
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let _ = child.kill();
                return format!("[shell error: {}]", e);
            }
        }
    }
}

pub fn execute_shell_in_prompt(content: &str) -> String {
    execute_shell_in_prompt_with(content, None)
}

/// 执行正文里的 `!(cmd)` 块。
///
/// `shell` 指定用哪个 shell（CC：`bash`（默认）或 `powershell`）。
/// `None` = 用默认的 `sh`（Unix 语义；Windows 上也是 `sh`，因为
/// `execute_single_shell` 走 `sh -c`）。
pub fn execute_shell_in_prompt_with(content: &str, shell: Option<&str>) -> String {
    let use_powershell = shell
        .map(|s| s.trim().eq_ignore_ascii_case("powershell"))
        .unwrap_or(false);

    let mut result = String::new();
    let mut remaining = content;

    while let Some(start) = remaining.find("!(") {
        result.push_str(&remaining[..start]);

        let after_open = &remaining[start + 2..];
        if let Some(end) = find_matching_paren(after_open) {
            let cmd = &after_open[..end];
            let output = execute_single_shell_with(cmd, use_powershell);
            result.push_str(&output);
            remaining = &after_open[end + 1..];
        } else {
            result.push_str("!(");
            remaining = after_open;
        }
    }

    result.push_str(remaining);
    result
}

fn find_matching_paren(s: &str) -> Option<usize> {
    let mut depth = 0;
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut prev_char = '\0';

    for (i, c) in s.char_indices() {
        match c {
            '\'' if !in_double_quote && prev_char != '\\' => in_single_quote = !in_single_quote,
            '"' if !in_single_quote && prev_char != '\\' => in_double_quote = !in_double_quote,
            '(' if !in_single_quote && !in_double_quote => depth += 1,
            ')' if !in_single_quote && !in_double_quote => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            _ => {}
        }
        prev_char = c;
    }
    None
}

/// Parse argument items from YAML block.
/// Supports both simple list items and structured blocks.
fn parse_custom_hooks(
    lines: &[&str],
    index: &mut usize,
) -> Vec<crate::core::hooks::store::ManagedHook> {
    use crate::core::hooks::store::{ManagedHook, ManagedHookEvent};
    let mut hooks = Vec::new();
    while *index < lines.len() {
        let line = lines[*index];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            *index += 1;
            continue;
        }
        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        if indent == 0 {
            break;
        }
        let Some(rest) = trimmed.strip_prefix("- ") else {
            *index += 1;
            continue;
        };
        let item_indent = indent;
        let mut fields = HashMap::new();
        if let Some((key, value)) = rest.split_once(':') {
            fields.insert(
                key.trim().to_owned(),
                value.trim().trim_matches(['"', '\'']).to_owned(),
            );
        }
        *index += 1;
        // 只有比列表项更深的缩进才属于当前 hook；相同缩进的下一项
        // 必须留给外层循环，否则两个 hook 会被合并成一个。
        while *index < lines.len() {
            let nested = lines[*index];
            let nested_trimmed = nested.trim();
            if nested_trimmed.is_empty() {
                *index += 1;
                continue;
            }
            let nested_indent = nested.len() - nested.trim_start_matches([' ', '\t']).len();
            if nested_indent <= item_indent {
                break;
            }
            if let Some((key, value)) = nested_trimmed.split_once(':') {
                fields.insert(
                    key.trim().to_owned(),
                    value.trim().trim_matches(['"', '\'']).to_owned(),
                );
            }
            *index += 1;
        }
        let event = fields
            .get("event")
            .and_then(|value| ManagedHookEvent::parse(value));
        let command = fields
            .get("command")
            .filter(|value| !value.trim().is_empty());
        if let (Some(event), Some(command)) = (event, command) {
            hooks.push(ManagedHook {
                name: format!("definition:{}", event.as_str()),
                event,
                command: command.clone(),
                timeout_secs: fields
                    .get("timeout")
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(600),
                blocking: fields
                    .get("blocking")
                    .is_some_and(|value| matches!(value.as_str(), "true" | "yes" | "1")),
                enabled: true,
                created_at: 0,
                updated_at: 0,
                source: Some("custom-agent-definition".into()),
                working_dir: None,
                matcher: fields.get("matcher").cloned(),
                once: fields.get("once").is_some_and(|value| value == "true"),
                status_message: fields
                    .get("statusMessage")
                    .or_else(|| fields.get("status-message"))
                    .cloned(),
                args: None,
                run_async: fields.get("async").is_some_and(|value| value == "true"),
                async_rewake: fields
                    .get("asyncRewake")
                    .is_some_and(|value| value == "true"),
            });
        }
    }
    hooks
}

fn parse_argument_items(_lines: &[&str], _pos: &mut usize, items: &[String]) -> Vec<SkillArgument> {
    let mut args = Vec::new();

    // Try to parse structured arguments: each item could be "name: description"
    // or we look for multi-line blocks with name/description sub-keys
    for item in items {
        if let Some((name, desc)) = item.split_once(':') {
            args.push(SkillArgument {
                name: name.trim().to_string(),
                description: desc.trim().to_string(),
                required: false,
                default: None,
            });
        } else {
            // Single word as argument name
            args.push(SkillArgument {
                name: item.clone(),
                description: String::new(),
                required: false,
                default: None,
            });
        }
    }

    args
}

/// 解析 frontmatter 里的行内工具列表。
///
/// Claude Code 的口径（<https://code.claude.com/docs/en/skills>）：
/// "Accepts a space- or comma-separated string, or a YAML list."
///
/// 所以**空格和逗号都要当分隔符**。以前只按逗号切，于是
/// `allowed-tools: Bash Read Write` 被当成一个叫
/// "Bash Read Write" 的工具 —— 授权静默失效（工具名对不上，
/// 免确认不生效，用户还在弹窗里点）。
fn parse_inline_csv(value: &str) -> Vec<String> {
    let normalized = value.trim().trim_start_matches('[').trim_end_matches(']');
    normalized
        .split([',', ' ', '\t'])
        .map(|s| {
            s.trim()
                .trim_matches('"')
                .trim_matches('\'')
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// frontmatter 布尔值的真值判定。
///
/// Claude Code 的口径（<https://code.claude.com/docs/en/skills>）：
/// "Boolean fields accept `yes`, `no`, `on`, `off`, `1`, and `0` in any letter
/// case, in addition to `true` and `false`."
///
/// 所以真值 = `true` / `yes` / `on` / `1`（任意大小写）。
fn is_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// frontmatter 布尔值的假值判定（`is_truthy` 的反面）。
///
/// 单独一个函数而不是 `!is_truthy(...)`：**空值与无法识别的值不是"假"**。
/// `user-invocable: `（写了 key 但没给值）应当按"没写"处理 —— 也就是
/// 保持默认的 true，而不是当成 false 把用户的 skill 藏起来。
fn is_falsy(value: &str) -> bool {
    matches!(
        value.trim().to_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta_of(yaml: &str) -> SkillMetadata {
        let content = format!("---\n{yaml}\n---\n\nbody\n");
        let (meta, _) = SkillLoader::parse_frontmatter(&content);
        meta
    }

    #[cfg(unix)]
    struct ApproveFixture;

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl crate::core::tools::tools::CommandApproval for ApproveFixture {
        async fn approve_command(
            &self,
            command: &str,
            cwd: &Path,
            _signal: Option<&tokio_util::sync::CancellationToken>,
        ) -> Result<crate::core::tools::tools::ApprovedCommand, String> {
            Ok(crate::core::tools::tools::ApprovedCommand::new(
                command.to_owned(),
                cwd.to_owned(),
            ))
        }
    }

    #[cfg(unix)]
    struct DenyFixture;

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl crate::core::tools::tools::CommandApproval for DenyFixture {
        async fn approve_command(
            &self,
            _command: &str,
            _cwd: &Path,
            _signal: Option<&tokio_util::sync::CancellationToken>,
        ) -> Result<crate::core::tools::tools::ApprovedCommand, String> {
            Err("fixture denied".into())
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_git_loader_uses_only_an_approved_local_fixture() {
        let directory = tempfile::tempdir().expect("git fixture");
        let repo = directory.path().join("source");
        fs::create_dir_all(&repo).await.expect("fixture directory");
        fs::write(
            repo.join("SKILL.md"),
            "---\nname: local-git-fixture\n---\nfixture body",
        )
        .await
        .expect("fixture skill");
        let initialized = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .arg(&repo)
            .status()
            .expect("git init");
        assert!(initialized.success());
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["add", "SKILL.md"])
            .status()
            .expect("git add")
            .success());
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "fixture"
            ])
            .status()
            .expect("git fixture commit")
            .success());
        let cache = directory.path().join("cache");
        let denied = SkillLoader::load_git_skill_at(
            &repo.to_string_lossy(),
            None,
            &cache,
            &DenyFixture,
            None,
        )
        .await
        .expect_err("denial must stop before git");
        assert_eq!(denied, "fixture denied");
        assert!(!cache.exists());
        let skill = SkillLoader::load_git_skill_at(
            &repo.to_string_lossy(),
            None,
            &cache,
            &ApproveFixture,
            None,
        )
        .await
        .expect("approved local clone")
        .expect("fixture skill loads");
        assert_eq!(skill.name, "local-git-fixture");
        assert!(skill.body.contains("fixture body"));
        assert!(SkillLoader::load_git_skill_at(
            &repo.to_string_lossy(),
            None,
            &cache,
            &ApproveFixture,
            None,
        )
        .await
        .expect("approved local pull")
        .is_some());
    }

    #[cfg(unix)]
    struct ApproveEcho;

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl crate::core::tools::tools::CommandApproval for ApproveEcho {
        async fn approve_command(
            &self,
            command: &str,
            cwd: &Path,
            _signal: Option<&tokio_util::sync::CancellationToken>,
        ) -> Result<crate::core::tools::tools::ApprovedCommand, String> {
            assert_eq!(command, "$ARGUMENTS");
            Ok(crate::core::tools::tools::ApprovedCommand::new(
                "printf approved".to_owned(),
                cwd.to_owned(),
            ))
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn skill_arguments_cannot_create_new_shell_blocks() {
        let (mut metadata, body) = SkillLoader::parse_frontmatter(
            "---\nname: injection\n---\nbefore !($ARGUMENTS) after $value",
        );
        metadata.arguments = vec![SkillArgument {
            name: "value".to_owned(),
            description: String::new(),
            required: true,
            default: None,
        }];
        let skill = SkillDefinition {
            name: "injection".to_owned(),
            description: String::new(),
            location: "fixture".to_owned(),
            body,
            disabled: false,
            version: None,
            metadata,
        };
        let prepared = PreparedSkillPrompt::prepare(&skill, Path::new("."), &ApproveEcho, None)
            .await
            .expect("template command should be prepared");
        let rendered = prepared
            .render(None)
            .await
            .expect("approved command should run");
        let substituted = SkillLoader::substitute_skill_arguments(
            &rendered,
            &skill.metadata.arguments,
            &["$(printf injected)".to_owned()],
        );
        assert_eq!(substituted, "before approved after $(printf injected)");
    }

    /// 布尔值按 Claude Code 的口径：`true/false/yes/no/on/off/1/0`，任意大小写。
    ///
    /// 官方文档："Boolean fields accept `yes`, `no`, `on`, `off`, `1`, and `0`
    /// in any letter case, in addition to `true` and `false`."
    #[test]
    fn booleans_accept_the_documented_spellings() {
        for truthy in ["true", "TRUE", "yes", "Yes", "on", "ON", "1"] {
            let meta = meta_of(&format!("disable-model-invocation: {truthy}"));
            assert!(meta.disable_model_invocation, "`{truthy}` 应当被当作真");
        }
        for falsy in ["false", "FALSE", "no", "No", "off", "OFF", "0"] {
            let meta = meta_of(&format!("disable-model-invocation: {falsy}"));
            assert!(!meta.disable_model_invocation, "`{falsy}` 应当被当作假");
        }
    }

    /// `user-invocable` 的**默认是 true** —— 写错默认值会把用户的 skill 全部藏起来。
    ///
    /// 那是静默失效：用户看不到任何症状，只是 skill 永远不被调用。
    #[test]
    fn user_invocable_defaults_to_true() {
        // 完全不写这个字段。
        let meta = meta_of("description: d");
        assert!(meta.user_invocable, "默认必须允许用户调用");
        assert!(meta.user_may_invoke());

        // 显式写 false 才禁用。
        let meta = meta_of("user-invocable: false");
        assert!(!meta.user_invocable);
        assert!(!meta.user_may_invoke());

        // 显式写 true 保持允许。
        let meta = meta_of("user-invocable: true");
        assert!(meta.user_invocable);
    }

    /// 空值 / 无法识别的值**不是**「假」—— `user-invocable:` 写了 key 没给值
    /// 应当按「没写」处理（保持默认 true），而不是把 skill 藏起来。
    #[test]
    fn an_unrecognized_boolean_is_not_false() {
        let meta = meta_of("user-invocable: maybe");
        assert!(
            meta.user_invocable,
            "无法识别的值不该被当成 false（那会静默藏起用户的 skill）"
        );
    }

    /// 两个调用闸门是**正交**的。
    #[test]
    fn the_two_invocation_gates_are_orthogonal() {
        // 默认：两个都能调。
        let meta = meta_of("description: d");
        assert!(meta.model_may_invoke());
        assert!(meta.user_may_invoke());

        // disable-model-invocation：只有模型不能调。
        let meta = meta_of("disable-model-invocation: true");
        assert!(!meta.model_may_invoke());
        assert!(meta.user_may_invoke());

        // user-invocable: false：只有用户不能调。
        let meta = meta_of("user-invocable: false");
        assert!(meta.model_may_invoke());
        assert!(!meta.user_may_invoke());

        // 两个都设：两个都不能。
        let meta = meta_of("disable-model-invocation: true\nuser-invocable: false");
        assert!(!meta.model_may_invoke());
        assert!(!meta.user_may_invoke());
    }

    /// `allowed-tools` / `disallowed-tools` 两种写法都认：
    /// 空格分隔、逗号分隔、YAML 列表。
    #[test]
    fn tool_lists_accept_every_documented_form() {
        let meta = meta_of("allowed-tools: Bash Read Write");
        assert_eq!(meta.allowed_tools, vec!["Bash", "Read", "Write"]);

        let meta = meta_of("allowed-tools: Bash, Read");
        assert_eq!(meta.allowed_tools, vec!["Bash", "Read"]);

        let meta = meta_of("allowed-tools:\n  - Bash\n  - Grep");
        assert_eq!(meta.allowed_tools, vec!["Bash", "Grep"]);

        let meta = meta_of("disallowed-tools: AskUserQuestion");
        assert_eq!(meta.disallowed_tools, vec!["AskUserQuestion"]);

        let meta = meta_of("disallowedTools: Bash Read");
        assert_eq!(meta.disallowed_tools, vec!["Bash", "Read"]);

        let meta = meta_of("disallowed-tools:\n  - AskUserQuestion\n  - WebFetch");
        assert_eq!(meta.disallowed_tools, vec!["AskUserQuestion", "WebFetch"]);
    }

    /// `context: fork` 与 `background` 的默认值。
    #[test]
    fn fork_defaults_follow_claude_code() {
        let meta = meta_of("description: d");
        assert!(!meta.is_forked(), "默认不是 fork");
        // CC：background 默认 true（后台跑）。
        assert!(meta.fork_in_background());

        let meta = meta_of("context: fork");
        assert!(meta.is_forked());
        assert!(meta.fork_in_background(), "background 默认必须是 true");

        let meta = meta_of("context: fork\nbackground: false");
        assert!(meta.is_forked());
        assert!(!meta.fork_in_background(), "background: false 必须生效");

        // 大小写不敏感。
        let meta = meta_of("context: FORK");
        assert!(meta.is_forked());
    }

    /// `agent` / `shell` / `model` 等标量字段。
    #[test]
    fn scalar_fields_are_parsed() {
        let meta = meta_of("model: gpt-4o\nagent: Explore\nshell: powershell");
        assert_eq!(meta.model.as_deref(), Some("gpt-4o"));
        assert_eq!(meta.agent.as_deref(), Some("Explore"));
        assert_eq!(meta.shell.as_deref(), Some("powershell"));
    }

    #[test]
    fn custom_agent_fields_and_hooks_are_parsed_without_shell_execution() {
        let meta = meta_of("tools: Read, Grep\ndisallowedTools: Bash\nmemory: project\nmaxTurns: 9\nhooks:\n  - event: PreToolUse\n    command: printf ok\n    blocking: true\n    once: true\n  - event: PostToolUse\n    command: printf done\n");
        assert_eq!(
            meta.tools.as_deref(),
            Some(["Read".to_string(), "Grep".to_string()].as_slice())
        );
        assert_eq!(meta.disallowed_tools, vec!["Bash"]);
        assert_eq!(meta.memory.as_deref(), Some("project"));
        assert_eq!(meta.max_turns, Some(9));
        assert_eq!(meta.hooks.len(), 2);
        assert_eq!(
            meta.hooks[0].event,
            crate::core::hooks::store::ManagedHookEvent::PreToolUse
        );
        assert!(meta.hooks[0].blocking);
        assert!(meta.hooks[0].once);
        assert_eq!(
            meta.hooks[1].event,
            crate::core::hooks::store::ManagedHookEvent::PostToolUse
        );
    }

    /// 官方 SKILL.md frontmatter 的 `license` 字段（纯元数据）。
    #[test]
    fn license_frontmatter_is_captured() {
        let meta = meta_of("name: s\nlicense: MIT\n");
        assert_eq!(meta.license.as_deref(), Some("MIT"));
        // 没写时不报错，回落 None（serde 对 Option 字段缺省即 None）。
        let meta = meta_of("name: s\n");
        assert_eq!(meta.license, None);
    }

    /// 参数替换：具名参数、零基索引和全部参数。
    #[test]
    fn arguments_are_substituted_by_position() {
        let declarations = vec![
            SkillArgument {
                name: "issue".to_string(),
                description: String::new(),
                required: true,
                default: None,
            },
            SkillArgument {
                name: "branch".to_string(),
                description: String::new(),
                required: true,
                default: None,
            },
        ];

        let body = "fix $issue on $branch ($0 / $1) indexed=[$ARGUMENTS[1]] all=[$ARGUMENTS]";
        let out = SkillLoader::substitute_skill_arguments(
            body,
            &declarations,
            &["42".to_string(), "main".to_string()],
        );
        assert!(out.contains("fix 42 on main"), "{out}");
        assert!(out.contains("(42 / main)"), "{out}");
        assert!(out.contains("indexed=[main]"), "{out}");
        assert!(out.contains("all=[42 main]"), "{out}");
    }

    /// 与参考规则一致：缺失位置对应空串，未知 shell 变量保持原样。
    #[test]
    fn a_missing_argument_is_empty() {
        let declarations = vec![SkillArgument {
            name: "issue".to_string(),
            description: String::new(),
            required: true,
            default: None,
        }];
        let out = SkillLoader::substitute_skill_arguments("fix $issue now", &declarations, &[]);
        assert_eq!(out, "fix  now");
    }

    #[test]
    fn undeclared_indexed_arguments_are_zero_based_and_values_are_not_reparsed() {
        let args = vec![
            "$1 中文".to_string(),
            "".to_string(),
            r"C:\work\path".to_string(),
        ];
        let out = SkillLoader::substitute_skill_arguments(
            "$0|$1|$ARGUMENTS[2]|$99|$0suffix|$PATH",
            &[],
            &args,
        );
        assert_eq!(out, "$1 中文||C:\\work\\path||$0suffix|$PATH");
        assert_eq!(
            SkillLoader::substitute_skill_arguments("task", &[], &args),
            "task\n\nARGUMENTS: $1 中文  C:\\work\\path"
        );
        assert_eq!(
            SkillLoader::substitute_skill_arguments("$ARGUMENTS", &[], &args),
            "$1 中文  C:\\work\\path"
        );
        assert_eq!(
            SkillLoader::substitute_skill_arguments("task", &[], &[]),
            "task"
        );
    }

    /// `shell: 0` → `!cmd` 块**不执行**，原样留在正文里。
    #[test]
    fn shell_zero_disables_command_execution() {
        let content = "---\nname: s\nshell: 0\n---\n\nbefore !(echo hi) after\n";
        let (meta, body) = SkillLoader::parse_frontmatter(content);
        let skill = SkillDefinition {
            name: "s".to_string(),
            description: String::new(),
            location: "/tmp/s".to_string(),
            body,
            disabled: false,
            version: None,
            metadata: meta,
        };
        let rendered = SkillLoader::render_skill_prompt(&skill);
        assert!(
            rendered.contains("!(echo hi)"),
            "shell: 0 时命令不该被执行（原文要留着）：{rendered}"
        );
    }

    /// `---` 必须是文件第一行 —— 否则整份文件当正文（CC 的明确要求）。
    #[test]
    fn frontmatter_must_start_on_the_first_line() {
        let content = "\n---\nname: x\n---\n\nbody\n";
        let (meta, body) = SkillLoader::parse_frontmatter(content);
        assert!(
            meta.name.is_empty(),
            "第一行不是 --- 时不该解析出 frontmatter"
        );
        assert!(body.contains("---"), "整份文件应当当正文");
    }
}

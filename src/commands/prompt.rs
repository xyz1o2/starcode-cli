//! 命令与子代理提示词加载。
//!
//! 所有命令/子代理提示词模板集中维护在
//! `src/core/prompts/system-prompts/agent-prompt-commands.md`，每个模板以
//! `## prompt: <name>` 分段；与系统提示词、工具描述共用内嵌资源、外部覆盖目录
//! 和 mtime 缓存，代码里只保留参数装配与流程分支。
use crate::core::prompts::loader;
use crate::core::prompts::tool_descriptions::strip_frontmatter;

const COMMAND_PROMPTS_FILE: &str = "agent-prompt-commands.md";
const SECTION_PREFIX: &str = "## prompt: ";

/// 从合并模板文件中按 `## prompt: <name>` 取出单个提示词正文。
fn extract_prompt_body<'a>(body: &'a str, name: &str) -> &'a str {
    let mut current: Option<&str> = None;
    let mut section_start = 0usize;
    let mut offset = 0usize;
    for line in body.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let Some(rest) = line.trim_start().strip_prefix(SECTION_PREFIX) else {
            continue;
        };
        if let Some(found) = current {
            if found == name {
                return body[section_start..line_start].trim_matches('\n');
            }
        }
        current = Some(rest.trim());
        section_start = offset;
    }
    match current {
        Some(found) if found == name => body[section_start..].trim_matches('\n'),
        _ => "",
    }
}

/// 加载合并模板文件中的指定分段，去掉 frontmatter 元数据并替换 `{key}` 占位符。
fn load_prompt_section(name: &str, vars: &[(&str, &str)]) -> String {
    let template = loader::load_prompt(COMMAND_PROMPTS_FILE).replace("\r\n", "\n");
    let body = strip_frontmatter(&template);
    let section = extract_prompt_body(body, name);
    debug_assert!(
        !section.trim().is_empty(),
        "missing prompt template: {COMMAND_PROMPTS_FILE}#{name}"
    );
    let rendered = loader::render_template(section, vars);
    rendered.trim_matches('\n').to_string()
}

/// 加载 slash 命令发给模型的指令模板。
pub(crate) fn command_prompt(name: &str, vars: &[(&str, &str)]) -> String {
    load_prompt_section(name, vars)
}

/// 加载非 slash 命令场景的 agent 提示词模板。
pub(crate) fn agent_prompt(name: &str, vars: &[(&str, &str)]) -> String {
    load_prompt_section(name, vars)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_command_prompts_are_present_and_non_empty() {
        let content =
            loader::embedded_prompt(COMMAND_PROMPTS_FILE).expect("embedded command prompts");
        assert!(
            content.trim_start().starts_with("<!--"),
            "{COMMAND_PROMPTS_FILE} 缺少 frontmatter 元数据"
        );
        let body = strip_frontmatter(&content);
        let mut names = Vec::new();
        for line in body.lines() {
            let Some(rest) = line.trim_start().strip_prefix(SECTION_PREFIX) else {
                continue;
            };
            let name = rest.trim().to_string();
            assert!(!names.contains(&name), "重复的提示词分段：{name}");
            names.push(name);
        }
        assert!(
            names.len() >= 35,
            "提示词分段数量异常（{}），可能未完整内嵌",
            names.len()
        );
        for name in names {
            let section_body = extract_prompt_body(body, &name);
            assert!(!section_body.trim().is_empty(), "{name} 正文为空");
        }
    }

    #[test]
    fn rendering_strips_frontmatter_and_replaces_placeholders() {
        let rendered = command_prompt("run-command", &[("command", "git status")]);
        assert_eq!(rendered, "Run: git status");
        assert!(!rendered.contains("<!--"));
    }

    #[test]
    fn agent_prompt_renders_non_command_templates() {
        let rendered = agent_prompt("custom-subagent-tools", &[("tools", "Read, Grep")]);
        assert_eq!(
            rendered,
            "Preferred tools: Read, Grep. Use only necessary tools."
        );
    }
}

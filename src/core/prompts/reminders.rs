use crate::core::prompts::loader;

pub fn render(is_thinking_model: bool) -> String {
    let reasoning_line = if is_thinking_model {
        "1. Think internally, then call tools; a brief sentence of intent before a tool call is enough."
    } else {
        "1. Think briefly, then call tools; a brief sentence of intent before a tool call is enough."
    };

    // Load reminders from file and replace placeholder
    let template = loader::load_prompt("system-prompt-reminders.md");
    loader::render_template(&template, &[("reasoning_line", reasoning_line)])
}

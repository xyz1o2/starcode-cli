<!--
name: 'Tool Description: EnterPlanMode'
description: Enter planning/reasoning mode
-->
Enter plan mode for complex tasks requiring structured thinking.

**Use for**: complex multi-step tasks, architecture decisions, when the user asks to "plan".
**NOT for**: simple tasks, direct execution requests.

**Params**: `reason` (required; the concrete reason for entering plan mode)

**Rules**:
- Entering Plan Mode requires user confirmation; the mode change happens only after approval.
- Use when the approach is unclear, the task is large, or the requirements are materially ambiguous.

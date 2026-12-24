<!--
name: 'Tool Description: AskUserQuestion'
description: Ask user for input or clarification
-->
Ask user a question to get input, clarification, or decision.

**Use for**: ambiguous requests, need confirmation, multiple valid approaches.
**NOT for**: rhetorical questions, when answer is obvious.

**Rules**:
- Provide clear options when possible
- Use for genuine uncertainty, not routine confirmations
- When asking whether a missing dependency should be installed, use a single-select
  install/skip question and include `installation` metadata: packages, reason,
  command, scope, and the exact `installOption` / `skipOption` labels. The UI
  shows these details before the user answers.
- Choosing install records the user's preference only; the normal permission gate
  still applies before any command runs.

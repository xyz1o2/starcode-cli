<!--
name: 'Tool Description: RunAgent'
description: Delegate one bounded question or distinct deliverable with explicit context and scope; ordinary agents do not inherit this conversation
-->
Launch a specialized agent for a distinct, multi-step task. Each agent type has its own capabilities and available tools.

**Use for**: a bounded question that requires cross-file evidence, or a distinct multi-step deliverable you can run concurrently. Breadth alone is not a reason to delegate.
**NOT for**: reading a known file, a single symbol lookup, or duplicating work you are already doing.

**Available agent types** (`subagent_type`):
- `general_purpose` (default): research and multi-step tasks
- `explorer`: read-only code location and tracing of existing behavior, not open-ended bug/security auditing or vulnerability verification; defaults to background execution.
- `analyzer`: focused analysis
- `editor`: targeted code edits
- `code_reviewer`: reviewing code changes

**Search breadth** (`search_breadth`, explorer only; default `medium`): `quick` 10 turns/24 requests/180s/6 per turn/5 per tool/48 total (a single file, symbol, or one lookup); `medium` 24/40/300s/8/6/128 (a bounded question across a few files); `very_thorough` 32/64/600s/12/10/192 (a wide cross-subsystem, end-to-end flow, or whole-pipeline investigation); other types ignore it. Pass `very_thorough` explicitly for a broad survey that spans several subsystems instead of relying on the default.

**Params**: `prompt` (required, self-contained brief), `context` and `scope` (optional; delivered with the task), a short task description (3–5 words), `subagent_type`, `background`, `search_breadth` (explorer only), model, effort, `name`, `resume`, `max_rounds`, `time_budget_secs`.

**How to write the brief, budgets, partial completion, follow-ups and resume** are specified in the Task Delegation Protocol in your system prompt; follow it. In short: one core question and one checkable deliverable, a stopping condition, and the child hands off and ends the current run once answered or blocked. A file scope alone does not say what to do. Ordinary agents do not inherit this conversation.

**Lifecycle**: a background launch returns an agent ID and output-file path; agent IDs are read with `TaskOutput` (if not declared, discover it with `ToolSearch` using `select:TaskOutput`), not `BashTaskOutput` or `TaskGet`. Every background run delivers one `<task-notification>` with a structured handoff (`status`, `reason`, `partial_result`, evidence, `unfinished`, `next_step`). `partial` is NOT completed. `Max turns reached` is turn-budget exhaustion; do not automatically increase `max_rounds`. `TaskStop(task_id)` cancels, `TaskStop(task_id, pause=true)` pauses at a safe boundary, `TaskOutput(task_id)` reads stored handoffs. Missing or invalid snapshots are errors. To continue, use `Agent` with `resume`; a resumed run is not a permanently idle worker, and reuse does not guarantee lower total token cost. `SendMessage` (discover with `ToolSearch` if not declared) reaches a running agent at a later turn, not an immediate interrupt, and does not extend the budget. `name` makes a running agent addressable; do not treat a completed agent as still running. Prefer reusing existing context for related follow-up work, including after a successful handoff, with the latest ended task ID.

<!--
name: 'Tool Description: BashTaskOutput'
description: Retrieve output from a background bash task
-->
Retrieve output from a background bash task. Pass the task_id printed when the command was moved to the background. Set block=true to wait for completion (up to timeout_ms, default 30000).

**Use for**: polling background bash tasks, retrieving their full output.
**NOT for**: Agent/subagent IDs (use `TaskOutput` with the exact agent ID, normally wait for its completion notification; if `TaskOutput` is not declared, discover it with `ToolSearch` using `select:TaskOutput`), or task-management metadata (`TaskGet`/`TaskList`). An ID from another task namespace will not be found; do not guess a file path as a fallback.

**Params**: task_id (required), block (default true), timeout_ms (default 30000).

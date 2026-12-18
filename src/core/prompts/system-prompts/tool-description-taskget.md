<!--
name: 'Tool Description: TaskGet'
description: Get task details by ID
-->
Get complete task details: status, description, subtasks.

**Use for**: viewing full metadata of a specific task.
**NOT for**: browsing all managed tasks (use `TaskList`), or retrieving Agent/background Bash output (use `TaskOutput`/`BashTaskOutput` respectively; discover `TaskOutput` with `ToolSearch` using `select:TaskOutput` if it is not declared). Pass only IDs returned by the matching task system; an Agent ID is not a managed task ID.

**Params**: `task_id` (required)
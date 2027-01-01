<!--
name: 'Tool Description: TaskList'
description: List tasks with optional filter
-->
List managed tasks with an optional status filter.

**Use for**: overview of tasks, filtering by state.
**NOT for**: full task details (use `TaskGet`).

**Params**: `status` (all, pending, in_progress, completed, blocked, skipped; default all), `limit` (default 20)

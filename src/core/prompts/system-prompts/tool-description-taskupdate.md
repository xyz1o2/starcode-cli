<!--
name: 'Tool Description: TaskUpdate'
description: Update task status or notes
-->
Update a managed task's status, title, dependencies, or notes.

**Use for**: marking progress, recording work notes, renaming a task, declaring dependencies.
**NOT for**: creating tasks (use `TodoWrite`), viewing (use `TaskGet`).

**Params**: `task_id` (required), `status` (optional: pending, in_progress, completed, blocked, skipped), `notes` (optional), `subject` (optional), `active_form` (optional), `add_blocks` / `add_blocked_by` (optional)

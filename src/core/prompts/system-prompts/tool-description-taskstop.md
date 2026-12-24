<!--
name: 'Tool Description: TaskStop'
description: Cancel, cooperatively pause, or permanently close a background subagent
-->
Control a background subagent by its exact task ID. Three distinct actions are supported — choose one explicitly:

- Cancel (default; "pause" and "close" false or omitted): requests cooperative cancellation. The signal propagates to the model stream and pending tool execution, but the task remains running until its loop exits and cleanup finishes. Its `<task-notification>` will carry `status="cancelled"` (UI status Killed) with a structured handoff of any partial evidence.
- Pause (`pause: true`): requests cooperative pause at the next safe boundary. A successful request only means pause was requested (not yet confirmed): do NOT claim it has paused until a `<task-notification>` with `status="paused"` arrives. Pausing keeps the saved checkpoint, prior tool evidence, and remaining budget, and does not count as failure or cancellation. A paused run cannot be resumed mid-HTTP response — resume starts a new attempt from the saved checkpoint.
- Close (`close: true`): permanently closes the task. Cancellation propagates, input/mailbox close, and the task ID is marked closed irreversibly — it will never auto-revive and cannot be resumed (`Agent(resume=...)` rejects closed IDs).

**Params**: "task_id" (required), "pause" (optional boolean), "close" (optional boolean).

This tool handles subagents in the current process. Use `BashTaskOutput` / `KillShell` for background Bash tasks. Reading results with `TaskOutput` never revives a task; continuing one uses `Agent` with "resume" only for non-closed ended or paused tasks.

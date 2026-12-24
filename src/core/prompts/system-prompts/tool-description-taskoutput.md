<!--
name: 'Tool Description: TaskOutput'
description: Get task execution output and subagent handoff status
-->
Get stored task output and lifecycle status. Background and completed subagents are looked up by their exact task ID ("agent-...") in the shared runtime registry; final and paused handoff results remain readable after their notification is consumed and after a process restart through the project's stored terminal records. Other tasks use the project's `.star/task_outputs/` directory. Reading output never resumes or revives an agent.

**What it returns**:
- "running" / "pausing" / "stopping": lifecycle is still active; no final handoff exists yet. Do not poll in a loop — wait for `<task-notification>`.
- "completed": subagent finished with a final answer (included in "output").
- "failed" (with a specific handoff "status" such as "max_turns", "timeout", or "budget_exhausted"): subagent did NOT finish successfully. The returned handoff includes "reason", "partial_result", collected tool "evidence", "unfinished" scope, and "next_step".
- "paused": subagent paused at a safe boundary and saved a checkpoint. "next_actions" lists resuming with `Agent(resume="<task_id>", prompt="<remaining gap>")` (which preserves remaining budget) or cancelling/closing.
- "cancelled" / "killed" / "closed": cancelled or permanently closed. "closed" tasks cannot be resumed.

**Params**: "task_id" (required)

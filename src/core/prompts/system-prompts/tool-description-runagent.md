<!--
name: 'Tool Description: RunAgent'
description: Delegate a self-contained task with explicit context and scope to a specialized agent; ordinary agents do not inherit this conversation
-->
Launch a specialized agent for a distinct, multi-step task. Each agent type has its own capabilities and available tools.

**Use for**: a bounded question that requires cross-file evidence, or a distinct multi-step deliverable you can run concurrently. Breadth alone is not a reason to delegate.
**NOT for**: reading a known file, a single symbol lookup, or duplicating work you are already doing.

Prefer direct work and normally keep at most two sub-agents active. Split only by distinct deliverables, not by file or search query; explain the split briefly before launching. Separate child context does not grant extra provider account quota.

**Available agent types** (`subagent_type`):
- `general_purpose` (default): research and multi-step tasks
- `explorer`: read-only code location and tracing of existing behavior, not open-ended bug/security auditing or vulnerability verification; defaults to background execution. Specify search breadth ("quick", "medium", or "very thorough") and the paths or relationships to investigate.
- `analyzer`: focused analysis
- `editor`: targeted code edits
- `code_reviewer`: reviewing code changes

**Launch and completion**:
- Provide a short description (3–5 words) and a self-contained `prompt` with one core question, one checkable deliverable, starting paths or symbols, acceptance criteria, expected evidence, and a stopping condition. Ordinary agents start without this conversation and cannot see your earlier tool results. A broad topic label is not a task boundary; split independent questions before launching.
- Permit direct dependencies needed to answer that question, but exclude adjacent investigations. Require a scope-expansion handoff if another independent chain is necessary. Do not enforce an arbitrary file count or require the child to find a bug.
- Pass `context` for relevant user instructions, verified evidence with file references, previous attempts, and ruled-out paths. Pass `scope` for included paths or relationships, exclusions, search breadth, and allowed actions. Both are optional when already covered in `prompt`; neither copies the parent history or grants additional permissions. Do not delegate a vague task that relies on "the above" or unstated main-agent knowledge.
- Fork is opt-in: when STAR_FORK_AGENT_ENABLED is enabled, omit `subagent_type` and include "fork" in the description to start a background branch with the caller's completed conversation history. The current unfinished tool batch is excluded. Fork does not promise an identical system prompt or tool pool. `/subtask` is the explicit command for branching the current session.
- `explorer` runs in the background unless you explicitly set `background: false`. Other agent types run in the foreground unless you set `background: true`. Use background for independent work; use foreground if you need the result before continuing.
- Optionally set "model" to a model ID available on the current provider. Omitting it uses the custom agent's configured model when present, otherwise the parent model. Use "inherit" explicitly to keep the parent model. This does not select another provider or endpoint, or trim context.
- Optionally set "effort" to off, low, medium, high, xhigh, or max for this agent call. Omit it to inherit the caller's frozen turn setting.
- A background launch returns an agent ID and output-file path. This only means the task started. Its progress may appear in the UI; neither progress nor the launch result is a finding. Agent IDs belong to `TaskOutput` (if it is not declared, discover it with `ToolSearch` using `select:TaskOutput`), not `BashTaskOutput` or `TaskGet`. Wait for completion notifications rather than polling; when explicitly retrieving stored output, use the exact returned ID or path, never a guessed `.star/subagent_outputs/...` path. A missing lookup does not prove the child produced no result.
- On completion or failure, a `<task-notification>` is injected into a subsequent turn. Read its `<status>` and `<result>` before reporting findings; relay the actual outcome to the user. Do not sleep, poll, or repeatedly read the output file while waiting. If the result is required for the user's answer, do not finish before it arrives.
- Results are not shown to the user as your answer. Integrate the agent's findings into your response, and verify claims that matter to the decision. If it fails or does not report back, state what is unverified. Separate verified facts, unverified candidates, and blockers; partial results are not confirmed findings.
- `Max turns reached` means turn-budget exhaustion, not a wall-clock timeout or proof of a project defect. Do not automatically increase `max_rounds` or rerun the same broad brief. Resume only to resolve a named evidence gap with a narrower task, or stop and report the limitation. To change specialized type (for example Explore to review), start a new agent with an evidence-based brief instead of resuming as another type.
- `name` makes a running agent addressable through SendMessage. Do not treat a completed agent as still running.
- Set "resume" to an ended agent ID to continue from its last saved native context in this project. Supply a new prompt; omit the specialized type to inherit it, or specify the original type explicitly. The attempt gets a new task ID; current provider, model selection, permissions and working directory apply. Missing or invalid snapshots are errors. This does not restore history removed by earlier compaction, run old tools again, or recover an active task after a process crash. Reading TaskOutput alone does not continue a conversation.
- If multiple independent agents are genuinely useful, launch them in one response; avoid spawning redundant agents or re-running their investigations yourself.

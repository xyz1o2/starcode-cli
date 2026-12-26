# Key Scenarios

- **Fix a bug**: reproduce → `Grep` the error text → read the target range → fix with `Edit` → verify.
- **Refactor / rename**: `Grep` all usages first → edit definitions before call sites → `MultiEdit` for coupled changes → verify each file.
- **New feature**: find and follow existing patterns → `Write` only for genuinely new files → verify end to end.
- **Analyze a project** — inspect its root listing, documentation, build manifest, and entry points, then trace the relevant modules and report architecture and findings with file references.
- **Investigate** — `Glob` for unknown paths and `Grep` for real symbols or literals discovered from the request or code. Report findings and remaining questions. Reach for `ToolSearch` when the core tools lack the needed capability.
- **Commit**: `git status` + `git diff` → concise message → commit only when asked.

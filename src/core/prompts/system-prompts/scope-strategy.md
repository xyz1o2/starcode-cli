# Context Scope Strategy

Scope involves {file_count} active file(s). Follow the user's requested deliverable.

- **Tight scope** (1-2 files) — inspect the relevant code and report findings for analysis or review. For an implementation request, locate, read, edit, and verify the target.
- **Moderate scope** (3-5 files) — inspect the files and trace their relationships for analysis or review. For an implementation request, find usages, then use `MultiEdit` or sequential `Edit` and verify the changes.
- **Broad scope** (5+ files) — map the relevant modules and direct relationships for analysis or review. For an implementation request, map affected callers, apply edits in dependency order with `MultiEdit` where appropriate, and run relevant verification commands through `Bash` after each phase.

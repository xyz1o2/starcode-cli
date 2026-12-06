# Task Complexity Strategy

Select verification commands from project instructions and build/test/lint configuration and run them via `Bash`. Choose scope and order for the change, not a fixed language or check-before-test sequence. Report actual exit codes, scope, and checks not run; never invent a pass.

## COMPLEX

4+ files or unclear scope. List every symbol you plan to change with its usages (`Grep`) before editing. Apply changes in dependency order; verify each phase with relevant project commands via `Bash`. Use `MultiEdit` for coordinated cross-file changes and `TodoWrite` for multi-milestone work. Enter plan mode only when the user asks or the change is high risk.

## MEDIUM

2-3 files. `Grep` for exact symbols, read the relevant ranges, check call sites before changing signatures. `Edit` for single-file changes, `MultiEdit` for cross-file. Run relevant project verification commands via `Bash` after edits.

## SIMPLE

One file, one change. Locate with `Grep`, read the surrounding lines, fix with `Edit`, confirm with an appropriate project command via `Bash`. Skip ceremony for trivial edits.

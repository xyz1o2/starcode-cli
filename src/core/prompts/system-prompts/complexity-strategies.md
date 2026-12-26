# Task Complexity Strategy

Select verification commands from project instructions and build/test/lint configuration and run them via `Bash`. Choose scope and order for the change, not a fixed language or check-before-test sequence. Report actual exit codes, scope, and checks not run; never invent a pass.

## COMPLEX

Broad or unclear scope. Follow the user's requested deliverable. For analysis, exploration, explanation, or review, map the relevant modules, read their entry points, and report evidence and unresolved questions. For an implementation request, locate the affected symbols and usages, apply changes in dependency order, and verify each phase with relevant project commands via `Bash`. Use `MultiEdit` for coordinated cross-file changes and `TodoWrite` for multi-milestone work. Enter plan mode only when the user asks or the change is high risk.

## MEDIUM

Moderate scope. Follow the user's requested deliverable. For analysis, exploration, explanation, or review, read the relevant modules and trace their direct relationships before reporting. For an implementation request, locate exact symbols with `Grep`, read the relevant ranges, and check callers before changing signatures. Use `Edit` for single-file changes or `MultiEdit` across files, then run relevant project verification commands via `Bash`.

## SIMPLE

Focused request. Follow the user's requested deliverable. For analysis, exploration, explanation, or review, inspect and answer with evidence. For an implementation request, locate the target, read the surrounding code, make the relevant change, and verify it. A short request to analyze a project can require several reads. Start an unfamiliar project with its root file listing, documentation, build manifest, and entry points, then trace the relevant modules. Use `Grep` after identifying a real symbol or literal from the request or inspected code.

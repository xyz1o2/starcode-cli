<!--
name: 'Agent Prompt: Command prompts'
description: Prompt templates used by slash commands and command-triggered agent helpers
-->

## prompt: brief
Write a project brief for this repository{focus}.

Cover: what the project is and who it is for; how it is structured (top-level modules and what each owns); how to build, test and run it; the conventions a new contributor must follow; and what is currently in flight (uncommitted work, recent commits).
Ground every claim in files you actually read and cite them as `path:line`.

## Collected facts
{facts}

## prompt: code-review-ext
Review {target} for correctness, bugs, and security issues.
Report findings most-severe first as `file:line — defect — failure scenario — fix`; state explicitly when nothing is found.

## prompt: code-review
Run a strict code review for {target}; focus on correctness bugs, behavioral regressions, security issues, and missing tests, ordered by severity.

## prompt: commit-and-push-add
Stage all changes with: git add .

## prompt: commit-and-push-diff
Show the staged changes with: git diff --cached

## prompt: commit-and-push-execute
Execute this command: {command}

## prompt: commit-and-push-message
Based on these git changes:
{diff}

Generate a concise, professional git commit message following conventional commit format (feat:, fix:, docs:, etc.) and keep it under 72 characters. Respond with ONLY the commit message, no additional text.

## prompt: commit-and-push-push
Push to remote with: git push. If it fails with 'no upstream branch', use: git push -u origin HEAD

## prompt: commit-and-push-status
Check git status and list any uncommitted changes. Run: git status --porcelain

## prompt: custom-subagent-default
You are custom subagent `{id}`.
Primary objective: {description}.
{tools_section}Keep responses concise and execution-oriented.

## prompt: custom-subagent-tools
Preferred tools: {tools}. Use only necessary tools.

## prompt: explain-code
Explain how {target} works. Cover the entry point, the main call path with `file:line` references, and any non-obvious behavior; keep it concise.

## prompt: forget
Remove memory entries related to: "{keyword}".

## prompt: gen-docs
Generate documentation for {target}. Cover purpose, public API, usage examples, and edge cases; cite the source files you read.

## prompt: init-existing
IMPORTANT: Existing project guidance is at {target}. Read it first, then suggest and apply specific, evidence-based improvements. Do not discard or silently overwrite its existing content.

## prompt: init-guidance
Additional user guidance:
{guidance}

## prompt: init
Please analyze this codebase and create or improve project guidance at `{target}`. It will be given to future instances of StarCode to operate in this repository.

{exists_note}What to add:
1. Commands that will be commonly used, such as how to build, lint, and run tests. Include the necessary commands to develop in this codebase, such as how to run a single test.
2. High-level code architecture and structure so that future instances can be productive more quickly. Focus on the "big picture" architecture that requires reading multiple files to understand.

Usage notes:
- If there's already a {file}, suggest improvements to it.
- When you make the initial {file}, do not repeat yourself and do not include obvious instructions like "Provide helpful error messages to users", "Write unit tests for all new utilities", "Never include sensitive information (API keys, tokens) in code or commits".
- Avoid listing every component or file structure that can be easily discovered.
- Don't include generic development practices.
- Discover other repository instruction and editor-rule files as needed. Read relevant guidance and incorporate important repository-specific constraints without duplicating entire documents.
- If there is a README.md, make sure to include the important parts.
- Do not make up information such as "Common Development Tasks", "Tips for Development", "Support and Documentation" unless this is expressly included in other files that you read.
- Only for a new file, use the following prefix. Preserve the language, heading, and useful content of an existing file:

```
# {file}

This file provides guidance to coding agents when working with code in this repository.
```

Evidence and scope:
- Read existing project instructions, README, manifests, package-manager declarations, lockfiles, task scripts, and CI workflows before documenting commands.
- Include only commands supported by files you actually read. Verify script/target names, working directories, environment requirements, and test filters. Never infer a build, lint, or test command solely from a manifest filename or assume a package manager or language when evidence is absent.
- For mixed-language repositories and monorepos, document each relevant workspace and its working directory rather than selecting one stack.
- Trace entry points, constructors, and runtime call sites before describing architecture. Distinguish live paths from unconnected implementations.
- Keep guidance concise and durable. Omit initialization dates, exhaustive directory trees, generic advice, invented sections, and unverified claims. If evidence is missing, leave it out and mention the uncertainty in your reply.
- Read other applicable instruction files to avoid conflicts, but modify only the exact target below. Do not create duplicate instruction files, scaffold configuration directories, install dependencies, or run builds/tests merely to discover commands.
- If the existing guidance is already accurate, leave it unchanged. Summarize what changed and which commands were verified from files versus actually executed.

Current CWD: {cwd}
Exact target path: {target}

Analyze this repository, then use available file-editing tools to update the exact target path.

## prompt: init-verifiers-run
Run these project verification commands in order with the Bash tool, one call each:

{list}

## prompt: lint
Run linting/static analysis on the current project and report any warnings or errors. If no linter is configured, suggest setting one up.

## prompt: plan
Give me a concrete plan for this task:

{goal}

## prompt: review
Review {target} for correctness bugs, behavioral regressions, security issues, and missing tests; order findings by severity.

## prompt: run-command
Run: {command}

## prompt: run-format
Run the project formatter on changed files. Report the command, exit code, and which files were reformatted.

## prompt: run-lint
Run the project linter and report issues. Include the command run, its actual exit code, and each issue with `file:line`; state when no linter is configured.

## prompt: run
Launch and drive {target} to see it working.

## prompt: run-tests-filter
Run tests matching: {filter}. Report the command, exit code, and pass/fail counts; include failing test names and their error output.

## prompt: run-tests
Run the project test suite. Report the command, exit code, and pass/fail counts; include failing test names and their error output.

## prompt: security-review
Complete a security review of {target}. Check for injection risks, authentication bypass, insecure data handling, dependency vulnerabilities, exposed secrets, unsafe deserialization, privilege escalation paths, and supply chain risks.

## prompt: simplify
Review {target} for simplification and efficiency improvements. Show the current code and the simplified version.

## prompt: suggest-optimize
Suggest performance optimizations for {target}. For each, give `file:line`, the measured or estimated cost, and the expected benefit; rank by impact.

## prompt: suggest-refactor
Suggest refactoring for {target}. For each, give `file:line`, the problem, and the concrete change; keep behavior unchanged.

## prompt: test
Run the test command `{cmd}` and fix any failures.

## prompt: ultraplan
Ultraplan request — produce a deep implementation plan for the task below.

Task: {task}

Structure the answer as:
1. Understanding — what exists today, with concrete file:line references.
2. Phases (at most {depth}) — each with an ordered list of steps; per step name the files to touch and the tools needed.
3. Effort — total estimate, complexity (low/medium/high/very-high) and your confidence.
4. Risks — severity plus a mitigation for each.
5. Verification — the exact build/test/lint commands that prove the plan landed.

## prompt: ultrareview
Ultrareview — deep, adversarial review of {target}.

{scope_note}Pass 1 — find. Read the actual code (not just the diff hunks) and look for:
- correctness: wrong logic, off-by-one, error paths that swallow failures
- regressions: callers/tests that the change breaks
- concurrency: shared state, await points holding locks, cancellation
- security: injection, path traversal, secret exposure, missing authz
- resource use: unbounded growth, blocking calls in async paths
- test coverage: behaviour changed with no test proving it

Pass 2 — verify. For each candidate finding, construct the concrete input or state that triggers it and trace it to the wrong output. Drop every finding you cannot substantiate that way, and say how many you dropped.

Report survivors most-severe first as `file:line — defect — failure scenario — fix`. If nothing survives, say so plainly and list the residual risks you could not rule out.

## prompt: verify
Verify that {target} works end to end: run it and observe the behavior. End with PASS/FAIL and the evidence.

## prompt: weekly-report
Write a weekly engineering report from the git history below. Group the commits into themes rather than listing them one by one, and for each theme say what changed and why it matters. Then add: work in progress (uncommitted or clearly unfinished), and risks or follow-ups the log implies.

## Facts
{facts}

## prompt: workflow-create
Create a project workflow from this request: {request}

## prompt: workflow-edit
Edit the project workflow for this request: {request}

## prompt: workflow-run
Execute the named project workflow through WorkflowTool using these JSON arguments: {input}

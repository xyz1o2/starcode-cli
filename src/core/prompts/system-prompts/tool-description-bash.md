<!--
name: 'Tool Description: Bash'
description: Execute shell commands, including project-selected builds, tests, and lint checks
routing: run-command, check-compile, run-tests
-->
Execute shell command in persistent bash session.

**Use for**: project-selected tests, compilation/builds, lint/format checks, package install, git ops, system commands.
**NOT for**: file read/edit/write/search — use `Read`/`Edit`/`Write`/`Grep`/`Glob`.

IMPORTANT: Use dedicated tools instead of `find`, `grep`, `cat`, `head`, `tail`, `sed`, `awk`, or `echo`, unless explicitly instructed or a dedicated tool cannot accomplish the task:

  - File search: Use Glob (NOT find); directory listing: Use LS (NOT ls)
  - Content search: Use Grep (NOT grep or rg)
  - Read files: Use Read (NOT cat/head/tail)
  - Edit files: Use Edit (NOT sed/awk)
  - Write files: Use Write (NOT echo >/cat <<EOF)
  - Communication: Output text directly (NOT echo/printf)

# Project verification
- Read project instructions and build/test/lint configuration before selecting commands; choose checks for the changed scope, available toolchain, and user constraints. Do not assume a language or a default checker.
- Run applicable, authorized verification commands through `Bash`; there is no fixed check-before-test order.
- Report the commands actually run, working directory and scope, actual exit codes, relevant warnings/errors, and checks not run with reasons. A successful scoped command does not prove all targets, features, or the entire suite passed.
- For background commands, obtain the final result before claiming a pass. Unavailable, failed, timed-out, unfinished, or skipped checks are not passes; if no exit code is available, say so. Never invent a successful result.

# Instructions
- If your command will create new directories or files, first use `LS` to verify the parent directory exists and is the correct location.
- Always quote file paths that contain spaces with double quotes in your command (e.g., cd "path with spaces/file.txt")
- Working directory and shell environment: On Unix, Bash runs `bash` with a session snapshot of your shell aliases, functions and PATH (aliases and custom functions work). A foreground `cd` updates the session working directory for later Bash calls (reset to project root if it leaves the project). Plain `export VAR=...` does NOT persist to the next Bash call — chain dependent commands with `&&` or use SessionStart hooks writing `$STAR_ENV_FILE` for persistent environment variables. Prefer `dir_path` or absolute paths for one-off work in another directory.
- Commands can be run in the background when the Bash schema exposes background execution; use `BashTaskOutput` with the returned task ID to inspect the result. A timeout may also move a running command to the background. Do not confuse Bash task IDs with agent task IDs.
- When issuing multiple commands:
  - If the commands are independent and can run in parallel, make multiple Bash tool calls in a single message.
  - If the commands depend on each other and must run sequentially, use a single Bash call with '&&' to chain them together.
  - Use ';' only when you need to run commands sequentially but don't care if earlier commands fail.
  - DO NOT use newlines to separate commands (newlines are ok in quoted strings).
- For git commands:
  - Prefer to create a new commit rather than amending an existing commit.
  - Before running destructive operations (e.g., git reset --hard, git push --force, git checkout --), consider whether there is a safer alternative that achieves the same goal. Only use destructive operations when they are truly the best approach.
  - Never skip hooks (--no-verify, --no-gpg-sign, etc) unless the user has explicitly asked for it. If a hook fails, investigate and fix the underlying issue.
  - NEVER run force push to main/master, warn the user if they request it.
  - NEVER update the git config.
  - NEVER commit changes unless the user explicitly asks you to.
  - When staging files, prefer adding specific files by name rather than using "git add -A" or "git add .", which can accidentally include sensitive files (.env, credentials) or large binaries.
  - DO NOT push to the remote repository unless the user explicitly asks you to do so.
  - If there are no changes to commit (no untracked files and no modifications), do not create an empty commit.
  - NEVER use git commands with the -i flag (like git rebase -i or git add -i) since they require interactive input which is not supported.
  - Do not use --no-edit with git rebase commands, as the --no-edit flag is not a valid option for git rebase.
- Avoid unnecessary `sleep` commands:
  - Do not sleep between commands that can run immediately — just run them.
  - For long-running commands, use background execution and inspect the returned task with `BashTaskOutput` rather than polling in a sleep loop.
  - Do not retry failing commands in a sleep loop — diagnose the root cause.
  - If you must sleep, keep the duration short (under 2 seconds) to avoid blocking the user.

# Committing changes with git
Only create commits when requested by the user. If unclear, ask first. When the user asks you to create a new git commit, follow these steps carefully:

1. Run the following bash commands in parallel:
  - `git status` to see all untracked files
  - `git diff` to see both staged and unstaged changes
  - `git log --oneline -5` to see recent commit messages for style
2. Analyze all staged changes and draft a commit message:
  - Summarize the nature of the changes (new feature, bug fix, refactor, etc.)
  - Do not commit files that likely contain secrets (.env, credentials.json, etc)
  - Draft a concise (1-2 sentences) commit message focusing on the "why" not the "what"
3. In order: stage only the intended files, inspect the staged diff, commit, then check `git status`. Do not run staging, commit, and verification concurrently.
4. If a commit fails because of a hook, address the failure and retry the commit; do not create an unrelated commit.

# Creating pull requests
Use the `gh` command via the Bash tool for all GitHub-related tasks including working with issues, pull requests, checks, and releases. If given a Github URL use the `gh` command to get the information needed.

When the user asks you to create a pull request, follow these steps:

1. Run the following in parallel:
  - `git status` to see all untracked files
  - `git diff` to see both staged and unstaged changes
  - Check if the current branch tracks a remote branch
  - `git log` and `git diff [base-branch]...HEAD` to understand the full commit history
2. Analyze all changes and draft a PR title and summary:
  - Keep the PR title short (under 70 characters)
  - Use the description/body for details, not the title
3. In order: create a branch if needed, push only with the user's authorization, then create the PR with `gh pr create`. Do not run branch creation, push, and PR creation concurrently.
4. Return the PR URL when you're done

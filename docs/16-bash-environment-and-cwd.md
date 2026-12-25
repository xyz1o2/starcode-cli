# Chapter 16 Bash Execution: File-backed Output and Session State

> Living implementation guide. English by user request. The local CCB reconstruction is a behavioral reference, not official Claude Code source. Current verification results are listed in §16.6.

## 16.1 File-backed Output

Every Bash invocation launches a fresh process. Before spawning, StarCode creates a private output directory under the project's Storage-managed `bash_outputs` directory. The directory is mode `0700` and `merged.txt` is mode `0600` on Unix.

Both stdout and stderr inherit duplicates of the **same append-only file descriptor**. Their writes therefore enter one raw log in operating-system write order. StarCode does not reconstruct the order from two independent pipes.

`src/core/tools/shell_output.rs` reads that file by byte offset:

- Polling uses a bounded channel of 100 chunks and an 8 KiB read buffer.
- The UTF-8 decoder retains incomplete character bytes across reads. Invalid bytes are replaced in the display stream; the original bytes remain on disk.
- Foreground previews retain at most 30,000 characters. Full output is never reconstructed into an unbounded foreground string.
- Tool-result data includes `output_file` and `output_bytes`. Large outputs include a `Read` pointer in the model-visible result.
- The file reader detects output above 64 MiB and reports an error; the execution owner terminates the process tree. Detection is periodic, so this is not an instantaneous filesystem quota.
- The output file survives foreground completion and transfer to the background, so `Read` can inspect it later.

## 16.2 Process and Reader Lifecycle

The execution owner observes child exit independently of the file reader. Once the child exits, the owner calls `reader.finish()`, drains the channel, and awaits the reader result. It must not wait for the channel to close before observing process exit: a file has no pipe EOF that can do this automatically.

On `run_in_background` or timeout transfer:

1. Move the **same** child slot, reader, receiver, and output path to `bash_tasks`.
2. Do not restart the process or reader and do not call `finish()` during transfer.
3. The background watcher polls child exit while consuming output.
4. After exit it finishes and drains the reader, then publishes the final status and notification.

The background watcher does not truncate or rewrite `merged.txt`. Legacy callers that still supply a pipe receiver retain their existing output persistence path.

Cancellation and reader errors terminate the process tree. A discarded reader owner aborts its own reader task; moving it to the background is an ownership transfer, not a discard.

## 16.3 Shell Snapshot

On Unix, shell selection accepts an executable `bash` or `zsh` path from `STAR_SHELL`, then `SHELL`, then installed system shells. `/bin/sh` is a POSIX fallback and does not pretend to support Bash snapshots. Native Windows retains its PowerShell execution path.

A per-session asynchronous mutex serializes snapshot generation. Snapshot generation has a 10-second timeout and responds to cancellation. Its child process uses an independent process group and is reclaimed on timeout/cancellation.

Snapshots are stored in a private temporary directory **inside the project Storage tree**, not in the global home directory. This makes the snapshot readable under the project's existing native sandbox without granting access to additional host paths.

The snapshot contains shell function definitions, aliases, and PATH. It does not dump the complete environment or manufacture aliases for unavailable tools. Bash and zsh use their own builtin export forms. After loading, the execution wrapper enables alias expansion, disables extended globbing, and performs `eval` as a second parsing pass so loaded aliases are available.

`stdin` is `/dev/null`; no extra redirection is appended to user pipelines. Snapshot and hook scripts are setup input, not model-provided commands. Single-underscore completion functions are excluded to avoid copying the shell's entire completion library. A failed or oversized snapshot is logged and falls back to a login shell; it does not prevent ordinary commands from running. A cancellation still aborts initialization. Hook-script errors and oversized hook scripts are rejected rather than silently truncated.

## 16.4 Bash Working Directory

`Config.shell_session` holds a shell-only cwd without changing the process cwd, project identity, or file-tool roots.

- A main-agent foreground Bash call starts at this cwd, unless `dir_path` explicitly overrides it.
- An EXIT trap writes physical cwd to a separate private metadata file and preserves the command exit code. This also handles explicit `exit N` and commands that change directory before failing.
- After completion, a main-agent foreground call reads the metadata and updates the Bash cwd. Changed cwd is reported as `Working directory is now: ...`.
- A cwd outside the original shell root resets to that root and reports the reset. This is a persistence rule, not a replacement for filesystem permission checks.
- A removed cwd recovers to the original shell root before the next command.
- Background commands and subagents cannot update the parent's Bash cwd.
- Relative `dir_path` values resolve against the same effective Bash cwd used for invocation confirmation.

**Sandbox root remains fixed** at the original project/worktree root even after `cd subdir`. Only the execution cwd changes. Shrinking the bind root to the current subdirectory would hide the snapshot and cwd metadata and is not allowed.

File tools such as `Read`, `Edit`, `Grep`, and `Glob` retain their existing project/worktree-root resolution. They do not silently follow Bash's `cd`. The `!` input path is unchanged; this chapter describes the model-facing Bash tool.

## 16.5 Hook Environment Isolation

Each `ShellSessionState` allocates a distinct owner scope beneath the project's `session-env` directory. Different sessions in the same project do not share the scope.

`Config` binds its shell state to the existing `OnceLedger`. The hook runner uses that explicit owner, rather than deriving an environment directory from the hook's optional working directory:

- `STAR_ENV_FILE` points to the current owner's deterministic event/name file.
- `CLAUDE_ENV_FILE` is an alias supplied **to that hook child only** for script compatibility.
- Scripts can write `export NAME=value` into that file to affect later Bash calls.
- StarCode accepts an external script only through explicitly configured `STAR_ENV_FILE`; it does not automatically import an outer Claude Code process's `CLAUDE_ENV_FILE`.
- The reader loads external input first, then regular hook `.sh` files in sorted filename order. Symlink hook files are rejected.
- Scripts exceeding the total 256 KiB limit are rejected, never cut into partial executable shell code.
- Child configs get their own shell/ledger association. Existing hook permission decisions and `once` accounting are not bypassed.

A plain `export` inside one Bash command still does not persist to another fresh process. Chain dependent commands or use the hook environment file.

## 16.6 Validation

Relevant gates:

```sh
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo test --lib core::tools::shell -- --test-threads=1
cargo test --lib core::tools::bash_tasks -- --test-threads=1
cargo test --lib core::hooks::runner -- --test-threads=1
cargo test --lib core::star_env_registry -- --test-threads=1
cargo test --lib core::prompts::tool_descriptions -- --test-threads=1
```

Tests must exercise the real `ShellToolInvocation` path for sequential cwd, merged stdout/stderr order, large output persistence, and background handoff. Pure script tests alone do not establish runtime wiring or native sandbox correctness. Native sandbox tests must report unavailable namespace/backend support explicitly rather than counting a skipped run as a pass.

Latest scoped verification:

- `cargo fmt --all -- --check`: passed.
- `cargo check --workspace --all-targets --locked`: passed, no compiler warnings.
- `cargo clippy --workspace --all-targets --locked`: completed without errors or blocking `await_holding_lock` / `await_holding_refcell_ref` findings; advisory warnings remain.
- `core::tools::shell`: 29 passed, including the file-reader tests and real invocation regressions.
- `agent::tool_executor`: 68 passed, covering actual approval/execution boundaries and merged failure output.
- `core::tools::bash_tasks`: 9 passed.
- `agent::hooks`: 9 passed; `runtime::hooks`: 3 passed.
- Environment registry: 2 passed; tool descriptions: 9 passed.
- `sandbox_root_stays_project_root_after_cd_and_snapshot_is_visible`: independently passed on Linux with the native backend; no skip occurred.
- `core::hooks::runner`: 19 passed and one failure in `invalid_rewrite_never_authorizes_original_arguments`. Both its pure `finalize_outcome` implementation and the failed assertion are unchanged from HEAD; this is not counted as a passing gate.

The full library suite was not rerun for this revision. Native Windows and zsh behavior have not been runtime-validated on this host. Raw output files deliberately remain readable after completion; no new retention/TTL cleanup policy is introduced by this change.

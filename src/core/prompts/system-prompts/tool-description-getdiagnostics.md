<!--
name: 'Tool Description: GetDiagnostics'
description: Run project diagnostics with actual checker commands, scope, and timing. Optional uri filters returned diagnostics only; {} checks detected project types.
routing: check-compile
-->
Run the detected project checkers and return diagnostics, actual commands, project root, and elapsed time.

**Parameters**: `{}` is valid and checks all supported project types detected at the configured project root. Optional `uri` filters returned diagnostic paths by substring; it does not limit the checker command to that file or turn issues elsewhere into a pass.

**Checks**: Rust uses `cargo check --message-format=json` (`--locked` when Cargo.lock exists); Node.js uses the installed local ESLint on `.`; Python uses `pylint . --output-format=json --recursive=y`. These are project checks, not an IDE/LSP diagnostics snapshot. Rust uses Cargo's native incremental artifacts, but verification conclusions are never cached between calls.

**Use for**: verifying compilation/lint changes and finding errors or warnings.
**NOT for**: tests (use `RunTests` or the relevant `Bash` command), runtime errors, or code search. Default `cargo check` does not imply tests, all targets, all features, or an entire workspace passed; use the requested command when broader verification is needed.

**Rules**:
- Check after a coherent edit batch; do not repeat an identical successful check without new relevant changes unless the user requests revalidation.
- Checking may wait for a build lock, compile dependencies, or run lint over the project. Optional `uri` does not make it a file-only check.
- Inspect `verification_status`: `passed` means the reported check completed with no diagnostics; `issues` means diagnostics exist even if filtered out; `failed`/`unavailable` are not verification success. Report missing checkers, execution failures, and scope limits honestly.
- Results include checker status, command, scope, elapsed time, and available file/line/severity/message details.
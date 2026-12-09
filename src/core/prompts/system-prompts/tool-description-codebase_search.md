<!--
name: 'Tool Description: CodebaseSearch'
description: Ranked lexical code search (default), or mode=structure for a known symbol's source, callers/callees and impact. Use Grep for exact content matches.
routing: ranked-cross-file-locate, call-structure
-->
Two modes for investigating code:
- **`lexical` (default)**: ranked cross-file search matching code tokens, not meaning. It returns at most five regions, with each excerpt capped at 60 lines and 3,000 characters. Use `Read` on a returned path and line range for more context.
- **`structure`**: set `query` to a specific function/method/type name to get up to two matches by default, with each source excerpt capped at 40 lines and 3,000 characters, plus direct callers/callees and upstream/downstream impact at `depth`. Request more symbols explicitly when needed.

**Use `mode: "lexical"` for**:
- "Where is X handled?" when you know the domain words but not the exact symbol — one ranked
  sweep across the repo instead of three guessed `Grep` patterns
- Cross-file sweeps where the answer is "this touches these 4 places" and you want them ranked
- Ranking noisy matches: a `Grep` that returns 200 hits is a to-do list; this returns at most five ranked regions

**Use `mode: "structure"` for**:
- Finding callers/callees or the blast radius of a known symbol before changing it
- Understanding a symbol from its source and call relationships in one call
- If the symbol is unknown, locate candidates with lexical mode or `RepoMap` first

**NOT for**:
- Exact string / symbol / regex content matches → use `Grep`; symbol structure uses `mode: "structure"`
- File name lookup → use `Glob`
- Reading a known file → use `Read`

**Params**:
- `mode`: `"lexical"` (default) or `"structure"`
- `query` (required): in lexical mode, **code-side keywords**, not the user's sentence;
  translate prose into likely identifiers or comment words ("retry backoff", "parse config toml").
  In structure mode, use a **specific symbol name**, such as `parse_config`, not domain prose.
- `path`: search root for either mode (default: workspace)
- `depth`: structure mode only; call-chain depth, integer 1–4 (default 2)
- `max_symbols`: structure mode only; matched symbols to expand, integer 1–5 (default 2)
- `budget_profile`: lexical mode only; set to `"auto"` for a faster, more conservative scan

**Behavior**:
- Lexical mode returns up to five ranked regions with bounded excerpts; use `Read` at a returned path and line range to expand a promising result. Its first call may warm the lexical index; while it is building, use `Grep` rather than repeating the same search.
- Structure mode uses an internal call graph, not lexical ranking. The default is two symbols with 40 source lines and 3,000 characters each; use `Read` at the returned location for omitted lines. It supports Rust/Python/JS/TS/Go/Java/C/C++.
- Does not edit source files; structure mode may create or update the internal call-graph index.
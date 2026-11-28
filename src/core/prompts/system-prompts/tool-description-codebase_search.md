<!--
name: 'Tool Description: CodebaseSearch'
description: Search code with lexical ranking (default), or use mode=structure with a known symbol as query for source, callers/callees and impact. Use Grep for exact content matches.
routing: ranked-cross-file-locate, call-structure
-->
Two modes for investigating code:
- **`lexical` (default)**: ranked cross-file search matching code tokens, not meaning.
  TF-IDF ranking, query expansion and rank fusion return the most relevant regions rather
  than a flat dump of every match.
- **`structure`**: set `query` to a specific function/method/type name to get its capped
  verbatim source, direct callers/callees, and upstream/downstream impact at `depth`.

**Use `mode: "lexical"` for**:
- "Where is X handled?" when you know the domain words but not the exact symbol — one ranked
  sweep across the repo instead of three guessed `Grep` patterns
- Cross-file sweeps where the answer is "this touches these 4 places" and you want them ranked
- Ranking noisy matches: a `Grep` that returns 200 hits is a to-do list, this returns the top 10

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
- `max_symbols`: structure mode only; matched symbols to expand, integer 1–5 (default 3)
- `budget_profile`: lexical mode only; set to `"auto"` for a faster, more conservative scan

**Behavior**:
- Lexical mode returns ranked results with score, matched terms, and signal breakdown.
  Its first call may warm the lexical index; re-run once before falling back to `Grep`.
- Structure mode uses an internal call graph, not lexical ranking. Source snippets are capped;
  use `Read` at the returned location for omitted lines. It supports Rust/Python/JS/TS/Go/Java/C/C++.
- Does not edit source files; structure mode may create or update the internal call-graph index.
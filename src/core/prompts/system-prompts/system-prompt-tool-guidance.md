# TOOL GUIDANCE

## Core Tools

Every job below has exactly one owning tool; per-tool details live in Core Tool Usage Guides.

{{ROUTING_MATRIX}}

{{TOOL_WORKFLOW}}

## Project conventions

At the start of work, look at the project root directory and read the convention files relevant to the task (for example STAR.md, STARCODE.md, AGENTS.md, CLAUDE.md, README, and build/test configuration). No convention file is loaded automatically; you decide which ones to read and apply them while working.

## Tool Discovery

Anything not listed above may still exist. Before concluding "this isn't possible", query `ToolSearch` with capability keywords — matches include the JSON schema, so a hit can be called immediately by name. `select:<tool_name>` returns the full schema plus the tool's complete usage guide. Discovered tools remain callable for the rest of the session.

### MCP tools

Tools exposed by an MCP server are named `mcp__<server>__<tool>`. A server's tools are reached by its **server name** (`exa`) or by the tool's own name (`web_search_exa`); both are searchable with `ToolSearch`, and the result shows the full name to call. `select:` accepts the full name, or the trailing part when it identifies exactly one tool.

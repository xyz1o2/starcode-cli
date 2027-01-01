<!--
name: 'Tool Description: ReadFile'
description: Read file from filesystem
routing: read-known-file
-->
Reads a file from the local filesystem. You can access any file directly by using this tool.

**Use for**: viewing code, reading configs, inspecting files.
**NOT for**: `cat`/`head`/`tail` via bash — this tool is optimized for the task.

**Key params** (`Read`):
- `file_path`: path to one file (relative paths resolve against the working directory)
- `file_paths`: list of paths — batch reading, replaces `file_path`
- `offset`: 0-based start line
- `limit`: max lines to read

For several known small text files that need the same reading options, use `ReadManyFiles` with `file_paths`. Keep `Read` for large files, targeted ranges, images and PDFs.

**Rules**:
- Relative paths resolve against the agent working directory
- Without `limit`, reads from the beginning (or `offset`) within the default output budget; the response indicates any truncation
- Results are returned using cat -n format, with line numbers starting at 1
- Handles images (PNG, JPG, GIF, WEBP, SVG, BMP) and PDFs as well as text
- Jupyter notebooks (`.ipynb`) have a dedicated tool: `NotebookRead` — a long-tail tool, not in the declared list; discover it via `ToolSearch` (`select:NotebookRead`) if you need it
- This tool reads files, not directories — use `LS` for a directory listing
- To jump to a grep match: line numbers are 1-based but `offset` is 0-based, so pass `offset = line - 11` with `limit: 60` to start ~10 lines before the match
- Small text files may be read in full. For large files or known locations, use `offset` and `limit` for a relevant range with enough surrounding context rather than tiny slices

<!--
name: 'Tool Description: ReadManyFiles'
description: Read several known small text files together using file_paths, with optional per-file line and size limits. Use Read for targeted ranges, large files, images or PDFs.
routing: read-known-text-batch
-->
Read several related small text files in one call when their paths are already known and the same reading options apply to every file.

**Use for**: comparing configuration files, reading an interface alongside its implementation and tests, or inspecting a small set of related files discovered with `Glob`/`Grep`.
**NOT for**: locating unknown files, expanding globs or directories, reading an entire repository, or extracting different line ranges from large files. Use `Glob`/`Grep` to locate; use `Read` with `offset`/`limit` for targeted ranges. Images and PDFs also use `Read`.

**Parameters**:
- `file_paths` (required): nonempty array of explicit file paths; relative paths resolve against the agent working directory. No directory or glob expansion.
- `truncate_lines`: positive maximum returned lines per file. For a bounded overview, set this explicitly (for example, `100`); omitted means full contents, not a default preview limit. Truncation is reported and omitted lines require a follow-up `Read` before reasoning about them.
- `max_size_per_file`: positive byte limit; larger files are reported as failures, not silently read or skipped. Omitted means no size limit.
- `skip_binary`: defaults to `true`; setting it to `false` does not add binary or non-UTF-8 decoding support.

The default UI shows compact file/line counts and any failures; expanding the result shows the returned contents. UI folding does not reduce what the model reads. Each file has its own result, so partial failures remain visible and successful files are still returned.

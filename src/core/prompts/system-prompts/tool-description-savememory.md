<!--
name: 'Tool Description: SaveMemory'
description: Save information to persistent memory
-->
Store information persistently across sessions in the project memory file.

**Use for**: user preferences, project conventions, learned patterns.
**NOT for**: temporary notes, task-specific data.

**Params**: `action` (`save` or read), `content` (required for `save`), `query` (optional filter when reading)

**Rules**:
- `save` appends one timestamped bullet to the memory file; reading returns the file or lines matching `query`.
- Save only facts that will still matter next session, and keep each bullet short enough to scan.

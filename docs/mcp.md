# Connecting AI Agents (MCP Server & Google Antigravity)

Darah EDA includes a built-in **Model Context Protocol (MCP)** stdio server so AI coding and engineering agents—such as **Google Antigravity** (2.0 / IDE / CLI), Claude Desktop, or Cursor—can inspect, edit, wire, validate, and run design reviews directly on `.darah.toml` files.

Every mutating MCP tool reloads the latest file from disk, applies the edit through Darah's domain model, validates all electrical and schema invariants, and writes atomically. When the same `.darah.toml` file is open in the Darah EDA desktop window, Darah automatically reloads external changes on disk (when there are no unsaved local edits) or displays a reload prompt (when you have unsaved edits).

## Quick setup for Google Antigravity

### Option 1: From the Darah EDA desktop app

1. Open your `.darah.toml` project in Darah EDA.
2. Click **AI Agent** in the top toolbar.
3. Click **Install to Antigravity Global Config** (writes to `~/.gemini/config/mcp_config.json`) or **Install to Project Workspace** (writes to `<project-dir>/.agents/mcp_config.json`), preserving any existing MCP servers.
4. In Google Antigravity, open **MCP Servers → Refresh** (or run `/mcp` in Antigravity CLI).

### Option 2: From the command line

```bash
# Install globally for Google Antigravity (~/.gemini/config/mcp_config.json)
darah-eda mcp-config --antigravity /path/to/your-design.darah.toml

# Or install workspace-scoped (.agents/mcp_config.json)
darah-eda mcp-config --workspace /path/to/repo /path/to/your-design.darah.toml

# Or print the JSON snippet to stdout
darah-eda mcp-config --print /path/to/your-design.darah.toml
```

### Option 3: Manual `mcp_config.json`

Add `darah-eda` to `~/.gemini/config/mcp_config.json` (global) or `.agents/mcp_config.json` (workspace):

```json
{
  "mcpServers": {
    "darah-eda": {
      "command": "/path/to/darah-eda",
      "args": ["mcp", "/path/to/your-design.darah.toml"]
    }
  }
}
```

Omitting the file path (`"args": ["mcp"]`) is also supported: the agent can call `open_project`, `create_project`, or pass `path` to any tool.

## Available MCP tools

| Category | Tools |
| --- | --- |
| **Project lifecycle** | `open_project`, `create_project`, `get_project_summary`, `update_project_metadata`, `validate_project` |
| **Blocks & subsystems** | `add_block`, `update_block`, `remove_blocks`, `add_power_converter`, `add_subsystem`, `remove_subsystem` |
| **Ports & wiring** | `add_or_update_port`, `remove_port`, `connect_ports`, `disconnect_binding` |
| **Power & modes** | `set_conversion`, `add_mode`, `set_mode_current`, `remove_mode`, `get_power_report` |
| **Requirements & review** | `add_or_update_goal`, `add_or_update_spec_requirement`, `remove_spec_entry`, `run_design_review` |

## Available MCP resources

- `darah://project/summary` — full structured JSON model of the active project
- `darah://project/review` — Markdown design review report
- `darah://project/toml` — canonical `.darah.toml` text

## Live side-by-side workflow

1. Open your `.darah.toml` file in Darah EDA.
2. Connect Antigravity to the same file via **AI Agent → Install to Project Workspace** (or global config).
3. Ask Antigravity to add blocks, configure rails/converters, connect ports, or resolve open design review findings.
4. Watch the Darah EDA canvas and Checks workspace refresh automatically after each saved edit.

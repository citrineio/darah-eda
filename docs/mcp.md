# AI Agent Integration (In-App Assistant, Live MCP Bridge & Google Antigravity)

Darah EDA supports three SolidCraft-style ways to work with AI agents and models on `.darah.toml` designs:

| Workflow | Best for | Setup |
| --- | --- | --- |
| **In-App Assistant (`Ctrl+Shift+A`)** | Interactive design inside Darah EDA with **Google Gemini**, **Anthropic Claude**, **OpenRouter**, **OpenAI**, **Ollama**, or **LM Studio** | Click **Assistant** in the toolbar (or press `Ctrl+Shift+A`) → **Settings** → pick a profile and set `$GEMINI_API_KEY` (or run Ollama locally). Supports **+ Selection** context pills, per-agent **Ask / Edits / All** approval policies, and **one undo step per assistant turn**. |
| **Live Bridged MCP (`--connect`)** | Driving the open Darah EDA window live from **Google Antigravity**, Claude Code, Cursor, or Codex—even on an unsaved project | Click **MCP** in the toolbar → **Live Bridge** → **Start live bridge** (`127.0.0.1:27879`) → click **Install to Antigravity Global Config** or **Install to Project Workspace**. |
| **Headless File MCP (`darah-eda mcp`)** | Editing `.darah.toml` files without a GUI window, or running automated review scripts and CI checks | `darah-eda mcp /path/to/design.darah.toml` (with automatic live reload if Darah EDA also has that file open). |

## 1. In-App Assistant (`Ctrl+Shift+A`)

- Click **Assistant** in the top toolbar or press **`Ctrl+Shift+A`**.
- Choose a saved endpoint profile (**Google Gemini**, **OpenRouter**, **Anthropic Claude**, **Local Ollama**, **Local LM Studio**, or add your own). Profiles are stored in `~/.config/darah-eda/agents.toml` (use `$ENV_VAR` references such as `$GEMINI_API_KEY` so secrets stay out of config files).
- **Selection context pills**: Select any block, port, wire, subsystem, or design-check finding and click **`+ Selection`** to attach its structured model data to your prompt.
- **Approval policy**:
  - **Ask** — prompts for approval before every mutating tool call (reads always run automatically).
  - **Edits** — auto-approves reads and edits, asks before destructive deletes.
  - **All** — auto-approves all tool calls.
- **Grouped undo**: All edits made during a single assistant turn collapse into one `Ctrl+Z` undo step.

## 2. Live Bridged MCP for Google Antigravity

1. Open Darah EDA and click **MCP** in the toolbar.
2. In **Live Bridge** mode, click **Start live bridge** (defaults to `127.0.0.1:27879`).
3. Click **Install to Antigravity Global Config** (`~/.gemini/config/mcp_config.json`) or **Install to Project Workspace** (`.agents/mcp_config.json`):

```json
{
  "mcpServers": {
    "darah-eda": {
      "command": "/path/to/darah-eda",
      "args": ["mcp", "--connect", "127.0.0.1:27879"]
    }
  }
}
```

4. In Google Antigravity, open **MCP Servers → Refresh** (or run `/mcp` in Antigravity CLI). Every tool call executes directly against the live open canvas in Darah EDA with full undo support.

## 3. Headless File MCP

```bash
# Install globally for Google Antigravity (~/.gemini/config/mcp_config.json)
darah-eda mcp-config --antigravity /path/to/your-design.darah.toml

# Or install workspace-scoped (.agents/mcp_config.json)
darah-eda mcp-config --workspace /path/to/repo /path/to/your-design.darah.toml
```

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

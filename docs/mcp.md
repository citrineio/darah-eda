# AI Agent Integration (In-App Assistant & Multi-Client MCP)

Darah EDA supports three SolidCraft-style ways to work with AI agents and models on `.darah.toml` designs:

| Workflow | Best for | Setup |
| --- | --- | --- |
| **In-App Assistant (`Ctrl+Shift+A`)** | Interactive design inside Darah EDA with **Google Gemini**, **Anthropic Claude**, **OpenRouter**, **OpenAI**, **Ollama**, or **LM Studio** | Click **Assistant** in the toolbar (or press `Ctrl+Shift+A`) → **Settings**. Supports **`+ Selection`** context pills, **`+ File`** uploads (datasheets, PDFs, images, text/CSV/netlists), **Ask / Edits / All** approval policies, and **one undo step per assistant turn**. |
| **Live Bridged MCP (`--connect`)** | Driving the open Darah EDA window live from **Google Antigravity**, **Claude Code**, **Claude Desktop**, **OpenAI Codex CLI**, **Cursor**, **Windsurf**, or any MCP host—even on an unsaved project | Click **MCP** in the toolbar → **Live Bridge** → **Start live bridge** (`127.0.0.1:27879`) → choose your client and click **Install** or **Copy CLI command**. |
| **Headless File MCP (`darah-eda mcp`)** | Editing `.darah.toml` files without a GUI window, or running automated review scripts and CI checks | `darah-eda mcp /path/to/design.darah.toml` (with automatic live reload if Darah EDA also has that file open). |

## 1. In-App Assistant (`Ctrl+Shift+A`)

- Click **Assistant** in the top toolbar or press **`Ctrl+Shift+A`**.
- Choose a saved endpoint profile (**Google Gemini**, **OpenRouter**, **Anthropic Claude**, **Local Ollama**, **Local LM Studio**, or add your own). Profiles are stored in `~/.config/darah-eda/agents.toml` (use `$ENV_VAR` references such as `$GEMINI_API_KEY` so secrets stay out of config files).
- **Selection context pills (`+ Selection`)**: Select any block, port, wire, subsystem, or design-check finding and click **`+ Selection`** to attach its structured model data to your prompt.
- **File & datasheet uploads (`+ File`)**: Attach PDF datasheets, schematic/pinout images (PNG, JPEG, WebP, GIF), or text/CSV/JSON/TOML/netlist files directly to your message. Images and PDFs are sent as native multimodal attachments (and text files are included inline).
- **Approval policy**:
  - **Ask** — prompts for approval before every mutating tool call (reads always run automatically).
  - **Edits** — auto-approves reads and edits, asks before destructive deletes.
  - **All** — auto-approves all tool calls.
- **Grouped undo**: All edits made during a single assistant turn collapse into one `Ctrl+Z` undo step.

## 2. Connecting External MCP Clients

Click **MCP** in the Darah EDA toolbar, choose **Live Bridge** (`127.0.0.1:27879`) or **Headless File**, and select your client:

| Client | Global config | Workspace config | CLI shortcut |
| --- | --- | --- | --- |
| **Google Antigravity** | `~/.gemini/config/mcp_config.json` | `.agents/mcp_config.json` | `darah-eda mcp-config --client antigravity --global` |
| **Claude Code** | `~/.claude.json` | `.mcp.json` | `claude mcp add darah-eda -- /path/to/darah-eda mcp --connect 127.0.0.1:27879` |
| **Claude Desktop** | `~/.config/Claude/claude_desktop_config.json` (Linux) | — | `darah-eda mcp-config --client claude-desktop --global` |
| **OpenAI Codex CLI** | `~/.codex/config.toml` | — | `codex mcp add darah-eda -- /path/to/darah-eda mcp --connect 127.0.0.1:27879` |
| **Cursor** | `~/.cursor/mcp.json` | `.cursor/mcp.json` | `darah-eda mcp-config --client cursor --global` |
| **Windsurf** | `~/.codeium/windsurf/mcp_config.json` | — | `darah-eda mcp-config --client windsurf --global` |
| **Other MCP hosts** | Standard `mcpServers` JSON | — | `darah-eda mcp-config --client generic --print` |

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

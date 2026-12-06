use crate::{
    mcp,
    model::{Project, Result},
    review::Status,
    status_ui::color as status_color,
    text_ui::{CopyableText as _, TextEditCopyMenu as _},
};
use eframe::egui::{self, Color32, RichText};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, BufReader, BufWriter, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
        Arc,
    },
    thread,
    time::Duration,
};

const ACCENT: Color32 = Color32::from_rgb(110, 204, 186);
const MUTED: Color32 = Color32::from_rgb(148, 169, 183);
const MAX_TOOL_ROUNDS: usize = 12;

const SYSTEM_PROMPT: &str = "You are an embedded electronics and system-architecture assistant integrated directly inside Darah EDA. Always inspect the current design with get_project_summary or run_design_review before making assumptions. Follow professional schematic symbol and BoM conventions (IEEE/ANSI 315-1975): (1) populate block Part & BoM metadata (designator like U1/J1, value, current manufacturer, exact orderable MPN with packaging suffix, footprint, drop-in alternative MPN, and supplier PN); (2) keep signal flow left-to-right (Main Inputs above Secondary Inputs [pull-up -> direct/NC -> pull-down] on the left; Main Outputs above Secondary Outputs on the right) and power flow top-to-bottom grouped by rail with GND/return at the bottom; (3) keep special-purpose connectors single-sided (Main Signals -> Secondary Signals -> Power -> GND with Shield before signal GND); (4) split high-pin-count (>80-pin) ICs into functional subsystem units (Power, GND, DRAM, Non-volatile/SDMMC/QSPI, Comms, GPIO, Setup/Config); and (5) call arrange_block_ports after adding or updating ports. Prefer engineering units (Volts via min_v/max_v/nominal_v and milliamps via current_ma), then report remaining failures, open items, or margin trade-offs concisely.";

// ---------------------------------------------------------------------------
// Live Bridged MCP Server (Loopback TCP -> Live GUI Project)
// ---------------------------------------------------------------------------

pub struct BridgeRequest {
    pub line: String,
    pub reply: Sender<String>,
}

pub struct LiveBridge {
    addr: Option<String>,
    running: Option<Arc<AtomicBool>>,
    rx: Option<Receiver<BridgeRequest>>,
}

impl Default for LiveBridge {
    fn default() -> Self {
        Self { addr: None, running: None, rx: None }
    }
}

impl LiveBridge {
    pub fn addr(&self) -> Option<&str> {
        self.addr.as_deref()
    }

    pub fn is_running(&self) -> bool {
        self.addr.is_some()
    }

    pub fn start(&mut self, requested_addr: &str, ctx: egui::Context) -> Result<String> {
        self.stop();
        let listener = TcpListener::bind(requested_addr)
            .map_err(|e| format!("Cannot bind live MCP bridge on {requested_addr}: {e}"))?;
        let bound = listener
            .local_addr()
            .map_err(|e| format!("Cannot inspect bound bridge address: {e}"))?
            .to_string();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Cannot configure live bridge listener: {e}"))?;

        let running = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&running);
        let (tx, rx) = mpsc::channel::<BridgeRequest>();

        thread::spawn(move || {
            while flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        let _ = stream.set_nonblocking(false);
                        let client_tx = tx.clone();
                        let client_ctx = ctx.clone();
                        let client_flag = Arc::clone(&flag);
                        thread::spawn(move || {
                            let Ok(writer_stream) = stream.try_clone() else { return; };
                            let mut writer = BufWriter::new(writer_stream);
                            let reader = BufReader::new(stream);
                            for line in reader.lines() {
                                if !client_flag.load(Ordering::SeqCst) {
                                    break;
                                }
                                let Ok(line) = line else { break; };
                                if line.trim().is_empty() {
                                    continue;
                                }
                                let (reply_tx, reply_rx) = mpsc::channel();
                                if client_tx.send(BridgeRequest { line, reply: reply_tx }).is_err() {
                                    break;
                                }
                                client_ctx.request_repaint();
                                match reply_rx.recv_timeout(Duration::from_secs(30)) {
                                    Ok(resp) if !resp.is_empty() => {
                                        if writeln!(writer, "{resp}").is_err() || writer.flush().is_err() {
                                            break;
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(_) => break,
                                }
                            }
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(_) => break,
                }
            }
        });

        self.addr = Some(bound.clone());
        self.running = Some(running);
        self.rx = Some(rx);
        Ok(bound)
    }

    pub fn stop(&mut self) {
        if let Some(flag) = self.running.take() {
            flag.store(false, Ordering::SeqCst);
        }
        self.rx = None;
        self.addr = None;
    }

    pub fn poll(&mut self) -> Vec<BridgeRequest> {
        let mut out = Vec::new();
        let Some(rx) = &self.rx else { return out; };
        while let Ok(req) = rx.try_recv() {
            out.push(req);
        }
        out
    }
}

impl Drop for LiveBridge {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Agent Profiles & Approval Policy (SolidCraft-style)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Acp,
    OpenAiCompatible,
    Anthropic,
}

impl Provider {
    pub fn label(self) -> &'static str {
        match self {
            Self::Acp => "Local Coding Agent (ACP — uses your CLI login)",
            Self::OpenAiCompatible => "OpenAI-compatible (Gemini / OpenAI / OpenRouter / Ollama)",
            Self::Anthropic => "Anthropic Messages API (Claude)",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    Ask,
    #[default]
    Edits,
    All,
}

impl ApprovalPolicy {
    pub const ALL: [Self; 3] = [Self::Ask, Self::Edits, Self::All];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask (approve all edits)",
            Self::Edits => "Edits (auto-approve edits, ask deletes)",
            Self::All => "All (auto-approve everything)",
        }
    }

    pub fn requires_approval(self, tool_name: &str) -> bool {
        if !mcp::tool_is_mutating(tool_name) {
            return false;
        }
        match self {
            Self::Ask => true,
            Self::Edits => mcp::tool_is_destructive(tool_name),
            Self::All => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProfile {
    pub name: String,
    pub provider: Provider,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub approval: ApprovalPolicy,
}

fn find_executable(names: &[&str]) -> Option<PathBuf> {
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        search_dirs.extend(std::env::split_paths(&path_var));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        search_dirs.push(home.join(".antigravity/bin"));
        search_dirs.push(home.join(".local/bin"));
        search_dirs.push(home.join(".npm-global/bin"));
        search_dirs.push(home.join(".cargo/bin"));
    }
    for dir in search_dirs {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
            #[cfg(target_os = "windows")]
            {
                for ext in ["exe", "cmd", "bat"] {
                    let win = dir.join(format!("{name}.{ext}"));
                    if win.is_file() {
                        return Some(win);
                    }
                }
            }
        }
    }
    None
}

pub fn detect_local_acp_agents() -> Vec<AgentProfile> {
    let mut found = Vec::new();
    let has_npx = find_executable(&["npx"]);

    if let Some(agy) = find_executable(&["agy"]) {
        found.push(AgentProfile {
            name: "Google Antigravity (ACP)".into(),
            provider: Provider::Acp,
            endpoint: String::new(),
            model: String::new(),
            api_key: String::new(),
            command: agy.display().to_string(),
            args: vec!["acp".into()],
            approval: ApprovalPolicy::Edits,
        });
    }

    if let Some(acp) = find_executable(&["claude-agent-acp", "claude-code-acp"]) {
        found.push(AgentProfile {
            name: "Claude Code (ACP)".into(),
            provider: Provider::Acp,
            endpoint: String::new(),
            model: String::new(),
            api_key: String::new(),
            command: acp.display().to_string(),
            args: Vec::new(),
            approval: ApprovalPolicy::Edits,
        });
    } else if let (Some(_claude), Some(npx)) = (find_executable(&["claude"]), has_npx.as_ref()) {
        found.push(AgentProfile {
            name: "Claude Code (ACP via npx)".into(),
            provider: Provider::Acp,
            endpoint: String::new(),
            model: String::new(),
            api_key: String::new(),
            command: npx.display().to_string(),
            args: vec!["-y".into(), "@agentclientprotocol/claude-agent-acp".into()],
            approval: ApprovalPolicy::Edits,
        });
    }

    if let Some(acp) = find_executable(&["codex-acp"]) {
        found.push(AgentProfile {
            name: "OpenAI Codex (ACP)".into(),
            provider: Provider::Acp,
            endpoint: String::new(),
            model: String::new(),
            api_key: String::new(),
            command: acp.display().to_string(),
            args: Vec::new(),
            approval: ApprovalPolicy::Edits,
        });
    } else if let (Some(_codex), Some(npx)) = (find_executable(&["codex"]), has_npx.as_ref()) {
        found.push(AgentProfile {
            name: "OpenAI Codex (ACP via npx)".into(),
            provider: Provider::Acp,
            endpoint: String::new(),
            model: String::new(),
            api_key: String::new(),
            command: npx.display().to_string(),
            args: vec!["-y".into(), "@agentclientprotocol/codex-acp".into()],
            approval: ApprovalPolicy::Edits,
        });
    }

    if let Some(opencode) = find_executable(&["opencode"]) {
        found.push(AgentProfile {
            name: "OpenCode (ACP)".into(),
            provider: Provider::Acp,
            endpoint: String::new(),
            model: String::new(),
            api_key: String::new(),
            command: opencode.display().to_string(),
            args: vec!["acp".into()],
            approval: ApprovalPolicy::Edits,
        });
    }

    if let Some(gemini) = find_executable(&["gemini"]) {
        found.push(AgentProfile {
            name: "Gemini CLI (ACP)".into(),
            provider: Provider::Acp,
            endpoint: String::new(),
            model: String::new(),
            api_key: String::new(),
            command: gemini.display().to_string(),
            args: vec!["--experimental-acp".into()],
            approval: ApprovalPolicy::Edits,
        });
    }

    found
}

impl AgentProfile {
    pub fn resolve_api_key(&self) -> Result<Option<String>> {
        let trimmed = self.api_key.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if let Some(var) = trimmed.strip_prefix('$') {
            let var = var.trim();
            if var.is_empty() {
                return Err("API key environment variable name is empty.".into());
            }
            let val = std::env::var(var)
                .map_err(|_| format!("Environment variable {var} is not set."))?;
            if val.trim().is_empty() {
                return Err(format!("Environment variable {var} is empty."));
            }
            return Ok(Some(val));
        }
        Ok(Some(trimmed.to_owned()))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentConfig {
    #[serde(default)]
    pub selected: usize,
    #[serde(default)]
    pub profiles: Vec<AgentProfile>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        let mut profiles = detect_local_acp_agents();
        profiles.extend([
            AgentProfile {
                name: "Google Gemini (API)".into(),
                provider: Provider::OpenAiCompatible,
                endpoint: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into(),
                model: "gemini-2.5-flash".into(),
                api_key: "$GEMINI_API_KEY".into(),
                command: String::new(),
                args: Vec::new(),
                approval: ApprovalPolicy::Edits,
            },
            AgentProfile {
                name: "OpenRouter (API)".into(),
                provider: Provider::OpenAiCompatible,
                endpoint: "https://openrouter.ai/api/v1/chat/completions".into(),
                model: "google/gemini-2.5-flash".into(),
                api_key: "$OPENROUTER_API_KEY".into(),
                command: String::new(),
                args: Vec::new(),
                approval: ApprovalPolicy::Edits,
            },
            AgentProfile {
                name: "Anthropic Claude (API)".into(),
                provider: Provider::Anthropic,
                endpoint: "https://api.anthropic.com/v1/messages".into(),
                model: "claude-sonnet-4-20250514".into(),
                api_key: "$ANTHROPIC_API_KEY".into(),
                command: String::new(),
                args: Vec::new(),
                approval: ApprovalPolicy::Edits,
            },
            AgentProfile {
                name: "Local Ollama".into(),
                provider: Provider::OpenAiCompatible,
                endpoint: "http://127.0.0.1:11434/v1/chat/completions".into(),
                model: "qwen2.5-coder:14b".into(),
                api_key: String::new(),
                command: String::new(),
                args: Vec::new(),
                approval: ApprovalPolicy::Edits,
            },
            AgentProfile {
                name: "Local LM Studio".into(),
                provider: Provider::OpenAiCompatible,
                endpoint: "http://127.0.0.1:1234/v1/chat/completions".into(),
                model: "local-model".into(),
                api_key: String::new(),
                command: String::new(),
                args: Vec::new(),
                approval: ApprovalPolicy::Edits,
            },
        ]);
        Self { selected: 0, profiles }
    }
}

fn agents_config_path() -> Option<PathBuf> {
    let config = if cfg!(target_os = "windows") {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|path| Path::new(path).is_absolute())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
    }?;
    Some(config.join("darah-eda").join("agents.toml"))
}

impl AgentConfig {
    pub fn merge_detected_acp(&mut self) -> usize {
        let detected = detect_local_acp_agents();
        let mut added = 0;
        for agent in detected.into_iter().rev() {
            let exists = self.profiles.iter().any(|p| {
                p.provider == Provider::Acp && p.command == agent.command && p.args == agent.args
            });
            if !exists {
                self.profiles.insert(0, agent);
                added += 1;
            }
        }
        if added > 0 && self.profiles.get(self.selected).is_some_and(|p| p.provider != Provider::Acp) {
            self.selected = 0;
        }
        added
    }

    pub fn load() -> Self {
        let mut loaded = agents_config_path()
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|contents| toml::from_str::<Self>(&contents).ok())
            .unwrap_or_default();
        if loaded.profiles.is_empty() {
            loaded = Self::default();
        } else {
            loaded.merge_detected_acp();
        }
        if loaded.selected >= loaded.profiles.len() {
            loaded.selected = 0;
        }
        loaded
    }

    pub fn save(&self) -> Result<()> {
        let Some(path) = agents_config_path() else {
            return Err("Cannot determine config directory for agents.toml.".into());
        };
        let parent = path.parent().ok_or("Missing config directory.")?;
        fs::create_dir_all(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
        let text = toml::to_string_pretty(self).map_err(|e| format!("Cannot serialize agent config: {e}"))?;
        let mut staged = tempfile::NamedTempFile::new_in(parent)
            .map_err(|e| format!("Cannot stage {}: {e}", path.display()))?;
        staged
            .write_all(text.as_bytes())
            .and_then(|_| staged.as_file().sync_all())
            .map_err(|e| format!("Cannot write {}: {e}", path.display()))?;
        staged
            .persist(&path)
            .map_err(|e| format!("Cannot save {}: {}", path.display(), e.error))?;
        Ok(())
    }

    pub fn active(&self) -> &AgentProfile {
        &self.profiles[self.selected.min(self.profiles.len().saturating_sub(1))]
    }

    pub fn active_mut(&mut self) -> &mut AgentProfile {
        let idx = self.selected.min(self.profiles.len().saturating_sub(1));
        &mut self.profiles[idx]
    }
}

// ---------------------------------------------------------------------------
// Chat State, Selection Pills & Tool-Calling Engine
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct ContextPill {
    pub label: String,
    pub payload: Value,
}

const MAX_BINARY_ATTACHMENT_BYTES: usize = 15 * 1024 * 1024;
const MAX_TEXT_ATTACHMENT_BYTES: usize = 200 * 1024;

#[derive(Clone, Debug)]
pub enum AttachmentKind {
    Image { mime: String, base64: String },
    Pdf { base64: String, extracted_text: Option<String> },
    Text { content: String },
}

#[derive(Clone, Debug)]
pub struct FileAttachment {
    pub name: String,
    pub kind: AttachmentKind,
}

impl FileAttachment {
    pub fn from_path(path: &Path) -> Result<Self> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("attachment")
            .to_owned();
        let bytes = fs::read(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();

        if let Some(mime) = match ext.as_str() {
            "png" => Some("image/png"),
            "jpg" | "jpeg" => Some("image/jpeg"),
            "webp" => Some("image/webp"),
            "gif" => Some("image/gif"),
            _ => None,
        } {
            if bytes.len() > MAX_BINARY_ATTACHMENT_BYTES {
                return Err(format!("{name} exceeds the 15 MB attachment limit."));
            }
            return Ok(Self {
                name,
                kind: AttachmentKind::Image {
                    mime: mime.into(),
                    base64: base64_encode(&bytes),
                },
            });
        }

        if ext == "pdf" {
            if bytes.len() > MAX_BINARY_ATTACHMENT_BYTES {
                return Err(format!("{name} exceeds the 15 MB PDF attachment limit."));
            }
            let extracted_text = Command::new("pdftotext")
                .arg(path)
                .arg("-")
                .output()
                .ok()
                .filter(|out| out.status.success())
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .map(|s| {
                    if s.len() > MAX_TEXT_ATTACHMENT_BYTES {
                        let clipped: String = s.chars().take(MAX_TEXT_ATTACHMENT_BYTES / 2).collect();
                        format!("{clipped}
… [truncated]")
                    } else {
                        s
                    }
                });
            return Ok(Self {
                name,
                kind: AttachmentKind::Pdf {
                    base64: base64_encode(&bytes),
                    extracted_text,
                },
            });
        }

        if bytes.len() > MAX_TEXT_ATTACHMENT_BYTES {
            return Err(format!("{name} exceeds the 200 KB text attachment limit."));
        }
        let content = String::from_utf8(bytes)
            .map_err(|_| format!("{name} is not a supported image, PDF, or UTF-8 text file."))?;
        Ok(Self { name, kind: AttachmentKind::Text { content } })
    }

    fn pill_label(&self) -> String {
        match self.kind {
            AttachmentKind::Image { .. } => format!("Image: {}", self.name),
            AttachmentKind::Pdf { .. } => format!("PDF: {}", self.name),
            AttachmentKind::Text { .. } => format!("File: {}", self.name),
        }
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[derive(Clone, Debug)]
enum ChatItem {
    User { text: String, pills: Vec<String> },
    Assistant { text: String },
    ToolLog { name: String, summary: String, is_error: bool },
    Error { text: String },
}

#[derive(Clone, Debug)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: Value,
}

#[derive(Clone, Debug)]
enum HistoryMessage {
    User { text: String, attachments: Vec<FileAttachment> },
    Assistant { text: String, tool_calls: Vec<PendingToolCall> },
    ToolResult { call_id: String, content: String, is_error: bool },
}

#[derive(Debug)]
struct LlmTurn {
    text: String,
    tool_calls: Vec<PendingToolCall>,
}

#[derive(Clone, Debug)]
struct AcpPermissionOption {
    option_id: String,
    name: String,
    kind: String,
}

#[derive(Clone, Debug)]
struct AcpPermissionRequest {
    title: String,
    tool_name: String,
    options: Vec<AcpPermissionOption>,
    reply: Sender<Option<String>>,
}

enum AcpEvent {
    Chunk(String),
    ToolCall { name: String, summary: String, is_error: bool },
    Permission(AcpPermissionRequest),
    TurnDone,
    Error(String),
}

enum AcpCommand {
    Prompt { text: String, attachments: Vec<FileAttachment> },
    Cancel,
    Shutdown,
}

struct AcpSession {
    profile_key: (String, Vec<String>),
    cmd_tx: Sender<AcpCommand>,
    event_rx: Receiver<AcpEvent>,
}

impl AcpSession {
    fn spawn(
        profile: &AgentProfile,
        cwd: PathBuf,
        bridge_addr: String,
        ctx: egui::Context,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AcpCommand>();
        let (event_tx, event_rx) = mpsc::channel::<AcpEvent>();
        let profile_key = (profile.command.clone(), profile.args.clone());
        let cmd_str = profile.command.clone();
        let args = profile.args.clone();
        thread::spawn(move || {
            acp_worker_loop(cmd_str, args, cwd, bridge_addr, cmd_rx, event_tx, ctx);
        });
        Self { profile_key, cmd_tx, event_rx }
    }
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(AcpCommand::Shutdown);
    }
}

pub struct AgentPanel {
    pub open: bool,
    pub config: AgentConfig,
    show_settings: bool,
    items: Vec<ChatItem>,
    history: Vec<HistoryMessage>,
    input: String,
    pills: Vec<ContextPill>,
    attachments: Vec<FileAttachment>,
    pending_calls: VecDeque<PendingToolCall>,
    auto_approve_turn: bool,
    rounds_used: usize,
    turn_snapshot: Option<Project>,
    turn_mutated: bool,
    in_flight: Option<Receiver<Result<LlmTurn>>>,
    acp_session: Option<AcpSession>,
    acp_busy: bool,
    acp_permission: Option<AcpPermissionRequest>,
    acp_stream_idx: Option<usize>,
    settings_status: Option<String>,
}

impl Default for AgentPanel {
    fn default() -> Self {
        Self {
            open: false,
            config: AgentConfig::load(),
            show_settings: false,
            items: Vec::new(),
            history: Vec::new(),
            input: String::new(),
            pills: Vec::new(),
            attachments: Vec::new(),
            pending_calls: VecDeque::new(),
            auto_approve_turn: false,
            rounds_used: 0,
            turn_snapshot: None,
            turn_mutated: false,
            in_flight: None,
            acp_session: None,
            acp_busy: false,
            acp_permission: None,
            acp_stream_idx: None,
            settings_status: None,
        }
    }
}

pub struct AgentFrameOutcome {
    pub undo_snapshot: Option<Project>,
    pub mutated: bool,
    pub attach_selection_clicked: bool,
    pub attach_file_clicked: bool,
    pub open_mcp_setup_clicked: bool,
}

impl AgentPanel {
    pub fn attach_pill(&mut self, pill: ContextPill) {
        if !self.pills.iter().any(|existing| existing.label == pill.label) {
            self.pills.push(pill);
        }
    }

    pub fn attach_file(&mut self, path: &Path) -> Result<()> {
        let file = FileAttachment::from_path(path)?;
        if !self.attachments.iter().any(|existing| existing.name == file.name) {
            self.attachments.push(file);
        }
        Ok(())
    }

    pub fn push_error(&mut self, message: String) {
        self.items.push(ChatItem::Error { text: message });
    }

    pub fn wants_live_bridge(&self) -> bool {
        self.open && self.config.active().provider == Provider::Acp
    }

    pub fn is_busy(&self) -> bool {
        self.in_flight.is_some() || !self.pending_calls.is_empty() || self.acp_busy || self.acp_permission.is_some()
    }

    pub fn clear_chat(&mut self) {
        self.items.clear();
        self.history.clear();
        self.pending_calls.clear();
        self.in_flight = None;
        self.acp_busy = false;
        self.acp_permission = None;
        self.acp_stream_idx = None;
        self.acp_session = None;
        self.turn_snapshot = None;
        self.turn_mutated = false;
        self.auto_approve_turn = false;
        self.rounds_used = 0;
    }

    /// Drives background HTTP completion, auto-approved tool calls, and renders the docked Assistant panel.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        project: &mut Project,
        path_label: &str,
        bridge_addr: Option<&str>,
    ) -> AgentFrameOutcome {
        let mut outcome = AgentFrameOutcome {
            undo_snapshot: None,
            mutated: false,
            attach_selection_clicked: false,
            attach_file_clicked: false,
            open_mcp_setup_clicked: false,
        };

        // 1. Poll in-flight LLM response.
        if let Some(rx) = &self.in_flight {
            match rx.try_recv() {
                Ok(result) => {
                    self.in_flight = None;
                    match result {
                        Ok(turn) => {
                            if !turn.text.trim().is_empty() {
                                self.items.push(ChatItem::Assistant { text: turn.text.clone() });
                            }
                            self.history.push(HistoryMessage::Assistant {
                                text: turn.text,
                                tool_calls: turn.tool_calls.clone(),
                            });
                            if turn.tool_calls.is_empty() {
                                self.finish_turn(&mut outcome);
                            } else {
                                for call in turn.tool_calls {
                                    self.pending_calls.push_back(call);
                                }
                            }
                        }
                        Err(err) => {
                            self.items.push(ChatItem::Error { text: err });
                            self.finish_turn(&mut outcome);
                        }
                    }
                }
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
                Err(TryRecvError::Disconnected) => {
                    self.in_flight = None;
                    self.items.push(ChatItem::Error { text: "Assistant request worker exited unexpectedly.".into() });
                    self.finish_turn(&mut outcome);
                }
            }
        }

        // 1b. Poll streaming ACP agent events.
        self.poll_acp_events(ctx, &mut outcome);

        // 2. Auto-execute any queued tool calls that do not require user approval.
        self.drain_auto_approved_calls(ctx, project, path_label, &mut outcome);

        // 3. Render panel header.
        ui.horizontal(|ui| {
            ui.copyable_label(RichText::new("ASSISTANT").strong().color(ACCENT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("×").on_hover_text("Close Assistant (Ctrl+Shift+A)").clicked() {
                    self.open = false;
                }
                if ui.small_button("New").on_hover_text("Clear conversation").clicked() {
                    self.clear_chat();
                }
                if ui.selectable_label(self.show_settings, "Settings").clicked() {
                    self.show_settings = !self.show_settings;
                    self.settings_status = None;
                }
            });
        });

        // Active profile + bridge status row
        ui.horizontal_wrapped(|ui| {
            let active_name = self.config.active().name.clone();
            egui::ComboBox::from_id_salt("agent_profile_picker")
                .selected_text(active_name)
                .width(155.0)
                .show_ui(ui, |ui| {
                    for idx in 0..self.config.profiles.len() {
                        let label = self.config.profiles[idx].name.clone();
                        if ui.selectable_value(&mut self.config.selected, idx, label).clicked() {
                            self.acp_session = None;
                            let _ = self.config.save();
                        }
                    }
                });
            let approval_label = match self.config.active().approval {
                ApprovalPolicy::Ask => "Ask",
                ApprovalPolicy::Edits => "Edits",
                ApprovalPolicy::All => "All",
            };
            egui::ComboBox::from_id_salt("agent_approval_picker")
                .selected_text(format!("Approve: {approval_label}"))
                .width(115.0)
                .show_ui(ui, |ui| {
                    for policy in ApprovalPolicy::ALL {
                        if ui.selectable_value(&mut self.config.active_mut().approval, policy, policy.label()).clicked() {
                            let _ = self.config.save();
                        }
                    }
                });
        });

        if let Some(addr) = bridge_addr {
            ui.horizontal(|ui| {
                ui.copyable_colored_label(ACCENT, format!("● Live MCP: {addr}"));
                if ui.small_button("Configure").clicked() {
                    outcome.open_mcp_setup_clicked = true;
                }
            });
        } else {
            ui.horizontal(|ui| {
                ui.copyable_weak("MCP bridge off");
                if ui.small_button("Antigravity / MCP…").clicked() {
                    outcome.open_mcp_setup_clicked = true;
                }
            });
        }
        ui.separator();

        // Optional inline settings drawer
        if self.show_settings {
            self.render_settings(ui);
            ui.separator();
        }

        // 4. Transcript scroll area
        let footer_reserve = if !self.pending_calls.is_empty() || self.acp_permission.is_some() { 190.0 } else { 125.0 };
        let scroll_height = (ui.available_height() - footer_reserve).max(120.0);
        egui::ScrollArea::vertical()
            .id_salt("agent_chat_scroll")
            .max_height(scroll_height)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                if self.items.is_empty() {
                    ui.add_space(8.0);
                    ui.copyable_weak("Ask the assistant to inspect power budgets, add or wire blocks, or resolve open design checks.");
                    ui.add_space(4.0);
                    ui.copyable_weak("Tip: Select a block or port on the canvas and click \"+ Selection\" to attach it as context.");
                }
                for item in &self.items {
                    match item {
                        ChatItem::User { text, pills } => {
                            egui::Frame::group(ui.style())
                                .fill(Color32::from_rgb(31, 46, 59))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.copyable_label(RichText::new("You").small().strong().color(ACCENT));
                                    if !pills.is_empty() {
                                        ui.copyable_weak(format!("Attached: {}", pills.join(" · ")));
                                    }
                                    ui.copyable_label(text);
                                });
                        }
                        ChatItem::Assistant { text } => {
                            egui::Frame::group(ui.style())
                                .fill(Color32::from_rgb(24, 34, 45))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.copyable_label(RichText::new("Assistant").small().strong().color(MUTED));
                                    ui.copyable_label(text);
                                });
                        }
                        ChatItem::ToolLog { name, summary, is_error } => {
                            let color = if *is_error { status_color(Status::Fail) } else { ACCENT };
                            ui.horizontal_wrapped(|ui| {
                                ui.copyable_colored_label(color, format!("⚙ {name}"));
                                ui.copyable_weak(summary);
                            });
                        }
                        ChatItem::Error { text } => {
                            ui.copyable_colored_label(status_color(Status::Fail), format!("Error: {text}"));
                        }
                    }
                    ui.add_space(4.0);
                }
                if self.in_flight.is_some() || self.acp_busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.copyable_weak("Thinking…");
                    });
                }
            });

        // 5. Interactive approval card (HTTP tool call or ACP permission request)
        if let Some(req) = self.acp_permission.clone() {
            ui.separator();
            egui::Frame::group(ui.style())
                .fill(Color32::from_rgb(44, 38, 28))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.copyable_colored_label(
                        status_color(Status::Warning),
                        format!("Agent permission: {}", req.title),
                    );
                    if !req.tool_name.is_empty() {
                        ui.copyable_weak(&req.tool_name);
                    }
                    ui.horizontal_wrapped(|ui| {
                        for opt in &req.options {
                            if ui.button(&opt.name).clicked() {
                                if opt.kind.contains("always") {
                                    self.auto_approve_turn = true;
                                }
                                let _ = req.reply.send(Some(opt.option_id.clone()));
                                self.acp_permission = None;
                            }
                        }
                        if ui.button("Cancel").clicked() {
                            let _ = req.reply.send(None);
                            self.acp_permission = None;
                        }
                    });
                });
        }
        if let Some(front) = self.pending_calls.front().cloned() {
            ui.separator();
            egui::Frame::group(ui.style())
                .fill(Color32::from_rgb(44, 38, 28))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.copyable_colored_label(
                        status_color(Status::Warning),
                        format!("Approval required: {}", front.name),
                    );
                    let args_preview = serde_json::to_string_pretty(&front.arguments)
                        .unwrap_or_else(|_| front.arguments.to_string());
                    let clipped = if args_preview.len() > 260 {
                        format!("{}…", &args_preview[..260])
                    } else {
                        args_preview
                    };
                    ui.copyable_label(RichText::new(clipped).monospace().small());
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Approve").clicked() {
                            if let Some(call) = self.pending_calls.pop_front() {
                                self.run_single_tool(call, project, path_label, &mut outcome);
                                self.drain_auto_approved_calls(ctx, project, path_label, &mut outcome);
                            }
                        }
                        if ui.button("Approve all this turn").clicked() {
                            self.auto_approve_turn = true;
                            self.drain_auto_approved_calls(ctx, project, path_label, &mut outcome);
                        }
                        if ui.button("Reject").clicked() {
                            if let Some(call) = self.pending_calls.pop_front() {
                                self.items.push(ChatItem::ToolLog {
                                    name: call.name.clone(),
                                    summary: "Rejected by user".into(),
                                    is_error: true,
                                });
                                self.history.push(HistoryMessage::ToolResult {
                                    call_id: call.id,
                                    content: "Tool call rejected by user.".into(),
                                    is_error: true,
                                });
                                self.drain_auto_approved_calls(ctx, project, path_label, &mut outcome);
                            }
                        }
                    });
                });
        }

        // 6. Context pills + file uploads + prompt composer
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            if ui.small_button("+ Selection").on_hover_text("Attach the selected block, port, wire, or check").clicked() {
                outcome.attach_selection_clicked = true;
            }
            if ui.small_button("+ File").on_hover_text("Upload a datasheet (PDF), image (PNG/JPG/WebP), CSV, netlist, or text file").clicked() {
                outcome.attach_file_clicked = true;
            }
            let mut remove_pill = None;
            for (idx, pill) in self.pills.iter().enumerate() {
                if ui.small_button(format!("{} ×", pill.label)).clicked() {
                    remove_pill = Some(idx);
                }
            }
            if let Some(idx) = remove_pill {
                self.pills.remove(idx);
            }
            let mut remove_file = None;
            for (idx, file) in self.attachments.iter().enumerate() {
                if ui.small_button(format!("{} ×", file.pill_label())).clicked() {
                    remove_file = Some(idx);
                }
            }
            if let Some(idx) = remove_file {
                self.attachments.remove(idx);
            }
        });

        let busy = self.is_busy();
        let response = ui.add_enabled(
            !busy,
            egui::TextEdit::multiline(&mut self.input)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text("Ask about power budgets, add blocks, wire ports, or fix checks…")
                .with_copy_menu(),
        );
        let enter_send = response.has_focus()
            && ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);

        ui.horizontal(|ui| {
            let can_send = !busy && !self.input.trim().is_empty();
            if ui.add_enabled(can_send, egui::Button::new(RichText::new("Send").strong())).clicked()
                || (enter_send && can_send)
            {
                self.send_user_message(ctx, project, path_label, bridge_addr);
            }
            if self.acp_busy && ui.small_button("Stop").clicked() {
                if let Some(sess) = &self.acp_session {
                    let _ = sess.cmd_tx.send(AcpCommand::Cancel);
                }
            }
            ui.copyable_weak("Enter to send · Shift+Enter newline");
        });

        outcome
    }

    fn render_settings(&mut self, ui: &mut egui::Ui) {
        let mut args_joined = self.config.active().args.join(" ");
        {
            let profile = self.config.active_mut();
            ui.copyable_strong("Agent settings");
            ui.horizontal(|ui| {
                ui.copyable_label("Name:");
                ui.add(egui::TextEdit::singleline(&mut profile.name).desired_width(f32::INFINITY).with_copy_menu());
            });
            egui::ComboBox::from_id_salt("agent_provider_combo")
                .selected_text(profile.provider.label())
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut profile.provider, Provider::Acp, Provider::Acp.label());
                    ui.selectable_value(&mut profile.provider, Provider::OpenAiCompatible, Provider::OpenAiCompatible.label());
                    ui.selectable_value(&mut profile.provider, Provider::Anthropic, Provider::Anthropic.label());
                });
            if profile.provider == Provider::Acp {
                ui.horizontal(|ui| {
                    ui.copyable_label("Command:");
                    ui.add(
                        egui::TextEdit::singleline(&mut profile.command)
                            .hint_text("e.g. agy, claude-agent-acp, codex-acp, opencode")
                            .desired_width(f32::INFINITY)
                            .with_copy_menu(),
                    );
                });
                ui.horizontal(|ui| {
                    ui.copyable_label("Args:");
                    if ui.add(
                        egui::TextEdit::singleline(&mut args_joined)
                            .hint_text("e.g. acp")
                            .desired_width(f32::INFINITY)
                            .with_copy_menu(),
                    ).changed() {
                        profile.args = args_joined.split_whitespace().map(str::to_owned).collect();
                    }
                });
                ui.copyable_weak("Runs under your own signed-in CLI account — no API key required.");
            } else {
                ui.horizontal(|ui| {
                    ui.copyable_label("URL:");
                    ui.add(egui::TextEdit::singleline(&mut profile.endpoint).desired_width(f32::INFINITY).with_copy_menu());
                });
                ui.horizontal(|ui| {
                    ui.copyable_label("Model:");
                    ui.add(egui::TextEdit::singleline(&mut profile.model).desired_width(f32::INFINITY).with_copy_menu());
                });
                ui.horizontal(|ui| {
                    ui.copyable_label("Key:");
                    ui.add(
                        egui::TextEdit::singleline(&mut profile.api_key)
                            .hint_text("$GEMINI_API_KEY or blank for Ollama")
                            .desired_width(f32::INFINITY)
                            .with_copy_menu(),
                    );
                });
            }
        }
        ui.horizontal_wrapped(|ui| {
            if ui.small_button("Detect local agents").clicked() {
                let added = self.config.merge_detected_acp();
                let _ = self.config.save();
                self.settings_status = Some(if added > 0 {
                    format!("Detected {added} new local ACP agent(s).")
                } else {
                    "Local ACP agent scan complete (no new agents found on PATH).".into()
                });
            }
            if ui.small_button("Save settings").clicked() {
                self.settings_status = Some(match self.config.save() {
                    Ok(()) => "Saved to agents.toml".into(),
                    Err(err) => format!("Error: {err}"),
                });
            }
            if ui.small_button("+ Add custom").clicked() {
                self.config.profiles.push(AgentProfile {
                    name: "Custom Agent".into(),
                    provider: Provider::OpenAiCompatible,
                    endpoint: "http://127.0.0.1:11434/v1/chat/completions".into(),
                    model: "qwen2.5-coder:14b".into(),
                    api_key: String::new(),
                    command: String::new(),
                    args: Vec::new(),
                    approval: ApprovalPolicy::Edits,
                });
                self.config.selected = self.config.profiles.len() - 1;
            }
            if self.config.profiles.len() > 1 && ui.small_button("Delete profile").clicked() {
                let idx = self.config.selected;
                self.config.profiles.remove(idx);
                if self.config.selected >= self.config.profiles.len() {
                    self.config.selected = self.config.profiles.len() - 1;
                }
                let _ = self.config.save();
            }
        });
        if let Some(status) = &self.settings_status {
            ui.copyable_weak(status);
        }
    }

    fn send_user_message(&mut self, ctx: &egui::Context, project: &Project, path_label: &str, bridge_addr: Option<&str>) {
        let user_text = self.input.trim().to_owned();
        if user_text.is_empty() {
            return;
        }
        self.input.clear();
        let pills = std::mem::take(&mut self.pills);
        let attachments = std::mem::take(&mut self.attachments);
        let mut labels: Vec<String> = pills.iter().map(|p| p.label.clone()).collect();
        labels.extend(attachments.iter().map(FileAttachment::pill_label));
        self.items.push(ChatItem::User { text: user_text.clone(), pills: labels });

        let full_prompt = if pills.is_empty() {
            user_text
        } else {
            let ctx_json: Vec<Value> = pills
                .into_iter()
                .map(|p| json!({ "label": p.label, "data": p.payload }))
                .collect();
            format!(
                "{user_text}\n\nAttached Darah selection context:\n{}",
                serde_json::to_string_pretty(&ctx_json).unwrap_or_default()
            )
        };

        self.turn_snapshot = Some(project.clone());
        self.turn_mutated = false;
        self.auto_approve_turn = false;
        self.rounds_used = 0;
        if self.config.active().provider == Provider::Acp {
            self.dispatch_acp_prompt(ctx, path_label, bridge_addr, full_prompt, attachments);
        } else {
            self.history.push(HistoryMessage::User { text: full_prompt, attachments });
            self.dispatch_llm_request(ctx);
        }
    }

    fn drain_auto_approved_calls(
        &mut self,
        ctx: &egui::Context,
        project: &mut Project,
        path_label: &str,
        outcome: &mut AgentFrameOutcome,
    ) {
        let policy = self.config.active().approval;
        while let Some(front) = self.pending_calls.front() {
            if !self.auto_approve_turn && policy.requires_approval(&front.name) {
                return;
            }
            let call = self.pending_calls.pop_front().unwrap();
            self.run_single_tool(call, project, path_label, outcome);
        }
        // If all tool calls for this round finished and we aren't already waiting on the LLM, continue the loop.
        if self.pending_calls.is_empty()
            && self.in_flight.is_none()
            && matches!(self.history.last(), Some(HistoryMessage::ToolResult { .. }))
        {
            if self.rounds_used >= MAX_TOOL_ROUNDS {
                self.items.push(ChatItem::Error {
                    text: format!("Stopped after {MAX_TOOL_ROUNDS} tool rounds."),
                });
                self.finish_turn(outcome);
            } else {
                self.dispatch_llm_request(ctx);
            }
        }
    }

    fn run_single_tool(
        &mut self,
        call: PendingToolCall,
        project: &mut Project,
        path_label: &str,
        outcome: &mut AgentFrameOutcome,
    ) {
        match mcp::execute_tool_in_memory(project, path_label, &call.name, &call.arguments) {
            Ok((payload, did_mutate)) => {
                if did_mutate {
                    if !self.turn_mutated {
                        outcome.undo_snapshot = self.turn_snapshot.take();
                    }
                    self.turn_mutated = true;
                    outcome.mutated = true;
                }
                let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
                let summary = if did_mutate { "applied" } else { "ok" }.to_owned();
                self.items.push(ChatItem::ToolLog {
                    name: call.name.clone(),
                    summary,
                    is_error: false,
                });
                self.history.push(HistoryMessage::ToolResult {
                    call_id: call.id,
                    content: text,
                    is_error: false,
                });
            }
            Err(err) => {
                self.items.push(ChatItem::ToolLog {
                    name: call.name.clone(),
                    summary: err.clone(),
                    is_error: true,
                });
                self.history.push(HistoryMessage::ToolResult {
                    call_id: call.id,
                    content: err,
                    is_error: true,
                });
            }
        }
    }

    fn finish_turn(&mut self, outcome: &mut AgentFrameOutcome) {
        if self.turn_mutated && outcome.undo_snapshot.is_none() {
            outcome.undo_snapshot = self.turn_snapshot.take();
        } else {
            self.turn_snapshot = None;
        }
        self.turn_mutated = false;
        self.auto_approve_turn = false;
    }

    fn dispatch_llm_request(&mut self, ctx: &egui::Context) {
        self.rounds_used += 1;
        let profile = self.config.active().clone();
        let history = self.history.clone();
        let ctx_clone = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.in_flight = Some(rx);

        thread::spawn(move || {
            let result = execute_llm_turn(&profile, &history);
            let _ = tx.send(result);
            ctx_clone.request_repaint();
        });
    }
}


impl AgentPanel {
    fn dispatch_acp_prompt(
        &mut self,
        ctx: &egui::Context,
        path_label: &str,
        bridge_addr: Option<&str>,
        text: String,
        attachments: Vec<FileAttachment>,
    ) {
        let Some(addr) = bridge_addr else {
            self.items.push(ChatItem::Error {
                text: "Live MCP bridge is not running. Click MCP -> Start live bridge (or reopen Assistant).".into(),
            });
            return;
        };
        let profile = self.config.active();
        if profile.command.trim().is_empty() {
            self.items.push(ChatItem::Error {
                text: "ACP command is empty. Open Settings -> Command or click Detect local agents.".into(),
            });
            return;
        }
        let key = (profile.command.clone(), profile.args.clone());
        let needs_respawn = self
            .acp_session
            .as_ref()
            .is_none_or(|sess| sess.profile_key != key);
        if needs_respawn {
            let cwd = Path::new(path_label)
                .parent()
                .filter(|p| !p.as_os_str().is_empty() && p.exists())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            self.acp_session = Some(AcpSession::spawn(profile, cwd, addr.to_owned(), ctx.clone()));
        }
        self.acp_busy = true;
        self.acp_stream_idx = None;
        if let Some(sess) = &self.acp_session {
            if sess.cmd_tx.send(AcpCommand::Prompt { text, attachments }).is_err() {
                self.acp_busy = false;
                self.acp_session = None;
                self.items.push(ChatItem::Error {
                    text: "ACP agent process exited unexpectedly. Send again to restart.".into(),
                });
            }
        }
    }

    fn poll_acp_events(&mut self, ctx: &egui::Context, outcome: &mut AgentFrameOutcome) {
        let mut events = Vec::new();
        if let Some(sess) = &self.acp_session {
            while let Ok(ev) = sess.event_rx.try_recv() {
                events.push(ev);
            }
        }
        if self.acp_busy {
            ctx.request_repaint_after(Duration::from_millis(80));
        }
        for ev in events {
            match ev {
                AcpEvent::Chunk(chunk) => {
                    if let Some(idx) = self.acp_stream_idx {
                        if let Some(ChatItem::Assistant { text }) = self.items.get_mut(idx) {
                            text.push_str(&chunk);
                            continue;
                        }
                    }
                    self.acp_stream_idx = Some(self.items.len());
                    self.items.push(ChatItem::Assistant { text: chunk });
                }
                AcpEvent::ToolCall { name, summary, is_error } => {
                    self.acp_stream_idx = None;
                    self.items.push(ChatItem::ToolLog { name, summary, is_error });
                }
                AcpEvent::Permission(req) => {
                    let policy = self.config.active().approval;
                    let raw_tool = req.tool_name.split_whitespace().next().unwrap_or(&req.tool_name);
                    let mcp_tool = raw_tool.strip_prefix("mcp__darah-eda__").unwrap_or(raw_tool);
                    if self.auto_approve_turn || !policy.requires_approval(mcp_tool) {
                        if let Some(opt_id) = pick_allow_option(&req.options) {
                            let _ = req.reply.send(Some(opt_id));
                            continue;
                        }
                    }
                    self.acp_permission = Some(req);
                }
                AcpEvent::TurnDone => {
                    self.acp_busy = false;
                    self.acp_stream_idx = None;
                    self.finish_turn(outcome);
                }
                AcpEvent::Error(err) => {
                    self.acp_busy = false;
                    self.acp_stream_idx = None;
                    self.items.push(ChatItem::Error { text: err });
                    self.finish_turn(outcome);
                }
            }
        }
    }
}

fn pick_allow_option(options: &[AcpPermissionOption]) -> Option<String> {
    options
        .iter()
        .find(|o| o.kind == "allow_once")
        .or_else(|| options.iter().find(|o| o.kind.starts_with("allow")))
        .map(|o| o.option_id.clone())
}

// ---------------------------------------------------------------------------
// Agent Client Protocol (ACP) Stdio Subprocess Worker
// ---------------------------------------------------------------------------

struct AcpProcess {
    child: Child,
    stdin: BufWriter<std::process::ChildStdin>,
    msg_rx: Receiver<std::result::Result<Value, String>>,
    next_id: u64,
    session_id: Option<String>,
}

impl Drop for AcpProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl AcpProcess {
    fn start(command: &str, args: &[String], cwd: &Path) -> Result<Self> {
        let mut child = Command::new(command)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Cannot launch ACP agent '{command}': {e}"))?;
        let stdin = BufWriter::new(child.stdin.take().ok_or("Missing ACP stdin.")?);
        let stdout = child.stdout.take().ok_or("Missing ACP stdout.")?;
        let stderr = child.stderr.take();

        let (msg_tx, msg_rx) = mpsc::channel();
        let err_tx = msg_tx.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                            if msg_tx.send(Ok(val)).is_err() {
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = err_tx.send(Err(format!("ACP stdout error: {e}")));
                        break;
                    }
                }
            }
            if let Some(err_stream) = stderr {
                let mut err_buf = String::new();
                let mut r = BufReader::new(err_stream);
                let _ = std::io::Read::read_to_string(&mut r, &mut err_buf);
                let trimmed = err_buf.trim();
                if !trimmed.is_empty() {
                    let preview: String = trimmed.chars().take(400).collect();
                    let _ = err_tx.send(Err(format!("ACP agent exited: {preview}")));
                } else {
                    let _ = err_tx.send(Err("ACP agent closed stdout.".into()));
                }
            }
        });

        Ok(Self { child, stdin, msg_rx, next_id: 1, session_id: None })
    }

    fn send_json(&mut self, value: &Value) -> Result<()> {
        let line = value.to_string();
        writeln!(self.stdin, "{line}")
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("Failed writing to ACP agent: {e}"))
    }

    fn call(
        &mut self,
        method: &str,
        params: Value,
        event_tx: &Sender<AcpEvent>,
        ctx: &egui::Context,
    ) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?;

        loop {
            let msg = self
                .msg_rx
                .recv_timeout(Duration::from_secs(180))
                .map_err(|_| format!("Timed out waiting for ACP response to {method}."))??;

            // Match response for our request ID
            if msg.get("id").and_then(Value::as_u64) == Some(id) && msg.get("method").is_none() {
                if let Some(err) = msg.get("error") {
                    let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
                    let message = err.get("message").and_then(Value::as_str).unwrap_or("ACP error");
                    return Err(format!("ACP {method} failed ({code}): {message}"));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }

            // Handle agent -> client request (such as session/request_permission)
            if let (Some(req_id), Some(req_method)) = (msg.get("id").cloned(), msg.get("method").and_then(Value::as_str)) {
                let req_params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                let result = self.handle_agent_request(req_method, &req_params, event_tx, ctx);
                let reply = match result {
                    Ok(res) => json!({ "jsonrpc": "2.0", "id": req_id, "result": res }),
                    Err(err_msg) => json!({ "jsonrpc": "2.0", "id": req_id, "error": { "code": -32601, "message": err_msg } }),
                };
                self.send_json(&reply)?;
                continue;
            }

            // Handle streaming notification (session/update)
            if msg.get("method").and_then(Value::as_str) == Some("session/update") {
                if let Some(update) = msg.get("params").and_then(|p| p.get("update")) {
                    handle_acp_update(update, event_tx, ctx);
                }
            }
        }
    }

    fn handle_agent_request(
        &self,
        method: &str,
        params: &Value,
        event_tx: &Sender<AcpEvent>,
        ctx: &egui::Context,
    ) -> Result<Value> {
        if method == "session/request_permission" {
            let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
            let title = tool_call
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Tool call")
                .to_owned();
            let tool_name = tool_call
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let options: Vec<AcpPermissionOption> = params
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|o| {
                            Some(AcpPermissionOption {
                                option_id: o.get("optionId")?.as_str()?.to_owned(),
                                name: o.get("name")?.as_str()?.to_owned(),
                                kind: o.get("kind").and_then(Value::as_str).unwrap_or("allow_once").to_owned(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

            let (reply_tx, reply_rx) = mpsc::channel();
            let _ = event_tx.send(AcpEvent::Permission(AcpPermissionRequest {
                title,
                tool_name,
                options,
                reply: reply_tx,
            }));
            ctx.request_repaint();

            return match reply_rx.recv_timeout(Duration::from_secs(300)) {
                Ok(Some(option_id)) => Ok(json!({
                    "outcome": { "outcome": "selected", "optionId": option_id }
                })),
                _ => Ok(json!({ "outcome": { "outcome": "cancelled" } })),
            };
        }
        Err(format!("Unsupported ACP client method: {method}"))
    }
}

fn handle_acp_update(update: &Value, event_tx: &Sender<AcpEvent>, ctx: &egui::Context) {
    match update.get("sessionUpdate").and_then(Value::as_str) {
        Some("agent_message_chunk") => {
            if let Some(text) = update
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
            {
                let _ = event_tx.send(AcpEvent::Chunk(text.to_owned()));
                ctx.request_repaint();
            }
        }
        Some("tool_call") => {
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned();
            let _ = event_tx.send(AcpEvent::ToolCall {
                name: title,
                summary: "running".into(),
                is_error: false,
            });
            ctx.request_repaint();
        }
        Some("tool_call_update") => {
            let status = update.get("status").and_then(Value::as_str).unwrap_or("");
            if matches!(status, "completed" | "failed") {
                let title = update
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let _ = event_tx.send(AcpEvent::ToolCall {
                    name: title,
                    summary: status.into(),
                    is_error: status == "failed",
                });
                ctx.request_repaint();
            }
        }
        _ => {}
    }
}

fn build_acp_prompt_blocks(text: &str, attachments: &[FileAttachment]) -> Vec<Value> {
    let mut blocks = vec![json!({ "type": "text", "text": text })];
    for att in attachments {
        match &att.kind {
            AttachmentKind::Image { mime, base64 } => {
                blocks.push(json!({
                    "type": "image",
                    "data": base64,
                    "mimeType": mime
                }));
            }
            AttachmentKind::Pdf { extracted_text, .. } => {
                if let Some(extracted) = extracted_text {
                    blocks.push(json!({
                        "type": "text",
                        "text": format!("Attached PDF '{}' (extracted text):\n{extracted}", att.name)
                    }));
                } else {
                    blocks.push(json!({
                        "type": "text",
                        "text": format!("Attached PDF '{}' (binary PDF; install pdftotext for inline text extraction).", att.name)
                    }));
                }
            }
            AttachmentKind::Text { content } => {
                blocks.push(json!({
                    "type": "text",
                    "text": format!("Attached file '{}':\n```\n{content}\n```", att.name)
                }));
            }
        }
    }
    blocks
}

fn acp_worker_loop(
    command: String,
    args: Vec<String>,
    cwd: PathBuf,
    bridge_addr: String,
    cmd_rx: Receiver<AcpCommand>,
    event_tx: Sender<AcpEvent>,
    ctx: egui::Context,
) {
    let mut proc_opt: Option<AcpProcess> = None;

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            AcpCommand::Shutdown => break,
            AcpCommand::Cancel => {
                if let Some(proc) = proc_opt.as_mut() {
                    if let Some(sid) = &proc.session_id {
                        let _ = proc.send_json(&json!({
                            "jsonrpc": "2.0",
                            "method": "session/cancel",
                            "params": { "sessionId": sid }
                        }));
                    }
                }
            }
            AcpCommand::Prompt { text, attachments } => {
                if proc_opt.is_none() {
                    match AcpProcess::start(&command, &args, &cwd) {
                        Ok(mut proc) => {
                            let init_res = proc.call(
                                "initialize",
                                json!({
                                    "protocolVersion": 1,
                                    "clientCapabilities": {
                                        "fs": { "readTextFile": false, "writeTextFile": false },
                                        "terminal": false
                                    },
                                    "clientInfo": {
                                        "name": "darah-eda",
                                        "title": "Darah EDA",
                                        "version": env!("CARGO_PKG_VERSION")
                                    }
                                }),
                                &event_tx,
                                &ctx,
                            );
                            let init_val = match init_res {
                                Ok(v) => v,
                                Err(e) => {
                                    let _ = event_tx.send(AcpEvent::Error(e));
                                    ctx.request_repaint();
                                    continue;
                                }
                            };

                            let mcp_servers = json!([{
                                "name": "darah-eda",
                                "command": mcp::executable_path(),
                                "args": ["mcp", "--connect", bridge_addr]
                            }]);
                            let session_params = json!({
                                "cwd": cwd.display().to_string(),
                                "mcpServers": mcp_servers
                            });
                            let mut session_res = proc.call("session/new", session_params.clone(), &event_tx, &ctx);
                            if let Err(ref err) = session_res {
                                if err.contains("-32000") || err.to_lowercase().contains("auth") {
                                    if let Some(method_id) = init_val
                                        .get("authMethods")
                                        .and_then(Value::as_array)
                                        .and_then(|arr| arr.first())
                                        .and_then(|m| m.get("id"))
                                        .and_then(Value::as_str)
                                    {
                                        if proc.call("authenticate", json!({ "methodId": method_id }), &event_tx, &ctx).is_ok() {
                                            session_res = proc.call("session/new", session_params, &event_tx, &ctx);
                                        }
                                    }
                                }
                            }
                            match session_res {
                                Ok(res) => {
                                    let Some(sid) = res.get("sessionId").and_then(Value::as_str) else {
                                        let _ = event_tx.send(AcpEvent::Error("ACP session/new returned no sessionId.".into()));
                                        ctx.request_repaint();
                                        continue;
                                    };
                                    proc.session_id = Some(sid.to_owned());
                                    proc_opt = Some(proc);
                                }
                                Err(e) => {
                                    let _ = event_tx.send(AcpEvent::Error(e));
                                    ctx.request_repaint();
                                    continue;
                                }
                            }
                        }
                        Err(e) => {
                            let _ = event_tx.send(AcpEvent::Error(e));
                            ctx.request_repaint();
                            continue;
                        }
                    }
                }

                let Some(proc) = proc_opt.as_mut() else { continue; };
                let sid = proc.session_id.clone().unwrap_or_default();
                let blocks = build_acp_prompt_blocks(&text, &attachments);
                match proc.call(
                    "session/prompt",
                    json!({ "sessionId": sid, "prompt": blocks }),
                    &event_tx,
                    &ctx,
                ) {
                    Ok(_) => {
                        let _ = event_tx.send(AcpEvent::TurnDone);
                    }
                    Err(e) => {
                        proc_opt = None;
                        let _ = event_tx.send(AcpEvent::Error(e));
                    }
                }
                ctx.request_repaint();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Provider HTTP Transport (curl -K - + temp JSON body, zero new crates)
// ---------------------------------------------------------------------------

fn build_openai_payload(model: &str, history: &[HistoryMessage]) -> Value {
    let mut messages = vec![json!({ "role": "system", "content": SYSTEM_PROMPT })];
    for msg in history {
        match msg {
            HistoryMessage::User { text, attachments } => {
                if attachments.is_empty() {
                    messages.push(json!({ "role": "user", "content": text }));
                } else {
                    let mut parts = vec![json!({ "type": "text", "text": text })];
                    for att in attachments {
                        match &att.kind {
                            AttachmentKind::Image { mime, base64 } => {
                                parts.push(json!({
                                    "type": "image_url",
                                    "image_url": { "url": format!("data:{mime};base64,{base64}") }
                                }));
                            }
                            AttachmentKind::Pdf { base64, extracted_text } => {
                                if let Some(extracted) = extracted_text {
                                    parts.push(json!({
                                        "type": "text",
                                        "text": format!("Attached PDF '{}' (extracted text):\n{extracted}", att.name)
                                    }));
                                } else {
                                    parts.push(json!({
                                        "type": "file",
                                        "file": {
                                            "filename": att.name,
                                            "file_data": format!("data:application/pdf;base64,{base64}")
                                        }
                                    }));
                                }
                            }
                            AttachmentKind::Text { content } => {
                                parts.push(json!({
                                    "type": "text",
                                    "text": format!("Attached file '{}':\n```\n{content}\n```", att.name)
                                }));
                            }
                        }
                    }
                    messages.push(json!({ "role": "user", "content": parts }));
                }
            }
            HistoryMessage::Assistant { text, tool_calls } => {
                if tool_calls.is_empty() {
                    messages.push(json!({ "role": "assistant", "content": text }));
                } else {
                    let calls: Vec<Value> = tool_calls
                        .iter()
                        .map(|c| {
                            json!({
                                "id": c.id,
                                "type": "function",
                                "function": {
                                    "name": c.name,
                                    "arguments": c.arguments.to_string()
                                }
                            })
                        })
                        .collect();
                    messages.push(json!({
                        "role": "assistant",
                        "content": if text.is_empty() { Value::Null } else { Value::String(text.clone()) },
                        "tool_calls": calls
                    }));
                }
            }
            HistoryMessage::ToolResult { call_id, content, .. } => {
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": content
                }));
            }
        }
    }

    let tools: Vec<Value> = mcp::in_app_tool_definitions()
        .into_iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool["name"],
                    "description": tool["description"],
                    "parameters": tool["inputSchema"]
                }
            })
        })
        .collect();

    json!({
        "model": model,
        "messages": messages,
        "tools": tools,
        "tool_choice": "auto"
    })
}

fn parse_openai_response(body: &Value) -> Result<LlmTurn> {
    if let Some(err) = body.get("error") {
        let msg = err.get("message").and_then(Value::as_str).unwrap_or("API error");
        return Err(msg.to_owned());
    }
    let message = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("message"))
        .ok_or("Missing choices[0].message in OpenAI-compatible response.")?;

    let text = message
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut tool_calls = Vec::new();
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (idx, call) in calls.iter().enumerate() {
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("call_{idx}"));
            let func = call.get("function").ok_or("Tool call missing function object.")?;
            let name = func
                .get("name")
                .and_then(Value::as_str)
                .ok_or("Tool call missing function name.")?
                .to_owned();
            let arguments = match func.get("arguments") {
                Some(Value::String(raw)) => serde_json::from_str(raw).unwrap_or_else(|_| json!({})),
                Some(v @ Value::Object(_)) => v.clone(),
                _ => json!({}),
            };
            tool_calls.push(PendingToolCall { id, name, arguments });
        }
    }
    Ok(LlmTurn { text, tool_calls })
}

fn build_anthropic_payload(model: &str, history: &[HistoryMessage]) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    for msg in history {
        match msg {
            HistoryMessage::User { text, attachments } => {
                if attachments.is_empty() {
                    messages.push(json!({ "role": "user", "content": text }));
                } else {
                    let mut blocks = vec![json!({ "type": "text", "text": text })];
                    for att in attachments {
                        match &att.kind {
                            AttachmentKind::Image { mime, base64 } => {
                                blocks.push(json!({
                                    "type": "image",
                                    "source": {
                                        "type": "base64",
                                        "media_type": mime,
                                        "data": base64
                                    }
                                }));
                            }
                            AttachmentKind::Pdf { base64, .. } => {
                                blocks.push(json!({
                                    "type": "document",
                                    "source": {
                                        "type": "base64",
                                        "media_type": "application/pdf",
                                        "data": base64
                                    }
                                }));
                            }
                            AttachmentKind::Text { content } => {
                                blocks.push(json!({
                                    "type": "text",
                                    "text": format!("Attached file '{}':\n```\n{content}\n```", att.name)
                                }));
                            }
                        }
                    }
                    messages.push(json!({ "role": "user", "content": blocks }));
                }
            }
            HistoryMessage::Assistant { text, tool_calls } => {
                let mut blocks = Vec::new();
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
                for c in tool_calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": c.id,
                        "name": c.name,
                        "input": c.arguments
                    }));
                }
                messages.push(json!({ "role": "assistant", "content": blocks }));
            }
            HistoryMessage::ToolResult { call_id, content, is_error, .. } => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "content": content,
                    "is_error": is_error
                });
                // Group consecutive tool_result blocks into a single user message as Anthropic requires.
                if let Some(last) = messages.last_mut() {
                    if last.get("role").and_then(Value::as_str) == Some("user") {
                        if let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut) {
                            arr.push(block);
                            continue;
                        }
                    }
                }
                messages.push(json!({ "role": "user", "content": [block] }));
            }
        }
    }

    let tools: Vec<Value> = mcp::in_app_tool_definitions()
        .into_iter()
        .map(|tool| {
            json!({
                "name": tool["name"],
                "description": tool["description"],
                "input_schema": tool["inputSchema"]
            })
        })
        .collect();

    json!({
        "model": model,
        "max_tokens": 4096,
        "system": SYSTEM_PROMPT,
        "messages": messages,
        "tools": tools
    })
}

fn parse_anthropic_response(body: &Value) -> Result<LlmTurn> {
    if body.get("type").and_then(Value::as_str) == Some("error") {
        let msg = body
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("Anthropic API error");
        return Err(msg.to_owned());
    }
    let blocks = body
        .get("content")
        .and_then(Value::as_array)
        .ok_or("Missing content array in Anthropic response.")?;
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    text_parts.push(t);
                }
            }
            Some("tool_use") => {
                let id = block.get("id").and_then(Value::as_str).ok_or("tool_use missing id.")?.to_owned();
                let name = block.get("name").and_then(Value::as_str).ok_or("tool_use missing name.")?.to_owned();
                let arguments = block.get("input").cloned().unwrap_or_else(|| json!({}));
                tool_calls.push(PendingToolCall { id, name, arguments });
            }
            _ => {}
        }
    }
    Ok(LlmTurn { text: text_parts.join("\n"), tool_calls })
}

fn escape_curl_value(value: &str) -> Result<String> {
    if value.contains('\n') || value.contains('\r') {
        return Err("Endpoint URL and API key cannot contain newlines.".into());
    }
    Ok(value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn execute_llm_turn(profile: &AgentProfile, history: &[HistoryMessage]) -> Result<LlmTurn> {
    let endpoint = profile.endpoint.trim();
    if !(endpoint.starts_with("https://") || endpoint.starts_with("http://")) {
        return Err("Agent endpoint URL must start with https:// or http://.".into());
    }
    let api_key = profile.resolve_api_key()?;
    let payload = match profile.provider {
        Provider::OpenAiCompatible => build_openai_payload(&profile.model, history),
        Provider::Anthropic => build_anthropic_payload(&profile.model, history),
        Provider::Acp => return Err("ACP agents use stdio subprocesses, not HTTP.".into()),
    };

    let mut body_file = tempfile::NamedTempFile::new()
        .map_err(|e| format!("Cannot create temporary request file: {e}"))?;
    let body_bytes = serde_json::to_vec(&payload)
        .map_err(|e| format!("Cannot serialize request JSON: {e}"))?;
    body_file
        .write_all(&body_bytes)
        .map_err(|e| format!("Cannot write temporary request file: {e}"))?;
    body_file
        .flush()
        .map_err(|e| format!("Cannot flush temporary request file: {e}"))?;

    let mut curl_cfg = String::new();
    curl_cfg.push_str(&format!("url = \"{}\"\n", escape_curl_value(endpoint)?));
    curl_cfg.push_str("request = \"POST\"\n");
    curl_cfg.push_str("header = \"Content-Type: application/json\"\n");
    match profile.provider {
        Provider::OpenAiCompatible => {
            if let Some(key) = api_key {
                curl_cfg.push_str(&format!("header = \"Authorization: Bearer {}\"\n", escape_curl_value(&key)?));
            }
        }
        Provider::Anthropic => {
            curl_cfg.push_str("header = \"anthropic-version: 2023-06-01\"\n");
            if let Some(key) = api_key {
                curl_cfg.push_str(&format!("header = \"x-api-key: {}\"\n", escape_curl_value(&key)?));
            }
        }
        Provider::Acp => return Err("ACP agents use stdio subprocesses, not HTTP.".into()),
    }

    let mut child = Command::new("curl")
        .args(["-sS", "--max-time", "120", "-K", "-", "--data-binary"])
        .arg(format!("@{}", body_file.path().display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Cannot run curl (ensure curl is installed): {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(curl_cfg.as_bytes())
            .map_err(|e| format!("Cannot pass config to curl: {e}"))?;
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("HTTP request failed: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("HTTP request failed: {}", stderr.trim()));
    }

    let response_json: Value = serde_json::from_slice(&output.stdout).map_err(|e| {
        let snippet = String::from_utf8_lossy(&output.stdout);
        let preview: String = snippet.chars().take(200).collect();
        format!("Invalid JSON from agent endpoint ({e}): {preview}")
    })?;

    match profile.provider {
        Provider::OpenAiCompatible => parse_openai_response(&response_json),
        Provider::Anthropic => parse_anthropic_response(&response_json),
        Provider::Acp => Err("ACP agents use stdio subprocesses, not HTTP.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_policies_gate_reads_edits_and_deletes() {
        assert!(!ApprovalPolicy::Ask.requires_approval("get_project_summary"));
        assert!(ApprovalPolicy::Ask.requires_approval("add_block"));
        assert!(ApprovalPolicy::Ask.requires_approval("remove_blocks"));

        assert!(!ApprovalPolicy::Edits.requires_approval("get_project_summary"));
        assert!(!ApprovalPolicy::Edits.requires_approval("add_block"));
        assert!(ApprovalPolicy::Edits.requires_approval("remove_blocks"));

        assert!(!ApprovalPolicy::All.requires_approval("remove_blocks"));
    }

    #[test]
    fn parses_openai_and_anthropic_tool_call_responses() -> Result<()> {
        let openai = json!({
            "choices": [{
                "message": {
                    "content": "Checking design review.",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "run_design_review", "arguments": "{\"status_filter\":\"fail\"}" }
                    }]
                }
            }]
        });
        let turn = parse_openai_response(&openai)?;
        assert_eq!(turn.text, "Checking design review.");
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].name, "run_design_review");
        assert_eq!(turn.tool_calls[0].arguments["status_filter"], "fail");

        let anthropic = json!({
            "content": [
                { "type": "text", "text": "Adding 3.3V buck." },
                { "type": "tool_use", "id": "tu_1", "name": "add_power_converter", "input": { "name": "3V3 Buck", "topology": "buck" } }
            ]
        });
        let turn = parse_anthropic_response(&anthropic)?;
        assert_eq!(turn.text, "Adding 3.3V buck.");
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].name, "add_power_converter");
        assert_eq!(turn.tool_calls[0].arguments["topology"], "buck");
        Ok(())
    }

    #[test]
    fn live_jsonrpc_mutates_in_memory_project_and_validates() {
        let mut project = Project::new();
        let req = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "add_block",
                "arguments": { "name": "MCU", "role": "processing", "template": true }
            }
        });
        let (reply, mutated) = mcp::handle_live_jsonrpc_line(&mut project, "unsaved", &req.to_string());
        assert!(mutated);
        assert_eq!(project.blocks.len(), 1);
        assert_eq!(project.blocks[0].name, "MCU");
        let parsed: Value = serde_json::from_str(&reply.expect("reply")).unwrap();
        assert_eq!(parsed["id"], 7);
        assert_eq!(parsed["result"]["isError"], Value::Null);
    }

    #[test]
    fn base64_and_multimodal_attachments_serialize_for_both_providers() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"Darah"), "RGFyYWg=");

        let history = vec![HistoryMessage::User {
            text: "Inspect this pinout".into(),
            attachments: vec![
                FileAttachment {
                    name: "pinout.png".into(),
                    kind: AttachmentKind::Image { mime: "image/png".into(), base64: "AAAA".into() },
                },
                FileAttachment {
                    name: "spec.pdf".into(),
                    kind: AttachmentKind::Pdf { base64: "JVBERg==".into(), extracted_text: None },
                },
            ],
        }];

        let openai = build_openai_payload("gemini-2.5-flash", &history);
        let parts = openai["messages"][1]["content"].as_array().expect("multimodal array");
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[2]["type"], "file");

        let anthropic = build_anthropic_payload("claude-sonnet-4-20250514", &history);
        let blocks = anthropic["messages"][0]["content"].as_array().expect("anthropic blocks");
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[2]["type"], "document");

        let acp_blocks = build_acp_prompt_blocks(
            "Check this board",
            &[FileAttachment {
                name: "pinout.png".into(),
                kind: AttachmentKind::Image { mime: "image/png".into(), base64: "AAAA".into() },
            }],
        );
        assert_eq!(acp_blocks.len(), 2);
        assert_eq!(acp_blocks[1]["type"], "image");
        assert_eq!(acp_blocks[1]["mimeType"], "image/png");
    }

    #[test]
    fn acp_permission_option_prefers_allow_once() {
        let opts = vec![
            AcpPermissionOption { option_id: "rej".into(), name: "Reject".into(), kind: "reject_once".into() },
            AcpPermissionOption { option_id: "all".into(), name: "Always".into(), kind: "allow_always".into() },
            AcpPermissionOption { option_id: "once".into(), name: "Allow".into(), kind: "allow_once".into() },
        ];
        assert_eq!(pick_allow_option(&opts).as_deref(), Some("once"));
    }
}

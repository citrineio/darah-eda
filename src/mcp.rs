use crate::{
    diagram,
    electrical::{AcReference, Polarity, PowerKind},
    model::{Block, BlockPosition, BlockSize, Goal, Port, PortKind, Project, Result, Role},
    power::{Conversion, Kind as ConversionKind},
    power_report,
    review::{self, Finding, Status, Subject},
    spec::{Data as SpecData, Entry as SpecEntry, Rule as SpecRule, Target as SpecTarget},
    storage::{self, SavedFile},
};
use serde_json::{json, Map, Value};
use std::{
    ffi::OsString,
    fs,
    io::{self, BufRead, Write},
    net::TcpStream,
    path::{Path, PathBuf},
};

const SERVER_NAME: &str = "darah-eda";
const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];

const SERVER_INSTRUCTIONS: &str = "Darah EDA MCP server for inspecting, editing, validating, and reviewing .darah.toml system-architecture projects. Follow professional schematic symbol conventions (IEEE/ANSI 315-1975): populate block Part & BoM metadata (designator like U1/J1, value, up-to-date manufacturer, exact orderable MPN with packaging suffix, footprint, alt second-source, supplier PN); keep signal flow left-to-right (Main Inputs above Secondary Inputs [pull-up -> direct/NC -> pull-down] on left; Main Outputs above Secondary Outputs on right), power flow top-to-bottom grouped by rail, single-sided layout for special-purpose connectors (Main Signals -> Secondary Signals -> Power -> GND with Shield before signal GND), and split >80-pin ICs into functional subsystem units (Power, GND, DRAM, Non-volatile/SDMMC/QSPI, Comms, GPIO, Setup/Config). Call arrange_block_ports after adding or updating ports. Voltage fields accept Volts (min_v/max_v/nominal_v) or microvolts; current fields accept milliamps (current_ma) or microamps.";

pub struct McpServer {
    active_path: Option<PathBuf>,
}

impl McpServer {
    pub fn new(default_project: Option<PathBuf>) -> Self {
        let active_path = default_project.or_else(|| {
            std::env::var_os("DARAH_PROJECT")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });
        Self { active_path }
    }

    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let request: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(err) => {
                return Some(error_response(Value::Null, -32700, format!("Parse error: {err}")).to_string());
            }
        };
        let response = self.handle_request(&request)?;
        Some(response.to_string())
    }

    pub fn handle_request(&mut self, request: &Value) -> Option<Value> {
        let id = request.get("id").cloned();
        let method = match request.get("method").and_then(Value::as_str) {
            Some(method) => method,
            None => {
                return id.map(|id| error_response(id, -32600, "Invalid Request: missing method".into()));
            }
        };
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));

        // JSON-RPC notifications have no id and must not produce a response.
        let Some(id) = id else {
            return None;
        };

        let result = match method {
            "initialize" => Ok(self.handle_initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" => Ok(self.handle_tool_call(&params)),
            "resources/list" => Ok(json!({ "resources": resource_definitions() })),
            "resources/read" => self.handle_resource_read(&params),
            _ => {
                return Some(error_response(id, -32601, format!("Method not found: {method}")));
            }
        };

        Some(match result {
            Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
            Err(message) => error_response(id, -32602, message),
        })
    }

    fn handle_initialize(&self, params: &Value) -> Value {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_PROTOCOL_VERSION);
        let protocol = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
            requested
        } else {
            DEFAULT_PROTOCOL_VERSION
        };
        json!({
            "protocolVersion": protocol,
            "capabilities": {
                "tools": { "listChanged": false },
                "resources": { "listChanged": false }
            },
            "serverInfo": {
                "name": SERVER_NAME,
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": SERVER_INSTRUCTIONS
        })
    }

    fn handle_resource_read(&self, params: &Value) -> Result<Value> {
        let uri = req_str(params, "uri")?;
        let path = self.resolve_path(params)?;
        let (project, _) = SavedFile::open(&path)?;
        let (mime, text) = match uri {
            "darah://project/summary" => (
                "application/json",
                serde_json::to_string_pretty(&project_summary_json(&project, &path))
                    .map_err(|e| format!("Cannot serialize summary: {e}"))?,
            ),
            "darah://project/review" => {
                let findings = review::evaluate(&project, None);
                ("text/markdown", review::markdown_for_scope(&project, None, &findings, None)?)
            }
            "darah://project/toml" => ("application/toml", storage::encode(&project)?),
            _ => return Err(format!("Unknown resource URI: {uri}")),
        };
        Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": mime,
                "text": text
            }]
        }))
    }

    fn handle_tool_call(&mut self, params: &Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return tool_error("Missing tool name.");
        };
        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        match self.dispatch_tool(name, &args) {
            Ok(payload) => tool_ok(payload),
            Err(err) => tool_error(&err),
        }
    }

    fn dispatch_tool(&mut self, name: &str, args: &Value) -> Result<Value> {
        match name {
            "open_project" => self.tool_open_project(args),
            "create_project" => self.tool_create_project(args),
            "get_project_summary" => self.tool_get_project_summary(args),
            "update_project_metadata" => self.tool_update_project_metadata(args),
            "add_block" => self.tool_add_block(args),
            "update_block" => self.tool_update_block(args),
            "remove_blocks" => self.tool_remove_blocks(args),
            "arrange_block_ports" => {
                let block_id = req_u32(args, "block_id")?;
                let (path, _project, ()) = self.mutate_project(args, |project| project.arrange_block_ports(block_id))?;
                Ok(json!({ "path": path.display().to_string(), "arranged_block_id": block_id }))
            },
            "add_power_converter" => self.tool_add_power_converter(args),
            "add_or_update_port" => self.tool_add_or_update_port(args),
            "remove_port" => self.tool_remove_port(args),
            "connect_ports" => self.tool_connect_ports(args),
            "disconnect_binding" => self.tool_disconnect_binding(args),
            "set_conversion" => self.tool_set_conversion(args),
            "add_mode" => self.tool_add_mode(args),
            "set_mode_current" => self.tool_set_mode_current(args),
            "remove_mode" => self.tool_remove_mode(args),
            "add_subsystem" => self.tool_add_subsystem(args),
            "remove_subsystem" => self.tool_remove_subsystem(args),
            "add_or_update_goal" => self.tool_add_or_update_goal(args),
            "add_or_update_spec_requirement" => self.tool_add_or_update_spec_requirement(args),
            "remove_spec_entry" => self.tool_remove_spec_entry(args),
            "run_design_review" => self.tool_run_design_review(args),
            "get_power_report" => self.tool_get_power_report(args),
            "validate_project" => self.tool_validate_project(args),
            _ => Err(format!("Unknown tool: {name}")),
        }
    }

    fn resolve_path(&self, args: &Value) -> Result<PathBuf> {
        if let Some(raw) = opt_str(args, "path") {
            return Ok(PathBuf::from(raw));
        }
        self.active_path
            .clone()
            .ok_or_else(|| "No active project file. Pass 'path' or call open_project / create_project first.".into())
    }

    fn mutate_project<T>(
        &mut self,
        args: &Value,
        edit: impl FnOnce(&mut Project) -> Result<T>,
    ) -> Result<(PathBuf, Project, T)> {
        let path = self.resolve_path(args)?;
        let (original, _) = SavedFile::open(&path)?;
        let mut next = original.clone();
        let outcome = edit(&mut next)?;
        if next.blocks != original.blocks || next.ports != original.ports {
            diagram::reanchor_routes(&mut next);
        }
        next.sync_protection_rails();
        next.validate()?;
        storage::save_overwrite(&path, &next)?;
        self.active_path = Some(path.clone());
        Ok((path, next, outcome))
    }

    fn tool_open_project(&mut self, args: &Value) -> Result<Value> {
        let path = PathBuf::from(req_str(args, "path")?);
        let (project, saved) = SavedFile::open(&path)?;
        self.active_path = Some(saved.path.clone());
        let counts = review_counts(&review::evaluate(&project, None));
        Ok(json!({
            "path": saved.path.display().to_string(),
            "title": project.title,
            "purpose": project.purpose,
            "condition": project.condition,
            "blocks": project.blocks.len(),
            "ports": project.ports.len(),
            "bindings": project.bindings.len(),
            "modes": project.modes.len(),
            "goals": project.goals.len(),
            "spec_entries": project.spec.len(),
            "review_counts": counts
        }))
    }

    fn tool_create_project(&mut self, args: &Value) -> Result<Value> {
        let path = PathBuf::from(req_str(args, "path")?);
        let template = opt_str(args, "template").unwrap_or("blank");
        let overwrite = opt_bool(args, "overwrite").unwrap_or(false);
        let mut project = match template {
            "blank" => Project::new(),
            "monitor" => Project::monitor()?,
            "modes_demo" => Project::modes_demo()?,
            "power_example" => crate::power::example(false)?,
            "pmic_example" => crate::power::example(true)?,
            "spec_example" => crate::spec::monitor_example()?,
            other => return Err(format!("Unknown template '{other}'. Expected one of: blank, monitor, modes_demo, power_example, pmic_example, spec_example.")),
        };
        if let Some(title) = opt_str(args, "title") {
            project.title = title.to_owned();
        } else if project.title == crate::model::UNTITLED_PROJECT {
            if let Some(name) = storage::project_name(&path) {
                project.title = name.to_owned();
            }
        }
        if let Some(purpose) = opt_str(args, "purpose") {
            project.purpose = purpose.to_owned();
        }
        if let Some(condition) = opt_str(args, "condition") {
            project.condition = condition.to_owned();
        }
        project.sync_protection_rails();
        project.validate()?;
        if overwrite {
            storage::save_overwrite(&path, &project)?;
        } else {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
            }
            SavedFile::create(path.clone(), &project)?;
        }
        let canonical = path.canonicalize().unwrap_or(path);
        self.active_path = Some(canonical.clone());
        Ok(json!({
            "path": canonical.display().to_string(),
            "title": project.title,
            "template": template,
            "blocks": project.blocks.len(),
            "ports": project.ports.len(),
            "bindings": project.bindings.len()
        }))
    }

    fn tool_get_project_summary(&mut self, args: &Value) -> Result<Value> {
        let path = self.resolve_path(args)?;
        let (project, saved) = SavedFile::open(&path)?;
        self.active_path = Some(saved.path.clone());
        Ok(project_summary_json(&project, &saved.path))
    }

    fn tool_update_project_metadata(&mut self, args: &Value) -> Result<Value> {
        let title = opt_str(args, "title").map(str::to_owned);
        let purpose = opt_str(args, "purpose").map(str::to_owned);
        let condition = opt_str(args, "condition").map(str::to_owned);
        let (path, project, ()) = self.mutate_project(args, |project| {
            if let Some(t) = title { project.title = t; }
            if let Some(p) = purpose { project.purpose = p; }
            if let Some(c) = condition { project.condition = c; }
            Ok(())
        })?;
        Ok(json!({
            "path": path.display().to_string(),
            "title": project.title,
            "purpose": project.purpose,
            "condition": project.condition
        }))
    }

    fn tool_add_block(&mut self, args: &Value) -> Result<Value> {
        let name = req_str(args, "name")?.to_owned();
        let role = parse_role(opt_str(args, "role").unwrap_or("custom"))?;
        let purpose = opt_str(args, "purpose").unwrap_or("").to_owned();
        let template = opt_bool(args, "template").unwrap_or(false);
        let position = parse_position_opt(args)?;
        let size = parse_size_opt(args)?;
        let subsystem = opt_u32(args, "subsystem_id")?;

        let (path, project, block_id) = self.mutate_project(args, |project| {
            let id = project.add_block(role, name, template)?;
            let mut block = project.block(id).cloned().ok_or("Created block missing.")?;
            if !purpose.is_empty() { block.purpose = purpose; }
            apply_part_args(&mut block.part, args);
            project.set_block(block)?;
            if let Some(pos) = position {
                project.position_block(id, Some(pos))?;
            }
            if let Some(sz) = size {
                project.resize_block(id, position, Some(sz))?;
            }
            if let Some(sub) = subsystem {
                project.assign_subsystem(id, Some(sub))?;
            }
            Ok(id)
        })?;
        let created_ports: Vec<Value> = project
            .block_ports(block_id)
            .map(port_json)
            .collect();
        Ok(json!({
            "path": path.display().to_string(),
            "block_id": block_id,
            "ports": created_ports,
            "review_counts": review_counts(&review::evaluate(&project, None))
        }))
    }

    fn tool_update_block(&mut self, args: &Value) -> Result<Value> {
        let block_id = req_u32(args, "block_id")?;
        let name = opt_str(args, "name").map(str::to_owned);
        let role = opt_str(args, "role").map(parse_role).transpose()?;
        let purpose = opt_str(args, "purpose").map(str::to_owned);
        let position = parse_position_opt(args)?;
        let size = parse_size_opt(args)?;
        let clear_subsystem = opt_bool(args, "clear_subsystem").unwrap_or(false);
        let subsystem = opt_u32(args, "subsystem_id")?;

        let (path, project, ()) = self.mutate_project(args, |project| {
            let mut block = project.block(block_id).cloned().ok_or("Block not found.")?;
            if let Some(n) = name { block.name = n; }
            if let Some(r) = role { block.role = r; }
            if let Some(p) = purpose { block.purpose = p; }
            apply_part_args(&mut block.part, args);
            project.set_block(block)?;
            if let Some(pos) = position {
                project.position_block(block_id, Some(pos))?;
            }
            if let Some(sz) = size {
                project.resize_block(block_id, position, Some(sz))?;
            }
            if clear_subsystem {
                project.assign_subsystem(block_id, None)?;
            } else if let Some(sub) = subsystem {
                project.assign_subsystem(block_id, Some(sub))?;
            }
            Ok(())
        })?;
        Ok(json!({
            "path": path.display().to_string(),
            "block": project.block(block_id).map(block_json),
            "review_counts": review_counts(&review::evaluate(&project, None))
        }))
    }

    fn tool_remove_blocks(&mut self, args: &Value) -> Result<Value> {
        let block_ids = req_u32_array(args, "block_ids")?;
        let (path, project, removed_links) = self.mutate_project(args, |project| {
            Ok(project.remove_blocks(&block_ids))
        })?;
        Ok(json!({
            "path": path.display().to_string(),
            "removed_block_ids": block_ids,
            "removed_bindings": removed_links,
            "review_counts": review_counts(&review::evaluate(&project, None))
        }))
    }

    fn tool_add_power_converter(&mut self, args: &Value) -> Result<Value> {
        let name = req_str(args, "name")?.to_owned();
        let topology = parse_conversion_kind(req_str(args, "topology")?)?;
        let position = parse_position_opt(args)?;
        let subsystem = opt_u32(args, "subsystem_id")?;
        let (path, project, block_id) = self.mutate_project(args, |project| {
            let id = project.add_power_converter(name, topology)?;
            if let Some(pos) = position {
                project.position_block(id, Some(pos))?;
            }
            if let Some(sub) = subsystem {
                project.assign_subsystem(id, Some(sub))?;
            }
            Ok(id)
        })?;
        let ports: Vec<Value> = project.block_ports(block_id).map(port_json).collect();
        Ok(json!({
            "path": path.display().to_string(),
            "block_id": block_id,
            "ports": ports,
            "review_counts": review_counts(&review::evaluate(&project, None))
        }))
    }

    fn tool_add_or_update_port(&mut self, args: &Value) -> Result<Value> {
        let port_id = opt_u32(args, "port_id")?.unwrap_or(0);
        let block_id = opt_u32(args, "block_id")?;
        let kind = opt_str(args, "kind").map(parse_port_kind).transpose()?;
        let name = opt_str(args, "name").map(str::to_owned);
        let required = opt_bool(args, "required");
        let signal = opt_str(args, "signal").map(str::to_owned);
        let pin = opt_str(args, "pin").map(str::to_owned);
        let rail_domain = opt_str(args, "rail_domain").map(str::to_owned);
        let power_net = opt_str(args, "power_net").map(str::to_owned);
        let independent_rail = opt_bool(args, "independent_rail");
        let note = opt_str(args, "note").map(str::to_owned);
        let min_uv = parse_voltage_uv(args, "min_uv", "min_v")?;
        let max_uv = parse_voltage_uv(args, "max_uv", "max_v")?;
        let nominal_uv = parse_voltage_uv(args, "nominal_uv", "nominal_v")?;
        let current_ua = parse_current_ua(args, "current_ua", "current_ma")?;
        let clear_current = opt_bool(args, "clear_current").unwrap_or(false);
        let power_kind = opt_str(args, "power_kind").map(parse_power_kind).transpose()?;
        let polarity = opt_str(args, "polarity").map(parse_polarity).transpose()?;
        let phases = opt_u32(args, "phases")?.map(|p| u8::try_from(p).map_err(|_| "Invalid phases value.".to_owned())).transpose()?;
        let ac_reference = opt_str(args, "ac_reference").map(parse_ac_reference).transpose()?;
        let freq_min_mhz = opt_u64(args, "frequency_min_millihz")?;
        let freq_max_mhz = opt_u64(args, "frequency_max_millihz")?;

        let (path, project, saved_id) = self.mutate_project(args, |project| {
            let mut port = if port_id != 0 {
                project.port(port_id).cloned().ok_or("Port not found.")?
            } else {
                let b_id = block_id.ok_or("block_id is required when creating a new port.")?;
                let k = kind.ok_or("kind is required when creating a new port (signal_in, signal_out, load, rail).")?;
                Port::new(b_id, k)
            };
            if let Some(k) = kind { port.kind = k; }
            if let Some(n) = name { port.name = n; }
            if let Some(r) = required { port.required = r; }
            if let Some(s) = signal { port.signal = s; }
            if let Some(p) = pin { port.pin = p; }
            if let Some(d) = rail_domain { port.rail_domain = d; }
            if let Some(n) = power_net { port.power_net = n; }
            if let Some(ind) = independent_rail { port.independent_rail = ind; }
            if let Some(n) = note { port.note = n; }
            if let Some(v) = min_uv { port.min_uv = Some(v); }
            if let Some(v) = max_uv { port.max_uv = Some(v); }
            if let Some(v) = nominal_uv { port.nominal_uv = Some(v); }
            if clear_current {
                port.current_ua = None;
            } else if let Some(c) = current_ua {
                port.current_ua = Some(c);
            }
            if let Some(pk) = power_kind { port.power.kind = pk; }
            if let Some(pol) = polarity { port.power.polarity = pol; }
            if let Some(ph) = phases { port.power.phases = ph; }
            if let Some(r) = ac_reference { port.power.reference = r; }
            if let Some(f) = freq_min_mhz { port.power.frequency_min_millihz = Some(f); }
            if let Some(f) = freq_max_mhz { port.power.frequency_max_millihz = Some(f); }
            project.set_port(port)
        })?;
        Ok(json!({
            "path": path.display().to_string(),
            "port": project.port(saved_id).map(port_json),
            "review_counts": review_counts(&review::evaluate(&project, None))
        }))
    }

    fn tool_remove_port(&mut self, args: &Value) -> Result<Value> {
        let port_id = req_u32(args, "port_id")?;
        let (path, project, ()) = self.mutate_project(args, |project| project.remove_port(port_id))?;
        Ok(json!({
            "path": path.display().to_string(),
            "removed_port_id": port_id,
            "review_counts": review_counts(&review::evaluate(&project, None))
        }))
    }

    fn tool_connect_ports(&mut self, args: &Value) -> Result<Value> {
        let source_id = req_u32(args, "source_port_id")?;
        let target_id = req_u32(args, "target_port_id")?;
        let (path, project, binding_id) = self.mutate_project(args, |project| project.connect(source_id, target_id))?;
        let findings = review::evaluate(&project, None);
        let binding_finding = findings
            .iter()
            .find(|f| f.subject == Subject::Binding(binding_id))
            .map(finding_json);
        Ok(json!({
            "path": path.display().to_string(),
            "binding_id": binding_id,
            "binding_check": binding_finding,
            "review_counts": review_counts(&findings)
        }))
    }

    fn tool_disconnect_binding(&mut self, args: &Value) -> Result<Value> {
        let binding_id = req_u32(args, "binding_id")?;
        let (path, project, ()) = self.mutate_project(args, |project| {
            if project.binding(binding_id).is_none() {
                return Err("Binding not found.".into());
            }
            project.unbind(binding_id);
            Ok(())
        })?;
        Ok(json!({
            "path": path.display().to_string(),
            "removed_binding_id": binding_id,
            "review_counts": review_counts(&review::evaluate(&project, None))
        }))
    }

    fn tool_set_conversion(&mut self, args: &Value) -> Result<Value> {
        let input_id = req_u32(args, "input_port_id")?;
        let output_id = req_u32(args, "output_port_id")?;
        let kind = parse_conversion_kind(req_str(args, "kind")?)?;
        let efficiency_bp = parse_bp_opt(args, "efficiency_bp", "efficiency_percent")?;
        let input_pf_bp = parse_bp_opt(args, "input_pf_bp", "input_pf_percent")?;
        let ground_ua = parse_current_ua(args, "ground_ua", "ground_ma")?;
        let dropout_uv = parse_voltage_uv(args, "dropout_uv", "dropout_v")?;

        let (path, project, ()) = self.mutate_project(args, |project| {
            let mut channel = Conversion::new(input_id, output_id, kind);
            channel.efficiency_bp = efficiency_bp;
            channel.input_pf_bp = input_pf_bp;
            channel.ground_ua = ground_ua;
            channel.dropout_uv = dropout_uv;
            project.set_conversion(channel)
        })?;
        Ok(json!({
            "path": path.display().to_string(),
            "conversion": project.conversion(output_id),
            "review_counts": review_counts(&review::evaluate(&project, None))
        }))
    }

    fn tool_add_mode(&mut self, args: &Value) -> Result<Value> {
        let name = req_str(args, "name")?.to_owned();
        let (path, project, mode_id) = self.mutate_project(args, |project| project.add_mode(name))?;
        Ok(json!({
            "path": path.display().to_string(),
            "mode_id": mode_id,
            "modes": project.modes.iter().map(|m| json!({ "id": m.id, "name": m.name })).collect::<Vec<_>>()
        }))
    }

    fn tool_set_mode_current(&mut self, args: &Value) -> Result<Value> {
        let mode_id = req_u32(args, "mode_id")?;
        let port_id = req_u32(args, "port_id")?;
        let clear = opt_bool(args, "clear_override").unwrap_or(false);
        let mark_unknown = opt_bool(args, "mark_unknown").unwrap_or(false);
        let current = if clear {
            None
        } else if mark_unknown {
            Some(None)
        } else {
            let ua = parse_current_ua(args, "current_ua", "current_ma")?
                .ok_or("Provide current_ma, current_ua, mark_unknown=true, or clear_override=true.")?;
            Some(Some(ua))
        };
        let (path, project, ()) = self.mutate_project(args, |project| {
            project.set_mode_current(mode_id, port_id, current)
        })?;
        let mode = project.mode(mode_id);
        Ok(json!({
            "path": path.display().to_string(),
            "mode_id": mode_id,
            "port_id": port_id,
            "review_counts": review_counts(&review::evaluate(&project, mode))
        }))
    }

    fn tool_remove_mode(&mut self, args: &Value) -> Result<Value> {
        let mode_id = req_u32(args, "mode_id")?;
        let (path, _project, ()) = self.mutate_project(args, |project| {
            if project.mode(mode_id).is_none() {
                return Err("Mode not found.".into());
            }
            project.remove_mode(mode_id);
            Ok(())
        })?;
        Ok(json!({ "path": path.display().to_string(), "removed_mode_id": mode_id }))
    }

    fn tool_add_subsystem(&mut self, args: &Value) -> Result<Value> {
        let name = req_str(args, "name")?.to_owned();
        let parent = opt_u32(args, "parent_id")?;
        let x = opt_i32(args, "x")?.unwrap_or(0);
        let y = opt_i32(args, "y")?.unwrap_or(0);
        let width = opt_u32(args, "width")?.unwrap_or(600);
        let height = opt_u32(args, "height")?.unwrap_or(360);
        let enclosed = opt_u32_array(args, "block_ids")?.unwrap_or_default();
        let (path, project, id) = self.mutate_project(args, |project| {
            project.add_subsystem(
                name,
                parent,
                BlockPosition { x, y },
                BlockSize { width, height },
                &enclosed,
            )
        })?;
        Ok(json!({
            "path": path.display().to_string(),
            "subsystem_id": id,
            "subsystem_path": project.subsystem_path(id)
        }))
    }

    fn tool_remove_subsystem(&mut self, args: &Value) -> Result<Value> {
        let subsystem_id = req_u32(args, "subsystem_id")?;
        let (path, _project, ()) = self.mutate_project(args, |project| {
            project.remove_subsystem(subsystem_id)
        })?;
        Ok(json!({ "path": path.display().to_string(), "removed_subsystem_id": subsystem_id }))
    }

    fn tool_add_or_update_goal(&mut self, args: &Value) -> Result<Value> {
        let goal_id = opt_u32(args, "goal_id")?.unwrap_or(0);
        let description = opt_str(args, "description").map(str::to_owned);
        let method = opt_str(args, "method").map(str::to_owned);
        let note = opt_str(args, "note").map(str::to_owned);
        let owner = opt_u32(args, "owner_block_id")?;
        let responsible = opt_u32_array(args, "responsible_block_ids")?;
        let (path, project, saved_id) = self.mutate_project(args, |project| {
            let mut goal = if goal_id != 0 {
                project.goal(goal_id).cloned().ok_or("Goal not found.")?
            } else {
                Goal::new(owner)
            };
            if let Some(d) = description { goal.description = d; }
            if let Some(m) = method { goal.method = m; }
            if let Some(n) = note { goal.note = n; }
            if owner.is_some() { goal.owner = owner; }
            if let Some(r) = responsible { goal.responsible = r; }
            project.set_goal(goal)
        })?;
        Ok(json!({
            "path": path.display().to_string(),
            "goal": project.goal(saved_id)
        }))
    }

    fn tool_add_or_update_spec_requirement(&mut self, args: &Value) -> Result<Value> {
        let entry_id = opt_u32(args, "entry_id")?.unwrap_or(0);
        let title = req_str(args, "title")?.to_owned();
        let source = opt_str(args, "source").unwrap_or("").to_owned();
        let method = opt_str(args, "method").unwrap_or("").to_owned();
        let evidence = opt_str(args, "evidence").unwrap_or("").to_owned();
        let target = match (opt_str(args, "target_kind"), opt_u32(args, "target_id")?) {
            (None | Some("none"), _) => None,
            (Some("block"), Some(id)) => Some(SpecTarget::Block(id)),
            (Some("port"), Some(id)) => Some(SpecTarget::Port(id)),
            (Some("pin"), Some(id)) => Some(SpecTarget::Pin(id)),
            (Some("transition"), Some(id)) => Some(SpecTarget::Transition(id)),
            _ => return Err("Provide valid target_kind (none, block, port, pin, transition) and target_id.".into()),
        };
        let rule = match opt_str(args, "rule_kind").unwrap_or("manual") {
            "manual" => SpecRule::Manual,
            "input_voltage" => {
                let min_uv = parse_voltage_uv(args, "min_uv", "min_v")?.ok_or("input_voltage requires min_v or min_uv.")?;
                let max_uv = parse_voltage_uv(args, "max_uv", "max_v")?.ok_or("input_voltage requires max_v or max_uv.")?;
                SpecRule::InputVoltage { min_uv, max_uv }
            }
            "input_power" => {
                let voltage_uv = parse_voltage_uv(args, "voltage_uv", "voltage_v")?.ok_or("input_power requires voltage_v or voltage_uv.")?;
                let limit_uw = parse_power_uw(args, "limit_uw", "limit_w")?.ok_or("input_power requires limit_w or limit_uw.")?;
                let mode = opt_u32(args, "mode_id")?;
                SpecRule::InputPower { voltage_uv, limit_uw, mode }
            }
            other => return Err(format!("Unknown rule_kind '{other}'. Expected manual, input_voltage, or input_power.")),
        };
        let (path, project, saved_id) = self.mutate_project(args, |project| {
            project.set_spec_entry(SpecEntry {
                id: entry_id,
                reference: None,
                data: SpecData::Requirement { title, source, target, rule, method, evidence },
            })
        })?;
        Ok(json!({
            "path": path.display().to_string(),
            "entry": project.spec_entry(saved_id),
            "review_counts": review_counts(&review::evaluate(&project, None))
        }))
    }

    fn tool_remove_spec_entry(&mut self, args: &Value) -> Result<Value> {
        let entry_id = req_u32(args, "entry_id")?;
        let (path, _project, ()) = self.mutate_project(args, |project| {
            if project.spec_entry(entry_id).is_none() {
                return Err("Spec entry not found.".into());
            }
            project.remove_spec_entry(entry_id);
            Ok(())
        })?;
        Ok(json!({ "path": path.display().to_string(), "removed_entry_id": entry_id }))
    }

    fn tool_run_design_review(&mut self, args: &Value) -> Result<Value> {
        let path = self.resolve_path(args)?;
        let (project, saved) = SavedFile::open(&path)?;
        self.active_path = Some(saved.path.clone());
        let mode_id = opt_u32(args, "mode_id")?;
        let mode = match mode_id {
            Some(id) => Some(project.mode(id).ok_or("Operating mode not found.")?),
            None => None,
        };
        let scope = opt_u32(args, "scope_subsystem_id")?;
        if let Some(id) = scope {
            if project.subsystem(id).is_none() {
                return Err("Subsystem not found.".into());
            }
        }
        let status_filter = opt_str(args, "status_filter");
        let include_markdown = opt_bool(args, "include_markdown").unwrap_or(false);

        let all_findings = review::evaluate(&project, mode);
        let scoped: Vec<&Finding> = all_findings
            .iter()
            .filter(|f| project.finding_in_scope(f, scope))
            .collect();
        let counts = review_counts_refs(&scoped);
        let filtered: Vec<Value> = scoped
            .iter()
            .copied()
            .filter(|f| match status_filter {
                None | Some("all") => true,
                Some("fail") => f.status == Status::Fail,
                Some("open") => f.status == Status::Open,
                Some("warning") => f.status == Status::Warning,
                Some("manual") => f.status == Status::Manual,
                Some("pass") => f.status == Status::Pass,
                Some("issues") => matches!(f.status, Status::Fail | Status::Open | Status::Warning),
                _ => true,
            })
            .map(finding_json)
            .collect();

        let mut response = json!({
            "path": saved.path.display().to_string(),
            "mode": mode.map_or(project.condition.as_str(), |m| m.name.as_str()),
            "scope": scope.map_or_else(|| "Overall system".into(), |id| project.subsystem_path(id)),
            "counts": counts,
            "findings": filtered
        });
        if include_markdown {
            let md = review::markdown_for_scope(&project, mode, &all_findings, scope)?;
            response["markdown"] = Value::String(md);
        }
        Ok(response)
    }

    fn tool_get_power_report(&mut self, args: &Value) -> Result<Value> {
        let path = self.resolve_path(args)?;
        let (project, saved) = SavedFile::open(&path)?;
        self.active_path = Some(saved.path.clone());
        let mode_id = opt_u32(args, "mode_id")?;
        let mode = match mode_id {
            Some(id) => Some(project.mode(id).ok_or("Operating mode not found.")?),
            None => None,
        };
        let scope = opt_u32(args, "scope_subsystem_id")?;
        if let Some(id) = scope {
            if project.subsystem(id).is_none() {
                return Err("Subsystem not found.".into());
            }
        }
        let report = power_report::Report::build(&project, mode, scope)?;
        let sections: Vec<Value> = report
            .sections
            .iter()
            .map(|section| {
                let rows: Vec<Value> = section
                    .rows
                    .iter()
                    .map(|row| {
                        json!({
                            "cells": row.cells,
                            "status": row.status.map(status_key)
                        })
                    })
                    .collect();
                json!({
                    "title": section.title,
                    "columns": section.columns,
                    "rows": rows
                })
            })
            .collect();
        Ok(json!({
            "path": saved.path.display().to_string(),
            "title": report.title,
            "scope": report.scope,
            "mode": report.mode,
            "revision": report.revision,
            "basis": power_report::BASIS,
            "sections": sections
        }))
    }

    fn tool_validate_project(&mut self, args: &Value) -> Result<Value> {
        let path = self.resolve_path(args)?;
        let (project, saved) = SavedFile::open(&path)?;
        self.active_path = Some(saved.path.clone());
        project.validate()?;
        Ok(json!({
            "valid": true,
            "path": saved.path.display().to_string(),
            "schema_version": project.schema_version,
            "review_counts": review_counts(&review::evaluate(&project, None))
        }))
    }
}

pub fn run_stdio(default_project: Option<PathBuf>) -> io::Result<()> {
    let mut server = McpServer::new(default_project);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut writer = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let line = line?;
        if let Some(reply) = server.handle_line(&line) {
            writeln!(writer, "{reply}")?;
            writer.flush()?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Google Antigravity & MCP Host Configuration Helpers
// ---------------------------------------------------------------------------

pub fn executable_path() -> String {
    if let Some(appimage) = std::env::var_os("APPIMAGE").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(appimage);
        if path.is_file() {
            return path.canonicalize().unwrap_or(path).display().to_string();
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok().or(Some(p)))
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "darah-eda".into())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum McpClient {
    #[default]
    Antigravity,
    ClaudeCode,
    ClaudeDesktop,
    Codex,
    Cursor,
    Windsurf,
    Generic,
}

#[derive(Clone, Copy, Debug)]
pub enum McpTarget<'a> {
    Bridge(&'a str),
    File(Option<&'a Path>),
}

impl McpClient {
    pub const ALL: [Self; 7] = [
        Self::Antigravity,
        Self::ClaudeCode,
        Self::ClaudeDesktop,
        Self::Codex,
        Self::Cursor,
        Self::Windsurf,
        Self::Generic,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Antigravity => "Google Antigravity",
            Self::ClaudeCode => "Claude Code",
            Self::ClaudeDesktop => "Claude Desktop",
            Self::Codex => "OpenAI Codex CLI",
            Self::Cursor => "Cursor",
            Self::Windsurf => "Windsurf",
            Self::Generic => "Other (Generic MCP JSON)",
        }
    }

    pub fn from_cli_name(name: &str) -> Result<Self> {
        match name.to_lowercase().as_str() {
            "antigravity" | "google-antigravity" => Ok(Self::Antigravity),
            "claude-code" | "claudecode" | "claude" => Ok(Self::ClaudeCode),
            "claude-desktop" | "claudedesktop" => Ok(Self::ClaudeDesktop),
            "codex" | "openai-codex" => Ok(Self::Codex),
            "cursor" => Ok(Self::Cursor),
            "windsurf" => Ok(Self::Windsurf),
            "generic" | "other" => Ok(Self::Generic),
            other => Err(format!(
                "Unknown MCP client '{other}'. Expected: antigravity, claude-code, claude-desktop, codex, cursor, windsurf, or generic."
            )),
        }
    }

    pub fn args_for(target: McpTarget<'_>) -> Vec<String> {
        match target {
            McpTarget::Bridge(addr) => vec!["mcp".into(), "--connect".into(), addr.to_owned()],
            McpTarget::File(Some(path)) => vec!["mcp".into(), path.display().to_string()],
            McpTarget::File(None) => vec!["mcp".into()],
        }
    }

    fn json_entry(target: McpTarget<'_>) -> Value {
        json!({
            "command": executable_path(),
            "args": Self::args_for(target)
        })
    }

    pub fn config_snippet(self, target: McpTarget<'_>) -> String {
        if self == Self::Codex {
            let cmd = executable_path();
            let args = Self::args_for(target);
            let mut tbl = toml::map::Map::new();
            tbl.insert("command".into(), toml::Value::String(cmd));
            tbl.insert(
                "args".into(),
                toml::Value::Array(args.into_iter().map(toml::Value::String).collect()),
            );
            let mut servers = toml::map::Map::new();
            servers.insert("darah-eda".into(), toml::Value::Table(tbl));
            let mut root = toml::map::Map::new();
            root.insert("mcp_servers".into(), toml::Value::Table(servers));
            return toml::to_string_pretty(&toml::Value::Table(root)).unwrap_or_default();
        }
        let doc = json!({
            "mcpServers": {
                "darah-eda": Self::json_entry(target)
            }
        });
        serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".into())
    }

    pub fn cli_command(self, target: McpTarget<'_>) -> Option<String> {
        let prefix = match self {
            Self::ClaudeCode => "claude mcp add darah-eda --",
            Self::Codex => "codex mcp add darah-eda --",
            _ => return None,
        };
        let mut parts = vec![shell_quote(&executable_path())];
        for arg in Self::args_for(target) {
            parts.push(shell_quote(&arg));
        }
        Some(format!("{prefix} {}", parts.join(" ")))
    }

    pub fn global_config_path(self) -> Option<PathBuf> {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)?;
        match self {
            Self::Antigravity => Some(home.join(".gemini").join("config").join("mcp_config.json")),
            Self::ClaudeCode => Some(home.join(".claude.json")),
            Self::ClaudeDesktop => {
                if cfg!(target_os = "windows") {
                    std::env::var_os("APPDATA")
                        .map(PathBuf::from)
                        .map(|d| d.join("Claude").join("claude_desktop_config.json"))
                } else if cfg!(target_os = "macos") {
                    Some(
                        home.join("Library")
                            .join("Application Support")
                            .join("Claude")
                            .join("claude_desktop_config.json"),
                    )
                } else {
                    Some(home.join(".config").join("Claude").join("claude_desktop_config.json"))
                }
            }
            Self::Codex => Some(home.join(".codex").join("config.toml")),
            Self::Cursor => Some(home.join(".cursor").join("mcp.json")),
            Self::Windsurf => Some(home.join(".codeium").join("windsurf").join("mcp_config.json")),
            Self::Generic => None,
        }
    }

    pub fn workspace_config_path(self, workspace_dir: &Path) -> Option<PathBuf> {
        match self {
            Self::Antigravity => Some(workspace_dir.join(".agents").join("mcp_config.json")),
            Self::ClaudeCode => Some(workspace_dir.join(".mcp.json")),
            Self::Cursor => Some(workspace_dir.join(".cursor").join("mcp.json")),
            Self::ClaudeDesktop | Self::Codex | Self::Windsurf | Self::Generic => None,
        }
    }

    pub fn install_global(self, target: McpTarget<'_>) -> Result<PathBuf> {
        let path = self.global_config_path().ok_or_else(|| {
            format!("{} has no fixed global config path; copy the JSON snippet instead.", self.label())
        })?;
        self.install_at(&path, target)
    }

    pub fn install_workspace(self, workspace_dir: &Path, target: McpTarget<'_>) -> Result<PathBuf> {
        let path = self.workspace_config_path(workspace_dir).ok_or_else(|| {
            format!("{} does not use a workspace-scoped MCP file; use Global Config instead.", self.label())
        })?;
        self.install_at(&path, target)
    }

    pub fn install_at(self, config_path: &Path, target: McpTarget<'_>) -> Result<PathBuf> {
        if self == Self::Codex {
            return install_codex_toml(config_path, target);
        }
        install_mcp_entry(config_path, Self::json_entry(target))
    }
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._:-".contains(c)) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn install_codex_toml(config_path: &Path, target: McpTarget<'_>) -> Result<PathBuf> {
    let mut root = if config_path.exists() {
        let text = fs::read_to_string(config_path)
            .map_err(|e| format!("Cannot read {}: {e}", config_path.display()))?;
        if text.trim().is_empty() {
            toml::Value::Table(toml::map::Map::new())
        } else {
            toml::from_str::<toml::Value>(&text)
                .map_err(|e| format!("Existing {} is not valid TOML: {e}", config_path.display()))?
        }
    } else {
        toml::Value::Table(toml::map::Map::new())
    };
    let table = root
        .as_table_mut()
        .ok_or_else(|| format!("{} must contain a TOML table.", config_path.display()))?;
    let servers = table
        .entry("mcp_servers".to_owned())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .ok_or_else(|| format!("'mcp_servers' in {} must be a TOML table.", config_path.display()))?;
    let mut entry = toml::map::Map::new();
    entry.insert("command".into(), toml::Value::String(executable_path()));
    entry.insert(
        "args".into(),
        toml::Value::Array(
            McpClient::args_for(target)
                .into_iter()
                .map(toml::Value::String)
                .collect(),
        ),
    );
    servers.insert("darah-eda".into(), toml::Value::Table(entry));

    let parent = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    let encoded = toml::to_string_pretty(&root).map_err(|e| format!("Cannot encode TOML: {e}"))?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| format!("Cannot stage {}: {e}", config_path.display()))?;
    staged
        .write_all(encoded.as_bytes())
        .and_then(|_| staged.as_file().sync_all())
        .map_err(|e| format!("Cannot write {}: {e}", config_path.display()))?;
    staged
        .persist(config_path)
        .map_err(|e| format!("Cannot save {}: {}", config_path.display(), e.error))?;
    Ok(config_path.to_path_buf())
}

pub fn run_config_cli(args: &[OsString]) -> Result<()> {
    let mut client = McpClient::Antigravity;
    let mut install_global = false;
    let mut workspace: Option<PathBuf> = None;
    let mut project: Option<PathBuf> = None;
    let mut connect_addr: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].to_string_lossy();
        match arg.as_ref() {
            "--antigravity" => {
                client = McpClient::Antigravity;
                install_global = true;
            }
            "--global" => install_global = true,
            "--client" => {
                i += 1;
                let name = args.get(i).ok_or("--client requires a client name.")?.to_string_lossy();
                client = McpClient::from_cli_name(&name)?;
            }
            "--connect" => {
                i += 1;
                let addr = args.get(i).ok_or("--connect requires a host:port address.")?.to_string_lossy();
                connect_addr = Some(addr.into_owned());
            }
            "--workspace" => {
                i += 1;
                let dir = args.get(i).ok_or("--workspace requires a directory path.")?;
                workspace = Some(PathBuf::from(dir));
            }
            "--print" => {}
            "--help" | "-h" => {
                println!(
                    "Usage: darah-eda mcp-config [--client antigravity|claude-code|claude-desktop|codex|cursor|windsurf|generic] [--global | --workspace <dir> | --print] [--connect <host:port> | project.darah.toml]"
                );
                return Ok(());
            }
            _ => project = Some(PathBuf::from(&args[i])),
        }
        i += 1;
    }

    let canonical_project = match project {
        Some(p) => Some(p.canonicalize().unwrap_or(p)),
        None => None,
    };
    let target = match connect_addr.as_deref() {
        Some(addr) => McpTarget::Bridge(addr),
        None => McpTarget::File(canonical_project.as_deref()),
    };

    if install_global {
        let written = client.install_global(target)?;
        println!("Installed Darah EDA MCP server for {} in {}", client.label(), written.display());
    } else if let Some(dir) = workspace {
        let written = client.install_workspace(&dir, target)?;
        println!("Installed Darah EDA MCP server for {} in {}", client.label(), written.display());
    } else {
        println!("{}", client.config_snippet(target));
        if let Some(cmd) = client.cli_command(target) {
            println!("\n# CLI command for {}:\n{cmd}", client.label());
        }
    }
    Ok(())
}
// ---------------------------------------------------------------------------
// In-Memory Tool Execution (Shared by In-App Assistant & Live MCP Bridge)
// ---------------------------------------------------------------------------

pub(crate) const DEFAULT_BRIDGE_ADDR: &str = "127.0.0.1:27879";

pub(crate) fn tool_is_mutating(name: &str) -> bool {
    !matches!(
        name,
        "get_project_summary" | "run_design_review" | "get_power_report" | "validate_project" | "open_project"
    )
}

pub(crate) fn tool_is_destructive(name: &str) -> bool {
    matches!(
        name,
        "remove_blocks"
            | "remove_port"
            | "disconnect_binding"
            | "remove_mode"
            | "remove_subsystem"
            | "remove_spec_entry"
    )
}

pub(crate) fn in_app_tool_definitions() -> Vec<Value> {
    let Value::Array(items) = tool_definitions() else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter(|tool| {
            !matches!(
                tool.get("name").and_then(Value::as_str),
                Some("open_project" | "create_project")
            )
        })
        .collect()
}

pub(crate) fn execute_tool_in_memory(
    project: &mut Project,
    path_label: &str,
    name: &str,
    args: &Value,
) -> Result<(Value, bool)> {
    // Reuse the validated file-backed logic on a temporary file only if needed? No — execute directly
    // on a cloned Project so mutations are 100% atomic and zero disk I/O occurs during in-app edits!
    let label_path = PathBuf::from(path_label);
    match name {
        "get_project_summary" => Ok((project_summary_json(project, &label_path), false)),
        "validate_project" => {
            project.validate()?;
            Ok((
                json!({
                    "valid": true,
                    "path": path_label,
                    "schema_version": project.schema_version,
                    "review_counts": review_counts(&review::evaluate(project, None))
                }),
                false,
            ))
        }
        "run_design_review" => {
            let mode_id = opt_u32(args, "mode_id")?;
            let mode = match mode_id {
                Some(id) => Some(project.mode(id).ok_or("Operating mode not found.")?),
                None => None,
            };
            let scope = opt_u32(args, "scope_subsystem_id")?;
            if let Some(id) = scope {
                if project.subsystem(id).is_none() {
                    return Err("Subsystem not found.".into());
                }
            }
            let status_filter = opt_str(args, "status_filter");
            let include_markdown = opt_bool(args, "include_markdown").unwrap_or(false);
            let all_findings = review::evaluate(project, mode);
            let scoped: Vec<&Finding> = all_findings
                .iter()
                .filter(|f| project.finding_in_scope(f, scope))
                .collect();
            let counts = review_counts_refs(&scoped);
            let filtered: Vec<Value> = scoped
                .iter()
                .copied()
                .filter(|f| match status_filter {
                    None | Some("all") => true,
                    Some("fail") => f.status == Status::Fail,
                    Some("open") => f.status == Status::Open,
                    Some("warning") => f.status == Status::Warning,
                    Some("manual") => f.status == Status::Manual,
                    Some("pass") => f.status == Status::Pass,
                    Some("issues") => matches!(f.status, Status::Fail | Status::Open | Status::Warning),
                    _ => true,
                })
                .map(finding_json)
                .collect();
            let mut response = json!({
                "path": path_label,
                "mode": mode.map_or(project.condition.as_str(), |m| m.name.as_str()),
                "scope": scope.map_or_else(|| "Overall system".into(), |id| project.subsystem_path(id)),
                "counts": counts,
                "findings": filtered
            });
            if include_markdown {
                let md = review::markdown_for_scope(project, mode, &all_findings, scope)?;
                response["markdown"] = Value::String(md);
            }
            Ok((response, false))
        }
        "get_power_report" => {
            let mode_id = opt_u32(args, "mode_id")?;
            let mode = match mode_id {
                Some(id) => Some(project.mode(id).ok_or("Operating mode not found.")?),
                None => None,
            };
            let scope = opt_u32(args, "scope_subsystem_id")?;
            if let Some(id) = scope {
                if project.subsystem(id).is_none() {
                    return Err("Subsystem not found.".into());
                }
            }
            let report = power_report::Report::build(project, mode, scope)?;
            let sections: Vec<Value> = report
                .sections
                .iter()
                .map(|section| {
                    let rows: Vec<Value> = section
                        .rows
                        .iter()
                        .map(|row| {
                            json!({
                                "cells": row.cells,
                                "status": row.status.map(status_key)
                            })
                        })
                        .collect();
                    json!({
                        "title": section.title,
                        "columns": section.columns,
                        "rows": rows
                    })
                })
                .collect();
            Ok((
                json!({
                    "path": path_label,
                    "title": report.title,
                    "scope": report.scope,
                    "mode": report.mode,
                    "revision": report.revision,
                    "basis": power_report::BASIS,
                    "sections": sections
                }),
                false,
            ))
        }
        "open_project" | "create_project" => {
            Err("open_project and create_project are only available in headless file MCP mode; use Darah EDA's File menu for the live window.".into())
        }
        _ => {
            let mut next = project.clone();
            let payload = apply_in_memory_mutation(&mut next, path_label, name, args)?;
            if next.blocks != project.blocks || next.ports != project.ports {
                diagram::reanchor_routes(&mut next);
            }
            next.sync_protection_rails();
            next.validate()?;
            let mutated = next != *project;
            *project = next;
            Ok((payload, mutated))
        }
    }
}

fn apply_in_memory_mutation(
    project: &mut Project,
    path_label: &str,
    name: &str,
    args: &Value,
) -> Result<Value> {
    match name {
        "update_project_metadata" => {
            if let Some(t) = opt_str(args, "title") { project.title = t.to_owned(); }
            if let Some(p) = opt_str(args, "purpose") { project.purpose = p.to_owned(); }
            if let Some(c) = opt_str(args, "condition") { project.condition = c.to_owned(); }
            Ok(json!({
                "path": path_label,
                "title": project.title,
                "purpose": project.purpose,
                "condition": project.condition
            }))
        }
        "add_block" => {
            let bname = req_str(args, "name")?.to_owned();
            let role = parse_role(opt_str(args, "role").unwrap_or("custom"))?;
            let purpose = opt_str(args, "purpose").unwrap_or("").to_owned();
            let template = opt_bool(args, "template").unwrap_or(false);
            let position = parse_position_opt(args)?;
            let size = parse_size_opt(args)?;
            let subsystem = opt_u32(args, "subsystem_id")?;
            let block_id = project.add_block(role, bname, template)?;
            let mut block = project.block(block_id).cloned().ok_or("Created block missing.")?;
            if !purpose.is_empty() { block.purpose = purpose; }
            apply_part_args(&mut block.part, args);
            project.set_block(block)?;
            if let Some(pos) = position { project.position_block(block_id, Some(pos))?; }
            if let Some(sz) = size { project.resize_block(block_id, position, Some(sz))?; }
            if let Some(sub) = subsystem { project.assign_subsystem(block_id, Some(sub))?; }
            let created_ports: Vec<Value> = project.block_ports(block_id).map(port_json).collect();
            Ok(json!({
                "path": path_label,
                "block_id": block_id,
                "ports": created_ports,
                "review_counts": review_counts(&review::evaluate(project, None))
            }))
        }
        "update_block" => {
            let block_id = req_u32(args, "block_id")?;
            let mut block = project.block(block_id).cloned().ok_or("Block not found.")?;
            if let Some(n) = opt_str(args, "name") { block.name = n.to_owned(); }
            if let Some(r) = opt_str(args, "role") { block.role = parse_role(r)?; }
            if let Some(p) = opt_str(args, "purpose") { block.purpose = p.to_owned(); }
            apply_part_args(&mut block.part, args);
            project.set_block(block)?;
            let position = parse_position_opt(args)?;
            let size = parse_size_opt(args)?;
            if let Some(pos) = position { project.position_block(block_id, Some(pos))?; }
            if let Some(sz) = size { project.resize_block(block_id, position, Some(sz))?; }
            if opt_bool(args, "clear_subsystem").unwrap_or(false) {
                project.assign_subsystem(block_id, None)?;
            } else if let Some(sub) = opt_u32(args, "subsystem_id")? {
                project.assign_subsystem(block_id, Some(sub))?;
            }
            Ok(json!({
                "path": path_label,
                "block": project.block(block_id).map(block_json),
                "review_counts": review_counts(&review::evaluate(project, None))
            }))
        }
        "arrange_block_ports" => {
            let block_id = req_u32(args, "block_id")?;
            project.arrange_block_ports(block_id)?;
            Ok(json!({ "path": path_label, "arranged_block_id": block_id }))
        }
        "remove_blocks" => {
            let block_ids = req_u32_array(args, "block_ids")?;
            let removed_links = project.remove_blocks(&block_ids);
            Ok(json!({
                "path": path_label,
                "removed_block_ids": block_ids,
                "removed_bindings": removed_links,
                "review_counts": review_counts(&review::evaluate(project, None))
            }))
        }
        "add_power_converter" => {
            let bname = req_str(args, "name")?.to_owned();
            let topology = parse_conversion_kind(req_str(args, "topology")?)?;
            let position = parse_position_opt(args)?;
            let subsystem = opt_u32(args, "subsystem_id")?;
            let block_id = project.add_power_converter(bname, topology)?;
            if let Some(pos) = position { project.position_block(block_id, Some(pos))?; }
            if let Some(sub) = subsystem { project.assign_subsystem(block_id, Some(sub))?; }
            let ports: Vec<Value> = project.block_ports(block_id).map(port_json).collect();
            Ok(json!({
                "path": path_label,
                "block_id": block_id,
                "ports": ports,
                "review_counts": review_counts(&review::evaluate(project, None))
            }))
        }
        "add_or_update_port" => {
            let port_id = opt_u32(args, "port_id")?.unwrap_or(0);
            let block_id = opt_u32(args, "block_id")?;
            let kind = opt_str(args, "kind").map(parse_port_kind).transpose()?;
            let mut port = if port_id != 0 {
                project.port(port_id).cloned().ok_or("Port not found.")?
            } else {
                let b_id = block_id.ok_or("block_id is required when creating a new port.")?;
                let k = kind.ok_or("kind is required when creating a new port (signal_in, signal_out, load, rail).")?;
                Port::new(b_id, k)
            };
            if let Some(k) = kind { port.kind = k; }
            if let Some(n) = opt_str(args, "name") { port.name = n.to_owned(); }
            if let Some(r) = opt_bool(args, "required") { port.required = r; }
            if let Some(s) = opt_str(args, "signal") { port.signal = s.to_owned(); }
            if let Some(p) = opt_str(args, "pin") { port.pin = p.to_owned(); }
            if let Some(d) = opt_str(args, "rail_domain") { port.rail_domain = d.to_owned(); }
            if let Some(n) = opt_str(args, "power_net") { port.power_net = n.to_owned(); }
            if let Some(ind) = opt_bool(args, "independent_rail") { port.independent_rail = ind; }
            if let Some(n) = opt_str(args, "note") { port.note = n.to_owned(); }
            if let Some(v) = parse_voltage_uv(args, "min_uv", "min_v")? { port.min_uv = Some(v); }
            if let Some(v) = parse_voltage_uv(args, "max_uv", "max_v")? { port.max_uv = Some(v); }
            if let Some(v) = parse_voltage_uv(args, "nominal_uv", "nominal_v")? { port.nominal_uv = Some(v); }
            if opt_bool(args, "clear_current").unwrap_or(false) {
                port.current_ua = None;
            } else if let Some(c) = parse_current_ua(args, "current_ua", "current_ma")? {
                port.current_ua = Some(c);
            }
            if let Some(pk) = opt_str(args, "power_kind").map(parse_power_kind).transpose()? { port.power.kind = pk; }
            if let Some(pol) = opt_str(args, "polarity").map(parse_polarity).transpose()? { port.power.polarity = pol; }
            if let Some(ph) = opt_u32(args, "phases")? {
                port.power.phases = u8::try_from(ph).map_err(|_| "Invalid phases value.".to_owned())?;
            }
            if let Some(r) = opt_str(args, "ac_reference").map(parse_ac_reference).transpose()? { port.power.reference = r; }
            if let Some(f) = opt_u64(args, "frequency_min_millihz")? { port.power.frequency_min_millihz = Some(f); }
            if let Some(f) = opt_u64(args, "frequency_max_millihz")? { port.power.frequency_max_millihz = Some(f); }
            let saved_id = project.set_port(port)?;
            Ok(json!({
                "path": path_label,
                "port": project.port(saved_id).map(port_json),
                "review_counts": review_counts(&review::evaluate(project, None))
            }))
        }
        "remove_port" => {
            let port_id = req_u32(args, "port_id")?;
            project.remove_port(port_id)?;
            Ok(json!({
                "path": path_label,
                "removed_port_id": port_id,
                "review_counts": review_counts(&review::evaluate(project, None))
            }))
        }
        "connect_ports" => {
            let source_id = req_u32(args, "source_port_id")?;
            let target_id = req_u32(args, "target_port_id")?;
            let binding_id = project.connect(source_id, target_id)?;
            let findings = review::evaluate(project, None);
            let binding_finding = findings
                .iter()
                .find(|f| f.subject == Subject::Binding(binding_id))
                .map(finding_json);
            Ok(json!({
                "path": path_label,
                "binding_id": binding_id,
                "binding_check": binding_finding,
                "review_counts": review_counts(&findings)
            }))
        }
        "disconnect_binding" => {
            let binding_id = req_u32(args, "binding_id")?;
            if project.binding(binding_id).is_none() {
                return Err("Binding not found.".into());
            }
            project.unbind(binding_id);
            Ok(json!({
                "path": path_label,
                "removed_binding_id": binding_id,
                "review_counts": review_counts(&review::evaluate(project, None))
            }))
        }
        "set_conversion" => {
            let input_id = req_u32(args, "input_port_id")?;
            let output_id = req_u32(args, "output_port_id")?;
            let kind = parse_conversion_kind(req_str(args, "kind")?)?;
            let mut channel = Conversion::new(input_id, output_id, kind);
            channel.efficiency_bp = parse_bp_opt(args, "efficiency_bp", "efficiency_percent")?;
            channel.input_pf_bp = parse_bp_opt(args, "input_pf_bp", "input_pf_percent")?;
            channel.ground_ua = parse_current_ua(args, "ground_ua", "ground_ma")?;
            channel.dropout_uv = parse_voltage_uv(args, "dropout_uv", "dropout_v")?;
            project.set_conversion(channel)?;
            Ok(json!({
                "path": path_label,
                "conversion": project.conversion(output_id),
                "review_counts": review_counts(&review::evaluate(project, None))
            }))
        }
        "add_mode" => {
            let mname = req_str(args, "name")?.to_owned();
            let mode_id = project.add_mode(mname)?;
            Ok(json!({
                "path": path_label,
                "mode_id": mode_id,
                "modes": project.modes.iter().map(|m| json!({ "id": m.id, "name": m.name })).collect::<Vec<_>>()
            }))
        }
        "set_mode_current" => {
            let mode_id = req_u32(args, "mode_id")?;
            let port_id = req_u32(args, "port_id")?;
            let clear = opt_bool(args, "clear_override").unwrap_or(false);
            let mark_unknown = opt_bool(args, "mark_unknown").unwrap_or(false);
            let current = if clear {
                None
            } else if mark_unknown {
                Some(None)
            } else {
                let ua = parse_current_ua(args, "current_ua", "current_ma")?
                    .ok_or("Provide current_ma, current_ua, mark_unknown=true, or clear_override=true.")?;
                Some(Some(ua))
            };
            project.set_mode_current(mode_id, port_id, current)?;
            let mode = project.mode(mode_id);
            Ok(json!({
                "path": path_label,
                "mode_id": mode_id,
                "port_id": port_id,
                "review_counts": review_counts(&review::evaluate(project, mode))
            }))
        }
        "remove_mode" => {
            let mode_id = req_u32(args, "mode_id")?;
            if project.mode(mode_id).is_none() {
                return Err("Mode not found.".into());
            }
            project.remove_mode(mode_id);
            Ok(json!({ "path": path_label, "removed_mode_id": mode_id }))
        }
        "add_subsystem" => {
            let sname = req_str(args, "name")?.to_owned();
            let parent = opt_u32(args, "parent_id")?;
            let x = opt_i32(args, "x")?.unwrap_or(0);
            let y = opt_i32(args, "y")?.unwrap_or(0);
            let width = opt_u32(args, "width")?.unwrap_or(600);
            let height = opt_u32(args, "height")?.unwrap_or(360);
            let enclosed = opt_u32_array(args, "block_ids")?.unwrap_or_default();
            let id = project.add_subsystem(
                sname,
                parent,
                BlockPosition { x, y },
                BlockSize { width, height },
                &enclosed,
            )?;
            Ok(json!({
                "path": path_label,
                "subsystem_id": id,
                "subsystem_path": project.subsystem_path(id)
            }))
        }
        "remove_subsystem" => {
            let subsystem_id = req_u32(args, "subsystem_id")?;
            project.remove_subsystem(subsystem_id)?;
            Ok(json!({ "path": path_label, "removed_subsystem_id": subsystem_id }))
        }
        "add_or_update_goal" => {
            let goal_id = opt_u32(args, "goal_id")?.unwrap_or(0);
            let owner = opt_u32(args, "owner_block_id")?;
            let mut goal = if goal_id != 0 {
                project.goal(goal_id).cloned().ok_or("Goal not found.")?
            } else {
                Goal::new(owner)
            };
            if let Some(d) = opt_str(args, "description") { goal.description = d.to_owned(); }
            if let Some(m) = opt_str(args, "method") { goal.method = m.to_owned(); }
            if let Some(n) = opt_str(args, "note") { goal.note = n.to_owned(); }
            if owner.is_some() { goal.owner = owner; }
            if let Some(r) = opt_u32_array(args, "responsible_block_ids")? { goal.responsible = r; }
            let saved_id = project.set_goal(goal)?;
            Ok(json!({ "path": path_label, "goal": project.goal(saved_id) }))
        }
        "add_or_update_spec_requirement" => {
            let entry_id = opt_u32(args, "entry_id")?.unwrap_or(0);
            let title = req_str(args, "title")?.to_owned();
            let source = opt_str(args, "source").unwrap_or("").to_owned();
            let method = opt_str(args, "method").unwrap_or("").to_owned();
            let evidence = opt_str(args, "evidence").unwrap_or("").to_owned();
            let target = match (opt_str(args, "target_kind"), opt_u32(args, "target_id")?) {
                (None | Some("none"), _) => None,
                (Some("block"), Some(id)) => Some(SpecTarget::Block(id)),
                (Some("port"), Some(id)) => Some(SpecTarget::Port(id)),
                (Some("pin"), Some(id)) => Some(SpecTarget::Pin(id)),
                (Some("transition"), Some(id)) => Some(SpecTarget::Transition(id)),
                _ => return Err("Provide valid target_kind (none, block, port, pin, transition) and target_id.".into()),
            };
            let rule = match opt_str(args, "rule_kind").unwrap_or("manual") {
                "manual" => SpecRule::Manual,
                "input_voltage" => {
                    let min_uv = parse_voltage_uv(args, "min_uv", "min_v")?.ok_or("input_voltage requires min_v or min_uv.")?;
                    let max_uv = parse_voltage_uv(args, "max_uv", "max_v")?.ok_or("input_voltage requires max_v or max_uv.")?;
                    SpecRule::InputVoltage { min_uv, max_uv }
                }
                "input_power" => {
                    let voltage_uv = parse_voltage_uv(args, "voltage_uv", "voltage_v")?.ok_or("input_power requires voltage_v or voltage_uv.")?;
                    let limit_uw = parse_power_uw(args, "limit_uw", "limit_w")?.ok_or("input_power requires limit_w or limit_uw.")?;
                    let mode = opt_u32(args, "mode_id")?;
                    SpecRule::InputPower { voltage_uv, limit_uw, mode }
                }
                other => return Err(format!("Unknown rule_kind '{other}'. Expected manual, input_voltage, or input_power.")),
            };
            let saved_id = project.set_spec_entry(SpecEntry {
                id: entry_id,
                reference: None,
                data: SpecData::Requirement { title, source, target, rule, method, evidence },
            })?;
            Ok(json!({
                "path": path_label,
                "entry": project.spec_entry(saved_id),
                "review_counts": review_counts(&review::evaluate(project, None))
            }))
        }
        "remove_spec_entry" => {
            let entry_id = req_u32(args, "entry_id")?;
            if project.spec_entry(entry_id).is_none() {
                return Err("Spec entry not found.".into());
            }
            project.remove_spec_entry(entry_id);
            Ok(json!({ "path": path_label, "removed_entry_id": entry_id }))
        }
        _ => Err(format!("Unknown tool: {name}")),
    }
}

pub(crate) fn handle_live_jsonrpc_line(
    project: &mut Project,
    path_label: &str,
    line: &str,
) -> (Option<String>, bool) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return (None, false);
    }
    let request: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(err) => {
            return (
                Some(error_response(Value::Null, -32700, format!("Parse error: {err}")).to_string()),
                false,
            );
        }
    };
    let id = request.get("id").cloned();
    let method = match request.get("method").and_then(Value::as_str) {
        Some(m) => m,
        None => {
            return (
                id.map(|id| error_response(id, -32600, "Invalid Request: missing method".into()).to_string()),
                false,
            );
        }
    };
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    let Some(id) = id else {
        return (None, false);
    };

    let mut mutated = false;
    let result = match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            let protocol = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                requested
            } else {
                DEFAULT_PROTOCOL_VERSION
            };
            Ok(json!({
                "protocolVersion": protocol,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "listChanged": false }
                },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": SERVER_INSTRUCTIONS
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": in_app_tool_definitions() })),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return (
                    Some(json!({ "jsonrpc": "2.0", "id": id, "result": tool_error("Missing tool name.") }).to_string()),
                    false,
                );
            };
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match execute_tool_in_memory(project, path_label, name, &args) {
                Ok((payload, did_mutate)) => {
                    mutated = did_mutate;
                    Ok(tool_ok(payload))
                }
                Err(err) => Ok(tool_error(&err)),
            }
        }
        "resources/list" => Ok(json!({ "resources": resource_definitions() })),
        "resources/read" => (|| -> Result<Value> {
            let uri = req_str(&params, "uri")?;
            let label_path = PathBuf::from(path_label);
            let (mime, text) = match uri {
                "darah://project/summary" => (
                    "application/json",
                    serde_json::to_string_pretty(&project_summary_json(project, &label_path))
                        .map_err(|e| format!("Cannot serialize summary: {e}"))?,
                ),
                "darah://project/review" => {
                    let findings = review::evaluate(project, None);
                    ("text/markdown", review::markdown_for_scope(project, None, &findings, None)?)
                }
                "darah://project/toml" => ("application/toml", storage::encode(project)?),
                _ => return Err(format!("Unknown resource URI: {uri}")),
            };
            Ok(json!({ "contents": [{ "uri": uri, "mimeType": mime, "text": text }] }))
        })(),
        _ => {
            return (
                Some(error_response(id, -32601, format!("Method not found: {method}")).to_string()),
                false,
            );
        }
    };

    let resp = match result {
        Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
        Err(message) => error_response(id, -32602, message),
    };
    (Some(resp.to_string()), mutated)
}

/// Bridges MCP stdio (used by Antigravity / Claude Code / Cursor) to a live running Darah EDA window.
pub fn run_stdio_bridge(addr: &str) -> io::Result<()> {
    let stream = TcpStream::connect(addr)?;
    let mut tcp_writer = io::BufWriter::new(stream.try_clone()?);
    let mut tcp_reader = io::BufReader::new(stream);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out_writer = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Check if this is a JSON-RPC notification (no id) — still forward, only expect reply when id present.
        let expects_reply = serde_json::from_str::<Value>(trimmed)
            .map(|v| v.get("id").is_some())
            .unwrap_or(true);
        writeln!(tcp_writer, "{trimmed}")?;
        tcp_writer.flush()?;
        if expects_reply {
            let mut reply = String::new();
            let n = tcp_reader.read_line(&mut reply)?;
            if n == 0 {
                break;
            }
            out_writer.write_all(reply.as_bytes())?;
            out_writer.flush()?;
        }
    }
    Ok(())
}

pub fn install_mcp_entry(config_path: &Path, entry: Value) -> Result<PathBuf> {
    let mut root = if config_path.exists() {
        let text = fs::read_to_string(config_path)
            .map_err(|e| format!("Cannot read {}: {e}", config_path.display()))?;
        if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str::<Value>(&text)
                .map_err(|e| format!("Existing {} is not valid JSON: {e}", config_path.display()))?
        }
    } else {
        json!({})
    };

    let obj = root
        .as_object_mut()
        .ok_or_else(|| format!("{} must contain a top-level JSON object.", config_path.display()))?;
    let servers = obj
        .entry("mcpServers".to_owned())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| format!("'mcpServers' in {} must be a JSON object.", config_path.display()))?;
    servers.insert("darah-eda".into(), entry);

    let parent = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    let encoded = serde_json::to_string_pretty(&root)
        .map_err(|e| format!("Cannot encode JSON: {e}"))?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| format!("Cannot stage {}: {e}", config_path.display()))?;
    staged
        .write_all(encoded.as_bytes())
        .and_then(|_| staged.write_all(b"\n"))
        .and_then(|_| staged.as_file().sync_all())
        .map_err(|e| format!("Cannot write {}: {e}", config_path.display()))?;
    staged
        .persist(config_path)
        .map_err(|e| format!("Cannot save {}: {}", config_path.display(), e.error))?;
    Ok(config_path.to_path_buf())
}

// ---------------------------------------------------------------------------
// JSON Serialization & Argument Parsing Helpers
// ---------------------------------------------------------------------------

fn error_response(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

fn tool_ok(payload: Value) -> Value {
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
    json!({
        "content": [{ "type": "text", "text": text }]
    })
}

fn tool_error(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true
    })
}

fn status_key(status: Status) -> &'static str {
    match status {
        Status::Pass => "pass",
        Status::Fail => "fail",
        Status::Open => "open",
        Status::Manual => "manual",
        Status::Warning => "warning",
    }
}

fn subject_json(subject: Subject) -> Value {
    match subject {
        Subject::Port(id) => json!({ "kind": "port", "id": id }),
        Subject::Rail(id) => json!({ "kind": "rail", "id": id }),
        Subject::Binding(id) => json!({ "kind": "binding", "id": id }),
        Subject::Conversion(id) => json!({ "kind": "conversion", "id": id }),
        Subject::Goal(id) => json!({ "kind": "goal", "id": id }),
        Subject::Spec(id) => json!({ "kind": "spec", "id": id }),
        Subject::Block(id) => json!({ "kind": "block", "id": id }),
    }
}

fn finding_json(finding: &Finding) -> Value {
    json!({
        "subject": subject_json(finding.subject),
        "status": status_key(finding.status),
        "status_label": finding.status.label(),
        "title": finding.title,
        "detail": finding.detail,
        "evidence": finding.evidence,
        "ports": finding.ports,
        "blocks": finding.blocks
    })
}

fn review_counts(findings: &[Finding]) -> Value {
    let refs: Vec<&Finding> = findings.iter().collect();
    review_counts_refs(&refs)
}

fn review_counts_refs(findings: &[&Finding]) -> Value {
    let mut pass = 0usize;
    let mut fail = 0usize;
    let mut open = 0usize;
    let mut warning = 0usize;
    let mut manual = 0usize;
    for f in findings {
        match f.status {
            Status::Pass => pass += 1,
            Status::Fail => fail += 1,
            Status::Open => open += 1,
            Status::Warning => warning += 1,
            Status::Manual => manual += 1,
        }
    }
    json!({
        "total": findings.len(),
        "pass": pass,
        "fail": fail,
        "open": open,
        "warning": warning,
        "manual": manual
    })
}

fn apply_part_args(part: &mut crate::model::PartMetadata, args: &Value) {
    if let Some(v) = opt_str(args, "designator") { part.designator = v.to_owned(); }
    if let Some(v) = opt_str(args, "value") { part.value = v.to_owned(); }
    if let Some(v) = opt_str(args, "manufacturer") { part.manufacturer = v.to_owned(); }
    if let Some(v) = opt_str(args, "mpn") { part.mpn = v.to_owned(); }
    if let Some(v) = opt_str(args, "alt_manufacturer") { part.alt_manufacturer = v.to_owned(); }
    if let Some(v) = opt_str(args, "alt_mpn") { part.alt_mpn = v.to_owned(); }
    if let Some(v) = opt_str(args, "footprint") { part.footprint = v.to_owned(); }
    if let Some(v) = opt_str(args, "supplier") { part.supplier = v.to_owned(); }
    if let Some(v) = opt_str(args, "supplier_pn") { part.supplier_pn = v.to_owned(); }
}

fn block_json(block: &Block) -> Value {
    json!({
        "id": block.id,
        "name": block.name,
        "role": block.role,
        "purpose": block.purpose,
        "position": block.position,
        "size": block.size,
        "power_converter": block.power_converter,
        "subsystem": block.subsystem,
        "part": block.part
    })
}

fn port_json(port: &Port) -> Value {
    json!({
        "id": port.id,
        "block": port.block,
        "name": port.name,
        "kind": port.kind,
        "required": port.required,
        "signal": port.signal,
        "pin": port.pin,
        "rail_domain": port.rail_domain,
        "power_net": port.power_net,
        "independent_rail": port.independent_rail,
        "min_uv": port.min_uv,
        "max_uv": port.max_uv,
        "nominal_uv": port.nominal_uv,
        "current_ua": port.current_ua,
        "power": port.power,
        "note": port.note
    })
}

fn project_summary_json(project: &Project, path: &Path) -> Value {
    let findings = review::evaluate(project, None);
    json!({
        "path": path.display().to_string(),
        "schema_version": project.schema_version,
        "project_id": project.project_id,
        "title": project.title,
        "purpose": project.purpose,
        "condition": project.condition,
        "subsystems": project.subsystems,
        "blocks": project.blocks.iter().map(block_json).collect::<Vec<_>>(),
        "ports": project.ports.iter().map(port_json).collect::<Vec<_>>(),
        "bindings": project.bindings,
        "conversions": project.conversions,
        "modes": project.modes,
        "goals": project.goals,
        "spec": project.spec,
        "interfaces": project.interfaces,
        "review_counts": review_counts(&findings)
    })
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing required string parameter '{key}'."))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn opt_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn req_u32(args: &Value, key: &str) -> Result<u32> {
    opt_u32(args, key)?.ok_or_else(|| format!("Missing required integer parameter '{key}'."))
}

fn opt_u32(args: &Value, key: &str) -> Result<Option<u32>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("Parameter '{key}' must be a non-negative 32-bit integer.")),
    }
}

fn opt_u64(args: &Value, key: &str) -> Result<Option<u64>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("Parameter '{key}' must be a non-negative integer.")),
    }
}

fn opt_i32(args: &Value, key: &str) -> Result<Option<i32>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("Parameter '{key}' must be a 32-bit integer.")),
    }
}

fn req_u32_array(args: &Value, key: &str) -> Result<Vec<u32>> {
    opt_u32_array(args, key)?.ok_or_else(|| format!("Missing required integer array '{key}'."))
}

fn opt_u32_array(args: &Value, key: &str) -> Result<Option<Vec<u32>>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let n = item
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| format!("All entries in '{key}' must be positive integers."))?;
                out.push(n);
            }
            Ok(Some(out))
        }
        Some(_) => Err(format!("Parameter '{key}' must be an array of integers.")),
    }
}

fn parse_position_opt(args: &Value) -> Result<Option<BlockPosition>> {
    let x = opt_i32(args, "x")?;
    let y = opt_i32(args, "y")?;
    match (x, y) {
        (Some(x), Some(y)) => Ok(Some(BlockPosition { x, y })),
        (None, None) => Ok(None),
        _ => Err("Provide both 'x' and 'y' to set block position.".into()),
    }
}

fn parse_size_opt(args: &Value) -> Result<Option<BlockSize>> {
    let width = opt_u32(args, "width")?;
    let height = opt_u32(args, "height")?;
    match (width, height) {
        (Some(width), Some(height)) => Ok(Some(BlockSize { width, height })),
        (None, None) => Ok(None),
        _ => Err("Provide both 'width' and 'height' to set block size.".into()),
    }
}

fn parse_voltage_uv(args: &Value, uv_key: &str, v_key: &str) -> Result<Option<u64>> {
    if let Some(uv) = opt_u64(args, uv_key)? {
        return Ok(Some(uv));
    }
    match args.get(v_key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let volts = v.as_f64().ok_or_else(|| format!("Parameter '{v_key}' must be a number in Volts."))?;
            if !volts.is_finite() || volts < 0.0 {
                return Err(format!("Parameter '{v_key}' must be a non-negative finite number."));
            }
            Ok(Some((volts * 1_000_000.0).round() as u64))
        }
    }
}

fn parse_current_ua(args: &Value, ua_key: &str, ma_key: &str) -> Result<Option<u64>> {
    if let Some(ua) = opt_u64(args, ua_key)? {
        return Ok(Some(ua));
    }
    match args.get(ma_key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let ma = v.as_f64().ok_or_else(|| format!("Parameter '{ma_key}' must be a number in mA."))?;
            if !ma.is_finite() || ma < 0.0 {
                return Err(format!("Parameter '{ma_key}' must be a non-negative finite number."));
            }
            Ok(Some((ma * 1_000.0).round() as u64))
        }
    }
}

fn parse_power_uw(args: &Value, uw_key: &str, w_key: &str) -> Result<Option<u64>> {
    if let Some(uw) = opt_u64(args, uw_key)? {
        return Ok(Some(uw));
    }
    match args.get(w_key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let watts = v.as_f64().ok_or_else(|| format!("Parameter '{w_key}' must be a number in Watts."))?;
            if !watts.is_finite() || watts < 0.0 {
                return Err(format!("Parameter '{w_key}' must be a non-negative finite number."));
            }
            Ok(Some((watts * 1_000_000.0).round() as u64))
        }
    }
}

fn parse_bp_opt(args: &Value, bp_key: &str, pct_key: &str) -> Result<Option<u16>> {
    if let Some(bp) = opt_u32(args, bp_key)? {
        return u16::try_from(bp)
            .map(Some)
            .map_err(|_| format!("Parameter '{bp_key}' is out of range."));
    }
    match args.get(pct_key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let pct = v.as_f64().ok_or_else(|| format!("Parameter '{pct_key}' must be a percentage (0-100)."))?;
            if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
                return Err(format!("Parameter '{pct_key}' must be between 0 and 100."));
            }
            Ok(Some((pct * 100.0).round() as u16))
        }
    }
}

fn parse_role(value: &str) -> Result<Role> {
    serde_json::from_value(Value::String(value.to_lowercase()))
        .map_err(|_| format!("Invalid role '{value}'. Expected: input, output, processing, power, custom."))
}

fn parse_port_kind(value: &str) -> Result<PortKind> {
    serde_json::from_value(Value::String(value.to_lowercase()))
        .map_err(|_| format!("Invalid port kind '{value}'. Expected: signal_in, signal_out, load, rail."))
}

fn parse_conversion_kind(value: &str) -> Result<ConversionKind> {
    serde_json::from_value(Value::String(value.to_lowercase()))
        .map_err(|_| format!("Invalid converter topology '{value}'. Expected e.g. buck, boost, buck_boost, ldo, linear, ac_dc."))
}

fn parse_power_kind(value: &str) -> Result<PowerKind> {
    serde_json::from_value(Value::String(value.to_lowercase()))
        .map_err(|_| format!("Invalid power_kind '{value}'. Expected: dc, ac."))
}

fn parse_polarity(value: &str) -> Result<Polarity> {
    serde_json::from_value(Value::String(value.to_lowercase()))
        .map_err(|_| format!("Invalid polarity '{value}'. Expected: positive, negative."))
}

fn parse_ac_reference(value: &str) -> Result<AcReference> {
    serde_json::from_value(Value::String(value.to_lowercase()))
        .map_err(|_| format!("Invalid ac_reference '{value}'. Expected: line_to_neutral, line_to_line, secondary."))
}

// ---------------------------------------------------------------------------
// MCP Tool & Resource Schemas
// ---------------------------------------------------------------------------

fn resource_definitions() -> Value {
    json!([
        {
            "uri": "darah://project/summary",
            "name": "Active Darah Project Summary",
            "description": "Full structured JSON model of the active .darah.toml project (blocks, ports, wires, conversions, modes, requirements, and review counts).",
            "mimeType": "application/json"
        },
        {
            "uri": "darah://project/review",
            "name": "Active Darah Design Review",
            "description": "Full Markdown design review report for the active .darah.toml project.",
            "mimeType": "text/markdown"
        },
        {
            "uri": "darah://project/toml",
            "name": "Active Darah Project TOML",
            "description": "Canonical .darah.toml source of the active project.",
            "mimeType": "application/toml"
        }
    ])
}

fn tool_definitions() -> Value {
    Value::Array(vec![
        json!({
            "name": "open_project",
            "description": "Open an existing .darah.toml project file and set it as the active file for subsequent MCP tool calls.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the .darah.toml project file." }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "create_project",
            "description": "Create a new .darah.toml project file (blank or from a built-in example template) and set it as active.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Destination .darah.toml file path." },
                    "template": { "type": "string", "enum": ["blank", "monitor", "modes_demo", "power_example", "pmic_example", "spec_example"] },
                    "title": { "type": "string" },
                    "purpose": { "type": "string" },
                    "condition": { "type": "string", "description": "Base operating condition name (default: Normal operation)." },
                    "overwrite": { "type": "boolean", "description": "If true, overwrite an existing file." }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "get_project_summary",
            "description": "Read the full structured model of the active (or specified) .darah.toml project: blocks, ports, bindings, conversions, modes, subsystems, goals, spec entries, and review counts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Optional .darah.toml path override." }
                }
            }
        }),
        json!({
            "name": "update_project_metadata",
            "description": "Update project title, purpose, or base operating condition name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "title": { "type": "string" },
                    "purpose": { "type": "string" },
                    "condition": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "add_block",
            "description": "Add a functional block to the design.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "name": { "type": "string" },
                    "role": { "type": "string", "enum": ["input", "output", "processing", "power", "custom"] },
                    "purpose": { "type": "string" },
                    "template": { "type": "boolean", "description": "If true, create default ports for the chosen role." },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" },
                    "subsystem_id": { "type": "integer" },
                    "designator": { "type": "string", "description": "IEEE/ANSI 315-1975 reference designator (e.g. U1, J1, R1)." },
                    "value": { "type": "string", "description": "Default MPN, passive value, crystal frequency, or LED color." },
                    "manufacturer": { "type": "string" },
                    "mpn": { "type": "string", "description": "Exact orderable Manufacturer Part Number with packaging suffix." },
                    "alt_manufacturer": { "type": "string" },
                    "alt_mpn": { "type": "string" },
                    "footprint": { "type": "string" },
                    "supplier": { "type": "string" },
                    "supplier_pn": { "type": "string" }
                },
                "required": ["name"]
            }
        }),
        json!({
            "name": "update_block",
            "description": "Update an existing block's name, role, purpose, position, size, or subsystem assignment.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "block_id": { "type": "integer" },
                    "name": { "type": "string" },
                    "role": { "type": "string", "enum": ["input", "output", "processing", "power", "custom"] },
                    "purpose": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" },
                    "subsystem_id": { "type": "integer" },
                    "clear_subsystem": { "type": "boolean" },
                    "designator": { "type": "string", "description": "IEEE/ANSI 315-1975 reference designator (e.g. U1, J1, R1)." },
                    "value": { "type": "string", "description": "Default MPN, passive value, crystal frequency, or LED color." },
                    "manufacturer": { "type": "string" },
                    "mpn": { "type": "string", "description": "Exact orderable Manufacturer Part Number with packaging suffix." },
                    "alt_manufacturer": { "type": "string" },
                    "alt_mpn": { "type": "string" },
                    "footprint": { "type": "string" },
                    "supplier": { "type": "string" },
                    "supplier_pn": { "type": "string" }
                },
                "required": ["block_id"]
            }
        }),
        json!({
            "name": "arrange_block_ports",
            "description": "Arrange a block's ports per professional schematic symbol conventions (left-to-right signals, top-to-bottom power/GND, single-sided connectors).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "block_id": { "type": "integer" }
                },
                "required": ["block_id"]
            }
        }),
        json!({
            "name": "remove_blocks",
            "description": "Remove one or more blocks by ID along with their ports, wires, and conversions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "block_ids": { "type": "array", "items": { "type": "integer" } }
                },
                "required": ["block_ids"]
            }
        }),
        json!({
            "name": "add_power_converter",
            "description": "Add a dedicated power converter block with its Power input, Regulated output rail, and conversion channel.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "name": { "type": "string" },
                    "topology": {
                        "type": "string",
                        "enum": ["buck", "boost", "buck_boost", "sepic", "zeta", "charge_pump", "linear", "ldo", "dc_flyback", "dc_forward", "push_pull", "dc_half_bridge", "dc_full_bridge", "dc_llc", "ac_dc", "ac_flyback", "ac_forward", "ac_llc", "ac_pfc", "ac_linear"]
                    },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "subsystem_id": { "type": "integer" }
                },
                "required": ["name", "topology"]
            }
        }),
        json!({
            "name": "add_or_update_port",
            "description": "Add a new port (omit port_id) or update an existing port (provide port_id). Power ports accept min_v/max_v/nominal_v (Volts) and current_ma (mA), or exact min_uv/max_uv/nominal_uv/current_ua.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "port_id": { "type": "integer", "description": "Existing port ID to update, or omit to create." },
                    "block_id": { "type": "integer", "description": "Owner block ID (required when creating)." },
                    "kind": { "type": "string", "enum": ["signal_in", "signal_out", "load", "rail"] },
                    "name": { "type": "string" },
                    "required": { "type": "boolean" },
                    "signal": { "type": "string", "description": "Signal type label (signal ports only)." },
                    "pin": { "type": "string" },
                    "min_v": { "type": "number" },
                    "max_v": { "type": "number" },
                    "nominal_v": { "type": "number" },
                    "min_uv": { "type": "integer" },
                    "max_uv": { "type": "integer" },
                    "nominal_uv": { "type": "integer" },
                    "current_ma": { "type": "number" },
                    "current_ua": { "type": "integer" },
                    "clear_current": { "type": "boolean" },
                    "rail_domain": { "type": "string" },
                    "power_net": { "type": "string", "description": "Named power bus/net (e.g. +3V3_SYS, VSYS_5V). Connects one Rail source (outward triangle) to any Load (inward triangle) on the same net." },
                    "independent_rail": { "type": "boolean" },
                    "power_kind": { "type": "string", "enum": ["dc", "ac"] },
                    "polarity": { "type": "string", "enum": ["positive", "negative"] },
                    "phases": { "type": "integer", "enum": [1, 3] },
                    "ac_reference": { "type": "string", "enum": ["line_to_neutral", "line_to_line", "secondary"] },
                    "frequency_min_millihz": { "type": "integer" },
                    "frequency_max_millihz": { "type": "integer" },
                    "note": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "remove_port",
            "description": "Remove a port by ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "port_id": { "type": "integer" }
                },
                "required": ["port_id"]
            }
        }),
        json!({
            "name": "connect_ports",
            "description": "Connect a rail to a supply input (load), or a signal output to a signal input, and return the immediate compatibility check.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "source_port_id": { "type": "integer" },
                    "target_port_id": { "type": "integer" }
                },
                "required": ["source_port_id", "target_port_id"]
            }
        }),
        json!({
            "name": "disconnect_binding",
            "description": "Remove a wire connection by binding ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "binding_id": { "type": "integer" }
                },
                "required": ["binding_id"]
            }
        }),
        json!({
            "name": "set_conversion",
            "description": "Configure or update a power conversion channel between an input port and an output rail on the same block.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "input_port_id": { "type": "integer" },
                    "output_port_id": { "type": "integer" },
                    "kind": {
                        "type": "string",
                        "enum": ["buck", "boost", "buck_boost", "sepic", "zeta", "charge_pump", "linear", "ldo", "dc_flyback", "dc_forward", "push_pull", "dc_half_bridge", "dc_full_bridge", "dc_llc", "ac_dc", "ac_flyback", "ac_forward", "ac_llc", "ac_pfc", "ac_linear"]
                    },
                    "efficiency_percent": { "type": "number", "description": "Converter efficiency (0-100) for switching/AC-DC topologies." },
                    "efficiency_bp": { "type": "integer", "description": "Converter efficiency in basis points (1-10000)." },
                    "input_pf_percent": { "type": "number", "description": "AC/DC input power factor (0-100)." },
                    "input_pf_bp": { "type": "integer" },
                    "ground_ma": { "type": "number", "description": "Ground/quiescent current in mA for linear/LDO topologies." },
                    "ground_ua": { "type": "integer" },
                    "dropout_v": { "type": "number", "description": "Dropout voltage in Volts for linear/LDO topologies." },
                    "dropout_uv": { "type": "integer" }
                },
                "required": ["input_port_id", "output_port_id", "kind"]
            }
        }),
        json!({
            "name": "add_mode",
            "description": "Add a new operating mode (e.g. Sleep, Peak Load).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["name"]
            }
        }),
        json!({
            "name": "set_mode_current",
            "description": "Override a power port's current in a specific operating mode, mark it explicitly unknown, or clear the override.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "mode_id": { "type": "integer" },
                    "port_id": { "type": "integer" },
                    "current_ma": { "type": "number" },
                    "current_ua": { "type": "integer" },
                    "mark_unknown": { "type": "boolean" },
                    "clear_override": { "type": "boolean" }
                },
                "required": ["mode_id", "port_id"]
            }
        }),
        json!({
            "name": "remove_mode",
            "description": "Remove an operating mode by ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "mode_id": { "type": "integer" }
                },
                "required": ["mode_id"]
            }
        }),
        json!({
            "name": "add_subsystem",
            "description": "Create a subsystem boundary and optionally enclose blocks inside it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "name": { "type": "string" },
                    "parent_id": { "type": "integer" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" },
                    "block_ids": { "type": "array", "items": { "type": "integer" } }
                },
                "required": ["name"]
            }
        }),
        json!({
            "name": "remove_subsystem",
            "description": "Remove a subsystem boundary by ID (blocks are reassigned to its parent).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "subsystem_id": { "type": "integer" }
                },
                "required": ["subsystem_id"]
            }
        }),
        json!({
            "name": "add_or_update_goal",
            "description": "Add or update a high-level project goal / requirement.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "goal_id": { "type": "integer" },
                    "description": { "type": "string" },
                    "method": { "type": "string" },
                    "note": { "type": "string" },
                    "owner_block_id": { "type": "integer" },
                    "responsible_block_ids": { "type": "array", "items": { "type": "integer" } }
                }
            }
        }),
        json!({
            "name": "add_or_update_spec_requirement",
            "description": "Add or update a formal specification requirement with optional automated voltage or input-power rule.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "entry_id": { "type": "integer" },
                    "title": { "type": "string" },
                    "source": { "type": "string" },
                    "target_kind": { "type": "string", "enum": ["none", "block", "port", "pin", "transition"] },
                    "target_id": { "type": "integer" },
                    "rule_kind": { "type": "string", "enum": ["manual", "input_voltage", "input_power"] },
                    "min_v": { "type": "number" },
                    "max_v": { "type": "number" },
                    "min_uv": { "type": "integer" },
                    "max_uv": { "type": "integer" },
                    "voltage_v": { "type": "number" },
                    "voltage_uv": { "type": "integer" },
                    "limit_w": { "type": "number" },
                    "limit_uw": { "type": "integer" },
                    "mode_id": { "type": "integer" },
                    "method": { "type": "string" },
                    "evidence": { "type": "string" }
                },
                "required": ["title"]
            }
        }),
        json!({
            "name": "remove_spec_entry",
            "description": "Remove a specification entry by ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "entry_id": { "type": "integer" }
                },
                "required": ["entry_id"]
            }
        }),
        json!({
            "name": "run_design_review",
            "description": "Evaluate all Darah EDA design checks (rails, converters, signals, ports, requirements, protection) and return structured findings and optional Markdown.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "mode_id": { "type": "integer" },
                    "scope_subsystem_id": { "type": "integer" },
                    "status_filter": { "type": "string", "enum": ["all", "issues", "fail", "open", "warning", "manual", "pass"] },
                    "include_markdown": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "get_power_report",
            "description": "Generate the full structured Power Review report (rail current & nominal DC watt budgets, headroom, power paths, and derivations).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "mode_id": { "type": "integer" },
                    "scope_subsystem_id": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "validate_project",
            "description": "Validate the project file against all Darah EDA schema and electrical-model invariants.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                }
            }
        })
    ])
}
#[cfg(test)]
mod tests {
    use super::*;

    fn call_tool(server: &mut McpServer, name: &str, args: Value) -> Value {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        });
        let resp = server.handle_request(&req).expect("JSON-RPC response");
        assert!(resp.get("error").is_none(), "Unexpected RPC error: {resp}");
        let result = &resp["result"];
        assert_ne!(result.get("isError").and_then(Value::as_bool), Some(true), "Tool error: {result}");
        let text = result["content"][0]["text"].as_str().expect("text payload");
        serde_json::from_str(text).expect("valid JSON tool payload")
    }

    #[test]
    fn mcp_handshake_and_end_to_end_project_editing() -> Result<()> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let project_path = dir.path().join("zaman-wing.darah.toml");

        let mut server = McpServer::new(None);
        let init = server
            .handle_request(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "antigravity", "version": "2.0" } }
            }))
            .expect("init response");
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "darah-eda");

        // Notifications must not emit a response.
        assert!(server
            .handle_request(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .is_none());

        // Create blank project and build a 5 V rail powering an MCU.
        call_tool(
            &mut server,
            "create_project",
            json!({ "path": project_path.display().to_string(), "title": "Wing Power Test", "template": "blank" }),
        );
        let supply = call_tool(
            &mut server,
            "add_block",
            json!({ "name": "5V Buck", "role": "power", "x": 0, "y": 0 }),
        )["block_id"]
            .as_u64()
            .unwrap() as u32;
        let mcu = call_tool(
            &mut server,
            "add_block",
            json!({ "name": "RP2354B", "role": "processing", "x": 400, "y": 0 }),
        )["block_id"]
            .as_u64()
            .unwrap() as u32;

        let rail_id = call_tool(
            &mut server,
            "add_or_update_port",
            json!({ "block_id": supply, "kind": "rail", "name": "5V_SYS", "min_v": 4.9, "max_v": 5.1, "nominal_v": 5.0, "current_ma": 2000 }),
        )["port"]["id"]
            .as_u64()
            .unwrap() as u32;
        let load_id = call_tool(
            &mut server,
            "add_or_update_port",
            json!({ "block_id": mcu, "kind": "load", "name": "VDD_5V", "min_v": 4.5, "max_v": 5.5, "current_ma": 250 }),
        )["port"]["id"]
            .as_u64()
            .unwrap() as u32;

        let wire = call_tool(
            &mut server,
            "connect_ports",
            json!({ "source_port_id": rail_id, "target_port_id": load_id }),
        );
        assert_eq!(wire["binding_check"]["status"], "pass");

        let review = call_tool(&mut server, "run_design_review", json!({ "include_markdown": true }));
        assert_eq!(review["counts"]["fail"], 0);
        assert!(review["markdown"].as_str().unwrap().contains("Wing Power Test"));

        let power = call_tool(&mut server, "get_power_report", json!({}));
        assert_eq!(power["title"], "Wing Power Test");
        assert!(!power["sections"].as_array().unwrap().is_empty());

        let valid = call_tool(&mut server, "validate_project", json!({}));
        assert_eq!(valid["valid"], true);
        Ok(())
    }

    #[test]
    fn antigravity_workspace_config_merges_without_clobbering_other_servers() -> Result<()> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let agents_dir = dir.path().join(".agents");
        fs::create_dir_all(&agents_dir).map_err(|e| e.to_string())?;
        let config_path = agents_dir.join("mcp_config.json");
        fs::write(
            &config_path,
            r#"{ "mcpServers": { "github": { "command": "npx", "args": ["-y", "github-mcp"] } } }"#,
        )
        .map_err(|e| e.to_string())?;

        let sample = dir.path().join("board.darah.toml");
        McpClient::Antigravity.install_workspace(dir.path(), McpTarget::File(Some(&sample)))?;

        let parsed: Value = serde_json::from_str(&fs::read_to_string(&config_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        assert!(parsed["mcpServers"]["github"].is_object());
        assert_eq!(parsed["mcpServers"]["darah-eda"]["args"][0], "mcp");
        assert_eq!(
            parsed["mcpServers"]["darah-eda"]["args"][1],
            sample.display().to_string()
        );
        Ok(())
    }

    #[test]
    fn codex_toml_and_claude_code_configs_merge_cleanly() -> Result<()> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let codex_cfg = dir.path().join("config.toml");
        fs::write(&codex_cfg, r#"model = "o3"
[mcp_servers.other]
command = "echo"
"#)
            .map_err(|e| e.to_string())?;
        McpClient::Codex.install_at(&codex_cfg, McpTarget::Bridge("127.0.0.1:27879"))?;
        let toml_val: toml::Value =
            toml::from_str(&fs::read_to_string(&codex_cfg).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        assert_eq!(toml_val["model"].as_str(), Some("o3"));
        assert!(toml_val["mcp_servers"]["other"].is_table());
        assert_eq!(
            toml_val["mcp_servers"]["darah-eda"]["args"][1].as_str(),
            Some("--connect")
        );

        let claude_path = McpClient::ClaudeCode
            .install_workspace(dir.path(), McpTarget::Bridge("127.0.0.1:27879"))?;
        assert!(claude_path.ends_with(".mcp.json"));
        let cli = McpClient::ClaudeCode
            .cli_command(McpTarget::Bridge("127.0.0.1:27879"))
            .expect("claude CLI command");
        assert!(cli.starts_with("claude mcp add darah-eda -- "));
        Ok(())
    }
}

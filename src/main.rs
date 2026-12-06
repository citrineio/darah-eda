#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

mod agent;
mod app;
mod diagram;
mod electrical;
mod export;
mod help;
mod interfaces;
mod interface_catalog;
mod interface_review;
mod interface_ui;
mod mcp;
mod model;
mod power;
mod power_report;
mod power_ui;
mod review;
mod rail;
mod rail_ui;
mod storage;
mod subsystem;
mod spec;
mod spec_ui;
mod signal;
mod signal_ui;
mod status_ui;
mod units;
mod text_ui;
#[cfg(target_os = "linux")]
mod updater;
mod wires;

fn main() -> eframe::Result<()> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Some(first) = args.first().and_then(|arg| arg.to_str()) {
        if matches!(first, "mcp" | "--mcp") {
            let mut project = None;
            let mut connect_addr = None;
            let mut rest = args[1..].iter();
            while let Some(arg) = rest.next() {
                if arg.to_str() == Some("--file") {
                    project = rest.next().map(std::path::PathBuf::from);
                } else if arg.to_str() == Some("--connect") {
                    connect_addr = rest.next().and_then(|v| v.to_str().map(str::to_owned));
                } else {
                    project = Some(std::path::PathBuf::from(arg));
                }
            }
            let result = if let Some(addr) = connect_addr {
                mcp::run_stdio_bridge(&addr)
            } else {
                mcp::run_stdio(project)
            };
            if let Err(err) = result {
                eprintln!("Darah MCP server error: {err}");
                std::process::exit(1);
            }
            return Ok(());
        }
        if first == "mcp-config" {
            if let Err(err) = mcp::run_config_cli(&args[1..]) {
                eprintln!("Darah MCP config error: {err}");
                std::process::exit(1);
            }
            return Ok(());
        }
    }

    let argument = args.first().map(std::path::PathBuf::from);
    let app_id = if cfg!(feature = "flatpak") { "io.github.citrineio.DarahEDA" } else { "darah-eda" };
    eframe::run_native(
        "Darah EDA",
        eframe::NativeOptions {
            viewport: eframe::egui::ViewportBuilder::default()
                .with_app_id(app_id)
                .with_inner_size([1370.0, 870.0])
                .with_min_inner_size([900.0, 600.0])
                .with_icon(eframe::egui::IconData {
                    rgba: include_bytes!("../packaging/darah-eda.rgba").to_vec(),
                    width: 256,
                    height: 256,
                }),
            ..Default::default()
        },
        Box::new(move |cc| Ok(Box::new(app::Darah::new(cc, argument.as_deref())))),
    )
}

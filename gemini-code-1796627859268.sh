python3 - << 'EOF'
from pathlib import Path
p = Path("src/app.rs")
txt = p.read_text()
txt = txt.replace(
    "power_in_watts: false,",
    "power_in_watts: false, power_diagram_view: false,",
    1,
)
txt = txt.replace("egui::Stroke::new(1.6, col)", "egui::Stroke::new(1.6_f32, col)")
txt = txt.replace("egui::Stroke::new(2.0, col)", "egui::Stroke::new(2.0_f32, col)")
txt = txt.replace("if selected { 2.0 } else { 1.2 }", "if selected { 2.0_f32 } else { 1.2_f32 }")
p.write_text(txt)
EOF
cargo +stable test --locked
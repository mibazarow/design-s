//! Design bricks: named screen scaffolding (R39).

use serde_json::{Value, json};

use crate::tools::ToolEnvelope;

use super::SessionHost;

impl SessionHost {
    /// A screen frame with named header/hero/content/footer sections, one undo step.
    pub(super) fn create_screen(&mut self, args: &Value) -> ToolEnvelope {
        let kind = args.get("kind").and_then(Value::as_str).unwrap_or("desktop");
        let (default_w, default_h) = if kind == "phone" { (390.0, 844.0) } else { (1440.0, 900.0) };
        let width = args.get("width").and_then(Value::as_f64).unwrap_or(default_w).clamp(240.0, 4096.0);
        let height = args.get("height").and_then(Value::as_f64).unwrap_or(default_h).clamp(320.0, 16000.0);
        let x = args.get("x").and_then(Value::as_f64).unwrap_or(0.0);
        let y = args.get("y").and_then(Value::as_f64).unwrap_or(0.0);
        let name = args.get("name").and_then(Value::as_str).filter(|n| !n.trim().is_empty()).unwrap_or(if kind == "phone" {
            "Screen / phone"
        } else {
            "Screen / desktop"
        });
        let background = args.get("background").and_then(Value::as_str).unwrap_or("#FFFFFF");
        let header = if kind == "phone" { 64.0 } else { 80.0 };
        let footer = if kind == "phone" { 72.0 } else { 96.0 };
        let hero = ((height - header - footer) * 0.45).clamp(120.0, 560.0);
        let content = (height - header - hero - footer).max(0.0);
        let mut commands = vec![json!({
            "command": "node.create", "as": "root",
            "params": {"type": "frame", "x": x, "y": y, "width": width, "height": height, "name": name,
                       "props": {"fill": background, "clipsContent": true}}
        })];
        for (section, top, section_height) in
            [("Header", 0.0, header), ("Hero", header, hero), ("Content", header + hero, content), ("Footer", height - footer, footer)]
        {
            if section_height < 1.0 {
                continue;
            }
            commands.push(json!({
                "command": "node.create",
                "params": {"type": "frame", "x": 0.0, "y": top, "width": width, "height": section_height,
                           "parent": {"$ref": "root"}, "name": format!("{name} / {section}"),
                           "select": false, "props": {"clipsContent": false}}
            }));
        }
        let result = self.run("command.batch", &json!({"label": "Create screen", "commands": commands}));
        if !result.ok {
            return result;
        }
        ToolEnvelope::ok(json!({"screen": name, "width": width, "height": height, "sections": ["Header", "Hero", "Content", "Footer"]}))
            .with_hint("build inside the named sections; keep the layer names and add real content")
    }
}

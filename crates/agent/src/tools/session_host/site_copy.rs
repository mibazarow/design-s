//! `site_copy`: transfer a rendered page into the document as a flat, absolutely positioned
//! layout. Text and solid shapes stay editable; images and hard elements are pixel clips.

use serde_json::{Value, json};

use crate::capture;
use crate::tools::ToolEnvelope;

use super::{SessionHost, missing};

impl SessionHost {
    /// Capture and apply in one call (CLI, tests and other direct callers).
    pub(super) fn site_copy(&mut self, args: &Value) -> ToolEnvelope {
        let capture = match self.site_copy_capture(args) {
            envelope if envelope.ok => envelope,
            envelope => return envelope,
        };
        self.site_copy_apply(&json!({"captured": capture.data}))
    }

    /// The Chrome/network half: renders the page into capture JSON without touching the document.
    /// The app runs it on the agent worker thread so the window keeps drawing (R36).
    pub(super) fn site_copy_capture(&mut self, args: &Value) -> ToolEnvelope {
        let Some(url) = args.get("url").and_then(Value::as_str).filter(|url| !url.trim().is_empty()) else {
            return missing("url");
        };
        let width = args.get("width").and_then(Value::as_u64).map_or(1440, |n| n.clamp(320, 2560) as u32);
        let wait_ms = args.get("wait_ms").and_then(Value::as_u64).map_or(0, |n| n.min(15_000));
        match capture::capture(url, width, wait_ms, &self.services.net) {
            Ok(captured) => ToolEnvelope::ok(json!({
                "value": captured.value,
                "skipped": captured.skipped,
                "rasterized_text": captured.rasterized_text,
            })),
            Err(error) => {
                let code = match &error {
                    crate::browser::BrowserError::NoChrome => "browser_unavailable",
                    crate::browser::BrowserError::BadUrl(_) => "invalid_url",
                    crate::browser::BrowserError::Timeout(_) => "browser_timeout",
                    crate::browser::BrowserError::Failed(_) => "capture_failed",
                };
                ToolEnvelope::err(code, error.to_string()).with_hint(match code {
                    "browser_unavailable" => "install Google Chrome or Chromium; the copy needs a real render",
                    "invalid_url" => "a copy needs an http:// or https:// URL on a public host",
                    "browser_timeout" => "the page did not settle; retry with a larger wait or copy a simpler page",
                    _ => "the site may block headless Chrome; say so instead of claiming a copy",
                })
            }
        }
    }

    /// The document half: turns a finished capture into one batch step. This is the only part
    /// that runs against the live session on the UI thread.
    pub(super) fn site_copy_apply(&mut self, args: &Value) -> ToolEnvelope {
        let Some(capture) = args.get("captured").filter(|capture| capture.is_object()) else {
            return ToolEnvelope::err("invalid_params", "`captured` must be the result of site_copy_capture");
        };
        let value = capture.get("value").unwrap_or(&Value::Null);
        let skipped = capture.get("skipped").and_then(Value::as_u64).unwrap_or(0);
        let rasterized_text = capture.get("rasterized_text").and_then(Value::as_u64).unwrap_or(0);
        let title = value["title"].as_str().unwrap_or("Site copy").trim().to_string();
        let page_width = value["width"].as_f64().unwrap_or(1440.0).max(1.0);
        let page_height = value["height"].as_f64().unwrap_or(900.0).max(1.0);
        let background = value["background"].as_str().unwrap_or("transparent");
        let mut commands = Vec::new();
        commands.push(json!({
            "command": "node.create",
            "as": "root",
            "params": {
                "type": "frame",
                "x": 0, "y": 0,
                "width": page_width, "height": page_height,
                "name": if title.is_empty() { "Site copy".to_string() } else { format!("{title} / copy") },
                "select": false,
                "props": {"fill": background, "clipsContent": true}
            }
        }));
        let mut placed = 0usize;
        let mut images = 0usize;
        if let Some(nodes) = value["nodes"].as_array() {
            for node in nodes {
                if let Some(step) = batch_step(node) {
                    if step["command"] == "image.place" {
                        images += 1;
                    }
                    commands.push(step);
                    placed += 1;
                }
            }
        }
        let batch = json!({"label": "Site copy", "onError": "continue", "commands": commands});
        let result = self.run("command.batch", &batch);
        if !result.ok {
            return result;
        }
        ToolEnvelope::ok(json!({
            "title": title,
            "url": value["url"],
            "width": page_width,
            "height": page_height,
            "nodes": placed,
            "images": images,
            "skipped": skipped,
            "rasterized_text": rasterized_text,
            "truncated": value["truncated"].as_bool().unwrap_or(false),
        }))
        .with_hint("the copy is one undo step; take a screenshot and compare it with the page before calling it done")
    }
}

/// One captured node as one batch step, or none when it has no visual payload.
fn batch_step(node: &Value) -> Option<Value> {
    let kind = node["kind"].as_str()?;
    let x = node["x"].as_f64().unwrap_or(0.0);
    let y = node["y"].as_f64().unwrap_or(0.0);
    let w = node["w"].as_f64().unwrap_or(0.0);
    let h = node["h"].as_f64().unwrap_or(0.0);
    if w < 0.5 || h < 0.5 {
        return None;
    }
    let name = node["name"].as_str().unwrap_or(kind).chars().take(80).collect::<String>();
    let parent = json!({"$ref": "root"});
    let opacity = node["opacity"].as_f64().unwrap_or(1.0);
    match kind {
        "shape" => {
            let mut props = json!({});
            if let Some(fill) = node["fill"].as_str().filter(|c| !is_transparent(c)) {
                props["fill"] = json!(fill);
            }
            if let Some(border) = node["border"].as_object()
                && let Some(color) = border.get("color").and_then(Value::as_str).filter(|c| !is_transparent(c))
            {
                props["stroke"] = json!(color);
                props["strokeWeight"] = json!(border.get("width").and_then(Value::as_f64).unwrap_or(1.0));
            }
            if let Some(radius) = node["radius"].as_f64().filter(|r| *r > 0.2) {
                props["cornerRadius"] = json!(radius);
            }
            if opacity < 1.0 {
                props["opacity"] = json!(opacity);
            }
            Some(
                json!({"command": "node.create", "params": {"type": "rectangle", "x": x, "y": y, "width": w, "height": h, "parent": parent, "name": name, "select": false, "props": props}}),
            )
        }
        "text" => {
            let font = node["font"].as_object()?;
            let text = node["text"].as_str()?.to_string();
            if text.trim().is_empty() {
                return None;
            }
            let size = font.get("size").and_then(Value::as_f64).unwrap_or(16.0).max(1.0);
            let line = font.get("lineHeight").and_then(Value::as_f64).unwrap_or(size * 1.2).max(1.0);
            // The measured range is the exact rendered line box; the app's font metrics can be a
            // few px wider, and a width equal to the line makes short labels wrap. Single-line
            // runs auto-size instead, multi-line runs get a couple of px of slack.
            let single = h <= line * 1.35;
            let mut props = json!({
                "fontFamily": font.get("family").and_then(Value::as_str).unwrap_or("Inter"),
                "fontSize": size,
                "fontWeight": font.get("weight").and_then(Value::as_u64).unwrap_or(400),
                "textAutoResize": if single { "widthAndHeight" } else { "height" },
                "textAlign": css_align(font.get("align").and_then(Value::as_str).unwrap_or("left")),
            });
            if let Some(color) = node["color"].as_str().filter(|c| !is_transparent(c)) {
                props["fill"] = json!(color);
            }
            if font.get("italic").and_then(Value::as_bool).unwrap_or(false) {
                props["fontStyle"] = json!("italic");
            }
            if let Some(line) = font.get("lineHeight").and_then(Value::as_f64).filter(|v| *v > 0.5) {
                props["lineHeight"] = json!(line);
            }
            if let Some(track) = font.get("letterSpacing").and_then(Value::as_f64).filter(|v| v.abs() > 0.001) {
                // The `px` suffix keeps a small tracking value from being read as a multiplier.
                props["letterSpacing"] = json!(format!("{track}px"));
            }
            if font.get("underline").and_then(Value::as_bool).unwrap_or(false) {
                props["textDecoration"] = json!("underline");
            }
            if opacity < 1.0 {
                props["opacity"] = json!(opacity);
            }
            Some(
                json!({"command": "node.create", "params": {"type": "text", "x": x, "y": y, "width": w, "height": h, "parent": parent, "name": name, "text": text, "select": false, "props": props}}),
            )
        }
        "image" | "hard" | "background" => {
            if let Some(data) = node["png"].as_str() {
                Some(
                    json!({"command": "image.place", "params": {"data": data, "name": name, "x": x, "y": y, "width": w, "height": h, "parent": parent}}),
                )
            } else if kind == "background" {
                // The crop was skipped: fall back to the solid fill and border.
                let mut props = json!({});
                if let Some(fill) = node["fill"].as_str().filter(|c| !is_transparent(c)) {
                    props["fill"] = json!(fill);
                }
                if let Some(border) = node["border"].as_object()
                    && let Some(color) = border.get("color").and_then(Value::as_str).filter(|c| !is_transparent(c))
                {
                    props["stroke"] = json!(color);
                    props["strokeWeight"] = json!(border.get("width").and_then(Value::as_f64).unwrap_or(1.0));
                }
                Some(
                    json!({"command": "node.create", "params": {"type": "rectangle", "x": x, "y": y, "width": w, "height": h, "parent": parent, "name": name, "select": false, "props": props}}),
                )
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_transparent(color: &str) -> bool {
    let c = color.trim();
    c.is_empty() || c.eq_ignore_ascii_case("transparent") || c.starts_with("rgba(0, 0, 0, 0)")
}

fn css_align(align: &str) -> &'static str {
    match align {
        "center" => "center",
        "right" | "end" => "right",
        "justify" => "justified",
        _ => "left",
    }
}

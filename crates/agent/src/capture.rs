//! Mechanical site capture: Chrome renders the page, JavaScript reports the visible element tree
//! and computed styles, and hard visual parts become screenshot clips. The result is a flat,
//! absolutely positioned design that a batch can lay down in the document.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::browser::{BrowserError, discover};
use crate::cdp::Cdp;
use crate::net::FetchOptions;

/// A captured page, ready for the batch builder. `nodes` is the capture JSON; cropped nodes carry
/// a `png` field with base64 pixels.
pub struct Captured {
    pub value: Value,
    pub assets: usize,
    pub skipped: usize,
    /// Text runs whose font is not installed here and had to become a pixel clip.
    pub rasterized_text: usize,
}

struct Chrome {
    child: Child,
    dir: PathBuf,
}

impl Drop for Chrome {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn capture(url: &str, width: u32, wait_ms: u64, net: &FetchOptions) -> Result<Captured, BrowserError> {
    crate::net::ensure_public_url(url, net.allow_private)?;
    let chrome = discover().ok_or(BrowserError::NoChrome)?;
    let width = width.clamp(320, 2560);
    let wait_ms = wait_ms.min(15_000);
    let port = free_port()?;
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).map_err(|e| BrowserError::Failed(format!("temp folder: {e}")))?;
    let log = std::fs::File::create(dir.join("chrome.log")).map_err(|e| BrowserError::Failed(format!("log: {e}")))?;
    let log_err = log.try_clone().map_err(|e| BrowserError::Failed(format!("log: {e}")))?;
    let child = Command::new(&chrome)
        .arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--disable-dev-shm-usage")
        .arg("--disable-extensions")
        .arg("--disable-background-networking")
        .arg("--disable-background-timer-throttling")
        .arg("--disable-sync")
        .arg("--hide-scrollbars")
        .arg("--mute-audio")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--remote-allow-origins=*")
        .arg(format!("--remote-debugging-port={port}"))
        .arg(format!("--window-size={width},900"))
        .arg(format!("--user-data-dir={}", dir.join("profile").display()))
        .arg("about:blank")
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .spawn()
        .map_err(|e| BrowserError::Failed(format!("start Chrome: {e}")))?;
    let chrome = Chrome { child, dir };
    let endpoint = format!("http://127.0.0.1:{port}");
    wait_ready(&endpoint, Duration::from_secs(12))?;
    let ws_url = new_target(&endpoint)?;
    let mut cdp = Cdp::connect(&ws_url).map_err(BrowserError::Failed)?;
    cdp.call("Page.enable", json!({})).map_err(BrowserError::Failed)?;
    cdp.call("Runtime.enable", json!({})).map_err(BrowserError::Failed)?;
    cdp.call("Emulation.setDeviceMetricsOverride", json!({"width": width, "height": 900, "deviceScaleFactor": 1, "mobile": false}))
        .map_err(BrowserError::Failed)?;
    cdp.call("Page.navigate", json!({"url": url})).map_err(BrowserError::Failed)?;
    cdp.wait_event("Page.loadEventFired", Duration::from_secs(25)).map_err(BrowserError::Failed)?;
    if wait_ms > 0 {
        std::thread::sleep(Duration::from_millis(wait_ms));
    }
    let value = cdp.evaluate(include_str!("capture.js")).map_err(BrowserError::Failed)?;
    let mut value = value;
    let height = value.get("height").and_then(Value::as_u64).unwrap_or(900).min(16_000);
    let mut assets = 0usize;
    let mut skipped = 0usize;
    let mut bytes = 0usize;
    let mut rasterized_text = 0usize;
    if let Some(nodes) = value.get_mut("nodes").and_then(Value::as_array_mut) {
        // A named font the app lacks would fall back and break the metrics. In a full copy those
        // runs become exact pixel clips; generic families use the app's own face and stay editable.
        for node in nodes.iter_mut() {
            if node.get("kind").and_then(Value::as_str) != Some("text") {
                continue;
            }
            let family = node.get("font").and_then(|f| f.get("family")).and_then(Value::as_str).unwrap_or("");
            if !family.is_empty() && !generic_family(family) && !figcraft_text::has_family(family) {
                node["kind"] = json!("hard");
                node["crop"] = json!(true);
                rasterized_text += 1;
            }
        }
        for node in nodes.iter_mut() {
            let crop = node.get("crop").and_then(Value::as_bool).unwrap_or(false);
            if !crop {
                continue;
            }
            if assets >= 120 || bytes >= 40 * 1024 * 1024 {
                skipped += 1;
                continue;
            }
            let id = node.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
            let x = node.get("x").and_then(Value::as_f64).unwrap_or(0.0).max(0.0);
            let y = node.get("y").and_then(Value::as_f64).unwrap_or(0.0).max(0.0);
            let w = node.get("w").and_then(Value::as_f64).unwrap_or(0.0).clamp(1.0, 16000.0);
            let h = node.get("h").and_then(Value::as_f64).unwrap_or(0.0).clamp(1.0, 16000.0);
            if y >= height as f64 {
                skipped += 1;
                continue;
            }
            let isolate = node.get("isolate").and_then(Value::as_bool).unwrap_or(false);
            if isolate {
                let _ = cdp.evaluate(&isolate_script(&id));
            }
            let scale = if w * h < 260_000.0 { 2.0 } else { 1.0 };
            let shot = cdp.call(
                "Page.captureScreenshot",
                json!({
                    "format": "png",
                    "captureBeyondViewport": true,
                    "clip": {"x": x, "y": y, "width": w, "height": h.min(height as f64 - y), "scale": scale}
                }),
            );
            if isolate {
                let _ = cdp.evaluate(RESTORE_SCRIPT);
            }
            match shot {
                Ok(shot) => {
                    if let Some(data) = shot.get("data").and_then(Value::as_str) {
                        bytes += data.len();
                        node["png"] = json!(data);
                        assets += 1;
                    } else {
                        skipped += 1;
                    }
                }
                Err(_) => skipped += 1,
            }
        }
    }
    value["assets"] = json!(assets);
    value["skipped"] = json!(skipped);
    value["rasterizedText"] = json!(rasterized_text);
    drop(cdp);
    drop(chrome);
    Ok(Captured { value, assets, skipped, rasterized_text })
}

fn isolate_script(id: &str) -> String {
    let id = id.replace('\\', "\\\\").replace('\'', "\\'");
    format!(
        "(() => {{ const el=document.querySelector('[data-ds-copy=\"{id}\"]'); if(!el) return false; window.__dsRestore=[]; for (const c of el.children) {{ window.__dsRestore.push([c,'visibility',c.style.visibility]); c.style.visibility='hidden'; }} window.__dsRestore.push([el,'color',el.style.color]); window.__dsRestore.push([el,'webkitTextFillColor',el.style.webkitTextFillColor]); el.style.color='transparent'; try {{ el.style.webkitTextFillColor='transparent'; }} catch (e) {{}} return true; }})()"
    )
}

const RESTORE_SCRIPT: &str = "(() => { for (const [el,key,val] of (window.__dsRestore||[])) { if (key==='webkitTextFillColor') el.style.webkitTextFillColor=val; else if (key==='visibility') el.style.visibility=val; else el.style.color=val; } window.__dsRestore=[]; return true; })()";

fn free_port() -> Result<u16, BrowserError> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| BrowserError::Failed(format!("port: {e}")))?;
    listener.local_addr().map(|addr| addr.port()).map_err(|e| BrowserError::Failed(format!("port: {e}")))
}

fn wait_ready(endpoint: &str, timeout: Duration) -> Result<(), BrowserError> {
    let started = Instant::now();
    while started.elapsed() < timeout {
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_millis(400))).build(),
        );
        if agent.get(&format!("{endpoint}/json/version")).call().is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(BrowserError::Failed("Chrome did not open its debugging port".into()))
}

fn new_target(endpoint: &str) -> Result<String, BrowserError> {
    let agent =
        ureq::Agent::new_with_config(ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(5))).build());
    let response = agent.put(&format!("{endpoint}/json/new")).send_empty().or_else(|_| agent.get(&format!("{endpoint}/json/new")).call());
    let response = response.map_err(|e| BrowserError::Failed(format!("new CDP target: {e}")))?;
    let body = response.into_body().read_to_string().map_err(|e| BrowserError::Failed(format!("new CDP target: {e}")))?;
    let value: Value = serde_json::from_str(&body).map_err(|e| BrowserError::Failed(format!("new CDP target: {e}")))?;
    value
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| BrowserError::Failed("CDP target has no WebSocket URL".into()))
}

fn generic_family(family: &str) -> bool {
    matches!(
        family.trim().to_ascii_lowercase().as_str(),
        "system-ui"
            | "-apple-system"
            | "blinkmacsystemfont"
            | "sans-serif"
            | "serif"
            | "monospace"
            | "cursive"
            | "fantasy"
            | "ui-sans-serif"
            | "ui-serif"
            | "ui-monospace"
    )
}

fn temp_dir() -> PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    std::env::temp_dir().join(format!("design-s-capture-{}-{nanos}", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs Chrome and network"]
    fn a_page_is_captured_with_text_and_layout() {
        let options = FetchOptions::default();
        let captured = capture("https://example.com", 1200, 0, &options).expect("a capture");
        assert!(captured.value["title"].as_str().is_some_and(|t| t.contains("Example Domain")), "{}", captured.value["title"]);
        let nodes = captured.value["nodes"].as_array().expect("nodes");
        assert!(nodes.iter().any(|n| n["kind"] == "text" && n["text"].as_str().is_some_and(|t| !t.trim().is_empty())));
        assert!(captured.value["height"].as_u64().unwrap_or(0) > 200);
    }
}

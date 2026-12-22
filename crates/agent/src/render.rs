//! A PNG of the current page or of selected layers, for `screenshot` (R15).
//!
//! The renderer is CPU-side, so the app, the CLI and the tests all see the same picture.

use base64::Engine as _;
use figcraft_doc::{Document, ExportFormat, NodeId};
use figcraft_engine::Session;
use serde_json::{Value, json};

/// Renders `ids` (the page when empty) at `scale` and encodes a PNG.
pub fn render_png(session: &Session, ids: &[NodeId], scale: f64) -> Result<Vec<u8>, String> {
    let ds = session.ds().map_err(|e| e.to_string())?;
    render_png_doc(&ds.doc, ds.page, ids, scale)
}

/// The same render from a document snapshot, so the app can render a screenshot on a background
/// thread without holding the live session on the UI thread.
pub fn render_png_doc(doc: &Document, page: NodeId, ids: &[NodeId], scale: f64) -> Result<Vec<u8>, String> {
    let bounds = if ids.is_empty() { doc.page_content_bounds(page) } else { doc.bounds_of(ids) };
    let bounds = bounds
        .ok_or_else(|| if ids.is_empty() { "the page is empty: nothing to render".to_string() } else { "the selection has no bounds".to_string() })?;
    let side = bounds.width().max(bounds.height()).max(1e-6);
    // A vision model downsizes anything past about 2k pixels, so rendering larger only costs
    // request bytes and time.
    let scale = scale.clamp(0.01, 2_048.0 / side);
    let view = figcraft_render::View {
        origin: (bounds.x0, bounds.y0),
        scale,
        width: (bounds.width() * scale).ceil().max(1.0) as u32,
        height: (bounds.height() * scale).ceil().max(1.0) as u32,
    };
    let pixmap = figcraft_render::render_view(doc, page, &view, &Default::default()).ok_or_else(|| "render failed".to_string())?;
    figcraft_render::encode_export(&pixmap, ExportFormat::Png, doc.color_profile)
}

/// The `screenshot` tool's envelope from a document snapshot: the same shape the session host
/// returns, with the picture as an image part the loop pulls out before it reaches the text.
pub fn screenshot_envelope(doc: &Document, page: NodeId, args: &Value) -> crate::tools::ToolEnvelope {
    use crate::tools::ToolEnvelope;
    use figcraft_engine::params::id_of;
    let ids: Vec<NodeId> = args
        .get("ids")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(id_of).collect::<Vec<_>>())
        .filter(|ids| !ids.is_empty())
        .or_else(|| args.get("node").and_then(id_of).map(|id| vec![id]))
        .unwrap_or_default();
    let scale = args.get("scale").and_then(Value::as_f64).unwrap_or(1.0);
    if scale <= 0.0 {
        return ToolEnvelope::err("invalid_params", "`scale` must be positive");
    }
    match render_png_doc(doc, page, &ids, scale) {
        Ok(bytes) => ToolEnvelope::ok(json!({
            "image": crate::provider::Image { media_type: "image/png".to_string(), data: base64::engine::general_purpose::STANDARD.encode(&bytes) },
            "bytes": bytes.len(),
            "scale": scale,
        })),
        Err(message) => ToolEnvelope::err("render_failed", message).with_hint("the frame may be empty or off-canvas; select a frame and try again"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use figcraft_engine::Session;
    use serde_json::json;

    #[test]
    fn a_page_renders_to_a_png() {
        let mut session = Session::new();
        session
            .execute("node.create", &json!({"type": "rectangle", "x": 0, "y": 0, "width": 40, "height": 20, "props": {"fill": "#ff0000"}}))
            .expect("create");
        let png = render_png(&session, &[], 1.0).expect("png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}

//! Layer rendering for `screenshot`.

use serde_json::{Value, json};

use crate::tools::ToolEnvelope;

use super::{SessionHost, id_of, ids_of, not_available};

impl SessionHost {
    pub(super) fn screenshot(&mut self, args: &Value) -> ToolEnvelope {
        let ids =
            ids_of(args.get("ids")).filter(|ids| !ids.is_empty()).or_else(|| args.get("node").and_then(id_of).map(|id| vec![id])).unwrap_or_default();
        let scale = args.get("scale").and_then(Value::as_f64).unwrap_or(1.0);
        if scale <= 0.0 {
            return ToolEnvelope::err("invalid_params", "`scale` must be positive");
        }
        let Some(renderer) = self.services.renderer.as_mut() else {
            return not_available("screenshot");
        };
        match renderer(&self.session, &ids, scale) {
            Ok(bytes) => ToolEnvelope::ok(json!({
                "image": crate::provider::Image { media_type: "image/png".to_string(), data: base64(&bytes) },
                "bytes": bytes.len(),
                "scale": scale,
            })),
            Err(message) => {
                ToolEnvelope::err("render_failed", message).with_hint("the frame may be empty or off-canvas; select a frame and try again")
            }
        }
    }
}

pub(super) fn base64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

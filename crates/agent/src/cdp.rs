//! Chrome DevTools Protocol over the local WebSocket: just the calls the site capture needs.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::ws::WebSocket;

pub struct Cdp {
    ws: WebSocket,
    next: u64,
    events: VecDeque<Value>,
}

impl Cdp {
    pub fn connect(ws_url: &str) -> Result<Self, String> {
        Ok(Self { ws: WebSocket::connect(ws_url)?, next: 1, events: VecDeque::new() })
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next;
        self.next += 1;
        let request = json!({"id": id, "method": method, "params": params});
        self.ws.send_text(&request.to_string())?;
        loop {
            let text = self.ws.read_text()?;
            let value: Value = serde_json::from_str(&text).map_err(|e| format!("CDP JSON: {e}"))?;
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = value.get("error") {
                    return Err(format!("CDP {method}: {}", error.get("message").and_then(Value::as_str).unwrap_or("error")));
                }
                return Ok(value.get("result").cloned().unwrap_or(Value::Null));
            }
            if value.get("method").is_some() {
                self.events.push_back(value);
            }
        }
    }

    pub fn wait_event(&mut self, method: &str, timeout: Duration) -> Result<Value, String> {
        let deadline = Instant::now() + timeout;
        loop {
            while let Some(event) = self.events.pop_front() {
                if event.get("method").and_then(Value::as_str) == Some(method) {
                    return Ok(event.get("params").cloned().unwrap_or(Value::Null));
                }
            }
            if Instant::now() >= deadline {
                return Err(format!("CDP did not send {method}"));
            }
            let text = self.ws.read_text()?;
            let value: Value = serde_json::from_str(&text).map_err(|e| format!("CDP JSON: {e}"))?;
            if value.get("method").is_some() {
                self.events.push_back(value);
            }
        }
    }

    /// Evaluates an expression with `awaitPromise` and returns the value. A JS exception is an error.
    pub fn evaluate(&mut self, expression: &str) -> Result<Value, String> {
        let result =
            self.call("Runtime.evaluate", json!({"expression": expression, "awaitPromise": true, "returnByValue": true, "userGesture": false}))?;
        if let Some(details) = result.get("exceptionDetails") {
            let text = details.get("text").and_then(Value::as_str).unwrap_or("JS exception");
            return Err(format!("CDP script failed: {text}"));
        }
        result.get("result").and_then(|r| r.get("value")).cloned().ok_or_else(|| "CDP returned no value".into())
    }
}

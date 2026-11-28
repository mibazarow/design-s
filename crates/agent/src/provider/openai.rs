//! An OpenAI-compatible provider over `ureq` (R13, R19, R32).
//!
//! `POST {base}/chat/completions` with `stream: true`; the response is read as server-sent events
//! and reported incrementally. Retries happen only before the first byte, and only for a connection
//! error, `429` and `5xx`; `Retry-After` is honoured.

use std::io::BufRead;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::sse::{SseItem, SseParser};
use super::{ChatRequest, EventSink, Provider, ProviderError, Secret, StreamEvent, scrub};

/// The default endpoint timeout: a request that produces no bytes for this long is abandoned.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Retries before the first byte (R32: up to 3 attempts in total).
const DEFAULT_ATTEMPTS: u32 = 3;

pub struct OpenAiProvider {
    base_url: String,
    api_key: Secret,
    agent: ureq::Agent,
    attempts: u32,
}

impl OpenAiProvider {
    /// `base_url` is the endpoint root (`https://api.openai.com/v1`); the client appends
    /// `/chat/completions`.
    pub fn new(base_url: impl Into<String>, api_key: Secret) -> Self {
        let config = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(REQUEST_TIMEOUT)).build();
        Self { base_url: base_url.into(), api_key, agent: ureq::Agent::new_with_config(config), attempts: DEFAULT_ATTEMPTS }
    }

    /// Overrides how many attempts a retryable failure gets (at least 1).
    pub fn with_attempts(mut self, attempts: u32) -> Self {
        self.attempts = attempts.max(1);
        self
    }

    pub fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }

    fn backoff(&self, attempt: u32) -> Duration {
        let base = 400u64.saturating_mul(1u64 << attempt.min(5));
        // A little jitter keeps parallel clients from retrying in lockstep.
        let jitter = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| u64::from(d.subsec_millis()) % 250).unwrap_or(0);
        Duration::from_millis(base.min(8_000) + jitter)
    }

    fn consume(&self, response: ureq::http::Response<ureq::Body>, sink: &mut dyn EventSink) -> Result<(), ProviderError> {
        let mut reader = std::io::BufReader::new(response.into_body().into_reader());
        let mut parser = SseParser::new();
        let mut line = String::new();
        let mut done = false;
        loop {
            if sink.cancelled() {
                return Err(ProviderError::Cancelled);
            }
            line.clear();
            let read = reader.read_line(&mut line).map_err(|e| ProviderError::Network(e.to_string()))?;
            if read == 0 {
                break;
            }
            match parser.push_line(&line) {
                Some(SseItem::Done) => {
                    if !done {
                        sink.event(StreamEvent::Done { finish_reason: None });
                    }
                    done = true;
                    break;
                }
                Some(SseItem::Data(data)) if !self.dispatch(&data, sink, &mut done)? => {
                    return Err(ProviderError::Cancelled);
                }
                Some(SseItem::Data(_)) | None => {}
            }
        }
        if let Some(SseItem::Data(data)) = parser.finish() {
            self.dispatch(&data, sink, &mut done)?;
        }
        Ok(())
    }

    fn dispatch(&self, data: &str, sink: &mut dyn EventSink, done: &mut bool) -> Result<bool, ProviderError> {
        let value: Value = serde_json::from_str(data).map_err(|e| ProviderError::Protocol(format!("chunk is not JSON: {e}")))?;
        if let Some(error) = value.get("error") {
            let message = error.get("message").and_then(Value::as_str).unwrap_or("provider error");
            return Err(ProviderError::Protocol(scrub(message, &self.api_key)));
        }
        if let Some(usage) = value.get("usage")
            && let (Some(prompt), Some(completion)) =
                (usage.get("prompt_tokens").and_then(Value::as_u64), usage.get("completion_tokens").and_then(Value::as_u64))
        {
            let event = StreamEvent::Usage {
                prompt_tokens: u32::try_from(prompt).unwrap_or(u32::MAX),
                completion_tokens: u32::try_from(completion).unwrap_or(u32::MAX),
            };
            if !sink.event(event) {
                return Ok(false);
            }
        }
        let Some(choice) = value.get("choices").and_then(|c| c.as_array()).and_then(|c| c.first()) else {
            return Ok(true);
        };
        let Some(delta) = choice.get("delta") else {
            return Ok(true);
        };
        if let Some(text) = delta.get("content").and_then(Value::as_str)
            && !text.is_empty()
            && !sink.event(StreamEvent::Text(text.to_string()))
        {
            return Ok(false);
        }
        if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str)
            && !reasoning.is_empty()
            && !sink.event(StreamEvent::Reasoning(reasoning.to_string()))
        {
            return Ok(false);
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (position, call) in calls.iter().enumerate() {
                let index = call.get("index").and_then(Value::as_u64).map_or(position, |n| usize::try_from(n).unwrap_or(position));
                let id = call.get("id").and_then(Value::as_str);
                let function = call.get("function");
                let name = function.and_then(|f| f.get("name")).and_then(Value::as_str);
                let arguments = function.and_then(|f| f.get("arguments")).and_then(Value::as_str).unwrap_or("");
                let event = StreamEvent::ToolCallDelta {
                    index,
                    id: id.map(str::to_string),
                    name: name.map(str::to_string),
                    arguments: arguments.to_string(),
                };
                if !sink.event(event) {
                    return Ok(false);
                }
            }
        }
        if let Some(finish) = choice.get("finish_reason").and_then(Value::as_str)
            && !*done
        {
            *done = true;
            if !sink.event(StreamEvent::Done { finish_reason: Some(finish.to_string()) }) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// One model an OpenAI-compatible endpoint lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: String,
    /// The context window the endpoint reported, when it reports one.
    pub context_window: Option<u64>,
    /// Whether the model accepts image input, when the endpoint says so.
    pub supports_vision: Option<bool>,
}

/// Lists the endpoint's models (`GET {base}/models`). Local providers are allowed: this is the
/// user's own endpoint, not a page fetched from the web.
pub fn list_models(base_url: &str, api_key: &Secret) -> Result<Vec<ModelInfo>, ProviderError> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let config = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(20))).build();
    let agent = ureq::Agent::new_with_config(config);
    let mut request = agent.get(&url).header("Accept", "application/json");
    if !api_key.is_empty() {
        request = request.header("Authorization", format!("Bearer {}", api_key.expose()));
    }
    let response = request.call().map_err(|e| ProviderError::Network(e.to_string()))?;
    let status = response.status().as_u16();
    let body = response.into_body().read_to_string().unwrap_or_default();
    if status == 401 || status == 403 {
        return Err(ProviderError::Auth);
    }
    if !(200..300).contains(&status) {
        return Err(ProviderError::Status { status, body: scrub(&body, api_key) });
    }
    let value: Value = serde_json::from_str(&body).map_err(|e| ProviderError::Protocol(format!("the model list is not JSON: {e}")))?;
    let data =
        value.get("data").and_then(Value::as_array).ok_or_else(|| ProviderError::Protocol("the endpoint did not return a model list".into()))?;
    let mut models: Vec<ModelInfo> = data
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?;
            Some(ModelInfo { id: id.to_string(), context_window: context_window_of(item), supports_vision: supports_vision_of(item) })
        })
        .collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models.dedup_by(|a, b| a.id == b.id);
    Ok(models)
}

/// Whether a model entry says it takes images: architecture modalities first, then the flat flags
/// some gateways use.
fn supports_vision_of(item: &Value) -> Option<bool> {
    if let Some(modalities) = item.pointer("/architecture/input_modalities").or_else(|| item.get("input_modalities"))
        && let Some(items) = modalities.as_array()
    {
        return Some(items.iter().any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("image"))));
    }
    for key in ["supports_vision", "vision"] {
        if let Some(value) = item.get(key).and_then(Value::as_bool) {
            return Some(value);
        }
    }
    item.get("capabilities").and_then(Value::as_array).map(|items| items.iter().any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("vision"))))
}

/// The context window a provider's model entry reports, across the shapes in use.
fn context_window_of(item: &Value) -> Option<u64> {
    const KEYS: [&str; 8] =
        ["context_length", "context_window", "max_context_length", "max_model_len", "max_input_tokens", "context_size", "n_ctx", "n_ctx_train"];
    for key in KEYS {
        if let Some(n) = item.get(key).and_then(Value::as_u64) {
            return Some(n);
        }
    }
    for (outer, inner) in [("meta", "n_ctx_train"), ("meta", "context_length"), ("top_provider", "context_length")] {
        if let Some(n) = item.get(outer).and_then(|m| m.get(inner)).and_then(Value::as_u64) {
            return Some(n);
        }
    }
    None
}

impl Provider for OpenAiProvider {
    fn stream(&self, request: &ChatRequest, sink: &mut dyn EventSink) -> Result<(), ProviderError> {
        let body = request.to_wire();
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            if sink.cancelled() {
                return Err(ProviderError::Cancelled);
            }
            let result = self
                .agent
                .post(&self.endpoint())
                .header("Authorization", format!("Bearer {}", self.api_key.expose()))
                .header("Content-Type", "application/json")
                .header("Accept", "text/event-stream")
                .send_json(&body);
            match result {
                Ok(response) => {
                    let status = response.status().as_u16();
                    if (200..300).contains(&status) {
                        return self.consume(response, sink);
                    }
                    let retry_after = retry_after_secs(&response);
                    let detail = response.into_body().read_to_string().unwrap_or_default();
                    let detail = scrub(&detail, &self.api_key);
                    if status == 401 || status == 403 {
                        return Err(ProviderError::Auth);
                    }
                    let error = if status == 429 {
                        ProviderError::RateLimited { retry_after_secs: retry_after }
                    } else {
                        ProviderError::Status { status, body: detail }
                    };
                    if error.retryable() && attempt < self.attempts {
                        std::thread::sleep(retry_after.map(Duration::from_secs).unwrap_or_else(|| self.backoff(attempt)));
                        continue;
                    }
                    return Err(error);
                }
                Err(error) => {
                    let mapped = map_transport(&error);
                    if mapped.retryable() && attempt < self.attempts {
                        std::thread::sleep(self.backoff(attempt));
                        continue;
                    }
                    return Err(mapped);
                }
            }
        }
    }
}

fn retry_after_secs(response: &ureq::http::Response<ureq::Body>) -> Option<u64> {
    response.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse().ok())
}

fn map_transport(error: &ureq::Error) -> ProviderError {
    match error {
        ureq::Error::Timeout(_) => ProviderError::Network("the request timed out".into()),
        ureq::Error::HostNotFound => ProviderError::Network("host not found".into()),
        ureq::Error::Io(e) => ProviderError::Network(e.to_string()),
        other => ProviderError::Network(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolCallAssembler;

    #[test]
    fn models_and_context_windows_are_read() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        let body = r#"{"data":[{"id":"b-model","context_length":200000,"supports_vision":true},{"id":"a-model","meta":{"n_ctx_train":131072},"architecture":{"input_modalities":["text","image"]}},{"id":"c-model","architecture":{"input_modalities":["text"]}}]}"#;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let body = body.to_string();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let models = list_models(&format!("http://127.0.0.1:{port}"), &Secret::default()).expect("models");
        assert_eq!(models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["a-model", "b-model", "c-model"]);
        assert_eq!(models[0].context_window, Some(131_072), "meta.n_ctx_train");
        assert_eq!(models[1].context_window, Some(200_000), "context_length");
        assert_eq!(models[2].context_window, None);
        assert_eq!(models[0].supports_vision, Some(true), "architecture modalities");
        assert_eq!(models[1].supports_vision, Some(true), "supports_vision flag");
        assert_eq!(models[2].supports_vision, Some(false), "text only");
    }

    #[test]
    fn endpoint_trims_a_trailing_slash() {
        let p = OpenAiProvider::new("https://api.example.com/v1/", Secret::new("k"));
        assert_eq!(p.endpoint(), "https://api.example.com/v1/chat/completions");
    }

    #[test]
    fn tool_call_fragments_assemble_by_index() {
        let mut a = ToolCallAssembler::new();
        a.push(0, Some("call_1"), Some("get_node"), "");
        a.push(0, None, None, "{\"id\":");
        a.push(0, None, None, "7}");
        let calls = a.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].name, "get_node");
        assert_eq!(calls[0].arguments, "{\"id\":7}");
    }

    #[test]
    fn a_call_without_a_name_is_dropped() {
        let mut a = ToolCallAssembler::new();
        a.push(0, Some("call_1"), None, "{\"id\":");
        assert!(a.finish().is_empty());
    }
}

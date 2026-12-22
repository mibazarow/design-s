//! The model transport (R13, R19, R32).
//!
//! A provider is isolated behind [`Provider`], so the run loop and its tests never touch the
//! network. The one shipped implementation is [`OpenAiProvider`], which speaks the OpenAI-compatible
//! `POST {base}/chat/completions` streaming protocol.

pub mod openai;
pub mod profiles;
pub mod secret;
mod sse;

pub use openai::{ModelInfo, OpenAiProvider, list_models};
pub use profiles::{Profile, ProfileError, Profiles};
pub use secret::{Secret, mask, scrub};

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Who wrote a message.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    #[default]
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An image attached to a message (R15, R27.2). Only sent when the profile supports vision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    /// `image/png`, `image/jpeg`, …
    pub media_type: String,
    /// Base64-encoded bytes.
    pub data: String,
}

/// One tool call the model asked for.
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-assigned id; every tool result must quote it (R4.5).
    pub id: String,
    pub name: String,
    /// JSON text as the model produced it; parsed only at execution time.
    pub arguments: String,
}

/// A message in the append-only transcript.
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Message {
    pub role: Role,
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    /// Set on a `tool` message: the call it answers.
    pub tool_call_id: Option<String>,
    pub images: Vec<Image>,
}

impl Message {
    pub fn system(text: impl Into<String>) -> Self {
        Self { role: Role::System, text: text.into(), ..Self::default() }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self { role: Role::User, text: text.into(), ..Self::default() }
    }

    pub fn user_with_images(text: impl Into<String>, images: Vec<Image>) -> Self {
        Self { role: Role::User, text: text.into(), images, ..Self::default() }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self { role: Role::Assistant, text: text.into(), ..Self::default() }
    }

    pub fn assistant_calls(text: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self { role: Role::Assistant, text: text.into(), tool_calls, ..Self::default() }
    }

    pub fn tool_result(call: &ToolCall, text: impl Into<String>) -> Self {
        Self { role: Role::Tool, text: text.into(), tool_call_id: Some(call.id.clone()), ..Self::default() }
    }

    /// A message that answers a call that never produced a result (R4.5 layer 2).
    pub fn cancelled_result(call_id: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            text: r#"{"ok":false,"data":null,"error":{"code":"cancelled","message":"The call did not complete."}}
Hint: the run was interrupted; re-read the document before retrying."#
                .to_string(),
            tool_call_id: Some(call_id.into()),
            ..Self::default()
        }
    }

    pub fn is_tool_call_message(&self) -> bool {
        self.role == Role::Assistant && !self.tool_calls.is_empty()
    }

    /// A stable key for pair sanitising and loop detection.
    pub fn fingerprint(&self) -> String {
        let calls: Vec<(&str, &str)> = self.tool_calls.iter().map(|c| (c.name.as_str(), c.arguments.as_str())).collect();
        format!("{}|{}|{:?}|{:?}", self.role.as_str(), self.text, calls, self.tool_call_id)
    }
}

/// A tool schema sent to the model.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    /// JSON Schema for the arguments object.
    pub parameters: Value,
}

/// One model request, assembled from the transcript projection.
#[derive(Clone, Debug, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    /// Shared so the same schema set is not rebuilt and cloned on every step of a turn.
    pub tools: Arc<Vec<ToolSchema>>,
    pub temperature: Option<f32>,
    /// Cap on the answer; the provider's own default applies when `None`.
    pub max_tokens: Option<u32>,
}

impl ChatRequest {
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> Self {
        Self { model: model.into(), messages, tools: Arc::new(Vec::new()), temperature: None, max_tokens: None }
    }

    /// The OpenAI wire shape. Only fields this application sets are emitted; unknown provider
    /// fields are never sent, because strict gateways answer 400 (R13).
    pub fn to_wire(&self) -> Value {
        let messages: Vec<Value> = self.messages.iter().map(message_to_wire).collect();
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
        });
        if let Some(t) = self.temperature
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("temperature".to_string(), json!(t));
        }
        if let Some(m) = self.max_tokens
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("max_tokens".to_string(), json!(m));
        }
        if !self.tools.is_empty()
            && let Some(obj) = body.as_object_mut()
        {
            let tools: Vec<Value> = self
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    })
                })
                .collect();
            obj.insert("tools".to_string(), Value::Array(tools));
        }
        body
    }
}

fn message_to_wire(m: &Message) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("role".to_string(), json!(m.role.as_str()));
    if m.images.is_empty() {
        obj.insert("content".to_string(), json!(m.text));
    } else {
        let mut parts = Vec::new();
        if !m.text.is_empty() {
            parts.push(json!({"type": "text", "text": m.text}));
        }
        for image in &m.images {
            parts.push(json!({
                "type": "image_url",
                "image_url": {"url": format!("data:{};base64,{}", image.media_type, image.data)}
            }));
        }
        obj.insert("content".to_string(), Value::Array(parts));
    }
    if !m.tool_calls.is_empty() {
        let calls: Vec<Value> = m
            .tool_calls
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "type": "function",
                    "function": {"name": c.name, "arguments": c.arguments}
                })
            })
            .collect();
        obj.insert("tool_calls".to_string(), Value::Array(calls));
    }
    if let Some(id) = &m.tool_call_id {
        obj.insert("tool_call_id".to_string(), json!(id));
    }
    Value::Object(obj)
}

/// One event from a streaming response.
#[derive(Clone, Debug, PartialEq)]
pub enum StreamEvent {
    Text(String),
    /// Provider "thinking" content, kept apart from the answer (some gateways send it).
    Reasoning(String),
    /// A fragment of a tool call; `index` groups the fragments of one call (R32).
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
    Usage {
        prompt_tokens: u32,
        completion_tokens: u32,
    },
    Done {
        finish_reason: Option<String>,
    },
}

/// Assembles the tool-call fragments a stream delivers into whole calls.
///
/// OpenAI-compatible endpoints split a call across chunks: the first carries `id` and the name,
/// every later one carries another piece of the JSON arguments (R32). The assembler is pure so the
/// rule that an unfinished call never runs can be tested without a socket.
#[derive(Default)]
pub struct ToolCallAssembler {
    slots: Vec<ToolCall>,
}

impl ToolCallAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, index: usize, id: Option<&str>, name: Option<&str>, arguments: &str) {
        while self.slots.len() <= index {
            self.slots.push(ToolCall::default());
        }
        if let Some(slot) = self.slots.get_mut(index) {
            if let Some(id) = id
                && slot.id.is_empty()
            {
                slot.id = id.to_string();
            }
            if let Some(name) = name
                && slot.name.is_empty()
            {
                slot.name = name.to_string();
            }
            slot.arguments.push_str(arguments);
        }
    }

    /// Calls whose name arrived. A call without a name is a half call and is dropped (R32).
    pub fn finish(self) -> Vec<ToolCall> {
        self.slots.into_iter().filter(|c| !c.name.is_empty()).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.iter().all(|c| c.name.is_empty())
    }
}

/// Where a provider writes stream events. Returning `false` cancels the request between chunks.
pub trait EventSink {
    fn event(&mut self, event: StreamEvent) -> bool;
    fn cancelled(&self) -> bool {
        false
    }
}

/// A model transport. Implementations must not panic and must return [`ProviderError`].
pub trait Provider {
    /// Sends `request` and reports events to `sink` until it returns `false`, the stream ends or
    /// an error occurs.
    fn stream(&self, request: &ChatRequest, sink: &mut dyn EventSink) -> Result<(), ProviderError>;
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("network error: {0}")]
    Network(String),
    #[error("provider answered HTTP {status}: {body}")]
    Status { status: u16, body: String },
    #[error("authentication failed (check the API key)")]
    Auth,
    #[error("provider sent an unexpected response: {0}")]
    Protocol(String),
    #[error("request cancelled")]
    Cancelled,
    #[error("the request does not fit the context window: {needed} tokens needed, {available} available")]
    ContextOverflow { needed: u64, available: u64 },
    #[error("the model does not support tool calls; choose another model in the profile (R13)")]
    NoToolSupport,
    #[error("rate limited; retry after {retry_after_secs:?} seconds")]
    RateLimited { retry_after_secs: Option<u64> },
}

impl ProviderError {
    /// Whether the request may be retried before the first byte (R32).
    pub fn retryable(&self) -> bool {
        match self {
            ProviderError::Network(_) | ProviderError::RateLimited { .. } => true,
            ProviderError::Status { status, .. } => *status == 429 || (500..600).contains(status),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_omits_unset_fields_and_unknown_provider_fields() {
        let req = ChatRequest::new("m", vec![Message::user("hi")]);
        let wire = req.to_wire();
        let obj = wire.as_object().expect("object");
        assert!(obj.get("temperature").is_none());
        assert!(obj.get("max_tokens").is_none());
        assert!(obj.get("tools").is_none());
        assert_eq!(obj.get("stream"), Some(&json!(true)));
        assert_eq!(obj.get("model"), Some(&json!("m")));
    }

    #[test]
    fn tool_result_carries_the_call_id() {
        let call = ToolCall { id: "c1".into(), name: "get_node".into(), arguments: "{}".into() };
        let msg = Message::tool_result(&call, "{}");
        let wire = message_to_wire(&msg);
        assert_eq!(wire["role"], "tool");
        assert_eq!(wire["tool_call_id"], "c1");
    }

    #[test]
    fn images_become_content_parts() {
        let msg = Message::user_with_images("look", vec![Image { media_type: "image/png".into(), data: "AAA".into() }]);
        let wire = message_to_wire(&msg);
        let parts = wire["content"].as_array().expect("parts");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,AAA");
    }
}

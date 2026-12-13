//! The whole cycle, headless: a model request, a tool call that edits a real document, the result
//! the model sees, and the turn ending. No network and no window.

use std::collections::VecDeque;
use std::sync::Mutex;

use figcraft_agent::context::Budget;
use figcraft_agent::provider::{ChatRequest, EventSink, Message, Provider, ProviderError, StreamEvent};
use figcraft_agent::run::{AgentLoop, RunConfig, RunOutcome, system_with_skills};
use figcraft_agent::skills::SkillLibrary;
use figcraft_agent::tools::{SessionHost, default_registry};
use figcraft_engine::Session;
use serde_json::{Value, json};

/// A provider that replays a scripted turn and records every request it was given.
struct Scripted {
    responses: Mutex<VecDeque<Vec<StreamEvent>>>,
    requests: Mutex<Vec<ChatRequest>>,
}

impl Scripted {
    fn new(responses: Vec<Vec<StreamEvent>>) -> Self {
        Self { responses: Mutex::new(responses.into()), requests: Mutex::new(Vec::new()) }
    }

    fn requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().map(|r| r.clone()).unwrap_or_default()
    }
}

impl Provider for Scripted {
    fn stream(&self, request: &ChatRequest, sink: &mut dyn EventSink) -> Result<(), ProviderError> {
        if let Ok(mut requests) = self.requests.lock() {
            requests.push(request.clone());
        }
        let events = self.responses.lock().ok().and_then(|mut q| q.pop_front()).unwrap_or_default();
        for event in events {
            if !sink.event(event) {
                return Err(ProviderError::Cancelled);
            }
        }
        Ok(())
    }
}

fn call(id: &str, name: &str, arguments: Value) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCallDelta { index: 0, id: Some(id.into()), name: Some(name.into()), arguments: arguments.to_string() },
        StreamEvent::Done { finish_reason: Some("tool_calls".into()) },
    ]
}

fn answer(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::Text(text.into()),
        StreamEvent::Usage { prompt_tokens: 1_200, completion_tokens: 40 },
        StreamEvent::Done { finish_reason: Some("stop".into()) },
    ]
}

fn config() -> RunConfig {
    RunConfig { model: "test-model".into(), vision: true, ..RunConfig::default() }
}

#[test]
fn a_turn_creates_a_layer_in_the_open_document_and_reports_it() {
    let provider = Scripted::new(vec![
        call("c1", "create_node", json!({"type": "rectangle", "x": 40, "y": 40, "width": 240, "height": 120, "name": "Hero"})),
        call("c2", "set_properties", json!({"props": {"fill": "#0f62fe"}})),
        // R15: after editing, look at the result before reporting.
        call("c3", "screenshot", json!({"scale": 1.0})),
        answer("Added a blue hero card and checked the screenshot."),
    ]);
    let mut host = SessionHost::new(Session::new()).with_renderer(Box::new(|_session, _ids, _scale| Ok(vec![0x89, b'P', b'N', b'G'])));
    let system = system_with_skills(&SkillLibrary::embedded(), "make a hero card");
    let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), system, Budget::for_window(128_000), config());
    agent.transcript_mut().push(Message::user("make a hero card"));

    let outcome = agent.run();
    assert_eq!(outcome, RunOutcome::Done { steps: 4 }, "{outcome:?}");

    // The journal holds the estimate against the provider's fact, and every tool result is paired.
    let (journal_len, actual, ratio, messages) = {
        let journal = agent.journal();
        let last = journal.entries().last().expect("an entry");
        (journal.len(), last.actual_prompt_tokens, last.actual_over_estimate(), agent.transcript().messages())
    };
    assert_eq!(journal_len, 4);
    assert_eq!(actual, Some(1_200));
    assert!(ratio.is_some());
    assert!(messages.iter().any(|m| m.role == figcraft_agent::provider::Role::Tool && m.text.contains("\"ok\":true")));
    assert!(!messages.iter().any(|m| m.text.contains("iVBORw")), "the screenshot's bytes are not pasted into the text");
    for message in &messages {
        if message.is_tool_call_message() {
            for call in &message.tool_calls {
                assert!(messages.iter().any(|m| m.tool_call_id.as_deref() == Some(call.id.as_str())), "call {} has no result", call.id);
            }
        }
    }
    drop(agent);

    // The document really changed: the layer is there, named and filled.
    let (name, has_fill) = {
        let doc = host.session().doc().expect("a document");
        let node =
            doc.pages.iter().filter_map(|p| doc.node(*p)).flat_map(|p| p.children.clone()).find_map(|id| doc.node(id)).expect("the created layer");
        (node.name.clone(), !node.fills.is_empty())
    };
    assert_eq!(name, "Hero");
    assert!(has_fill, "the fill was applied");

    // The system prompt carries the skill index, and the request has tool schemas.
    let requests = provider.requests();
    let first = requests.first().expect("a request");
    assert!(first.messages[0].text.contains("SKILL INDEX"));
    assert!(first.tools.iter().any(|t| t.name == "create_node"));
    assert!(
        requests.iter().skip(1).any(|request| request.messages.iter().any(|m| !m.images.is_empty())),
        "the screenshot image is attached to the request after it"
    );
}

#[test]
fn a_stale_node_is_a_not_found_the_model_can_recover_from() {
    let provider = Scripted::new(vec![call("c1", "get_node", json!({"id": 999_999})), answer("That layer is gone; I re-read the document.")]);
    let mut host = SessionHost::new(Session::new());
    let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
    agent.transcript_mut().push(Message::user("edit the old card"));
    assert_eq!(agent.run(), RunOutcome::Done { steps: 2 });
    let tool = agent.transcript().entries().iter().find(|e| e.message.role == figcraft_agent::provider::Role::Tool).expect("a result");
    assert!(tool.message.text.contains("not_found"));
    assert!(tool.message.text.contains("Hint:"));
}

#[test]
fn the_agent_never_loads_a_manual_only_skill_on_its_own() {
    let provider = Scripted::new(vec![call("c1", "skill_read", json!({"name": "plugin87/ship"})), answer("That skill needs your go-ahead.")]);
    let mut host = SessionHost::new(Session::new());
    let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
    agent.transcript_mut().push(Message::user("prepare a release"));
    assert_eq!(agent.run(), RunOutcome::Done { steps: 2 });
    let tool_text = agent
        .transcript()
        .entries()
        .iter()
        .find(|e| e.message.role == figcraft_agent::provider::Role::Tool)
        .map(|e| e.message.text.clone())
        .expect("a result");
    assert!(tool_text.contains("manual_only"));
}

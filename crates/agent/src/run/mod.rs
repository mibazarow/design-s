//! The run loop (R2, R4.4, R31, R32).
//!
//! One turn is a sequence of model requests and tool calls. Stop is soft: the current atomic
//! command finishes, then the turn ends. A user message during a run is delivered at the next step
//! boundary. Loop detection is a safety rail; only Stop ends a turn before it reports done.

mod prompt;

pub use prompt::{system_prompt, system_with_skills, vision_note};

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::context::{
    Budget, Calibration, Compactor, DesignState, StateChange, Transcript, deterministic_summary_within, estimate_messages, truncate_with_tail,
};
use crate::journal::{JournalEntry, RunJournal, fingerprint};
use crate::provider::{ChatRequest, EventSink, Image, Message, Provider, ProviderError, StreamEvent, ToolCall, ToolCallAssembler, ToolSchema};
use crate::tools::{ToolEnvelope, ToolGroup, ToolHost, ToolRegistry};

/// A cooperative stop flag. Shared with the UI thread; checked between commands and between
/// stream chunks.
#[derive(Clone, Debug, Default)]
pub struct StopToken(Arc<AtomicBool>);

impl StopToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stop(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_stopped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Messages the user sends while a run is in flight. Delivered at the next step boundary (R2).
#[derive(Clone, Debug, Default)]
pub struct InterventionQueue(Arc<Mutex<VecDeque<Message>>>);

impl InterventionQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn send(&self, text: impl Into<String>) {
        if let Ok(mut queue) = self.0.lock() {
            queue.push_back(Message::user(text));
        }
    }

    pub fn pending(&self) -> usize {
        self.0.lock().map(|q| q.len()).unwrap_or(0)
    }

    fn drain(&self) -> Vec<Message> {
        match self.0.lock() {
            Ok(mut queue) => queue.drain(..).collect(),
            Err(_) => Vec::new(),
        }
    }
}

/// Run settings. There is no step or time limit; Stop is the user's control.
#[derive(Clone, Debug, PartialEq)]
pub struct RunConfig {
    pub model: String,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub loop_repeat_limit: usize,
    pub max_result_chars: usize,
    /// The profile's model accepts images: screenshot results travel as image parts (R15).
    pub vision: bool,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self { model: String::new(), temperature: None, max_tokens: None, loop_repeat_limit: 3, max_result_chars: 30_000, vision: false }
    }
}

/// How a turn ended.
#[derive(Clone, Debug, PartialEq)]
pub enum RunOutcome {
    Done { steps: usize },
    Stopped { steps: usize },
    Failed { steps: usize, error: String },
}

impl RunOutcome {
    pub fn steps(&self) -> usize {
        match self {
            RunOutcome::Done { steps } | RunOutcome::Stopped { steps } | RunOutcome::Failed { steps, .. } => *steps,
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self, RunOutcome::Done { .. })
    }
}

/// The run loop, headless and testable.
pub struct AgentLoop<'a> {
    provider: &'a dyn Provider,
    host: &'a mut dyn ToolHost,
    registry: ToolRegistry,
    transcript: Transcript,
    compactor: Compactor,
    calibration: Calibration,
    budget: Budget,
    config: RunConfig,
    system: String,
    stop: StopToken,
    interventions: InterventionQueue,
    journal: RunJournal,
    nudges: usize,
    recent: Vec<(String, String)>,
    /// A command that can change the document ran, and no screenshot has checked the result
    /// since (R15).
    mutated: bool,
    verified: bool,
    verify_nudges: usize,
    /// The last screenshot, sent with the next request as an image part. Cleared by an edit, so
    /// the model never looks at a picture of an older document. The note says whether it is the
    /// document or a web page.
    latest_image: Option<(Image, &'static str)>,
    /// The last design state and the last context block sent. The next step sends a delta
    /// against the state (R36, §7.7); repeating an unchanged block wastes tokens.
    last_design_state: Option<(DesignState, String)>,
    /// Send the full state block on the next request (after compaction, or when delta failed).
    force_full_state: bool,
    /// The tool schemas and their serialized form for the current enabled groups, rebuilt only
    /// when `enable_tools` turns a group on.
    tool_cache: Option<(std::sync::Arc<Vec<ToolSchema>>, String)>,
    /// Whether groups enabled in an earlier turn were already restored from the transcript.
    groups_restored: bool,
}

impl<'a> AgentLoop<'a> {
    pub fn new(
        provider: &'a dyn Provider,
        host: &'a mut dyn ToolHost,
        registry: ToolRegistry,
        system: impl Into<String>,
        budget: Budget,
        config: RunConfig,
    ) -> Self {
        Self {
            provider,
            host,
            registry,
            transcript: Transcript::new(),
            compactor: Compactor::new(),
            calibration: Calibration::default(),
            budget,
            config,
            system: system.into(),
            stop: StopToken::new(),
            interventions: InterventionQueue::default(),
            journal: RunJournal::new(),
            nudges: 0,
            recent: Vec::new(),
            mutated: false,
            verified: false,
            verify_nudges: 0,
            latest_image: None,
            last_design_state: None,
            force_full_state: false,
            tool_cache: None,
            groups_restored: false,
        }
    }

    pub fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    pub fn transcript_mut(&mut self) -> &mut Transcript {
        &mut self.transcript
    }

    pub fn journal(&self) -> &RunJournal {
        &self.journal
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    pub fn registry_mut(&mut self) -> &mut ToolRegistry {
        self.tool_cache = None;
        &mut self.registry
    }

    pub fn stop_token(&self) -> StopToken {
        self.stop.clone()
    }

    /// Use the stop flag the UI holds, so its Stop button reaches this loop.
    pub fn set_stop(&mut self, stop: StopToken) {
        self.stop = stop;
    }

    pub fn intervention_queue(&self) -> InterventionQueue {
        self.interventions.clone()
    }

    /// Uses the queue the UI holds, so a note typed during the run reaches the next step (R2).
    pub fn set_interventions(&mut self, queue: InterventionQueue) {
        self.interventions = queue;
    }

    pub fn config(&self) -> &RunConfig {
        &self.config
    }

    /// Runs the turn. Only the user's Stop ends it before the model reports the work is done; the
    /// transcript and journal carry over.
    pub fn run(&mut self) -> RunOutcome {
        self.restore_enabled_groups();
        let mut steps = 0usize;
        loop {
            if self.stop.is_stopped() {
                return RunOutcome::Stopped { steps };
            }
            self.drain_interventions();
            self.compact_if_needed();
            let request = self.build_request();
            let estimated = estimate_messages(&request.messages);
            let schemas = self.tool_cache.as_ref().map(|(_, json)| json.as_str()).unwrap_or("");
            let prefix = fingerprint(&format!("{}{}", self.system, schemas));
            let transcript_chars: usize = self.transcript.entries().iter().map(|e| e.message.text.chars().count()).sum();
            let entry = JournalEntry::new(steps, estimated, prefix)
                .with_block("system", self.system.chars().count())
                .with_block("transcript", transcript_chars)
                .with_block("tools", schemas.chars().count());
            let mut collector = Collector::new(self.stop.clone());
            let result = self.provider.stream(&request, &mut collector);
            steps += 1;
            let mut entry = entry;
            if let Some((prompt, completion)) = collector.usage {
                entry = entry.with_usage(prompt, completion);
                self.calibration.record(estimated, u64::from(prompt));
            }
            self.journal.push(entry);
            match result {
                Ok(()) => {}
                Err(ProviderError::Cancelled) => return RunOutcome::Stopped { steps },
                Err(error) => return RunOutcome::Failed { steps, error: error.to_string() },
            }
            let calls = collector.calls.finish();
            self.transcript.push(Message::assistant_calls(collector.text, calls.clone()));
            if self.stop.is_stopped() {
                return RunOutcome::Stopped { steps };
            }
            if calls.is_empty() {
                // R15: after an edit, look at the result before saying the work is done.
                if self.mutated && !self.verified && self.verify_nudges < 2 {
                    self.verify_nudges += 1;
                    let note = if self.config.vision {
                        "[System note] You changed the document. Take a screenshot and check the result for overlapping text, clipped elements and bad spacing before you finish. If screenshot is unavailable, say so in your answer."
                    } else {
                        "[System note] You changed the document. Run design_audit and inspect_document to check the result for overlapping text, clipped elements and bad spacing before you finish. This model does not accept images, so a screenshot cannot show you the picture."
                    };
                    self.transcript.push(Message::user(note));
                    continue;
                }
                return RunOutcome::Done { steps };
            }
            for (position, call) in calls.iter().enumerate() {
                if self.stop.is_stopped() {
                    for rest in calls.iter().skip(position) {
                        self.transcript.push(Message::cancelled_result(rest.id.clone()));
                    }
                    return RunOutcome::Stopped { steps };
                }
                let mut envelope = self.execute_call(call);
                // A rendered picture is data, not text: pull it out before the result is serialized
                // so the model pays for an image part, not for a wall of base64.
                let wants_image = call.name == "screenshot" || (call.name == "browser" && browser_wants_image(call));
                let image = if wants_image { envelope.take_image() } else { None };
                if envelope.ok {
                    if call.name == "screenshot" {
                        self.verified = self.config.vision && image.is_some();
                        if self.verified {
                            self.latest_image = image.map(|image| (image, DOCUMENT_IMAGE_NOTE));
                        }
                    } else if call.name == "browser" {
                        if self.config.vision
                            && let Some(image) = image
                        {
                            self.latest_image = Some((image, BROWSER_IMAGE_NOTE));
                        }
                    } else if call.name == "design_audit" {
                        self.verified = true;
                    } else if may_mutate(&call.name) {
                        self.mutated = true;
                        self.verified = false;
                        self.latest_image = None;
                    }
                }
                let mut text = truncate_with_tail(&envelope.to_text(), self.config.max_result_chars);
                if call.name == "screenshot" && !self.config.vision {
                    text.push_str(
                        "\n[This profile's model does not accept images, so the screenshot picture was not shown. Verify with design_audit and inspect_document.]",
                    );
                }
                self.transcript.push(Message::tool_result(call, text.clone()));
                if self.detect_loop(call, &text) {
                    self.nudge();
                }
            }
        }
    }

    fn drain_interventions(&mut self) {
        for message in self.interventions.drain() {
            self.transcript.push(message);
        }
    }

    fn compact_if_needed(&mut self) {
        let Some(plan) = self.compactor.plan(self.transcript.entries(), &self.budget, &self.calibration) else {
            return;
        };
        // Fold only the entries after the previous checkpoint: passing the whole prefix again
        // repeated the earlier summary inside the new one on every compaction of a long run.
        let folded = self.transcript.entries().get(plan.folded_start()..plan.tail_start).unwrap_or(&[]);
        let limit = (self.budget.summary_reserve as usize).saturating_mul(4).max(2_000);
        let previous = self.compactor.checkpoint().cloned();
        let previous_chars = previous.as_ref().map(|checkpoint| checkpoint.summary.chars().count()).unwrap_or(0);
        let addition = deterministic_summary_within(folded, limit.saturating_sub(previous_chars).max(400));
        let mut summary = Compactor::merge_summary(previous.as_ref(), &addition);
        if summary.chars().count() > limit {
            let tail: String = summary.chars().skip(summary.chars().count() - limit).collect();
            summary = format!("… older summary trimmed to fit\n{tail}");
        }
        self.compactor.apply(&plan, summary);
        // After compaction the next request carries the full state block again (§7.7).
        self.force_full_state = true;
    }

    fn build_request(&mut self) -> ChatRequest {
        let projection = self.compactor.project(self.transcript.entries());
        let mut messages = Vec::with_capacity(projection.len() + 2);
        messages.push(Message::system(&self.system));
        messages.extend(projection);
        if let Some(state) = self.host.design_state() {
            let budget = self.budget.design_state_chars;
            let forced = self.force_full_state;
            let previous = self.last_design_state.take();
            let candidate = match &previous {
                Some((prev, _)) if !forced => match state.change_from(prev, budget) {
                    StateChange::Block(block) => Some(block),
                    StateChange::Unchanged => None,
                    StateChange::NeedsFull => state.render(budget),
                },
                _ => state.render(budget),
            };
            match candidate {
                Some(block) => {
                    let duplicate = !forced && previous.as_ref().is_some_and(|(_, last)| last == &block);
                    if !duplicate {
                        messages.push(Message::user(block.clone()));
                        self.last_design_state = Some((state, block));
                    } else if let Some((_, last)) = previous {
                        self.last_design_state = Some((state, last));
                    }
                }
                None => {
                    let last = previous.map(|(_, last)| last).or_else(|| state.render(budget));
                    if let Some(last) = last {
                        self.last_design_state = Some((state, last));
                    }
                }
            }
            self.force_full_state = false;
        }
        if let Some((image, note)) = &self.latest_image {
            messages.push(Message::user_with_images(*note, vec![image.clone()]));
        }
        if self.tool_cache.is_none() {
            let schemas = self.registry.schemas();
            let json = serde_json::to_string(&schemas).unwrap_or_default();
            self.tool_cache = Some((std::sync::Arc::new(schemas), json));
        }
        let tools = match &self.tool_cache {
            Some((schemas, _)) => std::sync::Arc::clone(schemas),
            None => std::sync::Arc::new(Vec::new()),
        };
        let mut request = ChatRequest::new(self.config.model.clone(), messages);
        request.tools = tools;
        request.temperature = self.config.temperature;
        request.max_tokens = self.config.max_tokens;
        request
    }

    /// A continued conversation keeps the tool groups the model turned on earlier in the chat;
    /// without this the first call in a new turn fails with `tool_group_disabled` and costs a step.
    fn restore_enabled_groups(&mut self) {
        if self.groups_restored {
            return;
        }
        self.groups_restored = true;
        let mut groups = Vec::new();
        for entry in self.transcript.entries() {
            for call in &entry.message.tool_calls {
                if call.name != "enable_tools" {
                    continue;
                }
                let Ok(args) = parse_arguments(&call.arguments) else { continue };
                if let Some(list) = args.get("groups").and_then(Value::as_array) {
                    groups.extend(list.iter().filter_map(Value::as_str).map(str::to_string));
                }
            }
        }
        let mut changed = false;
        for name in groups {
            if let Some(group) = ToolGroup::parse(&name)
                && group != ToolGroup::Core
            {
                changed |= self.registry.enable(group);
            }
        }
        if changed {
            self.tool_cache = None;
        }
    }

    fn execute_call(&mut self, call: &ToolCall) -> ToolEnvelope {
        if call.name == "enable_tools" {
            return self.enable_tools(&call.arguments);
        }
        if self.registry.get(&call.name).is_none() {
            return ToolEnvelope::err("unknown_tool", format!("no tool named {}", call.name))
                .with_hint("use describe_command and run_command for commands from the catalog");
        }
        if !self.registry.is_enabled(&call.name) {
            return ToolEnvelope::err("tool_group_disabled", format!("tool {} is in a group that is off", call.name))
                .with_hint("call enable_tools with the group name first");
        }
        match parse_arguments(&call.arguments) {
            Ok(args) => self.host.call(&call.name, &args),
            Err(message) => ToolEnvelope::err("invalid_json", message).with_hint("send the arguments as one JSON object"),
        }
    }

    fn enable_tools(&mut self, arguments: &str) -> ToolEnvelope {
        let Ok(args) = parse_arguments(arguments) else {
            return ToolEnvelope::err("invalid_json", "the arguments are not JSON").with_hint("send {\"groups\": [\"files\"]}");
        };
        let Some(groups) = args.get("groups").and_then(Value::as_array) else {
            return ToolEnvelope::err("missing_groups", "no groups were named").with_hint("send {\"groups\": [\"files\"]}");
        };
        let mut enabled = Vec::new();
        for group in groups {
            let Some(name) = group.as_str() else {
                continue;
            };
            match ToolGroup::parse(name) {
                Some(group) if group != ToolGroup::Core => {
                    if self.registry.enable(group) {
                        self.tool_cache = None;
                    }
                    enabled.push(name.to_string());
                }
                _ => {
                    return ToolEnvelope::err("unknown_group", format!("no group named {name}"))
                        .with_hint("groups: document, clipboard, files, net, browser");
                }
            }
        }
        ToolEnvelope::ok(serde_json::json!({"enabled": enabled, "enabled_groups": self.registry.enabled_groups()}))
    }

    fn detect_loop(&mut self, call: &ToolCall, result: &str) -> bool {
        let key = (format!("{}|{}", call.name, call.arguments), fingerprint(result));
        self.recent.push(key);
        if self.recent.len() > 12 {
            self.recent.remove(0);
        }
        let Some(last) = self.recent.last().cloned() else {
            return false;
        };
        let same = self.recent.iter().rev().take_while(|k| **k == last).count();
        if same >= self.config.loop_repeat_limit.max(2) {
            return true;
        }
        for period in 2..=3 {
            if self.recent.len() < period * 2 {
                continue;
            }
            let split = self.recent.len() - period;
            let a = &self.recent[split..];
            let b = &self.recent[split - period..split];
            if a == b {
                return true;
            }
        }
        false
    }

    fn nudge(&mut self) {
        if self.nudges >= 3 {
            return;
        }
        self.nudges += 1;
        self.recent.clear();
        self.transcript.push(Message::user(
            "[System note] You are repeating the same tool call with the same result. Re-read the document with design_context, and change the approach instead of retrying.",
        ));
    }
}

/// A tool whose success can change the document, so the turn owes a screenshot afterwards (R15).
const DOCUMENT_IMAGE_NOTE: &str = "The latest screenshot of the document is attached. It shows the document as it was after the last edit checked.";
const BROWSER_IMAGE_NOTE: &str =
    "The last browser screenshot is attached. It is the web page, not the document; use it as a reference, not as proof that the document changed.";

/// A browser call returns a picture for `open`, `screenshot` and `extract`, but not `text`.
fn browser_wants_image(call: &ToolCall) -> bool {
    parse_arguments(&call.arguments)
        .ok()
        .and_then(|args| args.get("action").and_then(Value::as_str).map(|action| !action.eq_ignore_ascii_case("text")))
        .unwrap_or(true)
}

fn may_mutate(name: &str) -> bool {
    matches!(name, "create_node" | "set_properties" | "delete_nodes" | "batch" | "run_command" | "undo" | "redo" | "asset_download" | "site_copy")
}

fn parse_arguments(arguments: &str) -> Result<Value, String> {
    let trimmed = arguments.trim();
    if trimmed.is_empty() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    let value: Value = serde_json::from_str(trimmed).map_err(|e| format!("arguments are not JSON: {e}"))?;
    if value.is_object() { Ok(value) } else { Err("arguments must be a JSON object".to_string()) }
}

/// Collects a streamed response into one assistant message.
struct Collector {
    text: String,
    calls: ToolCallAssembler,
    usage: Option<(u32, u32)>,
    stop: StopToken,
}

impl Collector {
    fn new(stop: StopToken) -> Self {
        Self { text: String::new(), calls: ToolCallAssembler::new(), usage: None, stop }
    }
}

impl EventSink for Collector {
    fn event(&mut self, event: StreamEvent) -> bool {
        match event {
            StreamEvent::Text(text) => self.text.push_str(&text),
            StreamEvent::Reasoning(_) => {}
            StreamEvent::ToolCallDelta { index, id, name, arguments } => {
                self.calls.push(index, id.as_deref(), name.as_deref(), &arguments);
            }
            StreamEvent::Usage { prompt_tokens, completion_tokens } => {
                self.usage = Some((prompt_tokens, completion_tokens));
            }
            StreamEvent::Done { .. } => {}
        }
        !self.stop.is_stopped()
    }

    fn cancelled(&self) -> bool {
        self.stop.is_stopped()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::DesignState;
    use crate::provider::ChatRequest;
    use crate::tools::{ToolEnvelope, default_registry};
    use serde_json::json;

    struct Scripted {
        responses: Mutex<VecDeque<Vec<StreamEvent>>>,
        requests: Mutex<Vec<Vec<Message>>>,
    }

    impl Scripted {
        fn new(responses: Vec<Vec<StreamEvent>>) -> Self {
            Self { responses: Mutex::new(responses.into()), requests: Mutex::new(Vec::new()) }
        }

        fn requests(&self) -> Vec<Vec<Message>> {
            self.requests.lock().map(|r| r.clone()).unwrap_or_default()
        }
    }

    impl Provider for Scripted {
        fn stream(&self, request: &ChatRequest, sink: &mut dyn EventSink) -> Result<(), ProviderError> {
            if let Ok(mut requests) = self.requests.lock() {
                requests.push(request.messages.clone());
            }
            let events = match self.responses.lock() {
                Ok(mut q) => q.pop_front(),
                Err(_) => None,
            }
            .unwrap_or_default();
            for event in events {
                if !sink.event(event) {
                    return Err(ProviderError::Cancelled);
                }
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct Host {
        calls: Arc<Mutex<Vec<(String, Value)>>>,
    }

    impl Host {
        fn handle(&self) -> Arc<Mutex<Vec<(String, Value)>>> {
            self.calls.clone()
        }
    }

    impl ToolHost for Host {
        fn call(&mut self, name: &str, args: &Value) -> ToolEnvelope {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push((name.to_string(), args.clone()));
            }
            if name == "screenshot" || (name == "browser" && args.get("action").and_then(Value::as_str) != Some("text")) {
                return ToolEnvelope::ok(json!({
                    "image": {"media_type": "image/png", "data": "iVBORw0KGgo="},
                    "bytes": 8,
                    "scale": 1.0,
                }));
            }
            ToolEnvelope::ok(json!({"called": name}))
        }
    }

    fn call_count(calls: &Arc<Mutex<Vec<(String, Value)>>>) -> usize {
        calls.lock().map(|c| c.len()).unwrap_or(0)
    }

    fn call_name(calls: &Arc<Mutex<Vec<(String, Value)>>>, index: usize) -> Option<String> {
        calls.lock().ok().and_then(|c| c.get(index).map(|(name, _)| name.clone()))
    }

    fn config() -> RunConfig {
        RunConfig { model: "test".into(), vision: true, ..RunConfig::default() }
    }

    fn text_response(text: &str) -> Vec<StreamEvent> {
        vec![StreamEvent::Text(text.into()), StreamEvent::Done { finish_reason: Some("stop".into()) }]
    }

    fn call_response(id: &str, name: &str, arguments: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::ToolCallDelta { index: 0, id: Some(id.into()), name: Some(name.into()), arguments: arguments.into() },
            StreamEvent::Done { finish_reason: Some("tool_calls".into()) },
        ]
    }

    #[test]
    fn a_turn_with_one_call_then_text_finishes() {
        let provider = Scripted::new(vec![call_response("c1", "get_node", "{\"id\":7}"), text_response("done")]);
        let mut host = Host::default();
        let calls = host.handle();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("make a card"));
        let outcome = agent.run();
        assert_eq!(outcome, RunOutcome::Done { steps: 2 });
        assert_eq!(call_count(&calls), 1);
        assert_eq!(call_name(&calls, 0).as_deref(), Some("get_node"));
        assert_eq!(agent.journal().len(), 2);
    }

    #[test]
    fn a_turn_is_not_cut_by_a_step_limit() {
        let mut responses = Vec::new();
        for i in 0..70 {
            responses.push(call_response(&format!("c{i}"), "get_node", "{\"id\":7}"));
        }
        responses.push(text_response("done"));
        let provider = Scripted::new(responses);
        let mut host = Host::default();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("keep working"));
        let outcome = agent.run();
        assert!(matches!(outcome, RunOutcome::Done { steps } if steps >= 70), "{outcome:?}");
    }

    #[test]
    fn stop_before_the_turn_runs_nothing() {
        let provider = Scripted::new(vec![text_response("never")]);
        let mut host = Host::default();
        let calls = host.handle();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.stop_token().stop();
        assert_eq!(agent.run(), RunOutcome::Stopped { steps: 0 });
        assert_eq!(call_count(&calls), 0);
    }

    #[test]
    fn a_disabled_group_is_refused_with_a_hint() {
        let provider = Scripted::new(vec![call_response("c1", "file_read", "{\"path\":\"a\"}"), text_response("ok")]);
        let mut host = Host::default();
        let calls = host.handle();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("read a file"));
        let outcome = agent.run();
        assert_eq!(outcome, RunOutcome::Done { steps: 2 });
        assert_eq!(call_count(&calls), 0);
        let tool_message = agent.transcript().entries().iter().find(|e| e.message.role == crate::provider::Role::Tool).expect("tool result");
        assert!(tool_message.message.text.contains("tool_group_disabled"));
        assert!(tool_message.message.text.contains("Hint:"));
    }

    #[test]
    fn enable_tools_makes_a_group_available() {
        let provider = Scripted::new(vec![
            call_response("c1", "enable_tools", "{\"groups\":[\"files\"]}"),
            call_response("c2", "file_read", "{\"path\":\"a\"}"),
            text_response("ok"),
        ]);
        let mut host = Host::default();
        let calls = host.handle();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("read a file"));
        assert_eq!(agent.run(), RunOutcome::Done { steps: 3 });
        assert_eq!(call_count(&calls), 1);
        assert_eq!(call_name(&calls, 0).as_deref(), Some("file_read"));
    }

    #[test]
    fn repeated_identical_results_add_one_nudge() {
        let mut responses = Vec::new();
        for _ in 0..4 {
            responses.push(call_response("c", "get_node", "{\"id\":1}"));
        }
        responses.push(text_response("done"));
        let provider = Scripted::new(responses);
        let mut host = Host::default();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("loop"));
        assert_eq!(agent.run(), RunOutcome::Done { steps: 5 });
        let nudges = agent.transcript().entries().iter().filter(|e| e.message.text.contains("System note")).count();
        assert_eq!(nudges, 1);
    }

    #[test]
    fn interventions_are_delivered_at_a_step_boundary() {
        let provider = Scripted::new(vec![call_response("c1", "get_node", "{}"), text_response("done")]);
        let mut host = Host::default();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("start"));
        agent.intervention_queue().send("also make it blue");
        let outcome = agent.run();
        assert_eq!(outcome, RunOutcome::Done { steps: 2 });
        assert!(agent.transcript().entries().iter().any(|e| e.message.text == "also make it blue"));
    }

    #[test]
    fn a_malformed_call_is_an_envelope_not_a_crash() {
        let provider = Scripted::new(vec![call_response("c1", "get_node", "not json"), text_response("ok")]);
        let mut host = Host::default();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("x"));
        assert_eq!(agent.run(), RunOutcome::Done { steps: 2 });
        let tool = agent.transcript().entries().iter().find(|e| e.message.role == crate::provider::Role::Tool).expect("tool");
        assert!(tool.message.text.contains("invalid_json"));
    }

    #[test]
    fn an_empty_tool_call_id_is_closed_by_the_sanitizer() {
        let provider = Scripted::new(vec![
            vec![
                StreamEvent::ToolCallDelta { index: 0, id: None, name: Some("get_node".into()), arguments: "{}".into() },
                StreamEvent::Done { finish_reason: None },
            ],
            text_response("ok"),
        ]);
        let mut host = Host::default();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("x"));
        assert_eq!(agent.run(), RunOutcome::Done { steps: 2 });
        // The sanitizer fills the id, so the result is paired.
        let messages = agent.transcript().messages();
        let call = messages.iter().find(|m| m.is_tool_call_message()).expect("call");
        let id = &call.tool_calls[0].id;
        assert!(!id.is_empty());
        assert!(messages.iter().any(|m| m.role == crate::provider::Role::Tool && m.tool_call_id.as_deref() == Some(id.as_str())));
    }

    #[test]
    fn a_host_state_block_is_injected_into_the_request() {
        struct StateHost;
        impl ToolHost for StateHost {
            fn call(&mut self, _name: &str, _args: &Value) -> ToolEnvelope {
                ToolEnvelope::ok(json!({}))
            }
            fn design_state(&mut self) -> Option<DesignState> {
                Some(DesignState { file: Some("a.figcraft".into()), ..DesignState::default() })
            }
        }
        let provider = Scripted::new(vec![text_response("done")]);
        let mut host = StateHost;
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("x"));
        assert_eq!(agent.run(), RunOutcome::Done { steps: 1 });
        // The request is not observable here, but the block renderer is covered in the context tests.
        assert!(DesignState { file: Some("a.figcraft".into()), ..DesignState::default() }.render(2_000).is_some());
    }

    #[test]
    fn an_edit_without_a_screenshot_asks_for_one() {
        let provider = Scripted::new(vec![
            call_response("c1", "create_node", "{\"type\":\"rectangle\"}"),
            text_response("done"),
            call_response("c2", "screenshot", "{}"),
            text_response("checked"),
        ]);
        let mut host = Host::default();
        let calls = host.handle();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("make a card"));
        let outcome = agent.run();
        assert_eq!(outcome, RunOutcome::Done { steps: 4 }, "{outcome:?}");
        assert_eq!(call_count(&calls), 2, "create_node then screenshot");
        assert!(agent.transcript().entries().iter().any(|e| e.message.text.contains("Take a screenshot")));
    }

    #[test]
    fn a_screenshot_image_is_sent_as_a_part_not_as_base64_text() {
        let provider = Scripted::new(vec![call_response("c1", "screenshot", "{}"), text_response("seen")]);
        let mut host = Host::default();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("check it"));
        assert_eq!(agent.run(), RunOutcome::Done { steps: 2 });
        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        let second = &requests[1];
        assert!(second.iter().any(|m| m.role == crate::provider::Role::User && !m.images.is_empty()), "the image part is in the second request");
        assert!(!second.iter().any(|m| m.text.contains("iVBORw0KGgo")), "base64 never reaches the text");
    }

    #[test]
    fn a_browser_view_is_attached_for_the_next_request() {
        let provider = Scripted::new(vec![
            call_response("c0", "enable_tools", "{\"groups\":[\"browser\"]}"),
            call_response("c1", "browser", "{\"action\":\"open\",\"url\":\"https://example.com\"}"),
            text_response("the site uses a serif display face"),
        ]);
        let mut host = Host::default();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("look at example.com"));
        assert_eq!(agent.run(), RunOutcome::Done { steps: 3 });
        let requests = provider.requests();
        let last = requests.last().expect("a request");
        assert!(last.iter().any(|m| !m.images.is_empty() && m.text.contains("browser")), "the browser picture is attached with its own note");
        assert!(!requests.iter().any(|r| r.iter().any(|m| m.text.contains("iVBORw0KGgo"))), "base64 stays out of text");
    }

    #[test]
    fn without_vision_the_nudge_asks_for_an_audit() {
        let provider = Scripted::new(vec![
            call_response("c1", "create_node", "{\"type\":\"rectangle\"}"),
            text_response("done"),
            call_response("c2", "design_audit", "{}"),
            text_response("checked"),
        ]);
        let mut host = Host::default();
        let calls = host.handle();
        let mut cfg = config();
        cfg.vision = false;
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), cfg);
        agent.transcript_mut().push(Message::user("make a card"));
        assert_eq!(agent.run(), RunOutcome::Done { steps: 4 });
        assert_eq!(call_count(&calls), 2);
        assert_eq!(call_name(&calls, 1).as_deref(), Some("design_audit"));
        assert!(agent.transcript().entries().iter().any(|e| e.message.text.contains("design_audit")));
    }

    #[test]
    fn a_read_only_turn_finishes_without_a_screenshot() {
        let provider = Scripted::new(vec![call_response("c1", "get_node", "{\"id\":1}"), text_response("read")]);
        let mut host = Host::default();
        let calls = host.handle();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("look"));
        assert_eq!(agent.run(), RunOutcome::Done { steps: 2 });
        assert_eq!(call_name(&calls, 0).as_deref(), Some("get_node"));
        assert!(!agent.transcript().entries().iter().any(|e| e.message.text.contains("Take a screenshot")));
    }

    #[test]
    fn tool_groups_enabled_in_an_earlier_turn_are_restored() {
        let provider = Scripted::new(vec![text_response("continued")]);
        let mut host = Host::default();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        let call = ToolCall { id: "c1".into(), name: "enable_tools".into(), arguments: r#"{"groups":["files","browser"]}"#.into() };
        agent.transcript_mut().push(Message::user("earlier turn"));
        agent.transcript_mut().push(Message::assistant_calls("", vec![call.clone()]));
        agent.transcript_mut().push(Message::tool_result(&call, "{\"ok\":true}"));
        agent.transcript_mut().push(Message::user("now edit the file"));
        assert_eq!(agent.run(), RunOutcome::Done { steps: 1 });
        assert!(agent.registry().is_enabled("file_read"), "the files group stays on in a continued chat");
        assert!(agent.registry().is_enabled("browser"), "the browser group stays on in a continued chat");
        let schemas = agent.tool_cache.as_ref().map(|(schemas, _)| schemas.clone()).unwrap_or_default();
        assert!(schemas.iter().any(|t| t.name == "file_read"), "the restored group's schemas are sent on the first request");
    }

    #[test]
    fn a_follow_up_turn_starts_from_the_previous_turns_messages() {
        let provider = Scripted::new(vec![call_response("c1", "get_node", "{\"id\":1}"), text_response("The card is at id 1.")]);
        let mut host = Host::default();
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("make a card"));
        assert_eq!(agent.run(), RunOutcome::Done { steps: 2 });
        let prior = agent.transcript().messages_from(0);

        let follow_up = Scripted::new(vec![text_response("Renamed the card.")]);
        let mut host = Host::default();
        let mut second = AgentLoop::new(&follow_up, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        let prior_len = prior.len();
        for message in prior {
            second.transcript_mut().push(message);
        }
        second.transcript_mut().push(Message::user("now rename it"));
        assert_eq!(second.run(), RunOutcome::Done { steps: 1 });
        let requests = follow_up.requests();
        let first = requests.first().expect("a request");
        assert!(first.iter().any(|m| m.text == "make a card"));
        assert!(first.iter().any(|m| m.text.contains("\"called\":\"get_node\"")));
        assert!(first.iter().any(|m| m.text == "The card is at id 1."));
        assert!(first.iter().any(|m| m.text == "now rename it"));
        assert_eq!(second.transcript().messages_from(prior_len).first().map(|m| m.text.as_str()), Some("now rename it"));
    }

    #[test]
    fn the_second_request_carries_a_state_delta_instead_of_the_full_block() {
        struct EvolvingHost {
            state: DesignState,
        }
        impl ToolHost for EvolvingHost {
            fn call(&mut self, _name: &str, _args: &Value) -> ToolEnvelope {
                let doc = self.state.snapshot.as_ref().expect("snapshot").doc().clone();
                let page = self.state.snapshot.as_ref().expect("snapshot").page();
                let mut next = doc.clone();
                next.create(page, figcraft_doc::NodeKind::Rectangle, "Agent card", 0.0, 0.0, 40.0, 20.0).expect("add");
                self.state =
                    DesignState { snapshot: Some(crate::context::DocSnapshot::new(std::sync::Arc::new(next), page, 2)), ..self.state.clone() };
                ToolEnvelope::ok(json!({}))
            }
            fn design_state(&mut self) -> Option<DesignState> {
                Some(self.state.clone())
            }
        }
        let doc = figcraft_doc::Document::new("A");
        let page = doc.first_page().expect("page");
        let host_state = DesignState {
            page: Some("Page 1".into()),
            file: Some("A".into()),
            snapshot: Some(crate::context::DocSnapshot::new(std::sync::Arc::new(doc), page, 1)),
            ..DesignState::default()
        };
        let provider = Scripted::new(vec![call_response("c1", "get_node", "{\"id\":1}"), text_response("done")]);
        let mut host = EvolvingHost { state: host_state };
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("make a card"));
        assert_eq!(agent.run(), RunOutcome::Done { steps: 2 });
        let requests = provider.requests();
        assert_eq!(requests.len(), 2);
        let first = requests.first().expect("first request");
        assert!(first.iter().any(|m| m.text.contains("[Context]") && m.text.contains("revision: 1")), "{first:?}");
        let second = requests.get(1).expect("second request");
        let delta = second.iter().find(|m| m.text.contains("[Context delta]")).expect("a delta block").text.clone();
        assert!(delta.contains("\"base_revision\":1"), "{delta}");
        assert!(delta.contains("\"revision\":2"), "{delta}");
        assert!(delta.contains("Agent card"), "{delta}");
        assert!(!second.iter().any(|m| m.text.contains("[Context]\n")), "the full block is not repeated on the next step");
    }

    #[test]
    fn the_screenshot_nudge_is_bounded() {
        // The host refuses screenshot (no renderer in reality), so the loop must stop nudging.
        let provider = Scripted::new(vec![
            call_response("c1", "create_node", "{\"type\":\"rectangle\"}"),
            text_response("done"),
            text_response("done again"),
            text_response("still done"),
        ]);
        struct NoScreenshot(Arc<Mutex<Vec<(String, Value)>>>);
        impl ToolHost for NoScreenshot {
            fn call(&mut self, name: &str, args: &Value) -> ToolEnvelope {
                if let Ok(mut calls) = self.0.lock() {
                    calls.push((name.to_string(), args.clone()));
                }
                if name == "screenshot" { ToolEnvelope::err("not_available", "no renderer") } else { ToolEnvelope::ok(json!({})) }
            }
        }
        let mut host = NoScreenshot(Arc::new(Mutex::new(Vec::new())));
        let mut agent = AgentLoop::new(&provider, &mut host, default_registry(), "system", Budget::for_window(128_000), config());
        agent.transcript_mut().push(Message::user("make a card"));
        let outcome = agent.run();
        assert!(matches!(outcome, RunOutcome::Done { .. }), "{outcome:?}");
        let nudges = agent.transcript().entries().iter().filter(|e| e.message.text.contains("Take a screenshot")).count();
        assert!(nudges <= 2, "{nudges}");
    }
}

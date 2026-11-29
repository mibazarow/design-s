//! The agent panel: a prompt, a transcript, Run and Stop (R22).
//!
//! The loop runs on a worker thread; the provider streams into the panel through a channel, and
//! every tool call is sent back to the UI thread and executed there against the app's own Session
//! and command registry. The document therefore stays live and undoable, and the window keeps
//! drawing while the model thinks.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::Value;

#[cfg(test)]
use figcraft_agent::attachments::Attachment;
use figcraft_agent::attachments::Attachments;
use figcraft_agent::context::{Budget, DesignState};
use figcraft_agent::history::{HistoryRecord, HistoryStore, document_fingerprint};
use figcraft_agent::provider::{EventSink, Message, OpenAiProvider, Profile, Provider, ProviderError, Role, StreamEvent};
use figcraft_agent::run::{AgentLoop, InterventionQueue, RunConfig, RunOutcome, StopToken, system_with_skills, vision_note};
use figcraft_agent::settings::AgentSettings;
use figcraft_agent::skills::SkillLibrary;
use figcraft_agent::tools::{HostServices, SessionHost, ToolEnvelope, ToolHost, default_registry};

use crate::i18n::{tr, trf};
use crate::{FigApp, Session};

mod attachments;
mod history_offer;
mod system_clipboard;
mod window;

use attachments::{ATTACH_EXTENSIONS, apply_attachment_path, attach_clipboard};
#[cfg(test)]
pub(crate) use history_offer::find_history_offer;
use history_offer::{HistoryOffer, adopt_history, dismiss_history_offer, refresh_history_offer};
use window::{WindowActions, window_content};

#[derive(Clone)]
struct Line {
    role: String,
    text: String,
}

struct ToolRequest {
    name: String,
    args: Value,
    reply: mpsc::SyncSender<ToolEnvelope>,
}

/// A risky tool call waiting for the user's card (R14).
struct PendingTool {
    request: ToolRequest,
    since: std::time::Instant,
}

enum UiEvent {
    Text(String),
    /// The provider started a reasoning stream: say so instead of looking frozen.
    Reasoning,
    ToolCall {
        name: String,
        args: Value,
    },
    ToolResult {
        name: String,
        ok: bool,
        text: String,
    },
    CostApproval {
        cost: f64,
    },
    Done {
        outcome: RunOutcome,
        added: Vec<Message>,
        cost: f64,
        steps: usize,
        tokens: u64,
    },
}

/// What the panel keeps between frames.
pub struct AgentRuntime {
    pub open: bool,
    prompt: String,
    last_prompt: String,
    lines: Vec<Line>,
    status: String,
    running: bool,
    after_tool: bool,
    provider_label: String,
    provider_loaded: bool,
    services: HostServices,
    tool_rx: Option<mpsc::Receiver<ToolRequest>>,
    event_rx: Option<mpsc::Receiver<UiEvent>>,
    stop: Option<StopToken>,
    /// Notes typed while the run is in flight, delivered at the next step boundary.
    interventions: Option<InterventionQueue>,
    approval_tx: Option<mpsc::Sender<()>>,
    awaiting_cost: Option<f64>,
    turn_undo: Option<(usize, u64)>,
    state: Arc<Mutex<Option<DesignState>>>,
    attachments: Attachments,
    attachment_message: String,
    attachment_is_error: bool,
    /// The conversation found under another path, while the banner offers it.
    history_offer: Option<HistoryOffer>,
    /// The path, revision and fingerprint the offer was looked up for (no lookup every frame).
    history_checked: Option<(PathBuf, u64, String)>,
    /// A dismissed offer: the path and fingerprint it was dismissed for.
    history_dismissed: Option<(PathBuf, String)>,
    /// What the last turn cost and how large its last request was, for the header.
    last_cost: f64,
    last_tokens: u64,
    last_steps: usize,
    /// Everything spent in this session, when the profile has prices.
    spent_usd: f64,
    /// The active profile sends images to the model.
    vision: bool,
    /// A write/export/download/paste waiting for the approval card (R14).
    pending_tool: Option<PendingTool>,
    /// Tools the user allowed for the rest of this turn.
    approved_tools: std::collections::HashSet<String>,
}

impl Default for AgentRuntime {
    fn default() -> Self {
        Self {
            open: false,
            prompt: String::new(),
            last_prompt: String::new(),
            lines: Vec::new(),
            status: String::new(),
            running: false,
            after_tool: false,
            provider_label: String::new(),
            provider_loaded: false,
            services: HostServices { clipboard: Some(Box::new(system_clipboard::SystemClipboard)), ..HostServices::default() },
            tool_rx: None,
            event_rx: None,
            stop: None,
            interventions: None,
            approval_tx: None,
            awaiting_cost: None,
            turn_undo: None,
            state: Arc::new(Mutex::new(None)),
            attachments: Attachments::new(),
            attachment_message: String::new(),
            attachment_is_error: false,
            history_offer: None,
            history_checked: None,
            history_dismissed: None,
            last_cost: 0.0,
            last_tokens: 0,
            last_steps: 0,
            spent_usd: 0.0,
            vision: false,
            pending_tool: None,
            approved_tools: std::collections::HashSet::new(),
        }
    }
}

impl AgentRuntime {
    /// The provider was saved: reload its label next frame.
    pub fn provider_changed(&mut self) {
        self.provider_loaded = false;
    }

    /// Adds an attachment in a UI test without running a dialog.
    #[cfg(test)]
    pub(crate) fn test_attach(&mut self, attachment: Attachment) {
        self.attachments.add(attachment);
    }
}

/// The worker's side of the tool calls: the UI answers each one on its own thread.
struct UiToolHost {
    tool_tx: mpsc::Sender<ToolRequest>,
    event_tx: mpsc::Sender<UiEvent>,
    /// Wakes the app so a tool request is drained even when the panel window is closed.
    ctx: egui::Context,
    state: Arc<Mutex<Option<DesignState>>>,
    /// Commands that changed the document, for undoing the whole turn.
    steps: usize,
}

impl ToolHost for UiToolHost {
    fn call(&mut self, name: &str, args: &Value) -> ToolEnvelope {
        let _ = self.event_tx.send(UiEvent::ToolCall { name: name.to_string(), args: args.clone() });
        self.ctx.request_repaint();
        let (reply, answer) = mpsc::sync_channel(1);
        if self.tool_tx.send(ToolRequest { name: name.to_string(), args: args.clone(), reply }).is_err() {
            return ToolEnvelope::err("no_ui", "the app is not answering tool calls");
        }
        let envelope = match answer.recv_timeout(Duration::from_secs(330)) {
            Ok(envelope) => envelope,
            Err(_) => ToolEnvelope::err("no_ui", "the app did not answer the tool call in time"),
        };
        if envelope.ok && may_mutate(name) {
            self.steps += 1;
        }
        let _ = self.event_tx.send(UiEvent::ToolResult { name: name.to_string(), ok: envelope.ok, text: envelope.to_text() });
        self.ctx.request_repaint();
        envelope
    }

    fn design_state(&mut self) -> Option<DesignState> {
        self.state.lock().ok().and_then(|state| state.clone())
    }
}

/// Forwards the provider's stream to the panel while the loop gets the same events.
struct TeeProvider<'a> {
    inner: &'a OpenAiProvider,
    tx: mpsc::Sender<UiEvent>,
}

impl Provider for TeeProvider<'_> {
    fn stream(&self, request: &figcraft_agent::provider::ChatRequest, sink: &mut dyn EventSink) -> Result<(), ProviderError> {
        let mut tee = TeeSink { inner: sink, tx: self.tx.clone(), thinking: false };
        self.inner.stream(request, &mut tee)
    }
}

struct TeeSink<'a> {
    inner: &'a mut dyn EventSink,
    tx: mpsc::Sender<UiEvent>,
    thinking: bool,
}

impl EventSink for TeeSink<'_> {
    fn event(&mut self, event: StreamEvent) -> bool {
        match &event {
            StreamEvent::Text(text) => {
                let _ = self.tx.send(UiEvent::Text(text.clone()));
            }
            StreamEvent::Reasoning(_) if !self.thinking => {
                self.thinking = true;
                let _ = self.tx.send(UiEvent::Reasoning);
            }
            _ => {}
        }
        self.inner.event(event)
    }

    fn cancelled(&self) -> bool {
        self.inner.cancelled()
    }
}

/// The agent as the right panel's tab (R22). The floating window is the expanded form.
pub(crate) fn panel(app: &mut FigApp, ui: &mut egui::Ui) {
    if !app.agent.provider_loaded {
        load_provider(app);
    }
    drain_tools(app);
    drain_events(app);
    if app.agent.pending_tool.is_some() {
        ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
    }
    refresh_history_offer(app);
    let actions = window::window_content(app, ui);
    handle_actions(app, actions, ui.ctx());
}

/// The tab is the default home of the agent; the floating window is its expanded form.
pub(crate) fn open_tab(app: &mut FigApp) {
    app.agent.open = false;
    app.ui.right_tab = crate::RightTab::Agent;
    app.ui.right_width = app.ui.right_width.max(440.0);
}

pub fn show(app: &mut FigApp, ctx: &egui::Context) {
    // The right tab owns the agent; do not draw the floating form beside it.
    if app.ui.right_tab == crate::RightTab::Agent {
        return;
    }
    // A run outlives its window: keep answering its tool calls while it is closed, or the worker
    // would wait for the UI and the queued calls would land after the turn ended.
    if !app.agent.open && !app.agent.running {
        return;
    }
    if !app.agent.provider_loaded {
        load_provider(app);
    }
    drain_tools(app);
    drain_events(app);
    if app.agent.pending_tool.is_some() {
        // A closed panel still needs a tick to expire the card; the worker waits a little longer.
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
    }
    if !app.agent.open {
        return;
    }
    refresh_history_offer(app);
    let screen = ctx.content_rect();
    let default_pos = egui::pos2((screen.right() - 600.0).max(screen.left() + 8.0), (screen.bottom() - 540.0).max(screen.top() + 8.0));
    let mut window_open = true;
    let mut actions = WindowActions::default();
    egui::Window::new(tr("Agent"))
        .id(egui::Id::unique("agent_window"))
        .open(&mut window_open)
        .resizable(true)
        .default_size(egui::vec2(560.0, 460.0))
        .default_pos(default_pos)
        .min_width(380.0)
        .min_height(260.0)
        .show(ctx, |ui| {
            actions = window_content(app, ui);
        });
    if !window_open {
        app.agent.open = false;
    }
    handle_actions(app, actions, ctx);
}

fn handle_actions(app: &mut FigApp, actions: WindowActions, ctx: &egui::Context) {
    if actions.continue_history {
        adopt_history(app);
    }
    if actions.dismiss_history {
        dismiss_history_offer(app);
    }
    if actions.attach {
        app.pick_open(tr("Attach files"), ATTACH_EXTENSIONS, apply_attachment_path);
    }
    if actions.paste {
        attach_clipboard(app);
    }
    if (actions.allow_tool || actions.allow_tool_always)
        && let Some(pending) = app.agent.pending_tool.take()
    {
        if actions.allow_tool_always {
            app.agent.approved_tools.insert(pending.request.name.clone());
        }
        execute_tool(app, pending.request, true);
    }
    if actions.deny_tool {
        deny_pending(app, "the user declined the action");
    }
    if actions.undo > 0 {
        app.agent.turn_undo = None;
        for _ in 0..actions.undo {
            let _ = app.run("edit.undo", serde_json::json!({}));
        }
    }
    if actions.expand {
        app.agent.open = true;
        app.ui.right_tab = crate::RightTab::Design;
    }
    if actions.run {
        start_run(app, ctx);
    }
}

fn load_provider(app: &mut FigApp) {
    let mut label = String::new();
    let mut vision = false;
    let mut roots = Vec::new();
    let mut search_base = None;
    if let Some(dir) = app.services.config_dir() {
        let settings = AgentSettings::load_from(&AgentSettings::path_in(&dir));
        search_base = settings.search_base.clone();
        if let Ok(profile) = settings.active_profile() {
            let window = profile.window();
            let context = if window >= 1000 { format!("{}k", window / 1000) } else { window.to_string() };
            label = format!("{} · {} ctx · {}", profile.default_model, context, profile.base_url);
            vision = profile.supports_vision;
        }
        roots = settings.file_roots.clone();
    }
    let rt = &mut app.agent;
    rt.provider_label = label;
    rt.vision = vision;
    rt.provider_loaded = true;
    rt.services.search_base = search_base;
    for root in roots {
        rt.services.files.roots.add_user_folder(root);
    }
}

fn drain_tools(app: &mut FigApp) {
    // Check the five-minute card before the early return, so a closed panel still denies it.
    let expired = app.agent.pending_tool.as_ref().is_some_and(|p| p.since.elapsed() > std::time::Duration::from_secs(300));
    if expired {
        deny_pending(app, "the approval card waited longer than five minutes");
    }
    if app.agent.pending_tool.is_some() {
        return;
    }
    if let Ok(mut state) = app.agent.state.lock() {
        *state = figcraft_agent::tools::design_state(&mut app.session);
    }
    let Some(rx) = app.agent.tool_rx.take() else {
        return;
    };
    while let Ok(request) = rx.try_recv() {
        if needs_approval(&request.name, &request.args) && !app.agent.approved_tools.contains(&request.name) {
            app.agent.pending_tool = Some(PendingTool { request, since: std::time::Instant::now() });
            break;
        }
        execute_tool(app, request, false);
    }
    app.agent.tool_rx = Some(rx);
}

fn execute_tool(app: &mut FigApp, mut request: ToolRequest, approved: bool) {
    if approved && let Value::Object(args) = &mut request.args {
        args.insert("confirm".into(), Value::Bool(true));
    }
    let session = std::mem::replace(&mut app.session, Session::empty());
    let services = std::mem::take(&mut app.agent.services);
    let mut host = SessionHost::from_parts(session, services);
    let envelope = host.call(&request.name, &request.args);
    let (session, services) = host.into_parts();
    app.session = session;
    app.agent.services = services;
    let _ = request.reply.send(envelope);
}

fn deny_pending(app: &mut FigApp, reason: &str) {
    if let Some(pending) = app.agent.pending_tool.take() {
        let _ = pending.request.reply.send(ToolEnvelope::err("denied", reason).with_hint("ask the user again only if they want to retry"));
    }
}

/// Tools that write outside the document, download, or paste from the OS clipboard (R14).
fn needs_approval(name: &str, args: &Value) -> bool {
    if matches!(name, "save_file" | "export" | "export_assets" | "asset_download" | "clipboard_paste" | "file_write") {
        return true;
    }
    // The same writes through `run_command` must not slip past the card.
    name == "run_command"
        && args.get("id").and_then(Value::as_str).is_some_and(|id| {
            matches!(id, "file.save" | "file.saveAs" | "file.export" | "file.exportSvg" | "file.exportLayers" | "file.exportFramesPdf")
        })
}

fn drain_events(app: &mut FigApp) {
    let rt = &mut app.agent;
    let Some(rx) = rt.event_rx.take() else {
        return;
    };
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    rt.event_rx = Some(rx);
    for event in events {
        on_event(app, event);
    }
    // A long run can queue hundreds of tool lines; keep the visible tail bounded.
    let excess = app.agent.lines.len().saturating_sub(500);
    if excess > 0 {
        app.agent.lines.drain(..excess);
    }
}

fn on_event(app: &mut FigApp, event: UiEvent) {
    match event {
        UiEvent::Reasoning => {
            if app.agent.running {
                app.agent.status = tr("Thinking…").to_string();
            }
        }
        UiEvent::Text(text) => {
            let rt = &mut app.agent;
            if rt.running && rt.status == tr("Thinking…") {
                rt.status = tr("Working…").to_string();
            }
            if !rt.after_tool
                && let Some(last) = rt.lines.last_mut()
                && last.role == "assistant"
            {
                last.text.push_str(&text);
                return;
            }
            app.agent.lines.push(Line { role: "assistant".into(), text });
            app.agent.after_tool = false;
        }
        UiEvent::ToolCall { name, args } => {
            let shown: String = args.to_string().chars().take(300).collect();
            app.agent.lines.push(Line { role: "tool".into(), text: format!("→ {name} {shown}") });
            app.agent.after_tool = true;
        }
        UiEvent::ToolResult { name, ok, text } => {
            let shown: String = text.chars().take(1_200).collect();
            let mark = if ok { "✓" } else { "✗" };
            app.agent.lines.push(Line { role: "tool".into(), text: format!("{mark} {name}: {shown}") });
            app.agent.after_tool = true;
        }
        UiEvent::CostApproval { cost } => {
            app.agent.awaiting_cost = Some(cost);
            app.agent.status = format!("This turn reached ${cost:.2}. Approve to continue.");
        }
        UiEvent::Done { outcome, added, cost, steps, tokens } => {
            let rt = &mut app.agent;
            rt.running = false;
            rt.stop = None;
            rt.interventions = None;
            rt.approval_tx = None;
            rt.pending_tool = None;
            rt.approved_tools.clear();
            rt.awaiting_cost = None;
            rt.turn_undo = Some((steps, app.session.ds().ok().map(|ds| ds.revision).unwrap_or(0)));
            rt.tool_rx = None;
            rt.event_rx = None;
            rt.last_cost = cost;
            rt.last_tokens = tokens;
            rt.last_steps = steps;
            rt.spent_usd += cost;
            rt.status = outcome_text(&outcome, steps, tokens, cost);
            // The turn is over: the bytes go, the history keeps the names, types and text (R27.1).
            rt.attachments.clear();
            rt.attachment_message.clear();
            rt.attachment_is_error = false;
            rt.lines = added
                .iter()
                .map(|m| Line {
                    role: m.role.as_str().to_string(),
                    text: if m.role == Role::Tool { m.text.chars().take(1_200).collect() } else { m.text.clone() },
                })
                .filter(|line| !line.text.trim().is_empty())
                .collect();
            let prompt = rt.last_prompt.clone();
            save_history(app, &prompt, &added, &outcome, cost);
        }
    }
}

/// A one-line close for a turn: what happened and what it cost.
fn outcome_text(outcome: &RunOutcome, steps: usize, tokens: u64, cost: f64) -> String {
    let steps = steps.to_string();
    let tokens = tokens.to_string();
    let cost = format!("{cost:.4}");
    match outcome {
        RunOutcome::Done { .. } if cost != "0.0000" => {
            trf("Done · {steps} steps · {tokens} tokens · ${cost}", &[("steps", &steps), ("tokens", &tokens), ("cost", &cost)])
        }
        RunOutcome::Done { .. } => trf("Done · {steps} steps · {tokens} tokens", &[("steps", &steps), ("tokens", &tokens)]),
        RunOutcome::Stopped { .. } => trf("Stopped after {steps} steps", &[("steps", &steps)]),
        RunOutcome::Failed { error, .. } => trf("Failed: {error}", &[("error", error)]),
        RunOutcome::StepFuse { .. } => trf("Stopped at the {steps}-step limit", &[("steps", &steps)]),
        RunOutcome::TimeFuse { .. } => tr("Stopped at the time limit").to_string(),
        RunOutcome::Stalled { .. } => tr("Stopped: the model was silent too long").to_string(),
        RunOutcome::CostApproval { cost_usd, .. } => trf("Paused at ${cost} for approval", &[("cost", &format!("{cost_usd:.2}"))]),
    }
}

fn may_mutate(name: &str) -> bool {
    matches!(name, "create_node" | "set_properties" | "delete_nodes" | "batch" | "run_command" | "undo" | "redo" | "asset_download")
}

fn save_history(app: &mut FigApp, prompt: &str, added: &[Message], outcome: &RunOutcome, cost: f64) {
    let Some(dir) = app.services.config_dir() else {
        return;
    };
    let Some(path) = app.session.ds().ok().and_then(|ds| ds.path.clone()) else {
        return;
    };
    let fingerprint = app.session.doc().ok().map(document_fingerprint);
    let answer: String = added
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .map(|m| m.text.as_str())
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let record = HistoryRecord::now(prompt, answer).with_messages(added.to_vec()).with_turn(outcome.steps(), cost).with_fingerprint(fingerprint);
    let _ = HistoryStore::new(dir.join("history")).append(std::path::Path::new(&path), &record);
}

fn start_run(app: &mut FigApp, ctx: &egui::Context) {
    let prompt = app.agent.prompt.trim().to_string();
    if prompt.is_empty() && app.agent.attachments.is_empty() {
        app.agent.status = "Write what the agent should do".into();
        return;
    }
    let Some(dir) = app.services.config_dir() else {
        app.agent.status = "No settings folder is available".into();
        return;
    };
    let settings = AgentSettings::load_from(&AgentSettings::path_in(&dir));
    let Ok(profile) = settings.active_profile().cloned() else {
        app.agent.status = "Save a provider first (Preferences → AI provider and agent…)".into();
        return;
    };
    if app.agent.attachments.has_images() && !profile.supports_vision {
        app.agent.attachment_message =
            tr("The model does not accept images. Turn off image attachments or turn on \"Model accepts images\" in Provider settings.").to_string();
        app.agent.attachment_is_error = true;
        return;
    }
    let attachment_prompt = app.agent.attachments.prompt_text();
    let mut user_text = prompt.clone();
    if !attachment_prompt.text.is_empty() {
        if !user_text.is_empty() {
            user_text.push_str("\n\n");
        }
        user_text.push_str(&attachment_prompt.text);
    }
    let images = app.agent.attachments.images();
    let path = app.session.ds().ok().and_then(|ds| ds.path.clone());
    let store = HistoryStore::new(dir.join("history"));
    let prior = path.as_ref().map(|path| store.messages(std::path::Path::new(path))).unwrap_or_default();
    let prior_len = prior.len();

    let (tool_tx, tool_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    let (approval_tx, approval_rx) = mpsc::channel();
    let state = Arc::new(Mutex::new(None));
    let stop = StopToken::new();
    let interventions = InterventionQueue::new();
    let worker_interventions = interventions.clone();
    let worker_prompt = prompt.clone();
    let worker_user_text = user_text;
    let worker_images = images;
    let worker_profile: Profile = profile;
    let worker_state = state.clone();
    let worker_stop = stop.clone();
    let worker_events = event_tx.clone();
    let worker_ctx = ctx.clone();
    std::thread::spawn(move || {
        let provider = OpenAiProvider::new(worker_profile.base_url.clone(), worker_profile.api_key.clone());
        let tee = TeeProvider { inner: &provider, tx: worker_events.clone() };
        let mut host = UiToolHost { tool_tx, event_tx: worker_events.clone(), ctx: worker_ctx.clone(), state: worker_state, steps: 0 };
        let library = SkillLibrary::embedded();
        let mut system = system_with_skills(&library, &worker_prompt);
        system.push_str("\n\n");
        system.push_str(vision_note(worker_profile.supports_vision));
        if let Some(path) = &path
            && let Some(file) = figcraft_agent::project::ProjectContext::discover(std::path::Path::new(path))
            && let Ok(context) = figcraft_agent::project::ProjectContext::from_file(&file)
        {
            system.push_str("\n\nPROJECT CONTEXT (DESIGN-S.md; keep it a summary)\n");
            system.push_str(&context.inject());
        }
        let config = RunConfig {
            model: worker_profile.default_model.clone(),
            temperature: worker_profile.temperature,
            max_steps: 60,
            cost_warning_usd: 1.0,
            vision: worker_profile.supports_vision,
            input_usd_per_mtok: worker_profile.input_usd_per_mtok,
            output_usd_per_mtok: worker_profile.output_usd_per_mtok,
            ..RunConfig::default()
        };
        let budget = Budget::for_window(worker_profile.window());
        let mut agent = AgentLoop::new(&tee, &mut host, default_registry(), system, budget, config);
        agent.set_stop(worker_stop);
        agent.set_interventions(worker_interventions);
        for message in prior {
            agent.transcript_mut().push(message);
        }
        agent.transcript_mut().push(Message::user_with_images(worker_user_text, worker_images));
        let outcome = loop {
            let outcome = agent.run();
            if let RunOutcome::CostApproval { cost_usd, .. } = &outcome {
                let _ = worker_events.send(UiEvent::CostApproval { cost: *cost_usd });
                worker_ctx.request_repaint();
                if approval_rx.recv().is_err() {
                    break outcome;
                }
                agent.approve_cost();
                continue;
            }
            break outcome;
        };
        let added = agent.transcript().messages_from(prior_len);
        let cost = agent.journal().total_cost();
        let tokens = agent.journal().entries().iter().rev().find_map(|entry| entry.actual_prompt_tokens).unwrap_or(0);
        drop(agent);
        let steps = host.steps;
        let _ = worker_events.send(UiEvent::Done { outcome, added, cost, steps, tokens });
        worker_ctx.request_repaint();
    });

    let rt = &mut app.agent;
    rt.services.renderer = Some(Box::new(figcraft_agent::render::render_png));
    rt.running = true;
    rt.after_tool = false;
    rt.status = tr("Working…").to_string();
    rt.lines.clear();
    rt.prompt.clear();
    let shown_prompt = if prompt.is_empty() { tr("Attachments").to_string() } else { prompt.clone() };
    rt.lines.push(Line { role: "user".into(), text: shown_prompt });
    rt.last_prompt = prompt;
    rt.attachment_message.clear();
    rt.attachment_is_error = false;
    rt.tool_rx = Some(tool_rx);
    rt.event_rx = Some(event_rx);
    rt.stop = Some(stop);
    rt.interventions = Some(interventions);
    rt.approval_tx = Some(approval_tx);
    rt.pending_tool = None;
    rt.approved_tools.clear();
    rt.awaiting_cost = None;
    rt.state = state;
}

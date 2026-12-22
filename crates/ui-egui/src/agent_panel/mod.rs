//! The agent panel: a prompt, a transcript, Run and Stop (R22).
//!
//! The loop runs on a worker thread; the provider streams into the panel through a channel, and
//! every tool call is sent back to the UI thread and executed there against the app's own Session
//! and command registry. The document therefore stays live and undoable, and the window keeps
//! drawing while the model thinks.

use std::path::{Path, PathBuf};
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

/// What the "Undo turn" button needs: the recorded document edits and their document.
struct TurnUndo {
    steps: usize,
    doc_uid: u64,
    edits: Vec<figcraft_engine::AgentEdit>,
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
    Done {
        outcome: RunOutcome,
        added: Vec<Message>,
        steps: usize,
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
    provider_loaded: bool,
    services: HostServices,
    tool_rx: Option<mpsc::Receiver<ToolRequest>>,
    event_rx: Option<mpsc::Receiver<UiEvent>>,
    stop: Option<StopToken>,
    /// Notes typed while the run is in flight, delivered at the next step boundary.
    interventions: Option<InterventionQueue>,
    turn_undo: Option<TurnUndo>,
    /// Document edits of the run in flight, for granular turn undo (R38).
    turn_edits: Vec<figcraft_engine::AgentEdit>,
    state: Arc<Mutex<Option<DesignState>>>,
    attachments: Attachments,
    attachment_message: String,
    attachment_is_error: bool,
    /// The conversation found under another path, while the banner offers it.
    history_offer: Option<HistoryOffer>,
    /// The path the offer was last looked up for (no lookup on every edit: a document's own
    /// history changes on every agent edit, and scanning the history folder per revision froze
    /// the UI during a run).
    history_checked: Option<PathBuf>,
    /// A dismissed offer: the path and fingerprint it was dismissed for.
    history_dismissed: Option<(PathBuf, String)>,
    /// The last turn ended at a stop; the user can continue from the same transcript.
    can_continue: bool,
    /// Makes each app launch start with the default window size instead of a persisted one.
    window_session: u64,
    window_sized: bool,
    /// The document whose past turns are in `lines` (None for an unsaved document).
    chat_doc: Option<PathBuf>,
    chat_ready: bool,
    /// The full model-visible conversation of the current chat: the saved history plus the turns
    /// of this session. Kept in memory so a follow-up ("now fix the headline") continues the
    /// same conversation even before the document has ever been saved, without re-reading the
    /// history file every turn.
    conversation: Vec<Message>,
    /// The document fingerprint after the last turn/sync, for carrying the chat across Save As.
    chat_fingerprint: Option<String>,
    /// The document revision `chat_fingerprint` was last updated at.
    chat_revision: Option<u64>,
    /// The document revision and view the shared design state was last computed for.
    state_signature: Option<(u64, u64, u64, u64)>,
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
            provider_loaded: false,
            services: HostServices { clipboard: Some(Box::new(system_clipboard::SystemClipboard)), ..HostServices::default() },
            tool_rx: None,
            event_rx: None,
            stop: None,
            interventions: None,
            turn_undo: None,
            turn_edits: Vec::new(),
            state: Arc::new(Mutex::new(None)),
            attachments: Attachments::new(),
            attachment_message: String::new(),
            attachment_is_error: false,
            history_offer: None,
            history_checked: None,
            history_dismissed: None,
            can_continue: false,
            window_session: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64),
            window_sized: false,
            chat_doc: None,
            chat_ready: false,
            conversation: Vec::new(),
            chat_fingerprint: None,
            chat_revision: None,
            state_signature: None,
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

/// The worker's side of the tool calls: document edits go to the UI thread, while network and
/// browser work runs right here on the agent worker so the window keeps drawing (R36).
struct UiToolHost {
    tool_tx: mpsc::Sender<ToolRequest>,
    event_tx: mpsc::Sender<UiEvent>,
    /// Wakes the app so a tool request is drained even when the panel window is closed.
    ctx: egui::Context,
    state: Arc<Mutex<Option<DesignState>>>,
    /// Commands that changed the document, for undoing the whole turn.
    steps: usize,
    /// Network policy and search endpoint for the worker-side tools.
    net: figcraft_agent::net::FetchOptions,
    search_base: Option<String>,
}

impl UiToolHost {
    /// A host over an empty session for tools that never touch the document. Those tools only
    /// read the network policy / search endpoint from `services`.
    fn local_host(&self) -> SessionHost {
        let mut host = SessionHost::new(Session::empty());
        host.services_mut().net = self.net.clone();
        host.services_mut().search_base = self.search_base.clone();
        host
    }

    /// Sends one document tool call to the UI thread and waits for its answer.
    fn call_ui(&mut self, name: &str, args: Value) -> ToolEnvelope {
        let (reply, answer) = mpsc::sync_channel(1);
        if self.tool_tx.send(ToolRequest { name: name.to_string(), args, reply }).is_err() {
            return ToolEnvelope::err("no_ui", "the app is not answering tool calls");
        }
        match answer.recv_timeout(Duration::from_secs(330)) {
            Ok(envelope) => envelope,
            Err(_) => ToolEnvelope::err("no_ui", "the app did not answer the tool call in time"),
        }
    }
}

impl ToolHost for UiToolHost {
    fn call(&mut self, name: &str, args: &Value) -> ToolEnvelope {
        let _ = self.event_tx.send(UiEvent::ToolCall { name: name.to_string(), args: args.clone() });
        self.ctx.request_repaint();
        let envelope = if matches!(name, "browser" | "webfetch" | "websearch") {
            // Chrome / HTTP work happens on this worker thread; the UI is untouched.
            self.local_host().call(name, args)
        } else if name == "site_copy" {
            // Chrome capture runs here; only the fast document batch is sent to the UI thread.
            let captured = self.local_host().call("site_copy_capture", args);
            if captured.ok {
                // `captured.data` carries the page's clips: move it into the UI request without a copy.
                self.call_ui("site_copy_apply", serde_json::json!({"captured": captured.data}))
            } else {
                captured
            }
        } else {
            self.call_ui(name, args.clone())
        };
        if envelope.ok && may_mutate(name) {
            self.steps += 1;
        }
        // The feed shows one short line per tool result; do not ship a 30 KB payload over the
        // channel only for the panel to cut it to 1 200 characters.
        let shown: String = envelope.to_text().chars().take(1_200).collect();
        let _ = self.event_tx.send(UiEvent::ToolResult { name: name.to_string(), ok: envelope.ok, text: shown });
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
    /// Wakes the window for every streamed chunk: an idle egui window draws no frames, so without
    /// this the answer and the "Thinking…" badge only appeared on the next tool call or at Done.
    ctx: egui::Context,
}

impl Provider for TeeProvider<'_> {
    fn stream(&self, request: &figcraft_agent::provider::ChatRequest, sink: &mut dyn EventSink) -> Result<(), ProviderError> {
        let mut tee = TeeSink { inner: sink, tx: self.tx.clone(), ctx: self.ctx.clone(), thinking: false };
        self.inner.stream(request, &mut tee)
    }
}

struct TeeSink<'a> {
    inner: &'a mut dyn EventSink,
    tx: mpsc::Sender<UiEvent>,
    ctx: egui::Context,
    thinking: bool,
}

impl EventSink for TeeSink<'_> {
    fn event(&mut self, event: StreamEvent) -> bool {
        match &event {
            StreamEvent::Text(text) => {
                let _ = self.tx.send(UiEvent::Text(text.clone()));
                self.ctx.request_repaint();
            }
            StreamEvent::Reasoning(_) if !self.thinking => {
                self.thinking = true;
                let _ = self.tx.send(UiEvent::Reasoning);
                self.ctx.request_repaint();
            }
            _ => {}
        }
        self.inner.event(event)
    }

    fn cancelled(&self) -> bool {
        self.inner.cancelled()
    }
}

/// Opens the floating agent window.
pub(crate) fn open_window(app: &mut FigApp) {
    app.agent.open = true;
}

/// A run outlives the window: keep answering its tool calls while it is closed, or the worker
/// would wait for the UI and the queued calls would land after the turn ended.
pub fn show(app: &mut FigApp, ctx: &egui::Context) {
    if !app.agent.open && !app.agent.running {
        return;
    }
    if !app.agent.provider_loaded {
        load_provider(app);
    }
    drain_tools(app);
    drain_events(app);
    if app.agent.pending_tool.is_some() {
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
    }
    if !app.agent.open {
        return;
    }
    sync_chat(app);
    refresh_history_offer(app);
    let screen = ctx.content_rect();
    // The chat starts as tall as the editor and can be dragged shorter; the size is then the
    // user's until they reset it.
    let height = (screen.height() - 8.0).max(320.0);
    let default_pos = egui::pos2((screen.right() - 660.0).max(screen.left() + 8.0), screen.top() + 4.0);
    let mut window_open = true;
    let mut actions = WindowActions::default();
    let window_id = egui::Id::unique(("agent_window", app.agent.window_session));
    let first_frame = !app.agent.window_sized;
    let mut window = egui::Window::new(tr("Agent"))
        .id(window_id)
        .open(&mut window_open)
        .movable(true)
        .resizable(true)
        .default_size(egui::vec2(620.0, height))
        .default_pos(default_pos)
        .min_width(420.0)
        .min_height(320.0);
    if first_frame {
        // `default_size` loses to a remembered window; the first frame pins the editor-height size
        // once, then the title bar and the resize grip are the user's.
        window = window.fixed_size(egui::vec2(620.0, height)).fixed_pos(default_pos);
    }
    window.show(ctx, |ui| {
        egui::Frame::new().inner_margin(egui::Margin::symmetric(12, 10)).show(ui, |ui| {
            actions = window_content(app, ui);
        });
    });
    if first_frame {
        app.agent.window_sized = true;
    }
    if !window_open {
        app.agent.open = false;
    }
    handle_actions(app, actions, ctx);
}

/// The visible chat keeps the recent tail; the model context in `conversation` is not trimmed.
const MAX_CHAT_LINES: usize = 500;

fn trim_chat_lines(lines: &mut Vec<Line>) {
    let excess = lines.len().saturating_sub(MAX_CHAT_LINES);
    if excess > 0 {
        lines.drain(..excess);
    }
}

/// Loads the open document's conversation into the visible transcript and the model context when
/// the document changes. A chat that already belongs to this document is kept as it is: past
/// turns stay in the feed and in `conversation`, and typing a follow-up continues the same
/// conversation instead of starting over.
fn sync_chat(app: &mut FigApp) {
    let path = app.session.ds().ok().and_then(|ds| ds.path.as_ref().map(PathBuf::from));
    let revision = app.session.ds().ok().map(|ds| ds.revision);
    if app.agent.chat_ready && app.agent.chat_doc == path {
        // Keep the fingerprint current after manual edits between turns, so a later Save As is
        // still recognised as the same document.
        if !app.agent.running && !app.agent.conversation.is_empty() && revision != app.agent.chat_revision {
            app.agent.chat_revision = revision;
            app.agent.chat_fingerprint = app.session.doc().ok().map(document_fingerprint);
        }
        return;
    }
    let store = app.services.config_dir().map(|dir| HistoryStore::new(dir.join("history")));
    if app.agent.chat_ready && !app.agent.conversation.is_empty() {
        let previous = app.agent.chat_doc.clone();
        let current_fp = app.session.doc().ok().map(document_fingerprint);
        match (previous, path.as_ref()) {
            // An unsaved document was saved for the first time: keep the chat and persist it.
            (None, Some(new)) if app.agent.chat_fingerprint.is_some() && app.agent.chat_fingerprint == current_fp => {
                if let Some(store) = &store {
                    persist_conversation(store, new, &app.agent.conversation, current_fp.clone());
                }
                app.agent.chat_doc = Some(new.clone());
                app.agent.chat_fingerprint = current_fp;
                app.agent.chat_revision = revision;
                return;
            }
            // The same document saved under another path: move its history with it.
            (Some(old), Some(new)) if &old != new => {
                let same_doc = app.agent.chat_fingerprint.is_some() && app.agent.chat_fingerprint == current_fp;
                if same_doc
                    && let Some(store) = &store
                    && !store.has_history(new)
                {
                    let _ = store.move_path(&old, new);
                    app.agent.chat_doc = Some(new.clone());
                    app.agent.chat_fingerprint = current_fp;
                    app.agent.chat_revision = revision;
                    return;
                }
            }
            _ => {}
        }
    }
    app.agent.chat_ready = true;
    app.agent.chat_doc = path.clone();
    app.agent.lines.clear();
    app.agent.conversation.clear();
    app.agent.chat_fingerprint = None;
    app.agent.chat_revision = revision;
    let Some(path) = path else {
        return;
    };
    let Some(dir) = app.services.config_dir() else {
        return;
    };
    let messages = HistoryStore::new(dir.join("history")).messages(&path);
    app.agent.conversation = messages.clone();
    app.agent.lines = chat_lines(messages);
    trim_chat_lines(&mut app.agent.lines);
    app.agent.chat_fingerprint = app.session.doc().ok().map(document_fingerprint);
}

/// Writes an in-memory conversation (from a document that had no path yet) under a new path.
fn persist_conversation(store: &HistoryStore, path: &Path, conversation: &[Message], fingerprint: Option<String>) {
    let prompt = conversation.iter().find(|m| m.role == Role::User).map(|m| m.text.clone()).unwrap_or_default();
    let answer =
        conversation.iter().rev().find(|m| m.role == Role::Assistant && !m.text.trim().is_empty()).map(|m| m.text.clone()).unwrap_or_default();
    let record = HistoryRecord::now(prompt, answer).with_messages(conversation.to_vec()).with_fingerprint(fingerprint);
    let _ = store.append(path, &record);
}

fn chat_lines(messages: Vec<Message>) -> Vec<Line> {
    messages
        .into_iter()
        .filter_map(|message| {
            if message.role == Role::System {
                return None;
            }
            let text = message.text.trim();
            if text.is_empty() && message.tool_calls.is_empty() {
                return None;
            }
            let text = if text.is_empty() {
                let names: Vec<&str> = message.tool_calls.iter().map(|call| call.name.as_str()).collect();
                format!("→ {}", names.join(", "))
            } else {
                text.to_string()
            };
            Some(Line { role: message.role.as_str().to_string(), text })
        })
        .collect()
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
        undo_turn(app);
    }
    if actions.run {
        start_run(app, ctx);
    }
}

/// Rolls back the last turn's agent edits with a three-way merge: user edits made after the turn
/// stay, conflicts are shown in the status line, and the rollback is one normal undo step (R38).
fn undo_turn(app: &mut FigApp) {
    let Some(turn) = app.agent.turn_undo.take() else { return };
    match app.session.revert_agent_edits(&turn.edits) {
        Ok(report) => {
            if report.changed {
                app.agent.can_continue = false;
            }
            let removed = report.removed_nodes.to_string();
            let restored = report.restored_nodes.to_string();
            let reverted = report.reverted_nodes.to_string();
            if report.conflicts.is_empty() {
                app.agent.status = trf(
                    "Turn undone: {removed} removed, {restored} restored, {reverted} reverted.",
                    &[("removed", &removed), ("restored", &restored), ("reverted", &reverted)],
                );
            } else {
                let shown: Vec<String> = report.conflicts.iter().take(3).cloned().collect();
                let mut list = shown.join("; ");
                let more = report.conflicts.len().saturating_sub(shown.len());
                if more > 0 {
                    list.push_str(&trf(" (+{n} more)", &[("n", &more.to_string())]));
                }
                let n = report.conflicts.len().to_string();
                app.agent.status = trf("Turn undone; {n} conflicting edits were left as is: {list}", &[("n", &n), ("list", &list)]);
            }
        }
        Err(error) => {
            app.agent.status = trf("Couldn't undo the turn: {error}", &[("error", &error.to_string())]);
        }
    }
}

fn load_provider(app: &mut FigApp) {
    let mut roots = Vec::new();
    let mut search_base = None;
    if let Some(dir) = app.services.config_dir() {
        let settings = AgentSettings::load_from(&AgentSettings::path_in(&dir));
        search_base = settings.search_base.clone();
        roots = settings.file_roots.clone();
    }
    let rt = &mut app.agent;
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
    // The design state is recomputed only when the document revision or view actually changed (a
    // user edit or pan/zoom while the model thinks); an idle panel rebuilds nothing every frame.
    if app.agent.running {
        let signature = design_state_signature(&app.session);
        if signature.is_some() && signature != app.agent.state_signature {
            refresh_design_state(app, signature);
        }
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
    // A full-page render can take a noticeable moment on the CPU; run it against a document
    // snapshot on its own thread so the window keeps drawing while the screenshot is made.
    if request.name == "screenshot"
        && let Ok(ds) = app.session.ds()
    {
        let doc = ds.doc.clone();
        let page = ds.page;
        let args = request.args;
        let reply = request.reply;
        std::thread::spawn(move || {
            let envelope = figcraft_agent::render::screenshot_envelope(&doc, page, &args);
            let _ = reply.send(envelope);
        });
        return;
    }
    // Exports render and encode large images or vectors, sometimes for several seconds. They only
    // read the document and write a file, so they run on a snapshot and a background thread.
    if matches!(request.name.as_str(), "export" | "export_assets")
        && let Some(session) = app.session.snapshot_active()
    {
        let name = request.name;
        let args = request.args;
        let reply = request.reply;
        std::thread::spawn(move || {
            let mut host = SessionHost::new(session);
            let envelope = host.call(&name, &args);
            let _ = reply.send(envelope);
        });
        return;
    }
    // Snapshot the document around the call: a changed snapshot is one recorded agent edit for
    // granular turn undo (R38).
    let before = app.session.ds().ok().map(|ds| (ds.uid, ds.doc.clone()));
    let session = std::mem::replace(&mut app.session, Session::empty());
    let services = std::mem::take(&mut app.agent.services);
    let mut host = SessionHost::from_parts(session, services);
    let envelope = host.call(&request.name, &request.args);
    let (session, services) = host.into_parts();
    app.session = session;
    app.agent.services = services;
    if let Some((doc_uid, before_doc)) = before
        && let Ok(ds) = app.session.ds()
        && !Arc::ptr_eq(&before_doc, &ds.doc)
    {
        let after_doc = ds.doc.clone();
        app.agent.turn_edits.push(figcraft_engine::AgentEdit { doc_uid, label: request.name.clone(), before: before_doc, after: after_doc });
    }
    // Refresh before answering the worker: its next model request reads this state, so it sees
    // the document as the tool just left it (R31), not as it was before the edit.
    let signature = design_state_signature(&app.session);
    refresh_design_state(app, signature);
    let _ = request.reply.send(envelope);
}

fn design_state_signature(session: &Session) -> Option<(u64, u64, u64, u64)> {
    let ds = session.ds().ok()?;
    Some((ds.revision, ds.view.zoom.to_bits(), ds.view.vw.to_bits(), ds.view.vh.to_bits()))
}

/// Publishes the session's current design state to the worker's shared slot.
fn refresh_design_state(app: &mut FigApp, signature: Option<(u64, u64, u64, u64)>) {
    let state = figcraft_agent::tools::design_state(&mut app.session);
    if let Ok(mut slot) = app.agent.state.lock() {
        *slot = state;
    }
    app.agent.state_signature = signature;
}

fn deny_pending(app: &mut FigApp, reason: &str) {
    if let Some(pending) = app.agent.pending_tool.take() {
        let _ = pending.request.reply.send(ToolEnvelope::err("denied", reason).with_hint("ask the user again only if they want to retry"));
    }
}

/// Tools that write outside the document, download, or paste from the OS clipboard (R14).
fn is_write_command(id: &str) -> bool {
    matches!(id, "file.save" | "file.saveAs" | "file.export" | "file.exportSvg" | "file.exportLayers" | "file.exportFramesPdf")
}

fn needs_approval(name: &str, args: &Value) -> bool {
    if matches!(name, "save_file" | "export" | "export_assets" | "asset_download" | "clipboard_paste" | "file_write") {
        return true;
    }
    // The same writes through `run_command` or a batch must not slip past the card.
    name == "run_command" && args.get("id").and_then(Value::as_str).is_some_and(is_write_command)
        || name == "batch"
            && args
                .get("commands")
                .and_then(Value::as_array)
                .is_some_and(|commands| commands.iter().any(|c| c.get("command").and_then(Value::as_str).is_some_and(is_write_command)))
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
    // A long conversation can queue hundreds of tool lines; keep the visible tail bounded.
    trim_chat_lines(&mut app.agent.lines);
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
            let mark = if ok { "✓" } else { "✗" };
            app.agent.lines.push(Line { role: "tool".into(), text: format!("{mark} {name}: {text}") });
            app.agent.after_tool = true;
        }
        UiEvent::Done { outcome, added, steps, .. } => {
            let doc_uid = app.session.ds().ok().map(|ds| ds.uid).unwrap_or(0);
            let edits = std::mem::take(&mut app.agent.turn_edits);
            let prompt = {
                let rt = &mut app.agent;
                rt.running = false;
                rt.stop = None;
                rt.interventions = None;
                rt.pending_tool = None;
                rt.approved_tools.clear();
                rt.turn_undo = Some(TurnUndo { steps, doc_uid, edits });
                rt.tool_rx = None;
                rt.event_rx = None;
                rt.can_continue = matches!(outcome, RunOutcome::Stopped { .. });
                rt.status = outcome_text(&outcome, steps);
                // The turn is over: the bytes go, the history keeps the names, types and text (R27.1).
                // The live events already appended the answer to `lines`; replacing them would erase
                // the earlier turns of the chat.
                rt.attachments.clear();
                rt.attachment_message.clear();
                rt.attachment_is_error = false;
                // The next message in this chat continues from everything this turn added, even
                // when the document has no path and nothing was written to disk.
                rt.conversation.extend(added.iter().cloned());
                rt.last_prompt.clone()
            };
            let fingerprint = save_history(app, &prompt, &added, &outcome);
            app.agent.chat_fingerprint = fingerprint;
            app.agent.chat_revision = app.session.ds().ok().map(|ds| ds.revision);
        }
    }
}

/// A one-line close for a turn: what happened. The model and context usage stay out of the chat.
fn outcome_text(outcome: &RunOutcome, steps: usize) -> String {
    let steps = steps.to_string();
    match outcome {
        RunOutcome::Done { .. } => trf("Done · {steps} steps", &[("steps", &steps)]),
        RunOutcome::Stopped { .. } => trf("Stopped after {steps} steps", &[("steps", &steps)]),
        RunOutcome::Failed { error, .. } => trf("Failed: {error}", &[("error", error)]),
    }
}

fn may_mutate(name: &str) -> bool {
    matches!(name, "create_node" | "set_properties" | "delete_nodes" | "batch" | "run_command" | "undo" | "redo" | "asset_download" | "site_copy")
}

/// Saves the turn to the document's history file when it has a path; returns the document
/// fingerprint after the turn either way (an unsaved chat still needs it to survive its save).
fn save_history(app: &mut FigApp, prompt: &str, added: &[Message], outcome: &RunOutcome) -> Option<String> {
    let fingerprint = app.session.doc().ok().map(document_fingerprint);
    if let Some(dir) = app.services.config_dir()
        && let Some(path) = app.session.ds().ok().and_then(|ds| ds.path.clone())
    {
        let answer: String = added
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .map(|m| m.text.as_str())
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let record =
            HistoryRecord::now(prompt, answer).with_messages(added.to_vec()).with_turn(outcome.steps()).with_fingerprint(fingerprint.clone());
        let _ = HistoryStore::new(dir.join("history")).append(std::path::Path::new(&path), &record);
    }
    fingerprint
}

fn start_run(app: &mut FigApp, ctx: &egui::Context) {
    if app.agent.running {
        return;
    }
    sync_chat(app);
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
    // The chat in memory already holds the document's history and this session's turns; the old
    // code re-read the whole history file on every message and started from nothing for an
    // unsaved document, so a follow-up looked like a brand-new conversation.
    let prior = app.agent.conversation.clone();
    let prior_len = prior.len();

    let (tool_tx, tool_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    let initial_signature = design_state_signature(&app.session);
    let state = Arc::new(Mutex::new(figcraft_agent::tools::design_state(&mut app.session)));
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
    let worker_net = app.agent.services.net.clone();
    let worker_search_base = app.agent.services.search_base.clone();
    std::thread::spawn(move || {
        let provider = OpenAiProvider::new(worker_profile.base_url.clone(), worker_profile.api_key.clone());
        let tee = TeeProvider { inner: &provider, tx: worker_events.clone(), ctx: worker_ctx.clone() };
        let mut host = UiToolHost {
            tool_tx,
            event_tx: worker_events.clone(),
            ctx: worker_ctx.clone(),
            state: worker_state,
            steps: 0,
            net: worker_net,
            search_base: worker_search_base,
        };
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
            vision: worker_profile.supports_vision,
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
        let outcome = agent.run();
        let added = agent.transcript().messages_from(prior_len);
        drop(agent);
        let steps = host.steps;
        let _ = worker_events.send(UiEvent::Done { outcome, added, steps });
        worker_ctx.request_repaint();
    });

    let rt = &mut app.agent;
    rt.services.renderer = Some(Box::new(figcraft_agent::render::render_png));
    rt.running = true;
    rt.after_tool = false;
    rt.status = tr("Working…").to_string();
    // The earlier turns stay in the feed: the chat is one continuing conversation.
    rt.prompt.clear();
    rt.can_continue = false;
    let shown_prompt = if prompt.is_empty() { tr("Attachments").to_string() } else { prompt.clone() };
    rt.lines.push(Line { role: "user".into(), text: shown_prompt });
    trim_chat_lines(&mut rt.lines);
    rt.last_prompt = prompt;
    rt.attachment_message.clear();
    rt.attachment_is_error = false;
    rt.tool_rx = Some(tool_rx);
    rt.event_rx = Some(event_rx);
    rt.stop = Some(stop);
    rt.interventions = Some(interventions);
    rt.pending_tool = None;
    rt.approved_tools.clear();
    rt.turn_edits.clear();
    rt.state = state;
    rt.state_signature = initial_signature;
}

#[cfg(test)]
mod tests {
    use super::*;
    use figcraft_agent::provider::{Message, ToolCall};

    #[test]
    fn chat_lines_keep_the_whole_conversation_not_only_the_last_turn() {
        let call = ToolCall { id: "c1".into(), name: "create_node".into(), arguments: "{}".into() };
        let lines = chat_lines(vec![
            Message::user("make a card"),
            Message::assistant_calls("", vec![call.clone()]),
            Message::tool_result(&call, "{\"ok\":true}"),
            Message::assistant("The card is ready."),
            Message::user("make it blue"),
        ]);
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0].role, "user");
        assert!(lines[1].text.contains("create_node"));
        assert!(lines[3].text.contains("The card is ready"));
        assert_eq!(lines[4].text, "make it blue");
    }

    #[test]
    fn trim_chat_lines_keeps_the_recent_tail() {
        let mut lines: Vec<Line> = (0..MAX_CHAT_LINES + 7).map(|i| Line { role: "tool".into(), text: i.to_string() }).collect();
        trim_chat_lines(&mut lines);
        assert_eq!(lines.len(), MAX_CHAT_LINES);
        assert_eq!(lines.first().map(|l| l.text.as_str()), Some("7"));
    }

    #[test]
    fn undo_turn_reverts_the_agent_edit_and_keeps_later_user_edits() {
        let mut u = crate::layers_drag_tests::Ui::new(Session::new());
        let page = u.app.session.page().expect("page");
        let created = u
            .app
            .session
            .execute(
                "node.create",
                &serde_json::json!({"type": "rectangle", "parent": page, "x": 0, "y": 0, "width": 100, "height": 50, "name": "Card"}),
            )
            .expect("create");
        let id = created["id"].as_u64().expect("id");
        let ds = u.app.session.ds().expect("doc state");
        let doc_uid = ds.uid;
        let before = ds.doc.clone();
        u.app.session.execute("node.set", &serde_json::json!({"ids": [id], "props": {"name": "Hero card"}})).expect("agent edit");
        let after = u.app.session.ds().expect("doc state").doc.clone();
        u.app.agent.turn_undo =
            Some(TurnUndo { steps: 1, doc_uid, edits: vec![figcraft_engine::AgentEdit { doc_uid, label: "set_properties".into(), before, after }] });
        // The user adds a layer after the turn and changes the card's fill (a field the agent did not touch).
        u.app
            .session
            .execute(
                "node.create",
                &serde_json::json!({"type": "rectangle", "parent": page, "x": 200, "y": 0, "width": 20, "height": 20, "name": "User note"}),
            )
            .expect("user node");
        u.app.session.execute("node.set", &serde_json::json!({"ids": [id], "props": {"fill": "#00aa00"}})).expect("user edit");
        undo_turn(&mut u.app);
        let doc = u.app.session.doc().expect("doc");
        let node = doc.node(figcraft_engine::doc::NodeId(id)).expect("card still there");
        assert_eq!(node.name, "Card", "the agent's rename is reverted");
        assert!(node.fills != Vec::new(), "the user's fill stays");
        assert_eq!(doc.find_by_name("User note", None).len(), 1, "the user's layer stays");
        assert!(u.app.agent.status.contains("Turn undone"), "{}", u.app.agent.status);
        assert!(u.app.agent.turn_undo.is_none(), "the turn undo is consumed");
    }

    #[test]
    fn an_unsaved_chats_conversation_persists_when_the_document_gets_a_path() {
        let dir = std::env::temp_dir().join(format!("design-s-agent-conversation-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let store = HistoryStore::new(&dir);
        let doc = dir.join("saved.figcraft");
        let conversation = vec![Message::user("make a card"), Message::assistant("Made the card.")];
        persist_conversation(&store, &doc, &conversation, Some("fp1".into()));
        assert_eq!(store.messages(&doc), conversation);
        assert_eq!(store.last_fingerprint(&doc).as_deref(), Some("fp1"));
        assert!(store.has_history(&doc));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! The engine-backed tool host (R19).
//!
//! Every agent action reaches the document through `Session::execute_as`, so the agent dispatches
//! exactly the ids the menus, shortcuts, palette and CLI dispatch. Nothing here touches the
//! document directly: a tool call either runs a registered command or reads through the engine's
//! public inspection API.

mod audit;
mod browser;
mod clipboard;
mod design;
mod document;
mod files;
mod net;
mod screenshot;
mod site_copy;
mod skills;

#[cfg(test)]
mod tests;

use serde_json::{Map, Value, json};

use figcraft_engine::Session;
use figcraft_engine::doc::NodeId;

use crate::context::DesignState;
use crate::files::FileTools;
use crate::skills::{LoadedSkills, SkillLibrary};
use crate::tools::{ToolEnvelope, ToolHost};

/// The agent's name, as it appears in presence and comment authorship.
pub const AGENT_NAME: &str = "DESIGN-S";

/// Renders layers to PNG for `screenshot`. The app supplies this (it owns the renderer); a
/// headless host leaves it out and the tool says so instead of pretending.
pub type Renderer = Box<dyn FnMut(&Session, &[NodeId], f64) -> Result<Vec<u8>, String>>;

/// The system clipboard, supplied by the app. `write_text` needs the user's confirmation because a
/// clipboard write is an action outside the document (R14).
pub trait Clipboard {
    fn read_text(&mut self) -> Result<Option<String>, String>;
    fn write_text(&mut self, text: &str) -> Result<(), String>;
    /// The clipboard's image as straight RGBA pixels, when it holds one.
    fn read_image(&mut self) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
        Ok(None)
    }
    /// Writes RGBA pixels to the clipboard as an image.
    fn write_image(&mut self, _width: u32, _height: u32, _rgba: &[u8]) -> Result<(), String> {
        Err("this host cannot write images to the clipboard".into())
    }
}

/// The parts of the host that outlive one tool call: the skill library, file access, clipboard and
/// renderer. The UI keeps this between calls and lends it to a host.
pub struct HostServices {
    pub renderer: Option<Renderer>,
    pub skills: SkillLibrary,
    pub loaded: LoadedSkills,
    pub files: FileTools,
    pub clipboard: Option<Box<dyn Clipboard>>,
    /// Network policy for `webfetch`, `websearch`, `asset_download` and the browser (R5).
    pub net: crate::net::FetchOptions,
    /// The SearXNG-compatible endpoint `websearch` uses; none means search is unavailable.
    pub search_base: Option<String>,
    pub notes: Vec<String>,
}

impl Default for HostServices {
    fn default() -> Self {
        Self {
            renderer: None,
            skills: SkillLibrary::embedded(),
            loaded: LoadedSkills::new(),
            files: FileTools::default(),
            clipboard: None,
            net: crate::net::FetchOptions::default(),
            search_base: None,
            notes: Vec::new(),
        }
    }
}

/// A [`ToolHost`] over an open [`Session`].
pub struct SessionHost {
    pub(super) session: Session,
    pub(super) services: HostServices,
}

impl SessionHost {
    pub fn new(session: Session) -> Self {
        Self::from_parts(session, HostServices::default())
    }

    /// Build a host over a session and services the caller keeps (the app lends its services for
    /// one tool call and takes them back).
    pub fn from_parts(session: Session, mut services: HostServices) -> Self {
        if let Ok(ds) = session.ds()
            && let Some(path) = &ds.path
            && let Some(parent) = std::path::Path::new(path).parent()
        {
            services.files.roots.add_document_folder(parent);
        }
        Self { session, services }
    }

    pub fn into_parts(self) -> (Session, HostServices) {
        (self.session, self.services)
    }

    pub fn services(&self) -> &HostServices {
        &self.services
    }

    pub fn services_mut(&mut self) -> &mut HostServices {
        &mut self.services
    }

    pub fn with_clipboard(mut self, clipboard: Box<dyn Clipboard>) -> Self {
        self.services.clipboard = Some(clipboard);
        self
    }

    /// Network policy for the outbound tools; tests allow loopback, the product does not (R5).
    pub fn with_net(mut self, options: crate::net::FetchOptions) -> Self {
        self.services.net = options;
        self
    }

    /// The SearXNG-compatible endpoint `websearch` uses (R5).
    pub fn with_search_base(mut self, base: impl Into<String>) -> Self {
        self.services.search_base = Some(base.into());
        self
    }

    /// Adds a folder the user allowed (R27.3).
    pub fn add_file_root(&mut self, folder: impl Into<std::path::PathBuf>) {
        self.services.files.roots.add_user_folder(folder);
    }

    pub fn file_tools(&mut self) -> &mut FileTools {
        &mut self.services.files
    }

    pub fn skills(&self) -> &SkillLibrary {
        &self.services.skills
    }

    pub fn loaded_skills(&self) -> Vec<String> {
        self.services.loaded.names()
    }

    /// Takes the notes accumulated since the last call, for the panel's transcript.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.services.notes)
    }

    pub fn with_renderer(mut self, renderer: Renderer) -> Self {
        self.services.renderer = Some(renderer);
        self
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut Session {
        &mut self.session
    }

    pub fn into_session(self) -> Session {
        self.session
    }

    /// The open document's folder joins the file tools' roots after an open or a save-as.
    pub(super) fn note_document_folder(&mut self) {
        if let Ok(ds) = self.session.ds()
            && let Some(path) = &ds.path
            && let Some(parent) = std::path::Path::new(path).parent()
        {
            self.services.files.roots.add_document_folder(parent);
        }
    }

    pub(super) fn run(&mut self, id: &str, params: &Value) -> ToolEnvelope {
        match self.session.execute_as(Some(AGENT_NAME), id, params) {
            Ok(value) => match self.copy_result_to_clipboard(id, &value) {
                Some(envelope) => envelope,
                None => ToolEnvelope::ok(value),
            },
            Err(error) => command_error(id, &error.to_string()),
        }
    }

    /// Copy-as commands form their content in the engine; the OS clipboard is the host's job (R7).
    /// The model only sees a short receipt, never the base64 pixels.
    fn copy_result_to_clipboard(&mut self, id: &str, value: &Value) -> Option<ToolEnvelope> {
        let (text, hint) = match id {
            "edit.copyAsText" => (value.get("text").and_then(Value::as_str)?.to_string(), "copied the selected text"),
            "edit.copyAsCss" => (value.get("css").and_then(Value::as_str)?.to_string(), "copied the selected layer's CSS"),
            "edit.copyAsSvg" => (value.get("svg").and_then(Value::as_str)?.to_string(), "copied the selection as SVG"),
            "edit.copyLink" => (value.get("link").and_then(Value::as_str)?.to_string(), "copied the layer link"),
            "edit.copyAsPng" => {
                use base64::Engine as _;
                let width = value.get("width").and_then(Value::as_u64)? as u32;
                let height = value.get("height").and_then(Value::as_u64)? as u32;
                let rgba = base64::engine::general_purpose::STANDARD.decode(value.get("rgba")?.as_str()?).ok()?;
                let Some(clipboard) = self.services.clipboard.as_mut() else {
                    return Some(not_available("clipboard"));
                };
                return Some(match clipboard.write_image(width, height, &rgba) {
                    Ok(()) => ToolEnvelope::ok(json!({"copied": "png", "width": width, "height": height}))
                        .with_hint("the image is on the system clipboard; paste it into another app"),
                    Err(message) => ToolEnvelope::err("clipboard_write_failed", message),
                });
            }
            _ => return None,
        };
        let Some(clipboard) = self.services.clipboard.as_mut() else {
            return Some(not_available("clipboard"));
        };
        Some(match clipboard.write_text(&text) {
            Ok(()) => ToolEnvelope::ok(json!({"copied": id, "chars": text.chars().count()})).with_hint(hint),
            Err(message) => ToolEnvelope::err("clipboard_write_failed", message),
        })
    }
}

/// Maps an engine error to the envelope's code, keeping the engine's text.
pub(super) fn command_error(id: &str, message: &str) -> ToolEnvelope {
    let lower = message.to_lowercase();
    let code = if lower.contains("unknown command") {
        "unknown_command"
    } else if lower.contains("not found") || lower.contains("no such") {
        "not_found"
    } else if lower.contains("unknown") || lower.contains("invalid") || lower.contains("must be") {
        "invalid_params"
    } else if lower.contains("disabled") || lower.contains("read-only") {
        "not_allowed"
    } else {
        "command_failed"
    };
    let hint = match code {
        "unknown_command" => "call describe_command to see the id and its parameters, or list_commands to find one",
        "not_found" => "re-read the document with design_context or inspect_document; the node may have been deleted",
        "invalid_params" => "check the parameter names and types with describe_command",
        "not_allowed" => "the document or preview refuses this command right now; report it instead of forcing it",
        _ => "read the document state and adjust the call instead of retrying unchanged",
    };
    ToolEnvelope::err(code, format!("{id}: {message}").replace("FigCraft", "DESIGN-S")).with_hint(hint)
}

pub(super) fn id_of(value: &Value) -> Option<NodeId> {
    figcraft_engine::params::id_of(value)
}

pub(super) fn ids_of(value: Option<&Value>) -> Option<Vec<NodeId>> {
    let array = value?.as_array()?;
    Some(array.iter().filter_map(id_of).collect())
}

pub(super) fn normalize_props(props: &mut Map<String, Value>) {
    for key in ["fill", "stroke", "background", "fills", "strokes"] {
        if let Some(value) = props.get_mut(key) {
            figcraft_engine::params::normalize_paint(value);
        }
    }
    // Models write line height as a multiplier (1.2) far more often than as 1.2 px, which would
    // stack every line on top of the last. The engine's bare number is pixels, so a plausible
    // multiplier becomes a percent here.
    if let Some(value) = props.get_mut("lineHeight") {
        multiplier_or_pixels(value, 100.0, 5.0);
    }
    // Tracking is only an em-style multiplier below 1: -0.02 is -2%, while -2 and 2 are pixels
    // that designers actually use.
    if let Some(value) = props.get_mut("letterSpacing") {
        multiplier_or_pixels(value, 100.0, 1.0);
    }
}

/// A bare non-zero number up to `max` becomes `n * factor` percent; anything else is left alone.
fn multiplier_or_pixels(value: &mut Value, factor: f64, max: f64) {
    let number = match value {
        Value::Number(_) => value.as_f64(),
        Value::String(text) if !text.trim().ends_with('%') => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    if let Some(n) = number
        && n.abs() > 0.0
        && n.abs() <= max
    {
        *value = Value::String(format!("{}%", n * factor));
    }
}

pub(super) fn missing(what: &str) -> ToolEnvelope {
    ToolEnvelope::err("invalid_params", format!("`{what}` is required"))
        .with_hint("read the tool's schema; describe_command documents engine parameters")
}

pub(super) fn not_available(what: &str) -> ToolEnvelope {
    ToolEnvelope::err("not_available", format!("{what} is not wired in this build"))
        .with_hint("say so in your answer instead of claiming the work was done")
}

impl ToolHost for SessionHost {
    fn call(&mut self, name: &str, args: &Value) -> ToolEnvelope {
        match name {
            "design_context" => self.run("inspect.designContext", args),
            "inspect_document" => self.inspect_document(args),
            "get_node" => self.get_node(args),
            "create_node" => self.create_node(args),
            "set_properties" => self.set_properties(args),
            "delete_nodes" => self.delete_nodes(args),
            "batch" => self.batch(args),
            "command_search" => self.command_search(args),
            "run_command" => self.run_command(args),
            "describe_command" => self.describe_command(args),
            "create_screen" => self.create_screen(args),
            "select" => self.select(args),
            "undo" => self.run("edit.undo", &json!({})),
            "redo" => self.run("edit.redo", &json!({})),
            "screenshot" => self.screenshot(args),
            "design_audit" => self.design_audit(args),
            "design_fix" => self.design_fix(args),
            "skill_search" => self.skill_search(args),
            "skill_read" => self.skill_read(args),
            "file_read" => self.services.files.read(args),
            "file_write" => {
                let confirm = args.get("confirm").and_then(Value::as_bool).unwrap_or(false);
                self.services.files.write(args, confirm)
            }
            "file_list" => self.services.files.list(args),
            "clipboard_read" => self.clipboard_read(),
            "clipboard_write" => self.clipboard_write(args),
            "clipboard_paste" => self.clipboard_paste(args),
            "browser" => self.browser(args),
            "site_copy" => self.site_copy(args),
            "site_copy_capture" => self.site_copy_capture(args),
            "site_copy_apply" => self.site_copy_apply(args),
            "webfetch" => self.webfetch(args),
            "websearch" => self.websearch(args),
            "asset_download" => self.asset_download(args),
            "list_commands" => self.list_commands(args),
            "open_file" => self.open_file(args),
            "save_file" => self.save_file(args),
            "export" => self.export(args),
            "export_assets" => self.export_assets(args),
            other => ToolEnvelope::err("unknown_tool", format!("no tool named {other}"))
                .with_hint("the core tools are design_context, inspect_document, get_node, create_node, set_properties, delete_nodes, batch, run_command, describe_command, select, undo, redo, screenshot"),
        }
    }

    fn design_state(&mut self) -> Option<DesignState> {
        design_state(&mut self.session)
    }
}

/// The volatile state block the loop injects: file, page, frames, selection, zoom (R31).
pub fn design_state(session: &mut Session) -> Option<DesignState> {
    let ds = session.ds().ok()?;
    let selection = ds.selection.iter().map(|id| id.to_string()).collect::<Vec<_>>();
    let frames: Vec<String> = ds
        .doc
        .page_of(ds.page)
        .and_then(|page| ds.doc.node(page))
        .map(|page| {
            page.children
                .iter()
                .filter_map(|id| ds.doc.node(*id))
                .filter(|n| matches!(n.kind, figcraft_engine::doc::NodeKind::Frame))
                .map(|n| n.name.clone())
                .take(12)
                .collect()
        })
        .unwrap_or_default();
    Some(DesignState {
        file: ds.path.clone().or_else(|| Some(ds.doc.name.clone())),
        page: ds.doc.page_of(ds.page).and_then(|p| ds.doc.node(p)).map(|p| p.name.clone()),
        frames,
        selection,
        zoom: Some(format!("{:.0}%", ds.view.zoom * 100.0)),
        viewport: Some(format!("{:.0}×{:.0}", ds.view.vw, ds.view.vh)),
        snapshot: Some(crate::context::DocSnapshot::new(ds.doc.clone(), ds.page, ds.revision)),
        ..DesignState::default()
    })
}

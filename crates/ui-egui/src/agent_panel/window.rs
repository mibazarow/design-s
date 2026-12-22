//! The agent window's contents: header, history banner, attachments, prompt and transcript.

use egui::{RichText, Stroke};

use crate::i18n::{tr, trf};
use crate::theme::Tokens;
use crate::{FigApp, a11y};

use super::Line;
use super::attachments::{attachment_type_label, format_bytes};

/// What the window asked for this frame; [`super::show`] acts on it after the window closes.
#[derive(Default)]
pub(super) struct WindowActions {
    pub(super) run: bool,
    pub(super) undo: usize,
    pub(super) attach: bool,
    pub(super) paste: bool,
    pub(super) continue_history: bool,
    pub(super) dismiss_history: bool,
    pub(super) allow_tool: bool,
    pub(super) allow_tool_always: bool,
    pub(super) deny_tool: bool,
}

pub(super) fn window_content(app: &mut FigApp, ui: &mut egui::Ui) -> WindowActions {
    let mut actions = WindowActions::default();
    let rt = &mut app.agent;
    let t = Tokens::get(ui.ctx());
    a11y::container(ui, egui::accesskit::Role::Pane, tr("Agent"));
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        let settings = ui.small_button(tr("Provider settings"));
        a11y::named_button(&settings, tr("Provider settings"));
        if settings.clicked() {
            rt.provider_loaded = false;
            crate::dialogs::agent::open(ui.ctx());
        }
        if !rt.running && rt.can_continue {
            let cont = ui.small_button(tr("Continue"));
            a11y::named_button(&cont, tr("Continue"));
            if cont.clicked() {
                rt.prompt = tr("Continue from the current state. Finish the remaining work.").to_string();
                actions.run = true;
            }
        }
        if !rt.running
            && let Some((steps, doc_uid)) = rt.turn_undo.as_ref().filter(|turn| !turn.edits.is_empty()).map(|turn| (turn.steps.max(1), turn.doc_uid))
            && app.session.ds().ok().map(|ds| ds.uid) == Some(doc_uid)
        {
            let undo = ui.small_button(format!("{} {steps}", tr("Undo turn")));
            a11y::named_button(&undo, &format!("{} {steps}", tr("Undo turn")));
            if undo.clicked() {
                // Any positive value asks for the granular turn rollback; it works after user edits.
                actions.undo = steps.max(1);
            }
        }
    });
    if let Some(pending) = &rt.pending_tool {
        let name = pending.request.name.clone();
        let args = serde_json::to_string(&pending.request.args).unwrap_or_default();
        let args: String = args.chars().take(240).collect();
        egui::Frame::new().fill(t.field).stroke(Stroke::new(1.0, t.border)).corner_radius(8).inner_margin(10).show(ui, |ui| {
            if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                actions.deny_tool = true;
            }
            ui.label(RichText::new(trf("The agent asks to run {tool}.", &[("tool", &name)])).strong());
            ui.label(RichText::new(args).small().weak());
            ui.horizontal(|ui| {
                let allow = ui.button(tr("Allow"));
                a11y::named_button(&allow, tr("Allow"));
                if allow.clicked() {
                    actions.allow_tool = true;
                }
                let always = ui.button(tr("Allow for this turn"));
                a11y::named_button(&always, tr("Allow for this turn"));
                if always.clicked() {
                    actions.allow_tool_always = true;
                }
                let deny = ui.button(tr("Deny"));
                a11y::named_button(&deny, tr("Deny"));
                if deny.clicked() {
                    actions.deny_tool = true;
                }
            });
        });
        ui.add_space(4.0);
    }
    if let Some(offer) = rt.history_offer.clone() {
        let old = offer.old.display().to_string();
        let text = trf("Conversation history for this file was found under {path}. Continue it?", &[("path", &old)]);
        egui::Frame::new().fill(t.field).stroke(Stroke::new(1.0, t.border)).corner_radius(8).inner_margin(10).show(ui, |ui| {
            ui.label(RichText::new(text).small());
            ui.horizontal(|ui| {
                let cont = ui.small_button(tr("Continue"));
                a11y::named_button(&cont, tr("Continue"));
                if cont.clicked() {
                    actions.continue_history = true;
                }
                let fresh = ui.small_button(tr("Start fresh"));
                a11y::named_button(&fresh, tr("Start fresh"));
                if fresh.clicked() {
                    actions.dismiss_history = true;
                }
            });
        });
        ui.add_space(4.0);
    }
    if !rt.attachments.is_empty() {
        let mut remove = None;
        ui.horizontal_wrapped(|ui| {
            for (index, attachment) in rt.attachments.items().iter().enumerate() {
                let label = format!("{} · {} · {}", attachment.name, attachment_type_label(attachment.kind), format_bytes(attachment.size));
                egui::Frame::new().fill(t.field).corner_radius(6).inner_margin(egui::Margin::symmetric(7, 3)).show(ui, |ui| {
                    let response = ui.label(RichText::new(&label).small());
                    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &label));
                });
                let response = ui.small_button("×");
                a11y::button(&response, &trf("Remove {name}", &[("name", &attachment.name)]));
                if response.clicked() {
                    remove = Some(index);
                }
                if attachment.truncated {
                    ui.label(RichText::new(tr("Text truncated")).small().weak());
                }
            }
        });
        if let Some(index) = remove {
            rt.attachments.remove(index);
        }
        if rt.attachments.text_over_budget() {
            ui.label(RichText::new(tr("Attachment text is capped at 10 MB per turn; text past the cap is left out.")).small().weak());
        }
    }
    if !rt.attachment_message.is_empty() {
        let text =
            if rt.attachment_is_error { trf("Error: {message}", &[("message", &rt.attachment_message)]) } else { rt.attachment_message.clone() };
        let shown = RichText::new(&text).small();
        let response = ui.label(if rt.attachment_is_error { shown.color(ui.visuals().error_fg_color) } else { shown.weak() });
        a11y::status(&response, &text, tr("Attachment status"));
    }
    ui.add_space(6.0);
    // The conversation fills the panel; the composer stays at the bottom like a chat.
    ui.scope(|ui| {
        a11y::container(ui, egui::accesskit::Role::Region, tr("Conversation"));
        let height = (ui.available_height() - 142.0).max(120.0);
        egui::ScrollArea::vertical().stick_to_bottom(true).max_height(height).show(ui, |ui| {
            for line in &rt.lines {
                chat_line(ui, line);
            }
        });
    });
    if !rt.status.is_empty() {
        let status = ui.label(RichText::new(&rt.status).small().weak());
        a11y::status(&status, &rt.status, tr("Agent status"));
    }
    let prompt_id = ui.make_persistent_id("agent_prompt_field");
    let prompt_focused = ui.memory(|memory| memory.has_focus(prompt_id));
    // Enter sends; Shift+Enter falls through to the text field as a new line. While a turn runs,
    // Enter queues the text for the next step boundary instead of starting a second turn (R2).
    if prompt_focused && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)) {
        if rt.running {
            let text = rt.prompt.trim().to_string();
            if !text.is_empty() {
                if let Some(queue) = &rt.interventions {
                    queue.send(text.clone());
                }
                rt.lines.push(Line { role: "user".into(), text: format!("(queued) {text}") });
                rt.prompt.clear();
            }
        } else {
            actions.run = true;
        }
    }
    egui::Frame::new().fill(t.field).stroke(Stroke::new(1.0, t.border)).corner_radius(10).inner_margin(8).show(ui, |ui| {
        let prompt = ui.add(
            egui::TextEdit::multiline(&mut rt.prompt)
                .id(prompt_id)
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .frame(egui::Frame::NONE)
                .hint_text(tr("What should the agent do?")),
        );
        a11y::text(&prompt, tr("Prompt"), &rt.prompt);
        ui.horizontal(|ui| {
            let attach = ui.small_button("+");
            a11y::button(&attach, tr("Add files to the prompt"));
            if attach.clicked() {
                actions.attach = true;
            }
            let paste = ui.small_button(tr("Paste"));
            a11y::button(&paste, tr("Paste an image from the clipboard"));
            if paste.clicked() {
                actions.paste = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if rt.running {
                    let stop = ui.small_button("■");
                    a11y::named_button(&stop, tr("Stop"));
                    if stop.clicked() {
                        if let Some(stop) = &rt.stop {
                            stop.stop();
                        }
                        rt.status = tr("Stopping after the current command…").to_string();
                    }
                } else {
                    let send = ui.small_button("↑");
                    a11y::named_button(&send, tr("Send"));
                    if send.clicked() {
                        actions.run = true;
                    }
                }
            });
        });
    });
    ui.label(RichText::new(tr("Enter sends or queues a note; Shift+Enter starts a new line.")).small().weak());
    actions
}

/// One message in the chat: the user on the right, the agent and tool activity on the left.
fn chat_line(ui: &mut egui::Ui, line: &Line) {
    let t = Tokens::get(ui.ctx());
    let limit = if line.role == "tool" { 900 } else { 4_000 };
    // Short lines are borrowed as-is; only an oversized line is cut, once per frame it is drawn.
    let shown: std::borrow::Cow<'_, str> = if line.text.len() <= limit || line.text.chars().count() <= limit {
        std::borrow::Cow::Borrowed(line.text.as_str())
    } else {
        std::borrow::Cow::Owned(line.text.chars().take(limit).collect())
    };
    let shown = shown.as_ref();
    match line.role.as_str() {
        "user" => {
            let max = (ui.available_width() * 0.86).max(100.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                egui::Frame::new().fill(t.accent).corner_radius(12).inner_margin(egui::Margin::symmetric(10, 7)).show(ui, |ui| {
                    ui.set_max_width(max);
                    ui.label(RichText::new(shown).color(t.accent_on));
                });
            });
        }
        "assistant" if shown.starts_with('→') => action_row(ui, shown, &t),
        "assistant" => {
            let max = (ui.available_width() * 0.96).max(100.0);
            egui::Frame::new().fill(t.field).stroke(Stroke::new(1.0, t.border)).corner_radius(10).inner_margin(10).show(ui, |ui| {
                ui.set_max_width(max);
                ui.label(RichText::new(shown));
            });
        }
        _ => action_row(ui, shown, &t),
    }
    ui.add_space(6.0);
}

fn action_row(ui: &mut egui::Ui, shown: &str, t: &Tokens) {
    egui::Frame::new().fill(t.field).corner_radius(6).inner_margin(egui::Margin::symmetric(8, 4)).show(ui, |ui| {
        ui.label(RichText::new(shown).monospace().small().color(t.text_secondary));
    });
}

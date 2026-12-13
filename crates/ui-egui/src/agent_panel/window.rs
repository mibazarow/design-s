//! The agent window's contents: header, history banner, attachments, prompt and transcript.

use egui::RichText;

use crate::i18n::{tr, trf};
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
    a11y::container(ui, egui::accesskit::Role::Pane, tr("Agent"));
    ui.horizontal(|ui| {
        ui.strong(tr("Agent"));
        if !rt.provider_label.is_empty() {
            ui.add(egui::Label::new(RichText::new(&rt.provider_label).small().weak()).truncate());
        }
        if rt.vision {
            ui.label(RichText::new(tr("vision")).small().weak());
        }
        if rt.last_tokens > 0 {
            ui.label(RichText::new(format!("{} ctx", rt.last_tokens)).small().weak());
        }
        let settings = ui.button(tr("Provider settings"));
        a11y::named_button(&settings, tr("Provider settings"));
        if settings.clicked() {
            rt.provider_loaded = false;
            crate::dialogs::agent::open(ui.ctx());
        }
        if rt.running {
            let stop = ui.button("Stop");
            a11y::named_button(&stop, "Stop");
            if stop.clicked() {
                if let Some(stop) = &rt.stop {
                    stop.stop();
                }
                rt.status = "Stopping after the current command…".into();
            }
        } else {
            let run = ui.button("Run");
            a11y::named_button(&run, "Run");
            if run.clicked() {
                actions.run = true;
            }
            if rt.can_continue {
                let cont = ui.button("Continue");
                a11y::named_button(&cont, "Continue");
                if cont.clicked() {
                    rt.prompt = "Continue from the current state. Finish the remaining work.".into();
                    actions.run = true;
                }
            }
        }
        if !rt.running
            && let Some((steps, revision)) = rt.turn_undo
            && app.session.ds().ok().map(|ds| ds.revision) == Some(revision)
        {
            let undo = ui.button(format!("Undo turn ({steps})"));
            a11y::named_button(&undo, &format!("Undo turn ({steps})"));
            if undo.clicked() {
                actions.undo = steps;
            }
        }
    });
    if let Some(pending) = &rt.pending_tool {
        let name = pending.request.name.clone();
        let args = serde_json::to_string(&pending.request.args).unwrap_or_default();
        let args: String = args.chars().take(240).collect();
        egui::Frame::new().fill(ui.visuals().faint_bg_color).corner_radius(6).inner_margin(8).show(ui, |ui| {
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
    }
    if let Some(offer) = rt.history_offer.clone() {
        let old = offer.old.display().to_string();
        let text = trf("Conversation history for this file was found under {path}. Continue it?", &[("path", &old)]);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(text).small());
            let cont = ui.button(tr("Continue"));
            a11y::named_button(&cont, tr("Continue"));
            if cont.clicked() {
                actions.continue_history = true;
            }
            let fresh = ui.button(tr("Start fresh"));
            a11y::named_button(&fresh, tr("Start fresh"));
            if fresh.clicked() {
                actions.dismiss_history = true;
            }
        });
    }
    ui.add_enabled_ui(!rt.running, |ui| {
        ui.horizontal(|ui| {
            let attach = ui.button(tr("Attach files"));
            a11y::button(&attach, tr("Add files to the prompt"));
            if attach.clicked() {
                actions.attach = true;
            }
            let paste = ui.button(tr("Paste image"));
            a11y::button(&paste, tr("Paste an image from the clipboard"));
            if paste.clicked() {
                actions.paste = true;
            }
            if !rt.attachments.is_empty() {
                ui.label(RichText::new(tr("Attachments")).small().weak());
            }
        });
    });
    if !rt.attachments.is_empty() {
        let mut remove = None;
        ui.horizontal_wrapped(|ui| {
            for (index, attachment) in rt.attachments.items().iter().enumerate() {
                let label = format!("{} · {} · {}", attachment.name, attachment_type_label(attachment.kind), format_bytes(attachment.size));
                let chip = ui.label(RichText::new(&label).small());
                chip.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &label));
                if attachment.truncated {
                    ui.label(RichText::new(tr("Text truncated")).small().weak());
                }
                let response = ui.small_button("×");
                a11y::button(&response, &trf("Remove {name}", &[("name", &attachment.name)]));
                if response.clicked() {
                    remove = Some(index);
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
        // The error is in the words, not only in the colour.
        let text =
            if rt.attachment_is_error { trf("Error: {message}", &[("message", &rt.attachment_message)]) } else { rt.attachment_message.clone() };
        let shown = RichText::new(&text).small();
        let response = ui.label(if rt.attachment_is_error { shown.color(ui.visuals().error_fg_color) } else { shown.weak() });
        a11y::status(&response, &text, tr("Attachment status"));
    }
    ui.add_space(4.0);
    if let Some(path) = app.session.ds().ok().and_then(|ds| ds.path.clone())
        && let Some(dir) = app.services.config_dir()
    {
        let store = figcraft_agent::history::HistoryStore::new(dir.join("history"));
        let records = store.load(std::path::Path::new(&path));
        if !records.is_empty() {
            egui::CollapsingHeader::new(tr("Past turns")).id_salt("agent_past_turns").show(ui, |ui| {
                for record in records.iter().rev().take(5) {
                    let prompt: String = record.prompt.chars().take(120).collect();
                    let answer: String = record.answer.chars().take(180).collect();
                    ui.label(RichText::new(format!("{} · {}", record.time, prompt)).small().strong());
                    if !answer.trim().is_empty() {
                        ui.label(RichText::new(answer).small().weak());
                    }
                    ui.add_space(4.0);
                }
                let cont = ui.button(tr("Continue last conversation"));
                a11y::named_button(&cont, tr("Continue last conversation"));
                if cont.clicked() {
                    rt.prompt = "Continue the previous conversation.".into();
                    actions.run = true;
                }
            });
        }
    }
    // The conversation fills the panel; the composer stays at the bottom like a chat.
    ui.scope(|ui| {
        a11y::container(ui, egui::accesskit::Role::Region, tr("Conversation"));
        if rt.lines.is_empty() {
            ui.label(RichText::new(tr("Ask for a design task. Edits go through the same commands as the menus and can be undone.")).small().weak());
        }
        let height = (ui.available_height() - 132.0).max(120.0);
        egui::ScrollArea::vertical().stick_to_bottom(true).max_height(height).show(ui, |ui| {
            for line in &rt.lines {
                chat_line(ui, line);
            }
        });
    });
    if !rt.status.is_empty() {
        let status = ui.label(RichText::new(&rt.status).small());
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
    let prompt = ui.add(
        egui::TextEdit::multiline(&mut rt.prompt)
            .id(prompt_id)
            .desired_rows(2)
            .desired_width(f32::INFINITY)
            .hint_text(tr("What should the agent do?")),
    );
    a11y::text(&prompt, tr("Prompt"), &rt.prompt);
    ui.horizontal(|ui| {
        let send = ui.add_enabled(!rt.running, egui::Button::new(tr("Send")));
        a11y::named_button(&send, tr("Send"));
        if send.clicked() {
            actions.run = true;
        }
        ui.label(RichText::new(tr("Enter sends or queues a note; Shift+Enter starts a new line.")).small().weak());
    });
    actions
}

/// One message in the chat: the user on the right, the agent and tool activity on the left.
fn chat_line(ui: &mut egui::Ui, line: &Line) {
    let shown: String = line.text.chars().take(4_000).collect();
    match line.role.as_str() {
        "user" => {
            let max = (ui.available_width() * 0.86).max(100.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                egui::Frame::new().fill(ui.visuals().selection.bg_fill).corner_radius(10).inner_margin(egui::Margin::symmetric(10, 7)).show(
                    ui,
                    |ui| {
                        ui.set_max_width(max);
                        ui.label(RichText::new(shown).color(ui.visuals().selection.stroke.color));
                    },
                );
            });
        }
        "assistant" => {
            let max = (ui.available_width() * 0.92).max(100.0);
            egui::Frame::new().fill(ui.visuals().faint_bg_color).corner_radius(10).inner_margin(egui::Margin::symmetric(10, 7)).show(ui, |ui| {
                ui.set_max_width(max);
                ui.label(RichText::new(shown));
            });
        }
        _ => {
            ui.label(RichText::new(format!("tool: {shown}")).monospace().small().weak());
        }
    }
    ui.add_space(4.0);
}

//! Provider settings for the agent: an OpenAI-compatible profile (R13).
//!
//! The window edits the active profile and saves it to `agent.json`; the agent panel owns the
//! conversation, Stop and cost display.

use egui::{Context, RichText};
use figcraft_agent::provider::{ModelInfo, Profile, Secret};
use figcraft_agent::settings::AgentSettings;

use crate::FigApp;
use crate::i18n::tr;

#[derive(Clone)]
struct State {
    open: bool,
    loaded: bool,
    profiles: Vec<Profile>,
    active: usize,
    name: String,
    base_url: String,
    model: String,
    key: String,
    window: u64,
    vision: bool,
    input_price: String,
    output_price: String,
    search_base: String,
    status: String,
    models: Vec<ModelInfo>,
    context_note: String,
}

impl Default for State {
    fn default() -> Self {
        Self {
            open: false,
            loaded: false,
            profiles: Vec::new(),
            active: 0,
            name: "Default".into(),
            base_url: String::new(),
            model: String::new(),
            key: String::new(),
            window: 200_000,
            vision: false,
            input_price: String::new(),
            output_price: String::new(),
            search_base: String::new(),
            status: String::new(),
            models: Vec::new(),
            context_note: String::new(),
        }
    }
}

fn state_id() -> egui::Id {
    egui::Id::unique("design_s_agent_dialog")
}

/// Open the window from Preferences.
pub fn open(ctx: &Context) {
    ctx.data_mut(|data| {
        let mut state = data.get_temp::<State>(state_id()).unwrap_or_default();
        state.open = true;
        // Show what is saved, not edits from an earlier cancelled visit.
        state.loaded = false;
        data.insert_temp(state_id(), state);
    });
}

pub fn show(app: &mut FigApp, ctx: &Context) {
    let mut state = ctx.data_mut(|data| data.get_temp::<State>(state_id()).unwrap_or_default());
    if !state.open {
        return;
    }
    if !state.loaded {
        if let Some(dir) = app.services.config_dir() {
            let settings = AgentSettings::load_from(&AgentSettings::path_in(&dir));
            state.search_base = settings.search_base.clone().unwrap_or_default();
            state.profiles = settings.profiles.list().to_vec();
            state.active = settings.profiles.active_index();
            if let Some(profile) = state.profiles.get(state.active).cloned() {
                fill_from(&mut state, &profile);
            }
        }
        state.loaded = true;
    }
    let mut open = true;
    super::window(tr("Agent provider"), ctx).open(&mut open).show(ctx, |ui| {
        ui.set_width(480.0);
        ui.label(RichText::new("Provider profiles").strong());
        ui.horizontal(|ui| {
            ui.label("Profile");
            let current = state.profiles.get(state.active).map(|p| p.name.as_str()).unwrap_or("Default").to_string();
            let mut chosen = None;
            egui::ComboBox::from_id_salt("agent_profile_list").selected_text(current).show_ui(ui, |ui| {
                for (index, profile) in state.profiles.iter().enumerate() {
                    if ui.selectable_label(index == state.active, &profile.name).clicked() {
                        chosen = Some(index);
                    }
                }
            });
            if let Some(index) = chosen {
                sync_active(&mut state);
                state.active = index;
                if let Some(profile) = state.profiles.get(index).cloned() {
                    fill_from(&mut state, &profile);
                }
            }
            if ui.button("New").clicked() {
                sync_active(&mut state);
                let mut profile = Profile::new(format!("Profile {}", state.profiles.len() + 1), "", "");
                profile.models.clear();
                state.profiles.push(profile);
                state.active = state.profiles.len() - 1;
                if let Some(profile) = state.profiles.get(state.active).cloned() {
                    fill_from(&mut state, &profile);
                }
            }
            if ui.button("Duplicate").clicked() {
                sync_active(&mut state);
                if let Some(profile) = state.profiles.get(state.active).cloned() {
                    let mut copy = profile;
                    copy.name = format!("{} copy", copy.name);
                    state.profiles.push(copy);
                    state.active = state.profiles.len() - 1;
                    if let Some(profile) = state.profiles.get(state.active).cloned() {
                        fill_from(&mut state, &profile);
                    }
                }
            }
            if ui.add_enabled(state.profiles.len() > 1, egui::Button::new("Delete")).clicked() {
                state.profiles.remove(state.active);
                state.active = state.active.min(state.profiles.len().saturating_sub(1));
                if let Some(profile) = state.profiles.get(state.active).cloned() {
                    fill_from(&mut state, &profile);
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label("Name");
            ui.add(egui::TextEdit::singleline(&mut state.name).desired_width(330.0));
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("Presets:").small().weak());
            if ui.small_button("Ollama").clicked() {
                state.base_url = "http://127.0.0.1:11434/v1".into();
                if state.model.is_empty() {
                    state.model = "llama3.1".into();
                }
            }
            if ui.small_button("LM Studio").clicked() {
                state.base_url = "http://127.0.0.1:1234/v1".into();
                if state.model.is_empty() {
                    state.model = "local-model".into();
                }
            }
            if ui.small_button("OpenAI-compatible").clicked() {
                state.base_url.clear();
                state.model.clear();
            }
        });
        ui.label(RichText::new("Provider (OpenAI-compatible)").strong());
        ui.horizontal(|ui| {
            ui.label("Base URL");
            ui.add(egui::TextEdit::singleline(&mut state.base_url).desired_width(330.0).hint_text("https://api.openai.com/v1"));
        });
        ui.horizontal(|ui| {
            ui.label("Model");
            ui.add(egui::TextEdit::singleline(&mut state.model).desired_width(250.0).hint_text("gpt-4.1"));
            if ui.button("Test / refresh models").clicked() {
                refresh_models(&mut state);
            }
        });
        if !state.models.is_empty() {
            let selected = state.model.clone();
            let mut chosen = None;
            egui::ComboBox::from_id_salt("agent_model_list")
                .selected_text(if selected.is_empty() { "Choose a model" } else { selected.as_str() })
                .show_ui(ui, |ui| {
                    for info in &state.models {
                        if ui.selectable_label(selected == info.id, &info.id).clicked() {
                            chosen = Some(info.clone());
                        }
                    }
                });
            if let Some(info) = chosen {
                state.model = info.id;
                apply_context(&mut state, info.context_window);
                if let Some(vision) = info.supports_vision {
                    state.vision = vision;
                }
            }
        }
        if !state.context_note.is_empty() {
            ui.label(RichText::new(&state.context_note).small().weak());
        }
        ui.label(RichText::new("Compaction starts at 80% of the context left after the answer reserve.").small().weak());
        ui.horizontal(|ui| {
            ui.label("API key");
            ui.add(egui::TextEdit::singleline(&mut state.key).password(true).desired_width(330.0));
        });
        ui.horizontal(|ui| {
            ui.label("Context window");
            ui.add(egui::DragValue::new(&mut state.window).range(1_000..=2_000_000));
        });
        ui.horizontal(|ui| {
            ui.checkbox(&mut state.vision, tr("Model accepts images"));
            ui.label(RichText::new(tr("Images are sent to the model only when this is on.")).small().weak());
        });
        ui.horizontal(|ui| {
            ui.label(tr("US$ per million tokens"));
            ui.add(egui::TextEdit::singleline(&mut state.input_price).desired_width(70.0).hint_text(tr("input")));
            ui.add(egui::TextEdit::singleline(&mut state.output_price).desired_width(70.0).hint_text(tr("output")));
            ui.label(RichText::new(tr("Optional: shows the turn's cost and enables the budget stop.")).small().weak());
        });
        ui.horizontal(|ui| {
            ui.label(tr("Search endpoint"));
            ui.add(egui::TextEdit::singleline(&mut state.search_base).desired_width(330.0).hint_text("https://searxng.example"));
            ui.label(
                RichText::new(tr("Optional: a SearXNG-compatible endpoint for websearch; webfetch and the browser work without it.")).small().weak(),
            );
        });
        if ui.button("Save provider").clicked() {
            save(app, &mut state);
        }
        ui.separator();
        if ui.button("Open agent panel").clicked() {
            crate::agent_panel::open_window(app);
        }
        if !state.status.is_empty() {
            ui.label(&state.status);
        }
    });
    if !open {
        state.open = false;
    }
    ctx.data_mut(|data| data.insert_temp(state_id(), state));
}

fn refresh_models(state: &mut State) {
    if state.base_url.trim().is_empty() {
        state.status = "Enter the base URL first".into();
        return;
    }
    match figcraft_agent::provider::list_models(state.base_url.trim(), &Secret::new(state.key.trim())) {
        Ok(models) => {
            let count = models.len();
            if let Some(selected) = models.iter().find(|m| m.id == state.model) {
                apply_context(state, selected.context_window);
                if let Some(vision) = selected.supports_vision {
                    state.vision = vision;
                }
            }
            state.models = models;
            state.status = if count == 0 { "The endpoint listed no models".into() } else { format!("{count} models") };
        }
        Err(error) => state.status = format!("Could not list models: {error}"),
    }
}

fn apply_context(state: &mut State, window: Option<u64>) {
    match window.filter(|w| *w > 0) {
        Some(window) => {
            state.window = window;
            state.context_note = format!("Context window from the provider: {window}");
        }
        None => {
            state.window = figcraft_agent::provider::profiles::DEFAULT_CONTEXT_WINDOW;
            state.context_note = format!("Could not determine the model's context window; using {}.", state.window);
        }
    }
}

fn fill_from(state: &mut State, profile: &Profile) {
    state.name = profile.name.clone();
    state.base_url = profile.base_url.clone();
    state.model = profile.default_model.clone();
    state.key = profile.api_key.expose().to_string();
    state.window = profile.window();
    state.vision = profile.supports_vision;
    state.input_price = profile.input_usd_per_mtok.map(|price| price.to_string()).unwrap_or_default();
    state.output_price = profile.output_usd_per_mtok.map(|price| price.to_string()).unwrap_or_default();
    state.context_note = format!("Saved context window: {}", state.window);
    state.models.clear();
}

/// Saves the fields into the in-memory profile list before switching away from it.
fn sync_active(state: &mut State) {
    if state.profiles.is_empty() {
        return;
    }
    if let Ok(profile) = draft_profile(state) {
        let index = state.active.min(state.profiles.len() - 1);
        state.profiles[index] = profile;
    }
}

fn draft_profile(state: &State) -> Result<Profile, String> {
    let mut profile = Profile::new(state.name.trim(), state.base_url.trim(), state.model.trim());
    profile.api_key = Secret::new(state.key.trim());
    profile.supports_vision = state.vision;
    if state.window > 0 {
        profile.context_window = state.window;
    }
    if !state.model.trim().is_empty() {
        profile.models = vec![state.model.trim().to_string()];
    }
    profile.input_usd_per_mtok = parse_price(&state.input_price)?;
    profile.output_usd_per_mtok = parse_price(&state.output_price)?;
    Ok(profile)
}

/// An optional non-negative price; empty means the profile has none.
fn parse_price(text: &str) -> Result<Option<f64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse::<f64>() {
        Ok(price) if price.is_finite() && price >= 0.0 => Ok(Some(price)),
        _ => Err(format!("The price `{text}` is not a non-negative number.")),
    }
}

fn save(app: &mut FigApp, state: &mut State) {
    let Some(dir) = app.services.config_dir() else {
        state.status = "No settings folder is available".into();
        return;
    };
    let profile = match draft_profile(state) {
        Ok(profile) => profile,
        Err(message) => {
            state.status = message;
            return;
        }
    };
    let mut list = state.profiles.clone();
    if list.is_empty() {
        list.push(profile);
    } else {
        let index = state.active.min(list.len() - 1);
        list[index] = profile;
    }
    if let Some(error) = list.iter().find_map(|p| p.validate().err()) {
        state.status = error.to_string();
        return;
    }
    let path = AgentSettings::path_in(&dir);
    let mut settings = AgentSettings::load_from(&path);
    let search = state.search_base.trim();
    settings.search_base = (!search.is_empty()).then(|| search.to_string());
    settings.profiles.set_all(list.clone(), state.active);
    state.profiles = list;
    state.status = match settings.save_to(&path) {
        Ok(()) => {
            app.agent.provider_changed();
            "Provider saved".into()
        }
        Err(error) => format!("Could not save the provider: {error}"),
    };
}

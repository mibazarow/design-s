//! Provider profiles (R13).
//!
//! A profile is what the user configures: a name, an OpenAI-compatible base URL, a key, the
//! models it serves, the context window and whether the model takes images. Profiles are switched
//! in the panel without a restart; the active one is never stored in the document.

use serde::{Deserialize, Serialize};

use super::secret::Secret;

/// Used when a profile leaves the window empty. Never guessed from the model name (R13).
pub const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    /// Endpoint root, e.g. `https://api.openai.com/v1`.
    pub base_url: String,
    pub api_key: Secret,
    pub models: Vec<String>,
    pub default_model: String,
    /// Context window in tokens; [`DEFAULT_CONTEXT_WINDOW`] when the profile left it empty.
    pub context_window: u64,
    pub temperature: Option<f32>,
    /// Price per million input tokens in US dollars. `None`: the run journal reports tokens only.
    #[serde(default)]
    pub input_usd_per_mtok: Option<f64>,
    /// Price per million output tokens in US dollars.
    #[serde(default)]
    pub output_usd_per_mtok: Option<f64>,
    /// Whether the model accepts images (R15, R27.2).
    pub supports_vision: bool,
    /// Whether the model emits tool calls. A model without them is refused when the profile is
    /// saved, not on the first run (R13).
    pub supports_tools: bool,
}

impl Profile {
    pub fn new(name: impl Into<String>, base_url: impl Into<String>, default_model: impl Into<String>) -> Self {
        let default_model = default_model.into();
        Self {
            name: name.into(),
            base_url: base_url.into(),
            api_key: Secret::default(),
            models: vec![default_model.clone()],
            default_model,
            context_window: DEFAULT_CONTEXT_WINDOW,
            temperature: None,
            input_usd_per_mtok: None,
            output_usd_per_mtok: None,
            supports_vision: false,
            supports_tools: true,
        }
    }

    /// The window the context budget uses.
    pub fn window(&self) -> u64 {
        if self.context_window == 0 { DEFAULT_CONTEXT_WINDOW } else { self.context_window }
    }

    /// Checks a profile before it is saved (R13): a model without tool calls is an error now,
    /// not on the first run.
    pub fn validate(&self) -> Result<(), ProfileError> {
        if self.name.trim().is_empty() {
            return Err(ProfileError::NoName);
        }
        let base = self.base_url.trim();
        if base.is_empty() {
            return Err(ProfileError::NoBaseUrl);
        }
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err(ProfileError::BadBaseUrl(base.to_string()));
        }
        if self.models.is_empty() {
            return Err(ProfileError::NoModels);
        }
        if !self.models.iter().any(|m| m == &self.default_model) {
            return Err(ProfileError::DefaultModelMissing(self.default_model.clone()));
        }
        if !self.supports_tools {
            return Err(ProfileError::NoToolSupport(self.default_model.clone()));
        }
        Ok(())
    }

    /// A profile with the key masked, safe for logs and the settings export.
    pub fn masked(&self) -> String {
        format!("{} ({}, {}) key {}", self.name, self.base_url, self.default_model, self.api_key.masked())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProfileError {
    #[error("the profile needs a name")]
    NoName,
    #[error("the profile needs a base URL")]
    NoBaseUrl,
    #[error("the base URL must start with http:// or https://: {0}")]
    BadBaseUrl(String),
    #[error("the profile needs at least one model")]
    NoModels,
    #[error("the default model is not in the profile's model list: {0}")]
    DefaultModelMissing(String),
    #[error("the model {0} does not support tool calls; the agent cannot drive the document with it")]
    NoToolSupport(String),
    #[error("there is no active profile")]
    NoActiveProfile,
}

/// The user's profiles and the active one.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Profiles {
    list: Vec<Profile>,
    active: usize,
}

impl Profiles {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, profile: Profile) -> Result<(), ProfileError> {
        profile.validate()?;
        self.list.push(profile);
        Ok(())
    }

    /// Saves the edited profile in place, or adds the first one.
    pub fn replace_active(&mut self, profile: Profile) -> Result<(), ProfileError> {
        profile.validate()?;
        if self.list.is_empty() {
            self.list.push(profile);
            self.active = 0;
        } else {
            let index = self.active.min(self.list.len() - 1);
            self.list[index] = profile;
        }
        Ok(())
    }

    pub fn list(&self) -> &[Profile] {
        &self.list
    }

    pub fn active(&self) -> Result<&Profile, ProfileError> {
        self.list.get(self.active).ok_or(ProfileError::NoActiveProfile)
    }

    /// Switches the active profile; switching is not persisted in the document (R13).
    /// Replaces the whole list and chooses the active entry, for a settings window that edits many
    /// profiles at once. Validation is the caller's job before saving.
    pub fn set_all(&mut self, list: Vec<Profile>, active: usize) {
        self.active = if list.is_empty() { 0 } else { active.min(list.len() - 1) };
        self.list = list;
    }

    pub fn set_active(&mut self, index: usize) -> Result<(), ProfileError> {
        if index < self.list.len() {
            self.active = index;
            Ok(())
        } else {
            Err(ProfileError::NoActiveProfile)
        }
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_profile() -> Profile {
        let mut p = Profile::new("Local", "http://localhost:11434/v1", "llama3.1");
        p.api_key = Secret::new("sk-test-1234567890");
        p
    }

    #[test]
    fn a_valid_profile_passes() {
        assert_eq!(ok_profile().validate(), Ok(()));
    }

    #[test]
    fn empty_window_falls_back_to_the_default() {
        let mut p = ok_profile();
        p.context_window = 0;
        assert_eq!(p.window(), DEFAULT_CONTEXT_WINDOW);
    }

    #[test]
    fn a_model_without_tool_calls_is_refused_at_save() {
        let mut p = ok_profile();
        p.supports_tools = false;
        assert!(matches!(p.validate(), Err(ProfileError::NoToolSupport(_))));
    }

    #[test]
    fn the_base_url_must_be_http() {
        let mut p = ok_profile();
        p.base_url = "api.example.com".into();
        assert!(matches!(p.validate(), Err(ProfileError::BadBaseUrl(_))));
    }

    #[test]
    fn the_vision_setting_round_trips_through_settings_json() {
        let mut p = ok_profile();
        p.supports_vision = true;
        let text = serde_json::to_string(&p).expect("serialize");
        let back: Profile = serde_json::from_str(&text).expect("deserialize");
        assert!(back.supports_vision);
    }

    #[test]
    fn replace_active_edits_in_place_instead_of_adding() {
        let mut profiles = Profiles::new();
        profiles.add(ok_profile()).expect("first");
        let mut edited = ok_profile();
        edited.default_model = "llama3.2".into();
        edited.models = vec!["llama3.2".into()];
        profiles.replace_active(edited).expect("replace");
        assert_eq!(profiles.list().len(), 1);
        assert_eq!(profiles.active().expect("active").default_model, "llama3.2");
    }

    #[test]
    fn set_all_replaces_the_list_and_clamps_the_active_index() {
        let mut profiles = Profiles::new();
        profiles.add(ok_profile()).expect("first");
        let mut second = ok_profile();
        second.name = "Second".into();
        profiles.set_all(vec![second], 99);
        assert_eq!(profiles.list().len(), 1);
        assert_eq!(profiles.active().expect("active").name, "Second");
    }

    #[test]
    fn prices_round_trip_and_default_to_none() {
        let mut p = ok_profile();
        p.input_usd_per_mtok = Some(3.0);
        let text = serde_json::to_string(&p).expect("serialize");
        let back: Profile = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(back.input_usd_per_mtok, Some(3.0));
        assert_eq!(back.output_usd_per_mtok, None);
        let old: Profile = serde_json::from_str(r#"{"name":"x","base_url":"http://h/v1","api_key":"k","models":["m"],"default_model":"m","context_window":1000,"temperature":null,"supports_vision":false,"supports_tools":true}"#).expect("old json");
        assert_eq!(old.input_usd_per_mtok, None);
    }

    #[test]
    fn masked_output_hides_the_key() {
        let p = ok_profile();
        let s = p.masked();
        assert!(!s.contains("sk-test-1234567890"));
        assert!(s.contains("sk-t…7890"));
    }

    #[test]
    fn switching_profiles_does_not_touch_the_document() {
        let mut profiles = Profiles::new();
        profiles.add(ok_profile()).expect("valid");
        let mut second = ok_profile();
        second.name = "Second".into();
        profiles.add(second).expect("valid");
        assert_eq!(profiles.active().expect("active").name, "Local");
        profiles.set_active(1).expect("switch");
        assert_eq!(profiles.active().expect("active").name, "Second");
    }
}

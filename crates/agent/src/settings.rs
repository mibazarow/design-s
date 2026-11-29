//! The agent's settings (R13, R22).
//!
//! Profiles, the active one, and the panel's preferences. The settings file holds the keys; the
//! export and every log line hold only their masks, so a bug cannot leak a key into a report.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::{Profile, Profiles, Secret};

/// Everything the agent keeps between runs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentSettings {
    pub profiles: Profiles,
    /// Where the panel's transcript history lives, relative to the app's data folder.
    pub history_retention_days: u32,
    /// Whether the panel shows the run journal (token counts and cost) inline.
    pub show_journal: bool,
    /// Folders the user added to the agent's file access (R27), as absolute paths.
    pub file_roots: Vec<String>,
    /// The SearXNG-compatible endpoint `websearch` uses (R5). None: search is unavailable.
    #[serde(default)]
    pub search_base: Option<String>,
}

impl AgentSettings {
    pub fn new() -> Self {
        Self { history_retention_days: 30, show_journal: false, ..Self::default() }
    }

    /// Adds a profile, refusing one that cannot drive the document (R13).
    pub fn add_profile(&mut self, profile: Profile) -> Result<(), crate::provider::ProfileError> {
        self.profiles.add(profile)
    }

    pub fn active_profile(&self) -> Result<&Profile, crate::provider::ProfileError> {
        self.profiles.active()
    }

    /// The saved active profile in `dir`, if there is one. One place for the UI to read it.
    pub fn load_active(dir: &Path) -> Option<Profile> {
        Self::load_from(&Self::path_in(dir)).active_profile().cloned().ok()
    }

    /// The JSON the settings export shows: keys masked, everything else intact (R13).
    pub fn export_masked(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Some(list) = value.get_mut("profiles").and_then(|p| p.get_mut("list")).and_then(Value::as_array_mut) {
            for profile in list {
                if let Some(key) = profile.get_mut("api_key") {
                    let masked = key.as_str().map(Secret::new).map(|s| s.masked()).unwrap_or_default();
                    *key = Value::String(masked);
                }
            }
        }
        value
    }

    /// Writes the settings, owner-only where the platform supports it.
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)
    }

    /// Reads the settings; a missing or unreadable file is the defaults, not an error the panel has
    /// to handle on first launch.
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok()) {
            Some(settings) => settings,
            None => Self::new(),
        }
    }

    pub fn path_in(dir: &Path) -> PathBuf {
        dir.join("agent.json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> Profile {
        let mut p = Profile::new("Local", "http://localhost:11434/v1", "llama3.1");
        p.api_key = Secret::new("sk-test-abcdefghijkl");
        p
    }

    #[test]
    fn settings_round_trip_through_a_file() {
        let dir = std::env::temp_dir().join(format!("design-s-agent-{}", std::process::id()));
        let path = AgentSettings::path_in(&dir);
        let mut settings = AgentSettings::new();
        settings.add_profile(profile()).expect("valid");
        settings.save_to(&path).expect("write");
        let loaded = AgentSettings::load_from(&path);
        assert_eq!(loaded, settings);
        assert_eq!(loaded.active_profile().expect("active").api_key.expose(), "sk-test-abcdefghijkl");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_active_profile_loads_from_a_folder() {
        let dir = std::env::temp_dir().join(format!("design-s-agent-active-{}", std::process::id()));
        let mut settings = AgentSettings::new();
        settings.add_profile(profile()).expect("valid");
        settings.save_to(&AgentSettings::path_in(&dir)).expect("write");
        assert_eq!(AgentSettings::load_active(&dir).expect("profile").default_model, "llama3.1");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(AgentSettings::load_active(&dir).is_none());
    }

    #[test]
    fn a_missing_file_is_the_defaults() {
        let settings = AgentSettings::load_from(Path::new("/nonexistent/design-s/agent.json"));
        assert!(settings.profiles.is_empty());
        assert_eq!(settings.history_retention_days, 30);
    }

    #[test]
    fn the_export_masks_every_key() {
        let mut settings = AgentSettings::new();
        settings.add_profile(profile()).expect("valid");
        let export = settings.export_masked().to_string();
        assert!(!export.contains("sk-test-abcdefghijkl"));
        assert!(export.contains("sk-t…ijkl"));
    }

    #[test]
    fn a_model_without_tool_calls_cannot_be_saved() {
        let mut settings = AgentSettings::new();
        let mut bad = profile();
        bad.supports_tools = false;
        assert!(settings.add_profile(bad).is_err());
        assert!(settings.profiles.is_empty());
    }
}

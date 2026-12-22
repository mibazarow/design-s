//! The vendored skill library (R29).
//!
//! Three levels: a small core that is always one line in the prompt, the rest reached through
//! `skill_search`/`skill_read`, and manual-only skills the agent never loads on its own. At most
//! two bodies are loaded at once, and bodies are the first thing dropped under context pressure.

use std::collections::VecDeque;
use std::sync::OnceLock;

use serde::Deserialize;

mod generated {
    include!(concat!(env!("OUT_DIR"), "/skills_generated.rs"));
}

/// Longest prompt line for one skill (R29.1).
pub const LINE_MAX: usize = 150;
/// Character budget for the always-visible index (R29.1).
pub const INDEX_BUDGET: usize = 3_000;
/// Bodies loaded at once, and their combined character budget (R29.2).
pub const MAX_LOADED: usize = 2;
pub const LOADED_BUDGET: usize = 12_000;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct SkillEntry {
    pub id: String,
    pub name: String,
    pub group: String,
    pub core: bool,
    pub manual_only: bool,
    pub description: String,
}

#[derive(Deserialize)]
struct IndexFile {
    skill: Vec<SkillEntry>,
}

/// The whole library: the index plus the bodies compiled in beside it.
#[derive(Clone, Debug)]
pub struct SkillLibrary {
    entries: Vec<SkillEntry>,
}

impl Default for SkillLibrary {
    fn default() -> Self {
        Self::embedded()
    }
}

impl SkillLibrary {
    /// The shipped library. Parsed once per process; constructing a library per run only clones
    /// the small entry list.
    pub fn embedded() -> Self {
        static ENTRIES: OnceLock<Vec<SkillEntry>> = OnceLock::new();
        let entries = ENTRIES.get_or_init(|| toml::from_str::<IndexFile>(generated::INDEX_TOML).map(|file| file.skill).unwrap_or_default()).clone();
        Self { entries }
    }

    pub fn entries(&self) -> &[SkillEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn core(&self) -> impl Iterator<Item = &SkillEntry> {
        self.entries.iter().filter(|e| e.core)
    }

    pub fn get(&self, key: &str) -> Option<&SkillEntry> {
        self.entries.iter().find(|e| e.id == key || e.name == key)
    }

    /// The body, or `None` for a skill that is not in the library. A manual-only skill is refused
    /// unless the user asked for it by name (`explicit`).
    pub fn body(&self, key: &str, explicit: bool) -> Result<&'static str, SkillError> {
        let entry = self.get(key).ok_or(SkillError::Unknown)?;
        if entry.manual_only && !explicit {
            return Err(SkillError::ManualOnly(entry.name.clone()));
        }
        generated::BODIES.iter().find(|(id, _)| *id == entry.id).map(|(_, body)| *body).ok_or(SkillError::NoBody)
    }

    /// Lexical search over name, description and group (R29.2.3). Manual-only skills are found
    /// but marked, so the model can tell the user instead of loading one.
    pub fn search(&self, query: &str) -> Vec<&SkillEntry> {
        let terms: Vec<String> = query.to_lowercase().split_whitespace().map(str::to_string).filter(|t| t.len() > 1).collect();
        if terms.is_empty() {
            return Vec::new();
        }
        let mut scored: Vec<(u32, &SkillEntry)> = self
            .entries
            .iter()
            .filter_map(|entry| {
                let haystack = format!("{} {} {}", entry.name, entry.group, entry.description).to_lowercase();
                let score: u32 = terms.iter().map(|t| haystack.matches(t.as_str()).count() as u32).sum();
                (score > 0).then_some((score, entry))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
        scored.into_iter().map(|(_, entry)| entry).collect()
    }

    /// One prompt line per core skill, `★` when the request matches (R29.2.1).
    pub fn prompt_index(&self, request: &str) -> String {
        let terms = request_terms(request);
        let mut out = String::new();
        for entry in self.core() {
            let star = if matches(entry, &terms) { "★ " } else { "" };
            let description = truncate(&entry.description, LINE_MAX.saturating_sub(entry.name.len() + 3 + star.len()));
            let line = format!("{star}{} — {description}\n", entry.name);
            if out.len() + line.len() > INDEX_BUDGET {
                break;
            }
            out.push_str(&line);
        }
        out
    }

    /// Which core skills matched the request, for the panel's one-line notes.
    pub fn matched(&self, request: &str) -> Vec<&SkillEntry> {
        let terms = request_terms(request);
        self.core().filter(|e| matches(e, &terms)).collect()
    }
}

fn request_terms(request: &str) -> Vec<String> {
    request.to_lowercase().split(|c: char| !c.is_alphanumeric() && c != '-').filter(|t| t.len() > 3).map(str::to_string).collect()
}

fn matches(entry: &SkillEntry, terms: &[String]) -> bool {
    let haystack = format!("{} {} {}", entry.name, entry.group, entry.description).to_lowercase();
    terms.iter().any(|term| haystack.contains(term.as_str()))
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SkillError {
    #[error("no skill named that; use skill_search to find one")]
    Unknown,
    #[error("the skill {0} is manual-only: it changes the process, so only the user can ask for it")]
    ManualOnly(String),
    #[error("the skill's text is missing from this build")]
    NoBody,
}

/// The bodies loaded into the current context, with the two-skill cap (R29.2.5).
#[derive(Debug, Default)]
pub struct LoadedSkills {
    loaded: VecDeque<(String, usize)>,
}

impl LoadedSkills {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads `name` with `chars` characters, evicting the oldest body when the cap is reached.
    /// Returns the names that were evicted so the panel can say so.
    pub fn load(&mut self, name: &str, chars: usize) -> Vec<String> {
        if let Some(position) = self.loaded.iter().position(|(n, _)| n == name) {
            self.loaded.remove(position);
        }
        let mut evicted = Vec::new();
        self.loaded.push_back((name.to_string(), chars));
        while self.loaded.len() > MAX_LOADED || self.total() > LOADED_BUDGET {
            if let Some((old, _)) = self.loaded.pop_front() {
                evicted.push(old);
            } else {
                break;
            }
        }
        evicted
    }

    /// Drops every body: compaction unloads skills before tool results (R29.2.6).
    pub fn unload_all(&mut self) -> Vec<String> {
        self.loaded.drain(..).map(|(name, _)| name).collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.loaded.iter().map(|(name, _)| name.clone()).collect()
    }

    pub fn total(&self) -> usize {
        self.loaded.iter().map(|(_, chars)| *chars).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.loaded.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_library_matches_the_spec_levels() {
        let library = SkillLibrary::embedded();
        assert_eq!(library.len(), 87);
        assert_eq!(library.core().count(), 24);
        assert_eq!(library.entries().iter().filter(|e| e.manual_only).count(), 17);
    }

    #[test]
    fn the_core_index_fits_the_budget() {
        let library = SkillLibrary::embedded();
        let index = library.prompt_index("make a product card");
        assert!(!index.is_empty());
        assert!(index.len() <= INDEX_BUDGET, "index is {} chars", index.len());
        assert_eq!(index.lines().count(), 24);
    }

    #[test]
    fn a_matching_request_marks_a_star() {
        let library = SkillLibrary::embedded();
        let index = library.prompt_index("pick a colour palette for the dashboard");
        assert!(index.contains('★'));
    }

    #[test]
    fn search_is_lexical_and_ranked() {
        let library = SkillLibrary::embedded();
        let hits = library.search("typography");
        assert!(!hits.is_empty());
        assert!(hits[0].description.to_lowercase().contains("typograph") || hits[0].name.contains("typograph"));
    }

    #[test]
    fn every_indexed_skill_has_a_body() {
        let library = SkillLibrary::embedded();
        for entry in library.entries() {
            let body = generated::BODIES.iter().find(|(id, _)| *id == entry.id);
            assert!(body.is_some(), "no body for {}", entry.id);
            assert!(body.is_some_and(|(_, text)| !text.is_empty()));
        }
    }

    #[test]
    fn the_screen_and_doctrine_skills_build_in_the_canvas() {
        let library = SkillLibrary::embedded();
        let screen = library.body("plugin87/design-screen", false).expect("the screen skill");
        assert!(screen.contains("DESIGN-S is a canvas"));
        assert!(screen.contains("create the first frame"));
        assert!(!screen.contains("node ${CLAUDE_SKILL_DIR}"), "no gate scripts in the app skill");
        let doctrine = library.body("plugin87/design-doctrine", false).expect("the doctrine skill");
        assert!(doctrine.contains("canvas of frames"));
        assert!(!doctrine.contains("node ${CLAUDE_SKILL_DIR}"), "no gate scripts in the app doctrine");
    }

    #[test]
    fn a_manual_only_skill_is_refused_without_an_explicit_ask() {
        let library = SkillLibrary::embedded();
        let manual = library.entries().iter().find(|e| e.manual_only).expect("a manual-only skill");
        assert!(matches!(library.body(&manual.id, false), Err(SkillError::ManualOnly(_))));
        assert!(library.body(&manual.id, true).is_ok());
    }

    #[test]
    fn an_unknown_skill_is_an_error_not_a_guess() {
        let library = SkillLibrary::embedded();
        assert_eq!(library.body("nope/nothing", true), Err(SkillError::Unknown));
    }

    #[test]
    fn at_most_two_bodies_stay_loaded() {
        let mut loaded = LoadedSkills::new();
        assert!(loaded.load("a", 100).is_empty());
        assert!(loaded.load("b", 100).is_empty());
        assert_eq!(loaded.load("c", 100), vec!["a".to_string()]);
        assert_eq!(loaded.names(), vec!["b".to_string(), "c".to_string()]);
    }

    #[test]
    fn the_character_budget_evicts_too() {
        let mut loaded = LoadedSkills::new();
        loaded.load("a", 8_000);
        let evicted = loaded.load("b", 8_000);
        assert_eq!(evicted, vec!["a".to_string()]);
        assert!(loaded.total() <= LOADED_BUDGET);
    }

    #[test]
    fn reloading_the_same_skill_does_not_count_twice() {
        let mut loaded = LoadedSkills::new();
        loaded.load("a", 100);
        assert!(loaded.load("a", 100).is_empty());
        assert_eq!(loaded.names(), vec!["a".to_string()]);
    }
}

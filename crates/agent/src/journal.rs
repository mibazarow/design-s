//! The run journal (R4.4, R32).
//!
//! One line per model request: the token estimate against the provider's fact, the prefix
//! fingerprint (so a changed prefix shows why the cache missed) and block sizes. Without these
//! numbers, tuning compaction and budgets is guesswork.

use std::collections::BTreeMap;

/// One model request.
#[derive(Clone, Debug, PartialEq)]
pub struct JournalEntry {
    pub step: usize,
    pub estimated_prompt_tokens: u64,
    pub actual_prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    /// FNV-1a of the byte-stable prefix (system prompt + tool schemas).
    pub prefix_fingerprint: String,
    /// Whether the provider reported a prefix-cache hit, when it reports one at all.
    pub cache_hit: Option<bool>,
    /// Characters per context block.
    pub block_chars: BTreeMap<String, usize>,
}

impl JournalEntry {
    pub fn new(step: usize, estimated_prompt_tokens: u64, prefix_fingerprint: impl Into<String>) -> Self {
        Self {
            step,
            estimated_prompt_tokens,
            actual_prompt_tokens: None,
            completion_tokens: None,
            prefix_fingerprint: prefix_fingerprint.into(),
            cache_hit: None,
            block_chars: BTreeMap::new(),
        }
    }

    pub fn with_usage(mut self, prompt: u32, completion: u32) -> Self {
        self.actual_prompt_tokens = Some(u64::from(prompt));
        self.completion_tokens = Some(u64::from(completion));
        self
    }

    pub fn with_block(mut self, name: impl Into<String>, chars: usize) -> Self {
        self.block_chars.insert(name.into(), chars);
        self
    }

    /// The estimate error as a ratio, for calibration.
    pub fn actual_over_estimate(&self) -> Option<f64> {
        let actual = self.actual_prompt_tokens?;
        if self.estimated_prompt_tokens == 0 {
            return None;
        }
        Some(actual as f64 / self.estimated_prompt_tokens as f64)
    }
}

/// The journal of one run.
#[derive(Clone, Debug, Default)]
pub struct RunJournal {
    entries: Vec<JournalEntry>,
}

impl RunJournal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, entry: JournalEntry) {
        self.entries.push(entry);
    }

    pub fn entries(&self) -> &[JournalEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn last_mut(&mut self) -> Option<&mut JournalEntry> {
        self.entries.last_mut()
    }
}

/// A stable fingerprint of the byte-stable prefix.
pub fn fingerprint(prefix: &str) -> String {
    crate::hash::fnv1a64_hex(prefix.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fingerprint_is_stable_and_changes_with_the_prefix() {
        assert_eq!(fingerprint("abc"), fingerprint("abc"));
        assert_ne!(fingerprint("abc"), fingerprint("abd"));
        assert_eq!(fingerprint("abc").len(), 16);
    }

    #[test]
    fn calibration_ratio_needs_both_numbers() {
        let entry = JournalEntry::new(1, 100, "x");
        assert_eq!(entry.actual_over_estimate(), None);
        assert_eq!(entry.with_usage(120, 10).actual_over_estimate(), Some(1.2));
    }
}

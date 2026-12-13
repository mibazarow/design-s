//! Context assembly (R4.1, §4.2).
//!
//! The transcript is append-only; every request is a *projection* of it. This module owns the
//! projection's numbers: token estimates, the per-block budgets, honest truncation tails and the
//! tool-call/result pair sanitiser.

pub mod compact;

pub use compact::{Checkpoint, Compaction, Compactor, deterministic_summary, deterministic_summary_within};

use crate::provider::{Message, Role};

/// Characters per token by class (R4.1, §4.2). A cheap estimate calibrated on real usage.
const CHARS_PER_TOKEN_LATIN: f64 = 3.6;
const CHARS_PER_TOKEN_SPACE: f64 = 4.0;
const CHARS_PER_TOKEN_PUNCT: f64 = 2.8;
const CHARS_PER_TOKEN_NON_ASCII: f64 = 2.1;

/// Estimates tokens for `text` by character class.
pub fn estimate_tokens(text: &str) -> u64 {
    let mut latin = 0u64;
    let mut spaces = 0u64;
    let mut punct = 0u64;
    let mut other = 0u64;
    for ch in text.chars() {
        if ch.is_ascii_whitespace() {
            spaces += 1;
        } else if ch.is_ascii_alphabetic() || ch.is_ascii_digit() {
            latin += 1;
        } else if ch.is_ascii_punctuation() {
            punct += 1;
        } else {
            other += 1;
        }
    }
    let tokens = latin as f64 / CHARS_PER_TOKEN_LATIN
        + spaces as f64 / CHARS_PER_TOKEN_SPACE
        + punct as f64 / CHARS_PER_TOKEN_PUNCT
        + other as f64 / CHARS_PER_TOKEN_NON_ASCII;
    tokens.ceil() as u64
}

/// Estimates tokens for a whole transcript projection.
pub fn estimate_messages(messages: &[Message]) -> u64 {
    messages
        .iter()
        .map(|m| {
            let calls: String = m.tool_calls.iter().map(|c| format!("{}{}", c.name, c.arguments)).collect();
            // Per-message framing overhead is small but not zero.
            estimate_tokens(&m.text) + estimate_tokens(&calls) + 4
        })
        .sum()
}

/// Calibrates the estimate against actual usage from a provider, in a bounded corridor (R4.1).
#[derive(Clone, Debug)]
pub struct Calibration {
    factor: f64,
    samples: std::collections::VecDeque<f64>,
    window: usize,
}

impl Default for Calibration {
    fn default() -> Self {
        Self { factor: 1.0, samples: std::collections::VecDeque::new(), window: 20 }
    }
}

impl Calibration {
    pub const MIN: f64 = 0.75;
    pub const MAX: f64 = 1.6;

    /// Records one request: `estimated` against `actual` prompt tokens.
    pub fn record(&mut self, estimated: u64, actual: u64) {
        if estimated == 0 || actual == 0 {
            return;
        }
        let ratio = actual as f64 / estimated as f64;
        if self.samples.len() == self.window {
            self.samples.pop_front();
        }
        self.samples.push_back(ratio);
        if self.samples.is_empty() {
            return;
        }
        let mut sorted: Vec<f64> = self.samples.iter().copied().collect();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median = sorted.get(sorted.len() / 2).copied().unwrap_or(1.0);
        self.factor = median.clamp(Self::MIN, Self::MAX);
    }

    pub fn factor(&self) -> f64 {
        self.factor
    }

    pub fn calibrate(&self, estimated: u64) -> u64 {
        (estimated as f64 * self.factor).ceil() as u64
    }
}

/// The context budget for one window (§4.2). Values are starting points, moved by measurements.
#[derive(Clone, Debug, PartialEq)]
pub struct Budget {
    pub window: u64,
    /// `min(max(15% window, 16k), window/2)`.
    pub response_reserve: u64,
    /// 80% of the available context.
    pub compact_threshold: u64,
    /// Where compaction aims: threshold − 20 points, not below `max(available/3, 8k)`.
    pub compact_target: u64,
    /// First messages that are never compacted.
    pub protected_prefix: usize,
    /// Tail kept by compaction, as a fraction of the window.
    pub tail_fraction: f64,
    /// Reserve under the summary.
    pub summary_reserve: u64,
    pub design_system_chars: usize,
    pub project_context_chars: usize,
    pub skills_index_chars: usize,
    pub skill_bodies_chars: usize,
    pub memory_chars: usize,
    pub design_state_chars: usize,
    pub max_result_chars: usize,
    pub prune_protected_steps: usize,
    pub prune_min_savings: u64,
}

impl Budget {
    pub fn for_window(window: u64) -> Self {
        let window = window.max(1_000);
        let reserve = (window.saturating_mul(15) / 100).max(16_000).min(window / 2);
        let available = window.saturating_sub(reserve);
        let threshold = available.saturating_mul(80) / 100;
        let floor = (available / 3).max(8_000);
        let target = threshold.saturating_sub(available.saturating_mul(20) / 100).max(floor);
        Self {
            window,
            response_reserve: reserve,
            compact_threshold: threshold,
            compact_target: target.min(threshold),
            protected_prefix: 3,
            tail_fraction: 0.45,
            summary_reserve: window.saturating_mul(15) / 100,
            design_system_chars: 1_800,
            project_context_chars: 6_000,
            skills_index_chars: 3_000,
            skill_bodies_chars: 12_000,
            memory_chars: 24_000,
            design_state_chars: 2_000,
            max_result_chars: 30_000,
            prune_protected_steps: 6,
            prune_min_savings: 4_000,
        }
    }

    /// Context left for the request after the answer's reserve.
    pub fn available(&self) -> u64 {
        self.window.saturating_sub(self.response_reserve)
    }

    pub fn should_compact(&self, used: u64) -> bool {
        used >= self.compact_threshold
    }

    /// The tail budget compaction keeps.
    pub fn tail_tokens(&self) -> u64 {
        (self.window as f64 * self.tail_fraction) as u64
    }
}

/// Cuts `text` to at most `budget` characters on a line boundary, with an honest tail (R4.1).
pub fn truncate_with_tail(text: &str, budget: usize) -> String {
    if text.chars().count() <= budget {
        return text.to_string();
    }
    let mut cut = budget.saturating_sub(1);
    let bytes_at = |n: usize| text.char_indices().nth(n).map(|(i, _)| i).unwrap_or(text.len());
    let slice = &text[..bytes_at(cut)];
    if let Some(newline) = slice.rfind('\n') {
        cut = text[..newline].chars().count();
    }
    let kept: String = text.chars().take(cut).collect();
    let omitted = text.chars().count().saturating_sub(cut);
    format!("{kept}\n… {omitted} more characters not shown")
}

/// One append-only transcript entry. `id` is the boundary compaction and history use.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: u64,
    pub message: Message,
}

/// The append-only transcript (R4.1).
#[derive(Clone, Debug, Default)]
pub struct Transcript {
    entries: Vec<Entry>,
    next_id: u64,
}

impl Transcript {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, message: Message) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.entries.push(Entry { id, message });
        id
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Replaces the transcript from loaded history, then sanitises it.
    pub fn from_messages(messages: Vec<Message>) -> Self {
        let mut t = Self::new();
        for message in messages {
            t.push(message);
        }
        t.sanitize();
        t
    }

    /// Pair protection layer 2: closes a call that lost its result and drops an orphan result
    /// (R4.5). Idempotent.
    pub fn sanitize(&mut self) {
        let messages: Vec<Message> = self.entries.iter().map(|e| e.message.clone()).collect();
        let cleaned = sanitize_pairs(messages);
        if cleaned.len() == self.entries.len() && cleaned.iter().zip(&self.entries).all(|(a, b)| a == &b.message) {
            return;
        }
        let mut next = Self::new();
        next.next_id = self.next_id;
        for message in cleaned {
            next.entries.push(Entry { id: 0, message });
        }
        // Keep the original ids for entries that survive; renumber only inserted results.
        for (slot, entry) in next.entries.iter_mut().enumerate() {
            entry.id = self.entries.get(slot).map(|e| e.id).unwrap_or_else(|| self.next_id.saturating_add(slot as u64));
        }
        self.entries = next.entries;
    }

    /// The messages from `index` on, as the turn added them (for history).
    pub fn messages_from(&self, index: usize) -> Vec<Message> {
        self.entries.get(index..).unwrap_or(&[]).iter().map(|e| e.message.clone()).collect()
    }

    /// The sanitised messages, for the provider.
    pub fn messages(&self) -> Vec<Message> {
        sanitize_pairs(self.entries.iter().map(|e| e.message.clone()).collect())
    }
}

/// Closes missing tool results and drops orphan ones, preserving call order.
pub fn sanitize_pairs(messages: Vec<Message>) -> Vec<Message> {
    let mut out = Vec::with_capacity(messages.len());
    let mut i = 0usize;
    while let Some(message) = messages.get(i) {
        if message.role == Role::Tool {
            // An orphan result: its call is gone (a cut history, a failed compaction).
            i += 1;
            continue;
        }
        let mut message = message.clone();
        if message.is_tool_call_message() {
            for (n, call) in message.tool_calls.iter_mut().enumerate() {
                if call.id.is_empty() {
                    call.id = format!("call_{i}_{n}");
                }
            }
        }
        out.push(message.clone());
        if message.is_tool_call_message() {
            let mut results: Vec<Message> = Vec::new();
            let mut j = i + 1;
            while let Some(next) = messages.get(j) {
                if next.role != Role::Tool {
                    break;
                }
                results.push(next.clone());
                j += 1;
            }
            for call in &message.tool_calls {
                if let Some(pos) = results.iter().position(|r| r.tool_call_id.as_deref() == Some(call.id.as_str())) {
                    out.push(results.remove(pos));
                } else {
                    out.push(Message::cancelled_result(call.id.clone()));
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

/// The volatile `[Context]` block (§4.4): the state of the design, in the last user turn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DesignState {
    pub file: Option<String>,
    pub page: Option<String>,
    pub frames: Vec<String>,
    pub selection: Vec<String>,
    pub zoom: Option<String>,
    pub viewport: Option<String>,
    pub last_audit: Option<String>,
    pub skills_loaded: Vec<String>,
    pub user_edits: Vec<String>,
}

impl DesignState {
    /// Renders the block; empty sections are omitted, and an empty state renders nothing.
    pub fn render(&self, budget_chars: usize) -> Option<String> {
        let mut lines = Vec::new();
        if let Some(file) = &self.file {
            lines.push(format!("file: {file}"));
        }
        if let Some(page) = &self.page {
            lines.push(format!("page: {page}"));
        }
        if !self.frames.is_empty() {
            lines.push(format!("frames: {}", self.frames.join(", ")));
        }
        if !self.selection.is_empty() {
            lines.push(format!("selection: {} ({} layers)", self.selection.join(", "), self.selection.len()));
        }
        if let Some(zoom) = &self.zoom {
            lines.push(match &self.viewport {
                Some(v) => format!("zoom: {zoom}  viewport: {v}"),
                None => format!("zoom: {zoom}"),
            });
        }
        if let Some(audit) = &self.last_audit {
            lines.push(format!("last audit: {audit}"));
        }
        if !self.skills_loaded.is_empty() {
            lines.push(format!("skills loaded: {}", self.skills_loaded.join(", ")));
        }
        if !self.user_edits.is_empty() {
            lines.push(format!("user edits this turn: {}", self.user_edits.join("; ")));
        }
        if lines.is_empty() {
            return None;
        }
        let body = format!("[Context]\n{}\n[/Context]", lines.join("\n"));
        Some(truncate_with_tail(&body, budget_chars))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolCall;

    fn call(id: &str) -> ToolCall {
        ToolCall { id: id.into(), name: "get_node".into(), arguments: "{}".into() }
    }

    #[test]
    fn latin_is_cheaper_than_cyrillic() {
        let latin = estimate_tokens("the quick brown fox");
        let cyrillic = estimate_tokens("быстрая коричневая лиса");
        assert!(latin < cyrillic);
    }

    #[test]
    fn budget_never_exceeds_the_window() {
        let b = Budget::for_window(128_000);
        assert!(b.available() <= b.window);
        assert!(b.compact_threshold <= b.available());
        assert!(b.compact_target <= b.compact_threshold);
    }

    #[test]
    fn compaction_starts_at_eighty_percent_of_the_available_context() {
        let b = Budget::for_window(200_000);
        assert_eq!(b.response_reserve, 30_000);
        assert_eq!(b.available(), 170_000);
        assert_eq!(b.compact_threshold, 136_000);
        assert_eq!(b.compact_target, 102_000);
    }

    #[test]
    fn truncation_cuts_on_a_line_and_says_how_much_is_missing() {
        let text = "line one\nline two\nline three";
        let out = truncate_with_tail(text, 12);
        assert!(out.contains("more characters not shown"));
        assert!(out.len() < text.len() + 40);
    }

    #[test]
    fn calibration_stays_in_the_corridor() {
        let mut c = Calibration::default();
        for _ in 0..30 {
            c.record(100, 1_000);
        }
        assert!(c.factor() <= Calibration::MAX);
        assert!(c.factor() >= Calibration::MIN);
    }

    #[test]
    fn missing_result_gets_a_cancelled_answer() {
        let messages =
            vec![Message::user("go"), Message::assistant_calls("", vec![call("a"), call("b")]), Message::tool_result(&call("a"), "{\"ok\":true}")];
        let out = sanitize_pairs(messages);
        assert_eq!(out.len(), 4);
        assert_eq!(out[2].tool_call_id.as_deref(), Some("a"));
        assert_eq!(out[3].tool_call_id.as_deref(), Some("b"));
        assert!(out[3].text.contains("cancelled"));
    }

    #[test]
    fn orphan_result_is_dropped() {
        let messages = vec![Message::user("go"), Message::tool_result(&call("a"), "{}")];
        let out = sanitize_pairs(messages);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role, Role::User);
    }

    #[test]
    fn empty_call_ids_are_filled() {
        let messages = vec![Message::assistant_calls("", vec![ToolCall { id: String::new(), name: "x".into(), arguments: "{}".into() }])];
        let out = sanitize_pairs(messages);
        assert!(!out[0].tool_calls[0].id.is_empty());
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn every_prefix_of_a_history_is_a_valid_request() {
        let messages = [
            Message::user("a"),
            Message::assistant_calls("", vec![call("1")]),
            Message::tool_result(&call("1"), "{}"),
            Message::user("b"),
            Message::assistant_calls("", vec![call("2"), call("3")]),
            Message::tool_result(&call("2"), "{}"),
            Message::tool_result(&call("3"), "{}"),
        ];
        for end in 0..=messages.len() {
            let prefix = messages[..end].to_vec();
            let out = sanitize_pairs(prefix);
            for (i, m) in out.iter().enumerate() {
                if m.is_tool_call_message() {
                    for c in &m.tool_calls {
                        let answered =
                            out.get(i + 1..).unwrap_or(&[]).iter().any(|r| r.role == Role::Tool && r.tool_call_id.as_deref() == Some(c.id.as_str()));
                        assert!(answered, "call {} at {i} unanswered in prefix {end}", c.id);
                    }
                }
                if m.role == Role::Tool {
                    let answered_before =
                        out.get(..i).unwrap_or(&[]).iter().any(|a| a.tool_calls.iter().any(|c| Some(c.id.as_str()) == m.tool_call_id.as_deref()));
                    assert!(answered_before, "orphan result at {i} in prefix {end}");
                }
            }
        }
    }

    #[test]
    fn design_state_omits_empty_sections() {
        let state = DesignState { file: Some("a.figcraft".into()), ..DesignState::default() };
        let out = state.render(2_000).expect("block");
        assert!(out.contains("file: a.figcraft"));
        assert!(!out.contains("selection:"));
        assert!(DesignState::default().render(2_000).is_none());
    }
}

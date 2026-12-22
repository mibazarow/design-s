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

/// Character-class counters shared by one or several strings, so a message with tool calls is
/// counted without allocating a joined copy of its arguments.
#[derive(Default)]
struct TokenTally {
    latin: u64,
    spaces: u64,
    punct: u64,
    other: u64,
}

impl TokenTally {
    fn add(&mut self, text: &str) {
        for ch in text.chars() {
            if ch.is_ascii_whitespace() {
                self.spaces += 1;
            } else if ch.is_ascii_alphabetic() || ch.is_ascii_digit() {
                self.latin += 1;
            } else if ch.is_ascii_punctuation() {
                self.punct += 1;
            } else {
                self.other += 1;
            }
        }
    }

    fn tokens(&self) -> u64 {
        let tokens = self.latin as f64 / CHARS_PER_TOKEN_LATIN
            + self.spaces as f64 / CHARS_PER_TOKEN_SPACE
            + self.punct as f64 / CHARS_PER_TOKEN_PUNCT
            + self.other as f64 / CHARS_PER_TOKEN_NON_ASCII;
        tokens.ceil() as u64
    }
}

/// Estimates tokens for `text` by character class.
pub fn estimate_tokens(text: &str) -> u64 {
    let mut tally = TokenTally::default();
    tally.add(text);
    tally.tokens()
}

/// Estimates tokens for one message, including its tool calls and framing overhead.
pub fn estimate_message(message: &Message) -> u64 {
    let mut tally = TokenTally::default();
    tally.add(&message.text);
    for call in &message.tool_calls {
        tally.add(&call.name);
        tally.add(&call.arguments);
    }
    // Per-message framing overhead is small but not zero.
    tally.tokens() + 4
}

/// Estimates tokens for a whole transcript projection.
pub fn estimate_messages(messages: &[Message]) -> u64 {
    messages.iter().map(estimate_message).sum()
}

/// Estimates tokens for transcript entries without cloning their messages.
pub fn estimate_entries(entries: &[Entry]) -> u64 {
    entries.iter().map(|entry| estimate_message(&entry.message)).sum()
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
    // A byte count is an upper bound on the character count, so a short text needs no scan.
    if text.len() <= budget {
        return text.to_string();
    }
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
        let has_calls = message.is_tool_call_message();
        if has_calls {
            for (n, call) in message.tool_calls.iter_mut().enumerate() {
                if call.id.is_empty() {
                    call.id = format!("call_{i}_{n}");
                }
            }
        }
        // Only the call descriptors are copied for matching; the message text is moved once.
        let calls = if has_calls { message.tool_calls.clone() } else { Vec::new() };
        out.push(message);
        if has_calls {
            let mut results: Vec<Message> = Vec::new();
            let mut j = i + 1;
            while let Some(next) = messages.get(j) {
                if next.role != Role::Tool {
                    break;
                }
                results.push(next.clone());
                j += 1;
            }
            for call in &calls {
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

/// A cheap snapshot of the live document (the `Arc` is shared, not copied) used to work out the
/// `added/removed/changed` delta between two context blocks (R36, §7.7).
#[derive(Clone, Debug)]
pub struct DocSnapshot {
    doc: std::sync::Arc<figcraft_doc::Document>,
    page: figcraft_doc::NodeId,
    revision: u64,
}

impl DocSnapshot {
    pub fn new(doc: std::sync::Arc<figcraft_doc::Document>, page: figcraft_doc::NodeId, revision: u64) -> Self {
        Self { doc, page, revision }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn page(&self) -> figcraft_doc::NodeId {
        self.page
    }

    pub fn doc(&self) -> &figcraft_doc::Document {
        &self.doc
    }
}

impl PartialEq for DocSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision && self.page == other.page && std::sync::Arc::ptr_eq(&self.doc, &other.doc)
    }
}

/// How the current state relates to the one sent last.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StateChange {
    /// A compact delta block to send.
    Block(String),
    /// Nothing the model needs to hear about; the next comparison starts from this state.
    Unchanged,
    /// The delta cannot be trusted or does not fit: send the full block instead.
    NeedsFull,
}

/// The volatile `[Context]` block (§4.4): the state of the design, in the last user turn.
#[derive(Clone, Debug, Default, PartialEq)]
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
    /// Live document snapshot for the revision delta; never rendered itself.
    pub snapshot: Option<DocSnapshot>,
}

/// Most changed node ids a delta carries before it falls back to the full block.
const DELTA_MAX_NODES: usize = 200;
/// Most lines one delta list shows before the honest "… N more" tail.
const DELTA_MAX_ITEMS: usize = 16;

impl DesignState {
    /// Renders the block; empty sections are omitted, and an empty state renders nothing.
    pub fn render(&self, budget_chars: usize) -> Option<String> {
        let mut lines = Vec::new();
        if let Some(snapshot) = &self.snapshot {
            lines.push(format!("revision: {}", snapshot.revision()));
        }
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

    /// The delta since `previous` (§7.7): node changes come from the two document snapshots, the
    /// rest from the state fields. A missing snapshot, a revision that went backwards, a huge
    /// change or a delta over budget asks for the full block instead.
    pub fn change_from(&self, previous: &DesignState, budget_chars: usize) -> StateChange {
        let (Some(before), Some(after)) = (&previous.snapshot, &self.snapshot) else {
            return StateChange::NeedsFull;
        };
        if after.revision() < before.revision() {
            return StateChange::NeedsFull;
        }
        let (mut added, mut removed, mut changed) = (Vec::new(), Vec::new(), Vec::new());
        if after.revision() != before.revision() || !std::sync::Arc::ptr_eq(&before.doc, &after.doc) {
            let Some(ids) = after.doc().changed_ids(before.doc(), DELTA_MAX_NODES) else {
                return StateChange::NeedsFull;
            };
            for id in ids {
                match (before.doc().node(id), after.doc().node(id)) {
                    (None, Some(node)) => added.push(describe_node(after.doc(), node)),
                    (Some(node), None) => removed.push(describe_node(before.doc(), node)),
                    (Some(old), Some(new)) => changed.push(describe_node_change(old, new)),
                    (None, None) => {}
                }
            }
        }
        let view_changed = self.zoom != previous.zoom || self.viewport != previous.viewport;
        let audit_changed = self.last_audit != previous.last_audit;
        let meta_changed = self.file != previous.file
            || self.page != previous.page
            || self.frames != previous.frames
            || self.selection != previous.selection
            || self.skills_loaded != previous.skills_loaded
            || self.user_edits != previous.user_edits;
        if added.is_empty() && removed.is_empty() && changed.is_empty() && !view_changed && !audit_changed && !meta_changed {
            return StateChange::Unchanged;
        }
        cap_items(&mut added);
        cap_items(&mut removed);
        cap_items(&mut changed);
        let mut value = serde_json::json!({
            "base_revision": before.revision(),
            "revision": after.revision(),
            "added": added,
            "removed": removed,
            "changed": changed,
            "selection": self.selection,
        });
        if let Some(object) = value.as_object_mut() {
            if self.page != previous.page
                && let Some(page) = &self.page
            {
                object.insert("page".into(), serde_json::json!(page));
            }
            if view_changed {
                if let Some(zoom) = &self.zoom {
                    object.insert("zoom".into(), serde_json::json!(zoom));
                }
                if let Some(viewport) = &self.viewport {
                    object.insert("viewport".into(), serde_json::json!(viewport));
                }
            }
            if audit_changed && let Some(audit) = &self.last_audit {
                object.insert("audit".into(), serde_json::json!(audit));
            }
            if self.user_edits != previous.user_edits && !self.user_edits.is_empty() {
                object.insert("user_edits".into(), serde_json::json!(self.user_edits));
            }
        }
        let body = format!("[Context delta]\n{}\n[/Context delta]", serde_json::to_string(&value).unwrap_or_default());
        if body.chars().count() > budget_chars {
            return StateChange::NeedsFull;
        }
        StateChange::Block(body)
    }
}

fn cap_items(items: &mut Vec<String>) {
    if items.len() > DELTA_MAX_ITEMS {
        let more = items.len() - DELTA_MAX_ITEMS;
        items.truncate(DELTA_MAX_ITEMS);
        items.push(format!("… {more} more"));
    }
}

fn short_name(name: &str) -> String {
    if name.chars().count() <= 60 {
        return name.to_string();
    }
    let mut out: String = name.chars().take(59).collect();
    out.push('…');
    out
}

fn describe_node(doc: &figcraft_doc::Document, node: &figcraft_doc::Node) -> String {
    let kind = node.kind.type_name().to_ascii_lowercase();
    match node.parent.and_then(|id| doc.node(id)) {
        Some(parent) if !node.is_page() => {
            format!("#{} {} ({kind}) in #{} {}", node.id.0, short_name(&node.name), parent.id.0, short_name(&parent.name))
        }
        _ => format!("#{} {} ({kind})", node.id.0, short_name(&node.name)),
    }
}

fn describe_node_change(before: &figcraft_doc::Node, after: &figcraft_doc::Node) -> String {
    use figcraft_doc::NodeKind;
    let mut fields: Vec<&str> = Vec::new();
    if before.name != after.name {
        fields.push("name");
    }
    if before.parent != after.parent {
        fields.push("parent");
    }
    if before.visible != after.visible {
        fields.push("visibility");
    }
    if before.opacity != after.opacity {
        fields.push("opacity");
    }
    if (before.width - after.width).abs() > 0.5 || (before.height - after.height).abs() > 0.5 {
        fields.push("size");
    }
    let (b, a) = (before.transform.as_coeffs(), after.transform.as_coeffs());
    if (b[4] - a[4]).abs() > 0.5 || (b[5] - a[5]).abs() > 0.5 {
        fields.push("position");
    }
    if before.transform != after.transform && !fields.contains(&"position") {
        fields.push("transform");
    }
    if before.fills != after.fills {
        fields.push("fill");
    }
    if before.strokes != after.strokes || before.stroke != after.stroke {
        fields.push("stroke");
    }
    if before.effects != after.effects {
        fields.push("effects");
    }
    if before.corners != after.corners {
        fields.push("corners");
    }
    if before.layout != after.layout || before.child_layout != after.child_layout {
        fields.push("layout");
    }
    if before.children != after.children {
        fields.push("children");
    }
    if before.kind != after.kind {
        match (&before.kind, &after.kind) {
            (NodeKind::Text(old), NodeKind::Text(new)) => {
                if old.characters != new.characters {
                    fields.push("text");
                }
                if old.style != new.style {
                    fields.push("text style");
                }
                if !fields.contains(&"text") && !fields.contains(&"text style") {
                    fields.push("text properties");
                }
            }
            _ => fields.push("type/content"),
        }
    }
    if fields.is_empty() {
        fields.push("properties");
    }
    let kind = after.kind.type_name().to_ascii_lowercase();
    format!("#{} {} ({kind}): {}", after.id.0, short_name(&after.name), fields.join(", "))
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

    fn state_with(doc: &std::sync::Arc<figcraft_doc::Document>, page: figcraft_doc::NodeId, revision: u64) -> DesignState {
        DesignState {
            page: Some("Page 1".into()),
            zoom: Some("100%".into()),
            snapshot: Some(DocSnapshot::new(doc.clone(), page, revision)),
            ..DesignState::default()
        }
    }

    #[test]
    fn a_design_state_delta_reports_added_removed_and_changed_nodes() {
        use figcraft_doc::{Document, NodeKind};
        let mut doc = Document::new("A");
        let page = doc.first_page().expect("page");
        let old_id = doc.create(page, NodeKind::Rectangle, "Old card", 0.0, 0.0, 100.0, 50.0).expect("create");
        let edit_id = doc.create(page, NodeKind::Rectangle, "Headline", 0.0, 60.0, 200.0, 30.0).expect("create");
        let before = std::sync::Arc::new(doc);
        let first = state_with(&before, page, 10);

        let mut next = (*before).clone();
        next.remove(old_id).expect("remove");
        next.node_mut(edit_id).expect("node").name = "Hero / headline".into();
        next.create(page, NodeKind::Rectangle, "New button", 0.0, 0.0, 80.0, 32.0).expect("create");
        let after = std::sync::Arc::new(next);
        let second = state_with(&after, page, 11);

        let StateChange::Block(block) = second.change_from(&first, 2_000) else { panic!("expected a delta block") };
        assert!(block.contains("\"base_revision\":10"), "{block}");
        assert!(block.contains("\"revision\":11"), "{block}");
        assert!(block.contains("removed") && block.contains("Old card"), "{block}");
        assert!(block.contains("changed") && block.contains("Hero / headline"), "{block}");
        assert!(block.contains("added") && block.contains("New button"), "{block}");
        // An identical state produces no block at all.
        assert_eq!(second.change_from(&second, 2_000), StateChange::Unchanged);
    }

    #[test]
    fn a_design_state_delta_falls_back_to_full_when_it_cannot_be_trusted_or_fits() {
        use figcraft_doc::{Document, NodeKind};
        let mut doc = Document::new("A");
        let page = doc.first_page().expect("page");
        let id = doc.create(page, NodeKind::Rectangle, "Card", 0.0, 0.0, 10.0, 10.0).expect("create");
        let first = state_with(&std::sync::Arc::new(doc), page, 1);
        let mut next = (*first.snapshot.as_ref().expect("snap").doc()).clone();
        next.node_mut(id).expect("node").width = 50.0;
        let second = state_with(&std::sync::Arc::new(next), page, 2);
        // A tiny budget cannot carry the delta: the full block is asked for.
        assert_eq!(second.change_from(&first, 40), StateChange::NeedsFull);
        // A state without a snapshot never claims a delta.
        let plain = DesignState { file: Some("a.figcraft".into()), ..DesignState::default() };
        assert_eq!(second.change_from(&plain, 2_000), StateChange::NeedsFull);
    }

    #[test]
    fn a_selection_only_change_is_a_delta_without_node_changes() {
        use figcraft_doc::{Document, NodeKind};
        let mut doc = Document::new("A");
        let page = doc.first_page().expect("page");
        let id = doc.create(page, NodeKind::Rectangle, "Card", 0.0, 0.0, 10.0, 10.0).expect("create");
        let doc = std::sync::Arc::new(doc);
        let mut first = state_with(&doc, page, 5);
        let mut second = state_with(&doc, page, 5);
        first.selection = vec!["1".into()];
        second.selection = vec![id.0.to_string()];
        let StateChange::Block(block) = second.change_from(&first, 2_000) else { panic!("selection delta") };
        assert!(block.contains("\"added\":[]"), "{block}");
        assert!(block.contains(&format!("\"selection\":[\"{}\"]", id.0)), "{block}");
    }
}

//! Incremental compaction (R4.3).
//!
//! The trigger is computed on the *projected* transcript, not the raw one, so a compacted history
//! does not re-trigger every step. Boundaries are aligned so the tail never starts on a tool
//! result or on an assistant message whose calls would lose their answers.

use super::{Budget, Calibration, Entry, estimate_entries, estimate_message};
use crate::provider::{Message, Role};

/// A saved summary and the message it folds everything up to (inclusive).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    pub up_to_id: u64,
    pub summary: String,
}

/// Where the next compaction cuts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compaction {
    /// Index in the entry list where the kept tail starts.
    pub tail_start: usize,
    /// Id of the last entry folded into the summary.
    pub up_to_id: u64,
    /// Id of the first entry kept verbatim.
    pub tail_start_id: u64,
    /// How many entries the summary folds.
    pub folded: usize,
}

impl Compaction {
    /// Index in the entry list where the entries folded by this compaction start. With no
    /// previous checkpoint that is 0; with one it is the first entry after the old checkpoint.
    pub fn folded_start(&self) -> usize {
        self.tail_start.saturating_sub(self.folded)
    }
}

/// Holds at most one checkpoint: compaction is incremental, so old summaries are extended rather
/// than recomputed (R4.3).
#[derive(Clone, Debug, Default)]
pub struct Compactor {
    checkpoint: Option<Checkpoint>,
}

impl Compactor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn checkpoint(&self) -> Option<&Checkpoint> {
        self.checkpoint.as_ref()
    }

    /// Whether the projection is over the threshold and a boundary exists.
    pub fn should_compact(&self, entries: &[Entry], budget: &Budget, calibration: &Calibration) -> bool {
        self.plan(entries, budget, calibration).is_some()
    }

    /// Plans the next cut, or `None` when the transcript fits.
    pub fn plan(&self, entries: &[Entry], budget: &Budget, calibration: &Calibration) -> Option<Compaction> {
        let start = self.start_index(entries);
        let window = entries.get(start..)?;
        if window.len() <= budget.protected_prefix {
            return None;
        }
        let used = calibration.calibrate(estimate_entries(window));
        if !budget.should_compact(used) {
            return None;
        }
        let tail_budget = budget.tail_tokens();
        let mut tail_start = window.len();
        let mut tail_tokens = 0u64;
        while tail_start > 0 {
            let Some(entry) = window.get(tail_start - 1) else {
                break;
            };
            let tokens = calibration.calibrate(estimate_message(&entry.message));
            if tail_tokens.saturating_add(tokens) > tail_budget && tail_start < window.len() {
                break;
            }
            tail_tokens = tail_tokens.saturating_add(tokens);
            tail_start -= 1;
        }
        // Never fold the protected prefix, and never leave an empty tail.
        let protected = budget.protected_prefix.min(window.len());
        if tail_start < protected {
            tail_start = protected;
        }
        tail_start = align_boundary(window, tail_start);
        if tail_start >= window.len() {
            return None;
        }
        let absolute = start.saturating_add(tail_start);
        let last_folded = entries.get(absolute.checked_sub(1)?)?;
        let first_tail = entries.get(absolute)?;
        Some(Compaction { tail_start: absolute, up_to_id: last_folded.id, tail_start_id: first_tail.id, folded: absolute.saturating_sub(start) })
    }

    /// Saves a summary produced for `plan`. The summary replaces the previous one's content only if
    /// the caller already merged them; this method only moves the checkpoint.
    pub fn apply(&mut self, plan: &Compaction, summary: impl Into<String>) {
        self.checkpoint = Some(Checkpoint { up_to_id: plan.up_to_id, summary: summary.into() });
    }

    /// Appends to the previous summary, the incremental rule (R4.3).
    pub fn merge_summary(previous: Option<&Checkpoint>, addition: &str) -> String {
        match previous {
            Some(cp) if !cp.summary.is_empty() => format!("{}\n{}", cp.summary, addition),
            _ => addition.to_string(),
        }
    }

    /// The projection: the checkpoint summary (if any) followed by the entries after it.
    pub fn project(&self, entries: &[Entry]) -> Vec<Message> {
        let start = self.start_index(entries);
        let mut out = Vec::new();
        if let Some(cp) = &self.checkpoint
            && !cp.summary.is_empty()
        {
            out.push(Message::system(format!("[Earlier conversation summary]\n{}", cp.summary)));
        }
        out.extend(entries.get(start..).unwrap_or(&[]).iter().map(|e| e.message.clone()));
        out
    }

    fn start_index(&self, entries: &[Entry]) -> usize {
        match &self.checkpoint {
            Some(cp) => entries.iter().position(|e| e.id > cp.up_to_id).unwrap_or(entries.len()),
            None => 0,
        }
    }
}

/// Moves a boundary forward until the tail starts at a message that can stand alone.
fn align_boundary(entries: &[Entry], mut index: usize) -> usize {
    while let Some(entry) = entries.get(index) {
        if entry.message.role == Role::Tool {
            index += 1;
            continue;
        }
        if entry.message.is_tool_call_message() {
            // The call is folded; its results must be folded too, or they become orphans.
            index += 1;
            while entries.get(index).is_some_and(|e| e.message.role == Role::Tool) {
                index += 1;
            }
            continue;
        }
        break;
    }
    index
}

/// A deterministic summary for the minimal compaction required by the first build (R24 stage 1).
///
/// It keeps what the work was and what changed, so a continued chat does not restart from the
/// beginning. Tool outputs are not reproduced: the document and the recent tail are current.
pub fn deterministic_summary(folded: &[Entry]) -> String {
    deterministic_summary_within(folded, 12_000)
}

/// The same summary, bounded to `max_chars` for the window's summary reserve. Recent turns are
/// kept ahead of older ones; the first user request is kept too.
pub fn deterministic_summary_within(folded: &[Entry], max_chars: usize) -> String {
    let header = "Earlier conversation, folded to save context. The chat continues from here: do not restart or repeat the first exploration.\n";
    let footer = "The document is the durable state. Continue from this summary and the recent tail; do not repeat the full design_context/inspect_document pass unless the file changed or a layer is missing. Inspect only the node you are about to edit.";
    let overhead = header.chars().count() + footer.chars().count() + 2;
    let item_budget = max_chars.saturating_sub(overhead);
    let mut items: Vec<String> = Vec::new();
    let mut first_user: Option<String> = None;
    for entry in folded {
        let message = &entry.message;
        match message.role {
            Role::User => {
                let text = clean(&message.text);
                if text.is_empty() || text.starts_with("[System note]") || text.starts_with("[Context]") {
                    continue;
                }
                let line = format!("User: {}", clip(&text, 260));
                if first_user.is_none() {
                    first_user = Some(line.clone());
                }
                items.push(line);
            }
            Role::Assistant => {
                let text = clean(&message.text);
                if !text.is_empty() {
                    items.push(format!("Agent: {}", clip(&text, 320)));
                }
                for call in &message.tool_calls {
                    items.push(format!("Tool: {}({})", call.name, clip(&call.arguments, 140)));
                }
            }
            Role::Tool | Role::System => {}
        }
    }
    let mut kept: Vec<String> = Vec::new();
    let mut used = 0usize;
    for item in items.into_iter().rev() {
        let cost = item.chars().count() + 2;
        if used + cost > item_budget && !kept.is_empty() {
            break;
        }
        used += cost;
        kept.push(item);
    }
    kept.reverse();
    if let Some(first) = first_user
        && kept.first().is_none_or(|line| line != &first)
    {
        kept.insert(0, first);
    }
    let mut summary = render_summary(header, footer, &kept);
    while summary.chars().count() > max_chars && kept.len() > 1 {
        kept.remove(0);
        summary = render_summary(header, footer, &kept);
    }
    summary
}

fn render_summary(header: &str, footer: &str, kept: &[String]) -> String {
    let mut summary = String::from(header);
    for item in kept {
        summary.push_str("- ");
        summary.push_str(item);
        summary.push('\n');
    }
    summary.push_str(footer);
    summary
}

fn clean(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolCall;

    fn call(id: &str) -> ToolCall {
        ToolCall { id: id.into(), name: "get_node".into(), arguments: "{}".into() }
    }

    fn long_history(n: usize) -> Vec<Entry> {
        let mut entries = Vec::new();
        let mut id = 0u64;
        let push = |message: Message, entries: &mut Vec<Entry>, id: &mut u64| {
            *id += 1;
            entries.push(Entry { id: *id, message });
        };
        for i in 0..n {
            push(Message::user(format!("request {i} {}", "x".repeat(400))), &mut entries, &mut id);
            let c = call(&format!("c{i}"));
            push(Message::assistant_calls("", vec![c.clone()]), &mut entries, &mut id);
            push(Message::tool_result(&c, "y".repeat(400)), &mut entries, &mut id);
        }
        entries
    }

    #[test]
    fn no_compaction_below_the_threshold() {
        let entries = long_history(2);
        let budget = Budget::for_window(128_000);
        let compactor = Compactor::new();
        assert!(compactor.plan(&entries, &budget, &Calibration::default()).is_none());
    }

    #[test]
    fn compaction_above_the_threshold_keeps_a_tail() {
        let entries = long_history(200);
        let budget = Budget::for_window(2_000);
        let compactor = Compactor::new();
        let plan = compactor.plan(&entries, &budget, &Calibration::default()).expect("compaction");
        assert!(plan.tail_start > 0);
        assert!(plan.tail_start < entries.len());
        assert_eq!(plan.up_to_id, entries[plan.tail_start - 1].id);
    }

    #[test]
    fn the_tail_never_starts_on_a_tool_result_or_a_call() {
        let entries = long_history(200);
        let budget = Budget::for_window(2_000);
        let plan = Compactor::new().plan(&entries, &budget, &Calibration::default()).expect("compaction");
        let first = &entries[plan.tail_start].message;
        assert_ne!(first.role, Role::Tool);
        assert!(!first.is_tool_call_message());
    }

    #[test]
    fn the_projection_starts_with_the_summary_then_the_tail() {
        let entries = long_history(200);
        let budget = Budget::for_window(2_000);
        let mut compactor = Compactor::new();
        let plan = compactor.plan(&entries, &budget, &Calibration::default()).expect("compaction");
        compactor.apply(&plan, deterministic_summary(&entries[..plan.tail_start]));
        let projection = compactor.project(&entries);
        assert_eq!(projection[0].role, Role::System);
        assert!(projection[0].text.contains("Earlier conversation summary"));
        assert_eq!(projection.len(), entries.len() - plan.tail_start + 1);
    }

    #[test]
    fn a_second_compaction_folds_only_the_entries_after_the_first_checkpoint() {
        let mut entries = long_history(200);
        let budget = Budget::for_window(2_000);
        let mut compactor = Compactor::new();
        let first = compactor.plan(&entries, &budget, &Calibration::default()).expect("first compaction");
        compactor.apply(&first, deterministic_summary(&entries[..first.tail_start]));
        assert_eq!(first.folded_start(), 0);
        for i in 200..320 {
            let c = call(&format!("c{i}"));
            entries.push(Entry { id: i as u64 * 3 + 2, message: Message::user(format!("follow-up {i} {}", "x".repeat(400))) });
            entries.push(Entry { id: i as u64 * 3 + 3, message: Message::assistant_calls("", vec![c.clone()]) });
            entries.push(Entry { id: i as u64 * 3 + 4, message: Message::tool_result(&c, "y".repeat(400)) });
        }
        let second = compactor.plan(&entries, &budget, &Calibration::default()).expect("second compaction");
        assert_eq!(second.folded_start(), first.tail_start, "already summarized entries are not folded again");
        assert!(second.tail_start > first.tail_start);
    }

    #[test]
    fn compaction_is_incremental_and_does_not_retrigger_immediately() {
        let entries = long_history(200);
        let budget = Budget::for_window(2_000);
        let mut compactor = Compactor::new();
        let plan = compactor.plan(&entries, &budget, &Calibration::default()).expect("compaction");
        compactor.apply(&plan, deterministic_summary(&entries[..plan.tail_start]));
        // The tail now fits, so the same history does not compact again.
        assert!(compactor.plan(&entries, &budget, &Calibration::default()).is_none());
    }

    #[test]
    fn the_summary_keeps_the_work_and_does_not_restart_the_exploration() {
        let entries = vec![
            Entry { id: 1, message: Message::user("build a coffee landing page") },
            Entry {
                id: 2,
                message: Message::assistant_calls(
                    "",
                    vec![ToolCall { id: "c1".into(), name: "create_node".into(), arguments: r#"{"type":"frame","name":"Hero"}"#.into() }],
                ),
            },
            Entry { id: 3, message: Message::tool_result(&call("c1"), "{\"ok\":true}") },
            Entry { id: 4, message: Message::assistant("Built the hero and checked the screenshot.") },
        ];
        let summary = deterministic_summary(&entries);
        assert!(summary.contains("build a coffee landing page"), "{summary}");
        assert!(summary.contains("Built the hero"), "{summary}");
        assert!(summary.contains("create_node"), "{summary}");
        assert!(!summary.contains("re-read it with design_context/inspect_document before editing"), "{summary}");
        assert!(summary.contains("do not repeat the full design_context/inspect_document pass"), "{summary}");
    }

    #[test]
    fn a_summary_stays_within_its_budget_and_keeps_the_latest_work() {
        let mut entries = Vec::new();
        for i in 0..40 {
            entries.push(Entry { id: i * 2 + 1, message: Message::user(format!("request {i} {}", "word ".repeat(100))) });
            entries.push(Entry { id: i * 2 + 2, message: Message::assistant(format!("did {i} {}", "detail ".repeat(100))) });
        }
        let summary = deterministic_summary_within(&entries, 2_000);
        assert!(summary.chars().count() <= 2_000, "{}", summary.chars().count());
        assert!(summary.contains("did 39"), "the latest work is kept");
    }

    #[test]
    fn summaries_are_merged_not_replaced() {
        let previous = Checkpoint { up_to_id: 5, summary: "first".into() };
        assert_eq!(Compactor::merge_summary(Some(&previous), "second"), "first\nsecond");
    }
}

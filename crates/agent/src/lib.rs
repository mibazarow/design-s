//! The DESIGN-S agent.
//!
//! The agent is the reason the product exists: the user describes a design task in words, and the
//! agent builds and edits it in the open document through the engine's command registry (R19).
//!
//! The crate is split along the seams the spec names (R19, §4.1):
//!
//! - [`provider`] — the model transport: an OpenAI-compatible `POST {base}/chat/completions` with
//!   SSE streaming, retries before the first byte and cancellation between chunks (R32).
//! - [`context`] — an append-only transcript projected into a model request: token estimates,
//!   per-block budgets with honest tails, tool-call/result pair protection and incremental
//!   compaction (R4.1, R4.3, R4.5).
//! - [`tools`] — the tool registry and the `{ok, data, error}` envelope with a `Hint:` line
//!   (R4.4, R8).
//! - [`run`] — the step loop: soft stop at a command boundary, intervention at the next step,
//!   loop detection and fuses (R2, R4.4, R32).
//! - [`journal`] — one line per model request: estimate against fact, prefix fingerprint, block
//!   sizes and cost (R4.4, R32).
//!
//! The loop is headless and testable: a [`provider::Provider`] and a [`tools::ToolHost`] are
//! traits, so the tests run the whole cycle without a network or a window.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![cfg_attr(test, allow(clippy::disallowed_methods))]

pub mod attachments;
pub mod audit;
pub mod browser;
pub mod capture;
mod cdp;
pub mod context;
pub mod files;
pub mod hash;
pub mod history;
pub mod journal;
pub mod net;
pub mod project;
pub mod provider;
pub mod render;
pub mod run;
pub mod settings;
pub mod skills;
pub mod tools;
mod ws;

pub use attachments::{
    Attachment, AttachmentError, AttachmentKind, AttachmentPrompt, Attachments, MAX_ATTACHED_TEXT_BYTES, MAX_ATTACHMENT_BYTES, format_bytes,
    kind_for_path, truncate_text_bytes,
};
pub use audit::{Audit, Finding, Scope, Severity};
pub use context::{Budget, Compaction, Transcript};
pub use files::{FileError, FileRoots, FileTools};
pub use history::{HistoryRecord, HistoryStore, document_fingerprint};
pub use journal::{JournalEntry, RunJournal};
pub use project::{ProjectContext, ProjectError, Section};
pub use provider::{ChatRequest, Image, Message, Provider, ProviderError, Role, StreamEvent, ToolCall};
pub use run::{AgentLoop, RunConfig, RunOutcome, StopToken};
pub use settings::AgentSettings;
pub use skills::{LoadedSkills, SkillEntry, SkillLibrary};
pub use tools::{ToolEnvelope, ToolError, ToolGroup, ToolHost, ToolRegistry, ToolSpec};

/// The product's user-facing name, kept in one place so the prompt and the UI cannot drift (R21).
pub const PRODUCT_NAME: &str = "DESIGN-S";

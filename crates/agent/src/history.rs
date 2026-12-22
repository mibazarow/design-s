//! Local run history, keyed by the document's path (R11, R12).
//!
//! The conversation never goes into the `.figcraft` file and never sits beside it as a sidecar:
//! it lives in the app's data folder, one append-only JSON Lines file per document. Saving is
//! incremental — one line per turn — so a crash loses at most the turn in flight. A Save As moves
//! the file, and a document that reappears under another path is matched by its node-id
//! fingerprint, which is the same for a copy and for a moved file: the caller asks the user
//! instead of guessing.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::provider::Message;

/// How long an untouched document's history is kept by default (R11).
pub const DEFAULT_RETENTION_DAYS: u64 = 90;

/// One saved turn. `messages` holds only what the turn added, so the file grows with the
/// conversation, not with its square.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryRecord {
    /// RFC 3339, UTC.
    pub time: String,
    pub prompt: String,
    pub answer: String,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default)]
    pub steps: usize,
    /// The document's node-id fingerprint after the turn, for the external-move match (R11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

impl HistoryRecord {
    pub fn now(prompt: impl Into<String>, answer: impl Into<String>) -> Self {
        Self { time: now_rfc3339(), prompt: prompt.into(), answer: answer.into(), messages: Vec::new(), steps: 0, fingerprint: None }
    }

    pub fn with_messages(mut self, messages: Vec<Message>) -> Self {
        self.messages = messages;
        self
    }

    pub fn with_turn(mut self, steps: usize) -> Self {
        self.steps = steps;
        self
    }

    pub fn with_fingerprint(mut self, fingerprint: Option<String>) -> Self {
        self.fingerprint = fingerprint;
        self
    }
}

fn now_rfc3339() -> String {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => {
            DateTime::<Utc>::from_timestamp(duration.as_secs() as i64, duration.subsec_nanos()).map(|dt| dt.to_rfc3339()).unwrap_or_default()
        }
        Err(_) => String::new(),
    }
}

/// The history folder: one `.jsonl` file per document.
#[derive(Clone, Debug)]
pub struct HistoryStore {
    dir: PathBuf,
    retention_days: u64,
}

impl HistoryStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into(), retention_days: DEFAULT_RETENTION_DAYS }
    }

    pub fn with_retention_days(mut self, days: u64) -> Self {
        self.retention_days = days;
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn retention_days(&self) -> u64 {
        self.retention_days
    }

    /// The file holding `document`'s history: named by a hash of the path, so an unusual path
    /// cannot escape the folder or collide with a file name.
    pub fn file_for(&self, document: &Path) -> PathBuf {
        let key = canonical_or_original(document);
        self.dir.join(format!("{}.jsonl", crate::hash::fnv1a64_hex(key.to_string_lossy().as_bytes())))
    }

    /// Appends one turn, writing the header line on the first append.
    ///
    /// Image bytes are dropped: they live until the turn ends and the agent re-reads a file by
    /// path (R27.1), so the history holds names and text, not megabytes.
    pub fn append(&self, document: &Path, record: &HistoryRecord) -> std::io::Result<()> {
        let mut record = record.clone();
        for message in &mut record.messages {
            message.images.clear();
        }
        let record = &record;
        std::fs::create_dir_all(&self.dir)?;
        let path = self.file_for(document);
        let fresh = !path.exists();
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
        if fresh {
            let header = serde_json::json!({
                "kind": "file",
                "document": canonical_or_original(document).to_string_lossy(),
            });
            writeln!(file, "{header}")?;
        }
        let line = serde_json::to_string(record).map_err(std::io::Error::other)?;
        writeln!(file, "{line}")
    }

    /// The document path recorded in the file, when the file exists.
    pub fn document_of(&self, history_file: &Path) -> Option<PathBuf> {
        let text = std::fs::read_to_string(history_file).ok()?;
        let first = text.lines().next()?;
        let value: serde_json::Value = serde_json::from_str(first).ok()?;
        (value.get("kind").and_then(|k| k.as_str()) == Some("file")).then(|| value.get("document")?.as_str().map(PathBuf::from)).flatten()
    }

    /// Whether `document` has a history file with at least one saved turn. Cheap enough to call
    /// while a document is edited: it only stats the file, it does not read it.
    pub fn has_history(&self, document: &Path) -> bool {
        std::fs::metadata(self.file_for(document)).map(|m| m.len() > 0).unwrap_or(false)
    }

    /// The fingerprint stored in the file's last turn, read from the tail without loading a long
    /// history into memory. Used to carry a conversation across Save As.
    pub fn last_fingerprint(&self, document: &Path) -> Option<String> {
        let path = self.file_for(document);
        let last = last_nonempty_line(&path)?;
        let value: serde_json::Value = serde_json::from_str(&last).ok()?;
        value.get("fingerprint").and_then(|f| f.as_str()).map(str::to_string)
    }

    /// Every saved turn, oldest first. A damaged line is skipped, not fatal.
    pub fn load(&self, document: &Path) -> Vec<HistoryRecord> {
        let Ok(text) = std::fs::read_to_string(self.file_for(document)) else {
            return Vec::new();
        };
        // The header line (`{"kind":"file",...}`) lacks the record fields and is skipped by the
        // failed parse, so each turn is decoded once instead of twice through `Value`.
        text.lines().filter_map(|line| serde_json::from_str::<HistoryRecord>(line).ok()).collect()
    }

    /// The conversation as one transcript, ready to continue.
    pub fn messages(&self, document: &Path) -> Vec<Message> {
        self.load(document).into_iter().flat_map(|record| record.messages).collect()
    }

    /// Save As: the history follows the file (R11).
    pub fn move_path(&self, old: &Path, new: &Path) -> std::io::Result<()> {
        let from = self.file_for(old);
        if !from.exists() {
            return Ok(());
        }
        let to = self.file_for(new);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&from, &to)?;
        // The header names the document; rewrite it so `find_by_fingerprint` reports the new path.
        let text = std::fs::read_to_string(&to)?;
        let rest: String = text.lines().skip(1).map(|l| format!("{l}\n")).collect();
        let header = serde_json::json!({"kind": "file", "document": canonical_or_original(new).to_string_lossy()});
        std::fs::write(&to, format!("{header}\n{rest}"))
    }

    /// A file whose last turn carries `fingerprint`, with the document path it was saved under.
    /// The caller asks before adopting it: a copy has the same fingerprint (R11).
    pub fn find_by_fingerprint(&self, fingerprint: &str) -> Option<(PathBuf, PathBuf)> {
        let entries = std::fs::read_dir(&self.dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(last) = last_nonempty_line(&path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&last) else {
                continue;
            };
            if value.get("fingerprint").and_then(|f| f.as_str()) == Some(fingerprint) {
                let Some(document) = self.document_of(&path) else {
                    continue;
                };
                return Some((document, path));
            }
        }
        None
    }

    /// Continues a conversation under another path (R11): copies `from`'s records into `to`.
    ///
    /// Only an empty target takes them, so running it again (or on the same file) copies nothing
    /// and returns 0. Records keep their fingerprints and lose their image bytes, as in [`Self::append`].
    pub fn adopt(&self, from: &Path, to: &Path) -> std::io::Result<usize> {
        let source = self.file_for(from);
        let target = self.file_for(to);
        if source == target || !self.load(to).is_empty() {
            return Ok(0);
        }
        let records = self.load(from);
        for record in &records {
            self.append(to, record)?;
        }
        Ok(records.len())
    }

    /// Deletes histories whose file was last written more than `self.retention_days` before `now`.
    /// Returns the removed document paths so the app can say what went.
    pub fn purge(&self, now: SystemTime) -> Vec<PathBuf> {
        let max_age = Duration::from_secs(self.retention_days.saturating_mul(86_400));
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut removed = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            let old = now.duration_since(modified).map(|age| age > max_age).unwrap_or(false);
            if old {
                let document = self.document_of(&path).unwrap_or_default();
                if std::fs::remove_file(&path).is_ok() {
                    removed.push(document);
                }
            }
        }
        removed
    }

    /// Deleting a document (after the user confirms) deletes its history.
    pub fn remove(&self, document: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(self.file_for(document)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// The canonical path when the file exists, else the path as given.
fn canonical_or_original(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The last non-empty line of a file, read backwards in chunks so a history file with long turns
/// is not loaded whole just to check its fingerprint.
fn last_nonempty_line(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    const CHUNK: u64 = 16 * 1024;
    let mut collected: Vec<u8> = Vec::new();
    let mut pos = len;
    while pos > 0 {
        let start = pos.saturating_sub(CHUNK);
        let take = usize::try_from(pos - start).ok()?;
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut chunk = vec![0u8; take];
        file.read_exact(&mut chunk).ok()?;
        chunk.extend_from_slice(&collected);
        collected = chunk;
        let mut end = collected.len();
        while end > 0 && collected.get(end - 1) == Some(&b'\n') {
            end -= 1;
        }
        if let Some(nl) = collected.get(..end).and_then(|bytes| bytes.iter().rposition(|b| *b == b'\n')) {
            let line = collected.get(nl + 1..end)?;
            return String::from_utf8(line.to_vec()).ok();
        }
        pos = start;
    }
    let mut end = collected.len();
    while end > 0 && collected.get(end - 1) == Some(&b'\n') {
        end -= 1;
    }
    String::from_utf8(collected.get(..end)?.to_vec()).ok()
}

/// The document fingerprint: FNV-1a over the sorted node ids (R11). Ids survive edits; adding or
/// deleting a layer changes the fingerprint, while a copy has the same one.
pub fn document_fingerprint(doc: &figcraft_doc::Document) -> String {
    let mut ids: Vec<u64> = doc.ids().map(|id| id.0).collect();
    ids.sort_unstable();
    let mut bytes = Vec::with_capacity(ids.len() * 8);
    for id in ids {
        bytes.extend_from_slice(&id.to_le_bytes());
    }
    crate::hash::fnv1a64_hex(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Role;

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("design-s-history-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn record(prompt: &str, answer: &str) -> HistoryRecord {
        HistoryRecord::now(prompt, answer).with_messages(vec![Message::user(prompt), Message::assistant(answer)]).with_turn(2)
    }

    #[test]
    fn turns_append_and_load_in_order() {
        let temp = Temp::new("append");
        let store = HistoryStore::new(temp.path());
        let doc = temp.path().join("a.figcraft");
        store.append(&doc, &record("one", "first")).expect("append");
        store.append(&doc, &record("two", "second")).expect("append");
        let loaded = store.load(&doc);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].prompt, "one");
        assert_eq!(loaded[1].answer, "second");
        let messages = store.messages(&doc);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, Role::User);
    }

    #[test]
    fn a_turn_records_a_parseable_utc_time() {
        let temp = Temp::new("time");
        let store = HistoryStore::new(temp.path());
        let doc = temp.path().join("a.figcraft");
        store.append(&doc, &record("x", "y")).expect("append");
        let time = &store.load(&doc)[0].time;
        assert!(DateTime::parse_from_rfc3339(time).is_ok(), "{time}");
        assert!(time.ends_with('Z') || time.contains('+'), "{time}");
    }

    #[test]
    fn a_missing_history_is_empty_not_an_error() {
        let temp = Temp::new("missing");
        let store = HistoryStore::new(temp.path());
        assert!(store.load(Path::new("/no/such/doc.figcraft")).is_empty());
        assert!(store.messages(Path::new("/no/such/doc.figcraft")).is_empty());
    }

    #[test]
    fn save_as_moves_the_history() {
        let temp = Temp::new("move");
        let store = HistoryStore::new(temp.path());
        let old = temp.path().join("old.figcraft");
        let new = temp.path().join("new.figcraft");
        store.append(&old, &record("before", "saved")).expect("append");
        store.move_path(&old, &new).expect("move");
        assert!(store.load(&old).is_empty());
        assert_eq!(store.load(&new).len(), 1);
        assert_eq!(store.document_of(&store.file_for(&new)), Some(new.clone()));
    }

    #[test]
    fn a_moved_file_is_found_by_fingerprint() {
        let temp = Temp::new("fingerprint");
        let store = HistoryStore::new(temp.path());
        let doc = temp.path().join("a.figcraft");
        store.append(&doc, &record("x", "y").with_fingerprint(Some("abc123".into()))).expect("append");
        let (found_doc, _file) = store.find_by_fingerprint("abc123").expect("a match");
        assert_eq!(found_doc, doc);
        assert!(store.find_by_fingerprint("other").is_none());
    }

    #[test]
    fn an_empty_file_does_not_stop_the_fingerprint_search() {
        let temp = Temp::new("fingerprint-empty");
        let store = HistoryStore::new(temp.path());
        std::fs::write(store.dir().join("empty.jsonl"), "").expect("empty file");
        let doc = temp.path().join("a.figcraft");
        store.append(&doc, &record("x", "y").with_fingerprint(Some("abc123".into()))).expect("append");
        assert_eq!(store.find_by_fingerprint("abc123").map(|(doc, _)| doc), Some(doc));
    }

    #[test]
    fn adopt_copies_records_and_their_fingerprints() {
        let temp = Temp::new("adopt");
        let store = HistoryStore::new(temp.path());
        let old = temp.path().join("old.figcraft");
        let new = temp.path().join("new.figcraft");
        store.append(&old, &record("one", "first").with_fingerprint(Some("fp".into()))).expect("append");
        store.append(&old, &record("two", "second").with_fingerprint(Some("fp".into()))).expect("append");
        assert_eq!(store.adopt(&old, &new).expect("adopt"), 2);
        let loaded = store.load(&new);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].prompt, "one");
        assert_eq!(loaded[1].prompt, "two");
        assert!(loaded.iter().all(|r| r.fingerprint.as_deref() == Some("fp")));
        assert_eq!(store.document_of(&store.file_for(&new)), Some(new.clone()));
        // Adopting is a copy: the source stays as it was.
        assert_eq!(store.load(&old).len(), 2);
    }

    #[test]
    fn adopt_into_a_used_or_the_same_history_is_a_no_op() {
        let temp = Temp::new("adopt-idempotent");
        let store = HistoryStore::new(temp.path());
        let old = temp.path().join("old.figcraft");
        let new = temp.path().join("new.figcraft");
        store.append(&old, &record("one", "first")).expect("append");
        assert_eq!(store.adopt(&old, &new).expect("adopt"), 1);
        assert_eq!(store.adopt(&old, &new).expect("adopt again"), 0);
        assert_eq!(store.load(&new).len(), 1);
        assert_eq!(store.adopt(&old, &old).expect("adopt itself"), 0);
        assert_eq!(store.load(&old).len(), 1);
    }

    #[test]
    fn purge_removes_only_old_files() {
        let temp = Temp::new("purge");
        let store = HistoryStore::new(temp.path()).with_retention_days(90);
        let doc = temp.path().join("a.figcraft");
        store.append(&doc, &record("x", "y")).expect("append");
        // Nothing is old yet.
        assert!(store.purge(SystemTime::now()).is_empty());
        // Ninety-one days later it is.
        let later = SystemTime::now() + Duration::from_secs(91 * 86_400);
        let removed = store.purge(later);
        assert_eq!(removed, vec![doc.clone()]);
        assert!(store.load(&doc).is_empty());
    }

    #[test]
    fn deleting_a_document_deletes_its_history() {
        let temp = Temp::new("remove");
        let store = HistoryStore::new(temp.path());
        let doc = temp.path().join("a.figcraft");
        store.append(&doc, &record("x", "y")).expect("append");
        store.remove(&doc).expect("remove");
        assert!(store.load(&doc).is_empty());
        // Removing twice is not an error.
        store.remove(&doc).expect("idempotent");
    }

    #[test]
    fn a_damaged_line_is_skipped() {
        let temp = Temp::new("damaged");
        let store = HistoryStore::new(temp.path());
        let doc = temp.path().join("a.figcraft");
        store.append(&doc, &record("one", "first")).expect("append");
        let file = store.file_for(&doc);
        let mut text = std::fs::read_to_string(&file).expect("read");
        text.push_str("not json\n");
        std::fs::write(&file, text).expect("write");
        assert_eq!(store.load(&doc).len(), 1);
    }

    #[test]
    fn image_bytes_are_not_written_to_history() {
        let temp = Temp::new("images");
        let store = HistoryStore::new(temp.path());
        let doc = temp.path().join("a.figcraft");
        let image = crate::provider::Image { media_type: "image/png".into(), data: "AAAA".into() };
        let record = HistoryRecord::now("look", "seen").with_messages(vec![Message::user_with_images("look", vec![image.clone()])]);
        store.append(&doc, &record).expect("append");
        let text = std::fs::read_to_string(store.file_for(&doc)).expect("read");
        assert!(!text.contains("AAAA"), "the image data must not reach the history file");
        let loaded = store.load(&doc);
        assert!(loaded[0].messages[0].images.is_empty());
    }

    #[test]
    fn has_history_is_false_until_a_turn_is_saved() {
        let temp = Temp::new("has-history");
        let store = HistoryStore::new(temp.path());
        let doc = temp.path().join("a.figcraft");
        assert!(!store.has_history(&doc));
        store.append(&doc, &record("one", "first")).expect("append");
        assert!(store.has_history(&doc));
    }

    #[test]
    fn last_fingerprint_survives_long_records_and_trailing_blank_lines() {
        let temp = Temp::new("last-fingerprint");
        let store = HistoryStore::new(temp.path());
        let doc = temp.path().join("a.figcraft");
        store.append(&doc, &record("one", &"x".repeat(40_000)).with_fingerprint(Some("old".into()))).expect("append");
        store.append(&doc, &record("two", &"y".repeat(40_000)).with_fingerprint(Some("new".into()))).expect("append");
        let file = store.file_for(&doc);
        let mut text = std::fs::read_to_string(&file).expect("read");
        text.push_str("\n\n");
        std::fs::write(&file, text).expect("write");
        assert_eq!(store.last_fingerprint(&doc).as_deref(), Some("new"));
        assert_eq!(store.load(&doc).len(), 2);
    }

    #[test]
    fn the_document_fingerprint_is_stable_and_changes_with_the_node_set() {
        let mut doc = figcraft_doc::Document::new("A");
        let fp = document_fingerprint(&doc);
        assert_eq!(fp, document_fingerprint(&doc));
        let page = doc.first_page().expect("a page");
        doc.create(page, figcraft_doc::NodeKind::Rectangle, "r", 0.0, 0.0, 10.0, 10.0).expect("create");
        assert_ne!(fp, document_fingerprint(&doc));
    }
}

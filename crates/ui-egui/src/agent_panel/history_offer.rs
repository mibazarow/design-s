//! The conversation saved under another path for the same document (R11).

use std::path::{Path, PathBuf};

use figcraft_agent::history::{HistoryStore, document_fingerprint};

use crate::FigApp;
use crate::i18n::trf;

/// A saved conversation found under another path for the same document (R11).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HistoryOffer {
    /// The document open now.
    pub(crate) current: PathBuf,
    /// The path the conversation was saved under.
    pub(crate) old: PathBuf,
    /// The document fingerprint both paths share.
    pub(crate) fingerprint: String,
}

/// The open document's path and revision, when it has a path (an unsaved document has none).
fn current_document(app: &FigApp) -> Option<(PathBuf, u64)> {
    let ds = app.session.ds().ok()?;
    let path = ds.path.clone()?;
    Some((PathBuf::from(path), ds.revision))
}

/// The document's node-id fingerprint, computed only when the document changed.
fn fingerprint_now(app: &FigApp) -> Option<String> {
    let ds = app.session.ds().ok()?;
    Some(document_fingerprint(ds.doc.as_ref()))
}

/// A conversation saved under another path for the same document (R11), unless the document has
/// its own history, the fingerprints differ, or the offer was dismissed.
pub(crate) fn find_history_offer(store: &HistoryStore, current: &Path, fingerprint: &str, dismissed: Option<(&Path, &str)>) -> Option<HistoryOffer> {
    if dismissed.is_some_and(|(path, fp)| path == current && fp == fingerprint) {
        return None;
    }
    if store.has_history(current) {
        return None;
    }
    let (old, file) = store.find_by_fingerprint(fingerprint)?;
    // The current document's own file can never be the one to adopt.
    if store.file_for(current) == file {
        return None;
    }
    Some(HistoryOffer { current: current.to_path_buf(), old, fingerprint: fingerprint.to_string() })
}

/// Looks for an offered conversation when the panel opens or the document changes. The lookup
/// runs once per path: it used to run on every document revision, which meant reading the whole
/// history folder (and hashing every node) after every agent edit while the run was streaming.
pub(super) fn refresh_history_offer(app: &mut FigApp) {
    let Some((path, _revision)) = current_document(app) else {
        app.agent.history_offer = None;
        app.agent.history_checked = None;
        return;
    };
    if app.agent.history_checked.as_ref() == Some(&path) {
        return;
    }
    app.agent.history_checked = Some(path.clone());
    app.agent.history_offer = None;
    let Some(dir) = app.services.config_dir() else {
        return;
    };
    let store = HistoryStore::new(dir.join("history"));
    // A document with its own history has nothing to adopt; skip the fingerprint walk too.
    if store.has_history(&path) {
        return;
    }
    let Some(fingerprint) = fingerprint_now(app) else {
        return;
    };
    let dismissed = app.agent.history_dismissed.clone();
    let dismissed = dismissed.as_ref().map(|(path, fp)| (path.as_path(), fp.as_str()));
    app.agent.history_offer = find_history_offer(&store, &path, &fingerprint, dismissed);
}

/// Continue: the old conversation's records join the current document's history, so the next Run
/// seeds them as usual.
pub(super) fn adopt_history(app: &mut FigApp) {
    let Some(offer) = app.agent.history_offer.clone() else {
        return;
    };
    let Some(dir) = app.services.config_dir() else {
        app.agent.status = "No settings folder is available".into();
        return;
    };
    let store = HistoryStore::new(dir.join("history"));
    match store.adopt(&offer.old, &offer.current) {
        Ok(_) => {
            app.agent.history_offer = None;
            app.agent.chat_ready = false;
        }
        Err(error) => {
            app.agent.status = trf("Couldn't continue the conversation: {error}.", &[("error", &error)]);
        }
    }
}

/// Start fresh: no adoption, and the same path and fingerprint are not offered again.
pub(super) fn dismiss_history_offer(app: &mut FigApp) {
    if let Some(offer) = app.agent.history_offer.take() {
        app.agent.history_dismissed = Some((offer.current, offer.fingerprint));
    }
}

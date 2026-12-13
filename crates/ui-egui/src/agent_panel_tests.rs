//! The attachment row of the agent panel: the attach button and a chip's remove button are named
//! for a screen reader, and a chip shows the file's name, type and size.

use std::path::{Path, PathBuf};

use egui::accesskit::{Node, Role};
use figcraft_agent::attachments::{Attachment, AttachmentKind};
use figcraft_agent::history::{HistoryRecord, HistoryStore};
use figcraft_engine::Session;

use crate::agent_panel::find_history_offer;
use crate::layers_drag_tests::Ui;

fn nodes(u: &mut Ui) -> Vec<Node> {
    u.ctx.enable_accesskit();
    // A window fades in on its first frame; let it reach full opacity before reading the tree.
    u.frame(vec![]);
    u.frame_output(vec![]).platform_output.accesskit_update.expect("an AccessKit update").nodes.into_iter().map(|(_, node)| node).collect()
}

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("design-s-agent-panel-{name}-{}", std::process::id()));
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

fn turn(fingerprint: &str) -> HistoryRecord {
    HistoryRecord::now("draw a button", "done").with_fingerprint(Some(fingerprint.into()))
}

#[test]
fn the_history_banner_only_offers_a_matching_conversation_under_another_path() {
    let temp = Temp::new("offer");
    let store = HistoryStore::new(temp.path());
    let old = temp.path().join("old.figcraft");
    let new = temp.path().join("new.figcraft");
    store.append(&old, &turn("same")).expect("append");

    let offer = find_history_offer(&store, &new, "same", None).expect("an offer");
    assert_eq!(offer.old, old);
    assert_eq!(offer.current, new);
    assert_eq!(offer.fingerprint, "same");

    // A different document does not match, even with the same path.
    assert!(find_history_offer(&store, &new, "different", None).is_none());
    // A document that has its own history is never offered another one.
    store.append(&new, &turn("same")).expect("append");
    assert!(find_history_offer(&store, &new, "same", None).is_none());
    // "Start fresh" keeps the banner away for this path and fingerprint.
    let other = temp.path().join("other.figcraft");
    assert!(find_history_offer(&store, &other, "same", Some((&other, "same"))).is_none());
    assert!(find_history_offer(&store, &other, "same", None).is_some());
}

#[test]
fn the_agent_panel_names_its_region_prompt_buttons_and_transcript() {
    let mut u = Ui::new(Session::new());
    u.app.ui.right_tab = crate::RightTab::Agent;
    u.app.agent.open = true;
    let nodes = nodes(&mut u);
    assert!(nodes.iter().any(|n| n.role() == Role::Pane && n.label() == Some("Agent")), "the panel is a named region");
    assert!(nodes.iter().any(|n| n.role() == Role::TextInput && n.label() == Some("Prompt")), "the prompt field is named");
    assert!(nodes.iter().any(|n| n.role() == Role::Button && n.label() == Some("Run")), "Run is a named button");
    assert!(nodes.iter().any(|n| n.role() == Role::Button && n.label() == Some("Provider settings")), "settings is a named button");
    assert!(nodes.iter().any(|n| n.role() == Role::Region && n.label() == Some("Conversation")), "the transcript is a named area");
}

#[test]
fn the_attach_button_and_a_chip_have_screen_reader_names() {
    let mut u = Ui::new(Session::new());
    u.app.ui.right_tab = crate::RightTab::Agent;
    u.app.agent.open = true;
    u.app
        .agent
        .test_attach(Attachment::from_bytes("Photo.png", AttachmentKind::Image("image/png"), vec![1, 2, 3], true).expect("an image attachment"));
    let nodes = nodes(&mut u);
    assert!(
        nodes.iter().any(|n| n.role() == egui::accesskit::Role::Button && n.label() == Some("Add files to the prompt")),
        "the attach button is named"
    );
    assert!(
        nodes.iter().any(|n| n.value().is_some_and(|v| v.contains("Photo.png") && v.contains("PNG image"))),
        "the chip names the file and its type"
    );
    assert!(nodes.iter().any(|n| n.role() == egui::accesskit::Role::Button && n.label() == Some("Remove Photo.png")), "the remove button is named");
}

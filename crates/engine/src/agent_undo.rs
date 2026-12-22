//! Granular undo of an agent turn (R38).
//!
//! Every document-changing tool call an agent makes is recorded as a pair of document snapshots
//! (`before`, `after`). Rolling the turn back applies the inverse of each recorded edit in reverse
//! order with a three-way merge against the live document: the agent's own changes are reverted,
//! later user edits elsewhere stay, and a field or layer the user changed *after* the agent is
//! reported as a conflict instead of being overwritten. The rollback becomes one ordinary undo
//! step, so the editor's undo stack keeps working.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use figcraft_doc::{Document, Node, NodeId};
use serde_json::Value;

use crate::{EngineError, Result, Session, normalize};

/// One recorded agent edit: the document before and after a mutating tool call.
#[derive(Clone, Debug)]
pub struct AgentEdit {
    /// The active document (`DocState::uid`) the edit belongs to.
    pub doc_uid: u64,
    /// Tool or command label, for diagnostics.
    pub label: String,
    pub before: Arc<Document>,
    pub after: Arc<Document>,
}

/// What a turn rollback did, and what it had to leave alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RevertReport {
    /// Whether the document changed (a new undo step was recorded).
    pub changed: bool,
    /// Existing layers whose properties were reverted.
    pub reverted_nodes: usize,
    /// Layers added by the agent that were removed again.
    pub removed_nodes: usize,
    /// Layers deleted by the agent that were restored.
    pub restored_nodes: usize,
    /// User edits that conflict with the rollback, one line per layer/field.
    pub conflicts: Vec<String>,
}

impl Session {
    /// Reverts the recorded agent edits on the active document, keeping user edits made after
    /// them. See the module docs; returns what changed and what conflicted.
    pub fn revert_agent_edits(&mut self, edits: &[AgentEdit]) -> Result<RevertReport> {
        let (uid, old_doc, old_selection, old_page) = {
            let ds = self.ds()?;
            (ds.uid, ds.doc.clone(), ds.selection.clone(), ds.page)
        };
        let mut doc = (*old_doc).clone();
        let mut report = RevertReport::default();
        for edit in edits.iter().rev().filter(|edit| edit.doc_uid == uid) {
            revert_one(&mut doc, edit, &mut report);
        }
        if doc == *old_doc {
            return Ok(report);
        }
        normalize(&mut doc, &old_doc);
        let new_doc = Arc::new(doc);
        self.record(uid, Some("Undo agent turn"), old_doc, old_selection, old_page);
        if let Some(ds) = self.docs.iter_mut().find(|d| d.uid == uid) {
            ds.doc = new_doc;
            ds.revision = ds.revision.saturating_add(1);
            ds.clean_selection();
        } else {
            return Err(EngineError::NoDocument);
        }
        report.changed = true;
        Ok(report)
    }
}

fn revert_one(doc: &mut Document, edit: &AgentEdit, report: &mut RevertReport) {
    let (before, after) = (&edit.before, &edit.after);
    let Some(ids) = after.changed_ids(before, 200_000) else {
        report.conflicts.push("the edit touched too many layers to merge; nothing was reverted".into());
        return;
    };
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    for id in ids {
        match (before.node(id), after.node(id)) {
            (None, Some(_)) => added.push(id),
            (Some(_), None) => removed.push(id),
            (Some(_), Some(_)) => changed.push(id),
            (None, None) => {}
        }
    }
    let added_set: BTreeSet<NodeId> = added.iter().copied().collect();
    let removed_set: BTreeSet<NodeId> = removed.iter().copied().collect();

    // 1. Existing layers: three-way merge of the fields the agent changed.
    for id in &changed {
        let (Some(before_node), Some(after_node)) = (before.node(*id), after.node(*id)) else { continue };
        if before_node == after_node {
            continue;
        }
        let Some(current) = doc.node(*id).cloned() else {
            report.conflicts.push(format!("{}: removed after the agent turn; left as is", node_label(after_node)));
            continue;
        };
        let mut conflicts = Vec::new();
        if let Some(merged) = merge_node(before_node, after_node, &current, &added_set, &removed_set, &mut conflicts)
            && let Some(slot) = doc.node_mut(*id)
        {
            *slot = merged;
            report.reverted_nodes += 1;
            report.changed = true;
        }
        for field in conflicts {
            report.conflicts.push(format!("{}: {field} was changed again after the agent; left as is", node_label(&current)));
        }
    }

    // 2. Layers the agent added: remove them again if neither they nor their added subtree were
    //    touched since. Parent-first, so a clean added group takes its children with it.
    let order = preorder(after);
    let mut added_sorted = added.clone();
    added_sorted.sort_by_key(|id| (depth(after, *id), order.get(id).copied().unwrap_or(usize::MAX)));
    let mut skip: BTreeSet<NodeId> = BTreeSet::new();
    for id in added_sorted {
        if skip.contains(&id) {
            continue;
        }
        let Some(snapshot) = doc.node(id).cloned() else { continue };
        let Some(after_node) = after.node(id) else { continue };
        // A pre-existing layer moved into this new layer was moved back out by the merge above;
        // its id can still sit in the new layer's child list. Detach those stale pointers so a
        // clean removal does not take the pre-existing layer with it.
        let stale: Vec<NodeId> = snapshot
            .children
            .iter()
            .copied()
            .filter(|child| !added_set.contains(child) && doc.node(*child).is_some_and(|node| node.parent != Some(id)))
            .collect();
        if !stale.is_empty()
            && let Some(node) = doc.node_mut(id)
        {
            node.children.retain(|child| !stale.contains(child));
        }
        let Some(current) = doc.node(id) else { continue };
        let expected_children: Vec<NodeId> = after_node.children.iter().copied().filter(|child| added_set.contains(child)).collect();
        let same_fields = without_children(current) == without_children(after_node);
        let clean = same_fields && current.children == expected_children && added_subtree_matches(doc, after, id, &added_set);
        if clean {
            let count = doc.subtree(id).len();
            match doc.remove(id) {
                Ok(()) => {
                    report.removed_nodes += count;
                    report.changed = true;
                }
                Err(error) => report.conflicts.push(format!("{}: could not be removed ({error})", node_label(after_node))),
            }
        } else {
            report.conflicts.push(format!("{}: added by the agent, but changed after; left as is", node_label(current)));
            for descendant in doc.subtree(id) {
                skip.insert(descendant);
            }
        }
    }

    // 3. Layers the agent deleted: restore them, parent before children, in the old order.
    let mut removed_sorted = removed.clone();
    let before_order = preorder(before);
    removed_sorted.sort_by_key(|id| (depth(before, *id), before_order.get(id).copied().unwrap_or(usize::MAX)));
    for id in removed_sorted {
        let Some(before_node) = before.node(id) else { continue };
        if let Some(current) = doc.node(id) {
            if current != before_node {
                report.conflicts.push(format!("{}: a different layer now has this id; left as is", node_label(current)));
            }
            continue;
        }
        if before_node.is_page() {
            let mut node = before_node.clone();
            node.children.clear();
            if let Err(error) = doc.insert_page(node) {
                report.conflicts.push(format!("{}: could not be restored ({error})", node_label(before_node)));
            } else {
                report.restored_nodes += 1;
                report.changed = true;
            }
            continue;
        }
        let Some(parent_id) = before_node.parent else {
            report.conflicts.push(format!("{}: has no parent layer to restore it into", node_label(before_node)));
            continue;
        };
        let Some(parent_now) = doc.node(parent_id) else {
            report.conflicts.push(format!("{}: its parent layer is gone now; left out", node_label(before_node)));
            continue;
        };
        if !parent_now.kind.is_container() {
            report.conflicts.push(format!("{}: its parent can no longer hold layers; left out", node_label(before_node)));
            continue;
        }
        if before_node.children.iter().any(|child| doc.contains(*child)) {
            report.conflicts.push(format!("{}: one of its children exists again; left out", node_label(before_node)));
            continue;
        }
        let before_children = before.node(parent_id).map(|parent| parent.children.as_slice()).unwrap_or(&[]);
        let position = before_children.iter().position(|child| *child == id).unwrap_or(before_children.len());
        let current_children = parent_now.children.clone();
        let index = before_children.iter().take(position).filter(|child| current_children.contains(child)).count();
        let mut node = before_node.clone();
        node.children.clear();
        match doc.insert(node, parent_id, Some(index)) {
            Ok(_) => {
                report.restored_nodes += 1;
                report.changed = true;
            }
            Err(error) => report.conflicts.push(format!("{}: could not be restored ({error})", node_label(before_node))),
        }
    }
}

fn without_children(node: &Node) -> Node {
    let mut copy = node.clone();
    copy.children.clear();
    copy
}

/// Whether every layer the agent added under `id` is still present and unchanged.
fn added_subtree_matches(doc: &Document, after: &Document, id: NodeId, added: &BTreeSet<NodeId>) -> bool {
    let Some(after_node) = after.node(id) else { return false };
    for child in &after_node.children {
        if !added.contains(child) {
            // A layer that existed before the agent edit was moved out by the merge above.
            continue;
        }
        let (Some(now), Some(expected)) = (doc.node(*child), after.node(*child)) else { return false };
        if without_children(now) != without_children(expected) || now.children != expected.children {
            return false;
        }
        if !added_subtree_matches(doc, after, *child, added) {
            return false;
        }
    }
    true
}

fn merge_node(
    before: &Node,
    after: &Node,
    current: &Node,
    added: &BTreeSet<NodeId>,
    removed: &BTreeSet<NodeId>,
    conflicts: &mut Vec<String>,
) -> Option<Node> {
    let (Ok(before_value), Ok(after_value), Ok(current_value)) =
        (serde_json::to_value(before), serde_json::to_value(after), serde_json::to_value(current))
    else {
        conflicts.push("could not serialize the layer for merging; left as is".into());
        return None;
    };
    let (Some(before_map), Some(after_map), Some(current_map)) = (before_value.as_object(), after_value.as_object(), current_value.as_object())
    else {
        conflicts.push("could not read the layer for merging; left as is".into());
        return None;
    };
    let mut merged = current_map.clone();
    let mut keys: BTreeSet<&String> = BTreeSet::new();
    keys.extend(before_map.keys());
    keys.extend(after_map.keys());
    for key in keys {
        if key == "children" {
            continue;
        }
        let b = before_map.get(key);
        let a = after_map.get(key);
        if b == a {
            continue;
        }
        let c = current_map.get(key);
        if c == a {
            match b {
                Some(value) => {
                    merged.insert(key.clone(), value.clone());
                }
                None => {
                    merged.remove(key);
                }
            }
        } else if c != b {
            conflicts.push(format!("`{key}`"));
        }
    }
    let children = merge_children(&before.children, &after.children, &current.children, added, removed);
    let mut node: Node = match serde_json::from_value(Value::Object(merged)) {
        Ok(node) => node,
        Err(_) => {
            conflicts.push("the merged layer did not deserialize; left as is".into());
            return None;
        }
    };
    node.children = children;
    (node != *current).then_some(node)
}

/// Three-way merge of a parent's child list: undo the agent's moves and reorders, keep the
/// user's own additions and removals. Layers the agent deleted are re-inserted by the restore
/// step (which attaches them with `Document::insert`), so they are not added here.
fn merge_children(before: &[NodeId], after: &[NodeId], current: &[NodeId], added: &BTreeSet<NodeId>, removed: &BTreeSet<NodeId>) -> Vec<NodeId> {
    let mut out = current.to_vec();
    // Layers moved into this parent from another existing parent go back where they came from.
    out.retain(|id| !(after.contains(id) && !before.contains(id) && !added.contains(id)));
    // Layers the agent moved out of this parent (but did not delete) come back.
    for id in before {
        if after.contains(id) || removed.contains(id) || out.contains(id) {
            continue;
        }
        insert_in_before_order(&mut out, *id, before);
    }
    // A pure reorder by the agent: if the user has not reordered them since, put them back.
    let common: BTreeSet<NodeId> = before.iter().copied().filter(|id| after.contains(id)).collect();
    let after_order: Vec<NodeId> = after.iter().copied().filter(|id| common.contains(id)).collect();
    let before_order: Vec<NodeId> = before.iter().copied().filter(|id| common.contains(id)).collect();
    let current_order: Vec<NodeId> = out.iter().copied().filter(|id| common.contains(id)).collect();
    let expected_after: Vec<NodeId> = after_order.iter().copied().filter(|id| out.contains(id)).collect();
    let expected_before: Vec<NodeId> = before_order.iter().copied().filter(|id| out.contains(id)).collect();
    if expected_after != expected_before && current_order == expected_after {
        let mut replacement = expected_before.into_iter();
        for slot in out.iter_mut() {
            if common.contains(slot)
                && let Some(id) = replacement.next()
            {
                *slot = id;
            }
        }
    }
    out
}

fn insert_in_before_order(out: &mut Vec<NodeId>, id: NodeId, before: &[NodeId]) {
    let Some(position) = before.iter().position(|candidate| *candidate == id) else {
        out.push(id);
        return;
    };
    if let Some(index) = before.iter().skip(position.saturating_add(1)).find_map(|later| out.iter().position(|candidate| candidate == later)) {
        out.insert(index, id);
        return;
    }
    if let Some(index) = before.iter().take(position).rev().find_map(|earlier| out.iter().position(|candidate| candidate == earlier)) {
        out.insert(index.saturating_add(1).min(out.len()), id);
        return;
    }
    out.push(id);
}

fn node_label(node: &Node) -> String {
    let name: String = node.name.chars().take(60).collect();
    format!("#{} {name}", node.id.0)
}

fn depth(doc: &Document, id: NodeId) -> usize {
    doc.ancestors(id).len()
}

/// Pre-order positions of every layer, for stable parent-first/sibling-order processing.
fn preorder(doc: &Document) -> HashMap<NodeId, usize> {
    let mut out = HashMap::new();
    let mut stack: Vec<NodeId> = doc.pages.iter().rev().copied().collect();
    let mut guard = 0usize;
    while let Some(id) = stack.pop() {
        guard += 1;
        if guard > 5_000_000 || out.contains_key(&id) {
            continue;
        }
        out.insert(id, out.len());
        if let Some(node) = doc.node(id) {
            for child in node.children.iter().rev() {
                stack.push(*child);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot(s: &Session) -> (u64, Arc<Document>) {
        let ds = s.ds().expect("a document");
        (ds.uid, ds.doc.clone())
    }

    fn record_edit(s: &mut Session, label: &str, id: &str, params: Value) -> AgentEdit {
        let (doc_uid, before) = snapshot(s);
        s.execute(id, &params).expect("the edit runs");
        let after = snapshot(s).1;
        AgentEdit { doc_uid, label: label.into(), before, after }
    }

    fn created_id(s: &Session, name: &str) -> NodeId {
        s.doc().expect("doc").find_by_name(name, None).first().copied().expect("the layer exists")
    }

    #[test]
    fn undo_turn_removes_layers_the_agent_added_and_records_one_undo_step() {
        let mut s = Session::new();
        let edit = record_edit(
            &mut s,
            "create_node",
            "node.create",
            json!({"type": "rectangle", "x": 0, "y": 0, "width": 100, "height": 50, "name": "Agent card"}),
        );
        let id = created_id(&s, "Agent card");
        let depth_before = s.undo_depth().0;
        let report = s.revert_agent_edits(&[edit]).expect("revert");
        assert!(report.changed);
        assert_eq!(report.removed_nodes, 1);
        assert!(report.conflicts.is_empty());
        assert!(s.doc().expect("doc").node(id).is_none());
        assert_eq!(s.undo_depth().0, depth_before + 1, "the rollback is its own undo step");
        // The editor's undo stack still works: undoing the rollback brings the layer back.
        s.undo().expect("undo");
        assert!(s.doc().expect("doc").node(id).is_some());
    }

    #[test]
    fn undo_turn_keeps_user_edits_made_after_the_agent_and_conflicts_are_reported() {
        let mut s = Session::new();
        let page = s.page().expect("page");
        let id = s
            .execute("node.create", &json!({"type": "rectangle", "parent": page, "x": 0, "y": 0, "width": 100, "height": 50, "name": "Card"}))
            .expect("create")["id"]
            .as_u64()
            .expect("id");
        let id = NodeId(id);
        let agent = record_edit(&mut s, "set_properties", "node.set", json!({"ids": [id.0], "props": {"name": "Hero card"}}));
        // The user then edits another layer and renames the same layer again.
        s.execute("node.create", &json!({"type": "rectangle", "x": 200, "y": 0, "width": 20, "height": 20, "name": "User note"})).expect("user node");
        let user_note = created_id(&s, "User note");
        s.execute("node.set", &json!({"ids": [id.0], "props": {"name": "User caption"}})).expect("user edit");
        let report = s.revert_agent_edits(&[agent]).expect("revert");
        assert!(!report.changed, "the only agent-changed field was overwritten by the user, so nothing changed");
        assert_eq!(report.reverted_nodes, 0);
        assert!(report.conflicts.iter().any(|line| line.contains("Hero card") || line.contains("`name`")), "{:?}", report.conflicts);
        let doc = s.doc().expect("doc");
        assert_eq!(doc.node(id).expect("card").name, "User caption", "the user's later edit wins");
        assert!(doc.node(user_note).is_some(), "the user's own layer stays");
    }

    #[test]
    fn undo_turn_reverts_only_the_properties_the_agent_changed() {
        let mut s = Session::new();
        let page = s.page().expect("page");
        let created = s.execute("node.create", &json!({"type": "rectangle", "parent": page, "x": 0, "y": 0, "width": 100, "height": 50, "name": "Card", "props": {"fill": "#111111"}})).expect("create");
        let id = NodeId(created["id"].as_u64().expect("id"));
        let agent = record_edit(&mut s, "set_properties", "node.set", json!({"ids": [id.0], "props": {"fill": "#ff0000"}}));
        // The user edits a field the agent did not touch.
        s.execute("node.set", &json!({"ids": [id.0], "props": {"name": "User card", "opacity": 0.5}})).expect("user edit");
        let report = s.revert_agent_edits(&[agent]).expect("revert");
        assert!(report.changed);
        assert_eq!(report.reverted_nodes, 1);
        assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
        let node = s.doc().expect("doc").node(id).expect("card").clone();
        assert_eq!(node.name, "User card", "the user's name stays");
        assert!((node.opacity - 0.5).abs() < 1e-6, "the user's opacity stays");
        assert_ne!(node.fills, Vec::new(), "the fill is restored");
        let fill = serde_json::to_string(&node.fills).expect("fills");
        assert!(fill.contains("111111") || fill.contains("17") || fill.contains("0.066"), "the old fill is back: {fill}");
    }

    #[test]
    fn undo_turn_restores_deleted_layers_in_place_and_keeps_user_layers() {
        let mut s = Session::new();
        let page = s.page().expect("page");
        for (name, x) in [("One", 0), ("Two", 120), ("Three", 240)] {
            s.execute("node.create", &json!({"type": "rectangle", "parent": page, "x": x, "y": 0, "width": 100, "height": 50, "name": name}))
                .expect("create");
        }
        let two = created_id(&s, "Two");
        s.execute("select.set", &json!({"ids": [two.0]})).expect("select");
        let agent = record_edit(&mut s, "delete_nodes", "edit.delete", json!({}));
        assert!(s.doc().expect("doc").node(two).is_none());
        s.execute("node.create", &json!({"type": "rectangle", "parent": page, "x": 400, "y": 0, "width": 10, "height": 10, "name": "User note"}))
            .expect("user");
        let report = s.revert_agent_edits(&[agent]).expect("revert");
        assert!(report.changed);
        assert_eq!(report.restored_nodes, 1);
        let doc = s.doc().expect("doc");
        let node = doc.node(two).expect("restored");
        assert_eq!(node.name, "Two");
        let children = &doc.node(page).expect("page").children;
        let names: Vec<&str> = children.iter().filter_map(|id| doc.node(*id)).map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["One", "Two", "Three", "User note"], "the deleted layer is back in its old place");
    }

    #[test]
    fn undo_turn_removes_an_added_group_and_its_added_children() {
        let mut s = Session::new();
        let page = s.page().expect("page");
        let (uid, before) = snapshot(&s);
        let frame =
            s.execute("node.create", &json!({"type": "frame", "x": 0, "y": 0, "width": 300, "height": 200, "name": "Agent group"})).expect("create");
        let frame_id = NodeId(frame["id"].as_u64().expect("id"));
        let after_frame = snapshot(&s).1;
        let step1 = AgentEdit { doc_uid: uid, label: "create".into(), before, after: after_frame.clone() };
        s.execute("node.create", &json!({"type": "rectangle", "parent": frame_id.0, "x": 0, "y": 0, "width": 20, "height": 20, "name": "Child"}))
            .expect("child");
        let after_child = snapshot(&s).1;
        let step2 = AgentEdit { doc_uid: uid, label: "child".into(), before: after_frame, after: after_child };
        let report = s.revert_agent_edits(&[step1, step2]).expect("revert");
        assert!(report.changed);
        assert_eq!(report.removed_nodes, 2, "the frame and the child it added");
        assert!(s.doc().expect("doc").node(frame_id).is_none());
        assert!(s.doc().expect("doc").find_by_name("Child", None).is_empty());
        let _ = page;
    }

    #[test]
    fn undo_turn_removes_a_new_group_and_moves_an_existing_layer_back_out() {
        use figcraft_doc::NodeKind;
        let mut s = Session::new();
        let page = s.page().expect("page");
        let existing = s
            .execute("node.create", &json!({"type": "rectangle", "parent": page, "x": 0, "y": 0, "width": 40, "height": 40, "name": "Card"}))
            .expect("create");
        let card = NodeId(existing["id"].as_u64().expect("id"));
        let (doc_uid, before) = snapshot(&s);
        let mut after_doc = (*before).clone();
        let frame = after_doc.create(page, NodeKind::Frame, "Agent group", 0.0, 0.0, 300.0, 200.0).expect("frame");
        after_doc.place(card, frame, 0).expect("move into group");
        let after = Arc::new(after_doc);
        s.docs[0].doc = after.clone();
        let edit = AgentEdit { doc_uid, label: "group".into(), before, after };
        let report = s.revert_agent_edits(&[edit]).expect("revert");
        assert!(report.changed, "{report:?}");
        let doc = s.doc().expect("doc");
        assert!(doc.node(frame).is_none(), "the added group is removed");
        let card_now = doc.node(card).expect("the existing card survives");
        assert_eq!(card_now.parent, Some(page), "the card is back on the page");
        assert!(doc.node(page).expect("page").children.contains(&card));
    }

    #[test]
    fn undo_turn_leaves_an_agent_added_layer_the_user_edited_and_reports_it() {
        let mut s = Session::new();
        let agent = record_edit(
            &mut s,
            "create_node",
            "node.create",
            json!({"type": "rectangle", "x": 0, "y": 0, "width": 100, "height": 50, "name": "Agent card"}),
        );
        let id = created_id(&s, "Agent card");
        s.execute("node.set", &json!({"ids": [id.0], "props": {"name": "User card"}})).expect("user edit");
        let report = s.revert_agent_edits(&[agent]).expect("revert");
        assert!(!report.changed);
        assert_eq!(report.removed_nodes, 0);
        assert!(report.conflicts.iter().any(|line| line.contains("changed after")), "{:?}", report.conflicts);
        assert!(s.doc().expect("doc").node(id).is_some(), "the user's edited layer stays");
        assert_eq!(s.doc().expect("doc").node(id).expect("card").name, "User card");
    }
}

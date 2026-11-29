//! A deterministic design audit over the live document (R9, R34).
//!
//! Two kinds of findings: structure (names, groups, loose layers) and composition (overlap,
//! clipping, contrast, target size, equal cards). Read-only; `design_fix` applies only repairs it
//! can make without guessing.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use figcraft_doc::color::{Color, Paint, PaintKind};
use figcraft_doc::{Document, Node, NodeId, NodeKind, TextAutoResize};
use serde::Serialize;

use figcraft_engine::Session;

/// What part of the document to audit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Selection,
    Page,
    Document,
}

impl Scope {
    pub fn parse(text: Option<&str>) -> Result<Self, AuditError> {
        match text.unwrap_or("page").trim().to_ascii_lowercase().as_str() {
            "" | "page" => Ok(Scope::Page),
            "selection" | "selected" => Ok(Scope::Selection),
            "document" | "all" | "file" => Ok(Scope::Document),
            other => Err(AuditError::BadScope(other.to_string())),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Selection => "selection",
            Scope::Page => "page",
            Scope::Document => "document",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Severity {
    #[serde(rename = "p0")]
    High,
    #[serde(rename = "p1")]
    Medium,
    #[serde(rename = "p2")]
    Low,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// `zero_size`, `empty_text`, `off_frame`, `duplicate_name`, `orphan_instance`,
    /// `generic_name`, `empty_group`, `single_child_group`, `loose_siblings`,
    /// `tiny_text`, `text_overlap`, `text_clipped`, `contrast`, `target_size`, `equal_cards`.
    pub code: &'static str,
    pub severity: Severity,
    pub node: u64,
    pub name: String,
    pub message: String,
    /// Whether `design_fix` knows a safe, unambiguous repair.
    pub fixable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix_name: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Audit {
    pub findings: Vec<Finding>,
}

impl Audit {
    pub fn count(&self, code: &str) -> usize {
        self.findings.iter().filter(|f| f.code == code).count()
    }

    pub fn counts(&self) -> serde_json::Value {
        let mut counts = serde_json::Map::new();
        for code in [
            "zero_size",
            "empty_text",
            "off_frame",
            "duplicate_name",
            "orphan_instance",
            "generic_name",
            "empty_group",
            "single_child_group",
            "loose_siblings",
            "tiny_text",
            "text_overlap",
            "text_clipped",
            "contrast",
            "target_size",
            "equal_cards",
        ] {
            let n = self.count(code);
            if n > 0 {
                counts.insert(code.to_string(), serde_json::json!(n));
            }
        }
        serde_json::Value::Object(counts)
    }

    pub fn fixable(&self) -> impl Iterator<Item = &Finding> {
        self.findings.iter().filter(|f| f.fixable)
    }

    pub fn has_p0(&self) -> bool {
        self.findings.iter().any(|f| f.severity == Severity::High)
    }
}

/// Finds the layers worth reporting.
pub fn audit(session: &Session, scope: Scope) -> Result<Audit, AuditError> {
    let doc = session.doc().map_err(|_| AuditError::NoDocument)?;
    let roots: Vec<NodeId> = match scope {
        Scope::Selection => session.selection().to_vec(),
        Scope::Page => vec![session.page().map_err(|_| AuditError::NoDocument)?],
        Scope::Document => doc.ids().filter(|id| doc.node(*id).is_some_and(|n| n.parent.is_none())).collect(),
    };
    let ids = collect(doc, &roots);
    let order = paint_order(doc, &roots);
    let positions: HashMap<NodeId, usize> = order.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    let mut findings = Vec::new();
    for id in &ids {
        let Some(node) = doc.node(*id) else { continue };
        if node.is_page() {
            continue;
        }
        structural(doc, node, &mut findings);
        if node.visible && node.opacity > 0.05 {
            composition(doc, node, &order, &positions, &mut findings);
        }
    }
    findings.extend(duplicate_names(doc, &ids));
    findings.sort_by_key(|f| (f.severity, f.node));
    Ok(Audit { findings })
}

fn structural(doc: &Document, node: &Node, findings: &mut Vec<Finding>) {
    if node.width <= 0.0 || node.height <= 0.0 {
        findings.push(Finding {
            code: "zero_size",
            severity: Severity::High,
            node: node.id.0,
            name: node.name.clone(),
            message: format!("the layer is {}×{} and draws nothing", node.width, node.height),
            fixable: true,
            fix_name: None,
        });
    }
    if let NodeKind::Text(text) = &node.kind {
        if text.characters.trim().is_empty() {
            findings.push(Finding {
                code: "empty_text",
                severity: Severity::Medium,
                node: node.id.0,
                name: node.name.clone(),
                message: if node.visible {
                    "a visible text layer with no characters".to_string()
                } else {
                    "a text layer with no characters".to_string()
                },
                fixable: true,
                fix_name: None,
            });
        } else if text.style.font_size < 6.0 {
            findings.push(Finding {
                code: "tiny_text",
                severity: Severity::Low,
                node: node.id.0,
                name: node.name.clone(),
                message: format!("{} pt text is below the 6 pt legibility floor", text.style.font_size),
                fixable: false,
                fix_name: None,
            });
        }
    }
    if let NodeKind::Instance { component, .. } = &node.kind
        && !doc.contains(*component)
    {
        findings.push(Finding {
            code: "orphan_instance",
            severity: Severity::High,
            node: node.id.0,
            name: node.name.clone(),
            message: "the instance's main component no longer exists".to_string(),
            fixable: false,
            fix_name: None,
        });
    }
    if is_generic_name(&node.name) {
        let severity = if node.kind.is_frame_like() || matches!(node.kind, NodeKind::Component { .. } | NodeKind::Instance { .. }) {
            Severity::Medium
        } else {
            Severity::Low
        };
        let fix = suggested_name(doc, node);
        findings.push(Finding {
            code: "generic_name",
            severity,
            node: node.id.0,
            name: node.name.clone(),
            message: if fix.is_some() {
                "the layer still has its generated name".to_string()
            } else {
                "the layer has a generated name and no text to derive a better one from".to_string()
            },
            fixable: fix.is_some(),
            fix_name: fix,
        });
    }
    if matches!(node.kind, NodeKind::Group) && node.children.is_empty() {
        findings.push(Finding {
            code: "empty_group",
            severity: Severity::Low,
            node: node.id.0,
            name: node.name.clone(),
            message: "a group with no children paints nothing".to_string(),
            fixable: true,
            fix_name: None,
        });
    }
    if matches!(node.kind, NodeKind::Group) && node.children.len() == 1 {
        findings.push(Finding {
            code: "single_child_group",
            severity: Severity::Low,
            node: node.id.0,
            name: node.name.clone(),
            message: "a group around a single layer adds a level and no meaning".to_string(),
            fixable: false,
            fix_name: None,
        });
    }
    if node.kind.is_frame_like() && !node.is_page() {
        let loose = node
            .children
            .iter()
            .filter_map(|c| doc.node(*c))
            .filter(|c| !c.kind.is_frame_like() && !matches!(c.kind, NodeKind::Group | NodeKind::Component { .. } | NodeKind::Instance { .. }))
            .count();
        if loose > 8 {
            findings.push(Finding {
                code: "loose_siblings",
                severity: Severity::Medium,
                node: node.id.0,
                name: node.name.clone(),
                message: format!("{loose} loose layers share this frame; a reader has to guess the sections"),
                fixable: false,
                fix_name: None,
            });
        }
        equal_cards(doc, node, findings);
    }
    if let Some(bounds) = doc.world_bounds(node.id) {
        if let Some(target) = click_word(&node.name) {
            let (w, h) = (bounds.width(), bounds.height());
            if w < 24.0 || h < 24.0 {
                findings.push(Finding {
                    code: "target_size",
                    severity: Severity::Medium,
                    node: node.id.0,
                    name: node.name.clone(),
                    message: format!("the {target} target is {w:.0}×{h:.0}; below 24×24"),
                    fixable: false,
                    fix_name: None,
                });
            }
        }
        // Entirely outside its frame-like parent.
        if let Some(parent_id) = node.parent
            && let Some(parent) = doc.node(parent_id)
            && parent.kind.is_frame_like()
        {
            let c = node.transform.as_coeffs();
            let (x, y) = (c[4], c[5]);
            if x >= parent.width || y >= parent.height || x + node.width <= 0.0 || y + node.height <= 0.0 {
                findings.push(Finding {
                    code: "off_frame",
                    severity: Severity::Medium,
                    node: node.id.0,
                    name: node.name.clone(),
                    message: format!("the layer sits outside its parent's {}×{} area", parent.width, parent.height),
                    fixable: false,
                    fix_name: None,
                });
            }
        }
    }
}

fn composition(doc: &Document, node: &Node, order: &[NodeId], positions: &HashMap<NodeId, usize>, findings: &mut Vec<Finding>) {
    let NodeKind::Text(text) = &node.kind else { return };
    if text.characters.trim().is_empty() {
        return;
    }
    if let Some((layout, _)) = figcraft_text::layout_node(node) {
        let fixed = matches!(text.auto_resize, TextAutoResize::None | TextAutoResize::Truncate);
        if layout.truncated || fixed && layout.height > node.height + 1.0 {
            findings.push(Finding {
                code: "text_clipped",
                severity: Severity::High,
                node: node.id.0,
                name: node.name.clone(),
                message: format!("the text needs {:.0} px of height but the box is {:.0} px", layout.height, node.height),
                fixable: false,
                fix_name: None,
            });
        }
    }
    let Some(bounds) = doc.world_bounds(node.id) else { return };
    let center = ((bounds.x0 + bounds.x1) / 2.0, (bounds.y0 + bounds.y1) / 2.0);
    if let Some(index) = positions.get(&node.id).copied() {
        // Text-on-text overlap is always a readability defect; ancestor/descendant pairs are not.
        for other in order.iter().take(index) {
            let Some(other_node) = doc.node(*other) else { continue };
            if !other_node.visible || other_node.opacity < 0.05 {
                continue;
            }
            if !matches!(other_node.kind, NodeKind::Text(_)) || is_ancestor(doc, other_node.id, node.id) || is_ancestor(doc, node.id, other_node.id) {
                continue;
            }
            if let Some(other_bounds) = doc.world_bounds(*other) {
                let w = bounds.x1.min(other_bounds.x1) - bounds.x0.max(other_bounds.x0);
                let h = bounds.y1.min(other_bounds.y1) - bounds.y0.max(other_bounds.y0);
                let area = w.max(0.0) * h.max(0.0);
                let smaller = (bounds.width() * bounds.height()).min(other_bounds.width() * other_bounds.height()).max(1.0);
                if area > 4.0 && area / smaller > 0.08 {
                    findings.push(Finding {
                        code: "text_overlap",
                        severity: Severity::High,
                        node: node.id.0,
                        name: node.name.clone(),
                        message: format!("text overlaps {:?} by {:.0}×{:.0} px", other_node.name, w.max(0.0), h.max(0.0)),
                        fixable: false,
                        fix_name: None,
                    });
                    break;
                }
            }
        }
        if let Some(color) = text_color(node, text)
            && color.a > 0.9
            && let Some((_, background_name, bg)) = background_at(doc, order, index, center)
        {
            let ratio = color.contrast(bg);
            let large = text.style.font_size >= 24.0 || (text.style.font_size >= 18.66 && weight_at_least_bold(&text.style.font_style));
            let required = if large { 3.0 } else { 4.5 };
            if ratio < required {
                findings.push(Finding {
                    code: "contrast",
                    severity: Severity::High,
                    node: node.id.0,
                    name: node.name.clone(),
                    message: format!("contrast {ratio:.1}:1, needs {required:.1}:1 on {:?}", background_name),
                    fixable: false,
                    fix_name: None,
                });
            }
        }
    }
}

fn text_color(node: &Node, text: &figcraft_doc::TextData) -> Option<Color> {
    text.style.fills.as_ref().and_then(|p| first_color(p)).or_else(|| first_color(&node.fills))
}

fn first_color(paints: &[Paint]) -> Option<Color> {
    paints.iter().find_map(|paint| {
        if !paint.visible || paint.opacity <= 0.01 {
            return None;
        }
        match &paint.kind {
            PaintKind::Solid { color } => Some(*color),
            PaintKind::Gradient(gradient) => Some(gradient.sample(0.5)),
            _ => None,
        }
    })
}

/// The last painted layer before `index` that contains `point` and has a colour; the page's own
/// fill is the fallback. Image/pattern backgrounds are reported as unknown rather than guessed.
fn background_at(doc: &Document, order: &[NodeId], index: usize, point: (f64, f64)) -> Option<(NodeId, String, Color)> {
    for id in order[..index].iter().rev() {
        let Some(node) = doc.node(*id) else { continue };
        if node.is_page() || matches!(node.kind, NodeKind::Text(_)) || !node.visible || node.opacity < 0.5 || node.is_mask {
            continue;
        }
        if node.fills.is_empty() {
            continue;
        }
        let Some(bounds) = doc.world_bounds(*id) else { continue };
        if point.0 < bounds.x0 || point.0 > bounds.x1 || point.1 < bounds.y0 || point.1 > bounds.y1 {
            continue;
        }
        if node.fills.iter().any(|p| matches!(p.kind, PaintKind::Image(_) | PaintKind::Pattern(_))) {
            return None;
        }
        if let Some(color) = first_color(&node.fills)
            && color.a > 0.9
        {
            return Some((*id, node.name.clone(), color));
        }
    }
    let page = doc.ids().find(|id| doc.node(*id).is_some_and(Node::is_page))?;
    let page_node = doc.node(page)?;
    let color = first_color(&page_node.fills).unwrap_or(Color::DEFAULT_PAGE);
    Some((page, page_node.name.clone(), color))
}

fn weight_at_least_bold(style: &str) -> bool {
    let lower = style.to_ascii_lowercase();
    lower.contains("bold") || lower.contains("black") || lower.contains("heavy")
}

fn is_ancestor(doc: &Document, ancestor: NodeId, node: NodeId) -> bool {
    let mut current = doc.node(node).and_then(|n| n.parent);
    while let Some(id) = current {
        if id == ancestor {
            return true;
        }
        current = doc.node(id).and_then(|n| n.parent);
    }
    false
}

fn click_word(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    ["button", "cta", "link", "nav", "tab", "checkbox", "radio", "input"].into_iter().find(|word| lower.contains(word))
}

/// Four or more same-size filled cards in one frame: a composition that gives the eye nowhere to
/// land. Low priority: it is a taste rule, not a defect of rendering.
fn equal_cards(doc: &Document, parent: &Node, findings: &mut Vec<Finding>) {
    let children: Vec<&Node> = parent.children.iter().filter_map(|id| doc.node(*id)).collect();
    let mut groups: Vec<Vec<&Node>> = Vec::new();
    for child in &children {
        if !child.kind.is_frame_like()
            || !matches!(child.name.to_ascii_lowercase().as_str(), n if n.contains("card") || n.contains("tile") || n.contains("feature"))
        {
            continue;
        }
        let size = (child.width, child.height);
        if let Some(group) = groups.iter_mut().find(|g| (g[0].width - size.0).abs() < 2.0 && (g[0].height - size.1).abs() < 2.0) {
            group.push(child);
        } else {
            groups.push(vec![child]);
        }
    }
    for group in groups {
        if group.len() >= 4 {
            findings.push(Finding {
                code: "equal_cards",
                severity: Severity::Low,
                node: parent.id.0,
                name: parent.name.clone(),
                message: format!("{} same-size cards give the section no leading element", group.len()),
                fixable: false,
                fix_name: None,
            });
        }
    }
}

/// Siblings sharing a name (case-insensitive), flagging the later ones with a unique name.
fn duplicate_names(doc: &Document, ids: &[NodeId]) -> Vec<Finding> {
    let mut by_parent: BTreeMap<Option<NodeId>, Vec<&Node>> = BTreeMap::new();
    for id in ids {
        if let Some(node) = doc.node(*id) {
            by_parent.entry(node.parent).or_default().push(node);
        }
    }
    let mut findings = Vec::new();
    for siblings in by_parent.values_mut() {
        siblings.sort_by_key(|n| n.id.0);
        let mut taken: BTreeSet<String> = siblings.iter().map(|n| n.name.trim().to_ascii_lowercase()).collect();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for node in siblings {
            let key = node.name.trim().to_ascii_lowercase();
            if key.is_empty() || is_generic_name(&node.name) {
                continue;
            }
            if !seen.insert(key.clone()) {
                let mut n = 2;
                let fix_name = loop {
                    let candidate = format!("{} {n}", node.name.trim());
                    if !taken.contains(&candidate.to_ascii_lowercase()) {
                        break candidate;
                    }
                    n += 1;
                };
                taken.insert(fix_name.to_ascii_lowercase());
                findings.push(Finding {
                    code: "duplicate_name",
                    severity: Severity::Medium,
                    node: node.id.0,
                    name: node.name.clone(),
                    message: format!("another sibling is also named {:?}", node.name.trim()),
                    fixable: true,
                    fix_name: Some(fix_name),
                });
            }
        }
    }
    findings
}

/// A suggested name from the layer's own text, if there is any.
fn suggested_name(doc: &Document, node: &Node) -> Option<String> {
    let text = if let NodeKind::Text(text) = &node.kind { text.characters.trim().to_string() } else { first_text(doc, node)? };
    if text.is_empty() {
        return None;
    }
    let short: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(42).collect();
    let prefix = if node.kind.is_frame_like() {
        "Section"
    } else if matches!(node.kind, NodeKind::Group) {
        "Group"
    } else if matches!(node.kind, NodeKind::Component { .. }) {
        "Component"
    } else if matches!(node.kind, NodeKind::Instance { .. }) {
        "Instance"
    } else {
        return Some(short);
    };
    Some(format!("{prefix} / {short}"))
}

fn first_text(doc: &Document, node: &Node) -> Option<String> {
    for child in &node.children {
        let Some(child) = doc.node(*child) else { continue };
        if let NodeKind::Text(text) = &child.kind
            && !text.characters.trim().is_empty()
        {
            return Some(text.characters.trim().to_string());
        }
        if let Some(text) = first_text(doc, child) {
            return Some(text);
        }
    }
    None
}

/// `Frame 12`, `Rectangle 3`, …: the name the editor generates.
fn is_generic_name(name: &str) -> bool {
    let name = name.trim();
    if name.is_empty() {
        return true;
    }
    let Some((word, digits)) = name.rsplit_once(' ') else { return false };
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && matches!(
            word.to_ascii_lowercase().as_str(),
            "frame"
                | "rectangle"
                | "ellipse"
                | "polygon"
                | "star"
                | "line"
                | "arrow"
                | "vector"
                | "text"
                | "group"
                | "component"
                | "section"
                | "image"
                | "slice"
                | "board"
        )
}

/// The audited roots and everything below them, without duplicates.
fn collect(doc: &Document, roots: &[NodeId]) -> Vec<NodeId> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut stack: Vec<NodeId> = roots.to_vec();
    while let Some(id) = stack.pop() {
        if !doc.contains(id) || !seen.insert(id) {
            continue;
        }
        out.push(id);
        if let Some(node) = doc.node(id) {
            stack.extend(node.children.iter().rev().copied());
        }
    }
    out
}

fn paint_order(doc: &Document, roots: &[NodeId]) -> Vec<NodeId> {
    fn push(doc: &Document, id: NodeId, out: &mut Vec<NodeId>) {
        out.push(id);
        if let Some(node) = doc.node(id) {
            for child in &node.children {
                push(doc, *child, out);
            }
        }
    }
    let mut out = Vec::new();
    for root in roots {
        push(doc, *root, &mut out);
    }
    out
}

/// The repairs `design_fix` can apply without guessing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlannedFixes {
    pub delete: Vec<NodeId>,
    pub rename: Vec<(NodeId, String)>,
}

impl PlannedFixes {
    pub fn len(&self) -> usize {
        self.delete.len() + self.rename.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub fn plan_fixes(findings: &[Finding]) -> PlannedFixes {
    let mut plan = PlannedFixes::default();
    for finding in findings {
        if !finding.fixable {
            continue;
        }
        let id = NodeId(finding.node);
        match finding.code {
            "zero_size" | "empty_text" | "empty_group" => plan.delete.push(id),
            "duplicate_name" | "generic_name" => {
                if let Some(name) = &finding.fix_name {
                    plan.rename.push((id, name.clone()));
                }
            }
            _ => {}
        }
    }
    plan
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AuditError {
    #[error("no document is open")]
    NoDocument,
    #[error("unknown scope {0:?}; use selection, page or document")]
    BadScope(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use figcraft_engine::Session;
    use serde_json::json;

    fn session_with_problems() -> (Session, u64, u64, u64) {
        let mut s = Session::new();
        let zero = s.execute("node.create", &json!({"type": "rectangle", "width": 0, "height": 0, "name": "Empty"})).expect("zero");
        let zero_id = zero["id"].as_u64().expect("id");
        let text = s.execute("text.create", &json!({"text": "", "name": "Caption"})).expect("text");
        let text_id = text["id"].as_u64().expect("id");
        s.execute("node.create", &json!({"type": "rectangle", "width": 10, "height": 10, "name": "Card"})).expect("a");
        let b = s.execute("node.create", &json!({"type": "rectangle", "width": 10, "height": 10, "name": "Card"})).expect("b");
        (s, zero_id, text_id, b["id"].as_u64().expect("id"))
    }

    #[test]
    fn it_finds_zero_sizes_empty_text_and_duplicate_names() {
        let (s, zero, text, b) = session_with_problems();
        let report = audit(&s, Scope::Page).expect("audit");
        assert_eq!(report.count("zero_size"), 1);
        assert_eq!(report.count("empty_text"), 1);
        assert_eq!(report.count("duplicate_name"), 1);
        let duplicate = report.findings.iter().find(|f| f.code == "duplicate_name").expect("duplicate");
        assert_eq!(duplicate.node, b, "the later sibling is the one renamed");
        assert_eq!(duplicate.fix_name.as_deref(), Some("Card 2"));
        assert!(report.findings.iter().any(|f| f.node == zero));
        assert!(report.findings.iter().any(|f| f.node == text));
    }

    #[test]
    fn a_clean_layer_reports_nothing() {
        let mut s = Session::new();
        s.execute("node.create", &json!({"type": "rectangle", "width": 10, "height": 10, "name": "Card"})).expect("create");
        let report = audit(&s, Scope::Page).expect("audit");
        assert!(report.findings.is_empty(), "{:?}", report.findings);
    }

    #[test]
    fn an_off_frame_layer_is_reported() {
        let mut doc = figcraft_doc::Document::new("Audit");
        let page = doc.first_page().expect("page");
        let frame = doc.create(page, NodeKind::Frame, "Frame", 0.0, 0.0, 100.0, 100.0).expect("frame");
        doc.create(frame, NodeKind::Rectangle, "Lost", 500.0, 500.0, 10.0, 10.0).expect("child");
        let s = Session::with_document(doc);
        let report = audit(&s, Scope::Page).expect("audit");
        let off = report.findings.iter().find(|f| f.code == "off_frame").expect("off frame");
        assert_eq!(off.name, "Lost");
    }

    #[test]
    fn an_orphaned_instance_is_reported() {
        let mut s = Session::new();
        let source = s.execute("node.create", &json!({"type": "rectangle", "width": 40, "height": 20, "name": "Button"})).expect("source");
        let source_id = source["id"].as_u64().expect("id");
        s.execute("component.create", &json!({"ids": [source_id]})).expect("component");
        let doc = s.doc().unwrap();
        let component_id = doc.ids().find(|id| matches!(doc.node(*id).map(|n| &n.kind), Some(NodeKind::Component { .. }))).expect("a component");
        s.execute("instance.create", &json!({"component": component_id.0, "x": 200, "y": 200})).expect("instance");
        s.doc_mut().unwrap().remove(component_id).expect("remove main");
        let report = audit(&s, Scope::Page).expect("audit");
        assert_eq!(report.count("orphan_instance"), 1);
    }

    #[test]
    fn generic_names_are_fixable_from_text() {
        let mut s = Session::new();
        let text = s.execute("text.create", &json!({"text": "Objects that earn their place", "x": 0, "y": 0})).expect("text");
        let id = text["id"].as_u64().expect("id");
        s.execute("node.set", &json!({"ids": [id], "props": {"name": "Text 1"}})).expect("name");
        let report = audit(&s, Scope::Page).expect("audit");
        let finding = report.findings.iter().find(|f| f.code == "generic_name" && f.node == id).expect("generic");
        assert!(finding.fixable);
        assert!(finding.fix_name.as_deref().is_some_and(|n| n.contains("Objects that")));
        let plan = plan_fixes(&report.findings);
        assert!(plan.rename.iter().any(|(node, _)| *node == NodeId(id)));
    }

    #[test]
    fn text_overlap_clipping_and_contrast_are_reported() {
        let mut s = Session::new();
        let frame = s
            .execute(
                "node.create",
                &json!({"type": "frame", "x": 0, "y": 0, "width": 400, "height": 200, "name": "Hero", "props": {"fill": "#FFFFFF"}}),
            )
            .expect("frame");
        let frame_id = frame["id"].as_u64().expect("id");
        s.execute("node.create", &json!({"type": "text", "text": "Hello", "x": 20, "y": 20, "width": 100, "height": 30, "parent": frame_id, "name": "Headline", "props": {"fontSize": 20, "fill": "#FFFFFF"}})).expect("text");
        s.execute("node.create", &json!({"type": "text", "text": "Overlap", "x": 30, "y": 25, "width": 100, "height": 30, "parent": frame_id, "name": "Second", "props": {"fontSize": 20, "fill": "#111111"}})).expect("text");
        s.execute("node.create", &json!({"type": "text", "text": "A very long line of text that cannot fit in a tiny box", "x": 20, "y": 100, "width": 60, "height": 20, "parent": frame_id, "name": "Clipped", "props": {"fontSize": 20, "textAutoResize": "none", "fill": "#111111"}})).expect("text");
        let report = audit(&s, Scope::Page).expect("audit");
        assert!(report.count("text_overlap") >= 1, "{:?}", report.findings);
        assert!(report.count("text_clipped") >= 1, "{:?}", report.findings);
        assert!(report.count("contrast") >= 1, "{:?}", report.findings);
    }

    #[test]
    fn empty_groups_are_deleted_and_duplicates_renamed() {
        let (s, zero, text, b) = session_with_problems();
        let report = audit(&s, Scope::Page).expect("audit");
        let plan = plan_fixes(&report.findings);
        assert!(plan.delete.contains(&NodeId(zero)));
        assert!(plan.delete.contains(&NodeId(text)));
        assert!(plan.rename.iter().any(|(id, name)| *id == NodeId(b) && name == "Card 2"));
    }

    #[test]
    fn scope_parsing_is_explicit() {
        assert_eq!(Scope::parse(None), Ok(Scope::Page));
        assert_eq!(Scope::parse(Some("selection")), Ok(Scope::Selection));
        assert_eq!(Scope::parse(Some("document")), Ok(Scope::Document));
        assert!(matches!(Scope::parse(Some("nope")), Err(AuditError::BadScope(_))));
    }
}

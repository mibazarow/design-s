//! Document tools: inspection, node edits, the command registry and selection.

use serde_json::{Map, Value, json};

use figcraft_engine::inspect::{self, InspectOptions};
use figcraft_engine::{all_commands, find_command};

use crate::tools::ToolEnvelope;

use super::{SessionHost, id_of, ids_of, missing, normalize_props};

/// A command step's `props` get the same model-friendly normalisation as the typed tools.
fn normalize_command_props(params: &mut Value) {
    if let Some(Value::Object(props)) = params.get_mut("props") {
        normalize_props(props);
    }
}

impl SessionHost {
    pub(super) fn inspect_document(&mut self, args: &Value) -> ToolEnvelope {
        if let Some(find) = args.get("find") {
            if args.get("outline").and_then(Value::as_bool) == Some(true) {
                return ToolEnvelope::err("invalid_params", "`find` and `outline` are alternatives")
                    .with_hint("ask for one: find locates layers, outline maps the tree");
            }
            let Some(obj) = find.as_object() else {
                return ToolEnvelope::err("invalid_params", "`find` must be an object").with_hint("send {\"find\": {\"name\": \"hero\"}}");
            };
            let mut params = Map::new();
            for key in ["name", "text", "type", "component", "orphaned", "limit", "root"] {
                if let Some(value) = obj.get(key) {
                    params.insert(key.to_string(), value.clone());
                }
            }
            let envelope = self.run("node.find", &Value::Object(params));
            if !envelope.ok {
                return envelope;
            }
            let ids: Vec<_> = envelope.data.get("ids").and_then(Value::as_array).map(|a| a.iter().filter_map(id_of).collect()).unwrap_or_default();
            let total = envelope.data.get("total").and_then(Value::as_u64).unwrap_or(ids.len() as u64);
            let Ok(doc) = self.session.doc() else {
                return ToolEnvelope::err("no_document", "no document is open").with_hint("open a file first");
            };
            let matches: Vec<Value> = ids
                .iter()
                .take(20)
                .filter_map(|id| {
                    let node = doc.node(*id)?;
                    Some(json!({
                        "id": id.0,
                        "name": node.name,
                        "type": node.kind.type_name().to_ascii_lowercase(),
                        "parent": node.parent.map(|p| p.0),
                        "visible": node.visible,
                    }))
                })
                .collect();
            return ToolEnvelope::ok(json!({"total": total, "shown": matches.len(), "matches": matches}))
                .with_hint("get_node for properties; inspect_document {outline: true} shows the tree around them");
        }
        let depth = args.get("depth").and_then(Value::as_u64).unwrap_or(4).min(64) as usize;
        let all_pages = args.get("allPages").and_then(Value::as_bool).unwrap_or(false);
        let options = match InspectOptions::parse(args) {
            Ok(options) => options,
            Err(message) => return ToolEnvelope::err("invalid_params", message).with_hint("`fields` and `outline` are mutually exclusive"),
        };
        ToolEnvelope::ok(inspect::document_with_options(&self.session, depth, all_pages, &options))
    }

    pub(super) fn get_node(&mut self, args: &Value) -> ToolEnvelope {
        let Some(id) = args.get("id").and_then(id_of) else {
            return missing("id");
        };
        let depth = args.get("depth").and_then(Value::as_u64).unwrap_or(1).min(64) as usize;
        let options = match InspectOptions::parse(args) {
            Ok(options) => options,
            Err(message) => return ToolEnvelope::err("invalid_params", message),
        };
        let Ok(doc) = self.session.doc() else {
            return ToolEnvelope::err("no_document", "no document is open").with_hint("open a file first");
        };
        let value = inspect::node_json_with_options(doc, id, depth, &options);
        if value.is_null() {
            return ToolEnvelope::err("not_found", format!("no layer {id}"))
                .with_hint("re-read the tree with inspect_document; the layer may have been deleted or the id may belong to another page");
        }
        ToolEnvelope::ok(value)
    }

    pub(super) fn create_node(&mut self, args: &Value) -> ToolEnvelope {
        if args.get("type").and_then(Value::as_str).is_none() {
            return missing("type");
        }
        let mut map = Map::new();
        for key in
            ["type", "x", "y", "width", "height", "parent", "index", "name", "text", "characters", "path", "points", "closed", "props", "select"]
        {
            if let Some(value) = args.get(key).filter(|v| !v.is_null()) {
                map.insert(key.to_string(), value.clone());
            }
        }
        if let Some(Value::Object(props)) = map.get_mut("props") {
            normalize_props(props);
        }
        let envelope = self.run("node.create", &Value::Object(map));
        if !envelope.ok {
            return envelope;
        }
        let id = envelope.data.get("id").cloned();
        let node =
            id.as_ref().and_then(id_of).and_then(|id| self.session.doc().ok().map(|doc| inspect::node_json(doc, id, 0))).unwrap_or(Value::Null);
        let mut data = json!({"node": node});
        if let Some(warnings) = envelope.data.get("warnings") {
            data["warnings"] = warnings.clone();
        }
        ToolEnvelope::ok(data).with_hint("take a screenshot to check the result before reporting it")
    }

    pub(super) fn set_properties(&mut self, args: &Value) -> ToolEnvelope {
        let Some(Value::Object(props)) = args.get("props").filter(|p| p.as_object().is_some_and(|o| !o.is_empty())) else {
            return ToolEnvelope::err("invalid_params", "`props` must be a non-empty object").with_hint("send {\"props\": {\"name\": \"…\"}}");
        };
        let mut props = props.clone();
        normalize_props(&mut props);
        let mut request = json!({"props": props});
        if let Some(ids) = ids_of(args.get("ids")) {
            if ids.is_empty() {
                return ToolEnvelope::err("invalid_params", "`ids` is empty")
                    .with_hint("omit `ids` to use the selection, or name at least one layer");
            }
            request["ids"] = json!(ids);
        }
        let envelope = self.run("node.set", &request);
        if !envelope.ok {
            return envelope;
        }
        let ids = ids_of(args.get("ids")).unwrap_or_else(|| self.session.selection());
        let nodes: Vec<Value> = ids.iter().take(20).filter_map(|id| self.session.doc().ok().map(|doc| inspect::node_json(doc, *id, 0))).collect();
        let mut data = json!({"nodes": nodes});
        if let Some(warnings) = envelope.data.get("warnings") {
            data["warnings"] = warnings.clone();
        }
        ToolEnvelope::ok(data)
    }

    pub(super) fn delete_nodes(&mut self, args: &Value) -> ToolEnvelope {
        let Some(ids) = ids_of(args.get("ids")) else {
            return missing("ids");
        };
        if ids.is_empty() {
            return ToolEnvelope::err("invalid_params", "`ids` is empty")
                .with_hint("name the layers to delete; there is no confirmation, Undo covers it");
        }
        let select = self.run("select.set", &json!({"ids": ids}));
        if !select.ok {
            return select;
        }
        self.run("edit.delete", &json!({}))
    }

    pub(super) fn batch(&mut self, args: &Value) -> ToolEnvelope {
        let Some(Value::Array(commands)) = args.get("commands") else {
            return ToolEnvelope::err("invalid_params", "`commands` must be an array of {command, params}")
                .with_hint("send {\"commands\": [{\"command\": \"node.set\", \"params\": {…}}]}");
        };
        if commands.is_empty() {
            return ToolEnvelope::err("invalid_params", "`commands` is empty");
        }
        let mut steps = Vec::with_capacity(commands.len());
        for (index, step) in commands.iter().enumerate() {
            let Some(id) = step.get("command").and_then(Value::as_str) else {
                return ToolEnvelope::err("invalid_params", format!("step {index}: `command` must be a string"));
            };
            let mut params = match step.get("params") {
                None | Some(Value::Null) => json!({}),
                Some(value @ Value::Object(_)) => value.clone(),
                Some(_) => return ToolEnvelope::err("invalid_params", format!("step {index} ({id}): `params` must be an object")),
            };
            normalize_command_props(&mut params);
            let mut entry = json!({"command": id, "params": params});
            if let (Some(label), Some(object)) = (step.get("as"), entry.as_object_mut()) {
                object.insert("as".to_string(), label.clone());
            }
            steps.push(entry);
        }
        let label = args.get("label").and_then(Value::as_str).unwrap_or("Batch");
        let mut request = json!({"label": label, "commands": steps});
        if let Some(mode) = args.get("onError") {
            request["onError"] = mode.clone();
        }
        self.run("command.batch", &request)
    }

    pub(super) fn run_command(&mut self, args: &Value) -> ToolEnvelope {
        let Some(id) = args.get("id").and_then(Value::as_str) else {
            return missing("id");
        };
        let mut params = args.get("params").cloned().filter(|p| p.is_object()).unwrap_or_else(|| json!({}));
        normalize_command_props(&mut params);
        self.run(id, &params)
    }

    pub(super) fn describe_command(&mut self, args: &Value) -> ToolEnvelope {
        let Some(id) = args.get("id").and_then(Value::as_str) else {
            return missing("id");
        };
        let Some(spec) = find_command(id) else {
            return ToolEnvelope::err("unknown_command", format!("no command {id}"))
                .with_hint("list_commands lists the catalog, optionally filtered by a word");
        };
        ToolEnvelope::ok(json!({
            "id": spec.id,
            "label": spec.label,
            "menu": spec.menu(),
            "shortcut": spec.shortcut(),
            "undoable": spec.history,
            "params": spec.params,
        }))
    }

    /// Ranked search over the engine command catalog: the compact catalog the prompt points to
    /// (R36). Every registered command is reachable through it; a test walks the whole catalog.
    pub(super) fn command_search(&mut self, args: &Value) -> ToolEnvelope {
        let Some(query) = args.get("query").and_then(Value::as_str).map(str::trim).filter(|q| !q.is_empty()) else {
            return missing("query").with_hint("send {\"query\": \"frame\"} or similar words; describe_command gives parameters");
        };
        let limit = args.get("limit").and_then(Value::as_u64).map_or(30, |n| n.clamp(1, 100) as usize);
        let needle = query.to_lowercase();
        let terms: Vec<&str> = needle.split_whitespace().filter(|t| !t.is_empty()).collect();
        let mut scored: Vec<(u32, &figcraft_engine::CommandSpec)> = all_commands()
            .iter()
            .filter_map(|spec| {
                let haystack = format!("{} {} {}", spec.id, spec.label, spec.params).to_lowercase();
                if !terms.iter().all(|term| haystack.contains(term)) {
                    return None;
                }
                let id = spec.id.to_lowercase();
                let label = spec.label.to_lowercase();
                let mut score = 0u32;
                if id == needle {
                    score += 100;
                } else if id.starts_with(&needle) {
                    score += 50;
                } else if id.contains(&needle) {
                    score += 30;
                }
                for term in &terms {
                    if id.contains(term) {
                        score += 10;
                    }
                    if label.contains(term) {
                        score += 5;
                    }
                    if spec.params.to_lowercase().contains(term) {
                        score += 1;
                    }
                }
                Some((score, spec))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(b.1.id)));
        let total = scored.len();
        let commands: Vec<Value> = scored
            .iter()
            .take(limit)
            .map(|(_, spec)| {
                json!({
                    "id": spec.id,
                    "group": spec.id.split('.').next().unwrap_or("other"),
                    "label": spec.label,
                    "undoable": spec.history,
                })
            })
            .collect();
        if commands.is_empty() {
            return ToolEnvelope::ok(json!({"total": 0, "shown": 0, "commands": []}))
                .with_hint(format!("no command matches `{query}`; try a shorter word or a group name"));
        }
        ToolEnvelope::ok(json!({"total": total, "shown": commands.len(), "commands": commands}))
            .with_hint("describe_command gives the parameters of one id; run_command runs any id")
    }

    pub(super) fn list_commands(&mut self, args: &Value) -> ToolEnvelope {
        let filter = args.get("filter").and_then(Value::as_str).unwrap_or("").to_lowercase();
        let list: Vec<Value> = all_commands()
            .iter()
            .filter(|spec| {
                filter.is_empty()
                    || spec.id.to_lowercase().contains(&filter)
                    || spec.label.to_lowercase().contains(&filter)
                    || spec.params.to_lowercase().contains(&filter)
            })
            .map(|spec| json!({"id": spec.id, "label": spec.label, "menu": spec.menu(), "undoable": spec.history}))
            .collect();
        if list.is_empty() {
            return ToolEnvelope::ok(json!([])).with_hint(format!("no command matches `{filter}`; try a shorter word"));
        }
        ToolEnvelope::ok(json!(list))
    }

    pub(super) fn select(&mut self, args: &Value) -> ToolEnvelope {
        let Some(ids) = ids_of(args.get("ids")) else {
            return missing("ids");
        };
        let result = if ids.is_empty() { self.run("select.none", &json!({})) } else { self.run("select.set", &json!({"ids": ids})) };
        if !result.ok {
            return result;
        }
        ToolEnvelope::ok(json!({"selection": self.session.selection()}))
    }
}

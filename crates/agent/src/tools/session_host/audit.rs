//! The design audit and its safe fixes.

use serde_json::{Value, json};

use crate::audit::Scope;
use crate::tools::ToolEnvelope;

use super::SessionHost;

impl SessionHost {
    pub(super) fn design_audit(&mut self, args: &Value) -> ToolEnvelope {
        let scope = match Scope::parse(args.get("scope").and_then(Value::as_str)) {
            Ok(scope) => scope,
            Err(error) => return ToolEnvelope::err("invalid_params", error.to_string()).with_hint("scope is selection, page or document"),
        };
        match crate::audit::audit(&self.session, scope) {
            Ok(report) => {
                let findings = serde_json::to_value(&report.findings).unwrap_or(Value::Null);
                let hint = if report.findings.is_empty() {
                    "no problems in this scope"
                } else if report.has_p0() {
                    "readability findings are P0: fix overlap, clipping and contrast before polishing; design_fix handles names, empty layers, empty groups and duplicates only"
                } else {
                    "design_fix repairs zero-size layers, empty text, empty groups, generic names and duplicate names; overlap, clipping, contrast and grouping are for a decision, not a guess"
                };
                ToolEnvelope::ok(json!({"scope": scope.as_str(), "counts": report.counts(), "findings": findings})).with_hint(hint)
            }
            Err(error) => ToolEnvelope::err("audit_failed", error.to_string()),
        }
    }

    pub(super) fn design_fix(&mut self, args: &Value) -> ToolEnvelope {
        let scope = match Scope::parse(args.get("scope").and_then(Value::as_str)) {
            Ok(scope) => scope,
            Err(error) => return ToolEnvelope::err("invalid_params", error.to_string()).with_hint("scope is selection, page or document"),
        };
        let report = match crate::audit::audit(&self.session, scope) {
            Ok(report) => report,
            Err(error) => return ToolEnvelope::err("audit_failed", error.to_string()),
        };
        let codes: Option<Vec<String>> =
            args.get("codes").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect());
        let chosen: Vec<crate::audit::Finding> =
            report.findings.iter().filter(|f| codes.as_ref().is_none_or(|codes| codes.iter().any(|c| c == f.code))).cloned().collect();
        let plan = crate::audit::plan_fixes(&chosen);
        if plan.is_empty() {
            return ToolEnvelope::ok(json!({"fixed": 0, "deleted": 0, "renamed": 0}))
                .with_hint("nothing in that scope has a safe automatic fix; report the findings to the user instead");
        }
        let mut commands = Vec::new();
        if !plan.delete.is_empty() {
            let ids: Vec<u64> = plan.delete.iter().map(|id| id.0).collect();
            commands.push(json!({"command": "select.set", "params": {"ids": ids}}));
            commands.push(json!({"command": "edit.delete", "params": {}}));
        }
        for (id, name) in &plan.rename {
            commands.push(json!({"command": "node.set", "params": {"ids": [id.0], "props": {"name": name}}}));
        }
        let batch = self.run("command.batch", &json!({"label": "Design fixes", "commands": commands}));
        if !batch.ok {
            return batch;
        }
        ToolEnvelope::ok(json!({"fixed": plan.len(), "deleted": plan.delete.len(), "renamed": plan.rename.len()}))
            .with_hint("one undo step; run design_audit again to see what is left")
    }
}

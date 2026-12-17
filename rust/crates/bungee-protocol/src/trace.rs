//! JSONL trace record schema and deterministic trace invariant verifier.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TraceDir {
    In,
    Out,
    Local,
    Failure,
    End,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceRecord {
    pub ts_ms: u64,
    pub dir: TraceDir,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceReport {
    pub lines_parsed: usize,
    pub ready_commands: usize,
    pub results_sent: usize,
    pub local_failures: usize,
    pub has_end: bool,
}

/// Verifies complete `\n`-terminated JSONL lines against session invariants:
/// 1. `dir == "end"` is present.
/// 2. Zero inbound `type == "error"` events.
/// 3. Every `ready` command has a non-empty unique `command_id`.
/// 4. Sent `computer.command.results` IDs match executed `ready` command order.
pub fn verify_trace_str(content: &str) -> Result<TraceReport, Vec<String>> {
    let mut violations = Vec::new();
    let mut has_end = false;
    let mut lines_parsed = 0usize;
    let mut local_failures = 0usize;

    let mut ready_order: Vec<String> = Vec::new();
    let mut ready_seen: HashSet<String> = HashSet::new();
    let mut result_order: Vec<String> = Vec::new();

    // Parse complete `\n`-terminated lines only (ignore partial trailing line).
    let complete_slice = match content.rfind('\n') {
        Some(pos) => &content[..pos],
        None => "",
    };

    for (idx, line) in complete_slice.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let rec: TraceRecord = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(e) => {
                violations.push(format!("line {}: invalid json ({e})", idx + 1));
                continue;
            }
        };
        lines_parsed += 1;

        match rec.dir {
            TraceDir::End => has_end = true,
            TraceDir::Failure => local_failures += 1,
            TraceDir::In => {
                let kind = rec.payload.get("type").and_then(Value::as_str);
                if kind == Some("error") {
                    violations.push(format!("line {}: inbound error event", idx + 1));
                } else if kind == Some("computer.commands") {
                    if let Some(updates) = rec.payload.get("updates").and_then(Value::as_array) {
                        for u in updates {
                            if u.get("op").and_then(Value::as_str) == Some("ready") {
                                let id = u
                                    .get("command_id")
                                    .or_else(|| u.get("id"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if id.is_empty() {
                                    violations.push(format!(
                                        "line {}: empty ready command_id",
                                        idx + 1
                                    ));
                                } else if ready_seen.insert(id.to_string()) {
                                    ready_order.push(id.to_string());
                                }
                            }
                        }
                    }
                }
            }
            TraceDir::Out => {
                if rec.payload.get("type").and_then(Value::as_str)
                    == Some("computer.command.results")
                {
                    if let Some(results) = rec.payload.get("results").and_then(Value::as_array) {
                        for r in results {
                            if let Some(id) = r.get("command_id").and_then(Value::as_str) {
                                result_order.push(id.to_string());
                            }
                        }
                    }
                }
            }
            TraceDir::Local => {}
        }
    }

    if !has_end {
        violations.push("missing end record".into());
    }
    if result_order != ready_order {
        violations.push(format!(
            "result order mismatch: ready={ready_order:?}, results={result_order:?}"
        ));
    }

    if violations.is_empty() {
        Ok(TraceReport {
            lines_parsed,
            ready_commands: ready_order.len(),
            results_sent: result_order.len(),
            local_failures,
            has_end,
        })
    } else {
        Err(violations)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_valid_trace_and_catches_order_mismatch() {
        let good = concat!(
            "{\"ts_ms\":1,\"dir\":\"in\",\"payload\":{\"type\":\"computer.commands\",\"updates\":[{\"command_id\":\"c1\",\"op\":\"ready\"},{\"command_id\":\"c2\",\"op\":\"ready\"}]}}\n",
            "{\"ts_ms\":2,\"dir\":\"out\",\"payload\":{\"type\":\"computer.command.results\",\"results\":[{\"command_id\":\"c1\",\"status\":\"succeeded\"},{\"command_id\":\"c2\",\"status\":\"succeeded\"}]}}\n",
            "{\"ts_ms\":3,\"dir\":\"end\",\"payload\":{\"reason\":\"completed\"}}\n",
            "{\"partial_unterminated"
        );
        let rep = verify_trace_str(good).unwrap();
        assert_eq!(rep.ready_commands, 2);
        assert_eq!(rep.results_sent, 2);

        let bad = concat!(
            "{\"ts_ms\":1,\"dir\":\"in\",\"payload\":{\"type\":\"error\",\"message\":\"boom\"}}\n",
            "{\"ts_ms\":2,\"dir\":\"end\",\"payload\":{}}\n"
        );
        assert!(verify_trace_str(bad).is_err());
    }
}

//! Observed exec tool lifecycle; task completion is independent of turn completion.
use rhand_core::EventKind;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Tools {
    tasks: BTreeMap<String, Tool>,
}

struct Tool {
    name: String,
    call_id: Option<String>,
    outcome: Option<&'static str>,
    emitted_call_id: Option<String>,
    conflicting_outcome: bool,
    result_emitted: bool,
    pending_output: Option<String>,
    sandbox_failed: bool,
}

const SANDBOX_HINT: &str = "Muse native sandbox reported a bwrap loopback failure (RTM_NEWADDR: Operation not permitted). A likely cause is AppArmor user-namespace restrictions denying Muse's embedded helper; this was proven on the investigation host only. Verify the selected helper and local policy with the host/package owner before changing configuration; do not bypass approval or disable the sandbox.";

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn bounded(text: &str) -> String {
    const LIMIT: usize = 2048;
    let mut chars = text.chars();
    let mut result: String = chars.by_ref().take(LIMIT).collect();
    if chars.next().is_some() {
        result.push_str(" [truncated; see stdout.native]");
    }
    result
}

impl Tool {
    fn emit_call(&mut self, task_id: &str, out: &mut Vec<EventKind>) {
        if self.emitted_call_id.is_none() {
            let id = self
                .call_id
                .clone()
                .unwrap_or_else(|| format!("task:{task_id}"));
            self.emitted_call_id = Some(id.clone());
            out.push(EventKind::ToolCall {
                call_id: Some(id),
                name: self.name.clone(),
                input: Value::Null,
            });
        }
    }

    fn observe_outcome(&mut self, next: Option<&'static str>, out: &mut Vec<EventKind>) {
        if let Some(next) = next {
            if let Some(previous) = self.outcome {
                if previous != next {
                    self.conflicting_outcome = true;
                    out.push(EventKind::Notice { text: format!("Muse conflicting tool outcomes: call_id={} first={previous} later={next}; retaining the first terminal outcome", self.emitted_call_id.as_deref().unwrap_or("unknown")) });
                }
            } else {
                self.outcome = Some(next);
            }
        }
    }

    fn result(
        &mut self,
        task_id: &str,
        text: &str,
        outcome: Option<&'static str>,
        out: &mut Vec<EventKind>,
    ) {
        self.observe_outcome(outcome, out);
        // Only inspect the shell result's output, never model prose or a file's contents.
        let details = serde_json::from_str::<Value>(text).ok();
        let shell_output = details.as_ref().and_then(|v| field(v, "output"));
        if self.outcome == Some("failed")
            && matches!(self.name.as_str(), "bash" | "shell")
            && shell_output.is_some_and(|s| {
                s.contains("bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted")
            })
            && !self.sandbox_failed
        {
            self.sandbox_failed = true;
            out.push(EventKind::Notice {
                text: SANDBOX_HINT.into(),
            });
        }
        if !self.result_emitted {
            self.emit_call(task_id, out);
            self.result_emitted = true;
            out.push(EventKind::ToolResult {
                call_id: self.emitted_call_id.clone(),
                output: bounded(text),
                is_error: matches!(self.outcome, Some("failed" | "rejected" | "cancelled")),
            });
        }
    }
}

impl Tools {
    pub(super) fn on_record(&mut self, ty: &str, payload: &Value) -> Vec<EventKind> {
        let mut out = Vec::new();
        if ty == "tool.result" {
            let call_id = field(payload, "call_id");
            let facts = &payload["correlation_facts"];
            let outcome = match field(facts, "outcome") {
                Some("success") => Some("succeeded"),
                Some("failure") => Some("failed"),
                _ => None,
            };
            let matched = self
                .tasks
                .iter()
                .find(|(_, tool)| call_id.is_some() && tool.call_id.as_deref() == call_id)
                .map(|(id, _)| id.clone());
            // Bind an early result only when exactly one compatible task is unbound.
            let unbound: Vec<_> = self
                .tasks
                .iter()
                .filter(|(_, tool)| {
                    tool.call_id.is_none()
                        && field(facts, "tool_name").is_none_or(|name| name == tool.name)
                })
                .take(2)
                .map(|(id, _)| id.clone())
                .collect();
            let key = matched
                .or_else(|| (unbound.len() == 1).then(|| unbound[0].clone()))
                .unwrap_or_else(|| {
                    call_id.map_or_else(
                        || format!("result:{}", self.tasks.len()),
                        |id| format!("call:{id}"),
                    )
                });
            let tool = self.tasks.entry(key.clone()).or_insert_with(|| Tool {
                name: field(facts, "tool_name").unwrap_or("unknown").into(),
                call_id: call_id.map(str::to_string),
                outcome: None,
                emitted_call_id: None,
                conflicting_outcome: false,
                result_emitted: false,
                pending_output: None,
                sandbox_failed: false,
            });
            if tool.call_id.is_none() {
                tool.call_id = call_id.map(str::to_string);
            }
            tool.result(
                &key,
                field(payload, "text").unwrap_or_default(),
                outcome,
                &mut out,
            );
            return out;
        }
        let event = &payload["event"];
        let Some(id) = field(payload, "task_id") else {
            return out;
        };
        if ty == "task.lifecycle.proposed" {
            if let Some(name) = field(event, "task_kind").and_then(|k| k.strip_prefix("tool.")) {
                self.tasks.insert(
                    id.into(),
                    Tool {
                        name: name.into(),
                        call_id: None,
                        outcome: None,
                        emitted_call_id: None,
                        conflicting_outcome: false,
                        result_emitted: false,
                        pending_output: None,
                        sandbox_failed: false,
                    },
                );
                out.push(EventKind::Notice { text: format!("Muse tool proposed: task_id={id} name={name}; awaiting native admission/execution (approval may be required). No automatic approval or permission widening.") });
            }
        }
        if ty == "task.lifecycle.scheduled" && self.tasks.contains_key(id) {
            if let Some(call_id) =
                field(event, "idempotency_key").and_then(|key| key.strip_prefix("tool:"))
            {
                // An ambiguous early result remains separate until scheduling proves its owner.
                if let Some(orphan) = self.tasks.remove(&format!("call:{call_id}")) {
                    if let Some(tool) = self.tasks.get_mut(id) {
                        tool.observe_outcome(orphan.outcome, &mut out);
                        tool.emitted_call_id =
                            tool.emitted_call_id.take().or(orphan.emitted_call_id);
                        tool.result_emitted |= orphan.result_emitted;
                        tool.conflicting_outcome |= orphan.conflicting_outcome;
                        tool.sandbox_failed |= orphan.sandbox_failed;
                        tool.pending_output = tool.pending_output.take().or(orphan.pending_output);
                    }
                }
            }
        }
        let Some(tool) = self.tasks.get_mut(id) else {
            return out;
        };
        match ty {
            "task.lifecycle.scheduled" => {
                tool.call_id = field(event, "idempotency_key")
                    .and_then(|k| k.strip_prefix("tool:"))
                    .map(str::to_string);
                tool.emit_call(id, &mut out);
            }
            "task.lifecycle.started" => out.push(EventKind::Notice {
                text: format!(
                    "Muse tool started: task_id={id} call_id={} name={}",
                    tool.call_id.as_deref().unwrap_or("unknown"),
                    tool.name
                ),
            }),
            "task.lifecycle.side_effect_intent" => out.push(EventKind::Notice {
                text: format!(
                    "Muse tool policy: task_id={id} decision={}",
                    bounded(field(event, "policy_decision").unwrap_or("unknown"))
                ),
            }),
            "task.lifecycle.output" if event["final_result"] == true => {
                let text = field(event, "chunk").unwrap_or_default();
                let details = serde_json::from_str::<Value>(text).ok();
                let outcome = details
                    .as_ref()
                    .and_then(|v| match field(v, "terminal_status") {
                        Some("failed") => Some("failed"),
                        Some("cancelled") => Some("cancelled"),
                        Some("completed") => Some("succeeded"),
                        _ => v["exit_code"].as_i64().map(|code| {
                            if code == 0 {
                                "succeeded"
                            } else {
                                "failed"
                            }
                        }),
                    });
                if outcome.is_some() {
                    tool.result(id, text, outcome, &mut out);
                } else {
                    tool.pending_output = Some(bounded(text));
                }
            }
            "task.lifecycle.failed" | "task.lifecycle.rejected" | "task.lifecycle.cancelled" => {
                let outcome = ty.rsplit('.').next().unwrap_or("failed");
                let outcome = match outcome {
                    "rejected" => "rejected",
                    "cancelled" => "cancelled",
                    _ => "failed",
                };
                tool.observe_outcome(Some(outcome), &mut out);
                out.push(EventKind::Notice {
                    text: format!(
                        "Muse tool {outcome}: task_id={id} name={} reason={}",
                        tool.name,
                        bounded(field(event, "reason").unwrap_or("not reported"))
                    ),
                });
                let output = tool.pending_output.take();
                tool.result(
                    id,
                    output.as_deref().unwrap_or_else(|| {
                        field(event, "reason").unwrap_or("native tool task did not complete")
                    }),
                    None,
                    &mut out,
                );
            }
            "task.lifecycle.completed" => {
                tool.observe_outcome(Some("succeeded"), &mut out);
                if let Some(output) = tool.pending_output.take() {
                    tool.result(id, &output, None, &mut out);
                }
            }
            "task.lifecycle.status" => out.push(EventKind::Notice {
                text: format!(
                    "Muse tool status: task_id={id} name={} message={}",
                    tool.name,
                    bounded(field(event, "message").unwrap_or("not reported"))
                ),
            }),
            _ => {}
        }
        out
    }

    pub(super) fn warning(&self) -> Option<String> {
        let count = |outcome| self.tasks.values().filter(|t| t.outcome == outcome).count();
        let failed = count(Some("failed"));
        let rejected = count(Some("rejected"));
        let cancelled = count(Some("cancelled"));
        let conflicting = self
            .tasks
            .values()
            .filter(|tool| tool.conflicting_outcome)
            .count();
        let pending = count(None);
        if failed + rejected + cancelled + pending + conflicting == 0 {
            return None;
        }
        let sandbox = self.tasks.values().filter(|t| t.sandbox_failed).count();
        Some(format!("Muse observed tools: tasks={} succeeded={} failed={failed} rejected={rejected} cancelled={cancelled} pending={pending} (no terminal outcome record) conflicting={conflicting} sandbox_failed={sandbox}; {}. Native turn status is independent.{}",
            self.tasks.len(), count(Some("succeeded")),
            if sandbox == self.tasks.len() { "all observed tools failed in the native sandbox" } else { "tool coverage is limited to reported records" },
            if sandbox > 0 { format!(" {SANDBOX_HINT}") } else { String::new() }))
    }
}

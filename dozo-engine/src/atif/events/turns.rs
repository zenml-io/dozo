//! Fold one linear history in ATIF R2..R10 precedence order. A result can
//! arrive after the next turn, so the action and response maps outlive it.

use std::collections::HashMap;

use atif_json::{Value, json};

use super::merge::{fields, list, parts};
use super::{Result, array, extreme, invalid, string};

#[derive(Default)]
pub(super) struct Turns {
    pub steps: Vec<Value>,
    responses: HashMap<String, usize>,
    actions: HashMap<String, (usize, usize)>,
    // None = IDLE. A closed turn with an observed result is distinct from
    // GENERATING even if the producer never sent a stop_reason.
    current: Option<usize>,
    observed: bool,
    last_agent: Option<usize>,
}

fn action_patch(action: &mut Value, incoming: &Value, event: &Value, update: bool) -> Result<()> {
    let mut patch = incoming.clone();
    let map = patch
        .as_object_mut()
        .ok_or_else(|| invalid("invalid action event"))?;
    let output = map.remove("output");
    let end = map.remove("end_time");
    map.remove("event_ids");
    let errored = action["errored"] == true || !incoming["error"].is_null();
    fields(action, &patch)?;
    list(action, "event_ids")?.push(event["event_id"].clone());
    if let Some(output) = output.as_ref().filter(|v| !v.is_null()) {
        parts(list(action, "output")?, output)?;
    }
    if errored {
        action["errored"] = json!(true);
    }
    if let Some(end) = end.as_ref().filter(|v| !v.is_null()) {
        extreme(&mut action["end_time"], end, true)?;
    } else if update && output.is_some_and(|v| !v.is_null()) {
        extreme(&mut action["end_time"], &event["timestamp"], true)?;
    }
    Ok(())
}

fn bounds(step: &mut Value, end: &Value) -> Result<()> {
    if !end.is_null() {
        extreme(&mut step["end_time"], end, true)?;
    }
    Ok(())
}

fn timing_only(step: &Value) -> bool {
    step.as_object().is_some_and(|m| {
        (m.contains_key("metrics") || m.contains_key("stop_reason"))
            && m.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "source" | "metrics" | "stop_reason" | "start_time" | "end_time"
                )
            })
    })
}

impl Turns {
    pub fn fold(events: &[&Value]) -> Result<Vec<Value>> {
        let mut turns = Self::default();
        for event in events {
            turns.accept(event)?;
        }
        let mut steps = turns.steps;
        let mut event_steps = HashMap::new();
        for (i, step) in steps.iter_mut().enumerate() {
            step["step_id"] = json!(i + 1);
            // A standalone declaration can follow its invocation marker in
            // the next chunk. The checkpoint retains the event unchanged, so
            // replay restores the marker in place once its action exists.
            if let Some(content) = step.get_mut("content").and_then(Value::as_array_mut) {
                content.retain(|part| {
                    part["action_id"]
                        .as_str()
                        .is_none_or(|id| turns.actions.contains_key(id))
                });
            }
            for id in ids(step) {
                event_steps.insert(id.to_owned(), i + 1);
            }
        }
        for step in &mut steps {
            if let Some(c) = step.get_mut("compaction") {
                for edge in ["start", "end"] {
                    if let Some(id) = c[format!("event_id_{edge}")].as_str() {
                        let at = event_steps.get(id).copied().unwrap_or(1);
                        c[format!("step_id_{edge}")] = json!(at);
                    }
                }
            }
        }
        Ok(steps)
    }

    fn accept(&mut self, event: &Value) -> Result<()> {
        let standalone = !event["action"].is_null();
        let data = &event["step"];
        if standalone {
            let action = &event["action"];
            let id = string(&action["action_id"])?;
            if let Some(&(i, j)) = self.actions.get(id) {
                // R2. Result events belong to the action, not Step.event_ids.
                let step = &mut self.steps[i];
                let existing = &mut step["actions"][j];
                action_patch(existing, action, event, true)?;
                let end = existing["end_time"].clone();
                bounds(step, &end)?;
                if self.current == Some(i) {
                    self.observed = true;
                }
                return Ok(());
            }
        }
        let source = if standalone {
            "agent"
        } else {
            string(&data["source"])?
        };
        let response = event["response_id"].as_str();
        let i = if matches!(source, "system" | "user") {
            // R3/R4. A summary following a system compaction boundary is
            // the rest of that compaction, rather than a second step.
            self.current = None;
            let summary = &data["compaction"];
            if source == "system"
                && summary["summary"].is_string()
                && summary.as_object().is_some_and(|m| m.len() == 1)
                && self.steps.last().is_some_and(|s| {
                    s["source"] == "system"
                        && s["compaction"].is_object()
                        && s["compaction"]["summary"].is_null()
                })
            {
                self.steps.len() - 1
            } else {
                self.open(source)
            }
        } else if source != "agent" {
            return Err(invalid("invalid step source"));
        } else if let Some(&known) = response.and_then(|id| self.responses.get(id)) {
            known // R5, including late slices of earlier turns
        } else if !standalone && timing_only(data) {
            let Some(recent) = self.last_agent else {
                return Ok(());
            };
            recent // R9
        } else if let Some(current) = self.current
            && !self.observed
            && response.is_none()
            && self.steps[current]["stop_reason"].is_null()
        {
            current // R7
        } else {
            // R6/R8/R10
            let opened = self.open("agent");
            self.current = Some(opened);
            self.last_agent = Some(opened);
            self.observed = false;
            opened
        };
        if let Some(id) = response
            && source == "agent"
        {
            self.responses.insert(id.to_owned(), i);
        }
        let step = &mut self.steps[i];
        list(step, "event_ids")?.push(event["event_id"].clone());
        let timestamp = &event["timestamp"];
        let start = if data["start_time"].is_null() {
            timestamp
        } else {
            &data["start_time"]
        };
        let end = if data["end_time"].is_null() {
            timestamp
        } else {
            &data["end_time"]
        };
        extreme(&mut step["start_time"], start, false)?;
        extreme(&mut step["end_time"], end, true)?;
        if standalone {
            let id = &event["action"]["action_id"];
            let content = list(step, "content")?;
            if !content.iter().any(|p| p["action_id"] == *id) {
                content.push(json!({"type": "action", "action_id": id}));
            }
            return self.declare(i, &event["action"], event);
        }
        let mut patch = data.clone();
        let map = patch
            .as_object_mut()
            .ok_or_else(|| invalid("expected step patch"))?;
        for key in [
            "actions",
            "content",
            "citations",
            "start_time",
            "end_time",
            "event_ids",
            "step_id",
        ] {
            map.remove(key);
        }
        fields(step, &patch)?;
        if !data["content"].is_null() {
            parts(list(step, "content")?, &data["content"])?;
        }
        if !data["citations"].is_null() {
            list(step, "citations")?.extend_from_slice(array(&data["citations"])?);
        }
        if step["metrics"].is_object()
            && step["metrics"]["response_id"].is_null()
            && let Some(id) = response
        {
            step["metrics"]["response_id"] = json!(id);
        }
        for action in array(&data["actions"])? {
            self.declare(i, action, event)?;
        }
        Ok(())
    }

    fn open(&mut self, source: &str) -> usize {
        self.steps.push(json!({"source": source}));
        self.steps.len() - 1
    }

    fn declare(&mut self, i: usize, incoming: &Value, event: &Value) -> Result<()> {
        let id = string(&incoming["action_id"])?;
        let step = &mut self.steps[i];
        let actions = list(step, "actions")?;
        let (j, update) = if let Some(&(owner, j)) = self.actions.get(id) {
            if owner != i {
                return Err(invalid("action_id declared in two steps"));
            }
            (j, true)
        } else {
            let j = actions.len();
            self.actions.insert(id.to_owned(), (i, j));
            actions.push(json!({}));
            (j, false)
        };
        action_patch(&mut actions[j], incoming, event, update)?;
        if actions[j]["name"].is_null() {
            return Err(invalid("an action update needs a declaration or name"));
        }
        let end = actions[j]["end_time"].clone();
        bounds(step, &end)
    }
}

/// A step's own events plus updates on its actions. Action declarations
/// can appear in both sets.
pub(super) fn ids(step: &Value) -> impl Iterator<Item = &str> {
    fn events(item: &Value) -> impl Iterator<Item = &str> {
        item["event_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
    }
    events(step).chain(
        step["actions"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(events),
    )
}

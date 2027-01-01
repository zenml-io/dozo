//! Project validated ATIF records to ordinary Dozo spans. Keep original
//! payloads separate from normalized names, times and counters. In particular
//! zero/fallback values in the projection never become ATIF fields on export.

use std::collections::{HashMap, HashSet};

use atif_json::{Value, json};
use serde::Serialize;

use super::validate::{Layout, Trajectory, array, ms, number, string};
use super::{
    Batch, Positioned, Wire, action_span_id, events::step_anchor, harbor, invalid, trace_id,
};
use crate::{DozoError, Result, Span, SpanId, ThreadId, TraceId};

/// Split the optional preview by scope. A filtered export and a surviving
/// sibling after erasure must not contain another trajectory's preview.
pub(super) fn previews(
    header: &mut Value,
    kind: &str,
    key: &str,
) -> Result<HashMap<String, Positioned>> {
    let mut map = HashMap::new();
    if let Some(items) = header
        .get_mut("meta")
        .and_then(|m| m.get_mut("manifest"))
        .and_then(|m| m.get_mut(kind))
    {
        let items = items
            .as_array_mut()
            .ok_or_else(|| invalid("invalid manifest preview"))?;
        for (index, item) in items.drain(..).enumerate() {
            let id = string(&item[key])?.to_owned();
            if map.insert(id, (index, item)).is_some() {
                return Err(invalid("duplicate manifest preview"));
            }
        }
    }
    Ok(map)
}

pub(super) fn document(out: &mut Batch, rows: &[Value], layout: Layout<'_>) -> Result<()> {
    let mut hasher = blake3::Hasher::new();
    atif_json::to_writer(&mut hasher, rows).map_err(json_error)?;
    let document = hasher.finalize().to_hex().to_string();
    let mut header = rows[0].clone();
    let mut trajectories = previews(&mut header, "trajectories", "trajectory_id")?;
    let sessions = previews(&mut header, "sessions", "session_id")?;
    let created = ms(&header["meta"]["create_time"])?.unwrap_or(out.arrival_time_ms);

    for t in &layout.trajectories {
        let mut records = vec![(0, header.clone())];
        let mut preview = Vec::new();
        let mut add = |line: &usize| records.push((*line, rows[*line].clone()));
        layout.document_ext.iter().for_each(&mut add);
        if let Some(sid) = t.session {
            layout.sessions.get(sid).into_iter().for_each(&mut add);
            layout
                .session_ext
                .get(sid)
                .into_iter()
                .flatten()
                .for_each(&mut add);
            preview.extend(sessions.get(sid).cloned());
        }
        add(&t.line);
        layout
            .trajectory_ext
            .get(t.id)
            .into_iter()
            .flatten()
            .for_each(add);
        preview.extend(trajectories.remove(t.id));
        let mut harbor = Value::Null;
        // Combined exports carry each original header/session in a scoped
        // extension. Apply its defaults before trajectory-specific results.
        let is_source = |row: &Value| row["extension"]["namespace"] == super::SOURCE;
        let sources = records.iter().filter(|(_, row)| is_source(row));
        for (_, row) in sources.chain(records.iter().filter(|(_, row)| !is_source(row))) {
            harbor::project(row, &mut harbor);
        }
        let wire = Wire::Trajectory {
            document: document.clone(),
            records,
            preview,
            steps: t.steps.len(),
            session_size: t.session.map_or(0, |s| layout.session_sizes[s]),
        };
        let trajectory = &rows[t.line]["trajectory"];
        let trace = trace_id(t.id);
        let mut ctx = Context {
            trajectory,
            id: t.id,
            session: t.session,
            trace,
            thread: ThreadId(
                t.session
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("thread-{}", trace.to_ulid_string())),
            ),
            received: out.arrival_time_ms,
            harbor,
        };
        let root = ctx.root(wire, t, rows, created)?;
        let start = root.start_time_ms;
        out.push(root)?;
        // One copy of the full verifier output per trajectory. The four scalar
        // fields remain queryable on every step and action.
        if let Some(fields) = ctx.harbor.as_object_mut() {
            fields.remove("verifier_result");
        }
        let mut anchors = HashSet::new();
        for (i, &line) in t.steps.iter().enumerate() {
            if !anchors.insert(step_anchor(trace, &rows[line]["step"])?) {
                return Err(invalid("two steps have the same opening event"));
            }
            // The offset stays stable when another live trajectory grows.
            ctx.step(
                out,
                &rows[line],
                line - t.line,
                start.saturating_add(i as i64),
            )?;
        }
    }
    Ok(())
}

fn json_error(e: atif_json::Error) -> DozoError {
    DozoError::Internal(format!("ATIF serialization: {e}"))
}

struct Context<'a> {
    trajectory: &'a Value,
    id: &'a str,
    session: Option<&'a str>,
    trace: TraceId,
    thread: ThreadId,
    received: i64,
    harbor: Value,
}

impl Context<'_> {
    fn root(&self, wire: Wire, t: &Trajectory<'_>, rows: &[Value], created: i64) -> Result<Span> {
        let payload = self.trajectory;
        let mut earliest = None;
        let mut latest = None;
        let mut has_cost = false;
        for &idx in &t.steps {
            let step = &rows[idx]["step"];
            has_cost |= !step["original_trajectory_id"].is_null();
            for node in std::iter::once(step).chain(array(&step["actions"])?) {
                has_cost |= !node["metrics"]["cost_usd"].is_null();
                for time in [ms(&node["start_time"])?, ms(&node["end_time"])?]
                    .into_iter()
                    .flatten()
                {
                    earliest = Some(earliest.map_or(time, |n: i64| n.min(time)));
                    latest = Some(latest.map_or(time, |n: i64| n.max(time)));
                }
            }
        }
        let end = ms(&payload["end_time"])?;
        let start = ms(&payload["start_time"])?
            .or(earliest)
            .or(end)
            .unwrap_or(created);
        let mut span = self.base(payload, start, &payload["agent"]["model"])?;
        span.span_id = SpanId(self.trace.0);
        if payload["parent_reason"] == "subagent" {
            span.parent_span_id = payload["parent_trajectory_id"]
                .as_str()
                .map(|id| SpanId(trace_id(id).0));
        }
        span.name = span.agent.clone();
        span.span_type = "agent".into();
        span.start_time_ms = start;
        span.end_time_ms = end
            .or(latest)
            .unwrap_or_else(|| start.saturating_add(t.steps.len().saturating_sub(1) as i64))
            .max(start);
        span.prompt = text_value(&payload["agent"]["system_instructions"]);
        if !has_cost {
            span.cost_usd = payload["final_metrics"]["total_cost_usd"]
                .as_f64()
                .unwrap_or(0.0);
        }
        span.attributes_json = self.attributes(payload, None, wire)?;
        Ok(span)
    }

    fn step(&self, out: &mut Batch, row: &Value, line: usize, fallback: i64) -> Result<()> {
        let step = &row["step"];
        let sid = number(&step["step_id"])?;
        let source = string(&step["source"])?;
        let copied = !step["original_trajectory_id"].is_null();
        let mut span = self.base(step, fallback, &self.trajectory["agent"]["model"])?;
        span.span_id = step_anchor(self.trace, step)?;
        span.parent_span_id = Some(SpanId(self.trace.0));
        span.turn_index =
            i32::try_from(sid).map_err(|_| invalid("step_id exceeds Dozo turn_index"))?;
        span.name = source.into();
        span.span_type = if source == "agent" { "llm" } else { source }.into();
        if let Some(agent) = step["agent_name"].as_str() {
            span.agent = agent.into();
        }
        let text = content_text(&step["content"])?;
        if source == "agent" {
            span.completion = text;
        } else {
            span.prompt = text;
        }
        metrics(&mut span, step, copied)?;

        // Store action records on their own spans, in original array order.
        // Deleting an action cannot leave a hidden copy in the step archive.
        let actions = array(&step["actions"])?;
        let mut record = row.clone();
        if !actions.is_empty() {
            record["step"]["actions"] = json!([]);
        }
        let wire = Wire::Step {
            line,
            record,
            actions: actions.len(),
        };
        span.attributes_json = self.attributes(step, Some(sid), wire)?;
        let ids: HashSet<_> = actions
            .iter()
            .filter_map(|a| a["action_id"].as_str())
            .collect();
        for (index, a) in actions.iter().enumerate() {
            let mut action = self.base(a, span.start_time_ms, &step["model"])?;
            action.span_id = action_span_id(self.trace, string(&a["action_id"])?);
            action.parent_span_id = Some(
                a["parent_action_id"]
                    .as_str()
                    .filter(|id| ids.contains(id))
                    .map(|id| action_span_id(self.trace, id))
                    .unwrap_or(span.span_id),
            );
            action.turn_index = span.turn_index;
            action.agent.clone_from(&span.agent);
            action.name = string(&a["name"])?.into();
            if matches!(a["type"].as_str(), None | Some("tool" | "function" | "mcp")) {
                action.span_type = "tool".into();
                action.tool_name = Some(action.name.clone());
            } else {
                action.span_type = "action".into();
            }
            metrics(&mut action, a, copied)?;
            let mut io = json!({});
            for key in ["arguments", "output", "canonical", "error"] {
                if let Some(v) = a.get(key) {
                    io[key] = v.clone();
                }
            }
            if io.as_object().is_some_and(|o| !o.is_empty()) {
                action.tool_io_text = Some(io.to_string());
            }
            let wire = Wire::Action {
                step_id: sid,
                index,
                record: a.clone(),
            };
            action.attributes_json = self.attributes(a, Some(sid), wire)?;
            out.push(action)?;
        }
        out.push(span)
    }

    fn base(&self, payload: &Value, fallback: i64, fallback_model: &Value) -> Result<Span> {
        let end = ms(&payload["end_time"])?;
        let start = ms(&payload["start_time"])?
            .unwrap_or_else(|| end.map_or(fallback, |n| n.min(fallback)));
        let model = |key: &str| {
            payload["model"][key]
                .as_str()
                .or_else(|| fallback_model[key].as_str())
                .map(str::to_owned)
        };
        Ok(Span {
            trace_id: self.trace,
            span_id: SpanId(self.trace.0),
            parent_span_id: None,
            thread_id: self.thread.clone(),
            turn_index: 0,
            agent: string(&self.trajectory["agent"]["name"])?.to_owned(),
            name: String::new(),
            span_type: String::new(),
            status: status(payload).into(),
            model: model("name"),
            provider: model("provider"),
            tool_name: None,
            start_time_ms: start,
            end_time_ms: end.unwrap_or(start),
            arrival_time_ms: self.received,
            input_tokens: 0,
            output_tokens: 0,
            cost_usd: 0.0,
            prompt: None,
            completion: None,
            tool_io_text: None,
            attributes_json: String::new(),
            feed_ms: None,
        })
    }

    fn attributes(&self, payload: &Value, step_id: Option<u64>, wire: Wire) -> Result<String> {
        let mut fields = json!({"trajectory_id": self.id});
        if let Some(session) = self.session {
            fields["session_id"] = json!(session);
        }
        if let Some(parent) = self.trajectory.get("parent_trajectory_id") {
            fields["parent_trajectory_id"] = parent.clone();
        }
        if let Some(step_id) = step_id {
            fields["step_id"] = step_id.into();
        }
        for key in [
            "source",
            "event_ids",
            "action_id",
            "parent_action_id",
            "parent_reason",
            "extensions",
            "reasoning_content",
            "media_refs",
            "original_trajectory_id",
        ] {
            if let Some(v) = payload.get(key) {
                fields[key] = v.clone();
            }
        }
        let parts = array(payload.get("content").unwrap_or(&payload["output"]))?;
        let reasoning: Vec<_> = parts
            .iter()
            .filter_map(|p| p["reasoning"]["text"].as_str())
            .collect();
        if fields["reasoning_content"].is_null() && !reasoning.is_empty() {
            fields["reasoning_content"] = reasoning.join("\n").into();
        }
        let media: Vec<_> = parts.iter().filter_map(|p| p.get("source")).collect();
        if fields["media_refs"].is_null() && !media.is_empty() {
            fields["media_refs"] = json!(media);
        }
        #[derive(Serialize)]
        struct Attributes<'a> {
            atif: Atif,
            #[serde(skip_serializing_if = "Value::is_null")]
            harbor: &'a Value,
        }
        #[derive(Serialize)]
        struct Atif {
            #[serde(flatten)]
            fields: Value,
            // The attribute index intentionally skips arrays of objects, so the
            // archive does not consume the limited searchable scalar slots.
            wire: [Wire; 1],
        }
        let attrs = Attributes {
            atif: Atif {
                fields,
                wire: [wire],
            },
            harbor: &self.harbor,
        };
        atif_json::to_string(&attrs).map_err(json_error)
    }
}

fn metrics(span: &mut Span, payload: &Value, copied: bool) -> Result<()> {
    if copied {
        return Ok(());
    }
    let m = &payload["metrics"];
    for (field, slot) in [
        ("input_tokens", &mut span.input_tokens),
        ("output_tokens", &mut span.output_tokens),
    ] {
        if !m[field].is_null() {
            *slot = i32::try_from(number(&m[field])?)
                .map_err(|_| invalid("token count exceeds i32"))?;
        }
    }
    span.cost_usd = m["cost_usd"].as_f64().unwrap_or(0.0);
    Ok(())
}

fn status(value: &Value) -> &'static str {
    if !value["error"].is_null() || value["errored"] == true {
        return "error";
    }
    match value["status"]
        .as_str()
        .or_else(|| value["stop_reason"].as_str())
    {
        Some("failed" | "errored" | "cancelled" | "max_steps" | "context_limit") => "error",
        Some("timed_out" | "timeout") => "timeout",
        Some("running") => "running",
        _ => "ok",
    }
}

fn text_value(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        _ => Some(v.to_string()),
    }
}

fn content_text(content: &Value) -> Result<Option<String>> {
    let text: Vec<_> = array(content)?
        .iter()
        .filter_map(|part| {
            part.get("text")
                .or_else(|| part.get("data"))
                .and_then(text_value)
        })
        .collect();
    Ok((!text.is_empty()).then(|| text.join("\n")))
}

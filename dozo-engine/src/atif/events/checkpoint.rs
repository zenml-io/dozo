//! A replay checkpoint consists only of ordinary span attributes. Live
//! records are stored on their owning step, in original encounter order.
//! A late result rewrites that step and action, never every prior prompt.

use std::collections::{BTreeMap, HashMap, HashSet};

use atif_json::{Value, json};
use serde::{Deserialize, Serialize};

use super::{Anchor, Budget, Owners, Stream, invalid, string, trace_id};
use crate::atif::action_span_id;
use crate::{Result, Span, SpanBatch, SpanId, TraceId};

#[derive(Default, Serialize, Deserialize)]
struct Chunk {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    header: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    branches: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ordinal: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    actions: Vec<ActionPart>,
    records: Vec<(usize, Value)>,
}

/// A producer may declare several actions in the same step event. Keep
/// their arguments and outputs only on the action spans, even in replay
/// data. Deleting a tool span must not leave a copy on its parent.
#[derive(Serialize, Deserialize)]
struct ActionPart {
    trajectory: String,
    event: usize,
    index: usize,
    value: Value,
}

fn root(id: &str) -> Anchor {
    let tid = trace_id(id);
    (tid, SpanId(tid.0))
}

pub(crate) fn branches(span: &Span) -> Result<Vec<TraceId>> {
    if span.span_id != SpanId(span.trace_id.0) {
        return Ok(Vec::new());
    }
    let attrs: Value = atif_json::from_str(&span.attributes_json).unwrap_or_default();
    super::array(&attrs["atif"]["live"][0]["branches"])?
        .iter()
        .map(|s| Ok(trace_id(string(s)?)))
        .collect()
}

fn extension_key(row: &Value) -> Result<blake3::Hash> {
    let mut hash = blake3::Hasher::new();
    atif_json::to_writer(&mut hash, row).map_err(|_| invalid("invalid extension"))?;
    Ok(hash.finalize())
}

/// Count occurrences as well as payloads so identical extension records in
/// one document survive, but retransmission of that document adds none.
fn append(rows: &mut Vec<Value>, incoming: Vec<Value>) -> Result<()> {
    let mut remaining = HashMap::<_, usize>::new();
    for row in rows.iter().filter(|r| r["type"] == "extension") {
        *remaining.entry(extension_key(row)?).or_default() += 1;
    }
    for row in incoming {
        if row["type"] == "extension"
            && let Some(n) = remaining.get_mut(&extension_key(&row)?)
            && *n > 0
        {
            *n -= 1;
            continue;
        }
        rows.push(row);
    }
    Ok(())
}

pub(crate) fn resume(incoming: Stream, previous: &[Span]) -> Result<Stream> {
    let mut header = None;
    let mut logs = BTreeMap::<String, BTreeMap<usize, Value>>::new();
    let mut expected = HashMap::new();
    let mut order = HashMap::new();
    let mut actions = Vec::new();
    let mut common = BTreeMap::<String, Vec<Value>>::new();
    for span in previous {
        let mut attrs: Value = atif_json::from_str(&span.attributes_json)
            .map_err(|_| invalid("expected ATIF event spans"))?;
        let id = string(&attrs["atif"]["trajectory_id"])?.to_owned();
        if trace_id(&id) != span.trace_id {
            return Err(invalid("inconsistent ATIF trajectory identity"));
        }
        let Some(live) = attrs["atif"].get_mut("live") else {
            continue;
        };
        let [chunk]: [Chunk; 1] = atif_json::from_value(live.take())
            .map_err(|_| invalid("invalid ATIF event checkpoint"))?;
        let mut shared = Vec::new();
        if let Some(h) = chunk.header {
            header.get_or_insert(h);
        }
        if let Some(n) = chunk.count {
            expected.insert(id.clone(), n);
            order.insert(id.clone(), chunk.ordinal.unwrap_or(0));
        }
        for action in chunk.actions {
            if span.span_id != action_span_id(span.trace_id, string(&action.value["action_id"])?) {
                return Err(invalid("misplaced live action"));
            }
            actions.push(action);
        }
        for (index, row) in chunk.records {
            if let Some(tid) = row["trajectory_id"].as_str() {
                if logs
                    .entry(tid.to_owned())
                    .or_default()
                    .insert(index, row)
                    .is_some()
                {
                    return Err(invalid("duplicate live event position"));
                }
            } else {
                shared.push(row);
            }
        }
        if !shared.is_empty() {
            common.insert(id, shared);
        }
    }
    for action in actions {
        let slot = logs
            .get_mut(&action.trajectory)
            .and_then(|log| log.get_mut(&action.event))
            .and_then(|row| row.pointer_mut("/event/step/actions"))
            .and_then(|items| items.get_mut(action.index))
            .filter(|item| item.is_null())
            .ok_or_else(|| invalid("invalid live action position"))?;
        *slot = action.value;
    }
    let mut rows = Vec::new();
    for shared in common.into_values() {
        append(&mut rows, shared)?;
    }
    let mut logs: Vec<_> = logs.into_iter().collect();
    logs.sort_by_key(|(id, _)| order.get(id).copied());
    for (id, entries) in logs {
        if expected.remove(&id) != Some(entries.len())
            || entries.keys().copied().ne(0..entries.len())
        {
            return Err(invalid("incomplete live event history"));
        }
        rows.extend(entries.into_values());
    }
    if expected.values().any(|&count| count != 0) {
        return Err(invalid("missing live events"));
    }
    append(&mut rows, incoming.rows)?;
    let mut header = header.unwrap_or_else(|| incoming.header.clone());
    if let Some(ext) = incoming.header["meta"].get("extensions") {
        super::merge::fields(&mut header["meta"], &json!({"extensions":ext}))?;
    }
    // Treat stored rows like untrusted input too. Generic JSON ingestion
    // permits arbitrary attributes, including a key named atif.live.
    rows.insert(0, header);
    let mut stream = Stream::parse(rows)?;
    stream.deduplicate()?;
    Ok(stream)
}

pub(crate) fn attach(stream: Stream, owners: &Owners, batch: &mut SpanBatch) -> Result<()> {
    let mut chunks = HashMap::<Anchor, Chunk>::new();
    let mut scopes = BTreeMap::<String, (usize, Option<String>)>::new();
    let mut counts = HashMap::<String, usize>::new();
    let mut shared = Vec::new();
    for mut row in stream.rows {
        let Some(id) = row["trajectory_id"].as_str() else {
            shared.push(row);
            continue;
        };
        let id = id.to_owned();
        let next = scopes.len();
        let (_, scope) = scopes.entry(id.clone()).or_insert((next, None));
        if let Some(s) = row["session_id"].as_str() {
            *scope = Some(s.to_owned());
        }
        let index = counts.entry(id.clone()).or_default();
        let mut target = row["event"]["event_id"]
            .as_str()
            .and_then(|event| owners.targets.get(&(id.clone(), event.to_owned())).copied())
            .unwrap_or_else(|| root(&id));
        if let Some(action) = row["event"]["action"]["action_id"].as_str() {
            target.1 = action_span_id(target.0, action);
        }
        if let Some(items) = row
            .pointer_mut("/event/step/actions")
            .and_then(Value::as_array_mut)
        {
            for (i, value) in items.iter_mut().enumerate() {
                let action = action_span_id(target.0, string(&value["action_id"])?);
                chunks
                    .entry((target.0, action))
                    .or_default()
                    .actions
                    .push(ActionPart {
                        trajectory: id.clone(),
                        event: *index,
                        index: i,
                        value: value.take(),
                    });
            }
        }
        chunks
            .entry(target)
            .or_default()
            .records
            .push((*index, row));
        *index += 1;
    }
    let mut assigned = HashSet::new();
    let mut remaining = crate::server::MAX_HTTP_BODY_BYTES;
    let mut budget = Budget::new();
    for (id, (ordinal, session)) in scopes {
        let chunk = chunks.entry(root(&id)).or_default();
        budget.charge(&stream.header)?;
        chunk.header = Some(stream.header.clone());
        chunk.ordinal = Some(ordinal);
        chunk.count = counts.remove(&id);
        chunk.branches = owners.branches.get(&id).cloned().unwrap_or_default();
        for (index, row) in shared.iter().enumerate() {
            if row["session_id"].is_null() || row["session_id"].as_str() == session.as_deref() {
                budget.charge(row)?;
                chunk.records.push((index, row.clone()));
                assigned.insert(index);
            }
        }
    }
    if assigned.len() != shared.len() {
        return Err(invalid("extension or session patch has no trajectory"));
    }
    for span in &mut batch.spans {
        if let Some(chunk) = chunks.remove(&(span.trace_id, span.span_id)) {
            let mut attrs: Value = atif_json::from_str(&span.attributes_json)
                .map_err(|_| invalid("invalid projected ATIF attributes"))?;
            attrs["atif"]["live"] = json!([chunk]);
            span.attributes_json = attrs.to_string();
        }
        remaining = remaining
            .checked_sub(span.approx_raw_bytes())
            .ok_or_else(|| invalid("live ATIF projection exceeds 256 MiB"))?;
    }
    if !chunks.is_empty() {
        return Err(invalid("event history has no owning trajectory"));
    }
    Ok(())
}

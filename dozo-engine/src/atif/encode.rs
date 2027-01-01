//! Reassemble complete selected trajectories from the visible winning spans.
//! Physical row order is immaterial. A missing row is an error, never a
//! partially reconstructed successful export.

use std::collections::{BTreeMap, HashMap, HashSet};

use atif_json::{Value, json};
use serde::Deserialize;

use super::project::previews;
use super::validate::{layout, number, string};
use super::{Positioned, Wire, action_span_id, events, invalid, trace_id};
use crate::{DozoError, Result, Span, SpanId, TraceId};

pub(crate) mod page;

#[derive(Deserialize)]
struct Attributes {
    atif: Atif,
}

#[derive(Deserialize)]
struct Atif {
    trajectory_id: String,
    wire: [Wire; 1],
}

struct Root {
    document: String,
    records: Vec<Positioned>,
    preview: Vec<Positioned>,
    steps: usize,
    session_size: usize,
}

#[derive(Default)]
struct Trace {
    root: Option<Root>,
    steps: BTreeMap<u64, (usize, Value, usize)>,
    actions: HashMap<u64, BTreeMap<usize, Value>>,
}

fn incomplete() -> DozoError {
    invalid("incomplete or inconsistent ATIF trace, select the whole trajectory")
}

impl Trace {
    fn insert(&mut self, span: &Span) -> Result<()> {
        let Attributes {
            atif: Atif {
                trajectory_id,
                wire: [wire],
            },
        } = atif_json::from_str(&span.attributes_json)
            .map_err(|_| invalid("atif2 requires spans from an ATIF import"))?;
        if trace_id(&trajectory_id) != span.trace_id {
            return Err(incomplete());
        }
        let trace = span.trace_id;
        match wire {
            Wire::Trajectory {
                document,
                records,
                preview,
                steps,
                session_size,
            } => {
                let roots = records
                    .iter()
                    .filter(|(_, row)| row["type"] == "trajectory");
                if span.span_id != SpanId(trace.0)
                    || self.root.is_some()
                    || roots
                        .map(|(_, r)| r["trajectory_id"].as_str())
                        .ne([Some(trajectory_id.as_str())])
                {
                    return Err(incomplete());
                }
                self.root = Some(Root {
                    document,
                    records,
                    preview,
                    steps,
                    session_size,
                });
            }
            Wire::Step {
                line,
                record,
                actions,
            } => {
                let id = number(&record["step"]["step_id"])?;
                if record["type"] != "step"
                    || record["trajectory_id"] != trajectory_id
                    || span.span_id != events::step_anchor(trace, &record["step"])?
                    || self.steps.insert(id, (line, record, actions)).is_some()
                {
                    return Err(incomplete());
                }
            }
            Wire::Action {
                step_id,
                index,
                record,
            } => {
                if span.span_id != action_span_id(trace, string(&record["action_id"])?)
                    || self
                        .actions
                        .entry(step_id)
                        .or_default()
                        .insert(index, record)
                        .is_some()
                {
                    return Err(incomplete());
                }
            }
        }
        Ok(())
    }

    fn emit(mut self, documents: &mut BTreeMap<String, Document>) -> Result<Option<TraceId>> {
        let root = self.root.ok_or_else(incomplete)?;
        if root.steps != self.steps.len() {
            return Err(incomplete());
        }
        let (base, row) = root
            .records
            .iter()
            .find(|(_, r)| r["type"] == "trajectory")
            .ok_or_else(incomplete)?;
        let base = *base;
        let payload = &row["trajectory"];
        let parent = (payload["parent_steps_excluded"] == true)
            .then(|| string(&payload["parent_trajectory_id"]).map(trace_id))
            .transpose()?;
        let doc = documents.entry(root.document).or_default();
        for (index, record) in root.records {
            if record["type"] == "trajectory"
                && let Some(sid) = record["session_id"].as_str()
            {
                let (selected, total) = doc
                    .session_sizes
                    .entry(sid.to_owned())
                    .or_insert((0, root.session_size));
                if *total != root.session_size {
                    return Err(incomplete());
                }
                *selected += 1;
            }
            insert(&mut doc.lines, index, record)?;
        }
        for (index, record) in root.preview {
            let entries = match record["type"].as_str() {
                Some("session") => &mut doc.sessions,
                Some("trajectory") => &mut doc.trajectories,
                _ => return Err(incomplete()),
            };
            insert(entries, index, record)?;
        }
        for (step, (line, mut record, count)) in self.steps {
            let actions = self.actions.remove(&step).unwrap_or_default();
            if actions.len() != count || actions.keys().copied().ne(0..count) {
                return Err(incomplete());
            }
            if count > 0 {
                let target = record
                    .pointer_mut("/step/actions")
                    .and_then(Value::as_array_mut)
                    .ok_or_else(incomplete)?;
                target.extend(actions.into_values());
            }
            insert(
                &mut doc.lines,
                base.checked_add(line).ok_or_else(incomplete)?,
                record,
            )?;
        }
        if !self.actions.is_empty() {
            return Err(incomplete());
        }
        Ok(parent)
    }
}

#[derive(Default)]
struct Document {
    lines: BTreeMap<usize, Value>,
    sessions: BTreeMap<usize, Value>,
    trajectories: BTreeMap<usize, Value>,
    session_sizes: HashMap<String, (usize, usize)>,
}

/// The same header, session and scoped extensions can appear on many roots.
/// Only de-duplicate the same position in the same source document.
fn insert(items: &mut BTreeMap<usize, Value>, index: usize, value: Value) -> Result<()> {
    if let Some(old) = items.get(&index) {
        if old != &value {
            return Err(incomplete());
        }
    } else {
        items.insert(index, value);
    }
    Ok(())
}

impl Document {
    fn finish(mut self) -> Result<Vec<Value>> {
        // Aggregate timestamps and metrics from a full session no longer
        // describe a filtered selection. Do not expose stale sibling totals.
        for row in self.lines.values_mut().chain(self.sessions.values_mut()) {
            if row["type"] == "session"
                && let Some((selected, total)) = row["session_id"]
                    .as_str()
                    .and_then(|s| self.session_sizes.get(s))
                && selected != total
            {
                let session = row
                    .get_mut("session")
                    .and_then(Value::as_object_mut)
                    .ok_or_else(incomplete)?;
                for key in ["start_time", "end_time", "final_metrics"] {
                    session.remove(key);
                }
            }
        }
        let header = self.lines.get_mut(&0).ok_or_else(incomplete)?;
        for (key, entries) in [
            ("sessions", self.sessions),
            ("trajectories", self.trajectories),
        ] {
            if !entries.is_empty() {
                let list = header
                    .get_mut("meta")
                    .and_then(|m| m.get_mut("manifest"))
                    .and_then(|m| m.get_mut(key))
                    .and_then(Value::as_array_mut)
                    .ok_or_else(incomplete)?;
                list.extend(entries.into_values());
            }
        }
        Ok(self.lines.into_values().collect())
    }
}

fn empty_meta() -> Value {
    json!({"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"trajectories"}})
}

// A session row applies to every trajectory that mentions its ID, including
// trajectories uploaded separately with no session row at all. In that case
// only the ID is shared. Scope *both* original snapshots to their own sources.
fn conflicting_sessions(documents: &[Vec<Value>]) -> HashSet<String> {
    let mut seen = HashMap::new();
    let mut conflicts = HashSet::new();
    for doc in documents {
        let sessions: HashMap<_, _> = doc
            .iter()
            .filter(|r| r["type"] == "session")
            .filter_map(|r| r["session_id"].as_str().map(|id| (id, r)))
            .collect();
        for id in doc
            .iter()
            .filter(|r| r["type"] == "trajectory")
            .filter_map(|r| r["session_id"].as_str())
        {
            let snapshot = sessions.get(id).copied();
            if seen
                .insert(id, snapshot)
                .is_some_and(|prior| prior != snapshot)
            {
                conflicts.insert(id.to_owned());
            }
        }
    }
    conflicts
}

/// Independent uploads can have different headers or different session
/// snapshots. An ATIF file permits just one header and one row per session.
/// Preserve source-specific metadata as scoped extensions rather than silently
/// discarding the other versions or overwriting a vendor's namespace.
fn combine(documents: Vec<Vec<Value>>) -> Result<Vec<Value>> {
    let conflicts = conflicting_sessions(&documents);
    let mut sessions = BTreeMap::new();
    let mut body = Vec::new();
    for mut doc in documents {
        let mut header = doc.remove(0);
        let mut trajectory_previews = previews(&mut header, "trajectories", "trajectory_id")?;
        let session_previews = previews(&mut header, "sessions", "session_id")?;
        let mut alternate_sessions = HashMap::new();
        let mut extensions = Vec::new();
        for row in doc.iter().filter(|r| r["type"] == "session") {
            let sid = string(&row["session_id"])?;
            if conflicts.contains(sid) {
                alternate_sessions.insert(sid.to_owned(), row["session"].clone());
                sessions.insert(
                    sid.to_owned(),
                    json!({"type":"session","session_id":sid,"session":{}}),
                );
            } else {
                sessions.insert(sid.to_owned(), row.clone());
            }
        }
        // Unscoped extension rows belonged to this source alone. Give them
        // explicit scope so the merged file cannot apply one trial's results
        // to an unrelated trajectory on a subsequent import.
        for row in doc
            .iter()
            .filter(|r| r["type"] == "extension" && r["trajectory_id"].is_null())
        {
            extensions.push(row.clone());
        }
        for row in doc {
            if row["type"] == "session"
                || (row["type"] == "extension" && row["trajectory_id"].is_null())
            {
                continue;
            }
            if row["type"] == "trajectory" {
                let tid = string(&row["trajectory_id"])?;
                let sid = row["session_id"].as_str();
                let mut meta = header["meta"].clone();
                if let Some((_, entry)) = trajectory_previews.remove(tid) {
                    meta["manifest"]["trajectories"] = json!([entry]);
                }
                if let Some((_, entry)) = sid.and_then(|s| session_previews.get(s)) {
                    meta["manifest"]["sessions"] = json!([entry]);
                }
                let mut source = json!({});
                if meta != empty_meta()["meta"] {
                    source["meta"] = meta;
                }
                if let Some(snapshot) = sid.and_then(|s| alternate_sessions.get(s)) {
                    source["session"] = snapshot.clone();
                }
                if source != json!({}) {
                    body.push(json!({"type":"extension","trajectory_id":tid,"extension":{
                        "namespace":super::SOURCE, "data":source
                    }}));
                }
                for ext in &extensions {
                    if ext["session_id"].is_null() || ext["session_id"] == row["session_id"] {
                        let mut scoped = ext.clone();
                        scoped["trajectory_id"] = tid.into();
                        body.push(scoped);
                    }
                }
            }
            body.push(row);
        }
    }
    Ok(std::iter::once(empty_meta())
        .chain(sessions.into_values())
        .chain(body)
        .collect())
}

fn assemble<'a>(
    documents: &mut BTreeMap<String, Document>,
    spans: impl IntoIterator<Item = &'a Span>,
) -> Result<Vec<TraceId>> {
    let mut traces = HashMap::<TraceId, Trace>::new();
    for span in spans {
        if events::moved(span) {
            continue;
        }
        traces.entry(span.trace_id).or_default().insert(span)?;
    }
    let mut parents = Vec::new();
    for trace in traces.into_values() {
        if let Some(parent) = trace.emit(documents)? {
            parents.push(parent);
        }
    }
    Ok(parents)
}

/// Rehydrate canonical ATIF records in document order from Dozo's winning rows.
pub(crate) fn records(spans: &[Span]) -> Result<Vec<Value>> {
    let mut documents = BTreeMap::new();
    assemble(&mut documents, spans)?;
    let docs = documents
        .into_values()
        .map(Document::finish)
        .collect::<Result<Vec<_>>>()?;
    validated(docs)
}

fn validated(mut docs: Vec<Vec<Value>>) -> Result<Vec<Value>> {
    let rows = if docs.len() == 1 {
        docs.pop().unwrap()
    } else {
        combine(docs)?
    };
    // A selected Delta Mode child without its parent is not a standalone
    // document. Never manufacture inherited steps or leak unselected traces.
    layout(&rows)?;
    Ok(rows)
}

/// Encode an ATIF v2 NDJSON document. Pass all visible spans of each selected
/// trajectory, including earlier parents of Delta Mode trajectories. A single
/// source retains its original line order. Whitespace and object-key order
/// are not significant. Empty selections produce one meta line.
pub fn encode_trajectories(spans: &[Span]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for row in records(spans)? {
        atif_json::to_writer(&mut bytes, &row)
            .map_err(|e| DozoError::Internal(format!("ATIF export: {e}")))?;
        bytes.push(b'\n');
    }
    Ok(bytes)
}

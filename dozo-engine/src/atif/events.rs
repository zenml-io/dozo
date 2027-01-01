//! Runtime (.atif-e.jsonl) to consolidated ATIF v2. Each trajectory has an
//! independent cursor, response map and action map. A session is a grouping
//! key, never the identity of a step or of a trajectory event.

pub(crate) mod checkpoint;
mod graph;
mod merge;
mod metrics;
#[cfg(test)]
mod tests;
mod turns;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Write};

use atif_json::{Value, json};
use chrono::{DateTime, FixedOffset};

use super::validate::{array, number, string};
use super::{invalid, sanitize_record, step_span_id, trace_id};
use crate::{Result, Span, SpanId, TraceId};
pub(crate) use metrics::Totals;

/// Bound the bytes we can expand by cloning shared input, even when a
/// small stream repeatedly forks after a large prompt or metadata patch.
pub(super) struct Budget(pub(super) usize);

impl Budget {
    fn new() -> Self {
        Self(crate::server::MAX_HTTP_BODY_BYTES)
    }

    fn charge(&mut self, value: &impl serde::Serialize) -> Result<()> {
        atif_json::to_writer(self, value)
            .map_err(|_| invalid("expanded event history exceeds 256 MiB"))
    }
}

impl Write for Budget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or(io::ErrorKind::FileTooLarge)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A retry can replace step 3 with a different answer. Its first event,
/// unlike the provisional step number, still identifies that exact turn.
pub(crate) fn step_anchor(trace: TraceId, step: &Value) -> Result<SpanId> {
    if let Some(first) = array(&step["event_ids"])?.first() {
        return Ok(SpanId(super::id(
            b"dozo/atif/v2/step-event\0",
            &trace.0.to_be_bytes(),
            string(first)?.as_bytes(),
        )));
    }
    Ok(step_span_id(trace, number(&step["step_id"])?))
}

/// A branch reference keeps a durable pre-rewind anchor, but is not part
/// of the exported ATIF payload. Only the destination carries that data.
pub(crate) fn moved(span: &Span) -> bool {
    span.span_type == "branch"
        && span.status == "moved"
        && atif_json::from_str::<Value>(&span.attributes_json)
            .is_ok_and(|attrs| attrs["atif"]["moved_to"].is_object())
}

fn time(value: &Value) -> Result<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(string(value)?)
        .map_err(|_| invalid("expected RFC 3339 event time"))
}

fn extreme(target: &mut Value, value: &Value, latest: bool) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    let timestamp = time(value)?;
    if target.is_null() || (timestamp != time(target)? && (timestamp > time(target)?) == latest) {
        *target = value.clone();
    }
    Ok(())
}

pub(crate) struct Stream {
    pub header: Value,
    pub rows: Vec<Value>,
    pub incomplete_final_line: bool,
}

fn check_event(row: &Value) -> Result<()> {
    let ev = &row["event"];
    string(&ev["event_id"])?;
    time(&ev["timestamp"])?;
    let mut payloads = 0;
    for name in ["session", "trajectory", "step", "action"] {
        if !ev[name].is_null() {
            if !ev[name].is_object() {
                return Err(invalid("invalid event payload"));
            }
            payloads += 1;
        }
    }
    let branch = &ev["branch"];
    if payloads > 1
        || (payloads == 0 && !branch.is_object())
        || (!branch.is_null() && !branch.is_object())
    {
        return Err(invalid("expected one event payload or a branch jump"));
    }
    if !ev["session"].is_null() {
        string(&row["session_id"])?;
        if !row["trajectory_id"].is_null() {
            return Err(invalid("a session event cannot have a trajectory_id"));
        }
    } else {
        string(&row["trajectory_id"])?;
    }
    for value in [
        &ev["response_id"],
        &branch["after_event_id"],
        &branch["reason"],
    ] {
        if !value.is_null() {
            string(value)?;
        }
    }
    if branch["reason"].as_str().is_some_and(|s| s.len() > 4096) {
        return Err(invalid("branch reason exceeds length limit"));
    }
    if !ev["seq"].is_null() && number(&ev["seq"])? == 0 {
        return Err(invalid("event seq must be positive"));
    }
    if !ev["extensions"].is_null()
        && !ev["extensions"]
            .as_object()
            .is_some_and(|m| m.values().all(Value::is_object))
    {
        return Err(invalid("event extensions must map namespaces to objects"));
    }
    Ok(())
}

impl Stream {
    /// ATIF event logs may end mid-write. Keep complete records, report the
    /// discarded fragment, and let the next chunk replay the whole event.
    /// A complete malformed line (including one in the middle) is an error.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self> {
        match super::parse_jsonl(bytes) {
            Ok(rows) => Self::parse(rows),
            Err(error) => {
                let Some(i) = bytes.iter().rposition(|&b| b == b'\n') else {
                    return Err(error);
                };
                let tail = &bytes[i + 1..];
                if tail.is_empty()
                    || !atif_json::from_slice::<Value>(tail).is_err_and(|e| e.is_eof())
                {
                    return Err(error);
                }
                let mut stream = Self::parse(super::parse_jsonl(&bytes[..i])?)?;
                stream.incomplete_final_line = true;
                Ok(stream)
            }
        }
    }

    pub fn parse(rows: Vec<Value>) -> Result<Self> {
        let mut header: Option<Value> = None;
        let mut records = Vec::new();
        for mut row in rows {
            sanitize_record(&mut row);
            for k in ["session_id", "trajectory_id"] {
                if !row[k].is_null() {
                    let s = string(&row[k])?;
                    if s.len() > if k == "session_id" { 256 } else { 4096 } {
                        return Err(invalid("event identifier exceeds length limit"));
                    }
                }
            }
            match string(&row["type"])? {
                "meta" => {
                    let meta = &row["meta"];
                    if meta["document_type"] != "events"
                        || !meta["manifest"].is_null()
                        || !meta["schema_version"]
                            .as_str()
                            .and_then(|v| v.strip_prefix("ATIF-v2."))
                            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                    {
                        return Err(invalid("expected ATIF-v2.x events header"));
                    }
                    if let Some(first) = header.as_mut() {
                        if let Some(ext) = meta.get("extensions") {
                            merge::fields(&mut first["meta"], &json!({"extensions":ext}))?;
                        }
                    } else {
                        header = Some(row);
                    }
                }
                "event" => {
                    check_event(&row)?;
                    records.push(row);
                }
                "extension" => records.push(row),
                "session" | "step" | "trajectory" => {
                    return Err(invalid("cannot mix consolidated and event records"));
                }
                _ => {} // Future minor-version record.
            }
        }
        let header = header.unwrap_or_else(|| {
            json!({"type":"meta","meta":{
                "schema_version":"ATIF-v2.0","document_type":"events"
            }})
        });
        Ok(Self {
            header,
            rows: records,
            incomplete_final_line: false,
        })
    }

    /// The same chunk may arrive twice, or overlap a previous chunk. Scope
    /// IDs by record kind: a session ID may equal its root trajectory ID.
    pub fn deduplicate(&mut self) -> Result<()> {
        let mut seen = HashMap::new();
        let mut unique = Vec::new();
        for row in self.rows.drain(..) {
            if row["type"] == "event" {
                let session = !row["event"]["session"].is_null();
                let scope = if session {
                    "session_id"
                } else {
                    "trajectory_id"
                };
                let key = (
                    session,
                    string(&row[scope])?.to_owned(),
                    string(&row["event"]["event_id"])?.to_owned(),
                );
                if let Some(&prior) = seen.get(&key) {
                    if unique[prior] != row {
                        return Err(invalid("an event_id was reused with a different payload"));
                    }
                    continue;
                }
                seen.insert(key, unique.len());
            }
            unique.push(row);
        }
        self.rows = unique;
        Ok(())
    }
}

#[derive(Default)]
struct Group<'a> {
    session: Option<&'a str>,
    position: usize,
    patch: Value,
    events: Vec<&'a Value>,
}

struct Trajectory {
    id: String,
    origin: String,
    session: Option<String>,
    payload: Value,
    steps: Vec<Value>,
}

type Anchor = (TraceId, SpanId);

/// Where to store the original slices for subsequent live updates. Keep
/// slices with their own step instead of rewriting a full log on every turn.
#[derive(Default)]
pub(crate) struct Owners {
    pub targets: HashMap<(String, String), Anchor>,
    pub branches: BTreeMap<String, Vec<String>>,
}

impl Trajectory {
    fn status(&self) -> &'static str {
        let Some(last) = self.steps.last().filter(|s| s["source"] == "agent") else {
            return "running";
        };
        match last["stop_reason"].as_str() {
            Some("completed") => "completed",
            Some("cancelled") => "cancelled",
            Some("context_limit") => "context_limit",
            Some("max_tokens" | "errored" | "timed_out" | "refused") => "failed",
            _ => "running",
        }
    }

    fn finish(&mut self, events: &[&Value]) -> Result<()> {
        if self.payload["status"].is_null() {
            self.payload["status"] = json!(self.status());
        }
        // Early live snapshots can precede their agent metadata patch.
        if self.payload["agent"]["name"].is_null() {
            self.payload["agent"]["name"] = json!("unknown");
        }
        self.payload["step_count"] = json!(self.steps.len());
        let mut totals = Totals::default();
        if let Some(first) = self.steps.first() {
            self.payload["first_step_id"] = first["step_id"].clone();
        } else {
            for event in events {
                totals.include_time(&event["timestamp"], &event["timestamp"])?;
            }
        }
        for step in &self.steps {
            totals.include(step)?;
        }
        totals.apply(&mut self.payload)
    }

    fn emit(self, out: &mut Vec<Value>) {
        let mut envelope = json!({"trajectory_id": self.id});
        if let Some(s) = self.session {
            envelope["session_id"] = json!(s);
        }
        let mut root = envelope.clone();
        root["type"] = json!("trajectory");
        root["trajectory"] = self.payload;
        out.push(root);
        for step in self.steps {
            let mut item = envelope.clone();
            item["type"] = json!("step");
            item["step"] = step;
            out.push(item);
        }
    }
}

fn assemble(groups: BTreeMap<&str, Group<'_>>) -> Result<(Vec<Trajectory>, Owners)> {
    let mut taken: HashSet<_> = groups.keys().map(|s| s.to_string()).collect();
    let mut owners = Owners::default();
    let mut traces = Vec::new();
    let mut budget = Budget::new();
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|(_, group)| group.position);
    for (id, group) in groups {
        let mut base = group.patch;
        if base.is_null() {
            base = json!({});
        }
        let mut shared = base.clone();
        shared.as_object_mut().unwrap().retain(|k, _| {
            !k.starts_with("parent_") && !matches!(k.as_str(), "status" | "error" | "final_metrics")
        });
        for path in graph::histories(id, &group.events, &mut taken, &mut budget)? {
            let mut payload = if path.id == id {
                base.take()
            } else {
                budget.charge(&shared)?;
                owners
                    .branches
                    .entry(id.to_owned())
                    .or_default()
                    .push(path.id.clone());
                shared.clone()
            };
            merge::fields(&mut payload, &path.lineage)?;
            let tid = trace_id(&path.id);
            let steps: Vec<_> = path.steps.into_iter().skip(path.prefix).collect();
            for step in &steps {
                let target = (tid, step_anchor(tid, step)?);
                for name in turns::ids(step) {
                    owners
                        .targets
                        .entry((id.to_owned(), name.to_owned()))
                        .or_insert(target);
                }
            }
            let mut trace = Trajectory {
                id: path.id,
                origin: id.to_owned(),
                session: group.session.map(str::to_owned),
                payload,
                steps,
            };
            trace.finish(&group.events)?;
            traces.push(trace);
        }
    }
    Ok((traces, owners))
}

/// Resolve spawn sites from both action and event IDs, including those
/// moved into a retry branch. Never traverse an unbounded parent chain.
fn lineage(traces: &mut [Trajectory], stream: &Stream) -> Result<()> {
    let mut sites = HashMap::new();
    let mut origins = HashMap::new();
    for t in traces.iter() {
        for step in &t.steps {
            for (action, name) in turns::ids(step).map(|name| (false, name)).chain(
                array(&step["actions"])?
                    .iter()
                    .filter_map(|a| a["action_id"].as_str())
                    .map(|name| (true, name)),
            ) {
                let key = (t.id.clone(), action, name.to_owned());
                sites.insert(key, step["step_id"].clone());
                origins
                    .entry((t.origin.clone(), action, name.to_owned()))
                    .or_insert(t.id.clone());
            }
        }
    }
    // A subagent can name a metadata patch as its spawn site. In that case
    // use the most recently opened step, not a late update to an older one.
    let mut opened = HashMap::new();
    for t in traces.iter() {
        for step in &t.steps {
            if let Some(id) = step["event_ids"][0].as_str() {
                opened
                    .entry((t.origin.as_str(), id))
                    .or_insert((t.id.as_str(), &step["step_id"]));
            }
        }
    }
    let mut last = HashMap::new();
    for row in &stream.rows {
        let (Some(tid), Some(eid)) = (
            row["trajectory_id"].as_str(),
            row["event"]["event_id"].as_str(),
        ) else {
            continue;
        };
        if let Some(&loc) = opened.get(&(tid, eid)) {
            last.insert(tid, loc);
        } else if let Some(&(owner, pos)) = last.get(tid) {
            origins
                .entry((tid.to_owned(), false, eid.to_owned()))
                .or_insert_with(|| owner.to_owned());
            sites
                .entry((owner.to_owned(), false, eid.to_owned()))
                .or_insert_with(|| pos.clone());
        }
    }
    let mut parents = HashMap::new();
    let mut children = HashMap::<String, Vec<String>>::new();
    let known: HashSet<_> = traces.iter().map(|t| t.id.clone()).collect();
    for t in traces.iter_mut() {
        let p = &mut t.payload;
        if let Some(parent) = p["parent_trajectory_id"].as_str() {
            let mut parent = parent.to_owned();
            for (action, k) in [(true, "parent_action_id"), (false, "parent_event_id")] {
                if let Some(name) = p[k].as_str() {
                    let key = (parent.clone(), action, name.to_owned());
                    if let Some(owner) = origins.get(&key) {
                        parent.clone_from(owner);
                    }
                    if let Some(pos) = sites.get(&(parent.clone(), action, name.to_owned())) {
                        p["parent_step_id"] = pos.clone();
                        break;
                    }
                }
            }
            p["parent_trajectory_id"] = json!(parent);
            parents.insert(t.id.clone(), parent.clone());
            children.entry(parent).or_default().push(t.id.clone());
        }
    }
    for t in traces.iter_mut() {
        let mut chain = Vec::new();
        let mut current = &t.id;
        while let Some(parent) = parents.get(current) {
            if parent == &t.id || chain.contains(parent) {
                return Err(invalid("cycle in event trajectory lineage"));
            }
            if chain.len() >= super::MAX_DEPTH && known.contains(parent) {
                return Err(invalid("event lineage exceeds 32 levels"));
            }
            chain.push(parent.clone());
            current = parent;
        }
        chain.reverse();
        t.payload["trajectory_depth"] = json!(chain.len());
        t.payload["ancestor_trajectory_ids"] = json!(chain);
        if let Some(kids) = children.remove(&t.id) {
            t.payload["child_trajectory_ids"] = json!(kids);
        }
    }
    // A delta's parent must appear before the child, even for interleaved streams.
    traces.sort_by_key(|t| t.payload["trajectory_depth"].as_u64().unwrap_or(0));
    Ok(())
}

/// Fold a validated, deduplicated stream into ordinary consolidated records.
pub(crate) fn consolidate(stream: &Stream) -> Result<(Vec<Value>, Owners)> {
    let mut groups = BTreeMap::<&str, Group>::new();
    let mut sessions = BTreeMap::<&str, Value>::new();
    let mut extensions = Vec::new();
    for row in &stream.rows {
        if row["type"] == "extension" {
            extensions.push(row.clone());
            continue;
        }
        let event = &row["event"];
        let session = row["session_id"].as_str();
        if !event["session"].is_null() {
            let sid = string(&row["session_id"])?;
            merge::fields(sessions.entry(sid).or_default(), &event["session"])?;
            continue;
        }
        let id = string(&row["trajectory_id"])?;
        let position = groups.len();
        let group = groups.entry(id).or_insert_with(|| Group {
            position,
            ..Group::default()
        });
        if let Some(s) = session {
            if group.session.is_some_and(|v| v != s) {
                return Err(invalid("a trajectory cannot move between sessions"));
            }
            group.session = Some(s);
        }
        if !event["trajectory"].is_null() {
            merge::fields(&mut group.patch, &event["trajectory"])?;
        }
        group.events.push(event);
    }
    let (mut traces, owners) = assemble(groups)?;
    lineage(&mut traces, stream)?;
    // Transport metadata belongs to the event, never to the folded Step
    // or Action. Preserve it in scoped extension records on consolidated
    // export, including events moved to a retry branch.
    let ids: HashMap<_, _> = traces.iter().map(|t| (trace_id(&t.id), &t.id)).collect();
    for row in &stream.rows {
        let event = &row["event"];
        let Some(extra) = event["extensions"].as_object() else {
            continue;
        };
        let mut record = json!({"type":"extension","extension":{
            "namespace":"io.zenml.dozo.atif.event",
            "data":{"event_id":event["event_id"],"extensions":extra}
        }});
        if let Some(session) = row.get("session_id") {
            record["session_id"] = session.clone();
        }
        if let Some(id) = row["trajectory_id"].as_str() {
            let key = (id.to_owned(), string(&event["event_id"])?.to_owned());
            let target = owners
                .targets
                .get(&key)
                .and_then(|(tid, _)| ids.get(tid))
                .map_or(id, |owner| owner.as_str());
            record["trajectory_id"] = target.into();
        }
        extensions.push(record);
    }
    let mut totals = BTreeMap::new();
    for t in &traces {
        if let Some(sid) = t.session.as_deref() {
            let total = totals.entry(sid).or_insert_with(Totals::default);
            total.include_time(&t.payload["start_time"], &t.payload["end_time"])?;
            for step in &t.steps {
                if step["original_trajectory_id"].is_null() {
                    total.include(step)?;
                }
            }
        }
    }
    let mut header = stream.header.clone();
    header["meta"]["document_type"] = json!("trajectories");
    let mut out = vec![header];
    for (sid, total) in totals {
        let mut session = sessions.remove(sid).unwrap_or_else(|| json!({}));
        total.apply(&mut session)?;
        out.push(json!({"type":"session","session_id":sid,"session":session}));
    }
    if !sessions.is_empty() {
        return Err(invalid(
            "a session patch needs a trajectory in this stream or an existing session",
        ));
    }
    for t in traces {
        t.emit(&mut out);
    }
    out.extend(extensions);
    Ok((out, owners))
}

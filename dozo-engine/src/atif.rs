//! ATIF v2 consolidated NDJSON import and export.
//!
//! Every trajectory has a root span, including empty trajectories. Its ID is
//! the trace ID, so a subagent can point to it before the parent arrives.
//! Each serialized step and each action has its own stable span. The original
//! records live next to their projections in `attributes_json`, so compaction,
//! export, and restart need no separate log or changes to the manifest.

mod encode;
pub(crate) mod events;
mod harbor;
mod normalize;
mod project;
#[cfg(test)]
mod tests;
mod validate;

use std::collections::HashSet;

use atif_json::Value;
use serde::{Deserialize, Serialize};

use crate::{DozoError, Result, Span, SpanBatch, SpanId, TraceId};

pub use encode::encode_trajectories;
pub(crate) use encode::page::encode_page;
pub(crate) use encode::records;
pub(crate) use harbor::is_harbor;
pub(crate) use harbor::sanitize_record;
pub(crate) use validate::{MAX_DEPTH, check_depth};

/// Default typed columns for ATIF Harbor results. A nonempty caller-supplied
/// promotion list always takes precedence. Append this spec to that list if
/// the same deployment also promotes application-specific attributes.
pub const HARBOR_PROMOTED_ATTRS: &str =
    "harbor.task_name:string,harbor.trial_id:string,harbor.reward:f64,harbor.passed:bool";

fn invalid(message: &str) -> DozoError {
    DozoError::InvalidInput(format!("ATIF v2: {message}"))
}

/// One position in the source file or one of its manifest previews. Positions
/// distinguish repeated *identical* extensions and survive physical row sorting.
type Positioned = (usize, Value);

const SOURCE: &str = "io.zenml.dozo.atif.source";

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Wire {
    Trajectory {
        document: String,
        records: Vec<Positioned>,
        preview: Vec<Positioned>,
        steps: usize,
        session_size: usize,
    },
    Step {
        /// Position relative to this step's trajectory record. A live
        /// sibling can gain earlier lines without rewriting this step.
        line: usize,
        record: Value,
        actions: usize,
    },
    Action {
        step_id: u64,
        index: usize,
        record: Value,
    },
}

fn id(domain: &[u8], prefix: &[u8], key: &[u8]) -> u128 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain).update(prefix).update(key);
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
    u128::from_be_bytes(bytes)
}

/// Map an ATIF trajectory ID to its Dozo trace ID. Standard Dozo ULIDs and
/// 32-digit hex IDs keep their bits. All other UTF-8 IDs get a stable 128-bit
/// BLAKE3 prefix. The exact original spelling is preserved on every span.
pub fn trace_id(trajectory_id: &str) -> TraceId {
    if matches!(trajectory_id.len(), 26 | 32)
        && let Ok(tid) = TraceId::parse(trajectory_id)
        && (trajectory_id.len() == 32 || tid.to_ulid_string().eq_ignore_ascii_case(trajectory_id))
    {
        return tid;
    }
    TraceId(id(
        b"dozo/atif/v2/trajectory\0",
        &[],
        trajectory_id.as_bytes(),
    ))
}

fn step_span_id(trace: TraceId, step: u64) -> SpanId {
    SpanId(id(
        b"dozo/atif/v2/step\0",
        &trace.0.to_be_bytes(),
        &step.to_be_bytes(),
    ))
}

pub(crate) fn action_span_id(trace: TraceId, action: &str) -> SpanId {
    SpanId(id(
        b"dozo/atif/v2/action\0",
        &trace.0.to_be_bytes(),
        action.as_bytes(),
    ))
}

pub(crate) fn parse_jsonl(body: &[u8]) -> Result<Vec<Value>> {
    let text = std::str::from_utf8(body).map_err(|_| invalid("expected UTF-8"))?;
    let text = text.trim_start_matches('\u{feff}').trim_end();
    if text.is_empty() {
        return Err(invalid("empty document"));
    }
    text.lines()
        .enumerate()
        .map(|(index, line)| {
            atif_json::from_str(line)
                .map_err(|_| invalid(&format!("invalid NDJSON on line {}", index + 1)))
        })
        .collect()
}

/// Decode a complete `.atif.jsonl` file or Kitaru Harbor bundle. Supply the
/// server's receive time (milliseconds since epoch) for the Dozo winner rule.
/// Use [`crate::Dozo`] for live event streams that may need prior trace state.
pub fn decode_trajectories(body: &[u8], arrival_time_ms: i64) -> Result<SpanBatch> {
    let mut envelope = match parse_jsonl(body) {
        Ok(mut rows) if rows.len() == 1 && rows[0].get("type").is_none() => rows.remove(0),
        Ok(rows) => return decode_records(rows, arrival_time_ms),
        Err(error) => {
            // Kitaru's Harbor helper also permits pretty-printed JSON envelopes.
            atif_json::from_slice::<Value>(body).map_err(|_| error)?
        }
    };
    let entries = match envelope.get_mut("trajectories").map(Value::take) {
        Some(Value::Array(entries)) => entries,
        None if envelope.get("records").is_some() => vec![envelope],
        _ => return Err(invalid("expected a Harbor bundle of ATIF v2 records")),
    };
    let mut out = Batch::new(arrival_time_ms);
    for mut entry in entries {
        let Some(Value::Array(rows)) = entry.get_mut("records").map(Value::take) else {
            return Err(invalid("Harbor entry must contain a v2 records array"));
        };
        let mut rows = rows;
        let result = entry
            .get_mut("harbor_result")
            .map(Value::take)
            .unwrap_or_default();
        harbor::attach(&mut rows, result)?;
        out.add_document(rows)?;
    }
    if out.traces.is_empty() {
        return Err(invalid("empty Harbor bundle"));
    }
    // Two individually valid uploads can close a cycle through what looked
    // like external parents while validating each entry in isolation.
    let parents = out
        .spans
        .iter()
        .filter(|s| s.span_id == SpanId(s.trace_id.0))
        .map(|s| (s.trace_id, s.parent_span_id.map(|p| TraceId(p.0))))
        .collect();
    check_depth(&parents, MAX_DEPTH)?;
    Ok(out.finish())
}

pub(crate) fn decode_records(rows: Vec<Value>, arrival_time_ms: i64) -> Result<SpanBatch> {
    let mut out = Batch::new(arrival_time_ms);
    out.add_document(rows)?;
    Ok(out.finish())
}

struct Batch {
    arrival_time_ms: i64,
    traces: HashSet<TraceId>,
    spans: Vec<Span>,
    remaining: usize,
}

impl Batch {
    fn new(arrival_time_ms: i64) -> Self {
        Self {
            arrival_time_ms,
            traces: HashSet::new(),
            spans: Vec::new(),
            remaining: crate::server::MAX_HTTP_BODY_BYTES,
        }
    }

    fn add_document(&mut self, mut rows: Vec<Value>) -> Result<()> {
        for row in &mut rows {
            sanitize_record(row);
            normalize::record(row)?;
        }
        let layout = validate::layout(&rows)?;
        if layout.trajectories.is_empty() {
            return Err(invalid("expected at least one trajectory"));
        }
        for t in &layout.trajectories {
            if !self.traces.insert(trace_id(t.id)) {
                return Err(invalid("duplicate trajectory ID in Harbor bundle"));
            }
        }
        project::document(self, &rows, layout)
    }

    /// Bound expansions such as a large document extension repeated in many
    /// roots. Charge each span as it is built, before projecting the next.
    fn push(&mut self, span: Span) -> Result<()> {
        let size = span.approx_raw_bytes()
            + span.thread_id.0.len()
            + span.agent.len()
            + span.name.len()
            + span.model.as_ref().map_or(0, String::len)
            + span.provider.as_ref().map_or(0, String::len);
        self.remaining = self
            .remaining
            .checked_sub(size)
            .ok_or_else(|| invalid("expanded spans exceed 256 MiB, split the document"))?;
        self.spans.push(span);
        Ok(())
    }

    fn finish(self) -> SpanBatch {
        SpanBatch {
            batch_id: None,
            spans: self.spans,
        }
    }
}

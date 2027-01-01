//! Convert a complete snapshot into the minimum set of ordinary span
//! replacements. Everything here runs before the single atomic WAL commit.

use super::*;
use atif_json::json;

pub(super) struct Projection {
    pub batch: SpanBatch,
    pub receipt: BTreeMap<String, String>,
    pub generated: Vec<TraceId>,
    pub parents: HashMap<TraceId, Option<TraceId>>,
    pub changed_roots: Vec<TraceId>,
}

fn next_arrival(prior: i64, now: i64) -> Result<i64> {
    Ok(now.max(
        prior
            .checked_add(1)
            .ok_or_else(|| invalid("arrival time overflow"))?,
    ))
}

/// A rewind can move a previously published turn (and its tools) to a
/// different trace. Never reassign its old ID to the replacement or leave
/// two payloads searchable. Keep the old annotation anchor as a small link.
/// The link is a Dozo span only. ATIF export emits the actual destination.
fn relocate(
    mut span: Span,
    owners: &events::Owners,
    origins: &HashMap<TraceId, String>,
    now: i64,
) -> Result<Span> {
    let a = attributes(&span)?;
    let id = a["atif"]["trajectory_id"]
        .as_str()
        .ok_or_else(|| invalid("missing trajectory_id"))?;
    let origin = origins.get(&span.trace_id).map_or(id, String::as_str);
    let Some((tid, sid)) = a["atif"]["event_ids"][0]
        .as_str()
        .and_then(|event| owners.targets.get(&(origin.to_owned(), event.to_owned())))
        .copied()
        .filter(|(tid, _)| *tid != span.trace_id)
    else {
        return Err(invalid(
            "this update would remove existing spans without a branch destination",
        ));
    };
    let sid = a["atif"]["action_id"]
        .as_str()
        .map_or(sid, |action| atif::action_span_id(tid, action));
    let target = json!({"trace_id":tid.to_ulid_string(), "span_id":sid.to_ulid_string()});
    span.attributes_json = json!({"atif":{"trajectory_id":id, "moved_to":target}}).to_string();
    span.arrival_time_ms = next_arrival(span.arrival_time_ms, now)?;
    span.end_time_ms = span.start_time_ms;
    span.parent_span_id = Some(SpanId(span.trace_id.0));
    span.name = format!("Moved to {}/{}", tid.to_ulid_string(), sid.to_ulid_string());
    span.span_type = "branch".into();
    span.status = "moved".into();
    span.prompt = None;
    span.completion = None;
    span.tool_io_text = None;
    span.tool_name = None;
    span.provider = None;
    span.model = None;
    span.input_tokens = 0;
    span.output_tokens = 0;
    span.cost_usd = 0.0;
    Ok(span)
}

impl Document {
    pub(super) fn project(
        self,
        previous: Vec<Span>,
        requested: BTreeSet<TraceId>,
        now_ms: i64,
    ) -> Result<Projection> {
        let (mut batch, owners) = match self {
            Self::Consolidated(batch) => (batch, events::Owners::default()),
            Self::Events(stream) => {
                if !previous.is_empty() {
                    // In particular, never reconstruct an erased action.
                    atif::records(&previous)?;
                }
                let stream = checkpoint::resume(stream, &previous)?;
                let (records, owners) = events::consolidate(&stream)?;
                let mut batch = atif::decode_records(records, now_ms)?;
                checkpoint::attach(stream, &owners, &mut batch)?;
                (batch, owners)
            }
        };
        let mut origins = HashMap::new();
        let mut old = HashMap::new();
        for mut span in previous {
            if is_root(&span) {
                for branch in checkpoint::branches(&span)? {
                    origins.insert(branch, root_id(&span)?);
                }
            }
            span.feed_ms = None;
            old.insert((span.trace_id, span.span_id), span);
        }
        let mut receipt = BTreeMap::new();
        let mut parents = HashMap::new();
        let mut generated = Vec::new();
        let mut changed_roots = Vec::new();
        let mut identical = HashSet::new();
        let mut report = requested.clone();
        for (origin, branches) in &owners.branches {
            if requested.contains(&atif::trace_id(origin)) {
                report.extend(branches.iter().map(|branch| atif::trace_id(branch)));
            }
        }
        for root in batch.spans.iter().filter(|s| is_root(s)) {
            let id = root_id(root)?;
            let tid = root.trace_id;
            if old
                .get(&(tid, root.span_id))
                .is_none_or(|s| s.parent_span_id != root.parent_span_id)
            {
                changed_roots.push(tid);
            }
            if let Some(prior) = old.get(&(tid, root.span_id)) {
                if root_id(prior)? != id {
                    return Err(invalid(
                        "an existing trajectory has a different external ID",
                    ));
                }
                // Root wire data contains the digest of the entire document.
                // Repeated timestamp-free uploads retain the original fallback times.
                if prior.attributes_json == root.attributes_json {
                    identical.insert(tid);
                }
            } else if !requested.contains(&tid) {
                generated.push(tid);
            }
            parents.insert(tid, root.parent_span_id.map(|p| TraceId(p.0)));
            // An ingest credential must not enumerate unrelated siblings.
            if report.contains(&tid) {
                receipt.insert(id, tid.to_ulid_string());
            }
        }
        let mut changed = Vec::new();
        for mut span in batch.spans {
            if let Some(prior) = old.remove(&(span.trace_id, span.span_id)) {
                span.arrival_time_ms = prior.arrival_time_ms;
                if identical.contains(&span.trace_id)
                    && span.attributes_json == prior.attributes_json
                {
                    span.start_time_ms = prior.start_time_ms;
                    span.end_time_ms = prior.end_time_ms;
                }
                if span == prior {
                    continue;
                }
                span.arrival_time_ms = next_arrival(prior.arrival_time_ms, now_ms)?;
            } else {
                span.arrival_time_ms = now_ms;
            }
            changed.push(span);
        }
        for span in old.into_values() {
            if !events::moved(&span) {
                changed.push(relocate(span, &owners, &origins, now_ms)?);
            }
        }
        batch.spans = changed;
        Ok(Projection {
            batch,
            receipt,
            generated,
            parents,
            changed_roots,
        })
    }
}

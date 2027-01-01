//! Atomic ATIF ingest. Both formats ultimately publish a normal SpanBatch.
//! No second mutable log, extra store keys, or change to CURRENT.

mod lineage;
mod projection;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use atif_json::Value;
use serde::{Deserialize, Serialize};
use tokio::sync::OwnedSemaphorePermit;

use crate::atif::{
    self,
    events::{self, Stream, checkpoint},
};
use crate::query::{execute_thread_detail_query, execute_trace_detail_query};
use crate::{CommitReceipt, Dozo, DozoError, Result, Span, SpanBatch, SpanId, ThreadId, TraceId};

/// The usual commit receipt plus a lookup from external trajectory IDs to
/// canonical Dozo trace IDs. A completely replayed chunk accepts zero new rows.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AtifReceipt {
    #[serde(flatten)]
    pub commit: CommitReceipt,
    pub trace_ids: BTreeMap<String, String>,
    /// Resend the last event in full when a log ended mid-write.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incomplete_final_line: bool,
}

pub(crate) enum Document {
    Consolidated(SpanBatch),
    Events(Stream),
}

fn invalid(message: &str) -> DozoError {
    DozoError::InvalidInput(format!("ATIF v2: {message}"))
}

pub(crate) fn parse(body: Vec<u8>) -> Result<Document> {
    if body.len() > crate::server::MAX_HTTP_BODY_BYTES {
        return Err(invalid("input exceeds 256 MiB"));
    }
    let body = body.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&body);
    let first = body.split(|&b| b == b'\n').next().unwrap_or_default();
    if let Ok(row) = atif_json::from_slice::<Value>(first)
        && (row["type"] == "event"
            || row["type"] == "extension"
            || (row["type"] == "meta" && row["meta"]["document_type"] == "events"))
    {
        return Ok(Document::Events(Stream::from_bytes(body)?));
    }
    atif::decode_trajectories(body, crate::paged_search::wall_now_ms()).map(Document::Consolidated)
}

fn attributes(span: &Span) -> Result<Value> {
    atif_json::from_str(&span.attributes_json).map_err(|_| invalid("expected ATIF attributes"))
}

fn root_id(span: &Span) -> Result<String> {
    let attrs = attributes(span)?;
    let id = attrs["atif"]["trajectory_id"]
        .as_str()
        .ok_or_else(|| invalid("an existing trace is not ATIF"))?;
    if atif::trace_id(id) != span.trace_id {
        return Err(invalid("stored trajectory_id does not match trace_id"));
    }
    Ok(id.to_owned())
}

fn is_root(span: &Span) -> bool {
    span.span_id == SpanId(span.trace_id.0)
}

impl Document {
    fn selection(&self) -> (BTreeSet<TraceId>, BTreeSet<String>) {
        match self {
            Self::Consolidated(batch) => (
                batch.spans.iter().map(|s| s.trace_id).collect(),
                BTreeSet::new(),
            ),
            Self::Events(stream) => (
                stream
                    .rows
                    .iter()
                    .filter_map(|row| row["trajectory_id"].as_str().map(atif::trace_id))
                    .collect(),
                stream
                    .rows
                    .iter()
                    .filter_map(|row| row["session_id"].as_str().map(str::to_owned))
                    .collect(),
            ),
        }
    }
}

impl Dozo {
    /// Import consolidated ATIF v2, a Harbor bundle, or a live event chunk.
    /// Use the same `Arc<Dozo>` for all chunks. Each accepted update survives
    /// restart and compaction. A disconnected caller cannot interrupt publish.
    pub async fn ingest_atif(self: &Arc<Self>, body: impl Into<Vec<u8>>) -> Result<AtifReceipt> {
        let body = body.into();
        let doc = tokio::task::spawn_blocking(move || parse(body))
            .await
            .map_err(|e| DozoError::Internal(format!("ATIF decode join: {e}")))??;
        self.publish_atif(doc, None).await
    }

    pub(crate) async fn publish_atif(
        self: &Arc<Self>,
        doc: Document,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Result<AtifReceipt> {
        if self.is_read_only() {
            return Err(DozoError::ReadOnly(
                "read-only replica cannot accept writes".into(),
            ));
        }
        let engine = self.clone();
        tokio::spawn(async move {
            // A live chunk reads prior rows before writing replacements. Hold
            // the same lock as deletion and retention through the detached
            // WAL commit, even if the HTTP future was cancelled.
            let _guard = engine.compact_lock.lock().await;
            // An earlier CAS can have landed despite a lost response and
            // failed reconcile. Adopt the latest same-owner snapshot first.
            engine.catalog.verify_ownership_for_gc().await?;
            let (requested, sessions) = doc.selection();
            let incomplete_final_line =
                matches!(&doc, Document::Events(s) if s.incomplete_final_line);
            let previous = engine
                .atif_previous(&doc, requested.clone(), sessions)
                .await?;
            let now = engine.catalog.now_ms();
            let mut projection =
                tokio::task::spawn_blocking(move || doc.project(previous, requested, now))
                    .await
                    .map_err(|e| DozoError::Internal(format!("ATIF projection join: {e}")))??;
            engine.check_atif_links(&mut projection).await?;
            let commit = engine.ingest_with_permit(projection.batch, permit).await?;
            Ok(AtifReceipt {
                commit,
                trace_ids: projection.receipt,
                incomplete_final_line,
            })
        })
        .await
        .map_err(|e| DozoError::Internal(format!("ATIF ingest join: {e}")))?
    }

    /// Inspect parents outside this upload as well as validating the file in
    /// isolation. A parent not yet present is a boundary, as in Kitaru.
    async fn check_atif_links(&self, projection: &mut projection::Projection) -> Result<()> {
        if projection.changed_roots.is_empty() {
            return Ok(());
        }
        let snap = self.catalog.pin();
        for &tid in &projection.generated {
            if !execute_trace_detail_query(&self.io, &snap, tid)
                .await?
                .is_empty()
            {
                return Err(invalid("generated branch ID already in use"));
            }
        }
        let parents = &mut projection.parents;
        let mut missing = HashSet::new();
        for id in parents.keys().copied().collect::<Vec<_>>() {
            let mut seen = HashSet::new();
            let mut current = id;
            while let Some(&Some(parent)) = parents.get(&current) {
                if missing.contains(&parent) {
                    break;
                }
                if let std::collections::hash_map::Entry::Vacant(slot) = parents.entry(parent) {
                    let rows = execute_trace_detail_query(&self.io, &snap, parent).await?;
                    let Some(root) = rows.iter().find(|s| is_root(s) && root_id(s).is_ok()) else {
                        missing.insert(parent);
                        break;
                    };
                    slot.insert(root.parent_span_id.map(|p| TraceId(p.0)));
                }
                if !seen.insert(current) {
                    return Err(invalid("cycle in stored subagent lineage"));
                }
                if seen.len() > atif::MAX_DEPTH {
                    return Err(invalid("subagent nesting exceeds 32 levels"));
                }
                current = parent;
            }
        }
        lineage::check_descendants(&self.io, &snap, &projection.changed_roots, parents).await
    }

    async fn atif_previous(
        &self,
        doc: &Document,
        mut pending: BTreeSet<TraceId>,
        mut sessions: BTreeSet<String>,
    ) -> Result<Vec<Span>> {
        let snap = self.catalog.pin();
        let mut prior = Vec::new();
        let mut seen = HashSet::new();
        let mut seen_sessions = HashSet::new();
        let mut left = crate::server::MAX_HTTP_BODY_BYTES;
        let mut add = |span: Span| -> Result<()> {
            left = left
                .checked_sub(span.approx_raw_bytes())
                .ok_or_else(|| invalid("live history exceeds 256 MiB, start a new trajectory"))?;
            prior.push(span);
            Ok(())
        };
        loop {
            // A session patch or rollup applies to its live trajectories only.
            // Other tenants of the same thread (OTLP, ordinary JSON) are ignored.
            if let Some(sid) = sessions.pop_first() {
                if !seen_sessions.insert(sid.clone()) {
                    continue;
                }
                let spans = execute_thread_detail_query(&self.io, &snap, &ThreadId(sid)).await?;
                let mut active = HashSet::new();
                for span in spans.iter().filter(|s| is_root(s)) {
                    if attributes(span).is_ok_and(|a| a["atif"]["live"].is_array()) {
                        active.insert(span.trace_id);
                        active.extend(checkpoint::branches(span)?);
                    }
                }
                active.retain(|tid| !seen.contains(tid));
                for span in spans.into_iter().filter(|s| active.contains(&s.trace_id)) {
                    seen.insert(span.trace_id);
                    add(span)?;
                }
                continue;
            }
            let Some(tid) = pending.pop_first() else {
                break;
            };
            if !seen.insert(tid) {
                continue;
            }
            let spans = execute_trace_detail_query(&self.io, &snap, tid).await?;
            if matches!(doc, Document::Events(_)) && !spans.is_empty() {
                let root = spans
                    .iter()
                    .find(|s| is_root(s))
                    .ok_or_else(|| invalid("no live trajectory root"))?;
                let attrs = attributes(root)?;
                if !attrs["atif"]["live"].is_array() {
                    return Err(invalid(
                        "cannot append events to a consolidated or non-ATIF trace",
                    ));
                }
                // A late event need not repeat session_id. Resolve it from
                // the stored root before recomputing lineage and rollups.
                if let Some(sid) = attrs["atif"]["session_id"].as_str() {
                    sessions.insert(sid.to_owned());
                }
                pending.extend(checkpoint::branches(root)?);
            }
            for span in spans {
                add(span)?;
            }
        }
        Ok(prior)
    }
}

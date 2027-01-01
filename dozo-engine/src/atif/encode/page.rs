//! An export page can separate a Delta Mode child from the earlier parent
//! required by ATIF v2. Read missing ancestors from the same pinned snapshot,
//! validate each original document, then emit only the selected trajectories.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use atif_json::{Value, json};

use super::{Document, assemble, events, incomplete, layout, number, trace_id, validated};
use crate::atif::validate::Trajectory;
use crate::catalog::Manifest;
use crate::export::{MAX_EXPORT_BYTES, MAX_EXPORT_SPANS, approx_span_bytes, ceiling_error};
use crate::query::execute_trace_detail_query;
use crate::server::MAX_HTTP_BODY_BYTES;
use crate::store::RunIo;
use crate::{DozoError, Result, Span, TraceId};

pub(crate) async fn encode_page(
    io: &RunIo,
    snap: &Manifest,
    traces: Vec<Vec<Span>>,
    may_cut: bool,
) -> Result<(Vec<u8>, usize)> {
    let traces = Arc::new(traces);
    let mut count = traces.len();
    loop {
        if let Some(bytes) = try_page(io, snap, Arc::clone(&traces), count).await? {
            return Ok((bytes, count));
        }
        if !may_cut || count <= 1 {
            return Err(ceiling_error());
        }
        // Removing the last parent can change a child's representation.
        // Recompute the shorter page's dependencies before advancing.
        count /= 2;
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| DozoError::Internal(format!("ATIF export join: {e}")))?
}

async fn try_page(
    io: &RunIo,
    snap: &Manifest,
    traces: Arc<Vec<Vec<Span>>>,
    count: usize,
) -> Result<Option<Vec<u8>>> {
    let selected = &traces[..count];
    let wanted: HashSet<_> = selected
        .iter()
        .filter_map(|s| s.first().map(|s| s.trace_id))
        .collect();
    let mut loaded = wanted.clone();
    let n = selected.iter().map(Vec::len).sum::<usize>();
    let mut spans = MAX_EXPORT_SPANS - n;
    let mut bytes = MAX_HTTP_BODY_BYTES
        - selected
            .iter()
            .flatten()
            .map(approx_span_bytes)
            .sum::<usize>();
    let (mut docs, mut pending) = blocking(move || {
        let mut docs = BTreeMap::new();
        let pending = assemble(&mut docs, traces[..count].iter().flatten())?;
        Ok((docs, pending))
    })
    .await?;
    while let Some(parent) = pending.pop() {
        if !loaded.insert(parent) {
            continue;
        }
        let source = execute_trace_detail_query(io, snap, parent).await?;
        if source.is_empty() {
            return Err(incomplete());
        }
        let size = source.iter().map(approx_span_bytes).sum::<usize>();
        if size > bytes || source.len() > spans {
            return Ok(None);
        }
        spans -= source.len();
        bytes -= size;
        (docs, pending) = blocking(move || {
            pending.extend(assemble(&mut docs, &source)?);
            Ok((docs, pending))
        })
        .await?;
    }
    blocking(move || {
        let mut selected = Vec::new();
        let mut budget = Expansion {
            bytes: events::Budget(MAX_EXPORT_BYTES),
            spans: MAX_EXPORT_SPANS - n,
        };
        for doc in docs.into_values() {
            let Some(rows) = select(doc, &wanted, &mut budget)? else {
                return Ok(None);
            };
            selected.push(rows);
        }
        let mut bytes = Vec::new();
        for row in validated(selected)? {
            atif_json::to_writer(&mut bytes, &row)
                .map_err(|e| DozoError::Internal(format!("ATIF export: {e}")))?;
            bytes.push(b'\n');
            if bytes.len() > MAX_EXPORT_BYTES {
                return Ok(None);
            }
        }
        Ok(Some(bytes))
    })
    .await
}

/// Validate before discarding the auxiliary records. Document keys are hashes
/// of the complete source: a parent overwritten in another import cannot be
/// spliced into this source even if the public trajectory ID is identical.
fn select(
    mut doc: Document,
    wanted: &HashSet<TraceId>,
    budget: &mut Expansion,
) -> Result<Option<Vec<Value>>> {
    let keep = |id: &str| wanted.contains(&trace_id(id));
    let mut hidden = false;
    for row in doc.lines.values().filter(|r| r["type"] == "trajectory") {
        if !row["trajectory_id"].as_str().is_some_and(keep) {
            hidden = true;
            if let Some(sid) = row["session_id"].as_str() {
                doc.session_sizes.get_mut(sid).ok_or_else(incomplete)?.0 -= 1;
            }
        }
    }
    let keep_session = |id: &str| doc.session_sizes.get(id).is_some_and(|(n, _)| *n > 0);
    doc.sessions
        .retain(|_, r| r["session_id"].as_str().is_some_and(keep_session));
    doc.trajectories
        .retain(|_, r| r["trajectory_id"].as_str().is_some_and(keep));
    let sessions: HashSet<_> = doc
        .session_sizes
        .iter()
        .filter(|(_, (n, _))| *n > 0)
        .map(|(id, _)| id.clone())
        .collect();
    let rows = doc.finish()?;
    let source = layout(&rows)?;
    if !hidden {
        return Ok(Some(rows));
    }
    let by_id: HashMap<_, _> = source.trajectories.iter().map(|t| (t.id, t)).collect();
    let mut branches = HashMap::new();
    for child in &source.trajectories {
        let payload = &rows[child.line]["trajectory"];
        if !keep(child.id) || payload["parent_steps_excluded"] != true {
            continue;
        }
        let parent = payload["parent_trajectory_id"]
            .as_str()
            .ok_or_else(incomplete)?;
        if keep(parent) {
            continue;
        }
        let Some(branch) = expand(child, &by_id, &rows, budget)? else {
            return Ok(None);
        };
        branches.insert(child.id.to_owned(), branch);
    }
    let mut output = Vec::new();
    for mut row in rows {
        if row["session_id"]
            .as_str()
            .is_some_and(|s| !sessions.contains(s))
            || row["trajectory_id"].as_str().is_some_and(|id| !keep(id))
        {
            continue;
        }
        if row["type"] == "meta" {
            if let Some(items) = row
                .pointer_mut("/meta/manifest/trajectories")
                .and_then(Value::as_array_mut)
            {
                for item in items {
                    if let Some(branch) = item["trajectory_id"]
                        .as_str()
                        .and_then(|id| branches.get(id))
                    {
                        branch.update(&mut item["trajectory"], true)?;
                    }
                }
            }
        } else if let Some(branch) = row["trajectory_id"]
            .as_str()
            .and_then(|id| branches.get_mut(id))
        {
            if row["type"] == "trajectory" {
                branch.update(&mut row["trajectory"], false)?;
                output.push(row);
                output.append(&mut branch.prefix);
                continue;
            }
            if row["type"] == "step" && number(&row["step"]["step_id"])? <= branch.pivot {
                stamp(&mut row["step"], &branch.edge);
                if atif_json::to_writer(&mut budget.bytes, &row).is_err() {
                    return Ok(None);
                }
            }
        }
        output.push(row);
    }
    Ok(Some(output))
}

/// Cap the number of derived steps and actions separately from the input
/// reads. Many small children can all inherit the same large prefix.
struct Expansion {
    bytes: events::Budget,
    spans: usize,
}

fn expand<'a>(
    child: &'a Trajectory<'a>,
    by_id: &HashMap<&str, &'a Trajectory<'a>>,
    rows: &[Value],
    budget: &mut Expansion,
) -> Result<Option<Branch>> {
    let payload = &rows[child.line]["trajectory"];
    let pivot = (!payload["parent_step_id"].is_null())
        .then(|| number(&payload["parent_step_id"]))
        .transpose()?
        .unwrap_or(0);
    let mut end = match child.steps.first() {
        Some(&line) => number(&rows[line]["step"]["step_id"])? - 1,
        None => pivot,
    };
    let mut prefix = Vec::new();
    let mut from = child;
    // Walk from the fork backwards. Only 1..first_step_id-1 is shared.
    // A mid-step fork already has the child's own version of the pivot.
    while end > 0 {
        let edge = &rows[from.line]["trajectory"];
        let id = edge["parent_trajectory_id"]
            .as_str()
            .ok_or_else(incomplete)?;
        from = by_id.get(id).copied().ok_or_else(incomplete)?;
        let Some(&first) = from.steps.first() else {
            continue;
        };
        let start = number(&rows[first]["step"]["step_id"])?;
        while end >= start {
            let idx = usize::try_from(end - start).map_err(|_| incomplete())?;
            let row = &rows[*from.steps.get(idx).ok_or_else(incomplete)?];
            let cost = 1 + row["step"]["actions"].as_array().map_or(0, Vec::len);
            if cost > budget.spans {
                return Ok(None);
            }
            budget.spans -= cost;
            let mut copy = json!({"type":"step","trajectory_id":child.id});
            if let Some(sid) = child.session {
                copy["session_id"] = sid.into();
            }
            copy["step"] = row["step"].clone();
            // A re-emitted fork step belongs to the trajectory that
            // opened it, even through a second, nested delta.
            let origin = &rows[from.line]["trajectory"];
            if origin["parent_steps_excluded"] == true
                && !origin["parent_step_id"].is_null()
                && end <= number(&origin["parent_step_id"])?
            {
                stamp(&mut copy["step"], origin);
            }
            stamp(&mut copy["step"], edge);
            // Include identifiers and provenance in the expansion limit.
            // A long parent reason can recur once per inherited step.
            if atif_json::to_writer(&mut budget.bytes, &copy).is_err() {
                return Ok(None);
            }
            prefix.push(copy);
            end -= 1;
        }
    }
    prefix.reverse();
    let mut totals = events::Totals::default();
    for row in prefix
        .iter()
        .chain(child.steps.iter().map(|&line| &rows[line]))
    {
        totals.include(&row["step"])?;
    }
    let mut summary =
        json!({"parent_steps_excluded":false, "step_count":prefix.len()+child.steps.len()});
    if !prefix.is_empty() || !child.steps.is_empty() {
        summary["first_step_id"] = 1.into();
    }
    if !prefix.is_empty() {
        totals.apply(&mut summary)?;
    }
    Ok(Some(Branch {
        prefix,
        summary,
        pivot,
        edge: json!({
            "parent_trajectory_id":payload["parent_trajectory_id"],
            "parent_reason":payload["parent_reason"]
        }),
    }))
}

fn stamp(step: &mut Value, edge: &Value) {
    if step["original_trajectory_id"].is_null() {
        step["original_trajectory_id"] = edge["parent_trajectory_id"].clone();
        step["original_trajectory_reason"] =
            edge["parent_reason"].as_str().unwrap_or("other").into();
    }
}

struct Branch {
    prefix: Vec<Value>,
    summary: Value,
    pivot: u64,
    edge: Value,
}

impl Branch {
    fn update(&self, trajectory: &mut Value, preview: bool) -> Result<()> {
        if !trajectory.is_object() {
            return Err(incomplete());
        }
        for (key, value) in self.summary.as_object().ok_or_else(incomplete)? {
            if key == "final_metrics" {
                if preview && trajectory[key].is_null() {
                    continue;
                }
                let mut metrics = value.clone();
                for extra in ["extensions", "granular"] {
                    if !trajectory[key][extra].is_null() {
                        metrics[extra] = trajectory[key][extra].take();
                    }
                }
                trajectory[key] = metrics;
            } else {
                trajectory[key] = value.clone();
            }
        }
        Ok(())
    }
}

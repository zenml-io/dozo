//! An external parent is a boundary only until it arrives. Attaching it to a
//! stored tree can make the deepest existing child exceed the nesting limit.
//! This check runs only on new roots and changes to subagent links.

use super::{atif, execute_trace_detail_query, is_root, root_id};
use crate::catalog::Manifest;
use crate::run::{hash_span_id64, load_cols, load_routes};
use crate::store::RunIo;
use crate::{Result, SpanId, TraceId};
use std::collections::{HashMap, HashSet};

pub(super) async fn check_descendants(
    io: &RunIo,
    snap: &Manifest,
    changed: &[TraceId],
    parents: &mut HashMap<TraceId, Option<TraceId>>,
) -> Result<()> {
    // Use the narrow sidecars to locate possible ATIF roots, even if a
    // subagent belongs to another session. Skip pre-tree runs, which predate
    // ATIF. A hash hit is only a candidate, never proof of a link.
    let mut children = HashMap::<u64, Vec<TraceId>>::new();
    let dd = crate::dedup::superseded(io, snap).await?;
    for run in &snap.live_runs {
        let Some(cols) = load_cols(io, run).await? else {
            continue;
        };
        if !cols.has_tree_cols || !cols.span_type_dict.iter().any(|t| t == "agent") {
            continue;
        }
        let mask = dd.mask(run);
        let routes = load_routes(io, run).await?;
        for (tid, intervals) in &routes.traces {
            let hash = hash_span_id64(SpanId(tid.0));
            for &(lo, hi) in intervals {
                for ord in lo..hi.min(cols.parent_hash.len() as u32) {
                    let i = ord as usize;
                    if cols.parent_hash[i] != 0
                        && cols.span_hash[i] == hash
                        && !mask.is_some_and(|m| m.contains(ord))
                    {
                        children.entry(cols.parent_hash[i]).or_default().push(*tid);
                    }
                }
            }
        }
    }

    let mut frontier = changed.to_vec();
    let mut seen: HashSet<_> = changed.iter().copied().collect();
    while let Some(parent) = frontier.pop() {
        let hash = hash_span_id64(SpanId(parent.0));
        for &child in children.get(&hash).into_iter().flatten() {
            if seen.contains(&child) {
                continue;
            }
            if let Some(&known) = parents.get(&child) {
                if known != Some(parent) {
                    continue;
                }
            } else {
                let rows = execute_trace_detail_query(io, snap, child).await?;
                if !rows.iter().any(|s| {
                    is_root(s) && s.parent_span_id == Some(SpanId(parent.0)) && root_id(s).is_ok()
                }) {
                    continue;
                }
                parents.insert(child, Some(parent));
            }
            seen.insert(child);
            frontier.push(child);
        }
    }
    atif::check_depth(parents, atif::MAX_DEPTH)
}

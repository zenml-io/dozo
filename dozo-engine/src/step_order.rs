//! The step order of a trace and its provisional 1-based step numbers. A late span can change
//! these numbers. Use (trace_id, span_id) for durable references.
//!
//! Order: `traj_span::step_sort_key` (`start_time_ms`, then tree depth so a parent comes before
//! its child inside one millisecond, then `span_hash`, the BLAKE3 prefix of the span id that the
//! `cols` sidecar stores), then the span id itself as a last tie-break on a 64-bit hash collision. Every input is span content, never run or file layout, so the numbers are the
//! same before and after compaction and on every read-only replica. `POST /v1/traces/diff`
//! (`step_index` = step - 1), `POST /v1/traces/query` step patterns (`step_match`), and the MCP
//! tools (`dozo_get_trace`, `dozo_get_thread`, `dozo_annotate` with `step`) all use this order.
//! Pattern matching uses the hashes in `cols`; the filter sidecar supplies the returned IDs.

use std::collections::{HashMap, HashSet};

use crate::model::{Span, SpanId};
use crate::run::hash_span_id64;
use crate::traj_span::step_sort_key;

/// Tree depth of every node. `parent[i]` is the index of node i's parent when that parent is
/// among the nodes; `is_root[i]` is true when node i has no parent id at all. A node whose parent
/// id points outside the set starts at depth 1. Every node on a malformed parent cycle gets depth
/// 1 and the nodes leading into the cycle count up from 2, whichever node the walk starts from.
pub(crate) fn tree_depths(parent: &[Option<usize>], is_root: &[bool]) -> Vec<usize> {
    let n = parent.len();
    let mut depths = vec![0usize; n];
    let mut computed = vec![false; n];
    for i in 0..n {
        if computed[i] {
            continue;
        }
        let mut chain = Vec::new();
        let mut cur = i;
        let mut seen = HashSet::new();
        let mut cycle_start: Option<usize> = None;
        let base_depth = loop {
            if computed[cur] {
                break depths[cur];
            }
            if !seen.insert(cur) {
                cycle_start = chain.iter().position(|&n| n == cur);
                break 1;
            }
            chain.push(cur);
            match parent[cur] {
                Some(p) => cur = p,
                None => break if is_root[cur] { 0 } else { 1 },
            }
        };
        if let Some(cs) = cycle_start {
            for &node in &chain[cs..] {
                depths[node] = 1;
                computed[node] = true;
            }
            for (d, &node) in (2..).zip(chain[..cs].iter().rev()) {
                depths[node] = d;
                computed[node] = true;
            }
            continue;
        }
        let mut d = base_depth;
        if let Some(&top) = chain.last() {
            if parent[top].is_some_and(|p| computed[p]) {
                d += 1;
            }
        }
        for &node in chain.iter().rev() {
            depths[node] = d;
            computed[node] = true;
            d += 1;
        }
    }
    depths
}

/// Sort key of one span in step order: `traj_span::step_sort_key`, then the span id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct StepKey {
    pub start_ms: i64,
    pub depth: u32,
    pub hash: u64,
    pub span: u128,
}

impl StepKey {
    fn order(&self) -> ((i64, usize, u64), u128) {
        (step_sort_key(self.start_ms, self.depth as usize, self.hash), self.span)
    }
}

impl Ord for StepKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.order().cmp(&other.order())
    }
}

impl PartialOrd for StepKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The same parent links and start times are available in full and projected trace rows.
pub(crate) type StepFields = (SpanId, Option<SpanId>, i64);

fn fields(s: &Span) -> StepFields {
    (s.span_id, s.parent_span_id, s.start_time_ms)
}

/// Step keys for one trace, aligned with the input rows.
fn keys_of(rows: impl Iterator<Item = StepFields>) -> Vec<StepKey> {
    let rows: Vec<_> = rows.collect();
    let mut id_to_idx = HashMap::with_capacity(rows.len());
    for (i, &(id, _, _)) in rows.iter().enumerate() {
        id_to_idx.entry(id).or_insert(i);
    }
    let parent: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(i, (_, p, _))| p.and_then(|id| id_to_idx.get(&id).copied()).filter(|&j| j != i))
        .collect();
    let is_root: Vec<bool> = rows.iter().map(|(_, p, _)| p.is_none()).collect();
    rows.into_iter()
        .zip(tree_depths(&parent, &is_root))
        .map(|((id, _, start_ms), d)| StepKey {
            start_ms,
            depth: u32::try_from(d).unwrap_or(u32::MAX),
            hash: hash_span_id64(id),
            span: id.0,
        })
        .collect()
}

/// Preserve the HTTP trace's historical (start time, span ID) order while attaching the same
/// 1-based step numbers as the preview, MCP and diff, even when a child sorts before its parent.
pub(crate) fn positions(rows: impl Iterator<Item = StepFields>) -> Vec<u32> {
    let keys = keys_of(rows);
    let mut indices: Vec<_> = (0..keys.len()).collect();
    indices.sort_unstable_by_key(|&i| keys[i]);
    let mut positions = vec![0; keys.len()];
    for (n, i) in indices.into_iter().enumerate() {
        positions[i] = u32::try_from(n + 1).unwrap_or(u32::MAX);
    }
    positions
}

/// One full span numbered in the current snapshot. Use `span.span_id` and
/// `span.trace_id` for durable references. A late span can change the step.
#[derive(Clone, Debug)]
pub struct Step {
    /// 1-based position in step order.
    pub step: u32,
    pub(crate) key: StepKey,
    pub span: Span,
}

impl crate::Dozo {
    /// Full trace in canonical step order, with the same 1-based positions as
    /// previews, pattern witnesses, diffs and MCP. For a small first page
    /// use [`Self::preview_trace`].
    pub async fn trace_steps(&self, trace_id: crate::TraceId) -> crate::Result<Vec<Step>> {
        self.query_trace_detail(trace_id).await.map(into_steps)
    }
}

/// The spans of one trace in step order, numbered from 1.
pub(crate) fn into_steps(spans: Vec<Span>) -> Vec<Step> {
    let keys = keys_of(spans.iter().map(fields));
    let mut rows: Vec<(StepKey, Span)> = keys.into_iter().zip(spans).collect();
    rows.sort_by_key(|(k, _)| *k);
    rows.into_iter()
        .enumerate()
        .map(|(i, (key, span))| Step { step: u32::try_from(i + 1).unwrap_or(u32::MAX), key, span })
        .collect()
}

/// One start position in a trace's step order, shared by full MCP reads and trace previews.
/// An opaque key resumes after the last returned span even if an earlier span arrives later.
pub(crate) struct StepPage<'a> {
    pub rest: &'a [Step],
    query: [u8; 16],
}

impl<'a> StepPage<'a> {
    pub fn new(
        steps: &'a [Step],
        query: &impl serde::Serialize,
        cursor: Option<&str>,
        from_step: Option<u32>,
    ) -> crate::Result<Self> {
        use crate::cursor::{self, CursorKind, CursorPos};
        let query = cursor::query_hash(CursorKind::TraceSteps, query)?;
        let start = match (cursor.filter(|c| !c.is_empty()), from_step) {
            (Some(_), Some(_)) => return Err(crate::DozoError::InvalidInput("pass either cursor or from_step, not both".into())),
            (Some(c), None) => match cursor::decode(CursorKind::TraceSteps, query, c)?.0 {
                CursorPos::Span { a, b, c, span, .. } => {
                    // A late parent can change the anchor's depth. Fall back to the
                    // saved sort key only if the span itself has disappeared.
                    if let Some(i) = steps.iter().position(|s| s.key.span == span) {
                        i + 1
                    } else {
                        let after = (a, b, c, span);
                        steps.partition_point(|s| (s.key.start_ms, i64::from(s.key.depth), s.key.hash, s.key.span) <= after)
                    }
                }
                _ => return Err(cursor::wrong_position()),
            },
            (None, Some(0)) => return Err(crate::DozoError::InvalidInput("from_step is 1-based, for example 1".into())),
            (None, Some(n)) => (n as usize - 1).min(steps.len()),
            (None, None) => 0,
        };
        Ok(Self { rest: &steps[start..], query })
    }

    pub fn next_after(&self, k: usize) -> crate::Result<Option<String>> {
        use crate::cursor::{self, CursorKind, CursorPos};
        if k == 0 || k >= self.rest.len() {
            return Ok(None);
        }
        let key = self.rest[k - 1].key;
        let pos = CursorPos::Span { a: key.start_ms, b: i64::from(key.depth), c: key.hash, span: key.span, trace: 0 };
        cursor::encode(CursorKind::TraceSteps, self.query, 0, pos).map(Some)
    }
}

//! Document-wide checks run before any span reaches Dozo. A bad subagent,
//! truncated step sequence or broken delta invalidates the whole submission.

use std::collections::{HashMap, HashSet};

use atif_json::Value;
use chrono::{DateTime, FixedOffset};

use super::{invalid, trace_id};
use crate::Result;

pub(crate) const MAX_DEPTH: usize = 32;

pub(super) struct Trajectory<'a> {
    pub id: &'a str,
    pub session: Option<&'a str>,
    pub line: usize,
    pub steps: Vec<usize>,
}

#[derive(Default)]
pub(super) struct Layout<'a> {
    pub trajectories: Vec<Trajectory<'a>>,
    pub sessions: HashMap<&'a str, usize>,
    pub session_sizes: HashMap<&'a str, usize>,
    pub document_ext: Vec<usize>,
    pub session_ext: HashMap<&'a str, Vec<usize>>,
    pub trajectory_ext: HashMap<&'a str, Vec<usize>>,
}

pub(super) fn string(v: &Value) -> Result<&str> {
    v.as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid("expected a nonempty string"))
}

fn optional_string(v: &Value) -> Result<Option<&str>> {
    (!v.is_null()).then(|| string(v)).transpose()
}

fn object(v: &Value) -> Result<()> {
    v.is_object()
        .then_some(())
        .ok_or_else(|| invalid("expected an object"))
}

pub(super) fn array(v: &Value) -> Result<&[Value]> {
    match v {
        Value::Null => Ok(&[]),
        Value::Array(values) => Ok(values),
        _ => Err(invalid("expected an array")),
    }
}

/// Proto3 JSON encoders quote int64 fields. Accept only unsigned decimal digits.
pub(super) fn number(v: &Value) -> Result<u64> {
    v.as_u64()
        .or_else(|| {
            let s = v.as_str()?;
            s.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| s.parse().ok())?
        })
        .ok_or_else(|| invalid("expected a nonnegative integer"))
}

fn positive(v: &Value) -> Result<u64> {
    match number(v)? {
        0 => Err(invalid("expected a positive integer")),
        n => Ok(n),
    }
}

fn timestamp(v: &Value) -> Result<Option<DateTime<FixedOffset>>> {
    if v.is_null() {
        return Ok(None);
    }
    DateTime::parse_from_rfc3339(string(v)?)
        .map(Some)
        .map_err(|_| invalid("expected an RFC 3339 timestamp with timezone"))
}

pub(super) fn ms(v: &Value) -> Result<Option<i64>> {
    Ok(timestamp(v)?.map(|t| t.timestamp_millis()))
}

fn check_common(v: &Value) -> Result<()> {
    object(v)?;
    if let (Some(a), Some(b)) = (timestamp(&v["start_time"])?, timestamp(&v["end_time"])?)
        && b < a
    {
        return Err(invalid("end_time precedes start_time"));
    }
    if !v["error"].is_null() {
        object(&v["error"])?;
    }
    check_extensions(v)?;
    for (field, prefix) in [("metrics", ""), ("final_metrics", "total_")] {
        let metrics = &v[field];
        if !metrics.is_null() {
            check_metrics(metrics, prefix)?;
        }
    }
    Ok(())
}

fn check_extensions(v: &Value) -> Result<()> {
    if !v["extensions"].is_null() {
        let map = v["extensions"]
            .as_object()
            .ok_or_else(|| invalid("expected extensions map"))?;
        if map
            .iter()
            .any(|(key, value)| key.trim().is_empty() || !value.is_object())
        {
            return Err(invalid("extensions must map namespaces to objects"));
        }
    }
    Ok(())
}

fn check_model(model: &Value) -> Result<()> {
    if model.is_null() {
        return Ok(());
    }
    object(model)?;
    for key in [
        "name",
        "provider",
        "version",
        "reasoning_effort",
        "identifier",
    ] {
        if !model[key].is_null() && !model[key].is_string() {
            return Err(invalid(&format!("model.{key} must be a string")));
        }
    }
    if !model["parameters"].is_null() {
        object(&model["parameters"])?;
    }
    if !model["reasoning_budget"].is_null()
        && model["reasoning_budget"]
            .as_f64()
            .is_none_or(|n| !n.is_finite() || n < 0.0)
    {
        return Err(invalid("expected a nonnegative model.reasoning_budget"));
    }
    check_extensions(model)
}

fn check_metrics(m: &Value, prefix: &str) -> Result<()> {
    object(m)?;
    let count = |key| {
        let n = &m[format!("{prefix}{key}")];
        (!n.is_null()).then(|| number(n)).transpose()
    };
    let (input, output) = (count("input_tokens")?, count("output_tokens")?);
    let (read, written) = (count("cache_read_tokens")?, count("cache_write_tokens")?);
    if read.is_some() || written.is_some() {
        let cache = read.unwrap_or(0).checked_add(written.unwrap_or(0));
        if !matches!((cache, input), (Some(c), Some(i)) if c <= i) {
            return Err(invalid("cache tokens must be included in input_tokens"));
        }
    }
    if let Some(reasoning) = count("reasoning_tokens")?
        && output.is_none_or(|o| o < reasoning)
    {
        return Err(invalid(
            "reasoning tokens must be included in output_tokens",
        ));
    }
    let cost = &m[format!("{prefix}cost_usd")];
    if !cost.is_null() && cost.as_f64().is_none_or(|n| !n.is_finite() || n < 0.0) {
        return Err(invalid("expected a finite nonnegative cost"));
    }
    Ok(())
}

fn check_content(v: &Value, actions: Option<&HashMap<&str, Option<&str>>>) -> Result<()> {
    for part in array(v)? {
        check_common(part)?;
        let payloads = ["text", "reasoning", "data", "source", "action_id"];
        let mut present = payloads.iter().filter(|&&key| !part[key].is_null());
        let Some(&key) = present.next() else {
            return Err(invalid("missing content payload"));
        };
        if present.next().is_some() {
            return Err(invalid("content part must have one payload"));
        }
        let payload = &part[key];
        match (string(&part["type"])?, key) {
            ("text", "text") if payload.is_string() => {}
            ("reasoning", "reasoning") | ("data", "data") => object(payload)?,
            ("image" | "audio" | "video" | "document", "source") => {
                string(&payload["media_type"])?;
                let uri = optional_string(&payload["uri"])?;
                if let Some(digest) = optional_string(&payload["digest"])? {
                    if !digest.strip_prefix("urn:sha256:").is_some_and(|s| {
                        s.len() == 64
                            && s.bytes()
                                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    }) {
                        return Err(invalid("invalid media digest"));
                    }
                } else if uri.is_none() {
                    return Err(invalid("media source needs a digest or URI"));
                }
            }
            ("action", "action_id") => {
                let id = string(payload)?;
                if !actions.is_some_and(|declared| declared.contains_key(id)) {
                    return Err(invalid(
                        "content action_id must resolve in this step's actions",
                    ));
                }
            }
            _ => return Err(invalid("content type and payload do not match")),
        }
    }
    Ok(())
}

/// Iterative bounded walks handle arbitrary record order and never recurse into
/// user input. An external parent is a boundary, so its child starts at depth 0.
pub(crate) fn check_depth<T: Copy + Eq + std::hash::Hash>(
    parents: &HashMap<T, Option<T>>,
    limit: usize,
) -> Result<()> {
    for &id in parents.keys() {
        let mut seen = HashSet::new();
        let mut current = id;
        while let Some(&Some(parent)) = parents.get(&current) {
            if !parents.contains_key(&parent) {
                break;
            }
            if !seen.insert(current) {
                return Err(invalid("cycle in ATIF lineage"));
            }
            if seen.len() > limit {
                return Err(invalid("ATIF nesting exceeds 32 levels"));
            }
            current = parent;
        }
    }
    Ok(())
}

fn check_step<'a>(step: &'a Value, action_ids: &mut HashSet<&'a str>) -> Result<()> {
    check_common(step)?;
    if !matches!(step["source"].as_str(), Some("user" | "system" | "agent")) {
        return Err(invalid("step.source must be user, system or agent"));
    }
    if let Some(s) = optional_string(&step["agent_name"])? {
        label(s, 128)?;
    }
    check_model(&step["model"])?;
    let mut parents = HashMap::new();
    for a in array(&step["actions"])? {
        check_common(a)?;
        let id = string(&a["action_id"])?;
        if !action_ids.insert(id) {
            return Err(invalid("duplicate action_id within trajectory"));
        }
        label(string(&a["name"])?, 256)?;
        if !a["arguments"].is_null() {
            object(&a["arguments"])?;
        }
        if !a["errored"].is_null() && !a["errored"].is_boolean() {
            return Err(invalid("action.errored must be a boolean"));
        }
        check_model(&a["model"])?;
        check_content(&a["output"], None)?;
        parents.insert(id, optional_string(&a["parent_action_id"])?);
    }
    check_content(&step["content"], Some(&parents))?;
    // Kitaru counts actions from one, unlike trajectories, whose root is zero.
    check_depth(&parents, MAX_DEPTH - 1)
}

fn label(s: &str, limit: usize) -> Result<()> {
    if s.len() > limit {
        return Err(invalid(&format!("label exceeds {limit}-byte limit")));
    }
    Ok(())
}

fn check_steps(rows: &[Value], trajectories: &[Trajectory<'_>]) -> Result<()> {
    let mut covered = HashMap::new();
    for t in trajectories {
        let value = &rows[t.line]["trajectory"];
        if !value["step_count"].is_null() && number(&value["step_count"])? != t.steps.len() as u64 {
            return Err(invalid("step_count does not match serialized steps"));
        }
        let mut action_ids = HashSet::new();
        let mut first = None;
        let mut last = 0u64;
        for &idx in &t.steps {
            let step = &rows[idx]["step"];
            let id = positive(&step["step_id"])?;
            if first.is_some() && last.checked_add(1) != Some(id) {
                return Err(invalid("step_id values must be contiguous and ascending"));
            }
            first.get_or_insert(id);
            last = id;
            check_step(step, &mut action_ids)?;
        }
        if !value["first_step_id"].is_null() && Some(positive(&value["first_step_id"])?) != first {
            return Err(invalid(
                "first_step_id must match the first serialized step",
            ));
        }
        let parent_step = &value["parent_step_id"];
        let inherited = (!parent_step.is_null())
            .then(|| positive(parent_step))
            .transpose()?;
        let mut depth = 0;
        if value["parent_steps_excluded"] == true {
            let parent = value["parent_trajectory_id"]
                .as_str()
                .and_then(|id| covered.get(id));
            let Some(&(parent_last, parent_depth)) = parent else {
                return Err(invalid(
                    "delta trajectory requires its parent earlier in the document",
                ));
            };
            depth = parent_depth + 1;
            if depth > MAX_DEPTH {
                return Err(invalid("delta lineage exceeds 32 levels"));
            }
            let limit = inherited.unwrap_or(parent_last);
            if limit > parent_last || first.is_some_and(|n| n - 1 > limit) {
                return Err(invalid("delta trajectory exceeds inherited parent steps"));
            }
            if first.is_none() {
                last = inherited.unwrap_or(0);
            }
        } else if first.is_some_and(|n| n != 1) {
            return Err(invalid("non-delta trajectories must start at step_id 1"));
        }
        covered.insert(t.id, (last, depth));
    }
    Ok(())
}

pub(super) fn layout(rows: &[Value]) -> Result<Layout<'_>> {
    let header = rows.first().ok_or_else(|| invalid("empty document"))?;
    let meta = &header["meta"];
    if header["type"] != "meta"
        || meta["document_type"] != "trajectories"
        || !meta["schema_version"]
            .as_str()
            .and_then(|v| v.strip_prefix("ATIF-v2."))
            .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(invalid(
            "expected ATIF-v2.x trajectories meta record on line 1",
        ));
    }
    check_common(meta)?;
    timestamp(&meta["create_time"])?;
    let mut layout = Layout::default();
    let mut by_id = HashMap::new();
    let mut parents = HashMap::new();
    let mut trace_ids = HashSet::new();
    for (line, row) in rows.iter().enumerate().skip(1) {
        let kind = string(&row["type"])?;
        if !matches!(
            kind,
            "meta" | "event" | "session" | "trajectory" | "step" | "extension"
        ) {
            // ATIF universal reader rule 4.
            continue;
        }
        let sid = optional_string(&row["session_id"])?;
        let tid = optional_string(&row["trajectory_id"])?;
        if let Some(s) = sid {
            label(s, 256)?;
        }
        match kind {
            "session" => {
                let s = sid.ok_or_else(|| invalid("missing session_id"))?;
                if layout.session_sizes.contains_key(s) || layout.sessions.insert(s, line).is_some()
                {
                    return Err(invalid(
                        "session must be unique and precede its trajectories",
                    ));
                }
                check_common(&row["session"])?;
            }
            "trajectory" => {
                let id = tid.ok_or_else(|| invalid("missing trajectory_id"))?;
                label(id, 4096)?;
                if !trace_ids.insert(trace_id(id)) {
                    return Err(invalid("duplicate trajectory_id or aliased trace_id"));
                }
                if let Some(s) = sid {
                    *layout.session_sizes.entry(s).or_default() += 1;
                }
                let t = &row["trajectory"];
                check_common(t)?;
                label(string(&t["agent"]["name"])?, 128)?;
                check_extensions(&t["agent"])?;
                check_model(&t["agent"]["model"])?;
                let parent = optional_string(&t["parent_trajectory_id"])?;
                if parent.is_some_and(|p| trace_id(p) == trace_id(id)) {
                    return Err(invalid("trajectory cannot be its own parent"));
                }
                if !t["parent_steps_excluded"].is_null() && !t["parent_steps_excluded"].is_boolean()
                {
                    return Err(invalid("parent_steps_excluded must be a boolean"));
                }
                let subagent = optional_string(&t["parent_reason"])? == Some("subagent");
                parents.insert(id, if subagent { parent } else { None });
                by_id.insert(id, layout.trajectories.len());
                layout.trajectories.push(Trajectory {
                    id,
                    session: sid,
                    line,
                    steps: Vec::new(),
                });
            }
            "step" => {
                let idx = tid
                    .and_then(|id| by_id.get(id))
                    .ok_or_else(|| invalid("step needs an earlier trajectory record"))?;
                let t = &mut layout.trajectories[*idx];
                if sid.is_some() && sid != t.session {
                    return Err(invalid("step session_id must match trajectory"));
                }
                t.steps.push(line);
            }
            "extension" => {
                string(&row["extension"]["namespace"])?;
                object(&row["extension"]["data"])?;
                if let Some(id) = tid {
                    layout.trajectory_ext.entry(id).or_default().push(line);
                } else if let Some(s) = sid {
                    layout.session_ext.entry(s).or_default().push(line);
                } else {
                    layout.document_ext.push(line);
                }
            }
            _ => return Err(invalid("unexpected meta or event in trajectories document")),
        }
    }
    if layout
        .trajectory_ext
        .keys()
        .any(|id| !by_id.contains_key(id))
        || layout
            .sessions
            .keys()
            .chain(layout.session_ext.keys())
            .any(|s| !layout.session_sizes.contains_key(s))
    {
        return Err(invalid("session or extension has no matching trajectory"));
    }
    check_depth(&parents, MAX_DEPTH)?;
    check_steps(rows, &layout.trajectories)?;
    Ok(layout)
}

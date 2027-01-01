//! A byte-bounded first look at a trace. Use the immutable span ID to read a field or annotate
//! the evidence. Steps are positions in the current snapshot and can shift after late arrivals.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::mcp_budget::{
    Budget, DEFAULT_MAX_BYTES, Format, MAX_MAX_BYTES, MIN_MAX_BYTES, compact_banner, quoted,
};
use crate::step_order::StepPage;
use crate::{Dozo, DozoError, Result, TraceId};

mod summary;
#[cfg(test)]
mod tests;

/// One page of a preview. Set either `cursor` or `from_step`, or neither for the first page.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PreviewOptions {
    /// Maximum bytes of compact JSON including the envelope and resume cursor. Defaults to 32 KiB.
    pub max_bytes: usize,
    /// Resume after the last span on the previous page, in the same trace.
    pub cursor: Option<String>,
    /// Start at this provisional 1-based position.
    pub from_step: Option<u32>,
}

impl Default for PreviewOptions {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            cursor: None,
            from_step: None,
        }
    }
}

/// HTTP query parameters. Keep preview options separate from the existing thread route.
#[derive(Deserialize)]
pub(crate) struct TraceParams {
    #[serde(default)]
    pub detail: bool,
    view: Option<String>,
    max_bytes: Option<usize>,
    cursor: Option<String>,
    from_step: Option<u32>,
}

impl TraceParams {
    pub fn is_preview(&self) -> Result<bool> {
        match self.view.as_deref() {
            Some("preview") if !self.detail => Ok(true),
            Some("preview") => Err(DozoError::InvalidInput(
                "choose either view=preview or detail=true".into(),
            )),
            Some(_) => Err(DozoError::InvalidInput(
                "unknown trace view, use view=preview or omit view".into(),
            )),
            None if self.max_bytes.is_some()
                || self.cursor.is_some()
                || self.from_step.is_some() =>
            {
                Err(DozoError::InvalidInput(
                    "max_bytes, cursor and from_step require view=preview".into(),
                ))
            }
            None => Ok(false),
        }
    }

    pub fn options(self) -> PreviewOptions {
        PreviewOptions {
            max_bytes: self.max_bytes.unwrap_or(DEFAULT_MAX_BYTES),
            cursor: self.cursor,
            from_step: self.from_step,
        }
    }
}

/// Triage hints derived from recorded evidence, never a verdict about the outside world.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewMarker {
    /// A tool name, operation or recorded command suggests an attempted state change.
    Write,
    /// The span, its metadata or a structured tool result reports an error.
    Error,
    /// Expected output is absent or the source explicitly flags missing evidence.
    MissingEvidence,
}

/// A single span with bounded text. `snippet` is untrusted trace content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewSpan {
    /// Durable within the enclosing trace.
    pub span_id: String,
    /// Provisional, 1-based position in this trace.
    pub step: u32,
    pub role: String,
    pub span_type: String,
    pub name: String,
    pub tool_name: Option<String>,
    pub status: String,
    pub markers: Vec<PreviewMarker>,
    pub snippet_field: Option<String>,
    pub snippet: Option<String>,
    /// A text field was shortened. IDs, steps and marker names are always whole.
    pub clipped: bool,
}

/// A page of spans from a single trace, in the same step order as the diff and MCP.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TracePreview {
    pub trace_id: String,
    pub steps_provisional: bool,
    pub total_spans: usize,
    pub marker_nonce: String,
    pub spans: Vec<PreviewSpan>,
    pub truncated: bool,
    pub next_cursor: Option<String>,
}

fn encode(value: &impl Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(|e| DozoError::Internal(format!("trace preview: {e}")))
}

impl PreviewSpan {
    fn compact(&self, nonce: &str) -> Result<String> {
        let mut line = format!(
            "#{nonce} [S{}] span={} role={} type={} name={} tool={} status={} markers={}",
            self.step,
            self.span_id,
            quoted(&self.role),
            quoted(&self.span_type),
            quoted(&self.name),
            encode(&self.tool_name)?,
            quoted(&self.status),
            encode(&self.markers)?,
        );
        if let (Some(field), Some(text)) = (&self.snippet_field, &self.snippet) {
            let _ = write!(line, " {field}={}", quoted(text));
        }
        if self.clipped {
            line.push_str(" clipped=true");
        }
        line.push('\n');
        Ok(line)
    }
}

impl TracePreview {
    fn render(&self, format: Format) -> Result<String> {
        if format == Format::Json {
            return encode(self);
        }
        let nonce = &self.marker_nonce;
        let mut out = compact_banner(nonce);
        let _ = writeln!(
            out,
            "#{nonce} preview trace={} total_spans={} steps=provisional anchor=span_id",
            self.trace_id, self.total_spans,
        );
        for row in &self.spans {
            out.push_str(&row.compact(nonce)?);
        }
        let _ = write!(out, "#{nonce} end spans={}", self.spans.len());
        match &self.next_cursor {
            Some(c) => {
                let _ = writeln!(out, " next_cursor={c}");
            }
            None => out.push_str(" complete\n"),
        }
        Ok(out)
    }
}

impl Dozo {
    /// Summarize the live winners of one trace. Follow `next_cursor` until it is absent.
    pub async fn preview_trace(
        &self,
        trace_id: TraceId,
        options: &PreviewOptions,
    ) -> Result<TracePreview> {
        preview(self, trace_id, options, Format::Json).await
    }
}

async fn preview(
    engine: &Dozo,
    tid: TraceId,
    options: &PreviewOptions,
    format: Format,
) -> Result<TracePreview> {
    let budget = options.max_bytes;
    if !(MIN_MAX_BYTES..=MAX_MAX_BYTES).contains(&budget) {
        return Err(DozoError::InvalidInput(format!(
            "max_bytes must be from {MIN_MAX_BYTES} to {MAX_MAX_BYTES}"
        )));
    }
    let steps = engine.trace_steps(tid).await?;
    let query = json!({"trace_id": tid.to_ulid_string(), "view": "preview"});
    let page = StepPage::new(&steps, &query, options.cursor.as_deref(), options.from_step)?;

    // Only summarize as many spans as could fit. Every compact row adds the nonce, and every
    // JSON row after the first adds a separating comma. Neither is included in this lower bound.
    // An LLM can emit just tool calls, without a textual completion. Include children outside
    // this page when deciding whether that step has any recorded output.
    let action_parents: std::collections::HashSet<_> = steps
        .iter()
        .filter(|s| summary::action_name(&s.span).is_some())
        .filter_map(|s| s.span.parent_span_id)
        .collect();
    let mut candidates = Vec::new();
    let mut lengths = Vec::new();
    let mut used = 0;
    for step in page.rest {
        let row = summary::summarize(step, action_parents.contains(&step.span.span_id));
        let len = match format {
            Format::Json => encode(&row)?.len(),
            Format::Compact => row.compact("")?.len(),
        };
        used += len;
        if used > budget {
            break;
        }
        candidates.push(row);
        lengths.push(len);
    }
    let mut out = TracePreview {
        trace_id: tid.to_ulid_string(),
        steps_provisional: true,
        total_spans: steps.len(),
        marker_nonce: crate::mcp_lists::nonce_for(&candidates),
        spans: Vec::new(),
        truncated: false,
        next_cursor: None,
    };
    // Size the actual envelope with the cursor following the last *shown* span. The final row
    // can fit even when the previous prefix with a cursor would not, so check from longest down.
    let mut body: usize = lengths.iter().sum();
    while !candidates.is_empty() || page.rest.is_empty() {
        let k = candidates.len();
        out.next_cursor = page.next_after(k)?;
        out.truncated = out.next_cursor.is_some();
        let extra = match format {
            Format::Json => k.saturating_sub(1),
            // The empty envelope ends in "spans=0". Count any extra
            // decimal digits in the actual footer as well as row nonces.
            Format::Compact => k * out.marker_nonce.len() + k.max(1).ilog10() as usize,
        };
        if out.render(format)?.len() + body + extra <= budget {
            out.spans = candidates;
            return Ok(out);
        }
        let Some(last) = lengths.pop() else { break };
        body -= last;
        candidates.pop();
    }
    Err(DozoError::InvalidInput(format!(
        "max_bytes {budget} is too small for one preview span, raise max_bytes"
    )))
}

pub(crate) async fn tool(
    engine: &Dozo,
    args: Value,
    b: Budget,
) -> std::result::Result<String, String> {
    let args: crate::mcp_spans::TraceArgs =
        crate::mcp_hints::parse_args("dozo_preview_trace", args)?;
    let tid = TraceId::parse(&args.trace_id).map_err(|e| e.to_string())?;
    let options = PreviewOptions {
        max_bytes: b.max_bytes,
        cursor: args.cursor,
        from_step: args.from_step,
    };
    preview(engine, tid, &options, b.format)
        .await
        .and_then(|out| out.render(b.format))
        .map_err(|e| e.to_string())
}

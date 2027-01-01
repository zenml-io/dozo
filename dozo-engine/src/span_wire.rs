//! JSON-safe wire form of one full span (`dozo_get_trace`, `/v1/changes`, JSONL export).

use serde::{Deserialize, Serialize};

use crate::model::{Span, SpanId};

/// JSON-safe span wire representation using ULID strings for `trace_id`/`span_id`/`parent_span_id`
/// (avoids `u128` overflow in `serde_json::Value` and JS/jq/pandas float precision loss).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpanDetailWireOut {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub thread_id: String,
    pub turn_index: i32,
    pub agent: String,
    pub name: String,
    pub span_type: String,
    pub status: String,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub tool_name: Option<String>,
    pub start_time_ms: i64,
    pub end_time_ms: i64,
    pub arrival_time_ms: i64,
    pub input_tokens: i32,
    pub output_tokens: i32,
    pub cost_usd: f64,
    pub prompt: Option<String>,
    pub completion: Option<String>,
    pub tool_io_text: Option<String>,
    pub attributes_json: String,
}

impl From<Span> for SpanDetailWireOut {
    fn from(s: Span) -> Self {
        Self {
            trace_id: s.trace_id.to_ulid_string(),
            span_id: s.span_id.to_ulid_string(),
            parent_span_id: s.parent_span_id.map(SpanId::to_ulid_string),
            thread_id: s.thread_id.0,
            turn_index: s.turn_index,
            agent: s.agent,
            name: s.name,
            span_type: s.span_type,
            status: s.status,
            model: s.model,
            provider: s.provider,
            tool_name: s.tool_name,
            start_time_ms: s.start_time_ms,
            end_time_ms: s.end_time_ms,
            arrival_time_ms: s.arrival_time_ms,
            input_tokens: s.input_tokens,
            output_tokens: s.output_tokens,
            cost_usd: s.cost_usd,
            prompt: s.prompt,
            completion: s.completion,
            tool_io_text: s.tool_io_text,
            attributes_json: s.attributes_json,
        }
    }
}

/// One NDJSON row from a trace or thread read. Use `TraceRow<TraceSpanWireOut>`
/// for the default view and `TraceRow<SpanDetailWireOut>` for `?detail=true`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TraceRow<T> {
    /// Provisional 1-based position. Omitted on thread reads, which may show
    /// only part of a trace, and by older servers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<u32>,
    /// Keep `span.trace_id` and `span.span_id` as the durable reference.
    #[serde(flatten)]
    pub span: T,
}

pub(crate) fn wire_rows<S, W>(
    spans: Vec<S>,
    trace: bool,
    fields: fn(&S) -> crate::step_order::StepFields,
    encode: fn(S) -> W,
) -> impl Iterator<Item = TraceRow<W>> {
    let steps = trace.then(|| crate::step_order::positions(spans.iter().map(fields)));
    spans.into_iter().enumerate().map(move |(i, span)| TraceRow {
        step: steps.as_ref().map(|pos| pos[i]),
        span: encode(span),
    })
}

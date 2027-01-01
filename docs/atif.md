# ATIF v2 in Dozo

Send a consolidated `.atif.jsonl` file or an ordered chunk of a live `.atif-e.jsonl` stream to `POST /v1/ingest/atif`. The same endpoint accepts a [Kitaru Harbor bundle](#harbor-trials). Dozo stores the trace as ordinary spans, so search, annotations, retention and deletion work on the same rows as OTLP.

## Import, inspect and export

Start a local writer with `dozo --data-dir ./traces --listen 127.0.0.1:18095`. With authentication enabled, use an `ingest` token on the first request and a `read` token on the other two. The Bash example below uses an open loopback listener, jq and curl with `%header` support.

```bash
set -euo pipefail
base=http://127.0.0.1:18095
curl -fsS "$base/v1/ingest/atif" -H 'Content-Type: application/x-ndjson' \
  --data-binary @session.atif.jsonl > receipt.json
id=$(jq -r '.trace_ids | first(.[])' receipt.json)
curl -fsS "$base/v1/traces/$id?view=preview&max_bytes=8192" | jq .

cursor=''
part=1
while true; do
  cursor=$(
    jq --arg cursor "$cursor" \
      '{format:"atif2",trace_ids:(.trace_ids | keys),cursor:$cursor}' receipt.json |
      curl -fsS "$base/v1/export" -H 'Content-Type: application/json' \
        --data-binary @- -o "restored-$part.atif.jsonl" \
        --write-out '%header{x-dozo-next-cursor}'
  )
  [ -n "$cursor" ] || break
  part=$((part + 1))
done
```

The receipt adds `trace_ids` to the usual commit fields. It maps original ATIF trajectory IDs to Dozo ULIDs. Use the ULID for trace APIs. An `atif2` export accepts either spelling. Select the IDs from the receipt when the store also contains non-ATIF traces. Each `restored-*.atif.jsonl` is an independent document with its own header. Keep the files separate.

### Stable references

| ATIF | Dozo |
| --- | --- |
| `session_id` | `thread_id`. Without a session, the thread is `thread-<trace ULID>`. |
| `trajectory_id` | `trace_id`. A canonical ULID or 32-digit hex ID keeps its 128 bits. Other IDs get a deterministic hash. The original string stays in `atif.trajectory_id`. |
| Trajectory | One root agent span whose `span_id` equals the trace ID, including empty trajectories. |
| `parent_reason: "subagent"` | The root's `parent_span_id` points to the parent trajectory's root. `attr.atif.parent_trajectory_id` holds the original parent ID. Other fork reasons retain their metadata without creating a subagent edge. |
| Step | A span keyed by the opening event ID, or by `step_id` when there are no events. Its `turn_index` holds the ATIF step ID. |
| Action | A span keyed by `action_id` within the trajectory. The parent is the enclosing step or its parent action. |

Dozo rejects cycles and subagent chains deeper than 32 links. A parent outside the known graph is a boundary. When it arrives later, Dozo also checks the depth of children already stored, even across sessions. This requires inspecting narrow run indexes when a root or parent link changes.

A Dozo step such as `[S4]` counts **all** the trace's spans, including the root and individual actions. It can change if a late span sorts earlier. Save `(trace_id, span_id)` for evidence, annotations and follow-up reads. See [step numbers](reference.md#step-numbers) and the [preview workflow](mcp.md#preview-a-trace).

## Live event chunks

Send the events header and first trajectory together. If the file starts with a session patch, include the first trajectory for that session in the first request. Later requests can start directly with an event. Complete records are separated by newlines. A file ending midway through a JSON value reports `incomplete_final_line: true` when Dozo accepts the complete prefix. Resend the last event in full. Malformed complete records fail the request.

Dozo derives step and model-call counts and elapsed time for live trajectories, even when the producer omits token usage. A missing call cost prevents a derived total cost. Explicit trajectory totals take precedence.

A retry can overlap the last chunk. An identical event replay adds zero spans. Reusing an event ID with different content in the same scope fails the whole request. Use a new event ID for a new slice of a response or an update to an existing action. An action marker waiting for a standalone declaration stays in the live history until the declaration arrives.

Dozo replays the stored event history for the affected trajectories and sessions, folds the events into steps and actions, and publishes changed spans in one ordinary ingest batch. Later arrivals win for the same `(trace_id, span_id)`. The replay data lives on the relevant spans in `attributes_json.atif.live` and survives compaction and restart. A rewind can move a turn to a branch. Its old anchor becomes a payload-free `branch` span with `status: "moved"` and `atif.moved_to` identifying the destination. Only the destination contributes the turn to ATIF export.

Live updates serialize with compaction, retention and deletion. They can read more than the incoming chunk, especially for long sessions. The decompressed request, loaded replay history and expanded span batch each have a 256 MiB limit. Start a new trajectory or session before growing past the applicable limit. A consolidated upload cannot subsequently receive live event patches.

## What round-trips

Full consolidated export preserves [ATIF v2](https://atif.harborframework.com/spec/v2.0) record order within a document, original IDs, subagent lineage, extension data, reasoning, action payloads and media references. It preserves JSON values, including high-precision extension numbers. Whitespace, object key order and the spelling of schema-defined integers can change. Dozo accepts quoted integer fields and emits JSON numbers. It never fetches referenced media.

`attributes_json.atif` exposes fields such as `reasoning_content`, `extensions`, `media_refs` and `step_id` when present. `atif.wire` stores the source records alongside their projections. Action payloads live on their own spans. A live export produces consolidated trajectories. It preserves event transport extensions as scoped `io.zenml.dozo.atif.event` records with the original event ID.

ATIF exports always page, even when the first request omits `cursor`. Select by `trace_ids` or `q`, or omit both to select all traces. The default limit is 500 trajectories per page. Follow `X-Dozo-Next-Cursor` with the same request and the returned cursor until that header is absent. Each page has its own header. Pages can materialize inherited steps if the delta parent is outside the selection. When merging uploads, Dozo scopes distinct source headers and conflicting session snapshots with `io.zenml.dozo.atif.source` records. A partial selection omits session totals it cannot substantiate. An incomplete trajectory, a deleted dependency or a non-ATIF trace fails export. Per-page limits are 2,000 traces, 50,000 spans and 64 MiB.

## Harbor trials

A JSON object may contain `records` and `harbor_result`, or `trajectories` with an array of such objects. Each `records` array is one complete ATIF v2 document. Dozo keeps the cleaned outcome in the `io.zenml.dozo.harbor` extension, the full cleaned `harbor.verifier_result` on the trajectory root, and scalar fields on all its spans.

By default, runs containing Harbor results expose four nullable DuckDB columns. An explicit `--promote-attr` list replaces these defaults. To combine them with custom columns, include `harbor.task_name:string,harbor.trial_id:string,harbor.reward:f64,harbor.passed:bool` in the list. An explicit pass flag wins. When it is absent, only binary rewards of 0 or 1 imply a pass or failure.

```sql
SELECT trace_id, "attr.harbor.task_name", "attr.harbor.trial_id",
       "attr.harbor.reward", "attr.harbor.passed"
FROM dozo_spans
WHERE span_id = trace_id AND "attr.harbor.trial_id" IS NOT NULL;
```

The importer allowlists Harbor outcome fields, drops configuration and raw agent results, and removes known credential keys, authorization values and credential-bearing URLs from Harbor metadata before storage and export. It preserves ordinary prompt text, tool arguments, media references and unrelated extensions. Redact secrets embedded in those fields at the producer.

## Embed the Rust engine

Use `dozo-engine` as a Cargo dependency. Pin the full revision containing the API you tested and commit the consumer's `Cargo.lock`.

```toml
[dependencies]
dozo-engine = { git = "https://github.com/zenml-io/dozo", rev = "<full-commit-id>" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

```rust
use dozo_engine::{Config, Dozo, ExportFormat, ExportRequest, PreviewOptions, Result, atif};
use std::sync::Arc;

async fn inspect(document: Vec<u8>, trajectory_id: &str) -> Result<Vec<u8>> {
    let store = Arc::new(Dozo::open(Config {
        data_dir: Some("./traces".into()),
        ..Config::default()
    }).await?);
    let result = async {
        store.ingest_atif(document).await?;
        let id = atif::trace_id(trajectory_id);
        let preview = store.preview_trace(id, &PreviewOptions::default()).await?;
        for span in preview.spans {
            println!("[S{}] {} {}", span.step, span.span_id, span.status);
        }
        let request = ExportRequest::for_traces([id], ExportFormat::Atif2);
        Ok(store.export_page(&request).await?.bytes)
    }.await;
    store.shutdown().await;
    result
}
```

The private ATIF codec pins a [second build of upstream `serde_json`](https://github.com/serde-rs/json/commit/20572a6d066958542d79cdd6cf1a7cd9f0c8e1f8). Its lossless number mode changes how Serde decodes flattened and untagged decimal fields. Using a separate source keeps that mode out of your application's registry dependency. Allow the Git checkout when populating a build cache, or vendor the locked dependencies for offline builds.

In a service, share the same `Arc<Dozo>` across requests and call `shutdown()` on exit. `engine` opens the store, `model` defines requests and spans, `wire` decodes OTLP and JSON, and `atif` exposes stateless consolidated import and export. `Dozo::trace_steps` returns full spans in the same order as previews. To decode HTTP trace rows with the same anchors, use `model::TraceRow<model::TraceSpanWireOut>` or `model::TraceRow<model::SpanDetailWireOut>` for `?detail=true`. For more than one trajectory, pass each `ExportPage::next_cursor` back as `request.cursor` until it is `None`. The `sql` feature is optional. For containers, use one writer per store. A local `data_dir` needs a persistent volume and exclusive access. See [operations](operations.md) for S3 writers, replicas and graceful shutdown.

For remote clients use `server::serve` with `auth::AuthConfig`, or pass an authenticator configured for the actual listener to `server::router_with_auth`. The convenience `server::router` assumes loopback, and `mcp::handle_rpc_value` grants admin access. Reserve both for trusted local callers. If your application dispatches MCP requests itself, authenticate the caller and pass the verified role to `mcp::handle_rpc_value_with_access`.

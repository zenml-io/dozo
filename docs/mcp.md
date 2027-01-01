# Connect coding agents over MCP

Dozo ships with a built-in Model Context Protocol (MCP) JSON-RPC 2.0 server (`2024-11-05`) that exposes 19 tools (20 with `--features sql`) to coding and debugging agents. Every tool keeps its answer within a byte budget (`max_bytes`), so one huge trace cannot flood an agent's context.

You can run MCP in two modes:

- **Stdio mode (`--mcp-stdio`)** for local coding agents such as Claude Code, Cursor, and Codex.
- **HTTP mode (`POST /mcp`)** against a running Dozo HTTP server.

## Choose stdio or HTTP

Use **`--mcp-stdio --read-only`** when a coding agent runs on the same machine as your `--data-dir` folder or S3 credentials, and you do not want to expose a separate MCP port.

Use **`POST /mcp`** when your team already runs a shared Dozo HTTP server and you want agents to query it over the network (with a `read` token, an `annotate` token to also write annotations, a `rules` token to also change saved rules, or an `admin` token for both).

> **Important for `--data-dir` users:** Dozo acquires an exclusive lock (`.dozo.lock`) in `--data-dir` for writers. If a Dozo HTTP server is already writing to `./traces`, always pass `--read-only` to `--mcp-stdio`. Without `--read-only`, the MCP process fails fast with a lock conflict.

## Configure stdio MCP

### Claude Code

Add a project or user MCP server entry in `.mcp.json` (or `~/.claude.json`):

```json
{
  "mcpServers": {
    "dozo": {
      "command": "/absolute/path/to/dozo",
      "args": ["--mcp-stdio", "--read-only", "--data-dir", "/absolute/path/to/traces"]
    }
  }
}
```

To point stdio MCP at an S3 bucket instead of a local folder, omit `--data-dir` and pass S3 flags or environment variables:

```json
{
  "mcpServers": {
    "dozo": {
      "command": "/absolute/path/to/dozo",
      "args": [
        "--mcp-stdio",
        "--read-only",
        "--s3-endpoint", "https://s3.us-east-1.amazonaws.com",
        "--s3-bucket", "my-dozo-traces",
        "--s3-prefix", "prod",
        "--disk-cache-dir", "/tmp/dozo-mcp-cache"
      ],
      "env": {
        "DOZO_S3_REGION": "us-east-1",
        "DOZO_S3_ACCESS_KEY": "...",
        "DOZO_S3_SECRET_KEY": "..."
      }
    }
  }
}
```

### Cursor

Add the same `mcpServers` block to `.cursor/mcp.json` in your repository or `~/.cursor/mcp.json`.

### Codex

Register Dozo in `~/.codex/config.toml`:

```toml
[mcp_servers.dozo]
command = "/absolute/path/to/dozo"
args = ["--mcp-stdio", "--read-only", "--data-dir", "/absolute/path/to/traces"]
```

### Note on writing annotations over stdio

A `--read-only` MCP process rejects `dozo_annotate` because it cannot write to `CURRENT`. If you want an agent to write annotations while a Dozo HTTP server is also running, send MCP requests to the HTTP server's `POST /mcp` endpoint instead of starting a second writer.

All Dozo log output goes to `stderr`, so `--mcp-stdio` JSON-RPC frames on `stdout` stay clean.

## Call MCP over HTTP (`POST /mcp`)

Any running Dozo HTTP server serves MCP JSON-RPC 2.0 on `POST /mcp`:

```bash
# List available tools (drop the Authorization header on an open loopback server)
curl -s http://127.0.0.1:18095/mcp \
  -H "Authorization: Bearer $DOZO_READ_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'

# Call dozo_aggregate
curl -s http://127.0.0.1:18095/mcp \
  -H "Authorization: Bearer $DOZO_READ_TOKEN" \
  -H 'content-type: application/json' \
  -d '{
    "jsonrpc": "2.0",
    "id": 2,
    "method": "tools/call",
    "params": {
      "name": "dozo_aggregate",
      "arguments": {
        "grain": "traces",
        "group_by": ["agent"],
        "sort_by": "error_rate"
      }
    }
  }'
```

### Tokens on HTTP `/mcp`

Dozo enforces tokens on `POST /mcp` whenever it listens off loopback or any token is configured (see [Lock down authentication](operations.md#lock-down-authentication)):

- Every MCP call, including `initialize` and `tools/list`, needs a `read`, `annotate`, `rules` or `admin` token. No token gets HTTP `401`; an `ingest` token gets HTTP `403`.
- The read tools (every tool except the four below) work with any of those four tokens.
- `dozo_annotate` writes, so it needs an `annotate` or `admin` token. With a `read` or `rules` token it returns an MCP tool error (`isError: true`).
- `dozo_save_rule`, `dozo_delete_rule` and `dozo_backfill_rule` change rules or write verdicts, so they need a `rules` or `admin` token. With a `read` or `annotate` token they return an MCP tool error. `dozo_list_rules` and `dozo_dry_run_rule` only need `read`.
- On a loopback listener with no tokens configured, everything is allowed without a token.

Most MCP clients that connect over HTTP accept headers in their server entry, for example `"headers": { "Authorization": "Bearer <token>" }`. Give each agent its own named token in `--tokens-file` so the access log shows which agent read which trace. Stdio MCP (`--mcp-stdio`) needs no token: it runs as your local user with direct storage access.

## Available MCP tools

| Tool | What it does |
| :--- | :--- |
| `dozo_stats` | Returns live engine generation, run counts, total rows, storage bytes, and cache metrics. |
| `dozo_search` | Runs `POST /v1/search` queries (text, phrases, wildcards, boolean logic, metadata ranges, `attr.*`, `score.*`, `label.*`). Pass `cursor` (the previous `next_cursor`) to page through every hit, or `sample: { n, seed }` for a repeatable random sample of matching traces. |
| `dozo_aggregate` | Computes grouped and time-bucketed rollups across `spans`, `traces`, or `threads` with error rates, p50/p95/p99 latency, tokens, cost, and average scores. |
| `dozo_query_traces` | Finds agent failure patterns without reading Parquet: hidden child tool errors, tool retry loops, stuck growing-token streaks, ordering violations, ordered step patterns (`step_pattern`: retries, loops, missing steps), handoff depth, cost thresholds, and open/idle in-flight traces. Pass `cursor` to fetch the next page. |
| `dozo_query_threads` | Finds frustrated multi-turn conversations (repeated user prompts, sessions ending after an error) and filters threads by annotation scores or labels. Pass `cursor` to fetch the next page. |
| `dozo_changes` | Resumable change feed (`GET /v1/changes`): committed spans after `after`, in commit order, with full content. Pass `next_position` back as `after`; `settled_for_ms` returns only traces whose newest span was ingested at least that long ago. |
| `dozo_preview_trace` | [Preview every span](#preview-a-trace) with immutable IDs, provisional steps, role, tool, status, markers and short snippets. Supports `cursor` or `from_step`, `format` and `max_bytes`. |
| `dozo_get_trace` | Fetches the spans of one `trace_id` in step order, each with `span_id` and a provisional `step` number (`[S1]`, `[S2]`, ...), plus attached annotations. Long fields are cut with a notice that says how to fetch the rest; when spans run out of room the answer ends with `next_cursor`. `from_step` starts at a given step. |
| `dozo_get_thread` | Rebuilds one multi-turn conversation in turn order, each span with its trace's step number, plus its annotations. Same budget and cursor behaviour as `dozo_get_trace`. |
| `dozo_get_span_field` | Reads a byte range of one text field (`prompt`, `completion`, `tool_io_text`, `attributes_json`) of one span, by `span_id` or `step`. Use it to fetch what a cut notice left out; follow `next_offset` until it is `null`. |
| `dozo_diff_traces` | Compares two traces step by step and returns the first divergence step, tool additions/removals, and latency, token, and cost deltas. With `align: true` it aligns the two step lists first and reports what kind of divergence came first (`missing_step`, `extra_step`, `different_tool`, `status_changed`, `input_changed`, ...) plus a compact edit script. |
| `dozo_trace_variants` | Groups traces by the order of their steps (`POST /v1/traces/variants`): one row per distinct sequence of tool names, span types, or span names, with `trace_count`, `share`, `error_rate`, `p50_duration_ms`, `avg_cost_usd`, and example trace IDs. `rename_rules` clean noisy names, `collapse_repeats` turns `A, A, A` into `A+` (escaping literal `+`/`\`), and `reference_sequence` or `reference_trace_id` lists traces ordered by where they first leave that path. Reads only sidecars for grouping (only verifying a quoted phrase in `q` can read Parquet text columns). |
| `dozo_annotate` | Attaches a score, label, or comment to a trace, span, or thread (requires a writable engine and an `annotate` or `admin` token on HTTP `/mcp`). Target one span with `span_id`, or with `trace_id` + `step`. |
| `dozo_list_rules` | Lists saved rules, or one rule by `name`. See [Check every new trace with saved rules](querying.md#check-every-new-trace-with-saved-rules). |
| `dozo_dry_run_rule` | Shows what a saved rule (`name`) or an unsaved definition (`rule`) would decide over a time window, with the violating step and span id. Writes nothing. |
| `dozo_save_rule` | Creates or replaces a saved rule (`rules` or `admin`). A changed definition bumps its version. `backfill: true` also judges existing traces right away (continue with `dozo_backfill_rule`). |
| `dozo_delete_rule` | Deletes a saved rule (`rules` or `admin`). Verdicts it already wrote stay. |
| `dozo_backfill_rule` | Judges a saved rule over existing traces or threads in a window and writes the verdicts (`rules` or `admin`). Pass `next_cursor` back as `cursor` to continue. |
| `dozo_duckdb_view_sql` | Returns `CREATE OR REPLACE VIEW` SQL for `dozo_spans`, `dozo_traces`, `dozo_threads`, and `dozo_annotations` (with a DuckDB HTTP secret placeholder for the token when `source` is `http` and tokens are enforced). |
| `dozo_sql` | Only in builds with `--features sql`. Runs one read-only SQL `SELECT` (`POST /v1/sql`) over `dozo_spans`, `dozo_traces`, `dozo_threads` and `dozo_annotations`, for joins, window functions, `HAVING` and computed columns the typed tools cannot express. Rows stop at `limit` (max 1000) or `max_bytes`; send the same `sql` with `next_cursor` for more. `format: "compact"` returns a tab-separated table whose NULLs are a bare `\N`. See [Run SQL inside Dozo](querying.md#run-sql-inside-dozo-with-post-v1sql) for the dialect. |

## Keep answers within a byte budget

An agent has a fixed amount of context, and spans vary from 100 bytes to several megabytes. Every MCP tool therefore takes `max_bytes`, and the tool's text answer is never longer than that:

- **Lists stop early and hand back a cursor.** `dozo_preview_trace`, `dozo_get_trace`, `dozo_get_thread`, `dozo_search`, `dozo_query_traces`, `dozo_query_threads`, `dozo_aggregate`, `dozo_diff_traces` and `dozo_sql` add items until the next one would not fit, then return `next_cursor` (`dozo_changes` returns `next_position`). Send the same call with that cursor to get the rest. Following the cursors returns every span or hit exactly once. The default is `32768` bytes (about 8,000 tokens) for these tools and for `dozo_get_span_field`, `dozo_trace_variants`, `dozo_list_rules` and `dozo_dry_run_rule`; `dozo_stats`, `dozo_annotate`, `dozo_save_rule`, `dozo_delete_rule`, `dozo_backfill_rule` and `dozo_duckdb_view_sql` default to `4194304`, so a write never reports a shortened result. A `dozo_list_rules` or `dozo_dry_run_rule` answer over budget is shortened with marked notices (lower the dry run's `limit` or raise `max_bytes` to see every item); the rule tools have no cursor of their own except `dozo_backfill_rule`'s `next_cursor`. The range is `1024` to `4194304`. `max_bytes` bounds the tool's text answer (`content[0].text`), errors included; the JSON-RPC envelope around it adds a few dozen bytes. When an answer cannot be cut without breaking it (one list item whose ids alone do not fit, or DuckDB view SQL), the tool returns an error that says to raise `max_bytes` instead.
- **Long fields are cut, with directions.** `dozo_get_trace`, `dozo_get_thread` and `dozo_changes` cut each `prompt`, `completion`, `tool_io_text` and `attributes_json` at `max_field_bytes` (default `4096`). The cut part is replaced by a notice that says how many bytes were left out and gives the exact call to fetch them, for example `[#kqzvwxyp omitted 1995904 bytes; dozo_get_span_field span_id=01JEZ... field=prompt offset=4096 length=1995904]`. JSON spans also list each cut in `truncated_fields`.
- **Compact text instead of JSON.** `format: "compact"` returns tab-separated rows for search hits, pattern-query hits and aggregates, and a plain-text transcript (`[S1]`, `[S2]`, ...) for spans. It uses about half the tokens of JSON.

Scenario: a 20-span trace where every span carries a 2 MB prompt. Before budgets, `dozo_get_trace` returned 40 MB and the agent's client either cut it at a random point or failed. Now the first call returns a few spans with each prompt cut to 4 KB, a notice per cut field, and `next_cursor`. The agent reads the steps it needs and fetches only the one prompt section that matters with `dozo_get_span_field`.

### Preview a trace

For a trace with a 200 KB prompt and a failed tool call, start with the preview. It gives you the identifiers needed to fetch the evidence without bringing the whole prompt into context.

1. Call `dozo_preview_trace` with `{"trace_id":"<id>","format":"compact","max_bytes":8192}`. Follow `next_cursor` if the trace spans multiple pages. HTTP clients can request JSON with `GET /v1/traces/{trace_id}?view=preview&max_bytes=8192`.
2. Find the suspect row using `role`, `span_type`, `tool_name`, `status` and `markers`. A `write` suggests an attempted change. `error` means a recorded status or structured result reports failure. `missing_evidence` flags absent expected output or an explicit source flag. These heuristics cannot prove a command ran or a write succeeded.
3. Pass the row's `span_id` to `dozo_get_span_field` with the enclosing `trace_id` and `field: "tool_io_text"`. If you need surrounding context, use `dozo_get_trace` with `from_step` just before the suspect row.

The default preview budget is 32 KiB. JSON includes `steps_provisional`, `total_spans`, `spans`, `truncated` and `next_cursor`. A row's `clipped` flag marks shortened fields. Snippets favor tool I/O, then completion, then the end of the prompt. The byte limit bounds the answer. The engine still reads the visible spans internally.

### Step numbers

A [step number](reference.md#step-numbers) is provisional and starts at 1. Previews, full trace reads, diffs and step-pattern hits show the same number for a span in the same snapshot. A late parent can change the order. Always keep `(trace_id, span_id)` for annotations and durable evidence. `dozo_annotate` and `dozo_get_span_field` also accept a current `step` for interactive use.

### Trace text is untrusted

Trace content is written by the agent being inspected, and it can contain text that looks like Dozo's own markers, such as `[S3]` or a fake cut notice. Each answer therefore picks a random marker (`marker_nonce` in JSON, on the first line of compact output) that appears nowhere in that answer's trace text. Every real structure line in compact output starts with it, and every real cut notice contains it. Text without the marker is trace content, whatever it looks like. See [Answer budgets and markers](reference.md#mcp-answer-budgets-and-markers) for the full compact layout.

### Errors that say how to fix the call

Argument errors name the field and show a valid example (``invalid dozo_search arguments: field `limit`: invalid type: string "ten", expected usize. Valid example: {...}``). Search-query errors name the token and show a valid form (`invalid duration '5x'; use a number with ms, s, m, h or d, e.g. duration:>30s`).

## Typical agent debugging workflow

`dozo_query_traces` also accepts `step_pattern` for ordered questions that a single predicate cannot express. The arguments are the same JSON as `POST /v1/traces/query`:

```json
{
  "name": "dozo_query_traces",
  "arguments": {
    "window_start_ms": 1767225600000,
    "step_pattern": {
      "among": { "span_type": "tool" },
      "sequence": [
        { "step": { "status": "error" } },
        { "step": { "status": "ok" }, "same_tool_as_prev": true },
        { "gap": {} },
        { "step": { "tool_name": "submit", "status": "ok" } }
      ],
      "absent": [ { "step": { "tool_name": "verify" }, "before": 3 } ]
    }
  }
}
```

That finds traces where a tool failed, the very next tool call retried the same tool successfully, and `submit` then succeeded without any `verify` call before it. Other useful shapes: `{"step": {}, "min": 3, "or_more": true, "repeat_same_tool": true, "repeat_same_input": true}` (a loop), `"anchor_end": true` after a `{"status": "error"}` step (the run died there), and `"absent": [{"step": {...}, "after": 0}]` (something never happened afterwards). Each hit returns `step_match.steps` with the matched positions: `step_index` is 0-based and `step` is the 1-based step number that `dozo_get_trace` shows (`[S1]`, `[S2]`, ...); see [the step pattern reference](reference.md#step-pattern-reference).

To find the unusual runs without knowing what to look for, call `dozo_trace_variants` with `{"q": "agent:refund-bot", "collapse_repeats": true}`. A rare row with a high `error_rate` (for example runs that skip `verify_identity`) is the lead; pass one of its `example_trace_ids` and one from the most common row to `dozo_diff_traces`.

When you ask a coding agent "Why did our checkout agent's error rate spike in the last 6 hours?", a strong tool sequence is:

1. Call `dozo_aggregate` with `q: "start:>now-6h"`, `grain: "traces"`, `bucket: "1h"`, `group_by: ["agent", "model"]` to pinpoint when the spike started and which agent or model moved.
2. Call `dozo_query_traces` (for hidden child errors, tool loops, or stuck agents) or `dozo_search` (for specific error strings) to grab a failing `trace_id` and a passing baseline `trace_id`.
3. Call `dozo_diff_traces` on the passing and failing trace IDs with `"align": true` to locate the exact step where tool calls or statuses diverged. `alignment.first_divergence` names the step in each run (`index_a`, `index_b`, 0-based, so step `index_b + 1`) and what differed, even when one run has extra or missing steps; `alignment.edit_script` summarises the rest.
4. Call `dozo_get_trace` on the failing trace with `from_step` a couple of steps before the divergence (and `format: "compact"` to save tokens) to read the prompt, completion, and tool output around that step. If a cut notice hides the part you need, call `dozo_get_span_field` with the `span_id`, `field` and `offset` from the notice.
5. Call `dozo_annotate` (if writable) with `trace_id` + `step` to tag the root cause on the exact span (`label: "tool-timeout"`, `key: "triage"`) so the team can track every affected trace and a reviewer can check the step.
6. If the failure is an ordering or absence mistake ("`submit_order` without `verify_cart`"), turn the `dozo_query_traces` arguments into a rule: `dozo_dry_run_rule` with `rule: { traces: <same arguments>, match_means: "violation" }` to check what it flags, then `dozo_save_rule` so Dozo checks every new trace from now on.

## Agent skills for setup and debugging

Dozo ships two self-contained skills under [`skills/`](../skills/) that encode these workflows for Claude Code, Codex, and Cursor:

- [`skills/dozo-setup`](../skills/dozo-setup/SKILL.md) — Guided setup, OpenTelemetry instrumentation, trace verification, and MCP wiring.
- [`skills/dozo-debug`](../skills/dozo-debug/SKILL.md) — The cheap-to-deep debugging workflow over Dozo's MCP tools, HTTP API, and DuckDB views.

Install them into any repository with `npx skills add zenml-io/dozo`.

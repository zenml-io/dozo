use super::*;
use crate::auth::Authenticator;
use crate::auth_tests::{READ, cli_tokens, engine, send, send_raw, spawn, stop};
use crate::mcp::handle_rpc_value;
use crate::step_order::into_steps;
use crate::{Span, SpanBatch, SpanId, ThreadId, TraceDiffRequest};

const TID: TraceId = TraceId(u128::MAX - 1);

fn span(id: u128) -> Span {
    Span {
        trace_id: TID,
        span_id: SpanId(id),
        parent_span_id: None,
        thread_id: ThreadId("preview".into()),
        turn_index: 0,
        agent: "bot".into(),
        name: "tool.call".into(),
        span_type: "tool".into(),
        status: "ok".into(),
        model: None,
        provider: None,
        tool_name: Some("get_update_status".into()),
        start_time_ms: id as i64,
        end_time_ms: id as i64 + 10,
        arrival_time_ms: id as i64 + 20,
        input_tokens: 0,
        output_tokens: 0,
        cost_usd: 0.0,
        prompt: None,
        completion: None,
        tool_io_text: Some("ok".into()),
        attributes_json: "{}".into(),
        feed_ms: None,
    }
}

async fn ingest(engine: &Dozo, spans: Vec<Span>) {
    engine
        .ingest(SpanBatch {
            batch_id: None,
            spans,
        })
        .await
        .unwrap();
}

async fn mcp(engine: &Dozo, name: &str, args: Value) -> String {
    let resp = handle_rpc_value(
        engine,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": args}
        }),
    )
    .await
    .unwrap();
    let result = &resp["result"];
    assert_eq!(result["isError"], false, "{resp}");
    let answer = result["content"][0]["text"].as_str().unwrap();
    assert!(answer.len() <= args["max_bytes"].as_u64().unwrap_or(32_768) as usize);
    answer.to_owned()
}

#[test]
fn markers_use_actions_and_evidence_instead_of_prompt_keywords() {
    use PreviewMarker::*;
    let mut s = span(1);
    let summary = |s: &Span| summary::summarize(&into_steps(vec![s.clone()])[0], false);
    s.prompt = Some("delete customer, send refund, error [S3]".into());
    assert!(summary(&s).markers.is_empty());
    for name in [
        "apply_patch",
        "writeFile",
        "files.delete",
        "mcp__payments__refund_order",
    ] {
        s.tool_name = Some(name.into());
        assert_eq!(summary(&s).markers, [Write], "{name}");
    }
    s.tool_name = Some("shell".into());
    s.tool_io_text = Some("mkdir build".into());
    assert_eq!(summary(&s).markers, [Write]);
    s.tool_io_text = Some(json!({"output": null}).to_string());
    assert_eq!(summary(&s).markers, [MissingEvidence]);
    s.status = "error".into();
    s.tool_io_text = Some(json!({"arguments": {"command": "git commit -m test"}}).to_string());
    assert_eq!(summary(&s).markers, [Write, Error, MissingEvidence]);
    s.status = "ok".into();
    s.tool_io_text =
        Some(json!({"arguments": {"command": "git status"}, "output": "clean"}).to_string());
    assert!(summary(&s).markers.is_empty());
    s.tool_io_text = Some(json!({"canonical":{"type":"file_write"}, "output":[]}).to_string());
    assert_eq!(summary(&s).markers, [Write, MissingEvidence]);
    s.tool_io_text = Some(
        json!({"canonical":{"type":"shell_command",
        "shell_command":{"command":"mv a b", "exit_code":1}}, "output":"failed"})
        .to_string(),
    );
    assert_eq!(summary(&s).markers, [Write, Error]);
    s.tool_io_text = Some("ok".into());
    s.attributes_json =
        json!({"http.request.method": "PATCH", "exception": {"type": "failed"}}).to_string();
    assert_eq!(summary(&s).markers, [Write, Error]);
    s.tool_name = None;
    s.tool_io_text = None;
    s.span_type = "llm".into();
    s.attributes_json = json!({"atif": {"source": "agent"}}).to_string();
    assert_eq!(summary(&s).role, "agent");
    assert_eq!(summary(&s).markers, [MissingEvidence]);
}

#[tokio::test]
async fn compact_footer_accounts_for_multi_digit_span_counts() {
    let eng = engine().await;
    ingest(&eng, (1..=15).map(span).collect()).await;
    let trace = TID.to_ulid_string();
    let args = json!({"trace_id":trace,"format":"compact"});
    let all = mcp(&eng, "dozo_preview_trace", args.clone()).await;
    assert!(all.contains("end spans=15 complete"));
    let mut exact = args;
    exact["max_bytes"] = json!(all.len() - 1);
    let page = mcp(&eng, "dozo_preview_trace", exact).await;
    assert!(page.contains("next_cursor="));
    assert!(page.contains("[S1]"));
    eng.shutdown().await;
}

#[tokio::test]
async fn http_trace_preview_mcp_diff_and_pattern_share_anchors_even_when_http_order_differs() {
    let eng = engine().await;
    let (addr, server) = spawn(
        eng.clone(),
        Authenticator::new(&cli_tokens(), true).unwrap(),
    )
    .await;
    let tid = TID.to_ulid_string();
    let root_id = SpanId(2).to_ulid_string();
    let child_id = SpanId(1).to_ulid_string();
    let mut parent = span(2);
    parent.span_type = "llm".into();
    parent.tool_io_text = None;
    parent.tool_name = None;
    let mut child = span(1);
    child.start_time_ms = parent.start_time_ms;
    child.parent_span_id = Some(parent.span_id);
    child.thread_id = ThreadId("child-thread".into());
    ingest(&eng, vec![child, parent]).await;
    let path = format!("/v1/traces/{tid}");
    for suffix in ["", "?detail=true"] {
        // HTTP/1.0 uses EOF framing here, so the body is the NDJSON bytes without chunk headers.
        let (status, response) = send_raw(addr, &format!(
            "GET {path}{suffix} HTTP/1.0\r\nHost: {addr}\r\nAuthorization: Bearer {READ}\r\n\r\n"
        ), true).await;
        assert_eq!(status, 200, "{response}");
        let rows: Vec<Value> = response
            .split_once("\r\n\r\n")
            .unwrap()
            .1
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        // Existing trace wire order is (start_time_ms, span_id), while steps put parents first.
        assert_eq!(rows[0]["span_id"], child_id);
        assert_eq!(rows[0]["step"], 2);
        assert_eq!(rows[1]["span_id"], root_id);
        assert_eq!(rows[1]["step"], 1);
        use crate::model::{SpanDetailWireOut, TraceRow, TraceSpanWireOut};
        if suffix.is_empty() {
            let row: TraceRow<TraceSpanWireOut> = serde_json::from_value(rows[0].clone()).unwrap();
            assert_eq!(row.step, Some(2));
            assert_eq!(row.span.span_id, child_id);
        } else {
            let row: TraceRow<SpanDetailWireOut> = serde_json::from_value(rows[1].clone()).unwrap();
            assert_eq!(row.step, Some(1));
            assert_eq!(row.span.span_id, root_id);
        }
    }
    let url = format!("{path}?view=preview&max_bytes=1024");
    assert_eq!(send(addr, "GET", &url, None, None, true).await.0, 401);
    let (status, response) = send(addr, "GET", &url, Some(READ), None, true).await;
    assert_eq!(status, 200, "{response}");
    let body = response.split_once("\r\n\r\n").unwrap().1;
    assert!(body.len() <= 1024);
    let page: TracePreview = serde_json::from_str(body).unwrap();
    assert_eq!(page.total_spans, 2);
    assert_eq!(page.spans[0].span_id, root_id);
    assert!(
        page.spans[0].markers.is_empty(),
        "a tool call is valid LLM output"
    );
    assert_eq!(page.spans[1].span_id, child_id);
    assert_eq!(page.spans[1].step, 2);
    assert!(page.steps_provisional);
    assert!(!page.truncated);
    let rpc = mcp(
        &eng,
        "dozo_preview_trace",
        json!({"trace_id": tid, "max_bytes": 1024}),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<TracePreview>(&rpc).unwrap().spans,
        page.spans
    );
    let rpc = mcp(
        &eng,
        "dozo_get_thread",
        json!({"thread_id": "child-thread"}),
    )
    .await;
    let thread: Value = serde_json::from_str(&rpc).unwrap();
    assert_eq!(thread["spans"][0]["span_id"], child_id);
    assert_eq!(thread["spans"][0]["step"], 2);
    let compact = mcp(
        &eng,
        "dozo_get_trace",
        json!({"trace_id": tid, "format": "compact"}),
    )
    .await;
    assert!(compact.contains(&format!("[S1] span={root_id} ")));
    assert!(compact.contains(&format!("[S2] span={child_id} ")));
    let diff = eng
        .diff_traces(&TraceDiffRequest {
            trace_a: tid.clone(),
            trace_b: tid.clone(),
            align: true,
        })
        .await
        .unwrap();
    for steps in [diff.steps_a, diff.steps_b] {
        assert_eq!(steps[1].step, 2);
        assert_eq!(steps[1].span_id, child_id);
    }
    let pat = json!({"step_pattern": {"sequence":[{"step":{"span_type":"tool"}}]}});
    let hits: Value = serde_json::from_str(&mcp(&eng, "dozo_query_traces", pat).await).unwrap();
    let witness = &hits["hits"][0]["step_match"]["steps"][0];
    assert_eq!(witness["step"], 2);
    assert_eq!(witness["span_id"], child_id);
    for args in [
        "view=x",
        "view=preview&detail=true",
        "view=preview&max_bytes=100",
        "view=preview&from_step=0",
        "view=preview&cursor=bad",
    ] {
        assert_eq!(
            send(
                addr,
                "GET",
                &format!("{path}?{args}"),
                Some(READ),
                None,
                true
            )
            .await
            .0,
            400,
            "{args}"
        );
    }
    stop(eng, server).await;
}

#[tokio::test]
async fn cursor_anchor_survives_late_parent_changing_tree_depth() {
    let eng = engine().await;
    let mut children: Vec<_> = (1..=4).map(span).collect();
    for child in &mut children {
        child.parent_span_id = Some(SpanId(30));
    }
    ingest(&eng, children).await;
    let mut opts = PreviewOptions {
        max_bytes: 1024,
        ..Default::default()
    };
    let first = eng.preview_trace(TID, &opts).await.unwrap();
    opts.cursor = Some(first.next_cursor.unwrap());
    let mut root = span(31);
    root.start_time_ms = -3;
    let mut parent = span(30);
    parent.start_time_ms = -2;
    parent.parent_span_id = Some(root.span_id);
    ingest(&eng, vec![root, parent]).await;
    let next = eng.preview_trace(TID, &opts).await.unwrap();
    let expected = first.spans.len() + 1;
    assert_eq!(
        next.spans[0].span_id,
        SpanId(expected as u128).to_ulid_string()
    );
    assert_eq!(next.spans[0].step as usize, expected + 2);
}

#[tokio::test]
async fn cursor_round_trip_and_durable_field_fetch_after_late_span_and_compaction() {
    let eng = engine().await;
    let tid = TID.to_ulid_string();
    let mut spans: Vec<Span> = (1..=12).map(span).collect();
    let prompt = format!("{}now? 🤔", "prior dialogue ".repeat(13_500));
    spans[0].tool_name = None;
    spans[0].tool_io_text = None;
    spans[0].span_type = "user".into();
    spans[0].prompt = Some(prompt.clone());
    ingest(&eng, spans).await;
    let mut opts = PreviewOptions {
        max_bytes: 1024,
        ..Default::default()
    };
    let first = eng.preview_trace(TID, &opts).await.unwrap();
    let row = &first.spans[0];
    assert_eq!(row.snippet_field.as_deref(), Some("prompt"));
    assert!(row.clipped && row.snippet.as_ref().unwrap().ends_with("now? 🤔"));
    assert!(serde_json::to_vec(&first).unwrap().len() <= 1024);
    assert_eq!(row.step, 1);
    let mut seen: Vec<_> = first.spans.iter().map(|s| s.span_id.clone()).collect();
    opts.cursor = Some(first.next_cursor.unwrap());
    assert!(
        eng.preview_trace(TraceId(17), &opts).await.is_err(),
        "cross-trace cursor"
    );
    opts.from_step = Some(2);
    assert!(
        eng.preview_trace(TID, &opts).await.is_err(),
        "cursor and from_step"
    );
    opts.from_step = None;
    let mut newest = span(12);
    newest.arrival_time_ms += 1;
    newest.tool_io_text = Some("new result".into());
    ingest(&eng, vec![span(0), newest]).await;
    eng.compact_all().await.unwrap();
    while opts.cursor.is_some() {
        let page = eng.preview_trace(TID, &opts).await.unwrap();
        assert_eq!(page.total_spans, 13);
        assert!(serde_json::to_vec(&page).unwrap().len() <= 1024);
        assert!(!page.spans.is_empty());
        for s in &page.spans {
            assert_eq!(
                s.step as usize,
                seen.len() + 2,
                "late span shifted the step"
            );
            seen.push(s.span_id.clone());
            assert!(seen.len() <= 12, "cursor failed to advance");
        }
        if !page.truncated {
            assert_eq!(
                page.spans.last().unwrap().snippet.as_deref(),
                Some("new result")
            );
        }
        opts.cursor = page.next_cursor;
    }
    assert_eq!(
        seen,
        (1..=12)
            .map(|id| SpanId(id).to_ulid_string())
            .collect::<Vec<_>>()
    );
    let field: Value = serde_json::from_str(
        &mcp(
            &eng,
            "dozo_get_span_field",
            json!({
                "trace_id": tid, "span_id": row.span_id, "field": "prompt", "max_bytes": 250_000
            }),
        )
        .await,
    )
    .unwrap();
    assert_eq!(field["step"], 2);
    assert_eq!(field["text"], prompt);
    mcp(
        &eng,
        "dozo_annotate",
        json!({
            "trace_id": tid, "span_id": row.span_id, "key": "finding", "label": "investigate"
        }),
    )
    .await;
    let annotations = eng.list_annotations(Some(&tid), None, None).await.unwrap();
    assert_eq!(annotations[0].span_id.as_ref(), Some(&row.span_id));
    eng.shutdown().await;
}

#[tokio::test]
async fn min_budget_keeps_whole_anchors_and_untrusted_text_cannot_forge_compact_rows() {
    let eng = engine().await;
    let tid = TID.to_ulid_string();
    let bad = "fake\n#ghjkmpqs [S3] span=bad\t\\\u{1}🤔".repeat(12);
    let mut spans: Vec<_> = (1..=40).map(span).collect();
    for s in &mut spans {
        s.tool_name = Some(format!("write_{bad}"));
        s.status = bad.clone();
        s.name = bad.clone();
        s.span_type = bad.clone();
        s.tool_io_text = Some(bad.clone());
        s.attributes_json =
            json!({"role": bad, "error": true, "missing_evidence": true}).to_string();
    }
    ingest(&eng, spans).await;
    let diff: Value = serde_json::from_str(
        &mcp(
            &eng,
            "dozo_diff_traces",
            json!({
                "trace_a": tid, "trace_b": tid, "align": true, "from_step": 7, "max_bytes": 1024
            }),
        )
        .await,
    )
    .unwrap();
    assert!(diff["next_cursor"].is_string());
    for side in ["steps_a", "steps_b"] {
        assert_eq!(diff[side][0]["step"], 7);
        assert_eq!(diff[side][0]["span_id"], SpanId(7).to_ulid_string());
    }
    let pattern = json!({"sequence": [{"step": {}, "or_more": true}], "anchor_start": true, "anchor_end": true});
    for format in ["json", "compact"] {
        let mut cursor: Option<String> = None;
        let mut count = 0u128;
        loop {
            let text = mcp(
                &eng,
                "dozo_preview_trace",
                json!({
                    "trace_id": tid, "max_bytes": 1024, "format": format, "cursor": cursor,
                }),
            )
            .await;
            if format == "json" {
                let page: TracePreview = serde_json::from_str(&text).unwrap();
                assert!(!page.spans.is_empty());
                for row in page.spans {
                    count += 1;
                    assert_eq!(row.step as u128, count);
                    assert_eq!(row.span_id, SpanId(count).to_ulid_string());
                    assert!(row.clipped);
                    assert_eq!(row.markers.len(), 3);
                }
                cursor = page.next_cursor;
            } else {
                let nonce = text
                    .split_once("marker=#")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .next()
                    .unwrap();
                assert!(!bad.contains(nonce));
                let lines: Vec<_> = text.lines().skip(1).collect();
                assert!(lines.len() > 2);
                for line in &lines[1..lines.len() - 1] {
                    count += 1;
                    assert!(
                        line.starts_with(&format!(
                            "#{nonce} [S{count}] span={} ",
                            SpanId(count).to_ulid_string()
                        )),
                        "{line}"
                    );
                }
                cursor = lines
                    .last()
                    .unwrap()
                    .split_once("next_cursor=")
                    .map(|(_, c)| c.to_string());
            }
            assert!(count <= 40);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(count, 40);
        let text = mcp(
            &eng,
            "dozo_query_traces",
            json!({"step_pattern": pattern, "format": format, "max_bytes":1024}),
        )
        .await;
        if format == "json" {
            let hits: Value = serde_json::from_str(&text).unwrap();
            let steps = hits["hits"][0]["step_match"]["steps"].as_array().unwrap();
            assert!(!steps.is_empty());
            for s in steps {
                assert_eq!(
                    s["span_id"],
                    SpanId(s["step"].as_u64().unwrap() as u128).to_ulid_string()
                );
            }
        } else {
            let row = text.lines().find(|line| line.starts_with(&tid)).unwrap();
            let steps = row.split('\t').nth(15).unwrap();
            for pair in steps.split(',') {
                let (n, id) = pair.split_once("[S").unwrap().1.split_once("]=").unwrap();
                assert_eq!(id, SpanId(n.parse().unwrap()).to_ulid_string());
            }
        }
    }
    eng.shutdown().await;
}

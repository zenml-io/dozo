//! Exercise the public crate just as a downstream service would. No private
//! test helpers, HTTP transport, or store access.

use dozo_engine::atif::{encode_trajectories, trace_id};
use dozo_engine::engine::{Config, Dozo};
use dozo_engine::export::{ExportFormat, ExportRequest};
use dozo_engine::model::{DozoError, SpanId};
use dozo_engine::preview::{PreviewMarker, PreviewOptions};
use serde_json::{Value, json};
use std::sync::Arc;

fn header() -> Value {
    json!({"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"events"}})
}

fn event(n: u32, mut payload: Value) -> Value {
    payload["event_id"] = json!(format!("e{n}"));
    payload["timestamp"] = json!(format!("2026-12-19T13:20:{n:02}Z"));
    json!({"type":"event","trajectory_id":"primary","session_id":"thread","event":payload})
}

fn chunk(rows: &[Value]) -> Vec<u8> {
    rows.iter()
        .map(|row| format!("{row}\n"))
        .collect::<String>()
        .into_bytes()
}

async fn export(engine: &Dozo, ids: &[&str]) -> Vec<Value> {
    let req = ExportRequest::for_traces(ids.iter().map(|id| trace_id(id)), ExportFormat::Atif2);
    let response = engine.export_page(&req).await.unwrap();
    assert_eq!(response.content_type, "application/x-ndjson");
    assert!(response.next_cursor.is_none());
    std::str::from_utf8(&response.bytes)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn initial() -> Vec<Value> {
    vec![
        header(),
        event(
            0,
            json!({"trajectory":{"agent":{"name":"tester"},"extensions":{"org.test.run":{"rev":1}}}}),
        ),
        event(
            1,
            json!({"step":{"source":"user","content":[{"text":"Fix it"}]}}),
        ),
        event(
            2,
            json!({"step":{"source":"agent","content":[{"reasoning":{"text":"first "}}]},
            "response_id":"reply"}),
        ),
        event(
            3,
            json!({"step":{"source":"agent","content":[{"reasoning":{"text":"second"}},{"action_id":"call"}],
            "actions":[{"action_id":"call","name":"write_file","arguments":{"path":"test.rs"}}],
            "metrics":{"input_tokens":19,"output_tokens":5},"stop_reason":"tools"},"response_id":"reply"}),
        ),
    ]
}

#[tokio::test]
async fn atif_incremental_restart_compaction_replay_and_anchor_stability() {
    let tmp = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: Some(tmp.path().into()),
        auto_compact_wal_runs: 0,
        ..Default::default()
    };
    let engine = Arc::new(Dozo::open(config.clone()).await.unwrap());
    let first = chunk(&initial());
    let receipt = engine.ingest_atif(first.clone()).await.unwrap();
    let tid = trace_id("primary");
    assert_eq!(receipt.trace_ids["primary"], tid.to_ulid_string());
    assert_eq!(receipt.commit.spans_accepted, 4);
    let old = engine.trace_steps(tid).await.unwrap();
    let old_ids: Vec<_> = old.iter().map(|s| s.span.span_id).collect();
    let preview = engine
        .preview_trace(tid, &PreviewOptions::default())
        .await
        .unwrap();
    assert_eq!(preview.spans.len(), 4);
    assert_eq!(
        preview.spans[3].markers,
        [PreviewMarker::Write, PreviewMarker::MissingEvidence]
    );
    for (i, row) in preview.spans.iter().enumerate() {
        assert_eq!(row.step as usize, i + 1);
        assert_eq!(row.span_id, old_ids[i].to_ulid_string());
    }
    engine.shutdown().await;
    drop(engine);

    let engine = Arc::new(Dozo::open(config).await.unwrap());
    let replay = engine.ingest_atif(first.clone()).await.unwrap();
    assert_eq!(replay.commit.spans_accepted, 0);
    let output = event(
        4,
        json!({"action":{"action_id":"call","output":[{"text":"sav"}]}}),
    );
    let end = event(
        5,
        json!({"action":{"action_id":"call","output":[{"text":"ed"}]}}),
    );
    let partial = engine
        .ingest_atif(chunk(std::slice::from_ref(&output)))
        .await
        .unwrap();
    assert_eq!(partial.commit.spans_accepted, 3); // trajectory, owning step and action
    let final_rows = vec![
        header(),
        output,
        end,
        event(6, json!({"trajectory":{"status":"completed"}})),
    ];
    engine.ingest_atif(chunk(&final_rows)).await.unwrap();
    engine.compact_all().await.unwrap();
    let done = engine.ingest_atif(chunk(&final_rows)).await.unwrap();
    assert_eq!(done.commit.spans_accepted, 0);
    let steps = engine.trace_steps(tid).await.unwrap();
    assert_eq!(
        steps.iter().map(|s| s.span.span_id).collect::<Vec<_>>(),
        old_ids
    );
    assert_eq!(steps[3].span.parent_span_id, Some(old_ids[2]));
    assert_eq!(steps[3].span.thread_id.0, "thread");
    assert_eq!(steps[2].span.end_time_ms, steps[3].span.end_time_ms);
    let preview = engine
        .preview_trace(tid, &PreviewOptions::default())
        .await
        .unwrap();
    assert_eq!(preview.spans[3].markers, [PreviewMarker::Write]);
    let rows = export(&engine, &["primary"]).await;
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0]["meta"]["document_type"], "trajectories");
    assert_eq!(rows[2]["trajectory"]["status"], "completed");
    assert_eq!(
        rows[2]["trajectory"]["final_metrics"]["total_output_tokens"],
        5
    );
    assert_eq!(rows[4]["step"]["event_ids"], json!(["e2", "e3"]));
    assert_eq!(
        rows[4]["step"]["content"][0]["reasoning"]["text"],
        "first second"
    );
    assert_eq!(
        rows[4]["step"]["actions"][0]["event_ids"],
        json!(["e3", "e4", "e5"])
    );
    assert_eq!(
        rows[4]["step"]["actions"][0]["output"],
        json!([{"type":"text","text":"saved"}])
    );
    let decoded = dozo_engine::atif::decode_trajectories(&chunk(&rows), 1).unwrap();
    assert_eq!(encode_trajectories(&decoded.spans).unwrap(), chunk(&rows));
    assert_eq!(export(&engine, &[]).await.len(), 1);
    engine.shutdown().await;
}

#[tokio::test]
async fn atif_concurrent_disjoint_observations_and_failed_retries_are_atomic() {
    let engine = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
    engine.ingest_atif(chunk(&initial())).await.unwrap();
    let a = event(
        4,
        json!({"action":{"action_id":"call","output":[{"text":"hello"}]}}),
    );
    let b = event(
        5,
        json!({"action":{"action_id":"call","error":{"code":"oops"},"errored":true}}),
    );
    let (a, b) = tokio::join!(
        engine.ingest_atif(chunk(&[a])),
        engine.ingest_atif(chunk(&[b]))
    );
    a.unwrap();
    b.unwrap();
    let rows = export(&engine, &["primary"]).await;
    let action = &rows[4]["step"]["actions"][0];
    assert_eq!(action["output"][0]["text"], "hello");
    assert_eq!(action["errored"], true);
    assert_eq!(action["end_time"], "2026-12-19T13:20:04Z");
    let conflict = event(
        4,
        json!({"action":{"action_id":"call","output":[{"text":"different"}]}}),
    );
    let generation = engine.generation();
    assert!(matches!(
        engine.ingest_atif(chunk(&[conflict])).await,
        Err(DozoError::InvalidInput(_))
    ));
    assert_eq!(engine.generation(), generation);
    assert_eq!(export(&engine, &["primary"]).await, rows);
    engine.shutdown().await;
}

#[tokio::test]
async fn atif_subagent_lineage_is_independent_of_order_and_step_numbers() {
    let engine = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
    let mut child = event(
        4,
        json!({"trajectory":{
            "agent":{"name":"helper"},"parent_trajectory_id":"primary",
            "parent_reason":"subagent","parent_action_id":"call"
        }}),
    );
    child["trajectory_id"] = json!("child");
    let mut rows = initial();
    rows.insert(1, child);
    engine.ingest_atif(chunk(&rows)).await.unwrap();
    let root = engine
        .query_trace_detail(trace_id("child"))
        .await
        .unwrap()
        .remove(0);
    assert_eq!(root.parent_span_id, Some(SpanId(trace_id("primary").0)));
    let attrs: Value = serde_json::from_str(&root.attributes_json).unwrap();
    assert_eq!(attrs["atif"]["parent_trajectory_id"], "primary");
    let output = export(&engine, &["child", "primary"]).await;
    let subagent = output
        .iter()
        .find(|row| row["trajectory_id"] == "child")
        .unwrap();
    assert_eq!(subagent["trajectory"]["parent_step_id"], 2);
    assert_eq!(subagent["trajectory"]["trajectory_depth"], 1);
    let cycle = event(
        7,
        json!({"trajectory":{"parent_trajectory_id":"child","parent_reason":"subagent"}}),
    );
    assert!(matches!(
        engine.ingest_atif(chunk(&[cycle])).await,
        Err(DozoError::InvalidInput(_))
    ));
    assert_eq!(export(&engine, &["child", "primary"]).await, output);
    engine.shutdown().await;
}

#[tokio::test]
async fn atif_rewind_moves_old_payload_without_retargeting_its_anchors() {
    let engine = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
    let mut rows = initial();
    rows.push(event(
        4,
        json!({"action":{"action_id":"call","output":[{"text":"old result"}]}}),
    ));
    engine.ingest_atif(chunk(&rows)).await.unwrap();
    let tid = trace_id("primary");
    let prior = engine.query_trace_detail(tid).await.unwrap();
    let prior_tool = prior
        .iter()
        .find(|s| s.span_type == "tool")
        .unwrap()
        .span_id;
    let prior_turn = prior.iter().find(|s| s.span_type == "llm").unwrap().span_id;
    let replacement = event(
        5,
        json!({"branch":{"after_event_id":"e1"},"step":{
            "source":"agent","content":[{"text":"changed answer"}],"stop_reason":"completed"
        }}),
    );
    let receipt = engine
        .ingest_atif(chunk(std::slice::from_ref(&replacement)))
        .await
        .unwrap();
    let child = "primary#retry-1";
    assert_eq!(receipt.trace_ids[child], trace_id(child).to_ulid_string());
    let mut extension = json!({"type":"extension","session_id":"thread","trajectory_id":"primary",
        "extension":{"namespace":"org.test","data":{"review":true}}});
    engine
        .ingest_atif(chunk(&[extension.clone()]))
        .await
        .unwrap();
    rows.extend([replacement, extension.take()]);
    engine.compact_all().await.unwrap();
    assert_eq!(
        engine
            .ingest_atif(chunk(&rows))
            .await
            .unwrap()
            .commit
            .spans_accepted,
        0
    );
    let primary = engine.query_trace_detail(tid).await.unwrap();
    let displaced = engine.query_trace_detail(trace_id(child)).await.unwrap();
    for (id, kind) in [(prior_tool, "tool"), (prior_turn, "llm")] {
        let span = primary.iter().find(|s| s.span_id == id).unwrap();
        assert_eq!(span.status, "moved");
        assert!(span.tool_io_text.is_none() && span.prompt.is_none() && span.completion.is_none());
        let target = displaced.iter().find(|s| s.span_type == kind).unwrap();
        let attrs: Value = serde_json::from_str(&span.attributes_json).unwrap();
        assert_eq!(
            attrs["atif"]["moved_to"],
            json!({
                "trace_id":trace_id(child).to_ulid_string(),"span_id":target.span_id.to_ulid_string()
            })
        );
    }
    let new_turn = primary.iter().find(|s| s.span_type == "llm").unwrap();
    assert_ne!(new_turn.span_id, prior_turn);
    assert_eq!(new_turn.completion.as_deref(), Some("changed answer"));
    assert!(
        primary
            .iter()
            .all(|s| !s.attributes_json.contains("old result"))
    );
    let out = export(&engine, &["primary", child]).await;
    assert_eq!(out.iter().filter(|r| r["type"] == "extension").count(), 1);
    let single = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
    single.ingest_atif(chunk(&rows)).await.unwrap();
    assert_eq!(export(&single, &["primary", child]).await, out);
    engine.shutdown().await;
    single.shutdown().await;
}

#[tokio::test]
async fn atif_new_branch_cannot_clobber_a_trace_in_another_session() {
    let engine = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
    let mut prior = event(
        0,
        json!({"step":{"source":"user","content":[{"text":"separate"}]}}),
    );
    prior["session_id"] = json!("other");
    prior["trajectory_id"] = json!("primary#retry-1");
    engine.ingest_atif(chunk(&[prior])).await.unwrap();
    let mut rows = initial();
    rows.push(event(5,json!({"branch":{"after_event_id":"e1"},"step":{"source":"agent","content":[{"text":"new"}]}})));
    let generation = engine.generation();
    assert!(matches!(
        engine.ingest_atif(chunk(&rows)).await,
        Err(DozoError::InvalidInput(_))
    ));
    assert_eq!(engine.generation(), generation);
    let out = export(&engine, &["primary#retry-1"]).await;
    assert_eq!(out[3]["step"]["content"][0]["text"], "separate");
    assert!(
        engine
            .query_trace_detail(trace_id("primary"))
            .await
            .unwrap()
            .is_empty()
    );
    engine.shutdown().await;
}

#[tokio::test]
async fn atif_session_rollup_does_not_republish_unchanged_sibling_steps() {
    let engine = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
    let mut rows = initial();
    let mut child = event(
        6,
        json!({"trajectory":{"parent_trajectory_id":"primary","parent_reason":"subagent","agent":{"name":"child"}}}),
    );
    child["trajectory_id"] = json!("child");
    rows.push(child);
    for i in 7..47 {
        let mut row = event(
            i,
            json!({"step":{"source":"user","content":[{"text":format!("ask {i}")}]}}),
        );
        row["trajectory_id"] = json!("child");
        rows.push(row);
    }
    engine.ingest_atif(chunk(&rows)).await.unwrap();
    let mut next = event(
        50,
        json!({"step":{"source":"user","content":[{"text":"follow up"}]}}),
    );
    next.as_object_mut().unwrap().remove("session_id");
    let receipt = engine.ingest_atif(chunk(&[next])).await.unwrap();
    assert_eq!(receipt.commit.spans_accepted, 3); // two updated roots and one user message
    assert_eq!(receipt.trace_ids.keys().collect::<Vec<_>>(), ["primary"]);
    let out = export(&engine, &["primary", "child"]).await;
    assert_eq!(out[1]["session"]["end_time"], "2026-12-19T13:20:50Z");
    assert_eq!(
        out[2]["trajectory"]["child_trajectory_ids"],
        json!(["child"])
    );
    assert_eq!(out.iter().filter(|r| r["type"] == "step").count(), 43);
    engine.shutdown().await;
}

#[tokio::test]
async fn atif_prior_ancestors_and_timestamp_free_replays() {
    let engine = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
    let root = |id: &str, parent: &str| {
        let mut row = event(
            0,
            json!({"trajectory":{"parent_trajectory_id":parent,"parent_reason":"subagent"}}),
        );
        row.as_object_mut().unwrap().remove("session_id");
        row["trajectory_id"] = json!(id);
        row
    };
    engine.ingest_atif(chunk(&[root("a", "b")])).await.unwrap();
    assert!(matches!(
        engine.ingest_atif(chunk(&[root("b", "a")])).await,
        Err(DozoError::InvalidInput(_))
    ));
    let bytes = chunk(&[
        json!({"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"trajectories"}}),
        json!({"type":"trajectory","trajectory_id":"no-times","trajectory":{"agent":{"name":"demo"}}}),
        json!({"type":"step","trajectory_id":"no-times","step":{"step_id":1,"source":"user","content":[{"type":"text","text":"hello"}]}}),
    ]);
    engine.ingest_atif(bytes.clone()).await.unwrap();
    let before = engine
        .query_trace_detail(trace_id("no-times"))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    assert_eq!(
        engine
            .ingest_atif(bytes)
            .await
            .unwrap()
            .commit
            .spans_accepted,
        0
    );
    assert_eq!(
        engine
            .query_trace_detail(trace_id("no-times"))
            .await
            .unwrap(),
        before
    );
    engine.shutdown().await;
}

#[tokio::test]
async fn atif_erased_tool_cannot_be_recovered_from_live_replay_data() {
    use dozo_engine::model::DeleteRequest;
    let engine = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
    let mut input = initial();
    input.push(event(
        4,
        json!({"action":{"action_id":"call","output":[{"text":"private result"}]}}),
    ));
    engine.ingest_atif(chunk(&input)).await.unwrap();
    let report = engine
        .delete_data(&DeleteRequest {
            attr_path: Some("atif.action_id".into()),
            attr_value: Some("call".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(report.spans_deleted, 1);
    let spans = engine
        .query_trace_detail(trace_id("primary"))
        .await
        .unwrap();
    assert_eq!(spans.len(), 3);
    for row in &spans {
        assert!(!row.attributes_json.contains("private result"));
        assert!(!row.attributes_json.contains("test.rs"));
    }
    let late = event(
        5,
        json!({"action":{"action_id":"call","output":[{"text":" + later"}]}}),
    );
    assert!(matches!(
        engine.ingest_atif(chunk(&[late])).await,
        Err(DozoError::InvalidInput(_))
    ));
    assert!(encode_trajectories(&spans).is_err());
    engine.shutdown().await;
}

#[tokio::test]
async fn late_parent_checks_the_deepest_existing_child_across_sessions() {
    for depth in [31, 32] {
        let engine = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
        let meta = json!({"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"trajectories"}});
        let mut rows = vec![meta.clone()];
        for n in (0..=depth).rev() {
            rows.push(json!({"type":"trajectory","session_id":"one","trajectory_id":format!("child{n}"),
                "trajectory":{"agent":{"name":"helper"},"parent_reason":"subagent",
                "parent_trajectory_id":if n == 0 {"parent".to_owned()} else {format!("child{}", n-1)}}}));
        }
        engine.ingest_atif(chunk(&rows)).await.unwrap();
        let generation = engine.generation();
        let parent = json!({"type":"trajectory","trajectory_id":"parent","session_id":"two",
            "trajectory":{"agent":{"name":"parent"}}});
        let result = engine.ingest_atif(chunk(&[meta, parent])).await;
        if depth == 32 {
            assert!(
                matches!(result, Err(DozoError::InvalidInput(ref e)) if e.contains("32 levels")),
                "{result:?}"
            );
            assert_eq!(engine.generation(), generation);
            assert!(
                engine
                    .query_trace_detail(trace_id("parent"))
                    .await
                    .unwrap()
                    .is_empty()
            );
        } else {
            assert_eq!(result.unwrap().commit.spans_accepted, 1);
        }
        engine.shutdown().await;
    }
}

#[tokio::test]
async fn crash_truncated_event_is_reported_and_transport_extensions_remain_scoped() {
    let engine = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
    let mut rows = initial();
    rows[2]["event"]["extensions"] = json!({"org.example.transport":{"offset":1001}});
    let mut partial = chunk(&rows[..3]);
    partial
        .extend_from_slice(br#"{"type":"event","trajectory_id":"primary","event":{"event_id":"e2"#);
    let receipt = engine.ingest_atif(partial.clone()).await.unwrap();
    assert!(receipt.incomplete_final_line);
    assert_eq!(receipt.commit.spans_accepted, 2);
    let generation = engine.generation();
    partial.push(b'\n');
    assert!(matches!(
        engine.ingest_atif(partial).await,
        Err(DozoError::InvalidInput(_))
    ));
    assert_eq!(engine.generation(), generation);
    let replay = engine.ingest_atif(chunk(&rows)).await.unwrap();
    assert!(!replay.incomplete_final_line);
    assert_eq!(
        engine
            .ingest_atif(chunk(&rows))
            .await
            .unwrap()
            .commit
            .spans_accepted,
        0
    );
    let exported = export(&engine, &["primary"]).await;
    let metadata: Vec<_> = exported
        .iter()
        .filter(|r| r["extension"]["namespace"] == "io.zenml.dozo.atif.event")
        .collect();
    assert_eq!(metadata.len(), 1);
    assert_eq!(metadata[0]["trajectory_id"], "primary");
    assert_eq!(
        metadata[0]["extension"]["data"],
        json!({
            "event_id":"e1","extensions":{"org.example.transport":{"offset":1001}}
        })
    );
    assert!(
        exported
            .iter()
            .all(|r| r["step"]["extensions"]["org.example.transport"].is_null())
    );
    engine.shutdown().await;
}

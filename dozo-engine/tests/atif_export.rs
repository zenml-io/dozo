//! Exercise the real pinned trace reads, winner rule and export cursor.
use std::sync::Arc;

use dozo_engine::atif::{decode_trajectories, encode_trajectories, trace_id};
use dozo_engine::engine::{Config, Dozo};
use dozo_engine::export::{ExportFormat, ExportRequest};
use dozo_engine::model::{DeleteRequest, DozoError};
use serde_json::{Value, json};

fn bytes(rows: &[Value]) -> Vec<u8> {
    rows.iter()
        .map(|r| format!("{r}\n"))
        .collect::<String>()
        .into_bytes()
}

fn rows(body: &[u8]) -> Vec<Value> {
    let decoded = decode_trajectories(body, 1).unwrap();
    assert_eq!(encode_trajectories(&decoded.spans).unwrap(), body);
    std::str::from_utf8(body)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}

fn request(ids: &[&str]) -> ExportRequest {
    ExportRequest::for_traces(ids.iter().map(|s| trace_id(s)), ExportFormat::Atif2)
}

#[test]
fn embedded_request_round_trips_all_vs_no_traces_and_the_http_limit() {
    let implicit = ExportRequest::default();
    let http: ExportRequest = serde_json::from_value(json!({})).unwrap();
    assert_eq!(implicit.limit, http.limit);
    assert_eq!(implicit.limit, 500);
    assert!(
        serde_json::to_value(&implicit)
            .unwrap()
            .get("trace_ids")
            .is_none()
    );
    assert_eq!(
        serde_json::to_value(request(&[])).unwrap()["trace_ids"],
        json!([])
    );
    for (body, expected) in [
        (json!({"format": "atif2"}), None),
        (json!({"format": "atif2","trace_ids":[]}), Some(json!([]))),
        (
            json!({"format": "atif2","trace_ids":["branch"]}),
            Some(json!(["branch"])),
        ),
    ] {
        let req: ExportRequest = serde_json::from_value(body).unwrap();
        let serialized = serde_json::to_value(req).unwrap();
        assert_eq!(serialized.get("trace_ids"), expected.as_ref());
    }
}

#[tokio::test]
async fn atif_export_always_reports_a_continuation_when_more_trajectories_match() {
    let engine = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
    engine.ingest_atif(bytes(&session())).await.unwrap();
    for selection in [
        json!({"format":"atif2","limit":1}),
        json!({
            "format":"atif2", "trace_ids":["trunk","branch"], "limit":1
        }),
    ] {
        let mut req: ExportRequest = serde_json::from_value(selection).unwrap();
        assert!(matches!(
            engine.export_dataset(&req).await,
            Err(DozoError::InvalidInput(_))
        ));
        let first = engine.export_page(&req).await.unwrap();
        req.cursor = Some(first.next_cursor.expect("no silent truncation"));
        let last = engine.export_page(&req).await.unwrap();
        assert!(last.next_cursor.is_none());
        let mut ids = Vec::new();
        for page in [first.bytes, last.bytes] {
            for record in rows(&page) {
                if record["type"] == "trajectory" {
                    ids.push(record["trajectory_id"].as_str().unwrap().to_owned());
                }
            }
        }
        ids.sort();
        assert_eq!(ids, ["branch", "trunk"]);
    }
    engine.shutdown().await;
}

fn session() -> Vec<Value> {
    let parent = json!({"type":"trajectory","trajectory_id":"trunk","session_id":"sess","trajectory":{
        "agent":{"name":"tester"},"step_count":2,"first_step_id":1,"title":"trunk-only"
    }});
    let child = json!({"type":"trajectory","trajectory_id":"branch","session_id":"sess","trajectory":{
        "agent":{"name":"tester"},"step_count":1,"first_step_id":2,
        "parent_trajectory_id":"trunk","parent_reason":"retry","parent_step_id":1,
        "parent_steps_excluded":true, "final_metrics":{"total_input_tokens":13,"total_steps":1,
        "extensions":{"org.test.usage":{"vendor":1}}}
    }});
    let session =
        json!({"type":"session","session_id":"sess","session":{"final_metrics":{"total_steps":3}}});
    vec![
        json!({"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"trajectories",
            "manifest":{"sessions":[session],"trajectories":[parent,child]}}}),
        session,
        parent,
        json!({"type":"step","session_id":"sess","trajectory_id":"trunk","step":{
            "source":"agent","step_id":1,"start_time":"2026-10-30T12:00:00Z",
            "end_time":"2026-10-30T12:00:01Z","event_ids":["shared"],"metrics":{"input_tokens":10},
            "content":[{"type":"action","action_id":"tool"}],
            "actions":[{"action_id":"tool","name":"read","metrics":{"input_tokens":7}}],
            "extensions":{"org.test.step":{"value":true}}
        }}),
        json!({"type":"step","trajectory_id":"trunk","step":{
            "source":"agent","step_id":2,"content":[{"type":"text","text":"trunk-only suffix"}]
        }}),
        child,
        json!({"type":"step","trajectory_id":"branch","step":{
            "source":"agent","step_id":2,"event_ids":["native"],"metrics":{"input_tokens":13},
            "content":[{"type":"text","text":"branchword"}],"end_time":"2026-10-30T12:00:03Z"
        }}),
        json!({"type":"extension","trajectory_id":"trunk","extension":{
            "namespace":"org.test.scope","data":{"secret":"trunk-only extension"}
        }}),
    ]
}

#[tokio::test]
async fn filtered_and_paged_deltas_are_independent_documents() {
    let engine = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
    let source = session();
    engine.ingest_atif(bytes(&source)).await.unwrap();
    let mut both = request(&["trunk", "branch"]);
    assert_eq!(
        engine.export_page(&both).await.unwrap().bytes,
        bytes(&source)
    );
    both.cursor = Some(String::new());
    both.limit = 1;
    let first = engine.export_page(&both).await.unwrap();
    assert_eq!(rows(&first.bytes)[2]["trajectory_id"], "trunk");
    both.cursor = Some(first.next_cursor.unwrap());
    let second = engine.export_page(&both).await.unwrap();
    assert!(second.next_cursor.is_none());
    let child = rows(&second.bytes);
    assert_eq!(child.len(), 5);
    assert!(
        !std::str::from_utf8(&second.bytes)
            .unwrap()
            .contains("trunk-only")
    );
    let t = &child[2]["trajectory"];
    assert_eq!(t["parent_trajectory_id"], "trunk");
    assert_eq!(t["parent_steps_excluded"], false);
    assert_eq!(t["first_step_id"], 1);
    assert_eq!(t["step_count"], 2);
    assert_eq!(t["final_metrics"]["total_steps"], 2);
    assert_eq!(t["final_metrics"]["total_input_tokens"], 30);
    assert_eq!(t["final_metrics"]["total_llm_calls"], 3);
    assert_eq!(t["final_metrics"]["total_duration_ms"], 3000.0);
    assert_eq!(
        t["final_metrics"]["extensions"]["org.test.usage"]["vendor"],
        1
    );
    assert!(child[1]["session"].get("final_metrics").is_none());
    let manifest = &child[0]["meta"]["manifest"];
    assert_eq!(manifest["trajectories"], json!([child[2]]));
    assert_eq!(manifest["sessions"], json!([child[1]]));
    let copied = &child[3]["step"];
    assert_eq!(copied["original_trajectory_id"], "trunk");
    assert_eq!(copied["original_trajectory_reason"], "retry");
    assert_eq!(copied["extensions"], source[3]["step"]["extensions"]);
    assert_eq!(copied["actions"], source[3]["step"]["actions"]);
    assert_eq!(child[4], source[6]);
    let query: ExportRequest =
        serde_json::from_value(json!({"q":"branchword","format":"atif2"})).unwrap();
    assert_eq!(
        engine.export_page(&query).await.unwrap().bytes,
        second.bytes
    );
    engine.shutdown().await;
}

#[tokio::test]
async fn nested_empty_delta_inherits_a_mid_step_fork_without_parent_suffix() {
    let engine = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
    let mut source = session();
    source[5]["trajectory"]["parent_step_id"] = 2.into();
    source.push(
        json!({"type":"trajectory","trajectory_id":"leaf","session_id":"sess","trajectory":{
            "agent":{"name":"tester"},"step_count":0,"parent_trajectory_id":"branch",
            "parent_step_id":2,"parent_reason":"candidate","parent_steps_excluded":true
        }}),
    );
    engine.ingest_atif(bytes(&source)).await.unwrap();
    let response = engine.export_page(&request(&["leaf"])).await.unwrap();
    let leaf = rows(&response.bytes);
    assert_eq!(leaf[2]["trajectory"]["step_count"], 2);
    assert_eq!(leaf[2]["trajectory"]["parent_step_id"], 2);
    assert_eq!(leaf[3]["step"]["original_trajectory_id"], "trunk");
    assert_eq!(leaf[4]["step"]["content"], source[6]["step"]["content"]);
    assert_eq!(leaf[4]["step"]["original_trajectory_id"], "trunk");
    assert_eq!(leaf[4]["step"]["original_trajectory_reason"], "retry");
    assert!(
        !std::str::from_utf8(&response.bytes)
            .unwrap()
            .contains("trunk-only")
    );
    let partial = rows(
        &engine
            .export_page(&request(&["leaf", "branch"]))
            .await
            .unwrap()
            .bytes,
    );
    assert_eq!(partial[4]["step"]["original_trajectory_id"], "trunk");
    // Its immediate parent is present, so the leaf remains in delta mode.
    assert_eq!(partial[5], source[8]);
    engine.shutdown().await;
}

#[tokio::test]
async fn replaced_or_deleted_parent_cannot_supply_a_different_prefix() {
    let engine = Arc::new(Dozo::open_in_memory(Config::default()).await.unwrap());
    let mut source = session();
    engine.ingest_atif(bytes(&source)).await.unwrap();
    let child = request(&["branch"]);
    source.truncate(5);
    source[3]["step"]["extensions"]["org.test.step"]["value"] = false.into();
    engine.ingest_atif(bytes(&source)).await.unwrap();
    for req in [&child, &request(&["trunk", "branch"])] {
        assert!(matches!(
            engine.export_page(req).await,
            Err(DozoError::InvalidInput(_))
        ));
    }
    // Drop the two superseded records so the erase count is the four
    // visible spans (the trajectory, both steps and its action).
    engine.compact_all().await.unwrap();
    let report = engine
        .delete_data(&DeleteRequest {
            trace_id: Some(trace_id("trunk").to_ulid_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(report.spans_deleted, 4);
    assert!(matches!(
        engine.export_page(&child).await,
        Err(DozoError::InvalidInput(_))
    ));
    engine.shutdown().await;
}

//! Exercise the wire boundary of the public ATIF codec, including live replay.
use std::sync::Arc;

use dozo_engine::atif::{decode_trajectories, encode_trajectories, trace_id};
use dozo_engine::{Config, Dozo};
use serde_json::{Value, json};

fn bytes(rows: &[Value]) -> Vec<u8> {
    rows.iter()
        .map(|r| format!("{r}\n"))
        .collect::<String>()
        .into_bytes()
}

fn rows() -> Vec<Value> {
    vec![
        json!({"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"trajectories"}}),
        json!({"type":"trajectory","trajectory_id":"t","trajectory":{"agent":{"name":"tester"}}}),
        json!({"type":"step","trajectory_id":"t","step":{"source":"agent","step_id":1}}),
    ]
}

fn exported(spans: &[dozo_engine::Span]) -> Vec<Value> {
    let output = encode_trajectories(spans).unwrap();
    std::str::from_utf8(&output)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}

#[test]
fn protojson_integers_become_numbers_only_at_declared_paths() {
    let mut doc = rows();
    let opaque = json!({"step_id":"0007","input_tokens":"119","source":{"size_bytes":"001"},
        "action_id":"4","model":{"context_window_tokens":"1234"}});
    doc[0]["meta"]["manifest"]["trajectories"] = json!([{
        "type":"trajectory","trajectory_id":"t","trajectory":{"step_count":"1"}
    }]);
    doc[1]["trajectory"] = json!({"step_count":"1","first_step_id":"1","trajectory_depth":"0",
        "agent":{"name":"tester","model":{"context_window_tokens":"2048","parameters":opaque}},
        "final_metrics":{"total_steps":"1","total_output_tokens":"9","granular":[{"output_tokens":"9"}]},
        "extensions":{"org.test.opaque":opaque}});
    doc[2]["step"] = json!({"source":"agent","step_id":"1","metrics":{
        "input_tokens":"50","cache_read_tokens":"3","prompt_token_ids":["2","1",4]},
        "content":[
            {"type":"data","data":opaque},
            {"type":"image","source":{"media_type":"image/png","size_bytes":"345","uri":"image.png"}},
            {"type":"text","text":"123","modified_fields":{"text":{"truncation":{"original_bytes":"124"}}}},
            {"type":"action","action_id":"007"}],
        "actions":[{"action_id":"007","name":"shell","arguments":opaque,"canonical":{
            "type":"shell_command","shell_command":{"command":"echo 1","exit_code":"-1"}}}]});
    let batch = decode_trajectories(&bytes(&doc), 1).unwrap();
    let result = exported(&batch.spans);
    let mut expected = doc;
    for (index, path, number) in [
        (0, "/meta/manifest/trajectories/0/trajectory/step_count", 1),
        (1, "/trajectory/step_count", 1),
        (1, "/trajectory/first_step_id", 1),
        (1, "/trajectory/trajectory_depth", 0),
        (1, "/trajectory/agent/model/context_window_tokens", 2048),
        (1, "/trajectory/final_metrics/total_steps", 1),
        (1, "/trajectory/final_metrics/total_output_tokens", 9),
        (1, "/trajectory/final_metrics/granular/0/output_tokens", 9),
        (2, "/step/step_id", 1),
        (2, "/step/metrics/input_tokens", 50),
        (2, "/step/metrics/cache_read_tokens", 3),
        (2, "/step/metrics/prompt_token_ids/0", 2),
        (2, "/step/metrics/prompt_token_ids/1", 1),
        (2, "/step/content/1/source/size_bytes", 345),
        (
            2,
            "/step/content/2/modified_fields/text/truncation/original_bytes",
            124,
        ),
        (2, "/step/actions/0/canonical/shell_command/exit_code", -1),
    ] {
        *expected[index].pointer_mut(path).unwrap() = json!(number);
    }
    assert_eq!(result, expected);
    let replay = decode_trajectories(&bytes(&result), 2).unwrap();
    assert_eq!(exported(&replay.spans), expected);

    // The ATIF schema leaves token IDs signed, unlike token counts.
    expected[2]["step"]["metrics"]["prompt_token_ids"][0] = json!("-2");
    let signed = decode_trajectories(&bytes(&expected), 3).unwrap();
    assert_eq!(
        exported(&signed.spans)[2]["step"]["metrics"]["prompt_token_ids"][0],
        -2
    );
}

#[test]
fn invalid_model_metadata_and_unknown_action_references_do_not_roundtrip() {
    let mut doc = rows();
    doc[2]["step"]["actions"] = json!([{"name":"test","action_id":"a"}]);
    for (index, path) in [
        (1, "/trajectory/agent"),
        (2, "/step"),
        (2, "/step/actions/0"),
    ] {
        let mut bad = doc.clone();
        bad[index].pointer_mut(path).unwrap()["model"] = json!({"name":true});
        assert!(decode_trajectories(&bytes(&bad), 1).is_err(), "{path}");
    }
    doc.push(
        json!({"type":"step","trajectory_id":"t","step":{"step_id":2,
        "source":"agent","content":[{"type":"action","action_id":"a"}]}}),
    );
    // An action declared on another step still does not resolve this marker.
    assert!(decode_trajectories(&bytes(&doc), 1).is_err());
}

#[test]
fn bounded_delta_inheritance_includes_empty_forks() {
    let mut doc = rows();
    for depth in 1..=33 {
        let parent = if depth == 1 {
            "t".into()
        } else {
            format!("t{}", depth - 1)
        };
        doc.push(
            json!({"type":"trajectory","trajectory_id":format!("t{depth}"),
            "trajectory":{"agent":{"name":"tester"},"parent_trajectory_id":parent,
                "parent_step_id":1,"parent_steps_excluded":true,"parent_reason":"retry"}}),
        );
    }
    assert!(decode_trajectories(&bytes(&doc[..doc.len() - 1]), 1).is_ok());
    assert!(decode_trajectories(&bytes(&doc), 1).is_err());
}

#[tokio::test]
async fn live_marker_waits_for_declaration_without_losing_its_content_position() {
    let temp = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: Some(temp.path().into()),
        auto_compact_wal_runs: 0,
        ..Default::default()
    };
    let engine = Arc::new(Dozo::open(config.clone()).await.unwrap());
    let prefix = [
        json!({"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"events"}}),
        json!({"type":"event","trajectory_id":"t","event":{"event_id":"e1",
            "timestamp":"2026-10-30T18:00:00Z","response_id":"reply","step":{"source":"agent",
                "content":[{"text":"before"},{"action_id":"later"},{"text":"after"}]}}}),
    ];
    engine.ingest_atif(bytes(&prefix)).await.unwrap();
    let spans = engine
        .trace_steps(trace_id("t"))
        .await
        .unwrap()
        .into_iter()
        .map(|step| step.span)
        .collect::<Vec<_>>();
    let partial = exported(&spans);
    assert_eq!(
        partial[2]["step"]["content"],
        json!([
        {"type":"text","text":"before"},{"type":"text","text":"after"}])
    );
    engine.shutdown().await;
    drop(engine);

    let engine = Arc::new(Dozo::open(config).await.unwrap());
    let declaration = [
        json!({"type":"event","trajectory_id":"t","event":{"event_id":"e2",
        "timestamp":"2026-10-30T18:00:01Z","response_id":"reply",
        "action":{"action_id":"later","name":"write"}}}),
    ];
    engine.ingest_atif(bytes(&declaration)).await.unwrap();
    let complete = engine
        .trace_steps(trace_id("t"))
        .await
        .unwrap()
        .into_iter()
        .map(|step| step.span)
        .collect::<Vec<_>>();
    let result = exported(&complete);
    assert_eq!(
        result[2]["step"]["content"],
        json!([{"type":"text","text":"before"},
        {"type":"action","action_id":"later"},{"type":"text","text":"after"}])
    );
    assert_eq!(result[2]["step"]["actions"][0]["action_id"], "later");
    let wrong_step = [
        json!({"type":"event","trajectory_id":"t","event":{"event_id":"e3",
        "timestamp":"2026-10-30T18:00:02Z","response_id":"other",
        "step":{"source":"agent","content":[{"action_id":"later"}]}}}),
    ];
    assert!(engine.ingest_atif(bytes(&wrong_step)).await.is_err());
    engine.shutdown().await;
}

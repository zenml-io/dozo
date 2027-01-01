use super::*;
use crate::atif::{decode_records, encode_trajectories};

fn header() -> Value {
    json!({"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"events"}})
}

fn event(n: u32, mut payload: Value) -> Value {
    payload["event_id"] = json!(format!("e{n}"));
    payload["timestamp"] = json!(format!("2026-12-01T10:00:{n:02}Z"));
    json!({"type":"event","session_id":"s","trajectory_id":"t","event":payload})
}

/// Pass each successful fold through the same codec as persisted spans.
fn project(rows: Vec<Value>) -> Result<Vec<Value>> {
    let mut stream = Stream::parse(rows)?;
    stream.deduplicate()?;
    let (records, _) = consolidate(&stream)?;
    let batch = decode_records(records.clone(), 42)?;
    let data = encode_trajectories(&batch.spans)?;
    assert_eq!(super::super::parse_jsonl(&data)?, records);
    Ok(records)
}

fn trajectory<'a>(rows: &'a [Value], id: &str) -> &'a Value {
    &rows
        .iter()
        .find(|r| r["type"] == "trajectory" && r["trajectory_id"] == id)
        .unwrap()["trajectory"]
}

#[test]
fn response_scoped_slices_preserve_signatures_media_and_late_usage() {
    let mut meta = header();
    meta["meta"]["extensions"] = json!({"org.example":{"agent":7}});
    let records = project(vec![
        header(), meta,
        event(0, json!({"trajectory":{"agent":{"name":"run","tools":[{"name":"fetch","parameters":{"x":1}}]}}})),
        event(1, json!({"step":{"source":"agent","content":[
            {"reasoning":{"text":"a"}},{"reasoning":{"text":"b"}},
            {"reasoning":{"text":"c","signature":"signed"}},
            {"reasoning":{"text":"d","summarized":true}},
            {"reasoning":{"text":"e"}},{"text":"out"}
        ],"metrics":{"input_tokens":10,"output_tokens":5}},
            "response_id":"first"})),
        event(2, json!({"step":{"source":"user","content":[{"text":"next"}]}})),
        event(3, json!({"step":{"source":"agent","content":[{"text":"second"}]},"response_id":"second"})),
        event(4, json!({"step":{"source":"agent","content":[
            {"text":"put"},{"text":"!","extensions":{"example":{"n":1}}},
            {"text":"done"},{"source":{"media_type":"image/png","uri":"store://image"}}
        ],"metrics":{"output_tokens":12}},"response_id":"first"})),
        event(5, json!({"step":{"source":"agent","metrics":{"input_tokens":20},"stop_reason":"completed"}})),
        event(6, json!({"trajectory":{"agent":{"tools":[{"name":"fetch","parameters":{"y":2}},{"name":"save"}]}}})),
    ]).unwrap();
    assert_eq!(records[0]["meta"]["extensions"]["org.example"]["agent"], 7);
    assert_eq!(
        records[1]["session"]["final_metrics"]["total_input_tokens"],
        30
    );
    assert_eq!(
        records[1]["session"]["final_metrics"]["total_output_tokens"],
        12
    );
    assert_eq!(records[1]["session"]["final_metrics"]["total_llm_calls"], 2);
    let agent = trajectory(&records, "t");
    assert_eq!(agent["status"], "completed");
    assert_eq!(
        agent["agent"]["tools"],
        json!([{"name":"fetch","parameters":{"y":2}},{"name":"save"}])
    );
    let first = &records[3]["step"];
    assert_eq!(first["event_ids"], json!(["e1", "e4"]));
    assert_eq!(
        first["metrics"],
        json!({"input_tokens":10,"output_tokens":12,"response_id":"first"})
    );
    assert_eq!(first["content"][0]["reasoning"]["text"], "ab");
    assert_eq!(first["content"][1]["reasoning"]["signature"], "signed");
    assert_eq!(first["content"][4]["text"], "output");
    assert_eq!(first["content"][5]["text"], "!");
    assert_eq!(first["content"][6]["text"], "done");
    assert_eq!(first["content"][7]["type"], "image");
    assert_eq!(records[5]["step"]["event_ids"], json!(["e3", "e5"]));
}

#[test]
fn action_updates_follow_the_declaration_and_only_output_advances_time() {
    let start = event(
        0,
        json!({"action":{"action_id":"run","name":"shell","arguments":{"original":1},
        "canonical":{"shell_command":{"command":"cargo test"}},
        "extensions":{"org.test":{"initial":1}}}}),
    );
    let records = project(vec![
        header(), start.clone(), start,
        event(1,json!({"action":{"action_id":"run","output":[{"text":"aaa"}],"approval":{"status":"approved"}}})),
        event(2,json!({"step":{"source":"agent","content":[{"text":"next"}]}})),
        event(3,json!({"action":{"action_id":"run","output":[{"text":"bbb"}],"error":{"code":"failed"}}})),
        event(4,json!({"action":{"action_id":"run","errored":false,"canonical":{"shell_command":{"exit_code":1}},
            "arguments":{"replacement":2},"extensions":{"org.test":{"updated":true}}}})),
    ]).unwrap();
    assert_eq!(trajectory(&records, "t")["step_count"], 2);
    let step = &records[3]["step"];
    assert_eq!(
        step["content"],
        json!([{"type":"action","action_id":"run"}])
    );
    assert_eq!(step["event_ids"], json!(["e0"]));
    let action = &step["actions"][0];
    assert_eq!(action["event_ids"], json!(["e0", "e1", "e3", "e4"]));
    assert_eq!(action["output"], json!([{"type":"text","text":"aaabbb"}]));
    assert_eq!(action["arguments"], json!({"replacement":2}));
    assert_eq!(action["extensions"]["org.test"], json!({"updated":true}));
    assert_eq!(
        action["canonical"],
        json!({"type":"shell_command","shell_command":{"command":"cargo test","exit_code":1}})
    );
    assert_eq!(action["errored"], true);
    assert_eq!(action["end_time"], "2026-12-01T10:00:03Z");
    assert_eq!(step["end_time"], action["end_time"]);
}

#[test]
fn retry_in_the_middle_of_a_step_does_not_double_count_usage() {
    let records = project(vec![
        header(),
        event(0,json!({"step":{"source":"user","content":[{"text":"go"}]}})),
        event(1,json!({"response_id":"r","step":{"source":"agent","content":[{"text":"shared "}],
            "metrics":{"input_tokens":7,"cost_usd":0.5}}})),
        event(2,json!({"response_id":"r","step":{"source":"agent","content":[{"text":"old"}]}})),
        event(3,json!({"branch":{"after_event_id":"e1"}})),
        event(4,json!({"branch":{"after_event_id":"e3"},"response_id":"r","step":{"source":"agent","content":[{"text":"new"}]}})),
    ]).unwrap();
    assert_eq!(records[4]["step"]["content"][0]["text"], "shared new");
    let child = trajectory(&records, "t#retry-1");
    assert_eq!(child["parent_step_id"], 2);
    assert_eq!(child["parent_event_id"], "e1");
    assert_eq!(child["first_step_id"], 2);
    let copy = &records[6]["step"];
    assert_eq!(copy["original_trajectory_id"], "t");
    assert_eq!(copy["original_trajectory_reason"], "retry");
    assert_eq!(copy["content"][0]["text"], "shared old");
    let usage = &records[1]["session"]["final_metrics"];
    assert_eq!(usage["total_llm_calls"], 1);
    assert_eq!(usage["total_input_tokens"], 7);
    assert_eq!(usage["total_cost_usd"], 0.5);
}

#[test]
fn late_action_and_subagent_follow_a_displaced_root_branch() {
    let mut sub = event(
        4,
        json!({"trajectory":{"parent_trajectory_id":"t","parent_reason":"subagent","parent_action_id":"a"}}),
    );
    sub["trajectory_id"] = json!("child");
    let records = project(vec![
        header(),
        event(
            0,
            json!({"step":{"source":"user","content":[{"text":"before"}]}}),
        ),
        event(1, json!({"action":{"action_id":"a","name":"save"}})),
        event(
            2,
            json!({"branch":{},"step":{"source":"user","content":[{"text":"after"}]}}),
        ),
        event(
            3,
            json!({"action":{"action_id":"a","output":[{"text":"late"}]}}),
        ),
        sub,
    ])
    .unwrap();
    assert_eq!(trajectory(&records, "t")["step_count"], 1);
    let subagent = trajectory(&records, "child");
    assert_eq!(subagent["parent_trajectory_id"], "t#rewind-1");
    assert_eq!(subagent["parent_step_id"], 2);
    assert_eq!(
        subagent["ancestor_trajectory_ids"],
        json!(["t", "t#rewind-1"])
    );
    assert_eq!(
        records[6]["step"]["actions"][0]["output"][0]["text"],
        "late"
    );
}

#[test]
fn compaction_and_metadata_spawn_sites_refer_to_the_last_opened_step() {
    let child = |id: &str, n: u32| {
        let mut row = event(
            n,
            json!({"trajectory":{"parent_trajectory_id":"t","parent_event_id":"e4","parent_reason":"subagent"}}),
        );
        row["trajectory_id"] = json!(id);
        row
    };
    let records = project(vec![
        header(),
        event(0,json!({"trajectory":{"agent":{"name":"run"}}})),
        event(1,json!({"step":{"source":"user","content":[{"text":"go"}]}})),
        event(2,json!({"step":{"source":"system","compaction":{"event_id_start":"e0","event_id_end":"e1"}}})),
        event(3,json!({"step":{"source":"system","compaction":{"summary":"prior context"}}})),
        event(4,json!({"trajectory":{"title":"active"}})),
        child("zz",5),child("aa",6),
    ]).unwrap();
    assert_eq!(
        trajectory(&records, "t")["child_trajectory_ids"],
        json!(["zz", "aa"])
    );
    assert_eq!(trajectory(&records, "aa")["parent_step_id"], 2);
    assert_eq!(records[4]["step"]["compaction"]["step_id_start"], 1);
    assert_eq!(records[4]["step"]["compaction"]["step_id_end"], 1);
    assert_eq!(records[4]["step"]["compaction"]["summary"], "prior context");
}

#[test]
fn inconsistent_events_are_rejected_before_publication() {
    let a = event(
        0,
        json!({"step":{"source":"agent","content":[{"text":"ok"}]}}),
    );
    let b = event(
        0,
        json!({"step":{"source":"agent","content":[{"text":"sensitive replacement"}]}}),
    );
    let message = project(vec![header(), a, b]).unwrap_err().to_string();
    assert!(message.contains("event_id"));
    assert!(!message.contains("sensitive"));
    for bad in [
        json!({"step":{"source":"agent","content":[{"text":"ok"},{"text":"bad","data":{"x":42}}]}}),
        json!({"step":{"source":"user"},"trajectory":{}}),
        json!({"step":{"source":"agent","actions":[{"action_id":"t"}]}}),
        json!({"action":{"action_id":"unknown","output":[{"text":"not declared"}]}}),
        json!({"trajectory":{"agent":123}}),
        json!({"step":{"source":"agent","content":[{"text":"bad","type":"image"}]}}),
    ] {
        assert!(project(vec![header(), event(0, bad)]).is_err());
    }
}

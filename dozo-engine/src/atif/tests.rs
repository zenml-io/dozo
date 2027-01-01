use atif_json::{Value, json};

use super::*;

fn header() -> Value {
    json!({"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"trajectories"}})
}

fn trajectory(id: &str) -> Value {
    json!({"type":"trajectory","trajectory_id":id,"trajectory":{"agent":{"name":"tester"}}})
}

fn step(id: &str, number: usize) -> Value {
    json!({"type":"step","trajectory_id":id,"step":{"source":"agent","step_id":number}})
}

fn ndjson(rows: &[Value]) -> Vec<u8> {
    let mut bytes = vec![];
    for row in rows {
        atif_json::to_writer(&mut bytes, row).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

fn attributes(span: &Span) -> Value {
    atif_json::from_str(&span.attributes_json).unwrap()
}

fn extension() -> Value {
    json!({"type":"extension","extension":{"namespace":"dev.example.analysis","data":{"verdict":"ok"}}})
}

fn reject(rows: &[Value], needle: &str) {
    let err = decode_trajectories(&ndjson(rows), 1).unwrap_err();
    assert!(matches!(err, DozoError::InvalidInput(_)), "{err}");
    assert!(err.to_string().contains(needle), "{err}");
}

fn fixture() -> Vec<Value> {
    let ts = "2026-10-30T19:00:02.123456+01:00";
    vec![
        json!({"type":"meta","meta":{
            "schema_version":"ATIF-v2.0","document_type":"trajectories","create_time":ts,
            "extensions":{"org.example.docs":{"api_key":"opaque-non-harbor-data"}},
            "manifest":{
                "sessions":[{"type":"session","session_id":"session","session":{"title":"調査"}}],
                "trajectories":[
                    {"type":"trajectory","trajectory_id":"sub","trajectory":{"title":"private child"}},
                    {"type":"trajectory","trajectory_id":"parent","trajectory":{"step_count":2}}
                ]
            }
        }}),
        extension(),
        json!({"type":"session","session_id":"session","session":{
            "title":"調査","extensions":{"org.example.session":{"labels":[1,2,3]}}
        }}),
        json!({"type":"trajectory","trajectory_id":"parent","session_id":"session","trajectory":{
            "agent":{"name":"agent","model":{"name":"m","provider":"p"}},
            "status":"completed","step_count":2,"first_step_id":1,
            "extensions":{"org.example.agent":{"theme":"dark"}}
        }}),
        json!({"type":"step","trajectory_id":"parent","session_id":"session","step":{
            "source":"user","step_id":1,"content":[{"type":"text","text":"line\u{2028}separator"}]
        }}),
        json!({"type":"trajectory","trajectory_id":"sub","session_id":"session","trajectory":{
            "agent":{"name":"helper"},"title":"private child",
            "parent_reason":"subagent","parent_trajectory_id":"parent","parent_step_id":2,
            "parent_action_id":"delegate","step_count":1,"status":"failed"
        }}),
        json!({"type":"extension","session_id":"session",
            "extension":{"namespace":"org.example.shared","data":{"scope":"session"}}}),
        json!({"type":"step","trajectory_id":"sub","step":{
            "source":"agent","step_id":1,"error":{"message":"private failure"}
        }}),
        json!({"type":"step","trajectory_id":"parent","step":{
            "source":"agent","step_id":2,"start_time":ts,
            "event_ids":["begin","end"],
            "metrics":{"input_tokens":1200,"output_tokens":50,"reasoning_tokens":17,"cost_usd":0.012},
            "content":[
                {"type":"reasoning","reasoning":{"text":"first","signature":"abc"}},
                {"type":"text","text":"delegating"},
                {"type":"reasoning","reasoning":{"text":"second","summarized":true}},
                {"type":"image","source":{"media_type":"image/png","uri":"file:///not/read.png"}},
                {"type":"action","action_id":"delegate"}
            ],
            "actions":[
                {"name":"write_file","action_id":"write","parent_action_id":"delegate",
                    "arguments":{"path":"fixed.txt"},"output":[{"type":"text","text":"saved"}]},
                {"name":"subagent","action_id":"delegate","arguments":{"brief":"look up"}}
            ],
            "extensions":{"org.example.step":{"raw":{"ids":["α","β"]}}}
        }}),
        json!({"type":"extension","trajectory_id":"sub",
            "extension":{"namespace":"org.example.child","data":{"note":"private child extension"}}}),
        extension(),
    ]
}

#[test]
fn round_trip_interleaved_records_and_project_every_action() {
    let source = fixture();
    let mut body = "\u{feff}".as_bytes().to_vec();
    body.extend(
        String::from_utf8(ndjson(&source))
            .unwrap()
            .replace('\n', "\r\n")
            .as_bytes(),
    );
    let mut spans = decode_trajectories(&body, 99).unwrap().spans;
    assert_eq!(spans.len(), 7);
    assert!(
        spans
            .iter()
            .all(|s| s.thread_id.0 == "session" && s.arrival_time_ms == 99)
    );
    assert!(
        spans
            .iter()
            .all(|s| !attributes(s)["atif"]["trajectory_id"].is_null())
    );
    let root = spans
        .iter()
        .find(|s| s.span_id == SpanId(trace_id("parent").0))
        .unwrap();
    let subagent = spans
        .iter()
        .find(|s| s.span_id == SpanId(trace_id("sub").0))
        .unwrap();
    assert_eq!(subagent.parent_span_id, Some(root.span_id));
    assert_eq!(
        attributes(subagent)["atif"]["parent_trajectory_id"],
        "parent"
    );
    assert_eq!(subagent.status, "error");
    let llm = spans
        .iter()
        .find(|s| s.completion.as_deref() == Some("delegating"))
        .unwrap();
    assert_eq!(llm.parent_span_id, Some(root.span_id));
    assert_eq!(llm.model.as_deref(), Some("m"));
    assert_eq!(llm.provider.as_deref(), Some("p"));
    assert_eq!(
        llm.start_time_ms,
        chrono::DateTime::parse_from_rfc3339("2026-10-30T18:00:02.123Z")
            .unwrap()
            .timestamp_millis()
    );
    assert_eq!(
        (llm.input_tokens, llm.output_tokens, llm.cost_usd),
        (1200, 50, 0.012)
    );
    let attrs = attributes(llm);
    assert_eq!(attrs["atif"]["reasoning_content"], "first\nsecond");
    assert_eq!(
        attrs["atif"]["media_refs"][0]["uri"],
        "file:///not/read.png"
    );
    assert_eq!(
        attrs["atif"]["extensions"]["org.example.step"]["raw"]["ids"][1],
        "β"
    );
    let delegate = spans.iter().find(|s| s.name == "subagent").unwrap();
    let write = spans.iter().find(|s| s.name == "write_file").unwrap();
    assert_eq!(delegate.parent_span_id, Some(llm.span_id));
    assert_eq!(write.parent_span_id, Some(delegate.span_id));
    assert!(write.tool_io_text.as_deref().unwrap().contains("fixed.txt"));
    assert!(!llm.attributes_json.contains("fixed.txt"));
    spans.reverse();
    let exported = encode_trajectories(&spans).unwrap();
    assert_eq!(parse_jsonl(&exported).unwrap(), source);
    let restored = decode_trajectories(&exported, 888).unwrap().spans;
    assert_eq!(records(&restored).unwrap(), source);
    let keys = |ss: &[Span]| {
        ss.iter()
            .map(|s| (s.trace_id, s.span_id))
            .collect::<HashSet<_>>()
    };
    assert_eq!(keys(&spans), keys(&restored));
}

#[test]
fn filtered_export_never_copies_sibling_extensions_or_payloads() {
    let mut spans = decode_records(fixture(), 100).unwrap().spans;
    spans.retain(|s| s.trace_id == trace_id("parent"));
    for span in &spans {
        assert!(!span.attributes_json.contains("private"));
    }
    let rows = records(&spans).unwrap();
    assert_eq!(
        rows[0]["meta"]["manifest"]["trajectories"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(rows.iter().filter(|r| r["type"] == "extension").count(), 3);
    assert_eq!(rows.iter().filter(|r| r["type"] == "session").count(), 1);
    assert_eq!(
        rows[0]["meta"]["extensions"]["org.example.docs"]["api_key"],
        "opaque-non-harbor-data"
    );
    let mut missing = spans.clone();
    missing.retain(|s| s.name != "write_file");
    assert!(encode_trajectories(&missing).is_err());
    spans.retain(|s| s.span_type != "user");
    assert!(encode_trajectories(&spans).is_err());
    assert_eq!(records(&[]).unwrap(), vec![header()]);
}

#[test]
fn empty_and_standalone_subagent_roots_round_trip() {
    let mut t = trajectory("sole");
    t["trajectory"]["parent_reason"] = "subagent".into();
    t["trajectory"]["parent_trajectory_id"] = "elsewhere".into();
    t["trajectory"]["step_count"] = 0.into();
    let rows = vec![header(), t];
    let spans = decode_records(rows.clone(), 42).unwrap().spans;
    assert_eq!(spans.len(), 1);
    assert_eq!(
        spans[0].parent_span_id,
        Some(SpanId(trace_id("elsewhere").0))
    );
    assert_eq!(records(&spans).unwrap(), rows);
    assert_eq!(trace_id("000000000000000000000000000000ff"), TraceId(255));
    assert_eq!(trace_id(&TraceId(255).to_ulid_string()), TraceId(255));
    assert_ne!(trace_id("sole"), trace_id("Sole"));
}

#[test]
fn step_and_action_replacements_keep_their_ids() {
    let mut rows = fixture();
    let old = decode_records(rows.clone(), 19).unwrap().spans;
    rows[8]["step"]["actions"][0]["output"][0]["text"] = "updated".into();
    let new = decode_records(rows.clone(), 20).unwrap().spans;
    let mut both = old;
    both.extend(new);
    let winners = crate::dedup::dedup_batch(both);
    assert_eq!(winners.len(), 7);
    assert!(winners.iter().all(|s| s.arrival_time_ms == 20));
    assert_eq!(records(&winners).unwrap(), rows);
}

#[test]
fn harbor_bundle_preserves_outcome_but_strips_credentials_before_projection_and_export() {
    let envelope = json!({"trajectories":[{
        "source_id":"trial/agent/trajectory.atif.jsonl",
        "records":[header(),trajectory("one"),step("one",1)],
        "harbor_result":{"id":"trial-id","task_name":"test-auth",
            "config":{"env":{"OPENAI_API_KEY":"SECRET-1"}},
            "agent_result":{"metadata":{"raw":"SECRET-2"}},"new_untrusted_key":"SECRET-3",
            "verifier_result":{"rewards":{"reward":0,"other":0.415},"details":[
                {"passed":false,"Authorization":"SECRET-4","api-key":"SECRET-5","token":"SECRET-6"},
                {"link":"https://user:SECRET-7@example.invalid/result", "location":"s3://bucket/ok",
                 "url":"https://example.invalid/?X-Amz-Signature=SECRET-8", "other":"Basic SECRET-9"}
            ]}}
    }]});
    let body = atif_json::to_vec_pretty(&envelope).unwrap();
    let spans = decode_trajectories(&body, 1).unwrap().spans;
    for s in &spans {
        assert!(!s.attributes_json.contains("SECRET"));
        let attrs = attributes(s);
        assert_eq!(attrs["harbor"]["trial_id"], "trial-id");
        assert_eq!(attrs["harbor"]["task_name"], "test-auth");
        assert_eq!(attrs["harbor"]["passed"], false);
        assert_eq!(attrs["harbor"]["reward"], 0);
        assert_eq!(s.status, "ok");
    }
    let root = &spans[0];
    assert_eq!(
        attributes(root)["harbor"]["verifier_result"]["rewards"]["other"],
        0.415
    );
    assert_eq!(
        attributes(root)["harbor"]["verifier_result"]["details"][0],
        json!({"passed":false})
    );
    assert_eq!(
        attributes(root)["harbor"]["verifier_result"]["details"][1]["location"],
        "s3://bucket/ok"
    );
    let exported = encode_trajectories(&spans).unwrap();
    assert!(!std::str::from_utf8(&exported).unwrap().contains("SECRET"));
    let again = decode_trajectories(&exported, 10).unwrap().spans;
    assert_eq!(attributes(&again[0])["harbor"], attributes(root)["harbor"]);
}

#[test]
fn harbor_extension_respects_explicit_pass_status_and_avoids_guessing_nonbinary_thresholds() {
    let mut t = trajectory("x");
    let key = "com.harborframework.harbor";
    t["trajectory"]["extensions"][key] = json!({"trial_id":"trial-2","task_name":"task",
        "verifier_result":{"reward":0.5,"api_key":"restricted","other_score":1.0}});
    let no_pass = decode_records(vec![header(), t.clone()], 1).unwrap();
    assert!(attributes(&no_pass.spans[0])["harbor"]["passed"].is_null());
    t["trajectory"]["extensions"][key]["verifier_result"]["passed"] = true.into();
    let explicit = decode_records(vec![header(), t], 2).unwrap();
    assert_eq!(attributes(&explicit.spans[0])["harbor"]["passed"], true);
    assert!(!explicit.spans[0].attributes_json.contains("restricted"));
}

#[test]
fn delta_mode_uses_prior_coverage_including_empty_forks() {
    let mut b = trajectory("b");
    let mut c = trajectory("c");
    for (row, parent) in [(&mut b, "a"), (&mut c, "b")] {
        row["trajectory"]["parent_reason"] = "retry".into();
        row["trajectory"]["parent_trajectory_id"] = parent.into();
        row["trajectory"]["parent_steps_excluded"] = true.into();
        row["trajectory"]["parent_step_id"] = 1.into();
    }
    let mut rows = vec![header(), trajectory("a"), step("a", 1), b, c, step("c", 2)];
    let spans = decode_records(rows.clone(), 1).unwrap().spans;
    assert_eq!(records(&spans).unwrap(), rows);
    let child: Vec<_> = spans
        .into_iter()
        .filter(|s| s.trace_id == trace_id("c"))
        .collect();
    assert!(encode_trajectories(&child).is_err());
    rows[3]["trajectory"]
        .as_object_mut()
        .unwrap()
        .remove("parent_step_id");
    reject(&rows, "inherited");
    rows.swap(3, 4);
    reject(&rows, "earlier");
}

#[test]
fn cycle_and_depth_limits_are_order_independent() {
    let chain = |depth: usize| {
        let mut rows = vec![header()];
        for n in (0..=depth).rev() {
            let mut t = trajectory(&format!("t{n}"));
            if n > 0 {
                t["trajectory"]["parent_reason"] = "subagent".into();
                t["trajectory"]["parent_trajectory_id"] = format!("t{}", n - 1).into();
            }
            rows.push(t);
        }
        rows
    };
    assert_eq!(decode_records(chain(32), 1).unwrap().spans.len(), 33);
    reject(&chain(33), "32 levels");
    let mut rows = chain(2);
    rows[3]["trajectory"]["parent_reason"] = "subagent".into();
    rows[3]["trajectory"]["parent_trajectory_id"] = "t2".into();
    reject(&rows, "cycle");
    let mut s = step("a", 1);
    s["step"]["actions"] = json!([
        {"name":"tool","action_id":"a","parent_action_id":"b"},
        {"name":"tool","action_id":"b","parent_action_id":"a"}
    ]);
    reject(&[header(), trajectory("a"), s], "cycle");
}

#[test]
fn structural_errors_are_rejected_atomically_without_echoing_payloads() {
    reject(&[header(), header()], "unexpected");
    reject(&[header(), json!({"type":"event"})], "unexpected");
    reject(&[header(), step("a", 1), trajectory("a")], "earlier");
    reject(&[header(), trajectory("a"), trajectory("a")], "duplicate");
    reject(&[header(), trajectory("a"), step("a", 2)], "step_id 1");
    reject(
        &[header(), trajectory("a"), step("a", 1), step("a", 3)],
        "contiguous",
    );
    let mut t = trajectory("a");
    t["trajectory"]["step_count"] = "4".into();
    reject(&[header(), t], "step_count");
    let mut bad = step("a", 1);
    bad["step"]["start_time"] = "2026-10-30T18:00:01".into();
    reject(&[header(), trajectory("a"), bad], "timezone");
    let err = decode_trajectories(b"{\"type\":\"meta\"}\n{\"secret\":\"never-echo", 1).unwrap_err();
    assert!(!err.to_string().contains("never-echo"));
}

#[test]
fn independent_documents_merge_without_duplicate_headers_or_loss_of_extensions() {
    let mut spans = Vec::new();
    for id in ["one", "two"] {
        let mut h = header();
        h["meta"]["extensions"]["dev.example.source"] = json!({"name":id});
        let mut t = trajectory(id);
        t["session_id"] = "same".into();
        let session = json!({"type":"session","session_id":"same","session":{"title":id}});
        spans.extend(
            decode_records(vec![h, session, t, extension()], 1)
                .unwrap()
                .spans,
        );
    }
    let output = records(&spans).unwrap();
    for (kind, n) in [("meta", 1), ("session", 1), ("trajectory", 2)] {
        assert_eq!(output.iter().filter(|r| r["type"] == kind).count(), n);
    }
    for id in ["one", "two"] {
        assert!(output.iter().any(
            |r| r["extension"]["data"]["meta"]["extensions"]["dev.example.source"]["name"] == id
        ));
    }
    let restored = decode_records(output.clone(), 1).unwrap();
    assert_eq!(records(&restored.spans).unwrap(), output);
}

#[test]
fn independent_harbor_trials_keep_separate_results_on_reimport() {
    let trial = |id: &str, reward: u64| {
        json!({
            "records":[header(),trajectory(id),step(id,1)],
            "harbor_result":{"id":id,"task_name":format!("{id}-task"),"verifier_result":{"rewards":{"reward":reward}}}
        })
    };
    let body = json!({"trajectories":[trial("a",0),trial("b",1)]}).to_string();
    let batch = decode_trajectories(body.as_bytes(), 1).unwrap();
    let exported = encode_trajectories(&batch.spans).unwrap();
    let restored = decode_trajectories(&exported, 2).unwrap();
    for s in restored.spans {
        let id = if s.trace_id == trace_id("a") {
            "a"
        } else {
            "b"
        };
        let attrs = attributes(&s);
        assert_eq!(attrs["harbor"]["trial_id"], id);
        assert_eq!(attrs["harbor"]["passed"], id == "b");
        assert_eq!(attrs["harbor"]["task_name"], format!("{id}-task"));
    }
}

#[test]
fn partial_session_omits_stale_totals_but_preserves_full_exports() {
    let mut rows = fixture();
    let totals = json!({"total_steps":3, "total_input_tokens":1200});
    rows[0]["meta"]["manifest"]["sessions"][0]["session"]["final_metrics"] = totals.clone();
    rows[2]["session"]["final_metrics"] = totals;
    let mut batch = decode_records(rows.clone(), 1).unwrap();
    assert_eq!(records(&batch.spans).unwrap(), rows);
    batch.spans.retain(|s| s.trace_id == trace_id("parent"));
    let partial = records(&batch.spans).unwrap();
    assert!(partial[0]["meta"]["manifest"]["sessions"][0]["session"]["final_metrics"].is_null());
    assert!(partial[2]["session"]["final_metrics"].is_null());
    assert_eq!(partial[2]["session"]["title"], "調査");

    let mut orphan = extension();
    orphan["trajectory_id"] = "missing".into();
    reject(
        &[header(), trajectory("a"), orphan],
        "no matching trajectory",
    );
}

#[test]
fn opaque_extension_numbers_never_pass_through_f64() {
    // Decimal rounding here could turn a near-pass into a perfect score or
    // change a vendor's 128-bit identifier. Assert against the original text
    // instead of comparing two values rounded by the same JSON parser.
    let source = br#"{"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"trajectories"}}
{"type":"trajectory","trajectory_id":"a","trajectory":{"agent":{"name":"tester"},"extensions":{"org.example":{"id":123456789012345678901234567890123,"score":0.9999999999999999}}}}
{"type":"step","trajectory_id":"a","step":{"step_id":1,"source":"agent","extensions":{"org.example":{"decimal":0.123456789123456789123456789}}}}
"#;
    let batch = decode_trajectories(source, 1).unwrap();
    let output = String::from_utf8(encode_trajectories(&batch.spans).unwrap()).unwrap();
    for number in [
        "123456789012345678901234567890123",
        "0.9999999999999999",
        "0.123456789123456789123456789",
    ] {
        assert!(output.contains(number), "{number} lost in {output}");
    }
}

#[test]
fn shared_session_metadata_stays_with_its_source_and_local_outcomes_win() {
    let namespace = "io.zenml.dozo.harbor";
    let mut h = header();
    h["meta"]["extensions"][namespace] = json!({"reward":0});
    let mut session = json!({"type":"session","session_id":"same","session":{}});
    session["session"]["extensions"][namespace] = json!({"trial_id":"trial1"});
    let mut one = trajectory("one");
    one["session_id"] = "same".into();
    one["trajectory"]["extensions"][namespace] = json!({"reward":1});
    let mut two = trajectory("two");
    two["session_id"] = "same".into();
    let mut spans = decode_records(vec![h, session, one], 1).unwrap().spans;
    spans.extend(decode_records(vec![header(), two], 2).unwrap().spans);
    for _ in 0..2 {
        let find = |id| attributes(spans.iter().find(|s| s.trace_id == trace_id(id)).unwrap());
        assert_eq!(
            find("one")["harbor"],
            json!({"trial_id":"trial1","passed":true,"reward":1})
        );
        assert!(find("two")["harbor"].is_null());
        spans = decode_records(records(&spans).unwrap(), 3).unwrap().spans;
    }
}

#[test]
fn harbor_numeric_metrics_and_plain_language_survive_redaction() {
    let trial = json!({"records":[header(),trajectory("one")],"harbor_result":{
        "task_name":"basic shell challenge",
        "verifier_result":{"rewards":{"tokens":4,"secret_detection":0.95,"access_token":"sensitive"},
        "details":{"note":"Basic test suite passed","other":"Bearer sensitive"}}}});
    let spans = decode_trajectories(&atif_json::to_vec(&trial).unwrap(), 1)
        .unwrap()
        .spans;
    assert!(!spans[0].attributes_json.contains("sensitive"));
    let fields = attributes(&spans[0]);
    assert_eq!(fields["harbor"]["task_name"], "basic shell challenge");
    let verifier = &fields["harbor"]["verifier_result"];
    assert_eq!(
        verifier["rewards"],
        json!({"tokens":4,"secret_detection":0.95})
    );
    assert_eq!(verifier["details"]["note"], "Basic test suite passed");
}

#[test]
fn harbor_entries_are_validated_as_one_graph() {
    let entry = |id: &str, parent: &str| {
        let mut t = trajectory(id);
        t["trajectory"]["parent_reason"] = "subagent".into();
        t["trajectory"]["parent_trajectory_id"] = parent.into();
        json!({"records":[header(),t]})
    };
    let bundle = json!({"trajectories":[entry("a", "b"), entry("b", "a")]});
    let error = decode_trajectories(&atif_json::to_vec(&bundle).unwrap(), 1).unwrap_err();
    assert!(error.to_string().contains("cycle"), "{error}");
}

#[test]
fn harbor_only_infers_pass_from_an_exact_binary_score() {
    for (spelling, expected) in [
        ("0.00", json!(false)),
        ("10.0e-1", json!(true)),
        ("0.99999999999999999999999999999999", Value::Null),
        ("1.00000000000000000000000000000001", Value::Null),
        ("1e-544", Value::Null),
    ] {
        let score: Value = atif_json::from_str(spelling).unwrap();
        let mut t = trajectory("trial");
        t["trajectory"]["extensions"]["io.zenml.dozo.harbor"] = json!({"reward":score});
        let mut h = header();
        h["meta"]["extensions"]["io.zenml.dozo.harbor"] = json!({"reward":1});
        let spans = decode_records(vec![h, t], 42).unwrap().spans;
        let projected = &attributes(&spans[0])["harbor"];
        assert_eq!(projected["reward"], score);
        assert_eq!(projected["passed"], expected, "{spelling}");
    }
}

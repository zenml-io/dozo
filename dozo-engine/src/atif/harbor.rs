//! Harbor trial metadata is untrusted. Keep configuration and credentials out
//! of both the query projection and the copy used for round-trip export. Trace
//! text and user-supplied tool arguments are never interpreted as credentials.

use atif_json::{Value, json};

use super::invalid;
use crate::Result;

const NAMESPACE: &str = "io.zenml.dozo.harbor";

/// Projection and live checkpoints both write the ATIF object first. The
/// cheap prefix check keeps normal JSON/OTLP runs off this parsing path.
pub(crate) fn is_harbor(span: &crate::Span) -> bool {
    let text = &span.attributes_json;
    text.starts_with(r#"{"atif":{"#)
        && text.contains(r#""harbor":{"#)
        && atif_json::from_str::<Value>(text)
            .is_ok_and(|v| v["harbor"].is_object() && v["atif"]["wire"][0]["kind"].is_string())
}

fn harbor_namespace(s: &str) -> bool {
    matches!(
        s,
        "harbor"
            | "harbor_result"
            | "com.harborframework"
            | "com.harborframework.harbor"
            | NAMESPACE
    ) || s.ends_with(".harbor")
}

fn private_key(key: &str) -> bool {
    let k: String = key
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();
    matches!(
        k.as_str(),
        "config"
            | "configuration"
            | "agentresult"
            | "env"
            | "environment"
            | "envvars"
            | "headers"
            | "auth"
            | "tokens"
            | "xamzsignature"
            | "cookie"
            | "cookies"
            | "setcookie"
    ) || [
        "apikey",
        "accesskey",
        "secret",
        "password",
        "passwd",
        "authorization",
        "credential",
        "privatekey",
        "bearer",
        "authkey",
    ]
    .iter()
    .any(|needle| k.contains(needle))
        || k.ends_with("token")
}

fn credential_value(value: &str) -> bool {
    let value = value.trim();
    let mut parts = value.split_ascii_whitespace();
    if parts
        .next()
        .is_some_and(|s| s.eq_ignore_ascii_case("bearer") || s.eq_ignore_ascii_case("basic"))
        && parts.next().is_some()
        && parts.next().is_none()
    {
        return true;
    }
    let Some((_, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority.contains('@')
        || rest.split_once('?').is_some_and(|(_, query)| {
            query
                .split('&')
                .filter_map(|field| field.split_once('='))
                .any(|(key, _)| {
                    private_key(key)
                        || key.eq_ignore_ascii_case("sig")
                        || key.eq_ignore_ascii_case("signature")
                })
        })
}

fn scrub(value: &mut Value) {
    scrub_inner(value, false);
}

fn scrub_inner(value: &mut Value, rewards: bool) {
    match value {
        Value::Object(map) => {
            // Verifier reward dimensions are arbitrary named numbers. Metrics
            // such as "tokens" and "secret_detection" are not credentials.
            map.retain(|key, v| (rewards && v.is_number()) || !private_key(key));
            for (key, v) in map {
                scrub_inner(v, key == "rewards");
            }
        }
        Value::Array(values) => values.iter_mut().for_each(scrub),
        Value::String(s) if credential_value(s) => {
            *s = "[redacted]".into();
        }
        _ => {}
    }
}

/// Apply only to the outcome envelope. Harbor's full trial result can include
/// credentials even under fields we have never seen. A new top-level key
/// therefore requires deliberate inclusion.
fn outcome(result: &mut Value) {
    if let Some(map) = result.as_object_mut() {
        map.retain(|key, _| {
            matches!(
                key.as_str(),
                "id" | "trial_id"
                    | "trial_name"
                    | "task_name"
                    | "task_checksum"
                    | "step_name"
                    | "source"
                    | "agent_info"
                    | "verifier_result"
                    | "exception_info"
                    | "started_at"
                    | "finished_at"
                    | "agent_execution"
                    | "reward"
                    | "passed"
            )
        });
    }
    scrub(result);
}

/// Clean known Harbor containers without changing unrelated opaque extensions.
pub(crate) fn sanitize_record(record: &mut Value) {
    match record {
        Value::Object(map) => {
            if let Some(result) = map.get_mut("harbor_result") {
                outcome(result);
            }
            if let Some(result) = map.get_mut("harbor") {
                scrub(result);
            }
            if let Some(result) = map.get_mut("verifier_result") {
                scrub(result);
            }
            if map
                .get("namespace")
                .and_then(Value::as_str)
                .is_some_and(harbor_namespace)
                && let Some(data) = map.get_mut("data")
            {
                scrub(data);
            }
            if map.get("namespace").and_then(Value::as_str) == Some(super::SOURCE)
                && let Some(data) = map.get_mut("data")
            {
                sanitize_record(data);
            }
            if let Some(extensions) = map.get_mut("extensions").and_then(Value::as_object_mut) {
                for (key, payload) in extensions {
                    if harbor_namespace(key) || payload.get("verifier_result").is_some() {
                        scrub(payload);
                    }
                }
            }
            // Only descend into ATIF structures. Arbitrary JSON (including
            // Action.arguments and ContentPart.data) is application content.
            for key in [
                "meta",
                "manifest",
                "event",
                "session",
                "sessions",
                "trajectory",
                "trajectories",
                "step",
                "actions",
                "action",
                "agent",
                "model",
                "content",
                "output",
                "extension",
                "metrics",
                "final_metrics",
            ] {
                if let Some(nested) = map.get_mut(key) {
                    sanitize_record(nested);
                }
            }
        }
        Value::Array(rows) => rows.iter_mut().for_each(sanitize_record),
        _ => {}
    }
}

/// Store a sanitized Kitaru Harbor bundle result as an ordinary ATIF inline
/// extension. The exported NDJSON then carries the trial result on re-import.
pub(super) fn attach(rows: &mut [Value], mut result: Value) -> Result<()> {
    if result.is_null() {
        return Ok(());
    }
    if !result.is_object() {
        return Err(invalid("harbor_result must be an object"));
    }
    outcome(&mut result);
    let meta = rows
        .first_mut()
        .and_then(|r| r.get_mut("meta"))
        .filter(|m| m.is_object())
        .ok_or_else(|| invalid("missing Harbor ATIF meta record"))?;
    if meta["extensions"].is_null() {
        meta["extensions"] = json!({});
    }
    let extensions = meta["extensions"]
        .as_object_mut()
        .ok_or_else(|| invalid("invalid meta.extensions"))?;
    if extensions.contains_key(NAMESPACE) {
        return Err(invalid("conflicting Harbor result extension"));
    }
    extensions.insert(NAMESPACE.into(), result);
    Ok(())
}

fn binary_reward(value: &Value) -> Option<bool> {
    // Rounding to f64 first can turn a near-pass into 1.0 or a tiny positive
    // reward into 0.0. An exact decimal one has a single nonzero digit (1).
    let number = value.as_number()?;
    let mantissa = number.as_str().split(['e', 'E']).next()?;
    let mut digits = mantissa.bytes().filter(|d| matches!(d, b'1'..=b'9'));
    match (digits.next(), digits.next()) {
        (None, _) => Some(false),
        (Some(b'1'), None) if number.as_f64() == Some(1.0) => Some(true),
        _ => None,
    }
}

fn read_outcome(raw: &Value, attrs: &mut Value) {
    let source = raw.get("harbor_result").unwrap_or(raw);
    if let Some(name) = source["task_name"].as_str() {
        attrs["task_name"] = name.into();
    }
    if let Some(id) = source["trial_id"]
        .as_str()
        .or_else(|| source["id"].as_str())
    {
        attrs["trial_id"] = id.into();
    }
    let verifier = &source["verifier_result"];
    if verifier.is_object() {
        attrs["verifier_result"] = verifier.clone();
    }
    let reward = [
        &verifier["rewards"]["reward"],
        &verifier["reward"],
        &source["reward"],
    ]
    .into_iter()
    .find(|r| r.is_number());
    if let Some(n) = reward {
        attrs["reward"] = n.clone();
    }
    // A continuous or multi-objective reward carries no universal pass threshold.
    let passed = verifier["passed"]
        .as_bool()
        .or_else(|| source["passed"].as_bool())
        .or_else(|| reward.and_then(binary_reward));
    if let Some(passed) = passed {
        attrs["passed"] = passed.into();
    } else if reward.is_some()
        && let Some(map) = attrs.as_object_mut()
    {
        // A more specific continuous reward supersedes a binary default.
        map.remove("passed");
    }
}

fn project_fields(payload: &Value, attrs: &mut Value) {
    if let Some(map) = payload["extensions"].as_object() {
        for (key, value) in map {
            if harbor_namespace(key) || value.get("verifier_result").is_some() {
                read_outcome(value, attrs);
            }
        }
    }
    if payload.get("verifier_result").is_some() || payload.get("harbor_result").is_some() {
        read_outcome(payload, attrs);
    }
    if let Some(harbor) = payload.get("harbor") {
        read_outcome(harbor, attrs);
    }
}

pub(super) fn project(row: &Value, attrs: &mut Value) {
    let Some(kind) = row["type"].as_str() else {
        return;
    };
    let body = &row[kind];
    if kind == "extension" && body["namespace"].as_str().is_some_and(harbor_namespace) {
        read_outcome(&body["data"], attrs);
    }
    if kind == "extension" && body["namespace"] == super::SOURCE {
        for key in ["meta", "session"] {
            project_fields(&body["data"][key], attrs);
        }
    }
    project_fields(row, attrs);
    project_fields(body, attrs);
}

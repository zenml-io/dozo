//! ATIF v2 reader rule 5 accepts protojson strings for integers, but canonical
//! writers must emit numbers. Visit declared paths only. Arbitrary JSON (tool
//! arguments, data, extensions, model parameters and schemas) is opaque.

use atif_json::Value;

use super::{invalid, validate::number};
use crate::Result;

fn unsigned(value: &mut Value, paths: &[&str], min: u64) -> Result<()> {
    for &path in paths {
        let Some(field) = value.pointer_mut(path).filter(|v| !v.is_null()) else {
            continue;
        };
        let n = number(field)?;
        if n < min {
            return Err(invalid(&format!(
                "integer at {path} must be at least {min}"
            )));
        }
        if field.is_string() {
            *field = n.into();
        }
    }
    Ok(())
}

// Token IDs and process exit codes may also be negative.
fn signed(field: &mut Value) -> Result<()> {
    if let Some(s) = field.as_str() {
        let n = s
            .parse::<i64>()
            .map_err(|_| invalid("expected an integer"))?;
        if s.starts_with('+') {
            return Err(invalid("expected an integer"));
        }
        *field = n.into();
    } else if !field.is_i64() && !field.is_u64() {
        return Err(invalid("expected an integer"));
    }
    Ok(())
}

fn items<'a>(value: &'a mut Value, path: &str) -> impl Iterator<Item = &'a mut Value> {
    value
        .pointer_mut(path)
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
}

fn modifications(value: &mut Value) -> Result<()> {
    if let Some(fields) = value
        .get_mut("modified_fields")
        .and_then(Value::as_object_mut)
    {
        for field in fields.values_mut() {
            unsigned(
                field,
                &["/truncation/original_bytes", "/truncation/blob/size_bytes"],
                0,
            )?;
            for redaction in items(field, "/redactions") {
                unsigned(redaction, &["/count"], 1)?;
            }
        }
    }
    Ok(())
}

const TOKENS: &[&str] = &[
    "/input_tokens",
    "/output_tokens",
    "/cache_read_tokens",
    "/cache_write_tokens",
    "/reasoning_tokens",
];

fn final_metrics(value: &mut Value) -> Result<()> {
    if let Some(m) = value.get_mut("final_metrics") {
        unsigned(
            m,
            &[
                "/total_input_tokens",
                "/total_output_tokens",
                "/total_cache_read_tokens",
                "/total_cache_write_tokens",
                "/total_reasoning_tokens",
                "/total_steps",
                "/total_llm_calls",
            ],
            0,
        )?;
        for entry in items(m, "/granular") {
            unsigned(entry, TOKENS, 0)?;
        }
    }
    Ok(())
}

fn trajectory(value: &mut Value) -> Result<()> {
    unsigned(value, &["/parent_step_id", "/first_step_id"], 1)?;
    unsigned(
        value,
        &[
            "/step_count",
            "/trajectory_depth",
            "/agent/model/context_window_tokens",
        ],
        0,
    )?;
    modifications(value)?;
    if let Some(agent) = value.get_mut("agent") {
        modifications(agent)?;
        for skill in items(agent, "/skills") {
            unsigned(skill, &["/source/size_bytes"], 0)?;
        }
        for sub in items(agent, "/subagents") {
            modifications(sub)?;
        }
    }
    for env in items(value, "/environments") {
        unsigned(env, &["/vcs/diff/size_bytes"], 0)?;
    }
    final_metrics(value)
}

fn canonical(value: &mut Value) -> Result<()> {
    for path in ["/shell_command/exit_code", "/script_exec/exit_code"] {
        if let Some(code) = value.pointer_mut(path) {
            signed(code)?;
        }
    }
    unsigned(
        value,
        &[
            "/file_read/line_start",
            "/file_read/line_end",
            "/generate_media/candidate_count",
        ],
        1,
    )?;
    unsigned(
        value,
        &[
            "/file_write/lines_added",
            "/file_write/lines_deleted",
            "/generate_media/model/context_window_tokens",
        ],
        0,
    )?;
    unsigned(value, &["/web_fetch/response_status"], 100)?;
    if value["web_fetch"]["response_status"]
        .as_u64()
        .is_some_and(|n| n > 599)
    {
        return Err(invalid("web_fetch.response_status must be at most 599"));
    }
    for action in items(value, "/multi/actions") {
        canonical(action)?;
    }
    Ok(())
}

fn turn(value: &mut Value, content: &str) -> Result<()> {
    modifications(value)?;
    unsigned(value, &["/model/context_window_tokens"], 0)?;
    if let Some(m) = value.get_mut("metrics") {
        unsigned(m, TOKENS, 0)?;
        unsigned(m, &["/retry_count"], 0)?;
        for field in ["/prompt_token_ids", "/completion_token_ids"] {
            for id in items(m, field) {
                signed(id)?;
            }
        }
        for entry in items(m, "/granular") {
            unsigned(entry, TOKENS, 0)?;
        }
    }
    for part in items(value, content) {
        unsigned(part, &["/source/size_bytes"], 0)?;
        modifications(part)?;
    }
    Ok(())
}

pub(super) fn record(row: &mut Value) -> Result<()> {
    match row["type"].as_str() {
        Some("meta") => {
            for item in items(row, "/meta/manifest/sessions") {
                if let Some(session) = item.get_mut("session") {
                    final_metrics(session)?;
                }
            }
            for item in items(row, "/meta/manifest/trajectories") {
                if let Some(body) = item.get_mut("trajectory") {
                    trajectory(body)?;
                }
            }
        }
        Some("session") => {
            if let Some(body) = row.get_mut("session") {
                final_metrics(body)?;
            }
        }
        Some("trajectory") => {
            if let Some(body) = row.get_mut("trajectory") {
                trajectory(body)?;
            }
        }
        Some("step") => {
            if let Some(step) = row.get_mut("step") {
                unsigned(
                    step,
                    &[
                        "/step_id",
                        "/compaction/step_id_start",
                        "/compaction/step_id_end",
                    ],
                    1,
                )?;
                unsigned(
                    step,
                    &["/compaction/tokens_before", "/compaction/tokens_after"],
                    0,
                )?;
                turn(step, "/content")?;
                for action in items(step, "/actions") {
                    turn(action, "/output")?;
                    if let Some(detail) = action.get_mut("canonical") {
                        canonical(detail)?;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

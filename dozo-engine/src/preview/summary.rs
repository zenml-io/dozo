//! Derive a few diagnostic hints without running commands or treating a prompt's prose as a tool call.

use serde_json::Value;

use super::{PreviewMarker, PreviewSpan};
use crate::mcp_budget::{head, head_json, json_char_len};
use crate::promoted_attrs::lookup;
use crate::step_order::Step;

/// Bound a second JSON parse independently of the size of a stored prompt or tool result.
fn metadata(text: &str) -> Value {
    if text.len() <= 256 * 1024 && text.trim_start().starts_with('{') {
        serde_json::from_str(text).unwrap_or(Value::Null)
    } else {
        Value::Null
    }
}

fn first<'a>(object: &'a Value, paths: &[&str]) -> Option<&'a str> {
    paths.iter().find_map(|path| {
        lookup(object, path)?
            .as_str()
            .filter(|s| !s.trim().is_empty())
    })
}

/// Match action words, including snake_case, dotted names and camelCase. A leading read verb
/// wins over subsequent nouns in names such as get_update_status.
fn write_name(name: &str) -> bool {
    for chunk in head(name, 512).split(|c: char| !c.is_ascii_alphanumeric()) {
        let end = chunk
            .char_indices()
            .skip(1)
            .find(|&(i, c)| c.is_ascii_uppercase() && chunk.as_bytes()[i - 1].is_ascii_lowercase());
        let verb = end.map_or(chunk, |(i, _)| &chunk[..i]);
        match verb.to_ascii_lowercase().as_str() {
            "get" | "list" | "read" | "search" | "find" | "check" | "preview" | "validate" => {
                return false;
            }
            "add" | "append" | "apply" | "book" | "cancel" | "charge" | "commit" | "create"
            | "delete" | "deploy" | "edit" | "insert" | "merge" | "move" | "patch" | "post"
            | "publish" | "purchase" | "push" | "put" | "refund" | "remove" | "rename"
            | "replace" | "save" | "send" | "set" | "submit" | "update" | "upload" | "upsert"
            | "write" => return true,
            _ => {}
        }
    }
    false
}

fn write_command(command: &str) -> bool {
    let mut parts = head(command, 512).split_ascii_whitespace();
    let Some(program) = parts.next().and_then(|s| s.rsplit('/').next()) else {
        return false;
    };
    match program {
        "apply_patch" | "chmod" | "chown" | "cp" | "mkdir" | "mv" | "rm" | "rmdir" | "tee"
        | "touch" => true,
        "git" => matches!(
            parts.next(),
            Some("add" | "commit" | "merge" | "push" | "reset" | "rm")
        ),
        "sed" => parts.any(|w| w.starts_with("-i")),
        _ => parts.any(|w| w == ">" || w == ">>"),
    }
}

fn write_attempt(tool: Option<&str>, attrs: &Value, io: &Value, raw: Option<&str>) -> bool {
    if lookup(attrs, "is_write").and_then(Value::as_bool) == Some(true)
        || first(
            attrs,
            &[
                "http.request.method",
                "http.method",
                "db.operation.name",
                "db.operation",
            ],
        )
        .is_some_and(write_name)
    {
        return true;
    }
    let Some(tool) = tool else { return false };
    let shell = matches!(
        head(tool, 64).to_ascii_lowercase().as_str(),
        "shell" | "bash" | "terminal" | "exec_command" | "run_command"
    );
    write_name(tool)
        || matches!(
            io["canonical"]["type"].as_str(),
            Some("file_write" | "file_delete" | "file_move")
        )
        || (shell && io.is_null() && raw.is_some_and(write_command))
        || first(
            io,
            &[
                "arguments.command",
                "arguments.cmd",
                "input.command",
                "input.cmd",
                "canonical.shell_command.command",
                "command",
                "cmd",
            ],
        )
        .is_some_and(write_command)
}

fn error_status(status: &str) -> bool {
    matches!(
        head(status, 32).to_ascii_lowercase().as_str(),
        "error"
            | "failed"
            | "failure"
            | "timeout"
            | "timed_out"
            | "cancelled"
            | "errored"
            | "status_code_error"
    )
}

fn reports_error(data: &Value) -> bool {
    first(
        data,
        &[
            "error.type",
            "error.message",
            "exception.type",
            "exception.message",
            "error",
        ],
    )
    .is_some()
        || data["error"] == true
        || data["is_error"] == true
        || data["success"] == false
        || data["canonical"]["shell_command"]["exit_code"]
            .as_i64()
            .is_some_and(|code| code != 0)
}

fn present(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        _ => true,
    }
}

/// Keep the end of a repeated-history prompt, where the newest turn normally appears.
fn tail_json(text: &str, limit: usize) -> &str {
    let mut used = 0;
    for (i, c) in text.char_indices().rev() {
        used += json_char_len(c);
        if used > limit {
            return &text[i + c.len_utf8()..];
        }
    }
    text
}

pub(super) fn action_name(s: &crate::Span) -> Option<&str> {
    s.tool_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .or_else(|| {
            (s.span_type.eq_ignore_ascii_case("tool") || s.span_type.eq_ignore_ascii_case("action"))
                .then_some(s.name.as_str())
        })
}

pub(super) fn summarize(step: &Step, has_actions: bool) -> PreviewSpan {
    let s = &step.span;
    let attrs = metadata(&s.attributes_json);
    let tool = action_name(s);
    let io_text = s.tool_io_text.as_deref().filter(|x| !x.trim().is_empty());
    let io = io_text.map(metadata).unwrap_or(Value::Null);
    let completion = s.completion.as_deref().filter(|x| !x.trim().is_empty());
    let role = first(&attrs, &["role", "gen_ai.role", "message.role"])
        .or_else(|| {
            tool.is_none()
                .then(|| first(&attrs, &["atif.source"]))
                .flatten()
        })
        .unwrap_or(&s.span_type);
    let mut markers = Vec::new();
    if write_attempt(tool, &attrs, &io, io_text) {
        markers.push(PreviewMarker::Write);
    }
    if error_status(&s.status)
        || reports_error(&attrs)
        || reports_error(&io)
        || reports_error(&io["output"])
    {
        markers.push(PreviewMarker::Error);
    }
    let structured = [
        "arguments",
        "input",
        "canonical",
        "output",
        "result",
        "response",
    ]
    .iter()
    .any(|k| io.get(k).is_some());
    let no_result = io_text.is_none()
        || (structured
            && !["output", "result", "response"]
                .iter()
                .any(|k| present(&io[k])));
    let expects_result =
        tool.is_some() || (s.span_type.eq_ignore_ascii_case("llm") && !has_actions);
    if attrs["missing_evidence"] == true || (expects_result && completion.is_none() && no_result) {
        markers.push(PreviewMarker::MissingEvidence);
    }
    let source = io_text
        .map(|t| ("tool_io_text", t))
        .or_else(|| completion.map(|t| ("completion", t)))
        .or_else(|| {
            s.prompt
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .map(|t| ("prompt", t))
        });
    let mut clipped = false;
    let snippet = source.map(|(field, text)| {
        let short = if field == "prompt" {
            tail_json(text, 128)
        } else {
            head_json(text, 128)
        };
        clipped |= short.len() < text.len();
        short.to_owned()
    });
    let mut bounded = |text: &str, max| {
        let short = head_json(text, max);
        clipped |= short.len() < text.len();
        short.to_owned()
    };
    PreviewSpan {
        span_id: s.span_id.to_ulid_string(),
        step: step.step,
        role: bounded(role, 32),
        span_type: bounded(&s.span_type, 32),
        name: bounded(&s.name, 64),
        tool_name: s.tool_name.as_deref().map(|t| bounded(t, 64)),
        status: bounded(&s.status, 32),
        markers,
        snippet_field: source.map(|(field, _)| field.to_string()),
        snippet,
        clipped,
    }
}

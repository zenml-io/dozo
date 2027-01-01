//! ATIF field operators. Opaque JSON (including arguments and extension
//! payloads) is replaced as a unit, never recursively merged.

use atif_json::{Value, json};

use super::{Result, array, invalid, string};

fn variant(canonical: &Value) -> Result<Option<&str>> {
    let fields = canonical
        .as_object()
        .ok_or_else(|| invalid("invalid canonical action"))?;
    let mut keys = fields
        .iter()
        .filter(|(k, v)| !matches!(k.as_str(), "type" | "mcp" | "extensions") && !v.is_null())
        .map(|(k, _)| k.as_str());
    let first = keys.next();
    if keys.next().is_some() {
        return Err(invalid("multiple canonical action variants"));
    }
    Ok(first.or_else(|| canonical["mcp"].is_object().then_some("mcp_tool")))
}

fn canonical(to: &mut Value, from: &Value) -> Result<()> {
    let kind = variant(from)?;
    if to.is_null() || kind.is_some_and(|k| k != "mcp_tool" && to["type"] != k) {
        *to = json!({});
    }
    for (key, value) in from.as_object().unwrap() {
        if key == "type" || value.is_null() {
            continue;
        }
        if value.is_object() {
            fields(&mut to[key], value)?;
        } else {
            to[key] = value.clone();
        }
    }
    if let Some(k) = kind
        && (k != "mcp_tool" || to["type"].is_null())
    {
        to["type"] = json!(k);
    }
    Ok(())
}

pub(super) fn list<'a>(to: &'a mut Value, key: &str) -> Result<&'a mut Vec<Value>> {
    if to[key].is_null() {
        to[key] = json!([]);
    }
    to[key]
        .as_array_mut()
        .ok_or_else(|| invalid("expected an array"))
}

fn definitions(target: &mut Value, source: &Value) -> Result<()> {
    let incoming = array(source)?;
    if incoming.iter().any(|def| def["name"].is_null()) {
        *target = source.clone();
        return Ok(());
    }
    if target.is_null() {
        *target = json!([]);
    }
    let entries = target
        .as_array_mut()
        .ok_or_else(|| invalid("invalid catalog"))?;
    let mut by_name: std::collections::HashMap<_, _> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, v)| v["name"].as_str().map(|name| (name.to_owned(), i)))
        .collect();
    for def in incoming {
        let name = string(&def["name"])?;
        let idx = *by_name.entry(name.to_owned()).or_insert_with(|| {
            entries.push(json!({}));
            entries.len() - 1
        });
        fields(&mut entries[idx], def)?;
    }
    Ok(())
}

/// Merge a typed patch. The turn machine handles streams and action identity.
pub(super) fn fields(to: &mut Value, from: &Value) -> Result<()> {
    let object = from
        .as_object()
        .ok_or_else(|| invalid("expected event object"))?;
    if to.is_null() {
        *to = json!({});
    }
    if !to.is_object() {
        return Err(invalid("invalid patch target"));
    }
    for (key, value) in object.iter().filter(|(_, v)| !v.is_null()) {
        match key.as_str() {
            "modified_fields" | "extensions" => {
                let updates = value
                    .as_object()
                    .ok_or_else(|| invalid("invalid event metadata"))?;
                if to[key].is_null() {
                    to[key] = json!({});
                }
                for (name, item) in updates {
                    if !item.is_object() {
                        return Err(invalid("invalid event metadata value"));
                    }
                    to[key][name] = item.clone();
                }
            }
            "principal" | "agent" | "model" | "approval" | "error" | "compaction" | "metrics"
            | "final_metrics" | "sandbox" | "vcs" => fields(&mut to[key], value)?,
            "skills" | "mcp_servers" | "subagents" | "tools" | "environments" => {
                definitions(&mut to[key], value)?;
            }
            "canonical" => canonical(&mut to[key], value)?,
            _ => to[key] = value.clone(),
        }
    }
    Ok(())
}

fn content_type(part: &Value) -> Result<&'static str> {
    if ["text", "reasoning", "data", "action_id", "source"]
        .iter()
        .filter(|&&key| !part[key].is_null())
        .count()
        != 1
    {
        return Err(invalid("content part must have one payload"));
    }
    for k in ["text", "reasoning", "data", "action_id"] {
        if !part[k].is_null() {
            return Ok(if k == "action_id" { "action" } else { k });
        }
    }
    Ok(
        match string(&part["source"]["media_type"])?.split('/').next() {
            Some("image") => "image",
            Some("audio") => "audio",
            Some("video") => "video",
            _ => "document",
        },
    )
}

fn unmodified(part: &Value) -> bool {
    ["extensions", "modified_fields"]
        .iter()
        .all(|&k| part[k].is_null() || part[k].as_object().is_some_and(|m| m.is_empty()))
}

fn join(prev: &mut Value, incoming: &Value) -> bool {
    if !unmodified(prev) || !unmodified(incoming) || prev["type"] != incoming["type"] {
        return false;
    }
    let (a, b) = match incoming["type"].as_str() {
        Some("text") => (prev, incoming),
        Some("reasoning") => {
            let a = &mut prev["reasoning"];
            let b = &incoming["reasoning"];
            if !a["signature"].is_null()
                || !b["signature"].is_null()
                || (a["summarized"] == true) != (b["summarized"] == true)
            {
                return false;
            }
            (a, b)
        }
        _ => return false,
    };
    if let (Some(Value::String(s)), Some(t)) = (a.get_mut("text"), b["text"].as_str()) {
        s.push_str(t);
        true
    } else {
        false
    }
}

pub(super) fn parts(target: &mut Vec<Value>, source: &Value) -> Result<()> {
    for item in array(source)? {
        let kind = content_type(item)?;
        if !item["type"].is_null() && item["type"] != kind {
            return Err(invalid("event content type disagrees with its payload"));
        }
        let mut part = item.clone();
        part["type"] = json!(kind);
        if !target.last_mut().is_some_and(|prev| join(prev, &part)) {
            target.push(part);
        }
    }
    Ok(())
}

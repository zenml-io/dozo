//! ATIF trajectory identifiers and Harbor outcomes must remain searchable even
//! when the original document has more scalar extensions than a span can index.

use super::{TermPostings, index_json_value};
use serde_json::Value;

pub(super) fn index_projection(
    root: &mut Value,
    row: u32,
    count: &mut usize,
    map: &mut TermPostings,
) {
    if !matches!(
        root["atif"]["wire"][0]["kind"].as_str(),
        Some("trajectory" | "step" | "action")
    ) {
        return;
    }
    for (namespace, keys) in [
        (
            "atif",
            &["trajectory_id", "parent_trajectory_id", "step_id"][..],
        ),
        ("harbor", &["task_name", "trial_id", "reward", "passed"][..]),
    ] {
        let Some(fields) = root.get_mut(namespace).and_then(Value::as_object_mut) else {
            continue;
        };
        for key in keys {
            // Remove from the temporary parse only, so the regular traversal cannot
            // charge a projected value twice. The original JSON stays in Parquet.
            if let Some(value) = fields.remove(*key) {
                index_json_value(&format!("{namespace}.{key}"), &value, 2, row, count, map);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::index::{FIELD_ATTR, build_fts_v3, decode_fts_v3_dict, tests::dummy_span};
    use serde_json::json;

    #[test]
    fn large_extensions_and_verifier_data_leave_room_for_projected_fields() {
        let mut extra = json!({});
        for i in 0..100 {
            extra[format!("k{i:02}")] = i.into();
        }
        let mut attrs = json!({
            "atif": {
                "extensions": {}, "wire": [{"kind": "step"}], "trajectory_id": "Child",
                "parent_trajectory_id": "Parent", "step_id": 7,
            },
            "harbor": {
                "task_name": "Task", "trial_id": "Trial", "reward": 0.75, "passed": true,
                "verifier_result": extra,
            },
        });
        let index = |doc: &serde_json::Value| {
            let span = dummy_span("a", None, None, &doc.to_string());
            let built = build_fts_v3(&[span], 3).unwrap();
            decode_fts_v3_dict(&built.bytes[..built.dict_len as usize]).unwrap()
        };
        // When the verifier supplies the extra fields, the seven identifiers/outcomes
        // sort before them. Charging these keys twice would leave fewer than 64.
        assert_eq!(index(&attrs).terms.len(), 64);
        attrs["atif"]["extensions"] = json!({"com.example":extra});
        let projected = index(&attrs);
        assert_eq!(projected.terms.len(), 64);
        attrs["atif"].as_object_mut().unwrap().remove("wire");
        let generic = index(&attrs);
        for term in [
            "atif.trajectory_id=child",
            "atif.parent_trajectory_id=parent",
            "atif.step_id=7",
            "harbor.task_name=task",
            "harbor.trial_id=trial",
            "harbor.reward=0.75",
            "harbor.passed=true",
        ] {
            let lookup =
                |idx: &crate::index::FtsIndex| idx.lookup_exact_refs(&[FIELD_ATTR], term).unwrap();
            assert_eq!(lookup(&projected).len(), 1, "{term}");
            assert!(lookup(&generic).is_empty(), "{term}");
        }
    }
}

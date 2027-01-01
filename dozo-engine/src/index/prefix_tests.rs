use super::tests::dummy_span;
use super::*;
use crate::ref_model::{ref_lower, ref_tokens};

fn prompt(text: &str) -> Span {
    dummy_span("a", Some(text), None, "{}")
}

/// Read back the entire FST and every on-disk posting through the v3 offsets.
fn postings(built: &BuiltFts) -> HashMap<Vec<u8>, RoaringBitmap> {
    let (dict, blob) = built.bytes.split_at(built.dict_len as usize);
    let index = decode_fts_v3_dict(dict).unwrap();
    let mut actual = HashMap::new();
    let mut stream = index.terms.stream();
    while let Some((key, id)) = stream.next() {
        let PostingRef::Remote { offset, len } = index.resolve_posting_ref(id).unwrap() else {
            panic!("expected v3 posting");
        };
        let start = offset as usize;
        let mut bytes = &blob[start..start + len as usize];
        let bm = RoaringBitmap::deserialize_from(&mut bytes).unwrap();
        assert!(bytes.is_empty());
        actual.insert(key.to_vec(), bm);
    }
    actual
}

#[test]
fn interleaved_histories_only_tokenize_new_text() {
    // An unrelated user span, a duplicate, a continuation, and a branch after
    // context eviction. All fragment boundaries here are complete delimiters.
    let header = "system and tool definitions ".repeat(100);
    let first = format!("{header}user alpha\nhello ");
    let second = format!("{first}tool lookup ");
    let third = format!("{second}user beta ");
    let branch = format!("{header}assistant summary ");
    let prompts = vec![
        (second.as_str(), 2),
        ("unrelated", 4),
        (third.as_str(), 6),
        (first.as_str(), 7),
        (second.as_str(), 8),
        (branch.as_str(), 12),
    ];
    let mut processed = 0;
    let mut covered = [0; 13];
    prefix::visit(prompts.clone(), |text, rows| {
        processed += text.len();
        for row in rows {
            covered[*row as usize] += text.len();
        }
    });
    for (text, row) in prompts {
        assert_eq!(covered[row as usize], text.len());
    }
    assert_eq!(
        processed,
        third.len() + "unrelated".len() + "assistant summary ".len()
    );
}

#[test]
fn growing_prompts_share_on_disk_postings() {
    let mut history: String = (0..500).map(|id| format!("policy{id} ")).collect();
    let spans: Vec<_> = (0..64)
        .map(|turn| {
            history.push_str(&format!("turn{turn} "));
            prompt(&history)
        })
        .collect();
    let built = build_fts_v3(&spans, 3).unwrap();
    let actual = postings(&built);
    assert_eq!(actual.len(), 564);
    for id in 0..500 {
        assert_eq!(actual[format!("ppolicy{id}").as_bytes()], (0..64).collect());
    }
    for id in 0..64 {
        assert_eq!(actual[format!("pturn{id}").as_bytes()], (id..64).collect());
    }
    let repeated: usize = actual.values().map(RoaringBitmap::serialized_size).sum();
    let stored = built.bytes.len() - built.dict_len as usize;
    assert!(stored < repeated / 4, "{stored} bytes, unshared {repeated}");
}

#[test]
fn prefix_branches_match_full_prompt_tokenization() {
    let header = "system: read-tools/inspect_path now\n".repeat(90);
    let mut spans = vec![dummy_span("b", None, Some("tool_only"), "{}")];
    let stems = [
        "error.code:rate_limit_exceeded",
        r"end\n",
        r"line\\",
        r"line\\\",
        "ending/",
        "foo.123",
        "İstanbul",
        "eK",
        "ü東京",
        "🤔",
        "a\t",
        "teSt\n",
        "\"foo\":",
        &"a".repeat(253),
        &format!("{}_", "q".repeat(61)),
    ];
    for stem in stems {
        for suffix in [
            "", "hi", "İ", "🚀", "tNext", " word", "_other", "/path", r"\nword",
        ] {
            spans.push(prompt(&format!("{header}{stem}{suffix}")));
        }
    }
    spans.push(prompt(&header));
    spans.push(prompt("short"));
    spans.push(prompt(""));
    spans.extend_from_within(1..10);
    for (i, span) in spans.iter_mut().enumerate() {
        span.thread_id.0 = format!("thread{}", i % 4);
    }
    // Compare every key (including the extra backslash terms for infix queries) with
    // the same tokenizer on unsplit rows, and regular tokens with the independent oracle.
    let mut expected = HashMap::new();
    let mut oracle = HashMap::<Vec<u8>, RoaringBitmap>::new();
    for (row, span) in spans.iter().enumerate() {
        if let Some(text) = &span.prompt {
            index_field_tokens(FIELD_PROMPT, text, &[row as u32], &mut expected);
            for term in ref_tokens(&ref_lower(text)) {
                oracle
                    .entry(format!("p{term}").into_bytes())
                    .or_default()
                    .insert(row as u32);
            }
        }
        if let Some(text) = &span.tool_io_text {
            index_field_tokens(FIELD_TOOL, text, &[row as u32], &mut expected);
        }
    }
    let mut actual = postings(&build_fts_v3(&spans, 3).unwrap());
    assert_eq!(actual, expected);
    actual.retain(|key, _| key[0] == FIELD_PROMPT && key[1] != b'\\');
    assert_eq!(actual, oracle);
}

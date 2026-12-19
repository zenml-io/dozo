//! Standalone lift of Kura's `kura-engine/src/annotation_order.rs` pure core + property harness
//! (zero crate dependencies: async/S3/bincode/zstd replaced by pure in-memory batch resolution
//! and exact bincode v3 size calculation).

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::mem::size_of;

#[derive(Debug, Clone, PartialEq)]
pub struct Annotation {
    pub id: String,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
    pub thread_id: Option<String>,
    pub key: String,
    pub score: Option<f64>,
    pub label: Option<String>,
    pub comment: Option<String>,
    pub source: String,
    pub created_at_ms: i64,
    pub commit_gen: u64,
    pub batch_index: u32,
}

#[derive(Debug, Clone)]
pub struct AnnotationRunRef {
    pub commit_gen: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct DecodedBatch {
    pub anns: Vec<Annotation>,
    pub stamped: bool,
    pub ann_ref: AnnotationRunRef,
}

const ANNOT_V3_MAGIC_LEN: usize = 8;

pub fn index_u32(i: usize) -> u32 {
    u32::try_from(i).unwrap_or(u32::MAX)
}

/// Copy a raw batch's committed generation onto its records. Records that already carry a
/// position (v3) keep it.
pub fn apply_commit_gen(batch: &mut [Annotation], ann_ref: &AnnotationRunRef) {
    if let Some(g) = ann_ref.commit_gen {
        for a in batch.iter_mut().filter(|a| a.commit_gen == 0) {
            a.commit_gen = g;
        }
    }
}

/// Pure core of `load_all_annotations`: resolves commit positions across a manifest's live
/// `.kannot` objects, including monotonic `legacy_seq` assignment for uncompacted pre-#19 v1/v2
/// objects (`commit_gen = None` and not stamped).
pub fn resolve_annotation_runs(batches: &[DecodedBatch]) -> Vec<Annotation> {
    let mut out = Vec::new();
    let mut legacy_seq: u32 = 0;
    for batch in batches {
        let start = out.len();
        out.extend(batch.anns.iter().cloned());
        if batch.ann_ref.commit_gen.is_some() {
            apply_commit_gen(&mut out[start..], &batch.ann_ref);
        } else if batch.stamped {
            for a in &out[start..] {
                if a.commit_gen == 0 {
                    legacy_seq = legacy_seq.max(a.batch_index.saturating_add(1));
                }
            }
        } else {
            for a in &mut out[start..] {
                if a.commit_gen == 0 {
                    a.batch_index = legacy_seq;
                    legacy_seq = legacy_seq.saturating_add(1);
                }
            }
        }
    }
    out
}

fn opt_str_bincode_size(s: &Option<String>) -> u64 {
    match s {
        Some(v) => 1u64.saturating_add(8u64.saturating_add(v.len() as u64)),
        None => 1,
    }
}

/// Exact bincode v1 serialized byte size of `RecordV3` (matching `bincode::serialized_size(&rec)`).
pub fn record_v3_encoded_size(a: &Annotation) -> u64 {
    let mut n = 0u64;
    n = n.saturating_add(8u64.saturating_add(a.id.len() as u64));
    n = n.saturating_add(opt_str_bincode_size(&a.trace_id));
    n = n.saturating_add(opt_str_bincode_size(&a.span_id));
    n = n.saturating_add(opt_str_bincode_size(&a.thread_id));
    n = n.saturating_add(8u64.saturating_add(a.key.len() as u64));
    n = n.saturating_add(if a.score.is_some() { 9 } else { 1 });
    n = n.saturating_add(opt_str_bincode_size(&a.label));
    n = n.saturating_add(opt_str_bincode_size(&a.comment));
    n = n.saturating_add(8u64.saturating_add(a.source.len() as u64));
    n = n.saturating_add(8); // created_at_ms: i64
    n = n.saturating_add(8); // commit_gen: u64
    n = n.saturating_add(4); // batch_index: u32
    n
}

/// Split `anns` into runs whose framed v3 encoding (magic, bincode length prefix, records) stays
/// within `max_bytes`. A single record larger than that still gets an object of its own.
pub fn chunk_by_encoded_size<'a>(anns: &'a [Annotation], max_bytes: u64) -> Vec<&'a [Annotation]> {
    const OVERHEAD: u64 = (ANNOT_V3_MAGIC_LEN + size_of::<u64>()) as u64;
    let (mut chunks, mut start, mut size) = (Vec::new(), 0, OVERHEAD);
    for (i, a) in anns.iter().enumerate() {
        let rec_bytes = record_v3_encoded_size(a);
        if i > start && size.saturating_add(rec_bytes) > max_bytes {
            chunks.push(&anns[start..i]);
            (start, size) = (i, OVERHEAD);
        }
        size = size.saturating_add(rec_bytes);
    }
    if start < anns.len() {
        chunks.push(&anns[start..]);
    }
    chunks
}

/// Total order deciding which annotation is "later". Positioned records compare by
/// `(commit_gen, batch_index)` only, never by the writer's clock. Legacy records
/// (`commit_gen = 0`) fall back to `(created_at_ms, batch_index)`. `id` breaks any remaining tie
/// so the order never depends on input order.
pub fn commit_order_key(a: &Annotation) -> (u64, i64, u32, &str) {
    let legacy_ts = if a.commit_gen == 0 { a.created_at_ms } else { 0 };
    (a.commit_gen, legacy_ts, a.batch_index, a.id.as_str())
}

/// What makes two annotations "the same thing": target, key and source, with `key` and
/// `source` compared case-insensitively. Different sources never replace each other.
pub type Identity = (Option<String>, Option<String>, Option<String>, String, String);

pub fn identity(a: &Annotation) -> Identity {
    (
        a.trace_id.clone(),
        a.span_id.clone(),
        a.thread_id.clone(),
        a.key.to_ascii_lowercase(),
        a.source.to_ascii_lowercase(),
    )
}

/// Keep the latest annotation (by `commit_order_key`) per `(target, key, source)` and return the
/// winners sorted oldest to newest commit. The result depends only on the set of input records,
/// not on their order or on how often a record appears, so it is the same before and after any
/// number of compactions merged in any order.
pub fn effective_annotations(raw: &[Annotation]) -> Vec<Annotation> {
    let mut latest: HashMap<Identity, &Annotation> = HashMap::with_capacity(raw.len());
    for a in raw {
        match latest.entry(identity(a)) {
            Entry::Occupied(mut e) => {
                if commit_order_key(a) > commit_order_key(e.get()) {
                    e.insert(a);
                }
            }
            Entry::Vacant(e) => {
                e.insert(a);
            }
        }
    }
    let mut out: Vec<Annotation> = latest.into_values().cloned().collect();
    out.sort_by(|x, y| commit_order_key(x).cmp(&commit_order_key(y)));
    out
}

// ---- Self-check harness lifted from `annotation_order_tests.rs` ----

struct Rng(u64);

impl Rng {
    fn new(salt: u64) -> Self {
        let seed: u64 = 0x4b55_5241_2026_1203;
        Rng((seed ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.below(xs.len())]
    }
    fn shuffle<T>(&mut self, xs: &mut [T]) {
        for i in (1..xs.len()).rev() {
            xs.swap(i, self.below(i + 1));
        }
    }
}

const TRACE_A: &str = "01JDQ7Z8M0000000000000TRCA";
const TRACE_B: &str = "01JDQ7Z8M0000000000000TRCB";

fn ann(
    id: &str,
    trace: Option<&str>,
    span: Option<&str>,
    thread: Option<&str>,
    key: &str,
    source: &str,
    score: f64,
    ts: i64,
) -> Annotation {
    Annotation {
        id: id.into(),
        trace_id: trace.map(Into::into),
        span_id: span.map(Into::into),
        thread_id: thread.map(Into::into),
        key: key.into(),
        score: Some(score),
        label: None,
        comment: None,
        source: source.into(),
        created_at_ms: ts,
        commit_gen: 0,
        batch_index: 0,
    }
}

type Proj = (String, u64, u32, i64, Option<u64>, String, String);

fn proj(v: &[Annotation]) -> Vec<Proj> {
    v.iter()
        .map(|a| {
            (
                a.id.clone(),
                a.commit_gen,
                a.batch_index,
                a.created_at_ms,
                a.score.map(f64::to_bits),
                a.key.clone(),
                a.source.clone(),
            )
        })
        .collect()
}

fn concat(objs: &[Vec<Annotation>]) -> Vec<Annotation> {
    objs.iter().flatten().cloned().collect()
}

fn publish_raw(items: &[Annotation], commit_gen: Option<u64>) -> Vec<Annotation> {
    let mut out: Vec<Annotation> = items
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let mut c = a.clone();
            c.commit_gen = 0;
            c.batch_index = index_u32(i);
            c
        })
        .collect();
    apply_commit_gen(&mut out, &AnnotationRunRef { commit_gen });
    out
}

fn compact(objs: &[Vec<Annotation>]) -> Vec<Annotation> {
    effective_annotations(&concat(objs))
}

fn apply_in_commit_order(all: &[Annotation]) -> Vec<Annotation> {
    let mut sorted: Vec<&Annotation> = all.iter().collect();
    sorted.sort_by(|x, y| {
        let k = |a: &Annotation| {
            (
                a.commit_gen,
                if a.commit_gen == 0 { a.created_at_ms } else { 0 },
                a.batch_index,
                a.id.clone(),
            )
        };
        k(x).cmp(&k(y))
    });
    let mut state: HashMap<_, (usize, Annotation)> = HashMap::new();
    for (pos, a) in sorted.into_iter().enumerate() {
        let ident = (
            a.trace_id.clone(),
            a.span_id.clone(),
            a.thread_id.clone(),
            a.key.to_ascii_lowercase(),
            a.source.to_ascii_lowercase(),
        );
        state.insert(ident, (pos, a.clone()));
    }
    let mut winners: Vec<(usize, Annotation)> = state.into_values().collect();
    winners.sort_by_key(|(pos, _)| *pos);
    winners.into_iter().map(|(_, a)| a).collect()
}

fn random_history(rng: &mut Rng, iter: usize) -> Vec<Vec<Annotation>> {
    let targets: [(Option<&str>, Option<&str>, Option<&str>); 6] = [
        (Some(TRACE_A), None, None),
        (Some(TRACE_A), Some("01JDQ7Z8M0000000000000SPN1"), None),
        (Some(TRACE_B), None, Some("th-1")),
        (Some(TRACE_B), Some("01JDQ7Z8M0000000000000SPN2"), None),
        (None, None, Some("th-1")),
        (None, None, Some("th-2")),
    ];
    let keys = ["correctness", "Correctness", "tone"];
    let sources = ["judge", "JUDGE", "human"];
    let clocks = [5_000i64, 5_000, 4_997, 5_003, 1_000];
    let mut g = rng.below(4) as u64 + 1;
    let n_legacy = if rng.below(3) == 0 { 1 + rng.below(3) } else { 0 };
    let n_batches = 1 + rng.below(8);
    let mut out = Vec::new();
    for b in 0..n_legacy + n_batches {
        let ts = rng.pick(&clocks);
        let items: Vec<Annotation> = (0..1 + rng.below(5))
            .map(|i| {
                let (t, s, th) = rng.pick(&targets);
                let id = format!("01JDQ7Z8M0{iter:04}{b:03}{i:03}{:06}", rng.below(1_000_000));
                ann(
                    &id,
                    t,
                    s,
                    th,
                    rng.pick(&keys),
                    rng.pick(&sources),
                    rng.below(100) as f64 / 100.0,
                    ts,
                )
            })
            .collect();
        let commit = (b >= n_legacy).then(|| {
            g += 1 + rng.below(3) as u64;
            g
        });
        out.push(publish_raw(&items, commit));
    }
    out
}

fn main() {
    let mut rng = Rng::new(19);
    let mut merge_checks = 0usize;
    let mut mismatches = 0usize;
    for iter in 0..400 {
        let mut pool = random_history(&mut rng, iter);
        let expected = proj(&apply_in_commit_order(&concat(&pool)));
        let mut objs = pool.clone();
        rng.shuffle(&mut objs);
        merge_checks += 1;
        if proj(&effective_annotations(&concat(&objs))) != expected {
            mismatches += 1;
        }
        if pool.len() == 1 {
            pool[0] = compact(&pool);
        }
        while pool.len() > 1 {
            if rng.below(4) == 0 {
                let dup = pool[rng.below(pool.len())].clone();
                pool.push(dup);
                let mut dup_objs = pool.clone();
                rng.shuffle(&mut dup_objs);
                merge_checks += 1;
                if proj(&effective_annotations(&concat(&dup_objs))) != expected {
                    mismatches += 1;
                }
            }
            rng.shuffle(&mut pool);
            let take = 2 + rng.below(pool.len() - 1);
            let mut group: Vec<Vec<Annotation>> = pool.drain(..take).collect();
            rng.shuffle(&mut group);
            let merged = compact(&group);
            let at = rng.below(pool.len() + 1);
            pool.insert(at, merged);
            let mut cur_objs = pool.clone();
            rng.shuffle(&mut cur_objs);
            merge_checks += 1;
            if proj(&effective_annotations(&concat(&cur_objs))) != expected {
                mismatches += 1;
            }
        }
        merge_checks += 1;
        if proj(&pool[0]) != expected {
            mismatches += 1;
        }
        let again = compact(&[pool[0].clone(), pool[0].clone()]);
        merge_checks += 1;
        if proj(&again) != expected {
            mismatches += 1;
        }
    }

    // Clock-independence check: gen 9 at t=2s beats gen 5 at t=5s in any order.
    let a = publish_raw(
        &[ann("01A1", Some(TRACE_A), None, None, "correctness", "judge", 0.2, 5_000)],
        Some(5),
    );
    let b = publish_raw(
        &[ann("01A2", Some(TRACE_A), None, None, "Correctness", "Judge", 0.9, 2_000)],
        Some(9),
    );
    let clock_ok = [vec![a.clone(), b.clone()], vec![b.clone(), a.clone()]]
        .iter()
        .all(|objs| {
            let eff = effective_annotations(&concat(objs));
            eff.len() == 1 && eff[0].commit_gen == 9 && eff[0].score == Some(0.9)
        });

    // Legacy manifest-order resolution check (same ms, later batch smaller ULID).
    let b1 = DecodedBatch {
        anns: vec![
            ann("01L1", Some(TRACE_B), None, None, "other", "judge", 0.5, 5_000),
            ann("01LZ", Some(TRACE_A), None, None, "correctness", "judge", 0.81, 5_000),
        ],
        stamped: false,
        ann_ref: AnnotationRunRef { commit_gen: None },
    };
    let b2 = DecodedBatch {
        anns: vec![
            ann("01L0", Some(TRACE_A), None, None, "correctness", "judge", 0.79, 5_000),
            ann("01L2", Some(TRACE_B), None, None, "early", "judge", 0.1, 1_000),
        ],
        stamped: false,
        ann_ref: AnnotationRunRef { commit_gen: None },
    };
    let resolved = resolve_annotation_runs(&[b1, b2]);
    let eff_legacy = effective_annotations(&resolved);
    let legacy_ok = eff_legacy
        .iter()
        .find(|x| x.key == "correctness")
        .is_some_and(|x| x.score == Some(0.79));

    // Chunking partition check.
    let sample: Vec<Annotation> = (0..120u32)
        .map(|i| {
            let mut x = ann(&format!("01C{i:04}"), Some(TRACE_A), None, None, "k", "judge", i as f64, 1);
            x.commit_gen = 1 + (i as u64 / 5);
            x.batch_index = i % 5;
            x
        })
        .collect();
    let chunks = chunk_by_encoded_size(&sample, 512);
    let rebuilt: Vec<Annotation> = chunks.iter().flat_map(|c| c.iter().cloned()).collect();
    let chunks_ok = chunks.len() > 2
        && rebuilt == sample
        && chunks.iter().all(|c| {
            !c.is_empty()
                && (c.len() == 1
                    || 16u64 + c.iter().map(record_v3_encoded_size).sum::<u64>() <= 512)
        });
    let chunk_count = chunks.len();

    println!("merge_tree: iters=400 checks={merge_checks} mismatches={mismatches}");
    println!("properties: clock_ok={clock_ok} legacy_ok={legacy_ok} chunks_ok={chunks_ok} chunks={chunk_count}");
}

# How much space does a repeated prompt cost?

With 20,000 spans in each of three agent workloads, sharing prompt prefixes and matching rows reduced Dozo's full-text index by **29–31%**. The stored prompts and Parquet sizes stayed the same. A chat index still takes more space than the Parquet data it describes.

![Full-text index size before and after prefix sharing](assets/prompt_fts.svg)

## What changes during indexing

Suppose two prompts start with `system policy\nuser hello\n`. One continues with `run tests` and the other with `edit file`. Dozo tokenizes the common part once and adds both row numbers to each matching term. Searching `hello` still returns both spans. Searching `tests` returns just the first.

1. The writer sorts references to the run's prompts by their original bytes. Shared prefixes become adjacent, even when other spans separate two turns or the history branches. The physical rows stay in their original order.
2. The writer backs up to a delimiter that ends both an identifier and a JSON escape. A difference inside a UTF-8 character, compound identifier, long token or backslash sequence stays in the individually tokenized suffix. Fully identical prompts can share the entire string.
3. Each term maps to a bitmap of matching row numbers. Two terms that occur in exactly the same rows can point to the same serialized bitmap. A hash finds candidates, then a byte comparison proves equality. This second step saves disk space. Sharing tokenization alone would leave the same number of postings on disk.

This uses the existing v3 dictionary and bitmap format. No data migration is required. Older runs get the space savings when rewritten. Prompt text stays in Parquet for exact phrase checks, trace loads, exports and direct SQL.

## Measurements

Both binaries ran locally on the same Apple M5 Pro with 24 GB of memory. The baseline was `08160338f0d8ee76aadd10cf5f165e3eb999cec6`. Both used the default release profile with the Cargo lockfile for that revision. Sizes use decimal MB. The stored total includes all indexes.

| Profile | Raw payload (MB) | Parquet (MB) | FTS before (bytes) | FTS after (bytes) | Reduction | Total before → after (MB) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `chat` | 424.97 | 45.82 | 97,469,734 | 69,424,260 | 28.8% | 144.14 → 116.10 |
| `tools` | 507.78 | 48.92 | 79,167,034 | 54,555,368 | 31.1% | 128.84 → 104.23 |
| `mixed` | 449.02 | 48.90 | 94,221,839 | 66,292,234 | 29.6% | 143.94 → 116.01 |

### Local latency

Each pair used a fresh data directory for each binary, the same seed (`20261203`) and the same 20,000 generated spans. Dozo compacted to one run and restarted. DuckDB read that run directly through `/v1/duckdb/view.sql?source=local`. The order of the binaries alternated across five pairs for each profile.

For each query the harness warms up once, then takes the median of three timed calls. Each cell below shows the median across the ten queries, then across the five runs of each binary. The brackets give the lowest and highest run medians. These are warm local HTTP timings. They do not measure cold starts, remote object storage or container networking.

| Profile | Exact count before (ms) | Exact count after (ms) | Count + newest 20 before (ms) | Count + newest 20 after (ms) |
| --- | ---: | ---: | ---: | ---: |
| `chat` | 94.07 [91.50–96.11] | 82.22 [80.07–85.18] | 102.30 [101.60–109.65] | 90.44 [88.95–96.38] |
| `tools` | 1.44 [1.28–1.58] | 1.54 [1.31–1.58] | 19.09 [18.79–19.63] | 19.02 [18.57–19.94] |
| `mixed` | 2.39 [2.23–2.64] | 2.31 [2.14–2.45] | 17.54 [16.48–21.72] | 16.75 [16.48–17.09] |

| Profile | Generate and ingest before → after (s) | Compact before → after (s) |
| --- | ---: | ---: |
| `chat` | 8.7 → 7.2 | 8.1 → 6.6 |
| `tools` | 10.9 → 8.4 | 9.1 → 6.5 |
| `mixed` | 9.6 → 8.0 | 8.2 → 6.8 |

The ingest timer includes Python data generation, encoding and local requests. Compaction rebuilds the index. Both times are medians of five measurements reported to the nearest 0.1 s. The storage savings are consistent across runs. Small differences in query timings can fall within the run-to-run variation.

### What matched

- All 30 realistic runs matched DuckDB on the ten exact counts, the corresponding newest 20 span IDs in order, and payload hashes for five trace and five thread loads. The queries cover exact tokens, prefix and infix matches, scoped phrases, Boolean combinations, JSON attributes, time filters and late evaluations.
- On the separate complex-search dataset (20,000 spans, 45,000-word vocabulary), both binaries matched DuckDB on counts and newest-20 IDs in order for all eight queries. FTS size changed from 7.85 to 7.31 MB.
- The Phase 1 medium dataset (50,016 spans) gave the same match counts and newest-hit IDs across builds. FTS size changed from 14.72 to 13.19 MB.
- [The Rust tests](../dozo-engine/src/index/prefix_tests.rs) decode the complete dictionary and every posting on branching and repeated histories. They compare with full-prompt tokenization and an independent token oracle, including Unicode, escapes and long identifiers.

## Reproduce

From the repository root, set `BEFORE` and `AFTER` to release binaries built with `cargo build --manifest-path dozo-engine/Cargo.toml --release --locked` at the baseline and current revisions. Run one binary at a time. The realistic benchmark writes a JSON report for each run.

```bash
for repeat in 1 2 3 4 5; do
  if (( repeat % 2 )); then order="before after"; else order="after before"; fi
  for profile in chat tools mixed; do
    for side in $order; do
      bin="$BEFORE"
      if [ "$side" = after ]; then bin="$AFTER"; fi
      uv run scripts/bench_realistic.py \
        --spans 20000 --seed 20261203 --profile "$profile" \
        --iterations 3 --duckdb-threads 6 --bin "$bin" \
        --results "$profile-$side-$repeat.json"
    done
  done
done
```

Run the other two workloads once per binary. Generate the medium dataset first if it does not exist.

```bash
uv run dozo-bench generate --output .data/medium --preset medium
for bin in "$BEFORE" "$AFTER"; do
  uv run scripts/bench_complex_search.py --spans 20000 --iterations 5 --bin "$bin"
  uv run scripts/bench_phase1_local.py --dataset-dir .data/medium --iterations 7 --bin "$bin"
done
```

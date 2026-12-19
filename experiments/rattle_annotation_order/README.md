# Experiment 3: Kura's `annotation_order` CRDT merge in Rattle

Status (2026-12-19): **All 5 steps complete.** Kura's commit-order annotation merge, legacy sequence resolver, and rewrite chunk partitioner (`index_u32`, `apply_commit_gen`, `advance_legacy_seq`, `stamp_legacy_seq`, `append_cloned`, `resolve_annotation_runs`, `opt_str_bincode_size`, `record_v3_encoded_size`, `chunk_ranges`, `commit_order_cmp`, `identity`, `effective_annotations`) plus six end-to-end algebraic CRDT theorem functions (`merge_order_invariant`, `merge_idempotent`, `compaction_tree_invariant`, `later_commit_beats_newer_clock`, `positioned_beats_legacy`, `different_sources_both_survive`) are proved `#[total]` in plain Rattle with zero axioms (`specs/Lib.antt` + `proofs/Invariants.antt` + `proofs/Lib.antt` = **1,308 lines of AnTT**). No bug was found in `kura-engine/src/annotation_order.rs`; the proof surfaced one exact mathematical precondition (`keys_unique`) that makes strict merge-order invariance hold.

## Why `annotation_order.rs`

`kura-engine/src/annotation_order.rs` implements Kura's "latest wins" semantics for evaluator annotations (`effective_annotations`), legacy upgrade handling (`resolve_annotation_runs`), and size-bounded rewrite chunking (`chunk_ranges`). Unlike Experiments 1 and 2 — which proved a byte codec (`bloom`) and a bitset+HashMap decision procedure (`step_pattern`) — `annotation_order` tests Rattle on **algebraic CRDT-style properties** over `HashMap`, ASCII case-folding (`to_ascii_lowercase`), lexicographic total orders (`commit_order_cmp`), and `slice::sort_by`:

1. **Merge-order invariance:** Merging the same set of annotations in any order, or with duplicate copies, produces the exact same sorted list.
2. **Idempotence:** Running `effective_annotations` on its own output changes nothing.
3. **Compaction-tree associativity:** Compacting subsets `a` and `b` separately and then merging their winners yields the exact same output as merging `a ++ b` directly.
4. **Clock independence:** For positioned records (`commit_gen > 0`), a later commit beats an earlier commit regardless of the writer's wall clock (`created_at_ms`).
5. **Upgrade dominance:** Any positioned record (`commit_gen > 0`) beats any legacy record (`commit_gen == 0`) for the same identity, even if the legacy record has a far-future clock.
6. **Multi-source isolation:** Two annotations whose `source` differs case-insensitively never replace each other.
7. **Exact chunk partitioning:** `chunk_ranges` covers `0..n` contiguously without gaps, overlaps, or empty chunks.

## What is in this folder

| File | What it is |
|---|---|
| `src/main.rt` | `annotation_order.rs` lifted into one standalone Rattle file (`#![targets("x86_64-linux")]`, 669 lines), with the proved merge/resolver/chunker and 6 CRDT theorem functions in plain Rattle (`#[total]`) and the 400-iteration randomized merge-tree & property self-check in `mod harness` (`#![dialect(Rust)]`). |
| `specs/Lib.antt` | AnTT specifications (161 lines): `commit_order_cmp`, `identity_spec`, `id_eq`, `is_effective_result`, `same_set`, `keys_unique`, `is_valid_partition`, and `apply_commit_gen_spec`. |
| `proofs/Invariants.antt` | Loop invariants and termination measures (92 lines) for all loops across `apply_commit_gen`, `stamp_legacy_seq`, `append_cloned`, `resolve_annotation_runs`, `chunk_ranges`, and `effective_annotations`. |
| `proofs/Lib.antt` | Total-order proof for `commit_order_cmp`, `HashMap` lookup/insert bridges, `slice::sort_by` `GoesBy` + `Permᴰ` wiring, strict-order uniqueness (`strictly_sorted_same_set_eq`, `effective_unique`), and proofs of all 14 goals including the 6 CRDT theorems (1,055 lines). |
| `expected.txt` | What the original `src/main.rs` prints when built with ordinary `rustc` (400 random compaction-tree iterations / 2,252 merge checks with 0 mismatches, plus clock/legacy/chunk checks). The proved Rattle build prints the exact same output. |
| `BUILD.bazel`, `MODULE.bazel`, `.bazelrc`, `.bazelversion` | Declares one Rattle binary `//:annotation_order` depending on Rattle's `std` (with `const_eval = True` for `size_of::<u64>()` in `const OVERHEAD`). |
| `modal_rattle.py` | Reuses the cached `rattle-toolchain` Modal Volume from `experiments/rattle_bloom` (`dev` for fast incremental proof checks, `check` for full verdict + execution against `expected.txt`). |

Note: `src/main.rs` was renamed to `src/main.rt` in Step 3 (`git show 5993cdf:experiments/rattle_annotation_order/src/main.rs` preserves the exact Step 2 Rust file).

## Running it on Modal

Reuses the `rattle-toolchain` Volume built in `experiments/rattle_bloom`:

```sh
uv run --no-project --with modal modal run -e dev experiments/rattle_annotation_order/modal_rattle.py::dev    # ~1 min; incremental proof goals
uv run --no-project --with modal modal run -e dev experiments/rattle_annotation_order/modal_rattle.py::check  # ~1 min warm; full verdict + run
```

## Findings and verdict (Step 5)

### What was proved (zero axioms, zero `proved = False`, zero `unsafe`, verified down to x86)

1. **Core totality (`#[total]`, Step 3):** For any inputs, `index_u32`, `apply_commit_gen`, `advance_legacy_seq`, `stamp_legacy_seq`, `append_cloned`, `resolve_annotation_runs`, `opt_str_bincode_size`, `record_v3_encoded_size`, `chunk_ranges`, `commit_order_cmp`, `identity`, and `effective_annotations` never panic, never index out of bounds, never overflow, and always terminate.
2. **Exact total order & sorting (`commit_order_total`, `effective_annotations`):**
   - `commit_order_cmp` is proved a strict total order (`IsTotalOrder`) built from Rattle stdlib's `nat_total`, `int_total`, `text_total`, `total_on`, and `then_total`.
   - `effective_annotations` proves `is_effective_result raw result`: every output element came from `raw`, output elements have pairwise-distinct case-insensitive `(target, key, source)` identities, every element of `raw` has a winner of the same identity in `result` that is `>=` it in `commit_order_cmp`, and `result` is sorted ascending by `commit_order_cmp` (via `Rattle.core.src.slice.sort.rt` `sort_by`).
3. **Six end-to-end CRDT theorems (Step 4):**
   - `merge_order_invariant`: `same_set xs ys × keys_unique xs → effective(xs) ≡ effective(ys)`.
   - `merge_idempotent`: `keys_unique xs → effective(effective(xs)) ≡ effective(xs)`.
   - `compaction_tree_invariant`: `keys_unique (a ++ b) → effective(effective(a) ++ effective(b)) ≡ effective(a ++ b)`.
   - `later_commit_beats_newer_clock`: for same-identity positioned records with `0 < a.commit_gen < b.commit_gen`, both `[a, b]` and `[b, a]` return `[b]` — with no constraint on `created_at_ms`.
   - `positioned_beats_legacy`: for same-identity records with `leg.commit_gen == 0 < pos.commit_gen`, both `[leg, pos]` and `[pos, leg]` return `[pos]`.
   - `different_sources_both_survive`: when `ascii_lower a.source ≢ ascii_lower b.source`, `effective([a, b])` has length 2 and contains both `a` and `b`.
4. **Exact rewrite chunk partition (`chunk_ranges`):** `is_valid_partition (length records) result` — empty input returns `[]`; non-empty input returns contiguous non-empty `[start, end)` ranges starting at `0` and ending at `records.len()`.
5. **Mutation sanity check (`ap-5KnarbdBPu1Pwbh4b4uclU`):** Removing `if a.commit_gen == 0` in `commit_order_cmp` (so writer wall-clock `created_at_ms` leaks into positioned records instead of only legacy records) caused Rattle to reject `commit_order_cmp` (`goal returns-then-not-eq-2-clause-exact`) at compile time.

### Three-experiment comparison

| Metric | Experiment 1: `bloom` | Experiment 2: `step_pattern` | Experiment 3: `annotation_order` |
|---|---|---|---|
| Source module lifted | `bloom.rs` (~290 lines) | `step_pattern.rs` (~570 lines) | `annotation_order.rs` (401 lines) |
| Core algorithm & stdlib features | Bit array codec, FNV digest, wire framing | Packed 64-bit bitset NFA, `trailing_zeros`, `HashMap` across-gap | `HashMap` merge, `to_ascii_lowercase`, lexicographic `Ord`, `slice::sort_by` |
| Step 2 edits (Rust dialect) | 0 | 0 | 0 (`const_eval = True` in `BUILD.bazel`) |
| Step 3 + 4 round trips | 6 `dev` + 2 `check` | 19 `dev` + 3 `check` | 7 `dev` + 2 `check` |
| Proof size (AnTT lines) | 219 | 2,510 | **1,308** |
| Warm full verdict time | ~1 min (2s proof) | ~1 min (12s proof) | ~1 min (**2s proof**: 1s theorem + 1s verdict) |
| Bugs found in Kura's Rust | 0 | 0 | 0 |

### What the proof surfaced about `kura-engine/src/annotation_order.rs`

**No bug was found**, so `kura-engine/src/annotation_order.rs` stays unchanged. Writing the machine-checked proofs surfaced two concrete details worth knowing before changing the merge code:

1. **Why `keys_unique` is needed for strict merge-order invariance:** `effective_annotations` uses strict `>` (`commit_order_cmp(a, cur) == Ordering::Greater`), so if two *different* records ever had the exact same `commit_order_key` `(commit_gen, legacy_ts, batch_index, id)`, the first one seen would win and order invariance would break. Likewise, two different winners with the same `commit_order_key` would sort in `HashMap` iteration order. Kura prevents this in production because every annotation carries a unique ULID `id` as the final tie-breaker in `commit_order_key`, and `commit_gen` / `batch_index` / `legacy_seq` are assigned monotonically (modulo `u32::MAX` saturation).
2. **Single-pass `HashMap<Identity, usize>` + `Vec<Annotation>` matches `HashMap<Identity, &Annotation>` + `into_values()`:** In `src/main.rt`, `effective_annotations` stores slot indices in `HashMap<Identity, usize>` and updates winners in-place in `out: Vec<Annotation>` before calling `out.sort_by(...)`, avoiding `HashMap::into_values()` iterator draining while keeping the exact same `O(n)` single-pass behavior and identical runtime output.

### What was NOT proved (honest scope boundary)

- **Bincode / zstd wire decoding (`encode_annotations_v3`, `decode_annotations_bytes`):** Excluded from the standalone lift because Rattle's standalone binary does not link `bincode`, `serde`, or `zstd`. The proved crate covers the pure ordering, resolution, merge, and size-partitioning logic (including exact v3 bincode record size calculation).
- **Exact byte budget per chunk (`chunk_ranges`):** The proof guarantees `is_valid_partition` (contiguous, non-empty, exact `0..n` coverage, zero panics/overflows), not the tighter `<= max_chunk_bytes` bound for multi-record chunks.
- **`resolve_annotation_runs` ordering across runs:** `resolve_annotation_runs` is proved `#[total]` (never panics or overflows, preserves legacy vs positioned stamping in `apply_commit_gen`), while the six CRDT theorems are proved directly on `effective_annotations`.

## Run log

- **2026-12-19 — Step 5 final clean check (`ap-hEEQWUEq09TbJTyk2M9smY`):** Reverted mutation, verified 0 axioms / 0 `proved = False` / 0 `unproved` / 0 `unsafe` and `check_file_length.py` OK, ran `modal_rattle.py::check` in 37.1s (54/59 disk cache hits), output matched `expected.txt` byte-for-byte.
- **2026-12-19 — Step 5 mutation check (`ap-5KnarbdBPu1Pwbh4b4uclU`):** Removed `if a.commit_gen == 0` in `commit_order_cmp` so writer `created_at_ms` leaked into positioned records; Rattle rejected `commit_order_cmp` (`goal returns-then-not-eq-2-clause-exact`) in 39.5s.
- **2026-12-19 — Step 3 & 4 proof complete (`ap-GVflVfXqLt8W2plZvwnij7` `dev`, `ap-GQkIkKsVZgaHZCcKpCcADb` `check`):** Proved totality of all 12 core functions, `is_valid_partition` for `chunk_ranges`, exact `is_effective_result` for `effective_annotations` (with `HashMap` + `slice::sort_by`), and all 6 end-to-end CRDT theorems (`merge_order_invariant`, `merge_idempotent`, `compaction_tree_invariant`, `later_commit_beats_newer_clock`, `positioned_beats_legacy`, `different_sources_both_survive`) in 1,308 lines of AnTT. Full verdict build passed in 60.4s (49/59 cache hits; `Checking the theorem` 1s, `Checking the verdict` 1s), output matched `expected.txt`.
- **2026-12-19 — Step 2 (`ap-5zFJgYl36CtyQiWrjC3l3B`):** Built unchanged `src/main.rs` on Modal `zenml-io` / `dev` in 50s (50/59 disk cache hits) after enabling `const_eval = True` in `BUILD.bazel` for `size_of::<u64>()` in `const OVERHEAD`. Output matched `expected.txt` byte-for-byte.

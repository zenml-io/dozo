# Experiment 2: Kura's `step_pattern` bitset NFA in Rattle

Status (2026-12-19): **All 5 steps complete.** Kura's ordered step-pattern compiler and bitset NFA simulator (`compile`, `close`, `advance_node`, `step_word`, `step_all_words`, `update_latest`, `update_feasible`, `simulate`, `is_match`) are proved `#[total]` in plain Rattle with zero axioms (`specs/Lib.antt` + `proofs/Invariants.antt` + `proofs/Lib.antt` = **2,510 lines of AnTT**). Beyond memory safety, the compiler proves end-to-end **soundness and completeness**: `is_match(rows)` returns `true` **if and only if** the pure, bitset-free, HashMap-free declarative NFA reachability relation (`nfa_reach`) reaches `final_node` — for every compiled pattern and every trace of any length. No real bug was found in `kura-engine/src/step_pattern.rs`; the proof surfaced three subtle structural invariants (documented below).

## Why `step_pattern.rs`

`kura-engine/src/step_pattern.rs` compiles an ordered trace pattern (steps, bounded/unbounded repeats, bounded/unbounded gaps, anchors, `absent` rules, adjacent & across-gap back-references) into a packed 64-bit bitset NFA (`Vec<u64>`), simulates it in `O(steps × nodes)` using `trailing_zeros()` and Brian Kernighan's `bits &= bits - 1` bit-scanner, tracks across-gap back-references with a per-gap `HashMap<(u32, u64), usize>` storing only the latest eligible position, and short-circuits on `sticky_accept` or empty states.

Compared to `experiments/rattle_bloom/` (a 219-line codec proof), this tests Rattle on a real stateful algorithm with four tricky optimizations that could silently introduce false positives or false negatives:

1. **Packed 64-bit bitsets + Brian Kernighan bit-scanning:** `set[i >> 6] |= 1u64 << (i & 63)`, `bits.trailing_zeros()`, and `bits &= bits - 1`.
2. **`HashMap`-accelerated across-gap back-references:** Storing only the *latest* eligible position `p` per key in `latest[r]`, instead of checking every prior step `p2 <= i - 1 - gap_min` for forbidden rows in `(p2, i)` and `i - 1 - p2 <= gap_max`.
3. **`sticky_accept` early exit:** Returning `Some(i)` immediately when `self.sticky_accept && bit(&cur, self.final_node)` without scanning the rest of the trace.
4. **Empty-state early exit:** Returning `None` immediately when `!any` without scanning the rest of the trace.

## What is in this folder

| File | What it is |
|---|---|
| `src/main.rt` | `step_pattern.rs` lifted into one standalone Rattle file (`#![targets("x86_64-linux")]`, 1,242 lines), with the proved compiler and bitset NFA simulator in plain Rattle (`#[total]`) and the unproved witness backtracker + exponential brute-force `brute_rec` self-check in `mod harness` (`#![dialect(Rust)]`). |
| `specs/Lib.antt` | AnTT specifications (363 lines): packed bitset membership, `valid_compiled` NFA layout invariants, `has_trailing_gap`, `close_up_to`, `advance_spec`, and the pure bitset-free, HashMap-free declarative reachability relation `nfa_hist` / `nfa_reach` with existential `across_gap_exists`. |
| `proofs/Invariants.antt` | Loop invariants and termination measures (254 lines) for all 15 loops across `compile`, `close`, `step_word`, `step_all_words`, `update_latest`, `update_feasible`, and `simulate`. |
| `proofs/Lib.antt` | Default tactic rule set, Brian Kernighan bit-clearing induction (`clear_lowest_by_bits` / `clear_lowest_bit_at`), HashMap across-gap lossless equivalence (`across_gap_latest_fwd` / `across_gap_latest_bwd`), `sticky_accept` persistence (`sticky_step` / `sticky_persists`), empty-state absorption (`empty_stays_empty`), and 12 goal proofs (1,893 lines). |
| `expected.txt` | What the original `src/main.rs` prints when built with ordinary `rustc` (400 random patterns/traces vs `brute_rec`, 0 disagreements, 0 bad witnesses, across-gap forbidden test, compile validation checks). The proved Rattle build prints the exact same output. |
| `BUILD.bazel`, `MODULE.bazel`, `.bazelrc`, `.bazelversion` | Declares one Rattle binary `//:step_pattern` depending on Rattle's `std`. |
| `modal_rattle.py` | Reuses the cached `rattle-toolchain` Modal Volume from `experiments/rattle_bloom` (`dev` for fast incremental proof checks, `check` for full verdict + execution against `expected.txt`). |

Note: `src/main.rs` was renamed to `src/main.rt` in Step 3 (`git show f1b6b16:experiments/rattle_step_pattern/src/main.rs` preserves the exact Step 2 Rust file).

## Running it on Modal

Reuses the `rattle-toolchain` Volume built in `experiments/rattle_bloom`:

```sh
uv run --no-project --with modal modal run -e dev experiments/rattle_step_pattern/modal_rattle.py::dev    # ~1 min; incremental proof goals
uv run --no-project --with modal modal run -e dev experiments/rattle_step_pattern/modal_rattle.py::check  # ~1 min warm; full verdict + run
```

## Findings and verdict (Step 5)

### What was proved (zero axioms, zero `proved = False`, zero `unsafe`, verified down to x86)

1. **Compiler and simulator totality (`#[total]`, Step 3):** For any `StepPattern` and any `rows: &[StepRow]`, `compile`, `close`, `advance_node`, `step_word`, `step_all_words`, `update_latest`, `update_feasible`, `simulate`, and `is_match` never panic, never read out of bounds, never overflow a shift or index, and always terminate.
2. **Compiled NFA layout invariant (`valid_compiled`, Step 3):** Every `Ok(compiled)` returned by `compile` guarantees `final_node <= 512`, `words == (final_node + 64) / 64`, `node_info.len() == final_node + 1`, every element has `min <= cap`, `pred_bit < 64`, `base + cap < final_node`, contiguous boundaries, valid `gap_refs` indices with `gap_boundary <= final_node`, and if `sticky_accept` is `true` then the last element is an unconstrained trailing gap (`pred_bit = None, min = 0, cap = 1, unbounded = true, back_ref = None, forbid = 0`).
3. **Exact epsilon-closure & Brian Kernighan bit-scanning (Step 4A):**
   - `clear_lowest_by_bits` / `clear_lowest_bit_at` proves `bits & (bits - 1)` clears `tz = bits.trailing_zeros()` and leaves every other bit untouched.
   - `close` computes the exact epsilon-closure `close_up_to` over the packed `Vec<u64>` bitset.
   - `step_word` and `step_all_words` set bit `t` in `next` if and only if some active node in `cur` transitions to `t` via `advance_spec`, and return `any == true` if and only if at least one transition fired.
4. **End-to-end soundness and completeness (Step 4B):**
   - `across_gap_latest_fwd` / `across_gap_latest_bwd` proves that storing only the *maximum* eligible position `p` per `(tool, io)` key in `HashMap` (`latest[r]`) plus `last_forbidden[r]` is both sound and complete against the pure existential over *all* prior steps `p2 <= i - 1 - gap_min` with no forbidden row in `(p2, i)` and `i - 1 - p2 <= gap_max`.
   - `sticky_persists` proves that once `final_node` is reached when `sticky_accept` is `true`, `final_node` remains reachable at every future step up to `limit` (making the early `return Some(i)` lossless).
   - `empty_stays_empty` proves that if no transition fires at step `i`, no state is reachable at any future step up to `limit` (making the early `return None` lossless).
   - `is_match` proves `(result ≡ true) ↔ specs.nfa_reach self.now rows.now (length rows.now) self.now.final_node`.
5. **Mutation sanity check (`ap-zBQBFjMn4QzA24VSbc1VY4`):** Temporarily changing `Some(f) => p >= f` to `Some(f) => p > f` in `advance_node` (a realistic 1-character off-by-one bug where a forbidden row at `p` itself wrongly blocks an across-gap back-reference) caused Rattle to reject `impl-CompiledStepPattern-advance_node` (`goal returns-clause-exact`) at compile time.

### What it cost (and how it compares to `rattle_bloom`)

| Metric | Experiment 1: `bloom` | Experiment 2: `step_pattern` |
|---|---|---|
| Rust code lifted | ~290 lines (`bloom.rs`) | ~570 lines (`step_pattern.rs` + `brute_rec`) |
| Step 2 edits (Rust dialect) | 0 | 0 |
| Step 3 (`#[total]` safety) | 2 round trips, 6 AnTT lines | 7 `dev` + 1 `check` round trips, ~150 AnTT lines |
| Step 4 (full correctness) | 4 `dev` + 1 `check`, 219 AnTT lines total | 12 `dev` + 2 `check` (Wave 4A + 4B), **2,510 AnTT lines total** |
| Modal compute (excl. 1-time bootstrap) | ~10 min (~$0.18) | ~26 min (~$0.40) |
| Full theorem + verdict check time | 2s | 12s (11s theorem + 1s verdict; 42s–62s warm Bazel build) |
| Bugs found in Kura's Rust | 0 | 0 |

### What the proof found / surfaced about `kura-engine/src/step_pattern.rs`

**No bug was found**, so `kura-engine/src/step_pattern.rs` stays unchanged. Writing the machine-checked proofs surfaced three real structural facts that are easy to get wrong during future edits:

1. **Zero-capacity elements are valid (`el.min <= el.cap`, not `1 <= el.cap`):** An explicit `gap(0, Some(0))` produces `El { min: 0, cap: 0, .. }`. Our first draft of `pre_el_valid` assumed `1 <= el.cap` and Rattle immediately refuted it on `collect_elements`; Kura's `advance_node` handles `el.cap == 0` correctly because it guards `k == 0` with `el.cap >= 1`.
2. **Why `latest` HashMap works without keeping history:** The completeness proof (`across_gap_latest_bwd`) depends on two monotonic properties simultaneously: if *any* earlier eligible `p2 <= p` has no forbidden row in `(p2, i)` and satisfies `i - 1 - p2 <= gap_max`, then the maximum eligible `p` automatically satisfies both too (because `f <= p2 <= p` and `i - 1 - p <= i - 1 - p2 <= gap_max`). If anyone ever added a *minimum*-distance constraint that wasn't already enforced before inserting into `latest`, or a per-position predicate that isn't monotone in `p`, the single-latest-entry `HashMap` optimization would silently break.
3. **Why `sticky_accept` works:** Proving `sticky_persists` required proving that `compile` guarantees the final element is an unconstrained `min=0, cap=1, unbounded=true, forbid=0` gap whenever `sticky_accept` is set, and that no `apply_absent_rules` rule can set `forbid` on that trailing gap unless `sticky_accept` becomes `false`.

### What was NOT proved (honest scope boundary)

- **`backtrack` / `match_rows` witness reconstruction** stayed in `mod harness` (`#![dialect(Rust)]`, memory-safety checked only) rather than plain Rattle. The proved theorem covers `compile` and the full decision procedure (`simulate` and `is_match`), not witness minimality/reconstruction.
- **Equivalence to `brute_rec` (the backtracking reference):** The proof links the bitset+HashMap NFA to the declarative `nfa_reach` transition relation over the compiled `CompiledStepPattern`, not directly to `brute_rec` over the raw `StepPattern` AST. (The 400-case differential test against `brute_rec` still runs in the compiled binary and reports 0 disagreements.)

### Practical lessons about Rattle on harder algorithms

- **Single-loop helpers are essential:** Splitting `compile`, `close`, and `simulate` into single-loop helpers kept each loop invariant self-contained and kept `grind` fast (11s theorem check for 2,510 lines of AnTT).
- **Universal invariants beat existential ones for automation:** Writing `layout_valid` universally (`(el : El) → get_elem? els info.0 ≡ Some el → ...`) instead of existentially let `grind` close almost all of `compile` automatically.
- **Symbolic powers of 2 need induction:** `omega` handles `/ 2` and `% 2` cleanly but not symbolic `2 ^ tz`; proving Brian Kernighan by induction on `tz` (`clear_lowest_by_bits`) worked on the first try.
- **Keep `grind` context small around `HashMap`:** `HashMap::insert` exposes `Assigns.lookups`, and bridging `pair_eq` to `TupleOf`'s `PartialEq::eq` with `Rattle.std.specs.Lemmas.Hashed.same_value` in a tiny helper (`map_lookup_other`) avoids `grind` hitting its comparison budget in big loop proofs.

## Run log

- **2026-12-19 — Step 5 final clean check (`ap-lnBmBBo0BUYbHPqTQTiBQr`):** Reverted mutation, verified 0 axioms / 0 `proved = False` / 0 `unproved` / 0 `unsafe`, ran `modal_rattle.py::check` in 41.7s (54/59 disk cache hits), output matched `expected.txt` byte-for-byte.
- **2026-12-19 — Step 5 mutation check (`ap-zBQBFjMn4QzA24VSbc1VY4`):** Mutated `p >= f` to `p > f` in `advance_node`; Rattle rejected `impl-CompiledStepPattern-advance_node` (`goal returns-clause-exact`) in 43s.
- **2026-12-19 — Step 4 Wave B (`ap-J323u8XMGmRXEQgkPWjYS1` `dev`, `ap-JfYQs66bNQZgxH58IAqpb9` `check`):** Proved end-to-end equivalence of `update_latest`, `update_feasible`, `simulate`, and `is_match` to pure declarative `nfa_reach` (including HashMap across-gap completeness, `sticky_accept` persistence, and empty-state early exit). Full verdict build passed in 62.4s (49/59 cache hits; `Checking the theorem` 11s, `Checking the verdict` 1s), output matched `expected.txt`.
- **2026-12-19 — Step 4 Wave A (`ap-yLacjJ2oQsBIfJdlEJVnQ9`):** Proved exact `same`, `el_is_done`, `close` epsilon-closure, `advance_node`, Brian Kernighan `clear_lowest_bit_at`, `step_word`, and `step_all_words` in `step_pattern.dev`.
- **2026-12-19 — Step 3 (`ap-yusAIHrxNkLyVPVUIHqY4o` `dev`, `ap-jKKA0wiUh56c4oucOvPDzd` `check`):** Renamed `src/main.rs` → `src/main.rt`, decomposed `compile` and `simulate` into single-loop `#[total]` helpers, proved `valid_compiled` and totality in 7 `dev` round trips + full verdict build (56s, 49/59 cache hits, output matched `expected.txt`).
- **2026-12-19 — Step 2 (`ap-RjTqLWcUWdFcwv6x3UrXMk`):** Built unchanged `src/main.rs` on Modal `zenml-io` / `dev` in 53s (49/59 disk cache hits; `Checking the theorem` 0s, `Checking the verdict` 1s). `HashMap`, `trailing_zeros`, `checked_sub`, `is_some_and`, `is_none_or`, `Option::zip`, `std::mem::swap`, and `brute_rec` all compiled and passed memory-safety verification untouched. Output matched `expected.txt`.

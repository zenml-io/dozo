# Experiment 2: Kura's `step_pattern` bitset NFA in Rattle

Status (2026-12-19): **Step 2 complete** — unchanged `src/main.rs` (570 lines lifted from `kura-engine/src/step_pattern.rs` plus Kura's exponential brute-force `brute_rec` reference checker) compiled in Rattle's Rust dialect on the first run (`ap-RjTqLWcUWdFcwv6x3UrXMk`, 53s, 49/59 cache hits), passed Rattle's memory-safety verdict, and matched `expected.txt` byte-for-byte with **zero edits**. Next step: Step 3 (prove NFA compiler & simulator `#[total]` in plain Rattle `.rt`).

## Why `step_pattern.rs`

`kura-engine/src/step_pattern.rs` compiles an ordered trace pattern (steps, bounded/unbounded repeats, bounded/unbounded gaps, anchors, `absent` rules, adjacent & across-gap back-references) into a bitset NFA (`Vec<u64>`), simulates it in `O(steps × nodes)` using `trailing_zeros()` and `bits &= bits - 1`, and reconstructs a witness by walking the recorded bitset history backwards (`backtrack`).

Compared to `bloom.rs`, this tests Rattle on a much richer algorithmic core:
- Packed 64-bit bitset indexing (`set[i >> 6]`, `1u64 << (i & 63)`), `trailing_zeros()`, and Brian Kernighan's `bits &= bits - 1` loop.
- Compiled-NFA structural invariants (`node_info`, `els`, `gap_refs`, `words`, `final_node`, `pred_bit < 64`).
- Algorithmic soundness & completeness: proving the bitset NFA (`close` + `simulate`) is mathematically equivalent to a clean declarative reachability semantics (no false positives and no false negatives for *all* traces of *any* length, not just the 400 random traces in the test harness).

## Plan

1. **Reuse cached compiler:** Reuses the `rattle-toolchain` Modal Volume (`3237c149` + cached `std` proofs) built in `experiments/rattle_bloom`.
2. **Rust dialect, zero proofs:** Build `src/main.rs` unchanged and verify output matches `expected.txt` (400 random patterns/traces vs `brute_rec`, across-gap forbidden test, compile validation tests). **Done — zero edits needed.**
3. **Safety (`#[total]`):** Rename to `src/main.rt` and prove the compiled NFA invariants, bitset operations, `compile`, `close`, and `simulate` never panic, never read out of bounds, never overflow a shift or index, and always terminate for any `StepPattern` and any `rows: &[StepRow]`.
4. **Algorithmic correctness:** Define the declarative NFA reachability semantics in `specs/Lib.antt` and prove:
   - `close` computes exact epsilon-closure over the bitset.
   - `simulate` (including Brian Kernighan bit-scanning, `sticky_accept`, and across-gap `latest` map) accepts a trace **if and only if** the declarative semantics reaches `final_node` (exact soundness and completeness).
5. **Mutation test & write-up:** Confirm Rattle rejects a deliberate bug in the NFA, record round trips / AnTT lines / findings, and report whether anything in `kura-engine/src/step_pattern.rs` needs a fix.

## Run log

- **2026-12-19 — Step 2 (`ap-RjTqLWcUWdFcwv6x3UrXMk`):** Built unchanged `src/main.rs` on Modal `zenml-io` / `dev` in 53s (49/59 disk cache hits; `Checking the theorem` 0s, `Checking the verdict` 1s). `HashMap`, `trailing_zeros`, `checked_sub`, `is_some_and`, `is_none_or`, `Option::zip`, `std::mem::swap`, and `brute_rec` all compiled and passed memory-safety verification untouched. Output matched `expected.txt` (`checked=400 matched=100 disagreements=0 bad_witnesses=0`).

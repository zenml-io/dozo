# Experiment: Kura's Bloom codec in Rattle

Status (2026-12-19): **All 5 steps complete.** Kura's Bloom codec (`decode_bloom_frame`, `encode_bloom_frame`, `insert_bytes`, `might_contain_bytes`) is proved `#[total]` in plain Rattle with zero axioms (`specs/Lib.antt` + `proofs/Invariants.antt` + `proofs/Lib.antt` = **219 lines of AnTT**), including end-to-end "no false negatives" across insert, subsequent inserts, and encode → decode round trips. No real bug was found in `kura-engine/src/bloom.rs`; the proof surfaced four implicit preconditions (documented below).

## What this is

[Rattle](https://github.com/anthropics/rattle) is a Rust-like language from Anthropic where a function can carry a contract ("for any input bytes, this never reads past the end") and the compiler refuses to build until the contract is proved, down to the x86 machine code. It is a research preview: unmaintained, not security audited, x86-64 Linux only, and its README says not to use it in production.

We are not rewriting Kura in it. The question this folder answers is narrower: **what does one small piece of Kura gain from a proof, and what does it cost to get there?**

## Why the Bloom codec

Kura keeps a Bloom filter per run so a trace lookup can skip runs that cannot hold the trace. If the filter ever answers "not here" for a trace that is there (a false negative), the lookup skips the run that holds the trace and the user is told "not found" for a trace that exists. A GDPR delete would skip that run too. Nothing crashes and nothing is logged.

Today `kura-engine/src/bloom.rs` is protected by unit tests and by fuzzing with mutated frames (`storage_fuzz_tests.rs`). Fuzzing tries millions of inputs. A proof would cover all of them.

The other candidates considered were `step_pattern.rs` (fast matcher equals the brute-force one), `annotation_order.rs` ("latest wins" is the same in any merge order) and `trace_align.rs`. None of the four is free of crate dependencies (all use serde), so each needs its pure core lifted out first.

## What is in this folder

| File | What it is |
|---|---|
| `src/main.rt` | `bloom.rs` lifted into one standalone Rattle file (`#![targets("x86_64-linux")]`), with the proved codec (`CompactBloom::{insert_bytes, might_contain_bytes}`, `encode_bloom_frame`, `decode_bloom_frame`, plus three proved no-false-negatives theorem functions) in plain Rattle (`#[total]`) and the unproved base64/`with_capacity`/self-check harness in `mod harness` (`#![dialect(Rust)]`). |
| `specs/Lib.antt` | AnTT specifications (86 lines): FNV-1a pass, Bloom bit-vector probe semantics, monotonicity, and wire-frame encoding spec. |
| `proofs/Invariants.antt` | Loop invariants and termination measures (41 lines) for `fnv1a_bytes`, `insert_bytes`, and `might_contain_bytes`. |
| `proofs/Lib.antt` | Default tactic rule set, one 2-line LE round-trip lemma, and 6 short witness instantiations (92 lines) for `decode_bloom_frame` and `round_trip_no_false_negatives`. |
| `expected.txt` | What the original `src/main.rs` prints when built with ordinary `rustc` (0 false negatives in 1,000 keys; 0 of 2,594 corrupted or truncated frames accepted). The proved Rattle build prints the exact same output. |
| `BUILD.bazel`, `MODULE.bazel`, `.bazelrc`, `.bazelversion` | Rattle is driven by Bazel. These declare one binary, `//:bloom`, that depends on Rattle's `std`. |
| `modal_rattle.py` | Runs `preflight`, builds the Rattle compiler once on [Modal](https://modal.com) (`bootstrap`), iterates on proofs (`dev`), and verifies the full verdict + `expected.txt` output (`check`). |

Note: `src/main.rs` was renamed to `src/main.rt` in Step 3 (`git show 19b1a80:experiments/rattle_bloom/src/main.rs` preserves the exact Step 2 Rust file that reproduces `expected.txt` with `rustc --edition 2024 -O`).

## Plan

1. **Get a compiler.** Rattle has no prebuilt binary; `./bootstrap.sh` takes 4 to 6 hours on 12 cores with 32 GiB (its README's numbers). `modal_rattle.py::bootstrap` does this once and saves the result.
2. **Rust dialect, no proofs written.** Rattle compiles `.rs` files as a "Rust dialect": overflow and bad indexes panic as in Rust, and it tries to prove memory safety with no contracts. Build `src/main.rs` unchanged and record (a) what Rattle refuses (its standard library lacks some methods), (b) whether the output matches `expected.txt`. This measures how much real Kura code goes through as-is.
3. **One real contract.** Rename to `.rt` and state, then prove: `decode_bloom_frame` never panics and never reads out of bounds for any input bytes. Record how many proof lines and how many compiler round trips that takes.
4. **The property that matters.** State and prove: after `insert_bytes(x)`, `might_contain_bytes(x)` is true, and it stays true through `encode_bloom_frame` then `decode_bloom_frame`. This is "no false negatives".
5. **Write up** what the proof found (if anything) and port any fix back to `kura-engine/src/bloom.rs` with a regression test. Decide whether a second module is worth it.

Stop early if step 2 needs so many changes that the file no longer resembles Kura's code: that is itself the answer.

## What a result would and would not mean

- A proof here is about **this file with a stand-in hash**, not about the shipped Kura binary. Kura would keep its Rust `bloom.rs`. The value is in what writing the contract uncovers, and in a proved reference to test the Rust against.
- No speed gain is expected. Kura's time goes on object-store reads, zstd and Parquet.
- `blake3` stays outside the proof. Rattle can call Rust through `extern "Rust"`, but it treats such a call as an unproved assumption.

## Running it on Modal

Needs a Modal account and `modal setup` done once on your machine.

```sh
uv run --no-project --with modal modal run -e dev experiments/rattle_bloom/modal_rattle.py::preflight        # ~2 min; verify AVX2 & tools
uv run --no-project --with modal modal run --detach -e dev experiments/rattle_bloom/modal_rattle.py::bootstrap  # ~2.5h; once
uv run --no-project --with modal modal run -e dev experiments/rattle_bloom/modal_rattle.py::dev              # ~1 min; incremental goals
uv run --no-project --with modal modal run -e dev experiments/rattle_bloom/modal_rattle.py::check            # ~1 min warm; full verdict + run
```

`bootstrap` asks for 16 cores and 64 GiB (with `JOBS=12` pinned for Stage 1 and an 8-hour timeout) and saves the compiler to the Volume `rattle-toolchain`, under the Rattle commit it was built from. A healthy bootstrap can print nothing for an hour. `check` persists Bazel's disk cache on the Volume even on compile failure, prints the program's output, and checks whether it matches `expected.txt`.

Verified on Modal (`zenml-io` / `dev`): `preflight`, `bootstrap`, and `check` all run cleanly under Modal's gVisor (`Linux 4.19.0-gvisor`, AVX2 present). Two gVisor quirks to know:
- `/proc/meminfo` reports the host's RAM (~325 GiB) rather than the container's limit, which would make `bootstrap/steps.sh` launch too many parallel Stage 1 jobs without `JOBS=12`.
- Bazel's `linux-sandbox` fails on `mount /sys: Operation not permitted` under gVisor, so `modal_rattle.py` passes `--spawn_strategy=local` (Modal's gVisor container is already the sandbox).

## Findings and verdict (Step 5)

### What was proved (zero axioms, zero `proved = False`, verified down to x86)

1. **Decoder safety (`decode_bloom_frame`, Step 3):** `#[total]` with **zero preconditions**. For any `run_id: &str` and any `raw: &[u8]`, `decode_bloom_frame` never panics, never reads out of bounds, never overflows an integer (including `RunBlooms::heap_bytes`), and always terminates.
2. **Bloom soundness & monotonicity (`insert_bytes` / `might_contain_bytes`, Step 4):** `#[total]` for any bitset with `bits.len() * 8 < 2^64`. `insert_bytes(x)` preserves length and `num_hashes`, only sets bits (`bits_monotone`, so inserting another key `y` never clears any bit of `x`), and sets all `k` probe bits of `x`. `might_contain_bytes(x)` returns `true` if and only if those probe bits are set (or `bits` is empty). Proved in `insert_then_might_contain` and `insert_other_preserves_item`.
3. **End-to-end wire round trip (`encode_bloom_frame` → `decode_bloom_frame`, Step 4):** For any valid `RunBlooms` (`1 <= num_hashes <= 32`, `bits.len() >= 1` for both filters, and `31 + trace.bits.len() + thread.bits.len() <= 262_144`), `encode_bloom_frame` followed by `decode_bloom_frame` recovers the exact `RunBlooms` and cache weight, and `round_trip_no_false_negatives` proves both `decoded.trace.might_contain_bytes(trace_key)` and `decoded.thread.might_contain_bytes(thread_key)` are always `true`.
4. **Mutation sanity check (`ap-rlISD71p98N5FvUChHauGI`):** Deliberately flipping `|` to `^` in `insert_bytes` (a subtle silent false-negative bug on colliding hashes) caused Rattle to reject `impl-CompactBloom-insert_bytes` (`goal loop-i-preserved`), confirming the contract is genuinely load-bearing.

### What it cost

| Step | Round trips | AnTT lines | Wall time / Modal CPU cost |
|---|---:|---:|---|
| 1. Bootstrap compiler (`3237c149`) | 1 (+ 1 preflight) | 0 | 2h 21m (~$3.00 once; cached on Volume) |
| 2. Rust dialect (`src/main.rs` unchanged) | 1 | 0 | 4m 26s cold (~$0.05; caches `std` proofs) |
| 3. `decode_bloom_frame` `#[total]` | 2 | 6 | ~2 min total (~$0.03) |
| 4. No false negatives + round trip | 4 `dev` + 1 `check` (+ 1 mutation check) | 219 total (`86` spec + `41` inv + `92` proof) | ~6 min total (~$0.10) |

The proved codec still closely resembles `kura-engine/src/bloom.rs`. The only code adjustments needed for plain Rattle were replacing the `&mut`-capturing `take` closure with `fn take_filter`, replacing `slice.try_into().unwrap()` with 4/8-byte array literals, replacing `format!` in `corrupt` with `String::from` + `push_str`, masking `run_id.len() & 0xffff_ffff` before `as u32`, splitting the nested FNV loop into `fnv1a_bytes`, and writing `encode_filter` + `while i < k` loops.

### What the proof found in `kura-engine/src/bloom.rs`

**No exploitable bug was found**, so `kura-engine/src/bloom.rs` stays unchanged. Writing the contracts did make four implicit preconditions explicit:

1. **Round-trip validity domain:** `encode_bloom_frame` will serialize `RunBlooms::match_all()` (`num_hashes = 0, bits = []`) or oversized filters (`> 256 KiB`), and `decode_bloom_frame` will reject them as `CorruptData`. The exact lossless round-trip domain is `1 <= num_hashes <= 32`, `bits.len() >= 1`, and `31 + trace.bits.len() + thread.bits.len() <= MAX_BLOOM_FRAME_BYTES`.
2. **Bit-length overflow bound:** `(self.bits.len() as u64) * 8` in `insert_bytes` / `might_contain_bytes` assumes `bits.len() < 2^61` (trivially true in RAM, not implied by Rust's `< 2^63` slice bound).
3. **`heap_bytes()` overflow bound:** `trace.bits.len() + thread.bits.len() + 64 < 2^64` (discharged automatically inside `decode_bloom_frame` from `MAX_BLOOM_FRAME_BYTES`, explicit outside it).
4. **Truncating cast in `frame_checksum`:** `run_id.len() as u32` silently truncates on strings `>= 4 GiB`; plain Rattle requires making the low-32-bit mask explicit.

As a bonus demonstration of the feedback loop, Rattle also caught a hex-to-decimal typo in our own `specs/Lib.antt` (`fnv1a_seed2`) on Round Trip 2 in 38 seconds.

### Is a second module worth it?

**Yes, selectively — for pure algorithmic cores, not serde/IO glue.** The expensive part (the 2.5-hour compiler bootstrap and 4-minute `std` proof cache) is already paid and saved on the Modal Volume, so iterating on a new crate now takes ~1 minute and ~$0.02 per round trip.

- **Strongest next candidate:** `step_pattern.rs` (proving the fast bitset NFA matches the brute-force matcher for every trace and pattern) or `annotation_order.rs` (proving "latest wins" is invariant under any `.kannot` merge order).
- **Not worth porting:** Anything bound up in `serde`, async runtime, or object-store IO — Rattle is an unmaintained research preview without Cargo, so its role here is a fast, machine-checked specification lab for Kura's tricky pure algorithms.

## Run log

- **2026-12-19 — Step 4 (`ap-WAQN8HOSrWTpIUeTSPzKy3`, mutation check `ap-rlISD71p98N5FvUChHauGI`):** Proved `insert_bytes`, `might_contain_bytes`, `encode_bloom_frame`, `take_filter`, `decode_bloom_frame`, `insert_then_might_contain`, `insert_other_preserves_item`, and `round_trip_no_false_negatives` in 4 `bloom.dev` round trips + 1 full `check` build (58s, 49/59 cache hits, zero axioms, `expected.txt` matched byte-for-byte). Confirmed the proof rejects a deliberate `|` → `^` mutation in `insert_bytes`.
- **2026-12-19 — Step 3 (`ap-eALv6T4GLVb6oyUd8h0ELH`):** Renamed `src/main.rs` to `src/main.rt` (`#![targets("x86_64-linux")]`), moved `decode_bloom_frame` and its callees (`corrupt`, `fnv1a_pass`, `standin_digest`, `frame_checksum`, `take_filter`, `RunBlooms::heap_bytes`) into plain Rattle (`#[total]`), and kept the unproved parts + test harness in `mod harness` (`#![dialect(Rust)]`). Proved `decode_bloom_frame` never panics, never reads out of bounds, never overflows, and always terminates for any `run_id: &str` and any `raw: &[u8]` in **2 compiler round trips** (~1 min each with the cached Volume) and **6 lines** in `proofs/Lib.antt` (just `pub ruleset default_tactic = (auto)` — zero handwritten proofs!). Code changes from `bloom.rs` to satisfy plain Rattle: (1) turned the `&mut`-capturing `take` closure into `fn take_filter` with a 4-line length-conservation `ensures`; (2) replaced `slice.try_into().unwrap()` with explicit 4/8-byte array literals; (3) replaced `format!("bloom frame: {why}")` with `String::from` + `push_str`; (4) masked `run_id.len() & 0xffff_ffff` before `as u32` in `frame_checksum` (plain Rattle rejects unchecked truncating casts); (5) added the non-overflow `requires` to `RunBlooms::heap_bytes`. Full `bazel build //:bloom` + verdict passed (50s, 49/59 cache hits) and output still matched `expected.txt`.
- **2026-12-19 — Step 2 (`ap-ahwF6r2sps5EU4qSsfKucJ`):** Ran `modal_rattle.py::check` on `src/main.rs` **completely unchanged** (after fixing two build-harness snags: removing Rattle's internal `--@rules_rust//rust/toolchain/channel=nightly` flag from `.bazelrc` and passing `--spawn_strategy=local` for gVisor). Every Rust stdlib method we suspected might be missing (`split_at_checked`, `is_multiple_of`, `div_ceil`, `f64::round`, `std::f64::consts::LN_2`, `chunks_exact`, `strip_prefix`, `split_first`, `try_into`, `find_map`, `format!("thread-{i:06}")`) compiled and passed Rattle's memory-safety verdict (`Checking the verdict of //:bloom` took 2s; cold build including Rattle's `std` proofs took 238.7s total and is now cached on the Volume). Running `bazel-bin/bloom` exited 0 and **matched `expected.txt` byte-for-byte**. Zero source edits needed in Step 2.
- **2026-12-19 — Step 1 (`ap-CShiaqek2ZtGIYztD7RBDJ`):** Full 5-stage bootstrap succeeded end-to-end on the first run in **2h 21m** (12:43–15:04 CET; Stage 0 took 12m 25s, Stage 1 finished at 14:23 CET, Stages 2–5 took 41m). Stage 4 and Stage 5 matched byte-for-byte (`sha256: f33002fbf311d44a0c1d4df229dbcbed5bdb06e401a992fb12f615fdc35747e0`). Saved to Modal Volume `rattle-toolchain` at `/3237c1496bb7566637d2bacf51c67d8c984d4e56/rattle` (111,869,920 bytes). Zero gVisor syscall issues during Stages 2–5.
- Earlier attempt (2026-12-18): a bootstrap in a 4-core, 15 GiB cloud container finished Stage 0 in 13.5 minutes, then was killed partway through Stage 1 when the idle container restarted. Lesson: run detached on a machine that does not recycle on idle (`modal run --detach`).
- Bazel's default download host (`releases.bazel.build`) worked directly on Modal (`bazel 9.3.1`). In restricted containers where `bcr.bazel.build` / `releases.bazel.build` are blocked, use `BAZELISK_BASE_URL=https://github.com/bazelbuild/bazel/releases/download` and `--registry=https://raw.githubusercontent.com/bazelbuild/bazel-central-registry/main/`.
- Rattle is pinned at commit `3237c1496bb7566637d2bacf51c67d8c984d4e56`.

# Experiment: Kura's Bloom codec in Rattle

Status (2026-12-19): **Step 3 complete** — `decode_bloom_frame` (and its callees) is proved `#[total]` in plain Rattle (`src/main.rt`) with zero preconditions, in **2 compiler round trips** and **6 lines** of `proofs/Lib.antt` (default tactic only; zero handwritten proof terms), and `bazel-bin/bloom` still matches `expected.txt`. Next step: Step 4 (prove "no false negatives" across `insert_bytes`, `might_contain_bytes`, `encode_bloom_frame`, and `decode_bloom_frame`).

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
| `src/main.rs` | `bloom.rs` lifted into one standalone file, plus a `main` that checks itself. Three changes from Kura's text: the serde glue is removed, `KuraError` is a local enum, and `blake3` is replaced by `standin_digest` (FNV-1a), because Rattle cannot pull crates. |
| `expected.txt` | What `src/main.rs` prints when built with ordinary `rustc` (0 false negatives in 1,000 keys; 0 of 2,594 corrupted or truncated frames accepted). The Rattle build must print the same. |
| `BUILD.bazel`, `MODULE.bazel`, `.bazelrc`, `.bazelversion` | Rattle is driven by Bazel. These declare one binary, `//:bloom`, that depends on Rattle's `std`. |
| `modal_rattle.py` | Builds the Rattle compiler on [Modal](https://modal.com) once, keeps it on a Modal Volume, and builds and runs `//:bloom` with it. |

To reproduce `expected.txt`: `rustc --edition 2024 -O src/main.rs -o /tmp/bloom && /tmp/bloom`.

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
uv run --no-project --with modal modal run -e dev experiments/rattle_bloom/modal_rattle.py::check            # minutes
```

`bootstrap` asks for 16 cores and 64 GiB (with `JOBS=12` pinned for Stage 1 and an 8-hour timeout) and saves the compiler to the Volume `rattle-toolchain`, under the Rattle commit it was built from. A healthy bootstrap can print nothing for an hour. `check` persists Bazel's disk cache on the Volume even on compile failure, prints the program's output, and checks whether it matches `expected.txt`.

Verified on Modal (`zenml-io` / `dev`): `preflight`, `bootstrap`, and `check` all run cleanly under Modal's gVisor (`Linux 4.19.0-gvisor`, AVX2 present). Two gVisor quirks to know:
- `/proc/meminfo` reports the host's RAM (~325 GiB) rather than the container's limit, which would make `bootstrap/steps.sh` launch too many parallel Stage 1 jobs without `JOBS=12`.
- Bazel's `linux-sandbox` fails on `mount /sys: Operation not permitted` under gVisor, so `modal_rattle.py` passes `--spawn_strategy=local` (Modal's gVisor container is already the sandbox).

## Where it stands

- **2026-12-19 — Step 3 (`ap-eALv6T4GLVb6oyUd8h0ELH`):** Renamed `src/main.rs` to `src/main.rt` (`#![targets("x86_64-linux")]`), moved `decode_bloom_frame` and its callees (`corrupt`, `fnv1a_pass`, `standin_digest`, `frame_checksum`, `take_filter`, `RunBlooms::heap_bytes`) into plain Rattle (`#[total]`), and kept the unproved parts + test harness in `mod harness` (`#![dialect(Rust)]`). Proved `decode_bloom_frame` never panics, never reads out of bounds, never overflows, and always terminates for any `run_id: &str` and any `raw: &[u8]` in **2 compiler round trips** (~1 min each with the cached Volume) and **6 lines** in `proofs/Lib.antt` (just `pub ruleset default_tactic = (auto)` — zero handwritten proofs!). Code changes from `bloom.rs` to satisfy plain Rattle: (1) turned the `&mut`-capturing `take` closure into `fn take_filter` with a 4-line length-conservation `ensures`; (2) replaced `slice.try_into().unwrap()` with explicit 4/8-byte array literals; (3) replaced `format!("bloom frame: {why}")` with `String::from` + `push_str`; (4) masked `run_id.len() & 0xffff_ffff` before `as u32` in `frame_checksum` (plain Rattle rejects unchecked truncating casts); (5) added the non-overflow `requires` to `RunBlooms::heap_bytes`. Full `bazel build //:bloom` + verdict passed (50s, 49/59 cache hits) and output still matched `expected.txt`.
- **2026-12-19 — Step 2 (`ap-ahwF6r2sps5EU4qSsfKucJ`):** Ran `modal_rattle.py::check` on `src/main.rs` **completely unchanged** (after fixing two build-harness snags: removing Rattle's internal `--@rules_rust//rust/toolchain/channel=nightly` flag from `.bazelrc` and passing `--spawn_strategy=local` for gVisor). Every Rust stdlib method we suspected might be missing (`split_at_checked`, `is_multiple_of`, `div_ceil`, `f64::round`, `std::f64::consts::LN_2`, `chunks_exact`, `strip_prefix`, `split_first`, `try_into`, `find_map`, `format!("thread-{i:06}")`) compiled and passed Rattle's memory-safety verdict (`Checking the verdict of //:bloom` took 2s; cold build including Rattle's `std` proofs took 238.7s total and is now cached on the Volume). Running `bazel-bin/bloom` exited 0 and **matched `expected.txt` byte-for-byte**. Zero source edits needed in Step 2.
- **2026-12-19 — Step 1 (`ap-CShiaqek2ZtGIYztD7RBDJ`):** Full 5-stage bootstrap succeeded end-to-end on the first run in **2h 21m** (12:43–15:04 CET; Stage 0 took 12m 25s, Stage 1 finished at 14:23 CET, Stages 2–5 took 41m). Stage 4 and Stage 5 matched byte-for-byte (`sha256: f33002fbf311d44a0c1d4df229dbcbed5bdb06e401a992fb12f615fdc35747e0`). Saved to Modal Volume `rattle-toolchain` at `/3237c1496bb7566637d2bacf51c67d8c984d4e56/rattle` (111,869,920 bytes). Zero gVisor syscall issues during Stages 2–5.
- Earlier attempt (2026-12-18): a bootstrap in a 4-core, 15 GiB cloud container finished Stage 0 in 13.5 minutes, then was killed partway through Stage 1 when the idle container restarted. Lesson: run detached on a machine that does not recycle on idle (`modal run --detach`).
- Bazel's default download host (`releases.bazel.build`) worked directly on Modal (`bazel 9.3.1`). In restricted containers where `bcr.bazel.build` / `releases.bazel.build` are blocked, use `BAZELISK_BASE_URL=https://github.com/bazelbuild/bazel/releases/download` and `--registry=https://raw.githubusercontent.com/bazelbuild/bazel-central-registry/main/`.
- Rattle is pinned at commit `3237c1496bb7566637d2bacf51c67d8c984d4e56`.

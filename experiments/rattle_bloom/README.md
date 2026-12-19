# Experiment: Kura's Bloom codec in Rattle

Status (2026-12-19): set up, **not yet run**. No Rattle compiler has been built yet: the one bootstrap attempt was cut off (see "Where it stands"). Next step: run `modal_rattle.py::bootstrap`.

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
uv run --no-project --with modal modal run experiments/rattle_bloom/modal_rattle.py::bootstrap   # hours; once
uv run --no-project --with modal modal run experiments/rattle_bloom/modal_rattle.py::check       # minutes
```

`bootstrap` asks for 16 cores and 48 GiB with a 20-hour limit and saves the compiler to the Volume `rattle-toolchain`, under the Rattle commit it was built from. A healthy bootstrap can print nothing for an hour. `check` prints the program's output and whether it matches `expected.txt`.

Not yet verified: the script loads against `modal` 1.7.1, but it has not been run. Modal runs containers inside gVisor, which re-implements Linux system calls, and Rattle's binaries call the kernel directly, so the bootstrap or Bazel's sandbox may hit something unsupported there.

## Where it stands

- A bootstrap was started on 2026-12-18 in a 4-core, 15 GiB cloud container, well under the documented size. Stage 0 (building AnTT with Cargo) finished in 13.5 minutes. Partway through stage 1 the container was restarted because the session went idle, which killed the build. It did not fail and did not run out of memory, so this run says nothing about how much memory the later stages need. No compiler was produced.
- Lesson: do not run the bootstrap anywhere that recycles the machine when nobody is typing. It needs many uninterrupted hours and can be silent for one of them. `modal_rattle.py` exists for this.
- Bazel's default download hosts (`bcr.bazel.build`, `releases.bazel.build`) were blocked there. The GitHub copies work: `BAZELISK_BASE_URL=https://github.com/bazelbuild/bazel/releases/download` and `--registry=https://raw.githubusercontent.com/bazelbuild/bazel-central-registry/main/`.
- Rattle was pinned at commit `3237c1496bb7566637d2bacf51c67d8c984d4e56`.

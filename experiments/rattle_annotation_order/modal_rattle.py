# /// script
# requires-python = ">=3.12"
# dependencies = ["modal"]
# ///
"""Build and verify `experiments/rattle_annotation_order` on Modal using the cached Rattle compiler.

    uv run --no-project --with modal modal run -e dev experiments/rattle_annotation_order/modal_rattle.py::dev [--only PREFIX]
    uv run --no-project --with modal modal run -e dev experiments/rattle_annotation_order/modal_rattle.py::check

Reuses the `rattle-toolchain` Modal Volume (compiler binary + Bazel stdlib proof cache) created by
`experiments/rattle_bloom/modal_rattle.py::bootstrap`.
"""

import pathlib
import shutil
import subprocess

import modal

RATTLE_COMMIT = "3237c1496bb7566637d2bacf51c67d8c984d4e56"
RUST_TOOLCHAIN = "nightly-2026-08-15"
REPO = "/opt/rattle"
COMPILER = pathlib.Path(REPO, "rattle/build/rattle")
VOLUME_DIR = pathlib.Path("/toolchain")
SAVED = VOLUME_DIR / RATTLE_COMMIT / "rattle"
EXPERIMENT = "/experiment"
HERE = pathlib.Path(__file__).parent

# Exact same base image definition as rattle_bloom/modal_rattle.py so Modal reuses the cached layers.
toolchain_image = (
    modal.Image.debian_slim(python_version="3.12")
    .apt_install("git", "curl", "ca-certificates", "build-essential", "binutils", "xz-utils", "file", "gawk")
    .run_commands(
        f"curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain {RUST_TOOLCHAIN}"
        " --target x86_64-unknown-linux-musl --component clippy --component rustfmt",
        "curl -sSfL -o /usr/local/bin/bazel"
        " https://github.com/bazelbuild/bazelisk/releases/latest/download/bazelisk-linux-amd64"
        " && chmod +x /usr/local/bin/bazel",
        f"git init -q {REPO} && cd {REPO} && git remote add origin https://github.com/anthropics/rattle"
        f" && git fetch -q --depth 1 origin {RATTLE_COMMIT} && git checkout -q FETCH_HEAD",
    )
    .env({"PATH": "/root/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"})
)
experiment_image = toolchain_image.add_local_dir(
    HERE, EXPERIMENT, ignore=["bazel-*", "*.py", "*.md", "user.bazelrc", "MODULE.bazel.lock"]
)

app = modal.App("kura-rattle-annotation-order")
volume = modal.Volume.from_name("rattle-toolchain", create_if_missing=False)


def run(cmd: str, cwd: str) -> None:
    print(f"$ {cmd}", flush=True)
    subprocess.run(["bash", "-c", cmd], cwd=cwd, check=True)


def require_avx2() -> None:
    flags = pathlib.Path("/proc/cpuinfo").read_text()
    if " avx2" not in flags:
        raise RuntimeError("this machine has no AVX2, which Rattle needs; run again to get another host")


def install_compiler() -> pathlib.Path:
    if not SAVED.exists():
        raise RuntimeError("no compiler on Volume `rattle-toolchain`; run experiments/rattle_bloom/modal_rattle.py::bootstrap first")
    require_avx2()
    COMPILER.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(SAVED, COMPILER)
    cache = VOLUME_DIR / RATTLE_COMMIT / "bazel-cache"
    cache.mkdir(parents=True, exist_ok=True)
    return cache


@app.function(image=experiment_image, volumes={str(VOLUME_DIR): volume}, cpu=4, memory=16384, timeout=1800)
def dev_check(target: str = "//:annotation_order.dev", only: str = "") -> str:
    cache = install_compiler()
    extra = f" -- --only {only}" if only else ""
    cmd = f"bazel run --spawn_strategy=local --disk_cache={cache} {target}{extra}"
    print(f"$ {cmd}", flush=True)
    try:
        done = subprocess.run(["bash", "-c", cmd], cwd=EXPERIMENT, capture_output=True, text=True)
    finally:
        volume.commit()
    return f"exit code {done.returncode}\n{done.stdout}{done.stderr}"


@app.function(image=experiment_image, volumes={str(VOLUME_DIR): volume}, cpu=8, memory=32768, timeout=3600)
def build_and_run(target: str = "//:annotation_order") -> str:
    cache = install_compiler()
    bazel_flags = f"--spawn_strategy=local --disk_cache={cache}"
    try:
        run(f"bazel build {bazel_flags} {target}", cwd=EXPERIMENT)
    finally:
        volume.commit()
    done = subprocess.run(
        ["bash", "-c", f"bazel run {bazel_flags} {target}"], cwd=EXPERIMENT, capture_output=True, text=True
    )
    expected = pathlib.Path(EXPERIMENT, "expected.txt").read_text()
    verdict = "MATCHES expected.txt" if done.stdout == expected else "DIFFERS from expected.txt"
    tail = f"\n--- stderr ---\n{done.stderr[-2000:]}" if done.returncode != 0 and done.stderr else ""
    return f"exit code {done.returncode}, output {verdict}:\n{done.stdout}{tail}"


@app.local_entrypoint()
def dev(target: str = "//:annotation_order.dev", only: str = "") -> None:
    print(dev_check.remote(target, only))


@app.local_entrypoint()
def check(target: str = "//:annotation_order") -> None:
    print(build_and_run.remote(target))

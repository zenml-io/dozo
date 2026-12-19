# /// script
# requires-python = ">=3.12"
# dependencies = ["modal"]
# ///
"""Build the Rattle compiler on Modal once, keep it on a Volume, then build this folder with it.

    uv run --no-project --with modal modal run -e dev experiments/rattle_bloom/modal_rattle.py::preflight
    uv run --no-project --with modal modal run --detach -e dev experiments/rattle_bloom/modal_rattle.py::bootstrap
    uv run --no-project --with modal modal run -e dev experiments/rattle_bloom/modal_rattle.py::dev [--only PREFIX]
    uv run --no-project --with modal modal run -e dev experiments/rattle_bloom/modal_rattle.py::check

Rattle only runs on x86-64 Linux with AVX2 and has no prebuilt compiler, so `bootstrap` runs
Rattle's own `./bootstrap.sh` and copies the resulting `build/rattle` to the Volume `rattle-toolchain`.
`check` copies it back, builds `//:bloom` (src/main.rs) with Bazel, runs it, and compares its
output with expected.txt (what the same file prints when built with rustc).
"""

import pathlib
import shutil
import subprocess

import modal

RATTLE_COMMIT = "3237c1496bb7566637d2bacf51c67d8c984d4e56"
RUST_TOOLCHAIN = "nightly-2026-08-15"  # what rattle/antt/rust-toolchain.toml names at that commit
REPO = "/opt/rattle"
COMPILER = pathlib.Path(REPO, "rattle/build/rattle")
VOLUME_DIR = pathlib.Path("/toolchain")
SAVED = VOLUME_DIR / RATTLE_COMMIT / "rattle"
EXPERIMENT = "/experiment"
HERE = pathlib.Path(__file__).parent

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
# Only the files Bazel needs, so editing this script or the README does not rebuild the image layer.
experiment_image = toolchain_image.add_local_dir(
    HERE, EXPERIMENT, ignore=["bazel-*", "*.py", "*.md", "user.bazelrc", "MODULE.bazel.lock"]
)

app = modal.App("kura-rattle-bloom")
volume = modal.Volume.from_name("rattle-toolchain", create_if_missing=True)


def run(cmd: str, cwd: str) -> None:
    """Run a shell command, streaming its output; raise if it fails."""
    print(f"$ {cmd}", flush=True)
    subprocess.run(["bash", "-c", cmd], cwd=cwd, check=True)


def require_avx2() -> None:
    flags = pathlib.Path("/proc/cpuinfo").read_text()
    if " avx2" not in flags:
        raise RuntimeError("this machine has no AVX2, which Rattle needs; run again to get another host")


# Fast, cheap (~1-2 min) environment check before committing to the 4-6h bootstrap.
@app.function(image=toolchain_image, volumes={str(VOLUME_DIR): volume}, cpu=2, memory=4096, timeout=600)
def run_preflight() -> str:
    require_avx2()
    run(
        "uname -a; nproc; grep -E '^(MemTotal|MemAvailable):' /proc/meminfo; "
        "rustc --version; rustup target list --installed; gawk --version | head -n 1; "
        "basenc --version | head -n 1; bazel --version",
        cwd=f"{REPO}/rattle",
    )
    run("bash bootstrap/mounts/generate.sh", cwd=f"{REPO}/rattle")
    existing = sorted(str(p.relative_to(VOLUME_DIR)) for p in VOLUME_DIR.rglob("*") if p.is_file())
    return f"preflight OK; volume files: {existing}"


# Rattle's README asks for 12 cores and 32 GiB for 4 to 6 hours. A healthy run can print nothing for an hour.
# Under gVisor, /proc/meminfo reports the host's RAM (~325 GiB) instead of the container limit, so
# bootstrap/steps.sh would otherwise set JOBS=nproc and risk OOMing Stage 1 (~4.3 GiB/job). Pin JOBS=12
# inside 64 GiB (leaving ~16 GiB headroom) and cap runtime at 8 hours so a hang cannot burn 20 hours.
@app.function(image=toolchain_image, volumes={str(VOLUME_DIR): volume}, cpu=16, memory=65536, timeout=8 * 3600)
def build_compiler(force: bool = False) -> str:
    if SAVED.exists() and not force:
        return f"already built: {SAVED} (pass --force to rebuild)"
    require_avx2()
    stage1 = pathlib.Path(REPO, "rattle/build/stage1/bootstrap")
    saved_stage1 = VOLUME_DIR / RATTLE_COMMIT / "stage1-bootstrap"
    try:
        run("nproc; grep -E '^(MemTotal|MemAvailable):' /proc/meminfo; JOBS=12 ./bootstrap.sh", cwd=f"{REPO}/rattle")
    except Exception:
        # Preserve Stage 1's compiler if Stages 2-5 fail so we can inspect or reuse it.
        if stage1.is_file() and not stage1.is_symlink():
            saved_stage1.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(stage1, saved_stage1)
            volume.commit()
        raise
    SAVED.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(COMPILER, SAVED)
    volume.commit()
    return f"saved {SAVED} ({SAVED.stat().st_size} bytes)"


@app.function(image=experiment_image, volumes={str(VOLUME_DIR): volume}, cpu=8, memory=32768, timeout=3600)
def build_and_run(target: str = "//:bloom") -> str:
    if not SAVED.exists():
        raise RuntimeError("no compiler on the Volume yet; run the `bootstrap` entrypoint first")
    require_avx2()
    COMPILER.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(SAVED, COMPILER)
    # Keeps Bazel's results (the standard library's proofs take minutes) between runs, even if //:bloom fails.
    # Modal's gVisor forbids `mount /sys` inside Bazel's linux-sandbox, so use local spawn strategy.
    cache = VOLUME_DIR / RATTLE_COMMIT / "bazel-cache"
    cache.mkdir(parents=True, exist_ok=True)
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


@app.function(image=experiment_image, volumes={str(VOLUME_DIR): volume}, cpu=4, memory=16384, timeout=1800)
def dev_check(target: str = "//:bloom.dev", only: str = "") -> str:
    if not SAVED.exists():
        raise RuntimeError("no compiler on the Volume yet; run the `bootstrap` entrypoint first")
    require_avx2()
    COMPILER.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(SAVED, COMPILER)
    cache = VOLUME_DIR / RATTLE_COMMIT / "bazel-cache"
    cache.mkdir(parents=True, exist_ok=True)
    extra = f" -- --only {only}" if only else ""
    cmd = f"bazel run --spawn_strategy=local --disk_cache={cache} {target}{extra}"
    print(f"$ {cmd}", flush=True)
    try:
        done = subprocess.run(["bash", "-c", cmd], cwd=EXPERIMENT, capture_output=True, text=True)
    finally:
        volume.commit()
    return f"exit code {done.returncode}\n{done.stdout}{done.stderr}"


@app.local_entrypoint()
def preflight() -> None:
    print(run_preflight.remote())


@app.local_entrypoint()
def bootstrap(force: bool = False) -> None:
    print(build_compiler.remote(force))


@app.local_entrypoint()
def dev(target: str = "//:bloom.dev", only: str = "") -> None:
    print(dev_check.remote(target, only))


@app.local_entrypoint()
def check(target: str = "//:bloom") -> None:
    print(build_and_run.remote(target))

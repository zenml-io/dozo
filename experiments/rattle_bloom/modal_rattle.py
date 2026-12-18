# /// script
# requires-python = ">=3.12"
# dependencies = ["modal"]
# ///
"""Build the Rattle compiler on Modal once, keep it on a Volume, then build this folder with it.

    uv run --no-project --with modal modal run experiments/rattle_bloom/modal_rattle.py::bootstrap   # hours; once
    uv run --no-project --with modal modal run experiments/rattle_bloom/modal_rattle.py::check       # minutes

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
    .apt_install("git", "curl", "ca-certificates", "build-essential", "binutils", "xz-utils", "file")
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


# Rattle's README asks for 12 cores and 32 GiB for 4 to 6 hours. A healthy run can print nothing for an hour.
@app.function(image=toolchain_image, volumes={str(VOLUME_DIR): volume}, cpu=16, memory=49152, timeout=20 * 3600)
def build_compiler(force: bool = False) -> str:
    if SAVED.exists() and not force:
        return f"already built: {SAVED} (pass --force to rebuild)"
    require_avx2()
    run("nproc; free -g; ./bootstrap.sh", cwd=f"{REPO}/rattle")
    SAVED.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(COMPILER, SAVED)
    volume.commit()
    return f"saved {SAVED} ({SAVED.stat().st_size} bytes)"


@app.function(image=experiment_image, volumes={str(VOLUME_DIR): volume}, cpu=8, memory=32768, timeout=3 * 3600)
def build_and_run(target: str = "//:bloom") -> str:
    if not SAVED.exists():
        raise RuntimeError("no compiler on the Volume yet; run the `bootstrap` entrypoint first")
    require_avx2()
    COMPILER.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(SAVED, COMPILER)
    # Keeps Bazel's results (the standard library's proofs take minutes) between runs.
    cache = VOLUME_DIR / RATTLE_COMMIT / "bazel-cache"
    run(f"bazel build --disk_cache={cache} {target}", cwd=EXPERIMENT)
    volume.commit()
    done = subprocess.run(
        ["bash", "-c", f"bazel run --disk_cache={cache} {target} 2>/dev/null"], cwd=EXPERIMENT, capture_output=True, text=True
    )
    expected = pathlib.Path(EXPERIMENT, "expected.txt").read_text()
    verdict = "MATCHES expected.txt" if done.stdout == expected else "DIFFERS from expected.txt"
    return f"exit code {done.returncode}, output {verdict}:\n{done.stdout}{done.stderr[-2000:]}"


@app.local_entrypoint()
def bootstrap(force: bool = False) -> None:
    print(build_compiler.remote(force))


@app.local_entrypoint()
def check(target: str = "//:bloom") -> None:
    print(build_and_run.remote(target))

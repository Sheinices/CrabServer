"""Stage the MIPS-only atomics changes without altering the checkout or Cargo cache."""

import os
from pathlib import Path
import shutil
import subprocess

import stage


HERE = Path(__file__).resolve().parent
REGISTRY_CRATES = (
    ("fuser", "0.20.0"),
    ("librqbit-core", "9.1.0"),
    ("streamforge-librqbit-utp", "0.7.0"),
)


def prepare(directory, target):
    subprocess.run(
        ["cargo", "fetch", "--locked", "--target", target],
        cwd=stage.ROOT,
        check=True,
    )
    dependencies = stage.crates(target, default_features=False)
    for name in ("Cargo.toml", "Cargo.lock"):
        shutil.copy(stage.ROOT / name, directory / name)
    for name in ("src", "vendor", "web"):
        shutil.copytree(stage.ROOT / name, directory / name)

    for name, version in REGISTRY_CRATES:
        manifest = dependencies[name, version]["manifest_path"]
        shutil.copytree(Path(manifest).parent, directory / "vendor" / name)

    # Keep git apply outside the parent Git worktree, even below target/.
    subprocess.run(
        ["git", "apply", "--whitespace=error", HERE / "mips.patch"],
        env={**os.environ, "GIT_CEILING_DIRECTORIES": str(directory.parent)},
        cwd=directory,
        check=True,
    )


def configure(env, arch, target):
    archiver = shutil.which("llvm-ar")
    if not archiver:
        raise RuntimeError("The MIPS build requires llvm-ar on PATH")

    target_key = target.replace("-", "_")
    compiler = str(HERE / "mips-cc")
    env["CRAB_MIPS_ARCH"] = arch
    env[f"CC_{target_key}"] = compiler
    env[f"AR_{target_key}"] = archiver
    env[f"CARGO_TARGET_{target_key.upper()}_LINKER"] = compiler

    # build-std compiles the toolchain's sources, possibly outside the home directory.
    sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
    encoded = env.get("CARGO_ENCODED_RUSTFLAGS")
    flags = encoded.split("\x1f") if encoded else env.get("RUSTFLAGS", "").split()
    flags.extend([
        f"--remap-path-prefix={sysroot}=/rust",
        "-Ctarget-feature=+crt-static",
        "-Clink-self-contained=no",
        "-Clink-arg=-static",
    ])
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)

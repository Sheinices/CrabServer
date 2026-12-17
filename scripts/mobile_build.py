"""Shared release tasks for the in-process mobile libraries."""

import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
from zipfile import ZIP_DEFLATED, ZipFile

import stage


ROOT = stage.ROOT
DIST = ROOT / "dist"
MOBILE = ROOT / "mobile"
OUTPUT = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target/mobile")).absolute()
MANIFEST = "mobile/Cargo.toml"


def run(*args, **kwargs):
    return subprocess.run(args, cwd=ROOT, check=True, **kwargs)


def output(*args):
    return run(*args, text=True, capture_output=True).stdout.strip()


def build(target, kind, env, features=None):
    command = [
        sys.executable, "scripts/build_release.py", "rustc", "--manifest-path", MANIFEST,
        "--lib", "--release", "--locked", "--target", target, "--crate-type", kind,
    ]
    if features:
        command.extend(["--features", features])
    run(*command, env={**env, "CARGO_TARGET_DIR": str(OUTPUT)})
    return OUTPUT / target / "release"


def documents(tree, target, features=None):
    stage.stage_documents(tree)
    stage.write_notices(target, tree, manifest=MANIFEST, features=features)
    patch = Path("vendor/librqbit-dualstack-sockets/PATCH.md")
    (tree / patch).parent.mkdir(exist_ok=True, parents=True)
    shutil.copyfile(ROOT / patch, tree / patch)


def archive(root, destination):
    with ZipFile(destination, "w", compression=ZIP_DEFLATED) as out:
        for path in sorted(root.rglob("*")):
            if path.is_file():
                out.write(path, path.relative_to(root))


def publish(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    checksum = path.with_name(path.name + ".sha256")
    checksum.write_text(f"{digest.hexdigest()}  {path.name}\n", encoding="utf-8")
    path.replace(DIST / path.name)
    checksum.replace(DIST / checksum.name)
    print(digest.hexdigest(), path.name)

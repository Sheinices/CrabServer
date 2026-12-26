#!/usr/bin/env python3
"""Stage a release binary, its manuals and the license texts from the locked crates."""

import json
from pathlib import Path
import shutil
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[1]
VENDOR = ROOT / "vendor"
DHT = VENDOR / "librqbit-dht"
ENGINE = VENDOR / "streamforge-librqbit"


def crates(target, manifest="Cargo.toml", features=None, *, default_features=True):
    command = [
        "cargo",
        "metadata",
        "--manifest-path",
        manifest,
        "--locked",
        "--offline",
        "--format-version",
        "1",
        "--filter-platform",
        target,
    ]
    if not default_features:
        command.append("--no-default-features")
    if features:
        command.extend(["--features", features])
    metadata = json.loads(subprocess.check_output(command, cwd=ROOT))
    dependencies = {}
    for package in metadata["packages"]:
        if package["id"] != metadata["resolve"]["root"]:
            dependencies[(package["name"], package["version"])] = package
    return dependencies


def license_files(package, asn1, str0m):
    root = Path(package["manifest_path"]).parent
    files = [
        path
        for path in root.iterdir()
        if path.is_file()
        and path.name.lower().startswith(("license", "licence", "notice", "copyright", "copying"))
    ]
    name = package["name"]
    if (root / "LICENSES").is_dir():
        files.extend(path for path in (root / "LICENSES").glob("*.txt") if path.is_file())
    if name == "aws-lc-sys":
        files.append(root / "aws-lc" / "LICENSE")
    if files:
        return sorted(files)

    # These subcrates omit the license files from their parent repositories.
    if name.startswith("librqbit-") and package["license"] == "Apache-2.0":
        return [DHT / "LICENSE-APACHE", DHT / "NOTICE"]
    if name in ("is", "str0m-proto", "str0m-aws-lc-rs") and str0m:
        return [str0m / "LICENSE-MIT.txt"]
    if name == "asn1-rs-impl":
        return [asn1 / "LICENSE-APACHE", asn1 / "LICENSE-MIT"]
    if name == "jni-macros":
        name = "jni"
    extra = VENDOR / "notices" / f"{name}-{package['version']}.txt"
    if not extra.is_file():
        raise ValueError(f"Missing license text for {name} {package['version']}")
    return [extra]


def write_notices(
    target,
    directory,
    worker_target=None,
    *,
    manifest="Cargo.toml",
    features=None,
    default_features=True,
):
    dependencies = crates(target, manifest, features, default_features=default_features)
    if worker_target:
        dependencies.update(crates(worker_target, "gst/Cargo.toml"))
    asn1 = next(
        Path(package["manifest_path"]).parent
        for (name, _), package in dependencies.items()
        if name == "asn1-rs"
    )
    str0m = next(
        (Path(package["manifest_path"]).parent
         for (name, _), package in dependencies.items()
         if name == "str0m"),
        None,
    )
    texts = {}
    parents = {name: package for (name, _), package in dependencies.items()}
    with (directory / "THIRD_PARTY.txt").open("w", encoding="utf-8") as out:
        print(f"CrabServer — Cargo dependencies for {target}, including build tools", file=out)
        if worker_target:
            print(f"Includes crabserver-gst for {worker_target}. GStreamer is supplied by the system.", file=out)
        print("Numbers in brackets refer to the full notices below.\n", file=out)
        for key, package in sorted(dependencies.items()):
            refs = []
            # The Android metadata crate points to the companion JVM library
            # distributed by the same rustls-platform-verifier repository.
            parent = {
                "rustls-platform-verifier-android": "rustls-platform-verifier",
                "jni-sys-macros": "jni-sys",
            }.get(package["name"])
            origin = parents.get(parent, package)
            for path in license_files(origin, asn1, str0m):
                content = path.read_text(encoding="utf-8").strip()
                number = texts.setdefault(content, len(texts) + 1)
                if number not in refs:
                    refs.append(number)
            numbers = ", ".join(str(number) for number in refs)
            name, version = key
            print(f"{name} {version} — {package['license']} [{numbers}]", file=out)
            if package.get("repository"):
                print(f"  {package['repository']}", file=out)
        for content, number in texts.items():
            print(f"\n{'=' * 72}\n[{number}]\n\n{content}", file=out)


def stage_markdown(directory):
    docs = directory / "docs"
    charts = docs / "benchmarks"
    charts.mkdir(parents=True, exist_ok=True)
    for name in ("README.md", "LICENSE", "web/favicon.png"):
        dest = directory / name
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / name, dest)
    for source in (ROOT / "docs").glob("*.md"):
        shutil.copyfile(source, docs / source.name)
    for source in (ROOT / "docs" / "benchmarks").glob("*.svg"):
        shutil.copyfile(source, charts / source.name)


def stage_documents(directory, *, guides=True):
    if guides:
        stage_markdown(directory)
    else:
        directory.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / "LICENSE", directory / "LICENSE")
    for name in ("NOTICE", "LICENSE-APACHE"):
        shutil.copyfile(DHT / name, directory / name)
    for source in (
        DHT / "PATCH.md",
        VENDOR / "librqbit-lsd" / "PATCH.md",
        VENDOR / "librqbit-tracker-comms" / "PATCH.md",
        VENDOR / "hls.js" / "LICENSE",
        VENDOR / "hls.js" / "README.md",
        VENDOR / "swagger-ui" / "LICENSE",
        VENDOR / "swagger-ui" / "NOTICE",
        VENDOR / "swagger-ui" / "README.md",
        VENDOR / "swagger-ui" / "swagger-ui-bundle.js.LICENSE.txt",
        ENGINE / "PATCH.md",
        ENGINE / "STREAMFORGE-MODIFICATIONS.md",
        ENGINE / "STREAMFORGE-PROVENANCE.json",
        ENGINE / "LICENSE",
    ):
        dest = directory / "vendor" / source.relative_to(VENDOR)
        dest.parent.mkdir(exist_ok=True, parents=True)
        shutil.copyfile(source, dest)


def stage(binary, target, directory, worker=None, worker_target=None):
    stage_documents(directory)
    write_notices(target, directory, worker_target)
    executable = directory / "CrabServer"
    shutil.copyfile(binary, executable)
    executable.chmod(0o755)
    if worker:
        companion = directory / "crabserver-gst"
        shutil.copyfile(worker, companion)
        companion.chmod(0o755)


if __name__ == "__main__":
    if len(sys.argv) not in (4, 6):
        sys.exit("Usage: stage.py BINARY TARGET OUTPUT_DIRECTORY [GST_WORKER GST_TARGET]")
    stage(Path(sys.argv[1]), sys.argv[2], Path(sys.argv[3]), *sys.argv[4:])

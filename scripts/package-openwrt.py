#!/usr/bin/env python3
"""Build standalone musl servers and a BusyBox/procd installer for OpenWrt."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile

import stage
from mobile_build import DIST, ROOT, publish
from openwrt import mips


FILES = ROOT / "scripts/openwrt"
DEFAULT_ARCHES = ("arm64", "arm7", "amd64")
TARGETS = {
    # Rust target, ELF class, e_machine
    "arm64": ("aarch64-unknown-linux-musl", 2, 183),
    "arm7": ("armv7-unknown-linux-musleabihf", 1, 40),
    "amd64": ("x86_64-unknown-linux-musl", 2, 62),
    "mips": ("mips-unknown-linux-musl", 1, 8),
    "mipsel": ("mipsel-unknown-linux-musl", 1, 8),
}


def build(architectures, target_dir, source, *, lite=False):
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(target_dir)
    env["CARGO_PROFILE_RELEASE_OPT_LEVEL"] = "s"
    env["CARGO_PROFILE_RELEASE_CODEGEN_UNITS"] = "1"

    command = [sys.executable, ROOT / "scripts/build_release.py"]
    if source == ROOT:
        command.append("zigbuild")
        host_lib = subprocess.check_output(["rustc", "--print", "target-libdir"], text=True).strip()
        lld = Path(host_lib).parent / "bin/rust-lld"
        if lld.is_file():
            for arch in ("arm64", "arm7"):
                key = TARGETS[arch][0].upper().replace("-", "_")
                env.setdefault(f"CARGO_TARGET_{key}_LINKER", str(lld))
    else:
        (arch,) = architectures
        target = TARGETS[arch][0]
        mips.configure(env, arch, target)
        mips.prepare(source, target)
        command.extend(["build", "-Z", "build-std=std,panic_unwind"])

    command.extend(["--locked", "--release", "--no-default-features", "--bin", "crabserver"])
    if lite:
        command.extend(["--features", "router-lite"])
    for arch in architectures:
        command.extend(["--target", TARGETS[arch][0]])
    subprocess.run(command, cwd=source, env=env, check=True)


def verify(binary, arch, readelf):
    _, elf_class, machine = TARGETS[arch]
    endian = "big" if arch == "mips" else "little"
    encoding = 2 if endian == "big" else 1
    with binary.open("rb") as source:
        header = source.read(64)
    if (
        len(header) != 64
        or header[:6] != b"\x7fELF" + bytes([elf_class, encoding])
        or int.from_bytes(header[18:20], endian) != machine
    ):
        raise RuntimeError(f"Unexpected ELF architecture: {binary}")
    if machine == 40 and not int.from_bytes(header[36:40], endian) & 0x400:
        raise RuntimeError(f"Expected ARM hard-float ABI: {binary}")
    info = subprocess.check_output([readelf, "-W", "-l", "-d", binary], text=True)
    if "INTERP" in info or "NEEDED" in info or "LOAD" not in info:
        raise RuntimeError(f"Expected a static ELF executable: {binary}")
    if machine == 8:
        abi = subprocess.check_output([readelf, "-A", binary], text=True).lower()
        if "mips32r2" not in abi or "soft float" not in abi:
            raise RuntimeError(f"Expected MIPS32r2 soft-float ABI: {binary}")


def portable(entry):
    entry.uid = entry.gid = 0
    entry.uname = entry.gname = "root"
    entry.mtime = int(entry.mtime)
    entry.mode = 0o755 if entry.isdir() or entry.mode & 0o111 else 0o644
    return entry


def package(arch, target_dir, readelf, source=ROOT, *, lite=False):
    triple = TARGETS[arch][0]
    binary = target_dir / triple / "release/crabserver"
    verify(binary, arch, readelf)
    with tempfile.TemporaryDirectory(dir=DIST) as temp:
        work = Path(temp)
        tree = work / "files"
        stage.stage_documents(tree, guides=not lite)
        stage.write_notices(
            triple,
            tree,
            manifest=source / "Cargo.toml",
            features="router-lite" if lite else None,
            default_features=False,
        )
        shutil.copy(binary, tree / "CrabServer")
        for name in ("crabserver.init", "setup.sh", "install.sh", "update.sh", "COPYRIGHT-musl"):
            shutil.copy(FILES / name, tree / name)
        (tree / "luci").mkdir()
        for name in ("acl.json", "crabserver.js", "install.sh", "menu.json"):
            shutil.copy(FILES / "luci" / name, tree / "luci" / name)
        if lite:
            shutil.copy(FILES / "LITE.md", tree / "README.md")
        else:
            shutil.copy(FILES / "OPENWRT.md", tree / "OPENWRT.md")
            shutil.copy(FILES / "LITE.md", tree / "LITE.md")
        sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
        rust_notice = Path(sysroot) / "share/doc/rust/COPYRIGHT-library.html"
        if rust_notice.is_file():
            shutil.copy(rust_notice, tree / "COPYRIGHT-rust.html")
        if source != ROOT:
            shutil.copy(FILES / "mips.patch", tree / "vendor/mips.patch")
        name = "CrabServer-Lite" if lite else "CrabServer"
        archive = work / f"{name}-openwrt-{arch}.tar.gz"
        with tarfile.open(archive, "w:gz", format=tarfile.GNU_FORMAT) as output:
            output.add(tree, arcname=".", filter=portable)
        publish(archive)


def publish_installers():
    with tempfile.TemporaryDirectory(dir=DIST) as temp:
        for source, suffix in (("install.sh", "sh"), ("install-from-mac.sh", "command")):
            installer = Path(temp) / f"CrabServer-install-openwrt.{suffix}"
            shutil.copy(FILES / source, installer)
            publish(installer)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--arch", choices=TARGETS, help="Build one arch (default: arm64, arm7, amd64)")
    parser.add_argument("--lite", action="store_true", help="Build the 8 MiB router profile")
    options = parser.parse_args()
    architectures = [options.arch] if options.arch else DEFAULT_ARCHES
    readelf = shutil.which("llvm-readelf") or shutil.which("readelf")
    if not readelf:
        parser.error("Install llvm-readelf or readelf to verify the binaries")
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target/openwrt")).absolute()
    target_dir.mkdir(exist_ok=True, parents=True)
    DIST.mkdir(exist_ok=True)

    if options.arch in ("mips", "mipsel"):
        with tempfile.TemporaryDirectory(dir=target_dir) as temp:
            source = Path(temp)
            build(architectures, target_dir, source, lite=options.lite)
            package(options.arch, target_dir, readelf, source, lite=options.lite)
    else:
        build(architectures, target_dir, ROOT, lite=options.lite)
        for arch in architectures:
            package(arch, target_dir, readelf, lite=options.lite)
    publish_installers()


if __name__ == "__main__":
    main()

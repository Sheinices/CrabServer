#!/usr/bin/env python3
"""Package Windows x64, optionally linking a worker to a MinGW GST runtime."""

import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from zipfile import ZIP_DEFLATED, ZipFile

import stage


ROOT = Path(__file__).resolve().parents[1]
DIST = ROOT / "dist"
TARGET = "x86_64-pc-windows-gnullvm"
LIBRARIES = {
    "GLIB_2_0": "glib-2.0",
    "GOBJECT_2_0": "gobject-2.0",
    "GIO_2_0": "gio-2.0",
    "GSTREAMER_1_0": "gstreamer-1.0",
    "GSTREAMER_BASE_1_0": "gstbase-1.0",
    "GSTREAMER_APP_1_0": "gstapp-1.0",
}


def run(*args, **kwargs):
    return subprocess.run(args, cwd=ROOT, check=True, **kwargs)


def configure(toolchain):
    if toolchain:
        tools = toolchain.resolve() / "bin"
        os.environ["PATH"] = str(tools) + os.pathsep + os.environ["PATH"]
        prefix = str(tools / "x86_64-w64-mingw32-")
        os.environ["CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER"] = prefix + "clang"
        os.environ["CC_x86_64_pc_windows_gnullvm"] = prefix + "clang"
        os.environ["CXX_x86_64_pc_windows_gnullvm"] = prefix + "clang++"
        os.environ["AR_x86_64_pc_windows_gnullvm"] = prefix + "ar"
    # Link the LLVM unwinder into the executable so users need no MinGW install.
    flags = os.environ.get("RUSTFLAGS", "").split()
    if "-Clink-arg=-static" not in flags:
        flags.append("-Clink-arg=-static")
    os.environ["RUSTFLAGS"] = " ".join(flags)


def worker_imports(runtime, directory):
    # Only import tables are needed. Never copy a vendor DLL into the archive.
    directory.mkdir(parents=True, exist_ok=True)
    for package, lib in LIBRARIES.items():
        dll = runtime / f"lib{lib}-0.dll"
        result = run("llvm-readobj", "--coff-exports", dll, text=True, capture_output=True)
        names = [
            line.split(":", 1)[1].strip()
            for line in result.stdout.splitlines()
            if line.strip().startswith("Name:")
        ]
        if not names or "Format: COFF-x86-64" not in result.stdout:
            sys.exit(f"Expected a GStreamer x64 DLL with exports at {dll}")
        definition = directory / f"{lib}.def"
        definition.write_text(
            f"LIBRARY {dll.name}\nEXPORTS\n" + "\n".join(names) + "\n", encoding="utf-8"
        )
        run(
            "llvm-dlltool", "-m", "i386:x86-64", "-d", definition,
            "-l", directory / f"lib{lib}.dll.a",
        )
        prefix = f"SYSTEM_DEPS_{package}_"
        os.environ[prefix + "NO_PKG_CONFIG"] = "1"
        os.environ[prefix + "SEARCH_NATIVE"] = str(directory)
        os.environ[prefix + "LIB"] = lib


def verify(binary):
    result = run("llvm-readobj", "--coff-imports", binary, text=True, capture_output=True)
    if "Format: COFF-x86-64" not in result.stdout or "libunwind.dll" in result.stdout.lower():
        sys.exit(f"Expected a standalone x64 executable with static libunwind: {binary}")


def package(binary, worker):
    DIST.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=DIST) as temp:
        out = Path(temp)
        tree = out / "files"
        stage.stage(binary, TARGET, tree, worker, TARGET if worker else None)
        for name in ("CrabServer", "crabserver-gst"):
            if (tree / name).is_file():
                (tree / name).rename(tree / (name + ".exe"))
        archive = out / "CrabServer-windows-amd64.zip"
        with ZipFile(archive, "w", compression=ZIP_DEFLATED) as output:
            for path in sorted(tree.rglob("*")):
                if path.is_file():
                    output.write(path, path.relative_to(tree))
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        checksum = out / (archive.name + ".sha256")
        checksum.write_text(f"{digest}  {archive.name}\n", encoding="utf-8")
        archive.replace(DIST / archive.name)
        checksum.replace(DIST / checksum.name)
        print(digest, archive.name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--llvm-mingw", type=Path, help="LLVM-MinGW toolchain root")
    parser.add_argument("--gst-bin", type=Path, help="Windows x64 GStreamer MinGW bin directory")
    args = parser.parse_args()
    configure(args.llvm_mingw)
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).absolute()
    os.environ["CARGO_TARGET_DIR"] = str(target)
    # The Rust target explicitly requests -lunwind. Give it a search directory
    # containing only the static library, ahead of the toolchain's import libs.
    compiler = os.environ.get(
        "CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER", "x86_64-w64-mingw32-clang"
    )
    library = run(compiler, "-print-file-name=libunwind.a", text=True, capture_output=True)
    unwind = target / "unwind"
    unwind.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(library.stdout.strip(), unwind / "libunwind.a")
    options = ["rustc", "--release", "--locked", "--target", TARGET]
    final_link = ["--", f"-Lnative={unwind}"]
    run(sys.executable, "scripts/build_release.py", *options, "--bin", "crabserver", *final_link)
    binary = target / TARGET / "release" / "crabserver.exe"
    verify(binary)
    worker = None
    if args.gst_bin:
        worker_imports(args.gst_bin.resolve(), target / "gst-imports")
        run(sys.executable, "scripts/gst_cargo.py", *options, "--bin", "crabserver-gst", *final_link)
        worker = target / "gst" / TARGET / "release" / "crabserver-gst.exe"
        verify(worker)
    package(binary, worker)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Build a four-slice ARM64 XCFramework with the CrabServerKit and TSBridge APIs."""

import argparse
import os
from pathlib import Path
import plistlib
import shutil
import tempfile

from mobile_build import DIST, MOBILE, archive, build, documents, output, publish, run


# Each simulator slice needs a separate target triple even when both CPUs are ARM64.
SLICES = [
    ("aarch64-apple-ios", "iphoneos", "ios", "17.0", False),
    ("aarch64-apple-ios-sim", "iphonesimulator", "ios", "17.0", True),
    ("aarch64-apple-tvos", "appletvos", "tvos", "15.0", False),
    ("aarch64-apple-tvos-sim", "appletvsimulator", "tvos", "15.0", True),
]
SYMBOLS = {
    "_TSStart", "_TSStop", "_TSGetPort",
    "_CrabServerStart", "_CrabServerStartForPlayer",
    "_CrabServerStop", "_CrabServerPort", "_CrabServerIsRunning",
}


def verify(library, headers, sdk, platform, version, simulator):
    sdk_path = output("xcrun", "--sdk", sdk, "--show-sdk-path")
    triple = f"arm64-apple-{platform}{version}" + ("-simulator" if simulator else "")
    sample = library.parent / "check"
    # Validate the final linked Mach-O. Apple nm can be older than the LLVM
    # bitcode in Rust's compiler_builtins archive members.
    required = []
    for symbol in sorted(SYMBOLS):
        required.extend(["-Xlinker", "-u", "-Xlinker", symbol])
    run(
        "xcrun", "--sdk", sdk, "swiftc", "-sdk", sdk_path, "-target", triple,
        "-I", headers, "-L", library.parent, "-Xlinker", "-dead_strip",
        *required, "scripts/mobile/Smoke.swift", "-o", sample,
    )
    symbols = output("xcrun", "nm", "-gU", sample)
    exported = {line.split()[-1] for line in symbols.splitlines() if " T " in line}
    missing = SYMBOLS - exported
    if missing:
        raise RuntimeError(f"{library.name} missing {sorted(missing)}")
    # A mobile app cannot run an external FFmpeg or GStreamer process.
    imports = output("xcrun", "nm", "-gu", sample).splitlines()
    if {"_posix_spawn", "_posix_spawnp", "_fork", "_execve"}.intersection(imports):
        raise RuntimeError(f"Unexpected child-process dependency in {triple}")
    print(f"Swift and C symbols verified for {triple}", flush=True)


def package(tsbridge):
    env = dict(os.environ, IPHONEOS_DEPLOYMENT_TARGET="17.0", TVOS_DEPLOYMENT_TARGET="15.0")
    env.pop("SDKROOT", None)
    # Native dependencies in the static libraries can retain Cargo's path in DWARF.
    cargo = Path(env.get("CARGO_HOME") or Path.home() / ".cargo").resolve()
    flags = (
        f"-ffile-prefix-map={cargo}=/cargo -fdebug-prefix-map={cargo}=/cargo "
        "-fdebug-compilation-dir=/cargo"
    )
    for target, *_ in SLICES:
        for prefix in ("CFLAGS", "CXXFLAGS"):
            key = prefix + "_" + target.replace("-", "_")
            env[key] = (env.get(key, env.get(prefix, "")) + " " + flags).strip()

    framework = "TSBridge" if tsbridge else "CrabServerKit"
    name = "tsbridge" if tsbridge else "CrabServerKit"
    DIST.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=DIST) as temp:
        work = Path(temp)
        tree = work / "files"
        headers = work / "Headers"
        shutil.copytree(MOBILE / "ios/include", headers)
        if tsbridge:
            module = headers / "module.modulemap"
            text = module.read_text(encoding="utf-8").replace('link "CrabServerKit"', 'link "tsbridge"')
            module.write_text(text, encoding="utf-8")
        command = ["xcodebuild", "-create-xcframework"]
        for target, sdk, platform, version, simulator in SLICES:
            products = build(target, "staticlib", env)
            folder = work / target
            folder.mkdir()
            library = folder / f"lib{name}.a"
            shutil.copyfile(products / "libcrabserver_kit.a", library)
            verify(library, headers, sdk, platform, version, simulator)
            command.extend(["-library", library, "-headers", headers])

        documents(tree, SLICES[0][0])
        bundle = tree / f"{framework}.xcframework"
        run(*command, "-output", bundle)
        metadata = plistlib.loads((bundle / "Info.plist").read_bytes())
        entries = metadata["AvailableLibraries"]
        expected = {(platform, sim) for _, _, platform, _, sim in SLICES}
        actual = {
            (row["SupportedPlatform"], row.get("SupportedPlatformVariant") == "simulator")
            for row in entries if row["SupportedArchitectures"] == ["arm64"]
        }
        if actual != expected or len(entries) != len(SLICES):
            raise RuntimeError("Unexpected XCFramework architectures or platforms")
        path = work / f"CrabServer-{framework}.xcframework.zip"
        archive(tree, path)
        publish(path)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--tsbridge", action="store_true", help="Build TSBridge.xcframework for existing clients"
    )
    parser.add_argument("--prisma", dest="tsbridge", action="store_true", help=argparse.SUPPRESS)
    package(parser.parse_args().tsbridge)

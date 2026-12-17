#!/usr/bin/env python3
"""Build a four-slice ARM64 XCFramework with the CrabServerKit and TSBridge APIs."""

import argparse
from pathlib import Path
import plistlib
import shutil
import tempfile

from apple_build import SLICES, build_slice
from mobile_build import DIST, MOBILE, archive, documents, output, publish, run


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


def libraries(directory):
    if directory is None:
        return {target: build_slice(target) for target, *_ in SLICES}

    result = {}
    for target, *_ in SLICES:
        library = directory / target / "libcrabserver_kit.a"
        if not library.is_file() or library.is_symlink():
            raise FileNotFoundError(f"Missing static library for {target}: {library}")
        result[target] = library
    return result


def package(tsbridge, products):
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
            folder = work / target
            folder.mkdir()
            library = folder / f"lib{name}.a"
            shutil.copyfile(products[target], library)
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
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--tsbridge", action="store_true", help="Build TSBridge.xcframework")
    mode.add_argument("--prisma", dest="tsbridge", action="store_true", help=argparse.SUPPRESS)
    mode.add_argument(
        "--both", action="store_true", help="Build both interfaces from the same libraries"
    )
    parser.add_argument(
        "--from-slices", type=Path, metavar="DIR", help="Reuse static libraries in DIR/<target>/"
    )
    args = parser.parse_args()
    products = libraries(args.from_slices)
    package(args.tsbridge, products)
    if args.both:
        package(True, products)

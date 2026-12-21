#!/usr/bin/env python3
"""Package CrabServerKit with JNI and the rustls Android certificate verifier."""

import argparse
import hashlib
from io import BytesIO
import os
from pathlib import Path
import platform
import shutil
import sys
import tempfile
from urllib.request import urlopen
from zipfile import ZipFile

import stage
from mobile_build import DIST, MANIFEST, MOBILE, archive, build, documents, output, publish, run
from version import android_code, project_version


ABIS = [
    # Rust target, Android directory, ELF class and e_machine.
    ("aarch64-linux-android", "arm64-v8a", 2, 183),
    ("armv7-linux-androideabi", "armeabi-v7a", 1, 40),
    ("i686-linux-android", "x86", 1, 3),
    ("x86_64-linux-android", "x86_64", 2, 62),
]
VERIFIER = "0.2.0"
VERIFIER_URL = (
    "https://raw.githubusercontent.com/rustls/rustls-platform-verifier/"
    "maven-archive/android-release-support/maven/org/rustls/rustls-platform-verifier/"
    f"{VERIFIER}/rustls-platform-verifier-{VERIFIER}.aar"
)
VERIFIER_HASH = "aa021794230fbc2f0be355999e2cf67398dd563de066a2e17001ffbd0b69101b"


def verifier(source, folder):
    packages = stage.crates(ABIS[0][0], MANIFEST, "android")
    if ("rustls-platform-verifier-android", VERIFIER) not in packages:
        raise RuntimeError("Update the JVM verifier version to match mobile/Cargo.lock")
    if source:
        data = source.read_bytes()
    else:
        with urlopen(VERIFIER_URL, timeout=30) as response:
            data = response.read(1024 * 1024)
    if hashlib.sha256(data).hexdigest() != VERIFIER_HASH:
        raise RuntimeError("Invalid rustls-platform-verifier Android archive digest")
    # Include the Kotlin classes without replacing the application's manifest
    # or defining a global cleartext policy in network_security_config.xml.
    with ZipFile(BytesIO(data)) as package:
        folder.mkdir()
        (folder / f"rustls-platform-verifier-{VERIFIER}.jar").write_bytes(
            package.read("classes.jar")
        )


def compile_java(platform_jar, work, aar):
    classes = work / "classes"
    classes.mkdir()
    source = MOBILE / "android"
    run(
        "javac", "-encoding", "UTF-8", "-source", "8", "-target", "8",
        "-bootclasspath", platform_jar, "-d", classes, source / "org/crabserver/CrabServerKit.java",
    )
    run("jar", "cf", aar / "classes.jar", "-C", classes, ".")
    for filename in ["AndroidManifest.xml", "proguard.txt"]:
        shutil.copyfile(source / filename, aar / filename)
    (aar / "R.txt").touch()

    version = project_version()
    metadata = aar / "META-INF" / "crabserver.properties"
    metadata.parent.mkdir(exist_ok=True)
    metadata.write_text(
        f"versionName={version}\nversionCode={android_code(version)}\n",
        encoding="ascii",
    )


def android_env(tools, target):
    env = os.environ.copy()
    prefix = target.replace("armv7-", "armv7a-") + "24-clang"
    compiler = str(tools / prefix)
    key = target.replace("-", "_")
    env[f"CARGO_TARGET_{key.upper()}_LINKER"] = compiler
    env[f"CC_{key}"] = compiler
    env[f"CXX_{key}"] = compiler + "++"
    env[f"AR_{key}"] = str(tools / "llvm-ar")
    env["RUSTFLAGS"] = (env.get("RUSTFLAGS", "") + " -Clink-arg=-Wl,-z,max-page-size=16384").strip()
    return env


def verify(tools, library, elf_class, machine):
    with library.open("rb") as source:
        header = source.read(20)
    if (
        len(header) != 20
        or header[:6] != b"\x7fELF" + bytes([elf_class, 1])
        or int.from_bytes(header[18:20], "little") != machine
    ):
        raise RuntimeError(f"Unexpected Android ELF architecture in {library}")

    readelf = tools / "llvm-readelf"
    names = output(readelf, "--dyn-syms", "--wide", library)
    for method in [
        "nativeStart", "nativeStartConfigured", "nativeStartForPlayer",
        "nativeSetLanAddress", "nativePort", "nativeStop",
    ]:
        if f"Java_org_crabserver_CrabServerKit_{method}" not in names.split():
            raise RuntimeError(f"Missing JNI method {method}")
    headers = output(readelf, "-l", "--wide", library).splitlines()
    loads = [line.split() for line in headers if line.strip().startswith("LOAD ")]
    if not loads or any(int(fields[-1], 0) < 16384 for fields in loads):
        raise RuntimeError(f"Expected 16 KiB ELF load alignment in {library}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ndk", type=Path, default=os.environ.get("ANDROID_NDK_HOME"))
    parser.add_argument("--sdk", type=Path, default=os.environ.get("ANDROID_HOME"))
    parser.add_argument("--platform", default="android-36")
    parser.add_argument("--verifier-aar", type=Path, help="Pre-fetched rustls JVM component")
    args = parser.parse_args()
    if not args.ndk or not args.sdk:
        parser.error("Pass --ndk and --sdk or set ANDROID_NDK_HOME and ANDROID_HOME")
    platform_jar = args.sdk.resolve() / "platforms" / args.platform / "android.jar"
    if sys.platform not in ("darwin", "linux"):
        parser.error("Use a Linux or macOS build host")
    host = platform.system().lower() + "-x86_64"
    tools = args.ndk.resolve() / "toolchains/llvm/prebuilt" / host / "bin"
    if not platform_jar.is_file() or not (tools / "clang").is_file():
        parser.error("Check the installed SDK platform and NDK paths")
    DIST.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=DIST) as temp:
        work = Path(temp)
        aar = work / "aar"
        aar.mkdir()
        compile_java(platform_jar, work, aar)
        verifier(args.verifier_aar, aar / "libs")
        for target, abi, elf_class, machine in ABIS:
            products = build(target, "cdylib", android_env(tools, target), "android")
            library = products / "libcrabserver_kit.so"
            verify(tools, library, elf_class, machine)
            folder = aar / "jni" / abi
            folder.mkdir(parents=True)
            shutil.copyfile(library, folder / library.name)
        tree = work / "files"
        documents(tree, ABIS[0][0], "android")
        archive(aar, tree / "CrabServerKit.aar")
        package = work / "CrabServer-android.zip"
        archive(tree, package)
        publish(package)
        publish(tree / "CrabServerKit.aar")


if __name__ == "__main__":
    main()

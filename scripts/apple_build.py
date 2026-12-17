#!/usr/bin/env python3
"""Build a single Rust static library for an Apple device or simulator."""

import argparse
import os
from pathlib import Path

from mobile_build import build


# Each simulator slice needs a separate target triple even when both CPUs are ARM64.
SLICES = [
    ("aarch64-apple-ios", "iphoneos", "ios", "17.0", False),
    ("aarch64-apple-ios-sim", "iphonesimulator", "ios", "17.0", True),
    ("aarch64-apple-tvos", "appletvos", "tvos", "15.0", False),
    ("aarch64-apple-tvos-sim", "appletvsimulator", "tvos", "15.0", True),
]


def build_slice(target):
    env = dict(os.environ, IPHONEOS_DEPLOYMENT_TARGET="17.0", TVOS_DEPLOYMENT_TARGET="15.0")
    env.pop("SDKROOT", None)
    # Native dependencies in the static libraries can retain Cargo's path in DWARF.
    cargo = Path(env.get("CARGO_HOME") or Path.home() / ".cargo").resolve()
    flags = (
        f"-ffile-prefix-map={cargo}=/cargo -fdebug-prefix-map={cargo}=/cargo "
        "-fdebug-compilation-dir=/cargo"
    )
    for prefix in ("CFLAGS", "CXXFLAGS"):
        key = prefix + "_" + target.replace("-", "_")
        env[key] = (env.get(key, env.get(prefix, "")) + " " + flags).strip()

    print(f"Building {target}", flush=True)
    products = build(target, "staticlib", env)
    return products / "libcrabserver_kit.a"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=[row[0] for row in SLICES])
    print(build_slice(parser.parse_args().target))

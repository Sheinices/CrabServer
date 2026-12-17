#!/usr/bin/env python3
"""Build a package without embedding the builder's home directory in diagnostics."""

import os
from pathlib import Path
import sys


def main():
    # Keep paths with spaces intact, including external volumes on macOS.
    separator = "\x1f"
    encoded = os.environ.get("CARGO_ENCODED_RUSTFLAGS")
    if encoded:
        flags = encoded.split(separator)
    else:
        flags = os.environ.get("RUSTFLAGS", "").split()
    cargo = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")
    for path, replacement in (
        (Path.home(), "/home/build"),
        (cargo.resolve(), "/cargo"),
        (Path.cwd(), "/src/crabserver"),
    ):
        flags.append(f"--remap-path-prefix={path}={replacement}")

    os.environ["CARGO_ENCODED_RUSTFLAGS"] = separator.join(flags)
    os.execvp("cargo", ["cargo", *sys.argv[1:]])


if __name__ == "__main__":
    main()

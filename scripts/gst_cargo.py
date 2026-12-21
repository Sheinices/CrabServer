#!/usr/bin/env python3
"""Build or test the optional GStreamer worker without changing the server's linker."""

import os
from pathlib import Path
import platform
import subprocess
import sys

import build_release


ROOT = Path(__file__).resolve().parents[1]
FRAMEWORK = Path("/Library/Frameworks/GStreamer.framework/Versions/Current")
LIBRARIES = {
    "GLIB_2_0": "glib-2.0",
    "GOBJECT_2_0": "gobject-2.0",
    "GIO_2_0": "gio-2.0",
    "GSTREAMER_1_0": "gstreamer-1.0",
    "GSTREAMER_BASE_1_0": "gstbase-1.0",
    "GSTREAMER_APP_1_0": "gstapp-1.0",
}


def mac_framework():
    # The official macOS runtime has the dylibs but no development .pc files.
    # gstreamer-rs provides the bindings and system-deps supports direct linking.
    probe = FRAMEWORK / "bin" / "gst-inspect-1.0"
    subprocess.run([probe, "--exists", "--atleast-version=1.22.0", "fakesink"], check=True)
    lib = FRAMEWORK / "lib"
    for package, name in LIBRARIES.items():
        if not (lib / f"lib{name}.dylib").is_file():
            sys.exit(f"Missing GStreamer library {name}")
        prefix = f"SYSTEM_DEPS_{package}_"
        os.environ[prefix + "NO_PKG_CONFIG"] = "1"
        os.environ[prefix + "SEARCH_NATIVE"] = str(lib)
        os.environ[prefix + "LIB"] = name
    separator = "\x1f"
    encoded = os.environ.get("CARGO_ENCODED_RUSTFLAGS")
    flags = encoded.split(separator) if encoded else os.environ.get("RUSTFLAGS", "").split()
    flags += ["-C", f"link-arg=-Wl,-rpath,{lib}"]
    os.environ["CARGO_ENCODED_RUSTFLAGS"] = separator.join(flags)


def main():
    os.chdir(ROOT)
    target = Path(os.environ.get("CARGO_TARGET_DIR") or "target")
    os.environ["CARGO_TARGET_DIR"] = str(target.resolve() / "gst")
    explicit_target = any(arg == "--target" or arg.startswith("--target=") for arg in sys.argv)
    mac_target = any(arg.endswith("-apple-darwin") for arg in sys.argv)
    if platform.system() == "Darwin" and FRAMEWORK.exists() and (not explicit_target or mac_target):
        mac_framework()
    if len(sys.argv) < 2:
        sys.exit("Usage: gst_cargo.py build|test|clippy [Cargo options]")
    sys.argv[2:2] = ["--manifest-path", "gst/Cargo.toml"]
    build_release.main()


if __name__ == "__main__":
    main()

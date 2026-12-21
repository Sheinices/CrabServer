#!/bin/sh
set -eu

cd "$(dirname "$0")/.."
mkdir -p dist

case "${1:-}" in
    ""|--gst) ;;
    *) echo "Usage: $0 [--gst]" >&2; exit 1 ;;
esac

# Zig compiles the C dependencies, but its linker can reject the Cortex-A53
# workaround requested by rustc. Prefer Rust's bundled ELF linker for ARM.
host_libdir="$(rustc --print target-libdir)"
rust_lld="$(dirname "$host_libdir")/bin/rust-lld"
if [ -x "$rust_lld" ]; then
    if [ -z "${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER:-}" ]; then
        export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="$rust_lld"
    fi
    if [ -z "${CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER:-}" ]; then
        export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER="$rust_lld"
    fi
fi

python3 scripts/build_release.py zigbuild --locked --release --bin crabserver \
    --target aarch64-unknown-linux-musl \
    --target armv7-unknown-linux-musleabihf \
    --target x86_64-unknown-linux-musl

staging="$(mktemp -d dist/.package-XXXXXXXX)"
trap 'rm -rf "$staging"' EXIT
for arch in aarch64 armv7 x86_64; do
    target="$arch-unknown-linux-musl"
    case "$arch" in
        aarch64) name=arm64 ;;
        armv7)
            name=arm7
            target=armv7-unknown-linux-musleabihf
            ;;
        x86_64) name=amd64 ;;
    esac
    binary="${CARGO_TARGET_DIR:-target}/$target/release/crabserver"
    # Only the two 64-bit packages have a companion glibc worker.
    if [ "${1:-}" = --gst ] && [ "$arch" != armv7 ]; then
        worker_target="$arch-unknown-linux-gnu"
        worker="${CARGO_TARGET_DIR:-target}/gst/$worker_target/release/crabserver-gst"
        if [ ! -x "$worker" ]; then
            echo "Missing GStreamer worker: $worker" >&2
            exit 1
        fi
        python3 scripts/stage.py "$binary" "$target" "$staging/$name" "$worker" "$worker_target"
    else
        python3 scripts/stage.py "$binary" "$target" "$staging/$name"
    fi
    archive="CrabServer-linux-$name.tar.gz"
    # Keep executable modes without exporting the builder's account or macOS xattrs.
    python3 - "$staging/$archive" "$staging/$name" <<'PY'
import sys
import tarfile


def portable_header(entry):
    entry.uid = entry.gid = 0
    entry.uname = entry.gname = "root"
    entry.mtime = int(entry.mtime)
    return entry


with tarfile.open(sys.argv[1], "w:gz") as archive:
    archive.add(sys.argv[2], arcname=".", filter=portable_header)
PY
    mv "$staging/$archive" dist/
    (
        cd dist
        shasum -a 256 "$archive" > "$archive.sha256"
        cat "$archive.sha256"
    )
done

install -m 755 scripts/install.py dist/CrabServer-install.py
(
    cd dist
    shasum -a 256 CrabServer-install.py > CrabServer-install.py.sha256
)

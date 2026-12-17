#!/bin/sh
set -eu

cd "$(dirname "$0")/.."
export COPYFILE_DISABLE=1
mkdir -p dist

case "${1:-}" in
    ""|--gst) ;;
    *) echo "Usage: $0 [--gst]" >&2; exit 1 ;;
esac

python3 scripts/build_release.py zigbuild --locked --release --bin crabserver \
    --target aarch64-unknown-linux-musl \
    --target x86_64-unknown-linux-musl

staging="$(mktemp -d dist/.package-XXXXXXXX)"
trap 'rm -rf "$staging"' EXIT
for arch in aarch64 x86_64; do
    target="$arch-unknown-linux-musl"
    case "$arch" in
        aarch64) name=arm64 ;;
        x86_64) name=amd64 ;;
    esac
    binary="${CARGO_TARGET_DIR:-target}/$target/release/crabserver"
    if [ "${1:-}" = --gst ]; then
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
    tar -czf "$staging/$archive" -C "$staging/$name" .
    mv "$staging/$archive" dist/
    (
        cd dist
        shasum -a 256 "$archive" > "$archive.sha256"
        cat "$archive.sha256"
    )
done

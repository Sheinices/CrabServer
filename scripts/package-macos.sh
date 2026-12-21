#!/bin/sh
set -eu

cd "$(dirname "$0")/.."
export PYTHONDONTWRITEBYTECODE=1
if [ "$(uname -s)" != Darwin ]; then
    echo 'Для этой сборки нужна macOS.' >&2
    exit 1
fi

usage() {
    echo "Usage: $0 [arm64|x86_64]" >&2
    exit 1
}

[ "$#" -le 1 ] || usage
arch="${1:-$(uname -m)}"
case "$arch" in
    arm64) target=aarch64-apple-darwin ;;
    x86_64) target=x86_64-apple-darwin ;;
    *) usage ;;
esac

python3 scripts/build_release.py build --locked --release --bin crabserver --target "$target"
mkdir -p dist
launcher='Запустить CrabServer.command'
stopper='Остановить CrabServer.command'
archive="CrabServer-macos-$arch.zip"
binary="${CARGO_TARGET_DIR:-target}/$target/release/crabserver"
lipo -verify_arch "$arch" "$binary"
staging="$(mktemp -d dist/.package-XXXXXXXX)"
trap 'rm -rf "$staging"' EXIT

if [ -d /Library/Frameworks/GStreamer.framework/Versions/Current ] \
    || pkg-config --atleast-version=1.22 gstreamer-app-1.0 2>/dev/null; then
    python3 scripts/gst_cargo.py build --release --locked --target "$target"
    worker="${CARGO_TARGET_DIR:-target}/gst/$target/release/crabserver-gst"
    lipo -verify_arch "$arch" "$worker"
    python3 scripts/stage.py "$binary" "$target" "$staging" "$worker" "$target"
else
    python3 scripts/stage.py "$binary" "$target" "$staging"
fi
install -m 755 "scripts/$launcher" "$staging/$launcher"
install -m 755 "scripts/$stopper" "$staging/$stopper"
python3 - "$staging" "$archive" "$arch" <<'PY'
import hashlib
from pathlib import Path
import platform
import sys
from zipfile import ZIP_DEFLATED, ZipFile

stage = Path(sys.argv[1])
archive = stage / sys.argv[2]
files = sorted(path for path in stage.rglob("*") if path.is_file())
# Mark the Russian launcher names as UTF-8 and retain executable permissions.
with ZipFile(archive, "w", compression=ZIP_DEFLATED) as output:
    for path in files:
        output.write(path, path.relative_to(stage))

checksum = stage / (archive.name + ".sha256")
digest = hashlib.sha256(archive.read_bytes()).hexdigest()
checksum.write_text(f"{digest}  {archive.name}\n", encoding="utf-8")

# A cross-build must not replace the local executable with a foreign binary.
if sys.argv[3] != platform.machine():
    files = []

# Rename from staging so a running macOS binary retains its code signature.
for path in [*files, archive, checksum]:
    dest = stage.parent / path.relative_to(stage)
    dest.parent.mkdir(parents=True, exist_ok=True)
    path.replace(dest)
PY
cat "dist/$archive.sha256"

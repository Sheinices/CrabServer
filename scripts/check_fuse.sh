#!/bin/sh
# Linux or macOS with FUSE. Run after building the CLI and examples/local_seed.
set -eu

server=${CRAB_TEST_BIN:-target/debug/crabserver}
seed=${CRAB_TEST_SEED:-target/debug/examples/local_seed}
work=$(mktemp -d "${TMPDIR:-/tmp}/crab-fuse.XXXXXX")
mountpoint="$work/mount"
seed_pid=
server_pid=
cleanup() {
    if [ -n "$server_pid" ]; then
        kill -TERM "$server_pid" 2>/dev/null || true
        wait "$server_pid" || true
    fi
    if [ -n "$seed_pid" ]; then
        kill -INT "$seed_pid" 2>/dev/null || true
        wait "$seed_pid" || true
    fi
    if [ -f "$work/server.log" ]; then
        cat "$work/server.log"
    fi
    if rmdir "$mountpoint" 2>/dev/null; then
        rm -rf "$work"
    fi
}
trap cleanup EXIT
trap 'exit 1' INT TERM

post() {
    if command -v curl >/dev/null 2>&1; then
        curl -qfsS --noproxy '*' -d "$2" "$base/$1"
    else
        wget -qO- --post-data="$2" "$base/$1"
    fi
}

mkdir -p "$work/library/Season"
source_file="$work/library/Season/Fixture.mkv"
dd if="$server" of="$source_file" bs=65536 count=48 2>/dev/null
"$seed" "$work/library" --piece-kib 64 >"$work/seed.json" &
seed_pid=$!
RUST_LOG=crabserver=info "$server" --offline --allow-local-sources \
    --ip 127.0.0.1 --port 0 --path "$work/state" -f "$mountpoint" >"$work/server.log" 2>&1 &
server_pid=$!

count=0
while [ "$count" -lt 100 ]; do
    kill -0 "$server_pid"
    kill -0 "$seed_pid"
    base=$(sed -n 's|.*\(http://127\.0\.0\.1:[0-9][0-9]*\).*|\1|p' "$work/server.log" | head -n 1)
    if [ -n "$base" ] && [ -s "$work/seed.json" ]; then
        break
    fi
    count=$((count + 1))
    sleep 0.2
done
test -n "$base"
if command -v curl >/dev/null 2>&1; then
    curl -qfsS --noproxy '*' "$base/version" | grep -q '"fuse":true'
else
    wget -qO- "$base/version" | grep -q '"fuse":true'
fi
peer=$(sed -n 's/.*"peer":"\([^"]*\)".*/\1/p' "$work/seed.json")
magnet=$(sed -n 's/.*"magnet":"\([^"]*\)".*/\1/p' "$work/seed.json")
test -n "$peer"
test -n "$magnet"
post settings '{"action":"set","sets":{"ShowFSActiveTorr":false}}'
post torrents '{"action":"add","link":"'"$magnet&x.pe=$peer"'","title":"Sample","category":"movie","save_to_db":true}' >/dev/null

file="$mountpoint/movie/Sample/Season/Fixture.mkv"
ls -l "$mountpoint/movie/Sample/Season/"
if touch "$mountpoint/write-test" 2>/dev/null; then
    echo "Expected a read-only mount" >&2
    exit 1
fi
# Non-aligned random reads in both directions followed by a full stream.
for skip in 651 2 2900; do
    dd if="$source_file" of="$work/expected" bs=997 skip="$skip" count=145 2>/dev/null
    dd if="$file" of="$work/actual" bs=997 skip="$skip" count=145
    cmp "$work/actual" "$work/expected"
done
cat "$file" > "$work/actual"
cmp "$work/actual" "$source_file"
kill -TERM "$server_pid"
wait "$server_pid"
server_pid=
test ! -e "$mountpoint/movie"
echo "FUSE-PASS read-only, nested directories, seeks, verified full stream, unmounted"

#!/usr/bin/env python3
"""Compare direct BitTorrent streaming on Linux, inside a loopback-only network namespace."""

import argparse
from contextlib import contextmanager
from functools import partial
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import platform
import socket
import statistics
import struct
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

from check_memory import HTTP, MIB, check, process


LOCAL = "127.0.0.1"
# Keep the three reads farther apart than the 64 MiB cache.
SEEK_OFFSETS = {"first_byte_ms": 0, "forward_ms": 192 * MIB, "backward_ms": 96 * MIB}
SEEK_LENGTH = 8 * MIB
COMMON = {
    "CacheSize": 64 * MIB,
    "PreloadCache": 50,
    "ReaderReadAHead": 95,
    "UseDisk": False,
    "ResponsiveMode": True,
    "RetrackersMode": 0,
    "DisableTCP": False,
    "DisableUTP": True,
    "DisableDHT": True,
    "DisablePEX": True,
    "DisableUPNP": True,
    "DisableUpload": False,
    "DownloadRateLimit": 0,
    "UploadRateLimit": 0,
    "ConnectionsLimit": 25,
    "ForceEncrypt": False,
    "EnableLPD": False,
    "EnableBonjour": False,
}


@contextmanager
def tracker(peer):
    """Advertise exactly one TCP seed to both clients using a compact tracker reply."""
    ip, port = peer.rsplit(":", 1)
    check(ip == LOCAL, "The test seed must be on loopback")
    contact = socket.inet_aton(ip) + struct.pack(">H", int(port))
    payload = b"d8:intervali600e5:peers6:" + contact + b"e"

    class Announce(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, *args):
            pass

    with HTTPServer((LOCAL, 0), Announce) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://{LOCAL}:{server.server_port}/announce"
        finally:
            server.shutdown()
            thread.join()


@contextmanager
def seed(source, piece_kib=256):
    # Use an independent implementation that accepts both plain TCP and
    # BitTorrent protocol encryption. Neither server is the other's seed.
    import libtorrent as lt

    files = lt.file_storage()
    files.add_file(source.name, source.stat().st_size)
    builder = lt.create_torrent(files, piece_kib * 1024, flags=lt.create_torrent.v1_only)
    lt.set_piece_hashes(builder, str(source.parent))
    metadata = lt.torrent_info(builder.generate())
    session = lt.session({
        "listen_interfaces": "127.0.0.1:0",
        "enable_dht": False,
        "enable_lsd": False,
        "enable_natpmp": False,
        "enable_upnp": False,
        "enable_incoming_utp": False,
        "enable_outgoing_utp": False,
    })
    handle = session.add_torrent({"ti": metadata, "save_path": str(source.parent)})
    deadline = time.monotonic() + 60
    while not handle.status().is_seeding or not session.listen_port():
        check(time.monotonic() < deadline, "Seed failed to verify the input file")
        time.sleep(0.1)
    print(json.dumps({"libtorrent": lt.__version__, "piece_bytes": metadata.piece_length()}), flush=True)
    try:
        with tracker(f"{LOCAL}:{session.listen_port()}") as url:
            query = urllib.parse.urlencode({"tr": url})
            yield f"magnet:?xt=urn:btih:{metadata.info_hashes().v1}&{query}"
    finally:
        session.remove_torrent(handle)


def memory(pid, name):
    lines = Path(f"/proc/{pid}/status").read_text().splitlines()
    row = next(line for line in lines if line.startswith(name + ":"))
    return round(int(row.split()[1]) / 1024, 2)


def sha256(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").digest()


def settings(url, **values):
    body = {"action": "set", "sets": values} if values else {"action": "get"}
    request = urllib.request.Request(
        url + "/settings",
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
    )
    with HTTP.open(request, timeout=30) as reply:
        result = reply.read()
        return json.loads(result) if result else None


def configure(child, url, common):
    deadline = time.monotonic() + 30
    while child.poll() is None and time.monotonic() < deadline:
        try:
            original = settings(url)
            break
        except urllib.error.HTTPError:
            raise
        except urllib.error.URLError:
            time.sleep(0.05)
    else:
        raise RuntimeError("Server did not start")
    settings(url, **{**original, **common})
    current = settings(url)
    for field, expected in common.items():
        check(current.get(field) == expected, f"Unexpected {field}: {current.get(field)}")
    time.sleep(0.5)


def stream(url, size, expected, *, offset=0, length=None):
    if length is None:
        length = size - offset
    bounds = f"{offset}-{offset + length - 1}"
    request = urllib.request.Request(url, headers={"Range": f"bytes={bounds}"})
    digest = hashlib.sha256()
    start = time.perf_counter()
    with HTTP.open(request, timeout=90) as reply:
        check(reply.status == 206, f"Unexpected status {reply.status}")
        check(int(reply.getheader("Content-Length")) == length, "Unexpected response length")
        check(reply.getheader("Content-Range") == f"bytes {bounds}/{size}", "Invalid range")
        first = reply.read(1)
        delay = time.perf_counter() - start
        check(bool(first), "No data received")
        digest.update(first)
        while block := reply.read(256 * 1024):
            digest.update(block)
    seconds = time.perf_counter() - start
    check(digest.digest() == expected, "The stream does not match the source file")
    return {
        "first_byte_ms": round(delay * 1000, 2),
        "seconds": round(seconds, 3),
        "mib_per_second": round(length / MIB / seconds, 2),
    }


def seek_digests(source):
    # Compute reference hashes before either server starts.
    digests = {}
    with source.open("rb") as file:
        for key, offset in SEEK_OFFSETS.items():
            file.seek(offset)
            data = file.read(SEEK_LENGTH)
            check(len(data) == SEEK_LENGTH, "--seek requires a file of at least 200 MiB")
            digests[key] = hashlib.sha256(data).digest()
    return digests


def seek(url, size, digests):
    delays = {}
    for key, offset in SEEK_OFFSETS.items():
        result = stream(url, size, digests[key], offset=offset, length=SEEK_LENGTH)
        delays[key] = result["first_byte_ms"]
    return delays


def trial(name, binary, magnet, common, measure):
    with tempfile.TemporaryDirectory() as work:
        root = Path(work)
        log = root / "server.log"
        (root / "data").mkdir()
        with socket.socket() as sock:
            sock.bind((LOCAL, 0))
            port = sock.getsockname()[1]
        args = [binary, "--ip", LOCAL, "--port", str(port), "--path", root / "data"]
        if name == "CrabServer":
            args.extend(["--allow-local-sources", "--memory-mib", "64"])
        base = f"http://{LOCAL}:{port}"
        query = urllib.parse.urlencode({"link": magnet, "index": 1})
        try:
            with process(args, log) as server:
                configure(server, base, common)
                idle = memory(server.pid, "VmRSS")
                result = measure(f"{base}/stream/clip.ts?{query}&play")
                result["idle_mib"] = idle
                result["peak_mib"] = memory(server.pid, "VmHWM")
                return result
        except Exception:
            print(log.read_text(errors="replace")[-2400:])
            raise


def run(args):
    check(os.geteuid() != 0, "Run the benchmark as a regular user")
    check({n for _, n in socket.if_nameindex()} == {"lo"}, "Use an isolated network namespace")
    check(args.rounds > 0, "Use at least one pair of runs")
    common = {**COMMON, "ResponsiveMode": not args.verified}
    source = args.media.resolve()
    size = source.stat().st_size
    check(size > 0, "The test file is empty")
    expected = sha256(source)
    targets = [("CrabServer", args.crab.resolve()), ("TorrServer", args.torr.resolve())]
    context = {
        "kernel": platform.release(),
        "arch": platform.machine(),
        "cpus": len(os.sched_getaffinity(0)),
        "python": platform.python_version(),
        "binaries": {name: sha256(binary).hex() for name, binary in targets},
        "bytes": size,
        "sha256": expected.hex(),
        "common": common,
    }
    if args.seek:
        context["seek"] = {"offsets": SEEK_OFFSETS, "length": SEEK_LENGTH}
        measure = partial(seek, size=size, digests=seek_digests(source))
    else:
        measure = partial(stream, size=size, expected=expected)

    print(json.dumps(context), flush=True)
    samples = {name: [] for name, _ in targets}
    with seed(source, args.piece_kib) as magnet:
        for index in range(args.rounds):
            for name, binary in targets:
                result = trial(name, binary, magnet, common, measure)
                print(json.dumps({"round": index + 1, "server": name, **result}), flush=True)
                samples[name].append(result)
            targets.reverse()
    for name, values in samples.items():
        median = {key: statistics.median(v[key] for v in values) for key in values[0]}
        print(json.dumps({"server": name, "median": median}))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--crab", type=Path, required=True, help="CrabServer binary")
    parser.add_argument("--torr", type=Path, required=True, help="TorrServer binary")
    parser.add_argument("--rounds", type=int, default=10)
    parser.add_argument(
        "--seek",
        action="store_true",
        help="Time three 8 MiB reads at 0, 192 and 96 MiB instead of reading the entire file",
    )
    parser.add_argument(
        "--verified",
        action="store_true",
        help="Wait for complete verified pieces on both servers (disable ResponsiveMode)",
    )
    parser.add_argument(
        "--piece-kib", type=int, default=256,
        choices=[16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 16384],
        help="BitTorrent piece size in KiB",
    )
    parser.add_argument("media", type=Path)
    run(parser.parse_args())


if __name__ == "__main__":
    main()

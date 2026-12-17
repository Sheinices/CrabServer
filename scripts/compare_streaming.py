#!/usr/bin/env python3
"""Compare direct BitTorrent streaming on Linux, inside a loopback-only network namespace."""

import argparse
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import signal
import socket
import statistics
import struct
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

from check_memory import HTTP, MIB, check, process, wait_for


LOCAL = "127.0.0.1"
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


def memory(pid, name):
    lines = Path(f"/proc/{pid}/status").read_text().splitlines()
    row = next(line for line in lines if line.startswith(name + ":"))
    return round(int(row.split()[1]) / 1024, 2)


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


def configure(child, url):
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
    settings(url, **{**original, **COMMON})
    current = settings(url)
    for field, expected in COMMON.items():
        check(current.get(field) == expected, f"Unexpected {field}: {current.get(field)}")
    time.sleep(0.5)


def stream(url, size, expected):
    request = urllib.request.Request(url, headers={"Range": f"bytes=0-{size - 1}"})
    digest = hashlib.sha256()
    start = time.perf_counter()
    with HTTP.open(request, timeout=90) as reply:
        check(reply.status == 206, f"Unexpected status {reply.status}")
        check(int(reply.getheader("Content-Length")) == size, "Unexpected response length")
        first = reply.read(1)
        delay = time.perf_counter() - start
        digest.update(first)
        while block := reply.read(256 * 1024):
            digest.update(block)
    seconds = time.perf_counter() - start
    check(digest.digest() == expected, "The stream does not match the source file")
    return {
        "first_byte_ms": round(delay * 1000, 2),
        "seconds": round(seconds, 3),
        "mib_per_second": round(size / MIB / seconds, 2),
    }


def trial(name, binary, magnet, size, expected):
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
                configure(server, base)
                idle = memory(server.pid, "VmRSS")
                result = stream(f"{base}/stream/clip.ts?{query}&play", size, expected)
                result["idle_mib"] = idle
                result["peak_mib"] = memory(server.pid, "VmHWM")
                return result
        except Exception:
            print(log.read_text(errors="replace")[-2400:])
            raise


def run(args, work):
    check(os.geteuid() != 0, "Run the benchmark as a regular user")
    check({n for _, n in socket.if_nameindex()} == {"lo"}, "Use an isolated network namespace")
    check(args.rounds > 0, "Use at least one pair of runs")
    source = args.media.resolve()
    size = source.stat().st_size
    with source.open("rb") as file:
        expected = hashlib.file_digest(file, "sha256").digest()
    print(json.dumps({"bytes": size, "sha256": expected.hex(), "common": COMMON}), flush=True)
    seed_log = work / "seed.log"
    command = [args.seed.resolve(), source, "--piece-kib", "256"]
    targets = [("CrabServer", args.crab.resolve()), ("TorrServer", args.torr.resolve())]
    samples = {name: [] for name, _ in targets}
    with process(command, seed_log, signal.SIGINT) as seed:
        info = json.loads(wait_for(seed, seed_log, r'^\{.*"magnet":.*\}$'))
        with tracker(info["peer"]) as url:
            magnet = info["magnet"] + "&" + urllib.parse.urlencode({"tr": url})
            for index in range(args.rounds):
                for name, binary in targets:
                    result = trial(name, binary, magnet, size, expected)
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
    parser.add_argument("--seed", type=Path, required=True, help="local_seed example binary")
    parser.add_argument("--rounds", type=int, default=10)
    parser.add_argument("media", type=Path)
    with tempfile.TemporaryDirectory() as tmp:
        run(parser.parse_args(), Path(tmp))


if __name__ == "__main__":
    main()

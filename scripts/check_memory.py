#!/usr/bin/env python3
"""Exercise a real CrabServer release and a separate, loopback-only seed."""

import argparse
import concurrent.futures
import contextlib
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile
import threading
import time
import urllib.request


ROOT = Path(__file__).resolve().parents[1]
MIB = 1024 * 1024
HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def check(ok, message):
    if not ok:
        raise RuntimeError(message)


def rss_mib(pid):
    value = subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)])
    return int(value.strip()) / 1024


def make_source(path, size_mib):
    with path.open("wb") as file:
        for index in range(size_mib):
            file.write(hashlib.shake_128(str(index).encode()).digest(MIB))
        file.write(b"last short piece")


@contextlib.contextmanager
def process(command, log, stop=signal.SIGTERM):
    env = {k: v for k, v in os.environ.items() if not k.startswith("CRAB_")}
    env.update(RUST_LOG="crabserver=info", NO_COLOR="1")
    with log.open("wb") as out:
        child = subprocess.Popen(command, stdout=out, stderr=out, cwd=ROOT, env=env)
        try:
            yield child
        finally:
            if child.poll() is None:
                child.send_signal(stop)
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()


def wait_for(child, log, pattern):
    deadline = time.monotonic() + 60
    while child.poll() is None and time.monotonic() < deadline:
        match = re.search(pattern, log.read_text(errors="replace"), re.MULTILINE)
        if match:
            return match.group(0)
        time.sleep(0.05)
    raise RuntimeError(f"Startup failed: {log.read_text(errors='replace')[-2048:]}")


class Player:
    def __init__(self, base, source, torrent):
        self.base = base
        self.source = source
        self.torrent = torrent
        self.stream = "/stream/load.bin?link=" + torrent["hash"] + "&index=1"

    def api(self, path, body=None):
        data = json.dumps(body).encode() if body is not None else None
        with HTTP.open(self.base + path, data=data, timeout=30) as response:
            payload = response.read()
            return json.loads(payload) if payload else None

    def warm(self):
        item = self.api("/torrents", {"action": "add", "link": self.torrent["magnet"]})
        check(item["hash"] == self.torrent["hash"], "Unexpected info hash")
        start = time.monotonic()
        result = self.api(self.stream + "&preload")
        while result["stat"] in (1, 2) and time.monotonic() - start < 25:
            time.sleep(0.05)
            result = self.api(self.stream + "&stat")
        check(
            result["preloaded_bytes"] >= result["preload_size"] > 0,
            f"Preload failed: {result}",
        )
        return result["preload_size"]

    def drop(self):
        self.api("/torrents", {"action": "drop", "hash": self.torrent["hash"]})
        status = self.api("/version")
        check(status["reserved_bytes"] == status["cache_bytes"] == 0, "Cache held after drop")

    def read(self, offset, length, cancel=False):
        span = f"bytes={offset}-{offset + length - 1}"
        request = urllib.request.Request(
            self.base + self.stream + "&play",
            headers={"Range": span},
        )
        start = time.monotonic()
        with HTTP.open(request, timeout=30) as response, self.source.open("rb") as file:
            check(response.status == 206, f"Unexpected HTTP {response.status}")
            check(int(response.getheader("Content-Length")) == length, "Bad content length")
            file.seek(offset)
            received = 0
            while True:
                block = response.read(64 * 1024)
                if not block:
                    break
                check(
                    block == file.read(len(block)),
                    f"Corrupt data around offset {offset + received}",
                )
                received += len(block)
                if cancel and received >= 128 * 1024:
                    break
            if cancel:
                check(0 < received < length, "Request was not interrupted")
            else:
                check(received == length, f"Short response: {received} of {length}")
        return round(time.monotonic() - start, 3)


class Sampler:
    def __init__(self, pid, player):
        self.pid = pid
        self.player = player
        self.done = threading.Event()
        self.samples = []
        self.failure = None

    def sample(self):
        rss = rss_mib(self.pid)
        status = self.player.api("/version")
        self.samples.append((rss, status["cache_bytes"], status["reserved_bytes"]))

    def run(self):
        while not self.done.is_set():
            try:
                self.sample()
            except Exception as error:
                self.failure = error
                return
            self.done.wait(0.1)


def measure(player, pid, options):
    limit = options.cache_mib * MIB
    player.api(
        "/settings",
        {
            "action": "set",
            "sets": {
                "CacheSize": limit,
                "PreloadCache": 50,
                "UseDisk": options.disk,
                "TorrentDisconnectTimeout": 20,
            },
        },
    )
    idle = rss_mib(pid)
    sampler = Sampler(pid, player)
    monitor = threading.Thread(target=sampler.run, daemon=True)
    monitor.start()
    try:
        warm_bytes = player.warm()
        sampler.sample()
        size = player.torrent["bytes"]
        passes = []
        for iteration in range(options.loops):
            duration = player.read(0, size)
            print(f"Pass {iteration + 1} verified in {duration:.3f} s", flush=True)
            passes.append(duration)
        for percent in (96, 0, 2, 54, 10, 1, 73, 6):
            player.read(size * percent // 100 + 3, 600 * 1024)
        for index in range(10):
            player.read(size * index // 20, min(size // 4, 80 * MIB), cancel=True)

        parallel = min(4, limit // (options.piece_kib * 1024))
        with concurrent.futures.ThreadPoolExecutor(max_workers=parallel) as pool:
            jobs = [
                pool.submit(player.read, index * size // 5 + 1111, 5 * MIB)
                for index in range(parallel)
            ]
            for job in jobs:
                job.result()
        player.drop()
        released = []
        for index in range(options.reopens):
            player.warm()
            offset = (index * 17 * MIB) % (size - 4 * MIB)
            player.read(offset, 4 * MIB)
            player.drop()
            released.append(rss_mib(pid))
            if (index + 1) % 10 == 0:
                print(f"Verified {index + 1} reopens, RSS {released[-1]:.2f} MiB", flush=True)

        time.sleep(1)
        final = player.api("/version")
        check(final["reserved_bytes"] == final["cache_bytes"] == 0, "Cache held after drop")
    finally:
        sampler.done.set()
        monitor.join()
    if sampler.failure:
        raise sampler.failure
    check(sampler.samples, "No RSS samples")
    peak_rss, cache, reserved = map(max, zip(*sampler.samples))
    check(cache <= limit, "Piece cache exceeded limit")
    check(reserved <= (0 if options.disk else limit), "RAM reservation exceeded budget")
    return {
        "mode": "disk" if options.disk else "ram",
        "file_bytes": size,
        "cache_limit_mib": options.cache_mib,
        "piece_kib": options.piece_kib,
        "preload_bytes": warm_bytes,
        "total_checked_full_pass_bytes": size * options.loops,
        "pass_seconds": passes,
        "seeks": 8,
        "cancellations": 10,
        "parallel_reads": parallel,
        "reopens": options.reopens,
        "rss_after_each_drop_mib": released,
        "samples": len(sampler.samples),
        "idle_rss_mib": idle,
        "peak_rss_mib": peak_rss,
        "after_drop_rss_mib": rss_mib(pid),
        "peak_cache_bytes": cache,
        "peak_reserved_bytes": reserved,
        "after_drop_reserved_bytes": final["reserved_bytes"],
    }


def run(options, tmp):
    target = ROOT / os.environ.get("CARGO_TARGET_DIR", "target") / "release"
    executable = os.environ.get("CRAB_TEST_BIN") or target / "crabserver"
    seed_log = tmp / "seed.log"
    log = tmp / "server.log"
    source = tmp / "load.bin"
    make_source(source, options.file_mib)
    seed_command = [
        target / "examples" / "local_seed",
        source,
        "--piece-kib",
        str(options.piece_kib),
    ]
    with process(seed_command, seed_log, signal.SIGINT) as seed:
        info = json.loads(wait_for(seed, seed_log, r'^\{.*"magnet":.*\}$'))
        command = [
            executable,
            "--offline",
            "--peer",
            info["peer"],
            "--port",
            "0",
            "--path",
            tmp / "server",
            "--memory-mib",
            str(options.cache_mib),
        ]
        with process(command, log) as server:
            url = wait_for(server, log, r"http://127\.0\.0\.1:\d+")
            return measure(Player(url, source, info), server.pid, options)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--loops", type=int, default=1)
    parser.add_argument("--reopens", type=int, default=0, help="Additional add/read/drop cycles")
    parser.add_argument("--file-mib", type=int, default=512)
    parser.add_argument("--cache-mib", type=int, default=16)
    parser.add_argument("--piece-kib", type=int, default=1024)
    parser.add_argument("--disk", action="store_true")
    parser.add_argument("--skip-build", action="store_true")
    options = parser.parse_args()
    if options.reopens < 0:
        parser.error("Use a non-negative number of reopens")
    if options.loops < 1 or options.file_mib < 16 or not 1 <= options.cache_mib <= 32768:
        parser.error("Use at least one pass, a file of 16+ MiB and a cache of 1–32768 MiB")
    if not 16 <= options.piece_kib <= min(options.cache_mib * 1024, 16384):
        parser.error("The piece size must be 16–16384 KiB and fit in the cache")
    if not options.skip_build:
        command = ["cargo", "build", "--release", "--locked", "--example", "local_seed"]
        if not os.environ.get("CRAB_TEST_BIN"):
            command.extend(["--bin", "crabserver"])
        subprocess.run(command, cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory(prefix="crabserver-") as directory:
        print(json.dumps(run(options, Path(directory)), indent=2))


if __name__ == "__main__":
    main()

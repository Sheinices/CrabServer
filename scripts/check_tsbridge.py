#!/usr/bin/env python3
"""Exercise the TSBridge ABI and PRISMA's iOS/tvOS playback requests on macOS."""

import argparse
from contextlib import contextmanager
import ctypes
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time


def bridge(path):
    lib = ctypes.CDLL(str(path.resolve()))
    lib.TSStart.argtypes = [ctypes.c_char_p, ctypes.c_int, ctypes.c_int, ctypes.c_int]
    lib.TSStart.restype = ctypes.c_uint64
    lib.TSGetPort.argtypes = [ctypes.c_uint64]
    lib.TSGetPort.restype = ctypes.c_int
    lib.TSStop.argtypes = [ctypes.c_uint64]
    lib.TSStop.restype = None
    return lib


def request(port, route, payload=None, headers=None, status=200):
    connection = HTTPConnection("127.0.0.1", port, timeout=20)
    try:
        if payload is None:
            connection.request("GET", route, headers=headers or {})
        else:
            body = json.dumps(payload).encode()
            fields = {"Content-Type": "application/json", **(headers or {})}
            connection.request("POST", route, body, fields)
        response = connection.getresponse()
        data = response.read()
        if response.status != status:
            raise RuntimeError(f"{route} returned {response.status}: {data[:200]!r}")
        return data
    finally:
        connection.close()


@contextmanager
def process(*args):
    env = {key: value for key, value in os.environ.items() if not key.startswith("CRAB_")}
    child = subprocess.Popen(args, stdout=subprocess.PIPE, env=env)
    try:
        yield child
    finally:
        if child.poll() is None:
            child.terminate()
        try:
            child.wait(timeout=10)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
        child.stdout.close()


def prepare_catalogue(server, path, port, seed):
    # Import the local peer with the standalone test server. The library used
    # by applications keeps its normal restrictions on local source addresses.
    with process(
        server, "--offline", "--allow-local-sources",
        "--ip", "127.0.0.1", "--port", str(port), "--path", path,
    ) as child:
        for _ in range(150):
            if child.poll() is not None:
                raise RuntimeError("fixture server exited")
            try:
                request(port, "/echo")
                break
            except ConnectionRefusedError:
                time.sleep(0.1)
        settings = {"DisableDHT": True, "DisableUPNP": True, "RetrackersMode": 0}
        request(port, "/settings", {"action": "set", "sets": settings})
        link = seed["magnet"] + "&x.pe=" + seed["peer"]
        added = request(port, "/torrents", {"action": "add", "link": link, "save_to_db": True})
        assert json.loads(added)["hash"] == seed["hash"]
        request(port, "/shutdown", {"confirm": True})
        assert child.wait(timeout=10) == 0


def check_stream(port, info_hash, source):
    route = f"/stream?link={info_hash}&index=1&play"
    size = source.stat().st_size
    with source.open("rb") as media:
        for start in [0, size - 32768, 250000]:
            headers = {"Range": f"bytes={start}-{start + 32767}"}
            part = request(port, route, headers=headers, status=206)
            media.seek(start)
            assert len(part) == 32768 and part == media.read(32768), start
    print("Three video ranges match the source, including a backwards seek")


def configure(port, path, mobile):
    settings = {
        "StoreSettingsInJson": True,
        "UseDisk": True,
        "CacheSize": (128 if mobile else 256) * 1024 * 1024,
        "PreloadCache": 25 if mobile else 50,
        "ReaderReadAHead": 50 if mobile else 95,
        "RemoveCacheOnDrop": True,
        "DisableUpload": True,
        "TorrentsSavePath": str(path),
    }
    if mobile:
        settings.update(EnableDLNA=False, EnableBonjour=False, ConnectionsLimit=20)
    request(port, "/settings", {"action": "set", "sets": settings})
    stored = json.loads(request(port, "/settings", {"action": "get"}))
    for key, value in settings.items():
        if key != "StoreSettingsInJson":
            assert stored[key] == value, (key, stored.get(key))
    assert json.loads(request(port, "/storage/settings"))["settings"] == "json"
    assert (path / "crabserver-json/settings.json").is_file()
    assert not stored["EnableDLNA"] and not stored["EnableBonjour"]
    origin = {"Origin": "https://prisma.ws"}
    web = json.loads(request(port, "/settings", {"action": "get"}, headers=origin))
    assert web["CacheSize"] == settings["CacheSize"] and "TorrentsSavePath" not in web


def verify(lib, server, path, seed, source):
    directory = os.fsencode(path)
    with socket.socket() as busy:
        busy.bind(("127.0.0.1", 0))
        port = busy.getsockname()[1]
        busy.listen()
        assert lib.TSStart(directory, port, 128, 1) == 0
    prepare_catalogue(server, path, port, seed)

    previous = 0
    for cycle in range(4):
        mobile = cycle % 2 == 0
        limit = 128 if mobile else 8192
        handle = lib.TSStart(directory, port, limit, 1)
        assert handle and lib.TSGetPort(handle) == port
        try:
            lib.TSStop(previous)
            assert lib.TSGetPort(previous) == -1
            second = lib.TSStart(directory, port, limit, 1)
            assert second and second != handle
            assert not lib.TSStart(directory, port, limit, 0)
            lib.TSStop(second)
            assert lib.TSGetPort(handle) == port and lib.TSGetPort(second) == -1
            assert request(port, "/echo").startswith(b"CrabServer ")
            assert b"CrabServer" in request(port, "/")
            version = json.loads(request(port, "/version"))
            assert version["addresses"] == ["127.0.0.1"] and version["prisma"]
            assert not version["cast"] and not version["hls"]
            assert not json.loads(request(port, "/ffp/status"))["available"]
            configure(port, path, mobile)
            if cycle in (0, 3):
                check_stream(port, seed["hash"], source)

            patch = {"DisableUpload": False, "EnableDLNA": True, "EnableBonjour": True}
            patch.update(CacheSize=512 * 1024 * 1024, TorrentsSavePath="/not-the-container")
            request(port, "/settings", {"action": "set", "sets": patch})
            stored = json.loads(request(port, "/settings", {"action": "get"}))
            assert stored["DisableUpload"] and not stored["EnableDLNA"]
            assert stored["TorrentsSavePath"] == str(path) and not stored["EnableBonjour"]
            assert stored["CacheSize"] == min(512, limit) * 1024 * 1024
            if cycle == 2:
                request(port, "/shutdown", {"confirm": True})
        finally:
            before = time.monotonic()
            lib.TSStop(handle)
            lib.TSStop(handle)
            delay = time.monotonic() - before
        previous = handle
        assert lib.TSGetPort(handle) == -1
        with socket.socket() as probe:
            assert probe.connect_ex(("127.0.0.1", port)) != 0
        assert delay < 2, delay
        print("iOS" if mobile else "tvOS", f"cycle {cycle + 1}, stop {delay:.3f}s")
    print("TSBridge PASS")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("library", type=Path)
    parser.add_argument("--server", type=Path, default=Path("target/debug/crabserver"))
    parser.add_argument("--seed", type=Path, default=Path("target/debug/examples/local_seed"))
    parser.add_argument("--video", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        root = Path(work).resolve()
        source = args.video
        if not source:
            source = root / "Fixture.mkv"
            source.write_bytes(os.urandom(3 * 1024 * 1024 + 271))
        with process(args.seed, source, "--piece-kib", "64") as peer:
            seed = json.loads(peer.stdout.readline())
            verify(bridge(args.library), args.server, root / "Призма", seed, source)


if __name__ == "__main__":
    main()

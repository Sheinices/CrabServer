#!/usr/bin/env python3
"""Measure HLS server and codec RSS together, with an isolated BitTorrent seed."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time

from check_memory import HTTP, ROOT, Player, check, process, wait_for


def media(path, hdr, full_hd=False):
    if hdr:
        source = (
            "testsrc2=s=3840x2160:r=24,format=yuv420p10le,"
            "setparams=range=limited:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc"
        )
        video = [
            "-c:v", "libx265", "-preset", "ultrafast", "-crf", "21",
            "-x265-params", "colorprim=9:transfer=16:colormatrix=9:pools=4:frame-threads=2:"
            "log-level=error:keyint=48:min-keyint=48:no-scenecut=1",
        ]
        audio = ["-ac", "6", "-b:a", "448k"]
    elif full_hd:
        source = "testsrc2=s=1920x1080:r=24"
        video = [
            "-c:v", "libx265", "-preset", "ultrafast", "-crf", "21",
            "-x265-params", "pools=4:frame-threads=2:log-level=error:"
            "keyint=48:min-keyint=48:no-scenecut=1",
            "-pix_fmt", "yuv420p",
        ]
        audio = ["-ac", "6", "-b:a", "448k"]
    else:
        source = "testsrc2=s=1280x720:r=25"
        video = [
            "-threads", "4", "-c:v", "libx264", "-preset", "veryfast",
            "-crf", "20", "-g", "50", "-sc_threshold", "0",
        ]
        audio = ["-ac", "2"]
    command = [
        "ffmpeg", "-nostdin", "-v", "error",
        "-f", "lavfi", "-i", source,
        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
        "-t", "24", *video, *audio, "-c:a", "ac3", path,
    ]
    subprocess.run(command, check=True)


def memory(pid):
    # RSS may double-count shared pages. Collect one ps snapshot so the
    # aggregate peak is never a sum of unrelated peaks from different times.
    rows = subprocess.check_output(["ps", "-A", "-o", "pid=,ppid=,rss="]).splitlines()
    processes = {}
    for row in rows:
        child, parent, rss = map(int, row.split())
        processes[child] = (parent, rss)
    server = processes[pid][1]
    direct = {child for child, (parent, _) in processes.items() if parent == pid}
    codecs = sum(
        rss for child, (parent, rss) in processes.items()
        if child in direct or parent in direct
    )
    return server / 1024, codecs / 1024


def observe(pid, done):
    samples = []
    while not done.is_set():
        samples.append(memory(pid))
        done.wait(0.025)
    check(bool(samples), "No memory samples")
    return {
        "sample_count": len(samples),
        "server_peak_mib": round(max(server for server, _ in samples), 2),
        "children_peak_mib": round(max(child for _, child in samples), 2),
        "combined_peak_mib": round(max(sum(sample) for sample in samples), 2),
    }


def fetch(player, path, box=None):
    with HTTP.open(player.base + path, timeout=90) as response:
        body = response.read()
        if box:
            check(body[4:8] == box, "Unexpected fragment format")
            return len(body)
        return body.decode(), response.headers


def playback(player, mode, options):
    info = player.torrent
    added = player.api("/torrents", {"action": "add", "link": info["magnet"]})
    check(added["hash"] == info["hash"], "Unexpected info hash")
    prefix = "/gst/" + info["hash"]
    probe = player.api(prefix + "/probe?index=1")
    track = probe["Tracks"][0]
    if options.hdr:
        check(track["Codec"] == "hevc" and track["VideoTransfer"] == "pq", "Missing HDR10")
    elif options.full_hd:
        check(track["Codec"] == "hevc" and track["Width"] == 1920, "Missing Full HD HEVC")
    else:
        check(track["Codec"] == "h264", "Probe did not find H.264")
    master, headers = fetch(player, prefix + "/master.m3u8?index=1&audio=0")
    selected = headers.get("x-crabserver-video", "ffmpeg")
    expected = mode.removesuffix("-decode")
    check(selected == expected, f"Expected {expected}, got {selected}")
    if options.hdr and mode != "copy-h265":
        check(headers.get("x-crabserver-tone-map") == "pq-to-bt709", "Missing tone mapping")
    variant = next(line for line in master.splitlines() if line.startswith("/gst/"))
    playlist, _ = fetch(player, variant)
    parts = [line for line in playlist.splitlines() if line.startswith("/gst/")]
    expected_count = 12 if options.hdr and mode == "copy-h265" else 4
    check(len(parts) == expected_count, f"Expected {expected_count} segments: {playlist}")
    start = time.monotonic()
    size = fetch(player, prefix + "/init.mp4?audio=0", b"ftyp")
    elapsed = []
    order = list(range(len(parts)))
    if not options.sequential:
        order[1], order[2] = order[2], order[1]
    for number in order:
        size += fetch(player, parts[number], b"moof")
        elapsed.append(round(time.monotonic() - start, 3))
        start = time.monotonic()
    player.api("/gst/remove?hash=" + info["hash"])
    status = player.api("/version")
    check(status["reserved_bytes"] == status["cache_bytes"] == 0, "Held cache after remove")
    return size, elapsed


def measure(player, pid, mode, options):
    settings = player.api("/gst/settings")
    config = settings["config"]
    if mode != "ffmpeg":
        config.update(
            TranscodeH264=mode != "copy-h264",
            TranscodeH265=mode != "copy-h265",
            HDRToSDR=options.hdr and mode != "copy-h265",
            GPUToneMapping=options.gpu_tone and not mode.startswith("copy-") and mode != "x264",
            UseGPU=not mode.startswith("copy-") and mode != "x264",
            HardwareDecoding=mode.endswith("-decode"),
        )
        player.api("/gst/settings", {"action": "set", "config": config})
    done = threading.Event()
    start = time.monotonic()
    size = 0
    idle = []
    timings = []
    with ThreadPoolExecutor(max_workers=1) as pool:
        observer = pool.submit(observe, pid, done)
        try:
            for _ in range(options.loops):
                length, elapsed = playback(player, mode, options)
                size += length
                timings.append(elapsed)
                time.sleep(0.1)
                server, children = memory(pid)
                check(children == 0, "Codec still running after remove")
                idle.append(round(server, 2))
        finally:
            done.set()
        result = observer.result()
    check(result["children_peak_mib"] > 0, "Missed codec process")
    result.update(
        elapsed_seconds=round(time.monotonic() - start, 2),
        output_bytes=size,
        after_close_mib=idle,
        segment_seconds=timings,
        playback_seconds=[round(sum(run), 3) for run in timings],
    )
    return result


def run(tmp, binary, worker, seed_binary, options):
    caps = json.loads(subprocess.check_output([worker, "--check"]))
    if options.gpu_tone:
        check(caps.get("gpu_tone_mapping"), "No compatible GPU found for HDR conversion")
    modes = []
    codec = "h265" if options.hdr or options.full_hd else "h264"
    if caps[codec + "_remux"]:
        modes.append("copy-" + codec)
    encoders = caps.get("hardware_encoders") or []
    if options.gpu_tone:
        check(encoders or caps["videotoolbox"], "No compatible hardware H.264 encoder")
    if encoders:
        modes.append(encoders[0].replace("video_toolbox", "videotoolbox").replace("_", "-"))
    elif caps["videotoolbox"]:
        modes.append("videotoolbox")
    if options.hdr and caps["videotoolbox_decode"] and "videotoolbox" in modes:
        modes.append("videotoolbox-decode")
    if caps["x264"]:
        modes.append("x264")
    if options.ffmpeg:
        modes.append("ffmpeg")
    source = tmp / "test.mkv"
    media(source, options.hdr, options.full_hd)
    result = {
        "version": caps["version"],
        "gpu_tone_mapping": caps.get("gpu_tone_mapping"),
        "gpu_tone_requested": options.gpu_tone,
        "source_bytes": source.stat().st_size,
        "hdr": options.hdr,
        "full_hd": options.full_hd,
        "sequential": options.sequential,
        "cache_mib": 8,
        "loops": options.loops,
        "results": {},
    }
    seed_log = tmp / "seed.log"
    with process([seed_binary, source, "--piece-kib", "256"], seed_log, signal.SIGINT) as seed:
        info = json.loads(wait_for(seed, seed_log, r'^\{.*"magnet":.*\}$'))
        for mode in modes:
            log = tmp / (mode + ".log")
            args = [
                binary, "--offline", "--peer", info["peer"], "--port", "0",
                "--path", tmp / mode, "--memory-mib", "8",
            ]
            if mode == "ffmpeg":
                args.append("--hls")
            else:
                args.extend(["--gst", "--gst-worker", worker])
            with process(args, log) as server:
                base = wait_for(server, log, r"http://127\.0\.0\.1:\d+")
                player = Player(base, source, info)
                result["results"][mode] = measure(player, server.pid, mode, options)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--loops", type=int, default=3)
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--ffmpeg", action="store_true", help="Also test the --hls engine")
    group.add_argument("--hdr", action="store_true", help="Use 4K HDR10 HEVC and AC3 5.1")
    group.add_argument("--full-hd", action="store_true", help="Use 1080p HEVC and AC3 5.1")
    parser.add_argument("--sequential", action="store_true", help="Read adjacent fragments without seeking")
    parser.add_argument(
        "--gpu-tone",
        action="store_true",
        help="Use GPU tone mapping with --hdr and hardware H.264 encoding",
    )
    parser.add_argument("--skip-build", action="store_true")
    options = parser.parse_args()
    if options.gpu_tone and not options.hdr:
        parser.error("--gpu-tone requires --hdr")
    if options.loops < 1:
        parser.error("--loops must be at least one")
    target = ROOT / os.environ.get("CARGO_TARGET_DIR", "target")
    release = target / "release"
    binary = Path(os.environ.get("CRAB_TEST_BIN") or release / "crabserver").resolve()
    sibling = binary.with_name("crabserver-gst")
    worker = os.environ.get("CRAB_TEST_GST_WORKER")
    if not worker and os.environ.get("CRAB_TEST_BIN") and sibling.is_file():
        worker = sibling
    if not options.skip_build:
        command = ["cargo", "build", "--release", "--locked", "--example", "local_seed"]
        if not os.environ.get("CRAB_TEST_BIN"):
            command.extend(["--bin", "crabserver"])
        subprocess.run(command, cwd=ROOT, check=True)
        if not worker:
            subprocess.run(
                [sys.executable, "scripts/gst_cargo.py", "build", "--release", "--locked"],
                cwd=ROOT,
                check=True,
            )
    worker = Path(worker or target / "gst" / "release" / "crabserver-gst").resolve()
    with tempfile.TemporaryDirectory(prefix="crabserver-gst-") as directory:
        results = run(Path(directory), binary, worker, release / "examples" / "local_seed", options)
        print(json.dumps(results, indent=2))


if __name__ == "__main__":
    main()

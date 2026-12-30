"""Exercise the OpenWrt update worker with a private install, fake GitHub and procd."""

import hashlib
import io
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest


UPDATER = Path(__file__).parent / "openwrt/update.sh"
FUNCTIONS = UPDATER.read_text(encoding="utf-8").rsplit('main "$@"', 1)[0]
ARCHITECTURES = {
    "amd64": ("0201", "3e00"),
    "arm64": ("0201", "b700"),
    "arm7": ("0101", "2800"),
    "mipsel": ("0101", "0800"),
    "mips": ("0102", "0008"),
}


def executable(version, arch="arm64"):
    elf, machine = ARCHITECTURES[arch]
    header = bytes.fromhex("7f454c46" + elf + "00" * 12 + machine)
    return header + f"\nCrabServer {version}\n".encode()


# Only mock the operating system, release metadata and the transport. The actual
# worker verifies both checksums, extracts a single member and performs the swap.
FIXTURE = r"""
runtime=$TEST_ROOT/run
config=$TEST_ROOT/config
service=$TEST_ROOT/service
mkdir -p "$runtime"

uci() {
    case "$*" in
        '-q get crabserver.main.directory') echo "$TEST_ROOT/server" ;;
        '-q get crabserver.main.lite') echo "$TEST_LITE" ;;
        '-q get crabserver.main.port') echo 8090 ;;
        'changes crabserver') printf '%s' "$TEST_PENDING" ;;
        *) exit 2 ;;
    esac
}

fetch() {
    echo "$1" >> "$TEST_ROOT/requests"
    case "$1" in
        "$api") [ "$TEST_NETWORK" = 1 ] && echo metadata > "$2" ;;
        "$downloads/$TEST_TAG/$TEST_FILE.sha256") cp "$TEST_ROOT/sum" "$2" ;;
        "$downloads/$TEST_TAG/$TEST_FILE") cp "$TEST_ROOT/archive" "$2" ;;
        *) return 1 ;;
    esac
}

attribute() {
    case "$1" in
        '@.tag_name') echo "$TEST_TAG" ;;
        '@.draft') echo false ;;
        '@.prerelease') echo "$TEST_PREVIEW" ;;
        *) return 1 ;;
    esac
}

asset() {
    case "$1/$2" in
        "$TEST_FILE/digest") echo "$TEST_DIGEST" ;;
        "$TEST_FILE.sha256/digest") echo "$TEST_SUM_DIGEST" ;;
        "$TEST_FILE/size") echo "$TEST_SIZE" ;;
        *) return 1 ;;
    esac
}

traffic() {
    if [ "$TEST_TRAFFIC" = cancel ]; then
        touch "$runtime/cancel"
        echo busy
    else
        echo idle
    fi
}

healthy() {
    if [ "$TEST_FAIL_START" = 1 ]; then
        cmp -s "$binary" "$TEST_ROOT/original"
    fi
}

sleep() {
    :
}

logger() {
    :
}
"""


class UpdateTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.server = self.root / "server"
        self.server.mkdir()
        (self.server / "data").mkdir()
        (self.server / "data/marker").write_text("keep", encoding="utf-8")
        (self.root / "config").write_text("unchanged", encoding="utf-8")
        self.script("service", """
            case "$1" in
                running) [ "$TEST_RUNNING" = 1 ] ;;
                restart) echo restart >> "$TEST_ROOT/restarts" ;;
                *) exit 2 ;;
            esac
        """)
        self.script("start-stop-daemon", """
            [ "$1" = -S ] && [ "$2" = -c ] && [ "$3" = crabserver:crabserver ] || exit 2
            [ "$6" = -x ] && [ "$8" = -- ] && [ "$9" = --version ] || exit 2
            tail -n 1 "$7"
        """)
        self.options = {
            "ROOT": str(self.root),
            "LITE": "0",
            "RUNNING": "1",
            "FAIL_START": "0",
            "PENDING": "",
            "TRAFFIC": "idle",
            "NETWORK": "1",
            "PREVIEW": "false",
        }
        self.package()

    def script(self, name, body):
        path = self.root / name
        path.write_text("#!/bin/sh\nset -eu\n" + body, encoding="utf-8")
        path.chmod(0o755)

    def package(
        self,
        current="0.9.9",
        latest="0.10.0",
        lite=False,
        arch="arm64",
        candidate_arch=None,
        candidate_version=None,
    ):
        suffix = "-lite" if lite else ""
        name = "CrabServer-Lite" if lite else "CrabServer"
        file = f"{name}-openwrt-{arch}.tar.gz"
        self.original = executable(current + suffix, arch)
        self.candidate = executable(candidate_version or latest + suffix, candidate_arch or arch)
        (self.root / "original").write_bytes(self.original)
        binary = self.server / "CrabServer"
        binary.write_bytes(self.original)
        binary.chmod(0o755)
        archive = self.root / "archive"
        with tarfile.open(archive, "w:gz") as tar:
            for path, data in [
                ("./CrabServer", self.candidate),
                ("./data/marker", b"do not unpack"),
                ("./setup.sh", b"exit 9"),
            ]:
                info = tarfile.TarInfo(path)
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        checksum = f"{digest}  {file}\n".encode()
        (self.root / "sum").write_bytes(checksum)
        self.options.update(
            FILE=file,
            TAG=f"v{latest}",
            SIZE=str(archive.stat().st_size),
            DIGEST="sha256:" + digest,
            SUM_DIGEST="sha256:" + hashlib.sha256(checksum).hexdigest(),
            LITE="1" if lite else "0",
        )

    def run_worker(self, command, expected="idle", **settings):
        env = {f"TEST_{key}": value for key, value in {**self.options, **settings}.items()}
        env["PATH"] = str(self.root) + os.pathsep + os.environ["PATH"]
        result = subprocess.run(
            ["sh", "-c", FUNCTIONS + FIXTURE + "\ninstallation\nworker " + command],
            env=env,
            cwd=self.root,
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(result.returncode == 0, expected in ("idle", "updated"), result.stderr)
        self.assertEqual((self.root / "run/phase").read_text().strip(), expected, result.stderr)
        wanted = self.candidate if expected == "updated" else self.original
        self.assertEqual((self.server / "CrabServer").read_bytes(), wanted)
        self.assertEqual((self.server / "data/marker").read_text(), "keep")
        self.assertEqual((self.root / "config").read_text(), "unchanged")
        self.assertFalse((self.server / "setup.sh").exists())
        self.assertFalse(list(self.server.glob(".crabserver-update.*")))

    def test_check_only_fetches_metadata_and_install_keeps_profile_and_data(self):
        for arch in ARCHITECTURES:
            for lite in (False, True):
                with self.subTest(arch=arch, lite=lite):
                    self.package(arch=arch, lite=lite)
                    requests = self.root / "requests"
                    requests.write_text("", encoding="utf-8")
                    self.run_worker("check")
                    self.assertEqual(len(requests.read_text().splitlines()), 1)
                    self.run_worker("install", "updated")
                    self.assertTrue(requests.read_text().splitlines()[-1].endswith(self.options["FILE"]))

    def test_idle_keepalive_requires_an_explicit_zero_reader_count(self):
        script = FUNCTIONS + r"""
            connections() {
                echo "$TEST_STATE"
            }
            guest_readers() {
                [ -n "$TEST_READERS" ] || return 1
                echo "$TEST_READERS"
            }
            traffic
        """
        cases = [
            ("idle", "", "idle"),
            ("busy", "0", "busy"),
            ("connected", "", "busy"),
            ("connected", "1", "busy"),
            ("connected", "0", "idle"),
            ("stopped", "0", "stopped"),
        ]
        for state, readers, expected in cases:
            with self.subTest(state=state, readers=readers):
                result = subprocess.run(
                    ["sh", "-c", script],
                    env={"TEST_STATE": state, "TEST_READERS": readers},
                    check=True,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(result.stdout.strip(), expected)

    def test_stopped_service_stays_stopped(self):
        self.run_worker("check")
        self.run_worker("install", "updated", RUNNING="0")
        self.assertFalse((self.root / "restarts").exists())

    def test_restart_failure_rolls_back_executable_and_restarts_old_service(self):
        self.run_worker("check")
        self.run_worker("install", "restored", FAIL_START="1")
        self.assertEqual((self.root / "restarts").read_text().splitlines(), ["restart", "restart"])

    def test_no_downgrades_unready_packages_or_silent_switch_to_another_version(self):
        for tag in ("v0.9.9", "0.9.8"):
            with self.subTest(tag=tag):
                self.run_worker("check", TAG=tag)
                self.run_worker("install", "changed")
        self.run_worker("check", SUM_DIGEST="")
        self.run_worker("install", "changed")
        self.run_worker("check")
        self.run_worker("install", "changed", TAG="v0.10.1")
        self.run_worker("check")
        self.run_worker("install", "changed", DIGEST="sha256:" + "1" * 64)
        self.assertFalse((self.root / "restarts").exists())

    def test_rejects_bad_metadata_and_offline_checks(self):
        for key, value in [
            ("PREVIEW", "true"),
            ("TAG", "v0.10.0-beta"),
            ("TAG", "v1.0.0/other"),
            ("DIGEST", "sha256:bad"),
            ("SIZE", "2147483648"),
        ]:
            with self.subTest(key=key):
                self.run_worker("check", "metadata", **{key: value})
        self.run_worker("check", "network", NETWORK="0")

    def test_mismatch_and_cancellation_leave_running_version_intact(self):
        for key, value in [
            ("candidate_arch", "mips"),
            ("candidate_version", "0.10.0-lite"),
            ("candidate_version", "0.9.7"),
        ]:
            with self.subTest(key=key):
                self.package(**{key: value})
                self.run_worker("check")
                self.run_worker("install", "incompatible")
        self.package()
        self.run_worker("check")
        self.run_worker("install", "changed", PENDING="edits")
        self.run_worker("install", "cancelled", TRAFFIC="cancel")
        self.assertFalse((self.root / "restarts").exists())

    def test_corrupt_content_is_rejected_before_restart(self):
        for name in ("sum", "archive"):
            with self.subTest(name=name):
                self.package()
                self.run_worker("check")
                path = self.root / name
                path.write_bytes(b"X" + path.read_bytes()[1:])
                self.run_worker("install", "integrity")
        self.assertFalse((self.root / "restarts").exists())


if __name__ == "__main__":
    unittest.main()

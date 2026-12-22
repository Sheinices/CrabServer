"""Checks for the Linux installer. All writes stay in temporary directories."""

import hashlib
import io
import json
import os
from pathlib import Path
import socket
import tarfile
import tempfile
import unittest
from unittest.mock import Mock, patch
from urllib.error import HTTPError

import install


SCRIPTS = Path(__file__).resolve().parent
NAME = "CrabServer-linux-arm64.tar.gz"


def make_archive(folder, files, name=NAME):
    archive = folder / name
    with tarfile.open(archive, "w:gz") as bundle:
        for path, data in files:
            entry = tarfile.TarInfo(path)
            if data is None:
                entry.type = tarfile.SYMTYPE
                entry.linkname = "/bin/sh"
                bundle.addfile(entry)
            else:
                entry.size = len(data)
                bundle.addfile(entry, io.BytesIO(data))
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    (folder / (name + ".sha256")).write_text(f"{digest}  {name}\n", encoding="ascii")
    return archive


def release(tag, name=NAME, **kwargs):
    return {
        "tag_name": tag,
        "prerelease": False,
        "draft": False,
        "assets": [
            {"name": file, "state": "uploaded"}
            for file in (name, name + ".sha256")
        ],
        **kwargs,
    }


class InstallerTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.downloads = self.root / "downloads"
        self.downloads.mkdir()
        self.output = self.root / "installer"
        self.output.mkdir()
        quiet = patch("builtins.print")
        quiet.start()
        self.addCleanup(quiet.stop)

    def test_bootstrap_pins_current_installer(self):
        bootstrap = (SCRIPTS / "install.sh").read_text(encoding="utf-8")
        digest = hashlib.sha256((SCRIPTS / "install.py").read_bytes()).hexdigest()
        self.assertIn(f"installer_sha256={digest}\n", bootstrap)

    def test_systemd_unit_matches_manual_setup(self):
        manual = (SCRIPTS.parent / "docs/linux.md").read_text(encoding="utf-8")
        self.assertIn(install.UNIT, manual)

    @patch("sys.maxsize", 2**63 - 1)
    def test_64_bit_architectures(self):
        targets = {"x86_64": "amd64", "amd64": "amd64", "aarch64": "arm64", "arm64": "arm64"}
        for machine, arch in targets.items():
            with patch("platform.machine", return_value=machine):
                self.assertEqual(install.asset_name(), f"CrabServer-linux-{arch}.tar.gz")
                self.assertIn("gst", dict(install.media_options()))

    @patch("sys.maxsize", 2**31 - 1)
    def test_armv7_archive_and_media_on_32_bit_systems(self):
        name = "CrabServer-linux-arm7.tar.gz"
        make_archive(self.downloads, [("./CrabServer", b"armhf")], name)
        for machine in ("armv7l", "armv8l", "aarch64", "arm64"):
            with self.subTest(machine=machine), patch("platform.machine", return_value=machine):
                self.assertEqual(install.asset_name(), name)
                self.assertEqual(install.select_release("direct", None, self.downloads), (None, name))
                self.assertEqual(set(dict(install.media_options())), {"direct", "ffmpeg"})
        for machine in ("armv6l", "armv7b", "i686", "x86_64"):
            with self.subTest(machine=machine), patch("platform.machine", return_value=machine):
                with self.assertRaises(install.InstallError):
                    install.asset_name()

    @patch("http.client.HTTPConnection")
    def test_server_version_comes_from_header_not_player_specific_body(self, connection):
        echo = Mock(status=200)
        echo.getheader.return_value = "CrabServer 9.18.304"
        echo.read.side_effect = AssertionError("The player response is not a version API")
        connection.return_value.getresponse.side_effect = [echo, Mock(status=401)]
        reported = install.verify_server(8090, True, "v9.18.304")
        self.assertEqual(reported, "CrabServer 9.18.304")
        echo.getheader.assert_called_once_with("X-CrabServer-Version", "")

    @patch("http.client.HTTPConnection")
    def test_wrong_version_after_update_is_not_success(self, connection):
        echo = Mock(status=200)
        echo.getheader.return_value = "CrabServer 9.18.304"
        connection.return_value.getresponse.return_value = echo
        with self.assertRaisesRegex(install.InstallError, "v9.18.305"):
            install.verify_server(8090, False, "v9.18.305")

    @patch("platform.machine", return_value="aarch64")
    def test_release_selection_and_verified_download(self, machine):
        archive = make_archive(self.downloads, [("./CrabServer", b"test")])
        releases = [
            release("v0.3.0", draft=True),
            release("v0.2.4", prerelease=True),
            release("v0.2.3", assets=[]),
            release("v0.2.2", assets=[{"name": NAME, "state": "uploaded"}]),
            release("v0.2.1"),
        ]
        url = f"{install.RELEASES}/download/v0.2.1/{NAME}"
        contents = {
            install.API + "?per_page=20": json.dumps(releases).encode(),
            url: archive.read_bytes(),
            url + ".sha256": (self.downloads / (NAME + ".sha256")).read_bytes(),
        }
        with patch.object(install, "open_url", side_effect=lambda u: io.BytesIO(contents[u])):
            selected = install.select_release("direct", None, None)
            self.assertEqual(selected, ("v0.2.1", NAME))
            install.download(self.output, *selected, None, "direct")
        self.assertEqual((self.output / "CrabServer").read_bytes(), b"test")
        self.assertFalse((self.output / "crabserver-gst").exists())

    @patch("platform.machine", return_value="aarch64")
    def test_pinned_release_and_gst_variant(self, machine):
        variant = "CrabServer-linux-arm64-gst.tar.gz"
        item = release("v0.2.1")
        item["assets"].extend(release("v0.2.1", variant)["assets"])
        with patch.object(install, "fetch", return_value=json.dumps(item)) as fetch:
            self.assertEqual(install.select_release("gst", "0.2.1", None), ("v0.2.1", variant))
            self.assertEqual(fetch.call_args.args[0], install.API + "/tags/v0.2.1")
            self.assertEqual(install.select_release("direct", "v0.2.1", None), ("v0.2.1", NAME))
            with self.assertRaises(install.InstallError):
                install.select_release("direct", "v0.2.1/../file", None)

    @patch("platform.machine", return_value="aarch64")
    def test_numeric_tag_for_pinned_release(self, _machine):
        tagged = install.API + "/tags/v0.2.4"
        numeric = install.API + "/tags/0.2.4"
        missing = HTTPError(tagged, 404, "Not Found", {}, io.BytesIO())
        with patch.object(install, "fetch", side_effect=[missing, json.dumps(release("0.2.4"))]) as fetch:
            self.assertEqual(install.select_release("gst", "0.2.4", None), ("0.2.4", NAME))
            self.assertEqual([call.args[0] for call in fetch.call_args_list], [tagged, numeric])

    def test_pinned_release_does_not_retry_other_errors_or_accept_another_tag(self):
        denied = HTTPError(install.API, 403, "Forbidden", {}, io.BytesIO())
        self.addCleanup(denied.close)
        with patch.object(install, "fetch", side_effect=denied) as fetch:
            with self.assertRaises(HTTPError):
                install.select_release("gst", "0.2.4", None)
            fetch.assert_called_once()

        missing = HTTPError(install.API, 404, "Not Found", {}, io.BytesIO())
        with patch.object(install, "fetch", side_effect=[missing, json.dumps(release("0.2.5"))]):
            with self.assertRaises(install.InstallError):
                install.select_release("gst", "0.2.4", None)

    @patch("platform.machine", return_value="aarch64")
    def test_local_install_does_not_contact_github(self, machine):
        files = [("CrabServer", b"app"), ("./crabserver-gst", b"worker"), ("../outside", b"x")]
        make_archive(self.downloads, files)
        with patch.object(install, "open_url", side_effect=AssertionError):
            package = install.select_release("gst", None, self.downloads)
            install.download(self.output, *package, self.downloads, "gst")
        self.assertEqual((self.output / "crabserver-gst").read_bytes(), b"worker")
        self.assertFalse((self.root / "outside").exists())

    def test_bad_checksum_stops_before_extraction(self):
        path = make_archive(self.downloads, [("CrabServer", b"app")])
        path.write_bytes(b"broken")
        with self.assertRaisesRegex(install.InstallError, "SHA-256"):
            install.download(self.output, None, NAME, self.downloads, "direct")
        self.assertFalse((self.output / "CrabServer").exists())

    def test_missing_worker_duplicate_and_link_are_rejected(self):
        for entries in (
            [("CrabServer", b"app")],
            [("CrabServer", b"a"), ("./CrabServer", b"b")],
            [("CrabServer", None)],
        ):
            with self.subTest(entries=entries), tempfile.TemporaryDirectory() as output:
                make_archive(self.downloads, entries)
                with self.assertRaises(install.InstallError):
                    install.download(Path(output), None, NAME, self.downloads, "gst")

    def test_account_edit_preserves_other_users(self):
        accounts = {"alice": "old", "bob": "keep"}
        with patch("builtins.input", side_effect=["2", "1", "bad:name", "bob", "new"]):
            replies = ["", "short", "not matching", "not the same", "matches now!", "matches now!"]
            with patch("getpass.getpass", side_effect=replies):
                enabled, updated = install.ask_accounts(True, accounts)
        self.assertTrue(enabled)
        self.assertEqual(updated, {"new": "matches now!", "bob": "keep"})
        self.assertEqual(accounts["alice"], "old")
        self.assertNotIn("match", repr(install.Settings(accounts=updated)))

    def test_auth_off_keeps_file_and_login_prompt_is_hidden(self):
        with patch("builtins.input", side_effect=["4"]):
            self.assertEqual(install.ask_accounts(True, {"user": "old"}), (False, None))
        with patch("builtins.input", side_effect=["", "user"]):
            with patch("getpass.getpass", side_effect=install.getpass.GetPassWarning):
                with self.assertRaises(install.getpass.GetPassWarning):
                    install.ask_accounts(False, {}, suggest_login=True)

    def test_occupied_port_reprompts(self):
        with socket.socket() as busy:
            busy.bind((install.LOCAL, 0))
            busy.listen()
            with self.assertRaises(install.InstallError):
                install.check_port(install.LOCAL, busy.getsockname()[1])

    def test_configuration_round_trip(self):
        original = "# Additional configuration\nCRAB_MSX=true\nCRAB_HLS=true\n"
        for media in install.MEDIA:
            settings = install.Settings(
                media=media, address="192.168.10.2", port=8102,
                auth=True, memory=256, autostart=False,
            )
            text = install.update_env(original, settings.environment())
            self.assertIn("# Additional configuration\nCRAB_MSX=true\n", text)
            self.assertEqual(install.update_env(text, settings.environment()), text)
            self.assertEqual(install.Settings.load(install.read_env(text), False), settings)
            self.assertLessEqual(text.count("CRAB_HLS=true") + text.count("CRAB_GST=true"), 1)

    def test_docker_bind_and_permissions(self):
        settings = install.Settings(media="gst", auth=True, port=8094)
        local = install.compose_yaml(settings, "crabserver-local:0")
        self.assertIn('"127.0.0.1:8094:8090"', local)
        self.assertNotIn("0.0.0.0", local)
        self.assertIn('CRAB_HTTPAUTH: "true"', local)
        settings.address = "10.1.1.6"
        settings.autostart = False
        lan = install.compose_yaml(settings, "crabserver-local:0")
        self.assertIn('"10.1.1.6:8094:8090"', lan)
        self.assertIn('restart: "no"', lan)
        self.assertIn("USER 10001:10001", install.dockerfile("gst"))
        self.assertNotIn("crabserver-gst", install.dockerfile("ffmpeg"))

    def test_ffprobe_is_available_without_enabling_hls(self):
        for media in install.MEDIA:
            with self.subTest(media=media):
                recipe = install.dockerfile(media)
                self.assertEqual(recipe.split().count("ffmpeg"), 1)
                self.assertLess(
                    recipe.index("USER 10001:10001"),
                    recipe.index("RUN ffprobe -version"),
                )
                settings = install.Settings(media=media)
                compose = install.compose_yaml(settings, "crabserver-local:0")
                hls = "true" if media == "ffmpeg" else "false"
                gst = "true" if media == "gst" else "false"
                self.assertIn(f'CRAB_HLS: "{hls}"', compose)
                self.assertIn(f'CRAB_GST: "{gst}"', compose)

    def test_rollback_restores_service_and_credentials(self):
        service = Mock()
        service.directory = self.root / "program"
        service.data = self.root / "data"
        service.env = self.root / "environment"
        service.unit = self.root / "unit"
        service.owner = (os.getuid(), os.getgid())
        service.running.return_value = True
        service.enabled.return_value = True
        service.directory.mkdir()
        service.data.mkdir()
        app = service.directory / "CrabServer"
        accounts = service.data / "accs.db"
        marker = service.data / "library"
        for file in [app, accounts, service.unit, service.env, marker]:
            file.write_bytes(b"original")
        accounts.chmod(0o600)
        (self.downloads / "CrabServer").write_bytes(b"replacement")
        settings = install.Settings(auth=True, accounts={"user": "replacement"}, port=0)
        error = install.InstallError("failed")
        prepare = patch.object(install, "prepare_accounts", return_value=settings.accounts)
        with prepare, patch.object(install, "verify_server", side_effect=error):
            with self.assertRaisesRegex(install.InstallError, "failed"):
                install.apply(service, settings, self.downloads, "new", False, True)
        for file in [app, accounts, service.unit, service.env, marker]:
            self.assertEqual(file.read_bytes(), b"original")
        self.assertEqual(accounts.stat().st_mode & 0o777, 0o600)
        service.restore.assert_called_once_with(True)
        self.assertEqual(service.start.call_count, 2)


if __name__ == "__main__":
    unittest.main()

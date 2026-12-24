"""Maintenance command checks. No system services, accounts or networks are used."""

import ast
import contextlib
import io
import json
import os
from pathlib import Path
import string
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import Mock, patch

import install


ROOT = Path(__file__).resolve().parents[1]
ARCHIVE = "CrabServer-linux-amd64.tar.gz"


def account(name="media", uid=812, gid=812):
    return Mock(pw_name=name, pw_uid=uid, pw_gid=gid, pw_dir="/var/lib/crabserver")


class MaintenanceTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.output = io.StringIO()
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        self.stack.enter_context(contextlib.redirect_stdout(self.output))
        self.stack.enter_context(patch.object(install, "SERVICE", self.root / "crabserver.service"))
        self.addCleanup(setattr, install, "LANGUAGE", install.LANGUAGE)
        install.LANGUAGE = "en"

    def service(self, kind=install.Systemd):
        service = kind()
        service.directory = self.root / "program"
        service.directory.mkdir()
        service.data = self.root / "state"
        service.data.mkdir()
        service.unit = service.directory / "unit"
        service.env = service.directory / "config"
        service.unit.write_text(install.UNIT, encoding="utf-8")
        service.env.write_text("CRAB_HTTPAUTH=true\n", encoding="utf-8")
        (service.data / "accs.db").write_text('{"tester":"secret"}', encoding="utf-8")
        (service.data / "library").write_bytes(b"untouched")
        for binary in ("CrabServer", "crabserver-gst"):
            (service.directory / binary).write_bytes(b"original")
        service.running = Mock(return_value=True)
        service.enabled = Mock(return_value=True)
        service.start = Mock()
        service.stop = Mock()
        return service

    def test_interactive_language_and_default_answers(self):
        with patch("builtins.input", side_effect=["-", "2", "", "y", "no"]):
            self.assertEqual(install.choose_language(), "en")
            self.assertTrue(install.confirm("Question", True))
            self.assertTrue(install.confirm("Question"))
            self.assertFalse(install.confirm("Question", True))
        with patch("builtins.input", return_value=""):
            self.assertEqual(install.choose_language(), "ru")
        self.assertEqual(install.parse_args(["--lang", "en"]).lang, "en")
        self.assertEqual(install.tr("Нет", "No"), "No")
        self.assertEqual(install.parse_args(["--lang", "ru"]).lang, "ru")
        self.assertEqual(install.tr("Нет", "No"), "Нет")

    def test_english_setup_includes_video_and_hidden_sign_in(self):
        settings = install.Settings()
        answers = ["1", "8090", "64", "2", "1", "viewer", ""]
        self.stack.enter_context(patch.object(install, "interface_addresses", return_value=[]))
        self.stack.enter_context(patch.object(install, "check_port"))
        prompts = self.stack.enter_context(patch("builtins.input", side_effect=answers))
        passwords = self.stack.enter_context(patch("getpass.getpass", return_value="private-password"))
        settings.edit({}, docker=False, running=False)
        settings.describe()
        transcript = self.output.getvalue() + str(prompts.call_args_list) + str(passwords.call_args_list)
        self.assertNotRegex(transcript, "[А-Яа-яЁё]")
        self.assertIn("GStreamer", transcript)
        self.assertIn("64 MiB", transcript)
        self.assertIn("New password (hidden)", transcript)
        self.assertIn("Start at boot?", transcript)
        self.assertNotIn("private", repr(settings))
        self.assertTrue(settings.auth)

    def test_localized_format_fields_match(self):
        tree = ast.parse((ROOT / "scripts/install.py").read_text(encoding="utf-8"))
        formatter = string.Formatter()
        for call in ast.walk(tree):
            if not isinstance(call, ast.Call) or not isinstance(call.func, ast.Name):
                continue
            if call.func.id not in {"require", "say", "tr"}:
                continue
            offset = 1 if call.func.id == "require" else 0
            self.assertEqual(len(call.args), offset + 2, call.lineno)
            kwargs = {kw.arg for kw in call.keywords}
            for template in call.args[offset:]:
                if isinstance(template, ast.Constant):
                    fields = {name for _, name, _, _ in formatter.parse(template.value) if name}
                    self.assertEqual(fields, kwargs, call.lineno)

    def test_cli_actions_cannot_be_combined(self):
        for args in (
            ["--check", "--uninstall"],
            ["--https-only", "--configure"],
            ["--update", "--downgrade", "1.2.3"],
            ["--local", ".", "--service-user", "media"],
            ["--version", "1.2.3", "--remove"],
            ["--lang", "xx"],
            ["--uninst"],
        ):
            with self.subTest(args=args), contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as error:
                    install.parse_args(args)
                self.assertEqual(error.exception.code, 2)

    def test_backend_detection_and_ambiguity(self):
        with patch.object(install.Systemd, "unit", self.root / "systemd"):
            with patch.object(install.Compose, "unit", self.root / "docker"):
                with self.assertRaises(install.InstallError):
                    install.select_backend(None, "check")
                install.Compose.unit.touch()
                self.assertIsInstance(install.select_backend(None, "check"), install.Compose)
                install.Systemd.unit.touch()
                with self.assertRaisesRegex(install.InstallError, "--backend"):
                    install.select_backend(None, "check")
                self.assertIsInstance(install.select_backend("systemd", "check"), install.Systemd)
                with self.assertRaisesRegex(install.InstallError, "systemd"):
                    install.select_backend("docker", "user")

    @patch.object(install, "asset_name", return_value=ARCHIVE)
    def test_numeric_version_order_and_tag_binding(self, _asset):
        assets = [
            {"name": file, "state": "uploaded"}
            for file in (ARCHIVE, ARCHIVE + ".sha256")
        ]
        releases = [
            {"tag_name": tag, "assets": assets, "draft": False, "prerelease": False}
            for tag in ("v1.2.9", "v1.2.11", "v1.2.10", "v2.0.0-beta")
        ]
        with patch.object(install, "fetch", return_value=json.dumps(releases)):
            self.assertEqual(install.select_release("gst", None, None), ("v1.2.11", ARCHIVE))
        with patch.object(install, "fetch", return_value=json.dumps(releases[0])):
            with self.assertRaisesRegex(install.InstallError, "different release"):
                install.select_release("gst", "v1.2.11", None)

    def test_check_runs_without_restart_credentials_or_download(self):
        service = self.service()
        service.check = Mock()
        args = install.parse_args(["--lang", "en", "--check-updates"])
        result = Mock(returncode=0, stdout="CrabServer 1.2.9\n")
        self.stack.enter_context(patch.object(install, "select_backend", return_value=service))
        self.stack.enter_context(patch.object(install, "protected_paths"))
        self.stack.enter_context(patch.object(install, "select_release", return_value=("v1.2.10", ARCHIVE)))
        self.stack.enter_context(patch.object(install, "read_accounts", side_effect=AssertionError))
        self.stack.enter_context(patch.object(install, "download", side_effect=AssertionError))
        run = self.stack.enter_context(patch("subprocess.run", return_value=result))
        install.wizard(args)
        self.assertNotEqual(run.call_args.kwargs["user"], 0)
        self.assertEqual(run.call_args.args[0][-1], "--version")
        self.assertIn("Update available to v1.2.10", self.output.getvalue())
        service.stop.assert_not_called()
        service.start.assert_not_called()

    @patch.object(install, "installed_version", return_value="1.2.10")
    def test_downgrade_requires_older_release_and_a_backup(self, _current):
        settings = install.Settings(media="gst")
        for version in ("1.2.10", "1.2.11", "2.0.0", "1.2", "../1.2.3", ""):
            with self.subTest(version=version), patch.object(install, "select_release") as lookup:
                args = install.parse_args(["--downgrade", version])
                with self.assertRaises(install.InstallError):
                    install.plan_release(Mock(), settings, "downgrade", True, args)
                lookup.assert_not_called()
        args = install.parse_args(["--downgrade", "v1.2.9"])
        with patch.object(install, "select_release", return_value=("v1.2.9", ARCHIVE)) as lookup:
            package, backup = install.plan_release(Mock(), settings, "downgrade", True, args)
        lookup.assert_called_once_with("gst", "v1.2.9", None)
        self.assertEqual(package[0], "v1.2.9")
        self.assertTrue(backup)

    def test_reinstall_offers_https_without_discarding_accounts_or_custom_settings(self):
        service = self.service()
        service.check = Mock()
        service.unit.unlink()
        (service.directory / "CrabServer").unlink()
        (service.directory / "crabserver-gst").unlink()
        settings = install.Settings(
            address="8.8.8.8", vps_host="8.8.8.8", auth=True, port=8091, media="gst",
            http_players=install.ALL_IPV4, player_origins=("https://player.example.org",),
        )
        original = install.update_env("CRAB_CUSTOM=keep\n", settings.environment())
        service.env.write_text(original, encoding="utf-8")
        self.stack.enter_context(patch.object(install, "select_backend", return_value=service))
        self.stack.enter_context(patch.object(install, "protected_paths"))
        self.stack.enter_context(patch.object(install, "choose_action", return_value="install"))
        self.stack.enter_context(patch.object(install, "select_release", return_value=("v0.3.1", ARCHIVE)))
        self.stack.enter_context(patch.object(install.Settings, "edit"))
        download = self.stack.enter_context(patch.object(install, "download"))
        result = self.stack.enter_context(patch.object(install, "show_result"))
        help_text = Mock(returncode=0, stdout=b"--ssl --https-only --player-origin")
        self.stack.enter_context(patch.object(install, "run_unprivileged", return_value=help_text))

        def validate(_service, config, directory, env, backup, existing, tag):
            self.assertFalse(existing)
            install.check_player_support(directory / "CrabServer", config)
            self.assertNotIn("CRAB_INSTALLER_HTTP_PLAYERS", install.read_env(env))
            self.assertEqual(env, install.update_env("CRAB_CUSTOM=keep\n", config.environment()))
            self.assertEqual(config.player_origins, settings.player_origins)
            self.assertTrue(config.auth)
            self.assertIn("--https-only", config.server_arguments(config.port))
            return "CrabServer"

        self.stack.enter_context(patch.object(install, "apply", side_effect=validate))
        args = install.parse_args(["--lang", "en", "--backend", "systemd"])
        for reply in ("", "y"):
            with patch("builtins.input", side_effect=["y", reply]) as questions:
                install.wizard(args)
            self.assertIn("HTTPS only at https://8.8.8.8:8091", questions.call_args.args[0])
            self.assertEqual(service.env.read_text(encoding="utf-8"), original)
            download.assert_called_once()
            download.reset_mock()
            if not reply:
                result.assert_not_called()
        result.assert_called_once()
        service.stop.assert_not_called()

    def test_https_only_keeps_the_installed_build_and_other_player_settings(self):
        service = self.service()
        service.check = Mock()
        settings = install.Settings(
            address="8.8.8.8", vps_host="8.8.8.8", auth=True, media="gst", port=8091,
            http_players=install.ALL_IPV4, player_origins=("https://player.example.org",),
        )
        original = install.update_env("CRAB_CUSTOM=keep\n", settings.environment())
        service.env.write_text(original, encoding="utf-8")
        self.stack.enter_context(patch.object(install, "select_backend", return_value=service))
        self.stack.enter_context(patch.object(install, "protected_paths"))
        self.stack.enter_context(patch.object(install, "plan_release", side_effect=AssertionError))
        self.stack.enter_context(patch.object(install.Settings, "edit", side_effect=AssertionError))
        self.stack.enter_context(patch.object(install, "confirm", return_value=True))
        self.stack.enter_context(patch.object(install, "confirm_change", return_value=True))
        apply = self.stack.enter_context(patch.object(install, "apply", return_value="CrabServer"))
        args = install.parse_args(["--lang", "en", "--backend", "systemd", "--https-only"])
        install.wizard(args)
        _, result, directory, text, backup, existing, tag = apply.call_args.args
        self.assertEqual(directory, service.directory)
        self.assertTrue(backup and existing)
        self.assertIsNone(tag)
        self.assertFalse(result.http_players)
        self.assertEqual(result.player_origins, settings.player_origins)
        self.assertEqual(result.endpoint(), settings.endpoint())
        self.assertEqual(text, original.replace("CRAB_INSTALLER_HTTP_PLAYERS=0.0.0.0/0\n", ""))
        service.env.write_text(text, encoding="utf-8")
        install.wizard(args)
        apply.assert_called_once()

    @patch.object(install, "installed_version", return_value="1.2.10")
    def test_update_skips_equal_and_refuses_implicit_downgrade(self, _current):
        args = install.parse_args(["--update"])
        with patch.object(install, "select_release", return_value=("v1.2.10", ARCHIVE)):
            planned = install.plan_release(Mock(), install.Settings(), "update", True, args)
            self.assertEqual(planned, (None, False))
        with patch.object(install, "select_release", return_value=("v1.2.9", ARCHIVE)):
            with self.assertRaisesRegex(install.InstallError, "--downgrade"):
                install.plan_release(Mock(), install.Settings(), "update", True, args)

    def test_gst_check_prints_the_version_without_raw_json(self):
        info = {"version": "GStreamer 1.26.2", "protocol": 2}
        with patch.object(install, "command", return_value=Mock(returncode=0, stdout=json.dumps(info))):
            install.check_gstreamer("crabserver-gst")
        self.assertEqual(self.output.getvalue(), "Check passed · GStreamer 1.26.2\n")
        with patch.object(install, "command", return_value=Mock(returncode=1, stderr="missing plugin")):
            with self.assertRaisesRegex(install.InstallError, "missing plugin"):
                install.check_gstreamer("crabserver-gst")

    def test_interface_detection_ignores_loopback_bridges_and_unusable_addresses(self):
        interfaces = [
            {
                "ifname": "eth0",
                "addr_info": [
                    {"scope": "global", "local": "192.168.10.8"},
                    {"scope": "global", "local": "8.8.8.8"},
                    {"scope": "global", "local": "2001:4860:4860::8888"},
                    {"scope": "link", "local": "fe80::1"},
                    {"scope": "global", "local": "224.1.1.1"},
                    {"scope": "global", "local": "10.1.1.1", "deprecated": True},
                ],
            },
            {"addr_info": [{"label": "ens3", "scope": "global", "local": "10.0.0.3"}]},
            {"ifname": "docker0", "addr_info": [{"scope": "global", "local": "172.17.0.1"}]},
            {"ifname": "lo", "addr_info": [{"scope": "host", "local": "127.0.0.1"}]},
        ]
        result = Mock(stdout=json.dumps(interfaces))
        self.stack.enter_context(patch("shutil.which", return_value="/usr/bin/ip"))
        self.stack.enter_context(patch.object(install, "command", return_value=result))
        expected = ["192.168.10.8", "8.8.8.8", "2001:4860:4860::8888", "10.0.0.3"]
        self.assertEqual(install.interface_addresses(), expected)

    def test_vps_configuration_survives_incomplete_ip_records(self):
        interfaces = [
            {},
            None,
            {"ifname": "eth1", "addr_info": None},
            {"addr_info": [{"label": "docker0", "scope": "global", "local": "172.17.0.1"}]},
            {
                "ifname": "eth0",
                "addr_info": [
                    None,
                    {"local": "10.0.0.2"},
                    {"scope": "global"},
                    {"scope": "global", "local": "invalid"},
                    {"scope": "global", "local": "8.8.8.8"},
                ],
            },
            {},
        ]
        result = Mock(stdout=json.dumps(interfaces))
        install.LANGUAGE = "ru"
        settings = install.Settings(port=8091, memory=64, media="gst", auth=True)
        self.stack.enter_context(patch("shutil.which", return_value="/usr/bin/ip"))
        self.stack.enter_context(patch.object(install, "command", return_value=result))
        answers = ["2", "3", "", "", "", "", "", "", "", ""]
        with patch("builtins.input", side_effect=answers):
            settings.edit({"viewer": "secret"}, docker=False, running=True)
        self.assertIn("VPS · внешний адрес, HTTPS и пароль", self.output.getvalue())
        self.assertEqual(settings.endpoint(), "https://8.8.8.8:8091")
        self.assertEqual(settings.media, "gst")
        self.assertEqual(settings.memory, 64)
        self.assertTrue(settings.auth)
        self.assertIsNone(settings.accounts)

    def test_interface_detection_falls_back_when_ip_json_is_unavailable(self):
        self.stack.enter_context(patch("shutil.which", return_value="/usr/bin/ip"))
        for response in (subprocess.CalledProcessError(1, ["ip"]), Mock(stdout="invalid JSON")):
            with self.subTest(response=response):
                fallback = Mock(stdout="127.0.0.1 invalid 10.1.2.3 10.1.2.3\n")
                with patch.object(install, "command", side_effect=[response, fallback]) as run:
                    self.assertEqual(install.interface_addresses(), ["10.1.2.3"])
                run.assert_called_with("hostname", "-I", capture=True)

    def test_interface_detection_keeps_local_mode_when_tools_are_missing(self):
        self.stack.enter_context(patch("shutil.which", return_value=None))
        self.stack.enter_context(patch.object(install, "command", side_effect=FileNotFoundError))
        settings = install.Settings()
        with patch("builtins.input", return_value=""):
            settings.edit_address(docker=False)
        self.assertEqual(settings.address, install.LOCAL)
        self.assertNotIn("VPS", self.output.getvalue())

    @patch.object(install, "interface_addresses", return_value=["8.8.8.8"])
    def test_public_interface_requires_an_explicit_choice(self, _interfaces):
        settings = install.Settings()
        with patch("builtins.input", return_value=""):
            settings.edit_address(docker=False)
        self.assertEqual(settings.address, install.LOCAL)
        self.assertFalse(settings.vps_host)
        with patch("builtins.input", side_effect=["2", "3", ""]):
            settings.edit_address(docker=False)
        self.assertEqual(settings.vps_host, "8.8.8.8")
        self.assertEqual(settings.endpoint(), "https://8.8.8.8:8090")
        with self.assertRaises(install.InstallError):
            settings.server_arguments(settings.port)

    @patch.object(install, "interface_addresses", return_value=["10.2.3.4"])
    @patch.object(install, "check_port")
    def test_vps_behind_nat_never_binds_a_nonlocal_address_or_allows_no_password(self, _port, _interfaces):
        settings = install.Settings()
        answers = ["3", "3", "https://bad", "VPS.EXAMPLE.ORG", "", "8091", "", "2", "viewer", ""]
        password = "secret-phrase"
        with patch("builtins.input", side_effect=answers), patch("getpass.getpass", return_value=password):
            settings.edit({}, docker=False, running=False)
        self.assertTrue(settings.auth)
        self.assertEqual(settings.address, "10.2.3.4")
        self.assertEqual(settings.endpoint(), "https://vps.example.org:8091")
        self.assertNotIn("No password", self.output.getvalue())
        self.assertNotIn("secret", self.output.getvalue())
        self.assertEqual(settings.environment()["CRAB_IP"], "127.0.0.1,10.2.3.4")
        self.assertEqual(settings.environment()["CRAB_LAN"], "false")
        self.assertEqual(settings.accounts, {"viewer": password})

    def test_bad_public_host_input_cannot_become_a_unit_argument(self):
        for value in (
            "", "0.0.0.0", "127.0.0.1", "192.168.0.5", "::1", "[::]", "localhost",
            "http://host.com", "name:secret@host.org", "test.org:80", "test.org/path",
            "host.org\nUser=root", "host.org --lan", "host.org%p", "--unsafe", "127.1",
        ):
            with self.subTest(value=value), self.assertRaises(install.InstallError):
                install.public_host(value)

    def test_reader_limit_survives_updates_and_preserves_legacy_compose(self):
        image = "crabserver-local:0"
        previous = install.Settings.load({"CRAB_MEMORY_MIB": "256"}, True)
        self.assertEqual(previous.max_readers, 16)
        self.assertNotIn("CRAB_MAX_READERS", install.compose_yaml(previous, image))

        text = "CRAB_MEMORY_MIB=2048\nCRAB_MAX_READERS=48\n"
        settings = install.Settings.load(install.read_env(text), True)
        saved = install.update_env(text, settings.environment())
        self.assertEqual(saved.count("CRAB_MAX_READERS="), 1)
        self.assertEqual(install.read_env(saved)["CRAB_MAX_READERS"], "48")
        self.assertIn('CRAB_MAX_READERS: "48"', install.compose_yaml(settings, image))
        for value in ("0", "129", "1.5", "invalid"):
            with self.subTest(value=value), self.assertRaises(install.InstallError):
                install.Settings.load({"CRAB_MAX_READERS": value}, True)

    @patch("grp.getgrgid", return_value=Mock(gr_name="video"))
    def test_tls_only_round_trip_and_removal_in_both_backends(self, _group):
        host = "2001:4860:4860::8888"
        settings = install.Settings(address=host, vps_host=host, port=8891, auth=True)
        env = install.update_env("CRAB_MSX=true\n", settings.environment())
        loaded = install.Settings.load(install.read_env(env), True)
        self.assertEqual(loaded, settings)
        url = "https://[2001:4860:4860::8888]:8891"
        self.assertEqual(loaded.endpoint(), url)
        unit = install.systemd_unit(account(), loaded)
        self.assertIn(f"--ssl --https-only --sslport 8891 --public-url {url}", unit)
        compose = install.compose_yaml(loaded, "crabserver-local:0")
        self.assertIn('"[2001:4860:4860::8888]:8891:8090"', compose)
        self.assertIn('"--https-only", "--sslport", "8090"', compose)
        self.assertIn('CRAB_LAN: "false"', compose)
        self.assertIn('CRAB_HTTPAUTH: "true"', compose)
        self.stack.enter_context(patch.object(install, "interface_addresses", return_value=[host]))
        self.stack.enter_context(patch("builtins.input", return_value="1"))
        loaded.edit_address(docker=False)
        self.assertNotIn("--ssl", install.systemd_unit(account(), loaded))
        self.assertNotIn("--ssl", install.compose_yaml(loaded, "local"))
        changed = install.update_env(env, loaded.environment())
        self.assertNotIn("CRAB_INSTALLER_VPS_HOST", changed)
        self.assertIn("CRAB_MSX=true", changed)

    def test_certificate_is_never_replaced_on_update(self):
        service = self.service()
        cert = service.data / "crabserver.pem"
        cert.write_bytes(b"existing certificate")
        settings = install.Settings(address="10.1.2.3", auth=True, vps_host="media.example.org")
        with patch.object(install, "command", side_effect=AssertionError):
            install.ensure_vps_certificate(service, settings)
        self.assertEqual(cert.read_bytes(), b"existing certificate")

    def test_live_address_is_verified_against_loopback(self):
        result = ("CrabServer 5.2.0", b"certificate")
        with patch.object(install, "check_listener", return_value=result) as probe:
            install.verify_server(8091, True, address="10.1.2.3", vps_host="media.example.org")
        self.assertEqual([call.args[0] for call in probe.call_args_list], [install.LOCAL, "10.1.2.3"])
        other = (result[0], b"different certificate")
        with patch.object(install, "check_listener", side_effect=[result, other]):
            with self.assertRaisesRegex(install.InstallError, "different server"):
                install.verify_server(8091, True, address="10.1.2.3", vps_host="media.example.org")

    def test_summary_displays_the_chosen_address_and_no_placeholder_tunnel(self):
        examples = [
            ("", "http://10.1.2.3:8091"),
            ("vps.example.org", "https://vps.example.org:8091"),
        ]
        for language in ("ru", "en"):
            install.LANGUAGE = language
            for host, url in examples:
                stream = io.StringIO()
                settings = install.Settings(port=8091, address="10.1.2.3", auth=True, vps_host=host)
                with contextlib.redirect_stdout(stream):
                    install.show_result("CrabServer 1.2.3", install.Systemd(), settings)
                self.assertIn(url, stream.getvalue())
                self.assertNotIn("127.0.0.1", stream.getvalue())
                self.assertNotIn("user@server", stream.getvalue())

    def test_backup_contains_program_unit_and_data_with_private_mode(self):
        service = self.service()
        path = self.root / "backups" / "copy.tar.gz"
        install.create_backup([service.data, *install.managed_files(service)], path)
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        with tarfile.open(path) as backup:
            names = set(backup.getnames())
        for file in [service.data / "accs.db", service.data / "library", *install.managed_files(service)]:
            self.assertIn(str(file.relative_to("/")), names)

    def test_uninstall_cancellation_does_not_stop_or_remove(self):
        service = self.service()
        with patch("builtins.input", side_effect=["", ""]), patch.object(install, "command") as command:
            install.uninstall(service)
        service.stop.assert_not_called()
        command.assert_not_called()
        for file in install.managed_files(service):
            self.assertTrue(file.is_file())

    def test_uninstall_only_removes_managed_program_files(self):
        service = self.service()
        extra = service.directory / "another-file"
        extra.touch()
        with patch("builtins.input", side_effect=["y", "y"]), patch.object(install, "command") as command:
            with patch.object(install, "backup_service") as backup:
                install.uninstall(service)
        service.stop.assert_called_once_with()
        backup.assert_called_once_with(service)
        command.assert_any_call("systemctl", "disable", "crabserver.service")
        command.assert_any_call("systemctl", "daemon-reload")
        self.assertFalse(service.unit.exists())
        self.assertFalse((service.directory / "CrabServer").exists())
        self.assertFalse((service.directory / "crabserver-gst").exists())
        self.assertTrue(extra.exists())
        self.assertTrue(service.env.exists())
        self.assertTrue((service.data / "accs.db").exists())
        self.assertEqual((service.data / "library").read_bytes(), b"untouched")

    def test_docker_down_preserves_volumes_and_config(self):
        service = self.service(install.Compose)
        service.compose = Mock()
        with patch("builtins.input", side_effect=["n", "y"]):
            install.uninstall(service)
        service.compose.assert_called_once_with("down")
        self.assertFalse(service.unit.exists())
        self.assertTrue(service.env.is_file())
        self.assertTrue((service.data / "accs.db").is_file())

    @patch.object(install, "command")
    @patch.object(install, "backup_service")
    def test_failed_uninstall_restores_running_service(self, _backup, _command):
        service = self.service()

        def fail():
            service.unit.unlink()
            raise install.InstallError("failed")

        service.remove = fail
        with patch("builtins.input", side_effect=["", "y"]):
            with self.assertRaisesRegex(install.InstallError, "failed"):
                install.uninstall(service)
        service.start.assert_called_once_with()
        self.assertEqual(service.unit.read_text(encoding="utf-8"), install.UNIT)
        self.assertTrue(service.env.is_file())
        self.assertTrue((service.directory / "CrabServer").is_file())

    def test_rejects_symlink_before_maintenance(self):
        service = self.service()
        service.unit.unlink()
        service.unit.symlink_to(service.env)
        with self.assertRaisesRegex(install.InstallError, "symbolic link"):
            install.protected_paths(service)

    def test_root_reserved_and_invalid_service_users_are_rejected(self):
        with patch.object(install, "command") as command:
            for name in ("", "root", "nobody", "-bad", "../path", "0123", "a\nUser=root", "a" * 33):
                with self.subTest(name=name), self.assertRaises(install.InstallError):
                    install.service_account(name, create=True)
            command.assert_not_called()
        for uid, gid in ((0, 900), (800, 0), (65534, 900)):
            with patch("pwd.getpwnam", return_value=account(uid=uid, gid=gid)):
                with patch("grp.getgrgid", return_value=Mock(gr_name="group")):
                    with self.assertRaises(install.InstallError):
                        install.service_account("alias")

    @patch("grp.getgrgid", return_value=Mock(gr_name="group"))
    @patch("os.getgrouplist", return_value=[812])
    def test_user_group_and_next_gst_check_follow_the_service_account(self, _groups, _group):
        service = self.service()
        user = account()
        service.unit.write_text(install.systemd_unit(user), encoding="utf-8")
        self.assertIn("User=media\nGroup=group\n", service.unit.read_text(encoding="utf-8"))
        with contextlib.ExitStack() as stack:
            stack.enter_context(patch("pwd.getpwnam", return_value=user))
            stack.enter_context(patch("shutil.which", return_value="/usr/bin/tool"))
            stack.enter_context(patch.object(Path, "is_dir", return_value=True))
            command = stack.enter_context(
                patch.object(install, "command", return_value=Mock(stdout="", returncode=0))
            )
            check = stack.enter_context(patch.object(install, "check_gstreamer"))
            service.check()
            settings = install.Settings(media="gst")
            service.prepare(service.directory, settings)
            service.configure(service.directory, settings)
        self.assertEqual(service.username, "media")
        command.assert_any_call(
            "runuser", "-u", "media", "--", "ffprobe", "-version",
            capture=True, check=False,
        )
        check.assert_called_once_with("runuser", "-u", "media", "--", service.directory / "crabserver-gst")

    def test_direct_streaming_installs_ffmpeg_and_checks_ffprobe_before_restart(self):
        service = self.service()
        service.username = "media"
        with patch.object(install, "service_account", return_value=account()):
            with patch.object(install, "command", return_value=Mock(stdout="", returncode=1)) as command:
                with self.assertRaisesRegex(install.InstallError, "ffprobe as media"):
                    service.prepare(service.directory, install.Settings(media="direct"))
        command.assert_any_call(
            "apt-get", "-q", "install", "-y", "--no-install-recommends", "ffmpeg"
        )
        service.stop.assert_not_called()

    def test_cancelling_service_user_change_does_not_create_account(self):
        service = self.service()
        with patch("builtins.input", return_value=""), patch("pwd.getpwnam", side_effect=KeyError):
            with patch.object(install, "command") as command:
                install.change_service_user(service, install.Settings(), "newuser")
        command.assert_not_called()
        service.stop.assert_not_called()
        self.assertEqual(service.unit.read_text(encoding="utf-8"), install.UNIT)

    @patch.object(install, "command")
    @patch.object(install, "backup_service")
    @patch("pwd.getpwnam", return_value=account("crabserver"))
    @patch("grp.getgrgid", return_value=Mock(gr_name="group"))
    def test_health_failure_restores_old_unit_and_restarts(self, _group, _user, backup, _command):
        service = self.service()
        self.stack.enter_context(patch("builtins.input", return_value="y"))
        self.stack.enter_context(patch.object(install, "service_account", return_value=account()))
        error = install.InstallError("bad response")
        self.stack.enter_context(patch.object(install, "verify_server", side_effect=error))
        with self.assertRaisesRegex(install.InstallError, "bad response"):
            install.change_service_user(service, install.Settings(), "media")
        backup.assert_called_once_with(service)
        self.assertEqual(service.unit.read_text(encoding="utf-8"), install.UNIT)
        self.assertEqual(service.start.call_count, 2)

    @patch.object(install, "command")
    @patch.object(install, "backup_service")
    @patch("pwd.getpwnam", return_value=account("crabserver"))
    @patch("grp.getgrgid", return_value=Mock(gr_name="group"))
    def test_stopped_service_stays_stopped(self, _group, _user, _backup, command):
        service = self.service()
        service.running.return_value = False
        new = account(uid=os.getuid(), gid=os.getgid())
        self.stack.enter_context(patch("builtins.input", return_value="y"))
        self.stack.enter_context(patch.object(install, "service_account", return_value=new))
        install.change_service_user(service, install.Settings(), "media")
        service.start.assert_not_called()
        service.stop.assert_not_called()
        self.assertIn("User=media", service.unit.read_text(encoding="utf-8"))
        self.assertEqual(command.call_args.args[0], "systemd-run")
        self.assertIn("--property=StateDirectory=crabserver", command.call_args.args)


class DownloadLinks(unittest.TestCase):
    def test_public_crabplay_downloads_follow_the_latest_release(self):
        latest = "https://github.com/Sheinices/CrabPlay/releases/latest"
        files = [ROOT / "README.md", ROOT / "web/guide.html", *(ROOT / "docs").glob("*.md")]
        for path in files:
            text = path.read_text(encoding="utf-8")
            with self.subTest(path=path):
                if path.name in {"README.md", "install.md", "crabplay.md", "guide.html"}:
                    self.assertIn(latest, text)
                self.assertNotRegex(text, r"CrabPlay[- ]v?\d+\.\d+\.\d+")
                self.assertNotRegex(text, r"Sheinices/CrabPlay/releases/(?:download|tag)/")


if __name__ == "__main__":
    unittest.main()

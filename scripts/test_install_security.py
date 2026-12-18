"""Sign-in and TLS installer tests. No network calls, real users or root required."""

from contextlib import ExitStack, redirect_stdout
import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, call, patch

import install


IP = "8.8.8.8"
LAN = "10.1.2.3"
HASH = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHQ$YWJjZGVmZ2g"
PASSWORD = "example password"


class SecurityTests(unittest.TestCase):
    def setUp(self):
        stack = ExitStack()
        self.addCleanup(stack.close)
        self.root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        self.output = stack.enter_context(redirect_stdout(io.StringIO()))
        stack.enter_context(patch.object(install, "LANGUAGE", "en"))
        stack.enter_context(patch.object(install, "interface_addresses", return_value=[IP]))
        stack.enter_context(patch("grp.getgrgid", return_value=Mock(gr_name="crabserver")))
        self.user = Mock(pw_name="crabserver", pw_gid=123)
        self.binary = self.root / "CrabServer"
        self.path = self.root / "accs.db"
        self.current = {
            "role": "viewer",
            "password_hash": HASH,
            "disabled": True,
            "max_streams": 2,
            "totp": {"last_counter": 1},
            "devices": [{"name": "TV"}],
        }

    def round_trip(self, settings):
        text = install.update_env("", settings.environment())
        restored = install.Settings.load(install.read_env(text), settings.autostart)
        self.assertEqual(restored, settings)
        return restored

    def test_hash_legacy_passwords_and_leave_protected_accounts_unchanged(self):
        mixed = {"old": PASSWORD, "tv": self.current}
        self.path.write_text(json.dumps(mixed))
        records = install.read_accounts(self.path)
        results = [
            Mock(returncode=0, stdout=b"--hash-password"),
            Mock(returncode=0, stdout=HASH.encode() + b"\n"),
        ]
        with patch("subprocess.run", side_effect=results) as run:
            prepared = install.prepare_accounts(self.binary, records)
        self.assertEqual(prepared["old"], {"role": "admin", "password_hash": HASH})
        self.assertEqual(prepared["tv"], self.current)
        self.assertEqual(records, mixed)
        self.assertNotIn(PASSWORD, json.dumps(prepared))
        command = run.call_args_list[-1]
        self.assertEqual(command.args[0], [self.binary, "--hash-password"])
        self.assertEqual(command.kwargs["input"], PASSWORD.encode())
        self.assertEqual(command.kwargs["env"], {})
        self.assertNotEqual(command.kwargs["user"], 0)

    def test_password_change_keeps_role_and_factor_but_revokes_keys(self):
        with patch("builtins.input", side_effect=["2", "new"]), patch("getpass.getpass", return_value=PASSWORD):
            active, updated = install.ask_accounts(True, {"tv": self.current})
        self.assertTrue(active)
        responses = [Mock(returncode=0, stdout=body) for body in (b"--hash-password", HASH.encode())]
        with patch.object(install, "run_unprivileged", side_effect=responses):
            result = install.prepare_accounts(self.binary, updated)
        self.assertEqual(result, {"new": {**self.current, "devices": []}})
        self.assertNotIn(PASSWORD, self.output.getvalue())
        self.assertNotIn(PASSWORD, repr(install.Settings(accounts=updated)))

    def test_old_binary_cannot_silently_discard_permissions_or_downgrade_credentials(self):
        with patch.object(install, "run_unprivileged", return_value=Mock(returncode=0, stdout=b"old help")):
            legacy = {"old": PASSWORD}
            self.assertEqual(install.prepare_accounts(self.binary, legacy), legacy)
            with self.assertRaisesRegex(install.InstallError, "pre-upgrade"):
                install.prepare_accounts(self.binary, {"tv": self.current})

    def test_failed_hasher_never_falls_back_to_plaintext(self):
        responses = [Mock(returncode=0, stdout=body) for body in (b"--hash-password", PASSWORD.encode())]
        with patch.object(install, "run_unprivileged", side_effect=responses):
            with self.assertRaisesRegex(install.InstallError, "hashing failed"):
                install.prepare_accounts(self.binary, {"tv": PASSWORD})

    def test_invalid_records_are_rejected(self):
        for record in (None, {}, "", {"role": "owner"}, {**self.current, "password": PASSWORD}):
            self.path.write_text(json.dumps({"name": record}))
            with self.subTest(record=record), self.assertRaises(install.InstallError):
                install.read_accounts(self.path)

    def test_proxy_ip_can_be_preserved_or_cleared_when_reconfiguring(self):
        with patch("builtins.input", side_effect=["", "", "-"]):
            self.assertEqual(install.choose_proxy_ip(""), "")
            self.assertEqual(install.choose_proxy_ip("172.20.0.1"), "172.20.0.1")
            self.assertEqual(install.choose_proxy_ip("172.20.0.1"), "")

    def test_proxy_mode_prompts_for_a_domain_and_never_opens_public_http(self):
        settings = install.Settings(address=IP, vps_host=IP, auth=True, port=8091)
        answers = ["2", "2", IP, "https://bad", "Media.Example.Org", "0.0.0.0", "172.20.0.1"]
        with patch("builtins.input", side_effect=answers):
            settings.edit_address(docker=True)
        self.assertTrue(settings.proxy)
        self.assertEqual(settings.endpoint(), "https://media.example.org")
        self.assertEqual(settings.address, install.LOCAL)
        self.assertFalse(settings.vps_host)
        self.round_trip(settings)
        unit = install.systemd_unit(self.user, settings)
        compose = install.compose_yaml(settings, "crabserver-local:test")
        self.assertIn("--public-url https://media.example.org", unit)
        self.assertIn('"127.0.0.1:8091:8090"', compose)
        self.assertIn('CRAB_LAN: "false"', compose)
        self.assertIn('CRAB_TRUSTED_PROXY: "172.20.0.1"', compose)
        self.assertNotIn(IP, unit + compose)
        self.assertNotIn("--ssl", unit + compose)
        install.show_result("Test", install.Systemd(), settings)
        self.assertIn("http://127.0.0.1:8091", self.output.getvalue())
        self.assertIn("Only the local server was checked", self.output.getvalue())
        settings.address = LAN
        with self.assertRaises(install.InstallError):
            install.compose_yaml(settings, "test")

    def test_pending_domain_still_requires_login_and_disables_tls_locally(self):
        settings = install.Settings()
        answers = ["2", "2", "", "", "", "", "", "operator", ""]
        with patch("builtins.input", side_effect=answers), patch("getpass.getpass", return_value=PASSWORD):
            with patch.object(install, "check_port"):
                settings.edit({}, docker=False, running=False)
        self.assertTrue(settings.auth)
        self.assertTrue(settings.proxy)
        self.assertEqual(settings.server_arguments(8090), [])
        settings.auth = False
        with self.assertRaises(install.InstallError):
            settings.server_arguments(8090)

    def test_acme_requires_consent_and_an_ip(self):
        settings = install.Settings(auth=True)
        with patch("builtins.input", side_effect=["2", "1", "media.example.org", IP, "", "n"]):
            with self.assertRaisesRegex(install.InstallError, "cancelled"):
                settings.edit_address(docker=False)
        self.assertFalse(settings.acme)
        self.assertEqual(settings.address, install.LOCAL)
        self.assertIn("public certificate logs", self.output.getvalue())

    def test_acme_uses_the_container_path_and_read_only_tls_flags(self):
        settings = install.Settings(auth=True, port=8091)
        with patch("builtins.input", side_effect=["2", "1", "", str(self.root.resolve()), "y"]):
            settings.edit_address(docker=False)
        self.assertTrue(self.round_trip(settings).acme)
        self.assertEqual(settings.webroot, str(self.root.resolve()))
        unit = install.systemd_unit(self.user, settings)
        compose = install.compose_yaml(settings, "test")
        self.assertIn("--sslcert /var/lib/crabserver/crabserver-acme.pem", unit)
        self.assertIn("--sslkey /var/lib/crabserver/crabserver-acme.pem", unit)
        self.assertIn('"--sslcert", "/data/crabserver-acme.pem"', compose)
        self.assertIn('"--sslkey", "/data/crabserver-acme.pem"', compose)
        self.assertIn("--https-only", unit)
        self.assertIn("--https-only", compose)
        self.assertIn('"--sslport", "8090"', compose)
        self.assertIn('https://8.8.8.8:8091', compose)
        self.assertNotEqual(install.Renewal(install.Compose()).name, install.Renewal(install.Systemd()).name)
        with patch("builtins.input", side_effect=["1"]):
            settings.edit_address(docker=False)
        self.assertFalse(settings.acme)
        self.assertFalse(settings.webroot)
        self.round_trip(settings)

    def test_existing_self_signed_settings_do_not_request_a_certificate(self):
        settings = install.Settings.load(
            {"CRAB_IP": f"127.0.0.1,{IP}", "CRAB_INSTALLER_VPS_HOST": IP, "CRAB_HTTPAUTH": "true"},
            True,
        )
        with patch("builtins.input", side_effect=["", "", ""]):
            settings.edit_address(docker=False)
        self.assertFalse(settings.acme)
        self.assertNotIn("sslcert", install.systemd_unit(self.user, settings))

    def test_renewal_uses_private_local_code_and_rolls_back_timer_failure(self):
        manager = install.Renewal(install.Systemd())
        manager.root = self.root
        manager.runner = self.root / "renew.py"
        manager.unit = self.root / (manager.name + ".service")
        manager.timer = self.root / (manager.name + ".timer")
        with patch.object(manager, "check_root"), patch.object(install, "command") as command:
            manager.configure(True)
            self.assertEqual(manager.runner.stat().st_mode & 0o777, 0o600)
            self.assertIn("--backend systemd --renew-certificate", manager.unit.read_text())
            self.assertIn("Persistent=true", manager.timer.read_text())
            command.assert_any_call("systemctl", "enable", "--now", manager.timer.name)
            manager.configure(False)
            for path in (manager.unit, manager.runner, manager.timer):
                self.assertFalse(path.exists())

            def reject(*args, **kwargs):
                if "is-active" in args:
                    raise install.InstallError("timer failed")

            command.side_effect = reject
            with self.assertRaisesRegex(install.InstallError, "timer failed"):
                manager.configure(True)
            for path in (manager.unit, manager.runner, manager.timer):
                self.assertFalse(path.exists())

    def test_acme_failure_does_not_stop_running_service(self):
        service = Mock(spec=install.Systemd)
        service.directory = self.root
        service.data = self.root
        service.running.return_value = True
        settings = install.Settings(address=LAN, vps_host=IP, auth=True, tls_mode="acme")
        with patch.object(install.Renewal, "obtain", side_effect=install.InstallError("issue failed")):
            with self.assertRaisesRegex(install.InstallError, "issue failed"):
                install.apply(service, settings, self.root, None, False, True)
        service.stop.assert_not_called()
        service.configure.assert_not_called()

    def test_failure_after_automatic_upgrade_restores_last_live_accounts(self):
        service = Mock(spec=install.Systemd)
        service.directory = self.root
        service.data = self.root
        service.owner = (os.getuid(), os.getgid())
        service.unit = self.root / "unit"
        service.env = self.root / "env"
        service.running.return_value = True
        self.path.write_text('{"admin":"old"}')
        latest = '{"admin":"updated"}'
        service.stop.side_effect = lambda: self.path.write_text(latest)
        settings = install.Settings(port=0, auth=True)
        with patch.object(install, "prepare_accounts", return_value={"admin": self.current}):
            with patch.object(install, "verify_server", side_effect=install.InstallError("startup failed")):
                with self.assertRaisesRegex(install.InstallError, "startup failed"):
                    install.apply(service, settings, self.root, None, False, True)
        self.assertEqual(self.path.read_text(), latest)
        self.assertEqual(service.start.call_args_list, [call(), call()])


if __name__ == "__main__":
    unittest.main()

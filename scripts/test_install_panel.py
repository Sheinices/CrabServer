"""Exercise the host side of panel updates without a live service or network."""

from contextlib import ExitStack, nullcontext
import hashlib
import io
import json
from pathlib import Path
import struct
import tempfile
import unittest
from unittest.mock import Mock, call, patch

import install
from test_install import NAME, make_archive, release


class PanelUpdateTests(unittest.TestCase):
    def setUp(self):
        self.stack = ExitStack()
        self.addCleanup(self.stack.close)
        self.root = Path(self.stack.enter_context(tempfile.TemporaryDirectory()))
        self.stack.enter_context(patch("builtins.print"))
        self.stack.enter_context(patch.object(install, "LANGUAGE", "en"))
        self.stack.enter_context(patch.object(install, "SERVICE", self.root / "crabserver.service"))
        self.stack.enter_context(patch.object(install, "panel_updates_supported", return_value=True))
        self.stack.enter_context(patch.object(install, "asset_name", return_value=NAME))
        self.stack.enter_context(patch.object(install, "install_lock", side_effect=nullcontext))
        self.stack.enter_context(patch.object(install.socket, "SO_PEERCRED", 17, create=True))
        self.command = self.stack.enter_context(patch.object(install, "command"))
        self.archive = make_archive(self.root, [("CrabServer", b"new server")])
        self.digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        self.tag = "v1.10.0"
        self.release = release(self.tag)
        for asset in self.release["assets"]:
            contents = (self.root / asset["name"]).read_bytes()
            asset["digest"] = "sha256:" + hashlib.sha256(contents).hexdigest()
            asset["size"] = len(contents)
        self.github = self.stack.enter_context(patch.object(install, "open_url", side_effect=self.reply))

    def reply(self, url):
        if url == f"{install.API}/tags/{self.tag}":
            return io.BytesIO(json.dumps(self.release).encode())
        self.assertIn(url, [
            f"{install.RELEASES}/download/{self.tag}/{NAME}{suffix}" for suffix in ("", ".sha256")
        ])
        return io.BytesIO((self.root / url.rsplit("/", 1)[1]).read_bytes())

    def service(self, kind=install.Systemd):
        service = kind()
        service.directory = self.root / kind.__name__
        service.directory.mkdir()
        service.unit = service.directory / "service"
        service.env = service.directory / "env"
        service.data = service.directory / "data"
        service.data.mkdir()
        for path in [*install.managed_files(service), service.data / "accs.db"]:
            path.write_bytes(b"old")
        service.start = Mock()
        service.stop = Mock()
        service.undo_start = Mock()
        return service

    def test_activation_is_private_and_removable_for_both_backends(self):
        for kind in (install.Systemd, install.Compose):
            service = self.service(kind)
            manager = install.PanelUpdates(service)
            manager.configure(True)
            self.assertEqual(manager.runner.stat().st_mode & 0o777, 0o600)
            unit = manager.unit.read_text()
            self.assertIn(f"--backend {manager.backend} --panel-update", unit)
            self.assertIn("StandardInput=socket", unit)
            self.assertIn("NoNewPrivileges=true", unit)
            socket = manager.socket.read_text()
            self.assertIn("SocketMode=0600", socket)
            self.assertIn(f"ListenStream={manager.directory}/control.sock", socket)
            if kind is install.Systemd:
                self.assertIn("SocketUser=crabserver", socket)
            else:
                self.assertIn("chown 10001:10001", socket)
            self.command.assert_any_call("systemctl", "enable", "--now", manager.socket.name)
            manager.configure(False)
            for path in (manager.runner, manager.socket, manager.unit):
                self.assertFalse(path.exists())

    def test_previous_compose_layout_is_recognized_and_only_the_update_directory_is_shared(self):
        service = self.service(install.Compose)
        settings = install.Settings()
        service.env.write_text("")
        service.image = "crabserver-local:0123456789abcdef"
        service.unit.write_text(install.compose_yaml(settings, service.image))
        with patch("shutil.which", return_value="/usr/bin/docker"):
            service.check()
            service.configure(service.directory, settings)
            service.check()
        volume = "/run/crabserver-update-docker"
        self.assertIn(f"{volume}:{volume}:ro", service.unit.read_text())
        self.assertNotIn("docker.sock", service.unit.read_text())
        with patch.object(install, "panel_updates_supported", return_value=False):
            service.configure(service.directory, settings)
            self.assertNotIn(volume, service.unit.read_text())

    def test_setup_preserves_unknown_files_and_rolls_back_activation_failures(self):
        manager = install.PanelUpdates(self.service())
        manager.runner.write_text("custom")
        with self.assertRaisesRegex(install.InstallError, "already exists"):
            manager.configure(True)
        self.assertEqual(manager.runner.read_text(), "custom")
        manager.runner.unlink()

        def fail(*args, **kwargs):
            if "is-active" in args:
                raise install.InstallError("socket failed")

        self.command.side_effect = fail
        with self.assertRaisesRegex(install.InstallError, "socket failed"):
            manager.configure(True)
        for path in (manager.runner, manager.socket, manager.unit):
            self.assertFalse(path.exists())

    def test_host_rejects_another_process_even_with_the_service_uid(self):
        service = self.service()
        service.check = Mock()
        self.command.return_value.stdout = "42\n"
        with patch.object(install, "protected_paths"):
            with self.assertRaisesRegex(install.InstallError, "running CrabServer"):
                install.panel_state(service, 43)
        self.github.assert_not_called()

    def channel(self, commit=b"install\n", request=None):
        if request is None:
            request = f"{self.tag} {self.digest}\n".encode()
        channel = Mock()
        channel.getsockopt.return_value = struct.pack("3i", 42, 812, 812)
        channel.makefile.return_value = io.BytesIO(request + commit)
        return channel

    def prepare(self):
        self.stack.enter_context(patch.object(install.Systemd, "directory", self.root))
        self.state = self.stack.enter_context(patch.object(install, "panel_state"))
        self.state.return_value = ("1.9.9", install.Settings())
        self.switch = self.stack.enter_context(patch.object(install, "switch_service"))
        self.probe = self.stack.enter_context(patch.object(install, "run_unprivileged"))
        self.probe.return_value = Mock(returncode=0, stdout=b"CrabServer 1.10.0\n")

    def test_only_the_approved_newer_package_can_be_installed(self):
        self.prepare()
        channel = self.channel()
        install.panel_update("systemd", channel)
        self.assertEqual(channel.sendall.call_args_list, [
            call(f"{self.archive.stat().st_size}\n".encode()), call(b"ready\n"),
        ])
        self.assertEqual(self.state.call_count, 2)
        self.assertEqual(self.state.call_args.args[1], 42)
        self.switch.assert_called_once()
        self.assertEqual(self.switch.call_args.args[-2:], ("1.9.9", self.tag))

    def test_binary_with_an_unexpected_version_cannot_trigger_a_restart(self):
        self.prepare()
        self.probe.return_value.stdout = b"CrabServer 1.8.0\n"
        channel = self.channel()
        with self.assertRaisesRegex(install.InstallError, "binary version"):
            install.panel_update("systemd", channel)
        self.assertNotIn(call(b"ready\n"), channel.sendall.call_args_list)
        self.switch.assert_not_called()
        self.assertEqual(list(self.root.glob(".crabserver-update-*")), [])

    def test_disconnect_unknown_command_or_changed_installation_cancels(self):
        self.prepare()
        for commit in (b"", b"cancel\n", b"installX\n"):
            channel = self.channel(commit)
            install.panel_update("systemd", channel)
            channel.sendall.assert_called_with(b"ready\n")
        self.state.side_effect = [self.state.return_value, ("1.10.1", install.Settings())]
        with self.assertRaisesRegex(install.InstallError, "changed while waiting"):
            install.panel_update("systemd", self.channel())
        self.switch.assert_not_called()

    def test_no_arbitrary_inputs_or_downgrades(self):
        self.prepare()
        for tag in ["v1.9.9", "1.5.0", "v2.0.0-beta", "../other", "1.0", "1." * 100]:
            with self.subTest(tag=tag), self.assertRaises(install.InstallError):
                request = f"{tag} {self.digest}\n".encode()
                install.panel_update("systemd", self.channel(request=request))
        self.github.assert_not_called()
        self.switch.assert_not_called()

    def test_incomplete_or_replaced_release_fails_before_executing_a_binary(self):
        self.prepare()
        archive, sums = self.release["assets"]
        for record, changes in [
            (self.release, {"prerelease": True}),
            (self.release, {"draft": True}),
            (self.release, {"tag_name": "v1.11.0"}),
            (sums, {"state": "new"}),
            (sums, {"digest": "sha256:" + "1" * 64}),
            (archive, {"digest": None}),
            (archive, {"digest": "sha256:" + "0" * 64}),
            (archive, {"size": 1}),
        ]:
            with self.subTest(changes=changes), patch.dict(record, changes):
                with self.assertRaises(install.InstallError):
                    install.panel_update("systemd", self.channel())
        self.archive.write_bytes(b"bad")
        with self.assertRaises(install.InstallError):
            install.panel_update("systemd", self.channel())
        self.probe.assert_not_called()
        self.switch.assert_not_called()

    def test_failed_health_check_restores_program_and_image_before_restarting(self):
        for kind in (install.Systemd, install.Compose):
            service = self.service(kind)
            service.configure = Mock(side_effect=lambda *_: service.unit.write_bytes(b"new"))
            marker = self.root / "restored"
            program = service.directory / "CrabServer"
            (self.root / "CrabServer").write_bytes(b"new")

            def start(target, settings, tag):
                self.assertIs(target, service)
                if tag == self.tag:
                    self.assertEqual(program.read_bytes(), b"new")
                    raise install.InstallError("health check failed")
                self.assertEqual(marker.read_text(), "1.9.9")
                self.assertEqual(program.read_bytes(), b"old")
                self.assertEqual(service.unit.read_bytes(), b"old")

            with patch.object(install, "PanelUpdates", return_value=Mock(directory=self.root)):
                with patch.object(install, "start_checked", side_effect=start) as checked:
                    with self.assertRaisesRegex(install.InstallError, "health check failed"):
                        install.switch_service(service, install.Settings(), self.root, "1.9.9", self.tag)
            self.assertEqual(checked.call_count, 2)
            self.assertFalse(marker.exists())
            self.assertEqual((service.directory / "crabserver-gst").read_bytes(), b"old")
            self.assertEqual((service.data / "accs.db").read_bytes(), b"old")
            self.assertEqual(service.env.read_bytes(), b"old")


if __name__ == "__main__":
    unittest.main()

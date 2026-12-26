"""Check the OpenWrt URL selection and LuCI permissions without a router."""

import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


FILES = Path(__file__).parent / "openwrt"
SERVICE = "/etc/init.d/crabserver"

# Stand in for rc.common, UCI and netifd. Run the actual init script's functions.
OPENWRT = """
extra_command() {
    :
}

config_load() {
    [ "$1" = crabserver ]
}

config_get() {
    case "$3" in
        port) port=${TEST_PORT:-$4} ;;
        lite) lite=${TEST_LITE:-$4} ;;
        https_only) https=${TEST_HTTPS:-$4} ;;
        *) exit 2 ;;
    esac
}

config_get_bool() {
    config_get "$@"
}

network_get_ipaddr() {
    [ "$2" = lan ] || exit 2
    [ -n "$TEST_LAN" ] || return 1
    read -r "$1" <<EOF
$TEST_LAN
EOF
}
"""


@unittest.skipUnless(shutil.which("sh"), "Requires a POSIX shell")
class AddressTests(unittest.TestCase):
    def run_init(self, command, **config):
        script = (FILES / "crabserver.init").read_text(encoding="utf-8")
        script = script.replace(". /lib/functions/network.sh", OPENWRT)
        return subprocess.run(
            ["sh", "-c", script + "\n" + command],
            env={f"TEST_{key.upper()}": value for key, value in config.items()},
            capture_output=True,
            text=True,
        )

    def test_lite_and_regular_defaults_and_overrides(self):
        cases = [
            ({"lite": "1"}, "https://192.168.2.1:8090"),
            ({}, "http://192.168.2.1:8090"),
            ({"lite": "1", "https": "0", "port": "8088"}, "http://192.168.2.1:8088"),
            ({"https": "1", "port": "8443"}, "https://192.168.2.1:8443"),
        ]
        for config, expected in cases:
            with self.subTest(config=config):
                result = self.run_init("address", lan="192.168.2.1", **config)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.strip(), expected)

    def test_only_private_lan_addresses_are_published(self):
        for ip in ("10.0.10.1", "172.16.0.1", "172.20.2.1", "172.31.255.1", "192.168.100.1"):
            with self.subTest(ip=ip):
                result = self.run_init("address", lan=ip, lite="1")
                self.assertEqual(result.stdout.strip(), f"https://{ip}:8090")

        excluded = (
            "", "127.0.0.1", "0.0.0.0", "169.254.1.2",
            "172.15.0.1", "172.32.0.1", "203.0.113.1",
        )
        for ip in excluded:
            with self.subTest(ip=ip):
                result = self.run_init("address", lan=ip)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(result.stdout, "")

    def test_unusable_ports_do_not_produce_links(self):
        for port in ("0", "65536", "8090/path", "80?token=test", "-1"):
            with self.subTest(port=port):
                result = self.run_init("address", lan="10.0.0.1", port=port)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(result.stdout, "")

    def test_dynamic_http_port_keeps_the_lan_listener(self):
        result = self.run_init('load_connection && echo "$lan_ip"', lan="10.0.0.1", port="0")
        self.assertEqual(result.stdout.strip(), "10.0.0.1")


@unittest.skipUnless(shutil.which("sh"), "Requires a POSIX shell")
class WizardTests(unittest.TestCase):
    def run_wizard(self, command, answers=(), directory=None):
        script = (FILES / "install.sh").read_text(encoding="utf-8")
        functions, _ = script.rsplit('main "$@"', 1)
        return subprocess.run(
            ["sh", "-c", functions + "\n" + command],
            cwd=directory,
            input="".join(answer + "\n" for answer in answers),
            capture_output=True,
            text=True,
        )

    def test_selects_assets_using_the_firmware_architecture(self):
        cases = {
            "mipsel_24kc": "mipsel",
            "mips_24kc": "mips",
            "aarch64_cortex-a53": "arm64",
            "arm_cortex-a7_neon-vfpv4": "arm7",
            "arm_cortex-a15_neon-vfpv4": "arm7",
            "x86_64": "amd64",
        }
        for architecture, expected in cases.items():
            with self.subTest(architecture=architecture):
                result = self.run_wizard(f"architecture {architecture}")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.strip(), expected)

        for unsupported in ("mips", "mips_4kec", "arm_arm926ej-s", "i386"):
            with self.subTest(unsupported=unsupported):
                result = self.run_wizard(f"architecture {unsupported}")
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")

    def settings(self, answers, total=115, available=60):
        # Pretend port 80 is already used by LuCI. No network access.
        command = f"""
            mode=--online
            arch=mipsel
            total={total}
            available={available}
            minimum_port=1024
            port_available() {{
                [ "$1" != 80 ]
            }}
            choose_profile
            choose_settings
            echo "$file $port $https $memory $readers"
        """
        result = self.run_wizard(command, answers)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.splitlines()[-1]

    def test_lite_defaults_adapt_to_router_memory(self):
        defaults = ["", "", "", ""]
        prefix = "CrabServer-Lite-openwrt-mipsel.tar.gz 8090 1"
        self.assertEqual(self.settings(defaults), f"{prefix} 4 1")
        self.assertEqual(self.settings(defaults, total=256, available=13), f"{prefix} 4 1")
        self.assertEqual(self.settings(defaults, total=256), f"{prefix} 8 2")

    def test_reprompts_for_bad_ports_and_requires_http_confirmation(self):
        answers = ["1", "н", "нет", "80", "81", "0", "hi", "65536", "8443", "2"]
        result = self.settings(answers)
        self.assertEqual(result, "CrabServer-Lite-openwrt-mipsel.tar.gz 8443 1 8 2")
        result = self.settings(["2", "n", "y", "8888", "2"])
        self.assertEqual(result, "CrabServer-openwrt-mipsel.tar.gz 8888 0 16 4")

    def test_local_mode_rejects_wrong_architecture(self):
        with tempfile.TemporaryDirectory() as folder:
            Path(folder, "CrabServer-Lite-openwrt-mips.tar.gz").touch()
            result = self.run_wizard(
                "mode=--local\narch=mipsel\nchoose_profile",
                directory=folder,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("CrabServer-Lite-openwrt-mipsel.tar.gz", result.stderr)

    def test_pressing_enter_at_confirmation_cancels_before_download(self):
        with tempfile.TemporaryDirectory() as folder:
            command = """
                mode=--online
                arch=mipsel
                total=115
                available=60
                minimum_port=1024
                choose_directory() {
                    directory=/opt/crabserver-lite
                }
                port_available() {
                    return 0
                }
                unpack() {
                    exit 42
                }
                wizard
            """
            result = self.run_wizard(command, ["", "", "", "", ""], directory=folder)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("Установка отменена", result.stdout)
            self.assertEqual(list(Path(folder).iterdir()), [])


class LuCITests(unittest.TestCase):
    def test_menu_and_permissions_cover_only_crabserver_actions(self):
        luci = FILES / "luci"
        menu = json.loads((luci / "menu.json").read_text(encoding="utf-8"))
        entry = menu["admin/services/crabserver"]
        self.assertEqual(entry["action"], {"type": "view", "path": "crabserver"})
        self.assertTrue((luci / "crabserver.js").is_file())
        self.assertEqual(entry["depends"]["acl"], ["luci-app-crabserver"])

        acl = json.loads((luci / "acl.json").read_text(encoding="utf-8"))
        permissions = acl["luci-app-crabserver"]
        for mode, actions in [
            ("read", ["webinfo"]),
            ("write", ["start", "stop", "restart", "enable", "disable"]),
        ]:
            with self.subTest(mode=mode):
                self.assertEqual(
                    permissions[mode],
                    {
                        "ubus": {"file": ["exec"]},
                        "file": {f"{SERVICE} {action}": ["exec"] for action in actions},
                    },
                )


if __name__ == "__main__":
    unittest.main()

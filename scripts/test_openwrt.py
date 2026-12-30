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
        lan_access) access=${TEST_ACCESS:-$4} ;;
        directory) directory=$TEST_DIR ;;
        memory_mib) memory=$4 ;;
        max_readers) readers=$4 ;;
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

network_get_subnet() {
    [ "$2" = lan ] || exit 2
    [ -n "$TEST_SUBNET" ] || return 1
    read -r "$1" <<EOF
$TEST_SUBNET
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

    def test_player_http_uses_only_the_current_private_lan(self):
        for network in ("10.0.0.1/8", "172.20.1.1/12", "192.168.88.1/24"):
            ip = network.split("/")[0]
            with self.subTest(network=network):
                result = self.run_init(
                    'load_connection && echo "$url $player_url $player_subnet"',
                    lan=ip,
                    subnet=network,
                    access="players",
                    port="8443",
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    result.stdout.strip(),
                    f"https://{ip}:8443 http://{ip}:8443 {network}",
                )

    def test_player_http_falls_back_to_https(self):
        ip = "192.168.88.1"
        for subnet in ("", "192.168.2.1/24", ip, f"{ip}/0", f"{ip}/15", f"{ip}/33", f"{ip}/foo"):
            with self.subTest(subnet=subnet):
                result = self.run_init(
                    'load_connection && echo "$url|$player_url|$player_subnet"',
                    lan=ip,
                    subnet=subnet,
                    access="open",
                )
                self.assertEqual(result.stdout.strip(), f"https://{ip}:8090||")

    def test_existing_or_password_protected_installations_stay_private(self):
        for mode in ("", "legacy", "unknown", "login"):
            with self.subTest(mode=mode):
                result = self.run_init(
                    'load_connection && echo "$url|$player_url|$player_subnet"',
                    lan="192.168.88.1",
                    subnet="192.168.88.1/24",
                    https="0" if mode == "login" else "1",
                    access=mode,
                )
                self.assertEqual(result.stdout.strip(), "https://192.168.88.1:8090||")

    def test_interactive_and_unattended_installations_share_the_address_summary(self):
        for mode in ("open", "players", "login"):
            with self.subTest(mode=mode):
                result = self.run_init(
                    "addresses",
                    lan="192.168.88.1",
                    subnet="192.168.88.1/24",
                    access=mode,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("https://192.168.88.1:8090", result.stdout)
                self.assertEqual("http://192.168.88.1:8090" in result.stdout, mode != "login")
                self.assertEqual("Просмотр без входа" in result.stdout, mode == "open")

    def test_luci_mode_change_preserves_service_state_and_pending_changes(self):
        with tempfile.TemporaryDirectory() as folder:
            Path(folder, "CrabServer").touch(mode=0o755)
            script = """
                uci() {
                    if [ "$1" = changes ]; then
                        printf '%s' "$TEST_PENDING"
                    else
                        echo "uci $*"
                    fi
                }
                running() {
                    [ "$TEST_RUNNING" = 1 ]
                }
                restart() {
                    echo restart
                }
            """
            for mode in ("open", "players", "login"):
                for running in ("0", "1"):
                    with self.subTest(mode=mode, running=running):
                        result = self.run_init(
                            script + f"access_{mode}", dir=folder, running=running,
                        )
                        self.assertEqual(result.returncode, 0, result.stderr)
                        expected = [f"uci set crabserver.main.lan_access={mode}", "uci commit crabserver"]
                        if running == "1":
                            expected.append("restart")
                        self.assertEqual(result.stdout.splitlines(), expected)

            pending = self.run_init(script + "access_open", dir=folder, pending="edit")
            self.assertNotEqual(pending.returncode, 0)
            self.assertEqual(pending.stdout, "")

    def test_guest_service_uses_waf_unless_player_origins_are_configured(self):
        script = """
            config_list_foreach() {
                [ "$1" = main ] && [ "$2" = player_origin ] || exit 2
                for site in $TEST_SITES; do
                    "$3" "$site"
                done
            }

            id() {
                echo 32768
            }

            procd_open_instance() { :; }
            procd_close_instance() { :; }
            procd_add_jail() { :; }
            procd_add_jail_mount() { :; }
            procd_add_jail_mount_rw() { :; }

            procd_set_param() {
                if [ "$1" = command ]; then
                    shift
                    printf '%s\\n' "$@"
                fi
            }

            procd_append_param() {
                procd_set_param "$@"
            }

            start_service
        """
        sites = ["http://localhost:3000", "https://player.example:8443"]
        cases = [
            ("open", []),
            ("players", []),
            ("open", sites),
            ("players", sites),
            ("login", sites),
        ]
        with tempfile.TemporaryDirectory() as folder:
            Path(folder, "CrabServer").touch(mode=0o755)
            data = Path(folder, "data")
            data.mkdir()
            for name in ("accs.db", "lite.keys"):
                (data / name).write_text("fixture", encoding="utf-8")

            for lite in ("0", "1"):
                for mode, configured in cases:
                    with self.subTest(lite=lite, mode=mode, sites=configured):
                        result = self.run_init(
                            script,
                            dir=folder,
                            lan="192.168.88.1",
                            subnet="192.168.88.1/24",
                            lite=lite,
                            access=mode,
                            sites=" ".join(configured),
                        )
                        self.assertEqual(result.returncode, 0, result.stderr)
                        args = result.stdout.splitlines()
                        self.assertIn("--httpauth", args)
                        self.assertEqual("--https-only" in args, mode == "login")
                        if mode != "login":
                            self.assertIn(f"--lan-guests={mode}", args)
                            self.assertIn("--http-players=192.168.88.1/24", args)
                        origins = [
                            arg for arg in args if arg.startswith(("--origin", "--player-origin"))
                        ]
                        expected = configured if mode != "login" else []
                        self.assertEqual(origins, [f"--player-origin={site}" for site in expected])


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
            echo "$file $port $https $memory $readers $access"
        """
        result = self.run_wizard(command, answers)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.splitlines()[-1]

    def test_lite_defaults_adapt_to_router_memory(self):
        defaults = ["", "", "", ""]
        prefix = "CrabServer-Lite-openwrt-mipsel.tar.gz 8090 1"
        self.assertEqual(self.settings(defaults), f"{prefix} 4 1 open")
        self.assertEqual(self.settings(defaults, total=256, available=13), f"{prefix} 4 1 open")
        self.assertEqual(self.settings(defaults, total=256), f"{prefix} 8 2 open")

    def test_full_wizard_defaults_to_open_viewing_with_optional_login(self):
        prefix = "CrabServer-openwrt-mipsel.tar.gz 8090 1 16 4"
        self.assertEqual(self.settings(["2", "", "", "2"]), f"{prefix} open")
        self.assertEqual(self.settings(["2", "bad", "2", "", "2"]), f"{prefix} players")
        self.assertEqual(self.settings(["2", "3", "", "", "2"]), f"{prefix} login")

    def test_reprompts_for_bad_ports_and_requires_http_confirmation(self):
        answers = ["1", "3", "н", "нет", "80", "81", "0", "hi", "65536", "8443", "2"]
        result = self.settings(answers)
        self.assertEqual(result, "CrabServer-Lite-openwrt-mipsel.tar.gz 8443 1 8 2 login")
        result = self.settings(["2", "3", "n", "y", "8888", "2"])
        self.assertEqual(result, "CrabServer-openwrt-mipsel.tar.gz 8888 0 16 4 legacy")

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
        controls = [
            "start", "stop", "restart", "enable", "disable",
            "access_open", "access_players", "access_login",
        ]
        for mode, actions, updates in [
            ("read", ["webinfo"], ["status"]),
            ("write", controls, ["check", "install", "cancel"]),
        ]:
            with self.subTest(mode=mode):
                allowed = {f"{SERVICE} {action}": ["exec"] for action in actions}
                for action in updates:
                    allowed[f"/usr/libexec/crabserver-update {action}"] = ["exec"]
                self.assertEqual(
                    permissions[mode],
                    {
                        "ubus": {"file": ["exec"]},
                        "file": allowed,
                    },
                )


if __name__ == "__main__":
    unittest.main()

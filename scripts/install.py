#!/usr/bin/env python3
"""Install and manage CrabServer on Linux using systemd or Docker Compose."""

import argparse
from contextlib import contextmanager, suppress
from dataclasses import dataclass, field
import fcntl
import getpass
import grp
import hashlib
import http.client
import ipaddress
import json
import os
from pathlib import Path
import platform
import pwd
import re
import shutil
import socket
import ssl
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
import warnings


REPOSITORY = "Sheinices/CrabServer"
RELEASES = f"https://github.com/{REPOSITORY}/releases"
API = f"https://api.github.com/repos/{REPOSITORY}/releases"
VERSION = re.compile(r"v?([0-9]+\.[0-9]+\.[0-9]+)")
ACCOUNT = re.compile(r"[a-z_][a-z0-9_-]{0,31}")
LANGUAGE = "ru"
LOCAL = "127.0.0.1"
ALL_IPV4 = "0.0.0.0/0"
LAN_NETWORKS = tuple(
    ipaddress.ip_network(cidr)
    for cidr in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")
)
SHARED_IPV4 = ipaddress.ip_network("100.64.0.0/10")
MEDIA = {"direct": "Direct streaming", "gst": "GStreamer", "ffmpeg": "FFmpeg"}
# Debian and Ubuntu ship ffprobe in ffmpeg, independently of the HLS backend.
PACKAGES = {
    "direct": ["ffmpeg"],
    "gst": [
        "ffmpeg",
        "gstreamer1.0-plugins-base",
        "gstreamer1.0-plugins-good",
        "gstreamer1.0-plugins-bad",
        "gstreamer1.0-plugins-ugly",
        "gstreamer1.0-libav",
    ],
    "ffmpeg": ["ffmpeg"],
}
SERVICE = Path("/etc/systemd/system/crabserver.service")
UNIT = """[Unit]
Description=CrabServer
Wants=network-online.target
After=network-online.target

[Service]
Type=simple
User=crabserver
Group=crabserver
StateDirectory=crabserver
StateDirectoryMode=0700
WorkingDirectory=/var/lib/crabserver
EnvironmentFile=-/etc/default/crabserver
ExecStart=/opt/crabserver/CrabServer --path /var/lib/crabserver
Restart=on-failure
RestartSec=5s
UMask=0077
NoNewPrivileges=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
"""


class InstallError(Exception):
    """An expected problem that can be explained without a traceback."""


class HttpsOnlyBuild(InstallError):
    """The selected server supports HTTPS but cannot also serve player HTTP."""


def tr(ru, en, **values):
    """Keep both languages in the single, checksum-verified installer."""
    template = en if LANGUAGE == "en" else ru
    return template.format(**values)


def say(ru, en, **values):
    print(tr(ru, en, **values))


def require(condition, ru, en, **values):
    if not condition:
        raise InstallError(tr(ru, en, **values))


def choose_language():
    print("Язык / Language\n  1. Русский\n  2. English")
    while True:
        reply = input("Выберите номер / Choose a number [1] ").strip().lower()
        if reply in ("", "1", "ru"):
            return "ru"
        if reply in ("2", "en"):
            return "en"
        print("Введите 1 или 2 / Enter 1 or 2.")


def command(*args, capture=False, check=True):
    return subprocess.run(
        args, check=check, text=True, stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE if capture else None,
        stderr=subprocess.PIPE if capture else None,
    )


def choose(title, options, default):
    print(f"\n{title}")
    for index, (_, label) in enumerate(options, 1):
        print(f"  {index}. {label}")
    initial = next(i for i, (key, _) in enumerate(options, 1) if key == default)
    while True:
        prompt = tr("Выберите номер", "Choose a number")
        reply = input(f"{prompt} [{initial}] ").strip()
        if not reply:
            return default
        if reply.isascii() and reply.isdigit() and 1 <= int(reply) <= len(options):
            return options[int(reply) - 1][0]
        say("Введите номер из списка.", "Enter a number from the list.")


def confirm(question, default=False):
    hint = tr("Д/н", "Y/n") if default else tr("д/Н", "y/N")
    while True:
        value = input(f"{question} [{hint}] ").strip().lower()
        if not value:
            return default
        if value in ("да", "д", "yes", "y"):
            return True
        if value in ("нет", "н", "no", "n"):
            return False
        say("Введите «да» или «нет».", "Enter yes or no.")


def number(label, default, low, high):
    while True:
        value = input(f"{label} [{default}] ").strip() or str(default)
        if value.isascii() and value.isdigit() and low <= int(value) <= high:
            return int(value)
        say(
            "Введите число от {low} до {high}.",
            "Enter a number from {low} to {high}.",
            low=low, high=high,
        )


def is_lan(ip):
    # Match the IPv4 ranges allowed by the server's --lan mode.
    address = ipaddress.ip_address(ip)
    return any(address in network for network in LAN_NETWORKS)


def ip_address_candidates(interfaces):
    # Some versions of iproute2 leave empty objects for filtered interfaces.
    for interface in interfaces:
        if not isinstance(interface, dict):
            continue
        addresses = interface.get("addr_info")
        if not isinstance(addresses, list):
            continue
        for address in addresses:
            if not isinstance(address, dict) or address.get("scope") != "global":
                continue
            name = interface.get("ifname") or address.get("label") or ""
            if not isinstance(name, str) or name.startswith(("docker", "veth", "br-", "virbr")):
                continue
            if address.get("tentative") or address.get("deprecated"):
                continue
            local = address.get("local")
            if isinstance(local, str):
                yield local


def network_address_candidates():
    if shutil.which("ip"):
        try:
            raw = command("ip", "-j", "addr", "show", "up", capture=True).stdout
            interfaces = json.loads(raw)
        except (OSError, subprocess.CalledProcessError, ValueError):
            # Older ip implementations may not support JSON output.
            interfaces = None
        if isinstance(interfaces, list):
            return ip_address_candidates(interfaces)
    try:
        return command("hostname", "-I", capture=True).stdout.split()
    except (OSError, subprocess.CalledProcessError):
        return []


def interface_addresses():
    result = []
    for value in network_address_candidates():
        try:
            address = ipaddress.ip_address(value)
        except ValueError:
            continue
        if address.is_loopback or address.is_multicast or address.is_link_local or address.is_unspecified:
            continue
        if not (address.is_global or is_lan(address) or address in SHARED_IPV4):
            continue
        if str(address) not in result:
            result.append(str(address))
    return result


def url_host(host):
    return f"[{host}]" if ":" in host else host


def public_host(value):
    """Accept an address or DNS name, never a URL, credentials or command arguments."""
    host = value.strip().lower()
    if host.startswith("[") and host.endswith("]") and ":" in host:
        host = host[1:-1]
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        labels = host.split(".")
        valid = (
            1 < len(labels) and len(host) <= 253
            and re.fullmatch(r"[a-z]{2,63}|xn--[a-z0-9-]+", labels[-1])
            and labels[-1] not in ("localhost", "local")
            and all(re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", label) for label in labels)
        )
        if valid:
            return host
    else:
        if address.is_global and not address.is_multicast and "%" not in host:
            return str(address)
    raise InstallError(tr(
        "Введите внешний IP или домен без https://, порта и пути.",
        "Enter a public IP or domain without https://, a port or a path.",
    ))


def domain_name(value):
    domain = public_host(value)
    require(
        re.search(r"[a-z]", domain) and ":" not in domain,
        "Укажите домен, например media.example.org.",
        "Enter a domain such as media.example.org.",
    )
    return domain


def proxy_ip(value):
    try:
        address = ipaddress.ip_address(value)
    except ValueError:
        address = None
    require(
        address and not address.is_unspecified and not address.is_multicast and "%" not in value,
        "Укажите один IP прокси без порта или введите «-», чтобы отключить доверие.",
        "Enter one proxy IP without a port, or type '-' to disable trust.",
    )
    return str(address)


def choose_proxy_ip(previous):
    say(
        "Если прокси перезаписывает X-Real-IP, укажите его IP со стороны CrabServer. "
        "Тогда WAF и журнал покажут адрес клиента. Enter сохраняет текущую настройку. "
        "Введите «-», чтобы игнорировать заголовок.",
        "If the proxy overwrites X-Real-IP, enter its IP as seen by CrabServer. "
        "WAF and logs will use the client's address. Press Enter to keep the current setting. "
        "Type '-' to ignore the header.",
    )
    label = tr("Доверенный IP прокси", "Trusted proxy IP")
    while True:
        reply = input(f"{label} [{previous or '-'}] ").strip() or previous
        try:
            return proxy_ip(reply) if reply and reply != "-" else ""
        except InstallError as error:
            print(error)


def public_ip(value):
    host = public_host(value)
    try:
        return str(ipaddress.ip_address(host))
    except ValueError:
        raise InstallError(tr(
            "Для сертификата на IP нужен публичный IP. Для домена выберите обратный прокси.",
            "An IP certificate requires a public IP. For a domain, choose the reverse proxy option.",
        )) from None


def player_ipv4(value):
    try:
        address = ipaddress.IPv4Address(value)
    except ValueError:
        address = None
    require(
        address and not address.is_unspecified and not address.is_multicast,
        "Введите один IPv4 без порта и маски сети.",
        "Enter one IPv4 address without a port or network mask.",
    )
    return str(address)


def choose_http_players(previous):
    default = "https"
    if previous:
        default = "all" if previous == ALL_IPV4 else "one"
    mode = choose(
        tr("Как подключать плееры к VPS?", "How should players connect to the VPS?"),
        [
            ("https", tr("Только HTTPS", "HTTPS only")),
            ("one", tr("HTTPS для всех, HTTP с одного IPv4", "HTTPS for everyone, HTTP from one IPv4 address")),
            ("all", tr("HTTPS и HTTP с любого IPv4", "HTTPS and HTTP from any IPv4 address")),
        ],
        default,
    )
    if mode == "https":
        return ""

    network = ALL_IPV4
    if mode == "one":
        prior_ip = previous if default == "one" else ""
        label = tr("Внешний IPv4 плеера", "Player's public IPv4 address")
        while True:
            reply = input(f"{label} [{prior_ip}] " if prior_ip else f"{label} ").strip()
            try:
                network = player_ipv4(reply or prior_ip)
                break
            except InstallError as error:
                print(error)

    say(
        "По HTTP пароль или ключ устройства и видео передаются без шифрования. "
        "Панель останется на HTTPS. HTTP будет работать до ручного отключения.",
        "HTTP sends the password or device key and video without encryption. "
        "The dashboard stays on HTTPS. HTTP stays enabled until you turn it off.",
    )
    if network == previous:
        return network
    if confirm(tr("Включить HTTP для плееров?", "Enable HTTP for players?")):
        return network
    return ""


def choose_vps(addresses, previous_address, previous_host, *, ip_only=False):
    public = [ip for ip in addresses if ipaddress.ip_address(ip).is_global]
    default = previous_address if previous_address in addresses else (public or addresses)[0]
    address = default
    if len(addresses) > 1:
        address = choose(
            tr("На каком IP сервера принимать HTTPS?", "Which server IP should listen for HTTPS?"),
            [(ip, ip) for ip in addresses], default,
        )
    host = previous_host if address == previous_address else ""
    if ip_only and host:
        try:
            public_ip(host)
        except InstallError:
            host = ""
    if not host and address in public:
        host = address
    if address not in public:
        say(
            "На сервере выбран {ip}. Для VPS за NAT пробросьте тот же порт TCP на этот адрес.",
            "The server will listen on {ip}. Behind NAT, forward the same TCP port to this address.",
            ip=address,
        )
    if ip_only:
        label = tr("Внешний IP VPS", "Public IP of the VPS")
    else:
        label = tr("Внешний IP или домен VPS", "Public IP or domain of the VPS")
    while True:
        reply = input(f"{label} [{host}] " if host else f"{label} ").strip() or host
        try:
            return address, public_ip(reply) if ip_only else public_host(reply)
        except InstallError as error:
            print(error)


def valid_webroot(value):
    path = Path(value)
    require(
        re.fullmatch(r"/[A-Za-z0-9._/-]+", value)
        and ".." not in path.parts and path != Path("/") and path.is_dir()
        and path.resolve() == path,
        "Укажите существующий абсолютный каталог без пробелов и символических ссылок.",
        "Enter an existing absolute directory without spaces or symlinks.",
    )
    return str(path)


def choose_webroot(previous):
    say(
        "Для выпуска и продления откройте снаружи TCP 80. Если порт свободен, нажмите Enter. "
        "Если занят веб-сервером, укажите корень сайта, который отдаёт /.well-known/acme-challenge/.",
        "Allow public TCP 80 for issuance and renewal. Press Enter if it is free. If a web server "
        "uses it, enter the document root serving /.well-known/acme-challenge/.",
    )
    label = tr("Каталог сайта", "Webroot directory")
    while True:
        if previous:
            reply = input(f"{label} [{previous}] (- = standalone) ").strip() or previous
        else:
            reply = input(f"{label} [standalone] ").strip()
        if reply in ("", "-"):
            return ""
        try:
            return valid_webroot(reply)
        except InstallError as error:
            print(error)


def check_port(address, port):
    targets = [LOCAL]
    if address not in (LOCAL, "auto"):
        targets.append(address)
    for target in targets:
        family = socket.AF_INET6 if ":" in target else socket.AF_INET
        with socket.socket(family) as listener:
            listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                listener.bind((target, port))
                listener.listen(1)
            except OSError as error:
                message = tr(
                    "Адрес {ip}:{port} недоступен. {reason}.",
                    "Cannot listen on {ip}:{port}. {reason}.",
                    ip=target, port=port, reason=error.strerror,
                )
                raise InstallError(message) from error


def read_accounts(path):
    if not path.exists():
        return {}
    require(
        path.is_file() and not path.is_symlink() and path.stat().st_size <= 8 * 1024**2,
        "Проверьте файл accs.db.",
        "Check the accs.db file.",
    )
    accounts = json.loads(path.read_text(encoding="utf-8"))
    require(
        isinstance(accounts, dict),
        "В accs.db ожидается объект JSON.",
        "Expected a JSON object in accs.db.",
    )
    for name, record in accounts.items():
        valid = name and name.isprintable() and ":" not in name
        legacy = isinstance(record, str) and 0 < len(record.encode()) <= 4096
        current = (
            isinstance(record, dict)
            and isinstance(record.get("password_hash"), str)
            and record["password_hash"].startswith("$argon2id$")
            and record.get("role") in ("admin", "user", "viewer")
            and "password" not in record
        )
        require(
            valid and (legacy or current),
            "Проверьте записи в accs.db.",
            "Check the accounts in accs.db.",
        )
    return accounts


def ask_accounts(enabled, accounts, suggest_login=False, required=False):
    if accounts:
        options = [
            ("keep", tr("Использовать сохранённые учётные записи", "Use the saved accounts")),
            ("change", tr("Изменить логин или пароль", "Change a username or password")),
            ("create", tr("Добавить администратора", "Add an administrator")),
        ]
        if not enabled:
            say(
                "При включении входа сохранятся роли и блокировки пользователей.",
                "Existing roles and disabled accounts will be preserved.",
            )
        default = "keep" if enabled or required else "off"
    else:
        options = [("create", tr("Создать логин и пароль", "Create a username and password"))]
        default = "create" if suggest_login or required else "off"
    if not required:
        off = tr("Без пароля", "No password")
        if accounts:
            off = tr("Без пароля (файл сохранится)", "No password (keep the accounts file)")
        options.append(("off", off))
    action = default
    if len(options) > 1:
        title = tr("Вход в панель и плееры", "Sign-in for the dashboard and players")
        action = choose(title, options, default)
    if action in ("keep", "off"):
        return action == "keep", None

    if action == "create":
        say(
            "Эта учётная запись получит права администратора. Другие роли доступны в панели.",
            "This account will be an administrator. Add other roles in the dashboard.",
        )
    current = None
    if action == "change":
        current = next(iter(accounts))
        if len(accounts) > 1:
            current = choose(tr("Учётная запись", "Account"), [(name, name) for name in accounts], current)
    while True:
        label = tr("Логин", "Username")
        name = input(f"{label} [{current}] " if current else f"{label} ").strip() or current
        if not name or ":" in name or not name.isprintable():
            say("Введите непустой логин без двоеточия.", "Enter a non-empty username without a colon.")
        elif name != current and name in accounts:
            say("Такой логин уже есть.", "That username already exists.")
        else:
            break

    with warnings.catch_warnings():
        warnings.simplefilter("error", getpass.GetPassWarning)
        while True:
            password = getpass.getpass(tr("Новый пароль (ввод скрыт) ", "New password (hidden) "))
            if len(password) < 12 or len(password.encode()) > 1024:
                say(
                    "Нужно не менее 12 символов и не более 1024 байт.",
                    "Use at least 12 characters and no more than 1024 bytes.",
                )
                continue
            if password == getpass.getpass(tr("Повторите пароль ", "Repeat the password ")):
                break
            say("Пароли различаются. Попробуйте ещё раз.", "Passwords do not match. Try again.")
    updated = dict(accounts)
    old = updated.pop(current, None)
    if isinstance(old, dict):
        say(
            "Смена пароля отзовёт ключи устройств. Настройки двухфакторного входа сохранятся.",
            "Changing the password revokes device keys. Two-factor settings will be kept.",
        )
        updated[name] = {**old, "password": password, "devices": []}
    else:
        updated[name] = password
    return True, updated


def run_unprivileged(binary, option, secret=None):
    # Both installation modes keep a root-owned static binary on the host.
    # Never put a password into argv, the environment or a shell pipeline.
    return subprocess.run(
        [binary, option], user=65534, group=65534, extra_groups=[], cwd="/", env={},
        input=secret, stdin=subprocess.DEVNULL if secret is None else None,
        capture_output=True, timeout=30,
    )


def check_player_support(binary, settings):
    if not settings.http_players and not settings.player_origins:
        return
    help_text = run_unprivileged(binary, "--help")
    require(
        help_text.returncode == 0,
        "Не удалось проверить параметры запуска выбранной сборки.",
        "Could not check the startup options of the selected build.",
    )
    flags = set(help_text.stdout.split())
    require(
        not settings.player_origins or b"--player-origin" in flags,
        "Эта сборка не поддерживает список сайтов при запуске. Выберите другую сборку.",
        "This build does not support startup site lists. Choose another build.",
    )
    if not settings.http_players or b"--http-players" in flags:
        return
    require(
        b"--https-only" in flags,
        "Для выбранного режима VPS нужна сборка с поддержкой HTTPS.",
        "This VPS configuration requires a build with HTTPS support.",
    )
    raise HttpsOnlyBuild(tr(
        "Эта сборка не поддерживает HTTP и HTTPS на одном порту. "
        "Для подключения по HTTP нужна сборка с параметром --http-players.",
        "This build does not support HTTP and HTTPS on the same port. "
        "Player HTTP requires a build with the --http-players option.",
    ))


def prepare_accounts(binary, accounts):
    """Retain the old file format only when configuring an older installation."""
    help_text = run_unprivileged(binary, "--help")
    require(
        help_text.returncode == 0,
        "Не удалось проверить возможности CrabServer.",
        "Could not check CrabServer capabilities.",
    )
    if b"--hash-password" not in help_text.stdout:
        require(
            all(isinstance(value, str) for value in accounts.values()),
            "Эта версия не читает хеши паролей. Для отката нужна копия accs.db до обновления.",
            "This version cannot read password hashes. Downgrading requires a pre-upgrade accs.db.",
        )
        say(
            "Старая версия хранит пароли открытым текстом. Обновите CrabServer.",
            "The old version stores plain-text passwords. Upgrade CrabServer.",
        )
        return accounts
    prepared = {}
    for name, value in accounts.items():
        record = {"role": "admin", "password": value} if isinstance(value, str) else dict(value)
        password = record.pop("password", None)
        if password is not None:
            result = run_unprivileged(binary, "--hash-password", password.encode("utf-8"))
            digest = result.stdout.strip()
            require(
                result.returncode == 0
                and re.fullmatch(rb"\$argon2id\$v=19\$m=\d+,t=\d+,p=\d+\$[A-Za-z0-9+/]+\$[A-Za-z0-9+/]+", digest),
                "Не удалось создать хеш пароля.",
                "Password hashing failed.",
            )
            record["password_hash"] = digest.decode("ascii")
        prepared[name] = record
    return prepared


def linux_arch():
    machine = platform.machine().lower()
    if machine in ("armv7l", "armv8l"):
        return "arm7"
    if machine in ("aarch64", "arm64"):
        # A 32-bit distribution can run on a 64-bit ARM kernel.
        return "arm64" if sys.maxsize > 2**32 else "arm7"
    if machine in ("x86_64", "amd64") and sys.maxsize > 2**32:
        return "amd64"
    raise InstallError(tr(
        "Нет сборки для этой системы ({machine}).",
        "No build is available for this system ({machine}).",
        machine=machine,
    ))


def asset_name():
    return f"CrabServer-linux-{linux_arch()}.tar.gz"


def media_options():
    options = [
        ("direct", tr("Прямой поток без перекодирования", "Direct streaming without transcoding")),
    ]
    if linux_arch() != "arm7":
        gst = tr(
            "GStreamer для HLS, выбора звука и передачи 4K без перекодирования",
            "GStreamer for HLS, audio track selection and 4K without video transcoding",
        )
        options.append(("gst", gst))
    ffmpeg = tr("FFmpeg для HLS с перекодированием видео", "FFmpeg for HLS transcoding")
    options.append(("ffmpeg", ffmpeg))
    return options


def open_url(url):
    request = urllib.request.Request(url, headers={"User-Agent": "CrabServer-installer"})
    response = urllib.request.urlopen(request, timeout=60)
    if not response.geturl().startswith("https://"):
        response.close()
        raise InstallError(tr("Скачивание возможно только по HTTPS.", "Downloads require HTTPS."))
    return response


def fetch(url, limit):
    with open_url(url) as response:
        content = response.read(limit + 1)
    require(
        0 < len(content) <= limit,
        "Неожиданный размер ответа GitHub.",
        "Unexpected GitHub response size.",
    )
    return content


def version_number(value):
    match = VERSION.fullmatch(value)
    require(match, "Укажите версию в формате X.Y.Z.", "Specify the version as X.Y.Z.")
    return tuple(int(part) for part in match[1].split("."))


def select_release(media, version, local):
    name = asset_name()
    gst_name = name.replace(".tar.gz", "-gst.tar.gz")
    choices = [gst_name, name] if media == "gst" else [name, gst_name]
    if local:
        for candidate in choices:
            if (local / candidate).is_file() and (local / (candidate + ".sha256")).is_file():
                return None, candidate
        message = tr(
            "В {path} нужен {name} или {gst_name} и его файл .sha256.",
            "Place {name} or {gst_name} and its .sha256 file in {path}.",
            name=name, gst_name=gst_name, path=local,
        )
        raise InstallError(message)

    if version is not None:
        version_number(version)
        number = version.removeprefix("v")
        target = "v" + number
        try:
            response = fetch(f"{API}/tags/{target}", 8 * 1024 * 1024)
        except urllib.error.HTTPError as error:
            if error.code != 404:
                raise
            error.close()
            # GitHub Releases also accepts a numeric tag without the v prefix.
            target = number
            response = fetch(f"{API}/tags/{target}", 8 * 1024 * 1024)
        release = json.loads(response)
        require(
            release.get("tag_name") == target,
            "GitHub вернул другой выпуск.",
            "GitHub returned a different release.",
        )
        releases = [release]
    else:
        releases = json.loads(fetch(API + "?per_page=20", 8 * 1024 * 1024))

    # A backport can be published after a newer version. Compare version numbers,
    # and keep the archive and its checksum together even for module-only releases.
    candidates = []
    for release in releases:
        tag = release["tag_name"]
        if release["draft"] or release["prerelease"] or not VERSION.fullmatch(tag):
            continue
        assets = {item["name"] for item in release["assets"] if item["state"] == "uploaded"}
        for candidate in choices:
            if {candidate, candidate + ".sha256"} <= assets:
                candidates.append((tag, candidate))
                break
    require(
        candidates,
        "Не найдена стабильная сборка {name} с SHA-256. Проверьте {url}",
        "No stable {name} build with SHA-256 found. Check {url}",
        name=name, url=RELEASES,
    )
    return max(candidates, key=lambda pair: version_number(pair[0]))


def download(directory, tag, name, local, media, *, expected=None, progress=None):
    url = f"{RELEASES}/download/{tag}/{name}"
    say("Проверяю {name} из {source}…", "Checking {name} from {source}…", name=name, source=local or tag)
    if local:
        with (local / (name + ".sha256")).open("rb") as stream:
            raw = stream.read(1025)
        require(
            len(raw) <= 1024,
            "Слишком большой файл контрольной суммы.",
            "The checksum file is too large.",
        )
    else:
        raw = fetch(url + ".sha256", 1024)
    if expected:
        require(
            hashlib.sha256(raw).hexdigest() == expected["checksum"],
            "Файл контрольной суммы отличается от опубликованного.",
            "Checksum file differs from the published release.",
        )
    checksum = raw.decode("ascii").split()
    require(
        len(checksum) == 2 and checksum[1] == name and re.fullmatch("[a-f0-9]{64}", checksum[0])
        and (not expected or checksum[0] == expected["digest"]),
        "Неверный формат файла контрольной суммы.",
        "Invalid checksum file format.",
    )
    archive = directory / name
    digest = hashlib.sha256()
    source = (local / name).open("rb") if local else open_url(url)
    with source, archive.open("xb") as target:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            require(
                target.tell() + len(chunk) <= (expected["size"] if expected else 128 * 1024**2),
                "Архив слишком большой.",
                "Archive too large.",
            )
            digest.update(chunk)
            target.write(chunk)
            if progress:
                progress(target.tell())
    require(
        digest.hexdigest() == checksum[0] and (not expected or archive.stat().st_size == expected["size"]),
        "SHA-256 не совпадает. Установка прервана.",
        "SHA-256 mismatch. Installation stopped.",
    )
    with tarfile.open(archive, "r:gz") as bundle:
        for binary in ("CrabServer", "crabserver-gst"):
            matches = [item for item in bundle if item.name in (binary, "./" + binary)]
            if binary == "crabserver-gst" and not matches:
                require(
                    media != "gst",
                    "В архиве нет crabserver-gst. Выберите сборку с GStreamer.",
                    "Missing crabserver-gst. Choose a build with GStreamer.",
                )
                continue
            require(
                len(matches) == 1 and matches[0].isfile() and 0 < matches[0].size <= 256 * 1024**2,
                "В архиве отсутствует корректный {binary}.",
                "The archive does not contain a valid {binary}.",
                binary=binary,
            )
            with bundle.extractfile(matches[0]) as source, (directory / binary).open("wb") as target:
                shutil.copyfileobj(source, target)
            (directory / binary).chmod(0o755)
    say("Контрольная сумма SHA-256 совпадает.", "SHA-256 checksum verified.")


def atomic_write(path, data, mode=0o600, owner=None):
    """Replace a whole file. A running server may still have the old binary open."""
    require(
        not path.is_symlink(),
        "Отказ от замены символической ссылки {path}.",
        "Refusing to replace symbolic link {path}.",
        path=path,
    )
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as pending:
        temp = Path(pending.name)
        try:
            if isinstance(data, Path):
                with data.open("rb") as source:
                    shutil.copyfileobj(source, pending)
            else:
                pending.write(data.encode("utf-8"))
            pending.flush()
            if owner:
                os.fchown(pending.fileno(), *owner)
            os.fchmod(pending.fileno(), mode)
            os.fsync(pending.fileno())
            os.replace(temp, path)
        finally:
            temp.unlink(missing_ok=True)


def read_env(text):
    values = {}
    for line in text.splitlines():
        key, sep, value = line.strip().partition("=")
        if sep and key.strip().startswith("CRAB_"):
            values[key.strip()] = value.strip().strip("\"'")
    return values


def update_env(text, values):
    lines = []
    for line in text.splitlines():
        key = line.partition("=")[0].strip()
        if key not in values:
            lines.append(line)
    lines.extend(f"{k}={v}" for k, v in values.items() if v is not None)
    return "\n".join(lines) + "\n"


def boolean(value):
    return value.lower() in ("true", "1", "yes", "on")


@dataclass
class Settings:
    port: int = 8090
    address: str = LOCAL
    vps_host: str = ""
    memory: int = 128
    media: str = "direct"
    auth: bool = False
    autostart: bool = True
    accounts: dict = field(default=None, repr=False)
    original_accounts: dict = field(default=None, repr=False)
    tls_mode: str = "self"
    domain: str = ""
    webroot: str = ""
    trusted_proxy: str = ""
    http_players: str = ""
    player_origins: tuple = ()
    max_readers: int = 16

    @property
    def proxy(self):
        return self.tls_mode == "proxy"

    @property
    def acme(self):
        return self.tls_mode == "acme"

    @classmethod
    def load(cls, env, autostart):
        addresses = env.get("CRAB_IP", "").split(",")
        interfaces = [ip for ip in addresses if ip and ip != LOCAL]
        default = "auto" if boolean(env.get("CRAB_LAN", "false")) else LOCAL
        external = env.get("CRAB_INSTALLER_VPS_HOST", "")
        tls_mode = env.get("CRAB_INSTALLER_TLS", "self")
        domain = env.get("CRAB_INSTALLER_DOMAIN", "")
        trusted = env.get("CRAB_TRUSTED_PROXY", "")
        require(
            tls_mode in ("self", "proxy", "acme")
            and (tls_mode != "acme" or external)
            and (tls_mode != "proxy" or not external),
            "Проверьте режим HTTPS в параметрах установки.",
            "Check the HTTPS mode in the installer settings.",
        )
        media = "direct"
        if boolean(env.get("CRAB_GST", "false")):
            media = "gst"
        elif boolean(env.get("CRAB_HLS", "false")):
            media = "ffmpeg"
        readers = str(env.get("CRAB_MAX_READERS", "16"))
        require(
            re.fullmatch(r"[0-9]{1,3}", readers) and 1 <= int(readers) <= 128,
            "CRAB_MAX_READERS должен быть целым числом от 1 до 128.",
            "CRAB_MAX_READERS must be an integer from 1 to 128.",
        )
        return cls(
            port=int(env.get("CRAB_PORT", 8090)),
            address=interfaces[0] if interfaces else default,
            vps_host=public_host(external) if external else "",
            tls_mode=tls_mode,
            domain=domain_name(domain) if domain else "",
            trusted_proxy=proxy_ip(trusted) if trusted else "",
            http_players=env.get("CRAB_INSTALLER_HTTP_PLAYERS", ""),
            player_origins=tuple(filter(None, env.get("CRAB_PLAYER_ORIGIN", "").split(","))),
            webroot=env.get("CRAB_INSTALLER_WEBROOT", ""),
            memory=int(env.get("CRAB_MEMORY_MIB", 128)),
            max_readers=int(readers),
            media=media,
            auth=boolean(env.get("CRAB_HTTPAUTH", "false")),
            autostart=autostart,
        )

    def environment(self):
        bind = self.address
        if bind == "auto":
            bind = None
        elif bind != LOCAL:
            bind = f"{LOCAL},{bind}"
        return {
            "CRAB_IP": bind,
            "CRAB_PORT": self.port,
            "CRAB_LAN": str(self.address != LOCAL and not self.vps_host).lower(),
            "CRAB_INSTALLER_VPS_HOST": self.vps_host or None,
            "CRAB_INSTALLER_TLS": self.tls_mode if self.acme or self.proxy else None,
            "CRAB_INSTALLER_DOMAIN": self.domain or None,
            "CRAB_INSTALLER_WEBROOT": self.webroot or None,
            "CRAB_TRUSTED_PROXY": self.trusted_proxy or None,
            "CRAB_INSTALLER_HTTP_PLAYERS": self.http_players or None,
            "CRAB_PLAYER_ORIGIN": ",".join(self.player_origins) or None,
            "CRAB_MEMORY_MIB": self.memory,
            "CRAB_MAX_READERS": self.max_readers if self.max_readers != 16 else None,
            "CRAB_HTTPAUTH": str(self.auth).lower(),
            "CRAB_GST": str(self.media == "gst").lower(),
            "CRAB_HLS": str(self.media == "ffmpeg").lower(),
        }

    def listener(self):
        if self.address != "auto":
            return self.address
        # Match the route lookup in CrabServer's automatic LAN mode.
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
            try:
                probe.connect(("192.0.2.1", 9))
                address = probe.getsockname()[0]
            except OSError:
                return LOCAL
            return address if is_lan(address) else LOCAL

    def endpoint(self):
        if self.proxy and self.domain:
            return f"https://{self.domain}"
        if self.vps_host:
            return f"https://{url_host(self.vps_host)}:{self.port}"
        return f"http://{url_host(self.listener())}:{self.port}"

    def server_arguments(self, port, *, docker=False):
        if self.http_players:
            require(
                self.vps_host and not self.proxy and not self.trusted_proxy
                and isinstance(ipaddress.ip_address(self.address), ipaddress.IPv4Address)
                and (self.http_players == ALL_IPV4 or player_ipv4(self.http_players) == self.http_players),
                "Для HTTP плееров нужен прямой доступ к VPS по IPv4.",
                "Player HTTP requires a direct IPv4 VPS address.",
            )
        if self.proxy:
            require(
                self.auth and self.address == LOCAL and not self.vps_host
                and (not self.domain or domain_name(self.domain) == self.domain),
                "За прокси нужны локальный адрес и пароль.",
                "Reverse proxy mode requires loopback and a password.",
            )
            return ["--public-url", self.endpoint()] if self.domain else []
        if not self.vps_host:
            return []
        address = ipaddress.ip_address(self.address) if self.address != "auto" else None
        require(
            self.auth and address and not address.is_loopback and not address.is_unspecified
            and not address.is_multicast and public_host(self.vps_host) == self.vps_host,
            "Для внешнего доступа нужны пароль и конкретный IP сервера.",
            "External access requires a password and a specific server IP.",
        )
        mode = ["--http-players", self.http_players] if self.http_players else ["--https-only"]
        args = ["--ssl", *mode, "--sslport", str(port), "--public-url", self.endpoint()]
        if self.acme:
            public_ip(self.vps_host)
            pair = "/data/crabserver-acme.pem" if docker else "/var/lib/crabserver/crabserver-acme.pem"
            args.extend(["--sslcert", pair, "--sslkey", pair])
        return args

    def edit_players(self):
        if self.vps_host and ipaddress.ip_address(self.address).version == 4:
            self.http_players = choose_http_players(self.http_players)
        else:
            self.http_players = ""

        if self.player_origins:
            say(
                "При запуске разрешены веб-плееры с адресов {sites}.",
                "Web players allowed at startup include {sites}.",
                sites=", ".join(self.player_origins),
            )
            keep = confirm(tr(
                "Сохранить этот список при запуске? Если убрать его, доступом будет управлять WAF.",
                "Keep this startup list? Remove it to manage sites entirely in WAF.",
            ), True)
            if not keep:
                self.player_origins = ()

    def edit_vps(self, addresses):
        if addresses:
            default = self.tls_mode if self.vps_host or self.proxy else "acme"
            mode = choose(
                tr("Установить сертификат на CrabServer?", "Install a certificate on CrabServer?"),
                [
                    ("acme", tr("Да, Let's Encrypt для IP с автопродлением",
                                "Yes, Let's Encrypt for the IP with automatic renewal")),
                    ("proxy", tr("Нет, подключу домен через обратный прокси",
                                 "No, I will use a domain through a reverse proxy")),
                    ("self", tr("Локальный сертификат CrabServer (по умолчанию самоподписанный)",
                                "CrabServer's local certificate (self-signed by default)")),
                ],
                default,
            )
        else:
            mode = "proxy"
        if mode == "proxy":
            self.address = LOCAL
            self.vps_host = ""
            self.http_players = ""
            self.webroot = ""
            say(
                "HTTP будет доступен только на 127.0.0.1. Настройте HTTPS на своём прокси. "
                "Домен можно указать позже через --configure.",
                "HTTP will listen on 127.0.0.1 only. Configure HTTPS on your proxy. "
                "You can set the domain later with --configure.",
            )
            while True:
                label = tr("Домен без https://", "Domain without https://")
                reply = input(f"{label} [{self.domain}] ").strip() or self.domain
                try:
                    self.domain = domain_name(reply) if reply and reply != "-" else ""
                    break
                except InstallError as error:
                    print(error)
            self.trusted_proxy = choose_proxy_ip(self.trusted_proxy)
        else:
            address, host = choose_vps(addresses, self.address, self.vps_host, ip_only=mode == "acme")
            if mode == "acme":
                self.webroot = choose_webroot(self.webroot)
                if not self.acme or self.vps_host != host:
                    say(
                        "IP попадёт в публичный журнал сертификатов. Условия Let's Encrypt "
                        "https://letsencrypt.org/repository/",
                        "Your IP will appear in public certificate logs. Let's Encrypt terms "
                        "https://letsencrypt.org/repository/",
                    )
                    if not confirm(tr("Принять условия Let's Encrypt?", "Accept the Let's Encrypt terms?")):
                        raise InstallError(tr("Выпуск отменён.", "Certificate issuance cancelled."))
            else:
                self.webroot = ""
                say(
                    "Плеер может отклонить самоподписанный сертификат.",
                    "Players may reject a self-signed certificate.",
                )
            self.address, self.vps_host = address, host
            self.domain = ""
            self.trusted_proxy = ""
        self.tls_mode = mode

    def edit_address(self, docker):
        addresses = interface_addresses()
        options = [(LOCAL, tr("Только этот сервер и SSH-туннель", "This server and SSH tunnels only"))]
        for ip in addresses:
            if is_lan(ip):
                options.append((ip, tr("Домашняя сеть через {ip}", "Local network via {ip}", ip=ip)))
        if addresses:
            label = tr("VPS · внешний адрес, HTTPS и пароль", "VPS · public address, HTTPS and password")
            options.append(("vps", label))
        else:
            options.append(("vps", tr("Домен через обратный прокси", "Domain via reverse proxy")))
        if self.address == "auto" and not docker:
            options.append(("auto", tr("Автоматический выбор домашней сети", "Detect the local network")))
        previous = "vps" if self.vps_host or self.proxy else self.address
        default = previous if previous in dict(options) else LOCAL
        selected = choose(
            tr("Откуда подключаться к панели и плеерам?", "Where will you connect from?"),
            options, default,
        )
        if selected == "vps":
            self.edit_vps(addresses)
        else:
            self.address = selected
            self.vps_host = ""
            self.http_players = ""
            self.tls_mode = "self"
            self.domain = ""
            self.webroot = ""
            self.trusted_proxy = ""
            if not addresses:
                say(
                    "Сетевой IP не найден. Для доступа с другого компьютера используйте SSH-туннель.",
                    "No network IP found. Use an SSH tunnel to connect from another computer.",
                )

    def edit(self, accounts, docker, running):
        self.edit_address(docker)
        self.edit_players()
        label = tr("Порт HTTPS", "HTTPS port") if self.vps_host else tr("Порт HTTP", "HTTP port")
        while True:
            port = number(label, self.port, 1024, 65535)
            if running and port == self.port:
                break
            try:
                check_port(self.address, port)
                break
            except InstallError as error:
                print(error, tr("Выберите свободный порт.", "Choose an available port."))
        self.port = port
        self.memory = number(
            tr("Максимум памяти для кэша, МиБ", "Maximum cache memory, MiB"), self.memory, 1, 32768,
        )
        options = media_options()
        self.media = choose(
            tr("Как передавать видео?", "How should CrabServer stream video?"),
            options,
            self.media if self.media in dict(options) else "direct",
        )
        if docker and not self.vps_host and not self.proxy:
            say(
                "В Docker для управления WAF и другими функциями администратора нужен пароль.",
                "In Docker, WAF settings and other admin features require a password.",
            )
        self.auth, self.accounts = ask_accounts(
            self.auth, accounts, suggest_login=docker or self.address != LOCAL,
            required=bool(self.vps_host) or self.proxy,
        )
        if self.accounts:
            self.original_accounts = accounts
        self.autostart = confirm(tr("Запускать при загрузке системы?", "Start at boot?"), self.autostart)

    def describe(self):
        address = tr("домашняя сеть", "local network") if self.address == "auto" else self.address
        say(
            "Доступ: {ip}, порт {port}, кэш до {memory} МиБ",
            "Access: {ip}, port {port}, cache up to {memory} MiB",
            ip=address, port=self.port, memory=self.memory,
        )
        media = tr("Прямой поток", "Direct streaming") if self.media == "direct" else MEDIA[self.media]
        say("Видео: {media}", "Video: {media}", media=media)
        if self.auth:
            say("Вход по паролю", "Password required")
        else:
            say("Вход без пароля", "No password required")
        if self.player_origins:
            say(
                "Сайты веб-плееров при запуске · {sites}",
                "Web player sites at startup · {sites}",
                sites=", ".join(self.player_origins),
            )
        say(
            "Веб-плееры · Настройки → WAF → Доступ. По умолчанию разрешены все сайты, кроме запрещённых WAF.",
            "Web players · Settings → WAF → Access. All sites are allowed by default except those blocked by WAF.",
        )
        if not self.auth:
            say(
                "Без пароля разрешённые сайты смогут читать библиотеку и добавлять торренты.",
                "Without a password, allowed sites can read the library and add torrents.",
            )
        if self.http_players:
            say(
                "HTTP для плееров без шифрования · {network}",
                "Unencrypted HTTP for players · {network}",
                network=self.http_players,
            )
        if self.autostart:
            say("Автозапуск включён", "Start at boot enabled")
        else:
            say("Автозапуск выключен", "Start at boot disabled")
        if self.vps_host:
            say("Внешний адрес: {url}", "Public address: {url}", url=self.endpoint())
            if self.acme:
                say(
                    "Let's Encrypt · Certbot и таймер systemd на хосте. Нужен открытый TCP 80.",
                    "Let's Encrypt · Certbot and a systemd timer on the host. Public TCP 80 required.",
                )
            else:
                say("Локальный сертификат CrabServer", "CrabServer's local certificate")
        elif self.proxy:
            say(
                "Сертификат и HTTPS настраиваются на вашем обратном прокси.",
                "Configure HTTPS and the certificate on your reverse proxy.",
            )
            if self.domain:
                say("Домен: {url}", "Domain: {url}", url=self.endpoint())
            if self.trusted_proxy:
                say(
                    "Принимать X-Real-IP от {ip} для WAF и журнала.",
                    "Accept X-Real-IP from {ip} for the WAF and logs.",
                    ip=self.trusted_proxy,
                )
        elif self.address != LOCAL:
            say(
                "Используйте только доверенную сеть. HTTP не шифрует трафик.",
                "Use a trusted network only. HTTP traffic is unencrypted.",
            )
            if not self.auth:
                say(
                    "Устройства в сети получат доступ без пароля.",
                    "Devices on this network can connect without a password.",
                )


def create_backup(paths, destination):
    destination.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    require(
        not destination.parent.is_symlink() and not destination.parent.stat().st_mode & 0o022,
        "Проверьте каталог резервных копий.",
        "Check the backup directory permissions.",
    )
    with destination.open("xb") as stream:
        os.fchmod(stream.fileno(), 0o600)
        with tarfile.open(fileobj=stream, mode="w:gz", compresslevel=1) as archive:
            for path in paths:
                if path.exists():
                    archive.add(path, arcname=str(path.relative_to("/")))
    say(
        "Резервная копия сохранена в {path}. Ограничьте доступ к ней.",
        "Backup saved to {path}. Keep it private.",
        path=destination,
    )


def managed_files(service):
    return [
        service.unit,
        service.env,
        service.directory / "CrabServer",
        service.directory / "crabserver-gst",
    ]


def backup_service(service):
    timestamp = time.strftime("%Y%m%d-%H%M%S")
    name = f"{service.directory.name}-{timestamp}-{time.time_ns() % 10**9:09d}.tar.gz"
    create_backup([service.data, *managed_files(service)], Path("/var/backups/crabserver") / name)


def check_gstreamer(*args):
    result = command(*args, "--check", capture=True, check=False)
    require(
        result.returncode == 0,
        "Проверка GStreamer не пройдена. {reason}",
        "GStreamer check failed. {reason}",
        reason=result.stderr.strip(),
    )
    info = json.loads(result.stdout)
    require(
        isinstance(info, dict) and isinstance(info.get("version"), str),
        "Не удалось определить версию GStreamer.",
        "Could not determine the GStreamer version.",
    )
    say("Проверка пройдена · {version}", "Check passed · {version}", version=info["version"])


def certbot_supported(executable):
    if not executable or not Path(executable).is_file():
        return False
    result = command(executable, "--version", capture=True, check=False)
    version = re.search(r"certbot (\d+)\.(\d+)", result.stdout + result.stderr)
    return bool(
        result.returncode == 0 and version
        and (int(version[1]), int(version[2])) >= (5, 4)
    )


def certbot_program(root, *, install):
    private = root / "venv/bin/certbot"
    for candidate in (private, shutil.which("certbot")):
        if certbot_supported(candidate):
            return candidate
    require(
        install and shutil.which("apt-get") and sys.version_info >= (3, 10),
        "Установите Certbot 5.4 или новее на хосте. Для автоустановки нужны apt и Python 3.10+.",
        "Install Certbot 5.4 or newer on the host. Automatic setup needs apt and Python 3.10+.",
    )
    command("apt-get", "-q", "update")
    command(
        "apt-get", "-q", "install", "-y", "--no-install-recommends",
        "ca-certificates", "openssl", "python3-venv",
    )
    command(sys.executable, "-I", "-m", "venv", root / "venv")
    command(
        root / "venv/bin/python", "-I", "-m", "pip", "--isolated", "install",
        "--disable-pip-version-check", "--no-input", "certbot>=5.4,<6",
    )
    require(
        certbot_supported(private),
        "Проверьте установку Certbot.",
        "Check the Certbot installation.",
    )
    return private


def configure_task(task, trigger, enabled):
    if not enabled and not (trigger.exists() or task.unit.exists()):
        return
    for path in (task.unit, trigger):
        require(
            not path.is_symlink() and (
                not path.exists()
                or (path.is_file() and path.read_text(encoding="utf-8").startswith(task.marker + "\n"))
            ),
            "Найдена сторонняя служба {path}.",
            "Found a custom unit at {path}.",
            path=path,
        )
    was_enabled = trigger.exists() and command(
        "systemctl", "is-enabled", trigger.name, capture=True, check=False,
    ).returncode == 0
    with tempfile.TemporaryDirectory() as tmp:
        previous = remember([task.runner, task.unit, trigger], Path(tmp))
        try:
            if enabled:
                task.write_units()
                command("systemctl", "daemon-reload")
                command("systemctl", "enable", "--now", trigger.name)
                if was_enabled and trigger.suffix == ".socket":
                    # Apply a changed service account to the socket inode too.
                    command("systemctl", "restart", trigger.name)
                command("systemctl", "is-active", "--quiet", trigger.name)
            else:
                command("systemctl", "disable", "--now", trigger.name)
                for path in previous:
                    path.unlink(missing_ok=True)
                command("systemctl", "daemon-reload")
        except (Exception, KeyboardInterrupt):
            if trigger.exists():
                command("systemctl", "disable", "--now", trigger.name, check=False)
            restore_files(previous)
            command("systemctl", "daemon-reload")
            if was_enabled:
                command("systemctl", "enable", "--now", trigger.name)
            raise


class Renewal:
    """Keep the ACME account, executables and renewal units outside service-writable data."""

    marker = "# CrabServer installer: certificate renewal"

    def __init__(self, service):
        self.backend = "docker" if isinstance(service, Compose) else "systemd"
        self.name = f"crabserver-acme-{self.backend}"
        self.root = Path("/var/lib") / self.name
        self.runner = self.root / "renew.py"
        self.unit = SERVICE.parent / f"{self.name}.service"
        self.timer = SERVICE.parent / f"{self.name}.timer"
        self.pair = service.data / "crabserver-acme.pem"

    def check_root(self):
        require(
            not self.root.is_symlink() and self.root.is_dir()
            and self.root.stat().st_uid == 0 and not self.root.stat().st_mode & 0o077,
            "Каталог {path} должен принадлежать root с правами 0700.",
            "Directory {path} must belong to root with mode 0700.",
            path=self.root,
        )

    def obtain(self, settings, *, install):
        host = public_ip(settings.vps_host)
        require(
            Path("/run/systemd/system").is_dir(),
            "Автопродление сертификата для IP требует systemd на хосте.",
            "IP certificate renewal requires systemd on the host.",
        )
        if install:
            self.root.mkdir(mode=0o700, exist_ok=True)
        self.check_root()
        name = "ip-" + hashlib.sha256(host.encode("ascii")).hexdigest()[:16]
        config = self.root / "config"
        validation = ["--standalone"]
        if settings.webroot:
            validation = ["--webroot", "--webroot-path", valid_webroot(settings.webroot)]
        program = certbot_program(self.root, install=install)
        require(
            shutil.which("openssl"),
            "Для проверки цепочки сертификатов установите openssl.",
            "Install openssl to validate the certificate chain.",
        )
        # Reuse the same lineage and challenge settings. Certbot skips issuance
        # while the certificate is outside its renewal window.
        result = command(
            program, "certonly", "--quiet", "--non-interactive", "--agree-tos",
            "--register-unsafely-without-email", "--keep-until-expiring",
            "--config-dir", config, "--work-dir", self.root / "work",
            "--logs-dir", self.root / "logs", "--cert-name", name,
            "--preferred-profile", "shortlived", "--ip-address", host, *validation,
            check=False,
        )
        require(
            result.returncode == 0,
            "Certbot не выпустил сертификат. Проверьте публичный IP, порт TCP 80 и каталог сайта.",
            "Certbot could not issue the certificate. Check the public IP, TCP 80 and the webroot.",
        )
        live = config / "live" / name
        chain = live / "fullchain.pem"
        key = live / "privkey.pem"
        command(
            "openssl", "verify", "-purpose", "sslserver", "-verify_ip", host,
            "-untrusted", live / "chain.pem", live / "cert.pem",
        )
        ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER).load_cert_chain(chain, key)
        return chain.read_text(encoding="ascii") + key.read_text(encoding="ascii")

    def configure(self, enabled):
        if enabled or self.timer.exists() or self.unit.exists():
            self.check_root()
            configure_task(self, self.timer, enabled)

    def write_units(self):
        # Save a local copy. Unattended renewal must never download or run a
        # new installer, prompt for input, or restart a running media stream.
        atomic_write(self.runner, Path(__file__))
        unit = f"""{self.marker}
[Unit]
Description=Renew CrabServer IP certificate ({self.backend})
Wants=network-online.target
After=network-online.target

[Service]
Type=oneshot
ExecStart=/usr/bin/python3 -I {self.runner} --backend {self.backend} --renew-certificate
UMask=0077
NoNewPrivileges=true
TimeoutStartSec=10min
"""
        timer = f"""{self.marker}
[Unit]
Description=Check the CrabServer IP certificate ({self.backend})

[Timer]
OnCalendar=*-*-* 00,08,16:00:00
RandomizedDelaySec=45min
Persistent=true

[Install]
WantedBy=timers.target
"""
        atomic_write(self.unit, unit, 0o644)
        atomic_write(self.timer, timer, 0o644)


def renew_certificate(backend):
    require(
        backend in ("systemd", "docker"),
        "Для продления укажите --backend.",
        "Specify --backend to renew a certificate.",
    )
    service = Systemd() if backend == "systemd" else Compose()
    protected_paths(service)
    settings = Settings.load(read_env(service.env.read_text(encoding="utf-8")), False)
    if not settings.acme or not service.unit.exists():
        return
    settings.server_arguments(settings.port)
    renewal = Renewal(service)
    pair = renewal.obtain(settings, install=False)
    owner = service.data.stat()
    atomic_write(renewal.pair, pair, owner=(owner.st_uid, owner.st_gid))


def check_trusted_listener(settings):
    context = ssl.create_default_context()
    with socket.create_connection((LOCAL, settings.port), timeout=5) as conn:
        with context.wrap_socket(conn, server_hostname=settings.vps_host):
            pass


def ensure_vps_certificate(service, settings):
    # The container only sees its own addresses. Include the advertised DNS name
    # or NAT address as a subject alternative name on the first installation.
    path = service.data / "crabserver.pem"
    if not settings.vps_host or settings.acme or path.exists():
        return
    require(
        shutil.which("openssl"),
        "Для создания сертификата VPS установите openssl.",
        "Install openssl to generate the VPS certificate.",
    )
    names = ["DNS:localhost", "IP:127.0.0.1", "IP:::1", f"IP:{settings.address}"]
    if settings.vps_host != settings.address:
        try:
            ipaddress.ip_address(settings.vps_host)
            prefix = "IP"
        except ValueError:
            prefix = "DNS"
        names.append(f"{prefix}:{settings.vps_host}")

    with tempfile.TemporaryDirectory() as tmp:
        key = Path(tmp) / "key.pem"
        cert = Path(tmp) / "cert.pem"
        command(
            "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-sha256",
            "-days", "365", "-subj", "/CN=CrabServer",
            "-addext", "basicConstraints=critical,CA:FALSE",
            "-addext", "extendedKeyUsage=serverAuth",
            "-addext", "subjectAltName=" + ",".join(names),
            "-keyout", key, "-out", cert, capture=True,
        )
        pair = cert.read_text(encoding="ascii") + key.read_text(encoding="ascii")
        atomic_write(path, pair, owner=service.owner)


def check_listener(address, port, auth, tag, vps_host):
    headers = {}
    context = None
    if vps_host:
        # Only probe this machine's listeners without credentials. A new server
        # can use a self-signed leaf. Compare it to loopback in verify_server.
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.check_hostname = False
        context.verify_mode = ssl.CERT_NONE
        headers["Host"] = f"{url_host(vps_host)}:{port}"

    for _ in range(30):
        fingerprint = None
        if context:
            conn = http.client.HTTPSConnection(address, port, timeout=2, context=context)
        else:
            conn = http.client.HTTPConnection(address, port, timeout=2)
        try:
            if context:
                conn.connect()
                cert = conn.sock.getpeercert(binary_form=True)
                fingerprint = hashlib.sha256(cert).digest()
            conn.request("GET", "/echo", headers=headers)
            reply = conn.getresponse()
            # /echo can have a player-specific prefix. Its header always identifies the build.
            reported = reply.getheader("X-CrabServer-Version", "")
            product, _, version = reported.partition(" ")
            if reply.status == 200 and product == "CrabServer" and VERSION.fullmatch(version):
                if tag:
                    require(
                        version == tag.removeprefix("v"),
                        "Ожидался выпуск {tag}, но запущен {reported}.",
                        "Expected {tag}, but {reported} is running.",
                        tag=tag, reported=reported,
                    )
                conn.close()
                conn.request("GET", "/version", headers=headers)
                status = conn.getresponse().status
                require(
                    status == (401 if auth else 200),
                    "Проверьте параметры авторизации.",
                    "Check the authentication settings.",
                )
                return reported, fingerprint
        except (OSError, http.client.HTTPException):
            pass
        finally:
            conn.close()
        time.sleep(0.5)
    endpoint = f"{url_host(address)}:{port}"
    raise InstallError(tr(
        "Нет ответа от CrabServer на {endpoint}.",
        "No response from CrabServer on {endpoint}.",
        endpoint=endpoint,
    ))


def verify_server(port, auth, tag=None, *, address=LOCAL, vps_host=""):
    reported, fingerprint = check_listener(LOCAL, port, auth, tag, vps_host)
    if address not in (LOCAL, "auto"):
        listener = check_listener(address, port, auth, tag, vps_host)
        require(
            listener == (reported, fingerprint),
            "На сетевом адресе отвечает другой сервер или сертификат.",
            "The network listener returned a different server version or certificate.",
        )
    if fingerprint:
        say(
            "Отпечаток сертификата SHA-256: {fingerprint}",
            "Certificate SHA-256 fingerprint: {fingerprint}",
            fingerprint=fingerprint.hex(":").upper(),
        )
    return reported


def verify_player_port(settings):
    # Never send credentials. A single allowed client may exclude loopback.
    allowed = settings.http_players in (ALL_IPV4, LOCAL)
    headers = {"Host": f"{url_host(settings.vps_host)}:{settings.port}"}
    for path in ("/version", "/security"):
        conn = http.client.HTTPConnection(LOCAL, settings.port, timeout=3)
        try:
            conn.request("GET", path, headers=headers)
            status = conn.getresponse().status
        finally:
            conn.close()
        expected = 401 if path == "/version" and allowed else 403
        require(
            status == expected,
            "Проверка ограничений HTTP для плеера не пройдена.",
            "The HTTP player access check failed.",
        )


def service_account(name, *, create=False):
    """Resolve a real, non-privileged Linux identity before writing a unit."""
    require(
        ACCOUNT.fullmatch(name) and name not in ("root", "nobody"),
        "Укажите отдельного пользователя Linux. Допустимы a–z, цифры, дефис и подчёркивание.",
        "Specify a dedicated Linux user. Use a–z, digits, hyphens and underscores.",
    )
    try:
        user = pwd.getpwnam(name)
    except KeyError:
        if not create:
            return None
        command(
            "useradd", "--system", "--user-group", "--no-create-home",
            "--home-dir", Systemd.data, "--shell", "/usr/sbin/nologin", name,
        )
        user = pwd.getpwnam(name)

    group = grp.getgrgid(user.pw_gid).gr_name
    require(
        user.pw_uid not in (0, 65534)
        and user.pw_gid != 0
        and 0 not in os.getgrouplist(name, user.pw_gid)
        and ACCOUNT.fullmatch(group),
        "Выберите пользователя без прав root с отдельной основной группой.",
        "Choose a non-root user with a non-root primary group.",
    )
    return user


def systemd_unit(user, settings=None):
    group = grp.getgrgid(user.pw_gid).gr_name
    unit = UNIT.replace("User=crabserver", f"User={user.pw_name}").replace(
        "Group=crabserver", f"Group={group}",
    )
    arguments = settings.server_arguments(settings.port) if settings else []
    if arguments:
        start = "ExecStart=/opt/crabserver/CrabServer --path /var/lib/crabserver"
        unit = unit.replace(start, f"{start} {' '.join(arguments)}")
    return unit


class Systemd:
    title = "systemd"
    directory = Path("/opt/crabserver")
    data = Path("/var/lib/crabserver")
    env = Path("/etc/default/crabserver")
    unit = SERVICE
    username = "crabserver"

    def check(self):
        require(
            Path("/run/systemd/system").is_dir(),
            "На этой машине не запущен systemd.",
            "systemd is not running on this machine.",
        )
        require(
            shutil.which("apt-get") and shutil.which("dpkg-query"),
            "Для systemd нужны Debian или Ubuntu.",
            "The systemd installer requires Debian or Ubuntu.",
        )
        if self.unit.exists():
            text = self.unit.read_text(encoding="utf-8")
            match = re.search(r"^User=(.+)$", text, re.MULTILINE)
            user = service_account(match[1]) if match else None
            settings = None
            if self.env.exists():
                settings = Settings.load(read_env(self.env.read_text(encoding="utf-8")), self.enabled())
            overrides = command(
                "systemctl", "show", "crabserver.service", "-p", "DropInPaths", "--value", capture=True,
            )
            require(
                user
                and text.strip() == systemd_unit(user, settings).strip()
                and not overrides.stdout.strip(),
                "Обнаружена нестандартная служба или переопределение systemd. Проверьте конфигурацию.",
                "Found a custom systemd unit or override. Check the configuration before proceeding.",
            )
            self.username = user.pw_name
        elif self.control("cat", check=False, capture=True).returncode == 0:
            raise InstallError(tr(
                "Обнаружена другая служба crabserver. Проверьте её конфигурацию.",
                "Another crabserver service exists. Check its configuration.",
            ))
        elif self.data.is_dir() and self.env.is_file():
            # Reinstall after an uninstall that retained data and the environment.
            self.username = pwd.getpwuid(self.data.stat().st_uid).pw_name
            service_account(self.username)

    def control(self, action, **kwargs):
        return command("systemctl", action, "crabserver.service", **kwargs)

    def enabled(self):
        return self.control("is-enabled", capture=True, check=False).returncode == 0

    def running(self):
        return self.control("is-active", capture=True, check=False).returncode == 0

    def prepare(self, binaries, settings):
        self.user = service_account(self.username, create=True)
        require(
            self.username != "crabserver" or self.user.pw_dir == str(self.data),
            "Проверьте домашний каталог пользователя crabserver.",
            "Check the home directory of the crabserver account.",
        )
        self.owner = (self.user.pw_uid, self.user.pw_gid)

        missing = []
        for package in PACKAGES[settings.media]:
            result = command("dpkg-query", "-W", "-f=${Status}", package, capture=True, check=False)
            if result.stdout != "install ok installed":
                missing.append(package)
        if missing:
            command("apt-get", "-q", "update")
            command("apt-get", "-q", "install", "-y", "--no-install-recommends", *missing)
        probe = command(
            "runuser", "-u", self.username, "--", "ffprobe", "-version",
            capture=True, check=False,
        )
        require(
            probe.returncode == 0,
            "Не удалось запустить ffprobe от имени {user}. Проверьте пакет ffmpeg.",
            "Could not run ffprobe as {user}. Check the ffmpeg package.",
            user=self.username,
        )
        if settings.media == "ffmpeg":
            codecs = command("ffmpeg", "-hide_banner", "-encoders", capture=True).stdout
            require(
                " libx264 " in codecs and " aac " in codecs,
                "Нужен FFmpeg с libx264 и AAC.",
                "FFmpeg with libx264 and AAC is required.",
            )

    def configure(self, binaries, settings):
        unit = systemd_unit(self.user, settings)
        if not self.unit.exists() or self.unit.read_text(encoding="utf-8") != unit:
            atomic_write(self.unit, unit, 0o644)
        if settings.media == "gst":
            check_gstreamer("runuser", "-u", self.username, "--", self.directory / "crabserver-gst")
        command("systemctl", "daemon-reload")
        if self.enabled() != settings.autostart:
            self.control("enable" if settings.autostart else "disable")

    def start(self):
        self.control("start")

    def stop(self):
        self.control("stop")

    def remove(self):
        if self.enabled():
            self.control("disable")
        self.unit.unlink()
        command("systemctl", "daemon-reload")

    def undo_start(self, existing):
        self.control("stop", check=False)
        if not existing:
            self.control("disable", check=False)

    def restore(self, enabled):
        command("systemctl", "daemon-reload")
        if self.unit.exists() and self.enabled() != enabled:
            self.control("enable" if enabled else "disable")


def dockerfile(media):
    packages = " ".join(["ca-certificates", *PACKAGES[media]])
    files = "CrabServer crabserver-gst" if media == "gst" else "CrabServer"
    return f"""FROM debian:bookworm-slim
RUN apt-get update \\
    && apt-get install -y --no-install-recommends {packages} \\
    && rm -rf /var/lib/apt/lists/*
COPY {files} /usr/local/bin/
ENV CRAB_PATH=/data CRAB_IP=0.0.0.0 CRAB_PORT=8090 XDG_CACHE_HOME=/tmp/crabserver-cache
USER 10001:10001
RUN ffprobe -version > /dev/null
ENTRYPOINT ["/usr/local/bin/CrabServer"]
"""


def compose_yaml(settings, image, *, updates=False):
    ports = [LOCAL]
    if settings.address != LOCAL:
        ports.append(url_host(str(ipaddress.ip_address(settings.address))))
    mappings = "\n".join(f'      - "{ip}:{settings.port}:8090"' for ip in ports)
    args = settings.server_arguments(8090, docker=True)
    command_line = f"\n    command: {json.dumps(args)}" if args else ""
    proxy = ""
    if settings.proxy and settings.trusted_proxy:
        proxy = f'\n      CRAB_TRUSTED_PROXY: "{proxy_ip(settings.trusted_proxy)}"'
    origins = ""
    if settings.player_origins:
        value = ",".join(settings.player_origins).replace("$", "$$")
        origins = f'\n      CRAB_PLAYER_ORIGIN: {json.dumps(value)}'
    # Keep the default manifest byte-compatible with existing installations.
    readers = ""
    if settings.max_readers != 16:
        readers = f'\n      CRAB_MAX_READERS: "{settings.max_readers}"'
    channel = ""
    if updates:
        # Mount the directory so the container sees a recreated socket after boot.
        directory = "/run/crabserver-update-docker"
        channel = f"\n      - {directory}:{directory}:ro"
    return f"""# CrabServer installer
services:
  crabserver:
    image: {image}{command_line}
    restart: "{'unless-stopped' if settings.autostart else 'no'}"
    ports:
{mappings}
    environment:
      CRAB_LAN: "{str(not settings.vps_host and not settings.proxy).lower()}"
      CRAB_MEMORY_MIB: "{settings.memory}"{readers}
      CRAB_HTTPAUTH: "{str(settings.auth).lower()}"{proxy}{origins}
      CRAB_GST: "{str(settings.media == 'gst').lower()}"
      CRAB_HLS: "{str(settings.media == 'ffmpeg').lower()}"
    volumes:
      - /var/lib/crabserver-docker:/data{channel}
    stop_grace_period: 15s
"""


class Compose:
    title = "Docker Compose"
    directory = Path("/opt/crabserver-docker")
    data = Path("/var/lib/crabserver-docker")
    env = directory / "server.env"
    unit = directory / "compose.yaml"
    owner = (10001, 10001)

    def check(self):
        require(
            shutil.which("docker"),
            "Сначала установите Docker Engine с Docker Compose.",
            "Install Docker Engine and Docker Compose first.",
        )
        command("docker", "compose", "version", capture=True)
        command("docker", "info", capture=True)
        if self.unit.exists():
            text = self.unit.read_text(encoding="utf-8")
            require(
                self.env.is_file(),
                "Восстановите {path} из резервной копии.",
                "Restore {path} from a backup.",
                path=self.env,
            )
            image = re.search(r"^    image: (crabserver-local:[0-9a-f]{16})$", text, re.MULTILINE)
            settings = Settings.load(read_env(self.env.read_text(encoding="utf-8")), self.enabled())
            require(
                image and text in (
                    compose_yaml(settings, image[1]),
                    compose_yaml(settings, image[1], updates=True),
                ),
                "Проект Compose создан или изменён вручную. Проверьте конфигурацию.",
                "The Compose project was created or modified manually. Check the configuration.",
            )

    def compose(self, *args, **kwargs):
        return command("docker", "compose", "-f", self.unit, *args, **kwargs)

    def enabled(self):
        return 'restart: "unless-stopped"' in self.unit.read_text(encoding="utf-8")

    def running(self):
        result = self.compose("ps", "--status", "running", "-q", "crabserver", capture=True)
        return bool(result.stdout.strip())

    def prepare(self, binaries, settings):
        with tempfile.TemporaryDirectory() as tmp:
            context = Path(tmp)
            recipe = dockerfile(settings.media)
            (context / "Dockerfile").write_text(recipe, encoding="utf-8")
            digest = hashlib.sha256(recipe.encode("utf-8"))
            names = ["CrabServer"]
            if settings.media == "gst":
                names.append("crabserver-gst")
            for name in names:
                shutil.copyfile(binaries / name, context / name)
                (context / name).chmod(0o755)
                with (context / name).open("rb") as source:
                    for block in iter(lambda: source.read(1024 * 1024), b""):
                        digest.update(block)
            self.image = "crabserver-local:" + digest.hexdigest()[:16]
            image = command("docker", "image", "inspect", self.image, check=False, capture=True)
            if image.returncode != 0:
                command("docker", "build", "--tag", self.image, context)
        if settings.media == "gst":
            check_gstreamer(
                "docker", "run", "--rm", "--network=none",
                "--entrypoint", "/usr/local/bin/crabserver-gst", self.image,
            )

    def configure(self, binaries, settings):
        atomic_write(self.unit, compose_yaml(settings, self.image, updates=panel_updates_supported()))
        self.compose("config", "--quiet")

    def start(self):
        self.compose("up", "-d", "--no-build")

    def stop(self):
        self.compose("stop", "crabserver")

    def remove(self):
        self.compose("down")
        self.unit.unlink()

    def undo_start(self, existing):
        if existing:
            self.compose("stop", "crabserver", check=False)
        else:
            self.compose("down", check=False)

    def restore(self, enabled):
        # The previous image and restart policy are recorded in compose.yaml.
        pass


def panel_updates_supported():
    return Path("/run/systemd/system").is_dir()


class PanelUpdates:
    """Only the host installer can change the root-owned program or Docker image."""

    marker = "# CrabServer installer: panel updates"

    def __init__(self, service):
        docker = isinstance(service, Compose)
        self.backend = "docker" if docker else "systemd"
        self.name = f"crabserver-update-{self.backend}"
        self.runner = service.directory / "panel-update.py"
        self.unit = SERVICE.parent / f"{self.name}@.service"
        self.socket = SERVICE.parent / f"{self.name}.socket"
        self.directory = Path("/run") / self.name
        if docker:
            # The container UID need not have an account in the host's passwd database.
            uid, gid = service.owner
            self.owner = f"ExecStartPost=/usr/bin/chown {uid}:{gid} {self.directory}/control.sock"
        else:
            self.owner = f"SocketUser={service.username}"

    def configure(self, enabled):
        if enabled and not panel_updates_supported():
            return
        if enabled and not self.unit.exists():
            require(
                not self.runner.exists() and not self.runner.is_symlink(),
                "Файл {path} уже существует. Проверьте его перед установкой.",
                "The file {path} already exists. Review it before installation.",
                path=self.runner,
            )
        configure_task(self, self.socket, enabled)

    def write_units(self):
        atomic_write(self.runner, Path(__file__))
        unit = f"""{self.marker}
[Unit]
Description=Update CrabServer from the panel ({self.backend})
CollectMode=inactive-or-failed

[Service]
ExecStart=/usr/bin/python3 -I {self.runner} --backend {self.backend} --panel-update
StandardInput=socket
StandardOutput=journal
StandardError=journal
UMask=0077
NoNewPrivileges=true
PrivateTmp=true
"""
        channel = f"""{self.marker}
[Unit]
Description=CrabServer panel update socket ({self.backend})

[Socket]
ListenStream={self.directory}/control.sock
{self.owner}
SocketMode=0600
Accept=yes
MaxConnections=1
RemoveOnStop=yes

[Install]
WantedBy=sockets.target
"""
        atomic_write(self.unit, unit, 0o644)
        atomic_write(self.socket, channel, 0o644)


def protected_paths(service):
    files = managed_files(service)
    data_files = [service.data / "accs.db", service.data / "crabserver.pem", Renewal(service).pair]
    for path in [service.directory, service.data, *data_files, *files]:
        require(
            not path.is_symlink(),
            "Обнаружена символическая ссылка {path}.",
            "Found symbolic link {path}.",
            path=path,
        )
    for path in [service.directory, *files]:
        if not path.exists():
            continue
        info = path.stat()
        expected = stat.S_ISDIR if path == service.directory else stat.S_ISREG
        require(
            expected(info.st_mode) and info.st_uid == 0 and not info.st_mode & 0o022,
            "Проверьте тип и права на {path}.",
            "Check the file type and permissions of {path}.",
            path=path,
        )


def remember(files, tmp):
    previous = {}
    for path in files:
        if path.exists():
            info = path.lstat()
            require(
                stat.S_ISREG(info.st_mode),
                "Ожидался обычный файл {path}.",
                "Expected a regular file at {path}.",
                path=path,
            )
            source = tmp / str(len(previous))
            shutil.copyfile(path, source)
            previous[path] = (source, stat.S_IMODE(info.st_mode), (info.st_uid, info.st_gid))
        else:
            previous[path] = None
    return previous


def restore_files(previous):
    for path, state in previous.items():
        if state is None:
            path.unlink(missing_ok=True)
        else:
            atomic_write(path, *state)


def replace_program(service, binaries):
    binary = service.directory / "CrabServer"
    worker = service.directory / "crabserver-gst"
    atomic_write(binary, binaries / binary.name, 0o755)
    if (binaries / worker.name).exists():
        atomic_write(worker, binaries / worker.name, 0o755)
    else:
        worker.unlink(missing_ok=True)


def start_checked(service, settings, tag):
    service.start()
    reported = verify_server(
        settings.port, settings.auth, tag,
        address=settings.listener(), vps_host=settings.vps_host,
    )
    if settings.http_players:
        verify_player_port(settings)
    require(
        service.running(),
        "Процесс сервера завершился после запуска.",
        "The server process exited after startup.",
    )
    if settings.acme:
        check_trusted_listener(settings)
    return reported


def apply(service, settings, binaries, env, backup, existing, tag=None):
    accounts = service.data / "accs.db"
    binary = service.directory / "CrabServer"
    was_running = existing and service.running()
    was_enabled = existing and service.enabled()
    if not was_running:
        check_port(settings.address, settings.port)
    settings.server_arguments(settings.port, docker=isinstance(service, Compose))
    check_player_support(binaries / "CrabServer", settings)
    service.prepare(binaries, settings)
    renewal = Renewal(service)
    # Do not stop a working server if ACME validation or certificate checks fail.
    pair = renewal.obtain(settings, install=True) if settings.acme else None
    service.directory.mkdir(mode=0o755, parents=True, exist_ok=True)
    service.directory.chmod(0o755)
    if not service.data.exists():
        service.data.mkdir(mode=0o700, parents=True)
        os.chown(service.data, *service.owner)
    require(
        service.data.stat().st_uid == service.owner[0],
        "Проверьте владельца {path}.",
        "Check the owner of {path}.",
        path=service.data,
    )
    paths = managed_files(service)
    if pair:
        paths.append(renewal.pair)
    elif settings.vps_host and not (service.data / "crabserver.pem").exists():
        paths.append(service.data / "crabserver.pem")

    with tempfile.TemporaryDirectory() as tmp:
        previous = remember(paths, Path(tmp))
        try:
            if was_running:
                service.stop()
            # The server can update device keys or consume an OTP while the wizard
            # is open. Snapshot the latest file after shutdown, even on --update.
            credentials = Path(tmp) / "credentials"
            credentials.mkdir()
            previous.update(remember([accounts], credentials))
            if settings.original_accounts is not None:
                require(
                    read_accounts(accounts) == settings.original_accounts,
                    "Учётные записи изменились во время установки. Запустите мастер повторно.",
                    "Accounts changed during setup. Run the installer again.",
                )
            check_port(settings.address, settings.port)
            if backup:
                backup_service(service)
            if binaries != service.directory:
                replace_program(service, binaries)
            if env is not None:
                atomic_write(service.env, env)
            records = settings.accounts or read_accounts(accounts)
            if records and (settings.accounts or settings.auth or binaries != service.directory):
                prepared = prepare_accounts(binary, records)
                if settings.accounts or records != prepared:
                    text = json.dumps(prepared, ensure_ascii=False, indent=2) + "\n"
                    atomic_write(accounts, text, owner=service.owner)
            if pair:
                atomic_write(renewal.pair, pair, owner=service.owner)
            else:
                ensure_vps_certificate(service, settings)
            service.configure(binaries, settings)
            reported = start_checked(service, settings, tag)
            renewal.configure(settings.acme)
            PanelUpdates(service).configure(True)
            return reported
        except (Exception, KeyboardInterrupt):
            say(
                "Запуск не завершён. Возвращаю прежние файлы программы и параметры.",
                "Startup failed. Restoring the previous program files and settings.",
            )
            if service.unit.exists():
                service.undo_start(existing)
            restore_files(previous)
            service.restore(was_enabled)
            if was_running:
                service.start()
            raise


def installed_version(service):
    # Both backends keep a root-owned copy on the host. This works even when
    # the service is stopped, without a password, a container or a restart.
    result = subprocess.run(
        [service.directory / "CrabServer", "--version"],
        user=65534, group=65534, extra_groups=[], cwd="/", env={},
        stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=10,
    )
    product, _, version = result.stdout.strip().partition(" ")
    require(
        result.returncode == 0 and product == "CrabServer" and VERSION.fullmatch(version),
        "Не удалось узнать установленную версию CrabServer.",
        "Could not determine the installed CrabServer version.",
    )
    return version.removeprefix("v")


def panel_release(media, tag, digest):
    """Resolve the approved package independently of the unprivileged process."""
    version_number(tag)
    release = json.loads(fetch(f"{API}/tags/{tag}", 8 * 1024 * 1024))
    require(
        release["tag_name"] == tag and not release["draft"] and not release["prerelease"],
        "Нужен опубликованный стабильный выпуск.",
        "Expected a published stable release.",
    )
    assets = {asset["name"]: asset for asset in release["assets"] if asset["state"] == "uploaded"}
    name = asset_name()
    choices = [name]
    if media == "gst":
        choices.insert(0, name.replace(".tar.gz", "-gst.tar.gz"))
    for candidate in choices:
        archive = assets.get(candidate)
        sums = assets.get(candidate + ".sha256")
        if not archive or not sums:
            continue
        if (
            0 < archive["size"] <= 128 * 1024**2 and 0 < sums["size"] <= 1024
            and re.fullmatch("[a-f0-9]{64}", digest)
            and archive.get("digest") == "sha256:" + digest
            and re.fullmatch("sha256:[a-f0-9]{64}", sums.get("digest") or "")
        ):
            return candidate, {
                "digest": digest,
                "checksum": sums["digest"].removeprefix("sha256:"),
                "size": archive["size"],
            }
    raise InstallError(tr(
        "Состав выпуска изменился. Проверьте обновления заново.",
        "Release assets changed. Check for updates again.",
    ))


def panel_state(service, pid):
    protected_paths(service)
    service.check()
    if isinstance(service, Compose):
        container = service.compose("ps", "-q", "crabserver", capture=True).stdout.strip()
        running = command("docker", "inspect", "--format", "{{.State.Pid}}", container, capture=True)
    else:
        running = command("systemctl", "show", "crabserver.service", "-p", "MainPID", "--value", capture=True)
    require(
        pid > 0 and running.stdout.strip() == str(pid),
        "Запрос получен не от запущенной службы CrabServer.",
        "The request did not come from the running CrabServer service.",
    )
    env = service.env.read_text(encoding="utf-8") if service.env.exists() else ""
    settings = Settings.load(read_env(env), service.enabled())
    return installed_version(service), settings


def stage_panel_release(service, settings, binaries, tag, digest, progress):
    name, expected = panel_release(settings.media, tag, digest)
    download(binaries, tag, name, None, settings.media, expected=expected, progress=progress)
    binaries.chmod(0o711)
    binary = binaries / "CrabServer"
    probe = run_unprivileged(binary, "--version")
    require(
        probe.returncode == 0 and probe.stdout.strip() == f"CrabServer {tag.removeprefix('v')}".encode(),
        "Версия в архиве не совпадает с выпуском.",
        "The binary version does not match the release.",
    )
    check_player_support(binary, settings)
    if isinstance(service, Compose):
        service.prepare(binaries, settings)
    elif settings.media == "gst":
        check_gstreamer("runuser", "-u", service.username, "--", binaries / "crabserver-gst")


def switch_service(service, settings, binaries, current, tag):
    # Change only the program and, for Docker, the image reference. The panel
    # cannot reconfigure accounts, certificates, system packages or the unit.
    paths = [service.directory / "CrabServer", service.directory / "crabserver-gst"]
    if isinstance(service, Compose):
        paths.append(service.unit)
    restored = PanelUpdates(service).directory / "restored"
    with tempfile.TemporaryDirectory() as tmp:
        previous = remember(paths, Path(tmp))
        service.stop()
        try:
            replace_program(service, binaries)
            if isinstance(service, Compose):
                service.configure(binaries, settings)
            start_checked(service, settings, tag)
        except (Exception, KeyboardInterrupt):
            service.undo_start(True)
            restore_files(previous)
            # A failure to notify the panel must never prevent recovery.
            with suppress(OSError, InstallError):
                atomic_write(restored, current, 0o644)
            try:
                start_checked(service, settings, current)
            finally:
                with suppress(OSError):
                    restored.unlink(missing_ok=True)
            raise


def panel_update(backend, channel):
    require(
        backend in ("systemd", "docker"),
        "Укажите способ запуска сервера.",
        "Specify the service type.",
    )
    service = Systemd() if backend == "systemd" else Compose()
    peer = channel.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i"))
    pid, _, _ = struct.unpack("3i", peer)
    channel.settimeout(15)
    with channel.makefile("rb") as requests:
        request = requests.readline(128)
        match = re.fullmatch(rb"(v?[0-9.]{5,40}) ([a-f0-9]{64})\n", request)
        require(match, "Неверный запрос обновления.", "Invalid update request.")
        tag, digest = (field.decode("ascii") for field in match.groups())
        with install_lock():
            current, settings = panel_state(service, pid)
        require(
            version_number(tag) > version_number(current),
            "Разрешено только обновление на новую версию.",
            "Only upgrades to a newer version are allowed.",
        )

        def progress(received):
            channel.sendall(f"{received}\n".encode("ascii"))

        # Stage under the checked installation directory. /tmp may be noexec.
        with tempfile.TemporaryDirectory(dir=service.directory, prefix=".crabserver-update-") as tmp:
            binaries = Path(tmp)
            stage_panel_release(service, settings, binaries, tag, digest, progress)

            # Closing the connection cancels the update. No installer lock is held
            # while the user is watching a film or the image is being built.
            channel.sendall(b"ready\n")
            channel.settimeout(None)
            if requests.readline(9) != b"install\n":
                return
            with install_lock():
                require(
                    panel_state(service, pid) == (current, settings),
                    "Установка изменилась во время ожидания.",
                    "The installation changed while waiting.",
                )
                switch_service(service, settings, binaries, current, tag)


def check_updates(service, settings):
    current = installed_version(service)
    say("Установлен CrabServer {version}.", "Installed CrabServer {version}.", version=current)
    tag, _ = select_release(settings.media, None, None)
    if version_number(current) < version_number(tag):
        say(
            "Доступно обновление до {tag}. Для установки запустите мастер с --update.",
            "Update available to {tag}. Run the installer with --update to install it.",
            tag=tag,
        )
    elif version_number(current) > version_number(tag):
        say(
            "Установленная версия новее стабильного выпуска {tag}.",
            "The installed version is newer than the stable release {tag}.",
            tag=tag,
        )
    else:
        say("Обновлений нет.", "CrabServer is up to date.")


def confirm_change(question):
    if confirm(question):
        return True
    say("Отменено. Файлы и служба не изменены.", "Cancelled. Files and service are unchanged.")
    return False


def uninstall(service):
    print(f"\n{service.title} · {service.unit}")
    say(
        "Мастер остановит CrabServer и удалит службу и программы из {path}.",
        "This will stop CrabServer and remove its service and binaries from {path}.",
        path=service.directory,
    )
    say(
        "Библиотека и учётные записи останутся в {data}, параметры в {env}.",
        "The library and accounts will stay in {data}. Settings will stay in {env}.",
        data=service.data, env=service.env,
    )
    if isinstance(service, Compose):
        say("Образы Docker останутся на диске.", "Docker images will stay on disk.")
    else:
        say("Пользователь Linux и пакеты ОС сохранятся.", "The Linux user and OS packages will be kept.")
    backup = confirm(tr("Сделать резервную копию перед удалением?", "Back up before removal?"), True)
    if not confirm_change(tr("Удалить CrabServer?", "Uninstall CrabServer?")):
        return

    running = service.running()
    enabled = service.enabled()
    binaries = [service.directory / "CrabServer", service.directory / "crabserver-gst"]
    with tempfile.TemporaryDirectory() as tmp:
        previous = remember([service.unit, *binaries], Path(tmp))
        try:
            if running:
                service.stop()
            if backup:
                backup_service(service)
            service.remove()
            for binary in binaries:
                binary.unlink(missing_ok=True)
            Renewal(service).configure(False)
            PanelUpdates(service).configure(False)
        except (Exception, KeyboardInterrupt):
            say("Возвращаю прежнюю установку.", "Restoring the previous installation.")
            restore_files(previous)
            service.restore(enabled)
            if running:
                service.start()
            raise
    if service.directory.is_dir() and not any(service.directory.iterdir()):
        service.directory.rmdir()
    say("CrabServer удалён. Данные сохранены.", "CrabServer uninstalled. Data retained.")


def assign_state_directory(user):
    # Let systemd handle StateDirectory ownership even for a stopped service.
    # This applies the same policy as startup without opening any server ports.
    command(
        "systemd-run", "--wait", "--collect", "--quiet",
        f"--property=User={user.pw_name}",
        f"--property=Group={grp.getgrgid(user.pw_gid).gr_name}",
        "--property=StateDirectory=crabserver",
        "--property=StateDirectoryMode=0700",
        "/usr/bin/true",
    )


def change_service_user(service, settings, name):
    require(
        isinstance(service, Systemd),
        "Смена пользователя доступна только для systemd.",
        "Changing the service user requires systemd.",
    )
    say(
        "Служба работает от {user}. Логины панели не изменятся.",
        "The service runs as {user}. Dashboard accounts will stay the same.",
        user=service.username,
    )
    if name is None:
        name = input(tr("Новый пользователь Linux ", "New Linux user ")).strip()
    if name == service.username:
        say("Этот пользователь уже выбран.", "This user is already selected.")
        return
    target = service_account(name)
    if target is None:
        say(
            "Мастер создаст системного пользователя {user} без входа в оболочку.",
            "The installer will create the system account {user} with a nologin shell.",
            user=name,
        )
    say(
        "Пользователь {user} получит доступ к {path}, включая учётные данные в accs.db.",
        "The user {user} will own {path}, including credentials in accs.db.",
        user=name, path=service.data,
    )
    running = service.running()
    if running:
        say("Служба перезапустится. Просмотр прервётся.", "The service will restart and interrupt playback.")
    else:
        say("Служба останется остановленной.", "The service will remain stopped.")
    say("Перед сменой мастер создаст резервную копию.", "A backup will be created before the change.")
    if not confirm_change(tr("Сменить пользователя службы?", "Change the systemd service user?")):
        return

    old_user = pwd.getpwnam(service.username)
    with tempfile.TemporaryDirectory() as tmp:
        previous = remember([service.unit], Path(tmp))
        try:
            if running:
                service.stop()
            backup_service(service)
            new_user = service_account(name, create=True)
            atomic_write(service.unit, systemd_unit(new_user, settings), 0o644)
            command("systemctl", "daemon-reload")
            if running:
                service.start()
                verify_server(
                    settings.port, settings.auth,
                    address=settings.listener(), vps_host=settings.vps_host,
                )
            else:
                assign_state_directory(new_user)
            info = service.data.stat()
            require(
                (info.st_uid, info.st_gid) == (new_user.pw_uid, new_user.pw_gid)
                and service.running() == running,
                "Проверьте владельца данных и состояние службы.",
                "Check the data owner and service status.",
            )
            service.username = new_user.pw_name
            updates = PanelUpdates(service)
            if updates.socket.exists():
                updates.configure(True)
        except (Exception, KeyboardInterrupt):
            say("Возвращаю прежнего пользователя службы.", "Restoring the previous service user.")
            if running:
                service.control("stop", check=False)
            restore_files(previous)
            command("systemctl", "daemon-reload")
            if running:
                service.start()
            else:
                assign_state_directory(old_user)
            raise
    say("Пользователь службы systemd теперь {user}.", "The systemd service user is now {user}.", user=name)


def select_backend(backend, action):
    if action == "user":
        require(
            backend != "docker",
            "Смена пользователя доступна только для systemd.",
            "Changing the service user requires systemd.",
        )
        return Systemd()
    if not backend:
        installed = [kind for kind in (Systemd, Compose) if kind.unit.exists()]
        if action and len(installed) == 1:
            return installed[0]()
        if action == "check":
            require(
                installed,
                "CrabServer не установлен.",
                "CrabServer is not installed.",
            )
            raise InstallError(tr(
                "Укажите --backend systemd или --backend docker.",
                "Specify --backend systemd or --backend docker.",
            ))
        backend = choose(
            tr("Как запустить CrabServer?", "How should CrabServer run?"),
            [("systemd", tr("Служба systemd", "systemd service")), ("docker", "Docker Compose")],
            "docker" if installed == [Compose] else "systemd",
        )
    return Compose() if backend == "docker" else Systemd()


def choose_action(service, existing):
    if not existing:
        return choose(
            tr("Новая установка", "New installation"),
            [("install", tr("Установить CrabServer", "Install CrabServer")), ("exit", tr("Выйти", "Exit"))],
            "install",
        )

    options = [
        ("update", tr("Обновить сервер и сохранить настройки", "Update and keep settings and accounts")),
        ("settings", tr("Изменить параметры или пароль без обновления", "Change settings or password only")),
        ("both", tr("Обновить сервер и изменить параметры", "Update the server and change settings")),
        ("check", tr("Проверить обновления", "Check for updates")),
        ("downgrade", tr("Откатить до указанной версии", "Downgrade to a specific version")),
    ]
    if isinstance(service, Systemd):
        options.append(("user", tr("Сменить пользователя службы systemd", "Change the systemd service user")))
    options.extend([
        ("uninstall", tr("Удалить CrabServer, сохранить данные", "Uninstall CrabServer and keep data")),
        ("exit", tr("Выйти", "Exit")),
    ])
    return choose(
        tr("CrabServer установлен. Что сделать?", "CrabServer is installed. What would you like to do?"),
        options, "update",
    )


def plan_release(service, settings, action, existing, args):
    version = args.version
    current = None
    if existing and not args.local:
        current = installed_version(service)
    if action == "downgrade":
        require(
            not args.local,
            "Для отката запустите мастер без --local.",
            "Run without --local to downgrade from GitHub.",
        )
        if args.downgrade is not None:
            version = args.downgrade
        if version is None:
            say("Установлена версия {current}.", "Installed version {current}.", current=current)
            print(RELEASES)
            version = input(tr("Версия для отката (X.Y.Z) ", "Version to downgrade to (X.Y.Z) ")).strip()
        require(
            version_number(version) < version_number(current),
            "Для отката укажите версию ниже {current}.",
            "To downgrade, specify a version older than {current}.",
            current=current,
        )

    package = select_release(settings.media, version, args.local)
    if current is None:
        return package, False
    tag = package[0]
    older = version_number(tag) < version_number(current)
    if older and version is None:
        raise InstallError(tr(
            "Установленная версия новее {tag}. Для отката используйте --downgrade.",
            "The installed version is newer than {tag}. Use --downgrade to roll back.",
            tag=tag,
        ))
    if action == "update" and version is None and version_number(tag) == version_number(current):
        say(
            "Уже установлен CrabServer {version}. Перезапуск не нужен.",
            "CrabServer {version} is up to date. No restart needed.",
            version=current,
        )
        return None, False
    if older:
        say(
            "Откат с {current} до {tag}. Старая версия может не открыть новые данные.",
            "Downgrade from {current} to {tag}. The older version may not support newer data.",
            current=current, tag=tag,
        )
        say(
            "Перед заменой программы мастер сохранит копию в /var/backups/crabserver.",
            "The installer will back up the installation to /var/backups/crabserver before replacing it.",
        )
    return package, older


def show_result(reported, service, settings):
    say("\n{server} запущен.", "\n{server} is running.", server=reported)
    if settings.proxy:
        say(
            "Проксируйте HTTPS на http://127.0.0.1:{port} с сохранением заголовка Host. "
            "Порт {port} оставьте закрытым извне.",
            "Proxy HTTPS to http://127.0.0.1:{port} and preserve the Host header. "
            "Keep port {port} closed to the public.",
            port=settings.port,
        )
        if settings.domain:
            say(
                "После настройки DNS и прокси открывайте {url}. Проверен только локальный сервер.",
                "After setting up DNS and the proxy, open {url}. Only the local server was checked.",
                url=settings.endpoint(),
            )
        else:
            say(
                "Когда подключите домен, укажите его в мастере через --configure.",
                "Once your domain is ready, set it in the installer with --configure.",
            )
    elif settings.vps_host:
        say("Адрес для подключения: {url}", "Connection address: {url}", url=settings.endpoint())
        if settings.http_players:
            say(
                "Плееры по HTTP без шифрования · {url} · {network}. "
                "Для отключения запустите мастер с --https-only.",
                "Unencrypted player HTTP · {url} · {network}. "
                "Run the installer with --https-only to turn it off.",
                url=settings.endpoint().replace("https://", "http://", 1),
                network=settings.http_players,
            )
        say(
            "HTTPS и вход по паролю проверены на сервере. Проверьте доступ извне к порту TCP {port}.",
            "HTTPS and sign-in were checked on the server. Check external access to TCP port {port}.",
            port=settings.port,
        )
        if settings.vps_host != settings.address:
            say(
                "Проверьте, что DNS или проброс порта ведёт на {address}.",
                "Check that DNS or port forwarding points to {address}.",
                address=settings.address,
            )
        if settings.acme:
            say(
                "Доверие к сертификату проверено. Для автопродления оставьте TCP 80 открытым. "
                "Проверка таймера: systemctl status {timer}",
                "Certificate trust verified. Keep TCP 80 open for renewal. "
                "Check the timer with systemctl status {timer}",
                timer=Renewal(service).timer.name,
            )
        else:
            say(
                "До ввода пароля сверьте отпечаток. Для плееров используйте доверенный сертификат.",
                "Check the certificate fingerprint before signing in. Use a trusted certificate for players.",
            )
    elif settings.listener() != LOCAL:
        say(
            "Адрес для панели и плееров в домашней сети: {url}",
            "Dashboard and players on the local network: {url}",
            url=settings.endpoint(),
        )
    else:
        say(
            "Только на самом сервере: {url}. Внешний доступ выключен.",
            "On this server only: {url}. External access is off.",
            url=settings.endpoint(),
        )
        say(
            "Для подключения по IP выберите домашнюю сеть или VPS в настройках мастера.",
            "For access by IP, choose a local network or VPS in the installer settings.",
        )
    say("Управление: {path}", "Service file: {path}", path=service.unit)


def wizard(args):
    action = args.action
    if args.downgrade is not None:
        action = "downgrade"
    elif args.service_user is not None:
        action = "user"
    service = select_backend(args.backend, action)
    docker = isinstance(service, Compose)
    protected_paths(service)
    service.check()
    existing = service.unit.exists()
    require(
        existing or not action,
        "Установка {backend} не найдена. Запустите мастер без действия.",
        "No {backend} installation found. Run the installer without an action.",
        backend=service.title,
    )
    binary = service.directory / "CrabServer"
    if not existing:
        require(
            not binary.exists() and not (service.directory / "crabserver-gst").exists(),
            "Нашёл ручную установку. Сначала проверьте её каталог.",
            "Found a manual installation. Check its directory first.",
        )
    if not action:
        action = choose_action(service, existing)
    if action == "exit":
        return
    if action == "uninstall":
        return uninstall(service)
    require(
        not existing or binary.is_file(),
        "Проверьте программу {path}.",
        "Check the executable at {path}.",
        path=binary,
    )
    text = service.env.read_text(encoding="utf-8") if service.env.exists() else ""
    env = read_env(text)
    settings = Settings.load(env, service.enabled() if existing else True)
    if action == "check":
        return check_updates(service, settings)
    if action == "user":
        return change_service_user(service, settings, args.service_user)

    accounts = read_accounts(service.data / "accs.db")
    new_env = None
    if action == "https-only":
        require(
            settings.vps_host,
            "Команда --https-only доступна при прямом подключении к VPS.",
            "--https-only is available for direct VPS connections.",
        )
        if not settings.http_players:
            say("Уже работает только HTTPS.", "HTTPS only is already enabled.")
            return
        settings.http_players = ""
        new_env = update_env(text, {"CRAB_INSTALLER_HTTP_PLAYERS": None})
        action = "settings"
        say(
            "Отключаю HTTP для плееров. Адрес HTTPS и аккаунты сохранятся.",
            "Turning off player HTTP. The HTTPS address and accounts will stay the same.",
        )
    elif action not in ("update", "downgrade"):
        settings.edit(accounts, docker, existing and service.running())
        require(
            settings.media == "gst" or not env.get("CRAB_GST_WORKER"),
            "Сначала уберите пользовательский CRAB_GST_WORKER из {path}.",
            "Remove the custom CRAB_GST_WORKER from {path} first.",
            path=service.env,
        )
        new_env = update_env(text, settings.environment())
    require(
        not settings.auth or settings.accounts or accounts,
        "Для авторизации нужен accs.db.",
        "Authentication requires accs.db.",
    )
    if action == "settings" and settings.media == "gst":
        require(
            (service.directory / "crabserver-gst").is_file(),
            "Для установки модуля выберите «Обновить сервер и изменить параметры».",
            "To install the worker, choose “Update the server and change settings”.",
        )
    backup = False
    package = None
    source = tr("установленная версия", "installed version")
    if action != "settings":
        package, backup = plan_release(service, settings, action, existing, args)
        if not package:
            return
        source = f"{args.local.resolve() if args.local else package[0]} · {package[1]}"
    legacy = any(isinstance(record, str) for record in accounts.values())
    if legacy and package and (package[0] is None or version_number(package[0]) >= (0, 3, 0)):
        say(
            "Перед переходом на хеши мастер сохранит закрытую копию в /var/backups/crabserver. "
            "Она содержит старые пароли. Храните её в защищённом месте.",
            "Before migrating to hashes, a private backup will be saved in /var/backups/crabserver. "
            "It contains the old passwords. Store it securely.",
        )
        backup = True
    if not backup and (existing or service.data.exists()):
        backup = confirm(tr(
            "Сделать закрытую резервную копию программы и данных?",
            "Create a private backup of the program and data?",
        ), True)

    print(f"\n{service.title} · {source} · {service.directory}")
    settings.describe()
    if panel_updates_supported():
        say(
            "Мастер настроит службу обновления из веб-панели. Для установки нужно подтверждение администратора.",
            "The installer will set up dashboard updates. Installation requires administrator confirmation.",
        )
    if not docker:
        say("Пользователь службы: {user}", "Service user: {user}", user=service.username)
    say(
        "Данные и настройки входа хранятся в {path}.",
        "Data and accounts are stored in {path}.",
        path=service.data,
    )
    if settings.accounts:
        say(
            "Учётные данные сохранятся в accs.db с правами 0600. Начиная с 0.3.0 используются хеши Argon2id.",
            "Credentials go to accs.db with mode 0600. Version 0.3.0 and later use Argon2id hashes.",
        )
    if PACKAGES[settings.media]:
        target = tr("в образе", "in the image") if docker else tr("через apt", "via apt")
        say(
            "Зависимости {target}: {packages}",
            "Dependencies {target}: {packages}",
            target=target, packages=", ".join(PACKAGES[settings.media]),
        )
    if existing:
        say(
            "При применении сервер будет перезапущен, текущий просмотр прервётся.",
            "Applying changes will restart the server and interrupt playback.",
        )
    prompt = tr("Применить изменения и запустить сервер?", "Apply changes and start the server?")
    if not confirm_change(prompt):
        return

    with tempfile.TemporaryDirectory() as tmp:
        binaries = service.directory
        if package:
            binaries = Path(tmp)
            download(binaries, *package, args.local, settings.media)
            if settings.http_players or settings.player_origins:
                # Only public release files are here. Allow the unprivileged
                # capability probe to execute the staged binary before shutdown.
                binaries.chmod(0o711)
        tag = package[0] if package else None
        try:
            reported = apply(service, settings, binaries, new_env, backup, existing, tag)
        except HttpsOnlyBuild as error:
            # The capability check runs before any changes to the service or
            # its accounts. An update that promises to keep settings must stop.
            if new_env is None:
                raise
            print(error)
            prompt = tr(
                "Продолжить только по HTTPS на {url}, сохранив остальные выбранные параметры?",
                "Continue with HTTPS only at {url} and keep your other choices?",
                url=settings.endpoint(),
            )
            if not confirm_change(prompt):
                return
            settings.http_players = ""
            new_env = update_env(new_env, {"CRAB_INSTALLER_HTTP_PLAYERS": None})
            reported = apply(service, settings, binaries, new_env, backup, existing, tag)
    show_result(reported, service, settings)


def parse_args(argv=None):
    global LANGUAGE
    language = argparse.ArgumentParser(add_help=False, allow_abbrev=False)
    lang_option = language.add_argument("--lang", choices=["ru", "en"])
    LANGUAGE = language.parse_known_args(argv)[0].lang or "ru"
    lang_option.help = tr("Язык мастера", "Installer language")
    parser = argparse.ArgumentParser(
        parents=[language],
        description=tr("Установка и обслуживание CrabServer на Linux.", __doc__),
        allow_abbrev=False,
    )
    parser.add_argument("--backend", choices=["systemd", "docker"], help=tr("Способ запуска", "Service type"))
    options = parser.add_mutually_exclusive_group()
    options.add_argument(
        "--renew-certificate", dest="action", action="store_const", const="renew",
        help=argparse.SUPPRESS,
    )
    options.add_argument(
        "--panel-update", dest="action", action="store_const", const="panel",
        help=argparse.SUPPRESS,
    )
    options.add_argument(
        "--check-updates", "--check", dest="action", action="store_const", const="check",
        help=tr("Проверить обновления без установки", "Check for updates without installing"),
    )
    options.add_argument(
        "--update", dest="action", action="store_const", const="update",
        help=tr("Обновить сервер с сохранением настроек", "Update the server and keep settings"),
    )
    options.add_argument(
        "--configure", dest="action", action="store_const", const="settings",
        help=tr("Изменить адрес, параметры или пароль", "Change the address, settings or password"),
    )
    options.add_argument(
        "--https-only", dest="action", action="store_const", const="https-only",
        help=tr("Отключить HTTP для плееров на VPS", "Disable player HTTP on a VPS"),
    )
    options.add_argument(
        "--downgrade", metavar="X.Y.Z",
        help=tr("Откатить до указанной версии", "Downgrade to a specific version"),
    )
    options.add_argument(
        "--uninstall", "--remove", dest="action", action="store_const", const="uninstall",
        help=tr("Удалить сервер с сохранением данных", "Uninstall and keep data"),
    )
    options.add_argument(
        "--service-user", "--change-user", metavar="USER",
        help=tr("Сменить пользователя службы systemd", "Change the systemd service user"),
    )
    options.add_argument(
        "--version", metavar="X.Y.Z",
        help=tr("Конкретная версия из GitHub Releases", "Use a specific GitHub release"),
    )
    options.add_argument(
        "--local", type=Path, metavar="DIR",
        help=tr("Папка с архивом Linux и файлом .sha256", "Folder with the Linux archive and .sha256 file"),
    )
    return parser.parse_args(argv)


@contextmanager
def install_lock():
    with open("/run/crabserver-install.lock", "a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise InstallError(tr(
                "Уже запущен другой установщик.",
                "Another installer is already running.",
            )) from None
        yield


def main():
    global LANGUAGE
    args = parse_args()
    require(sys.platform == "linux", "Запустите установщик на Linux.", "Run the installer on Linux.")
    interactive = args.action not in ("check", "renew", "panel")
    if interactive:
        require(
            sys.stdin.isatty(),
            "Запустите мастер в интерактивном терминале.",
            "Run the installer in an interactive terminal.",
        )
        if not args.lang:
            LANGUAGE = choose_language()
    require(
        os.geteuid() == 0,
        "Используйте sudo или запустите установщик от root.",
        "Use sudo or run the installer as root.",
    )
    os.umask(0o077)
    os.environ["PATH"] = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    if args.action == "panel":
        with socket.socket(fileno=sys.stdin.fileno()) as channel:
            panel_update(args.backend, channel)
        return
    say("CrabServer · Установка и обслуживание", "CrabServer · Installation and maintenance")
    if interactive:
        say(
            "Enter оставляет предложенное значение. Для отмены нажмите Ctrl+C.",
            "Press Enter to accept the default or Ctrl+C to cancel.",
        )
    with install_lock():
        if args.action == "renew":
            renew_certificate(args.backend)
        else:
            wizard(args)


if __name__ == "__main__":
    try:
        main()
    except (KeyboardInterrupt, EOFError):
        sys.exit(tr("\nОперация прервана.", "\nOperation cancelled."))
    except getpass.GetPassWarning:
        sys.exit(tr("Терминал не поддерживает скрытый ввод пароля.", "This terminal cannot hide passwords."))
    except urllib.error.HTTPError as error:
        sys.exit(tr(
            "GitHub вернул HTTP {code}. Проверьте релиз или повторите позже. {url}",
            "GitHub returned HTTP {code}. Check the release or retry later. {url}",
            code=error.code, url=RELEASES,
        ))
    except subprocess.CalledProcessError as error:
        sys.exit(tr(
            "Не удалось выполнить {cmd}. Код завершения {code}.",
            "{cmd} failed with exit code {code}.",
            cmd=error.cmd[0], code=error.returncode,
        ))
    except (
        InstallError, OSError, KeyError, ValueError, tarfile.TarError,
        http.client.HTTPException, subprocess.TimeoutExpired,
    ) as error:
        sys.exit(tr("Операция не завершена. {error}", "Operation failed. {error}", error=error))

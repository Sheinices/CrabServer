#!/usr/bin/env python3
"""Interactive Linux installation and upgrade of CrabServer from GitHub Releases."""

import argparse
from dataclasses import dataclass, field
import fcntl
import getpass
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
import stat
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
VERSION = re.compile(r"v?(\d+\.\d+\.\d+)")
LOCAL = "127.0.0.1"
MEDIA = {"direct": "Прямой поток", "gst": "GStreamer", "ffmpeg": "FFmpeg"}
PACKAGES = {
    "direct": [],
    "gst": [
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


def require(condition, message):
    if not condition:
        raise InstallError(message)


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
        reply = input(f"Выберите номер [{initial}] ").strip()
        if not reply:
            return default
        if reply.isascii() and reply.isdigit() and 1 <= int(reply) <= len(options):
            return options[int(reply) - 1][0]
        print("Введите номер из списка.")


def confirm(question, default=False):
    hint = "Д/н" if default else "д/Н"
    while True:
        value = input(f"{question} [{hint}] ").strip().lower()
        if not value:
            return default
        if value in ("да", "д", "yes", "y"):
            return True
        if value in ("нет", "н", "no", "n"):
            return False
        print("Введите «да» или «нет».")


def number(label, default, low, high):
    while True:
        value = input(f"{label} [{default}] ").strip() or str(default)
        if value.isascii() and value.isdigit() and low <= int(value) <= high:
            return int(value)
        print(f"Допустимые значения от {low} до {high}.")


def private_addresses():
    networks = [
        ipaddress.ip_network(cidr)
        for cidr in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")
    ]
    if shutil.which("ip"):
        raw = command("ip", "-j", "-4", "addr", "show", "up", capture=True).stdout
        candidates = [
            address["local"]
            for interface in json.loads(raw)
            if not interface["ifname"].startswith(("docker", "veth", "br-", "virbr"))
            for address in interface.get("addr_info", [])
            if address["scope"] == "global"
        ]
    else:
        candidates = command("hostname", "-I", capture=True).stdout.split()
    result = []
    for value in candidates:
        address = ipaddress.ip_address(value)
        if any(address in network for network in networks) and value not in result:
            result.append(value)
    return result


def check_port(address, port):
    targets = [LOCAL]
    if address not in (LOCAL, "auto"):
        targets.append(address)
    for target in targets:
        with socket.socket() as listener:
            listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                listener.bind((target, port))
                listener.listen(1)
            except OSError as error:
                raise InstallError(f"Адрес {target}:{port} недоступен. {error.strerror}.") from error


def read_accounts(path):
    if not path.exists():
        return {}
    require(path.is_file() and not path.is_symlink(), "Проверьте файл accs.db.")
    accounts = json.loads(path.read_text(encoding="utf-8"))
    require(isinstance(accounts, dict), "В accs.db ожидается объект JSON.")
    for name, password in accounts.items():
        valid = name and name.isprintable() and ":" not in name
        require(valid and isinstance(password, str) and password, "Проверьте записи в accs.db.")
    return accounts


def ask_accounts(enabled, accounts, suggest_login=False):
    options = []
    if accounts:
        options.append(("keep", "Использовать сохранённые учётные записи"))
        options.append(("change", "Изменить логин или пароль"))
    options.append(("create", "Добавить пользователя" if accounts else "Создать логин и пароль"))
    options.append(("off", "Без пароля" + (" (файл сохранится)" if accounts else "")))
    if accounts and not enabled:
        print("При включении входа будут действовать все сохранённые учётные записи.")
    default = "create" if suggest_login and not accounts else "off"
    if enabled and accounts:
        default = "keep"
    action = choose("Вход в панель и плееры", options, default)
    if action in ("keep", "off"):
        return action == "keep", None

    current = None
    if action == "change":
        current = next(iter(accounts))
        if len(accounts) > 1:
            current = choose("Учётная запись", [(name, name) for name in accounts], current)
    while True:
        label = f"Логин [{current}] " if current else "Логин "
        name = input(label).strip() or current
        if not name or ":" in name or not name.isprintable():
            print("Введите непустой логин без двоеточия.")
        elif name != current and name in accounts:
            print("Такой логин уже есть.")
        else:
            break

    with warnings.catch_warnings():
        warnings.simplefilter("error", getpass.GetPassWarning)
        while True:
            password = getpass.getpass("Новый пароль (ввод скрыт) ")
            if not password:
                print("Введите непустой пароль.")
                continue
            if password == getpass.getpass("Повторите пароль "):
                break
            print("Пароли различаются. Попробуйте ещё раз.")
    updated = dict(accounts)
    if current:
        del updated[current]
    updated[name] = password
    return True, updated


def asset_name():
    machine = platform.machine().lower()
    arch = {"aarch64": "arm64", "arm64": "arm64", "x86_64": "amd64", "amd64": "amd64"}.get(machine)
    require(arch and sys.maxsize > 2**32, f"Нет 64-битной сборки для {machine}.")
    return f"CrabServer-linux-{arch}.tar.gz"


def open_url(url):
    request = urllib.request.Request(url, headers={"User-Agent": "CrabServer-installer"})
    response = urllib.request.urlopen(request, timeout=60)
    if not response.geturl().startswith("https://"):
        response.close()
        raise InstallError("Скачивание возможно только по HTTPS.")
    return response


def fetch(url, limit):
    with open_url(url) as response:
        content = response.read(limit + 1)
    require(0 < len(content) <= limit, "Неожиданный размер ответа GitHub.")
    return content


def select_release(media, version, local):
    name = asset_name()
    gst_name = name.replace(".tar.gz", "-gst.tar.gz")
    choices = [gst_name, name] if media == "gst" else [name, gst_name]
    if local:
        for candidate in choices:
            if (local / candidate).is_file() and (local / (candidate + ".sha256")).is_file():
                return None, candidate
        raise InstallError(f"В {local} нужен {name} или {gst_name} и его файл .sha256.")

    if version:
        match = VERSION.fullmatch(version)
        require(match, "Укажите версию в формате X.Y.Z.")
        releases = [json.loads(fetch(f"{API}/tags/v{match[1]}", 8 * 1024 * 1024))]
    else:
        releases = json.loads(fetch(API + "?per_page=20", 8 * 1024 * 1024))

    # Some releases only contain CrabPlay. Never mix files from different tags.
    for release in releases:
        if release["draft"] or release["prerelease"]:
            continue
        tag = release["tag_name"]
        assets = {item["name"] for item in release["assets"] if item["state"] == "uploaded"}
        for candidate in choices:
            if VERSION.fullmatch(tag) and {candidate, candidate + ".sha256"} <= assets:
                return tag, candidate
    raise InstallError(f"Не найдена стабильная сборка {name} с SHA-256. Проверьте {RELEASES}")


def download(directory, tag, name, local, media):
    url = f"{RELEASES}/download/{tag}/{name}"
    print(f"Проверяю {name} из {local or tag}…")
    if local:
        with (local / (name + ".sha256")).open("rb") as stream:
            raw = stream.read(1025)
        require(len(raw) <= 1024, "Слишком большой файл контрольной суммы.")
    else:
        raw = fetch(url + ".sha256", 1024)
    checksum = raw.decode("ascii").split()
    require(
        len(checksum) == 2 and checksum[1] == name and re.fullmatch("[a-f0-9]{64}", checksum[0]),
        "Неверный формат файла контрольной суммы.",
    )
    archive = directory / name
    digest = hashlib.sha256()
    source = (local / name).open("rb") if local else open_url(url)
    with source, archive.open("xb") as target:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            require(target.tell() + len(chunk) <= 128 * 1024**2, "Архив слишком большой.")
            digest.update(chunk)
            target.write(chunk)
    require(digest.hexdigest() == checksum[0], "SHA-256 не совпадает. Установка прервана.")
    with tarfile.open(archive, "r:gz") as bundle:
        for binary in ("CrabServer", "crabserver-gst"):
            matches = [item for item in bundle if item.name in (binary, "./" + binary)]
            if binary == "crabserver-gst" and not matches:
                require(media != "gst", "В архиве нет crabserver-gst. Выберите сборку с GStreamer.")
                continue
            require(
                len(matches) == 1 and matches[0].isfile() and 0 < matches[0].size <= 256 * 1024**2,
                f"В архиве отсутствует корректный {binary}.",
            )
            with bundle.extractfile(matches[0]) as source, (directory / binary).open("wb") as target:
                shutil.copyfileobj(source, target)
            (directory / binary).chmod(0o755)
    print("Контрольная сумма SHA-256 совпадает.")


def atomic_write(path, data, mode=0o600, owner=None):
    """Replace a whole file. A running server may still have the old binary open."""
    require(not path.is_symlink(), f"Отказ от замены символической ссылки {path}.")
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
    memory: int = 128
    media: str = "direct"
    auth: bool = False
    autostart: bool = True
    accounts: dict = field(default=None, repr=False)

    @classmethod
    def load(cls, env, autostart):
        addresses = env.get("CRAB_IP", "").split(",")
        private = [ip for ip in addresses if ip and ip != LOCAL]
        default = "auto" if boolean(env.get("CRAB_LAN", "false")) else LOCAL
        media = "direct"
        if boolean(env.get("CRAB_GST", "false")):
            media = "gst"
        elif boolean(env.get("CRAB_HLS", "false")):
            media = "ffmpeg"
        return cls(
            port=int(env.get("CRAB_PORT", 8090)),
            address=private[0] if private else default,
            memory=int(env.get("CRAB_MEMORY_MIB", 128)),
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
            "CRAB_LAN": str(self.address != LOCAL).lower(),
            "CRAB_MEMORY_MIB": self.memory,
            "CRAB_HTTPAUTH": str(self.auth).lower(),
            "CRAB_GST": str(self.media == "gst").lower(),
            "CRAB_HLS": str(self.media == "ffmpeg").lower(),
        }

    def edit(self, accounts, docker, running):
        options = [(LOCAL, "Только этот сервер и SSH-туннель")]
        options.extend((ip, f"Домашняя сеть через {ip}") for ip in private_addresses())
        if self.address == "auto" and not docker:
            options.append(("auto", "Автоматический выбор домашней сети"))
        default = self.address if self.address in dict(options) else LOCAL
        self.address = choose("Откуда подключаться к панели и плеерам?", options, default)
        while True:
            port = number("Порт HTTP", self.port, 1024, 65535)
            if running and port == self.port:
                break
            try:
                check_port(self.address, port)
                break
            except InstallError as error:
                print(error, "Выберите свободный порт.")
        self.port = port
        self.memory = number("Максимум памяти для кэша, МиБ", self.memory, 1, 32768)
        self.media = choose(
            "Как передавать видео?",
            [
                ("direct", "Прямой поток без перекодирования"),
                ("gst", "GStreamer для HLS, выбора звука и передачи 4K без перекодирования"),
                ("ffmpeg", "FFmpeg для HLS с перекодированием видео"),
            ],
            self.media,
        )
        if docker:
            print("В Docker для управления WAF и другими функциями администратора нужен пароль.")
        self.auth, self.accounts = ask_accounts(
            self.auth, accounts, suggest_login=docker or self.address != LOCAL,
        )
        self.autostart = confirm("Запускать при загрузке системы?", self.autostart)

    def describe(self):
        address = "домашняя сеть" if self.address == "auto" else self.address
        print(f"Доступ: {address}, порт {self.port}, кэш до {self.memory} МиБ")
        print(f"Видео: {MEDIA[self.media]}")
        print("Вход по паролю" if self.auth else "Вход без пароля")
        print("Автозапуск включён" if self.autostart else "Автозапуск выключен")
        if self.address != LOCAL:
            print("Используйте только доверенную сеть. HTTP не шифрует трафик.")
            if not self.auth:
                print("Устройства в сети получат доступ без пароля.")


def create_backup(paths, destination):
    destination.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    require(not destination.parent.is_symlink(), "Проверьте каталог резервных копий.")
    with destination.open("xb") as stream:
        os.fchmod(stream.fileno(), 0o600)
        with tarfile.open(fileobj=stream, mode="w:gz", compresslevel=1) as archive:
            for path in paths:
                if path.exists():
                    archive.add(path, arcname=str(path.relative_to("/")))
    print(f"Резервная копия сохранена в {destination}. Храните её в закрытом месте.")


def verify_server(port, auth, tag=None):
    for _ in range(30):
        conn = http.client.HTTPConnection(LOCAL, port, timeout=2)
        try:
            conn.request("GET", "/echo")
            reply = conn.getresponse()
            # /echo can have a player-specific prefix. Its header always identifies the build.
            reported = reply.getheader("X-CrabServer-Version", "")
            product, _, version = reported.partition(" ")
            if reply.status == 200 and product == "CrabServer" and VERSION.fullmatch(version):
                if tag:
                    require(
                        version == tag.removeprefix("v"),
                        f"Ожидался выпуск {tag}, но запущен {reported}.",
                    )
                conn.close()
                conn.request("GET", "/version")
                status = conn.getresponse().status
                require(status == (401 if auth else 200), "Проверьте параметры авторизации.")
                return reported
        except (OSError, http.client.HTTPException):
            pass
        finally:
            conn.close()
        time.sleep(0.5)
    raise InstallError(f"Нет ответа от CrabServer на порту {port}.")


class Systemd:
    title = "systemd"
    directory = Path("/opt/crabserver")
    data = Path("/var/lib/crabserver")
    env = Path("/etc/default/crabserver")
    unit = SERVICE

    def check(self):
        require(Path("/run/systemd/system").is_dir(), "На этой машине не запущен systemd.")
        require(
            shutil.which("apt-get") and shutil.which("dpkg-query"),
            "Для systemd нужны Debian или Ubuntu.",
        )
        if self.unit.exists():
            text = self.unit.read_text(encoding="utf-8")
            require(
                "User=crabserver" in text.splitlines()
                and "ExecStart=/opt/crabserver/CrabServer --path /var/lib/crabserver" in text.splitlines()
                and "/etc/default/crabserver" in text,
                "Обнаружена нестандартная служба. Используйте ручное обновление.",
            )
        elif self.control("cat", check=False, capture=True).returncode == 0:
            raise InstallError("Обнаружена другая служба crabserver. Проверьте её конфигурацию.")

    def control(self, action, **kwargs):
        return command("systemctl", action, "crabserver.service", **kwargs)

    def enabled(self):
        return self.control("is-enabled", capture=True, check=False).returncode == 0

    def running(self):
        return self.control("is-active", capture=True, check=False).returncode == 0

    def prepare(self, binaries, settings):
        try:
            user = pwd.getpwnam("crabserver")
        except KeyError:
            command(
                "useradd", "--system", "--user-group", "--home-dir", self.data,
                "--shell", "/usr/sbin/nologin", "crabserver",
            )
            user = pwd.getpwnam("crabserver")
        require(
            user.pw_uid != 0 and user.pw_dir == str(self.data),
            "Проверьте пользователя crabserver.",
        )
        self.owner = (user.pw_uid, user.pw_gid)

        missing = []
        for package in PACKAGES[settings.media]:
            result = command("dpkg-query", "-W", "-f=${Status}", package, capture=True, check=False)
            if result.stdout != "install ok installed":
                missing.append(package)
        if missing:
            command("apt-get", "-q", "update")
            command("apt-get", "-q", "install", "-y", "--no-install-recommends", *missing)
        if settings.media == "ffmpeg":
            codecs = command("ffmpeg", "-hide_banner", "-encoders", capture=True).stdout
            require(
                " libx264 " in codecs and " aac " in codecs and shutil.which("ffprobe"),
                "Нужны FFmpeg с libx264 и AAC, а также ffprobe.",
            )

    def configure(self, binaries, settings):
        if not self.unit.exists():
            atomic_write(self.unit, UNIT, 0o644)
        if settings.media == "gst":
            command("runuser", "-u", "crabserver", "--", self.directory / "crabserver-gst", "--check")
        command("systemctl", "daemon-reload")
        if self.enabled() != settings.autostart:
            self.control("enable" if settings.autostart else "disable")

    def start(self):
        self.control("start")

    def stop(self):
        self.control("stop")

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
ENTRYPOINT ["/usr/local/bin/CrabServer"]
"""


def compose_yaml(settings, image):
    ports = [LOCAL]
    if settings.address != LOCAL:
        ports.append(str(ipaddress.IPv4Address(settings.address)))
    mappings = "\n".join(f'      - "{ip}:{settings.port}:8090"' for ip in ports)
    return f"""# CrabServer installer
services:
  crabserver:
    image: {image}
    restart: "{'unless-stopped' if settings.autostart else 'no'}"
    ports:
{mappings}
    environment:
      CRAB_LAN: "true"
      CRAB_MEMORY_MIB: "{settings.memory}"
      CRAB_HTTPAUTH: "{str(settings.auth).lower()}"
      CRAB_GST: "{str(settings.media == 'gst').lower()}"
      CRAB_HLS: "{str(settings.media == 'ffmpeg').lower()}"
    volumes:
      - /var/lib/crabserver-docker:/data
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
        require(shutil.which("docker"), "Сначала установите Docker Engine с Docker Compose.")
        command("docker", "compose", "version")
        command("docker", "info", capture=True)
        if self.unit.exists():
            text = self.unit.read_text(encoding="utf-8")
            require(text.startswith("# CrabServer installer\n"), "Этот проект Compose создан вручную.")
            require(self.env.is_file(), f"Восстановите {self.env} из резервной копии.")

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
            command(
                "docker", "run", "--rm", "--network=none",
                "--entrypoint", "/usr/local/bin/crabserver-gst", self.image, "--check",
            )

    def configure(self, binaries, settings):
        atomic_write(self.unit, compose_yaml(settings, self.image))
        self.compose("config", "--quiet")

    def start(self):
        self.compose("up", "-d", "--no-build")

    def stop(self):
        self.compose("stop", "crabserver")

    def undo_start(self, existing):
        if existing:
            self.compose("stop", "crabserver", check=False)
        else:
            self.compose("down", check=False)

    def restore(self, enabled):
        # The previous image and restart policy are recorded in compose.yaml.
        pass


def protected_paths(service):
    for path in (
        service.directory, service.data, service.env, service.unit,
        service.data / "accs.db", service.directory / "CrabServer", service.directory / "crabserver-gst",
    ):
        require(not path.is_symlink(), f"Обнаружена символическая ссылка {path}.")
    if service.directory.exists():
        info = service.directory.stat()
        require(info.st_uid == 0 and not info.st_mode & 0o022, f"Проверьте права на {service.directory}.")


def remember(files, tmp):
    previous = {}
    for path in files:
        if path.exists():
            info = path.lstat()
            require(stat.S_ISREG(info.st_mode), f"Ожидался обычный файл {path}.")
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


def apply(service, settings, binaries, env, backup, existing, tag=None):
    accounts = service.data / "accs.db"
    binary = service.directory / "CrabServer"
    worker = service.directory / "crabserver-gst"
    was_running = existing and service.running()
    was_enabled = existing and service.enabled()
    if not was_running:
        check_port(settings.address, settings.port)
    service.prepare(binaries, settings)
    service.directory.mkdir(mode=0o755, parents=True, exist_ok=True)
    service.directory.chmod(0o755)
    if not service.data.exists():
        service.data.mkdir(mode=0o700, parents=True)
        os.chown(service.data, *service.owner)
    require(service.data.stat().st_uid == service.owner[0], f"Проверьте владельца {service.data}.")
    paths = [service.unit, service.env, binary, worker]
    if settings.accounts:
        paths.append(accounts)

    with tempfile.TemporaryDirectory() as tmp:
        previous = remember(paths, Path(tmp))
        try:
            if was_running:
                service.stop()
            check_port(settings.address, settings.port)
            if backup:
                timestamp = time.strftime("%Y%m%d-%H%M%S")
                name = f"{service.directory.name}-{timestamp}-{time.time_ns() % 10**9:09d}.tar.gz"
                create_backup([service.data, *paths[:4]], Path("/var/backups/crabserver") / name)
            if binaries != service.directory:
                atomic_write(binary, binaries / binary.name, 0o755)
                if (binaries / worker.name).exists():
                    atomic_write(worker, binaries / worker.name, 0o755)
                else:
                    worker.unlink(missing_ok=True)
            if env is not None:
                atomic_write(service.env, env)
            if settings.accounts:
                text = json.dumps(settings.accounts, ensure_ascii=False, indent=2) + "\n"
                atomic_write(accounts, text, owner=service.owner)
            service.configure(binaries, settings)
            service.start()
            reported = verify_server(settings.port, settings.auth, tag)
            require(service.running(), "Процесс сервера завершился после запуска.")
            return reported
        except (Exception, KeyboardInterrupt):
            print("Запуск не завершён. Возвращаю прежние файлы программы и параметры.")
            if service.unit.exists():
                service.undo_start(existing)
            restore_files(previous)
            service.restore(was_enabled)
            if was_running:
                service.start()
            raise


def wizard(backend, version, local):
    if not backend:
        backend = choose(
            "Как запустить CrabServer?",
            [("systemd", "Служба systemd"), ("docker", "Docker Compose")],
            "docker" if Compose.unit.exists() and not SERVICE.exists() else "systemd",
        )
    docker = backend == "docker"
    service = Compose() if docker else Systemd()
    protected_paths(service)
    service.check()
    binary = service.directory / "CrabServer"
    existing = service.unit.exists()
    if existing:
        require(binary.is_file() and not binary.is_symlink(), f"Проверьте программу {binary}.")
        action = choose(
            "CrabServer установлен. Что сделать?",
            [
                ("update", "Обновить сервер, оставить параметры и учётные записи"),
                ("settings", "Изменить параметры или пароль без обновления"),
                ("both", "Обновить сервер и изменить параметры"),
                ("exit", "Выйти"),
            ],
            "update",
        )
    else:
        require(not binary.exists(), "Нашёл ручную установку. Сначала проверьте её каталог.")
        action = choose(
            "Новая установка",
            [("install", "Установить CrabServer"), ("exit", "Выйти")],
            "install",
        )
    if action == "exit":
        return

    text = service.env.read_text(encoding="utf-8") if service.env.exists() else ""
    env = read_env(text)
    settings = Settings.load(env, service.enabled() if existing else True)
    accounts = read_accounts(service.data / "accs.db")
    new_env = None
    if action != "update":
        settings.edit(accounts, docker, existing and service.running())
        if settings.media != "gst" and env.get("CRAB_GST_WORKER"):
            raise InstallError(f"Сначала уберите пользовательский CRAB_GST_WORKER из {service.env}.")
        new_env = update_env(text, settings.environment())
    require(not settings.auth or settings.accounts or accounts, "Для авторизации нужен accs.db.")
    if action == "settings" and settings.media == "gst":
        require(
            (service.directory / "crabserver-gst").is_file(),
            "Для установки модуля выберите «Обновить сервер и изменить параметры».",
        )
    backup = False
    if existing or service.data.exists():
        backup = confirm("Сделать закрытую резервную копию программы и данных?", True)
    package = None
    source = "установленная версия"
    if action != "settings":
        package = select_release(settings.media, version, local)
        source = f"{local.resolve() if local else package[0]} · {package[1]}"
    print(f"\n{service.title} · {source} · {service.directory}")
    settings.describe()
    print(f"Данные и настройки входа хранятся в {service.data}.")
    if settings.accounts:
        print("Запишу логин и пароль в accs.db. Файл будет доступен только владельцу и root.")
    if PACKAGES[settings.media]:
        target = "в образе" if docker else "через apt"
        print(f"Зависимости {target}: " + ", ".join(PACKAGES[settings.media]))
    if existing:
        print("При применении сервер будет перезапущен, текущий просмотр прервётся.")
    if not confirm("Применить изменения и запустить сервер?"):
        print("Отменено. Файлы и служба не изменены.")
        return

    with tempfile.TemporaryDirectory() as tmp:
        binaries = service.directory
        if package:
            binaries = Path(tmp)
            download(binaries, *package, local, settings.media)
        tag = package[0] if package else None
        reported = apply(service, settings, binaries, new_env, backup, existing, tag)

    print(f"\n{reported} отвечает на http://{LOCAL}:{settings.port}/")
    if settings.address == LOCAL:
        print(f"Туннель с вашего ПК: ssh -N -L 127.0.0.1:18090:127.0.0.1:{settings.port} user@server")
        print("После подключения откройте http://127.0.0.1:18090/ на своём компьютере.")
    elif settings.address != "auto":
        print(f"Адрес для плееров в домашней сети: http://{settings.address}:{settings.port}")
    print(f"Управление: {service.unit}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backend", choices=["systemd", "docker"], help="Способ установки")
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--version", metavar="X.Y.Z", help="Конкретная версия из GitHub Releases")
    source.add_argument("--local", type=Path, help="Папка с архивом Linux и файлом .sha256")
    args = parser.parse_args()
    require(sys.platform == "linux", "Запустите установщик на Linux.")
    require(sys.stdin.isatty(), "Скачайте файл и запустите в интерактивном терминале.")
    require(os.geteuid() == 0, "Используйте sudo или запустите установщик от root.")
    os.umask(0o077)
    os.environ["PATH"] = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    print("CrabServer · Установка и обновление")
    print("Enter оставляет предложенное значение. Для отмены нажмите Ctrl+C.")
    with open("/run/crabserver-install.lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise InstallError("Уже запущен другой установщик.") from None
        wizard(args.backend, args.version, args.local)


if __name__ == "__main__":
    try:
        main()
    except (KeyboardInterrupt, EOFError):
        sys.exit("\nОперация прервана.")
    except getpass.GetPassWarning:
        sys.exit("Терминал не поддерживает скрытый ввод пароля.")
    except urllib.error.HTTPError as error:
        sys.exit(f"GitHub вернул HTTP {error.code}. Проверьте релиз или повторите позже. {RELEASES}")
    except subprocess.CalledProcessError as error:
        sys.exit(f"Не удалось выполнить {error.cmd[0]}. Код завершения {error.returncode}.")
    except (InstallError, OSError, KeyError, ValueError, tarfile.TarError, http.client.HTTPException) as error:
        sys.exit(f"Установка не завершена. {error}")

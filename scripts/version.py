#!/usr/bin/env python3
"""Synchronize a CrabServer release across the three independent Cargo projects."""

import argparse
from pathlib import Path
import re
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[1]
NUMBER = r"(?:0|[1-9][0-9]*)"
VERSION = rf"{NUMBER}\.{NUMBER}\.{NUMBER}"
PROJECTS = {
    Path("."): ("crabserver",),
    Path("gst"): ("crabserver-gst",),
    Path("mobile"): ("crabserver-kit", "crabserver"),
}


def android_code(version):
    # Keep versionCode monotone from the first standalone server APK.
    major, minor, patch = (int(value) for value in version.split("."))
    code = major * 1_000_000 + minor * 1_000 + patch - 2_000
    if minor >= 1000 or patch >= 1000 or not 1 <= code <= 2_100_000_000:
        raise ValueError(f"Эта версия не подходит для Android versionCode: {version}")
    return code


def project_version():
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(rf'^version = "({VERSION})"$', text, re.MULTILINE)
    if not match:
        raise ValueError("Не нашёл версию пакета в Cargo.toml")
    return match[1]


def replace_field(text, pattern, value, path, count=1):
    changed, matches = re.subn(pattern, lambda match: match[1] + value, text, flags=re.MULTILINE)
    if matches != count:
        raise ValueError(f"Проверьте {path}. Ожидалось полей {count}, найдено {matches}.")
    return changed


def release_files(version):
    code = str(android_code(version))
    proposed = {}
    for folder, packages in PROJECTS.items():
        for filename in ("Cargo.toml", "Cargo.lock"):
            path = folder / filename
            text = (ROOT / path).read_text(encoding="utf-8")
            # Leave every registry dependency and its checksum untouched.
            names = packages if filename == "Cargo.lock" else packages[:1]
            for name in names:
                field = rf'(^name = "{name}"\nversion = "){VERSION}(?=")'
                text = replace_field(text, field, version, path)
            proposed[path] = text

    docs = {
        "api.md": (rf"(CrabServer ){VERSION}(?=`)", 2),
        "crabplay.md": (rf"(CrabServer-){VERSION}(?=-<abi>\.apk)", 1),
        "android.md": (rf"(CrabServer-){VERSION}(?=-<abi>\.apk)", 1),
        "install.md": (rf"(--backend systemd --version ){VERSION}(?=`)", 1),
    }
    for filename, (field, count) in docs.items():
        path = Path("docs") / filename
        text = (ROOT / path).read_text(encoding="utf-8")
        if filename == "android.md":
            column = r"(^\| `:serverkit` \| `org\.crabplay\.serverkit` \| )[0-9]+"
            text = replace_field(text, column, code, path)
        proposed[path] = replace_field(text, field, version, path, count)
    return proposed


def synchronize(version, check):
    changes = {
        ROOT / path: value
        for path, value in release_files(version).items()
        if (ROOT / path).read_text(encoding="utf-8") != value
    }
    guide = ROOT / "web/guide.html"
    if check:
        if changes:
            files = ", ".join(str(path.relative_to(ROOT)) for path in changes)
            raise ValueError(f"Версия {version} не совпадает с файлами {files}")
        if f"CrabServer <small>{version}</small>" not in guide.read_text(encoding="utf-8"):
            raise ValueError("Обновите руководство командой node scripts/docs/build.cjs")
        return

    # Restore the exact previous files if the documentation tools are missing
    # or the reader generator rejects a link.
    outputs = [guide, ROOT / "web/guide.csp", ROOT / "dist/CrabServer-Guide.html"]
    original = {
        path: path.read_bytes() if path.exists() else None
        for path in [*changes, *outputs]
    }
    try:
        for path, content in changes.items():
            path.write_text(content, encoding="utf-8")
        subprocess.run(["node", "scripts/docs/build.cjs"], cwd=ROOT, check=True)
    except (Exception, KeyboardInterrupt):
        for path, data in original.items():
            if data is None:
                path.unlink(missing_ok=True)
            elif not path.exists() or path.read_bytes() != data:
                path.write_bytes(data)
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", nargs="?", help="Номер выпуска X.Y.Z или vX.Y.Z")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true", help="Только проверить, без записи")
    mode.add_argument(
        "--android-code",
        action="store_true",
        help="Проверить тег и вывести только versionCode для GitHub Actions",
    )
    args = parser.parse_args()
    if args.android_code and args.version is None:
        parser.error("Укажите тег выпуска для --android-code")
    version = args.version.removeprefix("v") if args.version is not None else project_version()
    if not re.fullmatch(VERSION, version):
        parser.error("Укажите версию в формате X.Y.Z или vX.Y.Z")
    if args.android_code:
        print(android_code(version))
        return
    synchronize(version, check=args.check or not args.version)
    print(f"CrabServer {version} · Android versionCode {android_code(version)}")


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError:
        sys.exit("Не удалось обновить руководство. См. раздел «Автономное руководство» в docs/rust.md.")
    except (OSError, ValueError) as error:
        sys.exit(str(error))

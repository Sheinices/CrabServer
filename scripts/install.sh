#!/bin/sh
# Fetch the reviewed Python installer and leave the terminal free for its prompts.
set -eu

install_crabserver() {
    if [ "$(uname -s)" != Linux ]; then
        echo 'Этот мастер предназначен для Linux. Для Windows и Mac см. README.' >&2
        exit 1
    fi
    for tool in curl python3 sha256sum mktemp; do
        if ! command -v "$tool" >/dev/null 2>&1; then
            echo "Установите $tool и повторите команду." >&2
            exit 1
        fi
    done
    if ! python3 -I -c 'import sys; sys.exit(sys.version_info < (3, 9))'; then
        echo 'Нужен Python 3.9 или новее.' >&2
        exit 1
    fi

    umask 077
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    url=https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.py
    installer_sha256=75fdaf419716d784fbbbe64598bb207ef2e9526bb54956865d562fd34423a421
    curl -fsSL --proto '=https' --proto-redir '=https' "$url" -o "$tmp/install.py"
    if ! (cd "$tmp" && printf '%s  install.py\n' "$installer_sha256" | sha256sum -c -); then
        echo 'Сумма установщика не совпадает. Запустите команду заново.' >&2
        exit 1
    fi

    if [ "$(id -u)" -eq 0 ]; then
        python3 -I "$tmp/install.py" "$@" </dev/tty
    elif command -v sudo >/dev/null 2>&1; then
        sudo python3 -I "$tmp/install.py" "$@" </dev/tty
    else
        echo 'Для установки требуется sudo или сеанс root.' >&2
        exit 1
    fi
}

install_crabserver "$@"

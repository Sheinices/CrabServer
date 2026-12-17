#!/bin/sh
# Fetch the reviewed Python installer and leave the terminal free for its prompts.
set -eu

install_crabserver() {
    if [ "$(uname -s)" != Linux ]; then
        echo 'Мастер предназначен для Linux. / This installer requires Linux. See README for Windows and Mac.' >&2
        exit 1
    fi
    for tool in curl python3 sha256sum mktemp; do
        if ! command -v "$tool" >/dev/null 2>&1; then
            echo "Установите $tool и повторите команду. / Install $tool and try again." >&2
            exit 1
        fi
    done
    if ! python3 -I -c 'import sys; sys.exit(sys.version_info < (3, 9))'; then
        echo 'Нужен Python 3.9 или новее. / Python 3.9 or later is required.' >&2
        exit 1
    fi

    umask 077
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    url=https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.py
    installer_sha256=6ee902b40aee0eb4bf2bde023dae7918fa3d8f7afb8de0f7f38d39ed836e2c2b
    curl -fsSL --proto '=https' --proto-redir '=https' "$url?sha256=$installer_sha256" -o "$tmp/install.py"
    if ! (cd "$tmp" && printf '%s  install.py\n' "$installer_sha256" | sha256sum -c --status -); then
        echo 'Сумма установщика не совпадает. Повторите команду. / Installer checksum mismatch. Try again.' >&2
        exit 1
    fi

    input=/dev/tty
    for arg in "$@"; do
        case "$arg" in
            -h|--help)
                python3 -I "$tmp/install.py" "$@" </dev/null
                return
                ;;
            --check|--check-updates)
                input=/dev/null
                ;;
        esac
    done
    if [ "$(id -u)" -ne 0 ]; then
        if ! command -v sudo >/dev/null 2>&1; then
            echo 'Нужен sudo или сеанс root. / Run as root or install sudo.' >&2
            exit 1
        fi
        set -- sudo python3 -I "$tmp/install.py" "$@"
    else
        set -- python3 -I "$tmp/install.py" "$@"
    fi
    "$@" <"$input"
}

install_crabserver "$@"

#!/bin/sh
# Copy the local, verified bundle over SSH. No Python or SFTP required on OpenWrt.
set -eu

fail() {
    echo "$*" >&2
    exit 1
}

cd -P "$(dirname "$0")"
installer=CrabServer-install-openwrt.sh
set_archive() {
    [ "$#" = 1 ] && [ -f "$1" ] || fail "Рядом со скриптом нужен один архив CrabServer для OpenWrt."
    archive=$1
    case "$archive" in
        *[!A-Za-z0-9.-]*) fail "Проверьте имя архива." ;;
    esac
}

set_archive CrabServer*-openwrt-*.tar.gz
for file in "$installer" "$archive"; do
    [ -s "$file" ] && [ -s "$file.sha256" ] || fail "Нет $file или его контрольной суммы."
    expected=$(awk -v name="$file" 'NR == 1 && $2 == name {print $1}' "$file.sha256")
    actual=$(shasum -a 256 "$file")
    [ "${actual%% *}" = "$expected" ] || fail "Сумма $file не совпадает. Распакуйте комплект заново."
done

router=${1:-}
if [ -z "$router" ]; then
    printf 'IP или имя роутера OpenWrt > '
    IFS= read -r router
fi
case "$router" in
    ''|-*|*[!A-Za-z0-9.-]*) fail "Укажите только IPv4 или имя из конфигурации SSH." ;;
esac

# A private short path works with the Unix socket length limit on macOS.
local_tmp=$(mktemp -d /tmp/crabserver-ssh.XXXXXX)
socket=$local_tmp/connection
remote=
connect() {
    ssh -o ControlMaster=auto -o ControlPersist=90 -o ControlPath="$socket" "$@"
}

cleanup() {
    if [ -n "$remote" ]; then
        connect -o BatchMode=yes -T "root@$router" \
            "cd '$remote' && rm -f '$installer' '$archive' '$archive.sha256' && rmdir '$remote'" ||
            echo "На роутере осталась временная папка $remote." >&2
    fi
    if [ -S "$socket" ]; then
        ssh -S "$socket" -O exit "root@$router" >/dev/null 2>&1 || true
    fi
    rm -rf "$local_tmp"
}
trap cleanup EXIT

echo "Подключаюсь к root@$router. Пароль, если он нужен, запросит SSH."
# The router's /tmp is in RAM. Keep the compressed archive on the overlay.
stage=$(connect -T "root@$router" 'sh -se' <<'REMOTE'
[ -f /etc/openwrt_release ] || { echo "Нужна OpenWrt." >&2; exit 1; }
if [ -e /etc/config/crabserver ] || [ -e /etc/init.d/crabserver ]; then
    echo "CrabServer уже установлен. Для обновления откройте «Службы → CrabServer» в LuCI." >&2
    echo "Если раздела обновлений нет, см. OPENWRT.md или LITE.md." >&2
    exit 1
fi
free=$(df -kP / | awk 'NR == 2 { print $4 }')
if [ "$free" -lt 12288 ]; then
    echo "Для передачи архива нужно 12 МиБ на /." >&2
    exit 1
fi
mktemp -d /.crabserver-install.XXXXXX
REMOTE
)
case "$stage" in
    /.crabserver-install.??????)
        case "${stage#/.crabserver-install.}" in
            *[!A-Za-z0-9]*) fail "Некорректное имя временной папки." ;;
        esac
        remote=$stage
        ;;
    *) fail "Непредвиденный ответ OpenWrt." ;;
esac

echo "Передаю $archive и мастер установки."
COPYFILE_DISABLE=1 tar -cf - "$installer" "$archive" "$archive.sha256" |
    connect -T "root@$router" "cd '$remote' && tar -xf -"
connect -t "root@$router" "cd '$remote' && sh ./$installer --local"

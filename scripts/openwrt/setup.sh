#!/bin/sh
# shellcheck shell=busybox
# First-time setup for OpenWrt BusyBox ash.
set -e

fail() {
    echo "$*" >&2
    exit 1
}

[ -f /etc/openwrt_release ] && [ -f /lib/functions.sh ] || fail "Нужна OpenWrt."
[ "$(id -u)" = 0 ] || fail "Запустите установку от root."
# shellcheck source=/dev/null
. /lib/functions.sh

cd -P "$(dirname "$0")"
if [ "$#" = 0 ] && [ -t 0 ]; then
    exec sh ./install.sh --unpacked
fi

directory=$(pwd -P)
config=/etc/config/crabserver
service=/etc/init.d/crabserver

case "$directory" in
    /|/tmp|/tmp/*|/var/run|/var/run/*)
        fail "Распакуйте архив в отдельную папку на постоянном накопителе."
        ;;
    *[!A-Za-z0-9._/-]*)
        fail "Для монтирования в ujail нужен путь без пробелов и специальных символов."
        ;;
esac
for item in "$config" "$service" data; do
    if [ -e "$item" ] || [ -L "$item" ]; then
        fail "Уже существует $item. Установка прервана без замены файлов."
    fi
done

[ -f crabserver.init ] || fail "Нет файла crabserver.init."
version=$(./CrabServer --version) || fail "Проверьте архитектуру и право запуска с этого диска."
echo "$version"

port=8090
if [ "${version%-lite}" != "$version" ]; then
    lite=1
    memory=8
    readers=2
    https=1
    credentials=data/lite.keys
else
    lite=0
    memory=16
    readers=4
    https=0
    credentials=data/accs.db
fi

case "${1:---defaults}" in
    --defaults) ;;
    --configured)
        [ "$#" = 5 ] || fail "Проверьте параметры мастера установки."
        port=$2
        https=$3
        memory=$4
        readers=$5
        case "$port" in
            ''|0*|*[!0-9]*|??????*) fail "Недопустимый порт." ;;
        esac
        [ "$port" -le 65535 ] || fail "Недопустимый порт."
        case "$https" in
            0|1) ;;
            *) fail "Недопустимый режим HTTPS." ;;
        esac
        case "$lite/$memory/$readers" in
            1/4/1|1/8/2|0/8/2|0/16/4) ;;
            *) fail "Неверные лимиты кэша и чтений." ;;
        esac
        ;;
    *) fail "Используйте sh ./setup.sh или sh ./setup.sh --defaults." ;;
esac

if [ "$lite" = 0 ]; then
    # Argon2 0.5 uses a 19 MiB arena. MemAvailable is only an estimate.
    available=$(awk '$1 == "MemAvailable:" { print $2 }' /proc/meminfo)
    if [ -n "$available" ] && [ "$available" -lt $((19 * 1024)) ]; then
        echo "Мало памяти. Доступно около $available КиБ, хеширование пароля требует 19 МиБ." >&2
        echo "Ядро может остановить службы. Нажмите Ctrl+C и освободите память." >&2
    fi

    # OpenWrt ash provides read -s and keeps the password out of the argument list.
    printf 'Новый пароль admin (12–1024 байта) > ' >&2
    # shellcheck disable=SC3045
    IFS= read -r -s password
    printf '\nПовторите пароль > ' >&2
    # shellcheck disable=SC3045
    IFS= read -r -s confirmation
    printf '\n' >&2
    [ "$password" = "$confirmation" ] || fail "Пароли не совпадают."
    [ "${#password}" -ge 12 ] && [ "${#password}" -le 1024 ] || fail "Проверьте длину пароля."
    digest=$(printf '%s' "$password" | ./CrabServer --hash-password)
    unset password confirmation
    case "$digest" in
        \$argon2id\$*) ;;
        *) fail "Не удалось создать хеш пароля." ;;
    esac
fi

gid=$(group_add_next crabserver)
if ! user_exists crabserver; then
    user_add crabserver "" "$gid"
fi
if [ "$(id -u crabserver)" = 0 ] || [ "$(id -g crabserver)" != "$gid" ] || [ "$gid" = 0 ]; then
    fail "Проверьте учётную запись crabserver."
fi

umask 077
mkdir data
rollback() {
    uci -q revert crabserver || true
    rm -f "$service" "$config" "$credentials"
    rmdir data || true
}
trap rollback EXIT
if [ "$lite" = 1 ]; then
    echo "Сохраните оба ключа в менеджере паролей. Повторно они не выводятся."
    ./CrabServer --init-lite data
else
    printf '{"admin":{"role":"admin","password_hash":"%s"}}\n' "$digest" > "$credentials"
fi
chown crabserver:crabserver "$credentials" data

touch "$config"
uci set crabserver.main=server
uci set "crabserver.main.directory=$directory"
uci set "crabserver.main.port=$port"
uci set "crabserver.main.memory_mib=$memory"
uci set "crabserver.main.max_readers=$readers"
uci set "crabserver.main.https_only=$https"
if [ "$lite" = 1 ]; then
    uci set crabserver.main.lite=1
fi
uci commit crabserver

cp crabserver.init "$service"
chmod 755 "$service"
trap - EXIT

if ! sh ./luci/install.sh; then
    echo "Установка службы завершена. Для повторной установки раздела LuCI выполните sh ./luci/install.sh." >&2
fi

if [ "${1:-}" = --configured ]; then
    # The wizard asks about start and autostart, then prints the final address.
    exit 0
fi

if url=$("$service" address); then
    printf '\nАдрес подключения после запуска\n%s\n\n' "$url"
else
    echo "У LAN пока нет частного IPv4. Когда сеть поднимется, выполните $service address."
fi

if [ "$lite" = 1 ]; then
    echo "CrabServer Lite установлен. Для пробного запуска выполните $service start."
    echo "По умолчанию используется HTTPS на порту 8090. Автозапуск выключен."
    exit 0
fi
"$service" start
echo "Проверьте запуск командой $service status."
echo "Для автоматического запуска выполните $service enable."

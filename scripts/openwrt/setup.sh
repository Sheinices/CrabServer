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
access=open
https=1
if [ "${version%-lite}" != "$version" ]; then
    lite=1
    memory=8
    readers=2
    credentials=data/lite.keys
else
    lite=0
    memory=16
    readers=4
    credentials=data/accs.db
fi

case "${1:---defaults}" in
    --defaults) ;;
    --configured)
        [ "$#" = 5 ] || [ "$#" = 6 ] || fail "Проверьте параметры мастера установки."
        port=$2
        https=$3
        memory=$4
        readers=$5
        # Older wizards never requested guest access.
        access=${6:-legacy}
        case "$port" in
            ''|0*|*[!0-9]*|??????*) fail "Недопустимый порт." ;;
        esac
        [ "$port" -le 65535 ] || fail "Недопустимый порт."
        case "$https/$access" in
            1/open|1/players|1/login|1/legacy|0/legacy) ;;
            *) fail "Недопустимый режим доступа." ;;
        esac
        case "$lite/$memory/$readers" in
            1/4/1|1/8/2|0/8/2|0/16/4) ;;
            *) fail "Неверные лимиты кэша и чтений." ;;
        esac
        ;;
    *) fail "Используйте sh ./setup.sh или sh ./setup.sh --defaults." ;;
esac

generated=
if [ "$lite" = 0 ]; then
    # Argon2 0.5 uses a 19 MiB arena. MemAvailable is only an estimate.
    available=$(awk '$1 == "MemAvailable:" { print $2 }' /proc/meminfo)
    if [ -n "$available" ] && [ "$available" -lt $((19 * 1024)) ]; then
        echo "Мало памяти. Доступно около $available КиБ, хеширование пароля требует 19 МиБ." >&2
        echo "Ядро может остановить службы. Нажмите Ctrl+C и освободите память." >&2
    fi

    # Keep the separate management account out of UCI and process arguments.
    password=
    if [ "$access" != open ]; then
        printf 'Пароль admin (12–1024 байта, Enter для генерации) > ' >&2
        # shellcheck disable=SC3045
        IFS= read -r -s password
        printf '\n' >&2
    fi
    if [ -z "$password" ]; then
        generated=$(hexdump -n 16 -e '16/1 "%02x"' /dev/urandom)
        [ "${#generated}" = 32 ] || fail "Не удалось создать пароль администратора."
        password=$generated
    else
        [ "${#password}" -ge 12 ] && [ "${#password}" -le 1024 ] || fail "Проверьте длину пароля."
        printf 'Повторите пароль > ' >&2
        # shellcheck disable=SC3045
        IFS= read -r -s confirmation
        printf '\n' >&2
        [ "$password" = "$confirmation" ] || fail "Пароли не совпадают."
    fi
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
if [ "$access" != legacy ]; then
    uci set "crabserver.main.lan_access=$access"
fi
if [ "$lite" = 1 ]; then
    uci set crabserver.main.lite=1
fi
uci commit crabserver

cp crabserver.init "$service"
chmod 755 "$service"
trap - EXIT

if [ -n "${generated:-}" ]; then
    printf '\nСохраните пароль для управления CrabServer. Он показывается один раз.\n'
    printf 'Логин     admin\nПароль    %s\n\n' "$generated"
    unset generated
fi

if ! sh ./luci/install.sh; then
    echo "Установка службы завершена. Для повторной установки раздела LuCI выполните sh ./luci/install.sh." >&2
fi

if [ "${1:-}" = --configured ]; then
    # The wizard asks about start and autostart, then prints the final address.
    exit 0
fi

"$service" addresses || echo "Когда у LAN появится частный IPv4, выполните $service addresses."

if [ "$lite" = 1 ]; then
    echo "CrabServer Lite установлен. Для пробного запуска выполните $service start."
    echo "По умолчанию используется HTTPS на порту 8090. Автозапуск выключен."
    exit 0
fi
"$service" start
echo "Проверьте запуск командой $service status."
echo "Для автоматического запуска выполните $service enable."

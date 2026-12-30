#!/bin/sh
# shellcheck shell=busybox
# Interactive installer for stock OpenWrt. Support both a file and wget | sh.
set -e

fail() {
    printf '\n%s\n' "$*" >&2
    exit 1
}

ask() {
    printf '%s [%s] > ' "$1" "$2" >&2
    IFS= read -r answer || fail "Ввод прерван."
    answer=${answer:-$2}
}

confirm() {
    while true; do
        ask "$1 (д/н)" "$2"
        case "$answer" in
            д|Д|да|Да|ДА|y|Y|yes|1) return 0 ;;
            н|Н|нет|Нет|НЕТ|n|N|no|0) return 1 ;;
        esac
        echo "Введите д или н." >&2
    done
}

architecture() {
    # uname -m prints "mips" for both byte orders.
    case "$1" in
        mipsel_24kc) echo mipsel ;;
        mips_24kc) echo mips ;;
        aarch64_*) echo arm64 ;;
        arm_cortex-a[789]_*vfp*|arm_cortex-a1[257]_*vfp*|arm_cortex-a[789]_neon*) echo arm7 ;;
        x86_64) echo amd64 ;;
        *) fail "Для архитектуры OpenWrt $1 готовой сборки нет." ;;
    esac
}

check_system() {
    [ -f /etc/openwrt_release ] || fail "Запустите мастер в SSH-сеансе на роутере OpenWrt."
    [ "$(id -u)" = 0 ] || fail "Войдите на роутер под root."
    # shellcheck source=/dev/null
    . /etc/openwrt_release
    arch=$(architecture "${DISTRIB_ARCH:-unknown}")
    total=$(awk '/^MemTotal:/ {print int($2 / 1024)}' /proc/meminfo)
    available=$(awk '/^MemAvailable:/ {print int($2 / 1024)}' /proc/meminfo)
    minimum_port=1
    if [ -r /proc/sys/net/ipv4/ip_unprivileged_port_start ]; then
        # ash reads one byte at a time, but this sysctl requires a single read.
        minimum_port=$(cat /proc/sys/net/ipv4/ip_unprivileged_port_start)
    fi
    printf '\nCrabServer для OpenWrt %s · %s\n' "$DISTRIB_RELEASE" "$DISTRIB_ARCH"
    echo "Доступно ${available:-0} из ${total:-0} МиБ оперативной памяти."

    for item in /etc/config/crabserver "$service"; do
        if [ -e "$item" ] || [ -L "$item" ]; then
            echo "Уже существует $item. Настройки, библиотека и ключи сохранены."
            if [ -x "$service" ] && grep -q '^addresses()' "$service"; then
                "$service" addresses || true
            elif [ -x "$service" ] && grep -q '^address()' "$service"; then
                "$service" address || true
            fi
            if [ -x /usr/libexec/crabserver-update ]; then
                fail "Для обновления откройте в LuCI «Службы → CrabServer → Обновление CrabServer»."
            fi
            fail "Для обновления используйте инструкцию из архива."
        fi
    done
}

choose_profile() {
    lite_file=CrabServer-Lite-openwrt-$arch.tar.gz
    full_file=CrabServer-openwrt-$arch.tar.gz
    case "$mode" in
        --unpacked)
            version=$(./CrabServer --version) || fail "Проверьте архитектуру и право запуска с этого диска."
            case "$version" in
                *-lite) profile=1 ;;
                "CrabServer "*) profile=2 ;;
                *) fail "Не удалось определить вариант CrabServer." ;;
            esac
            ;;
        --local)
            if [ -f "$lite_file" ] && [ ! -f "$full_file" ]; then
                profile=1
            elif [ -f "$full_file" ] && [ ! -f "$lite_file" ]; then
                profile=2
            elif [ ! -f "$lite_file" ] && [ ! -f "$full_file" ]; then
                fail "Нужен архив $lite_file или $full_file."
            fi
            ;;
    esac
    if [ -z "$profile" ]; then
        echo "  1. Lite для роутеров с небольшим объёмом памяти."
        echo "  2. Полная версия с расширенной панелью."
        while true; do
            ask "Вариант сервера" 1
            case "$answer" in
                1|2)
                    profile=$answer
                    break
                    ;;
                *) echo "Выберите 1 или 2." ;;
            esac
        done
    fi
    if [ "$profile" = 1 ]; then
        name="CrabServer Lite"
        file=$lite_file
        default_dir=/opt/crabserver-lite
        reserve=26
        compact=4
        compact_readers=1
        normal=8
        normal_readers=2
    else
        name=CrabServer
        file=$full_file
        default_dir=/opt/crabserver
        reserve=38
        compact=8
        compact_readers=2
        normal=16
        normal_readers=4
    fi
    echo "Выбран $name ($arch)."
}

choose_directory() {
    if [ "$mode" = --unpacked ]; then
        directory=$(pwd -P)
        echo "$directory"
        return
    fi
    [ "$mode" != --online ] || reserve=$((reserve + 12))
    while true; do
        ask "Новая папка на постоянном накопителе" "$default_dir"
        directory=${answer%/}
        case "$directory/" in
            /|/tmp/*|/var/*|/run/*|*/../*|*/./*|*//*|*[!A-Za-z0-9._/-]*)
                echo "Нужен постоянный путь без пробелов, например $default_dir."
                continue
                ;;
            /*) ;;
            *)
                echo "Укажите полный путь, начиная с /."
                continue
                ;;
        esac
        if [ -e "$directory" ] || [ -L "$directory" ]; then
            echo "Папка уже есть. Выберите новую, чтобы сохранить файлы."
            continue
        fi

        parent=$(dirname "$directory")
        disk=$parent
        while [ ! -d "$disk" ]; do
            disk=$(dirname "$disk")
        done
        space=$(df -kP "$disk" | awk 'NR == 2 {print $1, int($4 / 1024)}')
        filesystem=${space% *}
        free=${space##* }
        case "$filesystem" in
            tmpfs|ramfs|devtmpfs|'')
                echo "Выберите постоянный раздел."
                continue
                ;;
        esac
        echo "Свободно $free МиБ на $filesystem."
        if [ "$free" -ge "$reserve" ]; then
            break
        fi
        echo "Для установки с запасом нужно $reserve МиБ. Выберите другой накопитель."
    done
}

port_available() {
    local hex
    hex=$(printf '%04X' "$1")
    set -- /proc/net/tcp
    if [ -r /proc/net/tcp6 ]; then
        set -- "$@" /proc/net/tcp6
    fi
    awk -v suffix=":$hex" '
        $4 == "0A" && $2 ~ (suffix "$") { busy = 1 }
        END { exit busy }
    ' "$@"
}

choose_access() {
    echo "  1. Просмотр и плееры без входа."
    echo "  2. Вход только в панель, плееры без пароля."
    echo "  3. Вход в панель и плееры."
    echo "Управление всегда требует входа. Режим можно изменить в LuCI."
    https=1
    protocol="панель HTTPS, плееры HTTP"
    while true; do
        ask "Доступ в домашней сети" 1
        case "$answer" in
            1)
                access=open
                access_label="Просмотр и плееры без входа"
                break
                ;;
            2)
                access=players
                access_label="Вход только в панель"
                break
                ;;
            3)
                access=login
                access_label="Вход в панель и плееры"
                protocol=HTTPS
                break
                ;;
            *) echo "Выберите 1, 2 или 3." ;;
        esac
    done
    if [ "$access" != login ]; then
        echo "Устройства LAN смогут смотреть и добавлять торренты через HTTP без шифрования."
        echo "Это смогут делать и сайты с доступом к LAN, кроме запрещённых WAF."
    elif ! confirm "Использовать HTTPS с локальным сертификатом?" д; then
        echo "По HTTP логины, ключи и пароли передаются без шифрования."
        if confirm "Разрешить HTTP в домашней сети?" н; then
            access=legacy
            https=0
            protocol=HTTP
        fi
    fi
}

choose_settings() {
    choose_access
    while true; do
        ask "Порт сервера" 8090
        case "$answer" in
            ''|0*|*[!0-9]*|??????*)
                echo "Введите число от 1 до 65535."
                continue
                ;;
        esac
        if [ "$answer" -gt 65535 ]; then
            echo "Слишком большой порт."
        elif ! port_available "$answer"; then
            echo "Порт $answer занят. Выберите другой."
        elif [ "$answer" -lt "$minimum_port" ]; then
            echo "Служба работает без прав root. Выберите порт от $minimum_port до 65535."
        else
            port=$answer
            break
        fi
    done

    default_limits=2
    if [ "${total:-0}" -le 128 ] || [ "${available:-0}" -lt 32 ]; then
        default_limits=1
    fi
    echo "  1. Кэш $compact МиБ, одновременных чтений $compact_readers."
    echo "  2. Кэш $normal МиБ, одновременных чтений $normal_readers."
    while true; do
        ask "Лимиты кэша и чтений" "$default_limits"
        case "$answer" in
            1)
                memory=$compact
                readers=$compact_readers
                break
                ;;
            2)
                memory=$normal
                readers=$normal_readers
                break
                ;;
            *) echo "Выберите 1 или 2." ;;
        esac
    done
}

download() {
    local url
    url="https://github.com/Sheinices/CrabServer/releases/latest/download/$1"
    if command -v wget >/dev/null 2>&1; then
        wget -O "$work/$1" "$url"
    elif command -v curl >/dev/null 2>&1; then
        curl -fsSL --proto '=https' --proto-redir '=https' -o "$work/$1" "$url"
    else
        fail "Для загрузки нужен wget или curl."
    fi
}

unpack() {
    local source expected actual
    mkdir -p "$parent"
    work=$(mktemp -d "$parent/.crabserver.XXXXXX")
    trap 'rm -rf "$work"' EXIT
    if [ "$mode" = --online ]; then
        echo "Загрузка $file из последнего выпуска GitHub."
        download "$file.sha256" || fail "Не удалось получить контрольную сумму $file."
        download "$file" || fail "Не удалось загрузить $file."
        source=$work
    else
        source=$(pwd -P)
    fi
    expected=$(awk -v file="$file" 'NR == 1 && $2 == file {print $1}' "$source/$file.sha256")
    actual=$(sha256sum "$source/$file")
    if [ "${#expected}" != 64 ] || [ "${actual%% *}" != "$expected" ]; then
        fail "SHA-256 архива не совпадает. Установка отменена."
    fi
    echo "SHA-256 проверена. Распаковываю $file."
    mkdir "$work/files"
    tar -xzf "$source/$file" -C "$work/files"
    [ -f "$work/files/setup.sh" ] && [ -x "$work/files/CrabServer" ] || fail "Неполный архив."
    grep -q '^access_open()' "$work/files/crabserver.init" ||
        fail "Архив не поддерживает выбор доступа. Используйте архив и мастер из одного выпуска."
    mv -nT "$work/files" "$directory"
    [ ! -d "$work/files" ] || fail "Папка назначения уже существует."
    cd -P "$directory"
    rm -rf "$work"
    trap - EXIT
}

finish_setup() {
    running=0
    if [ "$profile" = 1 ]; then
        echo "Сохраните оба ключа выше. В LuCI ключей нет."
    fi
    if confirm "Запустить $name сейчас?" н; then
        "$service" start || true
        sleep 2
        if "$service" running; then
            running=1
            if confirm "Запускать при включении роутера?" н; then
                "$service" enable
            fi
        else
            echo "Служба не запустилась. Проверьте logread -e crabserver и свободную память." >&2
        fi
    fi
    printf '\n%s установлен в %s.\n' "$name" "$directory"
    if [ "$running" = 1 ]; then
        echo "Служба работает."
    else
        echo "Для запуска выполните $service start."
    fi
    if "$service" enabled; then
        echo "Автозапуск включён."
    else
        echo "Автозапуск выключен."
    fi
    "$service" addresses || echo "Когда у LAN появится частный IPv4, выполните $service addresses."
}

wizard() {
    echo "Enter принимает вариант в скобках. Для отмены нажмите Ctrl+C."
    echo "1. Вариант сервера"
    choose_profile
    echo "2. Место установки"
    choose_directory
    echo "3. Подключение и память"
    choose_settings
    printf '\n%s · %s · %s на порту %s\n' "$name" "$directory" "$protocol" "$port"
    echo "$access_label. Управление только после входа."
    echo "Кэш $memory МиБ, одновременных чтений $readers. Правила межсетевого экрана сохранятся."
    if ! confirm "Установить с этими параметрами?" н; then
        echo "Установка отменена."
        return 0
    fi

    echo "4. Установка и доступ"
    if [ "$mode" != --unpacked ]; then
        unpack
    fi
    sh ./setup.sh --configured "$port" "$https" "$memory" "$readers" "$access"
    echo "5. Запуск"
    finish_setup
}

main() {
    service=/etc/init.d/crabserver
    profile=
    mode=${1:---online}
    case "$mode" in
        --online|--local|--unpacked) ;;
        -h|--help)
            echo "sh install.sh [--online | --local | --unpacked]"
            return 0
            ;;
        *) fail "Неизвестный параметр. Выполните sh install.sh --help." ;;
    esac

    check_system
    # Redirect just the prompts. The shell reading a piped script must see EOF.
    if [ -t 0 ]; then
        wizard
    else
        wizard </dev/tty
    fi
}

main "$@"

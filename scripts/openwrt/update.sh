#!/bin/sh
# shellcheck shell=busybox
# luci-app-crabserver can only request fixed actions. Never accept a URL, path or command.
set -eu
umask 077

service=/etc/init.d/crabserver
config=/etc/config/crabserver
runtime=/var/run/crabserver-update
api=https://api.github.com/repos/Sheinices/CrabServer/releases/latest
downloads=https://github.com/Sheinices/CrabServer/releases/download
check_interval=21600
retry_interval=900

# Accept the same stable tags as scripts/version.py. Compare all three components
# numerically so 0.10.0 follows 0.9.9 even on BusyBox without sort -V.
valid_version() {
    case "$1" in
        ''|*[!0-9.]*) return 1 ;;
    esac
    [ "${#1}" -le 32 ] &&
        printf '%s\n' "$1" | grep -Eq '^(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})\.(0|[1-9][0-9]{0,8})$'
}

newer() {
    awk -v latest="$1" -v current="$2" 'BEGIN {
        split(latest, a, "[.]")
        split(current, b, "[.]")
        for (i = 1; i <= 3; i++) {
            if (a[i] + 0 > b[i] + 0) exit 0
            if (a[i] + 0 < b[i] + 0) exit 1
        }
        exit 1
    }'
}

architecture() {
    local ident machine

    # Inspect the installed executable. uname reports "mips" for both byte orders.
    ident=$(hexdump -n 6 -e '6/1 "%02x"' "$1") || return 1
    machine=$(hexdump -s 18 -n 2 -e '2/1 "%02x"' "$1") || return 1
    case "$ident/$machine" in
        7f454c460201/b700) echo arm64 ;;
        7f454c460101/2800) echo arm7 ;;
        7f454c460201/3e00) echo amd64 ;;
        7f454c460101/0800) echo mipsel ;;
        7f454c460102/0008) echo mips ;;
        *) return 1 ;;
    esac
}

binary_version() {
    local version

    # Do not run downloaded code or binaries from removable storage as root.
    # An absent pidfile lets BusyBox probe an already running binary.
    version=$(start-stop-daemon -S -c crabserver:crabserver \
        -p "$runtime/version-probe" -x "$1" -- --version 9>&-) || return 1
    case "$version" in
        "CrabServer "*) version=${version#CrabServer } ;;
        *) return 1 ;;
    esac
    if [ "$lite" = 1 ]; then
        [ "${version%-lite}" != "$version" ] || return 1
        version=${version%-lite}
    fi
    valid_version "$version" || return 1
    echo "$version"
}

installation() {
    local name=CrabServer

    directory=$(uci -q get crabserver.main.directory) || return 1
    case "$directory" in
        /|*[!A-Za-z0-9._/-]*) return 1 ;;
        /*) ;;
        *) return 1 ;;
    esac
    [ "$(readlink -f "$directory")" = "$directory" ] || return 1
    binary=$directory/CrabServer
    [ -f "$binary" ] && [ -x "$binary" ] && [ ! -L "$binary" ] || return 1
    lite=$(uci -q get crabserver.main.lite || echo 0)
    case "$lite" in
        1) name=CrabServer-Lite ;;
        0) ;;
        *) return 1 ;;
    esac
    arch=$(architecture "$binary") || return 1
    current=$(binary_version "$binary") || return 1
    package=$name-openwrt-$arch.tar.gz
}

phase() {
    printf '%s\n' "$1" > "$runtime/next"
    mv -f "$runtime/next" "$runtime/phase"
}

fail() {
    error=$1
    exit 1
}

# One line, private to root. Data is parsed with read, never sourced as code.
read_offer() {
    tag=
    size=0
    digest=
    checksum=
    checked=0
    result=unknown
    [ -s "$runtime/offer" ] || return 0
    IFS=' ' read -r checked installed file tag size digest checksum < "$runtime/offer"
    if [ "$file" != "$package" ] ||
        { [ "$installed" != "$current" ] && [ "${tag#v}" != "$current" ]; }; then
        tag=
        size=0
        digest=
        checked=0
        return 0
    fi
    if ! newer "${tag#v}" "$current"; then
        result=current
    elif [ "$digest" = - ]; then
        result=pending
    else
        result=available
    fi
}

status() {
    local state=idle interval=$check_interval last=0 now remaining

    # jshn intentionally reads unset variables.
    set +u
    # shellcheck source=/dev/null
    . /usr/share/libubox/jshn.sh
    json_init
    if ! installation; then
        json_add_string phase unavailable
        json_dump
        return
    fi

    read_offer
    [ ! -s "$runtime/phase" ] || read -r state < "$runtime/phase"
    case "$state" in
        checking|downloading|verifying|waiting|quiet|installing)
            # If a process was killed, don't leave LuCI polling forever.
            if flock -n 9; then
                read -r state < "$runtime/phase"
                case "$state" in
                    checking|downloading|verifying|waiting|quiet|installing) state=interrupted ;;
                esac
            fi
            ;;
    esac
    [ ! -s "$runtime/attempt" ] || read -r last < "$runtime/attempt"
    if [ "$last" -gt "$checked" ] || [ "$result" = pending ] || [ "$state" = network ]; then
        interval=$retry_interval
    fi
    now=$(date +%s)
    remaining=$((last + interval - now))
    if [ "$now" -lt "$last" ] || [ "$remaining" -lt 0 ] || [ "$last" = 0 ]; then
        remaining=0
    fi
    json_add_string phase "$state"
    json_add_string current "$current"
    json_add_string arch "$arch"
    json_add_string result "$result"
    json_add_string tag "$tag"
    json_add_string digest "$digest"
    json_add_int size "$size"
    json_add_int checked "$checked"
    json_add_int next_check "$remaining"
    json_dump
}

fetch() {
    # BusyBox ash measures file limits in 512-byte blocks. Bound downloads on
    # systems with only uclient-fetch as well as those with curl.
    (
        ulimit -f "$((($3 + 511) / 512))"
        if command -v curl >/dev/null 2>&1; then
            curl -q -fsSL --proto '=https' --proto-redir '=https' --max-filesize "$3" \
                --connect-timeout 12 --max-time "$4" -A CrabServer-OpenWrt -o "$2" "$1"
        else
            uclient-fetch -q -Y off -T "$4" -U CrabServer-OpenWrt -O "$2" "$1"
        fi
    ) || return 1
    [ -s "$2" ] && [ "$(wc -c < "$2")" -le "$3" ]
}

attribute() {
    jsonfilter -i "$runtime/release.json" -e "$1"
}

asset() {
    attribute "@.assets[@.name=\"$1\" && @.state=\"uploaded\"].$2"
}

valid_digest() {
    case "$1" in
        sha256:*) ;;
        *) return 1 ;;
    esac
    case "${1#sha256:}" in
        *[!0-9a-f]*) return 1 ;;
    esac
    [ "${#1}" = 71 ]
}

check_release() {
    local now latest bytes archive_hash checksum_hash

    now=$(date +%s)
    echo "$now" > "$runtime/attempt"
    fetch "$api" "$runtime/release.json" 524288 30 || fail network
    [ "$(attribute '@.draft')" = false ] && [ "$(attribute '@.prerelease')" = false ] ||
        fail metadata
    latest=$(attribute '@.tag_name') || fail metadata
    valid_version "${latest#v}" || fail metadata
    bytes=0
    archive_hash=-
    checksum_hash=-
    if newer "${latest#v}" "$current"; then
        archive_hash=$(asset "$package" digest || true)
        checksum_hash=$(asset "$package.sha256" digest || true)
        if [ -z "$archive_hash" ] || [ -z "$checksum_hash" ]; then
            # A release can be public while its packages are still uploading.
            archive_hash=-
            checksum_hash=-
        else
            valid_digest "$archive_hash" && valid_digest "$checksum_hash" || fail metadata
            bytes=$(asset "$package" size) || fail metadata
            case "$bytes" in
                ''|0*|*[!0-9]*|?????????*) fail metadata ;;
            esac
            [ "$bytes" -le 33554432 ] || fail metadata
        fi
    fi
    printf '%s %s %s %s %s %s %s\n' "$now" "$current" "$package" "$latest" \
        "$bytes" "${archive_hash#sha256:}" "${checksum_hash#sha256:}" > "$runtime/offer.new"
    mv -f "$runtime/offer.new" "$runtime/offer"
}

matches_hash() {
    local actual
    actual=$(sha256sum "$1") || return 1
    [ "${actual%% *}" = "$2" ]
}

prepare_binary() {
    local url free space previous limit

    free=$(df -kP "$directory" | awk 'NR == 2 {print $4}')
    case "$free" in
        ''|*[!0-9]*) fail space ;;
    esac
    # Keep 2 MiB free and cap the decompressed binary at 48 MiB. The archive
    # and the replacement live on the same drive, never in the router's RAM.
    previous=$(wc -c < "$binary")
    space=$((free - (size + 1023) / 1024 - 2048))
    [ "$space" -ge "$(((previous + 1023) / 1024))" ] || fail space
    limit=49152
    [ "$space" -ge "$limit" ] || limit=$space
    work=$(mktemp -d "$directory/.crabserver-update.XXXXXX") || fail space
    url=$downloads/$tag/$package

    phase downloading
    fetch "$url.sha256" "$work/sum" 512 30 || fail network
    matches_hash "$work/sum" "$checksum" || fail integrity
    awk -v file="$package" -v hash="$digest" '
        NR == 1 && NF == 2 && $1 == hash && $2 == file { ok = 1 }
        END { exit !(NR == 1 && ok) }
    ' "$work/sum" || fail integrity
    fetch "$url" "$work/archive" "$size" 300 || fail network

    phase verifying
    [ "$(wc -c < "$work/archive")" -eq "$size" ] || fail integrity
    matches_hash "$work/archive" "$digest" || fail integrity
    # Only stream the executable to a file we own. Do not unpack paths or
    # execute scripts supplied by a release archive.
    (
        cd "$work" || exit 1
        ulimit -f "$((limit * 2))" || exit 1
        tar -xzOf archive ./CrabServer > candidate
    ) || fail archive
    rm -f "$work/archive"
    [ -s "$work/candidate" ] && [ "$(wc -c < "$work/candidate")" -le "$((limit * 1024))" ] ||
        fail archive
    [ "$(architecture "$work/candidate")" = "$arch" ] || fail incompatible
    chmod 711 "$work"
    chmod 755 "$work/candidate"
    [ "$(binary_version "$work/candidate")" = "${tag#v}" ] || fail incompatible
}

connections() {
    set -- /proc/net/tcp
    [ ! -r /proc/net/tcp6 ] || set -- "$@" /proc/net/tcp6
    awk -v port="$(printf ':%04X' "$port")" '
        toupper($2) ~ port "$" {
            if ($4 == "0A") listening = 1
            else if ($4 != "06" && $4 != "07") {
                connected = 1
                if ($5 != "00000000:00000000") busy = 1
            }
        }
        END {
            if (!listening) print "stopped"
            else if (busy) print "busy"
            else if (connected) print "connected"
            else print "idle"
        }
    ' "$@"
}

guest_readers() {
    local url host

    # Use only the running service's advertised LAN address. No credentials,
    # redirects from a public URL, or user-supplied hostnames.
    url=$("$service" webinfo | jsonfilter -e '@.player_address') || return 1
    host=${url#http://}
    host=${host%:*}
    [ "$url" = "http://$host:$port" ] || return 1
    case "$host" in
        *[!0-9.]*) return 1 ;;
        10.*|172.1[6-9].*|172.2[0-9].*|172.3[01].*|192.168.*) ;;
        *) return 1 ;;
    esac
    if command -v curl >/dev/null 2>&1; then
        curl -q --noproxy '*' -fs --max-time 3 --max-filesize 16384 "$url/version"
    else
        uclient-fetch -q -Y off -T 3 -O - "$url/version" | head -c 16384
    fi | jsonfilter -e '@.active_readers' 2>/dev/null
}

traffic() {
    local state

    state=$(connections) || return 1
    if [ "$state" = connected ]; then
        # A browser's idle keep-alive isn't a stream. On a login-only server
        # the count isn't public, so conservatively wait for disconnection.
        if [ "$(guest_readers)" = 0 ]; then
            state=idle
        else
            state=busy
        fi
    fi
    echo "$state"
}

wait_for_idle() {
    local quiet=0 remaining=1440 state=quiet

    [ "$running" = 1 ] || return 0
    phase quiet
    # Keep a quiet gap between Range requests. Give up after two hours, so
    # an old confirmation cannot cause a surprise restart much later.
    while [ "$remaining" -gt 0 ]; do
        [ ! -e "$runtime/cancel" ] || fail cancelled
        case "$(traffic)" in
            idle)
                [ "$quiet" -lt 2 ] || return 0
                quiet=$((quiet + 1))
                ;;
            busy)
                quiet=0
                if [ "$state" != waiting ]; then
                    state=waiting
                    phase waiting
                fi
                ;;
            *) fail changed ;;
        esac
        sleep 5
        remaining=$((remaining - 1))
    done
    fail busy
}

service_state() {
    if "$service" running; then
        echo 1
    else
        echo 0
    fi
}

healthy() {
    local pid

    "$service" running || return 1
    for pid in $(pidof CrabServer); do
        [ "/proc/$pid/exe" -ef "$binary" ] || continue
        if netstat -lntp 2>/dev/null | awk -v port="$port" -v pid="$pid" '
            $4 ~ ":" port "$" && $6 == "LISTEN" && $7 ~ "^" pid "/" { ok = 1 }
            END { exit !ok }
        '; then
            return 0
        fi
    done
    return 1
}

restart_and_verify() {
    local attempts=30

    # A daemon started directly from an init script must never inherit our lock.
    "$service" restart 9>&- || return 1
    while [ "$attempts" -gt 0 ]; do
        if healthy; then
            sleep 2
            healthy && return 0
        fi
        sleep 1
        attempts=$((attempts - 1))
    done
    return 1
}

unchanged() {
    local pending
    pending=$(uci changes crabserver) || return 1
    [ -z "$pending" ] && [ "$(sha256sum "$config")" = "$configuration" ] &&
        [ "$(service_state)" = "$running" ] && matches_hash "$binary" "$original"
}

install_release() {
    local expected configuration original

    read_offer
    [ "$result" = available ] || fail changed
    expected="$tag $size $digest $checksum"
    configuration=$(sha256sum "$config") || fail changed
    port=$(uci -q get crabserver.main.port || echo 8090)
    case "$port" in
        ''|0*|*[!0-9]*|??????*) fail changed ;;
    esac
    [ "$port" -le 65535 ] || fail changed
    running=$(service_state)
    original=$(sha256sum "$binary")
    original=${original%% *}
    unchanged || fail changed
    if [ "$running" = 1 ]; then
        healthy || fail changed
        if [ "$(traffic)" != idle ]; then
            wait_for_idle
        fi
    fi

    # Pin both the tag and the exact assets the user was offered. A different
    # release (including a re-upload of the same version) needs a new click.
    [ ! -e "$runtime/cancel" ] || fail cancelled
    phase checking
    check_release
    read_offer
    [ "$result" = available ] && [ "$expected" = "$tag $size $digest $checksum" ] ||
        fail changed
    unchanged || fail changed
    prepare_binary
    wait_for_idle
    unchanged || fail changed
    [ ! -e "$runtime/cancel" ] || fail cancelled

    phase installing
    if ! ln "$binary" "$work/previous" 2>/dev/null; then
        cp -p "$binary" "$work/previous" || fail space
    fi
    matches_hash "$work/previous" "$original" || fail changed
    if [ "$running" = 1 ]; then
        [ "$(traffic)" = idle ] || fail busy
    fi
    rollback=1
    mv -f "$work/candidate" "$binary" || fail replace
    if [ "$running" = 1 ]; then
        restart_and_verify || fail restart
    fi
    rollback=0
    phase updated
}

finish() {
    local code=$1

    trap - EXIT INT TERM
    set +e
    if [ "$rollback" = 1 ]; then
        if ! mv -f "$work/previous" "$binary"; then
            logger -t crabserver "Recovery copy kept in $work/previous"
            work=
            error=recovery
        elif [ "$running" = 0 ] || restart_and_verify; then
            error=restored
        else
            error=stopped
        fi
    fi
    [ -z "$work" ] || rm -rf "$work"
    rm -f "$runtime/release.json" "$runtime/offer.new" "$runtime/cancel"
    if [ "$code" -ne 0 ]; then
        phase "$error"
        logger -t crabserver "OpenWrt update: $error"
    fi
    exit "$code"
}

worker() {
    work=
    rollback=0
    error=interrupted
    trap '' HUP
    trap 'finish $?' EXIT
    trap 'exit 1' INT TERM
    if [ "$1" = check ]; then
        check_release
        phase idle
    else
        install_release
    fi
    exit 0
}

main() {
    [ "$#" = 1 ] && [ "$(id -u)" = 0 ] || exit 1
    mkdir -p "$runtime"
    exec 9>"$runtime/lock"
    case "$1" in
        status) status ;;
        check|install)
            # The worker inherits fd 9. Return to rpcd immediately; the job must
            # survive a closed tab and cannot run twice or race a second check.
            flock -n 9 || exit 1
            installation || exit 1
            if [ "$1" = install ]; then
                read_offer
                [ "$result" = available ] || exit 1
            fi
            rm -f "$runtime/cancel"
            phase checking
            # Close rpcd's pipes before forking. With function redirections ash
            # can retain a copy in the child, making file.exec time out.
            exec </dev/null >/dev/null 2>&1
            worker "$1" &
            ;;
        cancel)
            case "$(cat "$runtime/phase")" in
                waiting|quiet) ;;
                *) exit 1 ;;
            esac
            : > "$runtime/cancel"
            ;;
        *) exit 1 ;;
    esac
}

main "$@"

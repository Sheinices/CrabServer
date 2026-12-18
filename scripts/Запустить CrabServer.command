#!/bin/zsh
set -eu
umask 077

cd -- "${0:A:h}"
export PATH="/opt/homebrew/bin:/usr/local/bin:$PATH"
# The executable applies the same network defaults for Finder and direct launches.
export CRAB_PATH="${CRAB_PATH:-$HOME/Library/Application Support/CrabServer}"
port="${CRAB_PORT:-8090}"
dashboard="http://127.0.0.1:$port"

if [[ ! -x ./CrabServer ]]; then
    print -u2 'Положите этот файл рядом с программой CrabServer из архива для Mac.'
    exit 1
fi

if (( $# == 0 )) && [[ -z "${CRAB_GST:-}" && -z "${CRAB_HLS:-}" && -x ./crabserver-gst ]]; then
    if ./crabserver-gst --check >/dev/null 2>&1; then
        export CRAB_GST=true
    fi
fi

if (( $# == 0 )) && [[ -t 1 ]]; then
    current=$(curl -q --noproxy '*' --max-time 2 -fsS "$dashboard/version" 2>/dev/null || true)
    if [[ "$current" == *'"name":"CrabServer"'* ]]; then
        print "CrabServer уже работает. Панель управления — $dashboard"
        open "$dashboard"
        exit 0
    fi
    print 'Не закрывайте это окно во время просмотра. Для остановки нажмите Control+C.'
    set -- --ui
fi
exec ./CrabServer "$@"

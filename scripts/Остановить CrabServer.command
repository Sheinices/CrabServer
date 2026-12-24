#!/bin/zsh
set -eu

port="${CRAB_PORT:-8090}"
if [[ "$port" != <1-65535> ]]; then
    print -u2 'Укажите номер порта CrabServer от 1 до 65535.'
    exit 1
fi

dashboard="http://127.0.0.1:$port"
local_request() {
    local route="$1"
    shift
    /usr/bin/curl -q --noproxy '*' --max-time 3 -fsS "$@" "$dashboard/$route"
}

current=$(local_request version 2>/dev/null || true)
if [[ "$current" != *'"name":"CrabServer"'* ]]; then
    print -u2 "CrabServer не ответил по адресу $dashboard. Если включена защита, нажмите Control+C в окне сервера."
    exit 1
fi

if ! local_request shutdown -H 'Content-Type: application/json' --data '{"confirm":true}'; then
    print -u2 'Не удалось остановить сервер. Нажмите Control+C в окне, где он запущен.'
    exit 1
fi

for attempt in {1..50}; do
    if ! local_request version >/dev/null 2>&1; then
        print 'CrabServer остановлен.'
        exit 0
    fi
    sleep 0.1
done
print -u2 'Сервер ещё отвечает. Проверьте окно CrabServer.'
exit 1

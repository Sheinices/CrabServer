#!/bin/sh
# shellcheck shell=busybox
set -e

cd -P "$(dirname "$0")"
resources=/www/luci-static/resources
menus=/usr/share/luci/menu.d
acls=/usr/share/rpcd/acl.d

if [ ! -f "$resources/luci.js" ] || [ ! -d "$menus" ] || [ ! -d "$acls" ]; then
    echo "LuCI не найдена. После её установки выполните sh ./luci/install.sh."
    exit 0
fi
if [ "$(id -u)" != 0 ] || ! grep -q '^webinfo()' /etc/init.d/crabserver; then
    echo "Нужны права root и служба CrabServer с поддержкой LuCI." >&2
    exit 1
fi

umask 022
mkdir -p "$resources/view" /usr/libexec
view=$resources/view/crabserver.js
acl=$acls/luci-app-crabserver.json
menu=$menus/luci-app-crabserver.json
updater=/usr/libexec/crabserver-update
for target in "$view" "$acl" "$menu" "$updater"; do
    if [ -L "$target" ] || { [ -e "$target" ] && ! grep -q 'luci-app-crabserver' "$target"; }; then
        echo "Не удалось установить раздел LuCI. Проверьте файл $target." >&2
        exit 1
    fi
done

install_file() {
    temporary=$(mktemp "$2.XXXXXX")
    trap 'rm -f "$temporary"' EXIT
    cp "$1" "$temporary"
    chmod "${3:-644}" "$temporary"
    mv -f "$temporary" "$2"
    trap - EXIT
}

install_file ../update.sh "$updater" 755
install_file acl.json "$acl"
install_file crabserver.js "$view"
install_file menu.json "$menu"
echo "Раздел LuCI установлен. Выйдите и снова войдите в LuCI, затем откройте «Службы → CrabServer»."
echo "LuCI проверит обновления при открытии раздела. Установка только по вашему подтверждению."

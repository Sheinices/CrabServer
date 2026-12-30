# Подготовка выпуска CrabServer

## Выпуск с GitHub

1. Отправьте изменения в `main`.
2. Откройте [Releases → Draft a new release](https://github.com/Sheinices/CrabServer/releases/new).
   В поле **Choose a tag** создайте новый тег с номером выше предыдущего,
   например `v0.2.4` после `v0.2.3`. Подойдёт и `0.2.4`. Выберите `main`
   в поле **Target**. Номер берётся из тега. Заголовок можно написать любой.
3. Нажмите **Publish release**. Дождитесь задания **publish**
   в [CrabServer release](https://github.com/Sheinices/CrabServer/actions/workflows/release.yml).
   В **Assets** появятся архивы, контрольные суммы и `updates.json`.

Достаточно и одного `git push origin vX.Y.Z` с заранее созданным тегом.
В этом случае Actions создаст выпуск после успешной сборки. Если для одного
тега GitHub отправит два события, второй запуск пропустит сборку уже
опубликованного комплекта. Для намеренной пересборки выберите **Run workflow**
и укажите существующий тег.

## Проверка до публикации

Чтобы проверить будущий номер до публикации, в **Run workflow** выберите
ветку, введите планируемый тег и включите **Check version and prepare sources
only**. Actions проверит версию и соберёт исходники и документацию в
**Artifacts**. Создания тега, подписи APK и публикации при этой проверке нет.

Чтобы проверить все платформы, выберите **Build all packages from the selected
branch**. В этом режиме Actions берёт исходники из выбранной ветки, проверяет
архивы и восемь неподписанных APK. Задания **sign** и **publish** пропускаются.
Тег создавать не нужно. Если выбраны обе проверки, выполняется полная сборка.

В новых выпусках собираются Windows x64 и x86, macOS для Apple Silicon и Intel,
Linux x86-64, ARM64 и ARMv7. Модуль GStreamer включён в 64-битные архивы.
Для OpenWrt собираются обычная и Lite-версии под ARM64, ARMv7, x86-64,
MIPSel и MIPS. В выпуск попадают десять архивов, мастер
`CrabServer-install-openwrt.sh`, файл запуска с Mac и контрольные суммы. При пересборке
старого тега без мастера задания OpenWrt пропускаются.
Контрольные суммы MinGW-библиотек для линковки лежат в `scripts/windows-gst.sha256`.
В Windows устанавливайте библиотеки GStreamer отдельно.

Для модулей Android обновляйте `CRABPLAY_COMMIT` после отправки изменений
CrabPlay в GitHub. Один коммит определяет упаковку и проверку перед подписью.
При ручной пересборке старых тегов с тремя ABI используется прежний коммит.

Actions подставляет версию в копию исходников, обновляет руководство
и рассчитывает `versionCode` модуля Android. Все платформы собираются из
одного архива `CrabServer-source.tar.gz`. Для повторной локальной сборки
с этим же номером скачайте именно его из **Assets**. Ветка `main`, тег
и стандартные архивы GitHub **Source code** остаются без изменений.
Номера клиента CrabPlay и ffprobe независимы от версии сервера.

## Указать версию для локальной сборки

Этот шаг нужен, только если хотите изменить рабочие файлы на компьютере.
Подготовьте [инструменты сборки руководства](../docs/rust.md#автономное-руководство).
Замените `X.Y.Z` на номер выпуска.

```sh
python3 scripts/version.py X.Y.Z
```

Скрипт синхронизирует версии сервера, мобильной библиотеки и модуля
GStreamer в трёх `Cargo.toml` и трёх `Cargo.lock`. Он также обновит
примеры в статьях, `versionCode` модуля Android и встроенное руководство.
Зависимости, версии CrabPlay и ffprobe останутся прежними.

Чтобы проверить текущую версию без записи, выполните
`python3 scripts/version.py --check`. Для проверки конкретного тега
передайте его дополнительным аргументом в формате `--check vX.Y.Z`.

Команда `python3 scripts/version.py --android-code vX.Y.Z` выводит только
`versionCode` для сборки Android. Для версий `v0.2.3` и `v0.2.4` это `3` и `4`.
Два последних компонента версии должны быть в диапазоне от 0 до 999.
Скрипт сам не создаёт теги и не публикует файлы.

## Как узнать запущенную версию

В [HTTP API](../docs/api.md) используйте поле `version` ответа `GET /version`
или заголовок `X-CrabServer-Version` ответа `GET /echo`. Число `1.2` в начале
тела ответа для VoKino обозначает совместимость с протоколом плеера.
Его не меняют при выпуске новой версии.

## Сборка для OpenWrt

Задание `openwrt` в `packages.yml` выполняется как при полном выпуске,
так и при **Build all packages from the selected branch**. Для каждого
варианта проверяются архитектура ELF, статическая линковка, файлы LuCI,
SHA-256 и запуск `CrabServer --version` на x86-64 или через QEMU.
Режим предварительного просмотра исходников пропускает сборку пакетов.

Для кросс-компиляции на macOS или Linux нужны Python 3, Rust с Cargo,
Zig, cargo-zigbuild и `llvm-readelf` или `readelf` в PATH. Проверено
с Rust 1.94.0, Zig 0.16.0, cargo-zigbuild 0.22.3 и LLVM 21.1.8.
В каталоге проекта выполните

```sh
rustup target add aarch64-unknown-linux-musl armv7-unknown-linux-musleabihf x86_64-unknown-linux-musl
python3 scripts/package-openwrt.py
```

Для одного варианта добавьте `--arch arm64`, `--arch arm7` или `--arch amd64`.
Скрипт собирает сервер без стандартного набора дополнительных функций,
проверяет архитектуру и статическую линковку, затем пишет в `dist/` архивы
`CrabServer-openwrt-*.tar.gz` и контрольные суммы SHA-256. Если в окружении
нет `CARGO_TARGET_DIR`, промежуточные файлы попадут в `target/openwrt/`.
В каждом архиве есть [инструкция по установке](openwrt/OPENWRT.md).
При упаковке в `dist/` также появятся мастер `CrabServer-install-openwrt.sh`,
файл `CrabServer-install-openwrt.command` и их SHA-256. Для запуска с Mac
положите в отдельную папку оба скрипта, один архив и соответствующие суммы.
В ней выполните `sh ./CrabServer-install-openwrt.command 192.168.2.1`,
подставив адрес своего роутера.

Оба профиля включают раздел **Службы → CrabServer** для LuCI. При установке
мастер печатает адрес из настроек LAN, а `setup.sh` устанавливает файлы из
[`openwrt/luci/`](openwrt/luci/), если LuCI доступна. Команда
`/etc/init.d/crabserver address` выводит адрес для следующего запуска,
а `webinfo` сообщает LuCI состояние службы и действующий адрес из procd.
Скрипт [update.sh](openwrt/update.sh) устанавливается в
`/usr/libexec/crabserver-update` вместе с LuCI. Он принимает только
`status`, `check`, `install` и `cancel`. Проверка читает сведения о выпуске.
Установка отдельным действием сверяет версию, архитектуру, профиль и SHA-256,
ждёт завершения просмотра и при ошибке запуска возвращает прежний файл.
Проверки на временной установке без сети выполняются командой
`python3 -m unittest discover -s scripts -p 'test_openwrt*.py'`.

Для MIPS32r2 нужны Git, Zig, `llvm-ar` и Rust nightly с исходниками
стандартной библиотеки. Варианты MIPS собираются отдельно

```sh
rustup toolchain install nightly-2026-03-03 --profile minimal --component rust-src
RUSTUP_TOOLCHAIN=nightly-2026-03-03 python3 scripts/package-openwrt.py --arch mipsel
RUSTUP_TOOLCHAIN=nightly-2026-03-03 python3 scripts/package-openwrt.py --arch mips
```

Для этих целей нет штатного `AtomicU64`. Скрипт копирует исходники и три
библиотеки из зафиксированного графа Cargo во временную папку, применяет
[`mips.patch`](openwrt/mips.patch) и собирает стандартную библиотеку вместе
с сервером. Патч затрагивает только эту копию. При обновлении зависимостей
сверьте версии в `openwrt/mips.py` и повторно проверьте патч.

### CrabServer Lite

Для Xiaomi Mi Router AC2100 и других устройств `mipsel_24kc` используйте
профиль Lite с общим кэшем до 8 МиБ, двумя чтениями, компактной панелью
и отдельными случайными ключами. Требования к инструментам те же, что для MIPS.

```sh
RUSTUP_TOOLCHAIN=nightly-2026-03-03 python3 scripts/package-openwrt.py --arch mipsel --lite
```

Файл `dist/CrabServer-Lite-openwrt-mipsel.tar.gz` содержит статическую программу,
службу procd и [инструкцию](openwrt/LITE.md). В локальную команду для любой
из пяти архитектур добавьте `--lite`, чтобы выбрать этот профиль. Для проверки
Lite на машине разработчика выполните

```sh
cargo test --locked --no-default-features --features router-lite --lib --bin crabserver --test router_lite
```

Тесты `router_lite` создают собственные временные каталоги и локальный пир.
Они проверяют авторизацию, лимиты, передачу единственного места предзагрузки
плееру, HTTP Range и освобождение кэша.

## Сборка для iOS и tvOS

На Mac с [настроенными Xcode и Rust](../docs/apple.md#сборка-из-исходников) выполните
`python3 scripts/package-apple.py --both`. Команда соберёт четыре библиотеки
ARM64 для устройств и симуляторов, проверит их линковку со Swift и создаст
в `dist/` два архива с интерфейсами CrabServerKit и TSBridge.

В GitHub Actions четыре цели Rust собираются параллельно на отдельных Mac.
Итоговое задание загружает их в `target/apple-slices/<цель>/libcrabserver_kit.a`
и запускает `python3 scripts/package-apple.py --from-slices target/apple-slices --both`.
Если не прошла только упаковка, повторите неудавшиеся задания, пока хранятся
промежуточные библиотеки. Срок их хранения составляет один день.

## Изменения мастера Linux

После правок `scripts/install.py` обновите значение `installer_sha256`
в `scripts/install.sh` по результату `shasum -a 256 scripts/install.py`.
Проверка `python3 -m unittest discover -s scripts -p 'test_install*.py'`
сверяет эту сумму, переводы, параметры запуска и действия по обслуживанию.
При обычной смене версии мастера менять не требуется.

В описании релиза и инструкциях для Android используйте
[страницу последнего выпуска CrabPlay](https://github.com/Sheinices/CrabPlay/releases/latest).
Установочные файлы клиента публикуются отдельно от модулей сервера.

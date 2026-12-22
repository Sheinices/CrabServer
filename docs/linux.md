# Linux и домашний сервер

[Все руководства](README.md) · [Мастер установки](install.md) · [Служба systemd](#запуск-при-загрузке-системы) · [GStreamer](#gstreamer-на-linux) · [Docker](docker.md)

На компьютере с Linux можно запускать CrabServer из терминала. Для сервера
без экрана удобнее служба systemd. Ниже приведены команды для Debian и Ubuntu.
На NAS без доступа к systemd используйте [Docker Compose](docker.md), если
устройство поддерживает контейнеры.

Откройте **О сервере → Проверить обновления → Обновить сервер**.
При [запуске из терминала](administration.md#через-веб-панель) нужна
запись в папку программы. Для службы systemd или контейнера Docker
из мастера см. [обновление из панели](install.md#обновление-из-панели).

## Распаковка

Выполните `uname -m` на устройстве, **где будет работать сервер**.

| Результат | Архив |
| --- | --- |
| `x86_64` | `CrabServer-linux-amd64.tar.gz` |
| `aarch64` или `arm64` | `CrabServer-linux-arm64.tar.gz` |
| `armv7l` или `armv8l` | `CrabServer-linux-arm7.tar.gz` (ARMv7, armhf) |

Если на ARM64 установлена 32-битная система (`getconf LONG_BIT` выводит `32`),
выберите `arm7`. Для ARMv5 и ARMv6 эта сборка не подходит.
Установите сертификаты для исходящих HTTPS-соединений и утилиту `curl`.

```sh
sudo apt update
sudo apt install ca-certificates curl
```

Для [анализа дорожек в CrabIndex](api.md#поток-и-дорожки) выполните
`sudo apt install ffmpeg`. В пакет входит `ffprobe`. После запуска CrabServer
команда `curl -fsS http://127.0.0.1:8090/ffp/status` должна вернуть
`{"available":true}`.

В папке с архивом задайте его имя. Для ARM замените `amd64` на `arm64` или `arm7`.
Если рядом лежит опубликованный файл `.sha256`, сначала выполните проверку
и продолжайте только при совпадении суммы.

```sh
archive=CrabServer-linux-amd64.tar.gz
sha256sum -c "$archive.sha256"
```

Распакуйте архив в отдельную папку и перейдите в неё.

```sh
mkdir -p crabserver-bin
tar -xzf "$archive" -C crabserver-bin
cd crabserver-bin
./CrabServer --version
```

## Запуск из терминала

Для просмотра только на этом компьютере выполните от обычного пользователя

```sh
./CrabServer --ip 127.0.0.1 --path "$HOME/.local/share/crabserver"
```

Откройте [панель](http://127.0.0.1:8090/) или выполните из второго терминала
`curl -fsS http://127.0.0.1:8090/echo`. В ответе будет имя и версия сервера.
Для остановки нажмите **Ctrl+C**.

Для телевизора на Linux с рабочим столом достаточно убрать `--ip 127.0.0.1`.
При запуске через SSH или без графической среды включите сеть явно.
Остановите предыдущий запуск и выполните

```sh
./CrabServer --lan --path "$HOME/.local/share/crabserver"
```

Передайте плееру [сетевой адрес компьютера](usage.md). Для работы постоянно
можно сразу перейти к службе. У неё свой каталог данных. Если библиотека
в домашней папке уже заполнена, [восстановите её из копии](administration.md)
с владельцем `crabserver`.

## Запуск при загрузке системы

Инструкция рассчитана на новую установку. Сначала остановите ручной запуск.
Выполните команды из папки с распакованным `CrabServer`.

### 1. Установите программу

```sh
sudo install -d -m 0755 /opt/crabserver
sudo install -m 0755 ./CrabServer /opt/crabserver/CrabServer
sudo useradd --system --user-group --home-dir /var/lib/crabserver \
    --shell /usr/sbin/nologin crabserver
```

Пользователь нужен один раз. Если уже создали его для службы,
при обновлении повторять `useradd` не нужно.

### 2. Создайте службу

Сохраните следующий текст в `/etc/systemd/system/crabserver.service`,
например через `sudoedit /etc/systemd/system/crabserver.service`. Готовый
файл есть в `examples/linux/crabserver.service` в архиве документации.

```ini
[Unit]
Description=CrabServer
Wants=network-online.target
After=network-online.target

[Service]
Type=simple
User=crabserver
Group=crabserver
StateDirectory=crabserver
StateDirectoryMode=0700
WorkingDirectory=/var/lib/crabserver
EnvironmentFile=-/etc/default/crabserver
ExecStart=/opt/crabserver/CrabServer --path /var/lib/crabserver
Restart=on-failure
RestartSec=5s
UMask=0077
NoNewPrivileges=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
```

При старте [systemd создаст каталог данных](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html#StateDirectory=)
`/var/lib/crabserver` с доступом для пользователя службы. Файл окружения
необязателен. Без него сервер принимает подключения на `127.0.0.1:8090`.

### 3. Запустите и откройте панель

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now crabserver
systemctl status crabserver --no-pager
curl --retry 5 --retry-connrefused --retry-delay 1 -fsS http://127.0.0.1:8090/echo
```

Ожидаемое состояние службы — `active (running)`. При первом запуске дайте
программе несколько секунд. Для удалённого управления по SSH выполните
**на своём компьютере** команду ниже, заменив пользователя и адрес сервера.

```sh
ssh -N -L 127.0.0.1:18090:127.0.0.1:8090 user@192.168.1.25
```

Оставьте соединение открытым и перейдите в браузере на
[127.0.0.1:18090](http://127.0.0.1:18090/). Туннель подходит и для VPS.
Порт 8090 на внешнем интерфейсе открывать не требуется.
После работы закройте туннель сочетанием **Ctrl+C**.

### 4. Подключите устройства дома

Этот шаг нужен для плееров в доверенной локальной сети. Для VPS используйте
[внешний адрес с HTTPS](install.md#внешний-адрес-vps) или локальный режим с туннелем SSH.

Откройте файл командой `sudoedit /etc/default/crabserver`. Используйте
настройки из `examples/linux/crabserver.env.example` или скопируйте их отсюда.

```ini
CRAB_LAN=true
CRAB_PORT=8090
CRAB_MEMORY_MIB=128
```

Примените изменения и посмотрите, на каких адресах запустился сервер.

```sh
sudo systemctl restart crabserver
sudo journalctl -u crabserver -n 40 --no-pager
```

С телефона в той же сети откройте `http://192.168.1.25:8090/echo`, подставив
IP сервера. Для плеера уберите `/echo`. При нескольких интерфейсах можно
явно задать `CRAB_IP=127.0.0.1,192.168.1.25`. Разрешайте входящие подключения
к порту TCP только из нужной сети. [Настройка пароля и HTTPS](access.md).

## GStreamer на Linux

В архивах для x86-64 и ARM64 рядом с сервером лежит `crabserver-gst`.
На ARMv7 доступны прямой поток и HLS через внешний FFmpeg.
Для `crabserver-gst` нужны glibc 2.36+ и GStreamer 1.22+.
В Debian 12 из папки с модулем выполните

```sh
sudo apt install gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
    gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav
./crabserver-gst --check
```

Если проверка вернула сведения о модулях, для службы установите файл
рядом с сервером.

```sh
sudo install -m 0755 ./crabserver-gst /opt/crabserver/crabserver-gst
```

Добавьте строку `CRAB_GST=true` в `/etc/default/crabserver` и выполните
`sudo systemctl restart crabserver`. Для запуска из терминала достаточно
добавить `--gst` к команде запуска. Состояние доступно по `/gst/echo`.

Если в архиве нет модуля, его можно [собрать отдельно](gstreamer.md#сборка-из-исходников).
Ещё один вариант HLS — установить `ffmpeg` с `ffprobe`, libx264 и AAC,
выбрать `CRAB_HLS=true` и убрать `CRAB_GST=true`. Этот режим перекодирует видео.
[Как сохранить оригинальное разрешение](gstreamer.md).

## Управление службой

Если вы использовали мастер, откройте [команды обслуживания](install.md#обслуживание-сервера)
или [English instructions](install.md#english). Там есть проверка обновлений,
откат, удаление и смена пользователя службы.

| Задача | Команда |
| --- | --- |
| Вывести последние сообщения | `sudo journalctl -u crabserver -n 100 --no-pager` |
| Смотреть журнал в реальном времени | `sudo journalctl -u crabserver -f` |
| Остановить до следующего запуска | `sudo systemctl stop crabserver` |
| Включить снова | `sudo systemctl start crabserver` |
| Отключить запуск при загрузке и остановить | `sudo systemctl disable --now crabserver` |

После изменения файла службы выполните `sudo systemctl daemon-reload`
и `sudo systemctl restart crabserver`. После изменения только файла окружения
достаточно перезапуска. [Обновление и резервная копия](administration.md).

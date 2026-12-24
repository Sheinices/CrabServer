# Команды установки

[Все руководства](README.md) · [Linux](#linux) · [VPS](#внешний-адрес-vps) · [Обслуживание](#обслуживание-сервера) · [English](#english) · [Windows](#windows) · [Mac](#macos) · [Телефон и ТВ](#телефон-и-телевизор)

## Linux

Для x86-64, ARM64 и ARMv7 команда одинакова. Выполните её на машине, где нужен
сервер. На Debian и Ubuntu нужны Python 3.9 или новее, `curl`, сертификаты
и `sha256sum`. Если пакетов нет, установите их командой
`sudo apt update && sudo apt install python3 curl ca-certificates coreutils`.
В сеансе root уберите `sudo` из команд установки пакетов.

Самый короткий способ открыть мастер в терминале

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh
```

[Скрипт запуска](https://github.com/Sheinices/CrabServer/blob/main/scripts/install.sh)
скачивает [мастер](https://github.com/Sheinices/CrabServer/blob/main/scripts/install.py)
с GitHub, сверяет его со встроенной суммой SHA-256 и запрашивает права
через `sudo`, если они нужны. Можно заранее изучить оба файла.

Первый вопрос — **Язык / Language**. Нажмите Enter для русского языка
или введите **2** для английского. Чтобы пропустить этот вопрос, передайте
`--lang ru` или `--lang en` после `sh -s --`. Язык мастера не меняет
настройки веб-панели. Сообщения apt, systemd и Docker зависят от системы.

Для [обслуживания сервера](#обслуживание-сервера) используйте мастер из
ветки `main` по команде выше. Он работает и с ранее установленным сервером.

### Запуск из GitHub Releases

Чтобы взять мастер из выпуска, выполните вместо короткой команды этот
блок. При работе от root уберите `sudo` перед `python3`.

```sh
(
  set -e
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  cd "$tmp"
  url=https://github.com/Sheinices/CrabServer/releases/latest/download
  curl -fsSLO "$url/CrabServer-install.py"
  curl -fsSLO "$url/CrabServer-install.py.sha256"
  sha256sum -c CrabServer-install.py.sha256
  sudo python3 -I CrabServer-install.py
)
```

Блок скачивает мастер и проверяет его SHA-256 во временной папке. Для
проверки содержимого до запуска можно [скачать мастер](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-install.py)
отдельно. В старом выпуске могут отсутствовать новые команды мастера.
Проверьте их через `python3 -I CrabServer-install.py --help`.
Сам сервер загружается из стабильного выпуска с архивом для вашей
архитектуры и контрольной суммой. Rust для этого не понадобится.

### Что выбрать в мастере

1. **Способ запуска.** Для службы Debian или Ubuntu выберите **1 — systemd**.
   Для контейнера выберите **2 — Docker Compose**. Заранее установите
   [Docker Engine и Compose](https://docs.docker.com/compose/install/).
   Мастер собирает локальный образ с готовой программой.
2. **Действие.** При первом запуске выберите установку. Для уже установленной
   службы можно проверить обновления, обновить программу, изменить параметры,
   выполнить откат или удалить программу. У systemd можно сменить пользователя.
3. **Адрес, порт и кэш.** Для доступа только с этого компьютера или через
   [туннель SSH](linux.md#3-запустите-и-откройте-панель) оставьте локальный
   режим. Для телевизора дома выберите IP домашней сети. Для прямого подключения
   извне выберите [внешний адрес VPS](#внешний-адрес-vps).
   По умолчанию порт `8090`, кэш 128 МиБ.
4. **Видео.** Для плеера с поддержкой исходного формата подойдёт прямой поток.
   Для HLS с выбором звука и передачей исходного 4K выберите
   [GStreamer](gstreamer.md). Для HLS с перекодированием доступен FFmpeg.
   На ARMv7 мастер предложит прямой поток и FFmpeg.
   Для GStreamer нужны glibc 2.36+ и GStreamer 1.22+ (Debian 12+, Ubuntu 24.04+
   или образ мастера). Дополнительные пакеты устанавливаются через apt.
   Во всех режимах мастер устанавливает пакет `ffmpeg` для анализа дорожек
   через `ffprobe`. Включать HLS для CrabIndex не требуется.
5. **Вход.** На VPS логин и пароль обязательны. На домашнем сервере
   можно подключиться без них из доверенной сети. Для управления WAF
   и другими функциями администратора в Docker включите вход. Мастер
   скрывает пароль при вводе. Начиная с 0.3.0 он записывает хеш Argon2id.
   Для телевизора [выпустите отдельный ключ](access.md#как-подключить-телевизор).

6. **Автозапуск и подтверждение.** Проверьте сводку и подтвердите запуск.
   Enter принимает значение в скобках. В последнем вопросе Enter отменяет
   изменения. После проверки мастер покажет адрес панели.

### Внешний адрес VPS

При новой установке выберите **VPS · внешний адрес, HTTPS и пароль** в
вопросе о подключении. Если служба уже работает только на `127.0.0.1`,
измените адрес без переустановки. Для systemd выполните на сервере

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --lang ru --backend systemd --configure
```

Для контейнера замените `--backend systemd` на `--backend docker`.

Выберите **VPS**. В ответ на вопрос **Установить сертификат на CrabServer?**
выберите один из трёх режимов. Если мастер не нашёл сетевой интерфейс
для прямого подключения, можно использовать домен через прокси.

#### Да, Let's Encrypt для IP с автопродлением

1. Выберите IP сетевого интерфейса и укажите публичный IPv4 или IPv6.
   Если сервер за NAT, укажите внешний IP и направьте на сервер TCP 80
   и выбранный порт HTTPS, например `8091`. Проверьте сетевые правила
   провайдера и файрвол сервера. Мастер не меняет их.
2. Для проверки владения IP выберите свободный TCP 80 или каталог сайта
   (webroot). Во втором случае веб-сервер должен отдавать файлы из
   `<каталог>/.well-known/acme-challenge/` по HTTP для этого IP. Проверка
   должна проходить и при каждом продлении.
3. Подтвердите условия Let's Encrypt, если согласны с ними. IP попадёт
   в открытый журнал сертификатов. Нужны systemd на хосте и Certbot 5.4+
   с поддержкой IP. Если подходящей версии нет, мастер предложит установить
   её в отдельное окружение Python. Это относится и к Docker Compose.
4. Укажите порт HTTPS, задайте пароль и подтвердите изменения. Скопируйте
   адрес из итогового сообщения. Откройте его с устройства в другой сети.
   Локальная проверка мастера не может подтвердить доступ через файрвол
   провайдера.

[Сертификат Let's Encrypt на IP](https://letsencrypt.org/2026/03/11/shorter-certs-certbot)
действует примерно шесть дней. Таймер проверяет продление трижды в сутки.
Сервер подхватит обновлённый сертификат в течение минуты. Проверьте таймер
и результат последней попытки продления

```sh
sudo systemctl list-timers --all 'crabserver-acme-*'
sudo journalctl -u crabserver-acme-systemd.service -n 40 --no-pager
```

Для Docker замените имя службы на `crabserver-acme-docker.service`.
Файл `crabserver-acme.pem` в папке данных включает закрытый ключ. Не
передавайте его клиентам. Мастер хранит параметры продления отдельно,
в `/var/lib/crabserver-acme-systemd` или `/var/lib/crabserver-acme-docker`.

#### Нет, подключу домен через обратный прокси

Порт HTTP останется на `127.0.0.1`. Укажите домен без `https://`, порта
и пути или оставьте поле пустым и задайте его позже с `--configure`.
Настройте DNS, сертификат домена и HTTPS на прокси. Откройте для клиентов
порт прокси. Порт CrabServer не публикуйте. Для журнала запросов можно
задать один доверенный IP прокси, если тот заменяет `X-Real-IP`.
[Пример nginx и настройка WAF](access.md#домен-через-обратный-прокси).

#### Локальный сертификат CrabServer

При первой установке мастер создаёт самоподписанный сертификат на год
с помощью `openssl`. За 30 дней до окончания срока CrabServer автоматически
[перевыпустит сертификат](access.md#обновление-сертификата). Это работает
и при запуске с уже истёкшим сертификатом мастера. Для существующей
установки достаточно обновить CrabServer.

Сверяйте отпечаток SHA-256 перед первым входом и после перевыпуска.
Браузер может показать предупреждение, а плеер — отказаться от подключения.
Для своего домена установите подходящие цепочку и ключ в
**Расширенные → Сертификат HTTPS** и следите за сроком их действия.

Во всех режимах проверьте [разрешённые адреса веб-плееров](access.md#веб-плееры).
Чтобы закрыть прямой доступ, повторите `--configure`, выберите локальный режим
и уберите разрешение внешнего порта в файрволе.

#### HTTP для плееров на порту HTTPS

При прямом подключении к VPS по IPv4 мастер спрашивает, как подключать
плееры. По умолчанию работает **Только HTTPS**. Если плеер отклоняет
самоподписанный сертификат, для проверки можно разрешить HTTP с одного
внешнего IPv4 плеера или с любого IPv4. Подтвердите выбор отдельно.
Оба протокола используют один TCP-порт. Например, для панели оставьте
`https://media.example.org:8091`, а в приложении для теста введите
`http://media.example.org:8091`. Подставьте адрес своего VPS.

Если выбранный выпуск поддерживает на этом порту только HTTPS, при установке
или перенастройке мастер предложит продолжить по HTTPS. Остальные ответы
сохранятся, повторно вводить пароль не придётся. При отказе мастер завершит
работу без изменений. Обновление с сохранением настроек и откат остановятся
до перезапуска, если сборка не поддерживает действующий режим.

По умолчанию [веб-плееры](access.md#веб-плееры) могут подключаться
с любого сайта, кроме запрещённых WAF. Для VPS по-прежнему нужен вход.
Управляйте сайтами в **Настройки → WAF → Доступ → Веб-плееры**.
Там же можно потребовать авторизацию на каждый запрос видео. По умолчанию
приложение после входа может [передать видео внешнему плееру](access.md#внешний-плеер-и-ошибка-401).
При перенастройке мастер предложит сохранить или убрать ранее заданные
адреса запуска. Если вы хотите управлять списком из панели, уберите их.

**HTTP передаёт видео и данные входа без шифрования.** Создайте
[отдельный ключ устройства](access.md#как-подключить-телевизор) с ролью
«Пользователь», если плеер добавляет торренты. Введите логин и ключ
вместо пароля администратора. После проверки отзовите ключ.

Режим сохранится при перезапуске и обновлении. Чтобы отключить HTTP
без смены адреса, программы и аккаунтов, выполните на VPS

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --lang ru --backend systemd --https-only
```

Для Docker Compose замените `systemd` на `docker`. Подтверждение
перезапустит сервер. При переходе через `--configure` на домен с обратным
прокси мастер сам закроет внешний HTTP. Одна лишь смена DNS его не отключит.

### Обслуживание сервера

Выполняйте команды на сервере. В примерах указана служба `--backend systemd`.
Для установки через Docker Compose замените этот параметр на `--backend docker`.
Если установлена одна служба, мастер сам определит её при вызове с действием.
Если установлены обе, укажите нужную явно. Для работы через меню достаточно
повторить [первую команду](#linux) и выбрать прежний способ запуска.

#### Обновление из панели

Войдите как администратор. В уведомлении над библиотекой нажмите
**Обновить сервер** или откройте **О сервере → Проверить обновления**.
Сверьте версию и подтвердите установку. Можно закрыть вкладку. Сервер
загрузит и проверит архив, дождётся окончания просмотра и минуты без запросов
к видео, затем перезапустится. До перезапуска можно нажать **Отменить обновление**.
Параметры, библиотека и аккаунты сохранятся. После перезапуска может
понадобиться повторный вход.

Кнопка работает для systemd и Docker Compose из мастера, если на хосте есть
systemd. Для Docker включите вход по паролю. При доступе через обратный
прокси укажите в мастере домен панели. Если старая версия только сообщает
о новом выпуске, один раз [обновите сервер через мастер](#обновить-сервер-или-сменить-пароль)
с параметром `--update`. Если уже установили программу с поддержкой кнопки
вручную, для подключения службы обновления запустите мастер с `--configure`.
Для контейнера без systemd на хосте остаётся команда `--update`.

Мастер сохраняет локальную копию установщика в папке программы. По запросу
CrabServer хост запускает её через закрытый Unix-сокет. Установщик сверяет
выпуск и SHA-256 с GitHub. Для Docker он заранее собирает новый образ.
Если запуск не удался, установщик пытается вернуть прежнюю программу или образ.
Перед переходом на новый формат данных отдельно сделайте [резервную копию](administration.md#резервная-копия).

Обновление из панели не устанавливает пакеты на хосте. Если на старой
установке systemd ответ `GET /ffp/status` содержит `"available":false`,
выполните `sudo apt install ffmpeg` и проверьте статус ещё раз. Для старого
образа Docker запустите актуальный мастер с `--backend docker --configure`
и примените параметры, чтобы пересобрать образ.

Для диагностики на хосте выполните

```sh
sudo journalctl -u 'crabserver-update-*@*.service' -n 50 --no-pager
```

#### Проверить обновления

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --backend systemd --check-updates
```

Мастер сравнит установленную версию с доступным стабильным выпуском
для вашего процессора. Он не скачивает архив сервера, не меняет настройки
и не перезапускает службу. Проверка работает и при остановленном сервере.
Параметр `--lang en` переключает вывод на английский.

#### Обновить сервер или сменить пароль

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --backend systemd --update
```

Если установлена последняя версия, мастер завершит работу без перезапуска.
При обновлении сохраняются параметры, пользователи и библиотека. Чтобы сменить
пароль, замените `--update` на `--configure` и выберите **Изменить логин
или пароль**. Для сохранения логина нажмите Enter в поле логина.

Обновление из терминала прерывает просмотр. Мастер предложит записать копию программы и
данных в `/var/backups/crabserver`. Проверьте свободное место, если используете
дисковый кэш. При ошибке запуска мастер пытается вернуть предыдущие файлы
программы и параметры. База и пакеты ОС автоматически не откатываются.

| Способ | Данные | Параметры запуска |
| --- | --- | --- |
| systemd | `/var/lib/crabserver` | `/etc/default/crabserver` |
| Docker Compose | `/var/lib/crabserver-docker` | `/opt/crabserver-docker/server.env` |

Для службы выполните `systemctl status crabserver --no-pager`. Для контейнера
используйте `sudo docker compose -f /opt/crabserver-docker/compose.yaml ps`.
При стандартном порте проверка `curl -fsS http://127.0.0.1:8090/echo`
выведет имя и версию в режиме HTTP. На VPS используйте HTTPS-адрес мастера
с добавлением `/echo` и проверьте сертификат.

У службы и контейнера отдельные библиотеки. Мастер не переносит данные
между ними и не обновляет [проект Compose из исходников](docker.md).
Для ручной установки с другими путями смотрите [обновление и резервные копии](administration.md).

#### Откатить до выбранной версии

Выберите более старый стабильный [выпуск CrabServer](https://github.com/Sheinices/CrabServer/releases)
с архивом Linux и файлом `.sha256` для вашего процессора. В этом примере
целевая версия — `0.2.1`. Замените её на нужный номер.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --backend systemd --downgrade 0.2.1
```

Мастер отклонит ту же или более новую версию. После подтверждения он
проверит архив, остановит сервер, сохранит резервную копию в
`/var/backups/crabserver` и заменит программу. Для GStreamer мастер выберет
архив `-gst.tar.gz`, если он опубликован отдельно. При отсутствии модуля
в архиве операция завершится до замены программы.

Откат меняет программу и её модуль. Старая версия может не поддерживать
актуальный формат данных. Перед преобразованием паролей мастер сохраняет
закрытую копию в `/var/backups/crabserver`. В ней могут остаться старые
пароли в открытом виде. Защитите её. Для перехода с хешей на версию до
0.3.0 потребуется исходный `accs.db`. Мастер остановит несовместимый откат.
[Как восстановить библиотеку](administration.md#восстановление).

#### Удалить CrabServer

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --backend systemd --uninstall
```

Подтвердите резервную копию и удаление. Для systemd мастер отключит
автозапуск и удалит файл службы. Для Docker выполнит `docker compose down`
и удалит `compose.yaml`. В обоих случаях удаляются исполняемые файлы сервера
и модуля, а каталоги данных, `accs.db` и параметры запуска из таблицы выше
сохраняются. Образы Docker, пакеты ОС и пользователь Linux тоже остаются.
Для возврата установите CrabServer тем же способом и проверьте параметры входа.

#### Сменить пользователя службы systemd

Это пользователь Linux, от которого работает процесс. Замените `crabmedia`
на имя отдельной учётной записи службы.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --backend systemd --service-user crabmedia
```

Если пользователя нет, после подтверждения мастер создаст системную запись
без входа в оболочку. Нельзя использовать root. Указанный пользователь
получит доступ к `/var/lib/crabserver`, включая пароли в `accs.db`.
При смене мастер сделает резервную копию и обновит `User` и `Group` в службе.
Работающая служба перезапустится, остановленная останется остановленной.
Автозапуск и логины панели сохранятся. Права на внешние каталоги, например
отдельный диск для кэша, проверьте самостоятельно.

```sh
systemctl show crabserver -p User -p Group -p ActiveState
```

Контейнер мастера запускается с UID и GID `10001`. Для него этот параметр недоступен.

### Установка из файлов

Скопируйте на сервер из одного выпуска `CrabServer-install.py`,
[архив для своей архитектуры](linux.md#распаковка) и оба файла `.sha256`.
Если в выпуске есть отдельная сборка с окончанием `-gst.tar.gz`, для
GStreamer возьмите её и соответствующую сумму. В папке с файлами выполните

```sh
sha256sum -c CrabServer-install.py.sha256 &&
  sudo python3 -I CrabServer-install.py --local .
```

При этом архив сервера берётся с диска. Для недостающих пакетов и базового
образа Docker всё ещё может понадобиться интернет. У сохранённого мастера
есть и другие параметры. Например, `--backend systemd --version 0.2.3`
скачает конкретную версию для службы, а `--backend docker` откроет
меню контейнера. Вопросы о настройке и подтверждении останутся.

## English

### Install CrabServer on Linux

Run this command on the server in an interactive terminal. You need x86-64,
ARM64 or ARMv7 Linux, Python 3.9 or later, `curl`, CA certificates, `sha256sum`
and root or `sudo` access. On Debian or Ubuntu, install any missing tools
with `sudo apt update && sudo apt install python3 curl ca-certificates coreutils`.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --lang en
```

1. Choose **systemd** on Debian or Ubuntu, or **Docker Compose** with
   [Docker Engine and Compose](https://docs.docker.com/compose/install/) installed.
   The installer downloads a stable Linux build and verifies its SHA-256 checksum.
2. Select **Install CrabServer**. Choose local access for the server itself
   or an SSH tunnel, a private IPv4 address for the home network, or
   [VPS](#public-vps-address) for direct HTTPS access. Set the port and cache limit.
   Keep plain HTTP off the public internet.
3. Choose direct streaming, GStreamer for HLS and audio selection, or
   FFmpeg for video transcoding. ARMv7 offers direct streaming and FFmpeg.
   The GStreamer worker requires glibc 2.36+
   and GStreamer 1.22+ on the host or in the container.
   All three modes install the `ffmpeg` package for track inspection with
   `ffprobe`. CrabIndex can inspect tracks with HLS turned off.
4. Configure sign-in and startup at boot. Enable a password to use admin
   features in Docker. New installations starting with 0.3.0 store Argon2id
   password hashes. Protect `accs.db` and all backups. An older backup can
   contain plain-text passwords. Review the summary and type `y` to apply.

5. Open the dashboard URL printed by the installer. If you chose local
   access on a remote server, run this command on your computer with your SSH
   username and host. Keep it running and open [the tunnel](http://127.0.0.1:18090/).
   Replace the last `8090` if you chose a different server port.

```sh
ssh -N -L 127.0.0.1:18090:127.0.0.1:8090 user@server
```

### Public VPS address

For an existing service, run the following command on the server. For
Docker Compose, replace `--backend systemd` with `--backend docker`.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --lang en --backend systemd --configure
```

Select **VPS · public address, HTTPS and password**. Choose how to handle TLS.

- **Yes, Let's Encrypt for the IP with automatic renewal.** Select the
  interface and public IPv4 or IPv6. Allow TCP 80 for the initial challenge
  and subsequent renewals. Use a free port 80 or a webroot that serves
  `/.well-known/acme-challenge/` for this IP. Confirm the terms if you agree.
  This mode needs systemd on the host, even with Docker, and Certbot 5.4+
  with IP support. The installer offers a private Python environment when needed.
  Allow the HTTPS port you select. Forward both ports if behind NAT.
- **No, I will use a domain through a reverse proxy.** The server binds to
  loopback. Enter the domain now or later with `--configure`. Set up DNS and
  HTTPS on the proxy and keep the internal HTTP port private. Only set a
  trusted proxy IP if that proxy overwrites `X-Real-IP` on every request.
- **Local certificate.** The default certificate is self-signed. Check its
  SHA-256 fingerprint before signing in. Some players will reject it.
  You can upload your own matching certificate chain and private key.

Direct IPv4 installations default to **HTTPS only**. For testing, you can
allow authenticated player HTTP from one IPv4 address or any IPv4 address
on the same port. The dashboard requires HTTPS. By default web players
can connect from any site except those blocked by WAF. Sign-in is still
required on a VPS. Manage sites in **Settings → WAF → Access → Web players**.
An authenticated app can hand playback to a player on the same IP by default.
Enable **Require sign-in on every video request** only if your player sends
credentials for every request, including range requests and HLS segments.
If the installer finds a startup list, you can keep it or remove it to
manage sites entirely from the dashboard. Browser restrictions still apply.

If the selected build only supports HTTPS on that port, setup offers to
continue with HTTPS and keep your other answers. Decline to exit without
changes. Updates that preserve settings and downgrades stop before restarting
the server if the selected build cannot use your current protocol settings.

HTTP exposes credentials and video in transit. Use a separate device key
with the user role for adding torrents, then revoke it. The setting persists
until you disable it or switch to reverse proxy mode with `--configure`.
To disable player HTTP without changing the installed version, run

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --lang en --backend systemd --https-only
```

Set a password and verify the displayed URL from another network. The installer
does not change DNS or firewall rules. For IP certificates, check renewals
with `sudo systemctl list-timers --all 'crabserver-acme-*'`. The host timer
runs three times a day and the server reloads the certificate automatically.
If you plan to downgrade to a version before 0.3.0, keep a private copy of
your original `accs.db`. Older versions cannot read Argon2id accounts.

### Manage the server

To update from the dashboard, sign in as an administrator and select
**About → Check for updates → Update server**. Confirm the version.
The host verifies the package and waits for playback to finish before
restarting. You can close the tab. This works for installations managed
by the installer, including Docker Compose, when the host runs systemd.
On older installations, run the **Update** command below once. If you have
already replaced the binary manually, run the installer with `--configure`
to enable dashboard updates.

Run these commands **on the server**. Replace `--backend systemd` with
`--backend docker` for a container created by this installer. To change
your dashboard password, repeat the install command and select
**Change settings or password only**.

**Check for updates** without restarting the server. This also works while stopped.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --lang en --backend systemd --check-updates
```

**Update** to the latest stable build for your architecture. Accept the
backup before restarting. Settings, accounts and the library are kept.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --lang en --backend systemd --update
```

**Downgrade to a specific version** by replacing `0.2.1` with an older
[stable release](https://github.com/Sheinices/CrabServer/releases). The installer
backs up the current installation to `/var/backups/crabserver` before replacing
the program. The database is kept in place. Keep your pre-upgrade backup
in case the older build cannot read newer data.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --lang en --backend systemd --downgrade 0.2.1
```

**Remove / uninstall** the service or container and program files. The
installer keeps your library, credentials and settings at the paths below.
It also keeps the Linux account, OS packages and Docker images. Reinstall
with the same backend to use the saved data.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --lang en --backend systemd --uninstall
```

| Backend | Library and accounts | Settings |
| --- | --- | --- |
| systemd | `/var/lib/crabserver` | `/etc/default/crabserver` |
| Docker Compose | `/var/lib/crabserver-docker` | `/opt/crabserver-docker/server.env` |

**Change the systemd service user** by replacing `crabmedia` with a dedicated
non-root Linux username. The installer creates a system account with a
nologin shell if needed. The chosen user gets access to the data directory
and passwords. Grant access to any external cache paths separately.
Dashboard accounts and startup policy are preserved. A running service
restarts after the backup. A stopped service stays stopped.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --lang en --backend systemd --service-user crabmedia
systemctl show crabserver -p User -p Group -p ActiveState
```

**Android and Android TV** users can [download CrabPlay](https://github.com/Sheinices/CrabPlay/releases/latest).
Under **Assets**, choose the file ending in `-universal.apk`.

## Windows

Откройте PowerShell от обычного пользователя. Блок создаст отдельную папку
в вашем профиле, проверит архив и откроет панель. В обычном сеансе Windows
домашняя сеть включена. Для доступа только с ПК добавьте `--ip 127.0.0.1`
перед `--ui`.

```powershell
& {
    $ErrorActionPreference = 'Stop'
    $url = 'https://github.com/Sheinices/CrabServer/releases/latest/download'
    $arch = if ([Environment]::Is64BitOperatingSystem) { 'amd64' } else { '386' }
    $file = "CrabServer-windows-$arch.zip"
    $dir = Join-Path $HOME ('CrabServer-' + (Get-Date -Format yyyyMMdd-HHmmss))
    New-Item -ItemType Directory -Path $dir | Out-Null
    $zip = Join-Path $dir $file
    Invoke-WebRequest "$url/$file" -OutFile $zip -UseBasicParsing
    Invoke-WebRequest "$url/$file.sha256" -OutFile "$zip.sha256" -UseBasicParsing
    $hash = (Get-Content "$zip.sha256" -Raw).Split(' ')[0]
    if ((Get-FileHash $zip -Algorithm SHA256).Hash -ne $hash) {
        throw 'SHA-256 mismatch'
    }
    Expand-Archive -LiteralPath $zip -DestinationPath $dir
    & "$dir\CrabServer.exe" --ui --path "$env:LOCALAPPDATA\CrabServer"
}
```

Для сети и повторного запуска смотрите [Windows](windows.md).
При обновлении сначала остановите старый процесс. Библиотека сохранится
в `%LOCALAPPDATA%\CrabServer`.

## macOS

Откройте Терминал. Блок сохранит программу в отдельной папке внутри
вашей домашней папки, проверит архив и откроет панель. По умолчанию
домашняя сеть включена. Для доступа только с Mac добавьте `--ip 127.0.0.1`
перед `--ui`.

```sh
(
  set -e
  dir=$(mktemp -d "$HOME/CrabServer.XXXXXX")
  cd "$dir"
  pwd
  url=https://github.com/Sheinices/CrabServer/releases/latest/download
  arch=$(uname -m)
  if [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then
    arch=arm64
  fi
  file="CrabServer-macos-$arch.zip"
  curl -fsSLO "$url/$file"
  curl -fsSLO "$url/$file.sha256"
  shasum -a 256 -c "$file.sha256"
  ditto -x -k "$file" .
  ./CrabServer --ui --path "$HOME/Library/Application Support/CrabServer"
)
```

Для подключения телевизора скопируйте сетевой адрес из **О сервере**.
Для повторного запуска используйте **Запустить CrabServer.command**.
Перед обновлением завершите прежний процесс. [Подробнее о macOS и GStreamer](macos.md).

## Телефон и телевизор

- **Android и Android TV.** [Скачайте CrabPlay](https://github.com/Sheinices/CrabPlay/releases/latest).
  В разделе **Assets** выберите файл с окончанием `-universal.apk`.
  Приложение само подберёт модуль под процессор. Для сведений о дорожках
  добавьте ffprobe через меню [Обновления](crabplay.md#автообновление).
- **iPhone, iPad и Apple TV.** В плеере укажите адрес домашнего сервера.
  Для собственного приложения подключите [библиотеку в Xcode](apple.md).

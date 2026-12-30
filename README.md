| ![Логотип CrabServer](web/favicon.png) |
| :---: |
| **CrabServer** |
| Торрент-сервер на Rust со встроенным веб-плеером и HTTP API. Смотрите видео на компьютере, телефоне или телевизоре, пока файл загружается. |
| [![Скачать CrabServer][server-badge]][server] &ensp; [![Скачать CrabPlay для Android][play-badge]][play] &ensp; [![Ask DeepWiki][wiki-badge]][wiki] |

[server]: https://github.com/Sheinices/CrabServer/releases/latest
[play]: https://github.com/Sheinices/CrabPlay/releases/latest
[wiki]: https://deepwiki.com/Sheinices/CrabServer
[server-badge]: https://img.shields.io/github/v/release/Sheinices/CrabServer?label=CrabServer&logo=github&logoColor=white&labelColor=252B36&color=C84308
[play-badge]: https://img.shields.io/github/v/release/Sheinices/CrabPlay?label=CrabPlay&logo=android&logoColor=white&labelColor=252B36&color=18745A
[wiki-badge]: https://img.shields.io/badge/Ask-DeepWiki-2563EB?labelColor=252B36

Добавьте торрент в библиотеку и откройте его в браузере, в **CrabPlay**
или в плеере с поддержкой TorrServer, например в **PRISMA**, **Lampa**
или **VoKino**. При перемотке CrabServer в первую очередь запрашивает
части файла с новой позиции.

[Скачать](#скачать) · [OpenWrt](#openwrt) · [Linux и Docker](#linux-и-docker) · [Первый просмотр](#первый-просмотр) ·
[Обновление](#обновление) · [Сравнение](#сравнение-с-torrserver) · [Руководства](#руководства)

## Скачать

| Платформа | Загрузка | Как запустить |
| --- | --- | --- |
| Android и Android TV | [CrabPlay][play] | [Установить APK](docs/crabplay.md#установка) |
| Windows | [ZIP для x64](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-windows-amd64.zip) | [Из папки](docs/windows.md) · [PowerShell](docs/install.md#windows) |
| macOS | [ZIP для Apple Silicon](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-macos-arm64.zip) | [Finder](docs/macos.md) · [Терминал](docs/install.md#macos) |
| Linux и NAS | [x86-64](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-linux-amd64.tar.gz) · [ARM64](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-linux-arm64.tar.gz) | [Мастер](#linux-и-docker) · [Вручную](docs/linux.md) |
| Роутеры OpenWrt | [Lite](https://github.com/Sheinices/CrabServer/blob/main/scripts/openwrt/LITE.md) · [Полная версия](https://github.com/Sheinices/CrabServer/blob/main/scripts/openwrt/OPENWRT.md) | [Мастер и LuCI](#openwrt) |
| iOS, iPadOS и tvOS | [CrabServerKit](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-CrabServerKit.xcframework.zip) | [Встроить в приложение](docs/apple.md) |

[Все версии, модули Android и контрольные суммы SHA-256](https://github.com/Sheinices/CrabServer/releases)

**На Android и Android TV** скачайте из раздела **Assets** в выпуске CrabPlay
файл с окончанием `-universal.apk` и установите его. Для просмотра без компьютера
при первом запуске подтвердите установку модуля CrabServer. Если сервер уже есть, выберите
[Сервер → Удалённый](docs/crabplay.md#удалённый-сервер) и введите его адрес.

**На Windows и macOS** распакуйте ZIP в отдельную папку. Запустите
`CrabServer.exe` или `Запустить CrabServer.command`. Оставьте окно открытым.

### Windows x86, Mac Intel, Linux ARMv7 и Android x86

Ищите эти файлы в разделе **Assets**. В версии 0.3.6 и более ранних
выпусках CrabServer их нет.

- Windows x86 — `CrabServer-windows-386.zip`
- Mac Intel — `CrabServer-macos-x86_64.zip`
- Linux ARMv7 — `CrabServer-linux-arm7.tar.gz`
- Android x86 — модуль с окончанием `-x86.apk` и [CrabPlay с поддержкой x86](docs/crabplay.md#установка)

### OpenWrt

Подключитесь к роутеру по SSH под `root`. Для выпуска с файлом
`CrabServer-install-openwrt.sh` в **Assets** выполните на роутере одну команду.

```sh
wget -O- https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-install-openwrt.sh | sh
```

Мастер определит архитектуру, проверит SHA-256 и предложит папку, режим
доступа, порт и лимиты памяти. Для 128 МиБ ОЗУ начните с **Lite**, кэша
4 МиБ и одного чтения. Сохраните пароль администратора или оба ключа Lite.

На новой установке в домашней сети можно открыть библиотеку по HTTPS и
подключить плеер по HTTP без входа. Устройства LAN смогут добавлять и смотреть
торренты. Для управления нужен вход. В PRISMA скопируйте адрес с `http://`
в настройки TorrServer и отключите авторизацию.

Оба адреса появятся в терминале и в **Службы → CrabServer** после повторного
входа в LuCI. Там же можно включить вход в панель или для всех клиентов.
При открытии раздела LuCI проверяет новые выпуски, используя результат
до шести часов. Для обновления сервера нажмите **Установить** и подтвердите
версию. Во время просмотра установка подождёт.
См. инструкции для [Lite](https://github.com/Sheinices/CrabServer/blob/main/scripts/openwrt/LITE.md)
и [полной версии](https://github.com/Sheinices/CrabServer/blob/main/scripts/openwrt/OPENWRT.md).
Сборки для роутеров экспериментальные.

### Linux и Docker

Запустите мастер в терминале сервера. Нужны Python 3.9 или новее,
`curl`, `sha256sum`, корневые сертификаты и права `sudo` или root.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh
```

1. Выберите язык, затем **systemd** или **Docker Compose**.
   Для контейнера заранее [установите Docker с Compose](https://docs.docker.com/compose/install/).
2. Для просмотра на телевизоре выберите **домашнюю сеть**. Для
   [VPS](docs/install.md#внешний-адрес-vps) настройте HTTPS с сертификатом
   Let's Encrypt на IP или подключите домен через обратный прокси.
3. Для первого запуска выберите **прямой поток**. Подтвердите настройки
   и сохраните адрес панели, который покажет мастер.

[Параметры мастера](docs/install.md#что-выбрать-в-мастере) ·
[Установка из файлов](docs/install.md#установка-из-файлов) ·
[Docker из исходников](docs/docker.md) ·
[Код мастера](https://github.com/Sheinices/CrabServer/blob/main/scripts/install.py)

### English installation and updates

Select **2** at the first prompt or run the installer in English directly.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --lang en
```

[Installation](docs/install.md#english) · [Server maintenance](docs/install.md#manage-the-server)

## Первый просмотр

### В браузере

1. На компьютере с сервером откройте [127.0.0.1:8090](http://127.0.0.1:8090/).
2. Нажмите **Добавить торрент**. Выберите файл `.torrent` или вставьте
   magnet-ссылку и подтвердите добавление.
3. Откройте раздачу в библиотеке и нажмите **Смотреть**. Для сериала нажмите
   **Выбрать файл** и запустите нужную серию.

Для прямого потока достаточно самого сервера. Если плеер не поддерживает звук
или формат видео, настройте [HLS через GStreamer или FFmpeg](docs/gstreamer.md).
Библиотеки GStreamer устанавливаются отдельно.

### На телевизоре

Подключите телевизор и сервер к одной домашней сети. В панели откройте
**О сервере → Адрес для приложений и плееров**. Скопируйте адрес вида
`http://192.168.1.25:8090`. Адрес `127.0.0.1` на телевизоре ведёт на сам телевизор.

| Плеер | Куда ввести адрес |
| --- | --- |
| **PRISMA** | Настройки → TorrServer → Основной адрес сервера |
| **CrabPlay** | Сервер → Удалённый |
| **Lampa** | В настройках TorrServer выберите внешний сервер |
| **VoKino** | В настройках TorrServer укажите IP и порт |

Если сам сервер работает в CrabPlay, адрес находится в разделе
[Сервер → Для телевизора и других устройств](docs/crabplay.md#телевизор-или-приставка-в-домашней-сети).
На Linux без рабочего стола включите домашнюю сеть в мастере или запустите
сервер с `--lan`. [Проверить подключение](docs/usage.md#подключение-телевизора).

### Доступ к библиотеке

Без пароля другие устройства в сети и разрешённые веб-плееры могут читать
библиотеку и добавлять торренты. По умолчанию разрешены все сайты, кроме
заблокированных WAF.

- Для просмотра на одном устройстве запустите сервер с `--ip 127.0.0.1`
  или выключите **Доступ в домашней сети** в CrabPlay.
- Для телевизора создайте [отдельный ключ](docs/access.md#как-подключить-телевизор).
  Укажите разрешённые сайты в разделе [Настройки → WAF → Доступ → Веб-плееры](docs/access.md#веб-плееры).
- Для доступа через интернет используйте [HTTPS](docs/access.md#https) и пароль.

## Обновление

Перед обновлением сделайте [резервную копию](docs/administration.md#резервная-копия)
и ограничьте доступ к ней. При переходе с 0.2.x на 0.3 и выше сервер
с `--httpauth` заменяет старые пароли хешами. Для [отката](docs/administration.md#восстановление)
сохраните исходный файл `accs.db`.

- **В веб-панели** войдите как администратор и откройте [О сервере](http://127.0.0.1:8090/#about) →
  **Проверить обновления → Обновить сервер**. CrabServer проверит архив,
  дождётся окончания просмотра и перезапустится. Если кнопки нет,
  [обновите сервер вручную](docs/administration.md#обновление).
- **На Linux** мастер подключает [обновление из панели](docs/install.md#обновление-из-панели),
  если на хосте есть systemd. Для Docker также включите вход по паролю.
  Без systemd обновляйте контейнер через мастер с параметром `--update`.
- **На Android** откройте [Обновления в CrabPlay](docs/crabplay.md#автообновление).
  Клиент, сервер и ffprobe обновляются отдельно.

### Команды для systemd и Docker Compose

Проверка обновлений не прерывает просмотр.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --check-updates
```

Для другого действия замените `--check-updates` в команде выше.

| Действие | Параметр |
| --- | --- |
| Обновить с сохранением настроек | `--update` |
| Изменить адрес или пароль | `--configure` |
| Вернуться к выбранной версии | `--downgrade 0.3.5` |
| Сменить пользователя службы systemd | `--service-user crabmedia` |
| Удалить сервер, сохранив данные | `--uninstall` |

Версия и имя пользователя приведены для примера. Если установлены оба варианта,
добавьте `--backend systemd` или `--backend docker`.
[Все команды мастера](docs/install.md#обслуживание-сервера).

## Сравнение с TorrServer

20 декабря 2026 года мы сравнили [CrabServer 0.3.5](https://github.com/Sheinices/CrabServer/releases/tag/v0.3.5)
и [TorrServer MatriX.152](https://github.com/YouROK/TorrServer/releases/tag/MatriX.152)
на Linux ARM64 в двух режимах чтения. В **37 из 40 пар запусков**
CrabServer передал 4K-видео быстрее, чем TorrServer.

С проверкой частей по 256 КиБ медианная скорость составила **836 МиБ/с**
у CrabServer и **509 МиБ/с** у TorrServer. При размере части 2 МиБ серверы
показали **681 и 569 МиБ/с** соответственно.

![При частях по 256 КиБ скорость CrabServer и TorrServer составила 836 и 509 МиБ/с, время до первого байта — 15,6 и 64,5 мс, пик RSS — 82,5 и 137,3 МиБ. При 2 МиБ — 681 и 569 МиБ/с, 22,7 и 70,8 мс, 82,5 и 160,9 МиБ.](docs/benchmarks/verified.svg)

На графике показаны медианы 10 пар запусков для каждого размера части
в режиме с проверкой. Оба сервера начинали с пустым кэшем 64 МиБ. Сид,
сервер и клиент работали на одной машине. При просмотре через интернет
скорость зависит также от сети и пиров.

[Быстрое чтение и память](docs/comparison.md#скорость-и-память) · [Перемотка](docs/comparison.md#перемотка) · [Методика замера](docs/comparison.md#как-повторить-замер)

## Руководства

[Все руководства](docs/README.md) ·
[Поиск в панели](http://127.0.0.1:8090/docs/) ·
[Скачать для чтения без интернета](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-Guide.html)

- **Просмотр** — [плееры и плейлисты](docs/usage.md),
  [PRISMA и шкала кэша](docs/crabplay.md#просмотр-из-prisma), [звук и 4K](docs/gstreamer.md).
- **Настройка** — [импорт из TorrServer](docs/administration.md#импорт-из-torrserver),
  [кэш и предзагрузка](docs/settings.md#кэш-и-предзагрузка),
  [выбор пиров](docs/settings.md#как-сервер-выбирает-пиров), [защита WAF](docs/waf.md).
- **Помощь** — [плеер не видит сервер](docs/troubleshooting.md#плеер-не-видит-сервер),
  [видео прерывается](docs/troubleshooting.md#видео-не-запускается-или-прерывается),
  [ошибка 401](docs/access.md#внешний-плеер-и-ошибка-401).
- **Разработка** — [HTTP API](docs/api.md), [сборка на Rust](docs/rust.md),
  [мобильные SDK](docs/mobile.md), [Android](docs/android.md),
  [iOS и Apple TV](docs/apple.md), [DeepWiki][wiki].

---

CrabServer основан на [TorrServer](https://github.com/YouROK/TorrServer)
и использует `streamforge-librqbit`. Лицензия проекта — [GNU GPL v3](LICENSE).

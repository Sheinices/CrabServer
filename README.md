# CrabServer

[<img src="https://devin.ai/assets/askdeepwiki.png" alt="Ask DeepWiki" height="20">](https://deepwiki.com/Sheinices/CrabServer)

CrabServer позволяет смотреть видео из торрента, пока оно загружается.
К серверу можно подключить **PRISMA**, **Lampa**, **VoKino** и другие
приложения с поддержкой TorrServer.
В одном исполняемом файле собраны торрент-клиент на Rust, библиотека,
веб-панель с плеером и HTTP API.

## Чем CrabServer отличается от TorrServer

20 декабря 2026 года мы сравнили [CrabServer 0.3.5](https://github.com/Sheinices/CrabServer/releases/tag/v0.3.5)
и [TorrServer MatriX.152](https://github.com/YouROK/TorrServer/releases/tag/MatriX.152)
на Linux ARM64 в двух режимах чтения. В **37 из 40 пар запусков**
CrabServer передал 4K-видео быстрее, чем TorrServer.

С проверкой частей по 256 КиБ медианная скорость составила **836 МиБ/с**
у CrabServer и **509 МиБ/с** у TorrServer. При размере части 2 МиБ серверы
показали **681 и 569 МиБ/с** соответственно.

![С проверкой частей. При 256 КиБ первый байт пришёл через 15,6 и 64,5 мс, пик RSS составил 82,5 и 137,3 МиБ. При 2 МиБ — 22,7 и 70,8 мс, 82,5 и 160,9 МиБ. Первым указан CrabServer.](docs/benchmarks/verified.svg)

На графике показаны медианы 10 пар запусков для каждого размера части
в режиме с проверкой. Оба сервера начинали с пустым кэшем 64 МиБ. Сид,
сервер и клиент работали на одной машине. В интернете скорость зависит
также от пиров и сети.

В CrabServer можно ограничить общий объём кэшей в памяти, выдать телевизору
отдельный ключ для просмотра и видеть на шкале CrabPlay или PMA Player,
какие участки выбранной серии уже проверены.

[Быстрое чтение, перемотка и методика замеров](docs/comparison.md) ·
[Шкала кэша в плеере](docs/crabplay.md#просмотр-из-prisma) ·
[Доступ для телевизора](docs/access.md#как-подключить-телевизор)

## Установка и обновление на Linux

Выполните команду в терминале сервера. Нужны `curl`, Python 3.9+ и права
`sudo` или root. Для контейнера заранее установите
[Docker с Compose](https://docs.docker.com/compose/install/).

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh
```

Выберите язык **1 — Русский** или **2 — English**, затем **systemd** или
**Docker Compose**. Мастер предложит порт, кэш, логин и пароль, прямой поток,
GStreamer или FFmpeg. Чтобы сменить настройки или пароль, повторите команду.

**На VPS** выберите доступ по IP с сертификатом Let's Encrypt и автопродлением
или подключите свой домен через обратный прокси. Во втором случае мастер
оставит внутренний HTTP-порт на `127.0.0.1`. Для уже установленного сервера
добавьте `--configure`, как в [инструкции для VPS](docs/install.md#внешний-адрес-vps).

**English** · Select **2** at the first prompt or start the [English installer](docs/install.md#english) directly.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --lang en
```

### Обслуживание сервера / Server maintenance

Для обновления через веб-панель войдите как администратор и откройте
**О сервере → Проверить обновления → Обновить сервер**. После подтверждения
CrabServer проверит архив и дождётся окончания просмотра. Для systemd и
Docker Compose из мастера нужен systemd на хосте. На старой установке
[один раз обновитесь через мастер](docs/install.md#обновление-из-панели).

Выполните на сервере. Проверка обновлений не прерывает просмотр.
Run on the server. Only changes require confirmation.

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh -s -- --check-updates
```

Для другого действия замените `--check-updates` в этой команде.
For English prompts, add `--lang en` after `sh -s --`.

| Действие / Action | Параметры / Options |
| --- | --- |
| Проверить обновления / Check for updates | `--check-updates` |
| Изменить адрес или пароль / Change address or password | `--configure` |
| Обновить, сохранив настройки / Update and keep settings | `--update` |
| Откатить до выбранной версии / Downgrade to a specific version | `--downgrade 0.2.1` |
| Удалить, сохранив данные / Uninstall and keep data | `--uninstall` |
| Сменить пользователя службы / Change the systemd service user | `--service-user crabmedia` |

`0.2.1` и `crabmedia` — примеры. Если установлены оба варианта, добавьте
`--backend systemd` или `--backend docker`.
Перед обновлением сохраните закрытую копию `accs.db`. При первом запуске
с `--httpauth` сервер переводит старые пароли в хеши. Для отката на версию
до 0.3 потребуется [исходный файл](docs/administration.md#восстановление).
[Команды и резервные копии](docs/install.md#обслуживание-сервера) · [Установка из файлов](docs/install.md#установка-из-файлов) · [Код мастера](https://github.com/Sheinices/CrabServer/blob/main/scripts/install.py)

## Скачать для своего устройства

| Устройство | Скачать | Как запустить |
| --- | --- | --- |
| Android и Android TV | [Скачать CrabPlay](https://github.com/Sheinices/CrabPlay/releases/latest) | В **Assets** выберите файл с окончанием `-universal.apk`. [Установка и автообновление](docs/crabplay.md) |
| Windows | [x64](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-windows-amd64.zip) · x86 — `CrabServer-windows-386.zip` | [Команды PowerShell](docs/install.md#windows) · [Запуск из папки](docs/windows.md) |
| Mac | [Apple Silicon](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-macos-arm64.zip) · Intel — `CrabServer-macos-x86_64.zip` | [Команды Терминала](docs/install.md#macos) · [Запуск из Finder](docs/macos.md) |
| Linux и NAS | [x86-64](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-linux-amd64.tar.gz) · [ARM64](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-linux-arm64.tar.gz) · ARMv7 — `CrabServer-linux-arm7.tar.gz` | [Мастер](docs/install.md) · [Вручную](docs/linux.md) · [Docker из исходников](docs/docker.md) |
| iOS, iPadOS и Apple TV | [CrabServerKit](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-CrabServerKit.xcframework.zip) | [Встраивание в приложение через Xcode](docs/apple.md) |

[Все версии, модули Android и контрольные суммы](https://github.com/Sheinices/CrabServer/releases).

В версии 0.3.6 и более ранних выпусках нет архивов для Windows x86, Mac Intel,
Linux ARMv7 и модулей Android x86. Для этих устройств проверьте список **Assets**
выбранного выпуска. Для Android x86 нужен также клиент CrabPlay с поддержкой этой архитектуры.

Для прямого просмотра достаточно самого сервера. Модуль [GStreamer](docs/gstreamer.md)
собирается для Windows x64, обоих вариантов macOS, Linux x86-64 и ARM64.
Библиотеки GStreamer устанавливаются отдельно.

На компьютере панель сообщит о новом стабильном выпуске.
Нажмите **Обновить сервер** в [локальной панели](docs/administration.md#через-веб-панель).
Если раздела обновлений ещё нет, [один раз обновите программу вручную](docs/administration.md#обновление).

## Первый просмотр в браузере

1. На компьютере с запущенным сервером откройте [веб-панель](http://127.0.0.1:8090/).
2. Нажмите **Добавить торрент**. Вставьте magnet-ссылку или выберите файл `.torrent`.
3. Откройте раздачу, выберите видео и нажмите **Смотреть**.

**Для телевизора** подключите оба устройства к одной домашней сети.
При обычном запуске на Mac, Windows или Linux с рабочим столом сервер сам
выбирает частный IPv4. Скопируйте адрес из **О сервере → Адрес для приложений
и плееров**, например `http://192.168.1.25:8090`. В [CrabPlay](docs/crabplay.md)
откройте **Сервер → Для телевизора и других устройств**. На сервере Linux
без рабочего стола выберите домашнюю сеть в мастере или укажите `--lan`.

В PRISMA укажите его в **Настройки → TorrServer → Основной адрес сервера**.
Для [других плееров](docs/usage.md#подключение-телевизора) используйте тот же адрес.
На телевизоре `127.0.0.1` указывает на сам телевизор.

В общей сети запустите программу с `--ip 127.0.0.1` или выключите **Доступ
в домашней сети** в CrabPlay. Без пароля библиотека доступна соседним устройствам.
По умолчанию веб-плееры могут подключаться со всех сайтов, кроме запрещённых
WAF. Без пароля они могут читать библиотеку и добавлять торренты.
Ограничить сайты можно в **Настройки → WAF → Доступ → Веб-плееры**.
После входа приложение может [запустить внешний плеер](docs/access.md#внешний-плеер-и-ошибка-401)
с того же IP. Строгую проверку каждого запроса видео можно включить в WAF.
Для доступа через интернет используйте HTTPS и пароль.
[Как настроить доступ и HTTPS](docs/access.md).

## Документация

В меню панели откройте [Документацию](http://127.0.0.1:8090/docs/).
Руководство с поиском работает без интернета. Для чтения без сервера
откройте файл `web/guide.html` из исходников в браузере.

- [Все руководства](docs/README.md) · [Подключение плееров](docs/usage.md) · [Настройки](docs/settings.md)
- [Звук, 4K и GStreamer](docs/gstreamer.md) · [Решение проблем](docs/troubleshooting.md)
- [Встроить в своё приложение](docs/mobile.md) · [iOS и Apple TV](docs/apple.md) · [Android](docs/android.md) · [Сборка и Rust](docs/rust.md) · [HTTP API](docs/api.md)

CrabServer основан на [TorrServer](https://github.com/YouROK/TorrServer)
и использует `streamforge-librqbit`. Лицензия проекта — [GNU GPL v3](LICENSE).

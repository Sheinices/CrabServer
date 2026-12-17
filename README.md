# CrabServer

CrabServer позволяет смотреть видео из торрента, пока оно загружается.
Мы разрабатываем сервер в первую очередь для **PRISMA**. Смотреть видео
также можно в **Lampa**, **VoKino** и других приложениях с поддержкой TorrServer.

Сервер написан на Rust. В одном исполняемом файле собраны торрент-клиент,
библиотека, веб-панель с плеером и HTTP API.

## Установка и обновление на Linux

Выполните команду в терминале сервера. Нужны `curl`, Python 3.9+ и права
`sudo` или root. Для контейнера заранее установите
[Docker с Compose](https://docs.docker.com/compose/install/).

```sh
curl -fsSL https://raw.githubusercontent.com/Sheinices/CrabServer/main/scripts/install.sh | sh
```

Выберите **1 — systemd** или **2 — Docker Compose**. Мастер определит
архитектуру, предложит порт, кэш, логин и пароль, прямой поток, GStreamer
или FFmpeg. Для обновления или смены пароля повторите ту же команду.
[Код мастера](https://github.com/Sheinices/CrabServer/blob/main/scripts/install.py) · [Инструкция и установка из файлов](docs/install.md).

## Скачать для своего устройства

| Устройство | Скачать | Как запустить |
| --- | --- | --- |
| Android и Android TV | [CrabPlay 1.1.4](https://github.com/Sheinices/CrabPlay/releases/download/v1.1.4/CrabPlay-1.1.4-universal.apk) | [Установите APK](docs/crabplay.md). Приложение предложит модуль сервера. ffprobe можно добавить отдельно. |
| Windows x64 | [ZIP для Windows](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-windows-amd64.zip) | [Команды PowerShell](docs/install.md#windows-x64) · [Запуск из папки](docs/windows.md) |
| Mac с Apple Silicon | [ZIP для macOS](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-macos-arm64.zip) | [Команды Терминала](docs/install.md#mac-с-apple-silicon) · [Запуск из Finder](docs/macos.md) |
| Linux и NAS | [x86-64](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-linux-amd64.tar.gz) · [ARM64](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-linux-arm64.tar.gz) | [Мастер](docs/install.md) · [Вручную](docs/linux.md) · [Docker из исходников](docs/docker.md) |
| iOS, iPadOS и Apple TV | [CrabServerKit](https://github.com/Sheinices/CrabServer/releases/latest/download/CrabServer-CrabServerKit.xcframework.zip) | [Встраивание в приложение через Xcode](docs/apple.md) |

[Все версии, модули Android и контрольные суммы](https://github.com/Sheinices/CrabServer/releases).

## Первый просмотр в браузере

1. На компьютере с запущенным сервером откройте [веб-панель](http://127.0.0.1:8090/).
2. Нажмите **Добавить торрент**. Вставьте magnet-ссылку или выберите файл `.torrent`.
3. Откройте раздачу, выберите видео и нажмите **Смотреть**.

**Для телевизора** выберите домашнюю сеть в мастере или запустите сервер с `--lan`.
На Mac файл **Запустить CrabServer.command** делает это автоматически. В панели откройте
**О сервере** и скопируйте адрес, например `http://192.168.1.25:8090`.
В PRISMA укажите его в **Настройки → TorrServer → Основной адрес сервера**.
Для [других плееров](docs/usage.md#подключение-телевизора) используйте тот же адрес.
На телевизоре `127.0.0.1` указывает на сам телевизор.

По умолчанию пароля нет. Не открывайте порт в интернет.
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

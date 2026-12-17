# CrabServer

CrabServer позволяет смотреть видео из торрента, пока оно загружается. Сервер
написан на Rust. В одном файле есть торрент-клиент, библиотека, веб-панель
с плеером и HTTP API. К нему можно подключить **Lampa, VoKino** и другие
приложения с поддержкой TorrServer.

## Где будете смотреть?

| Устройство | С чего начать |
| --- | --- |
| [Android и Android TV](docs/crabplay.md) | Установите **CrabPlay**. В приложении есть CrabServer, плеер и автообновление. Компьютер не нужен. |
| [Windows x64](docs/windows.md) | Распакуйте `CrabServer-windows-amd64.zip` и выберите команду запуска для ПК или домашней сети. |
| [Mac с Apple Silicon](docs/macos.md) | Распакуйте `CrabServer-macos-arm64.zip`. Для доступа в домашней сети откройте **Запустить CrabServer.command**. |
| [Linux, домашний сервер или NAS](docs/linux.md) | Установите готовую сборку с автозапуском через systemd или используйте [Docker Compose](docs/docker.md). |

## Первый просмотр в браузере

1. На компьютере с запущенным сервером откройте [веб-панель](http://127.0.0.1:8090/).
2. Нажмите **Добавить торрент**. Вставьте magnet-ссылку или выберите файл `.torrent`.
3. Откройте раздачу, выберите видео и нажмите **Смотреть**.

**Для телевизора** запустите сервер с `--lan` в доверенной домашней сети.
На Mac файл `.command` делает это автоматически. Скопируйте адрес из раздела
**О сервере** в поле **TorrServer** вашего плеера, например `http://192.168.1.25:8090`.
На телевизоре `127.0.0.1` указывает на сам телевизор.

По умолчанию пароля нет. Не открывайте порт в интернет.
[Как настроить доступ и HTTPS](docs/access.md).

## Документация

- [Все руководства](docs/README.md) · [Подключение плееров](docs/usage.md) · [Настройки](docs/settings.md)
- [Звук, 4K и GStreamer](docs/gstreamer.md) · [Решение проблем](docs/troubleshooting.md)
- [Встроить в своё приложение](docs/mobile.md) · [iOS и Apple TV](docs/apple.md) · [Android](docs/android.md) · [Сборка и Rust](docs/rust.md) · [HTTP API](docs/api.md)

CrabServer основан на [TorrServer](https://github.com/YouROK/TorrServer)
и использует `streamforge-librqbit`. Лицензия проекта — [GNU GPL v3](LICENSE).

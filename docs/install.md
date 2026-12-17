# Команды установки

[Все руководства](README.md) · [Linux](#linux) · [Windows](#windows-x64) · [Mac](#mac-с-apple-silicon) · [Телефон и ТВ](#телефон-и-телевизор)

## Linux

Для x86-64 и ARM64 команда одинакова. Выполните её на машине, где нужен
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
отдельно. Сам сервер загружается из стабильного выпуска с архивом для вашей
архитектуры и контрольной суммой. Rust для этого не понадобится.

### Что выбрать в мастере

1. **Способ запуска.** Для службы Debian или Ubuntu выберите **1 — systemd**.
   Для контейнера выберите **2 — Docker Compose**. Заранее установите
   [Docker Engine и Compose](https://docs.docker.com/compose/install/).
   Мастер собирает локальный образ с готовой программой.
2. **Действие.** При первом запуске выберите установку. Для уже установленной
   службы можно обновить программу, изменить параметры или сделать всё сразу.
3. **Адрес, порт и кэш.** На VPS оставьте `127.0.0.1` и используйте
   [туннель SSH](linux.md#3-запустите-и-откройте-панель). Для телевизора
   выберите адрес домашней сети. По умолчанию порт `8090`, кэш 128 МиБ.
4. **Видео.** Для плеера с поддержкой исходного формата подойдёт прямой поток.
   Для HLS с выбором звука и передачей исходного 4K выберите
   [GStreamer](gstreamer.md). Для HLS с перекодированием доступен FFmpeg.
   Для GStreamer нужны glibc 2.36+ и GStreamer 1.22+ (Debian 12+, Ubuntu 24.04+
   или образ мастера). Дополнительные пакеты устанавливаются через apt.
5. **Вход.** Можно создать логин и пароль, изменить существующую запись,
   добавить пользователя или отключить вход по паролю. При вводе пароль
   не отображается. Он хранится открытым текстом в `accs.db`. Ограничьте
   доступ к этому файлу и резервным копиям. В Docker включите пароль для
   доступа к WAF и другим функциям администратора. Для внешнего доступа нужен
   [защищённый канал](access.md). Не открывайте порт HTTP в интернет.
6. **Автозапуск и подтверждение.** Проверьте сводку и подтвердите запуск.
   Enter принимает значение в скобках. В последнем вопросе Enter отменяет
   изменения. После проверки мастер покажет адрес панели.

### Как обновить или сменить пароль

Повторите команду и выберите тот же способ запуска. При обычном обновлении
сохраняются параметры, пользователи и библиотека. Чтобы сменить пароль,
выберите **Изменить параметры или пароль без обновления**, затем **Изменить
логин или пароль**. Для сохранения логина нажмите Enter в поле логина.

Обновление прерывает просмотр. Мастер предложит записать копию программы и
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
выведет имя и версию. Если порт другой, подставьте его в адрес.

У службы и контейнера отдельные библиотеки. Мастер не переносит данные
между ними и не обновляет [проект Compose из исходников](docker.md).
Для ручной установки с другими путями смотрите [обновление и резервные копии](administration.md).

### Установка из файлов

Скопируйте на сервер из одного выпуска `CrabServer-install.py`, его файл
`.sha256`, архив `CrabServer-linux-amd64.tar.gz` для x86-64 или
`CrabServer-linux-arm64.tar.gz` для ARM64 и файл `.sha256` этого архива.
Если в выпуске есть отдельная сборка с окончанием `-gst.tar.gz`, для
GStreamer возьмите её и соответствующую сумму. В папке с файлами выполните

```sh
sha256sum -c CrabServer-install.py.sha256 &&
  sudo python3 -I CrabServer-install.py --local .
```

При этом архив сервера берётся с диска. Для недостающих пакетов и базового
образа Docker всё ещё может понадобиться интернет. У сохранённого мастера
есть и другие параметры. Например, `--backend systemd --version 0.2.1`
скачает конкретную версию для службы, а `--backend docker` откроет
меню контейнера. Вопросы о настройке и подтверждении останутся.

## Windows x64

Откройте PowerShell от обычного пользователя. Блок создаст отдельную папку
в вашем профиле, проверит архив и откроет панель на этом ПК.

```powershell
& {
    $ErrorActionPreference = 'Stop'
    $url = 'https://github.com/Sheinices/CrabServer/releases/latest/download'
    $file = 'CrabServer-windows-amd64.zip'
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

## Mac с Apple Silicon

Откройте Терминал. Блок сохранит программу в отдельной папке внутри
вашей домашней папки, проверит архив и откроет панель только на этом Mac.

```sh
(
  set -e
  dir=$(mktemp -d "$HOME/CrabServer.XXXXXX")
  cd "$dir"
  pwd
  url=https://github.com/Sheinices/CrabServer/releases/latest/download
  file=CrabServer-macos-arm64.zip
  curl -fsSLO "$url/$file"
  curl -fsSLO "$url/$file.sha256"
  shasum -a 256 -c "$file.sha256"
  ditto -x -k "$file" .
  ./CrabServer --ui --path "$HOME/Library/Application Support/CrabServer"
)
```

Для подключения телевизора остановите локальный запуск и используйте
**Запустить CrabServer.command** из созданной папки. При обновлении
сначала завершите прежний процесс. [Подробнее о macOS и GStreamer](macos.md).

## Телефон и телевизор

- **Android и Android TV.** [Скачайте CrabPlay 1.1.4](https://github.com/Sheinices/CrabPlay/releases/download/v1.1.4/CrabPlay-1.1.4-universal.apk).
  Приложение само подберёт модуль под процессор. Для сведений о дорожках
  добавьте ffprobe через меню [Обновления](crabplay.md#автообновление).
- **iPhone, iPad и Apple TV.** В плеере укажите адрес домашнего сервера.
  Для собственного приложения подключите [библиотеку в Xcode](apple.md).

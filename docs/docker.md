# Docker Compose

[Все руководства](README.md) · [Мастер с готовой сборкой](install.md) · [Linux без контейнера](linux.md) · [Доступ](access.md)

Если вы устанавливали готовую сборку через мастер, используйте
[команды обслуживания](install.md#обслуживание-сервера) с `--backend docker`.
Мастер хранит данные в `/var/lib/crabserver-docker`.

Вариант ниже собирает образ из исходников CrabServer. Нужны Docker с
[Compose](https://docs.docker.com/compose/install/), доступ к сети при сборке
и исходники проекта. Если у вас `CrabServer-source.tar.gz`, распакуйте архив.
Откройте папку, где лежат `compose.yaml`, `Dockerfile`, `Cargo.lock`, `src`,
`web`, `gst` и `vendor`. Все команды выполняйте в этом каталоге.

## Первый запуск

```sh
docker compose version
docker compose config
docker compose up -d --build
docker compose ps
docker compose logs --tail=50 crabserver
curl --retry 5 --retry-connrefused --retry-delay 1 -fsS http://127.0.0.1:8090/echo
```

Сборка при первом запуске компилирует Rust и может занять несколько минут.
После ответа с именем сервера откройте [веб-панель](http://127.0.0.1:8090/).
На удалённой машине используйте [туннель SSH](linux.md#3-запустите-и-откройте-панель).

Внутри контейнера CrabServer слушает порт `8090`. По умолчанию Compose
[публикует порт](https://docs.docker.com/engine/network/port-publishing/)
только на `127.0.0.1` компьютера. Процесс работает от пользователя `10001:10001`.
База и настройки лежат в именованном томе `library`, подключённом к `/data`.

## Подключить телевизор

Создайте файл [`.env`](https://docs.docker.com/compose/how-tos/environment-variables/variable-interpolation/)
рядом с `compose.yaml`. Для доверенной домашней сети задайте реальный
локальный IPv4 компьютера, на котором работает Docker.

```dotenv
CRAB_BIND_IP=192.168.1.25
CRAB_PORT=8090
CRAB_MEMORY_MIB=128
```

Выполните `docker compose config`, затем `docker compose up -d`.
В этом примере и на телевизоре, и в браузере компьютера используйте
`http://192.168.1.25:8090`. Публикация на конкретном сетевом IP заменяет
публикацию на `127.0.0.1`. Если порт занят, меняйте `CRAB_PORT`, например
на `8092`. Внутренний порт остаётся прежним.

IP контейнера и автоматическое обнаружение устройств могут не работать в
домашней сети. Указывайте адрес хоста вручную. Не публикуйте порт на всех
интерфейсах машины с публичным IP.

## Администрирование и автозапуск

Даже запрос с того же компьютера может прийти в контейнер с адреса сетевого
шлюза Docker. Если в панели нет административных функций, включите
[авторизацию](access.md#логин-и-пароль). Для настройки сначала оставьте
привязку к `127.0.0.1`.

1. В [мастере Linux](install.md) достаточно включить вход при установке или
   с `--backend docker --configure`. Следующие команды нужны при ручном запуске
   из исходников. Подготовьте [файл администратора](access.md#первый-администратор-без-мастера)
   **вне каталога проекта**, например `$HOME/crabserver-private/accs.db`.
   Храните его с правами `600`.
2. Остановите сервис и скопируйте данные во внутренний том с правами
   пользователя контейнера. Если в томе уже есть `accs.db`, управляйте
   пользователями в панели. Команда ниже сохраняет существующий файл.

```sh
docker compose stop crabserver
docker compose run --rm --no-deps -T --entrypoint /bin/sh crabserver -ec '
    umask 077
    set -C
    cat > /data/accs.db
' < "$HOME/crabserver-private/accs.db"
```

3. В `compose.override.yaml` рядом с основным файлом опишите нужные параметры.
   Если нужен только автозапуск вместе с Docker, оставьте строку `restart`
   и уберите из примера весь блок `environment`.

```yaml
services:
  crabserver:
    restart: unless-stopped
    environment:
      CRAB_HTTPAUTH: "true"
```

4. Выполните `docker compose config` и `docker compose up -d`. Откройте
   панель и войдите. Для передачи учётных данных по сети используйте
   [HTTPS или защищённый туннель](access.md). Запрос `/echo` остаётся открытым.
   Для проверки входа вызовите `curl -u viewer http://127.0.0.1:8090/version`,
   заменив `viewer` именем своей учётной записи. Пароль запросит `curl`.

Compose подставляет в `compose.yaml` только переменные, предусмотренные этим
файлом. Произвольные параметры сервера, например `CRAB_HTTPAUTH` или
`CRAB_PUBLIC_URL`, передавайте через `environment` в файле переопределений.
Проверяйте итоговый состав через `docker compose config`.

## Включить HLS

В обычной сборке видео передаётся напрямую. Для HLS выберите **одну**
пару переменных и добавьте её в `.env`.

| Вариант | Что добавить при сборке | Что включить при запуске |
| --- | --- | --- |
| GStreamer | `CRAB_BUILD_GST=1` | `CRAB_GST=true` |
| FFmpeg | `CRAB_FFMPEG=1` | `CRAB_HLS=true` |

После смены варианта удалите предыдущую пару и пересоберите образ.

```sh
docker compose up -d --build
docker compose logs --tail=50 crabserver
```

Откройте `/gst/echo` на адресе сервера. Для использования HLS выберите
соответствующий режим в плеере. Стандартная конфигурация Compose
не передаёт в контейнер видеокарту. [Настройка видео и звука](gstreamer.md).

## Обновление и резервная копия

Имя тома зависит от имени проекта Compose. Запускайте команды из той же папки
с тем же именем проекта, иначе можно получить новую пустую библиотеку.

1. До обновления остановите контейнер, создайте закрытую копию тома
   и убедитесь, что архив читается.

```sh
docker compose stop crabserver
umask 077
backup="$HOME/crabserver-$(date +%Y%m%d-%H%M%S).tar.gz"
docker compose run --rm --no-deps -T --entrypoint tar crabserver \
    -C /data -czf - . > "$backup"
tar -tzf "$backup"
```

2. Обновите исходники в каталоге проекта. Сохраните локальные `.env`
   и `compose.override.yaml`. Запустите `docker compose up -d --build`.
3. Откройте панель и убедитесь, что на месте библиотека и настройки.

Для пробного восстановления используйте **новое, ещё не занятое имя проекта**
и свободный локальный порт. Так основной том останется нетронутым. В примере
`$backup` содержит полный путь к доверенному архиву из предыдущего шага.

```sh
docker compose -p crab-restore build crabserver
docker compose -p crab-restore run --rm --no-deps -T --entrypoint tar crabserver \
    -C /data -xzf - < "$backup"
CRAB_BIND_IP=127.0.0.1 CRAB_PORT=8092 docker compose -p crab-restore up -d
```

Откройте [восстановленную копию](http://127.0.0.1:8092/). Завершив проверку,
остановите её командой `docker compose -p crab-restore stop`.
Обычная остановка сохраняет данные. **`docker compose down -v` удаляет
именованные тома проекта вместе с библиотекой.**

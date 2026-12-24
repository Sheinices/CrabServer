//! Operation list shared by the standalone and embedded API descriptions.
//! Register canonical routes only. Aliases with a filename suffix are omitted.

pub(super) type Route = (&'static str, &'static str, &'static str, &'static str);

#[cfg(feature = "desktop-updates")]
pub(super) const UPDATES: &[Route] = &[
    (
        "get",
        "/updates",
        "Сервер",
        "Состояние обновления и доступная версия",
    ),
    (
        "post",
        "/updates",
        "Сервер",
        "Проверить, установить или отменить обновление",
    ),
];

pub(super) const SECURITY: &[Route] = &[
    (
        "post",
        "/auth/login",
        "Безопасность",
        "Создать сеанс веб-панели",
    ),
    (
        "post",
        "/auth/logout",
        "Безопасность",
        "Завершить текущий сеанс",
    ),
    (
        "get",
        "/security",
        "Безопасность",
        "Пользователи, устройства, сеансы и история входов",
    ),
    (
        "post",
        "/security",
        "Безопасность",
        "Изменить доступ или настроить второй фактор",
    ),
];

pub(super) const COMMON: &[Route] = &[
    (
        "get",
        "/echo",
        "Сервер",
        "Имя и версия для проверки соединения",
    ),
    (
        "get",
        "/version",
        "Сервер",
        "Версия API и доступные функции",
    ),
    ("get", "/stat", "Сервер", "Текстовый отчёт о работе сервера"),
    (
        "get",
        "/mediabase",
        "Сервер",
        "Базовый адрес для ссылок на видео",
    ),
    (
        "get",
        "/download/{size}",
        "Сервер",
        "Тест скорости на потоке нулевых байтов",
    ),
    ("get", "/magnets", "Библиотека", "Выгрузить magnet-ссылки"),
    (
        "post",
        "/torrents",
        "Библиотека",
        "Список, добавление и управление раздачами",
    ),
    (
        "post",
        "/torrent/upload",
        "Библиотека",
        "Загрузить один или несколько файлов .torrent",
    ),
    (
        "post",
        "/cache",
        "Библиотека",
        "Куски, позиции чтения, буфер и пиры",
    ),
    (
        "post",
        "/viewed",
        "Библиотека",
        "История и позиция просмотра",
    ),
    (
        "get",
        "/stream",
        "Плеер",
        "Открыть файл или запросить предзагрузку",
    ),
    (
        "get",
        "/play/{hash}/{id}",
        "Плеер",
        "Файл из добавленной раздачи",
    ),
    (
        "get",
        "/subs/{hash}/{id}",
        "Плеер",
        "Внешние субтитры к видео",
    ),
    ("get", "/playlist", "Плеер", "Плейлист M3U одной раздачи"),
    ("get", "/playlistall/all.m3u", "Плеер", "Общий плейлист M3U"),
    ("get", "/ffp/status", "Плеер", "Доступность ffprobe"),
    (
        "post",
        "/settings",
        "Настройки",
        "Получить, изменить или сбросить настройки",
    ),
    (
        "get",
        "/storage/settings",
        "Настройки",
        "Формат хранения настроек и истории",
    ),
    (
        "post",
        "/storage/settings",
        "Настройки",
        "Выбрать JSON или redb",
    ),
    ("get", "/tmdb/settings", "Поиск", "Параметры TMDB"),
    (
        "post",
        "/tmdb/posters",
        "Поиск",
        "Найти постеры по названию",
    ),
    ("get", "/search", "Поиск", "Поиск в локальном индексе RuTor"),
    ("post", "/rutor/update", "Поиск", "Обновить индекс RuTor"),
    ("get", "/torznab/search", "Поиск", "Поиск через Torznab"),
    (
        "post",
        "/torznab/test",
        "Поиск",
        "Проверить индексатор Torznab",
    ),
    (
        "get",
        "/msx/start.json",
        "Media Station X",
        "Параметры запуска",
    ),
    (
        "post",
        "/msx/start.json",
        "Media Station X",
        "Задать стартовое меню",
    ),
    (
        "get",
        "/msx/library.json",
        "Media Station X",
        "Страница библиотеки",
    ),
    (
        "get",
        "/msx/files/{hash}",
        "Media Station X",
        "Страница файлов раздачи",
    ),
    (
        "get",
        "/msx/trn",
        "Media Station X",
        "Проверить наличие раздачи в библиотеке",
    ),
    (
        "post",
        "/msx/trn",
        "Media Station X",
        "Обновить метку активности плеера",
    ),
    (
        "get",
        "/waf",
        "Управление",
        "Правила доступа и предупреждения",
    ),
    (
        "post",
        "/waf",
        "Управление",
        "Изменить правила доступа и защиты",
    ),
    (
        "get",
        "/waf/activity",
        "Управление",
        "Журнал запросов, клиенты и временные блокировки",
    ),
    (
        "post",
        "/waf/control",
        "Управление",
        "Временно заблокировать IP, снять блокировку или очистить журнал",
    ),
    (
        "get",
        "/ssl/status",
        "Управление",
        "Состояние HTTPS и сертификата",
    ),
    ("post", "/mcp", "Управление", "Локальный MCP через JSON-RPC"),
    (
        "post",
        "/power",
        "Управление",
        "Включить или приостановить раздачи",
    ),
    (
        "post",
        "/shutdown",
        "Управление",
        "Остановить сервер и закрыть базу",
    ),
];

pub(super) const CAST: &[Route] = &[
    (
        "post",
        "/cast/open",
        "Плеер",
        "Выдать доступ приёмнику Cast к одному файлу",
    ),
    (
        "post",
        "/cast/close/{id}",
        "Плеер",
        "Отозвать доступ и освободить сеанс Cast",
    ),
];

pub(super) const HLS: &[Route] = &[
    ("get", "/gst/echo", "HLS", "Движок и поддерживаемые кодеки"),
    (
        "get",
        "/gst/settings",
        "HLS",
        "Настройки и значения по умолчанию",
    ),
    ("post", "/gst/settings", "HLS", "Изменить конфигурацию HLS"),
    (
        "get",
        "/gst/{id}/probe",
        "HLS",
        "Узнать формат и доступные дорожки",
    ),
    (
        "get",
        "/gst/{id}/master.m3u8",
        "HLS",
        "Открыть сеанс воспроизведения",
    ),
    (
        "get",
        "/gst/{id}/video.m3u8",
        "HLS",
        "Плейлист выбранной дорожки",
    ),
    (
        "get",
        "/gst/{id}/init.mp4",
        "HLS",
        "Инициализация плеера fMP4",
    ),
    ("get", "/gst/{id}/seg/{name}", "HLS", "Видеосегмент fMP4"),
    (
        "get",
        "/gst/{id}/subs/{name}",
        "HLS",
        "Плейлист или сегмент WebVTT",
    ),
    (
        "get",
        "/gst/{id}/heartbeat",
        "HLS",
        "Продлить сеанс и получить сводку кэша",
    ),
    (
        "head",
        "/gst/{id}/heartbeat",
        "HLS",
        "Продлить сеанс без загрузки статистики",
    ),
    ("get", "/gst/remove", "HLS", "Закрыть один сеанс"),
];

pub(super) const TLS: &[Route] = &[
    (
        "get",
        "/ssl/cert",
        "Управление",
        "Скачать публичный сертификат",
    ),
    (
        "post",
        "/ssl/upload",
        "Управление",
        "Загрузить сертификат и ключ PEM",
    ),
    (
        "post",
        "/ssl/selfsigned",
        "Управление",
        "Выбрать самоподписанный сертификат",
    ),
    (
        "post",
        "/ssl/regenerate",
        "Управление",
        "Заменить самоподписанный сертификат",
    ),
    (
        "post",
        "/ssl/paths",
        "Управление",
        "Указать локальные файлы PEM",
    ),
];

pub(super) const DLNA: &[Route] = &[
    ("get", "/dlna/device.xml", "DLNA", "Описание устройства"),
    ("get", "/dlna/{name}/scpd.xml", "DLNA", "Описание службы"),
    ("post", "/dlna/{name}/control", "DLNA", "Запрос SOAP"),
];

pub(super) const DAV: &[Route] = &[(
    "get",
    "/dav/{path}",
    "WebDAV",
    "Прочитать файл из виртуального каталога",
)];

pub(super) const PROBE: &[Route] = &[(
    "get",
    "/ffp/{hash}/{id}",
    "Плеер",
    "Разобрать дорожки через ffprobe",
)];

pub(super) const IMDB: &[Route] = &[(
    "get",
    "/msx/imdb/{id}",
    "Media Station X",
    "Постер IMDb или данные карточки по идентификатору с .json",
)];

pub(super) const PROXY: &[Route] = &[
    (
        "get",
        "/msx/proxy",
        "Media Station X",
        "Получить данные с разрешённого сервера",
    ),
    (
        "post",
        "/msx/proxy",
        "Media Station X",
        "Передать запрос разрешённому серверу",
    ),
];

#[cfg(feature = "msx-files")]
pub(super) const FILES: &[Route] = &[
    (
        "get",
        "/files",
        "Media Station X",
        "Текущий каталог медиафайлов",
    ),
    (
        "post",
        "/files",
        "Media Station X",
        "Выбрать подпапку или закрыть доступ",
    ),
    (
        "get",
        "/files/",
        "Media Station X",
        "Список папок и медиафайлов",
    ),
    (
        "get",
        "/files/{path}",
        "Media Station X",
        "Чтение локального медиафайла",
    ),
    (
        "get",
        "/msx/local/",
        "Media Station X",
        "Локальные медиафайлы на телевизоре",
    ),
    (
        "get",
        "/msx/local/{path}",
        "Media Station X",
        "Содержимое папки на телевизоре",
    ),
];

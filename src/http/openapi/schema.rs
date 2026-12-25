use serde_json::{Value, json};

use super::{App, body, routes};
use crate::http::security::{secure_cookie, sessions::cookie_name};

pub(super) fn document(app: &App) -> Value {
    let args = &app.library.args;
    let mut paths = json!({});
    let groups = [
        (true, routes::COMMON),
        #[cfg(feature = "desktop-updates")]
        (app.updates.is_some(), routes::UPDATES),
        (args.httpauth, routes::SECURITY),
        (args.msx && !args.offline, routes::IMDB),
        (!args.msx_proxy_origin.is_empty(), routes::PROXY),
        #[cfg(feature = "msx-files")]
        (app.media_share.is_some(), routes::FILES),
        (!args.httpauth && args.embedded.is_none(), routes::CAST),
        (app.has_hls(), routes::HLS),
        (args.ssl, routes::TLS),
        (app.library.settings().enable_dlna, routes::DLNA),
        (args.webdav, routes::DAV),
        (
            cfg!(any(feature = "external-media", target_os = "android")),
            routes::PROBE,
        ),
    ];
    for (enabled, routes) in groups {
        if enabled {
            for &(method, path, tag, summary) in routes {
                paths[path][method] = operation(method, path, tag, summary);
            }
        }
    }

    let mut spec = json!({
        "openapi": "3.0.3",
        "info": {
            "title": "CrabServer",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "HTTP API CrabServer для PRISMA, Lampa, VoKino и других приложений с поддержкой TorrServer. Доступность методов зависит от настроек сервера и прав клиента. Размеры в байтах, время в секундах. Справочник работает в режиме чтения."
        },
        "servers": [{"url": "/"}],
        "paths": paths
    });
    if args.httpauth {
        spec["components"] = json!({
            "securitySchemes": {
                "basicAuth": {"type": "http", "scheme": "basic"},
                "deviceKey": {"type": "http", "scheme": "bearer"},
                "panelSession": {
                    "type": "apiKey",
                    "in": "cookie",
                    "name": cookie_name(secure_cookie(app))
                }
            }
        });
        spec["security"] = json!([{"basicAuth": []}, {"deviceKey": []}, {"panelSession": []}]);
        spec["paths"]["/auth/login"]["post"]["security"] = json!([]);
        for verb in ["get", "post"] {
            spec["paths"]["/security"][verb]["security"] =
                json!([{"basicAuth": []}, {"panelSession": []}]);
            if spec["paths"].get("/updates").is_some() {
                spec["paths"]["/updates"][verb]["security"] =
                    json!([{"basicAuth": []}, {"panelSession": []}]);
            }
        }
        spec["paths"]["/echo"]["get"]["security"] = json!([]);
        if args.public_media {
            for path in [
                "/play/{hash}/{id}",
                "/stream",
                "/subs/{hash}/{id}",
                "/playlist",
            ] {
                spec["paths"][path]["get"]["security"] =
                    json!([{}, {"basicAuth": []}, {"deviceKey": []}, {"panelSession": []}]);
            }
        }
        if args.searchwa {
            for path in ["/search", "/torznab/search"] {
                spec["paths"][path]["get"]["security"] = json!([]);
            }
        }
    }
    spec
}

fn operation(method: &str, path: &str, tag: &str, summary: &str) -> Value {
    let mut value = json!({
        "tags": [tag],
        "summary": summary,
        "parameters": parameters(method, path),
        "responses": responses(method, path)
    });
    if method == "post"
        && let Some(request) = body::request(path)
    {
        value["requestBody"] = request;
    }
    let note = match (method, path) {
        ("get", "/echo") => {
            "Настоящая версия всегда есть в X-CrabServer-Version. Для VoKino ответ начинается с маркера протокола 1.2."
        }
        ("get", "/waf/activity") => {
            "Только для администратора. Для следующей страницы передайте id последнего события в before. Время time указано в миллисекундах Unix. Счётчики относятся ко всему журналу."
        }
        ("post", "/waf") => {
            "Используйте checked=true для защиты от потери доступа. При отсутствии protection текущая защита сохранится. Объект protection полностью заменяет параметры защиты."
        }
        ("post", "/shutdown") => {
            "Останавливает процесс по команде администратора. Требуются application/json и confirm=true. \
             Переход по ссылке не завершает работу сервера."
        }
        ("post", "/torrents") => {
            "Для add требуется link. Для get, magnet, set, drop и rem требуется hash. \
             Команда playlink принимает hash, file_index и player_ip и возвращает ticket и expires_in в секундах. \
             Для неё нужны HTTPS и права пользователя или администратора. \
             Команда drop освобождает кэш, rem удаляет запись, wipe очищает всю библиотеку. \
             Сторонним веб-плеерам недоступны set, rem, drop_active и wipe."
        }
        ("post", "/viewed") => {
            "Сторонние веб-плееры могут читать историю и сохранять позицию. Команда rem им недоступна."
        }
        ("post", "/settings") => {
            "Команда defaults только возвращает исходные значения. Команда def сбрасывает настройки. Через set передайте изменённые поля в sets. Команда discovery возвращает администратору доступные интерфейсы Bonjour, автоматическое имя и параметры запуска."
        }
        ("get", "/stream") => {
            "Для просмотра передайте play, для предзагрузки preload, для проверки состояния stat. \
             Параметр preload=external ограничивает предзагрузку для внешнего плеера до 8 МиБ \
             при AdaptivePreload=true или для видео при SmartStart=true."
        }
        ("get", "/gst/{id}/master.m3u8") => {
            "Вместо id укажите info hash. Для независимого сеанса задайте sid. Сегменты и плейлисты запрашивайте по ссылкам из ответа."
        }
        ("get", "/dav/{path}") => {
            "Поддерживаются GET, HEAD, OPTIONS и PROPFIND. Путь может включать несколько каталогов."
        }
        _ => return value,
    };
    value["description"] = json!(note);
    value
}

fn ranged(path: &str) -> bool {
    matches!(
        path,
        "/stream" | "/play/{hash}/{id}" | "/download/{size}" | "/dav/{path}" | "/files/{path}"
    )
}

fn parameters(method: &str, path: &str) -> Vec<Value> {
    let mut params = Vec::new();
    let text = json!({"type": "string"});
    let count = json!({"type": "integer", "minimum": 0});
    let index = json!({"type": "integer", "minimum": 1});
    for part in path.split('/') {
        if let Some(name) = part.strip_prefix('{').and_then(|v| v.strip_suffix('}')) {
            let schema = match name {
                "hash" => body::hash(),
                "size" => {
                    json!({"type": "integer", "minimum": 0, "maximum": 1048576, "description": "МиБ"})
                }
                "id" if !path.starts_with("/gst/")
                    && !path.starts_with("/cast/")
                    && !path.starts_with("/msx/") =>
                {
                    index.clone()
                }
                _ => text.clone(),
            };
            params.push(json!({"name": name, "in": "path", "required": true, "schema": schema}));
        }
    }
    if ranged(path) {
        params.push(json!({
            "name": "Range", "in": "header", "schema": text, "example": "bytes=0-65535"
        }));
    }
    let mut query = |name: &str, required: bool, schema: &Value| {
        params.push(json!({
            "name": name, "in": "query", "required": required, "schema": schema
        }));
    };
    match path {
        "/stream" => {
            query("link", true, &text);
            query("index", false, &index);
            query(
                "ticket",
                false,
                &json!({
                    "type": "string",
                    "description": "Временное разрешение от playlink для одного файла и IP. Передайте вместе с play."
                }),
            );
            query(
                "preload",
                false,
                &json!({"type": "string", "enum": ["", "1", "external"]}),
            );
            for flag in ["play", "stat", "m3u", "save"] {
                query(flag, false, &json!({"type": "string", "enum": ["1"]}));
            }
            query("title", false, &text);
            query("category", false, &body::category());
            query("poster", false, &text);
        }
        "/playlist" => {
            query("hash", true, &body::hash());
            query("index", false, &index);
            query("fromlast", false, &json!({"type": "string", "enum": ["1"]}));
        }
        "/playlistall/all.m3u" => {
            query("search", false, &text);
            query("category", false, &text);
        }
        "/subs/{hash}/{id}" => {
            query("track", false, &index);
            query(
                "format",
                false,
                &json!({"type": "string", "enum": ["vtt", "original"]}),
            );
            query(
                "encoding",
                false,
                &json!({"type": "string", "enum": ["utf-8", "windows-1251"]}),
            );
        }
        "/search" | "/torznab/search" => {
            query("query", true, &text);
            if path == "/torznab/search" {
                query("index", false, &count);
            }
        }
        "/gst/{id}/probe" => query("index", true, &index),
        "/gst/{id}/master.m3u8" => {
            query("index", true, &index);
            query("audio", false, &count);
            query("seconds", false, &count);
            query(
                "sid",
                false,
                &json!({"type": "string", "pattern": "^[a-zA-Z0-9_-]{1,64}$"}),
            );
        }
        "/gst/{id}/video.m3u8" => query("seconds", false, &count),
        "/gst/{id}/init.mp4" => query("segment", false, &count),
        "/gst/remove" => query("hash", true, &text),
        "/msx/trn" => query("hash", method == "get", &body::hash()),
        "/msx/proxy" => {
            query("url", true, &json!({"type": "string", "format": "uri"}));
            query("header", false, &json!({"type": "array", "items": text}));
        }
        "/msx/files/{hash}" | "/msx/library.json" | "/files/" | "/msx/local/"
        | "/msx/local/{path}" => query("offset", false, &count),
        "/waf" if method == "post" => query("checked", false, &json!({"type": "boolean"})),
        "/waf/activity" => {
            query(
                "kind",
                false,
                &json!({
                    "type": "string",
                    "enum": ["all", "denied", "bots", "traps", "errors", "playback"]
                }),
            );
            query("ip", false, &text);
            query(
                "site",
                false,
                &json!({"type": "string", "description": "Точный домен источника"}),
            );
            query(
                "bot",
                false,
                &json!({"type": "string", "description": "Название бота из agents", "maxLength": 64}),
            );
            query("q", false, &json!({"type":"string", "maxLength":128}));
            query("before", false, &count);
            query(
                "limit",
                false,
                &json!({
                    "type":"integer", "minimum":1, "maximum":200, "default":60
                }),
            );
        }
        _ => {}
    }
    params
}

fn responses(method: &str, path: &str) -> Value {
    let mut entries = json!({
        "default": {"description": "Ошибка запроса, прав доступа или обработки"}
    });
    if method == "head" || path == "/cast/close/{id}" {
        entries["204"] = json!({"description": "Готово, без тела ответа"});
        return entries;
    }
    let mut success = json!({"description": "Запрос выполнен"});
    let mime = match path {
        "/echo" | "/stat" => "text/plain",
        "/magnets" => "text/html",
        "/ssl/cert" => "application/x-x509-ca-cert",
        "/playlist" | "/playlistall/all.m3u" => "audio/x-mpegurl",
        "/shutdown" => "",
        "/msx/start.json" | "/files" if method == "post" => "",
        "/files/" => "text/html",
        _ if path.starts_with("/dlna/") => "text/xml",
        _ if path.ends_with(".m3u8") => "application/vnd.apple.mpegurl",
        _ if path.ends_with(".mp4") || path.contains("/seg/") => "video/mp4",
        _ if ranged(path) => "application/octet-stream",
        _ => "application/json",
    };
    if !mime.is_empty() {
        let schema = match mime {
            "application/json" => json!({}),
            "video/mp4" | "application/octet-stream" => {
                json!({"type": "string", "format": "binary"})
            }
            _ => json!({"type": "string"}),
        };
        success["content"] = json!({(mime): {"schema": schema}});
    }
    if path == "/msx/imdb/{id}" {
        entries["307"] = json!({"description": "Ссылка на изображение постера"});
    }
    if path == "/auth/login" {
        success["description"] = json!("Сеанс создан или требуется второй фактор");
        success["content"]["application/json"]["schema"] = json!({
            "oneOf": [
                {
                    "type": "object",
                    "required": ["role"],
                    "properties": {
                        "role": {"type": "string", "enum": ["admin", "user", "viewer"]}
                    }
                },
                {
                    "type": "object",
                    "description": "Повторите запрос с именем, паролем и кодом подтверждения",
                    "required": ["second_factor"],
                    "properties": {
                        "second_factor": {"type": "boolean", "enum": [true]}
                    }
                }
            ]
        });
    }
    if path == "/echo" {
        success["headers"] = json!({"X-CrabServer-Version": {"schema": {"type": "string"}}});
        success["content"]["text/plain"]["example"] = json!(crate::VERSION);
    }
    if path == "/torrents" {
        success["headers"] = json!({
            "X-CrabServer-Playback": {
                "description": "В ответе на add или get сообщает о поддержке playlink.",
                "schema": {"type": "string", "enum": ["ticket-v1"]}
            }
        });
    }
    if path == "/stream" {
        success["content"]["audio/x-mpegurl"] = json!({"schema": {"type": "string"}});
        success["content"]["application/json"] = json!({"schema": {}});
    }
    if path == "/subs/{hash}/{id}" {
        success["content"]["text/vtt"] = json!({"schema": {"type": "string"}});
        success["content"]["text/plain"] = json!({"schema": {"type": "string"}});
    }
    if path == "/gst/{id}/subs/{name}" {
        success["content"] = json!({
            "text/vtt": {"schema": {"type": "string"}},
            "application/vnd.apple.mpegurl": {"schema": {"type": "string"}}
        });
    }
    if ranged(path) {
        entries["206"] = json!({"description": "Запрошенная часть файла"});
        entries["416"] = json!({"description": "Диапазон за пределами файла"});
    }
    entries["200"] = success;
    entries
}

//! Request schemas use examples, never the active server's settings.

use serde_json::{Value, json};

const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

fn object(required: &[&str], properties: Value) -> Value {
    let mut schema = json!({"type": "object", "properties": properties});
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

fn actions(values: &[&str]) -> Value {
    json!({"type": "string", "enum": values})
}

pub(super) fn hash() -> Value {
    json!({"type": "string", "description": "Info hash раздачи", "example": HASH})
}

pub(super) fn category() -> Value {
    json!({
        "type": "string",
        "description": "Пустая строка включает автоматическое определение. \
            Можно указать movie, tv, music, other, свою категорию или uncategorized для раздачи без категории."
    })
}

fn binary() -> Value {
    json!({"type": "string", "format": "binary"})
}

fn payload(media: &str, required: bool, schema: Value) -> Value {
    json!({"required": required, "content": {(media): {"schema": schema}}})
}

fn protection() -> Value {
    let rules = json!({"type":"string"});
    let threshold = json!({"type":"integer", "minimum":0, "maximum":100});
    let categories = actions(&[
        "scanners",
        "search",
        "ai",
        "seo",
        "social",
        "monitoring",
        "other",
        "tools",
        "empty",
    ]);
    object(
        &[],
        json!({
            "journal": actions(&["all", "security", "off"]),
            "robots_disallow": {"type":"boolean", "default":true},
            "rate_limit": {"type":"integer", "minimum":0, "maximum":1000},
            "traps": {"type":"boolean"},
            "trap_threshold": threshold,
            "auth_threshold": threshold,
            "ban_minutes": {"type":"integer", "minimum":1, "maximum":1440},
            "extra_traps": rules,
            "deny_agents": rules,
            "allow_agents": rules,
            "bot_categories": {"type":"array", "items":categories, "uniqueItems":true}
        }),
    )
}

pub(super) fn request(path: &str) -> Option<Value> {
    let text = json!({"type": "string"});
    let flag = json!({"type": "boolean"});
    let index = json!({"type": "integer", "minimum": 1});
    let config = json!({"type": "object", "additionalProperties": true});
    let schema = match path {
        "/auth/login" => object(
            &["name", "password"],
            json!({
                "name": text,
                "password": {"type":"string","format":"password","writeOnly":true},
                "code": {"type":"string","writeOnly":true}
            }),
        ),
        "/auth/logout" => object(&[], json!({})),
        "/updates" => json!({
            "oneOf": [
                object(&["action"], json!({"action": actions(&["check"]), "manual": flag})),
                object(&["action", "version"], json!({
                    "action": actions(&["install"]),
                    "version": {"type": "string", "description": "Значение latest из GET /updates."}
                })),
                object(&["action"], json!({"action": actions(&["cancel"])}))
            ],
            "description": "Для установки и отмены нужен прямой доступ администратора с этого компьютера и Origin локальной панели."
        }),
        "/security" => object(
            &["action"],
            json!({
                "action": actions(&["create", "update", "remove", "issue", "revoke", "disconnect",
                    "begin_totp", "enable_totp", "disable_totp"]),
                "name": text,
                "role": actions(&["admin", "user", "viewer"]),
                "max_streams": {"type":"integer","minimum":0,"maximum":100},
                "disabled": flag,
                "password": {"type":"string","format":"password","writeOnly":true},
                "current_password": {"type":"string","format":"password","writeOnly":true},
                "code": {"type":"string","writeOnly":true},
                "label": text,
                "id": text
            }),
        ),
        "/torrents" => object(
            &["action"],
            json!({
                "action": actions(&[
                    "summary", "list", "get", "playlink", "magnet", "add", "set",
                    "drop", "rem", "drop_active", "wipe",
                ]),
                "hash": hash(),
                "file_index": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Для playlink укажите id файла из file_stats."
                },
                "player_ip": {
                    "type": "string",
                    "description": "Для playlink укажите IPv4 или IPv6 плеера.",
                    "example": "198.51.100.11"
                },
                "link": {"type": "string", "description": "Для add укажите magnet, info hash или URL .torrent."},
                "save_to_db": flag,
                "title": text,
                "poster": text,
                "category": category(),
                "data": text
            }),
        ),
        "/cache" => object(
            &["action", "hash"],
            json!({
                "action": actions(&["stats", "get"]),
                "hash": hash(),
                "playback_file": {"type": "integer", "minimum": 1, "description": "Для get вернуть только статистику воспроизведения и проверенные диапазоны байтов выбранного файла."},
                "peers": {"type": "boolean", "description": "Список пиров доступен администратору в режиме stats."}
            }),
        ),
        "/viewed" => object(
            &["action"],
            json!({
                "action": actions(&["list", "set", "rem"]),
                "hash": hash(),
                "file_index": {"type": "integer", "description": "Номер файла от 1. Для удаления всей истории раздачи укажите -1."},
                "timecode": {"type": "number", "minimum": 0, "description": "Секунды"}
            }),
        ),
        "/settings" => object(
            &["action"],
            json!({
                "action": actions(&["get", "defaults", "discovery", "set", "def"]),
                "sets": {
                    "type": "object",
                    "example": {"CacheSize": 67108864, "PreloadCache": 50},
                    "properties": {
                        "EnableBonjour": {"type": "boolean"},
                        "FriendlyName": {"type": "string"},
                        "MDNSHostname": {
                            "type": "string",
                            "description": "Имя хоста с .local или без него. Пустая строка возвращает автоматическое имя."
                        },
                        "MDNSInterfaces": {
                            "type": "array",
                            "items": {"type": "string"},
                            "maxItems": 32,
                            "description": "Имена интерфейсов Bonjour. Пустой список включает автоматический выбор."
                        }
                    }
                }
            }),
        ),
        "/gst/settings" => object(
            &["action"],
            json!({
                "action": actions(&["set", "def"]),
                "config": config
            }),
        ),
        "/cast/open" => object(
            &["hash", "index", "audio", "hls"],
            json!({
                "hash": hash(),
                "index": index,
                "audio": {"type": "integer", "minimum": 0},
                "hls": flag
            }),
        ),
        "/power" => object(&["enabled"], json!({"enabled": flag})),
        "/shutdown" => object(
            &["confirm"],
            json!({"confirm": {"type": "boolean", "enum": [true]}}),
        ),
        "/storage/settings" => object(
            &[],
            json!({
                "settings": actions(&["json", "redb"]),
                "viewed": actions(&["json", "redb"])
            }),
        ),
        "/tmdb/posters" => object(
            &["title", "language"],
            json!({
                "title": text,
                "language": actions(&["ru", "en"])
            }),
        ),
        "/torznab/test" => object(
            &["host"],
            json!({
                "host": text,
                "key": {"type": "string", "format": "password"}
            }),
        ),
        "/waf" => object(
            &["whitelist", "blacklist", "referers"],
            json!({
                "whitelist": text,
                "blacklist": text,
                "referers": text,
                "allow_all_players": {"type": "boolean"},
                "strict_playback": flag,
                "player_origins": text,
                "protection": protection()
            }),
        ),
        "/waf/control" => json!({
            "oneOf": [
                object(&["action"], json!({"action": actions(&["clear"])})),
                object(&["action","ip"], json!({"action": actions(&["unban"]), "ip":text})),
                object(&["action","ip","minutes"], json!({
                    "action": actions(&["ban"]),
                    "ip":text,
                    "minutes":{"type":"integer","minimum":1,"maximum":1440}
                }))
            ]
        }),
        "/ssl/paths" => object(&["cert", "key"], json!({"cert": text, "key": text})),
        "/files" => {
            json!({"type": "string", "description": "Подпапка внутри --msx-files, точка для корня или пустая строка для отключения"})
        }
        "/msx/proxy" => return Some(payload("application/octet-stream", false, binary())),
        "/msx/start.json" => {
            json!({"type": "string", "description": "content:…, menu:… или пустая строка"})
        }
        "/msx/trn" => object(&["data"], json!({"data": text})),
        "/mcp" => json!({
            "type": "object",
            "example": {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}
        }),
        "/torrent/upload" => {
            let form = object(
                &["file"],
                json!({
                    "file": {"type": "array", "items": binary(), "minItems": 1, "maxItems": 32},
                    "title": text,
                    "category": category(),
                    "poster": text,
                    "data": text,
                    "save": flag
                }),
            );
            return Some(payload("multipart/form-data", true, form));
        }
        "/ssl/upload" => {
            let form = object(&["cert", "key"], json!({"cert": binary(), "key": binary()}));
            return Some(payload("multipart/form-data", true, form));
        }
        "/dlna/{name}/control" => return Some(payload("text/xml", true, text)),
        _ => return None,
    };
    Some(payload("application/json", path != "/msx/trn", schema))
}

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::{
    Session,
    dialog::{Action, Button, Lang, Reply},
};
use crate::config::{Args, MIB, Settings};

fn preset(input: &str) -> Result<Value> {
    let lowercase = input.to_lowercase();
    let mut patch = json!({});
    match lowercase.as_str() {
        "performance" | "perf" | "производительность" => {
            return Ok(json!({
                "CacheSize": 512 * MIB,
                "PreloadCache": 95,
                "ReaderReadAHead": 100,
                "ConnectionsLimit": 100,
                "TorrentDisconnectTimeout": 60,
                "PeersListenPort": 0,
                "DownloadRateLimit": 0,
                "UploadRateLimit": 0,
                "RetrackersMode": 1,
                "ResponsiveMode": true,
            }));
        }
        "streaming" | "stream" | "стриминг" => {
            return Ok(json!({
                "CacheSize": 256 * MIB,
                "PreloadCache": 75,
                "ReaderReadAHead": 95,
                "ConnectionsLimit": 50,
                "ResponsiveMode": true,
            }));
        }
        "storage" | "store" | "хранение" => {
            return Ok(json!({
                "CacheSize": 64 * MIB,
                "PreloadCache": 25,
                "ReaderReadAHead": 50,
                "RemoveCacheOnDrop": true,
            }));
        }
        "low" | "minimal" | "минимум" => {
            return Ok(json!({
                "CacheSize": 64 * MIB,
                "PreloadCache": 25,
                "ReaderReadAHead": 50,
                "ConnectionsLimit": 25,
                "TorrentDisconnectTimeout": 30,
            }));
        }
        "default" | "def" | "сброс" => {
            // Only reset fields managed by the bot. Never reset credentials,
            // source lists, disk paths or unrelated playback preferences.
            let defaults = serde_json::to_value(Settings::default())?;
            for key in [
                "CacheSize",
                "PreloadCache",
                "ReaderReadAHead",
                "ConnectionsLimit",
                "TorrentDisconnectTimeout",
                "DownloadRateLimit",
                "UploadRateLimit",
                "PeersListenPort",
                "ResponsiveMode",
                "RetrackersMode",
                "RemoveCacheOnDrop",
            ] {
                patch[key] = defaults[key].clone();
            }
            return Ok(patch);
        }
        _ => {}
    }
    let mut tokens = lowercase.split_whitespace();
    while let Some(key) = tokens.next() {
        let value: u64 = tokens.next().context("missing value")?.parse()?;
        let (field, value) = match key {
            "cache" if (1..=32768).contains(&value) => ("CacheSize", value * MIB),
            "preload" if value <= 100 => ("PreloadCache", value),
            "ahead" if (5..=100).contains(&value) => ("ReaderReadAHead", value),
            "conn" | "connections" if (1..=512).contains(&value) => ("ConnectionsLimit", value),
            "timeout" if value > 0 => ("TorrentDisconnectTimeout", value),
            "down" | "download" => ("DownloadRateLimit", value),
            "up" | "upload" => ("UploadRateLimit", value),
            _ => anyhow::bail!("unsupported preset field"),
        };
        patch[field] = json!(value);
    }
    ensure!(patch != json!({}), "empty preset");
    Ok(patch)
}

fn summary(lang: Lang, args: &Args, settings: &Settings) -> String {
    format!(
        "{} {} MiB · {} {} MiB\n{} {}% · {} {}%\n{} {} · {} {} s\n↓ {} KiB/s · ↑ {} KiB/s",
        lang.t("Кэш", "Cache"),
        settings.cache_size / MIB,
        lang.t("доступно", "effective"),
        settings.capacity(args) / MIB,
        lang.t("Предзагрузка", "Preload"),
        settings.preload_cache,
        lang.t("вперёд", "ahead"),
        settings.reader_read_a_head,
        lang.t("Соединения", "Connections"),
        settings.connections_limit,
        lang.t("таймаут", "timeout"),
        settings.torrent_disconnect_timeout,
        settings.download_rate_limit,
        settings.upload_rate_limit,
    )
}

impl Session<'_> {
    pub(super) fn settings(&self, lang: Lang) -> Reply {
        let library = &self.app.library;
        let info = summary(lang, &library.args, &library.settings());
        if library.args.rdb {
            return Reply::text(info);
        }
        Reply::text(format!("{info}\n\n/preset cache 128 preload 50"))
            .row(vec![
                Button::command(lang.t("Просмотр", "Streaming"), "/preset streaming"),
                Button::command(lang.t("Экономный", "Low memory"), "/preset low"),
            ])
            .row(vec![
                Button::command(
                    lang.t("Производительность", "Performance"),
                    "/preset performance",
                ),
                Button::command(lang.t("Хранение", "Storage"), "/preset storage"),
            ])
            .row(vec![Button::command(
                lang.t("Сброс профиля", "Reset profile"),
                "/preset default",
            )])
    }

    pub(super) fn preset(&self, lang: Lang, input: &str) -> Result<Reply> {
        let library = &self.app.library;
        let patch = preset(input)?;
        let current = library.settings();
        let next = current.update(patch.clone())?;
        let current = serde_json::to_value(&*current)?;
        let mut lines = vec![
            lang.t("Применить профиль?", "Apply profile?").to_owned(),
            summary(lang, &library.args, &next),
        ];
        for (key, value) in patch.as_object().unwrap() {
            if current[key] != *value {
                lines.push(format!("{key}  {} → {value}", current[key]));
            }
        }
        if lines.len() == 2 {
            return Ok(Reply::text(
                lang.t("Настройки уже применены", "Already configured"),
            ));
        }
        lines.push(
            lang.t(
                "Изменение сетевых параметров может прервать просмотр.",
                "Changing network options may interrupt playback.",
            )
            .to_owned(),
        );
        Ok(Reply::confirm(
            lang,
            lines.join("\n"),
            Action::Settings(patch),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_validate_fields_and_keep_private_configuration() -> Result<()> {
        let original = Settings::default().update(json!({
            "TMDBSettings": {"APIKey":"hidden"},
            "DisableUpload":true
        }))?;
        let next = original.update(preset("cache 128 ahead 75 conn 20 up 22")?)?;
        assert_eq!(next.cache_size, 128 * MIB);
        assert_eq!(next.reader_read_a_head, 75);
        assert_eq!(next.upload_rate_limit, 22);
        let reset = next.update(preset("default")?)?;
        assert_eq!(reset.tmdb_settings["APIKey"], "hidden");
        assert!(reset.disable_upload);
        assert!(preset("preload 101").is_err());
        assert!(preset("cache 128 unsupported 12").is_err());
        Ok(())
    }
}

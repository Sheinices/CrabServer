use std::{collections::BTreeMap, fmt::Write, time::Duration};

use anyhow::{Context, Result, ensure};

use super::{
    Session,
    dialog::{Button, Lang, Reply, truncate},
};
use crate::{
    config::MIB,
    http::playlist,
    library::{Library, Status},
    links::hash_id,
};

const PAGE: usize = 8;

pub(super) fn name(item: &Status) -> &str {
    if !item.labels.title.is_empty() {
        &item.labels.title
    } else if !item.name.is_empty() {
        &item.name
    } else {
        &item.hash
    }
}

fn size(bytes: u64) -> String {
    if bytes >= 1024 * MIB {
        format!("{:.2} GiB", bytes as f64 / (1024 * MIB) as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{} KiB", bytes / 1024)
    }
}

fn page(input: &str, count: usize) -> Result<usize> {
    let n: usize = match input {
        "" | "compact" => 1,
        value => value.parse()?,
    };
    ensure!(
        (1..=count.div_ceil(PAGE).max(1)).contains(&n),
        "invalid page"
    );
    Ok((n - 1) * PAGE)
}

fn navigate(reply: &mut Reply, prefix: &str, offset: usize, count: usize) {
    let mut row = vec![];
    if offset > 0 {
        row.push(Button::command("←", format!("{prefix} {}", offset / PAGE)));
    }
    if offset + PAGE < count {
        row.push(Button::command(
            "→",
            format!("{prefix} {}", offset / PAGE + 2),
        ));
    }
    if !row.is_empty() {
        reply.rows.push(row);
    }
}

pub(super) fn select(library: &Library, selector: &str) -> Result<Status> {
    if let Ok(hash) = hash_id(selector) {
        return library.status(&hash).context("torrent not found");
    }
    let index: usize = selector.parse()?;
    let index = index.checked_sub(1).context("indexes start at one")?;
    library
        .list()
        .into_iter()
        .nth(index)
        .context("invalid torrent index")
}

impl Session<'_> {
    pub(super) fn list(&self, lang: Lang, input: &str) -> Result<Reply> {
        let items = self.app.library.list();
        if items.is_empty() {
            return Ok(Reply::text(lang.t("Библиотека пуста", "Library is empty")));
        }
        let offset = page(input, items.len())?;
        let mut reply = Reply::text(format!(
            "{} · {}",
            lang.t("Раздачи", "Torrents"),
            items.len()
        ));
        for (i, item) in items.iter().enumerate().skip(offset).take(PAGE) {
            let label = format!("{}. {}", i + 1, truncate(name(item), 52));
            if input == "compact" {
                write!(reply.text, "\n{label}")?;
            } else {
                reply.rows.push(vec![Button::command(
                    label,
                    format!("/status {}", item.hash),
                )]);
            }
        }
        navigate(&mut reply, "/list", offset, items.len());
        Ok(reply)
    }

    pub(super) fn overview(&self, lang: Lang) -> Reply {
        let library = &self.app.library;
        let items = library.list();
        let active = items.iter().filter(|item| !item.in_database()).count();
        let received: u64 = items.iter().map(|item| item.transfer.bytes_read_data).sum();
        let sent: u64 = items
            .iter()
            .map(|item| item.transfer.bytes_written_data)
            .sum();
        let speed: u64 = items.iter().map(|item| item.transfer.download_speed).sum();
        let upload: u64 = items.iter().map(|item| item.transfer.upload_speed).sum();
        Reply::text(format!(
            "{}\n{} · {active}/{}\n{} · {} / {}\n↓ {} · {}/s\n↑ {} · {}/s",
            crate::VERSION,
            lang.t("Активны", "Active"),
            items.len(),
            lang.t("Кэш", "Cache"),
            size(library.cache_bytes()),
            size(library.engine.reserved_bytes()),
            size(received),
            size(speed),
            size(sent),
            size(upload),
        ))
        .row(vec![
            Button::command(lang.t("Библиотека", "Library"), "/list"),
            Button::command(lang.t("Обновить", "Refresh"), "/stats"),
        ])
    }

    pub(super) fn status(&self, lang: Lang, item: &Status) -> Reply {
        let hash = &item.hash;
        let stats = &item.transfer;
        let mut reply = Reply::text(format!(
            "{}\n{} · {}\n{}\n{} {} · {} {}\n↓ {} · {}/s\n↑ {} · {}/s",
            truncate(name(item), 240),
            size(item.torrent_size),
            item.stat_string,
            hash,
            lang.t("Пиров", "Peers"),
            stats.active_peers,
            lang.t("сидов", "seeds"),
            stats.connected_seeders,
            size(stats.bytes_read_data),
            size(stats.download_speed),
            size(stats.bytes_written_data),
            size(stats.upload_speed),
        ))
        .row(vec![
            Button::command(lang.t("Файлы", "Files"), format!("/files {hash}")),
            Button::command(lang.t("Кэш", "Cache"), format!("/cache {hash}")),
            Button::command("M3U", format!("/m3u {hash}")),
        ])
        .row(vec![
            Button::command(lang.t("Обновить", "Refresh"), format!("/status {hash}")),
            Button::command(lang.t("Остановить", "Stop"), format!("/drop {hash}")),
        ]);
        if !self.app.library.args.rdb {
            reply.rows.push(vec![Button::command(
                lang.t("Удалить", "Remove"),
                format!("/remove {hash}"),
            )]);
        }
        reply
    }

    pub(super) fn cache(&self, lang: Lang, item: &Status) -> Result<Reply> {
        let Some(live) = self.app.library.active(&item.hash).and_then(|a| a.live()) else {
            return Ok(Reply::text(lang.t("Кэш свободен", "Cache is idle")));
        };
        let cache = &live.cache;
        let mut text = format!(
            "{}\n{} · {} / {}\n",
            truncate(name(item), 200),
            lang.t("Кэш", "Cache"),
            size(cache.filled()),
            size(cache.capacity),
        );
        for reader in live.readers().into_iter().take(6) {
            writeln!(
                text,
                "{} {} · {} {}",
                lang.t("Позиция", "Position"),
                size(reader.position),
                lang.t("впереди", "ahead"),
                size(cache.buffered_ahead(reader.position, reader.window_end)),
            )?;
        }
        for (i, (ready, pending, total)) in cache.piece_map().coverage().enumerate() {
            if i % 24 == 0 {
                text.push('\n');
            }
            text.push(if u64::from(ready) == total {
                '█'
            } else if ready + pending > 0 {
                '▒'
            } else {
                '·'
            });
        }
        text.push_str(lang.t(
            "\n█ готово   ▒ часть   · пусто",
            "\n█ ready   ▒ partial   · empty",
        ));
        Ok(Reply::text(text).row(vec![Button::command(
            lang.t("Обновить", "Refresh"),
            format!("/cache {}", item.hash),
        )]))
    }

    pub(super) fn categories(&self, lang: Lang) -> Result<Reply> {
        let mut counts = BTreeMap::<String, usize>::new();
        for item in self.app.library.list() {
            let key = if item.labels.category.is_empty() {
                lang.t("Без категории", "Uncategorized").to_owned()
            } else {
                item.labels.category
            };
            *counts.entry(key).or_default() += 1;
        }
        let mut text = lang.t("Категории", "Categories").to_owned();
        for (name, count) in counts.into_iter().take(40) {
            write!(text, "\n{name} · {count}")?;
        }
        Ok(Reply::text(text))
    }

    pub(super) fn viewed(&self, lang: Lang, filter: &str) -> Result<Reply> {
        let library = &self.app.library;
        let hash = if filter.is_empty() {
            None
        } else {
            Some(select(library, filter)?.hash)
        };
        let mut text = lang.t("История", "Watch history").to_owned();
        for row in library.store.viewed(hash.as_deref())?.into_iter().take(24) {
            if let Some(item) = library.status(&row.hash) {
                let seconds = row.timecode as u64;
                write!(
                    text,
                    "\n{} · #{} · {}:{:02}",
                    truncate(name(&item), 95),
                    row.file_index,
                    seconds / 60,
                    seconds % 60
                )?;
            }
        }
        Ok(Reply::text(text))
    }

    pub(super) async fn files(
        &self,
        lang: Lang,
        item: Status,
        command: &str,
        input: &str,
    ) -> Result<Reply> {
        let library = &self.app.library;
        let hash = &item.hash;
        let base = self.bot.base(self.app);
        if command == "m3u" {
            return Ok(Reply::text(format!("{base}/playlist?hash={hash}")));
        }
        let active = library.acquire(hash).await?;
        let meta = tokio::time::timeout(Duration::from_secs(12), active.metadata()).await??;
        if command == "files" {
            let offset = page(input, meta.files.len())?;
            let mut reply = Reply::text(truncate(name(&item), 200));
            for file in meta.files.iter().skip(offset).take(PAGE) {
                let label = format!("{}. {}", file.id, truncate(file.basename(), 52));
                reply.rows.push(vec![Button::command(
                    label,
                    format!("/link {hash} {}", file.id),
                )]);
            }
            navigate(
                &mut reply,
                &format!("/files {hash}"),
                offset,
                meta.files.len(),
            );
            return Ok(reply);
        }
        let id = input.split_whitespace().next();
        let file = match id {
            Some(id) => meta.file(id.parse()?),
            None => meta
                .files
                .iter()
                .filter(|f| playlist::playable(f))
                .max_by_key(|file| file.length)
                .or_else(|| meta.files.first()),
        }
        .context("no such file")?;
        if command == "preload" {
            library.preload(&active, file.clone()).await?;
            return Ok(Reply::text(
                lang.t("Предзагрузка запущена", "Preload started"),
            ));
        }
        #[cfg(not(feature = "external-media"))]
        if command == "ffp" {
            anyhow::bail!("ffprobe is unavailable");
        }
        #[cfg(feature = "external-media")]
        if command == "ffp" {
            let info = crate::http::probe::analyze(self.app, active, file)
                .await
                .map_err(|_| anyhow::anyhow!("probe failed"))?;
            return Ok(Reply {
                document: Some(("media.json", serde_json::to_vec_pretty(&info)?)),
                ..Reply::default()
            });
        }
        Ok(Reply::text(format!(
            "{}\n{base}/play/{hash}/{}",
            truncate(file.basename(), 240),
            file.id,
        ))
        .row(vec![Button::command(
            lang.t("Предзагрузить", "Preload"),
            format!("/preload {hash} {}", file.id),
        )]))
    }
}

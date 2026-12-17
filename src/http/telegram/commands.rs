use std::fmt::Write;

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::{
    Session,
    dialog::{Action, Button, Lang, Reply, truncate},
    library::{name, select},
};
use crate::{
    config::MAX_META,
    links::{Source, hash_id},
    metainfo::{Labels, magnet},
};

fn split(text: &str) -> (&str, &str) {
    text.split_once(char::is_whitespace)
        .map_or((text, ""), |(key, rest)| (key, rest.trim()))
}

fn help(lang: Lang, user: i64) -> Reply {
    let instructions = lang.t(
        "Для выбора используйте номер из /list или полный хеш. Можно прислать magnet или файл .torrent.",
        "Select a number from /list or a full hash. You can also send a magnet or .torrent file.",
    );
    let text = format!(
        "{} · ID {user}\n{instructions}\n\n\
         /list · /hash · /categories · /viewed\n\
         /add · /search · /rutor · /torznab\n\
         /status 1 · /cache 1 · /files 1\n\
         /link 1 2 · /preload 1 2 · /ffp 1 2\n\
         /m3u 1 · /m3uall · /stats\n\
         /set 1 Title · /drop 1 · /remove 1\n\
         /export · /import · /clear\n\
         /settings · /preset · /shutdown\n\
         /lang RU · /lang EN",
        crate::VERSION
    );
    Reply::text(text).row(vec![
        Button::command(lang.t("Библиотека", "Library"), "/list"),
        Button::command(lang.t("Статистика", "Stats"), "/stats"),
        Button::command(lang.t("Настройки", "Settings"), "/settings"),
    ])
}

impl Session<'_> {
    pub(super) async fn command(&mut self, user: i64, lang: Lang, text: &str) -> Result<Reply> {
        let library = &self.app.library;
        let (word, args) = split(text);
        if !word.starts_with('/') {
            let lower = word.to_ascii_lowercase();
            if ["magnet:?", "torrs://", "https://", "http://"]
                .iter()
                .any(|p| lower.starts_with(p))
                || hash_id(word).is_ok()
            {
                return self.add(lang, word, args.into()).await;
            }
            return Ok(help(lang, user));
        }

        let command = word
            .trim_start_matches('/')
            .split('@')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if library.args.rdb
            && matches!(
                command.as_str(),
                "set" | "remove" | "clear" | "add" | "import" | "preset"
            )
        {
            return Ok(Reply::text(
                lang.t("Библиотека открыта только для чтения", "Read-only library"),
            ));
        }
        let (selector, rest) = split(args);
        let revision = library.revision();
        match command.as_str() {
            "id" | "help" | "start" => Ok(help(lang, user)),
            "echo" => Ok(Reply::text(crate::VERSION)),
            "lang" => {
                let en = match args.to_ascii_lowercase().as_str() {
                    "en" => true,
                    "ru" => false,
                    _ => return Ok(Reply::text("/lang RU · /lang EN")),
                };
                self.languages.insert(user, en);
                if !library.args.rdb {
                    library.store.save("telegram_languages", &self.languages).await?;
                }
                Ok(help(Lang(en), user))
            }
            "list" => self.list(lang, args),
            "hash" if !args.is_empty() => Ok(Reply::text(select(library, args)?.hash)),
            "hash" => {
                let mut text = lang.t("Хеши", "Hashes").to_owned();
                for (i, item) in library.list().iter().take(80).enumerate() {
                    write!(text, "\n{}. {}", i + 1, item.hash)?;
                }
                Ok(Reply::text(text))
            }
            "categories" => self.categories(lang),
            "viewed" => self.viewed(lang, args),
            "server" | "stats" => Ok(self.overview(lang)),
            "status" | "stat" if args.is_empty() => Ok(self.overview(lang)),
            "status" | "stat" => Ok(self.status(lang, &select(library, selector)?)),
            "cache" | "snake" => self.cache(lang, &select(library, selector)?),
            "m3uall" => Ok(Reply::text(format!("{}/playlistall/all.m3u", self.bot.base(self.app)))),
            "files" | "m3u" | "link" | "play" | "preload" | "ffp" => {
                self.files(lang, select(library, selector)?, &command, rest).await
            }
            "rutor" | "torznab" | "search" => self.search(lang, &command, args).await,
            "add" => self.add(lang, selector, rest.to_owned()).await,
            "set" => {
                ensure!(!rest.is_empty(), "missing title");
                let hash = select(library, selector)?.hash;
                let mut labels = library.record(&hash)?.context("missing torrent")?.labels;
                labels.title = rest.into();
                library.set(&hash, labels).await?;
                Ok(Reply::text(lang.t("Название сохранено", "Title saved")))
            }
            "drop" | "remove" => {
                let item = select(library, selector)?;
                let keep_saved = command == "drop";
                let question = if keep_saved {
                    lang.t("Остановить раздачу", "Stop torrent")
                } else {
                    lang.t("Удалить раздачу", "Remove torrent")
                };
                let prompt = format!("{question} «{}»?", truncate(name(&item), 200));
                Ok(Reply::confirm(lang, prompt, Action::Remove {
                    hash: Some(item.hash), keep_saved, revision,
                }))
            }
            "clear" => Ok(Reply::confirm(
                lang,
                lang.t("Удалить все раздачи из библиотеки?", "Remove all torrents from the library?"),
                Action::Remove { hash: None, keep_saved: false, revision },
            )),
            "shutdown" => Ok(Reply::confirm(
                lang, lang.t("Завершить работу CrabServer?", "Shut down CrabServer?"), Action::Shutdown,
            )),
            "settings" => Ok(self.settings(lang)),
            "preset" if args.is_empty() => Ok(self.settings(lang)),
            "preset" => self.preset(lang, args),
            "export" => Ok(Reply::confirm(lang, lang.t(
                "Отправить сюда список magnet-ссылок без адресов трекеров?",
                "Send a list of magnets without tracker addresses to this chat?",
            ), Action::Export)),
            "import" if args.is_empty() => Ok(Reply::text(lang.t(
                "Отправьте до 20 magnet-ссылок, по одной в строке, после /import или файлом .txt с подписью /import.",
                "Send up to 20 magnets, one per line after /import or in a .txt file captioned /import.",
            ))),
            "import" => self.import(lang, args).await,
            _ => Ok(help(lang, user)),
        }
    }

    pub(super) async fn document(&self, lang: Lang, message: &Value) -> Result<Reply> {
        let doc = &message["document"];
        let name = doc["file_name"].as_str().unwrap_or_default().to_lowercase();
        let import = name.ends_with(".txt") && message["caption"] == "/import";
        let torrent = name.ends_with(".torrent") || doc["mime_type"] == "application/x-bittorrent";
        if self.app.library.args.rdb || !(import || torrent) {
            return Ok(Reply::default());
        }
        ensure!(
            doc["file_size"].as_u64().unwrap_or_default() <= MAX_META as u64,
            "file too large"
        );
        let bytes = self
            .bot
            .download(doc["file_id"].as_str().context("missing file ID")?)
            .await?;
        if import {
            return self.import(lang, std::str::from_utf8(&bytes)?).await;
        }
        self.add_source(lang, Source::from_bytes(bytes)?, String::new())
            .await
    }

    pub(super) async fn add(&self, lang: Lang, link: &str, title: String) -> Result<Reply> {
        ensure!(!self.app.library.args.rdb && !link.is_empty(), "cannot add");
        let _slot = self.app.imports.try_acquire()?;
        let source = self.app.resolve_link(link).await?;
        self.add_source(lang, source, title).await
    }

    async fn add_source(&self, lang: Lang, source: Source, title: String) -> Result<Reply> {
        let library = &self.app.library;
        let labels = Labels {
            title,
            ..Default::default()
        };
        let active = library.add(source, labels, true).await?;
        let item = library.status(&active.hash).context("missing item")?;
        Ok(self.status(lang, &item))
    }

    pub(super) fn export(&self, lang: Lang) -> Result<Reply> {
        let mut lines = String::new();
        for item in self
            .app
            .library
            .list()
            .into_iter()
            .filter(|item| item.saved)
        {
            writeln!(lines, "{}", magnet(&item.hash, name(&item), &[]))?;
            ensure!(lines.len() <= MAX_META, "export too large");
        }
        if lines.is_empty() {
            return Ok(Reply::text(lang.t("Библиотека пуста", "Library is empty")));
        }
        Ok(Reply {
            document: Some(("CrabServer.txt", lines.into_bytes())),
            ..Reply::default()
        })
    }

    async fn import(&self, lang: Lang, lines: &str) -> Result<Reply> {
        let _slot = self.app.imports.try_acquire()?;
        let sources = lines
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(21)
            .map(|line| Source::parse(line, false))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            (1..=20).contains(&sources.len()),
            "expected 1 to 20 magnets"
        );
        let count = sources.len();
        let mut added = 0;
        for source in sources {
            if self
                .app
                .library
                .add(source, Labels::default(), true)
                .await
                .is_ok()
            {
                added += 1;
            }
        }
        Ok(Reply::text(format!(
            "{} {added}/{count}",
            lang.t("Добавлено", "Added")
        )))
    }
}

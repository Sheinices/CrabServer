use anyhow::{Result, ensure};

use super::{
    Session,
    dialog::{Action, Button, Lang, Reply, truncate},
};
use crate::http::search::{self, Catalog};

impl Session<'_> {
    pub(super) async fn search(&self, lang: Lang, command: &str, query: &str) -> Result<Reply> {
        ensure!(
            !query.trim().is_empty() && query.len() <= 1024,
            "invalid query"
        );
        let settings = self.app.library.settings();
        let rutor = command != "torznab" && settings.enable_rutor_search;
        let torznab = command != "rutor" && settings.enable_torznab_search;
        if !rutor && !torznab {
            return Ok(Reply::text(lang.t(
                "Включите нужный источник на вкладке «Поиск».",
                "Enable the source in Search settings.",
            )));
        }
        let (query, index) = if command == "torznab" {
            match query.split_once(' ') {
                Some((prefix, text)) if prefix.starts_with('#') => {
                    let number: usize = prefix[1..].parse()?;
                    ensure!(number > 0, "invalid index");
                    (text.trim(), Some(number - 1))
                }
                _ => (query, None),
            }
        } else {
            (query, None)
        };
        let mut reply = Reply::text(lang.t("Выберите раздачу", "Select a torrent"));
        let mut failed = false;
        let mut number = 0;
        for (enabled, source, name) in [
            (rutor, Catalog::Rutor, "RuTor"),
            (torznab, Catalog::Torznab, "Torznab"),
        ] {
            if !enabled {
                continue;
            }
            let Ok(results) = search::run(self.app, source, query, index).await else {
                failed = true;
                continue;
            };
            for hit in results.iter().take(6) {
                let Some(link) = hit.source().filter(|value| value.len() <= 8192) else {
                    continue;
                };
                let title = truncate(hit.label(), 180);
                number += 1;
                reply
                    .text
                    .push_str(&format!("\n{number}. {name} · {title}"));
                if !self.app.library.args.rdb {
                    reply.rows.push(vec![Button::new(
                        format!("{} {number}", lang.t("Добавить", "Add")),
                        Action::Add {
                            source: link.into(),
                            title,
                        },
                    )]);
                }
            }
        }
        if number == 0 {
            return Ok(Reply::text(if failed {
                lang.t("Источник недоступен", "Source unavailable")
            } else {
                lang.t("Ничего не найдено", "No results")
            }));
        }
        Ok(reply)
    }
}

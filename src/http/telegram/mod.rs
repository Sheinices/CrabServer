//! Opt-in private control via the Bot API. Only outbound long polling is used.
//! There is no Telegram webhook or administration route on the LAN listener.

mod client;
mod commands;
mod dialog;
mod library;
mod preferences;
mod search;

use std::{
    collections::HashMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::time::sleep;

use super::App;
pub(crate) use client::Bot;
use dialog::{Action, Lang, Reply, Tickets};

struct Session<'a> {
    app: &'a App,
    bot: &'a Bot,
    tickets: Tickets,
    languages: HashMap<i64, bool>,
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl App {
    pub(crate) async fn run_telegram(self) {
        let Some(bot) = &self.telegram else {
            return;
        };
        let mut session = Session {
            app: &self,
            bot,
            tickets: Tickets::default(),
            languages: self
                .library
                .store
                .load("telegram_languages")
                .unwrap_or_default(),
        };
        tracing::info!("Telegram private control enabled");
        let mut offset = 0;
        let mut backoff = 1;
        loop {
            let result = session.poll(&mut offset).await;
            if self.shutdown.is_cancelled() {
                break;
            }
            if result.is_err() {
                // Error bodies and request URLs may contain the bot token.
                tracing::warn!(retry_seconds = backoff, "Telegram polling failed");
                sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(60);
            } else {
                backoff = 1;
            }
        }
    }
}

impl Session<'_> {
    async fn poll(&mut self, offset: &mut i64) -> Result<()> {
        let query = json!({
            "offset": *offset,
            "limit": 10,
            "timeout": 25,
            "allowed_updates": ["message", "callback_query"],
        });
        let result = self.bot.call("getUpdates", query).await?;
        let updates = result.as_array().context("missing updates")?;
        if updates.is_empty() {
            sleep(Duration::from_millis(250)).await;
        }
        for update in updates {
            let id = update["update_id"].as_i64().context("missing update ID")?;
            if id < *offset {
                continue;
            }
            *offset = id.saturating_add(1);
            if self.process(update).await.is_err() {
                tracing::warn!("Failed to deliver a Telegram response");
            }
            if self.app.shutdown.is_cancelled() {
                break;
            }
        }
        Ok(())
    }

    async fn process(&mut self, update: &Value) -> Result<()> {
        let callback = &update["callback_query"];
        let (sender, message) = if callback.is_object() {
            (&callback["from"], &callback["message"])
        } else {
            (&update["message"]["from"], &update["message"])
        };
        let Some(user) = sender["id"].as_i64() else {
            return Ok(());
        };
        if !self.bot.permits(user)
            || message["chat"]["type"] != "private"
            || message["chat"]["id"] != user
            || sender["is_bot"] == true
            || !message["forward_origin"].is_null()
            || !message["via_bot"].is_null()
        {
            return Ok(());
        }
        let lang = Lang(self.languages.get(&user).copied().unwrap_or_default());
        let reply = if callback.is_object() {
            let _ = self
                .bot
                .call(
                    "answerCallbackQuery",
                    json!({
                        "callback_query_id": callback["id"]
                    }),
                )
                .await;
            let code = callback["data"].as_str().unwrap_or_default();
            if let Some(action) = self.tickets.take(user, code) {
                self.dispatch(user, lang, action).await
            } else {
                Ok(Reply::text(lang.expired()))
            }
        } else {
            let date = message["date"].as_u64().unwrap_or_default();
            if date.abs_diff(timestamp()) > 300 {
                return Ok(());
            }
            if message["document"].is_object() {
                self.document(lang, message).await
            } else if let Some(text) = message["text"].as_str() {
                self.command(user, lang, text.trim()).await
            } else {
                return Ok(());
            }
        };
        let reply = reply.unwrap_or_else(|_| {
            Reply::text(lang.t(
                "Не удалось выполнить команду. Проверьте параметры и доступность раздачи.",
                "Could not complete the command. Check the arguments and torrent availability.",
            ))
        });
        let shutdown = reply.shutdown;
        self.tickets.send(self.bot, user, reply).await?;
        if shutdown {
            self.app.shutdown.cancel();
        }
        Ok(())
    }

    async fn dispatch(&mut self, user: i64, lang: Lang, action: Action) -> Result<Reply> {
        let library = &self.app.library;
        match action {
            Action::Command(text) => self.command(user, lang, &text).await,
            Action::Add { source, title } => self.add(lang, &source, title).await,
            Action::Cancel => Ok(Reply::text(lang.t("Отменено", "Cancelled"))),
            Action::Remove {
                hash,
                keep_saved,
                revision,
            } => {
                if library.revision() != revision {
                    return Ok(Reply::text(lang.t(
                        "Библиотека изменилась. Выберите раздачу ещё раз.",
                        "Library changed. Select the torrent again.",
                    )));
                }
                library
                    .remove_at_revision(hash.as_deref(), keep_saved, Some(revision))
                    .await?;
                Ok(Reply::text(if keep_saved {
                    lang.t("Раздача остановлена", "Torrent stopped")
                } else {
                    lang.t("Удалено", "Removed")
                }))
            }
            Action::Settings(patch) => {
                library.update_settings(Some(patch)).await?;
                Ok(self.settings(lang))
            }
            Action::Export => self.export(lang),
            Action::Shutdown => Ok(Reply {
                shutdown: true,
                ..Reply::text(lang.t("Останавливаю CrabServer", "Stopping CrabServer"))
            }),
        }
    }
}

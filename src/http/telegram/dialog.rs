use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::client::Bot;

#[derive(Default, Clone, Copy)]
pub(super) struct Lang(pub bool);

impl Lang {
    pub fn t<'a>(self, ru: &'a str, en: &'a str) -> &'a str {
        if self.0 { en } else { ru }
    }

    pub fn expired(self) -> &'static str {
        self.t(
            "Кнопка устарела. Повторите команду.",
            "Action expired. Repeat the command.",
        )
    }
}

pub(super) enum Action {
    Command(String),
    Add {
        source: String,
        title: String,
    },
    Remove {
        hash: Option<String>,
        keep_saved: bool,
        revision: u32,
    },
    Settings(Value),
    Export,
    Shutdown,
    Cancel,
}

pub(super) struct Button {
    label: String,
    action: Action,
}

impl Button {
    pub fn new(label: impl Into<String>, action: Action) -> Self {
        Self {
            label: label.into(),
            action,
        }
    }

    pub fn command(label: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(label, Action::Command(text.into()))
    }
}

#[derive(Default)]
pub(super) struct Reply {
    pub text: String,
    pub rows: Vec<Vec<Button>>,
    pub document: Option<(&'static str, Vec<u8>)>,
    pub shutdown: bool,
}

impl Reply {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    pub fn row(mut self, buttons: Vec<Button>) -> Self {
        self.rows.push(buttons);
        self
    }

    pub fn confirm(lang: Lang, text: impl Into<String>, action: Action) -> Self {
        Self::text(text).row(vec![
            Button::new(lang.t("Подтвердить", "Confirm"), action),
            Button::new(lang.t("Отмена", "Cancel"), Action::Cancel),
        ])
    }
}

struct Ticket {
    user: i64,
    code: String,
    group: uuid::Uuid,
    created: Instant,
    action: Action,
}

/// Buttons carry only an opaque, short-lived handle. In particular, search
/// links, tracker credentials and destructive commands stay on this server.
#[derive(Default)]
pub(super) struct Tickets(VecDeque<Ticket>);

impl Tickets {
    fn issue(&mut self, user: i64, group: uuid::Uuid, button: Button) -> Value {
        let code = uuid::Uuid::new_v4().simple().to_string();
        self.0.push_front(Ticket {
            user,
            code: code.clone(),
            group,
            created: Instant::now(),
            action: button.action,
        });
        self.0.truncate(256);
        json!({"text":button.label, "callback_data":code})
    }

    pub fn take(&mut self, user: i64, code: &str) -> Option<Action> {
        let index = self
            .0
            .iter()
            .position(|ticket| ticket.user == user && ticket.code == code)?;
        let ticket = self.0.remove(index)?;
        if !matches!(ticket.action, Action::Command(_) | Action::Add { .. }) {
            // Confirming or cancelling invalidates both buttons on the prompt.
            self.0.retain(|other| other.group != ticket.group);
        }
        let ttl = match ticket.action {
            Action::Command(_) | Action::Add { .. } => Duration::from_secs(600),
            _ => Duration::from_secs(60),
        };
        (ticket.created.elapsed() < ttl).then_some(ticket.action)
    }

    pub async fn send(&mut self, bot: &Bot, user: i64, reply: Reply) -> anyhow::Result<()> {
        if let Some((name, data)) = reply.document {
            bot.send_document(user, name, data).await?;
        }
        if reply.text.is_empty() {
            return Ok(());
        }
        let mut message = json!({
            "chat_id": user,
            "text": truncate(&reply.text, 3900),
            "link_preview_options": {"is_disabled":true},
            "protect_content": true,
        });
        if !reply.rows.is_empty() {
            let group = uuid::Uuid::new_v4();
            let keyboard: Vec<Vec<_>> = reply
                .rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|button| self.issue(user, group, button))
                        .collect()
                })
                .collect();
            message["reply_markup"] = json!({"inline_keyboard":keyboard});
        }
        bot.call("sendMessage", message).await?;
        Ok(())
    }
}

pub(super) fn truncate(value: &str, limit: usize) -> String {
    let mut length = 0;
    for (index, ch) in value.char_indices() {
        length += ch.len_utf16();
        if length > limit {
            return format!("{}…", &value[..index]);
        }
    }
    value.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_cannot_be_forged_replayed_or_confirmed_after_cancel() {
        let mut tickets = Tickets::default();
        let group = uuid::Uuid::new_v4();
        let shutdown = tickets.issue(3, group, Button::new("Yes", Action::Shutdown));
        let confirm = shutdown["callback_data"].as_str().unwrap();
        let cancel = tickets.issue(3, group, Button::new("No", Action::Cancel));
        let no = cancel["callback_data"].as_str().unwrap();
        assert!(tickets.take(4, confirm).is_none());
        assert!(tickets.take(3, "shutdown").is_none());
        assert!(matches!(tickets.take(3, no), Some(Action::Cancel)));
        assert!(tickets.take(3, no).is_none());
        assert!(tickets.take(3, confirm).is_none());
    }
}

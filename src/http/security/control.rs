//! Same-origin administrator operations. Secrets are sent once, on enrollment.
//! Never serialize the persistence types into an API response.

use axum::{Extension, Json, body::Bytes, extract::State, http::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::http::{ApiError, App, Result};

use super::{
    accounts::{self, Account, Accounts, Device, Role},
    factor::{self, Factor},
    sessions::{Identity, Kind, Pending, Security, forbidden, now, secret_token, unauthorized},
};

pub(in crate::http) async fn status(
    State(app): State<App>,
    identity: Option<Extension<Identity>>,
) -> Json<Value> {
    let security = &app.security;
    if !security.managed {
        return Json(json!({"managed": false, "enabled": security.enabled}));
    }
    let current = identity.as_ref().map(|Extension(i)| i.id.as_str());
    let state = security.state.lock();
    let accounts: Vec<_> = state
        .users
        .iter()
        .map(|(name, user)| {
            let devices: Vec<_> = user.devices.iter().map(|d| {
            json!({
                "id": d.id, "name": d.name, "created": d.created, "role": user.device_role(d),
            })
        }).collect();
            json!({
                "name": name,
                "role": user.role,
                "disabled": user.disabled,
                "max_streams": user.max_streams,
                "streams": security.streams.count(name),
                "devices": devices,
                "totp": user.totp.is_some(),
            })
        })
        .collect();
    let mut live: Vec<_> = state.live.values().collect();
    live.sort_by_key(|v| std::cmp::Reverse(v.seen));
    let sessions: Vec<_> = live
        .into_iter()
        .map(|v| {
            let id = &v.identity;
            json!({
                "id": id.id,
                "current": current == Some(&id.id),
                "user": id.name,
                "role": id.role,
                "kind": id.kind,
                "device": id.device,
                "ip": v.client.ip,
                "client": v.client.agent,
                "started": v.started,
                "seen": v.seen,
            })
        })
        .collect();
    Json(json!({
        "managed": true,
        "enabled": true,
        "writable": security.writable,
        "accounts": accounts,
        "sessions": sessions,
        "history": state.history,
    }))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    Create {
        name: String,
        password: String,
        #[serde(default)]
        role: Role,
        #[serde(default)]
        max_streams: u16,
    },
    Update {
        name: String,
        role: Role,
        disabled: bool,
        max_streams: u16,
        password: Option<String>,
        current_password: Option<String>,
    },
    Remove {
        name: String,
    },
    Issue {
        name: String,
        label: String,
        #[serde(default)]
        role: Role,
    },
    Revoke {
        name: String,
        id: String,
    },
    Disconnect {
        id: String,
    },
    BeginTotp {
        password: String,
    },
    EnableTotp {
        code: String,
    },
    DisableTotp {
        password: String,
        code: String,
    },
}

fn account<'a>(users: &'a mut Accounts, name: &str) -> Result<&'a mut Account> {
    users
        .get_mut(name)
        .ok_or_else(|| ApiError::bad("unknown account"))
}

fn validate_limit(max_streams: u16) -> Result<()> {
    if max_streams > 100 {
        return Err(ApiError::bad("stream limit must be between 0 and 100"));
    }
    Ok(())
}

impl Security {
    async fn encode(&self, password: String) -> Result<String> {
        let password = Zeroizing::new(password);
        if password.chars().count() < 12 || password.len() > 1024 {
            return Err(ApiError::bad(
                "use at least 12 characters and at most 1024 bytes",
            ));
        }
        let hash = self
            .password_work(move || accounts::hash_password(password.as_bytes()))
            .await??;
        Ok(hash)
    }

    async fn confirm(&self, users: &Accounts, owner: &Identity, password: String) -> Result<()> {
        if owner.revoked.is_cancelled()
            || !self
                .check_password(users, &owner.name, Zeroizing::new(password))
                .await?
        {
            return Err(unauthorized());
        }
        Ok(())
    }

    fn two_factor_setup(&self, owner: &Identity) -> Result<Value> {
        let secret = factor::secret()?;
        let qr = factor::qr_code(&owner.name, &secret)?;
        let result = json!({"secret": secret, "qr": qr});
        let mut state = self.state.lock();
        let visit = state
            .live
            .values_mut()
            .find(|v| v.identity.id == owner.id)
            .ok_or_else(unauthorized)?;
        visit.pending = Some(Pending {
            secret,
            until: now() + 300,
        });
        Ok(result)
    }

    fn take_enrollment(&self, owner: &Identity, code: &str) -> Result<(Factor, Vec<String>)> {
        let mut state = self.state.lock();
        let visit = state
            .live
            .values_mut()
            .find(|v| v.identity.id == owner.id)
            .ok_or_else(unauthorized)?;
        let pending = visit
            .pending
            .as_ref()
            .filter(|p| p.until > now())
            .ok_or_else(|| ApiError::bad("start two-factor setup again"))?;
        let result =
            Factor::enroll(&pending.secret, code.trim(), now())?.ok_or_else(unauthorized)?;
        visit.pending = None;
        Ok(result)
    }
}

pub(in crate::http) async fn modify(
    State(app): State<App>,
    identity: Option<Extension<Identity>>,
    body: Bytes,
) -> Result<Json<Value>> {
    let security = &app.security;
    if !security.writable {
        return Err(forbidden());
    }
    let Extension(owner) = identity.ok_or_else(forbidden)?;
    let change: Change =
        serde_json::from_slice(&body).map_err(|_| ApiError::bad("invalid request"))?;
    let _edit = security.edits.lock().await;
    if owner.role != Role::Admin || owner.revoked.is_cancelled() {
        return Err(forbidden());
    }
    let mut users = (*security.state.lock().users).clone();
    let mut invalidate = None;
    let mut revoked_device = None;
    let mut reply = json!({"ok": true});
    match change {
        Change::Create {
            name,
            password,
            role,
            max_streams,
        } => {
            if !accounts::valid_name(&name) || name.trim() != name || name.chars().count() > 64 {
                return Err(ApiError::bad("invalid username"));
            }
            if users.contains_key(&name) {
                return Err(ApiError(
                    StatusCode::CONFLICT,
                    "username already exists".into(),
                ));
            }
            if users.len() >= 256 {
                return Err(ApiError::bad("account limit reached"));
            }
            validate_limit(max_streams)?;
            let hash = security.encode(password).await?;
            users.insert(name, Account::new(hash, role, max_streams));
        }
        Change::Update {
            name,
            role,
            disabled,
            max_streams,
            password,
            current_password,
        } => {
            if name == owner.name && (role != Role::Admin || disabled) {
                return Err(ApiError::bad("cannot disable or demote yourself"));
            }
            validate_limit(max_streams)?;
            if let Some(password) = password {
                if name == owner.name {
                    security
                        .confirm(&users, &owner, current_password.unwrap_or_default())
                        .await?;
                }
                let user = account(&mut users, &name)?;
                user.password_hash = security.encode(password).await?;
                user.devices.clear();
                invalidate = Some(name.clone());
                if name == owner.name {
                    reply["login_required"] = json!(true);
                }
            }
            let user = account(&mut users, &name)?;
            if role != user.role || disabled != user.disabled || max_streams != user.max_streams {
                if name == owner.name {
                    reply["login_required"] = json!(true);
                }
                invalidate = Some(name);
            }
            user.disabled = disabled;
            user.role = role;
            user.max_streams = max_streams;
        }
        Change::Remove { name } => {
            if name == owner.name {
                return Err(ApiError::bad("cannot delete yourself"));
            }
            if users.remove(&name).is_none() {
                return Err(ApiError::bad("unknown account"));
            }
            invalidate = Some(name);
        }
        Change::Issue { name, label, role } => {
            let user = account(&mut users, &name)?;
            let label = label.trim();
            if user.disabled
                || role == Role::Admin
                || (role == Role::User && user.role == Role::Viewer)
            {
                return Err(forbidden());
            }
            if label.is_empty() || label.chars().count() > 64 || label.chars().any(char::is_control)
            {
                return Err(ApiError::bad("invalid device name"));
            }
            if user.devices.len() >= 64 {
                return Err(ApiError::bad("device limit reached"));
            }
            if user.devices.iter().any(|d| d.name == label) {
                return Err(ApiError::bad("device name already exists"));
            }
            let token = Zeroizing::new(format!("cs1_{}", secret_token()?));
            let id = uuid::Uuid::new_v4().simple().to_string();
            reply = json!({"id": id, "token": token.as_str(), "name": name});
            user.devices.push(Device {
                id,
                name: label.into(),
                role,
                created: now(),
                digest: factor::digest_hex(&token),
            });
        }
        Change::Revoke { name, id } => {
            let user = account(&mut users, &name)?;
            let index = user
                .devices
                .iter()
                .position(|d| d.id == id)
                .ok_or_else(|| ApiError::bad("unknown device"))?;
            user.devices.remove(index);
            revoked_device = Some(id);
        }
        Change::Disconnect { id } => {
            let mut state = security.state.lock();
            if !state
                .live
                .values()
                .any(|v| v.identity.id == id && v.identity.kind == Kind::Browser)
            {
                return Err(ApiError::bad("unknown browser session"));
            }
            state.invalidate(|item| item.id == id);
            return Ok(Json(json!({"ok": true, "login_required": owner.id == id})));
        }
        Change::BeginTotp { password } => {
            security.confirm(&users, &owner, password).await?;
            if users[&owner.name].totp.is_some() {
                return Err(ApiError::bad("two-factor login is already enabled"));
            }
            return Ok(Json(security.two_factor_setup(&owner)?));
        }
        Change::EnableTotp { code } => {
            let user = account(&mut users, &owner.name)?;
            if user.totp.is_some() {
                return Err(ApiError::bad("two-factor login is already enabled"));
            }
            let (factor, codes) = security.take_enrollment(&owner, &code)?;
            user.totp = Some(factor);
            invalidate = Some(owner.name.clone());
            reply = json!({"recovery_codes": codes, "login_required": true});
        }
        Change::DisableTotp { password, code } => {
            security.confirm(&users, &owner, password).await?;
            let user = account(&mut users, &owner.name)?;
            if !user
                .totp
                .as_mut()
                .is_some_and(|factor| factor.consume(code.trim(), now()))
            {
                return Err(unauthorized());
            }
            user.totp = None;
            invalidate = Some(owner.name.clone());
            reply["login_required"] = json!(true);
        }
    }
    security
        .commit(users, |auth| {
            invalidate.as_ref() == Some(&auth.name)
                || revoked_device
                    .as_ref()
                    .is_some_and(|id| auth.device.as_ref() == Some(id))
        })
        .await?;
    Ok(Json(reply))
}

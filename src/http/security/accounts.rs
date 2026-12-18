//! The on-disk account map also accepts pre-0.3 string values. Upgrade the
//! entire file in one rename, only after validating every account.
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

use super::factor::Factor;

pub(super) type Accounts = BTreeMap<String, Account>;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Role {
    Admin,
    User,
    #[default]
    Viewer,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Device {
    pub id: String,
    pub name: String,
    pub role: Role,
    pub created: u64,
    pub digest: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Account {
    pub password_hash: String,
    pub role: Role,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub max_streams: u16,
    #[serde(default)]
    pub devices: Vec<Device>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp: Option<Factor>,
}

impl Account {
    pub fn new(password_hash: String, role: Role, max_streams: u16) -> Self {
        Self {
            password_hash,
            role,
            max_streams,
            disabled: false,
            devices: Vec::new(),
            totp: None,
        }
    }

    pub fn device_role(&self, device: &Device) -> Role {
        if self.role == Role::Viewer || device.role == Role::Viewer {
            Role::Viewer
        } else {
            Role::User
        }
    }
}

pub(super) fn random<const N: usize>() -> Result<[u8; N]> {
    let mut value = [0; N];
    SystemRandom::new()
        .fill(&mut value)
        .map_err(|_| anyhow::anyhow!("system random generator unavailable"))?;
    Ok(value)
}

pub(crate) fn hash_password(password: &[u8]) -> Result<String> {
    ensure!(
        !password.is_empty() && password.len() <= 4096,
        "invalid password length"
    );
    let salt = SaltString::encode_b64(&random::<16>()?)
        .map_err(|_| anyhow::anyhow!("cannot generate password salt"))?;
    Argon2::default()
        .hash_password(password, &salt)
        .map(|phc| phc.to_string())
        .map_err(|_| anyhow::anyhow!("could not hash password"))
}

pub(super) fn verify(hash: &str, password: &[u8]) -> bool {
    PasswordHash::new(hash)
        .is_ok_and(|hash| Argon2::default().verify_password(password, &hash).is_ok())
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(':') && !name.chars().any(char::is_control)
}

fn validate_hash(hash: &str) -> Result<()> {
    let parsed = PasswordHash::new(hash).map_err(|_| anyhow::anyhow!("invalid password hash"))?;
    let params = argon2::Params::try_from(&parsed)
        .map_err(|_| anyhow::anyhow!("invalid password hash parameters"))?;
    ensure!(
        parsed.algorithm.as_str() == "argon2id"
            && parsed.version == Some(19)
            && parsed.salt.is_some()
            && parsed.hash.is_some()
            && (19456..=65536).contains(&params.m_cost())
            && (2..=6).contains(&params.t_cost())
            && (1..=4).contains(&params.p_cost()),
        "unsupported password hash"
    );
    Ok(())
}

pub(super) fn validate(users: &Accounts) -> Result<()> {
    ensure!(
        users.values().any(|u| !u.disabled && u.role == Role::Admin),
        "at least one active administrator is required"
    );
    let mut ids = HashSet::new();
    let mut keys = HashSet::new();
    for (name, account) in users {
        ensure!(valid_name(name), "invalid account name");
        validate_hash(&account.password_hash)?;
        if let Some(factor) = &account.totp {
            factor.validate()?;
        }
        for device in &account.devices {
            ensure!(
                device.role != Role::Admin
                    && ids.insert(&device.id)
                    && keys.insert(&device.digest)
                    && hex::decode(&device.digest).is_ok_and(|v| v.len() == 32),
                "invalid device record"
            );
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Legacy(String),
    Current(Account),
}

pub(super) fn load(path: &Path, read_only: bool) -> Result<Accounts> {
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let info = fs::symlink_metadata(path).context("--httpauth requires a readable accs.db")?;
    ensure!(info.is_file() && info.len() <= MAX_BYTES, "invalid accs.db");
    let file = fs::File::open(path)?;
    let mut data = Zeroizing::new(Vec::with_capacity(info.len() as usize));
    (&file).take(MAX_BYTES + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= MAX_BYTES, "accs.db is too large");
    let records: BTreeMap<String, Stored> =
        serde_json::from_slice(&data).map_err(|_| anyhow::anyhow!("invalid accs.db"))?;
    let mut users = Accounts::new();
    let mut upgrade = false;
    for (name, entry) in records {
        let user = match entry {
            Stored::Current(account) => account,
            Stored::Legacy(value) => {
                upgrade = true;
                let password = Zeroizing::new(value);
                Account::new(hash_password(password.as_bytes())?, Role::Admin, 0)
            }
        };
        users.insert(name, user);
    }
    validate(&users)?;
    #[cfg(unix)]
    if !read_only {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = file.metadata()?.permissions();
        if permissions.mode() & 0o077 != 0 {
            permissions.set_mode(permissions.mode() & 0o600);
            file.set_permissions(permissions)?;
        }
    }
    drop(file);
    if !read_only && upgrade {
        save(path, &users)?;
    }
    Ok(users)
}

pub(super) fn save(path: &Path, users: &Accounts) -> Result<()> {
    validate(users)?;
    let dir = path.parent().context("missing account directory")?;
    let mut pending = NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(pending.as_file_mut(), users)?;
    pending.write_all(b"\n")?;
    ensure!(
        pending.as_file().metadata()?.len() <= 8 * 1024 * 1024,
        "accs.db is too large"
    );
    pending.as_file().sync_all()?;
    pending.persist(path)?;
    Ok(())
}

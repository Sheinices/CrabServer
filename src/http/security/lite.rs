//! Only random 256-bit bearer secrets use this path. Human passwords always
//! belong to the regular account store, which uses Argon2id.
use std::{fs, io::Write, path::Path};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

use super::{
    accounts::{Account, Accounts, Role, random},
    factor::digest_hex,
};

const FILE: &str = "lite.keys";
const PREFIX: &str = "lite_";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Digests {
    admin: String,
    player: String,
}

struct Credentials {
    admin: Zeroizing<String>,
    player: Zeroizing<String>,
}

fn generate() -> Result<Zeroizing<String>> {
    let bytes = Zeroizing::new(random::<32>()?);
    let mut secret = Zeroizing::new(String::with_capacity(PREFIX.len() + 43));
    secret.push_str(PREFIX);
    URL_SAFE_NO_PAD.encode_string(&bytes[..], &mut secret);
    Ok(secret)
}

fn create(directory: &Path) -> Result<Credentials> {
    fs::create_dir_all(directory)?;
    let credentials = Credentials {
        admin: generate()?,
        player: generate()?,
    };
    let digests = Digests {
        admin: digest_hex(&credentials.admin),
        player: digest_hex(&credentials.player),
    };
    let mut file = NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut file, &digests)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist_noclobber(directory.join(FILE))
        .context("cannot create lite.keys, existing credentials are never replaced")?;
    Ok(credentials)
}

pub fn init_lite(directory: &Path) -> Result<()> {
    let credentials = create(directory)?;
    // Only the explicit setup command prints these, never the running service.
    println!("admin {}", credentials.admin.as_str());
    println!("player {}", credentials.player.as_str());
    Ok(())
}

pub(super) fn load(directory: &Path) -> Result<Accounts> {
    let file = fs::File::open(directory.join(FILE))
        .context("missing lite.keys, run --init-lite DIRECTORY first")?;
    ensure!(file.metadata()?.len() <= 512, "invalid lite.keys size");
    let keys: Digests = serde_json::from_reader(file)?;
    let valid = |value: &str| {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    ensure!(
        keys.admin != keys.player && valid(&keys.admin) && valid(&keys.player),
        "invalid Lite credentials"
    );
    Ok(Accounts::from([
        ("admin".into(), Account::new(keys.admin, Role::Admin, 0)),
        ("player".into(), Account::new(keys.player, Role::User, 0)),
    ]))
}

pub(super) fn verify(expected: &str, secret: &str) -> bool {
    secret.len() == PREFIX.len() + 43
        && secret.starts_with(PREFIX)
        && bool::from(digest_hex(secret).as_bytes().ct_eq(expected.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_distinct_private_and_never_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        assert!(load(dir).is_err());
        let keys = create(dir).unwrap();
        let saved = fs::read_to_string(dir.join(FILE)).unwrap();
        assert!(!saved.contains(keys.admin.as_str()));
        assert!(!saved.contains(keys.player.as_str()));
        assert!(create(dir).is_err());
        let users = load(dir).unwrap();
        let admin = &users["admin"];
        let player = &users["player"];
        assert_eq!(admin.role, Role::Admin);
        assert_eq!(player.role, Role::User);
        assert!(verify(&admin.password_hash, &keys.admin));
        assert!(verify(&player.password_hash, &keys.player));
        assert!(!verify(&admin.password_hash, &keys.player));
        assert!(!verify(&digest_hex("password"), "password"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(FILE)).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
        let duplicate = saved.replace(&player.password_hash, &admin.password_hash);
        fs::write(dir.join(FILE), duplicate).unwrap();
        assert!(load(dir).is_err());
        fs::write(dir.join(FILE), b"{}").unwrap();
        assert!(load(dir).is_err());
    }
}

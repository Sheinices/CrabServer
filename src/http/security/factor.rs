//! RFC 6238, six decimal digits at 30-second intervals. Keep the highest
//! accepted counter on disk so a restart cannot make a code valid twice.
use anyhow::{Context, Result, ensure};
use data_encoding::BASE32_NOPAD;
use ring::{digest, hmac};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use super::accounts::random;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Factor {
    secret: String,
    counter: u64,
    recovery: Vec<String>,
}

pub(super) fn digest_hex(value: &str) -> String {
    hex::encode(digest::digest(&digest::SHA256, value.as_bytes()))
}

pub(super) fn secret() -> Result<String> {
    Ok(BASE32_NOPAD.encode(&random::<20>()?))
}

pub(super) fn qr_code(name: &str, secret: &str) -> Result<Vec<String>> {
    let name = percent_encoding::utf8_percent_encode(name, percent_encoding::NON_ALPHANUMERIC);
    let uri = format!(
        "otpauth://totp/CrabServer:{name}?secret={secret}&issuer=CrabServer&digits=6&period=30"
    );
    let code =
        qrcode::QrCode::new(uri.as_bytes()).context("cannot render authenticator QR code")?;
    let width = code.width();
    Ok(code
        .into_colors()
        .chunks(width)
        .map(|row| {
            row.iter()
                .map(|pixel| {
                    if *pixel == qrcode::Color::Dark {
                        '1'
                    } else {
                        '0'
                    }
                })
                .collect()
        })
        .collect())
}

fn decimal(key: &hmac::Key, step: u64) -> String {
    let tag = hmac::sign(key, &step.to_be_bytes());
    let bytes = tag.as_ref();
    let offset = usize::from(bytes[19] & 15);
    let mut window = [0; 4];
    window.copy_from_slice(&bytes[offset..offset + 4]);
    let value = (u32::from_be_bytes(window) & 0x7fff_ffff) % 1_000_000;
    format!("{value:06}")
}

impl Factor {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            BASE32_NOPAD
                .decode(self.secret.as_bytes())
                .is_ok_and(|bytes| bytes.len() == 20)
                && self
                    .recovery
                    .iter()
                    .all(|v| hex::decode(v).is_ok_and(|d| d.len() == 32)),
            "invalid second factor"
        );
        Ok(())
    }

    pub fn enroll(secret: &str, code: &str, now: u64) -> Result<Option<(Self, Vec<String>)>> {
        let mut factor = Self {
            secret: secret.into(),
            counter: 0,
            recovery: Vec::new(),
        };
        if !factor.consume(code, now) {
            return Ok(None);
        }
        let mut codes = Vec::new();
        for _ in 0..8 {
            let code = BASE32_NOPAD.encode(&random::<10>()?);
            factor.recovery.push(digest_hex(&code));
            codes.push(code);
        }
        Ok(Some((factor, codes)))
    }

    pub fn consume(&mut self, code: &str, now: u64) -> bool {
        if code.len() == 16 {
            let digest = digest_hex(&code.to_ascii_uppercase());
            let Some(index) = self
                .recovery
                .iter()
                .position(|stored| bool::from(stored.as_bytes().ct_eq(digest.as_bytes())))
            else {
                return false;
            };
            self.recovery.swap_remove(index);
            return true;
        }
        if code.len() != 6 || !code.bytes().all(|c| c.is_ascii_digit()) {
            return false;
        }
        let Ok(raw) = BASE32_NOPAD.decode(self.secret.as_bytes()) else {
            return false;
        };
        let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &raw);
        let step = now / 30;
        let mut matched = None;
        for check in step.saturating_sub(1)..=step + 1 {
            let expected = decimal(&key, check);
            if bool::from(expected.as_bytes().ct_eq(code.as_bytes())) && check > self.counter {
                matched = Some(check);
            }
        }
        match matched {
            Some(new_counter) => {
                self.counter = new_counter;
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_vectors_replay_and_one_time_recovery() -> Result<()> {
        // Last six digits of the SHA-1 test values in RFC 6238 appendix B.
        let secret = BASE32_NOPAD.encode(b"12345678901234567890");
        let (mut second, codes) = Factor::enroll(&secret, "287082", 59)?.unwrap();
        assert!(!second.consume("287082", 60));
        assert!(second.consume("081804", 1_111_111_109));
        let mut loaded: Factor = serde_json::from_slice(&serde_json::to_vec(&second)?)?;
        assert!(!loaded.consume("081804", 1_111_111_109));
        assert!(loaded.consume(&codes[0], 1_111_111_110));
        assert!(!loaded.consume(&codes[0], 1_111_111_130));
        assert_eq!(loaded.recovery.len(), 7);
        Ok(())
    }
}

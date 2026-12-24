use std::{
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use axum_server::tls_rustls::RustlsConfig;
use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, SerialNumber};
use ring::digest::{SHA256, digest};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, UnixTime, pem::PemObject};
use serde_json::{Value, json};
use tempfile::NamedTempFile;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::io::AsyncReadExt;
use tracing::warn;
use x509_parser::{extensions::GeneralName, parse_x509_certificate};

use super::{App, Args, MAX_PEM, Source};

const RENEW_BEFORE: Duration = Duration::days(30);

pub(super) struct Pair {
    pub cert: Bytes,
    pub key: Bytes,
}

pub(super) struct Public {
    pub source: Source,
    pub chain: Bytes,
    pub info: Value,
    not_after: OffsetDateTime,
    managed_names: Option<Vec<String>>,
}

pub(super) struct Validated {
    pub public: Public,
    pub config: RustlsConfig,
}

impl Public {
    pub fn automation(&self, args: &Args) -> &'static str {
        if !args.auto_reload_certs {
            return "manual";
        }
        match self.source {
            Source::User(_) => "reload",
            Source::SelfSigned if !args.rdb && self.managed_names.is_some() => "renew",
            _ => "manual",
        }
    }

    pub fn renewal_due(&self) -> bool {
        self.managed_names.is_some() && self.not_after <= OffsetDateTime::now_utc() + RENEW_BEFORE
    }

    fn validate(self, config: RustlsConfig) -> Result<Validated> {
        ensure!(
            self.not_after >= OffsetDateTime::now_utc(),
            "certificate is outside its validity period"
        );
        Ok(Validated {
            public: self,
            config,
        })
    }
}

impl Pair {
    pub async fn issue(
        app: &App,
        path: &Path,
        previous: Option<(&Self, &Public)>,
    ) -> Result<Validated> {
        let args = &app.library.args;
        let mut names = vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
            "::1".to_owned(),
        ];
        names.extend(
            app.addresses
                .iter()
                .filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
                .map(ToString::to_string),
        );
        if let Some(host) = args.public_url.as_ref().and_then(url::Url::host_str) {
            names.push(host.trim_matches(['[', ']']).to_owned());
        }
        let key = previous.map(|(pair, public)| {
            // The VPS installer may know an external name or NAT address
            // that cannot be discovered from this machine's interfaces.
            names.extend(public.managed_names.iter().flatten().cloned());
            pair.key.clone()
        });
        names.sort_unstable();
        names.dedup();
        let pair = tokio::task::spawn_blocking(move || Self::generate(names, key)).await??;
        let valid = pair.verify(Source::SelfSigned).await?;
        if let Some((original, _)) = previous {
            // An administrator may have replaced the PEM while we were signing.
            ensure!(
                tokio::fs::symlink_metadata(path).await?.is_file()
                    && read(path).await? == original.cert,
                "local TLS file changed during renewal"
            );
        }
        pair.save(path.to_owned(), valid.public.chain.clone())
            .await?;
        Ok(valid)
    }

    fn generate(names: Vec<String>, key: Option<Bytes>) -> Result<Self> {
        let (signer, key) = if let Some(key) = key {
            (
                KeyPair::try_from(&PrivateKeyDer::from_pem_slice(&key)?)?,
                key,
            )
        } else {
            let signer = KeyPair::generate()?;
            let key = signer.serialize_pem().into();
            (signer, key)
        };
        let mut params = CertificateParams::new(names)?;
        params.not_before = OffsetDateTime::now_utc() - Duration::minutes(5);
        params.not_after = params.not_before + Duration::days(365);
        // rcgen's default serial is derived from the key, which we reuse on renewal.
        params.serial_number = Some(SerialNumber::from_slice(uuid::Uuid::new_v4().as_bytes()));
        params
            .distinguished_name
            .push(DnType::CommonName, "CrabServer");
        params.is_ca = IsCa::ExplicitNoCa;
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        Ok(Self {
            cert: params.self_signed(&signer)?.pem().into(),
            key,
        })
    }

    pub async fn read(cert: &Path, key: &Path) -> Result<Self> {
        let cert_data = read(cert).await?;
        let key = if key == cert {
            cert_data.clone()
        } else {
            read(key).await?
        };
        Ok(Self {
            cert: cert_data,
            key,
        })
    }

    pub async fn verify(&self, source: Source) -> Result<Validated> {
        let (public, config) = self.inspect(source).await?;
        public.validate(config)
    }

    pub async fn verify_or_renew(&self, app: &App, path: &Path) -> Result<Validated> {
        let (mut public, config) = self.inspect(Source::SelfSigned).await?;
        if !tokio::fs::symlink_metadata(path).await?.is_file() {
            // Read a symlink, but never replace one with a generated file.
            public.managed_names = None;
        }
        if public.renewal_due() {
            match Self::issue(app, path, Some((self, &public))).await {
                Ok(valid) => {
                    warn!(path = %path.display(), "renewed the local self-signed certificate");
                    return Ok(valid);
                }
                Err(error) if public.not_after < OffsetDateTime::now_utc() => {
                    return Err(error.context("renew expired self-signed certificate"));
                }
                Err(error) => warn!(%error, "could not renew the local certificate, will retry"),
            }
        }
        public.validate(config)
    }

    async fn inspect(&self, source: Source) -> Result<(Public, RustlsConfig)> {
        let data = self.cert.clone();
        let public = tokio::task::spawn_blocking(move || inspect(source, &data)).await??;
        // Only use the normalized chain, even if a PEM file contained
        // unrelated blocks. Rustls checks that the key matches the leaf.
        let config = RustlsConfig::from_pem(public.chain.to_vec(), self.key.to_vec()).await?;
        Ok((public, config))
    }

    pub async fn save(&self, path: std::path::PathBuf, chain: Bytes) -> Result<()> {
        let key = self.key.clone();
        tokio::task::spawn_blocking(move || save_pair(&path, &chain, &key)).await?
    }
}

async fn read(path: &Path) -> Result<Bytes> {
    let meta = tokio::fs::metadata(path).await?;
    ensure!(
        meta.is_file() && meta.len() <= (MAX_PEM * 2) as u64,
        "expected a regular PEM file up to 2 MiB"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    tokio::fs::File::open(path)
        .await?
        .take((MAX_PEM * 2 + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(bytes.len() <= MAX_PEM * 2, "PEM file is too large");
    Ok(bytes.into())
}

/// Store a managed pair together so that an interrupted replacement cannot
/// leave the key and certificate from different generations on disk.
fn save_pair(path: &Path, chain: &[u8], key: &[u8]) -> Result<()> {
    let key = PrivateKeyDer::from_pem_slice(key)?;
    let label = match key {
        PrivateKeyDer::Pkcs1(_) => "RSA PRIVATE KEY",
        PrivateKeyDer::Pkcs8(_) => "PRIVATE KEY",
        PrivateKeyDer::Sec1(_) => "EC PRIVATE KEY",
        _ => anyhow::bail!("unsupported key format"),
    };
    let encoded = pem::encode(&pem::Pem::new(label, key.secret_der()));
    let dir = path.parent().context("missing TLS directory")?;
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(chain)?;
    file.write_all(encoded.as_bytes())?;
    ensure!(
        file.as_file().metadata()?.len() <= (MAX_PEM * 2) as u64,
        "normalized PEM is too large"
    );
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn inspect(source: Source, data: &[u8]) -> Result<Public> {
    let mut certificates = Vec::new();
    let mut chain = String::new();
    for block in CertificateDer::pem_slice_iter(data) {
        let der = block?;
        ensure!(certificates.len() < 16, "too many certificates in chain");
        let (extra, _) =
            parse_x509_certificate(&der).map_err(|_| anyhow::anyhow!("invalid certificate"))?;
        ensure!(extra.is_empty(), "unexpected data after certificate");
        chain.push_str(&pem::encode(&pem::Pem::new("CERTIFICATE", der.as_ref())));
        certificates.push(der);
    }
    let leaf = certificates.first().context("missing certificate")?;
    let (_, parsed) = parse_x509_certificate(leaf).map_err(|_| anyhow::anyhow!("invalid leaf"))?;
    let not_before = parsed.validity().not_before.to_datetime();
    let not_after = parsed.validity().not_after.to_datetime();
    ensure!(
        not_before <= OffsetDateTime::now_utc() && not_before < not_after,
        "certificate is outside its validity period"
    );
    let mut names = Vec::new();
    let mut ips = Vec::new();
    if let Some(ext) = parsed.subject_alternative_name()? {
        for name in &ext.value.general_names {
            match name {
                GeneralName::DNSName(name) => names.push(*name),
                GeneralName::IPAddress(bytes) => {
                    if let Ok(octets) = <[u8; 4]>::try_from(*bytes) {
                        ips.push(IpAddr::V4(Ipv4Addr::from(octets)));
                    } else if let Ok(octets) = <[u8; 16]>::try_from(*bytes) {
                        ips.push(IpAddr::V6(Ipv6Addr::from(octets)));
                    }
                }
                _ => {}
            }
        }
    }
    // A user-supplied chain must never be replaced with a self-signed leaf.
    // Recognize both the VPS installer's certificates and older rcgen defaults.
    let common_name = parsed
        .subject()
        .iter_common_name()
        .next()
        .and_then(|cn| cn.as_str().ok());
    let managed_names = (source == Source::SelfSigned
        && certificates.len() == 1
        && matches!(common_name, Some("CrabServer" | "rcgen self signed cert"))
        && parsed.subject() == parsed.issuer()
        && !parsed.is_ca()
        && parsed.verify_signature(None).is_ok())
    .then(|| {
        names
            .iter()
            .map(|name| name.to_string())
            .chain(ips.iter().map(ToString::to_string))
            .collect()
    });
    let info = json!({
        "source": source.label(),
        "subject": parsed.subject().to_string(),
        "issuer": parsed.issuer().to_string(),
        "dns_names": names,
        "ips": ips,
        "not_before": not_before.format(&Rfc3339)?,
        "not_after": not_after.format(&Rfc3339)?,
        "sha256": hex::encode(digest(&SHA256, leaf.as_ref())),
        "trusted": trusted(&certificates)
    });
    Ok(Public {
        source,
        chain: chain.into(),
        info,
        not_after,
        managed_names,
    })
}

// Trust here refers to the server's own root store. The TV can use a
// different store and must also check its hostname against the certificate.
fn trusted(chain: &[CertificateDer<'_>]) -> bool {
    let Ok(leaf) = webpki::EndEntityCert::try_from(&chain[0]) else {
        return false;
    };
    let roots = rustls_native_certs::load_native_certs();
    let anchors: Vec<_> = roots
        .certs
        .iter()
        .filter_map(|cert| webpki::anchor_from_trusted_cert(cert).ok())
        .collect();
    leaf.verify_for_usage(
        webpki::ALL_VERIFICATION_ALGS,
        &anchors,
        &chain[1..],
        UnixTime::now(),
        webpki::KeyUsage::server_auth(),
        None,
        None,
    )
    .is_ok()
}

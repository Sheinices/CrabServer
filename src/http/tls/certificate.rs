use std::{
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use axum_server::tls_rustls::RustlsConfig;
use ring::digest::{SHA256, digest};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, UnixTime, pem::PemObject};
use serde_json::{Value, json};
use tempfile::NamedTempFile;
use time::format_description::well_known::Rfc3339;
use tokio::io::AsyncReadExt;
use x509_parser::{extensions::GeneralName, parse_x509_certificate};

use super::{MAX_PEM, Source};

pub(super) struct Pair {
    pub cert: Bytes,
    pub key: Bytes,
}

pub(super) struct Public {
    pub source: Source,
    pub chain: Bytes,
    pub info: Value,
}

pub(super) struct Validated {
    pub public: Public,
    pub config: RustlsConfig,
}

impl Pair {
    pub fn generate(addresses: &[IpAddr]) -> Result<Self> {
        let mut names = vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
            "::1".to_owned(),
        ];
        names.extend(
            addresses
                .iter()
                .filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
                .map(ToString::to_string),
        );
        let pair = rcgen::generate_simple_self_signed(names)?;
        Ok(Self {
            cert: pair.cert.pem().into(),
            key: pair.signing_key.serialize_pem().into(),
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
        let data = self.cert.clone();
        let public = tokio::task::spawn_blocking(move || inspect(source, &data)).await??;
        // Only use the normalized chain, even if a PEM file contained
        // unrelated blocks. Rustls checks that the key matches the leaf.
        let config = RustlsConfig::from_pem(public.chain.to_vec(), self.key.to_vec()).await?;
        Ok(Validated { public, config })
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
    ensure!(
        parsed.validity().is_valid(),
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
    let info = json!({
        "source": source.label(),
        "subject": parsed.subject().to_string(),
        "issuer": parsed.issuer().to_string(),
        "dns_names": names,
        "ips": ips,
        "not_before": parsed.validity().not_before.to_datetime().format(&Rfc3339)?,
        "not_after": parsed.validity().not_after.to_datetime().format(&Rfc3339)?,
        "sha256": hex::encode(digest(&SHA256, leaf.as_ref())),
        "trusted": trusted(&certificates)
    });
    Ok(Public {
        source,
        chain: chain.into(),
        info,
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

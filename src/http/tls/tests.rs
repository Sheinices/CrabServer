use std::{fs, path::Path};

use anyhow::Result;
use rcgen::{CertificateParams, DnType, KeyPair};
use time::OffsetDateTime;

use super::{App, Args, Duration, Instant, Pair, Paths, Source, start};
use crate::library::Library;

fn local_args(path: &Path) -> Result<Args> {
    #[cfg(feature = "router-lite")]
    if !path.join("lite.keys").exists() {
        crate::http::init_lite(path)?;
    }
    let mut args = Args::local(0, path)?;
    args.ssl = true;
    args.offline = true;
    args.public_url = Some("https://media.example.org:8091".parse()?);
    Ok(args)
}

fn certificate(name: &str, days_left: i64) -> Result<String> {
    let key = KeyPair::generate()?;
    let mut params = CertificateParams::new(vec![
        "video.example.org".into(),
        "192.0.2.54".into(),
        "2001:db8::1".into(),
    ])?;
    params.distinguished_name.push(DnType::CommonName, name);
    params.not_after = OffsetDateTime::now_utc() + time::Duration::days(days_left);
    params.not_before = params.not_after - time::Duration::days(365);
    let cert = params.self_signed(&key)?;
    Ok(cert.pem() + &key.serialize_pem())
}

async fn tick(app: &App) {
    let tls = app.tls.get().unwrap();
    *tls.edit.lock().await = Instant::now() - Duration::from_secs(61);
    tls.refresh(app).await;
}

#[tokio::test]
async fn startup_renews_an_expired_local_certificate_once_and_preserves_its_key() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("crabserver.pem");
    let expired = certificate("CrabServer", -1)?;
    fs::write(&path, &expired)?;
    let app = App::new(Library::open(local_args(dir.path())?)?)?;
    start(&app).await?;
    let renewed = fs::read(&path)?;
    let original = pem::parse_many(&expired)?;
    let saved = pem::parse_many(&renewed)?;
    assert_ne!(saved[0].contents(), original[0].contents());
    assert_eq!(saved[1].contents(), original[1].contents());
    let info = app.tls.get().unwrap().public.read().info.clone();
    for (field, name) in [
        ("dns_names", "media.example.org"),
        ("dns_names", "video.example.org"),
        ("ips", "192.0.2.54"),
        ("ips", "2001:db8::1"),
        ("ips", "127.0.0.1"),
    ] {
        assert!(info[field].as_array().unwrap().iter().any(|v| v == name));
    }
    let reloaded = Source::SelfSigned.load_or_create(&app).await?;
    assert_eq!(reloaded.public.info["sha256"], info["sha256"]);
    assert_eq!(fs::read(path)?, renewed);
    app.library.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn refresh_keeps_the_active_pair_until_a_local_renewal_can_be_saved() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("crabserver.pem");
    let app = App::new(Library::open(local_args(dir.path())?)?)?;
    start(&app).await?;
    let tls = app.tls.get().unwrap();
    // Simulate an active certificate reaching the renewal window.
    let due = certificate("rcgen self signed cert", 29)?;
    fs::write(&path, &due)?;
    let pair = Pair::read(&path, &path).await?;
    tls.activate(pair.verify(Source::SelfSigned).await?);
    let before = tls.public.read().chain.clone();
    fs::remove_file(&path)?;
    tick(&app).await;
    assert!(!path.exists());
    assert_eq!(tls.public.read().chain, before);
    fs::write(&path, &due)?;
    tick(&app).await;
    let after = tls.public.read().chain.clone();
    assert_ne!(after, before);
    assert!(fs::read(&path)?.starts_with(&after));
    assert!(!tls.public.read().renewal_due());
    app.library.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn renewal_never_overwrites_an_unrecognized_or_unusable_pair() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("crabserver.pem");
    let app = App::new(Library::open(local_args(dir.path())?)?)?;
    let expired = certificate("CrabServer", -1)?;
    let other = certificate("other", -1)?;
    let mut mismatch = pem::parse_many(&expired)?;
    mismatch[1] = pem::parse_many(&other)?.remove(1);
    for data in [
        other,
        certificate("CrabServer", 370)?,
        pem::encode_many(&mismatch),
        format!("{expired}{expired}"),
        "invalid PEM".to_owned(),
    ] {
        fs::write(&path, &data)?;
        assert!(Source::SelfSigned.load_or_create(&app).await.is_err());
        assert_eq!(fs::read_to_string(&path)?, data);
    }
    fs::write(&path, &expired)?;
    let file = Source::User(Paths {
        cert: path.clone(),
        key: path.clone(),
    });
    assert!(file.load(&app).await.is_err());
    let pair = Pair::read(&path, &path).await?;
    assert!(pair.verify(Source::Uploaded).await.is_err());
    assert_eq!(fs::read_to_string(path)?, expired);
    app.library.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn external_reload_is_optional_and_only_activates_a_valid_pair() -> Result<()> {
    for automatic in [false, true] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("external.pem");
        let mut args = local_args(dir.path())?;
        args.sslcert = Some(path.clone());
        args.sslkey = Some(path.clone());
        args.auto_reload_certs = automatic;
        let original = certificate("CrabServer", 2)?;
        fs::write(&path, &original)?;
        let app = App::new(Library::open(args)?)?;
        start(&app).await?;
        let tls = app.tls.get().unwrap();
        let before = tls.public.read().chain.clone();
        assert_eq!(fs::read_to_string(&path)?, original);
        fs::write(&path, certificate("CrabServer", -1)?)?;
        tick(&app).await;
        assert_eq!(tls.public.read().chain, before);
        let replacement = certificate("CrabServer", 4)?;
        fs::write(&path, &replacement)?;
        tick(&app).await;
        assert_eq!(tls.public.read().chain != before, automatic);
        assert_eq!(fs::read_to_string(path)?, replacement);
        app.library.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn manual_and_read_only_modes_never_renew_the_local_pair() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("crabserver.pem");
    let due = certificate("CrabServer", 2)?;
    let expired = certificate("CrabServer", -1)?;
    for read_only in [false, true] {
        let mut args = local_args(dir.path())?;
        args.rdb = read_only;
        args.auto_reload_certs = read_only;
        let app = App::new(Library::open(args)?)?;
        fs::write(&path, &due)?;
        start(&app).await?;
        tick(&app).await;
        assert_eq!(fs::read_to_string(&path)?, due);
        fs::write(&path, &expired)?;
        assert!(Source::SelfSigned.load_or_create(&app).await.is_err());
        assert_eq!(fs::read_to_string(&path)?, expired);
        app.library.shutdown().await;
    }
    Ok(())
}

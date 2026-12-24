mod certificate;
#[cfg(test)]
mod tests;

use std::{
    net::SocketAddr,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{Context, ensure};
use axum::{
    Json,
    body::{Bytes, to_bytes},
    extract::{ConnectInfo, FromRequest, Multipart, Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use axum_server::tls_rustls::RustlsConfig;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tracing::warn;

use super::{ApiError, App, Result, decode};
use crate::config::{Args, MIB};
use certificate::{Pair, Public, Validated};

const MAX_PEM: usize = MIB as usize;
pub const MAX_UPLOAD: usize = MAX_PEM * 2 + 65536;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Source {
    #[default]
    SelfSigned,
    Uploaded,
    User(Paths),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Paths {
    cert: PathBuf,
    key: PathBuf,
}

impl Source {
    fn label(&self) -> &'static str {
        match self {
            Self::SelfSigned => "self-signed",
            Self::Uploaded => "uploaded",
            Self::User(_) => "user",
        }
    }

    fn paths(&self, args: &Args) -> Paths {
        if let Self::User(paths) = self {
            return paths.clone();
        }
        let name = match self {
            Self::SelfSigned => "crabserver.pem",
            _ => "crabserver-uploaded.pem",
        };
        let path = args.path.join(name);
        Paths {
            cert: path.clone(),
            key: path,
        }
    }

    async fn load(&self, app: &App) -> anyhow::Result<Validated> {
        let args = &app.library.args;
        let paths = self.paths(args);
        let pair = Pair::read(&paths.cert, &paths.key).await?;
        if matches!(self, Self::SelfSigned) && args.auto_reload_certs && !args.rdb {
            return pair.verify_or_renew(app, &paths.cert).await;
        }
        pair.verify(self.clone()).await
    }

    async fn load_or_create(&self, app: &App) -> anyhow::Result<Validated> {
        let args = &app.library.args;
        if matches!(self, Self::SelfSigned) {
            let path = self.paths(args).cert;
            if let Err(error) = tokio::fs::symlink_metadata(&path).await {
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(error.into());
                }
                ensure!(
                    !args.rdb,
                    "read-only mode requires an existing certificate and key"
                );
                let valid = Pair::issue(app, &path, None).await?;
                warn!(path = %path.display(), "generated a local self-signed certificate");
                return Ok(valid);
            }
        }
        self.load(app).await
    }
}

pub struct Manager {
    config: RustlsConfig,
    public: RwLock<Public>,
    edit: Mutex<Instant>,
}

pub async fn start(app: &App) -> anyhow::Result<RustlsConfig> {
    let args = &app.library.args;
    let source = if let (Some(cert), Some(key)) = (&args.sslcert, &args.sslkey) {
        Source::User(Paths {
            cert: cert.clone(),
            key: key.clone(),
        })
    } else {
        app.library.store.load("tls_source")?
    };
    let valid = source
        .load_or_create(app)
        .await
        .context("load TLS certificate and key")?;
    let manager = Manager {
        config: valid.config.clone(),
        public: RwLock::new(valid.public),
        edit: Mutex::new(Instant::now()),
    };
    ensure!(app.tls.set(manager).is_ok(), "TLS already started");
    Ok(valid.config)
}

impl Manager {
    fn activate(&self, valid: Validated) {
        let mut current = self.public.write();
        self.config.reload_from_config(valid.config.get_inner());
        *current = valid.public;
    }

    /// Keep serving the last valid pair during renewal or replacement.
    /// The lock also prevents an old refresh from reverting an API update.
    pub async fn refresh(&self, app: &App) {
        let args = &app.library.args;
        if !args.auto_reload_certs {
            return;
        }
        let Ok(mut last) = self.edit.try_lock() else {
            return;
        };
        if last.elapsed() < Duration::from_secs(60) {
            return;
        }
        *last = Instant::now();
        let source = {
            let current = self.public.read();
            match &current.source {
                Source::User(_) => current.source.clone(),
                Source::SelfSigned if !args.rdb && current.renewal_due() => Source::SelfSigned,
                _ => return,
            }
        };
        match source.load(app).await {
            Ok(new) if new.public.chain != self.public.read().chain => self.activate(new),
            Ok(_) => {}
            Err(error) => warn!(%error, "could not reload the TLS files"),
        }
    }
}

pub async fn status(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Json<Value> {
    let args = &app.library.args;
    let local = peer.ip().to_canonical().is_loopback();
    let editable = args.ssl && !args.rdb && args.sslcert.is_none();
    let (cert, automation) = match app.tls.get() {
        Some(tls) => {
            let current = tls.public.read();
            (current.info.clone(), current.automation(args))
        }
        None => (json!({"source": "none", "trusted": false}), "off"),
    };
    Json(json!({
        "enabled": args.ssl,
        "port": args.ssl.then(|| args.sslport.to_string()),
        "http_port": app.http_port().to_string(),
        "http_enabled": !args.https_only,
        "http_players": !args.http_players.is_empty(),
        "force_https": args.force_https,
        "http_media": args.http_media,
        "read_only": args.rdb,
        "cert_from_flags": args.sslcert.is_some(),
        "cert_update": automation,
        "can_set_paths": editable && local,
        "can_upload": editable && (local || app.secure),
        "cert": cert
    }))
}

pub async fn download(State(app): State<App>) -> Result<Response> {
    let tls = app
        .tls
        .get()
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "no certificate configured".into()))?;
    let chain = tls.public.read().chain.clone();
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-x509-ca-cert"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"crabserver.crt\"",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        chain,
    )
        .into_response())
}

fn conflict(message: &str) -> ApiError {
    ApiError(StatusCode::CONFLICT, message.to_owned())
}

pub async fn change(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Result<Json<Value>> {
    let args = &app.library.args;
    let tls = app
        .tls
        .get()
        .ok_or_else(|| conflict("start with --ssl to change a certificate"))?;
    app.writable()?;
    if args.sslcert.is_some() {
        return Err(conflict("the certificate is set by command-line options"));
    }
    let local = peer.ip().to_canonical().is_loopback();
    let mut last = tls.edit.try_lock().map_err(ApiError::busy)?;
    let previous = tls.public.read().source.clone();
    let valid = match request.uri().path() {
        "/ssl/upload" => {
            if !local && !app.secure {
                return Err(ApiError(
                    StatusCode::FORBIDDEN,
                    "use HTTPS for a key upload".into(),
                ));
            }
            let pair = upload(request).await?;
            let valid = pair.verify(Source::Uploaded).await.map_err(ApiError::bad)?;
            let path = Source::Uploaded.paths(args).cert;
            pair.save(path, valid.public.chain.clone()).await?;
            valid
        }
        "/ssl/paths" => {
            if !local {
                return Err(ApiError(
                    StatusCode::FORBIDDEN,
                    "paths require a local request".into(),
                ));
            }
            let body = to_bytes(request.into_body(), 16 * 1024)
                .await
                .map_err(ApiError::bad)?;
            let paths: Paths = decode(&body)?;
            if !paths.cert.is_absolute() || !paths.key.is_absolute() {
                return Err(ApiError::bad(
                    "absolute certificate and key paths are required",
                ));
            }
            Source::User(paths)
                .load(&app)
                .await
                .map_err(ApiError::bad)?
        }
        "/ssl/selfsigned" => Source::SelfSigned.load_or_create(&app).await?,
        "/ssl/regenerate" if previous == Source::SelfSigned => {
            Pair::issue(&app, &previous.paths(args).cert, None).await?
        }
        _ => {
            return Err(conflict(
                "only a self-signed certificate can be regenerated",
            ));
        }
    };
    if previous != valid.public.source {
        app.library
            .store
            .save("tls_source", &valid.public.source)
            .await?;
    }
    let clear_upload = previous == Source::Uploaded && valid.public.source == Source::SelfSigned;
    tls.activate(valid);
    *last = Instant::now();
    if clear_upload
        && let Err(error) = tokio::fs::remove_file(Source::Uploaded.paths(args).cert).await
    {
        warn!(%error, "could not remove previously uploaded certificate");
    }
    drop(last);
    Ok(status(State(app), ConnectInfo(peer)).await)
}

async fn upload(request: Request) -> Result<Pair> {
    let mut form = Multipart::from_request(request, &())
        .await
        .map_err(ApiError::bad)?;
    let mut cert = None;
    let mut key = None;
    while let Some(field) = form.next_field().await.map_err(ApiError::bad)? {
        let output = match field.name() {
            Some("cert") if cert.is_none() => &mut cert,
            Some("key") if key.is_none() => &mut key,
            _ => return Err(ApiError::bad("expected one cert and one key")),
        };
        let data: Bytes = field.bytes().await.map_err(ApiError::bad)?;
        if data.len() > MAX_PEM {
            return Err(ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "PEM exceeds 1 MiB".into(),
            ));
        }
        *output = Some(data);
    }
    Ok(Pair {
        cert: cert.ok_or_else(|| ApiError::bad("cert file required"))?,
        key: key.ok_or_else(|| ApiError::bad("key file required"))?,
    })
}

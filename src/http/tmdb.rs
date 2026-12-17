//! Fetch a small set of movie and series posters for the local web panel.
//! Tracker URLs, magnet links and API credentials never go back in the results.

use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{Extension, Json, body::Bytes, extract::State};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use super::{ApiError, App, decode, security::Access};
use crate::links::{checked_get, read_bounded};

const API: &str = "https://api.themoviedb.org";
const IMAGES: &str = "https://image.tmdb.org";
const LIMIT: usize = 10;
const TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Deserialize)]
pub(super) struct Query {
    title: String,
    language: String,
}

#[derive(Serialize)]
pub(super) struct Poster {
    title: String,
    year: Option<u16>,
    kind: String,
    url: String,
    fallback: Option<String>,
}

fn text<'a>(config: &'a Value, key: &str) -> Option<&'a str> {
    config
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn base(value: &str, allow_local: bool) -> Result<Url> {
    let url = Url::parse(value)?;
    let secure = url.scheme() == "https";
    let local = allow_local
        && url.scheme() == "http"
        && match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unique_local(),
            Some(url::Host::Domain(host)) => host == "localhost",
            None => false,
        };
    ensure!(
        (secure || local)
            && url.has_host()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "invalid TMDB base address"
    );
    Ok(url)
}

fn api_url(config: &Value, allow_local: bool) -> Result<Url> {
    let mut url = base(text(config, "APIURL").unwrap_or(API), allow_local)?;
    let prefix = url
        .path()
        .trim_end_matches('/')
        .trim_end_matches("/search/multi")
        .trim_end_matches("/3");
    url.set_path(&format!("{prefix}/3/search/multi"));
    Ok(url)
}

fn image_url(root: &Url, file: &str) -> String {
    let prefix = root.as_str().trim_end_matches('/').trim_end_matches("/t/p");
    format!("{prefix}/t/p/w300/{file}")
}

fn results(config: &Value, language: &str, data: &Value, allow_local: bool) -> Result<Vec<Poster>> {
    let default = base(text(config, "ImageURL").unwrap_or(IMAGES), allow_local)?;
    let preferred = if language == "ru" {
        text(config, "ImageURLRu")
            .map(|url| base(url, allow_local))
            .transpose()?
    } else {
        None
    };
    let images = preferred.as_ref().unwrap_or(&default);
    let mut seen = HashSet::new();
    let mut posters = Vec::new();
    for item in data["results"].as_array().context("missing TMDB results")? {
        let (kind, title, date) = match item["media_type"].as_str() {
            Some("movie") => ("movie", "title", "release_date"),
            Some("tv") => ("tv", "name", "first_air_date"),
            _ => continue,
        };
        let Some(file) = text(item, "poster_path").and_then(|path| path.strip_prefix('/')) else {
            continue;
        };
        if file.len() > 128
            || file.contains("..")
            || !file
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || ![".jpg", ".jpeg", ".png", ".webp"]
                .iter()
                .any(|suffix| file.ends_with(suffix))
        {
            continue;
        }
        let Some(title) = text(item, title) else {
            continue;
        };
        if !seen.insert(file) {
            continue;
        }
        let year = text(item, date)
            .and_then(|s| s.get(..4))
            .and_then(|s| s.parse().ok());
        posters.push(Poster {
            title: title.chars().take(180).collect(),
            year,
            kind: kind.into(),
            url: image_url(images, file),
            fallback: (images != &default).then(|| image_url(&default, file)),
        });
        if posters.len() == LIMIT {
            break;
        }
    }
    Ok(posters)
}

async fn lookup(config: &Value, query: &Query, allow_local: bool) -> Result<Vec<Poster>> {
    let key = text(config, "APIKey").context("missing API key")?;
    let mut url = api_url(config, allow_local)?;
    url.query_pairs_mut()
        .append_pair("language", &query.language)
        .append_pair("include_adult", "false")
        .append_pair("query", query.title.trim());
    let bearer = key.starts_with("Bearer ") || key.matches('.').count() == 2;
    if !bearer {
        url.query_pairs_mut().append_pair("api_key", key);
    }
    let mut request = checked_get(&url, allow_local, TIMEOUT).await?;
    if bearer {
        request = request.bearer_auth(key.strip_prefix("Bearer ").unwrap_or(key));
    }
    let response = request.send().await.map_err(reqwest::Error::without_url)?;
    let data = read_bounded(response, 1024 * 1024).await?;
    results(
        config,
        &query.language,
        &serde_json::from_slice(&data)?,
        allow_local,
    )
}

pub(super) async fn posters(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    body: Bytes,
) -> super::Result<Json<Vec<Poster>>> {
    access.require_admin()?;
    let query: Query = decode(&body)?;
    let title = query.title.trim();
    if title.is_empty()
        || title.chars().count() > 120
        || title.contains("://")
        || title.to_lowercase().contains("magnet:")
        || !matches!(query.language.as_str(), "ru" | "en")
    {
        return Err(ApiError::bad("Введите название фильма или сериала"));
    }
    let settings = app.library.settings();
    if text(&settings.tmdb_settings, "APIKey").is_none() {
        return Err(ApiError::bad("Укажите ключ TMDB в настройках приложения"));
    }
    let _slot = app.poster_lookups.try_acquire().map_err(ApiError::busy)?;
    let search = lookup(
        &settings.tmdb_settings,
        &query,
        app.library.args.allow_local_sources,
    );
    // Neither failures nor redirects should expose the API key or other request parameters.
    match tokio::time::timeout(TIMEOUT, search).await {
        Ok(Ok(items)) => Ok(Json(items)),
        _ => Err(ApiError::busy(
            "Не удалось получить постеры. Проверьте адрес и ключ TMDB.",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn search_url_accepts_custom_prefixes_without_duplicating_the_api_path() -> Result<()> {
        for suffix in ["", "/", "/3", "/3/search/multi/"] {
            let config = json!({"APIURL": format!("https://example.org/api{suffix}")});
            assert_eq!(
                api_url(&config, false)?.as_str(),
                "https://example.org/api/3/search/multi"
            );
        }
        for invalid in [
            "http://example.org",
            "https://user@example.org",
            "https://example.org?x=1",
        ] {
            assert!(base(invalid, true).is_err());
        }
        Ok(())
    }

    #[test]
    fn results_exclude_people_duplicates_and_untrusted_paths() -> Result<()> {
        let config = json!({"ImageURLRu":"https://mirror.example.org", "ImageURL":IMAGES});
        let data = json!({"results":[
            {"media_type":"person","name":"Actor","poster_path":"/photo.jpg"},
            {"media_type":"movie","title":"One","poster_path":"/first.jpg","release_date":"2025-01-03"},
            {"media_type":"tv","name":"Other","poster_path":"/first.jpg"},
            {"media_type":"movie","title":"Bad","poster_path":"/../bad.jpg"},
            {"media_type":"tv","name":"Series","poster_path":"/second.png"}
        ]});
        let posters = results(&config, "ru", &data, false)?;
        assert_eq!(posters.len(), 2);
        assert_eq!(posters[0].year, Some(2025));
        assert_eq!(
            posters[0].url,
            "https://mirror.example.org/t/p/w300/first.jpg"
        );
        assert_eq!(
            posters[0].fallback.as_deref(),
            Some("https://image.tmdb.org/t/p/w300/first.jpg")
        );
        assert_eq!(posters[1].title, "Series");
        assert_eq!(results(&config, "en", &data, false)?[0].fallback, None);
        Ok(())
    }
}

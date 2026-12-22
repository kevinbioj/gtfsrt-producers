//! Tient le GTFS statique à jour.

use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::Result;
use gtfsrt_common::{
    gtfs::{Archive, save},
    http::send,
    runtime::compute,
};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use reqwest::{Client, header};
use serde::Deserialize;

use crate::{
    config::{GTFS_CHECK_INTERVAL, STATIC_GTFS_METADATA_URL, STATIC_GTFS_URL},
    gtfs::Gtfs,
};

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const SIGNATURE_TIMEOUT: Duration = Duration::from_secs(10);

pub struct GtfsResource {
    client: Client,
    state: RwLock<State>,
}

struct State {
    gtfs: Arc<Gtfs>,
    imported_at: Timestamp,
    /// Version chargée, telle que la publie le portail.
    signature: Option<Signature>,
}

/// Version publiée de l'archive, et sa date de parution lorsque celle-ci se lit : la signature n'est parfois qu'un ETag
/// ou une taille.
struct Signature {
    value: String,
    published_at: Option<Timestamp>,
}

impl GtfsResource {
    /// Charge le GTFS. Un échec laisse un GTFS vide, que [`Self::keep_fresh`] retentera de charger.
    pub async fn load(client: Client) -> Self {
        let state = load(&client).await.unwrap_or_else(|error| {
            eprintln!("✘ Failed to load static GTFS: {error:#}");
            State { gtfs: Arc::default(), imported_at: Timestamp::now(), signature: None }
        });
        Self { client, state: RwLock::new(state) }
    }

    pub fn gtfs(&self) -> Arc<Gtfs> {
        self.state.read().unwrap().gtfs.clone()
    }

    /// Date de parution de la version chargée, à défaut l'instant de son import.
    pub fn last_modified(&self) -> Timestamp {
        let state = self.state.read().unwrap();
        state.signature.as_ref().and_then(|signature| signature.published_at).unwrap_or(state.imported_at)
    }

    /// Recharge le GTFS dès que le portail en publie une nouvelle version.
    pub async fn keep_fresh(&self) {
        loop {
            tokio::time::sleep(GTFS_CHECK_INTERVAL).await;

            // Inchangé, ou signature indisponible : on garde ce qui est chargé.
            let Some(remote) = fetch_signature(&self.client).await else { continue };
            if self.state.read().unwrap().signature.as_ref().is_some_and(|current| current.value == remote.value) {
                continue;
            }

            match load(&self.client).await {
                Ok(state) => {
                    *self.state.write().unwrap() = state;
                    println!("✓ Static GTFS updated (new version published).");
                }
                Err(error) => eprintln!("✘ Failed to update static GTFS: {error:#}"),
            }
        }
    }
}

async fn load(client: &Client) -> Result<State> {
    println!("➔ Fetching static GTFS.");
    let archive = save(send(client.get(STATIC_GTFS_URL), DOWNLOAD_TIMEOUT).await?).await?;
    let gtfs = compute(move || Gtfs::import(Archive::from_file(archive)?)).await?;
    Ok(State { gtfs: Arc::new(gtfs), imported_at: Timestamp::now(), signature: fetch_signature(client).await })
}

/// Le portail sert l'archive sans ETag ni `Last-Modified` : la date de publication se lit sur les métadonnées du jeu de
/// données, et ce que dit l'archive elle-même (sa taille, à défaut) sert de repli.
async fn fetch_signature(client: &Client) -> Option<Signature> {
    if let Some(published) = fetch_publication_date(client).await {
        return Some(Signature { published_at: parse_date(&published), value: published });
    }

    let response = send(client.head(STATIC_GTFS_URL), SIGNATURE_TIMEOUT).await.ok()?;
    let header = |name| Some(response.headers().get(name)?.to_str().ok()?.to_owned());
    let last_modified = header(header::LAST_MODIFIED);
    let published_at = last_modified.as_deref().and_then(parse_date);
    let value = header(header::ETAG).or(last_modified).or_else(|| header(header::CONTENT_LENGTH))?;
    Some(Signature { value, published_at })
}

async fn fetch_publication_date(client: &Client) -> Option<String> {
    let response = send(client.get(STATIC_GTFS_METADATA_URL), SIGNATURE_TIMEOUT).await.ok()?;
    parse_metadata(&response.bytes().await.ok()?)
}

fn parse_metadata(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Metadata {
        metas: Metas,
    }

    #[derive(Deserialize)]
    struct Metas {
        default: DefaultMetas,
    }

    #[derive(Deserialize)]
    struct DefaultMetas {
        modified: Option<String>,
        data_processed: Option<String>,
    }

    let metas = serde_json::from_slice::<Metadata>(body).ok()?.metas.default;
    metas.modified.or(metas.data_processed).filter(|date| !date.is_empty())
}

/// Une date de parution, quelle que soit la façon dont le portail l'écrit : un instant ISO, une date seule (rapportée à
/// son minuit UTC), ou une date HTTP.
fn parse_date(value: &str) -> Option<Timestamp> {
    let midnight = |date: Date| Some(date.to_zoned_datetime(TimeZone::UTC).ok()?.timestamp());
    value
        .parse()
        .ok()
        .or_else(|| midnight(value.parse().ok()?))
        .or_else(|| Some(jiff::fmt::rfc2822::parse(value).ok()?.timestamp()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_publication_dates() {
        let date = |value| parse_date(value).map(|date| date.to_string());
        assert_eq!(date("2026-09-10T12:00:00+02:00").as_deref(), Some("2026-09-10T10:00:00Z"));
        assert_eq!(date("2026-09-10").as_deref(), Some("2026-09-10T00:00:00Z"));
        assert_eq!(date("Thu, 10 Sep 2026 10:00:00 GMT").as_deref(), Some("2026-09-10T10:00:00Z"));
        assert_eq!(date("\"5f3a-etag\""), None);
    }

    #[test]
    fn reads_metadata() {
        let modified = br#"{"metas":{"default":{"modified":"2026-09-10","data_processed":"2026-09-11"}}}"#;
        assert_eq!(parse_metadata(modified).as_deref(), Some("2026-09-10"));
        let processed = br#"{"metas":{"default":{"modified":null,"data_processed":"2026-09-11"}}}"#;
        assert_eq!(parse_metadata(processed).as_deref(), Some("2026-09-11"));
        assert_eq!(parse_metadata(b"{}"), None);
    }
}

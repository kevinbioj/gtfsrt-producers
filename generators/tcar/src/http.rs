//! Le client HTTP du producteur.

use std::fs::File;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Result, bail};
use gtfsrt_common::gtfs::save;
use gtfsrt_common::http::signature_of;
use reqwest::{Client, Response, StatusCode};

/// Le délai d'une requête qui n'en demande pas de plus court : une archive GTFS tient largement dedans.
const TIMEOUT: Duration = Duration::from_secs(300);

/// Cloudflare refuse les agents par défaut : celui-ci se nomme.
pub static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .user_agent("gtfsrt-tcar")
        .connect_timeout(Duration::from_secs(10))
        .timeout(TIMEOUT)
        .build()
        .expect("le client HTTP se construit")
});

/// Une réponse exploitable : ni erreur, ni « 204 No Content ».
pub async fn fetch(url: &str, timeout: Duration) -> Result<Response> {
    let response = CLIENT.get(url).timeout(timeout).send().await?;
    if !response.status().is_success() || response.status() == StatusCode::NO_CONTENT {
        bail!("HTTP {}", response.status().as_u16());
    }
    Ok(response)
}

pub async fn fetch_bytes(url: &str, timeout: Duration) -> Result<Vec<u8>> {
    Ok(fetch(url, timeout).await?.bytes().await?.into())
}

pub async fn fetch_json<T: serde::de::DeserializeOwned>(url: &str) -> Result<T> {
    Ok(fetch(url, TIMEOUT).await?.json().await?)
}

/// Requête HEAD légère : renvoie la signature de la version publiée, ou `None` si indisponible.
pub async fn fetch_signature(url: &str) -> Option<String> {
    let response = CLIENT.head(url).timeout(Duration::from_secs(30)).send().await.ok()?;
    if response.status().is_success() { signature_of(response.headers()) } else { None }
}

/// Une archive, gardée sur le disque, et sa signature.
pub async fn fetch_archive(url: &str) -> Result<(File, Option<String>)> {
    let response = fetch(url, TIMEOUT).await?;
    let signature = signature_of(response.headers());
    Ok((save(response).await?, signature))
}

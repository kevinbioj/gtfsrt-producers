//! HTTP client.

use std::time::Duration;

use anyhow::{Result, ensure};
use axum::body::Bytes;
use reqwest::{Client, ClientBuilder, RequestBuilder, Response, header::HeaderMap};

/// Known to be accepted by every data source (default of Node.js, in which the producers used to be written).
const USER_AGENT: &str = "node";

pub fn client() -> Result<Client> {
    Ok(client_builder().build()?)
}

/// Producers poll a few hosts, one request after the other: a single idle connection by host is enough.
pub fn client_builder() -> ClientBuilder {
    Client::builder().user_agent(USER_AGENT).pool_max_idle_per_host(1)
}

/// Sends a request, and fails unless its response is successful. Errors do not tell the query of the URL, which may hold
/// an API key.
pub async fn send(request: RequestBuilder, timeout: Duration) -> Result<Response> {
    let response = request.timeout(timeout).send().await.map_err(|error| match error.url().cloned() {
        Some(mut url) => {
            url.set_query(None);
            error.with_url(url)
        }
        None => error,
    })?;
    let (status, url) = (response.status(), response.url());
    ensure!(
        status.is_success(),
        "Got HTTP {} from '{}{}'",
        status.as_u16(),
        url.origin().ascii_serialization(),
        url.path()
    );
    Ok(response)
}

pub async fn fetch(client: &Client, url: &str, timeout: Duration) -> Result<Bytes> {
    Ok(send(client.get(url), timeout).await?.bytes().await.map_err(reqwest::Error::without_url)?)
}

/// Published version of a resource, if any header tells it. Dates come first: the same file may have a different `ETag` on
/// each server that holds it.
pub fn signature_of(headers: &HeaderMap) -> Option<String> {
    let header = headers.get(reqwest::header::LAST_MODIFIED).or_else(|| headers.get(reqwest::header::ETAG))?;
    Some(header.to_str().ok()?.to_owned())
}

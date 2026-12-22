//! Client for the Hawk public map web service.

use std::time::Duration;

use anyhow::{Context, Result};
use gtfsrt_common::http;
use reqwest::{
    Client,
    header::{CONTENT_LENGTH, CONTENT_TYPE},
};
use serde::{Deserialize, de::DeserializeOwned};

const API_URL: &str = "https://hawk.hanoverdisplays.com";
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Vehicle {
    pub parc_number: String,
    pub route_number: Option<String>,
    pub longitude: String,
    pub latitude: String,
    pub angle: f64,
    pub destination_name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ScheduledStop {
    pub stop_graph_key: Option<String>,
    /// `HH:MM`
    pub schedule: String,
    /// `Real` once served, `Estimated` before.
    pub state: String,
}

impl ScheduledStop {
    pub fn is_estimated(&self) -> bool {
        self.state == "Estimated"
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TripDetails {
    schedule: Option<Vec<ScheduledStop>>,
}

pub async fn download_vehicles(client: &Client, hawk_id: &str) -> Result<Vec<Vehicle>> {
    call(client, hawk_id, "GetGoogleListOfVehicles", String::new()).await
}

pub async fn download_schedule(
    client: &Client,
    hawk_id: &str,
    parc_number: &str,
) -> Result<Option<Vec<ScheduledStop>>> {
    let body = serde_json::json!({ "ParcNumber": parc_number }).to_string();
    let details: TripDetails = call(client, hawk_id, "GetGoogleRouteInfo", body).await?;
    Ok(details.schedule)
}

async fn call<T: DeserializeOwned>(client: &Client, hawk_id: &str, method: &str, body: String) -> Result<T> {
    #[derive(Deserialize)]
    struct Envelope<T> {
        d: T,
    }

    let request = client
        .post(format!("{API_URL}/{hawk_id}/public/HawkWebService.asmx/{method}"))
        .header(CONTENT_TYPE, "application/json")
        // Not sent by default for an empty body, which Hawk rejects (HTTP 411)
        .header(CONTENT_LENGTH, body.len())
        .body(body);
    let response = http::send(request, TIMEOUT).await?.bytes().await?;
    let envelope: Envelope<T> =
        serde_json::from_slice(&response).with_context(|| format!("Unexpected response of Hawk to {method}"))?;
    Ok(envelope.d)
}

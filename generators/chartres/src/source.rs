//! GTFS-RT feeds published by Navineo, the AVL system of Filibus.

use std::time::Duration;

use anyhow::{Context, Result};
use gtfsrt_common::{gtfs_rt::FeedMessage, http};
use prost::Message;
use reqwest::Client;

pub const TRIP_UPDATES_URL: &str =
    "https://navineo.filibus.sae-chartres.ovh:4435/ProfilGtfsRt2_0RSProducer-FILIBUS/TripUpdate.pb";
pub const VEHICLE_POSITIONS_URL: &str =
    "https://navineo.filibus.sae-chartres.ovh:4435/ProfilGtfsRt2_0RSProducer-FILIBUS/VehiclePosition.pb";

const TIMEOUT: Duration = Duration::from_secs(10);

pub async fn fetch(client: &Client, url: &str) -> Result<FeedMessage> {
    let feed = http::fetch(client, url, TIMEOUT).await?;
    FeedMessage::decode(feed).with_context(|| format!("Invalid GTFS-RT feed at '{url}'"))
}

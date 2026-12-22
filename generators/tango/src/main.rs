mod feed;
mod gtfs;
mod server;

use std::{sync::Arc, time::Duration};

use anyhow::{Result, ensure};
use gtfsrt_common::{gtfs::Resource, http, runtime};
use reqwest::Client;
use tokio::time::{MissedTickBehavior, interval};

use crate::{
    feed::{Cache, Feed},
    gtfs::TripIds,
};

const GTFS_URL: &str = "https://www.data.gouv.fr/api/1/datasets/r/15aeb8a5-1cca-4bb9-ae5f-b6e67e4ff2ab";
const TRIP_UPDATES_URL: &str = "https://transport.data.gouv.fr/resources/80731/download";
const VEHICLE_POSITIONS_URL: &str = "https://transport.data.gouv.fr/resources/80732/download";

const FEED_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_REFRESH_INTERVAL_MS: u64 = 15_000;

#[derive(Default)]
pub struct Caches {
    trip_updates: Cache,
    vehicle_positions: Cache,
}

fn main() -> Result<()> {
    runtime::run("➔ GTFS-RT producer for Tango", run())
}

async fn run() -> Result<()> {
    let refresh_interval = runtime::env_or("REFRESH_INTERVAL_MS", DEFAULT_REFRESH_INTERVAL_MS)?;
    ensure!(refresh_interval > 0, "REFRESH_INTERVAL_MS must be positive");

    let client = http::client()?;
    let trip_ids = Resource::load(client.clone(), GTFS_URL, |mut archive| TripIds::import(&mut archive)).await?;
    println!("✓ Loaded {} trips.", trip_ids.current().len());
    tokio::spawn(trip_ids.clone().keep_fresh());

    let mut ticks = interval(Duration::from_millis(refresh_interval));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);

    // The first tick is immediate: feeds are fetched once before the server starts
    let caches = Arc::new(Caches::default());
    ticks.tick().await;
    refresh_all(&client, &trip_ids.current(), &caches).await;
    runtime::serve(server::router(caches.clone())).await?;

    loop {
        ticks.tick().await;
        refresh_all(&client, &trip_ids.current(), &caches).await;
    }
}

async fn refresh_all(client: &Client, trip_ids: &TripIds, caches: &Caches) {
    tokio::join!(
        refresh(client, trip_ids, &caches.trip_updates, TRIP_UPDATES_URL, "trip updates"),
        refresh(client, trip_ids, &caches.vehicle_positions, VEHICLE_POSITIONS_URL, "vehicle positions"),
    );
}

/// Updates a feed. Upon failure, the previous state is kept.
async fn refresh(client: &Client, trip_ids: &TripIds, cache: &Cache, url: &str, label: &str) {
    let feed = http::fetch(client, url, FEED_TIMEOUT).await.and_then(|source| Feed::from_source(&source, trip_ids));
    match feed {
        Ok(feed) => {
            println!("✓ Updated {} {label}.", feed.entities);
            cache.set(feed);
        }
        Err(error) => eprintln!("✘ Failed to update {label}: {error:#}"),
    }
}

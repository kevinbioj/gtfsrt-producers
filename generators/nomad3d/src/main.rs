mod boubet;
mod cache;
mod config;
mod geo3d;
mod gtfs;
mod matching;
mod processor;
mod sources;

use std::{collections::HashSet, sync::Arc};

use anyhow::Result;
use gtfsrt_common::{
    feed::{Kind, Published},
    gtfs::Resource,
    http, runtime,
    server::{self, Dating},
};
use jiff::tz::TimeZone;
use tokio::time::Instant;

use crate::{config::Config, gtfs::Gtfs, processor::Processor};

const TIMEZONE: &str = "Europe/Paris";

fn main() -> Result<()> {
    runtime::run("gtfsrt-nomad3d · GTFS-RT NOMAD Geo3D and Boubet → regular NOMAD GTFS", run())
}

async fn run() -> Result<()> {
    let config = Config::load()?;
    let timezone = TimeZone::get(TIMEZONE)?;
    let sources = sources::list(&config)?;
    let client = http::client()?;

    // Trips can only be matched if the stops of their line are mapped
    let line_numbers: HashSet<_> =
        sources.iter().flat_map(|source| source.stop_mapping).map(|(number, _)| *number).collect();
    let import = move |mut archive| Gtfs::import(&mut archive, &line_numbers);
    let gtfs = Resource::load(client.clone(), &config.gtfs_url, import).await?;
    println!("✓ {} trips may be matched.", gtfs.current().trip_count());
    tokio::spawn(gtfs.clone().keep_fresh());

    let feeds = Arc::new(Published::default());
    runtime::serve(server::router(feeds.clone(), server::Options { dating: Dating::Content, ..server::LIVE })).await?;

    let poll_interval = config.poll_interval;
    let mut processor = Processor::new(client, config, timezone, sources);
    loop {
        let started_at = Instant::now();
        let (trip_updates, vehicle_positions) = processor.poll(&gtfs.current()).await;
        feeds.set_all([(Kind::TripUpdates, trip_updates), (Kind::VehiclePositions, vehicle_positions)]);
        runtime::rest(poll_interval.saturating_sub(started_at.elapsed())).await;
    }
}

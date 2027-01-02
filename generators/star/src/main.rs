mod gtfs;
mod matching;
mod passages;
mod tracker;

use std::time::Duration;

use anyhow::Result;
use gtfsrt_common::{
    feed::Kind,
    gtfs::Resource,
    http,
    live::{LAST_ARRIVAL_MARGIN, LiveFeeds, MAX_AGE},
    runtime, server,
};
use jiff::tz::TimeZone;
use tokio::time::Instant;

use crate::{gtfs::Gtfs, tracker::Tracker};

const GTFS_URL: &str = "https://eu.ftp.opendatasoft.com/star/gtfs/GTFS_STAR_BUS_METRO_EN_COURS.zip";
const TIMEZONE: &str = "Europe/Paris";
const REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const MAX_EXTRACTION_AGE: i64 = 3 * 60;

const BANNER: &str = "GTFS-RT STAR (métro)";

fn main() -> Result<()> {
    runtime::run(BANNER, run())
}

async fn run() -> Result<()> {
    let feeds = LiveFeeds::serve(server::Options { kinds: &[Kind::TripUpdates], ..server::LIVE }).await?;

    let timezone = TimeZone::get(TIMEZONE)?;
    let client = http::client()?;
    let gtfs = Resource::load(client.clone(), GTFS_URL, |mut archive| Gtfs::import(&mut archive)).await?;
    tokio::spawn(gtfs.clone().keep_fresh());

    let mut tracker = Tracker::default();
    let mut extracted_at = 0;

    loop {
        let started_at = Instant::now();

        match passages::fetch(&client, &timezone).await {
            Ok(Some(reading)) if reading.extracted_at != extracted_at => {
                extracted_at = reading.extracted_at;
                tracker.update(&reading, &gtfs.current(), &timezone);
                let updates = tracker.trip_updates(extracted_at);
                let mut entities = feeds.entities(Kind::TripUpdates);
                entities.clear();
                for (id, update) in &updates {
                    entities.insert(id, update, extracted_at + MAX_AGE + LAST_ARRIVAL_MARGIN);
                }
                println!("✓ {} trip updates, {} with a train", updates.len(), tracker::identified(&updates));
            }
            Ok(_) => {}
            Err(error) => eprintln!("✘ Unable to fetch the passages: {error:#}"),
        }

        if runtime::now() - extracted_at > MAX_EXTRACTION_AGE {
            feeds.entities(Kind::TripUpdates).clear();
        }

        runtime::rest(REFRESH_INTERVAL.saturating_sub(started_at.elapsed())).await;
    }
}

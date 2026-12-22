mod gtfs;
mod processor;
mod siri;

use std::time::Duration;

use anyhow::Result;
use gtfsrt_common::{
    feed::Kind,
    gtfs::{Resource, service_day},
    http,
    live::LiveFeeds,
    runtime, server,
};
use jiff::{Timestamp, tz::TimeZone};
use tokio::time::Instant;

use crate::gtfs::Gtfs;

const GTFS_URL: &str = "https://www.data.gouv.fr/api/1/datasets/r/f51fabfb-9d7a-44b7-bd03-d1032337fb80";
const TIMEZONE: &str = "Europe/Paris";
const REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const LINES_REFRESH_INTERVAL: Duration = Duration::from_secs(60 * 60);

const BANNER: &str = r" ,----.,--------.,------.,---.        ,------.,--------. ,------.                  ,--.                                        
'  .-./'--.  .--'|  .---'   .-',-----.|  .--. '--.  .--' |  .-.  \ ,--.,--.,--,--, |  |,-. ,---. ,--.--. ,---. ,--.,--. ,---.  
|  | .---.|  |   |  `--,`.  `-.'-----'|  '--'.'  |  |    |  |  \  :|  ||  ||      \|     /| .-. :|  .--'| .-. ||  ||  || .-. : 
'  '--'  ||  |   |  |`  .-'    |      |  |\  \   |  |    |  '--'  /'  ''  '|  ||  ||  \  \\   --.|  |   ' '-' |'  ''  '\   --. 
 `------' `--'   `--'   `-----'       `--' '--'  `--'    `-------'  `----' `--''--'`--'`--'`----'`--'    `-|  | `----'  `----' 
                                                                                                           `--'";

fn main() -> Result<()> {
    runtime::run(BANNER, run())
}

async fn run() -> Result<()> {
    let feeds = LiveFeeds::serve(server::Options { kinds: &[Kind::TripUpdates], ..server::LIVE }).await?;

    let timezone = TimeZone::get(TIMEZONE)?;
    let client = http::client()?;
    let gtfs = Resource::load(client.clone(), GTFS_URL, |mut archive| Gtfs::import(&mut archive)).await?;
    tokio::spawn(gtfs.clone().keep_fresh());

    let mut lines = Vec::new();
    let mut lines_updated_at = Instant::now();

    loop {
        let started_at = Instant::now();

        if lines.is_empty() || lines_updated_at.elapsed() >= LINES_REFRESH_INTERVAL {
            println!("➔ Updating monitored lines list from SIRI");
            lines_updated_at = started_at;
            match siri::SERVICE.fetch_monitored_lines(&client).await {
                Ok(monitored_lines) => {
                    lines = monitored_lines;
                    println!("✓ {} lines to be monitored have been registered", lines.len());
                }
                Err(error) => eprintln!("✘ Failed to update monitored lines: {error:#}"),
            }
        }

        if !lines.is_empty() {
            println!("➔ Fetching data from SIRI");
            match siri::SERVICE.fetch_estimated_timetable(&client, &lines).await {
                Ok(frames) => {
                    let date = service_day(&Timestamp::now().to_zoned_datetime(timezone.clone()));
                    let count = processor::update(&feeds, &frames, &gtfs.current(), date, &timezone);
                    println!("✓ Done processing {count} trip updates");
                }
                Err(error) => eprintln!("✘ Something wrong occurred while computing trip updates: {error:#}"),
            }
        }

        let waiting_time = REFRESH_INTERVAL.saturating_sub(started_at.elapsed());
        println!("➔ Waiting for {}ms", waiting_time.as_millis());
        runtime::rest(waiting_time).await;
    }
}

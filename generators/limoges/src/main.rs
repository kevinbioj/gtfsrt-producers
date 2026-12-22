mod feed;
mod siri;

use std::time::Duration;

use anyhow::Result;
use gtfsrt_common::{http, live::LiveFeeds, runtime, server};
use tokio::time::Instant;

/// The API accepts one request per minute.
const REQUEST_INTERVAL: Duration = Duration::from_secs(60);
const REFRESH_INTERVAL: Duration = Duration::from_secs(90);
const LINES_MAX_AGE: Duration = Duration::from_secs(60 * 60);

const BANNER: &str = r" ,----.,--------.,------.,---.        ,------.,--------. ,--.   ,--.                                      
'  .-./'--.  .--'|  .---'   .-',-----.|  .--. '--.  .--' |  |   `--',--,--,--. ,---. ,---.  ,---.  ,---.  
|  | .---.|  |   |  `--,`.  `-.'-----'|  '--'.'  |  |    |  |   ,--.|        || .-. | .-. || .-. :(  .-'  
'  '--'  ||  |   |  |`  .-'    |      |  |\  \   |  |    |  '--.|  ||  |  |  |' '-' ' '-' '\   --..-'  `) 
 `------' `--'   `--'   `-----'       `--' '--'  `--'    `-----'`--'`--`--`--' `---'.`-  /  `----'`----'  
                                                                                    `---'";

fn main() -> Result<()> {
    runtime::run(BANNER, run())
}

async fn run() -> Result<()> {
    // The API is not queried for vehicle positions: this feed is always empty
    let feeds = LiveFeeds::serve(server::LIVE).await?;

    let client = http::client()?;
    let mut lines = Vec::new();
    let mut lines_updated_at = Instant::now();

    loop {
        if lines.is_empty() || lines_updated_at.elapsed() >= LINES_MAX_AGE {
            println!("|> Updating monitored lines");

            match siri::SERVICE.fetch_monitored_lines(&client).await {
                Ok(monitored_lines) => {
                    lines = monitored_lines;
                    lines_updated_at = Instant::now();
                    println!("✓ {} lines to be monitored have been registered.", lines.len());
                }
                Err(error) => eprintln!("✘ Unable to update monitored lines: {error:#}"),
            }

            runtime::rest(REQUEST_INTERVAL).await;
            continue;
        }

        println!("|> Updating entities");

        let started_at = Instant::now();
        match siri::SERVICE.fetch_estimated_timetable(&client, &lines).await.map(|frames| feed::update(&feeds, frames))
        {
            Ok(count) => println!(
                "✓ Done updating {count} trip updates in {}ms, waiting for {}s.",
                started_at.elapsed().as_millis(),
                REFRESH_INTERVAL.as_secs()
            ),
            Err(error) => {
                eprintln!("✘ Unable to update entities, retrying in {}s: {error:#}", REFRESH_INTERVAL.as_secs())
            }
        }

        runtime::rest(REFRESH_INTERVAL).await;
    }
}

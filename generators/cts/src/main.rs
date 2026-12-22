mod feed;
mod siri;

use std::time::Duration;

use anyhow::{Context, Result};
use gtfsrt_common::{http, live::LiveFeeds, runtime, server};
use tokio::time::Instant;

const REFRESH_INTERVAL: Duration = Duration::from_secs(30);

const BANNER: &str = r" ,----.,--------.,------.,---.        ,------.,--------.  ,-----.,--------.,---.   
'  .-./'--.  .--'|  .---'   .-',-----.|  .--. '--.  .--' '  .--./'--.  .--'   .-'  
|  | .---.|  |   |  `--,`.  `-.'-----'|  '--'.'  |  |    |  |       |  |  `.  `-.  
'  '--'  ||  |   |  |`  .-'    |      |  |\  \   |  |    '  '--'\   |  |  .-'    | 
 `------' `--'   `--'   `-----'       `--' '--'  `--'     `-----'   `--'  `-----'";

fn main() -> Result<()> {
    runtime::run(BANNER, run())
}

async fn run() -> Result<()> {
    let token = runtime::env_var("API_TOKEN").context("Environment variable 'API_TOKEN' must be set")?;

    // The API is not queried for vehicle positions: this feed is always empty
    let feeds = LiveFeeds::serve(server::LIVE).await?;

    let client = http::client()?;
    loop {
        println!("|> Updating entities");

        let started_at = Instant::now();
        let result = siri::fetch_estimated_timetable(&client, &token).await.map(|frames| feed::update(&feeds, frames));
        let duration = started_at.elapsed();
        let waiting_time = REFRESH_INTERVAL.saturating_sub(duration);

        match result {
            Ok(count) => println!(
                "✓ Done updating {count} trip updates in {}ms, waiting for {}ms.",
                duration.as_millis(),
                waiting_time.as_millis()
            ),
            Err(error) => {
                eprintln!("✘ Unable to update entities, retrying in {}ms: {error:#}", waiting_time.as_millis())
            }
        }

        runtime::rest(waiting_time).await;
    }
}

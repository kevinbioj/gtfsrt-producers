mod feed;
mod source;

use std::time::Duration;

use anyhow::Result;
use gtfsrt_common::{
    http,
    live::LiveFeeds,
    runtime::{self, now},
    server,
};
use tokio::time::Instant;

const REFRESH_INTERVAL: Duration = Duration::from_secs(10);

const BANNER: &str = r" ,----.,--------.,------.,---.        ,------.,--------.  ,-----.,--.                      ,--.                        
'  .-./'--.  .--'|  .---'   .-',-----.|  .--. '--.  .--' '  .--./|  ,---.  ,--,--.,--.--.,-'  '-.,--.--. ,---.  ,---.  
|  | .---.|  |   |  `--,`.  `-.'-----'|  '--'.'  |  |    |  |    |  .-.  |' ,-.  ||  .--''-.  .-'|  .--'| .-. :(  .-'  
'  '--'  ||  |   |  |`  .-'    |      |  |\  \   |  |    '  '--'\|  | |  |\ '-'  ||  |     |  |  |  |   \   --..-'  `) 
 `------' `--'   `--'   `-----'       `--' '--'  `--'     `-----'`--' `--' `--`--'`--'     `--'  `--'    `----'`----'";

fn main() -> Result<()> {
    runtime::run(BANNER, run())
}

async fn run() -> Result<()> {
    let feeds = LiveFeeds::serve(server::LIVE).await?;

    let client = http::client()?;
    loop {
        let started_at = Instant::now();

        // A failing feed does not prevent the other one from being updated
        let (trip_updates, vehicle_positions) = tokio::join!(
            source::fetch(&client, source::TRIP_UPDATES_URL),
            source::fetch(&client, source::VEHICLE_POSITIONS_URL),
        );

        match trip_updates {
            Ok(message) => println!("✓ Updated {} trip updates.", feed::update_trip_updates(&feeds, message, now())),
            Err(error) => eprintln!("✘ Failed to update trip updates: {error:#}"),
        }
        match vehicle_positions {
            Ok(message) => {
                println!("✓ Updated {} vehicle positions.", feed::update_vehicle_positions(&feeds, message, now()))
            }
            Err(error) => eprintln!("✘ Failed to update vehicle positions: {error:#}"),
        }
        feeds.sweep(now());

        runtime::rest(REFRESH_INTERVAL.saturating_sub(started_at.elapsed())).await;
    }
}

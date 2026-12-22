mod config;
mod gtfs;
mod hawk;
mod processor;

use std::{env, process};

use anyhow::Result;
use gtfsrt_common::{gtfs::Resource, http, live::LiveFeeds, runtime, server};
use tokio::time::Instant;

use crate::{config::Config, gtfs::Gtfs};

const BANNER: &str = r"  ___      _    _ _      _  _             _     ___
 | _ \_  _| |__| (_)__  | || |__ ___ __ _| |__ | _ \_ _ ___  __ ___ ______ ___ _ _
 |  _/ || | '_ \ | / _| | __ / _` \ V  V / / / |  _/ '_/ _ \/ _/ -_|_-<_-</ _ \ '_|
 |_|  \_,_|_.__/_|_\__| |_||_\__,_|\_/\_/|_\_\ |_| |_| \___/\__\___/__/__/\___/_|
";

fn main() -> Result<()> {
    let mut arguments = env::args().skip(1);
    let (Some(network), None) = (arguments.next(), arguments.next()) else {
        eprintln!("Usage: gtfsrt-hawk <configuration>");
        eprintln!("Available configurations: {}", config::available_networks().join(", "));
        process::exit(1);
    };

    runtime::run(BANNER, run(&network))
}

async fn run(network: &str) -> Result<()> {
    let config = Config::load(network)?;
    println!("► Loaded configuration '{network}' for Hawk '{}'.\n", config.hawk_id);

    let feeds = LiveFeeds::serve(server::LIVE).await?;

    let client = http::client()?;
    let gtfs = Resource::load(client.clone(), &config.gtfs_url, |mut archive| Gtfs::import(&mut archive)).await?;
    tokio::spawn(gtfs.clone().keep_fresh());

    loop {
        let started_at = Instant::now();
        let result = processor::process_batch(&client, &config, &gtfs, &feeds).await;
        let waiting_time = config.refresh_interval().saturating_sub(started_at.elapsed());

        match result {
            Ok(()) => println!("✓ Done processing vehicle batch, waiting for {}ms", waiting_time.as_millis()),
            Err(error) => {
                eprintln!("✘ Failed to compute vehicle batch, retrying in {}ms: {error:#}", waiting_time.as_millis())
            }
        }

        runtime::rest(waiting_time).await;
    }
}

mod alerts;
mod config;
mod gtfs;
mod sanitize_html;
mod upstream;

use std::sync::Arc;

use anyhow::Result;
use gtfsrt_common::{
    feed::{Kind, Published},
    gtfs::Resource,
    http, runtime,
    server::{self, Dating, Options, PROTOBUF},
};

use crate::{config::Config, gtfs::Gtfs};

const SERVER: Options = Options {
    kinds: &[Kind::TripUpdates, Kind::VehiclePositions, Kind::ServiceAlerts],
    protobuf_type: PROTOBUF,
    dating: Dating::Content,
};

const BANNER: &str = r" ,----.,--------.,------.,---.        ,------.,--------. ,--.   ,--.  ,---.
'  .-./'--.  .--'|  .---'   .-',-----.|  .--. '--.  .--' |  |   `--' /  O  \
|  | .---.|  |   |  `--,`.  `-.'-----'|  '--'.'  |  |    |  |   ,--.|  .-.  |
'  '--'  ||  |   |  |`  .-'    |      |  |\  \   |  |    |  '--.|  ||  | |  |
 `------' `--'   `--'   `-----'       `--' '--'  `--'    `-----'`--'`--' `--'";

fn main() -> Result<()> {
    // Un `.env` n'existe qu'en développement ; l'environnement réel reste prioritaire.
    dotenvy::dotenv().ok();
    runtime::run(BANNER, run())
}

async fn run() -> Result<()> {
    let config = Config::from_env()?;
    let client = http::client()?;
    let feeds = Arc::new(Published::default());

    let gtfs = Resource::load(client.clone(), &config.gtfs_resource_url, |mut archive| Gtfs::import(&mut archive));
    let gtfs = gtfs.await?;
    tokio::spawn(gtfs.clone().keep_fresh());
    runtime::serve(server::router(feeds.clone(), SERVER)).await?;

    tokio::join!(upstream::poll(&client, &config, &gtfs, &feeds), alerts::poll(&client, &config, &feeds));
    Ok(())
}

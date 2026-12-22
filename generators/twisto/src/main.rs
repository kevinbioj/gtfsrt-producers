mod calls;
mod config;
mod entities;
mod gtfs;
mod matching;
mod modifications;
mod processor;
mod propagation;
mod resource;
mod service_days;
mod siri;
mod store;

use std::sync::Arc;

use anyhow::Result;
use axum::{
    Router,
    extract::State,
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use gtfsrt_common::{
    feed::Published,
    http,
    rate_limit::limited,
    runtime::{self, now, rest, serve},
    server::{Dating, LIVE, OCTET_STREAM, Options, http_date, routes},
};
use tokio::time::Instant;

use crate::{
    config::{Config, POLL_INTERVAL, STATIC_GTFS_URL},
    processor::Processor,
    resource::GtfsResource,
    siri::Siri,
    store::Retention,
};

const BANNER: &str = r" ,----.,--------.,------.,---.        ,------.,--------. ,--------.           ,--.         ,--.
'  .-./'--.  .--'|  .---'   .-',-----.|  .--. '--.  .--' '--.  .--',--.  ,--. `--' ,---. ,-'  '-. ,---.
|  | .---.|  |   |  `--,`.  `-.'-----'|  '--'.'  |  |       |  |   |  |.'.|  |,--.(  .-' '-.  .-'| .-. |
'  '--'  ||  |   |  |`  .-'    |      |  |\  \   |  |       |  |   |   ,'.   ||  |.-'  `)  |  |  ' '-' '
 `------' `--'   `--'   `-----'       `--' '--'  `--'       `--'   '--'   '--'`--'`----'   `--'   `---'";

/// Un `304` répond à qui a déjà vu un feed : ses consommateurs interrogent souvent plus vite que le producteur ne relève.
const FEEDS: Options = Options { protobuf_type: OCTET_STREAM, dating: Dating::Conditional, ..LIVE };

fn main() -> Result<()> {
    runtime::run(BANNER, produce())
}

async fn produce() -> Result<()> {
    // Un `.env` n'existe qu'en développement ; l'environnement réel reste prioritaire.
    dotenvy::dotenv().ok();
    let config = Config::from_env();

    let retention = match &config.siri_fixture_path {
        Some(path) => {
            println!("⚠ Fixture mode: replaying {} instead of querying the SIRI service.", path.display());
            Retention::Unlimited
        }
        None => Retention::Limited,
    };

    let client = http::client()?;
    let resource = Arc::new(GtfsResource::load(client.clone()).await);
    let mut processor = Processor::new(retention, now());
    let feeds = Arc::new(Published::default());
    feeds.set_all(processor.store.sections());

    let static_gtfs = Router::new().route("/static-gtfs", get(static_gtfs)).with_state(resource.clone());
    serve(limited(routes(feeds.clone(), FEEDS).merge(static_gtfs))).await?;

    let refreshed = resource.clone();
    tokio::spawn(async move { refreshed.keep_fresh().await });

    let mut siri = Siri::new(client, config);
    loop {
        let started_at = Instant::now();
        match siri.fetch_vehicle_monitoring().await {
            Ok(journeys) => {
                processor.process(&resource.gtfs(), &journeys, now());
                feeds.set_all(processor.store.sections());
            }
            // Le store n'est pas vidé : ses entités gardent leur dernier relevé, et le prochain relevé réussi écartera
            // celles qui auront vieilli.
            Err(error) => eprintln!("✘ Poll error: {error:#}"),
        }
        rest(POLL_INTERVAL.saturating_sub(started_at.elapsed())).await;
    }
}

/// L'archive GTFS statique du réseau. Le portail la sert sans ETag ni `Last-Modified` : cette route dit au consommateur
/// quand elle est parue, et renvoie le téléchargement lui-même vers le portail.
async fn static_gtfs(State(resource): State<Arc<GtfsResource>>, method: Method) -> Response {
    let last_modified = [(header::LAST_MODIFIED, http_date(resource.last_modified().as_second()))];

    // C'est la date que le client vient chercher par un HEAD, pas la ressource : ni corps ni redirection.
    if method == Method::HEAD {
        return (last_modified, [(header::CONTENT_TYPE, "application/zip")]).into_response();
    }
    (StatusCode::FOUND, last_modified, [(header::LOCATION, STATIC_GTFS_URL)]).into_response()
}

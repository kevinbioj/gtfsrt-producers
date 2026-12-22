//! Le producteur GTFS-RT de TCAR.
use anyhow::{Context, Result};
use gtfsrt_common::runtime::{self, listen};
use gtfsrt_disruptions::config::{ROAD_GRAPH_PATH, admin_credentials};
use gtfsrt_disruptions::detours::admin::admin_routes;
use gtfsrt_disruptions::routing::road_graph::RoadGraphHandle;
use gtfsrt_tcar::admin;
use gtfsrt_tcar::app::App;
use gtfsrt_tcar::config::load_env_file;
use gtfsrt_tcar::producer::Producer;
use gtfsrt_tcar::{polling, server};

const BANNER: &str = r" ,----.,--------.,------.,---.        ,------.,--------. ,--------.,-----.  ,---.  ,------.
'  .-./'--.  .--'|  .---'   .-',-----.|  .--. '--.  .--' '--.  .--'  .--./ /  O  \ |  .--. '
|  | .---.|  |   |  `--,`.  `-.'-----'|  '--'.'  |  |       |  |  |  |    |  .-.  ||  '--'.'
'  '--'  ||  |   |  |`  .-'    |      |  |\  \   |  |       |  |  '  '--'\|  | |  ||  |\  \
 `------' `--'   `--'   `-----'       `--' '--'  `--'       `--'   `-----'`--' `--'`--' '--'";

fn main() -> Result<()> {
    // SAFETY: aucun autre fil d'exécution ne tourne encore.
    unsafe { load_env_file(".env") };
    runtime::run(BANNER, run())
}

async fn run() -> Result<()> {
    let (sources, watch) = polling::load_sources().await;
    let app = App::new(Producer::new(sources)?, RoadGraphHandle::find(ROAD_GRAPH_PATH));

    let mut router = server::public_routes(app.clone());
    // Protégée par son propre mot de passe, l'administration échappe au limiteur des endpoints publics.
    if let Some((username, password)) = admin_credentials() {
        router = router.merge(admin_routes(app.clone(), username, password, admin::sections()));
        println!("➔ Detour administration mounted on /admin.");
    } else {
        eprintln!("✘ ADMIN_USERNAME/ADMIN_PASSWORD missing — detour administration not mounted.");
    }
    let listener = listen().await?;

    let mut tasks = polling::start(&app, watch);
    tokio::select! {
        served = async { axum::serve(listener, router).await } => served.context("le serveur s'est arrêté"),
        // Un relevé ne s'arrête que sur une erreur imprévue : mieux vaut redémarrer que publier un feed figé.
        ended = tasks.join_next() => Err(anyhow::anyhow!("un relevé s'est arrêté : {ended:?}")),
    }
}

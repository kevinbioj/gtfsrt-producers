//! Les relevés : ce qui va chercher les sources, et à quel rythme.
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures_util::future::join_all;
use gtfsrt_common::runtime::{compute, release_memory};
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::{Instant, Interval, MissedTickBehavior, interval, interval_at, sleep};

use crate::ai::analyze_alert::request_analyses;
use crate::app::App;
use crate::config::{
    ALERTS_POLL_INTERVAL, FEED_FETCH_TIMEOUT, GTFS_CHECK_INTERVAL, LEGACY_GTFS_URL, LEGACY_TRIP_UPDATES_URL,
    LINE_CARTRIDGES_INTERVAL, LINE_CARTRIDGES_URL, RELAYED_NETWORKS, SERVICE_ALERTS_URL, STATIC_GTFS_URL,
    TRIP_UPDATES_INTERVAL, TRIP_UPDATES_URL, VEHICLE_MONITORING_INTERVAL, VEHICLE_MONITORING_URL,
    VEHICLE_POSITIONS_INTERVAL, VEHICLE_POSITIONS_URL, VEHICLES_INTERVAL, VEHICLES_URL, VERIFICATION_FEED_INTERVAL,
    VERIFICATION_FEED_URL,
};
use crate::detours::line_cartridges::load_line_cartridges;
use crate::gtfs_rt::gtfs_files::GtfsArchive;
use crate::gtfs_rt::legacy_gtfs::{LegacyTrips, read_legacy_gtfs};
use crate::gtfs_rt::proto::{FeedMessage, Message, TripDescriptor};
use crate::gtfs_rt::relayed_networks::{RelayContext, fetch_trip_updates, fetch_vehicle_positions};
use crate::gtfs_rt::service_alerts::{self, read_alerts};
use crate::gtfs_rt::static_gtfs::{StaticGtfs, StopContext, canonical_stop_id, read_gtfs, start_time_of};
use crate::gtfs_rt::vehicle_fleet::load_vehicle_fleet;
use crate::gtfs_rt::vehicle_monitoring::VehicleMonitoring;
use crate::gtfs_rt::vehicle_occupancy::load_occupancies;
use crate::gtfs_rt::verification_feed::load_verified_vehicles;
use crate::http::{fetch_archive, fetch_bytes, fetch_signature};
use crate::producer::Sources;
use crate::utils::time::now_seconds;

/// Le rythme des jauges de remplissage.
const OCCUPANCIES_INTERVAL: Duration = Duration::from_secs(30);
/// L'avance sur les positions des sources qu'elles croisent.
const LEAD_OVER_POSITIONS: Duration = Duration::from_secs(1);
/// Le délai avant de retenter une dépublication programmée qui a échoué.
const UNPUBLICATION_RETRY: Duration = Duration::from_secs(60);
/// La plus longue attente d'une dépublication programmée : l'horloge peut être remise à l'heure entre-temps.
const UNPUBLICATION_CHECK: Duration = Duration::from_secs(3_600);

/// Ce qu'il faut retenir du démarrage pour la suite des relevés.
pub struct Watch {
    /// Signature de la version chargée (ETag/Last-Modified) : sert à détecter un changement sans
    /// retélécharger l'archive à chaque vérification.
    gtfs_signature: Option<String>,
    legacy_signature: Option<String>,
    monitoring: VehicleMonitoring,
}

/// Charge ce sans quoi rien ne se publie. Une source en panne n'empêche pas de démarrer : la suite des
/// relevés la rattrapera.
pub async fn load_sources() -> (Sources, Watch) {
    let mut monitoring = VehicleMonitoring::default();
    let (fleet, verified_vehicles, journeys, gtfs, legacy) = tokio::join!(
        load_vehicle_fleet(VEHICLES_URL),
        load_verified_vehicles(VERIFICATION_FEED_URL),
        monitoring.load(VEHICLE_MONITORING_URL),
        load_gtfs(),
        load_legacy_gtfs(),
    );
    let (gtfs, gtfs_signature) = gtfs.unwrap_or_default();
    let (legacy_trips, legacy_signature) = legacy.unwrap_or_default();
    let sources = Sources {
        gtfs,
        legacy_trips,
        fleet: fleet.unwrap_or_default(),
        verified_vehicles: verified_vehicles.unwrap_or_default(),
        journeys,
    };
    (sources, Watch { gtfs_signature, legacy_signature, monitoring })
}

/// Lance tous les relevés. Aucun ne s'arrête jamais de lui-même.
pub fn start(app: &Arc<App>, watch: Watch) -> JoinSet<()> {
    let Watch { gtfs_signature, legacy_signature, monitoring } = watch;
    let mut tasks = JoinSet::new();
    let analysis_wanted = Arc::new(Notify::new());

    tasks.spawn(poll_feeds(app.clone()));
    tasks.spawn(poll_alerts(app.clone(), analysis_wanted.clone()));
    tasks.spawn(analyze_alerts(app.clone(), analysis_wanted));
    tasks.spawn(unpublish_alerts(app.clone()));
    tasks.spawn(watch_gtfs(app.clone(), gtfs_signature));
    tasks.spawn(watch_legacy_gtfs(app.clone(), legacy_signature));
    tasks.spawn(poll_relayed_positions(app.clone()));
    tasks.spawn(poll_relayed_trip_updates(app.clone()));
    tasks.spawn(poll_verification_feed(app.clone()));
    tasks.spawn(poll_monitoring(app.clone(), monitoring));
    tasks.spawn(poll_fleet(app.clone()));
    tasks.spawn(poll_occupancies(app.clone()));
    tasks.spawn(poll_line_cartridges(app.clone()));
    tasks
}

/// Une ronde dont un retard ne se rattrape pas : le relevé manqué n'apprendrait rien de plus.
fn steady(mut ticks: Interval) -> Interval {
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticks
}

fn every(period: Duration) -> Interval {
    steady(interval(period))
}

/// La ronde d'une source déjà relevée au démarrage.
fn later(period: Duration) -> Interval {
    steady(interval_at(Instant::now() + period, period))
}

/// La ronde d'une source que les positions croisent : relevée au même instant qu'elles, elle arriverait
/// une fois sur deux après leur tour, qui se ferait alors sur le relevé précédent.
fn ahead(period: Duration) -> Interval {
    steady(interval_at(Instant::now() + period - LEAD_OVER_POSITIONS, period))
}

// --- Positions et trip updates

/// Les premiers relevés s'enchaînent — les trip updates lisent les véhicules que les positions ont placés —,
/// puis chacun suit son rythme.
async fn poll_feeds(app: Arc<App>) {
    let positions = later(VEHICLE_POSITIONS_INTERVAL);
    let trip_updates = later(TRIP_UPDATES_INTERVAL);
    poll_positions(&app).await;
    poll_trip_updates(&app).await;
    tokio::join!(positions_round(&app, positions), trip_updates_round(&app, trip_updates));
}

async fn positions_round(app: &App, mut ticks: Interval) {
    loop {
        ticks.tick().await;
        poll_positions(app).await;
    }
}

async fn trip_updates_round(app: &App, mut ticks: Interval) {
    let wanted = app.producer().trip_updates_wanted.clone();
    loop {
        tokio::select! {
            _ = ticks.tick() => {}
            () = wanted.notified() => {}
        }
        poll_trip_updates(app).await;
    }
}

async fn poll_positions(app: &App) {
    let feed = fetch_feed(VEHICLE_POSITIONS_URL, "Vehicle positions").await;
    app.producer().receive_positions(feed);
}

async fn poll_trip_updates(app: &App) {
    let (feed, legacy_feed) = tokio::join!(
        fetch_feed(TRIP_UPDATES_URL, "Trip updates"),
        fetch_feed(LEGACY_TRIP_UPDATES_URL, "Legacy trip updates"),
    );
    app.producer().receive_trip_updates(feed, legacy_feed);
    // Le relevé le plus lourd : ce qu'il a occupé ne resservira pas avant le suivant.
    release_memory();
}

/// Le GTFS-RT publié à cette adresse, ou `None` s'il n'a pas pu être relevé — y compris dans les
/// `FEED_FETCH_TIMEOUT` : la borne couvre la réponse entière, corps compris.
async fn fetch_feed(url: &str, label: &str) -> Option<FeedMessage> {
    let feed = fetch_bytes(url, FEED_FETCH_TIMEOUT).await.and_then(|bytes| FeedMessage::decode(&bytes));
    feed.inspect_err(|cause| eprintln!("✘ {label} fetch failed: {cause:#}")).ok()
}

// --- Infos trafic

/// Relève les infos trafic, et les republie sans attendre leur analyse.
async fn poll_alerts(app: Arc<App>, analysis_wanted: Arc<Notify>) {
    let mut ticks = every(ALERTS_POLL_INTERVAL);
    loop {
        ticks.tick().await;
        println!("➔ Fetching service alerts.");
        let (gtfs, previous) = {
            let producer = app.producer();
            (producer.gtfs.clone(), producer.alerts.header_timestamp())
        };
        if gtfs.stop_name_index.is_empty() {
            eprintln!("✘ Static GTFS unavailable — skipping service alerts.");
            continue;
        }

        let feed = fetch_bytes(SERVICE_ALERTS_URL, service_alerts::FETCH_TIMEOUT).await;
        match feed.and_then(|feed| read_alerts(&feed, &gtfs, previous)) {
            Ok(snapshot) => {
                app.producer().receive_alerts(snapshot);
                analysis_wanted.notify_one();
            }
            Err(cause) => eprintln!("✘ Failed to load service alerts! {cause:#}"),
        }
    }
}

/// Analyse chaque relevé d'infos trafic. Un appel à l'IA peut durer plus que la ronde : un relevé publié
/// entre-temps est alors analysé à son tour, et l'analyse de l'ancien ne vaut plus que pour le cache.
async fn analyze_alerts(app: Arc<App>, analysis_wanted: Arc<Notify>) {
    loop {
        analysis_wanted.notified().await;
        let (revision, missing) = {
            let producer = app.producer();
            let (revision, inputs) = producer.alerts.inputs();
            (revision, producer.analysis_cache.missing(&inputs))
        };
        let analyses = if missing.is_empty() { Default::default() } else { request_analyses(&missing).await };

        let mut producer = app.producer();
        producer.analysis_cache.store(&missing, analyses);
        producer.alerts_analyzed(revision);
    }
}

/// Arme la dépublication programmée la plus proche des infos trafic créées à la main : à l'échéance, elle
/// sort du flux et repasse en brouillon (cf. `unpublish_due`), et ce qu'elle activait cesse. Une minuterie
/// à la seconde plutôt qu'une ronde : un client qui interroge avec If-Modified-Since doit voir le flux
/// changer dès l'échéance. Une échéance lointaine se réarme en route (cf. `UNPUBLICATION_CHECK`).
async fn unpublish_alerts(app: Arc<App>) {
    let changed = app.producer().unpublication_changed.clone();
    loop {
        let next = app.producer().next_unpublication();
        let delay = next.map_or(UNPUBLICATION_CHECK, until).min(UNPUBLICATION_CHECK);
        tokio::select! {
            () = sleep(delay) => {}
            () = changed.notified() => continue,
        }
        let unpublished = app.producer().unpublish_due();
        if let Err(cause) = unpublished {
            // L'échéance reste due : se réarmer tout de suite tournerait en boucle.
            eprintln!("✘ Scheduled unpublication failed, retrying in a minute: {cause:#}");
            sleep(UNPUBLICATION_RETRY).await;
        }
    }
}

/// Le temps qui reste jusqu'à un instant, en secondes epoch.
fn until(seconds: i64) -> Duration {
    let elapsed = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    Duration::from_secs(seconds.max(0).unsigned_abs()).saturating_sub(elapsed)
}

// --- GTFS

async fn load_gtfs() -> Option<(StaticGtfs, Option<String>)> {
    println!("➔ Fetching static GTFS.");
    let loaded = load_archive(STATIC_GTFS_URL, read_gtfs).await;
    loaded.inspect_err(|cause| eprintln!("✘ Failed to load static GTFS! {cause:#}")).ok()
}

async fn load_legacy_gtfs() -> Option<(LegacyTrips, Option<String>)> {
    println!("➔ Fetching legacy GTFS.");
    let loaded = load_archive(LEGACY_GTFS_URL, read_legacy_gtfs).await;
    loaded.inspect_err(|cause| eprintln!("✘ Failed to load legacy GTFS! {cause:#}")).ok()
}

/// Télécharge une archive et la lit hors des tâches du serveur : cela prend plusieurs secondes de calcul.
async fn load_archive<T: Send + 'static>(url: &str, read: fn(GtfsArchive) -> Result<T>) -> Result<(T, Option<String>)> {
    /// Une archive à la fois : leurs lectures ne cumulent pas ce qu'elles occupent.
    static READING: Mutex<()> = Mutex::const_new(());

    let (archive, signature) = fetch_archive(url).await?;
    let _reading = READING.lock().await;
    Ok((compute(move || read(GtfsArchive::new(archive)?)).await?, signature))
}

/// Vérification légère par HEAD : on ne retélécharge que si la version publiée a changé.
async fn new_version(url: &str, signature: &Option<String>) -> bool {
    let remote = fetch_signature(url).await;
    remote.is_some() && remote != *signature
}

async fn watch_gtfs(app: Arc<App>, mut signature: Option<String>) {
    let mut ticks = later(GTFS_CHECK_INTERVAL);
    loop {
        ticks.tick().await;
        if !new_version(STATIC_GTFS_URL, &signature).await {
            continue;
        }
        // Chargement échoué : on garde l'ancien.
        let Some((gtfs, loaded)) = load_gtfs().await else { continue };
        app.producer().replace_gtfs(gtfs);
        signature = loaded;
    }
}

async fn watch_legacy_gtfs(app: Arc<App>, mut signature: Option<String>) {
    let mut ticks = later(GTFS_CHECK_INTERVAL);
    loop {
        ticks.tick().await;
        if !new_version(LEGACY_GTFS_URL, &signature).await {
            continue;
        }
        let Some((trips, loaded)) = load_legacy_gtfs().await else { continue };
        app.producer().replace_legacy_trips(trips);
        signature = loaded;
    }
}

// --- Réseaux relayés

/// Ce que le relais lit dans le GTFS publié. La ligne et le sens d'une course s'y lisent d'abord : la source
/// ne donne pas toujours le sens, dont dépend le quai d'un arrêt éclaté.
struct PublishedGtfs(Arc<StaticGtfs>);

impl RelayContext for PublishedGtfs {
    fn canonical_stop_id(&self, stop_id: &str, trip: Option<&TripDescriptor>, stop_sequence: Option<i64>) -> String {
        let trip_id = trip.and_then(|trip| trip.trip_id.as_deref());
        let meta = trip_id.and_then(|trip_id| self.0.trips.get(trip_id));
        let context = StopContext {
            route_id: meta.map(|meta| &*meta.route_id).or_else(|| trip?.route_id.as_deref()),
            direction_id: meta.map(|meta| meta.direction_id).or_else(|| trip?.direction_id),
            trip_id,
            stop_sequence,
        };
        canonical_stop_id(&self.0, stop_id, context)
    }

    fn start_time_of(&self, trip_id: &str) -> Option<String> {
        start_time_of(&self.0, trip_id)
    }

    fn block_of(&self, trip_id: &str) -> Option<String> {
        let block_id = &self.0.trips.get(trip_id)?.block_id;
        (!block_id.is_empty()).then(|| block_id.to_string())
    }
}

async fn poll_relayed_positions(app: Arc<App>) {
    let mut ticks = every(VEHICLE_POSITIONS_INTERVAL);
    loop {
        ticks.tick().await;
        join_all(RELAYED_NETWORKS.iter().map(async |network| {
            let feed = fetch_vehicle_positions(network).await;
            let mut producer = app.producer();
            let context = PublishedGtfs(producer.gtfs.clone());
            producer.relayed_networks.receive_vehicle_positions(network, feed, &context, now_seconds());
        }))
        .await;
    }
}

async fn poll_relayed_trip_updates(app: Arc<App>) {
    let mut ticks = every(TRIP_UPDATES_INTERVAL);
    loop {
        ticks.tick().await;
        join_all(RELAYED_NETWORKS.iter().map(async |network| {
            if let Some(feed) = fetch_trip_updates(network).await {
                app.producer().relayed_networks.receive_trip_updates(network, feed);
            }
        }))
        .await;
    }
}

// --- Le reste. Un échec ponctuel laisse l'instantané précédent en place.

async fn poll_verification_feed(app: Arc<App>) {
    let mut ticks = ahead(VERIFICATION_FEED_INTERVAL);
    loop {
        ticks.tick().await;
        if let Some(verified_vehicles) = load_verified_vehicles(VERIFICATION_FEED_URL).await {
            app.producer().verified_vehicles = verified_vehicles;
        }
    }
}

async fn poll_monitoring(app: Arc<App>, mut monitoring: VehicleMonitoring) {
    let mut ticks = ahead(VEHICLE_MONITORING_INTERVAL);
    loop {
        ticks.tick().await;
        if let Some(journeys) = monitoring.load(VEHICLE_MONITORING_URL).await {
            app.producer().journeys = Some(journeys);
        }
    }
}

async fn poll_fleet(app: Arc<App>) {
    let mut ticks = later(VEHICLES_INTERVAL);
    loop {
        ticks.tick().await;
        if let Some(fleet) = load_vehicle_fleet(VEHICLES_URL).await {
            app.producer().fleet = fleet;
        }
    }
}

async fn poll_occupancies(app: Arc<App>) {
    let mut ticks = every(OCCUPANCIES_INTERVAL);
    loop {
        ticks.tick().await;
        let statuses = load_occupancies().await;
        let now = now_seconds();
        let mut producer = app.producer();
        producer.occupancies.record(statuses, now);
        producer.occupancies.prune(now);
    }
}

/// Rien qu'une affaire d'affichage : on ne les attend pas pour démarrer.
async fn poll_line_cartridges(app: Arc<App>) {
    let mut ticks = every(LINE_CARTRIDGES_INTERVAL);
    loop {
        ticks.tick().await;
        if let Some(cartridges) = load_line_cartridges(LINE_CARTRIDGES_URL).await {
            app.producer().cartridges = cartridges;
        }
    }
}

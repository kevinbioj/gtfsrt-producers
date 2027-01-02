//! Les relevés : ce qui va chercher les sources, et à quel rythme.
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures_util::future::join_all;
use gtfsrt_common::gtfs_rt::{FeedEntity, FeedMessage, TripDescriptor};
use gtfsrt_common::runtime::{compute, release_memory};
use gtfsrt_disruptions::Host;
use gtfsrt_disruptions::gtfs_rt::gtfs_files::GtfsArchive;
use gtfsrt_disruptions::gtfs_rt::service_alerts::{self, SourceAlert, read_alerts};
use gtfsrt_disruptions::gtfs_rt::static_gtfs::{StaticGtfs, StopContext, canonical_stop_id, read_gtfs, start_time_of};
use gtfsrt_disruptions::network::Networks;
use gtfsrt_disruptions::tasks::{analyze_alerts, poll_line_cartridges, unpublish_alerts};
use gtfsrt_disruptions::utils::time::now_seconds;
use prost::Message;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::{Instant, Interval, MissedTickBehavior, interval, interval_at};

use crate::app::App;
use crate::config::{
    ALERTS_POLL_INTERVAL, FEED_FETCH_TIMEOUT, GTFS_CHECK_INTERVAL, LEGACY_GTFS_URL, LEGACY_TRIP_UPDATES_URL,
    LINE_CARTRIDGES_URL, RELAYED_NETWORKS, SERVICE_ALERTS_URL, STATIC_GTFS_URL, TRIP_UPDATES_INTERVAL,
    TRIP_UPDATES_URL, VEHICLE_MONITORING_INTERVAL, VEHICLE_MONITORING_URL, VEHICLE_POSITIONS_INTERVAL,
    VEHICLE_POSITIONS_URL, VEHICLES_INTERVAL, VEHICLES_URL, VERIFICATION_FEED_INTERVAL, VERIFICATION_FEED_URL,
};
use crate::equipments::unlisted_equipment_titles;
use crate::gtfs_rt::legacy_gtfs::{LegacyTrips, read_legacy_gtfs};
use crate::gtfs_rt::relayed_networks::{RelayContext, fetch_trip_updates, fetch_vehicle_positions};
use crate::gtfs_rt::vehicle_fleet::load_vehicle_fleet;
use crate::gtfs_rt::vehicle_monitoring::VehicleMonitoring;
use crate::gtfs_rt::vehicle_occupancy::load_occupancies;
use crate::gtfs_rt::verification_feed::load_verified_vehicles;
use crate::http::{CLIENT, fetch_archive, fetch_bytes, fetch_signature};
use crate::producer::Sources;

/// Le rythme des jauges de remplissage.
const OCCUPANCIES_INTERVAL: Duration = Duration::from_secs(30);
/// L'avance sur les positions des sources qu'elles croisent.
const LEAD_OVER_POSITIONS: Duration = Duration::from_secs(1);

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
    tasks.spawn(poll_line_cartridges(app.clone(), CLIENT.clone(), LINE_CARTRIDGES_URL));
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
    let feed = fetch_bytes(url, FEED_FETCH_TIMEOUT).await.and_then(|bytes| Ok(FeedMessage::decode(&*bytes)?));
    feed.inspect_err(|cause| eprintln!("✘ {label} fetch failed: {cause:#}")).ok()
}

// --- Infos trafic

/// Relève les infos trafic, et les republie sans attendre leur analyse.
async fn poll_alerts(app: Arc<App>, analysis_wanted: Arc<Notify>) {
    let mut unlisted_titles = HashSet::new();
    let mut ticks = every(ALERTS_POLL_INTERVAL);
    loop {
        ticks.tick().await;
        println!("➔ Fetching service alerts.");
        let (gtfs, previous) = {
            let producer = app.producer();
            (producer.disruptions.gtfs.clone(), producer.disruptions.alerts.header_timestamp())
        };
        if gtfs.stop_name_index.is_empty() {
            eprintln!("✘ Static GTFS unavailable — skipping service alerts.");
            continue;
        }

        let feed = fetch_bytes(SERVICE_ALERTS_URL, service_alerts::FETCH_TIMEOUT).await;
        match feed.and_then(|feed| Ok(FeedMessage::decode(&*feed)?)) {
            Ok(feed) => {
                let timestamp =
                    feed.header.as_ref().and_then(|header| header.timestamp).map(|timestamp| timestamp as i64);
                if let Some(timestamp) = timestamp.filter(|_| timestamp == previous) {
                    println!("✓ Service alerts unchanged (feed {timestamp}) — re-evaluating periods.");
                }
                let alerts = feed.entity.into_iter().filter_map(source_alert);
                let titles = {
                    let mut producer = app.producer();
                    producer.receive_alerts(read_alerts(alerts, &gtfs, timestamp));
                    unlisted_equipment_titles(&producer.disruptions.alerts)
                };
                for title in titles {
                    if !unlisted_titles.contains(&title) {
                        eprintln!("✘ Equipment alert without a known code: {title}");
                        unlisted_titles.insert(title);
                    }
                }
                analysis_wanted.notify_one();
            }
            Err(cause) => eprintln!("✘ Failed to load service alerts! {cause:#}"),
        }
    }
}

/// Une info trafic du flux amont.
fn source_alert(entity: FeedEntity) -> Option<SourceAlert> {
    // Le flux préfixe depuis peu ses identifiants d'un « alert: » (« alert:315 ») : on l'ôte dès la
    // lecture, pour que l'alerte garde l'identifiant que citent déjà la base, le cache d'analyse et
    // les quais desservis (cf. `SERVED_STOPS`).
    let id = entity.id.unwrap_or_default();
    let id = id.strip_prefix("alert:").unwrap_or(&id).to_owned();
    // La période active du flux amont est sa fenêtre de publication — des mois, souvent jusqu'à la
    // fin de l'année —, et non celle de la perturbation : c'est la période de communication reçue.
    // Celle qui se republie, et la période d'impact, se déduisent de l'analyse (cf.
    // `published_periods`).
    let mut alert = *entity.alert?;
    alert.communication_period = alert.active_period.clone();
    Some(SourceAlert { id, alert, periods: Vec::new() })
}

// --- GTFS

async fn load_gtfs() -> Option<(StaticGtfs, Option<String>)> {
    println!("➔ Fetching static GTFS.");
    let loaded = load_archive(STATIC_GTFS_URL, |archive| read_gtfs(archive, Networks::Prefixed)).await;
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
            direction_id: meta.map(|meta| meta.direction_id).or_else(|| trip?.direction_id.map(i64::from)),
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
            let context = PublishedGtfs(producer.disruptions.gtfs.clone());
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

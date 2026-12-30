//! L'état du producteur, et ce qu'il publie.
//!
//! Tout tient dans une seule structure, derrière un seul verrou : un relevé la remanie d'un bloc, et une
//! requête la lit entre deux relevés. Les téléchargements et la lecture des archives se font hors du verrou.
mod legacy_relay;
mod positions;
pub(crate) mod run_times;
mod trip_updates;

use std::sync::{Arc, LazyLock};

use anyhow::Result;
use gtfsrt_common::gtfs_rt::{FeedMessage, TripUpdate, VehiclePosition};
use gtfsrt_disruptions::gtfs_rt::service_days::{ServiceRun, split_run, trip_run};
use gtfsrt_disruptions::gtfs_rt::static_gtfs::StaticGtfs;
use gtfsrt_disruptions::utils::collections::{Id, Map};
use gtfsrt_disruptions::utils::time::now_seconds;
use gtfsrt_disruptions::{Disruptions, FeedClock, Host};
use rustc_hash::FxHashMap;
use tokio::sync::Notify;

use crate::config::{HISTORY_DB_PATH, RELAYED_NETWORKS, SETTINGS, STATE_CACHE_PATH, VEHICLE_TIMELINE_DB_PATH};
use crate::gtfs_rt::legacy_gtfs::{LegacyMatcher, LegacyTrips};
use crate::gtfs_rt::line_locks::LineLocks;
use crate::gtfs_rt::missed_trips::MissedTrips;
use crate::gtfs_rt::movement_tracker::MovementTracker;
use crate::gtfs_rt::relayed_networks::RelayedNetworks;
use crate::gtfs_rt::service_history::ServiceHistory;
use crate::gtfs_rt::stop_time_memory::StopTimeMemory;
use crate::gtfs_rt::track_changes::{ChangeTracker, Digest};
use crate::gtfs_rt::vehicle_fleet::VehicleFleet;
use crate::gtfs_rt::vehicle_locator::VehicleLocator;
use crate::gtfs_rt::vehicle_monitoring::MonitoredJourneys;
use crate::gtfs_rt::vehicle_occupancy::VehicleOccupancies;
use crate::gtfs_rt::vehicle_registry::VehicleRegistry;
use crate::gtfs_rt::vehicle_timeline::VehicleTimeline;
use crate::gtfs_rt::verification_feed::VerifiedVehicles;
use crate::network::{HOME_NETWORK, entity_network};
use crate::state_cache::load_state;

/// Tous les réseaux que le feed sait publier : TCAR, puis les réseaux relayés.
pub static ALL_NETWORKS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    [HOME_NETWORK].into_iter().chain(RELAYED_NETWORKS.iter().map(|network| network.provider)).collect()
});

/// Quand chaque flux a été réassemblé pour la dernière fois, en secondes epoch : ce que l'administration affiche.
#[derive(Default)]
struct GeneratedAt {
    service_alerts: Option<i64>,
    trip_modifications: Option<i64>,
    trip_updates: Option<i64>,
}

/// Véhicule → l'autre voiture (cf. `voiture_of`) sur laquelle la source l'annonce sans interruption,
/// depuis quand, en secondes epoch, et si elle l'y a annoncé à quai au premier arrêt de la course :
/// c'est ce qui dit quand on l'y croit (cf. `BLOCK_CHANGE_CONFIRMATION`, `ORIGIN_RADIUS`).
struct BlockChange {
    voiture: String,
    since: i64,
    seen_at_origin: bool,
    departed_at: Option<i64>,
}

/// Véhicule arrivé au terminus de substitution d'une course déviée → la course achevée (`from`), et la
/// suivante de sa voiture sur laquelle on l'a soi-même basculé (`to`), cf. `detour_terminus_relay`.
///
/// Une déviation qui supprime le terminus d'une ligne prive le SAE de son repère : il rattache la course
/// suivante au passage du véhicule à ce terminus (MonitoredStop), qui n'arrive jamais. Il lui laisse donc
/// la course achevée tout le trajet retour. Le 2026-12-17, la déviation du T1 par les boulevards fait
/// terminer les courses vers le CHU à Saint-Hilaire. Le 6522, arrivé là à 13:16 sur la 5038, est reparti
/// sur la 4442 de 13:17. Le SAE lui a laissé la 5038, publiée à rebours jusqu'à son arrivée + 15 min,
/// puis plus aucune course.
///
/// Tant que la source lui annonce `from`, on publie donc `to`, jusqu'à l'arrivée de `to`.
struct DetourRelay {
    from: ServiceRun,
    to: ServiceRun,
}

/// Ce que les sources ont chargé avant le premier relevé.
pub struct Sources {
    pub gtfs: StaticGtfs,
    pub legacy_trips: LegacyTrips,
    pub fleet: VehicleFleet,
    pub verified_vehicles: VerifiedVehicles,
    pub journeys: Option<MonitoredJourneys>,
}

pub struct Producer {
    /// Les infos trafic, les déviations et leur administration ; et le GTFS publié, que tout le reste lit aussi.
    pub disruptions: Disruptions,
    // Le GTFS dont le flux de vérification tire ses identifiants de course, pour les rapporter au GTFS
    // publié (cf. `match_trip`).
    legacy: LegacyMatcher,

    /// Les trip updates publiés, reconstruits intégralement à chaque relevé. Les positions des véhicules ont
    /// leur propre registre, persistant celui-là (cf. [`VehicleRegistry`]).
    trip_updates: Map<String, TripUpdate>,
    /// Course (cf. [`trip_run`]) → départ annoncé pour cet exemplaire, en secondes epoch. Il n'y figure que
    /// lorsque le flux couvre bien le premier arrêt de la course : passé le départ, il n'en parle plus, et le
    /// deuxième arrêt ne dirait pas quand elle est partie. La journée compte : après minuit, l'exemplaire
    /// d'hier roule encore sous le même identifiant que celui du jour.
    trip_departures: FxHashMap<String, i64>,

    /// La date de dernière modification de chaque flux, réseau par réseau, sous « flux:réseau » : celle que
    /// portent `header.timestamp` et `Last-Modified`. Les trip updates et les infos trafic se datent à leur
    /// relevé (cf. `stamp_trip_updates`, `stamp_alerts`) ; les positions à la requête, car un véhicule sort du
    /// feed en vieillissant, sans attendre de relevé (cf. `positions_modified_at`).
    changes: ChangeTracker,
    generated_at: GeneratedAt,

    /// Course et journée de service (cf. `trip_run`) → dernière mise à jour que le flux SAE en a publiée, en
    /// secondes epoch. Elle survit aux relevés : c'est elle qui dit quand l'ancien GTFS-RT peut reprendre
    /// une course que le SAE a cessé de tenir à jour (cf. `LEGACY_TAKEOVER_DELAY`).
    source_trip_updated_at: FxHashMap<String, i64>,
    /// Les horaires que les sources ont annoncés, rendus aux arrêts qu'elles retirent (cf. `backfill_stops`).
    stop_time_memory: StopTimeMemory,
    registry: VehicleRegistry,
    // La ligne où chaque véhicule a été publié, et dont il ne bouge plus tant que sa girouette lui
    // appartient : la girouette seule ne départage pas deux lignes qui partagent une destination.
    line_locks: LineLocks,
    movement_tracker: MovementTracker,
    locator: VehicleLocator,
    /// Véhicule → dernière course (cf. `trip_run`) que la source lui a prêtée et que la vérification a
    /// confirmée, qu'elle ait été publiée ou non — y compris celle d'une autre voiture qu'on ne lui croit
    /// pas encore. C'est elle qui dit si un véhicule publié sur une course la réclame encore, quand un autre
    /// la réclame à son tour (cf. `poll`).
    announced_runs: FxHashMap<Id, String>,
    /// Véhicule → l'autre voiture (cf. `voiture_of`) sur laquelle la source l'annonce sans interruption,
    /// depuis quand, en secondes epoch, et si elle l'y a annoncé à quai au premier arrêt de la course :
    /// c'est ce qui dit quand on l'y croit (cf. `BLOCK_CHANGE_CONFIRMATION`, `ORIGIN_RADIUS`).
    block_changes: FxHashMap<Id, BlockChange>,
    /// Véhicule → dernière course qu'on lui a publiée, et sa journée. Elle lui survit : le registre la lui
    /// retire une fois finie (cf. `RUN_OVER_MARGIN`), mais sa voiture reste la sienne tant qu'il patiente
    /// au quai d'où elle repart (cf. `voiture_continuation`).
    last_runs: FxHashMap<Id, ServiceRun>,
    /// Voiture (cf. `voiture_of`) → véhicule → dernière fois qu'on l'y a vu publié, en secondes epoch, depuis
    /// moins de `VOITURE_CREW_MEMORY`. C'est ce qui dit si une voiture roule, et si celle qu'un bus
    /// quitte est reprise par un autre (cf. `has_crew`).
    voiture_crews: FxHashMap<String, FxHashMap<Id, i64>>,
    /// Véhicule → date la plus récente à laquelle une source l'a relevé, en secondes epoch : c'est son
    /// silence qui dit qu'elle l'a perdu (cf. `HANDOVER_SILENCE`). La plus récente jamais vue, et non
    /// celle du relevé en cours : le SAE ressort par moments de vieux relevés.
    source_seen_at: FxHashMap<Id, i64>,
    /// Véhicule → date du plus récent relevé que le SAE en a donné, en secondes epoch. Un relevé plus
    /// ancien est un reliquat : le SAE garde, à côté de la course en cours, des entités figées à leur
    /// dernier relevé — course achevée, course d'une autre voiture. Quand la course en cours sort sous un
    /// autre véhicule, ou manque au relevé, c'est l'une d'elles qui reste la plus fraîche, et la relayer
    /// ramène le véhicule en arrière avec sa vieille date. Mesuré le 2026-12-03 : 183 fois en 30 min sur
    /// 60 véhicules, 307 m de recul en médiane (jusqu'à 4,3 km) ; le bon relevé revient 20 s plus tard.
    ///
    /// Tenue à part de `source_seen_at`, qui mêle les dates des autres flux : seule une date du SAE
    /// périme un relevé du SAE. Reprise du cache d'état au démarrage (cf. `load_state`) : vide, elle laissait
    /// passer au premier relevé l'entité figée d'un véhicule dont la course en cours manquait — le
    /// 2026-12-03, au déploiement de 21:18, le 6520 est revenu de deux minutes en arrière, à Martainville.
    freshest_sae_record: Map<Id, i64>,
    /// Véhicule perdu à quai qu'on a soi-même basculé sur la course suivante de sa voiture (cf.
    /// `hand_over_at_terminus`) → date de son dernier relevé, en secondes epoch. Ce que la source en dit
    /// jusque-là — le relevé qu'elle republie tel quel, sur la course achevée — n'a plus rien à apprendre :
    /// seul un relevé plus récent le lui rend.
    handovers: FxHashMap<Id, i64>,
    /// Véhicule → course de mise en ligne qu'on lui a soi-même attribuée d'après sa girouette, et sa journée
    /// (cf. `PULL_OUT_DESTINATIONS`). Le SAE ne la lui annonce jamais, et le perd souvent en route : la
    /// course lui est gardée jusqu'à son arrivée (cf. `hold_until`), contre les annonces de l'autre sens.
    pull_outs: FxHashMap<Id, ServiceRun>,
    /// Véhicule arrivé au terminus de substitution d'une course déviée → la course achevée (`from`), et la
    /// suivante de sa voiture sur laquelle on l'a soi-même basculé (`to`), cf. `detour_terminus_relay`.
    ///
    /// Une déviation qui supprime le terminus d'une ligne prive le SAE de son repère : il rattache la course
    /// suivante au passage du véhicule à ce terminus (MonitoredStop), qui n'arrive jamais. Il lui laisse donc
    /// la course achevée tout le trajet retour. Le 2026-12-17, la déviation du T1 par les boulevards fait
    /// terminer les courses vers le CHU à Saint-Hilaire. Le 6522, arrivé là à 13:16 sur la 5038, est reparti
    /// sur la 4442 de 13:17. Le SAE lui a laissé la 5038, publiée à rebours jusqu'à son arrivée + 15 min,
    /// puis plus aucune course.
    ///
    /// Tant que la source lui annonce `from`, on publie donc `to`, jusqu'à l'arrivée de `to`.
    detour_relays: FxHashMap<Id, DetourRelay>,
    /// Véhicule → empreinte de la position figée que le SAE lui prête sur une course pas encore entamée,
    /// qu'on refuse tant qu'elle ne change pas (cf. `strayed_from_origin`).
    ///
    /// Au terminus, le SAE ouvre la course suivante du véhicule avant d'en recevoir le moindre relevé (le
    /// SIRI-Lite la dit `IsMonitored: false`) et lui prête une position prise bien plus tôt, en route sur la
    /// course qui s'achève, qu'il réhorodate à chaque lot. Plus fraîche en date que le dernier vrai relevé,
    /// au quai, elle n'est pas écartée par `freshest_sae_record` : le véhicule semble parti, puis
    /// « recule » au quai quand le SAE le retrouve. Vu le 2026-12-03 : le 5412 (T1), arrivé au CHU Charles
    /// Nicolle à 21:06, montré à Belges, 2,2 km plus loin sur sa course suivante, de 21:07 à 21:13.
    undeparted_snapshots: FxHashMap<Id, String>,

    pub occupancies: VehicleOccupancies,
    pub fleet: VehicleFleet,
    pub verified_vehicles: VerifiedVehicles,
    pub journeys: Option<MonitoredJourneys>,
    // TAE et TNI : relayés tels quels, sans rien de la vérification qui s'applique à TCAR — hormis le
    // verrou de voiture de TAE (cf. `RelayedBlockLocks`).
    // La ligne et le sens d'une course se lisent dans le GTFS d'abord : la source ne donne pas toujours le sens,
    // dont dépend le quai d'un arrêt éclaté.
    pub relayed_networks: RelayedNetworks,

    // Les courses TCAR qui ne circulent pas faute de matériel, publiées supprimées (cf. `MissedTrips`).
    // Ce qu'il en savait au dernier arrêt lui revient : le SAE ne redira pas ce qu'il a cessé de publier.
    pub missed_trips: MissedTrips,
    // L'historique des voitures : chaque journée telle que le GTFS la prévoyait, et ce qu'il est advenu de
    // ses courses (cf. `ServiceHistory`). La journée se planifie dès maintenant : l'interface la montre
    // avant même le premier relevé.
    pub history: ServiceHistory,
    // La timeline des véhicules : chaque position publiée, et ce qu'on publiait alors du véhicule (cf.
    // `VehicleTimeline`).
    pub vehicle_timeline: VehicleTimeline,

    /// Réclame un relevé des trip updates sans attendre la ronde.
    pub trip_updates_wanted: Arc<Notify>,
}

impl Producer {
    pub fn new(sources: Sources) -> Result<Self> {
        let now = now_seconds();
        // Ce que le producteur savait à son dernier arrêt : sans lui, un redémarrage se verrait dans le feed
        // (cf. `load_state`). Il est relu quel que soit son âge — un véhicule peut reparaître des heures après
        // son dernier relevé, et c'est sa dernière position connue qui dit alors d'où il repart.
        // `None` quand il n'y a rien à relire.
        let restored = load_state(STATE_CACHE_PATH, now);
        let disruptions = Disruptions::open(SETTINGS, sources.gtfs)?;
        let gtfs = disruptions.gtfs.clone();

        let mut producer = Self {
            legacy: LegacyMatcher::new(Arc::new(sources.legacy_trips), gtfs.clone()),
            trip_updates: Map::default(),
            trip_departures: FxHashMap::default(),
            changes: ChangeTracker::default(),
            generated_at: GeneratedAt::default(),
            source_trip_updated_at: FxHashMap::default(),
            stop_time_memory: StopTimeMemory::new(restored.stop_times),
            registry: VehicleRegistry::new(restored.vehicles),
            line_locks: LineLocks::new(restored.line_locks),
            movement_tracker: MovementTracker::new(restored.movements),
            locator: VehicleLocator::new(restored.locations),
            announced_runs: FxHashMap::default(),
            block_changes: FxHashMap::default(),
            last_runs: FxHashMap::default(),
            voiture_crews: FxHashMap::default(),
            source_seen_at: FxHashMap::default(),
            freshest_sae_record: restored.freshest_sae_records,
            handovers: FxHashMap::default(),
            pull_outs: FxHashMap::default(),
            detour_relays: FxHashMap::default(),
            undeparted_snapshots: FxHashMap::default(),
            occupancies: VehicleOccupancies::default(),
            fleet: sources.fleet,
            verified_vehicles: sources.verified_vehicles,
            journeys: sources.journeys,
            relayed_networks: RelayedNetworks::new(RELAYED_NETWORKS),
            missed_trips: MissedTrips::new(&gtfs, restored.missed_trips, now),
            history: ServiceHistory::open(HISTORY_DB_PATH)?,
            vehicle_timeline: VehicleTimeline::open(VEHICLE_TIMELINE_DB_PATH)?,
            trip_updates_wanted: Arc::default(),
            disruptions,
        };
        producer.history.plan(&producer.disruptions.gtfs, now, now);
        Ok(producer)
    }

    /// Remplace le GTFS publié : tout ce qui le lit suit au relevé suivant.
    pub fn replace_gtfs(&mut self, gtfs: StaticGtfs) {
        self.disruptions.replace_gtfs(gtfs);
        self.legacy = LegacyMatcher::new(self.legacy.trips().clone(), self.disruptions.gtfs.clone());
    }

    pub fn replace_legacy_trips(&mut self, trips: LegacyTrips) {
        self.legacy = LegacyMatcher::new(Arc::new(trips), self.disruptions.gtfs.clone());
        println!("✓ Legacy GTFS updated (new version published).");
    }

    /// Relève les trip updates sans attendre la ronde : un rétablissement s'y voit aussitôt.
    pub fn refresh_trip_updates(&self) {
        self.trip_updates_wanted.notify_one();
    }

    /// Réassemble les entités des déviations déclarées. Appelée à chaque relevé et après chaque saisie (cf.
    /// [`Disruptions::rebuild_entities`]).
    fn rebuild_detour_entities(&mut self) {
        let now = now_seconds();
        let missed_trips = &self.missed_trips;
        self.disruptions.rebuild_entities(|run| is_missed(missed_trips, run, now), now);
        self.generated_at.trip_modifications = Some(now);
    }

    /// Vrai si la course (cf. [`trip_run`]) est publiée supprimée, faute de matériel ou à la main.
    fn is_missed(&self, run: &str, now: i64) -> bool {
        is_missed(&self.missed_trips, run, now)
    }

    // --- Ce qui se publie

    /// Les véhicules à émettre à cet instant : le registre écarte lui-même les relevés TCAR périmés, les
    /// réseaux relayés les leurs. Leur accessibilité et leur immatriculation ne sont posées qu'ici, d'après
    /// la course émise : une seule règle pour tous les réseaux, et rien à ajouter à ce que le registre retient.
    pub fn published_positions(&self, networks: &[&str]) -> Vec<(String, VehiclePosition)> {
        let now = now_seconds();
        let home = networks.contains(&HOME_NETWORK).then(|| self.registry.publishable(now)).into_iter().flatten();
        let relayed = self.relayed_networks.vehicle_positions(now);
        home.map(|(vehicle_id, position)| (format!("VM:{HOME_NETWORK}:{vehicle_id}"), position))
            .chain(
                relayed
                    .filter(|(id, _)| networks.contains(&entity_network(id)))
                    .map(|(id, position)| (id.clone(), position)),
            )
            .map(|(id, position)| {
                let mut position = position.clone();
                self.fleet.describe(&mut position);
                (id, position)
            })
            .collect()
    }

    /// Les trip updates à émettre, tous réseaux confondus dans le store (cf. `poll_trip_updates`).
    pub fn published_trip_updates<'a>(
        &'a self,
        networks: &'a [&str],
    ) -> impl Iterator<Item = (&'a String, &'a TripUpdate)> {
        self.trip_updates.iter().filter(|(id, _)| networks.contains(&entity_network(id)))
    }

    /// La dernière modification d'un flux, la plus récente parmi les réseaux demandés (cf. `changes`).
    pub fn modified_at(&self, feed: &str, networks: &[&str]) -> i64 {
        networks.iter().map(|network| self.changes.modified_at(&format!("{feed}:{network}"))).max().unwrap_or(0)
    }

    /// Constate les positions à émettre, réseau par réseau, et rend la date de leur dernière modification.
    pub fn positions_modified_at(&mut self, positions: &[(String, VehiclePosition)], networks: &[&str]) -> i64 {
        let now = now_seconds();
        let stamps = networks.iter().map(|network| {
            let mut content = Digest::default();
            for (id, position) in positions.iter().filter(|(id, _)| entity_network(id) == *network) {
                content.add(id, position);
            }
            self.changes.stamp(&format!("vehicle-positions:{network}"), content, now)
        });
        stamps.max().unwrap_or(0)
    }

    /// Date les trip updates de chaque réseau, avec les modifications qui les accompagnent : leur date ne
    /// bouge que si leur contenu a changé depuis le dernier relevé (cf. `changes`).
    fn stamp_trip_updates(&mut self) {
        let now = now_seconds();
        self.generated_at.trip_updates = Some(now);
        for network in ALL_NETWORKS.iter() {
            let mut content = Digest::default();
            for (id, trip_update) in self.published_trip_updates(&[network]) {
                content.add(id, trip_update);
            }
            for entity in self.disruptions.published_entities(&[network]) {
                content.add("", entity);
            }
            self.changes.stamp(&format!("trip-updates:{network}"), content, now);
        }
    }
}

impl Host for Producer {
    fn disruptions(&self) -> &Disruptions {
        &self.disruptions
    }

    fn disruptions_mut(&mut self) -> &mut Disruptions {
        &mut self.disruptions
    }

    fn publish_detours(&mut self) {
        self.rebuild_detour_entities();
        self.stamp_trip_updates();
    }

    /// Date les infos trafic de chaque réseau, comme `stamp_trip_updates` les trip updates.
    fn publish_alerts(&mut self) {
        let now = now_seconds();
        self.generated_at.service_alerts = Some(now);
        for network in ALL_NETWORKS.iter() {
            let mut content = Digest::default();
            for entity in self.disruptions.published_alerts(&[network]) {
                content.add("", &entity);
            }
            self.changes.stamp(&format!("service-alerts:{network}"), content, now);
        }
    }

    fn feed_clocks(&self) -> [FeedClock; 3] {
        let modified = |feed: &str| Some(self.modified_at(feed, &ALL_NETWORKS));
        [
            FeedClock { generated_at: self.generated_at.service_alerts, modified_at: modified("service-alerts") },
            FeedClock { generated_at: self.generated_at.trip_modifications, modified_at: None },
            FeedClock { generated_at: self.generated_at.trip_updates, modified_at: modified("trip-updates") },
        ]
    }

    fn counts(&self) -> Vec<(&'static str, usize)> {
        // Celles qui sont supprimées en ce moment : une course arrivée à son terminus ne compte plus, une
        // course dont le départ n'est pas venu pas encore.
        vec![("missedTrips", self.missed_trips.counts(&self.disruptions.gtfs, now_seconds()).ongoing)]
    }
}

/// Vrai si la course (cf. [`trip_run`]) est publiée supprimée, faute de matériel ou à la main.
fn is_missed(missed_trips: &MissedTrips, run: &str, now: i64) -> bool {
    let (trip_id, date) = split_run(run);
    missed_trips.is_cancelled(trip_id, date, now)
}

/// La clé d'une course et de sa journée (cf. [`trip_run`]).
fn run_key(run: &ServiceRun) -> String {
    trip_run(&run.trip_id, &run.date)
}

/// Le relevé d'un flux SAE permet-il de constater qu'une course manque ? Il faut qu'il ait répondu,
/// avec des entités, et que sa date ne soit pas figée (cf. `MISSED_TRIP_FEED_STALENESS`).
fn is_fresh_feed(feed: Option<&FeedMessage>, now: i64) -> bool {
    let Some(feed) = feed.filter(|feed| !feed.entity.is_empty()) else { return false };
    let timestamp = feed.header.as_ref().and_then(|header| header.timestamp).unwrap_or(0);
    now - timestamp as i64 <= crate::config::MISSED_TRIP_FEED_STALENESS
}

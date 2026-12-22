//! L'état du producteur, et ce qu'il publie.
//!
//! Tout tient dans une seule structure, derrière un seul verrou : un relevé la remanie d'un bloc, et une
//! requête la lit entre deux relevés. Les téléchargements et la lecture des archives se font hors du verrou.
mod alerts;
mod positions;
mod run_times;
mod trip_updates;

use std::sync::{Arc, LazyLock};

use anyhow::Result;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use tokio::sync::Notify;

use crate::ai::analyze_alert::AnalysisCache;
use crate::config::{
    ALERT_CACHE_PATH, DETOURS_DB_PATH, HISTORY_DB_PATH, RELAYED_NETWORKS, STATE_CACHE_PATH, VEHICLE_TIMELINE_DB_PATH,
};
use crate::detours::build_entities::build_detour_entities;
use crate::detours::itinerary::DetourItineraries;
use crate::detours::line_cartridges::LineCartridges;
use crate::detours::modifications::ModificationIndex;
use crate::detours::store::DetourStore;
use crate::gtfs_rt::legacy_gtfs::{LegacyMatcher, LegacyTrips};
use crate::gtfs_rt::line_locks::LineLocks;
use crate::gtfs_rt::missed_trips::MissedTrips;
use crate::gtfs_rt::movement_tracker::MovementTracker;
use crate::gtfs_rt::proto::{Alert, FeedEntity, FeedMessage, TripUpdate, VehiclePosition};
use crate::gtfs_rt::relayed_networks::RelayedNetworks;
use crate::gtfs_rt::service_alerts::ServiceAlerts;
use crate::gtfs_rt::service_days::{ServiceRun, split_run, trip_run};
use crate::gtfs_rt::service_history::ServiceHistory;
use crate::gtfs_rt::static_gtfs::StaticGtfs;
use crate::gtfs_rt::stop_time_memory::StopTimeMemory;
use crate::gtfs_rt::track_changes::{ChangeTracker, Digest};
use crate::gtfs_rt::vehicle_fleet::VehicleFleet;
use crate::gtfs_rt::vehicle_locator::VehicleLocator;
use crate::gtfs_rt::vehicle_monitoring::MonitoredJourneys;
use crate::gtfs_rt::vehicle_occupancy::VehicleOccupancies;
use crate::gtfs_rt::vehicle_registry::VehicleRegistry;
use crate::gtfs_rt::vehicle_timeline::VehicleTimeline;
use crate::gtfs_rt::verification_feed::VerifiedVehicles;
use crate::state_cache::load_state;
use crate::utils::collections::{Id, Map};
use crate::utils::network::{HOME_NETWORK, entity_network};
use crate::utils::time::now_seconds;

/// Tous les réseaux que le feed sait publier : TCAR, puis les réseaux relayés.
pub static ALL_NETWORKS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    [HOME_NETWORK].into_iter().chain(RELAYED_NETWORKS.iter().map(|network| network.provider)).collect()
});

/// Quand un flux a été réassemblé, et modifié, pour la dernière fois, en secondes epoch.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedClock {
    pub generated_at: Option<i64>,
    pub modified_at: Option<i64>,
}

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
    pub gtfs: Arc<StaticGtfs>,
    gtfs_imported_at: i64,
    // Le GTFS dont le flux de vérification tire ses identifiants de course, pour les rapporter au GTFS
    // publié (cf. `match_trip`).
    legacy: LegacyMatcher,

    /// Les trip updates publiés, reconstruits intégralement à chaque relevé. Les positions des véhicules ont
    /// leur propre registre, persistant celui-là (cf. [`VehicleRegistry`]).
    trip_updates: Map<String, TripUpdate>,
    /// Les entités des déviations déclarées, reconstruites au même rythme que les trip updates : elles
    /// dépendent des journées de service et du GTFS statique, pas de l'instant de la requête. Rangées par
    /// réseau (cf. [`build_detour_entities`]).
    detour_entities: Map<String, Vec<FeedEntity>>,
    /// L'itinéraire de chaque course que ces entités déclarent modifiée, jour par jour : c'est sur lui que
    /// se situent les véhicules déviés (cf. [`VehicleLocator`]).
    detour_itineraries: DetourItineraries,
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
    pub cartridges: LineCartridges,
    // TAE et TNI : relayés tels quels, sans rien de la vérification qui s'applique à TCAR — hormis le
    // verrou de voiture de TAE (cf. `RelayedBlockLocks`).
    // La ligne et le sens d'une course se lisent dans le GTFS d'abord : la source ne donne pas toujours le sens,
    // dont dépend le quai d'un arrêt éclaté.
    pub relayed_networks: RelayedNetworks,

    pub store: DetourStore,
    pub alerts: ServiceAlerts,
    pub analysis_cache: AnalysisCache,
    // Les modifications se rebâtissent à chaque relevé d'infos trafic, et après chaque saisie : c'est
    // ce qui tient à jour celles qui valent, et les arrêts à sauter — ceux que l'IA lit comme ceux des
    // déviations. Le premier relevé attend le réseau, l'index est donc là avant lui — les modifications ne
    // dépendent pas du flux, et n'ont pas à disparaître de l'interface tant qu'il n'a pas répondu.
    pub modification_index: ModificationIndex,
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
    /// Une dépublication programmée a pu être saisie, déplacée ou retirée.
    pub unpublication_changed: Arc<Notify>,
}

impl Producer {
    pub fn new(sources: Sources) -> Result<Self> {
        let now = now_seconds();
        // Ce que le producteur savait à son dernier arrêt : sans lui, un redémarrage se verrait dans le feed
        // (cf. `load_state`). Il est relu quel que soit son âge — un véhicule peut reparaître des heures après
        // son dernier relevé, et c'est sa dernière position connue qui dit alors d'où il repart.
        // `None` quand il n'y a rien à relire.
        let restored = load_state(STATE_CACHE_PATH, now);
        let gtfs = Arc::new(sources.gtfs);

        let mut producer = Self {
            legacy: LegacyMatcher::new(Arc::new(sources.legacy_trips), gtfs.clone()),
            gtfs_imported_at: now,
            trip_updates: Map::default(),
            detour_entities: Map::default(),
            detour_itineraries: DetourItineraries::default(),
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
            cartridges: LineCartridges::default(),
            relayed_networks: RelayedNetworks::new(RELAYED_NETWORKS),
            store: DetourStore::open(DETOURS_DB_PATH)?,
            alerts: ServiceAlerts::default(),
            analysis_cache: AnalysisCache::load(ALERT_CACHE_PATH),
            modification_index: ModificationIndex::default(),
            missed_trips: MissedTrips::new(&gtfs, restored.missed_trips, now),
            history: ServiceHistory::open(HISTORY_DB_PATH)?,
            vehicle_timeline: VehicleTimeline::open(VEHICLE_TIMELINE_DB_PATH)?,
            trip_updates_wanted: Arc::default(),
            unpublication_changed: Arc::default(),
            gtfs,
        };
        producer.reindex();
        producer.history.plan(&producer.gtfs, now, now);
        Ok(producer)
    }

    /// Remplace le GTFS publié : tout ce qui le lit suit au relevé suivant.
    pub fn replace_gtfs(&mut self, gtfs: StaticGtfs) {
        self.gtfs = Arc::new(gtfs);
        self.gtfs_imported_at = now_seconds();
        self.legacy = LegacyMatcher::new(self.legacy.trips().clone(), self.gtfs.clone());
        println!("✓ Static GTFS updated (new version published).");
    }

    pub fn replace_legacy_trips(&mut self, trips: LegacyTrips) {
        self.legacy = LegacyMatcher::new(Arc::new(trips), self.gtfs.clone());
        println!("✓ Legacy GTFS updated (new version published).");
    }

    pub fn gtfs_imported_at(&self) -> i64 {
        self.gtfs_imported_at
    }

    /// Rebâtit les modifications et les infos trafic résolues (cf. [`ModificationIndex`]).
    pub fn reindex(&mut self) {
        let Self { modification_index, store, gtfs, alerts, .. } = self;
        if let Err(cause) = modification_index.reindex(store, gtfs, &alerts.alerts, now_seconds()) {
            eprintln!("✘ Failed to index modifications: {cause:#}");
        }
    }

    // Le GTFS dont le flux de vérification tire ses identifiants de course, pour les rapporter au GTFS
    // publié (cf. `match_trip`).
    pub fn refresh(&mut self) {
        self.reindex();
        self.rebuild();
    }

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
    pub fn rebuild(&mut self) {
        self.rebuild_detour_entities();
        self.stamp_trip_updates();
        // Publier ou dépublier une info trafic, ou en saisir les périodes, change aussi ce que le flux d'alertes republie.
        self.stamp_alerts();
        self.unpublication_changed.notify_one();
    }

    /// Relève les trip updates sans attendre la ronde : un rétablissement s'y voit aussitôt.
    pub fn refresh_trip_updates(&self) {
        self.trip_updates_wanted.notify_one();
    }

    /// Réassemble les entités des déviations déclarées. Appelée à chaque relevé — les journées de service
    /// tournent, les courses finissent de circuler — et juste après un enregistrement depuis l'interface,
    /// pour que ce qu'on vient de saisir soit dans le feed suivant et non vingt secondes plus tard.
    ///
    /// Elle ne touche à rien d'autre que `store.detour_entities` et `store.detour_itineraries` : une
    /// déclaration incomplète ou une shape qui ne se recoud pas se traduit par des entités en moins, jamais
    /// par un feed en échec.
    fn rebuild_detour_entities(&mut self) {
        let now = now_seconds();
        let built = build_detour_entities(
            &self.gtfs,
            &self.modification_index.modifications,
            &self.modification_index.cancel_index,
            |run| self.is_missed(run, now),
            &self.store.provisional_stops,
            now,
        );
        self.detour_entities = built.entities;
        self.detour_itineraries = built.itineraries;
        self.generated_at.trip_modifications = Some(now);
    }

    /// Vrai si la course (cf. [`trip_run`]) est publiée supprimée, faute de matériel ou à la main.
    fn is_missed(&self, run: &str, now: i64) -> bool {
        let (trip_id, date) = split_run(run);
        self.missed_trips.is_cancelled(trip_id, date, now)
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

    /// Les modifications à émettre. Un arrêt provisoire que désignent deux réseaux figure sous chacun : il
    /// ne sort qu'une fois.
    pub fn published_detour_entities<'a>(&'a self, networks: &[&str]) -> Vec<&'a FeedEntity> {
        let mut known = FxHashSet::default();
        let entities = networks.iter().filter_map(|network| self.detour_entities.get(*network)).flatten();
        entities.filter(|entity| known.insert(entity.id.as_deref())).collect()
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
            for entity in self.published_detour_entities(&[network]) {
                content.add("", entity);
            }
            self.changes.stamp(&format!("trip-updates:{network}"), content, now);
        }
    }

    /// Où en est chaque flux : infos trafic, modifications, trip updates.
    pub fn feed_clocks(&self) -> [FeedClock; 3] {
        let modified = |feed: &str| Some(self.modified_at(feed, &ALL_NETWORKS));
        [
            FeedClock { generated_at: self.generated_at.service_alerts, modified_at: modified("service-alerts") },
            FeedClock { generated_at: self.generated_at.trip_modifications, modified_at: None },
            FeedClock { generated_at: self.generated_at.trip_updates, modified_at: modified("trip-updates") },
        ]
    }

    /// Voiture (cf. `voiture_of`) → véhicule → dernière fois qu'on l'y a vu publié, en secondes epoch, depuis
    /// moins de `VOITURE_CREW_MEMORY`. C'est ce qui dit si une voiture roule, et si celle qu'un bus
    /// quitte est reprise par un autre (cf. `has_crew`).
    pub fn received_alert(&self, alert_number: &str) -> Option<&Alert> {
        self.alerts.entities().iter().find(|entity| entity.alert_number == alert_number).map(|entity| &entity.alert)
    }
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
    now - timestamp <= crate::config::MISSED_TRIP_FEED_STALENESS
}

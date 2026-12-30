//! Le relevé des positions : quelle course assure chaque véhicule, et ce qu'on en publie.
use std::sync::Arc;

use gtfsrt_common::gtfs_rt::{
    FeedMessage, Position, TripDescriptor, TripScheduleRelationship, VehicleDescriptor, VehiclePosition,
    VehicleStopStatus,
};
use gtfsrt_disruptions::detours::itinerary::detoured_run;
use gtfsrt_disruptions::gtfs_rt::service_days::{
    ServiceDay, ServiceRun, resolve_nearest_run, resolve_service_run, service_days,
};
use gtfsrt_disruptions::gtfs_rt::static_gtfs::{StaticGtfs, StopContext, canonical_stop_id, start_time_of};
use gtfsrt_disruptions::gtfs_rt::trip_schedules::{Schedule, TripStop};
use gtfsrt_disruptions::network::local_id;
use gtfsrt_disruptions::utils::collections::{Id, Map, Set};
use gtfsrt_disruptions::utils::geometry::{coordinates_of, haversine, project_on_shape};
use gtfsrt_disruptions::utils::time::now_seconds;
use rustc_hash::FxHashSet;

use super::run_times::{RunTimes, voiture_of};
use super::trip_updates::has_source_realtime;
use super::{ALL_NETWORKS, BlockChange, DetourRelay, Producer, is_fresh_feed, run_key};
use crate::config::{
    BLOCK_CHANGE_CONFIRMATION, DEPARTURE_CONFIRMATION, DESTINATION_RECALIBRATION_EARLY, DESTINATION_RECALIBRATION_LATE,
    HANDOVER_MAX_LAYOVER, HANDOVER_SILENCE, HANDOVER_TERMINI, LEGACY_TRIP_STALENESS, MAX_SHAPE_OFFSET, OFF_ROUTE_LIMIT,
    ORIGIN_RADIUS, PREFERRED_POSITION_STALENESS, PREMATURE_CLAIM_LEAD, PULL_OUT_ATTACHMENT_LATE,
    PULL_OUT_ATTACHMENT_LEAD, STATE_CACHE_PATH, STOPPED_AT_RADIUS, UNDEPARTED_RADIUS, VEHICLE_MEMORY_DURATION,
    VEHICLE_STALENESS, VERIFICATION_STALENESS, VOITURE_CREW_MEMORY,
};
use crate::gtfs_rt::legacy_relay::is_legacy_relayed;
use crate::gtfs_rt::movement_tracker::{Movement, PositionSource};
use crate::gtfs_rt::service_history::VehicleObservation;
use crate::gtfs_rt::source_vehicles::{current_vehicle_records, source_vehicle_id};
use crate::gtfs_rt::vehicle_locator::{VehicleLocation, has_route};
use crate::gtfs_rt::vehicle_registry::awaits_departure;
use crate::gtfs_rt::vehicle_timeline::{PublishedState, TimelineRecord};
use crate::gtfs_rt::verification_feed::VerifiedVehicle;
use crate::gtfs_rt::verify_vehicle::{
    ObservedVehicle, Verification, VerifiedBy, contradicts_destination, destination_stop, is_depot_destination,
    pull_out_destination, verify_vehicle,
};
use crate::network::HOME_NETWORK;
use crate::state_cache::{ProducerState, save_state};

/// Un relevé à traiter : la course annoncée au véhicule, et la position qu'on en retient.
struct VehicleRecord {
    /// Numéro de parc, « 6232 ».
    vehicle_id: Id,
    /// Au format du flux SAE ; `trip` est la course retenue, Astuce ou SAE (cf. `legacy_trip`).
    trip: Option<TripDescriptor>,
    // Le rang que le SAE donne ne vaut que sur sa course : il sert à reconnaître une course au
    // départ (cf. `strayed_from_origin`).
    current_stop_sequence: Option<i64>,
    /// Quand la source dont vient la course a relevé le véhicule.
    recorded_at: i64,
    /// D'où vient la position qu'on publiera. Le flux SAE sort par moments des coordonnées aberrantes ;
    /// Astuce, lui, reste juste. On le préfère donc chaque fois qu'il a quelque chose d'assez frais à dire
    /// (`PREFERRED_POSITION_STALENESS`), et le SAE n'est plus qu'un repli. Tout ce qui suit ne
    /// connaît que ce relevé-là — position, date, péremption, mouvement.
    source: PositionSource,
    position: Position,
    timestamp: i64,
    /// La course vient d'Astuce, nommée d'après son propre GTFS puis rapportée au nôtre.
    legacy_trip: bool,
    /// Les autres courses que les sources prêtent au véhicule ce tour-ci, rapportées au GTFS publié :
    /// celles de ses autres entités SAE fraîches, et celle de l'autre flux. Elles ne servent qu'à
    /// remplacer une course que sa destination dément (cf. `contradicts_destination`).
    alternatives: Vec<Alternative>,
}

struct Alternative {
    trip_id: Id,
    legacy: bool,
}

/// Ce qui ne change pas d'un véhicule à l'autre au cours d'un relevé.
pub(super) struct Round {
    pub(super) gtfs: Arc<StaticGtfs>,
    // Journées de service auxquelles une course annoncée peut appartenir, calculées une fois pour tout
    // le relevé : le calendrier ne change pas d'un véhicule à l'autre.
    pub(super) days: Vec<ServiceDay>,
    pub(super) now: i64,
}

impl Round {
    fn contradicts(&self, trip_id: &str, destination_name: &str) -> bool {
        contradicts_destination(&self.gtfs, trip_id, destination_name)
    }

    fn voiture(&self, run: &ServiceRun) -> Option<String> {
        voiture_of(&self.gtfs, run)
    }

    fn direction_of(&self, trip_id: &str) -> Option<i64> {
        self.gtfs.trips.get(trip_id).map(|meta| meta.direction_id)
    }

    /// Toutes les courses que portent les journées de service du relevé.
    fn runs(&self) -> impl Iterator<Item = (&ServiceDay, &Id)> {
        self.days.iter().flat_map(|day| {
            let trips = day.services.iter().filter_map(|service_id| self.gtfs.service_trips.get(service_id));
            trips.flatten().map(move |trip_id| (day, trip_id))
        })
    }

    fn resolve(&self, trip_id: &str, legacy: bool) -> Option<ServiceRun> {
        let run = resolve_service_run(&self.gtfs, &self.days, trip_id, self.now);
        run.or_else(|| if legacy { resolve_nearest_run(&self.gtfs, &self.days, trip_id, self.now) } else { None })
    }
}

/// La position à publier d'un véhicule, et ce qui l'accompagne.
struct Sighting {
    vehicle_id: Id,
    position: Position,
    timestamp: i64,
    occupancy_status: Option<i32>,
}

/// Le décompte d'un relevé, pour sa ligne de synthèse.
#[derive(Default)]
pub(super) struct Tally {
    published: usize,
    preferred_positions: usize,
    unresolved_trips: usize,
    refreshed: usize,
    stale_records: usize,
    unproven_vehicles: usize,
    frozen_vehicles: usize,
    awaited_vehicles: usize,
    untracked_lines: usize,
    deadheads: usize,
    unknown_vehicles: usize,
    unlocated: usize,
    held_by_lock: usize,
    held_by_other: usize,
    changing_block: usize,
    unmanned_voiture_claims: usize,
    premature_claims: usize,
    finished_runs: usize,
    regressions: usize,
    awaiting_handover: usize,
    undeparted: usize,
    kept_on_voiture: usize,
    branch_rescues: usize,
    branch_mismatches: usize,
    pull_out_attachments: usize,
    detour_relay_claims: usize,
    handed_over: usize,
    dropped: usize,
    /// Les véhicules dont la course vient d'être confirmée par la source, ce relevé-ci.
    confirmed: FxHashSet<Id>,
    /// Les véhicules relayés tels quels de l'ancien GTFS-RT (cf. `LEGACY_RELAYED_LINES`).
    pub(super) relayed: FxHashSet<Id>,
}

/// Ce que la règle des voitures décide de la course annoncée.
enum BlockRuling {
    /// Elle est prise, avec le changement de voiture confirmé qu'elle emporte.
    Taken(Option<ConfirmedBlockChange>),
    /// Une autre course de sa voiture l'attend à quai.
    Own(ServiceRun),
    /// Elle est écartée : seule la position est rafraîchie.
    Dismissed,
}

/// Changement de voiture confirmé, qui n'est consommé qu'une fois la course effectivement prise.
struct ConfirmedBlockChange {
    from: String,
    to: String,
    departed: bool,
}

/// La course de mise en ligne d'un véhicule (cf. `Producer::pull_out_attachment`).
struct PullOut {
    run: ServiceRun,
    kept: bool,
}

/// L'arrondi des durées du journal, en minutes.
fn minutes(seconds: i64) -> i64 {
    (seconds + 30).div_euclid(60)
}

impl Producer {
    pub fn receive_positions(&mut self, feed: Option<FeedMessage>) {
        let now = now_seconds();
        // Une course sans véhicule ne prouve qu'elle manque que si le flux des positions a vraiment répondu.
        if is_fresh_feed(feed.as_ref(), now) {
            self.missed_trips.vehicle_feed_received(now);
        }
        let forgotten = self.forget_vehicles(now);
        self.record_crews(now);

        let gtfs = self.disruptions.gtfs.clone();
        let days = service_days(&gtfs, &[-1, 0, 1]);
        let round = Round { gtfs, days, now };
        let mut tally = Tally::default();

        // Astuce dit quelle course tient chaque véhicule, le SAE n'en décide qu'à défaut — Astuce muet sur le
        // véhicule, ou en panne (cf. `vehicle_records`).
        let (records, outdated) = self.vehicle_records(feed.unwrap_or_default(), now);
        let record_count = records.len();
        let legacy_trips = records.iter().filter(|record| record.legacy_trip).count();

        // Le flux plante parfois en gardant un en-tête frais et une poignée de véhicules figés depuis des
        // heures : c'est la mise à jour du plus récent véhicule qui dit s'il voit encore le réseau.
        if let Some(latest) = records.iter().map(|record| record.recorded_at).max().filter(|latest| *latest > 0) {
            self.missed_trips.vehicle_updated(latest, now);
        }

        self.relay_legacy_vehicles(&round, &mut tally);
        for record in records {
            // Sur une ligne relayée, seul compte ce que l'ancien GTFS-RT vient d'en dire.
            let route_id = record.trip.as_ref().and_then(|trip| trip.route_id.as_deref()).unwrap_or("");
            if !tally.relayed.contains(&record.vehicle_id) && !is_legacy_relayed(route_id, now) {
                self.receive_vehicle(record, &round, &mut tally);
            }
        }
        self.hand_over_silent_vehicles(&round, &mut tally);
        self.hold_pull_outs(&round);
        self.drop_runs(&round, &mut tally);
        let timeline = self.record_published(&round);
        self.persist(now);

        println!(
            "✓ {} positions ({} verified, {} position-only, {} deadheading, {} located by the legacy feed, {legacy_trips} on its trip, {} on the SAE trip, {} unresolved trips, {} stale records, {outdated} older than already seen, {} held at their origin, {} kept on their voiture at a terminus, {} recalibrated on their destination, {} contradicted by their destination, {} relayed as is from the legacy feed, {} attached to their pull-out, {} relayed at a detour terminus, {} never moved, {} motionless, {} awaiting departure, {} on untracked lines, {} never published, {} held by line lock, {} on a trip held by another vehicle, {} awaiting a block change ({} onto an unmanned voiture, {} onto a trip not yet due), {} on a finished trip, {} back on a previous trip, {} handed over at a terminus, {} silent since their handover, {} trips dropped, {} unlocated, {forgotten} forgotten; timeline: {} written in {} ms).",
            self.registry.publishable(now).count(),
            tally.published,
            tally.refreshed,
            tally.deadheads,
            tally.preferred_positions,
            record_count - legacy_trips,
            tally.unresolved_trips,
            tally.stale_records,
            tally.undeparted,
            tally.kept_on_voiture,
            tally.branch_rescues,
            tally.branch_mismatches,
            tally.relayed.len(),
            tally.pull_out_attachments,
            tally.detour_relay_claims,
            tally.unproven_vehicles,
            tally.frozen_vehicles,
            tally.awaited_vehicles,
            tally.untracked_lines,
            tally.unknown_vehicles,
            tally.held_by_lock,
            tally.held_by_other,
            tally.changing_block,
            tally.unmanned_voiture_claims,
            tally.premature_claims,
            tally.finished_runs,
            tally.regressions,
            tally.handed_over,
            tally.awaiting_handover,
            tally.dropped,
            tally.unlocated,
            timeline.0,
            timeline.1.as_millis(),
        );
    }

    /// Oublie ce qu'on retenait de véhicules que le registre a lui-même oubliés, et rend combien.
    fn forget_vehicles(&mut self, now: i64) -> usize {
        let forgotten = self.registry.prune(now);
        self.line_locks.prune(now);
        let registry = &self.registry;
        self.announced_runs.retain(|vehicle_id, _| registry.has(vehicle_id));
        self.block_changes.retain(|vehicle_id, _| registry.has(vehicle_id));
        self.last_runs.retain(|vehicle_id, _| registry.has(vehicle_id));
        self.handovers.retain(|vehicle_id, _| registry.has(vehicle_id));
        self.detour_relays.retain(|vehicle_id, _| registry.has(vehicle_id));
        self.undeparted_snapshots.retain(|vehicle_id, _| registry.has(vehicle_id));
        self.source_seen_at.retain(|_, seen_at| now - *seen_at <= VEHICLE_MEMORY_DURATION);
        self.freshest_sae_record.retain(|_, recorded_at| now - *recorded_at <= VEHICLE_MEMORY_DURATION);
        forgotten
    }

    /// Les relevés du tour, un par véhicule, des deux flux confrontés.
    ///
    /// **La course vient d'Astuce** dès qu'il en a un relevé de moins de `LEGACY_TRIP_STALENESS`. Le
    /// SAE prête et reprend les courses d'un relevé à l'autre ; Astuce, non. Mesuré le 2026-12-09 sur 1 h
    /// (08:23–09:23 UTC, un relevé par 30 s) : 92 courses passées d'un véhicule à l'autre dans le flux SAE,
    /// 87 véhicules revenus au moins une fois sur une course quittée ; une course et 11 véhicules dans
    /// Astuce, ces derniers hésitant entre deux courses de leur ligne, sans les prendre à personne. Les deux
    /// flux donnent la même course au même véhicule 93 fois sur 100.
    ///
    /// **Le SAE prend le relais** quand Astuce ne dit rien d'assez frais du véhicule — véhicule qu'il ignore,
    /// relevé trop vieux, flux en panne ou figé (cf. `VerifiedVehicles`). Astuce tombe bien plus souvent
    /// et bien plus longtemps que le SAE : le relais se fait véhicule par véhicule, sans rien attendre, et
    /// les gardes du relevé — voiture, titulaire de la course — amortissent le changement de source.
    ///
    /// Le seuil de la course est plus large que celui de la position : un relevé Astuce sur six a plus de
    /// 2 min, un sur dix plus de 5 (relevés non réhorodatés, à quai surtout). À 2 min, la source de la course
    /// changeait 557 fois par heure ; à 5, 278 fois. La course d'un relevé de 3 min vaut encore, sa position
    /// non : celle-ci vient alors du SAE quand il en a une.
    ///
    /// Un relevé SAE plus ancien que ce que le SAE a déjà dit du véhicule est une entité figée qui ressort,
    /// faute de mieux, le temps que sa course en cours revienne (cf. `freshest_sae_record`) : il ne sert à rien,
    /// ni course ni position, et le véhicule garde ce que le dernier relevé frais a posé. La mémoire est
    /// tenue même quand Astuce a la main, pour que le relais n'en laisse pas passer une.
    ///
    /// La course d'Astuce est nommée d'après son propre GTFS : elle est rapportée au nôtre (cf.
    /// `match_trip`). Faute d'équivalent — ou tant que ce GTFS n'a pas pu être chargé —,
    /// l'identifiant est pris tel quel : mieux vaut un véhicule sur une course incertaine que pas de
    /// véhicule du tout.
    fn vehicle_records(&mut self, feed: FeedMessage, now: i64) -> (Vec<VehicleRecord>, usize) {
        // Le flux SAE a une entité par course : un véhicule peut y figurer sous plusieurs, dont une seule est
        // retenue (cf. `current_vehicle_records`). Les autres restent des recours.
        let mut sae_trips: Map<Id, Set<Id>> = Map::default();
        for vehicle in feed.entity.iter().filter_map(|entity| entity.vehicle.as_ref()) {
            let id = vehicle.vehicle.as_ref().and_then(|vehicle| vehicle.id.as_deref());
            let trip_id = vehicle.trip.as_ref().and_then(announced_trip);
            let Some((vehicle_id, trip_id)) = id.and_then(source_vehicle_id).zip(trip_id) else { continue };
            if now - vehicle.timestamp.unwrap_or(0) as i64 <= VEHICLE_STALENESS {
                sae_trips.entry(vehicle_id).or_default().insert(trip_id.into());
            }
        }

        let mut outdated = 0;
        let mut sae: Map<Id, VehiclePosition> = Map::default();
        for vehicle in current_vehicle_records(feed) {
            let id = vehicle.vehicle.as_ref().and_then(|vehicle| vehicle.id.as_deref());
            let Some(vehicle_id) = id.and_then(source_vehicle_id).filter(|_| vehicle.position.is_some()) else {
                continue;
            };
            let recorded_at = vehicle.timestamp.unwrap_or(0) as i64;
            if recorded_at < self.freshest_sae_record.get(&vehicle_id).copied().unwrap_or(0) {
                outdated += 1;
                continue;
            }
            self.freshest_sae_record.insert(vehicle_id.clone(), recorded_at);
            sae.insert(vehicle_id, vehicle);
        }

        let vehicle_ids: Set<Id> = sae.keys().chain(self.verified_vehicles.keys()).cloned().collect();
        let records = vehicle_ids.into_iter().filter_map(|vehicle_id| {
            let from_sae = sae.get(&vehicle_id);
            let verified = self.verified_vehicles.get(&vehicle_id);
            let age = verified.map_or(i64::MAX, |verified| now - verified.recorded_at);

            // Ni position Astuce assez fraîche, ni relevé SAE : rien à situer ce tour-ci.
            let (source, position, timestamp) = match verified.filter(|_| age <= PREFERRED_POSITION_STALENESS) {
                Some(verified) => (PositionSource::Astuce, verified.position, verified.recorded_at),
                None => {
                    let from_sae = from_sae?;
                    (PositionSource::Cityway, from_sae.position?, from_sae.timestamp.unwrap_or(0) as i64)
                }
            };

            let legacy_trip_id: Option<Id> = verified.and_then(|verified| verified.trip_id.as_ref()).map(|trip_id| {
                self.legacy.match_trip(trip_id).unwrap_or_else(|| format!("{HOME_NETWORK}:{trip_id}").into())
            });
            let sae_trip = from_sae.and_then(|vehicle| vehicle.trip.as_ref());
            let sae_sequence = from_sae.map(|vehicle| i64::from(vehicle.current_stop_sequence.unwrap_or(0)));

            let legacy = verified.zip(legacy_trip_id.as_ref()).filter(|_| age <= LEGACY_TRIP_STALENESS);
            let (trip, current_stop_sequence, recorded_at) = match legacy {
                Some((verified, trip_id)) => {
                    let trip = TripDescriptor {
                        trip_id: Some(trip_id.to_string()),
                        route_id: Some(verified.route_id.to_string()),
                        direction_id: Some(verified.direction_id as u32),
                        ..Default::default()
                    };
                    let same_trip = sae_trip.and_then(announced_trip) == Some(&**trip_id);
                    (Some(trip), sae_sequence.filter(|_| same_trip), timestamp)
                }
                None => (sae_trip.cloned(), sae_sequence, from_sae?.timestamp.unwrap_or(0) as i64),
            };

            let retained = trip.as_ref().and_then(announced_trip);
            let others =
                sae_trips.get(&vehicle_id).into_iter().flatten().filter(|trip_id| Some(&***trip_id) != retained);
            let other_feed = legacy_trip_id
                .as_ref()
                .filter(|trip_id| Some(&***trip_id) != retained && age <= VERIFICATION_STALENESS);
            let alternatives = others
                .map(|trip_id| Alternative { trip_id: trip_id.clone(), legacy: false })
                .chain(other_feed.map(|trip_id| Alternative { trip_id: trip_id.clone(), legacy: true }))
                .collect();

            let legacy_trip = legacy.is_some();
            Some(VehicleRecord {
                vehicle_id,
                trip,
                current_stop_sequence,
                recorded_at,
                source,
                position,
                timestamp,
                legacy_trip,
                alternatives,
            })
        });
        (records.collect(), outdated)
    }

    /// Traite le relevé d'un véhicule : le publie sur sa course, ou n'en rafraîchit que la position.
    fn receive_vehicle(&mut self, record: VehicleRecord, round: &Round, tally: &mut Tally) {
        let now = round.now;
        let gtfs = &*round.gtfs;
        let vehicle_id = record.vehicle_id.clone();
        let Some(announced) = &record.trip else { return };
        let Some(announced_id) = announced_trip(announced) else { return };
        let route_id: Id = announced.route_id.as_deref().unwrap_or("").into();
        if record.source == PositionSource::Astuce {
            tally.preferred_positions += 1;
        }

        let seen_at = self.source_seen_at.entry(vehicle_id.clone()).or_insert(0);
        *seen_at = record.timestamp.max(*seen_at);

        // Basculé par nos soins sur la course suivante de sa voiture, le véhicule perdu à quai n'a rien
        // de neuf à dire tant que la source republie son dernier relevé, sur la course achevée : le
        // relayer le ramènerait en arrière. Seul un relevé plus récent le lui rend (cf. `hand_over_at_terminus`).
        if let Some(silent_since) = self.handovers.get(&vehicle_id) {
            if record.timestamp <= *silent_since {
                tally.awaiting_handover += 1;
                return;
            }
            self.handovers.remove(&vehicle_id);
            println!("\t↻ {vehicle_id:<4}  retrouvé par la source après sa relève au terminus.");
        }

        // Qu'une source cesse elle-même de réhorodater un véhicule est un aveu : elle l'a perdu. Le
        // contrôle porte sur le relevé retenu — un véhicule que le SAE a lâché mais qu'Astuce voit frais
        // reste donc publié, et c'est bien ce qu'on veut.
        if record.timestamp == 0 || now - record.timestamp > VEHICLE_STALENESS {
            tally.stale_records += 1;
            return;
        }

        // La course que la source annonce n'est pas toujours celle qui circule : le GTFS décrit une même
        // course une fois par service, et le SAE se trompe d'exemplaire — il sort le samedi un vendredi.
        // On rattache donc l'annonce à la version du jour. Le flux ne parle que de courses en train de
        // rouler : l'instant du relevé suffit à les situer.
        //
        // L'ancien GTFS-RT, lui, se trompe de grille : la course qu'il annonce peut n'avoir aucune version
        // ce jour-là. On se contente alors de la plus proche qui circule (cf. `resolve_nearest_run`).
        let mut run = round.resolve(announced_id, record.legacy_trip);
        if run.is_none() {
            tally.unresolved_trips += 1;
        }

        // Arrivé au terminus de substitution d'une course déviée, le véhicule est reparti sur la suivante
        // de sa voiture, mais le SAE lui laisse la course achevée (cf. `detour_relays`). Elle cède la place
        // à la course de relève, comme si la source l'annonçait.
        let mut relayed: Option<ServiceRun> = None;
        if let Some(relay) = self.detour_relays.get(&vehicle_id) {
            if self.times(round).is_over(&relay.to, now) {
                self.detour_relays.remove(&vehicle_id);
            } else if run.as_ref() == Some(&relay.from) {
                relayed = Some(relay.to.clone());
                run = relayed.clone();
                tally.detour_relay_claims += 1;
            }
        }

        // La destination du SAE impose un quai là où des courses de même ligne et de même sens divergent :
        // la branche du métro au départ de Boulingrin, le quai d'arrivée vers Boulingrin (cf.
        // `DESTINATION_STOPS`). Une course qui ne le dessert pas n'est pas la sienne, d'où qu'elle
        // vienne. On le recale alors, dans l'ordre :
        //  1. sur une autre course que les sources lui prêtent — ses autres entités SAE, l'autre flux, la
        //     course de l'instantané SIRI, d'où vient la destination ;
        //  2. sur la course qu'on lui publie déjà, si elle dessert le bon quai : l'annonce est ignorée ;
        //  3. sur la course qui dessert le bon quai et dont l'horaire colle à sa position (cf.
        //     `recalibrate_on_destination`).
        // Faute de quoi l'annonce est écartée plus bas, une fois le mouvement relevé.
        //
        // Avant tout cela, la mise en ligne (cf. `PULL_OUT_DESTINATIONS`) : le métro qui sort du dépôt
        // vers un départ d'Europe affiche « Europe », et le SAE lui prête une course de l'autre sens. On le
        // rattache au prochain départ d'Europe que personne ne tient, et il le garde ensuite (cf.
        // `pull_out_attachment`). Il est publié dans le sens de cette course, et non de l'annonce.
        let destination_name = self.fresh_destination(&vehicle_id, now).to_owned();
        let mut branch_mismatch: Option<Id> = None;
        let pull_out =
            run.as_ref().and_then(|run| self.pull_out_attachment(&vehicle_id, run, &destination_name, round));
        if let Some(pull_out) = &pull_out {
            if !pull_out.kept {
                tally.pull_out_attachments += 1;
                eprintln!(
                    "\t⤳ {vehicle_id:<4}  {route_id:<10} — girouette \"{destination_name}\" sur la course {} : sortie du dépôt, rattaché au départ {}.",
                    run.as_ref().map_or("", |run| &run.trip_id),
                    pull_out.run.trip_id,
                );
            }
            run = Some(pull_out.run.clone());
        } else if let Some(rejected) = run.as_ref().filter(|run| round.contradicts(&run.trip_id, &destination_name)) {
            let rejected = rejected.trip_id.clone();
            match self.rescue(&record, &rejected, &route_id, &destination_name, round) {
                Some(rescued) => {
                    tally.branch_rescues += 1;
                    run = Some(rescued);
                }
                None => branch_mismatch = Some(rejected),
            }
        }
        let trip_id: Id = run.as_ref().map_or_else(|| announced_id.into(), |run| run.trip_id.clone());

        // Une course que la source dit au rang de départ n'a pas dépassé son deuxième arrêt. Si le
        // véhicule l'attendait déjà au terminus, la position qui l'en éloigne est celle, figée, que le SAE
        // prête à une course qu'il ne suit pas encore (cf. `undeparted_snapshots`) : on prend la course,
        // mais le véhicule reste à quai, là où on l'avait laissé. Une position qui change, elle, vient
        // d'un vrai relevé, et passe.
        let observed = self.observed_position(&record, &trip_id, relayed.is_some(), gtfs, tally);

        // Le départ de la course. Tant qu'il n'est pas passé, l'immobilité du véhicule s'explique
        // d'elle-même — il patiente à son terminus — et aucune des durées ne court contre lui : ni le gel
        // du suivi, ni la sortie du feed, ni l'oubli (cf. `awaits_departure`).
        let mut departs_at = run.as_ref().and_then(|run| self.times(round).departure(run));
        let awaiting_departure = awaits_departure(departs_at, now);

        // Ce qu'une source réhorodate n'est pas fiable pour autant : seul le mouvement constaté prouve
        // qu'elle a encore le véhicule au bout du fil, et date sa position. L'empreinte se tient par flux,
        // deux sources ne donnant jamais tout à fait la même coordonnée.
        let movement = self.movement_tracker.observe(
            &vehicle_id,
            record.source,
            observed,
            record.timestamp,
            now,
            awaiting_departure,
        );
        let (position, timestamp, still) = match movement {
            // Jamais vu bouger : on ne sait pas si ce véhicule roule ou dort depuis des heures. Il n'entre
            // dans le feed qu'au premier mouvement constaté, et non au relevé suivant sa découverte.
            Movement::Unproven => {
                tally.unproven_vehicles += 1;
                return;
            }
            // Immobile de longue date : la source parle encore de lui, mais ne le voit plus. L'entrée reste
            // telle quelle et sortira d'elle-même du feed, faute d'être rafraîchie.
            Movement::Frozen => {
                tally.frozen_vehicles += 1;
                return;
            }
            Movement::Moved { position, timestamp } => (position, timestamp, false),
            Movement::Still { position, timestamp } => (position, timestamp, true),
        };
        if still && awaiting_departure {
            tally.awaited_vehicles += 1;
        }

        let occupancy_status = self.occupancies.status(&vehicle_id);
        let sighting = Sighting { vehicle_id: vehicle_id.clone(), position, timestamp, occupancy_status };
        let line_id = local_id(&route_id);

        // La girouette tient ou lève le verrou de ligne quoi que la source annonce : elle seule dit si le
        // véhicule a quitté la ligne où on l'a laissé (cf. `LineLocks`).
        let locked_route_id = self.line_locks.observe(&vehicle_id, &destination_name, now);

        // Ligne sans vrai temps réel : la source y rebadge l'horaire théorique, sa course ne vaut rien.
        // Le véhicule n'est jamais publié de ce fait — tout au plus voit-il sa position rafraîchie s'il
        // l'a déjà été depuis une ligne qui, elle, tient debout.
        if !has_source_realtime(gtfs, line_id, &trip_id) {
            tally.untracked_lines += 1;
            self.refresh_known(sighting, round, tally);
            return;
        }

        // Haut-le-pied : le véhicule rentre au dépôt. On le publie parce qu'il roule, mais sans course —
        // celle que le SAE continue de lui prêter ne dessert plus personne. La girouette porte alors le
        // seul renseignement utile, on la republie. Elle n'appartient à aucune ligne : le verrou est déjà
        // tombé, et le véhicule repartira sur la ligne que la vérification lui confirmera.
        if is_depot_destination(&destination_name) {
            tally.deadheads += 1;
            let entity = VehiclePosition {
                vehicle: Some(VehicleDescriptor {
                    id: Some(format!("TCAR:{vehicle_id}")),
                    label: Some(destination_name),
                    ..Default::default()
                }),
                position: Some(sighting.position),
                timestamp: Some(timestamp as u64),
                occupancy_status,
                ..Default::default()
            };
            // Sans course, il n'attend aucun départ : rentré au dépôt, son immobilité est définitive.
            self.registry.publish(&vehicle_id, entity, timestamp, None);
            return;
        }

        // Course qui ne circule ni hier, ni aujourd'hui, ni demain, et qu'aucune course du jour ne
        // remplace : l'annonce est fausse. L'ancien GTFS-RT en fait alterner un véhicule d'un relevé à
        // l'autre entre sa vraie course et une course du samedi le dimanche. Comme pour une annonce
        // démentie, seule la position est rafraîchie, sur la course déjà publiée.
        //
        // La course annoncée est en revanche publiée telle quelle, faute de mieux, quand la course déjà
        // publiée ne peut plus servir : le véhicule n'en a encore aucune, ou il a changé de ligne ou de
        // sens — la course gardée serait alors fausse à coup sûr. La première course rattachée la
        // remplacera.
        // Rattaché à sa mise en ligne, le véhicule roule dans le sens de cette course-là : l'annonce, prise
        // dans l'autre, n'en dit rien.
        let direction_id = match &pull_out {
            Some(pull_out) => round.direction_of(&pull_out.run.trip_id).unwrap_or(0),
            None => announced.direction_id.unwrap_or(0).into(),
        };
        // La course de relève se publie dans son propre sens. La vérification, elle, reste faite sur le sens
        // de l'annonce : le flux Astuce reprend la course que lui donne le SAE, et démentirait le bon.
        let published_direction_id =
            relayed.as_ref().and_then(|relayed| round.direction_of(&relayed.trip_id)).unwrap_or(direction_id);
        if run.is_none() && self.registry.runs_on(&vehicle_id, &route_id, direction_id) {
            eprintln!(
                "\t✘ {vehicle_id:<4}  {route_id:<10} — course \"{announced_id}\" rattachée à aucune journée de service."
            );
            self.refresh_position(sighting, round, tally);
            return;
        }

        let verification = verify_vehicle(
            ObservedVehicle { route_id: &route_id, line_id, direction_id },
            self.fresh_verification(&vehicle_id, now),
            &destination_name,
            locked_route_id.as_ref(),
        );
        // Ni le flux de vérification ni la girouette ne confirment la ligne annoncée — ou la girouette la
        // confirme, mais le véhicule est verrouillé sur une autre ligne qu'elle confirme tout autant : on
        // ne relaie pas la course, mais on continue de rafraîchir la position sur la dernière course
        // connue, sinon le véhicule se fige. Jamais publié, il n'a pas de course à conserver : on ne fait
        // rien.
        let verified_by = match verification {
            Verification::Valid(by) => by,
            Verification::Invalid { verified, locked_route_id } => {
                if let Some(locked) = locked_route_id {
                    tally.held_by_lock += 1;
                    eprintln!(
                        "\t✘ {vehicle_id:<4}  {route_id:<10} {direction_id} — verrouillé sur {locked}, girouette \"{destination_name}\"."
                    );
                } else {
                    // La girouette, elle, dit vrai : si elle n'appartient pas à la ligne annoncée, c'est d'abord que
                    // la source se trompe de ligne. Elle est recopiée telle quelle pour le cas où la table serait
                    // incomplète : c'est alors la chaîne à reporter dans LINE_DESTINATIONS.
                    let feed =
                        verified.map_or("?".to_owned(), |(route_id, direction)| format!("{route_id}/{direction}"));
                    let shown = if destination_name.is_empty() { "?" } else { &destination_name };
                    eprintln!(
                        "\t✘ {vehicle_id:<4}  {route_id:<10} {direction_id} — flux \"{feed}\", girouette \"{shown}\"."
                    );
                }
                self.refresh_known(sighting, round, tally);
                return;
            }
        };

        // Course démentie par la destination, et rien sur quoi recaler le véhicule : on ne la relaie pas.
        // Seule la position est rafraîchie, sur la course déjà publiée — à moins qu'elle aussi ne soit
        // démentie : le véhicule sort alors sans course, jusqu'à ce qu'une bonne lui soit annoncée.
        if let Some(rejected) = branch_mismatch {
            tally.branch_mismatches += 1;
            eprintln!(
                "\t✘ {vehicle_id:<4}  {route_id:<10} {direction_id} — course {rejected} qui ne dessert pas le quai de \"{destination_name}\" : écartée."
            );
            let kept = self.registry.trip(&vehicle_id).filter(|kept| round.contradicts(kept, &destination_name));
            if let Some(kept) = kept.map(str::to_owned) {
                self.registry.release(&vehicle_id);
                println!(
                    "\t⊘ {vehicle_id:<4}  course {kept} retirée : qui ne dessert pas le quai de \"{destination_name}\"."
                );
            }
            self.refresh_known(sighting, round, tally);
            return;
        }

        if let Some(claimed) = run.clone() {
            // Un bus reste sur sa voiture. Le SAE qui lui prête la course d'une autre se trompe presque
            // toujours, et le temps de quelques relevés : on ne l'y croit qu'au bout de
            // `BLOCK_CHANGE_CONFIRMATION` d'annonces sans retour à sa voiture, et seule sa position est
            // rafraîchie d'ici là — sauf si le bus a quitté le premier arrêt de la course annoncée en la
            // réclamant depuis qu'il y était à quai : la régulation a permuté pour de bon les bus qui s'y
            // retrouvaient (cf. `ORIGIN_RADIUS`). La voiture ne le lie que
            // tant que sa course n'est pas finie (cf.
            // `RUN_OVER_MARGIN`) ; une course sans voiture ne lie rien, ni n'est liée.
            //
            // Deux annonces sont écartées d'emblée, seule la position étant rafraîchie :
            //  - une course finie (cf. `is_over`). Le SAE garde un véhicule sur sa course achevée bien après
            //    son terminus ; le balayage de fin de relevé la lui retire ;
            //  - une course de sa voiture qui précède la sienne, et dont l'arrivée est passée. Au terminus, le
            //    flux porte la course qu'il vient d'achever à côté de celle qu'il entame, et sort parfois la
            //    première : le bus y revenait par intermittence, jusqu'à vingt minutes après être reparti.
            if self.times(round).is_over(&claimed, now) {
                tally.finished_runs += 1;
                self.refresh_position(sighting, round, tally);
                return;
            }
            let label = format!("{vehicle_id:<4}  {route_id:<10} {direction_id}");
            let confirmed = match self.rule_on_block(&claimed, &label, &sighting, &destination_name, round, tally) {
                BlockRuling::Taken(confirmed) => confirmed,
                BlockRuling::Own(own) => {
                    departs_at = self.times(round).departure(&own);
                    run = Some(own);
                    None
                }
                BlockRuling::Dismissed => {
                    self.refresh_position(sighting, round, tally);
                    return;
                }
            };
            let taken = run.as_ref().unwrap_or(&claimed);
            if !self.take_run(taken, &vehicle_id, &label, confirmed, round) {
                tally.held_by_other += 1;
                self.refresh_known(sighting, round, tally);
                return;
            }
        }
        let trip_id = run.as_ref().map_or(trip_id, |run| run.trip_id.clone());

        // La source annonce bien un quai et un rang, mais on ne les lit plus : ils sont recalculés ici
        // comme ils le sont pour un véhicule qu'on ne sait pas vérifier, d'après la seule position.
        // En route vers le départ de sa mise en ligne, le véhicule n'est pas encore sur son tracé : il approche
        // de son premier arrêt.
        let located = self.locate_on(&vehicle_id, &trip_id, &sighting.position, round, tally);
        let location = located.or_else(|| {
            pull_out.as_ref()?;
            let first = gtfs.trip_stop_sequences.get(&trip_id)?.first()?;
            Some(VehicleLocation {
                current_stop_sequence: Some(first.stop_sequence),
                stop_id: first.stop_id.clone(),
                current_status: VehicleStopStatus::IncomingAt as i32,
            })
        });

        tally.published += 1;
        tally.confirmed.insert(vehicle_id.clone());
        if let Some(run) = &run {
            self.last_runs.insert(vehicle_id.clone(), run.clone());
        }
        let stop_id = location.as_ref().map(|location| {
            let context = StopContext {
                route_id: Some(&route_id),
                direction_id: Some(published_direction_id),
                trip_id: Some(&trip_id),
                stop_sequence: location.current_stop_sequence,
            };
            canonical_stop_id(gtfs, &location.stop_id, context)
        });
        let entity = VehiclePosition {
            trip: Some(TripDescriptor {
                trip_id: Some(trip_id.to_string()),
                route_id: Some(route_id.to_string()),
                direction_id: Some(published_direction_id as u32),
                start_time: start_time_of(gtfs, &trip_id),
                start_date: run.as_ref().map(|run| run.date.to_string()),
                schedule_relationship: Some(TripScheduleRelationship::Scheduled as i32),
                ..Default::default()
            }),
            vehicle: Some(VehicleDescriptor { id: Some(format!("TCAR:{vehicle_id}")), ..Default::default() }),
            position: Some(sighting.position),
            current_stop_sequence: location
                .as_ref()
                .and_then(|location| location.current_stop_sequence)
                .map(|sequence| sequence as u32),
            stop_id,
            current_status: location.as_ref().map(|location| location.current_status),
            timestamp: Some(timestamp as u64),
            occupancy_status,
            ..Default::default()
        };
        self.registry.publish(&vehicle_id, entity, timestamp, departs_at);
        self.line_locks.lock(&vehicle_id, &route_id, now);
        if let (Some(_), Some(run)) = (&pull_out, &run) {
            self.pull_outs.insert(vehicle_id.clone(), run.clone());
        }

        println!(
            "\t⛛ {vehicle_id:<4}  {route_id:<10} {published_direction_id} ({}{}{}) — {}",
            match verified_by {
                VerifiedBy::Feed => "feed",
                VerifiedBy::Destination => "destination",
                VerifiedBy::Both => "both",
            },
            if relayed.is_none() { "" } else { ", relayed" },
            describe_stillness(still, departs_at, now),
            self.describe_location(location.as_ref()),
        );

        if let Some(run) = run.filter(|_| relayed.is_none())
            && let Some(next) = self.detour_terminus_relay(&vehicle_id, &run, location.as_ref(), round)
        {
            println!(
                "\t↻ {vehicle_id:<4}  {route_id:<10} — au terminus de déviation de la course {trip_id} : relève sur la course {}.",
                next.trip_id
            );
            self.detour_relays.insert(vehicle_id, DetourRelay { from: run, to: next });
        }
    }

    fn times<'a>(&'a self, round: &'a Round) -> RunTimes<'a> {
        RunTimes {
            gtfs: &round.gtfs,
            trip_updates: &self.trip_updates,
            departures: &self.trip_departures,
            days: &round.days,
        }
    }

    /// La course que le registre connaît au véhicule.
    fn current_run(&self, vehicle_id: &str) -> Option<ServiceRun> {
        self.registry.run(vehicle_id).map(|(trip_id, date)| ServiceRun { trip_id: trip_id.into(), date: date.into() })
    }

    /// Situe le véhicule sur la course indiquée, en comptant les échecs pour la ligne de synthèse.
    fn locate_on(
        &mut self,
        vehicle_id: &Id,
        trip_id: &str,
        position: &Position,
        round: &Round,
        tally: &mut Tally,
    ) -> Option<VehicleLocation> {
        let location =
            self.locator.locate(&round.gtfs, &self.disruptions.itineraries, vehicle_id, trip_id, position, round.now);
        if location.is_none() {
            tally.unlocated += 1;
        }
        location
    }

    /// Rafraîchit la seule position du véhicule, et le situe sur la course que le registre lui connaît. Rien à
    /// projeter s'il a été publié sans course (haut-le-pied). Faux s'il n'a jamais été publié : il n'y a rien
    /// à rafraîchir.
    fn refresh_position(&mut self, sighting: Sighting, round: &Round, tally: &mut Tally) -> bool {
        let Sighting { vehicle_id, position, timestamp, occupancy_status } = sighting;
        let trip_id = self.registry.trip(&vehicle_id).map(Id::from);
        let location = trip_id.and_then(|trip_id| self.locate_on(&vehicle_id, &trip_id, &position, round, tally));
        let refreshed = self.registry.refresh(&vehicle_id, position, timestamp, occupancy_status, location);
        if refreshed {
            tally.refreshed += 1;
        }
        refreshed
    }

    /// Comme [`Producer::refresh_position`], en comptant les véhicules jamais publiés.
    fn refresh_known(&mut self, sighting: Sighting, round: &Round, tally: &mut Tally) {
        if !self.refresh_position(sighting, round, tally) {
            tally.unknown_vehicles += 1;
        }
    }

    /// La course sur laquelle recaler un véhicule dont la destination dément la course annoncée, `rejected`.
    /// `None` : l'annonce est à écarter — rien ne lui convient, ou celle qu'on lui publie dessert le bon quai.
    fn rescue(
        &self,
        record: &VehicleRecord,
        rejected: &str,
        route_id: &str,
        destination_name: &str,
        round: &Round,
    ) -> Option<ServiceRun> {
        let vehicle_id = &record.vehicle_id;
        let meta = round.gtfs.trips.get(rejected)?;
        let fits = |candidate: &ServiceRun| {
            let same_line = round.gtfs.trips.get(&candidate.trip_id).is_some_and(|candidate| {
                candidate.route_id == meta.route_id && candidate.direction_id == meta.direction_id
            });
            same_line
                && !round.contradicts(&candidate.trip_id, destination_name)
                && !self.times(round).is_over(candidate, round.now)
        };

        let monitored = self.journeys.as_ref().and_then(|journeys| journeys.get(vehicle_id));
        let lent = record.alternatives.iter().map(|alternative| (&alternative.trip_id, alternative.legacy));
        let rescued = lent
            .chain(monitored.map(|journey| (&journey.trip_id, false)))
            .filter_map(|(trip_id, legacy)| round.resolve(trip_id, legacy))
            .find(|candidate| fits(candidate));
        if let Some(rescued) = rescued {
            eprintln!(
                "\t⑂ {vehicle_id:<4}  {route_id:<10} — course {rejected} qui ne dessert pas le quai de \"{destination_name}\" : la source lui prête aussi {}, retenue.",
                rescued.trip_id
            );
            return Some(rescued);
        }

        // Celle qu'on lui publie dessert le bon quai : l'annonce est écartée plus bas, la course gardée.
        if self.current_run(vehicle_id).is_some_and(|current| fits(&current)) {
            return None;
        }

        let (recalibrated, delay) = self.recalibrate_on_destination(
            vehicle_id,
            (&meta.route_id, meta.direction_id),
            destination_name,
            &record.position,
            round,
        )?;
        eprintln!(
            "\t⌖ {vehicle_id:<4}  {route_id:<10} — course {rejected} qui ne dessert pas le quai de \"{destination_name}\" : recalé sur {}, {} sur l'horaire.",
            recalibrated.trip_id,
            describe_delay(delay)
        );
        Some(recalibrated)
    }

    /// La position qu'on retient du relevé : la sienne, ou celle où l'on avait laissé le véhicule s'il se
    /// contredit (cf. [`strayed_from_origin`]).
    fn observed_position(
        &mut self,
        record: &VehicleRecord,
        trip_id: &str,
        relayed: bool,
        gtfs: &StaticGtfs,
        tally: &mut Tally,
    ) -> Position {
        let vehicle_id = &record.vehicle_id;
        let last = self.registry.entity(vehicle_id).and_then(|entity| entity.position.as_ref());
        // Le rang qu'annonce la source se rapporte à la course achevée, et non à la course de relève.
        let strayed = last.filter(|last| {
            record.source == PositionSource::Cityway
                && !relayed
                && strayed_from_origin(gtfs, trip_id, record.current_stop_sequence, &record.position, last)
        });
        let Some(last) = strayed else {
            self.undeparted_snapshots.remove(vehicle_id);
            return record.position;
        };

        let at = coordinates_of(&record.position);
        let signature = format!("{},{},{}", at.latitude, at.longitude, record.position.bearing.unwrap_or(0.0));
        if self.undeparted_snapshots.get(vehicle_id).is_some_and(|snapshot| *snapshot != signature) {
            self.undeparted_snapshots.remove(vehicle_id);
            return record.position;
        }
        self.undeparted_snapshots.insert(vehicle_id.clone(), signature);
        tally.undeparted += 1;
        *last
    }

    /// Un bus reste sur sa voiture : dit ce qu'il faut faire de la course `claimed` que la source lui annonce.
    fn rule_on_block(
        &mut self,
        claimed: &ServiceRun,
        label: &str,
        sighting: &Sighting,
        destination_name: &str,
        round: &Round,
        tally: &mut Tally,
    ) -> BlockRuling {
        let now = round.now;
        let vehicle_id = &sighting.vehicle_id;
        let current = self.current_run(vehicle_id);
        if current.as_ref().is_some_and(|current| self.times(round).precedes_finished(claimed, current, now)) {
            tally.regressions += 1;
            return BlockRuling::Dismissed;
        }

        // Ce que la source annonce, avant tout jugement sur la voiture : un titulaire que le SAE a mis
        // sur une autre course ne réclame plus la sienne, même si on ne l'y croit pas encore. Le
        // 2026-12-12 sur le T3, le 6409 immobilisé à Durécu-Lavoisier sur la course de la 01, remplacé
        // par le 6237 de la 13 : le SAE a passé le 6409 sur la 13 à 17:06, mais l'annonce, écartée
        // comme changement de voiture à quai, n'était jamais retenue ; le 6409 passait pour réclamer
        // toujours la course de la 01, et le 6237, parti avec, n'y a été publié qu'à 17:16.
        self.announced_runs.insert(vehicle_id.clone(), run_key(claimed));

        let current_voiture = current.as_ref().and_then(|current| round.voiture(current));
        let claimed_voiture = round.voiture(claimed);
        // Une course que la destination dément ne lie le véhicule à rien : il n'a jamais été sur cette
        // voiture-là, et la course annoncée — qui, elle, dessert sa branche — passe sans attendre.
        let astray = current.as_ref().is_some_and(|current| round.contradicts(&current.trip_id, destination_name));

        // Arrivé au bout de sa course, le véhicule qui patiente au quai d'où sa voiture repart attend le
        // départ de celle-ci, et non celui d'une autre que le SAE lui prête à quai : on le publie sur la
        // course suivante de sa voiture, et la permutation ne passe que s'il part avec, et que le SAE la
        // lui tient après le départ (cf. `ORIGIN_RADIUS`, `DEPARTURE_CONFIRMATION`). Il en va
        // de même une fois sa course finie, quand elle ne le lie plus à sa voiture (cf.
        // `RUN_OVER_MARGIN`) : c'est la dernière qu'on lui a publiée qui dit laquelle il attend.
        //
        // Le métro à Boulingrin : mesuré le 2026-12-05 de 17:37 à 19:07, le SAE donne à la rame arrivée
        // au quai B le départ suivant du quai C, celui d'une autre voiture, cinq minutes après le sien,
        // et ne la remet sur sa voiture que 40 à 60 s après son départ. On la publiait à quai sur sa
        // course d'arrivée, puis sur le départ de l'autre voiture, cru au départ, puis cinq minutes en
        // route sur celui-ci, le temps de croire le retour du SAE sur la sienne (cf.
        // `BLOCK_CHANGE_CONFIRMATION`) : 844, 845, 857, 841, 848, 842, 840, chaque rame arrivée en
        // retard. Le départ ainsi pris à une autre rame lui manquait aussi : perdue par le SAE au quai C,
        // elle ne pouvait y être relevée (cf. `hand_over_at_terminus`) tant que la première le tenait.
        // Pas davantage sur la course de sa voiture si elle part sur l'autre branche que sa destination.
        if let Some(claimed_voiture) = claimed_voiture.as_ref().filter(|_| claimed_voiture != current_voiture) {
            let last = current.as_ref().or_else(|| self.last_runs.get(vehicle_id));
            let own = last
                .and_then(|last| self.voiture_continuation(vehicle_id, claimed, last, &sighting.position, round))
                .filter(|own| !round.contradicts(&own.trip_id, destination_name));
            if let Some(own) = own {
                tally.kept_on_voiture += 1;
                eprintln!(
                    "\t✘ {label} — voiture {} → {claimed_voiture} (course {}) annoncée à quai : on attend le départ sur {}.",
                    round.voiture(&own).unwrap_or_default(),
                    claimed.trip_id,
                    own.trip_id,
                );
                // Comme si la source l'y avait annoncé à quai : parti avec la course de l'autre voiture, il y
                // passe dès que le SAE la lui a tenue `DEPARTURE_CONFIRMATION`.
                let change = BlockChange {
                    voiture: claimed_voiture.clone(),
                    since: now,
                    seen_at_origin: true,
                    departed_at: None,
                };
                self.block_changes.insert(vehicle_id.clone(), change);
                return BlockRuling::Own(own);
            }
        }

        let bound = current
            .as_ref()
            .filter(|current| !astray && !self.times(round).is_over(current, now))
            .and_then(|_| current_voiture.clone().zip(claimed_voiture.clone()))
            .filter(|(current, claimed)| current != claimed);
        let Some((current_voiture, claimed_voiture)) = bound else {
            self.block_changes.remove(vehicle_id);
            if let Some(current) = current.filter(|_| astray && current_voiture != claimed_voiture) {
                println!(
                    "\t⇄ {label} — change de voiture, course {} qui ne dessert pas le quai de \"{destination_name}\" : {} → {}.",
                    current.trip_id,
                    current_voiture.as_deref().unwrap_or("?"),
                    claimed_voiture.as_deref().unwrap_or("?"),
                );
            }
            return BlockRuling::Taken(None);
        };

        // Loin de son terminus de départ, le véhicule roule : la course d'une autre voiture qui ne part
        // que dans plus de `PREMATURE_CLAIM_LEAD` n'est pas la sienne. L'annonce n'est pas
        // comptée, et ne le sera pas davantage à l'approche de ce départ.
        let at_origin = is_at_origin(&round.gtfs, &claimed.trip_id, &sighting.position);
        let lead = self.times(round).scheduled_departure(claimed).map(|departure| departure - now);
        if let Some(lead) = lead.filter(|lead| !at_origin && *lead > PREMATURE_CLAIM_LEAD) {
            self.block_changes.remove(vehicle_id);
            tally.changing_block += 1;
            tally.premature_claims += 1;
            eprintln!(
                "\t✘ {label} — voiture {current_voiture} → {claimed_voiture} (course {}) annoncée en route, {} min avant son départ : ignorée.",
                claimed.trip_id,
                minutes(lead)
            );
            return BlockRuling::Dismissed;
        }

        let pending = self.block_changes.get(vehicle_id).filter(|change| change.voiture == claimed_voiture);
        let since = pending.map_or(now, |pending| pending.since);

        // Annoncée au premier arrêt de la course, puis tenue au départ : c'est la régulation qui a
        // permuté les deux bus, on la croit sans attendre la confirmation au long cours (cf.
        // `ORIGIN_RADIUS`). L'annonce faite à quai ne suffit pas — le SAE peut encore se
        // raviser tant que le bus patiente —, seul compte qu'il soit physiquement parti avec, et
        // qu'elle lui soit tenue un moment ensuite : le SAE ne se reprend parfois qu'en route (cf.
        // `DEPARTURE_CONFIRMATION`). Pour la même raison, la confirmation au long cours
        // n'aboutit jamais à quai : un bus qui patiente n'a encore rien prouvé.
        let seen_at_origin = at_origin || pending.is_some_and(|pending| pending.seen_at_origin);
        let departed_at =
            (seen_at_origin && !at_origin).then(|| pending.and_then(|pending| pending.departed_at).unwrap_or(now));
        let departed = departed_at.is_some_and(|departed_at| now - departed_at >= DEPARTURE_CONFIRMATION);
        let change = BlockChange { voiture: claimed_voiture.clone(), since, seen_at_origin, departed_at };
        self.block_changes.insert(vehicle_id.clone(), change);

        // Une permutation a besoin d'une contrepartie : la voiture annoncée avait un bus, ou celle que
        // le véhicule quitte en a retrouvé un. Sans l'une ni l'autre, la voiture annoncée ne roule pas,
        // et le SAE donne au bus en retard le départ voisin de celle-ci, au même terminus : il l'y
        // laisse 5 à 15 minutes, puis le rend à sa voiture (cf. `VOITURE_CREW_MEMORY`). Le
        // changement attend donc que la voiture quittée soit reprise par un autre, ou que sa course
        // soit finie et ne le lie plus. L'annonce reste comptée d'ici là : une relève qui se confirme
        // passe aussitôt.
        let uncovered = !self.has_crew(&claimed_voiture, None) && !self.has_crew(&current_voiture, Some(vehicle_id));
        if uncovered || at_origin || (!departed && now - since < BLOCK_CHANGE_CONFIRMATION) {
            tally.changing_block += 1;
            if uncovered {
                tally.unmanned_voiture_claims += 1;
            }
            let state = match departed_at {
                _ if at_origin => ", à quai au terminus".to_owned(),
                Some(departed_at) => format!(", tenue depuis le départ il y a {} s", now - departed_at),
                None => String::new(),
            };
            eprintln!(
                "\t✘ {label} — voiture {current_voiture} → {claimed_voiture} (course {}) annoncée depuis {} min{state}{}.",
                claimed.trip_id,
                minutes(now - since),
                if uncovered { ", vers une voiture qui ne roule pas, sans relève de la sienne" } else { "" },
            );
            return BlockRuling::Dismissed;
        }

        // L'annonce reste comptée tant que la course n'a pas changé de main : tenue par un autre
        // (ci-dessous), elle passera dès qu'il la lâche, sans repartir pour un délai de confirmation.
        BlockRuling::Taken(Some(ConfirmedBlockChange { from: current_voiture, to: claimed_voiture, departed }))
    }

    // Le SAE prête volontiers à un véhicule la course d'un autre qui la tient toujours : un bus en
    // retard se voit attribuer celle du bus qui le rattrape, et les deux la réclament ensemble — le
    // flux, qui n'en publie qu'une entité, sort l'un ou l'autre au gré des relevés. La relayer
    // mettrait deux véhicules sur une course, et aucun sur celle que le premier assure vraiment.
    //
    // Le véhicule déjà publié sur la course la garde donc tant qu'il la réclame encore, et
    // l'arrivant n'en voit que sa position rafraîchie, sur la course qu'on lui connaissait. Elle ne
    // change de main que si son titulaire sort du feed, ou si la source lui en a prêté une autre :
    // une permutation de services décidée par la régulation passe ainsi en deux relevés. L'ancien
    // titulaire perd alors la course sur-le-champ, et reste publié sans course jusqu'à ce que la
    // sienne lui soit confirmée : une course n'a jamais deux véhicules. Un titulaire dont on ignore
    // ce qu'il réclame — publié avant un redémarrage — la garde.
    /// Donne la course au véhicule. Faux si un autre, qui la réclame encore, la tient.
    fn take_run(
        &mut self,
        run: &ServiceRun,
        vehicle_id: &Id,
        label: &str,
        confirmed: Option<ConfirmedBlockChange>,
        round: &Round,
    ) -> bool {
        // Comparée à ce que la source annonce au titulaire (cf. `announced_runs`), et non à la course de
        // sa voiture qu'on lui garde à quai : si elle annonce à un autre véhicule la course qu'on garde
        // à celui-ci, c'est que la régulation les a permutés, et l'autre la reprend aussitôt.
        let claimed = run_key(run);
        let trip_id = &run.trip_id;
        let holder = self.registry.holder_of(trip_id, &run.date, vehicle_id, round.now).cloned();
        // Un titulaire que sa destination envoie sur l'autre branche n'a pas cette course, quoi qu'il réclame.
        let holder = holder.map(|holder| {
            let astray = round.contradicts(trip_id, self.fresh_destination(&holder, round.now));
            (holder, astray)
        });

        if let Some((holder, false)) = &holder
            && self.announced_runs.get(holder).is_none_or(|announced| *announced == claimed)
        {
            let change = confirmed.map_or_else(String::new, |change| {
                format!(", changement de voiture {} → {} confirmé", change.from, change.to)
            });
            eprintln!("\t✘ {label} — course {trip_id} tenue par {holder}{change}.");
            return false;
        }

        if let Some(change) = confirmed {
            self.block_changes.remove(vehicle_id);
            println!(
                "\t⇄ {label} — change de voiture{} : {} → {}.",
                if change.departed { " au départ du terminus" } else { "" },
                change.from,
                change.to
            );
        }

        if let Some((holder, astray)) = holder {
            self.registry.release(&holder);
            println!(
                "\t⇄ {label} — reprend la course {trip_id} à {holder}, {}.",
                if astray { "dont la destination la dément" } else { "qui en réclame une autre" }
            );
        }
        true
    }

    // Le SAE perd les rames à quai à Boulingrin, et ne les retrouve qu'une fois reparties : on les bascule
    // nous-mêmes sur la course suivante de leur voiture, qui les y attend (cf. `hand_over_at_terminus`).
    // Seul compte le silence de la source : le relevé qu'elle republie tel quel, sur la course achevée,
    // passe la vérification comme un autre tant qu'il n'a pas `VEHICLE_STALENESS`.
    //
    // Le véhicule basculé reste dans le feed au moins jusqu'à l'arrivée de sa nouvelle course, que la
    // source le retrouve ou non en route : le métro qui part vers Technopôle ne lui réapparaît qu'un
    // quart d'heure plus loin. L'arrivée suit les trip updates, d'où la garde reprise à chaque relevé.
    fn hand_over_silent_vehicles(&mut self, round: &Round, tally: &mut Tally) {
        let now = round.now;
        for assignment in self.registry.assignments(now) {
            let vehicle_id = &assignment.vehicle_id;
            let run = ServiceRun { trip_id: assignment.trip_id, date: assignment.date };
            if self.handovers.contains_key(vehicle_id) {
                self.hold_until_arrival(vehicle_id, &run, round);
                continue;
            }
            let silent_since = self.source_seen_at.get(vehicle_id).copied();
            let Some(seen_at) = silent_since.filter(|seen_at| now - seen_at >= HANDOVER_SILENCE) else { continue };
            let Some((next, entity)) = self.hand_over_at_terminus(vehicle_id, &run, round) else { continue };

            self.handovers.insert(vehicle_id.clone(), seen_at);
            // La course lui revient comme s'il la réclamait : un autre que le SAE y mettrait à quai ne la lui
            // prend pas sur une annonce fugace (cf. `holder_of`).
            self.announced_runs.insert(vehicle_id.clone(), run_key(&next));
            self.last_runs.insert(vehicle_id.clone(), next.clone());
            let route_id = entity.trip.as_ref().and_then(|trip| trip.route_id.clone()).unwrap_or_default();
            let departs_at = self.times(round).departure(&next);
            self.registry.publish(vehicle_id, entity, assignment.moved_at, departs_at);
            self.hold_until_arrival(vehicle_id, &next, round);
            tally.handed_over += 1;
            println!(
                "\t↻ {vehicle_id:<4}  {route_id:<10} — muet depuis {} min au terminus de la course {} : relève sur la course {}.",
                minutes(now - seen_at),
                run.trip_id,
                next.trip_id
            );
        }
    }

    /// Garde le véhicule dans le feed jusqu'à l'arrivée de la course.
    fn hold_until_arrival(&mut self, vehicle_id: &str, run: &ServiceRun, round: &Round) {
        if let Some(arrival) = self.times(round).arrival(run) {
            self.registry.hold_until(vehicle_id, arrival);
        }
    }

    // Rattaché à sa mise en ligne d'après sa girouette, le véhicule garde sa course jusqu'à son arrivée,
    // que la source le perde ou non en route : passé Avenue de Caen, le SAE perd souvent le métro qui
    // gagne Europe, et ne le retrouve qu'à Technopôle (cf. `PULL_OUT_DESTINATIONS`). Sans quoi le
    // départ partirait non honoré, et les suivantes de sa voiture avec lui. La garde est reprise à chaque
    // relevé : une publication la lève.
    fn hold_pull_outs(&mut self, round: &Round) {
        let registry = &self.registry;
        self.pull_outs.retain(|vehicle_id, pulled| registry.run(vehicle_id) == Some((&*pulled.trip_id, &*pulled.date)));
        for (vehicle_id, pulled) in self.pull_outs.clone() {
            self.hold_until_arrival(&vehicle_id, &pulled, round);
        }
    }

    // Ce que les règles du relevé ne voient pas, faute d'annonce à juger : un véhicule ne garde pas une
    // course finie, ni une qu'il ne suit plus — loin de son tracé depuis `OFF_ROUTE_LIMIT` sans que
    // la source la lui confirme —, et une course n'a jamais deux véhicules (cf. `dedupe`). Il sort alors
    // sans course, jusqu'à ce que la source lui en confirme une.
    fn drop_runs(&mut self, round: &Round, tally: &mut Tally) {
        let now = round.now;
        for assignment in self.registry.assignments(now) {
            let vehicle_id = &assignment.vehicle_id;
            if tally.relayed.contains(vehicle_id) {
                continue;
            }
            let run = ServiceRun { trip_id: assignment.trip_id, date: assignment.date };
            let trip_id = &run.trip_id;
            let confirmed = tally.confirmed.contains(vehicle_id);
            let over = self.times(round).is_over(&run, now);
            let last_on_route = self.locator.located_at(vehicle_id, trip_id).unwrap_or(assignment.assigned_at);
            // La mise en ligne commence loin de son tracé, et le SAE perd le véhicule en route : seule son
            // arrivée la lui retire.
            let pulled_out = self.pull_outs.get(vehicle_id).is_some_and(|pulled| pulled.trip_id == *trip_id);
            let off_route = !pulled_out
                && !confirmed
                && has_route(&round.gtfs, &self.disruptions.itineraries, trip_id, now)
                && assignment.moved_at - last_on_route > OFF_ROUTE_LIMIT;
            // Le véhicule qu'on n'a pas vu ce tour-ci — relevé figé, relève au terminus — garde une course que
            // sa destination dément : on la lui retire aussi (cf. `DESTINATION_STOPS`).
            let destination_name = self.fresh_destination(vehicle_id, now);
            let astray = !confirmed && round.contradicts(trip_id, destination_name);

            let why = match () {
                _ if over => "finie".to_owned(),
                _ if off_route => {
                    format!("hors tracé depuis {} min", minutes(assignment.moved_at - last_on_route))
                }
                _ if astray => format!("qui ne dessert pas le quai de \"{destination_name}\""),
                _ => continue,
            };
            self.registry.release(vehicle_id);
            tally.dropped += 1;
            println!("\t⊘ {vehicle_id:<4}  course {trip_id} retirée : {why}.");
        }
        for released in self.registry.dedupe(now, &tally.relayed) {
            tally.dropped += 1;
            println!(
                "\t⊘ {:<4}  course {} retirée : reprise par {}.",
                released.vehicle_id, released.trip_id, released.kept_by
            );
        }
    }

    /// Fait suivre ce qui se publie au constat des courses non honorées, à l'historique des voitures et à la
    /// timeline des véhicules. Rend le nombre de positions que celle-ci a écrites, et en combien de temps.
    fn record_published(&mut self, round: &Round) -> (usize, std::time::Duration) {
        let Round { gtfs, days, now } = round;
        // Une course que le feed publie avec un véhicule a son véhicule (cf. `MissedTrips`) : on la lit
        // dans ce qui sort, toutes corrections faites — exemplaire du jour, ligne confirmée, mouvement
        // constaté, retour au dépôt écarté —, et non dans ce que la source raconte, qui prête volontiers à un
        // véhicule la course d'une autre ligne. Un véhicule dont seule la position est rafraîchie garde la
        // course déjà publiée. Celui qu'on situe en route vers le dernier arrêt, ou à quai, l'a finie.
        for (_, entity) in self.registry.publishable(*now) {
            let Some(run) = dated_run(entity) else { continue };
            let terminus = gtfs.trip_stop_sequences.get(&run.trip_id).and_then(|schedule| schedule.last());
            let at_terminus = terminus
                .zip(entity.current_stop_sequence)
                .is_some_and(|(terminus, sequence)| i64::from(sequence) >= terminus.stop_sequence);
            self.missed_trips.observe_vehicle(&run, at_terminus, *now);
        }

        // L'historique les lit au même endroit, et pour la même raison : c'est le véhicule publié qui a
        // réalisé la course, pas celui que la source lui prête. Les réseaux relayés s'y ajoutent tels qu'on
        // les publie ; leur flux ne nomme pas la journée de service, on la déduit comme pour TCAR (cf.
        // `resolve_service_run`).
        let undated = |entity: &VehiclePosition| {
            let trip_id = entity.trip.as_ref().and_then(announced_trip)?;
            resolve_service_run(gtfs, days, trip_id, *now)
        };
        let home = self.registry.publishable(*now).map(|(_, entity)| (entity, dated_run(entity)));
        let relayed = self.relayed_networks.vehicle_positions(*now).map(|(_, entity)| (entity, undated(entity)));
        let observations: Vec<VehicleObservation> =
            home.chain(relayed).filter_map(|(entity, run)| observation_of(entity, run?)).collect();
        self.history.observe_vehicles(gtfs, &observations, *now);

        // La timeline des véhicules retient exactement ce que sert `/vehicle-positions`, tous réseaux
        // confondus (cf. `published_positions`) : les positions de sortie, toutes corrections faites, véhicules
        // sans course compris — haut-le-pied, position seule rafraîchie (cf. `VehicleTimeline`).
        let published = self.published_positions(&ALL_NETWORKS).into_iter().map(|(_, entity)| {
            let run = dated_run(&entity).or_else(|| undated(&entity));
            (entity, run)
        });
        let records = self.timeline_records_of(published.collect(), round);
        self.vehicle_timeline.record(records, *now)
    }

    /// Réécrit sur disque ce qu'un redémarrage doit retrouver (cf. [`crate::state_cache::load_state`]).
    fn persist(&self, now: i64) {
        let state = ProducerState {
            saved_at: now,
            movements: self.movement_tracker.snapshot(),
            vehicles: self.registry.snapshot(),
            line_locks: self.line_locks.snapshot(),
            locations: self.locator.snapshot(),
            stop_times: self.stop_time_memory.snapshot(),
            missed_trips: self.missed_trips.snapshot(),
            freshest_sae_records: &self.freshest_sae_record,
        };
        save_state(STATE_CACHE_PATH, &state);
    }

    /// La course sur laquelle recaler un véhicule dont la destination dément la course annoncée (cf.
    /// `DESTINATION_STOPS`) : parmi celles de la ligne et du sens qui desservent le quai qu'elle
    /// impose, celle dont l'horaire théorique, à l'endroit où le véhicule se projette sur son tracé, est le
    /// plus proche de maintenant — un retard pesant moitié moins qu'une avance, le cas étant bien plus
    /// courant. Il faut que l'écart reste dans `DESTINATION_RECALIBRATION`, que la course ne soit
    /// pas finie, et qu'aucun autre véhicule ne la tienne, sauf à ce que sa propre destination la dément.
    ///
    /// `None` quand aucune ne convient : rien ne dit alors laquelle il assure.
    fn recalibrate_on_destination(
        &self,
        vehicle_id: &str,
        (route_id, direction_id): (&Id, i64),
        destination_name: &str,
        position: &Position,
        round: &Round,
    ) -> Option<(ServiceRun, f64)> {
        let Round { gtfs, now, .. } = round;
        let required = destination_stop(route_id, direction_id, destination_name)?;

        let mut best: Option<(ServiceRun, f64, f64)> = None;
        for (day, trip_id) in round.runs() {
            let Some(meta) = gtfs.trips.get(trip_id) else { continue };
            if meta.route_id != *route_id || meta.direction_id != direction_id {
                continue;
            }
            let Some(stops) = gtfs.trip_stop_sequences.get(trip_id) else { continue };
            let departure = gtfs.trip_departures.get(trip_id);
            let Some((departure, arrival)) = departure.zip(gtfs.trip_arrivals.get(trip_id)) else { continue };
            if !stops.stop_ids().iter().any(|stop_id| **stop_id == *required) {
                continue;
            }
            // Grossièrement d'abord : bien des courses du jour sont loin de maintenant.
            if *now < day.midnight + departure - HANDOVER_MAX_LAYOVER
                || *now > day.midnight + arrival + DESTINATION_RECALIBRATION_LATE
            {
                continue;
            }

            let Some(shape) = gtfs.shapes.get(&meta.shape_id) else { continue };
            let projection = project_on_shape(shape, coordinates_of(position), None);
            let Some(projection) = projection.filter(|projection| projection.offset <= MAX_SHAPE_OFFSET) else {
                continue;
            };

            let Some(scheduled) = scheduled_at(&stops, projection.distance) else { continue };
            let delay = (now - day.midnight) as f64 - scheduled;
            let origin = stops.first().map_or(0.0, |stop| stop.distance);
            let at_origin = projection.distance <= origin + STOPPED_AT_RADIUS;
            let allowed_advance = if at_origin { HANDOVER_MAX_LAYOVER } else { DESTINATION_RECALIBRATION_EARLY };
            if delay > DESTINATION_RECALIBRATION_LATE as f64 || -delay > allowed_advance as f64 {
                continue;
            }

            let run = ServiceRun { trip_id: trip_id.clone(), date: day.date.clone() };
            if self.times(round).is_over(&run, *now) {
                continue;
            }
            let holder = self.registry.holder_of(trip_id, &day.date, vehicle_id, *now);
            if holder.is_some_and(|holder| !round.contradicts(trip_id, self.fresh_destination(holder, *now))) {
                continue;
            }

            let score = if delay >= 0.0 { delay } else { -2.0 * delay };
            if best.as_ref().is_none_or(|(_, _, known)| score < *known) {
                best = Some((run, delay, score));
            }
        }
        best.map(|(run, delay, _)| (run, delay))
    }

    /// La course de mise en ligne d'un véhicule auquel la source annonce `announced` (cf.
    /// `PULL_OUT_DESTINATIONS`), et si on la lui avait déjà attribuée. `None` quand l'annonce ne
    /// relève pas d'une mise en ligne, ou qu'aucun départ ne convient.
    ///
    ///  - Déjà rattaché, sa course pas encore finie : il la garde contre toute annonce de l'autre sens, que
    ///    sa girouette soit encore celle de la mise en ligne ou qu'on l'ignore ce relevé-ci — l'instantané
    ///    SIRI, rechargé toutes les cinq minutes, n'a pas toujours le véhicule. Une autre girouette, celle
    ///    de la course suivante au terminus, le rend aux règles ordinaires.
    ///  - Sinon, sa girouette doit être celle d'une mise en ligne, et l'annonce dans l'autre sens : il est
    ///    rattaché au départ que personne ne tient, de la ligne et du premier arrêt de la mise en ligne,
    ///    dans la fenêtre `PULL_OUT_ATTACHMENT` — le plus proche s'il y en a plusieurs.
    fn pull_out_attachment(
        &self,
        vehicle_id: &str,
        announced: &ServiceRun,
        destination_name: &str,
        round: &Round,
    ) -> Option<PullOut> {
        let Round { gtfs, now, .. } = round;
        let meta = gtfs.trips.get(&announced.trip_id)?;

        let attached = self.pull_outs.get(vehicle_id).filter(|attached| {
            self.registry.run(vehicle_id) == Some((&*attached.trip_id, &*attached.date))
                && self.times(round).arrival(attached).is_some_and(|arrival| *now < arrival)
        });
        if let Some(attached) = attached {
            // La course suivante de sa voiture, que le SAE lui rend au terminus, n'est pas une annonce à
            // écarter : elle suit les règles ordinaires.
            if round.voiture(announced) == round.voiture(attached) {
                return None;
            }
            let attached_meta = gtfs.trips.get(&attached.trip_id);
            let attached_route = attached_meta.map_or("", |meta| &*meta.route_id);
            let still_pulling_out =
                destination_name.is_empty() || pull_out_destination(attached_route, destination_name).is_some();
            let other_way = attached_meta.map(|meta| meta.direction_id) != Some(meta.direction_id);
            return (still_pulling_out && other_way).then(|| PullOut { run: attached.clone(), kept: true });
        }

        let pull_out = pull_out_destination(&meta.route_id, destination_name)?;
        if pull_out.direction_id == meta.direction_id {
            return None;
        }

        let mut best: Option<(ServiceRun, i64)> = None;
        for (day, trip_id) in round.runs() {
            let Some(candidate) = gtfs.trips.get(trip_id) else { continue };
            if candidate.route_id != meta.route_id || candidate.direction_id != pull_out.direction_id {
                continue;
            }
            let origin = gtfs.trip_stop_sequences.get(trip_id).and_then(|schedule| schedule.first());
            if origin.is_none_or(|origin| **origin.stop_id != *pull_out.origin_stop_id) {
                continue;
            }

            let Some(scheduled) = gtfs.trip_departures.get(trip_id) else { continue };
            let departure = day.midnight + scheduled;
            if departure < now - PULL_OUT_ATTACHMENT_LATE || departure > now + PULL_OUT_ATTACHMENT_LEAD {
                continue;
            }
            if best.as_ref().is_some_and(|(_, known)| departure >= *known) {
                continue;
            }

            let run = ServiceRun { trip_id: trip_id.clone(), date: day.date.clone() };
            if self.times(round).is_over(&run, *now)
                || self.registry.holder_of(trip_id, &day.date, vehicle_id, *now).is_some()
            {
                continue;
            }
            best = Some((run, departure));
        }
        best.map(|(run, _)| PullOut { run, kept: false })
    }

    /// Retient, pour chaque voiture, les véhicules qu'on y publie en ce moment, et oublie ceux qu'on n'y a pas
    /// vus depuis `VOITURE_CREW_MEMORY`.
    fn record_crews(&mut self, now: i64) {
        for assignment in self.registry.assignments(now) {
            let run = ServiceRun { trip_id: assignment.trip_id, date: assignment.date };
            if let Some(voiture) = voiture_of(&self.disruptions.gtfs, &run) {
                self.voiture_crews.entry(voiture).or_default().insert(assignment.vehicle_id, now);
            }
        }
        self.voiture_crews.retain(|_, crew| {
            crew.retain(|_, seen_at| now - *seen_at <= VOITURE_CREW_MEMORY);
            !crew.is_empty()
        });
    }

    /// Vrai si un véhicule autre que `except` a été publié sur la voiture depuis moins de
    /// `VOITURE_CREW_MEMORY` : elle roule, ou vient de rouler.
    fn has_crew(&self, voiture: &str, except: Option<&Id>) -> bool {
        self.voiture_crews.get(voiture).is_some_and(|crew| crew.keys().any(|vehicle_id| Some(vehicle_id) != except))
    }

    /// La course de sa voiture qu'attend un véhicule à qui la source prête, à quai, le départ d'une autre
    /// voiture (`claimed`) : la course qui suit `last`, la dernière qu'on lui a publiée, quand
    ///
    ///  - il a fini `last` : son arrivée est passée (cf. `arrival`) ;
    ///  - elle part, sur la même ligne et dans le même sens que `claimed`, du quai où il se trouve, qui est
    ///    aussi celui de `claimed` (cf. `ORIGIN_RADIUS`) ;
    ///  - elle n'est pas finie, et aucun autre véhicule ne la tient.
    ///
    /// `None` sinon : rien ne dit alors qu'il ne change pas de voiture pour de bon.
    fn voiture_continuation(
        &self,
        vehicle_id: &str,
        claimed: &ServiceRun,
        last: &ServiceRun,
        position: &Position,
        round: &Round,
    ) -> Option<ServiceRun> {
        let Round { gtfs, now, .. } = round;
        let times = self.times(round);
        if *now < times.arrival(last)? {
            return None;
        }

        let next = times.next_of_voiture(last)?;
        if next.trip_id == claimed.trip_id || round.voiture(&next) == round.voiture(claimed) {
            return None;
        }
        let (next_meta, claimed_meta) = (gtfs.trips.get(&next.trip_id)?, gtfs.trips.get(&claimed.trip_id)?);
        let same_line =
            next_meta.route_id == claimed_meta.route_id && next_meta.direction_id == claimed_meta.direction_id;
        let waiting = same_line
            && is_at_origin(gtfs, &claimed.trip_id, position)
            && is_at_origin(gtfs, &next.trip_id, position)
            && !times.is_over(&next, *now)
            && self.registry.holder_of(&next.trip_id, &next.date, vehicle_id, *now).is_none();
        waiting.then_some(next)
    }

    /// La course suivante de sa voiture, sur laquelle basculer le véhicule qui vient d'arriver au terminus
    /// de substitution de `run` (cf. `detour_relays`). `None` quand rien ne permet de l'y croire :
    ///
    ///  - la course n'est pas déviée, ou sa déviation garde le terminus : le dernier arrêt de l'itinéraire
    ///    dévié est celui de l'horaire, et le SAE l'y reconnaît comme à l'ordinaire ;
    ///  - le véhicule n'est pas à quai à ce dernier arrêt, ni au-delà (cf. `VehicleLocator`) ;
    ///  - sa voiture n'a pas de course suivante sur la même ligne, dans les `HANDOVER_MAX_LAYOVER` de
    ///    l'arrivée théorique : elle s'arrête là, marque une pause, ou change de ligne ;
    ///  - un autre véhicule tient déjà cette course-là.
    fn detour_terminus_relay(
        &self,
        vehicle_id: &str,
        run: &ServiceRun,
        location: Option<&VehicleLocation>,
        round: &Round,
    ) -> Option<ServiceRun> {
        let Round { gtfs, now, .. } = round;
        let location = location.filter(|location| location.current_status == VehicleStopStatus::StoppedAt as i32)?;
        let end = detoured_run(&self.disruptions.itineraries, &run.trip_id, *now)?.itinerary.stops.last()?;
        let terminus = gtfs.trip_stop_sequences.get(&run.trip_id)?.last()?;
        if end.stop_id == *terminus.stop_id || location.stop_id != end.stop_id {
            return None;
        }

        let next = self.next_after_layover(run, round)?;
        if gtfs.trips.get(&next.trip_id)?.route_id != gtfs.trips.get(&run.trip_id)?.route_id {
            return None;
        }
        self.registry.holder_of(&next.trip_id, &next.date, vehicle_id, *now).is_none().then_some(next)
    }

    /// La course suivante de la voiture, si elle part dans les [`HANDOVER_MAX_LAYOVER`] de l'arrivée théorique.
    fn next_after_layover(&self, run: &ServiceRun, round: &Round) -> Option<ServiceRun> {
        let next = self.times(round).next_of_voiture(run)?;
        let arrival = round.gtfs.trip_arrivals.get(&run.trip_id)?;
        let departure = round.gtfs.trip_departures.get(&next.trip_id)?;
        (departure - arrival <= HANDOVER_MAX_LAYOVER).then_some(next)
    }

    /// La relève d'un véhicule que la source a perdu au bout de sa course, à l'un des terminus de
    /// `HANDOVER_TERMINI` : la course suivante de sa voiture, et l'entrée qui l'y met à quai, au
    /// premier arrêt. `None` quand rien ne permet de l'y croire :
    ///
    ///  - la course ne finit pas à l'un de ces terminus, ou le véhicule n'a pas été situé sur son dernier
    ///    interarrêt — perdu plus tôt, rien ne dit qu'il est arrivé ;
    ///  - son arrivée n'est pas passée (cf. `arrival`) : il roule peut-être encore ;
    ///  - sa voiture n'a pas de course suivante au départ du même terminus, dans les
    ///    `HANDOVER_MAX_LAYOVER` — elle s'arrête là, ou marque une pause ;
    ///  - un autre véhicule tient déjà cette course-là.
    ///
    /// Le véhicule reste ensuite dans le feed jusqu'à l'arrivée de cette course-là, au moins (cf.
    /// `hold_until`) — à quai, faute de position plus fraîche —, à moins que la source ne le retrouve en route.
    fn hand_over_at_terminus(
        &self,
        vehicle_id: &str,
        run: &ServiceRun,
        round: &Round,
    ) -> Option<(ServiceRun, VehiclePosition)> {
        let Round { gtfs, now, .. } = round;
        let meta = gtfs.trips.get(&run.trip_id)?;
        let terminus = HANDOVER_TERMINI.iter().find(|terminus| *terminus.route_id == *meta.route_id)?;
        let stops = gtfs.trip_stop_sequences.get(&run.trip_id)?;
        if !terminus.stop_ids.contains(&&**stops.last()?.stop_id) {
            return None;
        }

        let entity = self.registry.entity(vehicle_id)?;
        let located =
            stops.iter().position(|stop| Some(stop.stop_sequence) == entity.current_stop_sequence.map(i64::from))?;
        if located + 2 < stops.len() || *now < self.times(round).arrival(run)? {
            return None;
        }

        let next = self.next_after_layover(run, round)?;
        let next_meta = gtfs.trips.get(&next.trip_id)?;
        let origin = gtfs.trip_stop_sequences.get(&next.trip_id)?.first()?;
        if !terminus.stop_ids.contains(&&**origin.stop_id) {
            return None;
        }

        if let Some(holder) = self.registry.holder_of(&next.trip_id, &run.date, vehicle_id, *now) {
            eprintln!(
                "\t✘ {vehicle_id:<4}  {:<10} — perdu au terminus, mais la course suivante de sa voiture, {}, est tenue par {holder}.",
                meta.route_id, next.trip_id
            );
            return None;
        }

        // À quai au premier arrêt de la course suivante : le GTFS dit sur lequel elle part, la source ne
        // le sait pas.
        let platform = gtfs.stop_coordinates.get(origin.stop_id).map(|at| Position {
            latitude: Some(at.latitude as f32),
            longitude: Some(at.longitude as f32),
            ..Default::default()
        });
        let entity = VehiclePosition {
            trip: Some(TripDescriptor {
                trip_id: Some(next.trip_id.to_string()),
                route_id: Some(next_meta.route_id.to_string()),
                direction_id: Some(next_meta.direction_id as u32),
                start_time: start_time_of(gtfs, &next.trip_id),
                start_date: Some(run.date.to_string()),
                schedule_relationship: Some(TripScheduleRelationship::Scheduled as i32),
                ..Default::default()
            }),
            position: platform.or(entity.position),
            current_stop_sequence: Some(origin.stop_sequence as u32),
            stop_id: Some(origin.stop_id.to_string()),
            current_status: Some(VehicleStopStatus::StoppedAt as i32),
            ..entity.clone()
        };
        Some((next, entity))
    }

    /// Ce que la timeline des véhicules retient de chaque position publiée (cf. `VehicleTimeline`) : la
    /// position, la course et sa voiture, l'arrêt de référence — celui où le véhicule est à quai, sinon le
    /// dernier qu'il a laissé derrière lui —, son horaire théorique, et l'écart publié.
    ///
    /// L'écart se lit dans les trip updates publiés, à l'arrêt de référence : l'horaire qu'on y retient pour
    /// un arrêt desservi est l'estimation faite juste avant le passage (cf. `StopTimeMemory`), celui d'un
    /// arrêt à quai, le départ annoncé. Faute de quoi, l'écart annoncé à l'arrêt suivant. Il se compte
    /// contre l'horaire du GTFS, comme dans `backfill_stops` : le champ `delay` de la source ne s'y prête pas.
    fn timeline_records_of(
        &self,
        published: Vec<(VehiclePosition, Option<ServiceRun>)>,
        round: &Round,
    ) -> Vec<TimelineRecord> {
        let times = self.times(round);
        published
            .into_iter()
            .filter_map(|(entity, run)| {
                let vehicle = entity.vehicle.as_ref();
                let vehicle_id: Id = filled(vehicle?.id.as_ref())?;
                let position = entity.position.as_ref()?;
                let trip = entity.trip.as_ref();
                let at = coordinates_of(position);
                let mut state = PublishedState {
                    position_at: entity.timestamp.filter(|timestamp| *timestamp != 0).map(|timestamp| timestamp as i64),
                    latitude: at.latitude,
                    longitude: at.longitude,
                    bearing: position.bearing.map(|bearing| (bearing + 0.5).floor() as i64),
                    label: filled(vehicle?.label.as_ref()),
                    route_id: trip.and_then(|trip| filled(trip.route_id.as_ref())),
                    direction_id: trip.and_then(|trip| trip.direction_id).map(i64::from),
                    trip_id: trip.and_then(|trip| filled(trip.trip_id.as_ref())),
                    service_date: match &run {
                        Some(run) => Some(run.date.clone()),
                        None => trip.and_then(|trip| trip.start_date.as_deref()).map(Id::from),
                    },
                    block_id: None,
                    stop_id: filled(entity.stop_id.as_ref()),
                    stop_sequence: entity.current_stop_sequence.map(i64::from),
                    stop_status: entity.current_status.map(i64::from),
                    reference_stop_id: None,
                    scheduled_at: None,
                    delay: None,
                };
                if let Some(run) = &run {
                    self.locate_on_schedule(&mut state, run, &times);
                }
                Some(TimelineRecord { vehicle_id, state })
            })
            .collect()
    }

    /// Pose sur la position publiée sa voiture, son arrêt de référence, l'horaire de celui-ci et l'écart publié.
    fn locate_on_schedule(&self, state: &mut PublishedState, run: &ServiceRun, times: &RunTimes) {
        let gtfs = times.gtfs;
        if let Some(meta) = gtfs.trips.get(&run.trip_id) {
            state.route_id.get_or_insert_with(|| meta.route_id.clone());
            state.direction_id.get_or_insert(meta.direction_id);
            state.block_id = Some(meta.block_id.clone()).filter(|block_id| !block_id.is_empty());
        }

        let stops = gtfs.trip_stop_sequences.get(&run.trip_id);
        let located = stops.and_then(|stops| {
            let index = stops.iter().position(|stop| Some(stop.stop_sequence) == state.stop_sequence)?;
            Some((stops, index, stops.get(index)?))
        });
        let Some((stops, index, current)) = located else {
            state.reference_stop_id = state.stop_id.clone();
            return;
        };

        let stopped = state.stop_status == Some(VehicleStopStatus::StoppedAt as i64);
        let previous = if stopped { None } else { index.checked_sub(1).and_then(|previous| stops.get(previous)) };
        let reference = previous.unwrap_or(current);
        state.reference_stop_id = Some(reference.stop_id.clone());
        let Some(midnight) = times.midnight(&run.date) else { return };
        state.scheduled_at = reference.arrival.map(|arrival| midnight + arrival);

        // Les trip updates publiés, par course et journée — à défaut de journée (réseaux relayés), par course.
        let trip_id = local_id(&run.trip_id);
        let network = run.trip_id.split(':').next().unwrap_or(HOME_NETWORK);
        let dated = self.trip_updates.get(&format!("ET:{network}:{trip_id}:{}", run.date));
        let trip_update = dated.or_else(|| self.trip_updates.get(&format!("ET:{network}:{trip_id}")));
        let updates = trip_update.map_or(&[][..], |trip_update| &trip_update.stop_time_update);
        let at = |stop: &TripStop| {
            updates.iter().find(|update| match update.stop_sequence {
                Some(sequence) => i64::from(sequence) == stop.stop_sequence,
                None => update.stop_id.as_deref() == Some(&**stop.stop_id),
            })
        };

        let left = at(&reference).and_then(super::run_times::departure_time);
        state.delay = match left {
            Some(left) => state.scheduled_at.map(|scheduled| left - scheduled),
            None if previous.is_none() => None,
            None => at(&current)
                .and_then(super::run_times::arrival_time)
                .zip(current.arrival)
                .map(|(next, scheduled)| next - (midnight + scheduled)),
        };
    }

    /// Le prochain arrêt localisé, tel qu'il s'écrit au journal.
    fn describe_location(&self, location: Option<&VehicleLocation>) -> String {
        let Some(location) = location else { return "arrêt inconnu".to_owned() };
        let status = match VehicleStopStatus::try_from(location.current_status) {
            Ok(VehicleStopStatus::StoppedAt) => "à quai",
            Ok(VehicleStopStatus::IncomingAt) => "approche",
            _ => "vers",
        };
        let provisional =
            || self.disruptions.store.provisional_stops.get(&*location.stop_id).map(|stop| stop.fields.name.as_str());
        let name = self.disruptions.gtfs.stop_names.get(&location.stop_id).map(String::as_str).or_else(provisional);
        // Un arrêt de substitution n'a pas de rang dans la course d'origine (cf. `ItineraryStop`).
        let rank = location.current_stop_sequence.map_or("dévié".to_owned(), |sequence| format!("#{sequence}"));
        format!("{status} {} {rank}", name.unwrap_or(&location.stop_id))
    }

    /// La girouette du véhicule selon l'instantané SAE, ou une chaîne vide lorsqu'il l'ignore ou que son
    /// relevé est périmé. L'instantané n'est rechargé que toutes les cinq minutes : la fraîcheur se
    /// contrôle à la lecture, pas au chargement.
    fn fresh_destination(&self, vehicle_id: &str, now: i64) -> &str {
        let monitored = self.journeys.as_ref().and_then(|journeys| journeys.get(vehicle_id));
        monitored
            .filter(|monitored| now - monitored.recorded_at <= VERIFICATION_STALENESS)
            .map_or("", |monitored| &monitored.destination_name)
    }

    /// Le relevé du flux de vérification pour ce véhicule, ou `None` lorsqu'il l'ignore ou que son
    /// relevé est périmé — les deux revenant au même, une source périmée ne confirmant rien.
    fn fresh_verification(&self, vehicle_id: &str, now: i64) -> Option<&VerifiedVehicle> {
        self.verified_vehicles.get(vehicle_id).filter(|verified| now - verified.recorded_at <= VERIFICATION_STALENESS)
    }
}

fn announced_trip(trip: &TripDescriptor) -> Option<&str> {
    trip.trip_id.as_deref().filter(|trip_id| !trip_id.is_empty())
}

fn filled(text: Option<&String>) -> Option<Id> {
    text.filter(|text| !text.is_empty()).map(|text| text.as_str().into())
}

/// La course que porte une position publiée, quand elle nomme sa journée de service.
fn dated_run(entity: &VehiclePosition) -> Option<ServiceRun> {
    let trip = entity.trip.as_ref()?;
    Some(ServiceRun { trip_id: filled(trip.trip_id.as_ref())?, date: filled(trip.start_date.as_ref())? })
}

/// L'horaire théorique de la course à cette abscisse de son tracé, en secondes depuis minuit de sa
/// journée de service : interpolé entre les deux arrêts qui l'encadrent, borné au premier et au dernier.
fn scheduled_at(stops: &Schedule, distance: f64) -> Option<f64> {
    let arrival = |stop: Option<TripStop>| stop.map_or(Some(0), |stop| stop.arrival).map(|arrival| arrival as f64);
    let next = match stops.iter().position(|stop| stop.distance >= distance) {
        None => return arrival(stops.last()),
        Some(0) => return arrival(stops.first()),
        Some(next) => next,
    };

    let (from, to) = (stops.get(next - 1)?, stops.get(next)?);
    let span = to.distance - from.distance;
    if span <= 0.0 {
        return arrival(Some(to));
    }
    let (left, reached) = (from.arrival? as f64, to.arrival? as f64);
    Some(left + (reached - left) * (distance - from.distance) / span)
}

/// « 3 min de retard », « 1 min d'avance », « à l'heure ».
fn describe_delay(delay: f64) -> String {
    let minutes = (delay.abs() / 60.0).round() as i64;
    match minutes {
        0 => "à l'heure".to_owned(),
        _ => format!("{minutes} min {}", if delay > 0.0 { "de retard" } else { "d'avance" }),
    }
}

/// Vrai si la position est au premier arrêt de la course, à `ORIGIN_RADIUS` près : le véhicule
/// l'attend à son terminus, ou en part. Faux pour une course dont on ignore le premier arrêt ou ses
/// coordonnées.
fn is_at_origin(gtfs: &StaticGtfs, trip_id: &str, position: &Position) -> bool {
    let origin = gtfs.trip_stop_sequences.get(trip_id).and_then(|schedule| schedule.first());
    origin
        .and_then(|origin| gtfs.stop_coordinates.get(origin.stop_id))
        .is_some_and(|origin| haversine(coordinates_of(position), *origin) <= ORIGIN_RADIUS)
}

/// Vrai si le relevé place au-delà du deuxième arrêt de la course, de plus de `UNDEPARTED_RADIUS`,
/// un véhicule qu'il dit encore à son premier arrêt (`current_stop_sequence`) et qu'on avait laissé à ce
/// terminus (`last_position`, à `UNDEPARTED_RADIUS` près). Le relevé se contredit : la position est
/// celle, figée, que le SAE prête à une course qu'il ne suit pas encore (cf. `undeparted_snapshots`).
///
/// Faux pour un véhicule qui n'attendait pas au terminus — il y vient du dépôt, d'où que ce soit — et
/// pour une course dont on ignore les deux premiers arrêts ou leurs coordonnées.
fn strayed_from_origin(
    gtfs: &StaticGtfs,
    trip_id: &str,
    current_stop_sequence: Option<i64>,
    position: &Position,
    last_position: &Position,
) -> bool {
    let Some(schedule) = gtfs.trip_stop_sequences.get(trip_id) else { return false };
    let Some((origin, second)) = schedule.first().zip(schedule.get(1)) else { return false };
    if current_stop_sequence != Some(origin.stop_sequence) {
        return false;
    }

    let origin_at = gtfs.stop_coordinates.get(origin.stop_id);
    let Some((origin_at, second_at)) = origin_at.zip(gtfs.stop_coordinates.get(second.stop_id)) else { return false };
    haversine(coordinates_of(last_position), *origin_at) <= UNDEPARTED_RADIUS
        && haversine(coordinates_of(position), *origin_at) > haversine(*second_at, *origin_at) + UNDEPARTED_RADIUS
}

/// Ce que l'historique des voitures retient d'une position publiée sur une course : le véhicule, le quai
/// où on le situe et son rang, s'il y est arrêté, et l'instant de la position (cf. `ServiceHistory`).
fn observation_of(entity: &VehiclePosition, run: ServiceRun) -> Option<VehicleObservation> {
    let id = local_id(entity.vehicle.as_ref()?.id.as_deref()?);
    if id.is_empty() {
        return None;
    }
    Some(VehicleObservation {
        run,
        vehicle_id: id.into(),
        stop_id: filled(entity.stop_id.as_ref()),
        stop_sequence: entity.current_stop_sequence.map(i64::from),
        stopped_at: entity.current_status == Some(VehicleStopStatus::StoppedAt as i32),
        timestamp: entity.timestamp.filter(|timestamp| *timestamp != 0).map(|timestamp| timestamp as i64),
    })
}

/// L'immobilité du véhicule, telle qu'elle s'écrit au journal : rien lorsqu'il vient de bouger, et le
/// temps qu'il lui reste à patienter lorsqu'une course l'attend encore.
fn describe_stillness(still: bool, departs_at: Option<i64>, now: i64) -> String {
    if !still {
        return String::new();
    }
    let Some(departs_at) = departs_at.filter(|_| awaits_departure(departs_at, now)) else {
        return ", still".to_owned();
    };
    match minutes(departs_at - now) {
        minutes if minutes > 0 => format!(", departs in {minutes} min"),
        _ => ", departing".to_owned(),
    }
}

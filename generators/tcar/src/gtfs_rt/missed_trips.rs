use std::sync::OnceLock;

use gtfsrt_common::gtfs_rt::TripUpdate;
use gtfsrt_disruptions::config::FINISHED_TRIP_RETENTION;
use gtfsrt_disruptions::gtfs_rt::service_days::{ServiceDay, ServiceRun, service_days, split_run, trip_run};
use gtfsrt_disruptions::gtfs_rt::static_gtfs::StaticGtfs;
use gtfsrt_disruptions::gtfs_rt::stop_names::normalize_stop_name;
use gtfsrt_disruptions::gtfs_rt::trip_schedules::Schedule;
use gtfsrt_disruptions::utils::collections::{Id, Map, Set};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use crate::config::{
    ANTICIPATED_MISSED_TRIP_GAP, ANTICIPATED_MISSED_TRIPS, LATE_ATTACHMENT_TRIPS, MISSED_TRIP_GRACE,
    MISSED_TRIP_VEHICLE_SILENCE, ORPHAN_TRIP_DELAY,
};
use crate::network::{HOME_NETWORK, network_of};

/// Pourquoi une course passe pour non honorée :
///
///  - `orphan` : aucun véhicule ne la porte — personne ne l'a prise, ou celui qui l'avait l'a lâchée.
///    Que le SAE la publie encore ou non n'y change rien ;
///  - `manual` : l'exploitant l'a supprimée à la main (cf. `cancel_manually`). Elle le reste quoi qu'il
///    arrive — un véhicule qui s'y rattache n'y change rien —, jusqu'à ce qu'il la rétablisse ;
///  - `anticipated` : elle n'est pas encore partie, mais sa voiture n'a pas été honorée sur une course
///    précédente, orpheline : elle est supprimée d'avance (cf. `ANTICIPATED_MISSED_TRIPS`), tant
///    qu'aucun véhicule ne se montre sur la voiture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MissedReason {
    /// `absent` et `ghost` : les motifs d'avant la fusion.
    #[serde(alias = "absent", alias = "ghost")]
    Orphan,
    Manual,
    Anticipated,
}

/// Un arrêt de l'horaire théorique : son quai, et son heure en secondes depuis le minuit de la journée de service.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledStop {
    pub stop_id: Id,
    pub time: i64,
}

/// Ce qu'était la course au GTFS quand on l'a constatée non honorée : sa ligne, son sens, la voiture qui
/// la portait (`block_id`, « TCAR:01-03 » ; `None` sans elle), ses départ et arrivée théoriques. Le
/// constat s'y tient jusqu'au bout de la journée : un GTFS rechargé qui renumérote ses voitures, décale
/// la course ou ne la décrit plus n'y change rien.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MissedTripSchedule {
    pub route_id: Id,
    pub direction_id: i64,
    pub block_id: Option<Id>,
    pub departure: ScheduledStop,
    pub arrival: ScheduledStop,
}

/// Une course constatée non honorée : sa journée de service, le motif, quand on l'a constaté, et ce
/// qu'elle était alors au GTFS.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MissedTrip {
    pub trip_id: Id,
    pub date: Id,
    pub reason: MissedReason,
    pub detected_at: i64,
    pub schedule: MissedTripSchedule,
}

/// Version de l'état des rattachements (`attached`, `completed`). Ceux d'une autre version sont jetés à
/// la relecture (cf. `load_state`) : jusqu'à la version 2, le module tenait des preuves de circulation
/// définitives — un écart à l'horaire suffisait —, quand seul compte désormais le véhicule rattaché.
pub const MISSED_TRIPS_STATE_VERSION: i64 = 3;

/// Ce que le module retient d'un relevé à l'autre, et d'un démarrage à l'autre (cf. `load_state`).
#[derive(Clone, Debug, Serialize)]
pub struct MissedTripsState {
    /// La version des rattachements (cf. `MISSED_TRIPS_STATE_VERSION`).
    pub version: i64,
    /// Course (cf. `trip_run`) → la dernière fois qu'un véhicule y était rattaché, en secondes epoch.
    pub attached: Vec<(String, i64)>,
    /// Les courses dont le véhicule a atteint le terminus : elles sont finies.
    pub completed: Vec<String>,
    /// Les courses constatées non honorées.
    pub missed: Vec<(String, MissedTrip)>,
    /// Les courses que l'exploitant a rétablies, et quand.
    pub restored: Vec<(String, i64)>,
}

/// L'état tel qu'il se relit sur disque.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct RestoredMissedTripsState {
    pub version: i64,
    pub attached: Vec<(String, i64)>,
    pub completed: Vec<String>,
    pub missed: Vec<(String, RestoredMissedTrip)>,
    pub restored: Vec<(String, i64)>,
}

/// Un constat relu : ceux d'avant `schedule` n'en portent pas — le module le reprend du GTFS au
/// démarrage (cf. [`MissedTrips::new`]).
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoredMissedTrip {
    pub trip_id: Id,
    pub date: Id,
    pub reason: MissedReason,
    pub detected_at: i64,
    #[serde(default)]
    pub schedule: Option<MissedTripSchedule>,
}

/// Fraîcheur au-delà de laquelle un véhicule n'est plus rattaché à la course « en ce moment », en
/// secondes : quelques relevés des positions manqués.
const ATTACHED_WINDOW: i64 = 60;

/// Écart à l'horaire théorique au-delà duquel un horaire annoncé est du temps réel, en secondes. Le SAE
/// recopie à la seconde l'horaire d'une course que personne ne tient ; la marge couvre un GTFS qui
/// n'arrondit pas comme lui — celui de l'ancien GTFS-RT n'est pas le nôtre.
const DEVIATION_TOLERANCE: i64 = 60;

/// Silence au-delà duquel le flux des positions SAE ne dit plus rien des véhicules, en secondes. Il se
/// relève toutes les dix secondes : une minute sans relevé exploitable, c'est une panne, et une course
/// sans véhicule n'y prouverait rien.
const VEHICLE_FEED_SILENCE: i64 = 60;

/// Les courses qui ne circulent pas faute de matériel, et ce qu'on en publie.
///
/// Une seule preuve qu'une course roule : un véhicule y est rattaché dans le feed — une fois corrigé de
/// ce que la source dit de faux (cf. `poll`) : elle prête volontiers à un véhicule la course d'une autre
/// ligne. Ni le trip update ni son écart à l'horaire ne prouvent rien : le SAE annonce des retards sur
/// des courses que personne ne tient.
///
/// Une course est donc supprimée quand son départ — celui qu'annoncent les trip updates, à défaut le
/// théorique — est passé de `MISSED_TRIP_GRACE`, et qu'aucun véhicule n'y est rattaché depuis
/// `ORPHAN_TRIP_DELAY` : elle n'a pas de véhicule, ou elle a perdu le sien (`orphan`). Que le SAE
/// la publie encore ou non n'y change rien. Une course que le SAE ne rattache qu'en route — le métro
/// Boulingrin > Technopôle — se juge à partir de ce point-là plutôt que de son départ (cf.
/// `attachment_delay`).
///
/// Le constat suit le véhicule, dans les deux sens : un véhicule qui s'y rattache le lève, et une course
/// qui le perd de nouveau redevient orpheline au même délai. Il ne se fait que pendant que la course doit
/// rouler, jusqu'à son arrivée — annoncée ou théorique, la plus tardive —, et jamais sur une course dont
/// le véhicule a atteint le terminus : elle est finie, fût-ce en avance, et il est passé à la suivante.
///
/// Rien ne se conclut quand l'un des deux flux SAE est en panne : toutes les courses y passeraient pour
/// absentes. Une course orpheline ne se constate, ni ne se publie supprimée, que si au moins un véhicule
/// du flux des positions a été mis à jour depuis `MISSED_TRIP_VEHICLE_SILENCE` : un flux qui a
/// planté peut garder un en-tête frais et quelques véhicules figés, et plus aucune course n'y porterait
/// de véhicule.
///
/// Une voiture non honorée ne fait pas non plus ses courses suivantes : les `ANTICIPATED_MISSED_TRIPS`
/// qui suivent une course orpheline sont supprimées d'avance (`anticipated`), sauf à partir de celle qui
/// part plus de `ANTICIPATED_MISSED_TRIP_GAP` après l'arrivée de la précédente — une relève, un
/// véhicule de remplacement ont le temps de venir. Un véhicule qui se montre sur l'une d'elles — à son
/// terminus, avant même son départ — lève la suppression d'avance à partir d'elle, et un véhicule qui se
/// rattache enfin à la course orpheline la lève toute. À son départ, une course supprimée d'avance qui n'a
/// toujours pas de véhicule se juge comme les autres, et devient orpheline à son tour.
///
/// Un constat tient jusqu'au bout de la journée, même quand la course sort du flux SAE à son heure
/// d'arrivée, à moins qu'un véhicule ne s'y rattache ou que l'exploitant ne la rétablisse. Le
/// rétablissement ne vaut que pour cette course-là, ce jour-là : tout s'oublie avec la journée de
/// service (cf. `prune`).
///
/// Un redémarrage ne change rien au compte des courses supprimées. `restored` rend au module ce qu'il
/// savait au dernier arrêt du producteur — constats, rattachements, rétablissements —, et le premier
/// relevé juge toutes les courses en cours, y compris celles parties pendant l'arrêt.
pub struct MissedTrips {
    attached_at: Map<String, i64>,
    completed: Set<String>,
    missed: Map<String, MissedTrip>,
    restored_at: Map<String, i64>,
    /// Le dernier relevé exploitable du flux des positions SAE, en secondes epoch.
    vehicle_feed_at: Option<i64>,
    /// La plus récente mise à jour d'un véhicule du flux des positions SAE, en secondes epoch.
    vehicle_updated_at: Option<i64>,
}

/// Ce que le constat demande à l'appelant, course par course (cf. [`MissedTrips::evaluate`]).
pub trait Verdicts {
    /// Le départ de la course, en secondes epoch : annoncé par les trip updates, à défaut théorique.
    fn departs_at(&self, run: &ServiceRun) -> Option<i64>;
    /// Son arrivée, de même.
    fn arrives_at(&self, run: &ServiceRun) -> Option<i64>;
    /// La course relève-t-elle de ce constat — ligne à vrai temps réel, course qu'aucune modification
    /// n'annule déjà ?
    fn judged(&self, trip_id: &str, midnight: i64) -> bool;
    /// La course est-elle soustraite au constat ce jour-là — sous-traitée à TNI (cf. `is_tni_block`) ?
    /// Elle n'est pas jugée, et le constat qu'on en avait déjà fait est oublié.
    fn exempt(&self, trip_id: &str, midnight: i64) -> bool;
}

/// Ce que rend un constat : les courses nouvellement constatées, pour le journal, et s'il est suspendu.
#[derive(Debug)]
pub struct Evaluation {
    pub detected: Vec<MissedTrip>,
    pub paused: bool,
    /// Suspendu faute de véhicule mis à jour (cf. [`MISSED_TRIP_VEHICLE_SILENCE`]).
    pub orphans_paused: bool,
}

/// Une course non honorée, telle qu'elle se liste.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedMissedTrip {
    #[serde(flatten)]
    pub trip: MissedTrip,
    pub run: String,
    pub restored_at: Option<i64>,
}

/// Combien de courses sont publiées supprimées dans la journée, combien le sont en ce moment — celles
/// dont le départ théorique est passé et pas l'arrivée —, combien le sont pour plus tard — départ
/// théorique à venir —, combien ont été rétablies, et combien ne sont plus publiées supprimées faute
/// de véhicule mis à jour (cf. `MISSED_TRIP_VEHICLE_SILENCE`). `anticipated` : celles d'entre
/// les publiées qui le sont d'avance, leur voiture n'ayant pas été honorée.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct MissedTripCounts {
    pub cancelled: usize,
    pub ongoing: usize,
    pub upcoming: usize,
    pub anticipated: usize,
    pub restored: usize,
    pub suspended: usize,
}

impl MissedTrips {
    pub fn new(gtfs: &StaticGtfs, restored: RestoredMissedTripsState, now_seconds: i64) -> Self {
        let missed = restored.missed.into_iter().filter_map(|(run, trip)| {
            let RestoredMissedTrip { trip_id, date, reason, detected_at, schedule } = trip;
            // Un constat d'avant `schedule` le reprend du GTFS chargé ; celui que ce GTFS ne décrit plus est oublié.
            let schedule = schedule.or_else(|| schedule_of(gtfs, &trip_id))?;
            Some((run, MissedTrip { trip_id, date, reason, detected_at, schedule }))
        });
        let mut trips = Self {
            missed: missed.collect(),
            attached_at: restored.attached.into_iter().collect(),
            completed: restored.completed.into_iter().collect(),
            restored_at: restored.restored.into_iter().collect(),
            vehicle_feed_at: None,
            vehicle_updated_at: None,
        };
        trips.prune(gtfs, now_seconds);
        trips
    }

    /// Plus aucun véhicule n'est mis à jour : l'absence de véhicule sur une course ne prouve plus rien.
    fn orphans_suspended(&self, now_seconds: i64) -> bool {
        self.vehicle_updated_at.is_none_or(|updated_at| now_seconds - updated_at > MISSED_TRIP_VEHICLE_SILENCE)
    }

    /// Oublie les journées révolues : tout ce qui date d'avant-hier, et les courses de la veille arrivées
    /// depuis plus de `FINISHED_TRIP_RETENTION` — elles ont quitté le feed. Un constat se juge sur
    /// l'arrivée qu'il a retenue, le reste sur celle du GTFS chargé.
    fn prune(&mut self, gtfs: &StaticGtfs, now_seconds: i64) {
        let days = service_days(gtfs, &[-1, 0]);
        let (yesterday, today) = (&days[0], &days[1]);
        let keeps = |run: &str, arrival: Option<i64>| {
            let (trip_id, date) = split_run(run);
            // Une course de demain — supprimée à la main d'avance — se garde jusqu'à son jour.
            if date >= &*today.date {
                return true;
            }
            date == &*yesterday.date
                && arrival
                    .or_else(|| gtfs.trip_arrivals.get(trip_id).copied())
                    .is_some_and(|arrival| yesterday.midnight + arrival + FINISHED_TRIP_RETENTION >= now_seconds)
        };
        self.attached_at.retain(|run, _| keeps(run, None));
        self.completed.retain(|run| keeps(run, None));
        self.missed.retain(|run, trip| keeps(run, Some(trip.schedule.arrival.time)));
        let missed = &self.missed;
        self.restored_at.retain(|run, _| keeps(run, missed.get(run).map(|trip| trip.schedule.arrival.time)));
    }

    /// Un véhicule est-il rattaché à la course en ce moment ?
    fn is_attached(&self, run: &str, now_seconds: i64) -> bool {
        self.attached_at.get(run).is_some_and(|at| now_seconds - at <= ATTACHED_WINDOW)
    }

    /// La course constatée non honorée est-elle à publier supprimée en ce moment ?
    fn is_published_cancelled(&self, run: &str, now_seconds: i64) -> bool {
        let Some(trip) = self.missed.get(run) else { return false };
        if self.restored_at.contains_key(run) {
            return false;
        }
        // Orpheline, ou supprimée d'avance : un véhicule qui s'y montre la lève sur-le-champ.
        trip.reason == MissedReason::Manual
            || (!self.is_attached(run, now_seconds) && !self.orphans_suspended(now_seconds))
    }

    fn forget(&mut self, run: &str) {
        self.missed.shift_remove(run);
        self.restored_at.shift_remove(run);
    }

    /// L'état du module, tel qu'il sera réécrit sur disque.
    pub fn snapshot(&self) -> MissedTripsState {
        MissedTripsState {
            version: MISSED_TRIPS_STATE_VERSION,
            attached: self.attached_at.iter().map(|(run, at)| (run.clone(), *at)).collect(),
            completed: self.completed.iter().cloned().collect(),
            missed: self.missed.iter().map(|(run, trip)| (run.clone(), trip.clone())).collect(),
            restored: self.restored_at.iter().map(|(run, at)| (run.clone(), *at)).collect(),
        }
    }

    /// Le flux des positions SAE a répondu, avec des véhicules et un relevé frais.
    pub fn vehicle_feed_received(&mut self, now_seconds: i64) {
        self.vehicle_feed_at = Some(now_seconds);
    }

    /// La plus récente mise à jour d'un véhicule dans ce relevé du flux des positions SAE. Bornée à
    /// l'instant du relevé : un horodatage dans le futur ne repousse pas le garde-fou.
    pub fn vehicle_updated(&mut self, timestamp: i64, now_seconds: i64) {
        self.vehicle_updated_at = self.vehicle_updated_at.max(Some(timestamp.min(now_seconds)));
    }

    /// Un véhicule est publié sur cette course, après correction de ce que la source en dit — exemplaire,
    /// ligne, mouvement. `at_terminus` : il se dirige vers son dernier arrêt, ou y est — la course est
    /// finie, quoi qu'il fasse ensuite.
    pub fn observe_vehicle(&mut self, run: &ServiceRun, at_terminus: bool, now_seconds: i64) {
        let key = trip_run(&run.trip_id, &run.date);
        if at_terminus {
            self.completed.insert(key.clone());
        }
        self.attached_at.insert(key, now_seconds);
    }

    /// Constate, au relevé des trip updates, les courses qui ne circulent pas.
    /// `trip_feed_healthy` : le flux des trip updates SAE a répondu ce tour-ci, frais et non vide.
    pub fn evaluate(
        &mut self,
        gtfs: &StaticGtfs,
        verdicts: &impl Verdicts,
        trip_feed_healthy: bool,
        now_seconds: i64,
    ) -> Evaluation {
        self.prune(gtfs, now_seconds);
        let days = service_days(gtfs, &[-1, 0]);

        // Une course soustraite au constat n'est plus publiée supprimée, même constatée avant
        // l'exemption — ou par un producteur qui ne la connaissait pas. Une course qui a retrouvé un
        // véhicule ne l'est plus non plus : le constat tombe, et se refera si elle le perd encore. Une
        // course dont le départ théorique n'est pas venu ne peut être orpheline, non plus : le constat
        // tenait d'un départ annoncé pour un autre exemplaire (cf. `evaluate`).
        let lifted: Vec<String> = self
            .missed
            .iter()
            .filter(|(run, trip)| {
                // Supprimée à la main : elle ne tombe que rétablie. Supprimée d'avance : elle suit la voiture
                // (cf. `anticipate`).
                if trip.reason != MissedReason::Orphan {
                    return false;
                }
                let Some(day) = days.iter().find(|day| day.date == trip.date) else { return true };
                verdicts.exempt(&trip.trip_id, day.midnight)
                    || day.midnight + trip.schedule.departure.time > now_seconds
                    || self.is_attached(run, now_seconds)
            })
            .map(|(run, _)| run.clone())
            .collect();
        for run in &lifted {
            self.forget(run);
        }

        let paused = !trip_feed_healthy
            || self.vehicle_feed_at.is_none_or(|received_at| now_seconds - received_at > VEHICLE_FEED_SILENCE);
        let orphans_paused = self.orphans_suspended(now_seconds);
        // Sans véhicule mis à jour, rien ne se constate : ce sera au retour du flux.
        let mut detected =
            if paused || orphans_paused { Vec::new() } else { self.detect_orphans(gtfs, &days, verdicts, now_seconds) };
        detected.extend(self.anticipate(gtfs, &days, verdicts, now_seconds));
        Evaluation { detected, paused, orphans_paused }
    }

    /// Les courses orphelines : parties, pas arrivées, et sans véhicule.
    fn detect_orphans(
        &mut self,
        gtfs: &StaticGtfs,
        days: &[ServiceDay],
        verdicts: &impl Verdicts,
        now_seconds: i64,
    ) -> Vec<MissedTrip> {
        let mut detected = Vec::new();
        for ServiceDay { date, midnight, services } in days {
            for trip_id in services.iter().filter_map(|service_id| gtfs.service_trips.get(service_id)).flatten() {
                // Le départ annoncé ne devance jamais de beaucoup le théorique : une course dont celui-ci
                // n'est pas venu n'est pas partie, quoi qu'on lui prête.
                let scheduled = gtfs.trip_departures.get(trip_id);
                if scheduled.is_none_or(|departure| midnight + departure > now_seconds)
                    || network_of(trip_id) != HOME_NETWORK
                {
                    continue;
                }

                let key = trip_run(trip_id, date);
                // Supprimée d'avance, elle se juge à son départ comme les autres : orpheline, elle l'est
                // pour de bon.
                if self.missed.get(&key).is_some_and(|trip| trip.reason != MissedReason::Anticipated)
                    || self.completed.contains(&key)
                {
                    continue;
                }

                let run = ServiceRun { trip_id: trip_id.clone(), date: date.clone() };
                let (Some(departure), Some(arrival)) = (verdicts.departs_at(&run), verdicts.arrives_at(&run)) else {
                    continue;
                };
                let judged_from = departure + attachment_delay(gtfs, trip_id);
                if judged_from + MISSED_TRIP_GRACE > now_seconds || arrival < now_seconds {
                    continue;
                }

                // Orpheline : jamais de véhicule, ou plus depuis ORPHAN_TRIP_DELAY.
                if self.attached_at.get(&key).is_some_and(|at| now_seconds - at <= ORPHAN_TRIP_DELAY)
                    || verdicts.exempt(trip_id, *midnight)
                    || !verdicts.judged(trip_id, *midnight)
                {
                    continue;
                }

                let Some(schedule) = schedule_of(gtfs, trip_id) else { continue };
                let trip = MissedTrip {
                    trip_id: run.trip_id,
                    date: run.date,
                    reason: MissedReason::Orphan,
                    detected_at: now_seconds,
                    schedule,
                };
                self.missed.insert(key, trip.clone());
                detected.push(trip);
            }
        }
        detected
    }

    /// Les courses que leur voiture, non honorée sur une course orpheline, ne fera pas non plus :
    /// jusqu'à `ANTICIPATED_MISSED_TRIPS` à sa suite, tant que chacune part au plus
    /// `ANTICIPATED_MISSED_TRIP_GAP` après l'arrivée de la précédente, et qu'aucun véhicule ne
    /// s'est montré sur elle — il honore la voiture à partir de là. Une course que l'exploitant a
    /// rétablie n'en entraîne aucune. Celles qui ne sont plus à supprimer d'avance tombent ; rend les
    /// nouvelles, pour le journal.
    ///
    /// Ne dépend que de ce que le module sait déjà : se fait aussi quand le constat est suspendu, pour
    /// qu'un véhicule qui s'y montre la lève sans attendre le retour des flux.
    fn anticipate(
        &mut self,
        gtfs: &StaticGtfs,
        days: &[ServiceDay],
        verdicts: &impl Verdicts,
        now_seconds: i64,
    ) -> Vec<MissedTrip> {
        let mut wanted: Map<String, ServiceRun> = Map::default();
        for (run, MissedTrip { date, reason, schedule, .. }) in &self.missed {
            if *reason != MissedReason::Orphan || self.restored_at.contains_key(run) {
                continue;
            }
            let Some(block_id) = &schedule.block_id else { continue };
            let Some(day) = days.iter().find(|day| day.date == *date) else { continue };

            let mut previous_arrival = schedule.arrival.time;
            let mut remaining = ANTICIPATED_MISSED_TRIPS;
            for trip_id in voiture_trips(gtfs, block_id) {
                if remaining == 0 {
                    break;
                }
                let circulates = gtfs.trips.get(trip_id).is_some_and(|meta| day.services.contains(&meta.service_id));
                let times = gtfs.trip_departures.get(trip_id).zip(gtfs.trip_arrivals.get(trip_id));
                let Some((&departure, &arrival)) = times.filter(|_| circulates) else { continue };
                if departure <= schedule.departure.time {
                    continue;
                }
                if departure - previous_arrival > ANTICIPATED_MISSED_TRIP_GAP {
                    break;
                }

                let next = trip_run(trip_id, date);
                // Un véhicule s'y est montré : la voiture est honorée à partir d'elle.
                if self.attached_at.contains_key(&next) || self.completed.contains(&next) {
                    break;
                }
                remaining -= 1;
                previous_arrival = arrival;
                if !verdicts.exempt(trip_id, day.midnight) && verdicts.judged(trip_id, day.midnight) {
                    wanted.insert(next, ServiceRun { trip_id: trip_id.clone(), date: date.clone() });
                }
            }
        }

        let dropped: Vec<String> = self
            .missed
            .iter()
            .filter(|(run, trip)| trip.reason == MissedReason::Anticipated && !wanted.contains_key(*run))
            .map(|(run, _)| run.clone())
            .collect();
        for run in &dropped {
            self.forget(run);
        }

        let mut added = Vec::new();
        for (run, ServiceRun { trip_id, date }) in wanted {
            if self.missed.contains_key(&run) {
                continue;
            }
            let Some(schedule) = schedule_of(gtfs, &trip_id) else { continue };
            let trip =
                MissedTrip { trip_id, date, reason: MissedReason::Anticipated, detected_at: now_seconds, schedule };
            self.missed.insert(run, trip.clone());
            added.push(trip);
        }
        added
    }

    /// Supprime la course à la main, pour sa journée : elle est publiée supprimée quoi qu'il arrive,
    /// jusqu'à ce qu'on la rétablisse (cf. [`MissedTrips::set_restored`]). Une course déjà constatée non
    /// honorée le devient à la main ; rétablie, elle est de nouveau supprimée. Faux pour une course que
    /// le GTFS ne décrit pas, ou déjà supprimée à la main et pas rétablie.
    pub fn cancel_manually(&mut self, gtfs: &StaticGtfs, run: &ServiceRun, now_seconds: i64) -> bool {
        let key = trip_run(&run.trip_id, &run.date);
        let previous = self.missed.get(&key);
        if previous.is_some_and(|trip| trip.reason == MissedReason::Manual) && !self.restored_at.contains_key(&key) {
            return false;
        }

        let schedule = previous.map(|trip| trip.schedule.clone()).or_else(|| schedule_of(gtfs, &run.trip_id));
        let Some(schedule) = schedule else { return false };
        self.restored_at.shift_remove(&key);
        let trip = MissedTrip {
            trip_id: run.trip_id.clone(),
            date: run.date.clone(),
            reason: MissedReason::Manual,
            detected_at: now_seconds,
            schedule,
        };
        self.missed.insert(key, trip);
        true
    }

    /// La course est-elle à publier supprimée ?
    pub fn is_cancelled(&self, trip_id: &str, date: &str, now_seconds: i64) -> bool {
        !self.missed.is_empty() && self.is_published_cancelled(&trip_run(trip_id, date), now_seconds)
    }

    /// Rétablit la course — elle repart de ce que publie le GTFS-RT source —, ou la supprime à nouveau.
    /// Faux pour une course qui n'est pas, ou plus, constatée non honorée.
    pub fn set_restored(&mut self, run: &str, restored: bool, now_seconds: i64) -> bool {
        if !self.missed.contains_key(run) {
            return false;
        }
        if restored {
            self.restored_at.entry(run.to_owned()).or_insert(now_seconds);
        } else {
            self.restored_at.shift_remove(run);
        }
        true
    }

    /// Les courses non honorées de la journée, rétablies comprises.
    pub fn list(&self) -> Vec<ListedMissedTrip> {
        self.missed
            .iter()
            .map(|(run, trip)| ListedMissedTrip {
                trip: trip.clone(),
                run: run.clone(),
                restored_at: self.restored_at.get(run).copied(),
            })
            .collect()
    }

    /// Le compte des courses non honorées (cf. [`MissedTripCounts`]).
    pub fn counts(&self, gtfs: &StaticGtfs, now_seconds: i64) -> MissedTripCounts {
        let days = service_days(gtfs, &[-1, 0, 1]);
        let mut counts = MissedTripCounts::default();
        for (run, MissedTrip { date, reason, schedule, .. }) in &self.missed {
            if self.restored_at.contains_key(run) {
                counts.restored += 1;
                continue;
            }
            if !self.is_published_cancelled(run, now_seconds) {
                counts.suspended += 1;
                continue;
            }
            counts.cancelled += 1;
            counts.anticipated += usize::from(*reason == MissedReason::Anticipated);
            let Some(day) = days.iter().find(|day| day.date == *date) else { continue };
            if day.midnight + schedule.departure.time > now_seconds {
                counts.upcoming += 1;
            } else if day.midnight + schedule.arrival.time >= now_seconds {
                counts.ongoing += 1;
            }
        }
        counts
    }
}

/// Le trip update annonce-t-il un écart à l'horaire théorique ? Un retard ou une avance, ou à défaut
/// un horaire qui s'en écarte de plus de `DEVIATION_TOLERANCE` : c'est du temps réel, quelqu'un
/// tient la course. Une course que personne ne tient ressort au contraire sans retard, à l'horaire
/// théorique exact.
///
/// L'arrivée se compare à l'arrivée théorique — le GTFS n'en porte pas d'autre —, et le départ
/// seulement à défaut d'arrivée : au premier arrêt, les deux se confondent.
pub fn deviates_from_schedule(trip_update: &TripUpdate, schedule: Option<Schedule>, midnight: i64) -> bool {
    let scheduled: FxHashMap<i64, i64> = schedule
        .into_iter()
        .flat_map(|schedule| schedule.iter())
        .filter_map(|stop| Some((stop.stop_sequence, midnight + stop.arrival?)))
        .collect();

    trip_update.stop_time_update.iter().any(|update| {
        let events = [update.arrival.as_ref(), update.departure.as_ref()];
        if events.iter().flatten().any(|event| event.delay.unwrap_or(0) != 0) {
            return true;
        }

        // Un rang que la source tait vaut 0, sa valeur par défaut.
        let expected = scheduled.get(&update.stop_sequence.unwrap_or(0).into());
        let announced = events.iter().flatten().filter_map(|event| event.time).find(|time| *time != 0);
        expected.zip(announced).is_some_and(|(expected, announced)| (announced - expected).abs() > DEVIATION_TOLERANCE)
    })
}

/// Ce que le GTFS dit de la course, tel qu'un constat le retient (cf. [`MissedTripSchedule`]) ; `None`
/// pour une course qu'il ne décrit pas, ou sans horaire.
pub fn schedule_of(gtfs: &StaticGtfs, trip_id: &str) -> Option<MissedTripSchedule> {
    let meta = gtfs.trips.get(trip_id)?;
    let stop_ids = gtfs.trip_stop_sequences.get(trip_id)?.stop_ids();
    Some(MissedTripSchedule {
        route_id: meta.route_id.clone(),
        direction_id: meta.direction_id,
        block_id: Some(meta.block_id.clone()).filter(|block_id| !block_id.is_empty()),
        departure: ScheduledStop { stop_id: stop_ids.first()?.clone(), time: *gtfs.trip_departures.get(trip_id)? },
        arrival: ScheduledStop { stop_id: stop_ids.last()?.clone(), time: *gtfs.trip_arrivals.get(trip_id)? },
    })
}

/// Les courses de la voiture, dans l'ordre de leur départ théorique, toutes journées de service confondues :
/// à chacun de ne garder que celles d'une journée (cf. `ServiceDay.services`).
fn voiture_trips<'a>(gtfs: &'a StaticGtfs, block_id: &str) -> &'a [Id] {
    let index = gtfs.derived.own::<OwnIndexes>().voiture_trips.get_or_init(|| {
        let mut index: FxHashMap<Id, Vec<Id>> = FxHashMap::default();
        for (trip_id, meta) in &gtfs.trips {
            if !meta.block_id.is_empty() {
                index.entry(meta.block_id.clone()).or_default().push(trip_id.clone());
            }
        }
        for trips in index.values_mut() {
            trips.sort_by_key(|trip_id| gtfs.trip_departures.get(trip_id).copied().unwrap_or(i64::MAX));
        }
        index
    });
    index.get(block_id).map_or(&[], Vec::as_slice)
}

/// Les index que TCAR tire du GTFS, bâtis à la première demande et oubliés avec lui.
#[derive(Default)]
struct OwnIndexes {
    /// Voiture (`block_id`) → ses courses, toutes journées confondues, par départ théorique (cf. `voiture_trips`).
    voiture_trips: OnceLock<FxHashMap<Id, Vec<Id>>>,
    /// Les quais de chaque entrée de [`LATE_ATTACHMENT_TRIPS`] (cf. `attachment_delay`).
    late_attachment_stops: OnceLock<Vec<LateAttachmentStops>>,
}

/// Les quais d'une entrée de [`LATE_ATTACHMENT_TRIPS`], pour un GTFS chargé.
struct LateAttachmentStops {
    route_id: &'static str,
    from: Set<Id>,
    to: Set<Id>,
    attached_by: Set<Id>,
}

/// Le temps qui sépare, à l'horaire théorique, le départ de la course de l'arrêt où le SAE lui rattache
/// enfin son véhicule (cf. `LATE_ATTACHMENT_TRIPS`), en secondes ; 0 pour une course qu'il rattache
/// dès le départ.
pub fn attachment_delay(gtfs: &StaticGtfs, trip_id: &str) -> i64 {
    let Some(meta) = gtfs.trips.get(trip_id) else { return 0 };
    if !LATE_ATTACHMENT_TRIPS.iter().any(|entry| *entry.route_id == *meta.route_id) {
        return 0;
    }

    let entries = gtfs.derived.own::<OwnIndexes>().late_attachment_stops.get_or_init(|| {
        let quays = |name: &str| gtfs.stop_name_index.get(&normalize_stop_name(name)).cloned().unwrap_or_default();
        LATE_ATTACHMENT_TRIPS
            .iter()
            .map(|entry| LateAttachmentStops {
                route_id: entry.route_id,
                from: quays(entry.from),
                to: quays(entry.to),
                attached_by: quays(entry.attached_by),
            })
            .collect()
    });

    let (Some(schedule), Some(departure)) = (gtfs.trip_stop_sequences.get(trip_id), gtfs.trip_departures.get(trip_id))
    else {
        return 0;
    };
    let (Some(first), Some(last)) = (schedule.stop_ids().first(), schedule.stop_ids().last()) else { return 0 };

    entries
        .iter()
        .filter(|entry| *entry.route_id == *meta.route_id && entry.from.contains(first) && entry.to.contains(last))
        .find_map(|entry| {
            let passage = schedule.iter().find(|stop| entry.attached_by.contains(stop.stop_id))?.arrival?;
            (passage > *departure).then_some(passage - departure)
        })
        .unwrap_or(0)
}

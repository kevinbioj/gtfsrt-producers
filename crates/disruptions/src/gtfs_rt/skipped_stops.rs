//! Les arrêts à sauter et les départs à annuler, et ce qu'ils font d'un trip update.

use std::ops::Deref;
use std::sync::Arc;

use gtfsrt_common::gtfs_rt::{StopScheduleRelationship, StopTimeUpdate, TripScheduleRelationship, TripUpdate};
use rustc_hash::FxHashSet;

use super::alert_periods::is_active;
use super::static_gtfs::{OrderedStop, StaticGtfs};
use super::trip_schedules::{Schedule, TripStop};
use crate::ai::analyze_alert::AlertPeriod;
use crate::utils::collections::{Id, Map, Set};

/// Des quais à sauter sur une ligne, dans un sens, pour les courses de certains tracés seulement —
/// ou de tous (`None`) : une modification restreinte à un tracé ne touche pas les courses des autres.
/// Seulement pour les courses qui passent à l'une des bornes d'une suite d'arrêts supprimés pendant
/// l'une des périodes (cf. `passes_during`) : une déviation qui commence ce soir se lit dès ce matin sur
/// les courses de ce soir.
#[derive(Clone, Debug)]
pub struct SkipBucket {
    pub direction_id: i64,
    pub pattern_ids: Option<Arc<Set<Id>>>,
    pub periods: Arc<[AlertPeriod]>,
    pub stop_ids: Arc<Set<Id>>,
}

/// routeId → buckets d'arrêts à sauter (SKIPPED), par sens et par tracé.
pub type SkipIndex = Map<Id, Vec<SkipBucket>>;

/// Des départs annulés : pour les courses de certains tracés seulement — ou de tous (`None`) —, et les
/// jours où leur départ tombe dans l'une de ces périodes.
#[derive(Clone, Debug)]
pub struct CancelEntry {
    pub pattern_ids: Option<Arc<Set<Id>>>,
    pub periods: Arc<[AlertPeriod]>,
}

/// Une tranche horaire de départs annulés sur une ligne et dans un sens — heure locale, secondes depuis
/// minuit, bornes comprises ; `None` l'une et l'autre : toute la journée. Une fin avant le début passe
/// minuit.
#[derive(Clone, Debug)]
pub struct CancelWindow {
    pub entry: CancelEntry,
    pub from: Option<i64>,
    pub to: Option<i64>,
}

impl Deref for CancelWindow {
    type Target = CancelEntry;

    fn deref(&self) -> &CancelEntry {
        &self.entry
    }
}

/// Les courses à annuler : désignées une à une par leur clé de course (cf. `course_key`), ou par tranche
/// horaire de leur départ, par ligne et sens. Vide, il n'annule rien.
#[derive(Clone, Debug, Default)]
pub struct CancelIndex {
    pub courses: Map<String, Vec<CancelEntry>>,
    pub windows: Map<(Id, i64), Vec<CancelWindow>>,
}

/// La course, sur la journée de service qui commence à `midnight`, est-elle annulée ?
///
/// C'est son propre départ qui se jauge à la période, et non l'instant où le feed est produit : le
/// 17:05 d'une modification qui court de 16:30 au lendemain 01:30 est annulé ce soir, pas demain —
/// quand bien même le feed de ce soir porte déjà les courses de demain.
pub fn is_cancelled(index: &CancelIndex, gtfs: &StaticGtfs, trip_id: &str, midnight: i64) -> bool {
    if index.courses.is_empty() && index.windows.is_empty() {
        return false;
    }

    let Some(departure) = gtfs.trip_departures.get(trip_id) else { return false };
    let pattern = gtfs.trip_patterns.get(trip_id);
    let applies =
        |entry: &CancelEntry| concerns(&entry.pattern_ids, pattern) && is_active(&entry.periods, midnight + departure);

    let entries = gtfs.trip_course_keys.get(trip_id).and_then(|key| index.courses.get(&**key));
    if entries.is_some_and(|entries| entries.iter().any(applies)) {
        return true;
    }

    let Some(trip) = gtfs.trips.get(trip_id) else { return false };
    let Some(windows) = index.windows.get(&(trip.route_id.clone(), trip.direction_id)) else { return false };

    // L'heure qu'affiche l'horloge au départ : une course de 25:10 part à 01:10.
    let clock = departure % 86_400;
    windows.iter().any(|window| in_window(window.from, window.to, clock) && applies(window))
}

/// Ces tracés — tous, à défaut de liste — comprennent-ils celui-ci ? Un tracé inconnu n'est d'aucune liste.
fn concerns(pattern_ids: &Option<Arc<Set<Id>>>, pattern: Option<&Id>) -> bool {
    pattern_ids.as_ref().is_none_or(|ids| pattern.is_some_and(|pattern| ids.contains(pattern)))
}

/// Un départ, en secondes depuis minuit à l'horloge, tombe-t-il dans la tranche ?
pub fn in_window(from: Option<i64>, to: Option<i64>, clock: i64) -> bool {
    let (from, to) = (from.unwrap_or(0), to.unwrap_or(86_399));
    if from <= to { clock >= from && clock <= to } else { clock >= from || clock <= to }
}

/// La course passe-t-elle à l'une de ces bornes pendant l'une des périodes ? Une déviation ne vaut que
/// pour les courses qui la rencontrent : c'est leur passage théorique à ses bornes qui se jauge, et non
/// leur départ — le 14:50 qui atteint à 15:10 une déviation de 15:00 à 16:00 la prend, le 15:55 qui ne
/// l'atteint qu'à 16:20 ne la prend pas.
///
/// `passages` se comptent en secondes depuis `midnight`, comme [`TripStop::arrival`] ; ceux que
/// l'horaire ne donne pas sont ignorés, et faute d'aucun, c'est `fallback` — en secondes epoch — qui se
/// jauge.
pub fn passes_during(
    periods: &[AlertPeriod],
    midnight: i64,
    passages: impl IntoIterator<Item = Option<i64>>,
    fallback: i64,
) -> bool {
    if periods.is_empty() {
        return true;
    }
    let mut known = passages.into_iter().flatten().peekable();
    if known.peek().is_none() {
        return is_active(periods, fallback);
    }
    known.any(|seconds| is_active(periods, midnight + seconds))
}

/// Renvoie l'ensemble des stopId à sauter pour une course de cette ligne, dans ce sens, sur ce tracé.
/// Un tracé inconnu — course absente du GTFS — ne voit que les suppressions qui visent tous les tracés.
///
/// Sur son horaire théorique, les arrêts d'un bucket se regroupent en suites contiguës, qui sont les
/// tronçons déviés tels que la course les rencontre : chacune saute si la course passe à son premier
/// ou à son dernier arrêt pendant l'une des périodes (cf. `passes_during`). Sans horaire, ou sans la
/// journée de service, c'est `departs_at` qui se jauge, pour tout le bucket.
pub fn skipped_stop_ids(
    skip_index: &SkipIndex,
    route_id: &str,
    direction_id: i64,
    pattern_id: Option<&Id>,
    schedule: Option<Schedule>,
    midnight: Option<i64>,
    departs_at: i64,
) -> FxHashSet<Id> {
    let mut stop_ids = FxHashSet::default();

    for bucket in skip_index.get(route_id).into_iter().flatten() {
        if bucket.direction_id != direction_id || !concerns(&bucket.pattern_ids, pattern_id) {
            continue;
        }

        let (Some(schedule), Some(midnight)) = (schedule, midnight) else {
            if is_active(&bucket.periods, departs_at) {
                stop_ids.extend(bucket.stop_ids.iter().cloned());
            }
            continue;
        };

        let stops: Vec<TripStop> = schedule.iter().collect();
        for run in stops.split(|stop| !bucket.stop_ids.contains(stop.stop_id)) {
            let [Some(first), Some(last)] = [run.first(), run.last()] else { continue };
            if passes_during(&bucket.periods, midnight, [first.arrival, last.arrival], departs_at) {
                stop_ids.extend(run.iter().map(|stop| stop.stop_id.clone()));
            }
        }
    }

    stop_ids
}

/// Marque en SKIPPED les arrêts supprimés d'un trip, jaugés à son passage aux bornes de chaque
/// tronçon dévié sur la journée de service qui commence à `midnight` — ou, faute de la connaître, à
/// `departs_at` (cf. `skipped_stop_ids`). Deux cas :
///  1. arrêt présent dans le GTFS-RT → on le bascule en SKIPPED (temps retirés) ;
///  2. arrêt supprimé mais ABSENT du GTFS-RT (la source l'a retiré) → on le réinsère comme entrée
///     SKIPPED, à sa position (stop_sequence issu de l'horaire théorique du trip).
///
/// Les terminus que la course dessert encore sont préservés dans les deux cas (cf.
/// `keep_effective_termini`).
pub fn apply_skipped_stops(
    trip_update: &mut TripUpdate,
    route_id: &str,
    skip_index: &SkipIndex,
    gtfs: &StaticGtfs,
    midnight: Option<i64>,
    departs_at: i64,
) {
    if trip_update.stop_time_update.is_empty() {
        return;
    }

    let trip = trip_update.trip.as_ref();
    let direction_id = trip.and_then(|trip| trip.direction_id).unwrap_or(0).into();
    let trip_id = trip.and_then(|trip| trip.trip_id.as_deref()).filter(|trip_id| !trip_id.is_empty());
    // L'horaire théorique date le passage aux bornes, sert au garde-fou (terminus de la course) puis à
    // la réinsertion.
    let schedule = trip_id.and_then(|trip_id| gtfs.trip_stop_sequences.get(trip_id));
    let pattern_id = trip_id.and_then(|trip_id| gtfs.trip_patterns.get(trip_id));
    let mut stop_ids = skipped_stop_ids(skip_index, route_id, direction_id, pattern_id, schedule, midnight, departs_at);
    if let Some(schedule) = schedule {
        keep_effective_termini(&mut stop_ids, schedule, gtfs, route_id, direction_id);
    }
    if stop_ids.is_empty() {
        return;
    }

    // 1. Arrêts déjà présents → bascule en SKIPPED.
    let mut present_ids: FxHashSet<String> = FxHashSet::default();
    for stop_time_update in &mut trip_update.stop_time_update {
        let Some(stop_id) = stop_time_update.stop_id.clone().filter(|stop_id| !stop_id.is_empty()) else { continue };
        if stop_ids.contains(stop_id.as_str()) {
            stop_time_update.schedule_relationship = Some(StopScheduleRelationship::Skipped as i32);
            stop_time_update.arrival = None;
            stop_time_update.departure = None;
        }
        present_ids.insert(stop_id);
    }

    // 2. Arrêts supprimés absents du GTFS-RT → réinsertion (à partir de l'horaire théorique du trip).
    let missing = schedule.into_iter().flat_map(|schedule| schedule.iter());
    let inserted: Vec<StopTimeUpdate> = missing
        .filter(|stop| stop_ids.contains(stop.stop_id) && !present_ids.contains(&**stop.stop_id))
        .map(|stop| declared(&stop, StopScheduleRelationship::Skipped))
        .collect();
    if !inserted.is_empty() {
        trip_update.stop_time_update.extend(inserted);
        trip_update.stop_time_update.sort_by_key(|update| update.stop_sequence.unwrap_or(0));
    }
}

/// Un arrêt de l'horaire théorique, sans horaire à lui donner.
fn declared(stop: &TripStop, schedule_relationship: StopScheduleRelationship) -> StopTimeUpdate {
    StopTimeUpdate {
        stop_sequence: Some(stop.stop_sequence as u32),
        stop_id: Some(stop.stop_id.to_string()),
        schedule_relationship: Some(schedule_relationship.into()),
        ..Default::default()
    }
}

fn is_skipped(stop_time_update: &StopTimeUpdate) -> bool {
    stop_time_update.schedule_relationship == Some(StopScheduleRelationship::Skipped as i32)
}

/// Cette course annonce-t-elle au moins un arrêt supprimé ? Sans temps réel ni suppression, il ne
/// reste d'elle que le NO_DATA de son premier arrêt — rien que l'horaire théorique ne dise déjà. Elle
/// n'est alors pas publiée du tout, qu'elle vienne du flux source ou du théorique.
pub fn has_skipped_stops(trip_update: &TripUpdate) -> bool {
    trip_update.stop_time_update.iter().any(is_skipped)
}

/// Réduit un trip update à ce qu'on sait de sûr d'une course sans temps réel : qu'elle circule, et
/// quels arrêts elle ne dessert pas. Ses horaires, eux, ne valent rien et ne doivent pas être
/// diffusés — la source rebadge le théorique en temps réel sur les lignes hors
/// `REALTIME_LINES`, et une course qu'elle ignore n'en a tout simplement aucun. Les
/// suppressions d'arrêt, elles, viennent des alertes et non de la source : elles restent exploitables.
///
/// Le premier arrêt de l'horaire théorique ouvre donc la liste en NO_DATA, qui vaut « pas de temps
/// réel ici » pour lui comme pour toute la suite de la course, et le distingue d'une course qu'on
/// aurait passée sous silence. Sauf lorsqu'il est lui-même supprimé : la suppression prime, elle en
/// dit davantage. Suivent les arrêts supprimés.
///
/// Une course dont l'horaire théorique est introuvable — un GTFS antérieur au service en cours — et
/// qui ne saute aucun arrêt se retrouve sans stopTimeUpdate : elle n'a alors plus rien à dire, et
/// `create_feed` l'écarte à l'émission.
pub fn declare_no_realtime(trip_update: &mut TripUpdate, schedule: Option<Schedule>) {
    trip_update.stop_time_update.retain(is_skipped);

    // L'horaire étant trié, un premier arrêt supprimé est nécessairement le premier des SKIPPED.
    let origin = schedule.and_then(|schedule| schedule.first());
    let first_skipped = trip_update.stop_time_update.first().and_then(|update| update.stop_id.as_deref());
    if let Some(origin) = origin.filter(|origin| first_skipped != Some(&**origin.stop_id)) {
        trip_update.stop_time_update.insert(0, declared(&origin, StopScheduleRelationship::NoData));
    }

    // Retard global calculé sur du faux temps réel → sans objet.
    trip_update.delay = None;
}

/// Annonce la course annulée. Rien d'autre ne tient : ni ses horaires ni ses arrêts supprimés n'ont
/// plus d'objet, et le seul descripteur suffit à la désigner.
pub fn declare_cancelled(trip_update: &mut TripUpdate) {
    if let Some(trip) = &mut trip_update.trip {
        trip.schedule_relationship = Some(TripScheduleRelationship::Canceled as i32);
    }
    trip_update.stop_time_update.clear();
    trip_update.delay = None;
}

/// Écarte des arrêts à sauter les TERMINUS que la course dessert encore. Quand le GTFS a déjà intégré
/// une interruption, il tronque les courses au point de rebroussement : ce point devient leur terminus,
/// et le tronçon supprimé commence juste après. L'annoncer supprimé serait faux — une course qui finit
/// là s'y arrête bel et bien, et n'aurait plus aucun terminus desservi.
///
/// La coupure se reconnaît au VOISIN : sur l'itinéraire complet de la ligne, l'arrêt situé AU-DELÀ du
/// terminus (donc hors de la course) est lui aussi supprimé. Sans ce test, on interdirait du même coup
/// les suppressions de terminus légitimes, celles où le GTFS n'a PAS encore été mis à jour (« terminus
/// provisoire Technopôle, arrêt non desservi ESIGELEC » : ESIGELEC termine l'itinéraire, rien au-delà).
fn keep_effective_termini(
    stop_ids: &mut FxHashSet<Id>,
    schedule: Schedule,
    gtfs: &StaticGtfs,
    route_id: &str,
    direction_id: i64,
) {
    let (Some(first), Some(last)) = (schedule.first(), schedule.last()) else { return };
    let sequences = gtfs.route_stop_sequences.get(route_id).and_then(|directions| directions.get(&direction_id));
    let sequences = sequences.map_or(&[][..], Vec::as_slice);

    // Le début de la course a son au-delà en amont de l'itinéraire, la fin en aval.
    let effective: Vec<&Id> = [(first.stop_id, -1), (last.stop_id, 1)]
        .into_iter()
        .filter(|(stop_id, step)| stop_ids.contains(*stop_id) && is_truncated_at(sequences, stop_id, *step, stop_ids))
        .map(|(stop_id, _)| stop_id)
        .collect();
    for stop_id in effective {
        stop_ids.remove(stop_id);
    }
}

/// Vrai si l'arrêt voisin de `stop_id`, au-delà du terminus de la course, est lui aussi supprimé.
fn is_truncated_at(sequences: &[Arc<[OrderedStop]>], stop_id: &Id, step: isize, stop_ids: &FxHashSet<Id>) -> bool {
    sequences.iter().any(|sequence| {
        let index = sequence.iter().position(|stop| stop.stop_id == *stop_id);
        let beyond = index.and_then(|index| index.checked_add_signed(step)).and_then(|index| sequence.get(index));
        beyond.is_some_and(|beyond| stop_ids.contains(&beyond.stop_id))
    })
}

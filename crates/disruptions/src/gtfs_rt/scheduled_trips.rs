use gtfsrt_common::gtfs_rt::{
    StopScheduleRelationship, StopTimeUpdate, TripDescriptor, TripScheduleRelationship, TripUpdate,
};
use rustc_hash::FxHashSet;

use super::service_days::{ServiceDay, service_days_between, trip_run};
use super::skipped_stops::{
    CancelIndex, SkipIndex, apply_skipped_stops, declare_cancelled, declare_no_realtime, has_skipped_stops,
    is_cancelled,
};
use super::static_gtfs::{StaticGtfs, TripMeta, start_time_of};
use crate::config::{FINISHED_TRIP_RETENTION, TRIP_UPDATES_HORIZON};
use crate::network::local_id;
use crate::utils::collections::{Id, Map};

/// Les trip updates des courses dont le flux source ne parle pas, reconstruits depuis le seul horaire
/// théorique. Le flux du SAEIV ne porte que ses propres lignes — les scolaires, les Filo'r et quelques
/// lignes régulières lui échappent — et une suppression d'arrêt qui les touche n'aurait sinon aucune
/// course où s'annoncer. Il en va de même des réseaux relayés, dont le GTFS porte aussi les courses :
/// chacune sort sous son réseau (cf. `Networks`).
///
/// Une course annulée par une modification y figure toujours, annulée (cf. [`is_cancelled`]), tout comme
/// celle que `missed` dit non honorée faute de matériel (cf. `MissedTrips`).
///
/// Est retenue toute course qui part dans les vingt-quatre heures (cf. [`TRIP_UPDATES_HORIZON`]) et n'est
/// pas arrivée à son terminus depuis plus d'une heure (cf. [`FINISHED_TRIP_RETENTION`]) : la fenêtre
/// glisse, et le soir porte déjà les courses du lendemain matin. `covered` porte les courses que le flux
/// source a déjà servies, journée de service comprise (cf. [`trip_run`]) : ce qu'il annonce l'emporte
/// toujours sur ce qu'on déduit du théorique, mais seulement pour la journée qu'il sert — celle d'hier
/// qui roule encore après minuit n'est pas couverte par son homonyme d'aujourd'hui.
///
/// Chaque course déclare la journée de service dont elle relève. Sans elle, le consommateur doit la
/// deviner, et à minuit passé la journée d'hier est encore ouverte — une course reconstruite pour ce
/// soir passerait alors pour avoir roulé la veille au soir, les vingt-quatre heures à venir étant
/// publiées d'un bloc.
///
/// Chaque course en ressort réduite à ce qu'on en sait de sûr (cf. [`declare_no_realtime`]) : son premier
/// arrêt en `NO_DATA`, puis ses arrêts supprimés — la forme même que prennent les courses du flux source
/// sur les lignes sans vrai temps réel. Encore faut-il qu'elle en supprime un : une course reconstruite
/// n'a par définition aucun temps réel, et sans suppression il ne resterait d'elle que ce `NO_DATA`, qui
/// n'apprend rien de plus que l'horaire théorique.
pub fn scheduled_trip_updates(
    gtfs: &StaticGtfs,
    skip_index: &SkipIndex,
    cancel_index: &CancelIndex,
    covered: &FxHashSet<String>,
    missed: impl Fn(&str) -> bool,
    now_seconds: i64,
) -> Map<String, TripUpdate> {
    let mut trip_updates = Map::default();
    let horizon = now_seconds + TRIP_UPDATES_HORIZON;
    let retained_since = now_seconds - FINISHED_TRIP_RETENTION;

    for ServiceDay { date, midnight, services } in service_days_between(gtfs, retained_since, horizon) {
        for trip_id in services.iter().filter_map(|service_id| gtfs.service_trips.get(service_id)).flatten() {
            // La dernière arrivée, et non le départ : une course commencée il y a vingt minutes dessert
            // encore des arrêts. Arrivée à son terminus, elle reste encore une heure dans le feed. Au-delà
            // de l'horizon, elle attendra que la fenêtre la rattrape.
            let (Some(departure), Some(arrival)) = (gtfs.trip_departures.get(trip_id), gtfs.trip_arrivals.get(trip_id))
            else {
                continue;
            };
            let departs_at = midnight + departure;
            if midnight + arrival < retained_since || departs_at >= horizon {
                continue;
            }
            let run = trip_run(trip_id, &date);
            if covered.contains(&run) {
                continue;
            }
            let Some(meta) = gtfs.trips.get(trip_id) else { continue };

            let trip_update = if is_cancelled(cancel_index, gtfs, trip_id, midnight) || missed(&run) {
                Some(build_cancellation(gtfs, trip_id, meta, &date, now_seconds))
            } else {
                build_trip_update(gtfs, skip_index, trip_id, meta, &date, midnight, departs_at, now_seconds)
            };
            let Some(trip_update) = trip_update else { continue };

            // L'identifiant porte la journée de service comme le descripteur, et pour la même raison : deux
            // occurrences d'une même course peuvent circuler ensemble — celle d'hier qui s'achève après
            // minuit et celle d'aujourd'hui qui part à « 25:10 » — et sous un identifiant nu, la seconde
            // écraserait la première.
            trip_updates.insert(format!("ET:{}:{}:{date}", gtfs.networks.of(trip_id), local_id(trip_id)), trip_update);
        }
    }
    trip_updates
}

fn descriptor(gtfs: &StaticGtfs, trip_id: &Id, meta: &TripMeta, start_date: &str) -> TripDescriptor {
    TripDescriptor {
        trip_id: Some(trip_id.to_string()),
        route_id: Some(meta.route_id.to_string()),
        direction_id: Some(meta.direction_id as u32),
        start_time: start_time_of(gtfs, trip_id),
        start_date: Some(start_date.to_owned()),
        ..Default::default()
    }
}

/// L'annulation d'une course absente du flux source : son descripteur, et rien d'autre.
fn build_cancellation(
    gtfs: &StaticGtfs,
    trip_id: &Id,
    meta: &TripMeta,
    start_date: &str,
    now_seconds: i64,
) -> TripUpdate {
    let trip = Some(descriptor(gtfs, trip_id, meta, start_date));
    let mut trip_update = TripUpdate { trip, timestamp: Some(now_seconds as u64), ..Default::default() };
    declare_cancelled(&mut trip_update);
    trip_update
}

/// Le trip update d'une course absente du flux source. Il part de l'horaire théorique tout entier pour
/// que les suppressions d'arrêt s'y appliquent comme sur une course relayée — avec le garde-fou des
/// terminus effectifs et les exceptions de desserte — avant d'être réduit à sa forme finale.
///
/// `None` pour une course qui ne supprime aucun arrêt : n'ayant aucun temps réel non plus, elle n'a rien
/// à annoncer.
#[allow(clippy::too_many_arguments)]
fn build_trip_update(
    gtfs: &StaticGtfs,
    skip_index: &SkipIndex,
    trip_id: &Id,
    meta: &TripMeta,
    start_date: &str,
    midnight: i64,
    departs_at: i64,
    now_seconds: i64,
) -> Option<TripUpdate> {
    let schedule = gtfs.trip_stop_sequences.get(trip_id)?;

    // La plupart des courses ne desservent aucun arrêt supprimé : autant le voir avant de les bâtir.
    let mut buckets = skip_index.get(&meta.route_id)?.iter();
    let may_skip = buckets.any(|bucket| {
        bucket.direction_id == meta.direction_id
            && schedule.stop_ids().iter().any(|stop_id| bucket.stop_ids.contains(stop_id))
    });
    if !may_skip {
        return None;
    }

    let mut trip = descriptor(gtfs, trip_id, meta, start_date);
    trip.schedule_relationship = Some(TripScheduleRelationship::Scheduled as i32);
    let stops = schedule.iter().map(|stop| StopTimeUpdate {
        stop_sequence: Some(stop.stop_sequence as u32),
        stop_id: Some(stop.stop_id.to_string()),
        schedule_relationship: Some(StopScheduleRelationship::Scheduled as i32),
        ..Default::default()
    });
    let mut trip_update = TripUpdate {
        trip: Some(trip),
        stop_time_update: stops.collect(),
        // Le relevé date de ce poll-ci : les suppressions sont réévaluées à chaque tour, et une course sans
        // horodatage passe pour périmée chez qui écarte ce qu'il ne peut pas dater. Le flux source horodate
        // les siennes, qu'on relaie telles quelles.
        timestamp: Some(now_seconds as u64),
        ..Default::default()
    };

    apply_skipped_stops(&mut trip_update, &meta.route_id, skip_index, gtfs, Some(midnight), departs_at);
    if !has_skipped_stops(&trip_update) {
        return None;
    }

    declare_no_realtime(&mut trip_update, Some(schedule));
    Some(trip_update)
}

//! Reporte le retard d'une course sur les suivantes du même bloc.
//!
//! La source ne parle que du présent : elle n'annonce une course qu'une fois le véhicule en service dessus, si bien qu'une
//! course qui ne peut PAS partir à l'heure (son véhicule est encore sur la précédente, à vingt minutes de son terminus)
//! reste publiée à l'horaire théorique jusqu'à la dernière minute. Le `block_id` du GTFS dit pourtant quelles courses un
//! même véhicule enchaîne, et dans quel ordre.
//!
//! Le report se fait de proche en proche : une course qui arrive avec vingt minutes de retard et repart dix minutes plus
//! tard (battement théorique) en emporte dix. Deux réserves y sont faites :
//!
//!  - un battement n'en est un que si les deux courses se touchent, terminus de l'une contre origine de l'autre. Le réseau
//!    compte huit pour cent d'enchaînements où le véhicule doit se déplacer à vide entre les deux : il n'y a là rien à
//!    absorber, et le retard passe entier ;
//!  - le retard ne se rattrape pas de lui-même. C'est vrai de la course suivante, de moins en moins ensuite, d'où
//!    [`PROPAGATION_MAX_TRIPS`].
//!
//! L'avance, elle, ne se reporte pas : une course ne part jamais avant son heure.

use gtfsrt_common::gtfs_rt::{
    StopScheduleRelationship, StopTimeEvent, StopTimeUpdate, TripDescriptor, TripScheduleRelationship, TripUpdate,
};

use crate::{
    config::{PROPAGATED_DELAY_MIN, PROPAGATED_UNCERTAINTY, PROPAGATION_HORIZON, PROPAGATION_MAX_TRIPS},
    entities::vehicle_descriptor,
    gtfs::{AnnouncedStop, Gtfs, Trip, TripStop},
    matching::TripMatch,
    siri::MonitoredJourney,
};

/// Une course à venir, dont le retard est déduit de celle qui la précède sur le même véhicule.
pub struct PredictedTrip {
    /// Son identifiant dans le feed (cf. [`TripMatch::key`]).
    pub key: String,
    /// Relevé d'où vient la prévision : c'est de lui que court le délai de garde de la course.
    pub recorded_at: i64,
    /// Fin théorique de la course.
    pub ends_at: i64,
    pub entity: TripUpdate,
}

/// L'appelant écarte les courses annulées : leur véhicule n'est pas là où on le croit.
pub fn propagate_delay(gtfs: &Gtfs, journey: &MonitoredJourney, matched: &TripMatch, now: i64) -> Vec<PredictedTrip> {
    let mut predicted = Vec::new();

    // Une course supplémentaire n'appartient à aucun bloc, et une course à l'heure n'a rien à reporter.
    let Some(mut previous) = matched.trip else { return predicted };
    // Le retard constaté à l'instant du relevé vaut pour l'arrivée au terminus : c'est l'hypothèse même du report.
    let mut delay = journey.delay.unwrap_or(0);
    if delay < PROPAGATED_DELAY_MIN {
        return predicted;
    }

    // Un bloc ne franchit pas la journée de service : celle de la course observée vaut pour toutes.
    let service_date = &matched.service_date;
    for trip in gtfs.following_trips(previous).take(PROPAGATION_MAX_TRIPS) {
        let (Some(departure), Some(arrival)) = (trip.departure(), trip.arrival()) else { break };
        if service_date.midnight + departure > now + PROPAGATION_HORIZON {
            break;
        }

        delay -= layover(gtfs, previous, trip);
        if delay < PROPAGATED_DELAY_MIN {
            break;
        }

        let descriptor = TripDescriptor {
            trip_id: Some(trip.id.to_string()),
            route_id: Some(trip.route_id.to_string()),
            direction_id: Some(trip.direction_id),
            start_date: Some(service_date.date.clone()),
            schedule_relationship: Some(TripScheduleRelationship::Scheduled.into()),
            ..Default::default()
        };
        predicted.push(PredictedTrip {
            key: format!("{}:{}", trip.id, service_date.date),
            recorded_at: journey.recorded_at,
            ends_at: service_date.midnight + arrival,
            entity: TripUpdate {
                trip: Some(descriptor),
                // Le véhicule est le cœur de la prévision : c'est parce que c'est LUI qui assurera cette course, et qu'il
                // est ailleurs, qu'elle partira en retard.
                vehicle: Some(vehicle_descriptor(journey)),
                stop_time_update: trip
                    .stops()
                    .iter()
                    .map(|stop| predicted_update(stop, service_date.midnight, delay))
                    .collect(),
                timestamp: Some(journey.recorded_at as u64),
                delay: Some(delay as i32),
                ..Default::default()
            },
        });
        previous = trip;
    }

    predicted
}

/// Le battement théorique entre deux courses enchaînées, en secondes : ce que le retard de la première peut absorber avant
/// de peser sur la seconde. Nul dès que le véhicule doit se déplacer entre les deux.
fn layover(gtfs: &Gtfs, previous: &Trip, next: &Trip) -> i64 {
    let (Some(terminus), Some(origin)) = (previous.last_stop(), next.first_stop()) else { return 0 };
    let (Some(arrival), Some(departure)) = (terminus.arrival, origin.departure) else { return 0 };

    let terminus = AnnouncedStop { stop_id: Some(&terminus.stop_id), stop_ref: "", name: "" };
    if gtfs.same_station(terminus, &origin.stop_id) { (departure - arrival).max(0) } else { 0 }
}

/// Un arrêt de la course à venir, tous ses horaires décalés du retard reporté.
fn predicted_update(stop: &TripStop, midnight: i64, delay: i64) -> StopTimeUpdate {
    let event = |seconds: i64| StopTimeEvent {
        time: Some(midnight + seconds + delay),
        delay: Some(delay as i32),
        scheduled_time: Some(midnight + seconds),
        uncertainty: Some(PROPAGATED_UNCERTAINTY),
    };
    let (arrival, departure) = (stop.arrival.map(event), stop.departure.map(event));

    // Un arrêt dont le GTFS n'écrit aucun horaire n'a pas d'heure à décaler.
    let known = arrival.is_some() || departure.is_some();
    let relationship = if known { StopScheduleRelationship::Scheduled } else { StopScheduleRelationship::NoData };

    StopTimeUpdate {
        stop_id: Some(stop.stop_id.to_string()),
        stop_sequence: Some(stop.sequence),
        arrival,
        departure,
        schedule_relationship: Some(relationship.into()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::CANDIDATE_DAY_OFFSETS,
        gtfs::tests::{MIDNIGHT, gtfs},
        matching::match_trip,
        service_days::service_days,
    };

    /// Retards reportés depuis T1, relevée à `hour` heures.
    fn propagated(delay: i64, hour: i64) -> Vec<(String, i32)> {
        let gtfs = gtfs();
        let now = MIDNIGHT + hour * 3600;
        let days = service_days(now, &CANDIDATE_DAY_OFFSETS);
        let journey = MonitoredJourney {
            journey_name: "T1".into(),
            origin_aimed_departure: Some(MIDNIGHT + 8 * 3600),
            recorded_at: now,
            delay: Some(delay),
            ..Default::default()
        };
        let matched = match_trip(&gtfs, &days, &journey);
        let predicted = propagate_delay(&gtfs, &journey, &matched, now);
        predicted.into_iter().map(|trip| (trip.key, trip.entity.delay.unwrap())).collect()
    }

    #[test]
    fn layovers_absorb_delays_unless_the_vehicle_has_to_move() {
        // Cinq minutes de battement avant T2 ; T3 part d'un autre arrêt que le terminus de T2.
        assert_eq!(propagated(600, 8), [("T2:20261222".into(), 300), ("T3:20261222".into(), 300)]);
        assert!(propagated(330, 8).is_empty());
        assert!(propagated(-600, 8).is_empty());
    }

    #[test]
    fn stops_at_the_horizon() {
        assert_eq!(propagated(600, 7), [("T2:20261222".into(), 300)]);
    }
}

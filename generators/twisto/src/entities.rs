//! Traduit une course du SAE en entités GTFS-RT.

use gtfsrt_common::gtfs_rt::{
    DropOffPickupType, ModifiedTripSelector, Position, StopScheduleRelationship, StopTimeEvent, StopTimeProperties,
    StopTimeUpdate, TripDescriptor, TripModifications, TripProperties, TripScheduleRelationship, TripUpdate,
    VehicleDescriptor, VehiclePosition, VehicleStopStatus,
};

use crate::{
    calls::{Resolution, ResolvedCall, resolve_calls},
    config::{INCOMING_AT_DISTANCE, STOPPED_AT_DISTANCE, STOPPED_AT_PROGRESS},
    gtfs::{Gtfs, TripStop},
    matching::TripMatch,
    modifications::{BuiltModifications, build_modifications, modifications_id},
    siri::{Boarding, MonitoredCall, MonitoredJourney},
};

pub struct BuiltEntities {
    pub vehicle_position: VehiclePosition,
    /// `None` lorsque la source n'annonce aucun horaire : il n'y aurait rien à publier.
    pub trip_update: Option<TripUpdate>,
    /// Ce qui sépare la course annoncée de son horaire théorique, lorsqu'elle s'en écarte.
    pub modifications: Option<Modified>,
    /// La course est annulée : la source n'en dessert plus aucun arrêt (cf. [`is_journey_cancelled`]).
    pub cancelled: bool,

    // Pour le journal :
    /// Quais retrouvés par leur seul rang (« NOKA12 → noka11 »).
    pub recovered_stops: Vec<String>,
    /// Arrêts supplémentaires décrits par une modification de course.
    pub added_stops: Vec<String>,
    /// Arrêts supplémentaires qu'aucune modification n'a su décrire.
    pub undescribed_stops: Vec<String>,
    /// Quais annoncés que rien ne rattache au GTFS.
    pub unknown_stops: Vec<String>,
    /// L'arrêt où la source situe le véhicule : son libellé et son rang.
    pub current_stop: Option<(String, u32)>,
}

/// Une course qui s'écarte de son horaire théorique.
pub struct Modified {
    pub trip_modifications: TripModifications,
    /// La course modifiée, pour les consommateurs qui savent lire les modifications. Elle double la course théorique, que
    /// le format destine à ceux qui ne le savent pas.
    pub trip_update: Option<TripUpdate>,
}

/// Tout ce que la source publie et que le format sait porter y passe : position et cap, quai courant et son rang, horaires
/// prévus ET théoriques de chaque arrêt annoncé, arrêts supprimés, arrêts supplémentaires, girouette, retard de la
/// course, et pour une course supplémentaire la destination qu'aucun GTFS ne donnerait.
pub fn build_entities(gtfs: &Gtfs, journey: &MonitoredJourney, matched: &TripMatch) -> BuiltEntities {
    let resolved = resolve_calls(gtfs, journey, matched);
    let cancelled = is_journey_cancelled(matched, &resolved);

    // Une course annulée ne dessert plus rien : il n'y a pas d'écart à décrire, seulement une absence.
    let BuiltModifications { entity, described, undescribed } =
        if cancelled { BuiltModifications::none(&resolved) } else { build_modifications(journey, matched, &resolved) };

    let trip = trip_descriptor(matched, cancelled);
    let vehicle = vehicle_descriptor(journey);
    let current = resolved.iter().position(|resolved| resolved.call.current);
    let location = current.and_then(|index| locate(gtfs, journey, matched, &resolved[index], described[index]));

    let stop_ids =
        |indices: &mut dyn Iterator<Item = usize>| indices.map(|index| resolved[index].stop_id.to_string()).collect();

    BuiltEntities {
        vehicle_position: VehiclePosition {
            trip: Some(trip.clone()),
            vehicle: Some(vehicle.clone()),
            position: Some(Position {
                latitude: Some(journey.latitude as f32),
                longitude: Some(journey.longitude as f32),
                bearing: Some(journey.bearing as f32),
                ..Default::default()
            }),
            current_stop_sequence: location.as_ref().and_then(|location| location.sequence),
            stop_id: location.as_ref().map(|location| location.stop_id.clone()),
            current_status: location.as_ref().map(|location| location.status.into()),
            timestamp: Some(journey.recorded_at as u64),
            ..Default::default()
        },
        trip_update: if cancelled {
            // Une course annulée ne dessert rien : le format veut qu'elle n'annonce aucun arrêt, et son retard n'a plus
            // d'objet. Le descripteur porte à lui seul toute l'information.
            Some(TripUpdate {
                trip: Some(trip),
                vehicle: Some(vehicle.clone()),
                timestamp: Some(journey.recorded_at as u64),
                ..Default::default()
            })
        } else {
            build_trip_update(journey, matched, trip, vehicle.clone(), &resolved, location.as_ref())
        },
        modifications: entity.map(|trip_modifications| Modified {
            trip_modifications,
            trip_update: build_modified_trip_update(journey, matched, vehicle, &resolved, &described),
        }),
        cancelled,
        recovered_stops: resolved
            .iter()
            .filter(|resolved| resolved.resolution == Resolution::Sequence)
            .map(|resolved| format!("{} → {}", resolved.call.stop_ref, resolved.stop_id))
            .collect(),
        added_stops: stop_ids(
            &mut (0..resolved.len()).filter(|&index| described[index] && !resolved[index].is_scheduled()),
        ),
        undescribed_stops: stop_ids(&mut undescribed.into_iter()),
        unknown_stops: resolved
            .iter()
            .filter(|resolved| resolved.resolution == Resolution::Unknown)
            .map(|resolved| resolved.call.stop_ref.clone())
            .collect(),
        current_stop: current.map(|index| {
            let ResolvedCall { call, stop_id, sequence, .. } = &resolved[index];
            (if call.stop_name.is_empty() { stop_id.to_string() } else { call.stop_name.clone() }, *sequence)
        }),
    }
}

fn trip_descriptor(matched: &TripMatch, cancelled: bool) -> TripDescriptor {
    let schedule_relationship = match matched.trip {
        _ if cancelled => TripScheduleRelationship::Canceled,
        Some(_) => TripScheduleRelationship::Scheduled,
        None => TripScheduleRelationship::New,
    };
    TripDescriptor {
        trip_id: Some(matched.trip_id.clone()),
        route_id: Some(matched.route_id.clone()),
        direction_id: Some(matched.direction_id),
        start_date: Some(matched.service_date.date.clone()),
        start_time: matched.start_time.clone(),
        schedule_relationship: Some(schedule_relationship.into()),
        modified_trip: None,
    }
}

/// Le véhicule tel que le feed le désigne : sa référence SAE, et son seul numéro de parc pour libellé
/// (« Keolis_5210 » → « 5210 »).
pub fn vehicle_descriptor(journey: &MonitoredJourney) -> VehicleDescriptor {
    let label = journey.vehicle_id.rsplit('_').next().unwrap_or(&journey.vehicle_id);
    VehicleDescriptor { id: Some(journey.vehicle_id.clone()), label: Some(label.to_owned()), ..Default::default() }
}

// --- Position du véhicule

/// Où le flux situe le véhicule : le quai, son rang, et ce que le véhicule y fait.
struct Location<'a> {
    stop_id: String,
    sequence: Option<u32>,
    status: VehicleStopStatus,
    /// L'arrêt de l'horaire théorique où le véhicule est à quai, lorsque c'est lui qui le désigne et non la source : elle
    /// ne publie plus cet arrêt, et c'est d'ici que la course tire de quoi l'annoncer quand même.
    deduced: Option<&'a TripStop>,
}

/// Où situer le véhicule. La source ne publie que son PROCHAIN arrêt : tant qu'il n'a pas quitté le précédent, elle
/// annonce déjà celui d'après, et le déclarer en route vers lui reviendrait à le faire partir avant l'heure. C'est ce qui
/// se voit le mieux à un terminus.
///
/// L'avancement sur le tronçon le dit : à zéro, le véhicule est à quai à l'arrêt précédent, que l'horaire théorique de la
/// course désigne. Faute de cet arrêt, le prochain reste ce qu'on a de mieux.
fn locate<'a>(
    gtfs: &Gtfs,
    journey: &MonitoredJourney,
    matched: &'a TripMatch,
    current: &ResolvedCall,
    described: bool,
) -> Option<Location<'a>> {
    // Un quai que le GTFS ignore ne se publie pas : son identifiant ne renvoie à rien chez le consommateur.
    if current.resolution == Resolution::Unknown {
        return None;
    }

    // Le rang d'un arrêt supplémentaire appartient à un autre arrêt de l'horaire théorique : il ne désigne pas l'arrêt
    // qui le précède, et rien ne dit alors d'où le véhicule vient.
    if !described && not_yet_departed(journey, current.call) {
        let previous = matched.stops().iter().rfind(|stop| stop.sequence < current.sequence);
        if let Some(previous) = previous.filter(|stop| gtfs.has_stop(&stop.stop_id)) {
            return Some(Location {
                stop_id: previous.stop_id.to_string(),
                sequence: Some(previous.sequence),
                status: VehicleStopStatus::StoppedAt,
                deduced: Some(previous),
            });
        }
    }

    Some(Location {
        stop_id: current.stop_id.to_string(),
        sequence: (!described).then_some(current.sequence),
        status: stop_status(journey, current.call),
        deduced: None,
    })
}

/// Le véhicule n'a pas encore quitté l'arrêt précédent : aucun avancement sur le tronçon qui mène au prochain arrêt, et
/// la distance qui l'en sépare est ce tronçon tout entier. Les deux sont exigés ensemble, un avancement nul seul se lisant
/// aussi bien comme une absence de mesure, et le prochain arrêt doit bien être le prochain.
fn not_yet_departed(journey: &MonitoredJourney, call: &MonitoredCall) -> bool {
    journey.link_progress == Some(0.0)
        && call.stops_away.unwrap_or(0.0) == 0.0
        && call.distance.zip(journey.link_distance).is_some_and(|(distance, link)| distance >= link)
}

/// Le statut du véhicule à son prochain arrêt, d'après la distance qui l'en sépare et l'avancement sur le tronçon. Faute
/// des deux, la mention d'approche tranche.
fn stop_status(journey: &MonitoredJourney, call: &MonitoredCall) -> VehicleStopStatus {
    let within = |limit| call.distance.is_some_and(|distance| distance <= limit);
    let arrived = journey.link_progress.is_some_and(|progress| progress >= STOPPED_AT_PROGRESS)
        && call.stops_away.unwrap_or(0.0) == 0.0;

    if within(STOPPED_AT_DISTANCE) || arrived {
        VehicleStopStatus::StoppedAt
    } else if within(INCOMING_AT_DISTANCE) || call.approaching {
        VehicleStopStatus::IncomingAt
    } else {
        VehicleStopStatus::InTransitTo
    }
}

// --- Horaires

/// La course est-elle annulée ?
///
/// La source ne déclare jamais une course annulée en tant que telle, mais elle dit, arrêt par arrêt, qu'un arrêt n'est pas
/// desservi : une course dont TOUS les arrêts annoncés sont dans ce cas ne dessert plus personne. Encore faut-il qu'elle
/// n'ait pas commencé (son premier arrêt annoncé doit être son origine) : une course dont seule la fin est supprimée a
/// bel et bien circulé, et ses derniers arrêts sautent un à un.
///
/// Une course supplémentaire n'est jamais annulée : on ne déclare pas l'existence d'une course pour dire dans le même
/// souffle qu'elle ne circule pas.
fn is_journey_cancelled(matched: &TripMatch, resolved: &[ResolvedCall]) -> bool {
    let (Some(origin), Some(first)) = (matched.stops().first(), resolved.first()) else { return false };
    first.sequence == origin.sequence && resolved.iter().all(|resolved| resolved.call.cancelled)
}

/// La course telle qu'elle sera publiée. `None` lorsqu'aucun arrêt n'apporte d'information, ni horaire ni suppression.
///
/// Seuls les arrêts de l'horaire théorique y figurent : le rang d'un arrêt supplémentaire y est celui d'un autre arrêt, et
/// c'est la course modifiée qui en rend compte.
fn build_trip_update(
    journey: &MonitoredJourney,
    matched: &TripMatch,
    trip: TripDescriptor,
    vehicle: VehicleDescriptor,
    resolved: &[ResolvedCall],
    location: Option<&Location>,
) -> Option<TripUpdate> {
    // Le format attend une suite de rangs croissante, ce que l'ordre de la course ne garantit pas lorsqu'elle s'écarte de
    // son horaire théorique.
    let mut scheduled: Vec<_> = resolved.iter().filter(|resolved| resolved.is_scheduled()).collect();
    scheduled.sort_by_key(|resolved| resolved.sequence);
    let mut stop_time_update: Vec<_> =
        scheduled.into_iter().map(|resolved| to_stop_time_update(resolved, Some(resolved.sequence))).collect();

    // L'arrêt où le véhicule est à quai, quand c'est l'horaire théorique qui le désigne : la source ne l'annonce plus, et
    // sans lui l'arrêt où le consommateur montre le véhicule serait le seul de la course sans temps réel.
    if let Some(stop) = location.and_then(|location| location.deduced) {
        let next_time = stop_time_update.iter().find_map(|update| update.arrival.or(update.departure)?.time);
        let stopped = stopped_at_update(journey, matched, stop, next_time);
        if let Some(stopped) = stopped
            && !stop_time_update.iter().any(|update| update.stop_sequence == stopped.stop_sequence)
        {
            stop_time_update.insert(0, stopped);
        }
    }

    let no_data = Some(StopScheduleRelationship::NoData.into());
    if stop_time_update.iter().all(|update| update.schedule_relationship == no_data) {
        return None;
    }

    // Une course supplémentaire n'a pas d'horaire théorique où lire sa destination : on la déclare ici, faute de quoi le
    // consommateur n'aurait qu'un identifiant de course inconnu.
    let headsign = (matched.trip.is_none() && !matched.headsign.is_empty()).then(|| matched.headsign.clone());

    Some(TripUpdate {
        trip: Some(trip),
        vehicle: Some(vehicle),
        stop_time_update,
        timestamp: Some(journey.recorded_at as u64),
        delay: journey.delay.map(|delay| delay as i32),
        trip_properties: headsign
            .map(|headsign| Box::new(TripProperties { trip_headsign: Some(headsign), ..Default::default() })),
    })
}

/// L'arrêt où le véhicule est à quai, annoncé depuis l'horaire théorique décalé du retard de la course : c'est de cette
/// même règle que la source tire les heures qu'elle annonce aux arrêts suivants.
///
/// L'heure reconstituée ne peut pas dépasser `not_after`, celle du prochain arrêt annoncé : la course décrirait sinon un
/// véhicule qui atteint son prochain arrêt avant d'avoir quitté le précédent.
fn stopped_at_update(
    journey: &MonitoredJourney,
    matched: &TripMatch,
    stop: &TripStop,
    not_after: Option<i64>,
) -> Option<StopTimeUpdate> {
    let event = |seconds: i64| {
        let scheduled_time = matched.service_date.midnight + seconds;
        let time = (scheduled_time + journey.delay.unwrap_or(0)).min(not_after.unwrap_or(i64::MAX));
        to_stop_time_event(Some(time), Some(scheduled_time))
    };
    let (arrival, departure) = (stop.arrival.and_then(event), stop.departure.and_then(event));
    arrival.or(departure)?;

    Some(StopTimeUpdate {
        stop_id: Some(stop.stop_id.to_string()),
        stop_sequence: Some(stop.sequence),
        arrival,
        departure,
        schedule_relationship: Some(StopScheduleRelationship::Scheduled.into()),
        ..Default::default()
    })
}

/// La même course, vue au travers des modifications qui la décrivent. Le format veut que son descripteur ne porte QUE le
/// renvoi aux modifications, de sorte qu'un consommateur qui n'en connaît pas le principe ne puisse pas la confondre avec
/// la course théorique.
///
/// Ses arrêts sont désignés par leur seul quai : les rangs de l'horaire théorique ne valent plus pour une course dont les
/// arrêts ont changé. Les arrêts que les modifications font disparaître n'y figurent plus, quand ceux que la source
/// supprime sans dévier restent annoncés comme sautés.
fn build_modified_trip_update(
    journey: &MonitoredJourney,
    matched: &TripMatch,
    vehicle: VehicleDescriptor,
    resolved: &[ResolvedCall],
    described: &[bool],
) -> Option<TripUpdate> {
    let stop_time_update: Vec<_> = resolved
        .iter()
        .zip(described)
        .filter(|(resolved, described)| resolved.is_scheduled() != **described)
        .map(|(resolved, _)| to_stop_time_update(resolved, None))
        .collect();
    if stop_time_update.is_empty() {
        return None;
    }

    let modified_trip = ModifiedTripSelector {
        modifications_id: Some(modifications_id(matched)),
        affected_trip_id: Some(matched.trip_id.clone()),
        start_date: Some(matched.service_date.date.clone()),
        ..Default::default()
    };
    Some(TripUpdate {
        trip: Some(TripDescriptor { modified_trip: Some(Box::new(modified_trip)), ..Default::default() }),
        vehicle: Some(vehicle),
        stop_time_update,
        timestamp: Some(journey.recorded_at as u64),
        delay: journey.delay.map(|delay| delay as i32),
        ..Default::default()
    })
}

fn to_stop_time_update(resolved: &ResolvedCall, stop_sequence: Option<u32>) -> StopTimeUpdate {
    let call = resolved.call;
    let update = |relationship: StopScheduleRelationship| StopTimeUpdate {
        stop_id: Some(resolved.stop_id.to_string()),
        stop_sequence,
        schedule_relationship: Some(relationship.into()),
        ..Default::default()
    };

    // Arrêt supprimé, ou que le véhicule traverse sans s'arrêter : ses horaires n'ont plus cours.
    if !resolved.is_served() {
        return update(StopScheduleRelationship::Skipped);
    }

    // L'heure constatée l'emporte sur l'heure prévue, et surtout elle est parfois la SEULE que la source publie : à un
    // terminus, elle annonce l'heure à laquelle le véhicule est arrivé plutôt qu'une heure d'arrivée à venir.
    let arrival = to_stop_time_event(call.actual_arrival.or(call.expected_arrival), call.aimed_arrival);
    let departure = to_stop_time_event(call.actual_departure.or(call.expected_departure), call.aimed_departure);

    // Aucun horaire annoncé : la source dit expressément n'avoir rien à en dire (`noReport`).
    if arrival.is_none() && departure.is_none() {
        return update(StopScheduleRelationship::NoData);
    }

    StopTimeUpdate {
        arrival,
        departure,
        stop_time_properties: to_stop_time_properties(call),
        ..update(StopScheduleRelationship::Scheduled)
    }
}

/// L'heure prévue, le retard qu'elle représente, et l'heure théorique qui l'a produit. `None` sans heure prévue.
fn to_stop_time_event(expected: Option<i64>, aimed: Option<i64>) -> Option<StopTimeEvent> {
    let time = expected?;
    Some(StopTimeEvent {
        time: Some(time),
        delay: aimed.map(|aimed| (time - aimed) as i32),
        scheduled_time: aimed,
        uncertainty: None,
    })
}

/// La girouette affichée à l'arrêt et l'interdiction de monter, s'il y en a une.
fn to_stop_time_properties(call: &MonitoredCall) -> Option<Box<StopTimeProperties>> {
    let stop_headsign = Some(&call.destination_display).filter(|headsign| !headsign.is_empty()).cloned();
    let pickup_type = (call.boarding == Boarding::Forbidden).then_some(DropOffPickupType::None.into());
    (stop_headsign.is_some() || pickup_type.is_some())
        .then(|| Box::new(StopTimeProperties { stop_headsign, pickup_type, ..Default::default() }))
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::gtfs_rt::ReplacementStop;

    use super::*;
    use crate::{
        config::CANDIDATE_DAY_OFFSETS,
        gtfs::tests::{MIDNIGHT, gtfs},
        matching::match_trip,
        service_days::service_days,
    };

    const HOUR: i64 = 3600;

    /// Un arrêt annoncé avec une minute de retard, `minutes` après 8 h.
    fn call(stop_ref: &str, order: u32, minutes: i64) -> MonitoredCall {
        let aimed = MIDNIGHT + 8 * HOUR + minutes * 60;
        MonitoredCall {
            stop_ref: stop_ref.into(),
            order,
            aimed_arrival: Some(aimed),
            expected_arrival: Some(aimed + 60),
            current: order == 2,
            ..Default::default()
        }
    }

    /// T1 dessert aaaa01, bbbb01, cccc01 et dddd01, de 8 h 00 à 8 h 30.
    fn build(calls: Vec<MonitoredCall>, edit: impl Fn(&mut MonitoredJourney)) -> BuiltEntities {
        let gtfs = gtfs();
        let days = service_days(MIDNIGHT + 8 * HOUR, &CANDIDATE_DAY_OFFSETS);
        let mut journey = MonitoredJourney {
            vehicle_id: "Keolis_1".into(),
            line_ref: "5".into(),
            journey_name: "T1".into(),
            origin_aimed_departure: Some(MIDNIGHT + 8 * HOUR),
            recorded_at: MIDNIGHT + 8 * HOUR,
            delay: Some(60),
            calls,
            ..Default::default()
        };
        edit(&mut journey);
        build_entities(&gtfs, &journey, &match_trip(&gtfs, &days, &journey))
    }

    fn stops(update: &TripUpdate) -> Vec<(Option<u32>, &str, i32)> {
        let stop = |stop: &'_ StopTimeUpdate| (stop.stop_sequence, stop.schedule_relationship.unwrap());
        update
            .stop_time_update
            .iter()
            .map(|update| (stop(update).0, update.stop_id.as_deref().unwrap(), stop(update).1))
            .collect()
    }

    #[test]
    fn publishes_calls_in_schedule_order() {
        let built = build(vec![call("BBBB01", 2, 10), call("DDDD01", 4, 30), call("CCCC07", 3, 20)], |_| {});
        assert!(built.modifications.is_none());
        assert_eq!(built.recovered_stops, ["CCCC07 → cccc01"]);

        let update = built.trip_update.unwrap();
        assert_eq!(stops(&update), [(Some(2), "bbbb01", 0), (Some(3), "cccc01", 0), (Some(4), "dddd01", 0)]);
        assert_eq!(update.stop_time_update[0].arrival.unwrap().delay, Some(60));
    }

    #[test]
    fn a_vehicle_that_has_not_departed_is_at_the_previous_stop() {
        let mut next = call("BBBB01", 2, 10);
        next.distance = Some(500.0);
        let built = build(vec![next], |journey| {
            journey.link_distance = Some(500.0);
            journey.link_progress = Some(0.0);
            journey.delay = Some(3600);
        });

        let position = &built.vehicle_position;
        assert_eq!((position.stop_id.as_deref(), position.current_stop_sequence), (Some("aaaa01"), Some(1)));
        assert_eq!(position.current_status, Some(VehicleStopStatus::StoppedAt.into()));

        // Le retard annoncé dépasserait l'heure du prochain arrêt : elle fait borne.
        let update = built.trip_update.unwrap();
        assert_eq!(stops(&update), [(Some(1), "aaaa01", 0), (Some(2), "bbbb01", 0)]);
        assert_eq!(update.stop_time_update[0].departure.unwrap().delay, Some(11 * 60));
    }

    #[test]
    fn a_trip_skipping_every_stop_from_its_origin_is_cancelled() {
        let cancelled = |stop_ref, order| MonitoredCall { cancelled: true, ..call(stop_ref, order, 0) };

        let built = build(vec![cancelled("AAAA01", 1), cancelled("BBBB01", 2)], |_| {});
        assert!(built.cancelled);
        assert!(built.trip_update.unwrap().stop_time_update.is_empty());

        let built = build(vec![cancelled("BBBB01", 2), cancelled("CCCC01", 3)], |_| {});
        assert!(!built.cancelled);
        assert_eq!(stops(&built.trip_update.unwrap()), [(Some(2), "bbbb01", 1), (Some(3), "cccc01", 1)]);
    }

    #[test]
    fn stays_silent_without_realtime() {
        let silent = MonitoredCall { expected_arrival: None, ..call("BBBB01", 2, 10) };
        assert!(build(vec![silent], |_| {}).trip_update.is_none());
        assert!(build(vec![], |_| {}).trip_update.is_none());
    }

    #[test]
    fn unknown_stops_are_not_published() {
        let built = build(vec![call("ZZZZ01", 2, 10), call("CCCC01", 3, 20)], |_| {});
        assert_eq!(built.unknown_stops, ["ZZZZ01"]);
        assert_eq!(built.vehicle_position.stop_id, None);
        assert_eq!(stops(&built.trip_update.unwrap()), [(Some(3), "cccc01", 0)]);
    }

    #[test]
    fn replaces_the_stops_a_detour_leaves_out() {
        // xxxx01 au lieu de cccc01, que la source passe sous silence.
        let built = build(vec![call("BBBB01", 2, 10), call("XXXX01", 3, 22), call("DDDD01", 4, 30)], |_| {});
        assert_eq!(built.added_stops, ["xxxx01"]);
        assert_eq!(stops(&built.trip_update.unwrap()), [(Some(2), "bbbb01", 0), (Some(4), "dddd01", 0)]);

        let modified = built.modifications.unwrap();
        assert_eq!(
            stops(&modified.trip_update.unwrap()),
            [(None, "bbbb01", 0), (None, "xxxx01", 0), (None, "dddd01", 0)]
        );
        let modification = &modified.trip_modifications.modifications[0];
        assert_eq!(modification.start_stop_selector.as_ref().unwrap().stop_id.as_deref(), Some("cccc01"));
        assert_eq!(modification.end_stop_selector, modification.start_stop_selector);
        // Le temps de parcours se compte depuis bbbb01.
        let replacement = ReplacementStop { travel_time_to_stop: Some(12 * 60), stop_id: Some("xxxx01".into()) };
        assert_eq!(modification.replacement_stops, [replacement]);
    }

    #[test]
    fn extends_a_trip_past_its_last_stop() {
        let built = build(vec![call("DDDD01", 4, 30), call("XXXX01", 5, 30)], |_| {});
        let modified = built.modifications.unwrap();
        let replacements = &modified.trip_modifications.modifications[0].replacement_stops;
        let times: Vec<_> = replacements.iter().map(|stop| stop.travel_time_to_stop.unwrap()).collect();
        // dddd01 se remplace par lui-même, dix minutes après cccc01 ; la suite reste strictement croissante.
        assert_eq!(times, [600, 601]);
    }

    #[test]
    fn detours_through_unknown_stops_are_left_undescribed() {
        let calls = vec![call("BBBB01", 2, 10), call("XXXX01", 3, 20), call("ZZZZ01", 4, 25), call("DDDD01", 5, 30)];
        let built = build(calls, |_| {});
        assert!(built.modifications.is_none());
        assert_eq!(built.undescribed_stops, ["xxxx01"]);
    }
}

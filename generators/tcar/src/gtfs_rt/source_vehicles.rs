use std::sync::LazyLock;

use gtfsrt_common::gtfs_rt::{FeedMessage, VehiclePosition};
use gtfsrt_disruptions::utils::collections::{Id, Map};
use regex::Regex;

/// Le numéro de parc d'un identifiant de véhicule du SAE, « 6232 », ou `None` s'il n'en porte pas. Le
/// flux des positions l'écrit « TCAR:TCAR:Vehicle::6232:LOC », le SIRI-Lite et l'ancien format
/// « TCAR:Vehicle::6232:LOC » : seul ce qui suit « Vehicle:: » est sûr.
pub fn source_vehicle_id(id: &str) -> Option<Id> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new("Vehicle::([^:]+)").expect("motif valide"));
    Some(NUMBER.captures(id)?[1].into())
}

/// Les relevés du flux des positions, un par véhicule, au format qu'attend le reste du relevé.
///
/// Le flux suit la table du SAE, une entité par course (« VM:TCAR:<course> ») :
///
///  - un véhicule y figure sous chaque course qu'il porte encore — celle qu'il vient d'achever, dont
///    l'horodatage est resté celui de son dernier relevé, et celle qu'il entame. On garde la plus
///    fraîchement relevée et, à fraîcheur égale, la moins avancée, c'est-à-dire celle qui commence —
///    la règle du SIRI-Lite (cf. `select_current_journeys`) ;
///  - une course que le SAE prête à deux véhicules n'y sort qu'une fois, sous l'un ou l'autre selon le
///    relevé : l'autre en est absent ce tour-ci, et le registre garde ce qu'on en savait (cf.
///    `VehicleRegistry`). Qui des deux la tient vraiment, le relevé le tranche (cf. `holder_of`) ;
///  - le sens y est numéroté à partir de 1, comme dans le SIRI-Lite, et non à partir de 0 comme dans
///    le GTFS. Il est ramené ici à celui du GTFS ; un relevé qui n'en donne pas garde le sens 0.
pub fn current_vehicle_records(feed: FeedMessage) -> Vec<VehiclePosition> {
    let mut current: Map<Id, VehiclePosition> = Map::default();

    for vehicle in feed.entity.into_iter().filter_map(|entity| entity.vehicle) {
        let id = vehicle.vehicle.as_ref().and_then(|vehicle| vehicle.id.as_deref());
        let Some(vehicle_id) = id.and_then(source_vehicle_id) else { continue };
        if current.get(&vehicle_id).is_none_or(|previous| outranks(&vehicle, previous)) {
            current.insert(vehicle_id, vehicle);
        }
    }

    let mut records: Vec<VehiclePosition> = current.into_values().collect();
    for trip in records.iter_mut().filter_map(|vehicle| vehicle.trip.as_mut()) {
        trip.direction_id = Some(trip.direction_id.unwrap_or(0).saturating_sub(1));
    }
    records
}

fn outranks(vehicle: &VehiclePosition, previous: &VehiclePosition) -> bool {
    let timestamp = |vehicle: &VehiclePosition| vehicle.timestamp.unwrap_or(0);
    let sequence = |vehicle: &VehiclePosition| vehicle.current_stop_sequence.unwrap_or(0);
    if timestamp(vehicle) != timestamp(previous) {
        return timestamp(vehicle) > timestamp(previous);
    }
    sequence(vehicle) < sequence(previous)
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::gtfs_rt::{FeedEntity, TripDescriptor, VehicleDescriptor};

    use super::*;

    #[test]
    fn directions_are_brought_back_to_those_of_the_gtfs() {
        let direction_of = |direction_id| {
            let vehicle = VehiclePosition {
                vehicle: Some(VehicleDescriptor { id: Some("TCAR:Vehicle::6232:LOC".into()), ..Default::default() }),
                trip: Some(TripDescriptor { direction_id, ..Default::default() }),
                ..Default::default()
            };
            let entity = vec![FeedEntity { vehicle: Some(vehicle), ..Default::default() }];
            current_vehicle_records(FeedMessage { entity, ..Default::default() })[0].trip.as_ref().unwrap().direction_id
        };
        assert_eq!([None, Some(0), Some(1), Some(2)].map(direction_of), [Some(0), Some(0), Some(0), Some(1)]);
    }
}

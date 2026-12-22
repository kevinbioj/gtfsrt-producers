//! What gets published from the source feeds.
//!
//! Each source feed is a full dataset: a new one replaces the previous one. Data expires once the source stops updating the
//! feed, and so does a vehicle which stopped reporting.

use gtfsrt_common::{
    feed::Kind,
    gtfs_rt::{FeedMessage, TripScheduleRelationship, TripUpdate},
    live::{LiveFeeds, MAX_AGE},
};

/// Replaces the trip updates, and returns how many were kept.
pub fn update_trip_updates(feeds: &LiveFeeds, message: FeedMessage, now: i64) -> usize {
    let timestamp = timestamp_of(&message, now);
    let mut entities = feeds.entities(Kind::TripUpdates);
    entities.clear();
    for mut trip_update in message.entity.into_iter().filter_map(|entity| entity.trip_update) {
        let Some(id) = trip_id(&trip_update).map(|id| format!("ET:{id}")) else { continue };
        if trip_update.stop_time_update.is_empty() && !is_canceled(&trip_update) {
            continue;
        }
        trip_update.timestamp.get_or_insert(timestamp);
        entities.insert(&id, &trip_update, timestamp as i64 + MAX_AGE);
    }
    entities.len()
}

/// Replaces the vehicle positions, and returns how many were kept.
pub fn update_vehicle_positions(feeds: &LiveFeeds, message: FeedMessage, now: i64) -> usize {
    let timestamp = timestamp_of(&message, now);
    let mut entities = feeds.entities(Kind::VehiclePositions);
    entities.clear();
    for entity in message.entity {
        let Some(mut vehicle) = entity.vehicle else { continue };
        // Vehicles which are not on a trip are left out
        let trip_id = vehicle.trip.as_ref().and_then(|trip| trip.trip_id.as_deref()).unwrap_or_default();
        if vehicle.position.is_none() || trip_id.is_empty() {
            continue;
        }
        let descriptor = vehicle.vehicle.as_ref();
        let Some(id) = descriptor.and_then(|descriptor| descriptor.id.clone()).or(entity.id) else { continue };
        let recorded_at = *vehicle.timestamp.get_or_insert(timestamp);
        entities.insert(&format!("VM:{id}"), &vehicle, timestamp.min(recorded_at) as i64 + MAX_AGE);
    }
    entities.len()
}

/// When the source built the feed.
fn timestamp_of(message: &FeedMessage, now: i64) -> u64 {
    let timestamp = message.header.as_ref().and_then(|header| header.timestamp);
    timestamp.filter(|&timestamp| timestamp != 0).unwrap_or(now as u64)
}

fn trip_id(trip_update: &TripUpdate) -> Option<&str> {
    trip_update.trip.as_ref()?.trip_id.as_deref().filter(|id| !id.is_empty())
}

/// Canceled trips have no stop time updates.
fn is_canceled(trip_update: &TripUpdate) -> bool {
    let relationship = trip_update.trip.as_ref().and_then(|trip| trip.schedule_relationship);
    [TripScheduleRelationship::Canceled, TripScheduleRelationship::Deleted]
        .iter()
        .any(|&canceled| relationship == Some(canceled.into()))
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::gtfs_rt::{
        FeedEntity, FeedHeader, Position, StopTimeUpdate, TripDescriptor, VehicleDescriptor, VehiclePosition,
    };

    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn feed(entity: Vec<FeedEntity>) -> FeedMessage {
        let header = FeedHeader { timestamp: Some(NOW as u64), ..Default::default() };
        FeedMessage { header: Some(header), entity }
    }

    fn trip(id: &str) -> Option<TripDescriptor> {
        Some(TripDescriptor { trip_id: Some(id.to_owned()), ..Default::default() })
    }

    fn trip_update(id: &str, trip_id: &str, stops: usize) -> FeedEntity {
        let stop_time_update = vec![StopTimeUpdate { stop_sequence: Some(3), ..Default::default() }; stops];
        let trip_update = TripUpdate { trip: trip(trip_id), stop_time_update, ..Default::default() };
        FeedEntity { id: Some(id.to_owned()), trip_update: Some(trip_update), ..Default::default() }
    }

    fn vehicle(id: &str, trip_id: &str, timestamp: Option<i64>) -> FeedEntity {
        let vehicle = VehiclePosition {
            trip: trip(trip_id),
            position: Some(Position { latitude: Some(48.44), longitude: Some(1.48), ..Default::default() }),
            vehicle: Some(VehicleDescriptor { id: Some(id.to_owned()), ..Default::default() }),
            timestamp: timestamp.map(|timestamp| timestamp as u64),
            ..Default::default()
        };
        FeedEntity { id: Some(format!("source-{id}")), vehicle: Some(vehicle), ..Default::default() }
    }

    fn entities(feeds: &LiveFeeds, kind: Kind) -> Vec<FeedEntity> {
        feeds.entities(kind).section().entities()
    }

    fn ids(feeds: &LiveFeeds, kind: Kind) -> Vec<String> {
        entities(feeds, kind).into_iter().map(|entity| entity.id.unwrap()).collect()
    }

    #[test]
    fn publishes_both_kinds_with_distinct_ids() {
        let feeds = LiveFeeds::default();
        update_trip_updates(&feeds, feed(vec![trip_update("1", "8_2C2506830", 1)]), NOW);
        update_vehicle_positions(&feeds, feed(vec![vehicle("1", "8_2C2506830", None)]), NOW);

        assert_eq!(ids(&feeds, Kind::TripUpdates), ["ET:8_2C2506830"]);
        assert_eq!(ids(&feeds, Kind::VehiclePositions), ["VM:1"]);
        let vehicle = entities(&feeds, Kind::VehiclePositions).remove(0).vehicle.unwrap();
        assert_eq!(vehicle.timestamp, Some(NOW as u64));
    }

    #[test]
    fn leaves_out_unusable_entities() {
        let feeds = LiveFeeds::default();
        let mut canceled = trip_update("3", "canceled", 0);
        canceled.trip_update.as_mut().unwrap().trip.as_mut().unwrap().schedule_relationship =
            Some(TripScheduleRelationship::Canceled.into());
        let entities = vec![trip_update("1", "", 1), trip_update("2", "empty", 0), canceled];
        assert_eq!(update_trip_updates(&feeds, feed(entities), NOW), 1);
        assert_eq!(ids(&feeds, Kind::TripUpdates), ["ET:canceled"]);

        let mut unlocated = vehicle("2", "T", None);
        unlocated.vehicle.as_mut().unwrap().position = None;
        assert_eq!(update_vehicle_positions(&feeds, feed(vec![vehicle("1", "", None), unlocated]), NOW), 0);
    }

    #[test]
    fn new_snapshots_replace_previous_ones() {
        let feeds = LiveFeeds::default();
        update_trip_updates(&feeds, feed(vec![trip_update("1", "A", 1), trip_update("2", "B", 1)]), NOW);
        update_trip_updates(&feeds, feed(vec![trip_update("1", "B", 1)]), NOW);
        assert_eq!(ids(&feeds, Kind::TripUpdates), ["ET:B"]);
    }

    #[test]
    fn stale_data_expires() {
        let feeds = LiveFeeds::default();
        let entities = vec![vehicle("lost", "A", Some(NOW - MAX_AGE)), vehicle("live", "B", Some(NOW + 60))];
        update_vehicle_positions(&feeds, feed(entities), NOW);
        update_trip_updates(&feeds, feed(vec![trip_update("1", "A", 1)]), NOW);

        feeds.sweep(NOW);
        assert_eq!(ids(&feeds, Kind::TripUpdates), ["ET:A"]);
        assert_eq!(ids(&feeds, Kind::VehiclePositions), ["VM:live"]);
        feeds.sweep(NOW + MAX_AGE);
        assert!(ids(&feeds, Kind::TripUpdates).is_empty());
        assert!(ids(&feeds, Kind::VehiclePositions).is_empty());
    }
}

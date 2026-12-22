//! Realtime state: trip updates and vehicle positions by entity id, each with its expiry.

use std::collections::HashSet;

use gtfsrt_common::{
    feed::{Section, SectionBuilder, encode_entity},
    gtfs_rt::{TripUpdate, VehiclePosition},
};
use indexmap::IndexMap;

/// Seconds during which what the source no longer refreshes is still published.
pub const RETENTION: i64 = 10 * 60;

/// An entity, already encoded.
#[derive(Debug)]
pub struct Entry {
    encoded: Box<[u8]>,
    /// Trip of a trip update, `None` for a vehicle.
    trip_id: Option<Box<str>>,
    timestamp: u64,
    /// Unix timestamp, in seconds, after which the entity is no longer published.
    pub expires_at: i64,
}

impl Entry {
    pub fn trip_update(id: &str, update: &TripUpdate, expires_at: i64) -> Self {
        let trip_id = update.trip.as_ref().and_then(|trip| trip.trip_id.as_deref());
        Self {
            encoded: encode_entity(id, update),
            trip_id: trip_id.map(Into::into),
            timestamp: update.timestamp.unwrap_or(0),
            expires_at,
        }
    }

    #[cfg(test)]
    pub fn decode(&self) -> gtfsrt_common::gtfs_rt::FeedEntity {
        let mut section = SectionBuilder::default();
        section.push_encoded(&self.encoded);
        section.finish(0).entities().remove(0)
    }

    pub fn vehicle(id: &str, vehicle: &VehiclePosition, expires_at: i64) -> Self {
        Self {
            encoded: encode_entity(id, vehicle),
            trip_id: None,
            timestamp: vehicle.timestamp.unwrap_or(0),
            expires_at,
        }
    }
}

/// By entity id.
pub type Entities = IndexMap<String, Entry>;

#[derive(Default)]
pub struct Realtime {
    pub trip_updates: Entities,
    pub vehicle_positions: Entities,
}

impl Realtime {
    pub fn drop_expired(&mut self, now: i64) {
        self.trip_updates.retain(|_, entry| entry.expires_at >= now);
        self.vehicle_positions.retain(|_, entry| entry.expires_at >= now);
    }
}

/// Stores the entry under `id`, unless one at least as recent is already there.
pub fn keep_latest(entities: &mut Entities, id: String, entry: Entry) {
    if entities.get(&id).is_none_or(|current| entry.timestamp > current.timestamp) {
        entities.insert(id, entry);
    }
}

/// Trip updates and vehicle positions of a base source and of others that prevail over it: these replace any trip and
/// vehicle that both hold. The most recent wins when several of them hold the same one.
pub fn overlay(base: &Realtime, priority: &[&Realtime], timestamp: i64) -> [Section; 2] {
    let trips = latest_of(priority.iter().map(|source| &source.trip_updates));
    // By trip id rather than entity id: only some sources include the service day in the latter
    let claimed: HashSet<_> = trips.values().filter_map(|entry| entry.trip_id.as_deref()).collect();
    let others = base.trip_updates.values();
    let others = others.filter(|entry| entry.trip_id.as_deref().is_none_or(|trip_id| !claimed.contains(trip_id)));
    let trip_updates = section(others.chain(trips.values().copied()), timestamp);

    let vehicles = latest_of(priority.iter().map(|source| &source.vehicle_positions));
    let others = base.vehicle_positions.iter().filter(|(id, _)| !vehicles.contains_key(id.as_str()));
    let vehicle_positions = section(others.map(|(_, entry)| entry).chain(vehicles.values().copied()), timestamp);
    [trip_updates, vehicle_positions]
}

fn latest_of<'a>(sources: impl Iterator<Item = &'a Entities>) -> IndexMap<&'a str, &'a Entry> {
    let mut merged: IndexMap<&str, &Entry> = IndexMap::new();
    for (id, entry) in sources.flatten() {
        if merged.get(id.as_str()).is_none_or(|current| entry.timestamp > current.timestamp) {
            merged.insert(id, entry);
        }
    }
    merged
}

fn section<'a>(entries: impl Iterator<Item = &'a Entry> + Clone, timestamp: i64) -> Section {
    let mut section = SectionBuilder::with_capacity(entries.clone().map(|entry| entry.encoded.len()).sum());
    entries.for_each(|entry| section.push_encoded(&entry.encoded));
    section.finish(timestamp)
}

/// Entity id of a trip. It includes the service day when the source tells it: a trip of the day before ending after
/// midnight would otherwise overwrite the one of the current day.
pub fn trip_entity_id(trip_id: &str, date: Option<&str>) -> String {
    match date {
        Some(date) => format!("ET:{trip_id}:{date}"),
        None => format!("ET:{trip_id}"),
    }
}

pub fn vehicle_entity_id(vehicle_id: &str) -> String {
    format!("VM:{vehicle_id}")
}

pub fn alert_entity_id(alert_number: &str) -> String {
    format!("SA:{alert_number}")
}

/// Id of a vehicle, after the operator running it and its fleet number: "KEOLIS_LYON:3210".
pub fn vehicle_id(operator: &str, number: &str) -> String {
    format!("{operator}:{number}")
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::gtfs_rt::TripDescriptor;

    use super::*;

    fn realtime(updates: &[(&str, &str, u64, i64)]) -> Realtime {
        let entry = |&(id, trip_id, timestamp, expires_at): &(&str, &str, u64, i64)| {
            let trip = TripDescriptor { trip_id: Some(trip_id.into()), ..Default::default() };
            let update = TripUpdate { trip: Some(trip), timestamp: Some(timestamp), ..Default::default() };
            (id.to_owned(), Entry::trip_update(id, &update, expires_at))
        };
        Realtime { trip_updates: updates.iter().map(entry).collect(), ..Default::default() }
    }

    /// (entity id, timestamp) of the published trip updates.
    fn published(base: &Realtime, priority: &[&Realtime]) -> Vec<(String, u64)> {
        let [trip_updates, _] = overlay(base, priority, 0);
        let updates = trip_updates.entities().into_iter();
        updates.map(|entity| (entity.id.unwrap(), entity.trip_update.unwrap().timestamp.unwrap())).collect()
    }

    #[test]
    fn overlay_replaces_trips_whatever_their_entity_id() {
        let base = realtime(&[("ET:A", "A", 9, 0), ("ET:B", "B", 9, 0)]);
        let priority = realtime(&[("ET:A:20261221", "A", 1, 0)]);
        assert_eq!(published(&base, &[&priority]), [("ET:B".into(), 9), ("ET:A:20261221".into(), 1)]);
    }

    #[test]
    fn the_most_recent_of_the_priority_sources_wins() {
        let first = realtime(&[("A", "A", 5, 0), ("B", "B", 5, 0)]);
        let second = realtime(&[("A", "A", 6, 0), ("B", "B", 4, 0)]);
        assert_eq!(published(&Realtime::default(), &[&first, &second]), [("A".into(), 6), ("B".into(), 5)]);
    }

    #[test]
    fn drops_expired_entities() {
        let mut state = realtime(&[("A", "A", 0, 99), ("B", "B", 0, 100)]);
        state.drop_expired(100);
        assert_eq!(state.trip_updates.keys().collect::<Vec<_>>(), ["B"]);
    }
}

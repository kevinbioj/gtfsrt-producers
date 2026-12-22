//! Entities kept from one reading of the source to the next, each with its expiry.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use anyhow::Result;
use indexmap::IndexMap;
use tokio::time::sleep;

use crate::{
    feed::{Feeds, Kind, Payload, Section, SectionBuilder, encode_entity},
    gtfs_rt::TripUpdate,
    runtime::{now, serve},
    server::{Options, router},
};

/// Age, in seconds, after which an entity that is no longer refreshed gets dropped.
pub const MAX_AGE: i64 = 10 * 60;
/// Seconds a trip update is kept after its last arrival, whatever its age.
pub const LAST_ARRIVAL_MARGIN: i64 = 2 * 60;
const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Entities by id, already encoded. The section they make up is only assembled when a client asks for it.
#[derive(Default)]
pub struct Entities {
    entries: IndexMap<Box<str>, Entry>,
    section: Option<Arc<Section>>,
}

struct Entry {
    /// Unix timestamp, in seconds, from which the entity is dropped.
    expires_at: i64,
    encoded: Box<[u8]>,
}

impl Entities {
    /// Inserts or replaces an entity, dropped by the first sweep from `expires_at`.
    pub fn insert(&mut self, id: &str, payload: &impl Payload, expires_at: i64) {
        let entry = Entry { expires_at, encoded: encode_entity(id, payload) };
        match self.entries.get_mut(id) {
            Some(current) => *current = entry,
            None => {
                self.entries.insert(id.into(), entry);
            }
        }
        self.section = None;
    }

    /// Inserts or replaces a trip update, kept according to its timestamp and to its last arrival. One without stops has
    /// nothing left to announce: it is removed instead.
    pub fn insert_trip_update(&mut self, id: &str, update: &TripUpdate) {
        let Some(last_stop) = update.stop_time_update.last() else { return self.remove(id) };
        let last_arrival = last_stop.arrival.and_then(|arrival| arrival.time);
        self.insert(id, update, trip_expiry(update.timestamp.unwrap_or_default() as i64, last_arrival));
    }

    pub fn remove(&mut self, id: &str) {
        if self.entries.shift_remove(id).is_some() {
            self.section = None;
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.section = None;
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn sweep(&mut self, now: i64) {
        let count = self.entries.len();
        self.entries.retain(|_, entry| now < entry.expires_at);
        if self.entries.len() != count {
            self.entries.shrink_to_fit();
            self.section = None;
        }
    }

    pub fn section(&mut self) -> Arc<Section> {
        let assemble = || {
            let mut builder = SectionBuilder::with_capacity(self.entries.values().map(|it| it.encoded.len()).sum());
            self.entries.values().for_each(|entry| builder.push_encoded(&entry.encoded));
            Arc::new(builder.finish(0))
        };
        self.section.get_or_insert_with(assemble).clone()
    }
}

/// When a trip update is to be dropped, from the time it was recorded at and its last arrival.
fn trip_expiry(recorded_at: i64, last_arrival: Option<i64>) -> i64 {
    (recorded_at + MAX_AGE).max(last_arrival.map_or(i64::MIN, |arrival| arrival + LAST_ARRIVAL_MARGIN + 1))
}

/// Feeds updated entity by entity. Those that the producer never fills remain empty.
#[derive(Default)]
pub struct LiveFeeds([Mutex<Entities>; 3]);

impl LiveFeeds {
    /// Serves feeds that are empty at first, and keeps them swept.
    pub async fn serve(options: Options) -> Result<Arc<Self>> {
        let feeds = Arc::new(Self::default());
        serve(router(feeds.clone(), options)).await?;

        let swept = feeds.clone();
        tokio::spawn(async move {
            loop {
                sleep(SWEEP_INTERVAL).await;
                swept.sweep(now());
            }
        });
        Ok(feeds)
    }

    pub fn entities(&self, kind: Kind) -> MutexGuard<'_, Entities> {
        self.0[kind as usize].lock().unwrap()
    }

    pub fn sweep(&self, now: i64) {
        for entities in &self.0 {
            entities.lock().unwrap().sweep(now);
        }
    }
}

impl Feeds for LiveFeeds {
    fn sections(&self, kinds: &[Kind]) -> Vec<Arc<Section>> {
        kinds.iter().map(|&kind| self.entities(kind).section()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(entities: &mut Entities) -> Vec<String> {
        entities.section().entities().into_iter().map(|entity| entity.id.unwrap()).collect()
    }

    #[test]
    fn sections_follow_the_entities() {
        let mut entities = Entities::default();
        let update = |timestamp| TripUpdate { timestamp: Some(timestamp), ..Default::default() };
        entities.insert("A", &update(1), 100);
        entities.insert("B", &update(1), 200);
        let section = entities.section();
        assert!(Arc::ptr_eq(&section, &entities.section()));

        entities.insert("A", &update(2), 100);
        assert_eq!(entities.section().entities()[0].trip_update.as_ref().unwrap().timestamp, Some(2));

        entities.sweep(99);
        assert_eq!(ids(&mut entities), ["A", "B"]);
        entities.sweep(100);
        assert_eq!(ids(&mut entities), ["B"]);
        entities.remove("B");
        assert!(ids(&mut entities).is_empty());
    }

    #[test]
    fn trips_outlive_their_last_arrival() {
        assert_eq!(trip_expiry(1000, None), 1000 + MAX_AGE);
        assert_eq!(trip_expiry(1000, Some(1000)), 1000 + MAX_AGE);
        // Still there two minutes sharp after the arrival
        assert_eq!(trip_expiry(1000, Some(5000)), 5000 + LAST_ARRIVAL_MARGIN + 1);
    }
}

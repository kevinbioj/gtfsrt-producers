//! Remembers the regular trip that each source trip was matched with.
//!
//! Hanover trip ids change from one day to the next, but remain the same during the day: trips can thus still be
//! matched once their times are replaced by NO_DATA (typically while they are running).

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use gtfsrt_common::gtfs::service_base;
use jiff::{civil::Date, tz::TimeZone};
use serde::{Deserialize, Serialize};

use crate::{
    gtfs::Gtfs,
    matching::{Call, TripMatch, align_calls},
    sources::Line,
};

/// Seconds a match is kept after the scheduled end of the trip.
const RETENTION_AFTER_END: i64 = 2 * 3600;

#[derive(PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    /// NOMAD line number.
    line: String,
    /// Stops of the source trip: if they change, the id designates another trip.
    fingerprint: String,
    trip_id: String,
    start_date: Date,
    ends_at: i64,
}

pub struct TripCache {
    path: PathBuf,
    /// By source trip (see `Source::cache_key`).
    entries: BTreeMap<String, Entry>,
    /// Whether entries changed since the file was last written.
    dirty: bool,
}

impl TripCache {
    pub fn restore(path: PathBuf) -> Self {
        let entries = match read(&path) {
            Ok(entries) => {
                println!("➔ Restored {} trip matches from '{}'.", entries.len(), path.display());
                entries
            }
            Err(error) => {
                println!("➔ No trip matches to restore from '{}': {error:#}", path.display());
                BTreeMap::new()
            }
        };
        Self { path, entries, dirty: false }
    }

    pub fn remember(&mut self, key: String, line: Line, calls: &[Call], found: &TripMatch) {
        let entry = Entry {
            line: line.number.to_owned(),
            fingerprint: fingerprint(calls),
            trip_id: found.trip.id.to_string(),
            start_date: found.start_date,
            ends_at: found.service_base + found.trip.last_arrival(),
        };
        if self.entries.get(&key) != Some(&entry) {
            self.entries.insert(key, entry);
            self.dirty = true;
        }
    }

    /// Returns the remembered match, provided that the source trip is still the same. Calls are not checked, nor aligned,
    /// when they are unknown.
    pub fn recall(
        &self,
        gtfs: &Gtfs,
        timezone: &TimeZone,
        key: &str,
        line: Line,
        calls: Option<&[Call]>,
    ) -> Option<TripMatch> {
        let entry = self.entries.get(key).filter(|entry| entry.line == line.number)?;
        if calls.is_some_and(|calls| entry.fingerprint != fingerprint(calls)) {
            return None;
        }

        let trip = gtfs.trip(&entry.trip_id)?.clone();
        Some(TripMatch {
            start_date: entry.start_date,
            service_base: service_base(entry.start_date, timezone),
            alignment: calls.map(|calls| align_calls(calls, &trip)).unwrap_or_default(),
            score: None,
            trip,
        })
    }

    /// Drops the finished trips, then writes the file if need be.
    pub fn persist(&mut self, now: i64) {
        let count = self.entries.len();
        self.entries.retain(|_, entry| now <= entry.ends_at + RETENTION_AFTER_END);
        self.dirty |= self.entries.len() != count;
        if !self.dirty {
            return;
        }

        match write(&self.path, &self.entries) {
            Ok(()) => self.dirty = false,
            Err(error) => eprintln!("✘ Failed to persist trip matches to '{}': {error:#}", self.path.display()),
        }
    }
}

fn fingerprint(calls: &[Call]) -> String {
    calls.iter().map(|call| call.stop_id.as_str()).collect::<Vec<_>>().join(">")
}

fn read(path: &Path) -> Result<BTreeMap<String, Entry>> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn write(path: &Path, entries: &BTreeMap<String, Entry>) -> Result<()> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    Ok(fs::write(path, serde_json::to_vec(entries)?)?)
}

#[cfg(test)]
mod tests {
    use std::{env, process};

    use super::*;
    use crate::{
        gtfs::tests::gtfs,
        matching::{
            match_timed_trip,
            tests::{at, paris},
        },
        sources::tests::source,
    };

    #[test]
    fn restores_and_forgets_matches() {
        let path = env::temp_dir().join(format!("gtfsrt-nomad3d-{}/cache.json", process::id()));
        let (gtfs, timezone, source) = (gtfs(), paris(), source());
        let line = source.line(Some("R1")).unwrap();
        let calls = |ids: &[&str], arrival| -> Vec<Call> {
            ids.iter()
                .map(|id| Call { stop_id: (*id).into(), platforms: line.platforms(id), arrival, departure: None })
                .collect()
        };

        let timed_calls = calls(&["a"], Some(at(8, 0)));
        let found = match_timed_trip(&gtfs, &timezone, line, &timed_calls, 600).unwrap();
        let mut cache = TripCache::restore(path.clone());
        cache.remember("test:1".into(), line, &timed_calls, &found);
        cache.persist(at(8, 0));

        let mut cache = TripCache::restore(path.clone());
        let recall = |cache: &TripCache, line, calls: Option<Vec<Call>>| {
            cache.recall(&gtfs, &timezone, "test:1", line, calls.as_deref()).map(|found| (found.key(), found.alignment))
        };
        let key = "T1:20261221".to_owned();
        assert_eq!(recall(&cache, line, Some(calls(&["a"], None))), Some((key.clone(), vec![Some(0)])));
        assert_eq!(recall(&cache, line, None), Some((key, vec![])));
        assert_eq!(recall(&cache, line, Some(calls(&["a", "b"], None))), None);
        assert_eq!(recall(&cache, source.line(Some("R2")).unwrap(), None), None);

        // T1 ends at 08:20
        cache.persist(at(10, 20));
        assert!(recall(&cache, line, None).is_some());
        cache.persist(at(10, 21));
        assert!(recall(&cache, line, None).is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}");

        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn reads_the_format_of_the_former_version() {
        let json = r#"{"geo3d:515":{"line":"228","fingerprint":"226>225","tripId":"T","startDate":"2026-10-05","endsAt":1791221700}}"#;
        let entries: BTreeMap<String, Entry> = serde_json::from_str(json).unwrap();
        assert_eq!(serde_json::to_string(&entries).unwrap(), json);
    }
}

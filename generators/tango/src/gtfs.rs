//! Trip ids of the GTFS resource, and their lookup from the realtime ones.

use std::io::{Read, Seek};

use anyhow::Result;
use gtfsrt_common::gtfs::Archive;

/// Length of the prefix the realtime source adds to trip ids.
const TRIP_ID_PREFIX_LENGTH: usize = 3;

/// Trip ids of the GTFS, sorted, along with their rank in the file.
#[derive(Default)]
pub struct TripIds(Vec<(Box<str>, u32)>);

impl TripIds {
    pub fn import(archive: &mut Archive<impl Read + Seek>) -> Result<Self> {
        let mut ids = Vec::new();
        archive.read("trips.txt", ["trip_id"], [], |[id], []| {
            ids.push((id.into(), ids.len() as u32));
            Ok(())
        })?;
        ids.sort_unstable();
        ids.shrink_to_fit();
        Ok(Self(ids))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Finds the GTFS trip a realtime trip id refers to: once its own prefix is removed, a realtime id is the beginning
    /// of the GTFS one. The first one of the file prevails. Without match, the unprefixed id is returned.
    pub fn resolve<'a>(&'a self, realtime_id: &'a str) -> &'a str {
        let id = skip_chars(realtime_id, TRIP_ID_PREFIX_LENGTH);
        let candidates = self.0[self.0.partition_point(|(trip_id, _)| **trip_id < *id)..].iter();
        let candidates = candidates.take_while(|(trip_id, _)| trip_id.starts_with(id));
        candidates.min_by_key(|(_, rank)| rank).map_or(id, |(trip_id, _)| trip_id)
    }
}

/// `input` without its first `count` characters.
pub fn skip_chars(input: &str, count: usize) -> &str {
    input.char_indices().nth(count).map_or("", |(index, _)| &input[index..])
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::gtfs::testing::archive;

    use super::*;

    #[test]
    fn resolves_to_the_first_trip_with_the_prefix() {
        let trips = "\u{feff}trip_id,route_id\n101-A,\"T,5\"\n102-B,T5\n102-A,T5\n1,T5\n";
        let trips = TripIds::import(&mut archive(&[("trips.txt", trips)])).unwrap();
        assert_eq!(trips.len(), 4);
        assert_eq!(trips.resolve("XX:102"), "102-B");
        assert_eq!(trips.resolve("XX:102-A"), "102-A");
        assert_eq!(trips.resolve("XX:1"), "101-A");
        assert_eq!(trips.resolve("XX:999"), "999");
    }

    #[test]
    fn trip_id_column_is_mandatory() {
        assert!(TripIds::import(&mut archive(&[("trips.txt", "route_id\nT5\n")])).is_err());
    }

    #[test]
    fn skips_characters_rather_than_bytes() {
        assert_eq!(skip_chars("é:42", 2), "42");
        assert_eq!(skip_chars("a", 2), "");
    }
}

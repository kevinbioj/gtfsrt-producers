//! What is kept of the GTFS.

use std::{
    collections::{HashMap, HashSet},
    io::{Read, Seek},
    sync::Arc,
};

use anyhow::Result;
use gtfsrt_common::gtfs::{Archive, Service, Services, parse_direction, parse_number, parse_time};
use jiff::civil::Date;

pub struct Route {
    pub id: Box<str>,
    pub name: Box<str>,
}

pub struct Stop {
    pub id: Box<str>,
    pub code: Option<Box<str>>,
    /// Stop ids of the source GTFS that this one replaced, on the route and direction of the trip (see `StopAliases`).
    pub replaced_ids: Box<[Box<str>]>,
}

pub struct StopTime {
    pub sequence: u32,
    /// Departure, in seconds since midnight (wrapped past 24:00:00).
    pub time: i32,
    pub stop: Arc<Stop>,
}

pub struct Trip {
    pub id: Box<str>,
    pub route: Arc<Route>,
    pub direction_id: u32,
    /// Sorted by sequence.
    pub stop_times: Vec<StopTime>,
    service: Arc<Service>,
}

pub struct Gtfs {
    /// In file order.
    trips: Vec<Trip>,
}

impl Gtfs {
    pub fn import(archive: &mut Archive<impl Read + Seek>) -> Result<Self> {
        let mut routes: HashMap<Box<str>, Arc<Route>> = HashMap::new();
        archive.read("routes.txt", ["route_id"], ["route_short_name"], |[id], [name]| {
            routes.insert(id.into(), Arc::new(Route { id: id.into(), name: name.unwrap_or_default().into() }));
            Ok(())
        })?;

        let services = Services::import(archive, |_| true)?;
        let mut stops = Stops::import(archive)?;

        let mut trips: Vec<Trip> = Vec::new();
        let mut indices: HashMap<Box<str>, usize> = HashMap::new();
        let columns = ["trip_id", "service_id", "route_id"];
        archive.read("trips.txt", columns, ["direction_id"], |[id, service_id, route_id], [direction_id]| {
            let (Some(service), Some(route)) = (services.get(service_id), routes.get(route_id)) else { return Ok(()) };
            let trip = Trip {
                id: id.into(),
                route: route.clone(),
                direction_id: parse_direction(direction_id)?,
                stop_times: Vec::new(),
                service: service.clone(),
            };
            match indices.get(id) {
                Some(&index) => trips[index] = trip,
                None => {
                    indices.insert(id.into(), trips.len());
                    trips.push(trip);
                }
            }
            Ok(())
        })?;

        let columns = ["trip_id", "stop_id", "stop_sequence", "departure_time"];
        archive.read("stop_times.txt", columns, [], |[trip_id, stop_id, sequence, time], []| {
            let Some(&index) = indices.get(trip_id) else { return Ok(()) };
            let trip = &mut trips[index];
            let Some(stop) = stops.serving(stop_id, &trip.route.id, trip.direction_id) else { return Ok(()) };
            let stop_time = StopTime {
                sequence: parse_number(sequence)?,
                time: parse_time(time)? % (24 * 3600),
                stop: stop.clone(),
            };
            trip.stop_times.push(stop_time);
            Ok(())
        })?;

        for trip in &mut trips {
            trip.stop_times.sort_by_key(|stop_time| stop_time.sequence);
            trip.stop_times.shrink_to_fit();
        }
        trips.shrink_to_fit();
        Ok(Self { trips })
    }

    pub fn operating_trips(&self, date: Date) -> impl Iterator<Item = &Trip> {
        self.trips.iter().filter(move |trip| trip.service.operates_on(date))
    }
}

// --- Stops

struct Stops {
    by_id: HashMap<Box<str>, Arc<Stop>>,
    aliases: StopAliases,
    /// Stops that replaced others, by stop then by route and direction.
    replacing: HashMap<Box<str>, HashMap<RouteDirection, Arc<Stop>>>,
}

impl Stops {
    fn import(archive: &mut Archive<impl Read + Seek>) -> Result<Self> {
        let mut by_id: HashMap<Box<str>, Arc<Stop>> = HashMap::new();
        // Without a stop_code column, stops have no code, which is not the same as an empty one
        archive.read("stops.txt", ["stop_id"], ["stop_code"], |[id], [code]| {
            let stop = Stop { id: id.into(), code: code.map(Into::into), replaced_ids: Box::default() };
            by_id.insert(id.into(), Arc::new(stop));
            Ok(())
        })?;
        Ok(Self { by_id, aliases: StopAliases::import(archive)?, replacing: HashMap::new() })
    }

    /// The stop, as served by a route in some direction.
    fn serving(&mut self, id: &str, route_id: &str, direction_id: u32) -> Option<&Arc<Stop>> {
        let stop = self.by_id.get(id)?;
        if !self.aliases.concern(id) {
            return Some(stop);
        }

        let direction = (route_id.into(), direction_id);
        if !self.replacing.contains_key(id) {
            self.replacing.insert(id.into(), HashMap::new());
        }
        let stops = self.replacing.get_mut(id)?;
        Some(stops.entry(direction).or_insert_with_key(|direction| {
            let replaced_ids = self.aliases.replaced_ids(id, direction);
            Arc::new(Stop { id: stop.id.clone(), code: stop.code.clone(), replaced_ids })
        }))
    }
}

/// (route id, direction id)
type RouteDirection = (Box<str>, u32);

/// Stop ids of the source GTFS that a processed GTFS replaced (gtfs-astuce, gtfs-vitre), as the realtime source still
/// uses them:
/// - `merged_stops.txt`: a merged stop is replaced by the kept one;
/// - `split_stops.txt`: a source stop is replaced, for a given route and direction, by `dest_stop_id`.
#[derive(Default)]
struct StopAliases {
    /// Kept stop id → merged stop ids.
    merged: HashMap<Box<str>, Vec<Box<str>>>,
    /// Destination stop id → source stop ids, and where they are replaced.
    split: HashMap<Box<str>, Vec<(RouteDirection, Box<str>)>>,
    /// Source stop ids listed in `split_stops.txt`, and where they are replaced.
    split_sources: HashSet<(Box<str>, RouteDirection)>,
}

impl StopAliases {
    fn import(archive: &mut Archive<impl Read + Seek>) -> Result<Self> {
        let mut aliases = Self::default();

        let columns = ["stop_id", "merged_into_stop_id"];
        archive.read_optional("merged_stops.txt", columns, [], |[id, kept_id], []| {
            aliases.merged.entry(kept_id.into()).or_default().push(id.into());
            Ok(())
        })?;

        let columns = ["source_stop_id", "route_id", "route_direction", "dest_stop_id"];
        archive.read_optional("split_stops.txt", columns, [], |[source_id, route_id, direction_id, id], []| {
            let direction: RouteDirection = (route_id.into(), parse_number(direction_id)?);
            aliases.split_sources.insert((source_id.into(), direction.clone()));
            aliases.split.entry(id.into()).or_default().push((direction, source_id.into()));
            Ok(())
        })?;

        Ok(aliases)
    }

    fn concern(&self, id: &str) -> bool {
        self.merged.contains_key(id) || self.split.contains_key(id)
    }

    /// Source stop ids that also designate a stop, on a route and direction.
    fn replaced_ids(&self, id: &str, direction: &RouteDirection) -> Box<[Box<str>]> {
        // A merged stop listed in split_stops.txt for this route and direction is replaced by its split stop instead
        let merged = self.merged.get(id).into_iter().flatten();
        let merged = merged.filter(|id| !self.split_sources.contains(&((*id).clone(), direction.clone())));
        let split = self.split.get(id).into_iter().flatten();
        let split = split.filter(|(replaced_on, _)| replaced_on == direction).map(|(_, id)| id);
        merged.chain(split).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::gtfs::testing::archive;
    use jiff::civil::date;

    use super::*;

    const STOP_TIMES: &str = "trip_id,stop_sequence,stop_id,departure_time\nT,2,B,25:10:00\nT,1,A,8:05:30\n";

    fn import(files: &[(&str, &str)]) -> Result<Gtfs> {
        Gtfs::import(&mut archive(files))
    }

    fn base() -> Vec<(&'static str, &'static str)> {
        vec![
            ("routes.txt", "\u{feff}route_id,route_short_name\nR,1\n"),
            ("stops.txt", "stop_id,stop_name\nA,a\nB,b\n"),
            ("trips.txt", "trip_id,service_id,route_id,direction_id\nT,S,R,1\nX,S,unknown,0\n"),
            ("stop_times.txt", STOP_TIMES),
            ("calendar_dates.txt", "service_id,date,exception_type\nS,20261225,2\nS,20261226,1\n"),
        ]
    }

    #[test]
    fn imports_and_sorts_stop_times() {
        let gtfs = import(&base()).unwrap();
        assert_eq!(gtfs.trips.len(), 1);
        let trip = &gtfs.trips[0];
        assert_eq!((&*trip.route.name, trip.direction_id), ("1", 1));
        assert_eq!(&*trip.stop_times[0].stop.id, "A");
        assert_eq!(trip.stop_times[0].stop.code, None);
        assert_eq!(trip.stop_times[0].time, 8 * 3600 + 5 * 60 + 30);
        assert_eq!(trip.stop_times[1].time, 3600 + 600);
    }

    #[test]
    fn only_returns_operating_trips() {
        let gtfs = import(&base()).unwrap();
        assert_eq!(gtfs.operating_trips(date(2026, 12, 26)).count(), 1);
        assert_eq!(gtfs.operating_trips(date(2026, 12, 25)).count(), 0);
    }

    #[test]
    fn aliases_resolve_merged_and_split_stops() {
        let mut files = base();
        files.push(("merged_stops.txt", "stop_id,merged_into_stop_id\nA1,A\nA2,A\n"));
        files.push(("split_stops.txt", "source_stop_id,route_id,route_direction,dest_stop_id\nA2,R,1,B\nA1,R,0,B\n"));
        let gtfs = import(&files).unwrap();
        let ids = |index: usize| &gtfs.trips[0].stop_times[index].stop.replaced_ids;
        assert_eq!(**ids(0), ["A1".into()]);
        assert_eq!(**ids(1), ["A2".into()]);
    }

    #[test]
    fn missing_mandatory_file_is_an_error() {
        let files: Vec<_> = base().into_iter().filter(|(name, _)| *name != "stop_times.txt").collect();
        assert!(import(&files).is_err());
    }
}

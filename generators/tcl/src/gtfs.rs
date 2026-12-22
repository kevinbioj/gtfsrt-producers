//! GTFS model and import from an archive.

use std::{
    collections::HashMap,
    io::{Read, Seek},
    sync::Arc,
};

use anyhow::{Result, ensure};
use gtfsrt_common::gtfs::{Archive, Interner, Service, Services, parse_time};
use indexmap::IndexMap;
use jiff::{Timestamp, civil::Date, tz::TimeZone};

const TIMEZONE: &str = "Europe/Paris";

pub struct Route {
    /// Commercial name ("C1", "T3"), or the id by default.
    pub name: Box<str>,
    pub agency_id: Option<Arc<str>>,
}

pub struct Stop {
    pub name: Box<str>,
    pub position: Option<Coordinates>,
}

#[derive(Clone, Copy)]
pub struct Coordinates {
    pub latitude: f64,
    pub longitude: f64,
}

/// A stop in the schedule of a trip. Times are in seconds since the midnight of the service day: beyond 86,400 for a
/// trip running over the next day.
#[derive(Clone, Debug, PartialEq)]
pub struct TripStop {
    pub stop_sequence: u32,
    pub stop_id: Arc<str>,
    pub arrival: Option<i32>,
    pub departure: Option<i32>,
}

pub struct Trip {
    pub route_id: Arc<str>,
    pub direction_id: Option<u32>,
    pub service: Option<Arc<Service>>,
    /// Sorted by sequence.
    pub stops: Box<[TripStop]>,
}

impl Trip {
    /// Scheduled end of the trip, in the unit of [`TripStop`].
    pub fn end(&self) -> Option<i32> {
        self.stops.iter().rev().find_map(|stop| stop.arrival.or(stop.departure))
    }

    pub fn operates_on(&self, date: Date) -> bool {
        self.service.as_ref().is_some_and(|service| service.operates_on(date))
    }
}

/// A static GTFS, in file order.
pub struct Gtfs {
    pub routes: IndexMap<Arc<str>, Route>,
    /// Platforms only: stations, entrances, nodes and boarding areas are left out.
    pub stops: HashMap<Arc<str>, Stop>,
    pub trips: IndexMap<Box<str>, Trip>,
}

impl Gtfs {
    /// Imports a GTFS, with the trips of the routes that `keeps_trips_of` selects.
    pub fn import(mut archive: Archive<impl Read + Seek>, keeps_trips_of: impl Fn(&Route) -> bool) -> Result<Self> {
        let mut ids = Interner::default();
        let routes = import_routes(&mut archive, &mut ids)?;
        let stops = import_stops(&mut archive, &mut ids)?;
        let trips = import_trips(&mut archive, &routes, keeps_trips_of, &mut ids)?;
        Ok(Self { routes, stops, trips })
    }

    /// Ids of the routes bearing a commercial name.
    pub fn routes_named(&self, name: &str) -> impl Iterator<Item = &str> {
        self.routes.iter().filter(move |(_, route)| &*route.name == name).map(|(id, _)| &**id)
    }
}

pub fn timezone() -> TimeZone {
    TimeZone::get(TIMEZONE).expect("the timezone database is bundled")
}

/// Current date in the timezone of the network.
pub fn today() -> Date {
    Timestamp::now().to_zoned_datetime(timezone()).date()
}

// --- Import

fn import_routes(archive: &mut Archive<impl Read + Seek>, ids: &mut Interner) -> Result<IndexMap<Arc<str>, Route>> {
    let mut routes = IndexMap::new();
    archive.read("routes.txt", ["route_id"], ["route_short_name", "agency_id"], |[id], [name, agency_id]| {
        if !id.is_empty() {
            let name = name.map(str::trim).filter(|name| !name.is_empty()).unwrap_or(id);
            let agency_id = agency_id.filter(|id| !id.is_empty()).map(|id| ids.intern(id));
            routes.insert(ids.intern(id), Route { name: name.into(), agency_id });
        }
        Ok(())
    })?;
    ensure!(!routes.is_empty(), "The GTFS has no usable routes.txt");
    routes.shrink_to_fit();
    Ok(routes)
}

fn import_stops(archive: &mut Archive<impl Read + Seek>, ids: &mut Interner) -> Result<HashMap<Arc<str>, Stop>> {
    let mut stops = HashMap::new();
    let optional = ["stop_lat", "stop_lon", "location_type"];
    archive.read("stops.txt", ["stop_id", "stop_name"], optional, |[id, name], [latitude, longitude, kind]| {
        if !id.is_empty() && !name.is_empty() && matches!(kind, None | Some("" | "0")) {
            let coordinate = |value: Option<&str>| value?.trim().parse().ok();
            let position = coordinate(latitude).zip(coordinate(longitude));
            let position = position.map(|(latitude, longitude)| Coordinates { latitude, longitude });
            stops.insert(ids.intern(id), Stop { name: name.into(), position });
        }
        Ok(())
    })?;
    ensure!(!stops.is_empty(), "The GTFS has no usable stops.txt");
    stops.shrink_to_fit();
    Ok(stops)
}

fn import_trips(
    archive: &mut Archive<impl Read + Seek>,
    routes: &IndexMap<Arc<str>, Route>,
    keeps_trips_of: impl Fn(&Route) -> bool,
    ids: &mut Interner,
) -> Result<IndexMap<Box<str>, Trip>> {
    let services = Services::import(archive, |_| true)?;

    // The trips of the other routes are not kept, but they tell that the file is sound
    let mut rows = 0;
    let mut trips = IndexMap::new();
    let optional = ["direction_id", "service_id"];
    archive.read("trips.txt", ["trip_id", "route_id"], optional, |[id, route_id], [direction_id, service_id]| {
        rows += usize::from(!id.is_empty() && !route_id.is_empty());
        if !id.is_empty() && routes.get(route_id).is_some_and(&keeps_trips_of) {
            let trip = Trip {
                route_id: ids.intern(route_id),
                direction_id: direction_id.and_then(|id| id.parse().ok()),
                service: service_id.and_then(|id| services.get(id)).cloned(),
                stops: Box::default(),
            };
            trips.insert(Box::from(id), trip);
        }
        Ok(())
    })?;
    ensure!(rows > 0, "The GTFS has no usable trips.txt");
    trips.shrink_to_fit();

    let mut rows = 0;
    let mut schedules: Vec<Vec<TripStop>> = Vec::new();
    schedules.resize_with(trips.len(), Vec::new);
    // The stops of a trip follow one another: its index is only searched once
    let mut last: (String, Option<usize>) = Default::default();
    let required = ["trip_id", "stop_id", "stop_sequence"];
    let optional = ["arrival_time", "departure_time"];
    archive.read("stop_times.txt", required, optional, |[trip_id, stop_id, sequence], [arrival, departure]| {
        if trip_id.is_empty() || stop_id.is_empty() || sequence.is_empty() {
            return Ok(());
        }
        rows += 1;
        if last.0 != trip_id {
            last.0.clear();
            last.0.push_str(trip_id);
            last.1 = trips.get_index_of(trip_id);
        }
        if let (Some(index), Ok(stop_sequence)) = (last.1, sequence.trim().parse()) {
            let time = |time: Option<&str>| parse_time(time?).ok();
            schedules[index].push(TripStop {
                stop_sequence,
                stop_id: ids.intern(stop_id),
                arrival: time(arrival),
                departure: time(departure),
            });
        }
        Ok(())
    })?;
    ensure!(rows > 0, "The GTFS has no usable stop_times.txt");

    for (trip, mut stops) in trips.values_mut().zip(schedules) {
        stops.sort_by_key(|stop| stop.stop_sequence);
        trip.stops = stops.into();
    }
    Ok(trips)
}

#[cfg(test)]
pub mod tests {
    use gtfsrt_common::gtfs::testing::archive;
    use jiff::civil::date;

    use super::*;

    pub fn import(files: &[(&str, &str)]) -> Result<Gtfs> {
        Gtfs::import(archive(files), |route| &*route.name != "ignored")
    }

    fn base() -> Vec<(&'static str, &'static str)> {
        vec![
            ("routes.txt", "\u{feff}route_id,route_short_name\r\nR,1\r\nN,\r\nI,ignored\r\n"),
            (
                "stops.txt",
                "stop_id,stop_name,stop_lat,stop_lon,location_type\nA,\"a, \"\"b\"\"\",45.7,4.8,0\nS,s,,,1\n",
            ),
            ("trips.txt", "trip_id,service_id,route_id,direction_id\nT,S,R,1\nX,S,unknown,0\nY,S,I,0\nZ,S,N,\n"),
            (
                "stop_times.txt",
                "trip_id,stop_sequence,stop_id,arrival_time,departure_time\nT,2,B,,25:10:00\nT,1,A,8:05:30,8:06\nT,3,C,,\n",
            ),
            (
                "calendar.txt",
                "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\n\
                 S,1,1,1,1,1,0,0,20261201,20261231\n",
            ),
            ("calendar_dates.txt", "service_id,date,exception_type\nS,20261225,2\nS,20261226,1\n"),
        ]
    }

    #[test]
    fn imports_and_sorts() {
        let gtfs = import(&base()).unwrap();
        assert_eq!(gtfs.trips.keys().map(|id| &**id).collect::<Vec<_>>(), ["T", "Z"]);
        assert_eq!(&*gtfs.routes["N"].name, "N");
        assert_eq!(gtfs.routes_named("1").collect::<Vec<_>>(), ["R"]);
        assert_eq!(gtfs.stops.len(), 1);
        assert_eq!(&*gtfs.stops["A"].name, "a, \"b\"");

        let trip = &gtfs.trips["T"];
        assert_eq!(trip.direction_id, Some(1));
        assert_eq!(gtfs.trips["Z"].direction_id, None);
        assert_eq!(trip.stops[0].arrival, Some(8 * 3600 + 5 * 60 + 30));
        assert_eq!(trip.stops[0].departure, Some(8 * 3600 + 6 * 60));
        assert_eq!(trip.end(), Some(25 * 3600 + 600));
    }

    #[test]
    fn services_follow_calendar_and_exceptions() {
        let gtfs = import(&base()).unwrap();
        let operates = |date| gtfs.trips["T"].operates_on(date);
        assert!(operates(date(2026, 12, 24)));
        assert!(!operates(date(2026, 12, 25))); // excluded Friday
        assert!(operates(date(2026, 12, 26))); // included Saturday
        assert!(!operates(date(2026, 12, 27))); // Sunday
        assert!(!operates(date(2027, 1, 4))); // out of range
    }

    #[test]
    fn missing_mandatory_file_is_an_error() {
        let files: Vec<_> = base().into_iter().filter(|(name, _)| *name != "stop_times.txt").collect();
        assert!(import(&files).is_err());
    }
}

//! What is kept of the GTFS.

use std::{
    collections::HashMap,
    io::{Read, Seek},
    sync::Arc,
};

use anyhow::Result;
use gtfsrt_common::gtfs::{Archive, Interner, Service, Services, parse_direction, parse_number, parse_time};
use jiff::civil::{Date, Time};

pub struct Stop {
    pub id: Box<str>,
    code: Box<str>,
}

pub struct StopTime {
    pub sequence: u32,
    /// Departure time (wrapped past 24:00:00).
    pub time: Time,
    pub stop: Arc<Stop>,
}

pub struct Trip {
    pub id: Box<str>,
    pub route_id: Arc<str>,
    pub direction_id: u32,
    service: Arc<Service>,
    /// In file order.
    stop_times: Vec<StopTime>,
}

impl Trip {
    /// Finds a stop by its code. The last one prevails when a trip serves it several times.
    pub fn stop_time_at(&self, code: &str) -> Option<&StopTime> {
        self.stop_times.iter().rfind(|stop_time| *stop_time.stop.code == *code)
    }
}

pub struct Gtfs {
    /// By headsign, in file order.
    trips: HashMap<Box<str>, Vec<Trip>>,
}

impl Gtfs {
    pub fn import(archive: &mut Archive<impl Read + Seek>) -> Result<Self> {
        let services = Services::import(archive, |_| true)?;

        let mut stops: HashMap<Box<str>, Arc<Stop>> = HashMap::new();
        archive.read("stops.txt", ["stop_id", "stop_code"], ["location_type"], |[id, code], [location_type]| {
            if matches!(location_type, None | Some("" | "0")) {
                stops.insert(id.into(), Arc::new(Stop { id: id.into(), code: code.into() }));
            }
            Ok(())
        })?;

        let mut route_ids = Interner::default();
        let mut headsigns = Interner::default();
        let mut trips: Vec<(Arc<str>, Trip)> = Vec::new();
        let mut indices: HashMap<Box<str>, usize> = HashMap::new();
        let columns = ["trip_id", "service_id", "route_id", "trip_headsign"];
        archive.read(
            "trips.txt",
            columns,
            ["direction_id"],
            |[id, service_id, route_id, headsign], [direction_id]| {
                let Some(service) = services.get(service_id) else { return Ok(()) };
                let trip = Trip {
                    id: id.into(),
                    route_id: route_ids.intern(route_id),
                    direction_id: parse_direction(direction_id)?,
                    service: service.clone(),
                    stop_times: Vec::new(),
                };
                let trip = (headsigns.intern(headsign), trip);
                match indices.get(id) {
                    Some(&index) => trips[index] = trip,
                    None => {
                        indices.insert(id.into(), trips.len());
                        trips.push(trip);
                    }
                }
                Ok(())
            },
        )?;

        let columns = ["trip_id", "stop_id", "stop_sequence", "departure_time"];
        archive.read("stop_times.txt", columns, [], |[trip_id, stop_id, sequence, time], []| {
            if let (Some(&index), Some(stop)) = (indices.get(trip_id), stops.get(stop_id)) {
                let time = parse_time(time)?;
                trips[index].1.stop_times.push(StopTime {
                    sequence: parse_number(sequence)?,
                    time: Time::constant((time / 3600 % 24) as i8, (time / 60 % 60) as i8, (time % 60) as i8, 0),
                    stop: stop.clone(),
                });
            }
            Ok(())
        })?;

        let mut by_headsign: HashMap<Box<str>, Vec<Trip>> = HashMap::new();
        for (headsign, mut trip) in trips {
            trip.stop_times.shrink_to_fit();
            by_headsign.entry((*headsign).into()).or_default().push(trip);
        }
        Ok(Self { trips: by_headsign })
    }

    /// Trips operating on the given date with this headsign.
    pub fn trips_to(&self, headsign: &str, date: Date) -> impl Iterator<Item = &Trip> {
        self.trips.get(headsign).into_iter().flatten().filter(move |trip| trip.service.operates_on(date))
    }
}

#[cfg(test)]
pub mod tests {
    use gtfsrt_common::gtfs::testing::archive;
    use jiff::civil::{date, time};

    use super::*;

    pub fn import(files: &[(&str, &str)]) -> Result<Gtfs> {
        Gtfs::import(&mut archive(files))
    }

    /// Trips `T1` then `T2` head to `H`, from stop `A` (code `CA`) to `B` (code `CB`), on December 2026 weekdays.
    pub fn base() -> Vec<(&'static str, &'static str)> {
        vec![
            ("stops.txt", "\u{feff}stop_id,stop_code,location_type\nA,CA,\nB,CB,0\nP,CP,1\n"),
            (
                "trips.txt",
                "trip_id,service_id,route_id,direction_id,trip_headsign\nT1,S,R,1,H\nT2,S,R,1,H\nX,unknown,R,0,H\n",
            ),
            (
                "stop_times.txt",
                "trip_id,stop_sequence,stop_id,departure_time\nT1,1,A,8:05:30\nT1,2,B,8:10:00\nT1,3,P,8:15:00\n\
                 T2,1,A,23:55:00\nT2,2,B,24:10:00\n",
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
    fn imports_trips() {
        let gtfs = import(&base()).unwrap();
        let trips = &gtfs.trips["H"];
        assert_eq!(trips.iter().map(|trip| &*trip.id).collect::<Vec<_>>(), ["T1", "T2"]);

        let trip = &trips[0];
        assert_eq!((&*trip.route_id, trip.direction_id), ("R", 1));
        assert_eq!(trip.stop_times.len(), 2); // P is not a boarding stop
        assert_eq!(&*trip.stop_time_at("CA").unwrap().stop.id, "A");
        assert_eq!(trip.stop_time_at("CA").unwrap().time, time(8, 5, 30, 0));
        assert_eq!(trips[1].stop_time_at("CB").unwrap().time, time(0, 10, 0, 0));
    }

    #[test]
    fn only_finds_operating_trips() {
        let gtfs = import(&base()).unwrap();
        let count = |headsign, day| gtfs.trips_to(headsign, date(2026, 12, day)).count();
        assert_eq!(count("H", 24), 2);
        assert_eq!(count("H", 25), 0);
        assert_eq!(count("G", 24), 0);
    }

    #[test]
    fn missing_mandatory_file_is_an_error() {
        let files: Vec<_> = base().into_iter().filter(|(name, _)| *name != "stop_times.txt").collect();
        assert!(import(&files).is_err());
    }
}

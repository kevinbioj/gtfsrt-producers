use std::{
    collections::{HashMap, HashSet},
    io::{Read, Seek},
    sync::Arc,
};

use anyhow::Result;
use gtfsrt_common::gtfs::{
    Archive, Interner, Service, Services, parse_direction, parse_number, parse_time, service_base,
};
use jiff::{ToSpan, civil::Date, tz::TimeZone};

const ID_PREFIX: &str = "7-";
const METRO: &str = "1";

pub struct Call {
    pub stop_id: Arc<str>,
    pub sequence: u32,
    pub time: i64,
}

pub struct Trip {
    pub id: Arc<str>,
    pub route_id: Arc<str>,
    pub direction_id: u32,
    service: Arc<Service>,
    pub calls: Vec<Call>,
}

impl Trip {
    pub fn call_at(&self, stop: &str) -> Option<usize> {
        self.calls.iter().position(|call| call.stop_id.strip_prefix(ID_PREFIX) == Some(stop))
    }
}

pub struct Run {
    pub date: Date,
    pub base: i64,
    pub trip: Arc<Trip>,
}

impl Run {
    pub fn scheduled(&self, call: usize) -> i64 {
        self.base + self.trip.calls[call].time
    }

    pub fn starts_at(&self) -> i64 {
        self.scheduled(0)
    }

    pub fn ends_at(&self) -> i64 {
        self.scheduled(self.trip.calls.len() - 1)
    }
}

pub struct Gtfs {
    trips: HashMap<(Arc<str>, u32), Vec<Arc<Trip>>>,
}

impl Gtfs {
    pub fn import(archive: &mut Archive<impl Read + Seek>) -> Result<Self> {
        let mut metro_ids = HashSet::new();
        archive.read("routes.txt", ["route_id", "route_type"], [], |[id, kind], []| {
            if kind.trim() == METRO {
                metro_ids.insert(id.to_owned());
            }
            Ok(())
        })?;

        let services = Services::import(archive, |_| true)?;
        let mut ids = Interner::default();
        let mut trips: HashMap<Arc<str>, Trip> = HashMap::new();
        let columns = ["trip_id", "service_id", "route_id"];
        archive.read("trips.txt", columns, ["direction_id"], |[id, service_id, route_id], [direction_id]| {
            if let (true, Some(service)) = (metro_ids.contains(route_id), services.get(service_id)) {
                let id: Arc<str> = id.into();
                let trip = Trip {
                    id: id.clone(),
                    route_id: ids.intern(route_id),
                    direction_id: parse_direction(direction_id)?,
                    service: service.clone(),
                    calls: Vec::new(),
                };
                trips.insert(id, trip);
            }
            Ok(())
        })?;

        let columns = ["trip_id", "stop_id", "stop_sequence", "arrival_time"];
        archive.read("stop_times.txt", columns, [], |[trip_id, stop_id, sequence, time], []| {
            if let Some(trip) = trips.get_mut(trip_id) {
                let time = parse_time(time)?.into();
                trip.calls.push(Call { stop_id: ids.intern(stop_id), sequence: parse_number(sequence)?, time });
            }
            Ok(())
        })?;

        let mut by_direction: HashMap<(Arc<str>, u32), Vec<Arc<Trip>>> = HashMap::new();
        for mut trip in trips.into_values().filter(|trip| trip.calls.len() > 1) {
            trip.calls.sort_by_key(|call| call.sequence);
            trip.calls.shrink_to_fit();
            by_direction.entry((trip.route_id.clone(), trip.direction_id)).or_default().push(Arc::new(trip));
        }
        Ok(Self { trips: by_direction })
    }

    pub fn runs(
        &self,
        line: &str,
        direction_id: u32,
        ends_after: i64,
        starts_before: i64,
        today: Date,
        timezone: &TimeZone,
    ) -> Vec<Run> {
        let route_id: Arc<str> = format!("{ID_PREFIX}{line}").into();
        let trips = self.trips.get(&(route_id, direction_id)).map(Vec::as_slice).unwrap_or_default();
        let mut runs: Vec<Run> = [today.saturating_sub(1.day()), today]
            .into_iter()
            .flat_map(|date| {
                let base = service_base(date, timezone);
                trips.iter().map(move |trip| Run { date, base, trip: trip.clone() })
            })
            .filter(|run| run.ends_at() >= ends_after && run.starts_at() <= starts_before)
            .filter(|run| run.trip.service.operates_on(run.date))
            .collect();
        runs.sort_by_key(Run::starts_at);
        runs
    }
}

//! What is kept of the GTFS.

use std::{
    collections::{HashMap, HashSet},
    io::{Read, Seek},
    sync::Arc,
};

use anyhow::Result;
use gtfsrt_common::{
    gtfs::{Archive, Interner, Service, Services, parse_number, parse_time},
    location::{Shape, ShapePoint, Stop},
};
use jiff::civil::Date;

pub struct StopTime {
    pub sequence: u32,
    /// Seconds since the base of the service day (see `service_base`); may exceed 24 hours.
    pub arrival: i32,
    pub departure: i32,
    /// Distance travelled along the shape of the trip, in metres.
    pub distance: Option<f32>,
    pub stop_id: Arc<str>,
}

impl Stop for StopTime {
    fn distance(&self) -> Option<f64> {
        self.distance.map(f64::from)
    }
}

pub struct Trip {
    pub id: Arc<str>,
    pub route_id: Arc<str>,
    pub direction_id: Option<u32>,
    pub shape: Option<Arc<Shape>>,
    /// Sorted by sequence, never empty.
    pub stop_times: Vec<StopTime>,
    service: Arc<Service>,
}

impl Trip {
    pub fn first_departure(&self) -> i64 {
        self.stop_times.first().map_or(0, |stop| stop.departure.into())
    }

    pub fn last_arrival(&self) -> i64 {
        self.stop_times.last().map_or(0, |stop| stop.arrival.into())
    }
}

pub struct Gtfs {
    /// Every route of the network: short name → id.
    routes: HashMap<Box<str>, Arc<str>>,
    /// By id.
    trips: HashMap<Arc<str>, Arc<Trip>>,
    /// By route id, in file order.
    trips_by_route: HashMap<Arc<str>, Vec<Arc<Trip>>>,
}

/// A trip whose stop times, service and shape are not known yet.
struct PendingTrip {
    id: Arc<str>,
    route_id: Arc<str>,
    service_id: Arc<str>,
    direction_id: Option<u32>,
    shape_id: Option<Arc<str>>,
}

impl Gtfs {
    /// Only keeps the trips of the given lines (by number) and what relates to them: the rest of the network, over 95%
    /// of the shapes, cannot be matched. Every route remains known though.
    pub fn import(archive: &mut Archive<impl Read + Seek>, line_numbers: &HashSet<&str>) -> Result<Self> {
        let mut routes: HashMap<Box<str>, Arc<str>> = HashMap::new();
        archive.read("routes.txt", ["route_id", "route_short_name"], [], |[id, short_name], []| {
            routes.insert(short_name.into(), id.into());
            Ok(())
        })?;
        let route_ids = line_numbers.iter().filter_map(|number| routes.get(*number).cloned()).collect();

        let pending_trips = import_trips(archive, &route_ids)?;
        let mut stop_times = import_stop_times(archive, &pending_trips)?;
        let service_ids: HashSet<&str> = pending_trips.iter().map(|trip| &*trip.service_id).collect();
        let services = Services::import(archive, |id| service_ids.contains(id))?;
        let shape_ids = pending_trips.iter().filter_map(|trip| trip.shape_id.as_deref()).collect();
        let shapes = import_shapes(archive, shape_ids)?;

        let mut trips = HashMap::new();
        let mut trips_by_route: HashMap<Arc<str>, Vec<Arc<Trip>>> = HashMap::new();
        for PendingTrip { id, route_id, service_id, direction_id, shape_id } in pending_trips {
            let Some(stop_times) = stop_times.remove(&id) else { continue };
            let trip = Arc::new(Trip {
                id: id.clone(),
                route_id: route_id.clone(),
                direction_id,
                shape: shape_id.and_then(|id| shapes.get(&*id).cloned()),
                stop_times,
                // Without any record, the service never operates
                service: services.get(&service_id).cloned().unwrap_or_default(),
            });
            trips.insert(id, trip.clone());
            trips_by_route.entry(route_id).or_default().push(trip);
        }

        Ok(Self { routes, trips, trips_by_route })
    }

    pub fn route_id(&self, line_number: &str) -> Option<&str> {
        self.routes.get(line_number).map(|id| &**id)
    }

    pub fn trip(&self, id: &str) -> Option<&Arc<Trip>> {
        self.trips.get(id)
    }

    pub fn trip_count(&self) -> usize {
        self.trips.len()
    }

    /// Trips of a route operating on a service day.
    pub fn operating_trips(&self, route_id: &str, date: Date) -> impl Iterator<Item = &Arc<Trip>> {
        self.trips_by_route.get(route_id).into_iter().flatten().filter(move |trip| trip.service.operates_on(date))
    }
}

fn import_trips(archive: &mut Archive<impl Read + Seek>, route_ids: &HashSet<Arc<str>>) -> Result<Vec<PendingTrip>> {
    let mut ids = Interner::default();
    let mut trips = Vec::new();
    let optional = ["direction_id", "shape_id"];
    archive.read(
        "trips.txt",
        ["trip_id", "route_id", "service_id"],
        optional,
        |[id, route_id, service_id], [direction_id, shape_id]| {
            let is_set = |value: &&str| !value.is_empty();
            if let Some(route_id) = route_ids.get(route_id) {
                trips.push(PendingTrip {
                    id: id.into(),
                    route_id: route_id.clone(),
                    service_id: ids.intern(service_id),
                    direction_id: direction_id.filter(is_set).map(parse_number).transpose()?,
                    shape_id: shape_id.filter(is_set).map(|id| ids.intern(id)),
                });
            }
            Ok(())
        },
    )?;
    Ok(trips)
}

/// By trip id, sorted by sequence.
fn import_stop_times(
    archive: &mut Archive<impl Read + Seek>,
    trips: &[PendingTrip],
) -> Result<HashMap<Arc<str>, Vec<StopTime>>> {
    // Shared between the stop times
    let mut stop_ids: HashSet<Arc<str>> = HashSet::new();
    archive.read("stops.txt", ["stop_id"], [], |[id], []| {
        stop_ids.insert(id.into());
        Ok(())
    })?;

    let mut stop_times: HashMap<Arc<str>, Vec<StopTime>> =
        trips.iter().map(|trip| (trip.id.clone(), Vec::new())).collect();
    archive.read(
        "stop_times.txt",
        ["trip_id", "stop_id", "stop_sequence", "arrival_time", "departure_time"],
        ["shape_dist_traveled"],
        |[trip_id, stop_id, sequence, arrival, departure], [distance]| {
            let (Some(stop_times), Some(stop_id)) = (stop_times.get_mut(trip_id), stop_ids.get(stop_id)) else {
                return Ok(());
            };
            let (arrival, departure) = match (arrival, departure) {
                ("", time) | (time, "") => (time, time),
                times => times,
            };
            stop_times.push(StopTime {
                sequence: parse_number(sequence)?,
                arrival: parse_time(arrival)?,
                departure: parse_time(departure)?,
                distance: distance.filter(|distance| !distance.is_empty()).map(parse_number).transpose()?,
                stop_id: stop_id.clone(),
            });
            Ok(())
        },
    )?;

    stop_times.retain(|_, stop_times| !stop_times.is_empty());
    for stop_times in stop_times.values_mut() {
        stop_times.sort_by_key(|stop_time| stop_time.sequence);
        stop_times.shrink_to_fit();
    }
    Ok(stop_times)
}

fn import_shapes(
    archive: &mut Archive<impl Read + Seek>,
    shape_ids: HashSet<&str>,
) -> Result<HashMap<Box<str>, Arc<Shape>>> {
    let mut points: HashMap<Box<str>, Vec<(f64, ShapePoint)>> =
        shape_ids.into_iter().map(|id| (id.into(), Vec::new())).collect();
    let columns = ["shape_id", "shape_pt_sequence", "shape_pt_lat", "shape_pt_lon", "shape_dist_traveled"];
    archive.read("shapes.txt", columns, [], |[id, sequence, latitude, longitude, distance], []| {
        if let Some(points) = points.get_mut(id) {
            let point = ShapePoint::new(parse_number(latitude)?, parse_number(longitude)?, parse_number(distance)?);
            points.push((parse_number(sequence)?, point));
        }
        Ok(())
    })?;

    points.retain(|_, points| !points.is_empty());
    Ok(points.into_iter().map(|(id, points)| (id, Arc::new(Shape::new(points)))).collect())
}

#[cfg(test)]
pub mod tests {
    use gtfsrt_common::gtfs::testing::archive;
    use jiff::civil::date;

    use super::*;

    /// Line 1 (route R) goes A → B → C, along the equator; trips T1 at 08:00, T2 at 09:00 and N at 24:30.
    /// It runs from Monday to Friday in December 2026, but on the 26th instead of the 25th.
    pub fn gtfs() -> Gtfs {
        let mut stop_times =
            "trip_id,stop_sequence,stop_id,arrival_time,departure_time,shape_dist_traveled\n".to_owned();
        for (trip, hour, minute) in [("T1", 8, 0), ("T2", 9, 0), ("N", 24, 30), ("X", 8, 0)] {
            stop_times += &format!("{trip},3,C,{hour}:{:02}:00,,2226.4\n", minute + 20);
            stop_times += &format!("{trip},1,A,{hour}:{minute:02}:00,{hour}:{minute:02}:30,0\n");
            stop_times += &format!("{trip},2,B,{hour}:{:02}:00,{hour}:{:02}:00,1113.2\n", minute + 10, minute + 10);
        }
        let files = [
            ("routes.txt", "\u{feff}route_id,route_short_name\nR,1\nR2,2\nR3,3\n"),
            ("stops.txt", "stop_id,stop_name\nA,a\nB,b\nC,c\n"),
            (
                "trips.txt",
                "trip_id,service_id,route_id,direction_id,shape_id\nT1,S,R,1,P\nT2,S,R,,P\nN,S,R,0,\nX,S,R3,0,P\n",
            ),
            ("stop_times.txt", &stop_times),
            (
                "calendar.txt",
                "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\n\
                 S,1,1,1,1,1,0,0,20261201,20261231\n",
            ),
            ("calendar_dates.txt", "service_id,date,exception_type\nS,20261225,2\nS,20261226,1\n"),
            (
                "shapes.txt",
                "shape_id,shape_pt_lat,shape_pt_lon,shape_pt_sequence,shape_dist_traveled\n\
                 P,0,0.02,2,2226.4\nP,0,0,1,0\n",
            ),
        ];

        Gtfs::import(&mut archive(&files), &HashSet::from(["1", "unknown"])).unwrap()
    }

    #[test]
    fn imports_the_requested_lines() {
        let gtfs = gtfs();
        assert_eq!(gtfs.trip_count(), 3);
        assert_eq!(gtfs.route_id("3"), Some("R3"));
        assert!(gtfs.trip("X").is_none());

        let trip = gtfs.trip("T1").unwrap();
        assert_eq!(trip.direction_id, Some(1));
        assert!(trip.shape.is_some());
        let stops: Vec<_> = trip.stop_times.iter().map(|stop| (&*stop.stop_id, stop.arrival, stop.departure)).collect();
        assert_eq!(stops, [("A", 28_800, 28_830), ("B", 29_400, 29_400), ("C", 30_000, 30_000)]);

        let night_trip = gtfs.trip("N").unwrap();
        assert_eq!(night_trip.first_departure(), 24 * 3600 + 30 * 60 + 30);
        assert!(night_trip.shape.is_none());
        assert_eq!(gtfs.trip("T2").unwrap().direction_id, None);
    }

    #[test]
    fn services_follow_calendar_and_exceptions() {
        let gtfs = gtfs();
        let operates = |date| gtfs.operating_trips("R", date).next().is_some();
        assert!(operates(date(2026, 12, 24)));
        assert!(!operates(date(2026, 12, 25))); // excluded Friday
        assert!(operates(date(2026, 12, 26))); // included Saturday
        assert!(!operates(date(2026, 12, 27))); // Sunday
        assert!(!operates(date(2027, 1, 4))); // out of range
        assert!(gtfs.operating_trips("R2", date(2026, 12, 24)).next().is_none());
    }
}

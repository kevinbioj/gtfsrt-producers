//! Finds the trips of a Pysae group in the GTFS of TCL.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use gtfsrt_common::{
    gtfs::{format_date, parse_date, service_base},
    gtfs_rt::TripDescriptor,
};
use jiff::civil::Date;

use super::{
    Group,
    matching::{MatchedSegment, match_trip},
};
use crate::gtfs::{Gtfs, Trip, timezone, today};

/// The two GTFS to bring together.
pub struct GtfsPair {
    pub pysae: Arc<Gtfs>,
    pub tcl: Arc<Gtfs>,
}

impl GtfsPair {
    pub fn is(&self, pysae: &Arc<Gtfs>, tcl: &Arc<Gtfs>) -> bool {
        Arc::ptr_eq(&self.pysae, pysae) && Arc::ptr_eq(&self.tcl, tcl)
    }
}

/// A Pysae trip brought to the GTFS of TCL: its service day, and the TCL trips covering it.
pub struct ResolvedTrip {
    /// Formatted as `YYYYMMDD`.
    pub date: String,
    pub midnight: i64,
    pub pysae_trip_id: String,
    pub segments: Vec<MatchedSegment>,
}

/// Trips are searched only once by service day.
pub struct TripResolver {
    group: &'static Group,
    pub pair: GtfsPair,
    days: HashMap<Date, Day>,
}

struct Day {
    /// As a Unix timestamp, in seconds.
    midnight: i64,
    trips: HashMap<String, Arc<ResolvedTrip>>,
}

impl TripResolver {
    pub fn new(group: &'static Group, pair: GtfsPair) -> Self {
        Self { group, pair, days: HashMap::new() }
    }

    /// TCL routes that a Pysae route may stand for.
    pub fn tcl_routes_of(&self, pysae_route_id: &str) -> Vec<&str> {
        let name = self.pair.pysae.routes.get(pysae_route_id).map_or(pysae_route_id, |route| &route.name);
        let mut route_ids = Vec::new();
        for tcl_name in self.group.tcl_line_names(name) {
            route_ids.extend(self.pair.tcl.routes_named(&tcl_name));
        }
        route_ids
    }

    pub fn resolve(&mut self, descriptor: Option<&TripDescriptor>) -> Option<Arc<ResolvedTrip>> {
        let trip_id = descriptor.and_then(|trip| trip.trip_id.as_deref()).filter(|id| !id.is_empty())?;

        let date = service_date_of(descriptor);
        let new_day = || Day { midnight: service_base(date, &timezone()), trips: HashMap::new() };
        let day = self.days.entry(date).or_insert_with(new_day);
        if let Some(resolved) = day.trips.get(trip_id) {
            return Some(resolved.clone());
        }
        let midnight = day.midnight;

        let segments = match self.pair.pysae.trips.get(trip_id) {
            Some(trip) => self.find_segments(trip_id, trip, date),
            None => Vec::new(),
        };
        let formatted_date = format_date(date);
        if segments.is_empty() {
            eprintln!("⚠ Pysae {}: trip {trip_id} ({formatted_date}) not found in the TCL GTFS.", self.group.name);
        }
        let resolved =
            Arc::new(ResolvedTrip { date: formatted_date, midnight, pysae_trip_id: trip_id.to_owned(), segments });
        if let Some(day) = self.days.get_mut(&date) {
            day.trips.insert(trip_id.to_owned(), resolved.clone());
        }
        Some(resolved)
    }

    fn find_segments(&self, trip_id: &str, trip: &Trip, date: Date) -> Vec<MatchedSegment> {
        let mut candidates = Vec::new();
        for route_id in self.tcl_routes_of(&trip.route_id) {
            candidates.extend(
                self.pair
                    .tcl
                    .trips
                    .iter()
                    .filter(|(_, candidate)| &*candidate.route_id == route_id && candidate.operates_on(date))
                    .map(|(id, candidate)| (&**id, candidate)),
            );
        }
        match_trip(&self.pair, &trip.stops, &candidates, trip_id)
    }

    /// Forgets the service days that none of these trips refers to.
    pub fn keep_days_of<'a>(&mut self, descriptors: impl Iterator<Item = Option<&'a TripDescriptor>>) {
        let dates: HashSet<Date> = descriptors.map(service_date_of).collect();
        self.days.retain(|date, _| dates.contains(date));
    }
}

/// Pysae dates its trips; failing that, the current day is used.
fn service_date_of(descriptor: Option<&TripDescriptor>) -> Date {
    descriptor.and_then(|trip| parse_date(trip.start_date.as_deref()?).ok()).unwrap_or_else(today)
}

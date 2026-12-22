//! Finds the trips of the regular GTFS that the ones of a source stand for.

use std::sync::Arc;

use gtfsrt_common::gtfs::{format_date, service_base};
use jiff::{Timestamp, ToSpan, civil::Date, tz::TimeZone};

use crate::{
    gtfs::{Gtfs, StopTime, Trip},
    sources::{Line, Platforms},
};

/// Seconds around its scheduled times during which a trip without realtime times is deemed running.
const RUNNING_WINDOW_MARGIN: i64 = 30 * 60;

/// Call of a source trip.
pub struct Call {
    pub stop_id: String,
    /// Regular stops standing for the source one; nothing if it is not mapped.
    pub platforms: Option<Platforms>,
    /// Scheduled times according to the source (announced time minus delay), in seconds since the epoch.
    pub arrival: Option<i64>,
    pub departure: Option<i64>,
}

#[derive(Clone)]
pub struct TripMatch {
    pub trip: Arc<Trip>,
    pub start_date: Date,
    /// Reference instant of the service day, in seconds since the epoch.
    pub service_base: i64,
    /// For each call, the index of the matching stop time of the trip.
    pub alignment: Vec<Option<usize>>,
    /// Sum of the time deviations, in seconds: the lower, the better. Nothing if times were not compared.
    pub score: Option<i64>,
}

impl TripMatch {
    /// Identifies the trip on its service day.
    pub fn key(&self) -> String {
        format!("{}:{}", self.trip.id, self.start_date())
    }

    /// `YYYYMMDD`
    pub fn start_date(&self) -> String {
        format_date(self.start_date)
    }

    /// Whether times are closer than the ones of another match, those that were not compared being the worst.
    pub fn is_better_than(&self, other: &Self) -> bool {
        self.score.unwrap_or(i64::MAX) < other.score.unwrap_or(i64::MAX)
    }
}

/// Index of the stop time of the trip at one of the given platforms.
///
/// If there are several (loop), the first one starting at `from_index` is preferred. The order is not enforced though: the
/// AVL system and the regular GTFS do not always agree on the order of two neighbouring stops (e.g. La Ferté-Macé on
/// lines 407 and 423, Argentan on line 408).
pub fn find_stop(stop_times: &[StopTime], platforms: Platforms, from_index: usize) -> Option<usize> {
    let mut indices = (0..stop_times.len()).filter(|&index| platforms.contains(&&*stop_times[index].stop_id));
    let first = indices.next()?;
    if first >= from_index { Some(first) } else { indices.find(|&index| index >= from_index).or(Some(first)) }
}

/// Matches each call with a stop time of the trip.
pub fn align_calls(calls: &[Call], trip: &Trip) -> Vec<Option<usize>> {
    let mut from_index = 0;
    calls
        .iter()
        .map(|call| {
            let index = find_stop(&trip.stop_times, call.platforms?, from_index)?;
            from_index = index + 1;
            Some(index)
        })
        .collect()
}

/// Calls at stops that are not mapped (not served in the regular GTFS) are ignored; among the others, a single one that
/// the trip does not serve is tolerated.
fn is_acceptable(calls: &[Call], alignment: &[Option<usize>]) -> bool {
    let mapped = calls.iter().filter(|call| call.platforms.is_some()).count();
    let aligned = alignment.iter().flatten().count();
    aligned >= mapped.min(2) && mapped - aligned <= 1
}

/// Trips of the line that serve the calls, on the service day of the given instant and the previous one (for the trips
/// running past midnight).
fn candidates(gtfs: &Gtfs, timezone: &TimeZone, line: Line, calls: &[Call], timestamp: i64) -> Vec<TripMatch> {
    let (Some(route_id), Ok(timestamp)) = (gtfs.route_id(line.number), Timestamp::from_second(timestamp)) else {
        return Vec::new();
    };
    let date = timestamp.to_zoned_datetime(timezone.clone()).date();

    let mut candidates = Vec::new();
    for start_date in [date, date.saturating_sub(1.day())] {
        let service_base = service_base(start_date, timezone);
        for trip in gtfs.operating_trips(route_id, start_date) {
            let alignment = align_calls(calls, trip);
            if is_acceptable(calls, &alignment) {
                candidates.push(TripMatch { trip: trip.clone(), start_date, service_base, alignment, score: None });
            }
        }
    }
    candidates
}

/// Finds the regular trip of a source trip that has times: same line, same stops, and the closest scheduled times (each
/// of them within `max_deviation` seconds).
pub fn match_timed_trip(
    gtfs: &Gtfs,
    timezone: &TimeZone,
    line: Line,
    calls: &[Call],
    max_deviation: i64,
) -> Option<TripMatch> {
    let first_time = calls.iter().find_map(|call| call.departure.or(call.arrival))?;

    candidates(gtfs, timezone, line, calls, first_time)
        .into_iter()
        .filter_map(|candidate| {
            let score = time_deviation(&candidate, calls, max_deviation)?;
            Some(TripMatch { score: Some(score), ..candidate })
        })
        // The trip serving the most calls wins (e.g. Évreux > Rouen over the additional Louviers > Rouen on Mondays, at
        // the same times on their common section), then the closest one
        .min_by_key(|candidate| (candidate.alignment.iter().filter(|index| index.is_none()).count(), candidate.score))
}

/// Sum of the deviations between the times of the calls and the ones of the trip; nothing if one of them exceeds
/// `max_deviation` or if there is none.
fn time_deviation(candidate: &TripMatch, calls: &[Call], max_deviation: i64) -> Option<i64> {
    let mut total = None;
    for (call, index) in calls.iter().zip(&candidate.alignment) {
        let Some(index) = *index else { continue };
        let stop_time = &candidate.trip.stop_times[index];
        let deviation = match (call.arrival, call.departure) {
            (Some(arrival), _) => arrival - (candidate.service_base + i64::from(stop_time.arrival)),
            (None, Some(departure)) => departure - (candidate.service_base + i64::from(stop_time.departure)),
            (None, None) => continue,
        };
        if deviation.abs() > max_deviation {
            return None;
        }
        *total.get_or_insert(0) += deviation.abs();
    }
    total
}

/// Last resort for a source trip without any time (every call in NO_DATA) that is not in the cache: it is only matched
/// if a single compatible trip is running at that time.
pub fn match_running_trip(gtfs: &Gtfs, timezone: &TimeZone, line: Line, calls: &[Call], now: i64) -> Option<TripMatch> {
    let mut running = candidates(gtfs, timezone, line, calls, now).into_iter().filter(|candidate| {
        let starts_at = candidate.service_base + candidate.trip.first_departure();
        let ends_at = candidate.service_base + candidate.trip.last_arrival();
        (starts_at - RUNNING_WINDOW_MARGIN..=ends_at + RUNNING_WINDOW_MARGIN).contains(&now)
    });
    let candidate = running.next()?;
    running.next().is_none().then_some(candidate)
}

#[cfg(test)]
pub mod tests {
    use jiff::civil::date;

    use super::*;
    use crate::{
        gtfs::tests::gtfs,
        sources::{Source, tests::source},
    };

    pub fn paris() -> TimeZone {
        TimeZone::get("Europe/Paris").unwrap()
    }

    /// Timestamp of a time of 2026-12-21, a Monday.
    pub fn at(hour: i64, minute: i64) -> i64 {
        service_base(date(2026, 12, 21), &paris()) + hour * 3600 + minute * 60
    }

    fn line(source: &Source) -> Line<'_> {
        source.line(Some("R1")).unwrap()
    }

    fn call(stop_id: &str, arrival: Option<i64>) -> Call {
        let platforms = source().line(Some("R1")).unwrap().platforms(stop_id);
        Call { stop_id: stop_id.into(), platforms, arrival, departure: None }
    }

    fn match_calls(calls: &[Call]) -> Option<TripMatch> {
        match_timed_trip(&gtfs(), &paris(), line(&source()), calls, 600)
    }

    #[test]
    fn prefers_stops_ahead() {
        let stop_times: Vec<_> = ["A", "B", "A"]
            .into_iter()
            .map(|id| StopTime { sequence: 0, stop_id: id.into(), arrival: 0, departure: 0, distance: None })
            .collect();
        assert_eq!(find_stop(&stop_times, &["A"], 0), Some(0));
        assert_eq!(find_stop(&stop_times, &["A"], 1), Some(2));
        assert_eq!(find_stop(&stop_times, &["B"], 2), Some(1));
        assert_eq!(find_stop(&stop_times, &["C"], 0), None);
    }

    #[test]
    fn matches_the_closest_trip() {
        let calls = [call("a", Some(at(8, 5))), call("b", Some(at(8, 12))), call("z", None)];
        let found = match_calls(&calls).unwrap();
        assert_eq!(found.key(), "T1:20261221");
        assert_eq!(found.alignment, [Some(0), Some(1), None]);
        assert_eq!(found.score, Some(7 * 60));

        assert_eq!(&*match_calls(&[call("a", Some(at(9, 5)))]).unwrap().trip.id, "T2");
        assert!(match_calls(&[call("a", Some(at(8, 5))), call("b", Some(at(8, 21)))]).is_none());
        assert!(match_calls(&[call("a", None)]).is_none());
        assert!(match_calls(&[call("z", Some(at(8, 0)))]).is_none());
    }

    #[test]
    fn matches_trips_of_the_previous_day() {
        let found = match_calls(&[call("a", Some(at(24, 30))), call("c", Some(at(24, 50)))]).unwrap();
        assert_eq!(found.key(), "N:20261221");
    }

    #[test]
    fn running_trip_has_to_be_alone() {
        let find = |now| {
            let source = source();
            let calls = [call("a", None), call("b", None)];
            match_running_trip(&gtfs(), &paris(), line(&source), &calls, now).map(|found| found.trip.id.to_string())
        };
        assert_eq!(find(at(8, 10)).as_deref(), Some("T1"));
        assert_eq!(find(at(8, 45)), None); // both T1 and T2
        assert_eq!(find(at(9, 10)).as_deref(), Some("T2"));
        assert_eq!(find(at(12, 0)), None);
    }
}

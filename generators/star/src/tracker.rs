use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use gtfsrt_common::{
    gtfs::format_date,
    gtfs_rt::{StopTimeEvent, StopTimeUpdate, TripDescriptor, TripUpdate, VehicleDescriptor},
};
use jiff::{Timestamp, civil::Date, tz::TimeZone};

use crate::{
    gtfs::{Gtfs, Run, Trip},
    matching::match_in_order,
    passages::{MAX_PASSAGE_LEAD, Platform, Reading, Timing},
};

const MAX_DELAY: i64 = 30 * 60;
const MAX_LINK_GAP: i64 = 45;
const TERMINUS_MARGIN: i64 = 60;
const MAX_DWELL: i64 = 60;
const TRACK_RETENTION: i64 = 10 * 60;
const MAX_SILENCE: i64 = 3 * 60;
const OTHER_TRAIN_COST: i64 = 120;
const CHANGE_CONFIRMATIONS: u32 = 2;
const TAKEOVER_CONFIRMATIONS: u32 = 4;

type Key = (Date, Arc<str>);

struct Step {
    call: usize,
    timing: Timing,
    offset: i64,
    train: Option<u32>,
}

type Train = Vec<Step>;

struct Track {
    trip: Arc<Trip>,
    delay: i64,
    timings: Vec<Timing>,
    train: Option<u32>,
    contender: Option<(u32, u32)>,
    seen_at: i64,
}

impl Track {
    fn starts_at(&self) -> i64 {
        self.timings[0].arrival
    }

    fn ends_at(&self) -> i64 {
        self.timings[self.timings.len() - 1].arrival
    }
}

#[derive(Default)]
pub struct Tracker {
    tracks: HashMap<Key, Track>,
}

pub fn identified(updates: &[(String, TripUpdate)]) -> usize {
    updates.iter().filter(|(_, update)| update.vehicle.is_some()).count()
}

fn median(values: impl Iterator<Item = i64>) -> i64 {
    let mut values: Vec<i64> = values.collect();
    values.sort_unstable();
    values[values.len() / 2]
}

fn key_of(run: &Run) -> Key {
    (run.date, run.trip.id.clone())
}

fn link_trains(template: &Run, platforms: &[&Platform]) -> Vec<Train> {
    let mut platforms: Vec<(usize, &Platform)> =
        platforms.iter().filter_map(|platform| Some((template.trip.call_at(&platform.stop)?, *platform))).collect();
    platforms.sort_by_key(|(call, _)| *call);

    let mut trains: Vec<Train> = Vec::new();
    for (call, platform) in platforms {
        for passage in &platform.passages {
            let offset = passage.timing.arrival - template.scheduled(call);
            let step = Step { call, timing: passage.timing, offset, train: passage.train };
            let gap = |train: &Train| (train[train.len() - 1].offset - offset).abs();
            let closest = trains
                .iter_mut()
                .filter(|train| train[train.len() - 1].call < call && gap(train) <= MAX_LINK_GAP)
                .min_by_key(|train| gap(train));
            match closest {
                Some(train) => train.push(step),
                None => trains.push(vec![step]),
            }
        }
    }
    trains.sort_by_key(|train| median(train.iter().map(|step| step.offset)));
    trains
}

fn delay_of(train: &Train, run: &Run) -> Option<i64> {
    if train[train.len() - 1].call >= run.trip.calls.len() {
        return None;
    }
    let delay = median(train.iter().map(|step| step.timing.arrival - run.scheduled(step.call)));
    (delay.abs() <= MAX_DELAY).then_some(delay)
}

fn timings_of(
    train: &Train,
    run: &Run,
    delay: i64,
    known: Option<&Track>,
    dwells: &HashMap<usize, i64>,
    now: i64,
) -> Vec<Timing> {
    let position = train[0].call;
    let last = run.trip.calls.len() - 1;
    let observed: HashMap<usize, Timing> = train.iter().map(|step| (step.call, step.timing)).collect();
    let mut timings: Vec<Timing> = (0..=last)
        .map(|call| {
            let passed = known.filter(|_| call < position).map(|track| track.timings[call]);
            passed.or_else(|| observed.get(&call).copied()).unwrap_or_else(|| {
                let arrival = run.scheduled(call) + delay;
                let dwell = dwells.get(&call).filter(|_| call < last).map_or(0, |dwell| *dwell.min(&MAX_DWELL));
                Timing { arrival, departure: arrival + dwell }
            })
        })
        .collect();

    for call in position..last {
        let next = timings[call + 1];
        let timing = &mut timings[call];
        if timing.departure >= next.arrival {
            timing.departure = (timing.arrival + next.departure - next.arrival).min(next.arrival);
        }
    }
    let mut latest = i64::MAX;
    for (call, timing) in timings.iter_mut().enumerate().rev() {
        if call < position {
            latest = latest.min(now);
        }
        timing.departure = timing.departure.min(latest);
        timing.arrival = timing.arrival.min(timing.departure);
        latest = timing.arrival;
    }
    timings
}

impl Tracker {
    pub fn update(&mut self, reading: &Reading, gtfs: &Gtfs, timezone: &TimeZone) {
        let now = reading.extracted_at;
        self.tracks.retain(|_, track| now - track.ends_at() < TRACK_RETENTION);

        let Ok(timestamp) = Timestamp::from_second(now) else { return };
        let today = timestamp.to_zoned_datetime(timezone.clone()).date();
        let mut directions: BTreeMap<(&str, u32), Vec<&Platform>> = BTreeMap::new();
        for platform in &reading.platforms {
            directions.entry((&platform.line, platform.direction_id)).or_default().push(platform);
        }
        for ((line, direction_id), platforms) in directions {
            let runs = gtfs.runs(line, direction_id, now - MAX_DELAY, now + MAX_PASSAGE_LEAD, today, timezone);
            self.update_direction(&runs, &platforms, now);
        }
    }

    fn update_direction(&mut self, runs: &[Run], platforms: &[&Platform], now: i64) {
        let Some(template) = runs.iter().min_by_key(|run| (run.starts_at() - now).abs()) else { return };
        let trains = link_trains(template, platforms);
        let costs: Vec<Vec<Option<i64>>> =
            trains.iter().map(|train| runs.iter().map(|run| self.cost(train, run, now)).collect()).collect();
        let dwells = platforms
            .iter()
            .filter_map(|platform| {
                let timing = platform.passages.first()?.timing;
                Some((template.trip.call_at(&platform.stop)?, timing.departure - timing.arrival))
            })
            .collect();

        for (train, run) in trains.iter().zip(match_in_order(&costs)) {
            if let Some(run) = run {
                self.follow(train, &runs[run], &dwells, now);
            }
        }
    }

    fn cost(&self, train: &Train, run: &Run, now: i64) -> Option<i64> {
        let delay = delay_of(train, run)?;
        let key = key_of(run);
        let known_delay = self.tracks.get(&key).map_or(0, |track| track.delay);
        let is_held_elsewhere = self.holder(train, &run.trip, now).is_some_and(|holder| *holder != key);
        Some((delay - known_delay).abs() + if is_held_elsewhere { OTHER_TRAIN_COST } else { 0 })
    }

    fn holder(&self, train: &Train, trip: &Trip, now: i64) -> Option<&Key> {
        let number = train[0].train?;
        self.tracks
            .iter()
            .find(|(_, track)| {
                track.train == Some(number)
                    && track.trip.route_id == trip.route_id
                    && track.trip.direction_id == trip.direction_id
                    && track.ends_at() > now
            })
            .map(|(key, _)| key)
    }

    fn follow(&mut self, train: &Train, run: &Run, dwells: &HashMap<usize, i64>, now: i64) {
        let Some(delay) = delay_of(train, run) else { return };
        let key = key_of(run);
        let timings = timings_of(train, run, delay, self.tracks.get(&key), dwells, now);
        let holder = self.holder(train, &run.trip, now).filter(|holder| **holder != key).cloned();
        let is_held_by_running_trip = holder.as_ref().is_some_and(|holder| self.tracks[holder].starts_at() <= now);

        let (number, contender) = self.tracks.get(&key).map_or((None, None), |track| (track.train, track.contender));
        let (number, contender) = match train[0].train {
            None => (number, contender),
            seen if seen == number => (number, None),
            Some(seen) => {
                let count = contender.filter(|(contender, _)| *contender == seen).map_or(1, |(_, count)| count + 1);
                let required = match number {
                    _ if is_held_by_running_trip => TAKEOVER_CONFIRMATIONS,
                    Some(_) => CHANGE_CONFIRMATIONS,
                    None => 1,
                };
                if count < required { (number, Some((seen, count))) } else { (Some(seen), None) }
            }
        };
        if number.is_some()
            && number == train[0].train
            && let Some(previous) = holder.and_then(|holder| self.tracks.get_mut(&holder))
        {
            previous.train = None;
        }
        self.tracks
            .insert(key, Track { trip: run.trip.clone(), delay, timings, train: number, contender, seen_at: now });
    }

    fn is_busy(&self, train: u32, track: &Track, now: i64) -> bool {
        self.tracks
            .values()
            .any(|other| other.train == Some(train) && other.starts_at() < track.starts_at() && other.ends_at() > now)
    }

    pub fn trip_updates(&self, now: i64) -> Vec<(String, TripUpdate)> {
        let mut tracks: Vec<(&Key, &Track)> = self
            .tracks
            .iter()
            .filter(|(_, track)| now - track.seen_at <= MAX_SILENCE && now - track.ends_at() <= TERMINUS_MARGIN)
            .collect();
        tracks.sort_by_key(|(key, track)| (&track.trip.route_id, track.trip.direction_id, track.starts_at(), *key));
        tracks
            .into_iter()
            .map(|((date, trip_id), track)| {
                let date = format_date(*date);
                let train = track.train.filter(|train| !self.is_busy(*train, track, now));
                (format!("{date}:{trip_id}"), trip_update(track, date, train))
            })
            .collect()
    }
}

fn trip_update(track: &Track, date: String, train: Option<u32>) -> TripUpdate {
    let event = |time| Some(StopTimeEvent { time: Some(time), ..Default::default() });
    let stop_time_update = track.trip.calls.iter().zip(&track.timings).map(|(call, timing)| StopTimeUpdate {
        stop_sequence: Some(call.sequence),
        stop_id: Some(call.stop_id.to_string()),
        arrival: event(timing.arrival),
        departure: event(timing.departure),
        ..Default::default()
    });
    TripUpdate {
        trip: Some(TripDescriptor {
            trip_id: Some(track.trip.id.to_string()),
            start_date: Some(date),
            route_id: Some(track.trip.route_id.to_string()),
            direction_id: Some(track.trip.direction_id),
            ..Default::default()
        }),
        stop_time_update: stop_time_update.collect(),
        vehicle: train.map(|train| {
            let number = format!("{train:02}");
            VehicleDescriptor { id: Some(number.clone()), label: Some(number), ..Default::default() }
        }),
        timestamp: Some(track.seen_at as u64),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::gtfs::testing::archive;
    use jiff::civil::date;

    use super::*;
    use crate::passages::parse;

    fn paris() -> TimeZone {
        TimeZone::get("Europe/Paris").unwrap()
    }

    fn at(time: &str) -> i64 {
        let time: jiff::civil::Time = time.parse().unwrap();
        date(2026, 12, 21).to_datetime(time).to_zoned_datetime(paris()).unwrap().timestamp().as_second()
    }

    fn gtfs() -> Gtfs {
        let mut stop_times = "trip_id,arrival_time,stop_id,stop_sequence\n".to_owned();
        for (trip, minutes) in [("T1", 0), ("T2", 5), ("T3", 10), ("T4", 15)] {
            for (index, stop) in ["A", "B", "C"].iter().enumerate() {
                stop_times += &format!("{trip},10:{:02}:00,7-{stop},{}\n", minutes + index * 2, index + 1);
            }
        }
        stop_times += "BUS,10:00:00,7-A,1\nBUS,10:02:00,7-B,2\n";
        let mut archive = archive(&[
            ("routes.txt", "route_id,route_type\n7-1001,1\n7-0001,3\n"),
            (
                "trips.txt",
                "trip_id,service_id,route_id,direction_id\nT1,S,7-1001,0\nT2,S,7-1001,0\nT3,S,7-1001,0\n\
                 T4,S,7-1001,0\nBUS,S,7-0001,0\n",
            ),
            ("stop_times.txt", &stop_times),
            ("calendar_dates.txt", "service_id,date,exception_type\nS,20261221,1\n"),
        ]);
        Gtfs::import(&mut archive).unwrap()
    }

    type Row<'a> = (&'a str, Option<u32>, [&'a str; 4]);

    fn read(tracker: &mut Tracker, extracted_at: &str, rows: &[Row]) -> HashMap<String, TripUpdate> {
        let rows: Vec<_> = rows
            .iter()
            .map(|(stop, train, times)| {
                let [arrival, departure, next_arrival, next_departure] = times.map(|time| format!("2026-12-21 {time}"));
                serde_json::json!({
                    "idligne": "1001", "sens": 0, "idarret": stop, "idfirsttrain": train,
                    "arriveefirsttrain": arrival, "departfirsttrain": departure,
                    "arriveesecondtrain": next_arrival, "departsecondtrain": next_departure,
                    "heureextraction": extracted_at,
                })
            })
            .collect();
        let reading = parse(&serde_json::to_vec(&rows).unwrap(), at(extracted_at), &paris()).unwrap().unwrap();
        tracker.update(&reading, &gtfs(), &paris());
        let updates = tracker.trip_updates(reading.extracted_at);
        updates.into_iter().map(|(_, update)| (update.trip.clone().unwrap().trip_id.unwrap(), update)).collect()
    }

    fn number(update: &TripUpdate) -> Option<&str> {
        update.vehicle.as_ref()?.label.as_deref()
    }

    fn arrivals(update: &TripUpdate) -> Vec<i64> {
        update.stop_time_update.iter().map(|stop| stop.arrival.unwrap().time.unwrap()).collect()
    }

    fn departures(update: &TripUpdate) -> Vec<i64> {
        update.stop_time_update.iter().map(|stop| stop.departure.unwrap().time.unwrap()).collect()
    }

    const AT_B: [Row; 2] = [
        ("A", None, ["10:05:10", "10:05:30", "10:10:10", "10:10:30"]),
        ("B", Some(1), ["10:02:10", "10:02:30", "10:07:10", "10:07:30"]),
    ];

    #[test]
    fn follows_trains_along_their_trips() {
        let updates = read(&mut Tracker::default(), "10:01:30", &AT_B);
        assert_eq!(updates.len(), 3);
        assert_eq!(number(&updates["T1"]), Some("01"));
        assert_eq!(number(&updates["T2"]), None);
        assert_eq!(arrivals(&updates["T1"])[1..], [at("10:02:10"), at("10:04:10")]);
        assert_eq!(arrivals(&updates["T2"]), [at("10:05:10"), at("10:07:10"), at("10:09:10")]);
        assert_eq!(departures(&updates["T2"]), [at("10:05:30"), at("10:07:30"), at("10:09:10")]);
        assert_eq!(arrivals(&updates["T3"]), [at("10:10:10"), at("10:12:10"), at("10:14:10")]);

        let trip = updates["T1"].trip.as_ref().unwrap();
        assert_eq!(trip.route_id.as_deref(), Some("7-1001"));
        assert_eq!((trip.start_date.as_deref(), trip.direction_id), (Some("20261221"), Some(0)));
    }

    #[test]
    fn keeps_a_train_on_its_trip_when_the_delay_exceeds_the_headway() {
        let mut tracker = Tracker::default();
        read(&mut tracker, "10:01:30", &AT_B);
        for (extracted_at, arrival, departure) in [
            ("10:03:00", "10:03:10", "10:03:30"),
            ("10:04:30", "10:04:40", "10:05:00"),
            ("10:06:00", "10:06:10", "10:06:30"),
        ] {
            let rows = [("B", Some(1), [arrival, departure, "10:12:10", "10:12:30"])];
            let updates = read(&mut tracker, extracted_at, &rows);
            assert_eq!(number(&updates["T1"]), Some("01"), "{extracted_at}");
            assert_eq!(arrivals(&updates["T1"])[1], at(arrival));
        }
    }

    #[test]
    fn ignores_a_number_left_behind_by_the_previous_train() {
        let mut tracker = Tracker::default();
        read(&mut tracker, "10:01:30", &AT_B);
        let rows = [("B", Some(1), ["10:07:10", "10:07:30", "10:12:10", "10:12:30"])];
        let updates = read(&mut tracker, "10:02:45", &rows);
        assert_eq!(number(&updates["T1"]), Some("01"));
        assert!(departures(&updates["T1"])[1] <= at("10:02:45"));
        assert_eq!(number(&updates["T2"]), None);
    }

    #[test]
    fn corrects_a_departure_later_than_the_next_arrival() {
        let rows = [
            ("A", None, ["10:05:10", "10:07:15", "10:10:10", "10:12:15"]),
            ("B", None, ["10:07:10", "10:07:30", "10:12:10", "10:12:30"]),
        ];
        let updates = read(&mut Tracker::default(), "10:04:00", &rows);
        assert_eq!(departures(&updates["T2"])[0], at("10:05:30"));
    }

    #[test]
    fn drops_the_trips_that_are_no_longer_announced() {
        let mut tracker = Tracker::default();
        read(&mut tracker, "10:01:30", &AT_B);
        let updates = read(&mut tracker, "10:05:00", &[("A", None, ["10:10:10", "10:10:30", "10:15:10", "10:15:30"])]);
        let mut ids: Vec<_> = updates.keys().map(String::as_str).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["T3", "T4"]);
    }
}

//! Les perturbations, appliquées aux trip updates d'une source.
//!
//! De quoi brancher un générateur qui relaie ceux de l'exploitant. TCAR, qui les remanie bien davantage, s'y prend
//! lui-même.
use gtfsrt_common::gtfs_rt::{StopTimeUpdate, TripDescriptor, TripUpdate};
use rustc_hash::FxHashSet;

use super::service_days::{ServiceDay, resolve_service_run, trip_run};
use super::skipped_stops::{
    CancelIndex, SkipIndex, apply_skipped_stops, declare_cancelled, has_skipped_stops, is_cancelled,
};
use super::static_gtfs::StaticGtfs;
use super::trip_schedules::Schedule;

/// Applique à une course ses arrêts supprimés, ou son annulation. Celle que rien ne touche, ou que le GTFS ne connaît
/// pas, reste telle que la source la donne.
///
/// `covered` retient les courses vues, chacune avec sa journée : `scheduled_trip_updates` n'a plus à en parler. `days`
/// porte les journées de service auxquelles elles peuvent appartenir, d'hier à demain.
pub fn disrupt_trip(
    update: &mut TripUpdate,
    gtfs: &StaticGtfs,
    skip_index: &SkipIndex,
    cancel_index: &CancelIndex,
    days: &[ServiceDay],
    covered: &mut FxHashSet<String>,
    now: i64,
) {
    let Some(trip_id) = update.trip.as_ref().and_then(|trip| trip.trip_id.clone()) else { return };
    let (Some(meta), Some(schedule)) = (gtfs.trips.get(trip_id.as_str()), gtfs.trip_stop_sequences.get(&trip_id))
    else {
        return;
    };

    let reference = update.stop_time_update.iter().find_map(announced_time).unwrap_or(now);
    let run = resolve_service_run(gtfs, days, &trip_id, reference);
    if let Some(run) = &run {
        covered.insert(trip_run(&trip_id, &run.date));
        covered.insert(trip_run(&run.trip_id, &run.date));
    }
    let day = run.as_ref().and_then(|run| days.iter().find(|day| day.date == run.date));
    let midnight = day.map(|day| day.midnight);

    if midnight.is_some_and(|midnight| is_cancelled(cancel_index, gtfs, &trip_id, midnight)) {
        declare_cancelled(update);
        date_trip(update, day);
        return;
    }
    if !skip_index.contains_key(&meta.route_id) {
        return;
    }

    let mut skipping = update.clone();
    if let Some(trip) = &mut skipping.trip {
        trip.direction_id = Some(meta.direction_id as u32);
    }
    rank_stops(&mut skipping.stop_time_update, schedule);
    let departure = gtfs.trip_departures.get(trip_id.as_str());
    let departs_at = midnight.zip(departure).map_or(now, |(midnight, departure)| midnight + departure);
    apply_skipped_stops(&mut skipping, &meta.route_id, skip_index, gtfs, midnight, departs_at);
    if has_skipped_stops(&skipping) {
        date_trip(&mut skipping, day);
        *update = skipping;
    }
}

/// Le premier horaire qu'annonce un arrêt.
fn announced_time(stop: &StopTimeUpdate) -> Option<i64> {
    stop.departure.or(stop.arrival)?.time.filter(|time| *time > 0)
}

/// Ce qui est touché dit sa journée : le consommateur n'a pas à la deviner.
fn date_trip(update: &mut TripUpdate, day: Option<&ServiceDay>) {
    if let Some(TripDescriptor { start_date: start_date @ None, .. }) = &mut update.trip {
        *start_date = day.map(|day| day.date.to_string());
    }
}

/// Le rang des arrêts, d'après l'horaire théorique : certaines sources ne le donnent pas, et la place des arrêts
/// réinsérés en dépend. Un arrêt desservi deux fois se reconnaît à l'ordre.
fn rank_stops(stops: &mut [StopTimeUpdate], schedule: Schedule) {
    let mut next = 0;
    for stop in stops {
        let Some(stop_id) = stop.stop_id.as_deref() else { continue };
        let found = schedule.iter().enumerate().skip(next).find(|(_, scheduled)| &**scheduled.stop_id == stop_id);
        if let Some((index, scheduled)) = found {
            next = index + 1;
            stop.stop_sequence.get_or_insert(scheduled.stop_sequence as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Arc;

    use gtfsrt_common::gtfs_rt::{StopScheduleRelationship, StopTimeEvent, TripScheduleRelationship};
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;
    use crate::gtfs_rt::gtfs_files::GtfsArchive;
    use crate::gtfs_rt::service_days::service_days;
    use crate::gtfs_rt::skipped_stops::{CancelEntry, SkipBucket};
    use crate::gtfs_rt::static_gtfs::read_gtfs;
    use crate::network::Networks;
    use crate::utils::time::now_seconds;

    /// Une course T1 de la ligne C1, tous les jours : A, B, C, puis A de nouveau.
    fn gtfs() -> StaticGtfs {
        let mut archive = ZipWriter::new(tempfile::tempfile().unwrap());
        for (name, content) in [
            ("stops.txt", "stop_id,stop_name\nA,Gare\nB,Mairie\nC,Port\n"),
            ("routes.txt", "route_id,route_short_name\nC1,C1\n"),
            ("trips.txt", "route_id,service_id,trip_id,trip_headsign,direction_id,shape_id\nC1,S,T1,Gare,1,\n"),
            (
                "calendar.txt",
                "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\n\
                 S,1,1,1,1,1,1,1,20200101,20991231\n",
            ),
            (
                "stop_times.txt",
                "trip_id,arrival_time,departure_time,stop_id,stop_sequence\nT1,12:00:00,12:00:00,A,1\n\
                 T1,12:10:00,12:10:00,B,2\nT1,12:20:00,12:20:00,C,3\nT1,12:30:00,12:30:00,A,4\n",
            ),
        ] {
            archive.start_file(name, SimpleFileOptions::default()).unwrap();
            archive.write_all(content.as_bytes()).unwrap();
        }
        read_gtfs(GtfsArchive::new(archive.finish().unwrap()).unwrap(), Networks::Single("LIA")).unwrap()
    }

    #[test]
    fn a_source_without_ranks_gets_its_removed_stops_in_place() {
        let gtfs = gtfs();
        let days = service_days(&gtfs, &[-1, 0, 1]);
        let noon = days[1].midnight + 12 * 3_600;
        let stop = |stop_id: &str, time| StopTimeUpdate {
            stop_id: Some(stop_id.into()),
            departure: Some(StopTimeEvent::at(time)),
            ..Default::default()
        };
        let source = TripUpdate {
            trip: Some(TripDescriptor { trip_id: Some("T1".into()), ..Default::default() }),
            // La source tait le deuxième arrêt
            stop_time_update: vec![stop("A", noon), stop("C", noon + 1_200), stop("A", noon + 1_800)],
            ..Default::default()
        };
        let disrupted = |skip_index: &SkipIndex, cancel_index: &CancelIndex| {
            let (mut update, mut covered) = (source.clone(), FxHashSet::default());
            disrupt_trip(&mut update, &gtfs, skip_index, cancel_index, &days, &mut covered, now_seconds());
            assert!(covered.contains(&trip_run("T1", &days[1].date)));
            update
        };

        // Rien ne la touche : elle ressort telle quelle
        assert_eq!(disrupted(&SkipIndex::default(), &CancelIndex::default()), source);

        let bucket = SkipBucket {
            direction_id: 1,
            pattern_ids: None,
            periods: Arc::from([]),
            stop_ids: Arc::new(["B".into()].into_iter().collect()),
        };
        let update = disrupted(&[("C1".into(), vec![bucket])].into_iter().collect(), &CancelIndex::default());
        let stops: Vec<_> = update.stop_time_update.iter().map(|stop| (stop.stop_sequence, stop.stop_id())).collect();
        assert_eq!(stops, [(Some(1), "A"), (Some(2), "B"), (Some(3), "C"), (Some(4), "A")]);
        let skipped = StopScheduleRelationship::Skipped as i32;
        assert_eq!(update.stop_time_update[1].schedule_relationship, Some(skipped));
        assert_eq!(update.trip.unwrap().start_date.as_deref(), Some(&*days[1].date));

        let entry = CancelEntry { pattern_ids: None, periods: Arc::from([]) };
        let course = gtfs.trip_course_keys["T1"].to_string();
        let cancel_index = CancelIndex { courses: [(course, vec![entry])].into_iter().collect(), ..Default::default() };
        let update = disrupted(&SkipIndex::default(), &cancel_index);
        let cancelled = TripScheduleRelationship::Canceled as i32;
        assert_eq!(update.trip.unwrap().schedule_relationship, Some(cancelled));
        assert!(update.stop_time_update.is_empty());
    }
}

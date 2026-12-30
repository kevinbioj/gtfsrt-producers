//! Les lignes republiées telles que l'ancien GTFS-RT les dit (cf. `LEGACY_RELAYED_LINES`).

use std::cmp::Reverse;

use gtfsrt_common::gtfs_rt::{StopTimeEvent, StopTimeUpdate};
use gtfsrt_disruptions::gtfs_rt::service_days::{ServiceDay, ServiceRun, resolve_service_run};
use gtfsrt_disruptions::gtfs_rt::static_gtfs::StaticGtfs;
use gtfsrt_disruptions::gtfs_rt::trip_schedules::{Schedule, TripStop};
use gtfsrt_disruptions::utils::collections::Id;
use gtfsrt_disruptions::utils::time::{gtfs_date, local_date, parse_date_time};
use rustc_hash::FxHashMap;

use crate::config::LEGACY_RELAYED_LINES;
use crate::producer::run_times::{arrival_time, departure_time};

/// La ligne, préfixée comme dans le GTFS publié, est-elle relayée à cet instant ?
pub fn is_legacy_relayed(route_id: &str, now: i64) -> bool {
    let line = LEGACY_RELAYED_LINES.iter().find(|line| line.route_id == route_id);
    line.and_then(|line| parse_date_time(line.until)).is_some_and(|until| now < until)
}

/// La course sous laquelle publier celle qu'annonce une ligne relayée.
#[derive(Debug, PartialEq)]
pub struct RelayedRun {
    pub run: ServiceRun,
    /// Le GTFS la fait circuler ce jour-là. Sinon, elle se publie en `NEW`.
    pub scheduled: bool,
}

/// La course annoncée et sa journée. Seul son exemplaire du jour, aux mêmes arrêts et aux mêmes heures, peut
/// la remplacer (cf. `resolve_service_run`), jamais une course voisine. Faute d'exemplaire qui circule, elle
/// garde son identifiant, sur la journée où son horaire encadre `reference` au plus près — celle de
/// `reference` quand le GTFS ne la décrit pas.
///
/// `None` lorsqu'aucune journée n'est donnée.
pub fn relayed_run(gtfs: &StaticGtfs, days: &[ServiceDay], trip_id: &str, reference: i64) -> Option<RelayedRun> {
    if let Some(run) = resolve_service_run(gtfs, days, trip_id, reference) {
        return Some(RelayedRun { run, scheduled: true });
    }

    let slot = gtfs.trip_departures.get(trip_id).zip(gtfs.trip_arrivals.get(trip_id));
    let day = match slot {
        Some((departure, arrival)) => days.iter().min_by_key(|day| {
            let (departs_at, arrives_at) = (day.midnight + departure, day.midnight + arrival);
            0.max(departs_at - reference).max(reference - arrives_at)
        }),
        None => {
            let date = gtfs_date(local_date(reference));
            days.iter().find(|day| *day.date == *date)
        }
    }?;
    let service_id = gtfs.trips.get(trip_id).map(|meta| &meta.service_id);
    Some(RelayedRun {
        run: ServiceRun { trip_id: trip_id.into(), date: day.date.clone() },
        scheduled: service_id.is_some_and(|service_id| day.services.contains(service_id)),
    })
}

/// La course du GTFS qui sert de modèle à une course relayée qu'il ne décrit pas : celle de la ligne et du
/// sens qui dessert le plus d'arrêts, et qui part au plus près de `around`, en secondes depuis minuit. La F1
/// n'a qu'un parcours par sens : toutes conviennent, seuls les temps de parcours changent avec l'heure.
pub fn template_trip<'a>(
    gtfs: &'a StaticGtfs,
    route_id: &str,
    direction_id: i64,
    around: Option<i64>,
) -> Option<&'a Id> {
    let line = gtfs.trips.iter().filter(|(_, meta)| *meta.route_id == *route_id && meta.direction_id == direction_id);
    let candidates = line.filter_map(|(trip_id, _)| {
        let stops = gtfs.trip_stop_sequences.get(trip_id)?.len();
        let departure = *gtfs.trip_departures.get(trip_id)?;
        Some(((Reverse(stops), around.map_or(0, |around| (departure - around).abs())), trip_id))
    });
    candidates.min_by_key(|(rank, _)| *rank).map(|(_, trip_id)| trip_id)
}

/// Les arrêts d'une course relayée, complétés d'après `template`. Ceux qu'annonce la source ressortent tels
/// quels ; elle tait ceux qu'elle a passés, et parfois les derniers. Ceux d'avant le premier annoncé
/// reprennent le dernier horaire qu'elle en a donné (`recall`). Les autres prennent celui du modèle, décalé
/// de l'écart constaté à l'arrêt annoncé qui précède, ou au premier s'il n'y en a pas.
///
/// Un arrêt rendu n'est jamais postérieur au suivant. Sans aucun horaire annoncé, rien n'est rendu.
pub fn complete_stops(
    announced: Vec<StopTimeUpdate>,
    template: Schedule,
    recall: impl Fn(&TripStop) -> Option<(i64, i64)>,
) -> Vec<StopTimeUpdate> {
    let mut by_sequence: FxHashMap<i64, StopTimeUpdate> =
        announced.iter().map(|stop| (stop.stop_sequence.unwrap_or(0).into(), stop.clone())).collect();
    let gap_at = |stop: &TripStop| Some(departure_time(by_sequence.get(&stop.stop_sequence)?)? - stop.arrival?);
    let gaps: Vec<Option<i64>> = template.iter().map(|stop| gap_at(&stop)).collect();
    let Some(first) = gaps.iter().position(Option::is_some) else { return announced };

    let mut gap = gaps[first];
    let mut stops: Vec<(StopTimeUpdate, bool)> = Vec::with_capacity(template.len());
    for (rank, stop) in template.iter().enumerate() {
        gap = gaps[rank].or(gap);
        if let Some(known) = by_sequence.remove(&stop.stop_sequence) {
            stops.push((known, false));
            continue;
        }
        let recalled = if rank < first { recall(&stop) } else { None };
        let shifted = || stop.arrival.zip(gap).map(|(arrival, gap)| (arrival + gap, arrival + gap));
        let Some((arrival, departure)) = recalled.or_else(shifted) else { continue };
        let event = |time| Some(StopTimeEvent { time: Some(time), ..Default::default() });
        let rendered = StopTimeUpdate {
            stop_sequence: Some(stop.stop_sequence as u32),
            stop_id: Some(stop.stop_id.to_string()),
            arrival: event(arrival),
            departure: event(departure),
            ..Default::default()
        };
        stops.push((rendered, true));
    }

    let mut next = i64::MAX;
    for (stop, rendered) in stops.iter_mut().rev() {
        if *rendered {
            for event in [&mut stop.departure, &mut stop.arrival].into_iter().flatten() {
                event.time = event.time.map(|time| time.min(next));
                next = event.time.unwrap_or(next);
            }
        }
        next = arrival_time(stop).unwrap_or(next);
    }
    stops.into_iter().map(|(stop, _)| stop).collect()
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Arc;

    use gtfsrt_common::gtfs_rt::{TripDescriptor, TripUpdate};
    use gtfsrt_disruptions::gtfs_rt::gtfs_files::GtfsArchive;
    use gtfsrt_disruptions::gtfs_rt::service_days::service_day;
    use gtfsrt_disruptions::gtfs_rt::static_gtfs::read_gtfs;
    use gtfsrt_disruptions::network::Networks;
    use jiff::civil::date;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;
    use crate::gtfs_rt::legacy_gtfs::{LegacyMatcher, read_legacy_gtfs};

    fn archive(files: &[(&str, &str)]) -> GtfsArchive {
        let mut archive = ZipWriter::new(tempfile::tempfile().unwrap());
        for (name, content) in files {
            archive.start_file(*name, SimpleFileOptions::default()).unwrap();
            archive.write_all(content.as_bytes()).unwrap();
        }
        GtfsArchive::new(archive.finish().unwrap()).unwrap()
    }

    /// La 1 circule le 30, la 2 le 31 seulement.
    fn gtfs() -> StaticGtfs {
        let files = [
            (
                "stops.txt",
                "stop_id,stop_name,stop_lat,stop_lon\nTCAR:RONCE1,Ronce,49.49,1.14\nTCAR:DIOCH4,Diochon,49.41,1.07\n",
            ),
            ("routes.txt", "route_id,route_short_name\nTCAR:01,F1\n"),
            (
                "trips.txt",
                "route_id,service_id,trip_id,trip_headsign,direction_id,shape_id\n\
                 TCAR:01,JAUNE,TCAR:1,Diochon,0,\nTCAR:01,VERT,TCAR:2,Diochon,0,\n",
            ),
            ("calendar_dates.txt", "service_id,date,exception_type\nJAUNE,20261230,1\nVERT,20261231,1\n"),
            (
                "stop_times.txt",
                "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
                 TCAR:1,10:22:00,10:22:00,TCAR:RONCE1,1\nTCAR:1,11:01:00,11:01:00,TCAR:DIOCH4,2\n\
                 TCAR:2,10:38:00,10:38:00,TCAR:RONCE1,1\nTCAR:2,11:13:00,11:13:00,TCAR:DIOCH4,2\n",
            ),
        ];
        read_gtfs(archive(&files), Networks::Prefixed).unwrap()
    }

    fn relayed(gtfs: &StaticGtfs, trip_id: &str) -> (String, String, bool) {
        let days = [29, 30, 31].map(|day| service_day(gtfs, date(2026, 12, day)));
        let reference = days[1].midnight + 10 * 3_600 + 45 * 60;
        let RelayedRun { run, scheduled } = relayed_run(gtfs, &days, trip_id, reference).unwrap();
        (run.trip_id.to_string(), run.date.to_string(), scheduled)
    }

    #[test]
    fn trips_that_do_not_run_that_day_are_new() {
        let gtfs = gtfs();
        let expected = |trip_id: &str, scheduled| (trip_id.to_owned(), "20261230".to_owned(), scheduled);
        assert_eq!(relayed(&gtfs, "TCAR:1"), expected("TCAR:1", true));
        assert_eq!(relayed(&gtfs, "TCAR:2"), expected("TCAR:2", false));
        assert_eq!(relayed(&gtfs, "TCAR:9"), expected("TCAR:9", false));
    }

    #[test]
    fn missing_stops_come_from_the_pattern_of_the_line() {
        let files = [
            ("stops.txt", "stop_id,stop_name\nTCAR:A,A\nTCAR:B,B\nTCAR:C,C\nTCAR:D,D\nTCAR:E,E\n"),
            ("routes.txt", "route_id,route_short_name\nTCAR:01,F1\n"),
            (
                "trips.txt",
                "route_id,service_id,trip_id,trip_headsign,direction_id,shape_id\n\
                 TCAR:01,S,TCAR:1,E,0,\nTCAR:01,S,TCAR:2,E,0,\nTCAR:01,S,TCAR:3,E,1,\n",
            ),
            ("calendar_dates.txt", "service_id,date,exception_type\nS,20261230,1\n"),
            (
                "stop_times.txt",
                "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
                 TCAR:1,00:10:00,00:10:00,TCAR:A,1\nTCAR:1,00:11:00,00:11:00,TCAR:B,2\n\
                 TCAR:1,00:12:00,00:12:00,TCAR:C,3\nTCAR:1,00:13:00,00:13:00,TCAR:D,4\n\
                 TCAR:1,00:14:00,00:14:00,TCAR:E,5\n\
                 TCAR:2,02:00:00,02:00:00,TCAR:A,1\nTCAR:2,02:05:00,02:05:00,TCAR:E,5\n\
                 TCAR:3,00:10:00,00:10:00,TCAR:E,1\nTCAR:3,00:14:00,00:14:00,TCAR:A,2\n",
            ),
        ];
        let gtfs = read_gtfs(archive(&files), Networks::Prefixed).unwrap();
        let template = template_trip(&gtfs, "TCAR:01", 0, Some(7_200)).unwrap();
        assert_eq!(&**template, "TCAR:1");

        // Annoncés : C avec 60 s de retard, D avec 90 s. A a déjà été annoncé, plus tard que B ne se déduit.
        let event = |time| Some(StopTimeEvent { time: Some(time), ..Default::default() });
        let announced = |sequence, time| StopTimeUpdate {
            stop_sequence: Some(sequence),
            arrival: event(time),
            departure: event(time),
            ..Default::default()
        };
        let schedule = gtfs.trip_stop_sequences.get(template).unwrap();
        let recall = |stop: &TripStop| (stop.stop_sequence == 1).then_some((725, 725));
        let stops = complete_stops(vec![announced(3, 780), announced(4, 870)], schedule, recall);
        let times: Vec<_> =
            stops.iter().map(|stop| (stop.stop_sequence.unwrap(), departure_time(stop).unwrap())).collect();
        assert_eq!(times, [(1, 720), (2, 720), (3, 780), (4, 870), (5, 930)]);
        assert_eq!(complete_stops(Vec::new(), schedule, recall), Vec::new());
    }

    #[test]
    fn the_relay_ends_with_december_31st() {
        let until = parse_date_time("2027-01-01T00:00").unwrap();
        assert!(is_legacy_relayed("TCAR:01", until - 1));
        assert!(!is_legacy_relayed("TCAR:01", until));
        assert!(!is_legacy_relayed("TCAR:02", until - 1));
        assert!(LEGACY_RELAYED_LINES.iter().all(|line| parse_date_time(line.until).is_some()));
    }

    #[test]
    fn trips_unknown_to_the_published_gtfs_find_their_stops_by_place() {
        // Pour l'ancien GTFS, la 2 est une autre course que la nôtre ; la 9 n'est dans aucun des deux.
        let legacy = [
            (
                "stops.txt",
                "stop_id,stop_code,stop_lat,stop_lon\n201887,13128,49.4901,1.1401\n200625,13114,49.4101,1.0701\n",
            ),
            ("trips.txt", "route_id,service_id,trip_id,direction_id\n01,A,1,0\n01,A,2,0\n"),
            (
                "stop_times.txt",
                "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
                 1,10:22:00,10:22:00,201887,1\n1,11:01:00,11:01:00,200625,2\n\
                 2,12:00:00,12:00:00,201887,1\n2,12:40:00,12:40:00,200625,2\n",
            ),
        ];
        let matcher = LegacyMatcher::new(Arc::new(read_legacy_gtfs(archive(&legacy)).unwrap()), Arc::new(gtfs()));
        let convert = |trip_id: &str| {
            let stop = |sequence, code: &str| StopTimeUpdate {
                stop_sequence: Some(sequence),
                stop_id: Some(code.into()),
                ..Default::default()
            };
            let trip_update = TripUpdate {
                trip: Some(TripDescriptor { trip_id: Some(trip_id.into()), ..Default::default() }),
                stop_time_update: vec![stop(1, "13128"), stop(2, "13114")],
                ..Default::default()
            };
            let converted = matcher.relayed_trip_update("TCAR:01", &trip_update).unwrap();
            let stops: Vec<_> = converted.stop_time_update.into_iter().filter_map(|stop| stop.stop_id).collect();
            (converted.trip.unwrap().trip_id.unwrap(), stops)
        };

        let stops = vec!["TCAR:RONCE1".to_owned(), "TCAR:DIOCH4".to_owned()];
        assert_eq!(convert("1"), ("TCAR:1".to_owned(), stops.clone()));
        assert_eq!(convert("2"), ("TCAR:NEW-2".to_owned(), stops.clone()));
        assert_eq!(convert("9"), ("TCAR:9".to_owned(), stops));
        let stop = matcher.relayed_stop(("TCAR:01", 0), Some("9"), Some(2), Some("13114"));
        assert_eq!(stop, Some((Some(2), "TCAR:DIOCH4".into())));
    }
}

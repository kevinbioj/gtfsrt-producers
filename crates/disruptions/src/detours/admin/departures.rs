//! Les départs qu'une info trafic ou une modification peut annuler, et les tracés d'une ligne.
use jiff::civil::Date;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use serde_json::{Value, json};

use super::{Line, headsigns_of, line_of, stop_name};
use crate::ai::analyze_alert::AlertPeriod;
use crate::detours::model::TripSelection;
use crate::gtfs_rt::alert_periods::is_active;
use crate::gtfs_rt::service_days::service_day;
use crate::gtfs_rt::skipped_stops::in_window;
use crate::gtfs_rt::static_gtfs::{RoutePattern, StaticGtfs, TripMeta, course_key};
use crate::utils::collate::by_name;
use crate::utils::collections::{Id, Map, Set};
use crate::utils::time::{add_days, local_date, parse_date, today};

/// Combien de journées de service la liste des départs à annuler parcourt, à partir du premier jour de
/// la période qui n'est pas passé. Une semaine voit passer tous les types de journée — semaine, samedi,
/// dimanche — sans noyer la liste sous des départs qui se répètent.
const DEPARTURE_WINDOW_DAYS: i64 = 7;

/// Une course au départ d'une ligne et d'un sens, une journée donnée.
struct Origin<'a> {
    trip_id: &'a Id,
    meta: &'a TripMeta,
    stop_id: &'a Id,
    departure: i64,
    pattern_id: &'a Id,
}

/// Les courses d'une ligne et d'un sens que portent ces services.
fn origins<'a>(
    gtfs: &'a StaticGtfs,
    services: &'a Set<Id>,
    route_id: &'a str,
    direction_id: i64,
) -> impl Iterator<Item = Origin<'a>> {
    let trips = services.iter().filter_map(|service_id| gtfs.service_trips.get(service_id)).flatten();
    trips.filter_map(move |trip_id| {
        let meta = gtfs.trips.get(trip_id)?;
        if &*meta.route_id != route_id || meta.direction_id != direction_id {
            return None;
        }
        let stop_id = gtfs.trip_stop_sequences.get(trip_id)?.first()?.stop_id;
        let departure = *gtfs.trip_departures.get(trip_id)?;
        Some(Origin { trip_id, meta, stop_id, departure, pattern_id: gtfs.trip_patterns.get(trip_id)? })
    })
}

/// Combien de départs d'une ligne et d'un sens tombent dans une tranche horaire, parmi les courses qui
/// circulent au moins une journée des périodes : les [`DEPARTURE_WINDOW_DAYS`] qui suivent leur premier
/// jour non passé — aujourd'hui, si rien ne les borne. Avec `pattern_ids`, seules les courses de ces
/// tracés. Des périodes closes avant aujourd'hui n'en comptent aucun.
fn count_departures(
    gtfs: &StaticGtfs,
    (route_id, direction_id): (&str, i64),
    periods: &[AlertPeriod],
    pattern_ids: Option<&[Id]>,
    (from, to): (Option<i64>, Option<i64>),
) -> usize {
    let today = today();
    let date_of = |bound: &str| bound.get(..10).and_then(parse_date);
    let starts = periods.iter().map(|period| period.start.as_deref().and_then(date_of).unwrap_or(today));
    let first = starts.min().unwrap_or(today).max(today);
    let mut last = add_days(first, DEPARTURE_WINDOW_DAYS - 1);
    let ends: Option<Vec<Date>> = periods.iter().map(|period| period.end.as_deref().and_then(date_of)).collect();
    if let Some(end) = ends.and_then(|ends| ends.into_iter().max()) {
        last = last.min(end);
    }

    let mut departures: FxHashSet<(Id, i64)> = FxHashSet::default();
    let mut date = first;
    while date <= last {
        let day = service_day(gtfs, date);
        for Origin { stop_id, departure, pattern_id, .. } in origins(gtfs, &day.services, route_id, direction_id) {
            if pattern_ids.is_none_or(|ids| ids.contains(pattern_id)) && in_window(from, to, departure % 86_400) {
                departures.insert((stop_id.clone(), departure));
            }
        }
        date = add_days(date, 1);
    }
    departures.len()
}

/// Un ensemble de courses annulées, tel que l'interface l'affiche.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TripSetView<'a> {
    route_id: &'a str,
    direction_id: i64,
    pub enabled: bool,
    selection: &'a TripSelection,
    line: Line<'a>,
    headsign: String,
    count: usize,
    pub departures: Vec<TripSetDeparture<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TripSetDeparture<'a> {
    stop_id: &'a str,
    departure: i64,
    name: &'a str,
    /// Une course que le GTFS ne connaît plus — il a changé depuis — ne s'annule plus : on le dit.
    pub known: bool,
}

/// Un ensemble de courses annulées, tel que l'interface l'affiche : combien de courses il annule sur les
/// jours des périodes, et sur les tracés `pattern_ids` s'il en nomme (`None` : tous).
pub fn describe_trip_set<'a>(
    gtfs: &'a StaticGtfs,
    (route_id, direction_id): (&'a str, i64),
    (enabled, selection): (bool, &'a TripSelection),
    periods: &[AlertPeriod],
    pattern_ids: Option<&[Id]>,
) -> TripSetView<'a> {
    let (count, departures) = match selection {
        TripSelection::Range { from, to } => {
            (count_departures(gtfs, (route_id, direction_id), periods, pattern_ids, (*from, *to)), Vec::new())
        }
        TripSelection::Departures { departures } => {
            let described = departures.iter().map(|entry| {
                let key = course_key(route_id, direction_id, &entry.stop_id, entry.departure);
                TripSetDeparture {
                    stop_id: &entry.stop_id,
                    departure: entry.departure,
                    name: stop_name(gtfs, &entry.stop_id),
                    known: gtfs.course_versions.contains_key(key.as_str()),
                }
            });
            let departures: Vec<TripSetDeparture> = described.collect();
            (departures.iter().filter(|entry| entry.known).count(), departures)
        }
    };
    TripSetView {
        route_id,
        direction_id,
        enabled,
        selection,
        line: line_of(gtfs, route_id),
        headsign: headsigns_of(gtfs, route_id, direction_id).join(" / "),
        count,
        departures,
    }
}

/// Les départs d'une ligne et d'un sens, journée de service par journée : aujourd'hui, les seules
/// courses qui ne sont pas encore arrivées — parties ou à venir —, puis les
/// `DEPARTURE_WINDOW_DAYS` journées suivantes en entier.
///
/// Seuls les départs qui tombent dans les périodes ce jour-là : ce sont les seuls qui s'annulent (cf.
/// `is_cancelled`). Une journée qui n'en porte aucun n'est pas rendue.
pub fn departure_days(
    gtfs: &StaticGtfs,
    route_id: &str,
    direction_id: i64,
    periods: &[AlertPeriod],
    now: i64,
) -> Vec<Value> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct View<'a> {
        stop_id: &'a str,
        departure: i64,
        name: &'a str,
        headsign: &'a str,
        pattern_ids: Set<&'a str>,
        underway: bool,
    }

    let today = local_date(now);
    let mut days = Vec::new();
    for offset in 0..=DEPARTURE_WINDOW_DAYS {
        let date = add_days(today, offset);
        let day = service_day(gtfs, date);
        let mut departures: Map<(&str, i64), View> = Map::default();
        for origin in origins(gtfs, &day.services, route_id, direction_id) {
            let Origin { trip_id, meta, stop_id, departure, pattern_id } = origin;
            let arrival = gtfs.trip_arrivals.get(trip_id).copied().unwrap_or(departure);
            if day.midnight + arrival <= now || !is_active(periods, day.midnight + departure) {
                continue;
            }
            let view = departures.entry((stop_id, departure)).or_insert_with(|| View {
                stop_id,
                departure,
                name: stop_name(gtfs, stop_id),
                headsign: &meta.headsign,
                pattern_ids: Set::default(),
                underway: day.midnight + departure <= now,
            });
            view.pattern_ids.insert(pattern_id);
        }
        if departures.is_empty() {
            continue;
        }
        let mut departures: Vec<View> = departures.into_values().collect();
        departures.sort_by(|a, b| a.departure.cmp(&b.departure).then_with(|| by_name(a.name, b.name)));
        days.push(json!({ "date": date.to_string(), "departures": departures }));
    }
    days
}

/// Le libellé d'un tracé : « premier arrêt → dernier arrêt ». Deux tracés qui partent et arrivent au
/// même endroit se départagent par le premier arrêt que l'un dessert et pas l'autre.
pub fn pattern_labels(patterns: &[RoutePattern], gtfs: &StaticGtfs) -> Vec<String> {
    let end = |stop: Option<&crate::gtfs_rt::static_gtfs::OrderedStop>| {
        stop.map_or("?".to_owned(), |stop| stop_name(gtfs, &stop.stop_id).to_owned())
    };
    let base: Vec<String> = patterns
        .iter()
        .map(|pattern| format!("{} → {}", end(pattern.stops.first()), end(pattern.stops.last())))
        .collect();

    let label = |(index, pattern): (usize, &RoutePattern)| {
        let is_twin = |(other, _): &(usize, &RoutePattern)| *other != index && base[*other] == base[index];
        let mut twins = patterns.iter().enumerate().filter(is_twin).peekable();
        if twins.peek().is_none() {
            return base[index].clone();
        }
        let elsewhere: FxHashSet<&Id> =
            twins.flat_map(|(_, twin)| twin.stops.iter().map(|stop| &stop.stop_id)).collect();
        match pattern.stops.iter().find(|stop| !elsewhere.contains(&stop.stop_id)) {
            None => format!("{} ({} arrêts)", base[index], pattern.stops.len()),
            Some(own) => format!("{} via {}", base[index], stop_name(gtfs, &own.stop_id)),
        }
    };
    patterns.iter().enumerate().map(label).collect()
}

/// Le temps théorique de chaque arrêt d'un tracé depuis son premier, en secondes : la médiane sur les
/// courses du tracé, que l'heure de pointe ou le soir n'emportent pas. `None` là où l'horaire se tait.
/// C'est de quoi se donner une idée du temps de parcours nominal d'une portion de ligne.
pub fn scheduled_offsets<'a>(
    gtfs: &'a StaticGtfs,
    patterns: &'a [RoutePattern],
) -> FxHashMap<&'a str, Vec<Option<i64>>> {
    let mut samples: FxHashMap<&str, Vec<Vec<i64>>> =
        patterns.iter().map(|pattern| (&*pattern.pattern_id, vec![Vec::new(); pattern.stops.len()])).collect();
    for (trip_id, pattern_id) in &gtfs.trip_patterns {
        let Some(columns) = samples.get_mut(&**pattern_id) else { continue };
        let Some(schedule) = gtfs.trip_stop_sequences.get(trip_id) else { continue };
        let origin = schedule.first().and_then(|stop| stop.arrival);
        let Some(origin) = origin.filter(|_| schedule.len() == columns.len()) else { continue };
        for (column, stop) in columns.iter_mut().zip(schedule.iter()) {
            column.extend(stop.arrival.map(|arrival| arrival - origin));
        }
    }

    let median = |mut values: Vec<i64>| {
        values.sort_unstable();
        values.get(values.len() / 2).copied()
    };
    samples.into_iter().map(|(id, columns)| (id, columns.into_iter().map(median).collect())).collect()
}

/// Combien de courses empruntent chaque tracé un jour ouvré type : le prochain mardi, aujourd'hui compris,
/// qui n'est ni un lundi ni un vendredi.
pub fn trips_per_weekday(gtfs: &StaticGtfs) -> FxHashMap<&str, usize> {
    let today = today();
    let days_to_tuesday = (1 - i64::from(today.weekday().to_monday_zero_offset())).rem_euclid(7);
    let day = service_day(gtfs, add_days(today, days_to_tuesday));

    let mut counts = FxHashMap::default();
    for trip_id in day.services.iter().filter_map(|service_id| gtfs.service_trips.get(service_id)).flatten() {
        if let Some(pattern_id) = gtfs.trip_patterns.get(trip_id) {
            *counts.entry(&**pattern_id).or_default() += 1;
        }
    }
    counts
}

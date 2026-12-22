//! Les courses supprimées faute de matériel, ou à la main.
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::Response;
use gtfsrt_disruptions::detours::admin::{
    Line, Params, Refusal, Reply, block_name, compare_lines, direction_param, done, headsigns_of, line_of, read_flag,
    read_object, stop_name,
};
use gtfsrt_disruptions::gtfs_rt::service_days::{ServiceRun, service_days, split_run, trip_run};
use gtfsrt_disruptions::network::local_id;
use gtfsrt_disruptions::utils::collections::{Id, Map};
use gtfsrt_disruptions::utils::time::now_seconds;
use serde::Serialize;
use serde_json::{Value, json};

use super::csv::{csv_file, gtfs_time, local_clock, local_day};
use crate::app::App;
use crate::gtfs_rt::missed_trips::MissedReason;
use crate::network::{HOME_NETWORK, network_of};
use crate::producer::Producer;

/// Depuis combien de temps un départ peut être parti pour se supprimer encore à la main, en secondes.
const MANUAL_CANCELLATION_PAST: i64 = 2 * 3600;
/// Dans combien de temps un départ peut être prévu pour se supprimer déjà à la main, en secondes.
const MANUAL_CANCELLATION_AHEAD: i64 = 6 * 3600;

const CSV_HEADER: [&str; 15] = [
    "Ligne",
    "Direction",
    "Voiture",
    "ID course",
    "Terminus de départ",
    "Départ",
    "Arrivée",
    "Terminus d'arrivée",
    "Arrêt de référence",
    "Heure de référence",
    "Motif",
    "Constatée à",
    "État",
    "Rétablie à",
    "Terminée",
];

/// Le motif d'une suppression, tel qu'il s'écrit dans les exports.
pub fn reason_label(reason: MissedReason) -> &'static str {
    match reason {
        MissedReason::Orphan => "Sans véhicule rattaché",
        MissedReason::Manual => "Supprimée à la main",
        MissedReason::Anticipated => "Voiture non honorée",
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TripView {
    run: String,
    trip_id: Id,
    vehicle: Option<String>,
    direction_id: i64,
    origin: String,
    destination: String,
    departure: i64,
    arrival: i64,
    reference: Reference,
    finished: bool,
    upcoming: bool,
    reason: MissedReason,
    detected_at: i64,
    restored_at: Option<i64>,
}

#[derive(Serialize)]
struct Reference {
    name: String,
    time: i64,
}

#[derive(Serialize)]
struct LineView<'a> {
    line: Line<'a>,
    directions: Vec<DirectionView<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DirectionView<'a> {
    direction_id: i64,
    headsigns: &'a [String],
    trips: Vec<TripView>,
}

type LineTrips = Map<Id, Map<i64, Vec<TripView>>>;

/// Les courses non honorées de la journée, ligne par ligne puis sens par sens : celles publiées
/// supprimées comme celles que l'exploitant a rétablies. Une course qui a fini par rouler — un
/// véhicule rattaché en retard — n'y figure plus.
///
/// Chacune se montre telle que le GTFS la décrivait à son constat — ligne, sens, voiture, départ et
/// arrivée (cf. `MissedTripSchedule`) : un GTFS rechargé depuis ne la renumérote ni ne la fait
/// disparaître. Il ne fournit plus que les noms d'arrêts, et l'arrêt de référence tant qu'il décrit
/// encore la course à l'identique.
fn trips_by_line(producer: &Producer) -> LineTrips {
    let gtfs = &*producer.disruptions.gtfs;
    let now = now_seconds();
    // Demain compris : une course peut y être supprimée à la main d'avance.
    let days = service_days(gtfs, &[-1, 0, 1]);

    // La veille d'abord — ses courses d'après minuit sont parties avant celles du jour —, puis par départ.
    let mut missed = producer.missed_trips.list();
    missed.sort_by(|a, b| {
        a.trip.date.cmp(&b.trip.date).then(a.trip.schedule.departure.time.cmp(&b.trip.schedule.departure.time))
    });

    let mut by_line = LineTrips::default();
    for missed in missed {
        let trip = missed.trip;
        let schedule = trip.schedule;
        let (departure, arrival) = (schedule.departure, schedule.arrival);
        let midnight = days.iter().find(|day| day.date == trip.date).map_or(0, |day| day.midnight);
        let finished = midnight + arrival.time < now;

        // Le dernier arrêt dont l'heure théorique est passée : la course est partie (cf.
        // `MISSED_TRIP_GRACE`), son premier arrêt l'est donc toujours. L'horaire du GTFS chargé ne vaut
        // que s'il part et arrive comme au constat ; sinon, le départ — ou le terminus, une fois arrivée.
        let stops = gtfs.trip_stop_sequences.get(&trip.trip_id).filter(|stops| {
            stops.first().is_some_and(|stop| *stop.stop_id == departure.stop_id)
                && stops.last().is_some_and(|stop| *stop.stop_id == arrival.stop_id)
                && gtfs.trip_departures.get(&trip.trip_id) == Some(&departure.time)
                && gtfs.trip_arrivals.get(&trip.trip_id) == Some(&arrival.time)
        });
        let is_passed = |time: i64| midnight + time <= now;
        let passed = stops.and_then(|stops| {
            let last = stops.iter().rfind(|stop| stop.arrival.is_some_and(is_passed)).or_else(|| stops.first())?;
            Some((last.stop_id, last.arrival?))
        });
        let fallback = if finished { &arrival } else { &departure };
        let (stop_id, time) = passed.unwrap_or((&fallback.stop_id, fallback.time));

        let view = TripView {
            run: missed.run,
            // « TCAR:01-03 » se lit « 01-03 ».
            vehicle: schedule.block_id.as_deref().map(|block_id| block_name(block_id).to_owned()),
            direction_id: schedule.direction_id,
            origin: stop_name(gtfs, &departure.stop_id).to_owned(),
            destination: stop_name(gtfs, &arrival.stop_id).to_owned(),
            departure: departure.time,
            arrival: arrival.time,
            reference: Reference { name: stop_name(gtfs, stop_id).to_owned(), time },
            finished,
            upcoming: midnight + departure.time > now,
            reason: trip.reason,
            detected_at: trip.detected_at,
            restored_at: missed.restored_at,
            trip_id: trip.trip_id,
        };
        by_line.entry(schedule.route_id).or_default().entry(schedule.direction_id).or_default().push(view);
    }

    by_line.sort_by(|a, _, b, _| compare_lines(gtfs, a, b));
    by_line.values_mut().for_each(|directions| directions.sort_keys());
    by_line
}

pub async fn list(State(app): State<Arc<App>>) -> Json<Value> {
    let producer = app.producer();
    let gtfs = &*producer.disruptions.gtfs;
    let mut by_line = trips_by_line(&producer);
    let lines: Vec<LineView> = by_line
        .iter_mut()
        .map(|(route_id, directions)| LineView {
            line: line_of(gtfs, route_id),
            directions: std::mem::take(directions)
                .into_iter()
                .map(|(direction_id, trips)| DirectionView {
                    direction_id,
                    headsigns: headsigns_of(gtfs, route_id, direction_id),
                    trips,
                })
                .collect(),
        })
        .collect();
    Json(json!({ "lines": lines }))
}

/// Toutes les courses supprimées de la journée en CSV — quels que soient l'onglet, la ligne et la case
/// des courses terminées de la page. Les heures de course sont celles du GTFS (« 25:10 »), celles des
/// constats à l'heure locale.
pub async fn export(State(app): State<Arc<App>>) -> Response {
    let producer = app.producer();
    let gtfs = &*producer.disruptions.gtfs;
    let mut rows = Vec::new();
    for (route_id, directions) in &trips_by_line(&producer) {
        for (direction_id, trips) in directions {
            for trip in trips {
                rows.push([
                    line_of(gtfs, route_id).line.to_owned(),
                    headsigns_of(gtfs, route_id, *direction_id).join(" / "),
                    trip.vehicle.clone().unwrap_or_default(),
                    local_id(&trip.trip_id).to_owned(),
                    trip.origin.clone(),
                    gtfs_time(trip.departure),
                    gtfs_time(trip.arrival),
                    trip.destination.clone(),
                    trip.reference.name.clone(),
                    gtfs_time(trip.reference.time),
                    reason_label(trip.reason).to_owned(),
                    local_clock(trip.detected_at),
                    if trip.restored_at.is_none() { "Supprimée" } else { "Rétablie" }.to_owned(),
                    trip.restored_at.map(local_clock).unwrap_or_default(),
                    if trip.finished { "oui" } else { "non" }.to_owned(),
                ]);
            }
        }
    }
    csv_file(&format!("courses-supprimees-{}.csv", local_day()), &CSV_HEADER, &rows)
}

/// Vrai si un départ se supprime encore, ou déjà, à la main.
fn is_cancellable(departs_at: i64, now: i64) -> bool {
    (now - MANUAL_CANCELLATION_PAST..=now + MANUAL_CANCELLATION_AHEAD).contains(&departs_at)
}

/// Les départs d'une ligne TCAR dans un sens qu'on peut supprimer à la main : partis depuis
/// `MANUAL_CANCELLATION_PAST` au plus, ou prévus d'ici `MANUAL_CANCELLATION_AHEAD`, toutes
/// journées de service confondues — après minuit, celle d'hier roule encore —, par départ théorique.
pub async fn departures(State(app): State<Arc<App>>, params: Params) -> Reply {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct View<'a> {
        run: String,
        trip_id: &'a str,
        departure: i64,
        departs_at: i64,
        origin: &'a str,
        destination: &'a str,
        vehicle: Option<&'a str>,
        cancelled: bool,
    }

    let producer = app.producer();
    let gtfs = &*producer.disruptions.gtfs;
    let now = now_seconds();
    let route_id = params.get("routeId").map_or("", String::as_str);
    let is_home_line = network_of(route_id) == HOME_NETWORK && gtfs.route_names.contains_key(route_id);
    let direction_id = direction_param(&params).filter(|_| is_home_line);
    let direction_id = direction_id.ok_or_else(|| Refusal::invalid("Ligne TCAR et sens attendus."))?;

    let mut departures = Vec::new();
    for day in service_days(gtfs, &[-1, 0, 1]) {
        for trip_id in day.services.iter().filter_map(|service_id| gtfs.service_trips.get(service_id)).flatten() {
            let (Some(meta), Some(departure)) = (gtfs.trips.get(trip_id), gtfs.trip_departures.get(trip_id)) else {
                continue;
            };
            let departs_at = day.midnight + departure;
            if &*meta.route_id != route_id || meta.direction_id != direction_id || !is_cancellable(departs_at, now) {
                continue;
            }
            let stops = gtfs.trip_stop_sequences.get(trip_id);
            departures.push(View {
                run: trip_run(trip_id, &day.date),
                trip_id,
                departure: *departure,
                departs_at,
                origin: stops.and_then(|stops| stops.first()).map_or("?", |stop| stop_name(gtfs, stop.stop_id)),
                destination: stops.and_then(|stops| stops.last()).map_or("?", |stop| stop_name(gtfs, stop.stop_id)),
                vehicle: (!meta.block_id.is_empty()).then(|| block_name(&meta.block_id)),
                cancelled: producer.missed_trips.is_cancelled(trip_id, &day.date, now),
            });
        }
    }
    departures.sort_by_key(|departure| departure.departs_at);
    Ok(Json(json!({ "now": now, "departures": departures })))
}

/// Supprime une course TCAR à la main, pour sa journée : elle est publiée supprimée quoi qu'il arrive,
/// jusqu'à ce qu'on la rétablisse (cf. `cancel_manually`). Seuls les départs que propose la liste
/// ci-dessus s'acceptent. Le feed suit sans attendre la ronde.
pub async fn cancel(State(app): State<Arc<App>>, body: Bytes) -> Reply {
    let payload = read_object(&body)?;
    let run = payload.get("run").and_then(Value::as_str);
    let run = run.ok_or_else(|| Refusal::invalid("Course « run » attendue."))?;

    let mut producer = app.producer();
    let gtfs = producer.disruptions.gtfs.clone();
    let now = now_seconds();
    let (trip_id, date) = split_run(run);
    let day = service_days(&gtfs, &[-1, 0, 1]).into_iter().find(|day| &*day.date == date);
    let departure = gtfs.trip_departures.get(trip_id).filter(|_| network_of(trip_id) == HOME_NETWORK);
    let (Some(day), Some(departure)) = (day, departure) else {
        return Err(Refusal::missing("Course TCAR inconnue pour cette journée."));
    };
    if !is_cancellable(day.midnight + departure, now) {
        return Err(Refusal::conflict("Ce départ est hors de la fenêtre des suppressions manuelles."));
    }

    let run = ServiceRun { trip_id: trip_id.into(), date: day.date };
    if !producer.missed_trips.cancel_manually(&gtfs, &run, now) {
        return Err(Refusal::conflict("Cette course est déjà supprimée à la main."));
    }
    producer.refresh_trip_updates();
    Ok(done("Course supprimée pour la journée : elle est publiée supprimée."))
}

/// Rétablit une course non honorée — elle repart de ce que publie le GTFS-RT source, pour la journée —, ou la
/// supprime à nouveau. Le feed suit sans attendre la ronde. Une course terminée — arrivée théorique
/// passée — ne se rétablit ni ne se supprime plus : elle n'a plus rien à annoncer.
pub async fn set_restored(State(app): State<Arc<App>>, Path(run): Path<String>, body: Bytes) -> Reply {
    let restored = read_flag(&read_object(&body)?, "restored")?;

    let mut producer = app.producer();
    let gtfs = producer.disruptions.gtfs.clone();
    let now = now_seconds();
    let (trip_id, date) = split_run(&run);
    let day = service_days(&gtfs, &[-1, 0]).into_iter().find(|day| &*day.date == date);
    // L'arrivée retenue au constat, à défaut celle du GTFS chargé (cf. `MissedTripSchedule`).
    let missed = producer.missed_trips.list().into_iter().find(|missed| missed.run == run);
    let arrival = missed.map(|missed| missed.trip.schedule.arrival.time);
    let arrival = arrival.or_else(|| gtfs.trip_arrivals.get(trip_id).copied());
    if day.zip(arrival).is_some_and(|(day, arrival)| day.midnight + arrival < now) {
        return Err(Refusal::conflict("Cette course est terminée : il n'y a plus rien à rétablir."));
    }

    if !producer.missed_trips.set_restored(&run, restored, now) {
        return Err(Refusal::missing("Cette course n'est pas, ou plus, constatée non honorée."));
    }
    producer.refresh_trip_updates();
    Ok(done(if restored {
        "Course rétablie pour aujourd'hui : elle repart de ce que publie le GTFS-RT source."
    } else {
        "Course de nouveau publiée supprimée."
    }))
}

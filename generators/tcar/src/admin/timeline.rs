//! L'historique des voitures et la timeline des véhicules.
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::response::Response;
use gtfsrt_disruptions::detours::admin::{
    DEFAULT_COLOR, DEFAULT_TEXT_COLOR, Line, Params, Refusal, Reply, block_name, compare_lines, date_param, done,
    line_of, stop_name,
};
use gtfsrt_disruptions::gtfs_rt::static_gtfs::StaticGtfs;
use gtfsrt_disruptions::network::local_id;
use gtfsrt_disruptions::utils::collate::by_number;
use gtfsrt_disruptions::utils::collections::{Map, Set};
use gtfsrt_disruptions::utils::time::now_seconds;
use serde::Serialize;
use serde_json::json;

use super::csv::{csv_file, gtfs_time, local_clock, local_day};
use super::missed_trips::reason_label;
use crate::app::App;
use crate::gtfs_rt::service_history::{
    CourseCancellation, CourseStatus, CourseVehicle, HistoryCourse, HistoryDay, HistoryLine,
};
use crate::gtfs_rt::vehicle_timeline::{TimelinePoint, TimelineVehicle, day_of};
use crate::producer::Producer;

const COURSES_CSV_HEADER: [&str; 15] = [
    "Ligne",
    "Sens",
    "Voiture",
    "ID course",
    "Terminus de départ",
    "Départ",
    "Arrivée",
    "Terminus d'arrivée",
    "Statut",
    "Véhicule",
    "Véhicules vus",
    "Suppression",
    "Supprimée à",
    "Rétablie à",
    "Temps réel reçu",
];

const TRACK_CSV_HEADER: [&str; 14] = [
    "Relevé",
    "Position",
    "Latitude",
    "Longitude",
    "Ligne",
    "Sens",
    "Course",
    "Destination",
    "Voiture",
    "Arrêt",
    "Statut",
    "Arrêt de référence",
    "Horaire théorique",
    "Écart (s)",
];

// --- Historique des voitures

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoryLineView<'a> {
    #[serde(flatten)]
    line: Line<'a>,
    long_name: Option<&'a str>,
}

/// Une ligne de l'historique, telle que l'interface la montre ; une ligne sans couleur prend la neutre.
fn history_line(line: &HistoryLine) -> HistoryLineView<'_> {
    HistoryLineView {
        line: Line {
            route_id: &line.route_id,
            line: &line.name,
            color: line.color.as_deref().unwrap_or(DEFAULT_COLOR),
            text_color: line.text_color.as_deref().unwrap_or(DEFAULT_TEXT_COLOR),
        },
        long_name: line.long_name.as_deref(),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CourseView<'a> {
    course_id: i64,
    trip_id: &'a str,
    route_id: &'a str,
    direction_id: i64,
    block: Option<&'a str>,
    origin: &'a str,
    destination: &'a str,
    departure: i64,
    arrival: i64,
    status: CourseStatus,
    vehicle: Option<&'a str>,
    vehicles: &'a [CourseVehicle],
    cancellation: Option<CourseCancellation>,
    realtime_seen: bool,
}

/// Une course de l'historique, telle que l'interface la montre.
fn course_view(course: &HistoryCourse) -> CourseView<'_> {
    CourseView {
        course_id: course.course_id,
        trip_id: &course.trip_id,
        route_id: &course.route_id,
        direction_id: course.direction_id,
        block: course.block_id.as_deref().map(block_name),
        origin: &course.origin,
        destination: &course.destination,
        departure: course.departure,
        arrival: course.arrival,
        status: course.status,
        vehicle: course.vehicle_id.as_deref(),
        vehicles: &course.vehicles,
        cancellation: course.cancellation,
        realtime_seen: course.realtime_seen,
    }
}

/// « 20261129 », comme le GTFS l'écrit, se lit « 2026-11-29 ».
fn iso_date(date: &str) -> String {
    match (date.get(..4), date.get(4..6), date.get(6..8)) {
        (Some(year), Some(month), Some(day)) => format!("{year}-{month}-{day}"),
        _ => date.to_owned(),
    }
}

/// Une journée de l'historique des voitures, vue d'une ligne : ses courses et celles de ses voitures,
/// et ce qu'il en est advenu. `date` (« AAAA-MM-JJ ») vaut aujourd'hui par défaut, `route_id` la
/// première ligne du réseau. Tout se lit dans l'historique, rien dans le GTFS chargé : une journée
/// passée se montre telle qu'elle était prévue, quoi qu'en dise le GTFS depuis.
pub async fn day(State(app): State<Arc<App>>, params: Params) -> Reply {
    let requested = date_param(&params)?;
    let now = now_seconds();
    let date = requested.map_or_else(local_day, str::to_owned);

    let producer = app.producer();
    let dates: Vec<String> = producer.history.dates()?.iter().map(|date| iso_date(date)).collect();
    let route_id = params.get("routeId").map(String::as_str);
    let day = producer.history.day(&date.replace('-', ""), route_id, now)?;
    let (lines, courses) = match &day {
        None => (Vec::new(), Vec::new()),
        Some(day) => {
            (day.lines.iter().map(history_line).collect(), day.courses.iter().map(course_view).collect::<Vec<_>>())
        }
    };
    Ok(Json(json!({
        "date": date,
        "midnight": day.as_ref().map(|day| day.midnight),
        "now": now,
        "dates": dates,
        "lines": lines,
        "routeId": day.as_ref().and_then(|day| day.route_id.as_deref()),
        "courses": courses,
    })))
}

fn unknown_course() -> Refusal {
    Refusal::missing("Course inconnue de l'historique.")
}

/// Une course de l'historique dans le détail : ce qu'en montre la frise, et les passages réels de
/// chaque véhicule aux arrêts, à comparer à l'horaire théorique.
pub async fn course(State(app): State<Arc<App>>, Path(course_id): Path<String>) -> Reply {
    let course_id = course_id.parse().map_err(|_| unknown_course())?;
    let now = now_seconds();
    let producer = app.producer();
    let detail = producer.history.course(&producer.disruptions.gtfs, course_id, now)?.ok_or_else(unknown_course)?;
    Ok(Json(json!({
        "date": iso_date(&detail.date),
        "midnight": detail.midnight,
        "now": now,
        "line": history_line(&detail.line),
        "course": course_view(&detail.course),
        "passages": detail.passages,
    })))
}

/// Retire un véhicule d'une course de l'historique : une affectation fausse, que le SAE a soufflée.
/// Elle s'efface avec ses passages, et le véhicule n'y sera plus inscrit (cf. `dismiss_vehicle`).
pub async fn dismiss_vehicle(
    State(app): State<Arc<App>>,
    Path((course_id, vehicle_id)): Path<(String, String)>,
) -> Reply {
    let course_id = course_id.parse().map_err(|_| unknown_course())?;
    if !app.producer().history.dismiss_vehicle(course_id, &vehicle_id, now_seconds())? {
        return Err(Refusal::missing(format!("Le véhicule {vehicle_id} n'est pas inscrit sur cette course.")));
    }
    Ok(done(format!("Véhicule {vehicle_id} retiré de la course : il n'y sera plus inscrit.")))
}

/// Une journée de l'historique des voitures en CSV, une course par ligne : toutes les lignes, ou la
/// seule `route_id`. `date` (« AAAA-MM-JJ ») vaut aujourd'hui par défaut. Les heures de course sont
/// celles du GTFS (« 25:10 »), celles des véhicules et des constats à l'heure locale.
pub async fn export_day(State(app): State<Arc<App>>, params: Params) -> Reply<Response> {
    let requested = date_param(&params)?;
    let date = requested.map_or_else(local_day, str::to_owned);
    let only = params.get("routeId").map(String::as_str);
    let now = now_seconds();

    let producer = app.producer();
    let service_date = date.replace('-', "");
    let first = producer.history.day(&service_date, only, now)?;
    let first = first.ok_or_else(|| Refusal::missing("Journée absente de l'historique."))?;
    if only.is_some() && first.route_id.as_deref() != only {
        return Err(Refusal::missing("Ligne absente de cette journée."));
    }

    // La frise d'une ligne montre aussi les courses de ses voitures sur d'autres lignes : chacune ne
    // s'exporte qu'avec la sienne.
    let mut rows = Vec::new();
    for line in first.lines.iter().filter(|line| only.is_none_or(|only| &*line.route_id == only)) {
        let other;
        let day: &HistoryDay = if first.route_id.as_ref() == Some(&line.route_id) {
            &first
        } else {
            other = producer.history.day(&service_date, Some(&line.route_id), now)?;
            let Some(day) = &other else { continue };
            day
        };
        let mut courses: Vec<&HistoryCourse> =
            day.courses.iter().filter(|course| course.route_id == line.route_id).collect();
        courses.sort_by_key(|course| (course.direction_id, course.departure));
        rows.extend(courses.into_iter().map(|course| course_row(line, course)));
    }
    let suffix = only.map(|only| format!("-{}", local_id(only))).unwrap_or_default();
    Ok(csv_file(&format!("voitures-{date}{suffix}.csv"), &COURSES_CSV_HEADER, &rows))
}

fn course_row(line: &HistoryLine, course: &HistoryCourse) -> [String; 15] {
    let riders: Vec<&str> =
        course.vehicles.iter().filter(|vehicle| vehicle.rode).map(|vehicle| &*vehicle.vehicle_id).collect();
    let seen = course.vehicles.iter().map(|vehicle| {
        let (first, last) = (local_clock(vehicle.first_seen_at), local_clock(vehicle.last_seen_at));
        format!("{} ({first}–{last})", vehicle.vehicle_id)
    });
    let (cause, detected_at, restored_at) = match course.cancellation {
        None => ("", None, None),
        Some(CourseCancellation::Modification) => ("Modification", None, None),
        Some(CourseCancellation::Missed { reason, detected_at, restored_at }) => {
            (reason_label(reason), Some(detected_at), restored_at)
        }
    };
    [
        line.name.clone(),
        course.direction_id.to_string(),
        course.block_id.as_deref().map_or("", block_name).to_owned(),
        local_id(&course.trip_id).to_owned(),
        course.origin.clone(),
        gtfs_time(course.departure),
        gtfs_time(course.arrival),
        course.destination.clone(),
        status_label(course.status).to_owned(),
        if riders.len() > 1 { riders.join(" → ") } else { course.vehicle_id.as_deref().unwrap_or("").to_owned() },
        seen.collect::<Vec<_>>().join(", "),
        cause.to_owned(),
        detected_at.map(local_clock).unwrap_or_default(),
        restored_at.map(local_clock).unwrap_or_default(),
        if course.realtime_seen { "oui" } else { "non" }.to_owned(),
    ]
}

/// L'état d'une course, tel qu'il s'écrit dans les exports — comme dans la frise.
fn status_label(status: CourseStatus) -> &'static str {
    match status {
        CourseStatus::Planned => "Planifiée",
        CourseStatus::Running => "En cours",
        CourseStatus::Done => "Réalisée",
        CourseStatus::Cancelled => "Annulée",
        CourseStatus::Unobserved => "Sans donnée",
    }
}

// --- Timeline des véhicules

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VehicleView<'a> {
    vehicle_id: &'a str,
    network: &'a str,
    number: &'a str,
    first_at: i64,
    last_at: i64,
    positions: i64,
    route_ids: Vec<&'a str>,
}

fn vehicle_view<'a>(gtfs: &StaticGtfs, vehicle: &'a TimelineVehicle) -> VehicleView<'a> {
    let (network, number) = vehicle.vehicle_id.split_once(':').unwrap_or(("", &vehicle.vehicle_id));
    let mut route_ids: Vec<&str> = vehicle.route_ids.iter().map(|route_id| &**route_id).collect();
    route_ids.sort_by(|a, b| compare_lines(gtfs, a, b));
    VehicleView {
        vehicle_id: &vehicle.vehicle_id,
        network,
        number,
        first_at: vehicle.first_at,
        last_at: vehicle.last_at,
        positions: vehicle.positions,
        route_ids,
    }
}

/// Une journée d'exploitation de la timeline des véhicules : les véhicules publiés, de quand à quand, et
/// sur quelles lignes. `date` (« AAAA-MM-JJ ») vaut la journée en cours par défaut — elle commence à 4 h.
pub async fn vehicles(State(app): State<Arc<App>>, params: Params) -> Reply {
    let requested = date_param(&params)?;
    let now = now_seconds();
    let date = requested.map_or_else(|| day_of(now), str::to_owned);

    let producer = app.producer();
    let gtfs = &*producer.disruptions.gtfs;
    let vehicles = producer.vehicle_timeline.vehicles(&date)?;
    let mut vehicles: Vec<VehicleView> = vehicles.iter().map(|vehicle| vehicle_view(gtfs, vehicle)).collect();
    // Par réseau, puis par numéro de parc — les nombres comparés comme tels.
    vehicles.sort_by(|a, b| a.network.cmp(b.network).then_with(|| by_number(a.number, b.number)));
    let route_ids: Set<&str> = vehicles.iter().flat_map(|vehicle| vehicle.route_ids.iter().copied()).collect();
    Ok(Json(json!({
        "date": date,
        "now": now,
        "dates": producer.vehicle_timeline.days()?,
        "vehicles": vehicles,
        "lines": route_ids.iter().map(|route_id| line_of(gtfs, route_id)).collect::<Vec<_>>(),
    })))
}

/// Le parcours d'un véhicule sur une journée d'exploitation.
struct Track {
    date: String,
    vehicle: TimelineVehicle,
    points: Vec<TimelinePoint>,
}

/// Le parcours que désignent `:vehicle_id` et `date`, ou l'erreur à rendre.
fn vehicle_track(producer: &Producer, vehicle_id: &str, params: &Params) -> Reply<Track> {
    let date = date_param(params)?.map_or_else(|| day_of(now_seconds()), str::to_owned);
    let vehicle = producer.vehicle_timeline.vehicles(&date)?.into_iter().find(|seen| &*seen.vehicle_id == vehicle_id);
    let points = producer.vehicle_timeline.track(vehicle_id, &date)?;
    let (vehicle, points) = vehicle
        .zip(points)
        .ok_or_else(|| Refusal::missing(format!("Le véhicule {vehicle_id} n'a pas été publié ce jour-là.")))?;
    Ok(Track { date, vehicle, points })
}

fn headsign_of<'a>(gtfs: &'a StaticGtfs, trip_id: &str) -> Option<&'a str> {
    gtfs.trips.get(trip_id).map(|trip| &*trip.headsign).filter(|headsign| !headsign.is_empty())
}

/// Le parcours d'un véhicule (« TCAR:6232 ») sur une journée d'exploitation, position par position.
pub async fn track(State(app): State<Arc<App>>, Path(vehicle_id): Path<String>, params: Params) -> Reply {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct View<'a> {
        recorded_at: i64,
        position_at: Option<i64>,
        latitude: f64,
        longitude: f64,
        bearing: Option<i64>,
        label: Option<&'a str>,
        route_id: Option<&'a str>,
        direction_id: Option<i64>,
        trip_id: Option<&'a str>,
        block: Option<&'a str>,
        stop_id: Option<&'a str>,
        stop_sequence: Option<i64>,
        stop_status: Option<i64>,
        reference_stop_id: Option<&'a str>,
        scheduled_at: Option<i64>,
        delay: Option<i64>,
    }

    let producer = app.producer();
    let gtfs = &*producer.disruptions.gtfs;
    let track = vehicle_track(&producer, &vehicle_id, &params)?;

    let mut stops: Map<&str, &str> = Map::default();
    let mut headsigns: Map<&str, &str> = Map::default();
    let mut route_ids: Set<&str> = Set::default();
    let points: Vec<View> = track
        .points
        .iter()
        .map(|TimelinePoint { state, recorded_at }| {
            for stop_id in [&state.stop_id, &state.reference_stop_id].into_iter().flatten() {
                stops.entry(stop_id).or_insert_with(|| stop_name(gtfs, stop_id));
            }
            if let Some(trip_id) = state.trip_id.as_deref()
                && let Some(headsign) = headsign_of(gtfs, trip_id)
            {
                headsigns.insert(trip_id, headsign);
            }
            route_ids.extend(state.route_id.as_deref());
            View {
                recorded_at: *recorded_at,
                position_at: state.position_at,
                latitude: state.latitude,
                longitude: state.longitude,
                bearing: state.bearing,
                label: state.label.as_deref(),
                route_id: state.route_id.as_deref(),
                direction_id: state.direction_id,
                trip_id: state.trip_id.as_deref(),
                block: state.block_id.as_deref().map(block_name),
                stop_id: state.stop_id.as_deref(),
                stop_sequence: state.stop_sequence,
                stop_status: state.stop_status,
                reference_stop_id: state.reference_stop_id.as_deref(),
                scheduled_at: state.scheduled_at,
                delay: state.delay,
            }
        })
        .collect();
    Ok(Json(json!({
        "date": track.date,
        "now": now_seconds(),
        "vehicle": vehicle_view(gtfs, &track.vehicle),
        "points": points,
        "lines": route_ids.iter().map(|route_id| line_of(gtfs, route_id)).collect::<Vec<_>>(),
        "stops": stops,
        "headsigns": headsigns,
    })))
}

/// Le même parcours en CSV, une position par ligne, heures locales.
pub async fn export_track(
    State(app): State<Arc<App>>,
    Path(vehicle_id): Path<String>,
    params: Params,
) -> Reply<Response> {
    let producer = app.producer();
    let gtfs = &*producer.disruptions.gtfs;
    let track = vehicle_track(&producer, &vehicle_id, &params)?;

    let clock = |at: Option<i64>| at.map(local_clock).unwrap_or_default();
    let number = |value: Option<i64>| value.map(|value| value.to_string()).unwrap_or_default();
    let stop = |stop_id: &Option<_>| stop_id.as_deref().map_or("", |stop_id| stop_name(gtfs, stop_id)).to_owned();
    let row = |TimelinePoint { state, recorded_at }: &TimelinePoint| {
        let destination = match state.trip_id.as_deref() {
            None => state.label.as_deref(),
            Some(trip_id) => headsign_of(gtfs, trip_id),
        };
        [
            local_clock(*recorded_at),
            clock(state.position_at),
            format!("{:.6}", state.latitude),
            format!("{:.6}", state.longitude),
            state.route_id.as_deref().map_or("", |route_id| line_of(gtfs, route_id).line).to_owned(),
            number(state.direction_id),
            state.trip_id.as_deref().map_or("", local_id).to_owned(),
            destination.unwrap_or("").to_owned(),
            state.block_id.as_deref().map_or("", block_name).to_owned(),
            stop(&state.stop_id),
            state.stop_status.map_or("", stop_status_label).to_owned(),
            stop(&state.reference_stop_id),
            clock(state.scheduled_at),
            number(state.delay),
        ]
    };
    let rows: Vec<[String; 14]> = track.points.iter().map(row).collect();
    let name = track.vehicle.vehicle_id.split_once(':').unwrap_or(("", &track.vehicle.vehicle_id));
    Ok(csv_file(&format!("vehicule-{}-{}-{}.csv", name.0, name.1, track.date), &TRACK_CSV_HEADER, &rows))
}

/// VehicleStopStatus, tel qu'il se lit.
fn stop_status_label(status: i64) -> &'static str {
    match status {
        0 => "approche",
        1 => "à quai",
        2 => "en route vers",
        _ => "",
    }
}

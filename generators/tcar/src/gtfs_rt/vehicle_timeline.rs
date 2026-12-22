use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use gtfsrt_disruptions::utils::collections::Id;
use gtfsrt_disruptions::utils::sqlite::{self, Migration};
use gtfsrt_disruptions::utils::time::local_date;
use rusqlite::{Connection, OptionalExtension, Row, params};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use crate::config::VEHICLE_TIMELINE_DAY_START;

const MIGRATIONS: &[Migration] = &[Migration::Sql(include_str!("migrations/timeline/1-timeline.sql"))];

/// Une position publiée, et ce qu'on publiait alors du véhicule.
#[derive(Clone, Debug)]
pub struct TimelineRecord {
    /// « TCAR:6232 ».
    pub vehicle_id: Id,
    pub state: PublishedState,
}

/// Ce qui a été publié d'un véhicule.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedState {
    pub position_at: Option<i64>,
    pub latitude: f64,
    pub longitude: f64,
    pub bearing: Option<i64>,
    pub label: Option<Id>,
    pub route_id: Option<Id>,
    pub direction_id: Option<i64>,
    pub trip_id: Option<Id>,
    pub service_date: Option<Id>,
    pub block_id: Option<Id>,
    pub stop_id: Option<Id>,
    pub stop_sequence: Option<i64>,
    /// VehicleStopStatus : 0 approche, 1 à quai, 2 en route.
    pub stop_status: Option<i64>,
    pub reference_stop_id: Option<Id>,
    pub scheduled_at: Option<i64>,
    pub delay: Option<i64>,
}

/// Une position de la timeline : ce qui a été publié, et quand.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelinePoint {
    #[serde(flatten)]
    pub state: PublishedState,
    pub recorded_at: i64,
}

/// Un véhicule vu dans la journée.
#[derive(Clone, Debug, PartialEq)]
pub struct TimelineVehicle {
    pub vehicle_id: Id,
    pub first_at: i64,
    pub last_at: i64,
    pub positions: i64,
    pub route_ids: Vec<Id>,
}

/// Tout ce qui, d'un relevé à l'autre, mérite une nouvelle ligne : l'horodatage de la position en premier.
#[derive(PartialEq)]
struct Signature {
    position_at: Option<i64>,
    latitude: i64,
    longitude: i64,
    label: Option<Id>,
    trip_id: Option<Id>,
    service_date: Option<Id>,
    stop_sequence: Option<i64>,
    stop_status: Option<i64>,
    delay: Option<i64>,
}

impl Signature {
    fn of(state: &PublishedState) -> Self {
        Self {
            position_at: state.position_at,
            latitude: micro_degrees(state.latitude),
            longitude: micro_degrees(state.longitude),
            label: state.label.clone(),
            trip_id: state.trip_id.clone(),
            service_date: state.service_date.clone(),
            stop_sequence: state.stop_sequence,
            stop_status: state.stop_status,
            delay: state.delay,
        }
    }
}

struct LastWrite {
    signature: Signature,
    at: i64,
}

/// La timeline des véhicules : chaque position publiée de chaque véhicule du réseau — TCAR comme les
/// réseaux relayés —, avec ce qu'on publiait alors de lui. C'est ce qui sort du producteur, toutes
/// corrections faites, et non ce que la source raconte.
///
/// Un véhicule ne s'inscrit que lorsque ce qu'on publie de lui change : un nouvel horodatage de position
/// suffit, comme une autre course, un autre arrêt ou un autre écart. Republier le même relevé n'écrit
/// rien : un véhicule garé au dépôt, dont la sortie ne renouvelle plus la position, n'inscrit plus rien
/// jusqu'à ce qu'il en ait une nouvelle. Tout s'écrit d'une transaction par relevé.
///
/// Rien de ce qu'il fait ne fait échouer le feed : une erreur de la base se dit au journal, et le relevé
/// suit son cours.
pub struct VehicleTimeline {
    db: Connection,
    /// Véhicule → ce qu'on a écrit de lui en dernier, et quand.
    last_writes: FxHashMap<Id, LastWrite>,
    /// Les lignes déjà inscrites pour chaque véhicule dans la journée `routes_day`.
    routes_written: FxHashSet<(Id, Id)>,
    routes_day: String,
}

impl VehicleTimeline {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            db: sqlite::open(path.as_ref(), MIGRATIONS)?,
            last_writes: FxHashMap::default(),
            routes_written: FxHashSet::default(),
            routes_day: String::new(),
        })
    }

    /// Inscrit les positions publiées au relevé `now_seconds`. Rend le nombre de positions écrites et le
    /// temps passé.
    pub fn record(&mut self, records: Vec<TimelineRecord>, now_seconds: i64) -> (usize, Duration) {
        let started = Instant::now();
        let written = self.write(records, now_seconds).unwrap_or_else(|cause| {
            eprintln!("✘ Vehicle timeline: recording failed. {cause:#}");
            0
        });
        self.last_writes.retain(|_, last| now_seconds - last.at <= 3600);
        (written, started.elapsed())
    }

    fn write(&mut self, records: Vec<TimelineRecord>, now_seconds: i64) -> Result<usize> {
        let day = day_of(now_seconds);
        if day != self.routes_day {
            self.routes_written.clear();
            self.routes_day.clone_from(&day);
        }

        let transaction = self.db.transaction()?;
        let mut written = Vec::new();
        for TimelineRecord { vehicle_id, state } in records {
            let signature = Signature::of(&state);
            if let Some(last) = self.last_writes.get_mut(&vehicle_id).filter(|last| last.signature == signature) {
                last.at = now_seconds;
                continue;
            }

            transaction
                .prepare_cached(
                    "INSERT INTO positions (vehicle_id, recorded_at, position_at, latitude, longitude, bearing, label, route_id,
                     direction_id, trip_id, service_date, block_id, stop_id, stop_sequence, stop_status, reference_stop_id,
                     scheduled_at, delay) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
                )?
                .execute(params![
                    vehicle_id,
                    now_seconds,
                    state.position_at,
                    signature.latitude,
                    signature.longitude,
                    state.bearing,
                    state.label,
                    state.route_id,
                    state.direction_id,
                    state.trip_id,
                    state.service_date,
                    state.block_id,
                    state.stop_id,
                    state.stop_sequence,
                    state.stop_status,
                    state.reference_stop_id,
                    state.scheduled_at,
                    state.delay,
                ])?;
            transaction
                .prepare_cached(
                    "INSERT INTO vehicle_days (day, vehicle_id, first_at, last_at, positions) VALUES (?1, ?2, ?3, ?3, 1)
                     ON CONFLICT (day, vehicle_id) DO UPDATE SET last_at = MAX(last_at, excluded.last_at),
                     first_at = MIN(first_at, excluded.first_at), positions = positions + 1",
                )?
                .execute((&day, &vehicle_id, now_seconds))?;
            let route = state.route_id.map(|route_id| (vehicle_id.clone(), route_id));
            if let Some(route) = route.as_ref().filter(|route| !self.routes_written.contains(*route)) {
                transaction
                    .prepare_cached(
                        "INSERT INTO vehicle_day_routes (day, vehicle_id, route_id) VALUES (?, ?, ?) ON CONFLICT DO NOTHING",
                    )?
                    .execute((&day, &route.0, &route.1))?;
            }
            written.push((vehicle_id, route, signature));
        }
        transaction.commit()?;

        // Ce qu'une transaction annulée n'a pas écrit doit pouvoir l'être au relevé suivant.
        let count = written.len();
        for (vehicle_id, route, signature) in written {
            self.routes_written.extend(route);
            self.last_writes.insert(vehicle_id, LastWrite { signature, at: now_seconds });
        }
        Ok(count)
    }

    /// Les journées d'exploitation inscrites, « AAAA-MM-JJ », dans l'ordre.
    pub fn days(&self) -> Result<Vec<String>> {
        let mut statement = self.db.prepare_cached("SELECT DISTINCT day FROM vehicle_days ORDER BY day")?;
        let days = statement.query_map([], |row| row.get(0))?;
        Ok(days.collect::<rusqlite::Result<_>>()?)
    }

    /// Les véhicules vus dans la journée, et les lignes sur lesquelles on les a publiés.
    pub fn vehicles(&self, day: &str) -> Result<Vec<TimelineVehicle>> {
        let mut routes: FxHashMap<Id, Vec<Id>> = FxHashMap::default();
        let mut statement =
            self.db.prepare_cached("SELECT vehicle_id, route_id FROM vehicle_day_routes WHERE day = ?")?;
        for row in statement.query_map([day], |row| Ok((row.get(0)?, row.get(1)?)))? {
            let (vehicle_id, route_id) = row?;
            routes.entry(vehicle_id).or_default().push(route_id);
        }

        let mut statement = self
            .db
            .prepare_cached("SELECT vehicle_id, first_at, last_at, positions FROM vehicle_days WHERE day = ?")?;
        let vehicles = statement.query_map([day], |row| {
            let vehicle_id: Id = row.get(0)?;
            Ok(TimelineVehicle {
                first_at: row.get(1)?,
                last_at: row.get(2)?,
                positions: row.get(3)?,
                route_ids: routes.remove(&vehicle_id).unwrap_or_default(),
                vehicle_id,
            })
        })?;
        Ok(vehicles.collect::<rusqlite::Result<_>>()?)
    }

    /// Les positions du véhicule dans la journée, dans l'ordre ; `None` s'il n'y a pas été vu.
    pub fn track(&self, vehicle_id: &str, day: &str) -> Result<Option<Vec<TimelinePoint>>> {
        let bounds: Option<(i64, i64)> = self
            .db
            .prepare_cached("SELECT first_at, last_at FROM vehicle_days WHERE day = ? AND vehicle_id = ?")?
            .query_row((day, vehicle_id), |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((first_at, last_at)) = bounds else { return Ok(None) };

        let mut statement = self.db.prepare_cached(
            "SELECT recorded_at, position_at, latitude, longitude, bearing, label, route_id, direction_id, trip_id,
             service_date, block_id, stop_id, stop_sequence, stop_status, reference_stop_id, scheduled_at, delay
             FROM positions WHERE vehicle_id = ? AND recorded_at BETWEEN ? AND ? ORDER BY recorded_at",
        )?;
        let points = statement.query_map((vehicle_id, first_at, last_at), read_point)?;
        Ok(Some(points.collect::<rusqlite::Result<_>>()?))
    }
}

fn read_point(row: &Row) -> rusqlite::Result<TimelinePoint> {
    let degrees = |index: usize| row.get::<_, i64>(index).map(|value| value as f64 / 1e6);
    Ok(TimelinePoint {
        recorded_at: row.get(0)?,
        state: PublishedState {
            position_at: row.get(1)?,
            latitude: degrees(2)?,
            longitude: degrees(3)?,
            bearing: row.get(4)?,
            label: row.get(5)?,
            route_id: row.get(6)?,
            direction_id: row.get(7)?,
            trip_id: row.get(8)?,
            service_date: row.get(9)?,
            block_id: row.get(10)?,
            stop_id: row.get(11)?,
            stop_sequence: row.get(12)?,
            stop_status: row.get(13)?,
            reference_stop_id: row.get(14)?,
            scheduled_at: row.get(15)?,
            delay: row.get(16)?,
        },
    })
}

fn micro_degrees(degrees: f64) -> i64 {
    (degrees * 1e6 + 0.5).floor() as i64
}

/// La journée d'exploitation d'un instant : la date locale, la journée commençant à
/// [`VEHICLE_TIMELINE_DAY_START`].
pub fn day_of(seconds: i64) -> String {
    local_date(seconds - VEHICLE_TIMELINE_DAY_START).to_string()
}

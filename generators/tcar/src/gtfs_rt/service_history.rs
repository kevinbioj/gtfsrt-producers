use std::cmp::Reverse;
use std::path::Path;

use anyhow::Result;
use gtfsrt_disruptions::gtfs_rt::service_days::{ServiceDay, ServiceRun, service_days};
use gtfsrt_disruptions::gtfs_rt::static_gtfs::{StaticGtfs, course_key};
use gtfsrt_disruptions::gtfs_rt::trip_schedules::{Schedule, TripStop};
use gtfsrt_disruptions::network::local_id;
use gtfsrt_disruptions::utils::collate::by_number;
use gtfsrt_disruptions::utils::collections::{Id, Map, Set};
use gtfsrt_disruptions::utils::sqlite::{self, Migration};
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, params};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use super::missed_trips::{ListedMissedTrip, MissedReason, MissedTripSchedule, schedule_of};
use crate::config::{
    HISTORY_LIVE_WINDOW, HISTORY_OBSERVATION_SLACK, HISTORY_PASSAGE_GAP, HISTORY_PASSAGE_JUMP, HISTORY_WRITE_INTERVAL,
};

/// Les journées de service que l'historique tient prévues d'avance : la veille, dont les courses
/// d'après minuit roulent encore, le jour, et le lendemain, dont les premières courses s'attendent
/// dès le soir.
const PLANNED_DAYS: [i64; 3] = [-1, 0, 1];

/// Le schéma, dans l'ordre où il s'applique (cf. [`sqlite::open`]).
///
/// Rien n'y renvoie au GTFS chargé. Une course y est ce que le GTFS en disait quand on l'a inscrite —
/// ligne, sens, voiture, terminus, horaires —, et les noms de lignes et d'arrêts se gardent à part, au
/// dernier état connu : un GTFS qui renumérote ses courses, ses voitures ou ses quais, ou qui ne décrit
/// plus une journée passée, n'y change rien.
const MIGRATIONS: &[Migration] = &[
    Migration::Sql(include_str!("migrations/history/1-history.sql")),
    Migration::Sql(include_str!("migrations/history/2-line-long-names.sql")),
    Migration::Sql(include_str!("migrations/history/3-passages.sql")),
    Migration::Sql(include_str!("migrations/history/4-dismissals.sql")),
    Migration::Sql(include_str!("migrations/history/5-manual-misses.sql")),
    Migration::Sql(include_str!("migrations/history/6-orphan-misses.sql")),
    Migration::Sql(include_str!("migrations/history/7-course-stops.sql")),
    Migration::Sql(include_str!("migrations/history/8-first-stops.sql")),
];

/// Ce qu'il est advenu d'une course :
///
///  - `planned` : à réaliser — son heure de départ n'est pas passée ;
///  - `running` : en cours — si et seulement si son heure de départ est passée et qu'un véhicule y est
///    rattaché en ce moment ;
///  - `done` : réalisée — un véhicule l'a portée jusqu'à son terminus, ou jusqu'à son heure d'arrivée ;
///  - `cancelled` : supprimée — par une modification, ou constatée orpheline (cf. `MissedTrips`) et
///    non rétablie ;
///  - `unobserved` : sans donnée — partie sans véhicule rattaché en ce moment, et rien de ce qui
///    précède : elle attend un véhicule, ou n'a rien dit d'elle jusqu'à son arrivée.
///
/// Un écart à l'horaire dans les trip updates ne dit plus rien : seul le véhicule rattaché compte. Ce qu'on
/// a vu rouler l'emporte sur une suppression plus ancienne : une course constatée orpheline à laquelle un
/// véhicule s'est rattaché ensuite a été réalisée — sauf à la perdre de nouveau, et le constat refait la
/// dit alors supprimée.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CourseStatus {
    Planned,
    Running,
    Done,
    Cancelled,
    Unobserved,
}

/// Un véhicule vu sur une course : du premier au dernier relevé, en secondes epoch, et les arrêts où il
/// se trouvait alors — ceux qu'il a pris et laissés, quand un autre l'a relayé.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CourseVehicle {
    pub vehicle_id: Id,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
    pub first_stop: Option<String>,
    pub last_stop: Option<String>,
    /// Il l'a portée une fois partie. Sinon, il n'a fait que l'attendre à son terminus : un véhicule
    /// tombé en rade avant le départ, que remplace celui qui l'a réalisée.
    pub rode: bool,
}

/// Un arrêt de la course, l'heure théorique de l'arrêt, et le passage réel d'un véhicule s'il a été daté.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoursePassage {
    pub stop_sequence: i64,
    pub stop_id: Id,
    /// Le nom de l'arrêt — à défaut, son code.
    pub stop: String,
    /// Secondes depuis le minuit de la journée de service ; `None` : le GTFS n'en donnait pas.
    pub scheduled: Option<i64>,
    /// Secondes epoch ; `None` : le passage n'a pas été daté.
    pub passed_at: Option<i64>,
}

/// Une course de l'historique dans le détail : sa ligne, sa journée, et les passages de chaque véhicule.
#[derive(Clone, Debug)]
pub struct HistoryCourseDetail {
    pub date: String,
    pub midnight: i64,
    pub line: HistoryLine,
    pub course: HistoryCourse,
    /// Véhicule → les arrêts de la course et ses passages, par rang d'arrêt.
    pub passages: Map<Id, Vec<CoursePassage>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "cause", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum CourseCancellation {
    Modification,
    Missed { reason: MissedReason, detected_at: i64, restored_at: Option<i64> },
}

/// Une course de l'historique, telle que le GTFS la décrivait, et ce qu'il en est advenu.
#[derive(Clone, Debug)]
pub struct HistoryCourse {
    pub course_id: i64,
    pub trip_id: Id,
    pub route_id: Id,
    pub direction_id: i64,
    pub block_id: Option<Id>,
    pub origin: String,
    pub destination: String,
    pub departure: i64,
    pub arrival: i64,
    pub status: CourseStatus,
    /// Le véhicule qui la porte en ce moment, celui qui l'a menée à son terme — le dernier, quand un autre
    /// a relayé un véhicule tombé en rade —, ou celui qui la portait avant qu'on le perde de vue ; `None`
    /// sans lui. Un véhicule qui attend la course à son terminus n'y est pas encore rattaché.
    pub vehicle_id: Option<Id>,
    /// Tous ceux qu'on y a vus, dans l'ordre où ils l'ont prise.
    pub vehicles: Vec<CourseVehicle>,
    /// La suppression qui l'a touchée — même démentie depuis par un véhicule, ou rétablie.
    pub cancellation: Option<CourseCancellation>,
    /// Elle a annoncé un écart à l'horaire — un renseignement : seul un véhicule rattaché dit qu'elle roule.
    pub realtime_seen: bool,
}

/// Une ligne, sous son dernier nom connu.
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryLine {
    pub route_id: Id,
    pub name: String,
    pub long_name: Option<String>,
    pub color: Option<String>,
    pub text_color: Option<String>,
    pub sort_order: Option<i64>,
}

/// Une journée de service de l'historique, vue d'une ligne.
#[derive(Clone, Debug)]
pub struct HistoryDay {
    pub date: String,
    pub midnight: i64,
    /// Les lignes qui ont au moins une course ce jour-là, dans l'ordre du réseau.
    pub lines: Vec<HistoryLine>,
    /// La ligne montrée — celle demandée, à défaut la première du réseau ; `None` sans aucune.
    pub route_id: Option<Id>,
    /// Les courses de la ligne, et celles de ses voitures sur d'autres lignes — une voiture se suit d'un
    /// bout à l'autre de sa journée —, par départ. Celles qu'un GTFS rechargé a retirées n'y sont pas.
    pub courses: Vec<HistoryCourse>,
}

/// Ce que le relevé des positions dit d'un véhicule publié sur une course.
#[derive(Clone, Debug)]
pub struct VehicleObservation {
    pub run: ServiceRun,
    /// Le numéro de parc, « 6232 ».
    pub vehicle_id: Id,
    /// Le quai où on le situe — celui où il est, ou celui vers lequel il va ; `None` : on ne l'a pas situé.
    pub stop_id: Option<Id>,
    /// Le rang de ce quai dans la course ; `None` : un arrêt de substitution, ou rien de situé.
    pub stop_sequence: Option<i64>,
    /// Il est arrêté à ce quai (`STOPPED_AT`), et non en route vers lui.
    pub stopped_at: bool,
    /// L'instant de sa position, en secondes epoch ; `None` : celui du relevé.
    pub timestamp: Option<i64>,
}

/// Ce que l'historique garde en mémoire d'une course des journées tenues prévues.
#[derive(Clone, Debug)]
struct ActiveCourse {
    trip_id: Id,
    midnight: i64,
    departure: i64,
    arrival: i64,
    cancelled: bool,
}

struct CourseRow {
    course_uid: i64,
    trip_id: Id,
    route_id: Id,
    direction_id: i64,
    block_id: Option<Id>,
    origin_stop_id: Id,
    destination_stop_id: Id,
    departure: i64,
    arrival: i64,
    cancelled: bool,
    realtime_from: Option<i64>,
}

const COURSE_COLUMNS: &str = "c.course_uid, c.trip_id, c.route_id, c.direction_id, c.block_id, c.origin_stop_id,
    c.destination_stop_id, c.departure, c.arrival, c.cancelled, c.realtime_from";

fn course_row(row: &Row) -> rusqlite::Result<CourseRow> {
    Ok(CourseRow {
        course_uid: row.get(0)?,
        trip_id: row.get(1)?,
        route_id: row.get(2)?,
        direction_id: row.get(3)?,
        block_id: row.get(4)?,
        origin_stop_id: row.get(5)?,
        destination_stop_id: row.get(6)?,
        departure: row.get(7)?,
        arrival: row.get(8)?,
        cancelled: row.get(9)?,
        realtime_from: row.get(10)?,
    })
}

struct VehicleRow {
    course_uid: i64,
    vehicle_id: Id,
    first_seen_at: i64,
    last_seen_at: i64,
    first_stop_id: Option<Id>,
    last_stop_id: Option<Id>,
}

const VEHICLE_COLUMNS: &str =
    "v.course_uid, v.vehicle_id, v.first_seen_at, v.last_seen_at, v.first_stop_id, v.last_stop_id";

fn vehicle_row(row: &Row) -> rusqlite::Result<VehicleRow> {
    Ok(VehicleRow {
        course_uid: row.get(0)?,
        vehicle_id: row.get(1)?,
        first_seen_at: row.get(2)?,
        last_seen_at: row.get(3)?,
        first_stop_id: row.get(4)?,
        last_stop_id: row.get(5)?,
    })
}

struct MissRow {
    course_uid: i64,
    reason: MissedReason,
    detected_at: i64,
    restored_at: Option<i64>,
}

const MISS_COLUMNS: &str = "m.course_uid, m.reason, m.detected_at, m.restored_at";

fn miss_row(row: &Row) -> rusqlite::Result<MissRow> {
    Ok(MissRow { course_uid: row.get(0)?, reason: row.get(1)?, detected_at: row.get(2)?, restored_at: row.get(3)? })
}

fn line_row(row: &Row) -> rusqlite::Result<HistoryLine> {
    Ok(HistoryLine {
        route_id: row.get(0)?,
        name: row.get(1)?,
        long_name: row.get(2)?,
        color: row.get(3)?,
        text_color: row.get(4)?,
        sort_order: row.get(5)?,
    })
}

const LINE_COLUMNS: &str = "l.route_id, l.name, l.long_name, l.color, l.text_color, l.sort_order";

impl FromSql for MissedReason {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_str()? {
            "manual" => Ok(Self::Manual),
            "orphan" => Ok(Self::Orphan),
            "anticipated" => Ok(Self::Anticipated),
            other => Err(FromSqlError::Other(format!("motif inconnu : {other}").into())),
        }
    }
}

fn reason_name(reason: MissedReason) -> &'static str {
    match reason {
        MissedReason::Orphan => "orphan",
        MissedReason::Manual => "manual",
        MissedReason::Anticipated => "anticipated",
    }
}

/// Une course et un véhicule vu dessus.
type Attachment = (i64, Id);

/// Quand le dernier relevé d'un véhicule sur une course a été écrit (cf. [`HISTORY_WRITE_INTERVAL`]), et à
/// quel arrêt.
struct VehicleWrite {
    at: i64,
    stop_id: Option<Id>,
}

/// La présence d'un véhicule sur une course : depuis quand sans interruption, et jusqu'à quel relevé.
#[derive(Clone, Copy)]
struct Presence {
    since: i64,
    at: i64,
}

/// « course|véhicule » → le rang de l'arrêt le plus avancé où on l'a situé, s'il y était arrêté, l'instant
/// de sa position et celui du relevé : c'est de là qu'on date les arrêts qu'il franchit au relevé suivant.
#[derive(Clone, Copy)]
struct Track {
    sequence: i64,
    stopped: bool,
    at: i64,
    seen_at: i64,
}

/// L'historique des voitures : pour chaque journée de service, les courses que le GTFS prévoyait, et ce
/// qu'il en est advenu — réalisées, et par quel véhicule ; supprimées ; restées sans nouvelles. Tout le
/// réseau y est, TAE et TNI comme TCAR : ce que leurs flux relayés disent moins, l'historique le sait
/// moins, voilà tout.
///
/// Il est fait pour durer plus longtemps que le GTFS qui l'a rempli. Une journée s'inscrit telle que le
/// GTFS la prévoit, dès la veille (cf. `PLANNED_DAYS`), et une course s'y désigne par sa ligne, son
/// sens, son quai et son heure de départ (cf. `course_key`), jamais par son `trip_id` : un GTFS rechargé
/// qui renumérote ses courses les retrouve. Il ne réécrit que l'avenir. Une course qui n'est pas partie
/// prend ce qu'il en dit — voiture, terminus, arrivée —, et celle qu'il ne décrit plus est retirée ;
/// une course partie n'en bouge plus, qu'il la décrive autrement ou plus du tout.
///
/// Ce qu'on voit rouler s'y rattache de la même façon : la course que le flux publie est rapportée à sa
/// clé dans le GTFS chargé. Une course qu'on voit rouler et que la journée inscrite ne connaît pas — le
/// GTFS a changé depuis son départ — y est ajoutée : elle a roulé.
///
/// Rien de ce qu'il fait ne fait échouer le feed : une erreur de la base se dit au journal, et le relevé
/// suit son cours.
pub struct ServiceHistory {
    db: Connection,
    memory: Memory,
}

/// Ce que l'historique garde en mémoire, pour n'écrire que ce qui change.
#[derive(Default)]
struct Memory {
    /// Le GTFS d'après lequel les clés de `uids` ont été calculées.
    gtfs_version: Option<i64>,
    /// Course du GTFS chargé et journée → course de l'historique.
    uids: FxHashMap<(Id, Id), i64>,
    /// Les courses des journées tenues prévues (cf. `PLANNED_DAYS`).
    active: Map<i64, ActiveCourse>,
    /// Les journées dont `active` porte les courses.
    active_dates: Vec<Id>,
    vehicle_writes: FxHashMap<Attachment, VehicleWrite>,
    /// Les courses dont les arrêts sont recopiés (cf. [`record_course_stops`]).
    stops_written: FxHashSet<i64>,
    /// Course → quand son dernier écart à l'horaire a été écrit.
    realtime_writes: FxHashMap<i64, i64>,
    /// Course → les véhicules qu'on y voit en ce moment : depuis quand sans interruption, et jusqu'à quel
    /// relevé. Deux à la fois le temps d'une relève, le véhicule en rade étant encore publié.
    live: FxHashMap<i64, Map<Id, Presence>>,
    tracks: FxHashMap<Attachment, Track>,
    /// Course → ce qui est écrit de son constat de non-honneur, pour ne réécrire que ce qui change.
    miss_writes: FxHashMap<i64, (MissedReason, i64, Option<i64>)>,
    /// Les affectations retirées à la main (cf. [`ServiceHistory::dismiss_vehicle`]) : le véhicule n'y est
    /// plus inscrit, même s'il la porte encore dans le feed.
    dismissed: FxHashSet<Attachment>,
}

impl ServiceHistory {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let db = sqlite::open(path.as_ref(), MIGRATIONS)?;
        let mut statement = db.prepare("SELECT course_uid, vehicle_id FROM course_vehicle_dismissals")?;
        let dismissed =
            statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        drop(statement);
        Ok(Self { db, memory: Memory { dismissed, ..Default::default() } })
    }

    /// Une écriture de l'historique : d'un bloc, et sans jamais faire échouer l'appelant.
    fn write(&mut self, label: &str, run: impl FnOnce(&Connection, &mut Memory) -> Result<()>) {
        let attempt = || {
            let transaction = self.db.transaction()?;
            run(&transaction, &mut self.memory)?;
            Ok::<_, anyhow::Error>(transaction.commit()?)
        };
        if let Err(cause) = attempt() {
            eprintln!("✘ Service history: {label} failed. {cause:#}");
        }
    }

    /// Inscrit les journées tenues prévues (cf. [`PLANNED_DAYS`]) que le GTFS chargé — à l'instant
    /// `version` — n'a pas encore planifiées : celles qu'on n'a jamais vues, et toutes à chaque GTFS
    /// rechargé. Ne coûte rien d'autre que trois lectures quand il n'y a rien à faire.
    pub fn plan(&mut self, gtfs: &StaticGtfs, version: i64, now_seconds: i64) {
        self.write("planning", |db, memory| {
            if memory.gtfs_version != Some(version) {
                memory.uids.clear();
                memory.gtfs_version = Some(version);
            }

            let days = service_days(gtfs, &PLANNED_DAYS);
            let mut replanned = false;
            for day in &days {
                let planned: Option<i64> = db
                    .prepare_cached("SELECT gtfs_version FROM service_days WHERE service_date = ?")?
                    .query_row([&day.date], |row| row.get(0))
                    .optional()?;
                if planned == Some(version) {
                    continue;
                }
                plan_day(db, gtfs, day, version, now_seconds)?;
                replanned = true;
            }

            let dates: Vec<Id> = days.into_iter().map(|day| day.date).collect();
            if replanned || dates != memory.active_dates {
                memory.load_active(db, dates)?;
            }
            Ok(())
        });
    }

    /// Les véhicules que le feed publie sur une course, à ce relevé des positions, et le quai où il les
    /// situe : toutes corrections faites, comme pour les courses non honorées (cf. `observe_vehicle` de
    /// `MissedTrips`). Il n'est rattaché à la course qu'une fois parti de son terminus ; un véhicule
    /// qui y reste bien après son arrivée n'en dit rien (cf. `HISTORY_OBSERVATION_SLACK`).
    ///
    /// Un véhicule qui tombe en rade cesse d'être publié — il ne bouge plus (cf. `MovementTracker`) —,
    /// et celui qui reprend la course y paraît à son tour : chacun garde d'où à où il l'a portée. Le
    /// dernier relevé s'écrit donc à chaque arrêt, et pas seulement toutes les
    /// `HISTORY_WRITE_INTERVAL` : c'est là que se lit l'endroit de la relève.
    ///
    /// Chaque arrêt franchi se date, pour comparer le réel au théorique (cf. `record_passages`).
    pub fn observe_vehicles(&mut self, gtfs: &StaticGtfs, observations: &[VehicleObservation], now_seconds: i64) {
        self.write("vehicle observation", |db, memory| {
            for observation in observations {
                memory.observe_vehicle(db, gtfs, observation, now_seconds)?;
            }
            Ok(())
        });
    }

    /// Les courses qui annoncent un écart à l'horaire, à ce relevé des trip updates (cf.
    /// `deviates_from_schedule`). C'est un renseignement, pas une preuve qu'elle roule : seul un véhicule
    /// rattaché le dit (cf. `CourseStatus`).
    pub fn observe_realtime(&mut self, gtfs: &StaticGtfs, runs: &[ServiceRun], now_seconds: i64) {
        self.write("realtime observation", |db, memory| {
            for run in runs {
                let Some(uid) = memory.course_of(db, gtfs, run)? else { continue };
                let Some(course) = memory.active.get(&uid) else { continue };
                if course.midnight + course.departure > now_seconds {
                    continue;
                }

                let written = memory.realtime_writes.get(&uid);
                if written.is_some_and(|written| now_seconds - written < HISTORY_WRITE_INTERVAL) {
                    continue;
                }
                db.prepare_cached(
                    "UPDATE courses SET realtime_from = COALESCE(realtime_from, ?1), realtime_to = ?1 WHERE course_uid = ?2",
                )?
                .execute([now_seconds, uid])?;
                memory.realtime_writes.insert(uid, now_seconds);
            }
            Ok(())
        });
    }

    /// Les courses constatées non honorées, telles que le module les tient (cf. `MissedTrips`). Chacune
    /// se rattache par ce qu'elle était au GTFS à son constat, et non par le GTFS chargé. Un constat que
    /// le module a oublié depuis reste écrit : la course a bel et bien manqué un temps — ce qu'on a vu
    /// rouler l'emporte à la lecture (cf. `CourseStatus`).
    pub fn record_misses(&mut self, gtfs: &StaticGtfs, missed: &[ListedMissedTrip]) {
        self.write("missed trips", |db, memory| {
            for ListedMissedTrip { trip, restored_at, .. } in missed {
                let uid = memory.ensure_course(db, gtfs, &trip.date, &trip.trip_id, &trip.schedule)?;
                let Some(uid) = uid else { continue };
                let state = (trip.reason, trip.detected_at, *restored_at);
                if memory.miss_writes.get(&uid) == Some(&state) {
                    continue;
                }
                db.prepare_cached(
                    "INSERT INTO course_misses (course_uid, reason, detected_at, restored_at) VALUES (?, ?, ?, ?)
                     ON CONFLICT (course_uid) DO UPDATE SET reason = excluded.reason,
                     detected_at = excluded.detected_at, restored_at = excluded.restored_at",
                )?
                .execute((uid, reason_name(trip.reason), trip.detected_at, restored_at))?;
                memory.miss_writes.insert(uid, state);
            }
            Ok(())
        });
    }

    /// Les courses annulées par une modification, au dernier état avant leur départ : une modification
    /// saisie, retirée ou qui expire change celles qui sont à venir, jamais celles qui sont parties.
    pub fn record_cancellations(&mut self, is_cancelled: impl Fn(&str, i64) -> bool, now_seconds: i64) {
        self.write("cancellations", |db, memory| {
            for (uid, course) in &mut memory.active {
                if course.midnight + course.departure <= now_seconds {
                    continue;
                }
                let cancelled = is_cancelled(&course.trip_id, course.midnight);
                if cancelled != course.cancelled {
                    db.prepare_cached("UPDATE courses SET cancelled = ? WHERE course_uid = ?")?
                        .execute((cancelled, uid))?;
                    course.cancelled = cancelled;
                }
            }
            Ok(())
        });
    }

    /// Les journées de l'historique, AAAAMMJJ, de la plus ancienne à la plus récente.
    pub fn dates(&self) -> Result<Vec<String>> {
        list(&self.db, "SELECT service_date FROM service_days ORDER BY service_date", [], |row| row.get(0))
    }

    /// Une journée de l'historique vue d'une ligne — à défaut, de la première du réseau. `None` pour une
    /// journée qu'il n'a pas inscrite.
    pub fn day(&self, date: &str, route_id: Option<&str>, now_seconds: i64) -> Result<Option<HistoryDay>> {
        let Some(midnight) = midnight_of_day(&self.db, date)? else { return Ok(None) };

        let mut lines = list(
            &self.db,
            &format!(
                "SELECT {LINE_COLUMNS} FROM lines l WHERE l.route_id IN
                 (SELECT DISTINCT route_id FROM courses WHERE service_date = ? AND withdrawn_at IS NULL)"
            ),
            [date],
            line_row,
        )?;
        lines.sort_by(|a, b| {
            let rank = |line: &HistoryLine| line.sort_order.unwrap_or(i64::MAX);
            rank(a).cmp(&rank(b)).then_with(|| by_number(&a.name, &b.name))
        });
        let line = lines.iter().find(|line| Some(&*line.route_id) == route_id).or(lines.first());
        let Some(shown) = line.map(|line| line.route_id.clone()) else {
            return Ok(Some(HistoryDay { date: date.into(), midnight, lines, route_id: None, courses: Vec::new() }));
        };

        let names = stop_names(
            &self.db,
            "SELECT stop_id, name FROM stops WHERE stop_id IN (
             SELECT origin_stop_id FROM courses WHERE service_date = ?1
             UNION SELECT destination_stop_id FROM courses WHERE service_date = ?1
             UNION SELECT v.first_stop_id FROM course_vehicles v JOIN courses c USING (course_uid) WHERE c.service_date = ?1
             UNION SELECT v.last_stop_id FROM course_vehicles v JOIN courses c USING (course_uid) WHERE c.service_date = ?1)",
            [date],
        )?;

        // Les courses d'une ligne, et toutes celles des voitures qui la desservent ce jour-là.
        const LINE_SCOPE: &str =
            "c.service_date = ?1 AND c.withdrawn_at IS NULL AND (c.route_id = ?2 OR c.block_id IN (
             SELECT block_id FROM courses WHERE service_date = ?1 AND route_id = ?2 AND block_id IS NOT NULL
             AND withdrawn_at IS NULL))";
        let scope = (date, &*shown);

        let mut vehicles: FxHashMap<i64, Vec<VehicleRow>> = FxHashMap::default();
        let sql = format!(
            "SELECT {VEHICLE_COLUMNS} FROM course_vehicles v JOIN courses c USING (course_uid) WHERE {LINE_SCOPE}"
        );
        for row in list(&self.db, &sql, scope, vehicle_row)? {
            vehicles.entry(row.course_uid).or_default().push(row);
        }
        let sql =
            format!("SELECT {MISS_COLUMNS} FROM course_misses m JOIN courses c USING (course_uid) WHERE {LINE_SCOPE}");
        let misses: FxHashMap<i64, MissRow> =
            list(&self.db, &sql, scope, miss_row)?.into_iter().map(|row| (row.course_uid, row)).collect();

        let sql = format!("SELECT {COURSE_COLUMNS} FROM courses c WHERE {LINE_SCOPE} ORDER BY c.departure");
        let courses = list(&self.db, &sql, scope, course_row)?.into_iter().map(|row| {
            let seen = vehicles.get(&row.course_uid).map_or(&[][..], Vec::as_slice);
            let miss = misses.get(&row.course_uid);
            self.memory.describe(row, midnight, seen, miss, &names, now_seconds)
        });
        let courses = courses.collect();
        Ok(Some(HistoryDay { date: date.into(), midnight, lines, route_id: Some(shown), courses }))
    }

    /// Retire un véhicule d'une course, à la main : son affectation et ses passages s'effacent, et il n'y
    /// sera plus inscrit, même si le feed l'y publie encore — une affectation fausse que le SAE répète ne
    /// revient pas au relevé suivant. Le feed, lui, n'en est pas touché. `false` quand le véhicule n'est
    /// pas inscrit sur cette course ; une erreur d'écriture remonte à l'appelant.
    pub fn dismiss_vehicle(&mut self, course_id: i64, vehicle_id: &str, now_seconds: i64) -> Result<bool> {
        let transaction = self.db.transaction()?;
        let seen = transaction
            .execute("DELETE FROM course_vehicles WHERE course_uid = ? AND vehicle_id = ?", (course_id, vehicle_id))?;
        if seen == 0 {
            return Ok(false);
        }
        transaction
            .execute("DELETE FROM course_passages WHERE course_uid = ? AND vehicle_id = ?", (course_id, vehicle_id))?;
        transaction.execute(
            "INSERT INTO course_vehicle_dismissals (course_uid, vehicle_id, dismissed_at) VALUES (?, ?, ?)
             ON CONFLICT DO NOTHING",
            (course_id, vehicle_id, now_seconds),
        )?;
        transaction.commit()?;

        let attachment = (course_id, Id::from(vehicle_id));
        self.memory.vehicle_writes.remove(&attachment);
        self.memory.tracks.remove(&attachment);
        if let Some(present) = self.memory.live.get_mut(&course_id) {
            present.shift_remove(vehicle_id);
        }
        self.memory.dismissed.insert(attachment);
        Ok(true)
    }

    /// Une course de l'historique dans le détail ; `None` pour une course qu'il ne connaît pas.
    pub fn course(&self, gtfs: &StaticGtfs, course_id: i64, now_seconds: i64) -> Result<Option<HistoryCourseDetail>> {
        let db = &self.db;
        let sql = format!(
            "SELECT {COURSE_COLUMNS}, c.service_date, d.midnight
             FROM courses c JOIN service_days d USING (service_date) WHERE c.course_uid = ?"
        );
        let found = db
            .prepare_cached(&sql)?
            .query_row([course_id], |row| Ok((course_row(row)?, row.get(11)?, row.get(12)?)))
            .optional()?;
        let Some((row, date, midnight)): Option<(CourseRow, String, i64)> = found else { return Ok(None) };

        let line = db
            .prepare_cached(&format!("SELECT {LINE_COLUMNS} FROM lines l WHERE l.route_id = ?"))?
            .query_row([&row.route_id], line_row)
            .optional()?;
        let line = line.unwrap_or_else(|| HistoryLine {
            route_id: row.route_id.clone(),
            name: row.route_id.to_string(),
            long_name: None,
            color: None,
            text_color: None,
            sort_order: None,
        });
        let names = stop_names(
            db,
            "SELECT stop_id, name FROM stops WHERE stop_id IN (
             SELECT origin_stop_id FROM courses WHERE course_uid = ?1
             UNION SELECT destination_stop_id FROM courses WHERE course_uid = ?1
             UNION SELECT first_stop_id FROM course_vehicles WHERE course_uid = ?1
             UNION SELECT last_stop_id FROM course_vehicles WHERE course_uid = ?1
             UNION SELECT stop_id FROM course_passages WHERE course_uid = ?1
             UNION SELECT stop_id FROM course_stops WHERE course_uid = ?1)",
            [course_id],
        )?;
        let seen = list(
            db,
            &format!("SELECT {VEHICLE_COLUMNS} FROM course_vehicles v WHERE v.course_uid = ?"),
            [course_id],
            vehicle_row,
        )?;
        let miss = db
            .prepare_cached(&format!("SELECT {MISS_COLUMNS} FROM course_misses m WHERE m.course_uid = ?"))?
            .query_row([course_id], miss_row)
            .optional()?;

        // Les arrêts de la course : recopiés quand on y a vu un véhicule, et à défaut — course inscrite
        // avant qu'on les recopie —, ceux du GTFS chargé, s'il la décrit encore.
        let named = |stop_id: Id, stop_sequence: i64, scheduled: Option<i64>, passed_at: Option<i64>| {
            let stop = names.get(&stop_id).cloned();
            CoursePassage {
                stop_sequence,
                stop: stop.unwrap_or_else(|| stop_id.to_string()),
                stop_id,
                scheduled,
                passed_at,
            }
        };
        let mut stops = list(
            db,
            "SELECT stop_sequence, stop_id, scheduled FROM course_stops WHERE course_uid = ? ORDER BY stop_sequence",
            [course_id],
            |row| Ok(named(row.get(1)?, row.get(0)?, row.get(2)?, None)),
        )?;
        if stops.is_empty() {
            let schedule = gtfs.trip_stop_sequences.get(&row.trip_id);
            stops = schedule
                .iter()
                .flat_map(Schedule::iter)
                .map(|stop| {
                    let mut passage = named(stop.stop_id.clone(), stop.stop_sequence, stop.arrival, None);
                    if !names.contains_key(stop.stop_id)
                        && let Some(name) = gtfs.stop_names.get(stop.stop_id)
                    {
                        passage.stop.clone_from(name);
                    }
                    passage
                })
                .collect();
        }

        let course = self.memory.describe(row, midnight, &seen, miss.as_ref(), &names, now_seconds);

        // Chaque véhicule vu y prend la course entière : ses passages datés, et les autres arrêts sans heure.
        let mut passages: Map<Id, Vec<CoursePassage>> =
            course.vehicles.iter().map(|vehicle| (vehicle.vehicle_id.clone(), Vec::new())).collect();
        let dated = list(
            db,
            "SELECT vehicle_id, stop_sequence, stop_id, scheduled, passed_at FROM course_passages
             WHERE course_uid = ? ORDER BY vehicle_id, stop_sequence",
            [course_id],
            |row| Ok((row.get::<_, Id>(0)?, named(row.get(2)?, row.get(1)?, row.get(3)?, row.get(4)?))),
        )?;
        for (vehicle_id, passage) in dated {
            passages.entry(vehicle_id).or_default().push(passage);
        }
        for list in passages.values_mut() {
            let known: FxHashSet<i64> = list.iter().map(|passage| passage.stop_sequence).collect();
            list.extend(stops.iter().filter(|stop| !known.contains(&stop.stop_sequence)).cloned());
            list.sort_by_key(|passage| passage.stop_sequence);
        }

        Ok(Some(HistoryCourseDetail { date, midnight, line, course, passages }))
    }
}

impl Memory {
    /// Recharge en mémoire les courses des journées tenues prévues, et oublie celles qui en sont sorties.
    fn load_active(&mut self, db: &Connection, dates: Vec<Id>) -> Result<()> {
        self.active.clear();
        for date in &dates {
            let courses = list(
                db,
                "SELECT c.course_uid, c.trip_id, c.departure, c.arrival, c.cancelled, d.midnight
                 FROM courses c JOIN service_days d USING (service_date)
                 WHERE c.service_date = ? AND c.withdrawn_at IS NULL",
                [date],
                |row| {
                    let course = ActiveCourse {
                        trip_id: row.get(1)?,
                        departure: row.get(2)?,
                        arrival: row.get(3)?,
                        cancelled: row.get(4)?,
                        midnight: row.get(5)?,
                    };
                    Ok((row.get(0)?, course))
                },
            )?;
            self.active.extend(courses);
        }
        self.active_dates = dates;

        let active = &self.active;
        self.vehicle_writes.retain(|(uid, _), _| active.contains_key(uid));
        self.tracks.retain(|(uid, _), _| active.contains_key(uid));
        self.realtime_writes.retain(|uid, _| active.contains_key(uid));
        self.live.retain(|uid, _| active.contains_key(uid));
        self.miss_writes.retain(|uid, _| active.contains_key(uid));
        self.stops_written.retain(|uid| active.contains_key(uid));
        Ok(())
    }

    /// La course de l'historique que désigne une course du GTFS chargé ce jour-là : celle de même clé, et à
    /// défaut une course ajoutée — la journée inscrite ne la prévoyait pas, elle a pourtant roulé. `None`
    /// pour une course que le GTFS ne décrit pas, ou d'une journée que l'historique n'a pas inscrite.
    fn course_of(&mut self, db: &Connection, gtfs: &StaticGtfs, run: &ServiceRun) -> Result<Option<i64>> {
        let key = (run.trip_id.clone(), run.date.clone());
        if let Some(uid) = self.uids.get(&key) {
            return Ok(Some(*uid));
        }

        let Some(schedule) = schedule_of(gtfs, &run.trip_id) else { return Ok(None) };
        let uid = self.ensure_course(db, gtfs, &run.date, &run.trip_id, &schedule)?;
        if let Some(uid) = uid {
            self.uids.insert(key, uid);
        }
        Ok(uid)
    }

    /// La course de cette clé ce jour-là, ajoutée si la journée inscrite ne la connaît pas — ou rendue à la
    /// journée, si un GTFS l'en avait retirée : on la voit rouler, elle était donc bien à réaliser.
    fn ensure_course(
        &mut self,
        db: &Connection,
        gtfs: &StaticGtfs,
        date: &Id,
        trip_id: &Id,
        schedule: &MissedTripSchedule,
    ) -> Result<Option<i64>> {
        let Some(midnight) = midnight_of_day(db, date)? else { return Ok(None) };

        let found: Option<(i64, i64, i64, Option<i64>)> = db
            .prepare_cached(
                "SELECT course_uid, departure, arrival, withdrawn_at FROM courses WHERE service_date = ? AND course_key = ?",
            )?
            .query_row((date, key_of(schedule)), |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
            .optional()?;

        let (uid, departure, arrival) = match found {
            Some((uid, _, _, None)) => return Ok(Some(uid)),
            Some((uid, departure, arrival, Some(_))) => {
                db.execute("UPDATE courses SET withdrawn_at = NULL WHERE course_uid = ?", [uid])?;
                (uid, departure, arrival)
            }
            None => {
                let uid = insert_course(db, date, trip_id, schedule, true)?;
                record_line(db, gtfs, &schedule.route_id)?;
                record_stop(db, gtfs, &schedule.departure.stop_id)?;
                record_stop(db, gtfs, &schedule.arrival.stop_id)?;
                (uid, schedule.departure.time, schedule.arrival.time)
            }
        };
        if self.active_dates.contains(date) {
            let trip_id = trip_id.clone();
            self.active.insert(uid, ActiveCourse { trip_id, midnight, departure, arrival, cancelled: false });
        }
        Ok(Some(uid))
    }

    fn observe_vehicle(
        &mut self,
        db: &Connection,
        gtfs: &StaticGtfs,
        observation: &VehicleObservation,
        now_seconds: i64,
    ) -> Result<()> {
        let VehicleObservation { run, vehicle_id, stop_id, .. } = observation;
        let Some(uid) = self.course_of(db, gtfs, run)? else { return Ok(()) };
        let Some(course) = self.active.get(&uid) else { return Ok(()) };

        let departs_at = course.midnight + course.departure;
        let arrives_at = course.midnight + course.arrival;
        if now_seconds < departs_at - HISTORY_OBSERVATION_SLACK || now_seconds > arrives_at + HISTORY_OBSERVATION_SLACK
        {
            return Ok(());
        }

        // Retiré à la main de cette course : il n'y est plus inscrit, quoi qu'en dise le feed.
        let attachment = (uid, vehicle_id.clone());
        if self.dismissed.contains(&attachment) {
            return Ok(());
        }

        // Ses passages se suivent dès le terminus — c'est là que se date son départ —, mais il n'est
        // rattaché à la course qu'une fois parti : situé au-delà du premier arrêt, ou, faute de le
        // situer, sur une position relevée passé l'heure de départ. Celui qui l'attend à quai ne l'a pas
        // encore prise ; celui que le feed garde en attendant son départ (cf. `DEPARTURE_GRACE`) sur une
        // position figée d'avant l'heure non plus : 4001 F7, le 2026-12-11, figé dès 09:26 au terminus,
        // était sans cela « vu » sur la course de 09:55 jusqu'à ce que le feed le lâche à 10:05.
        let schedule = gtfs.trip_stop_sequences.get(&run.trip_id);
        if let Some(stops) = schedule {
            self.record_passages(db, gtfs, uid, observation, stops, now_seconds)?;
        }
        let first = schedule.and_then(|stops| stops.first()).map(|stop| stop.stop_sequence);
        let left_terminus = match observation.stop_sequence.zip(first) {
            Some((stop_sequence, first)) => stop_sequence > first,
            None => observation.timestamp.unwrap_or(now_seconds).min(now_seconds) >= departs_at,
        };
        if !left_terminus {
            return Ok(());
        }

        // Revu après plus d'une fenêtre d'absence, il repart d'une nouvelle présence : c'est ce qui
        // départage, pendant une relève, celui qui arrive de celui qui reste en rade.
        let present = self.live.entry(uid).or_default();
        let previous = present.get(vehicle_id).filter(|previous| now_seconds - previous.at <= HISTORY_LIVE_WINDOW);
        let since = previous.map_or(now_seconds, |previous| previous.since);
        present.insert(vehicle_id.clone(), Presence { since, at: now_seconds });

        let written = self.vehicle_writes.get(&attachment);
        if written.is_some_and(|written| {
            written.stop_id == *stop_id
                && now_seconds - written.at < HISTORY_WRITE_INTERVAL
                && !(written.at < departs_at && now_seconds >= departs_at)
        }) {
            return Ok(());
        }
        // Le premier quai n'est retenu qu'à la première écriture, et c'est l'arrêt de référence de ce
        // relevé (cf. reference_stop_of) : l'heure affichée est celle de cette première détection. Un métro
        // figé par le SAE à Boulingrin et retrouvé à Gare-Rue Verte y est vu pour la première fois, pas
        // à Boulingrin — sauf à se mettre à jour avant d'atteindre Beauvoisine.
        let first_stop_id = reference_stop_of(observation, schedule);
        db.prepare_cached(
            "INSERT INTO course_vehicles (course_uid, vehicle_id, first_seen_at, last_seen_at, first_stop_id, last_stop_id)
             VALUES (?1, ?2, ?3, ?3, ?4, ?5)
             ON CONFLICT (course_uid, vehicle_id) DO UPDATE SET last_seen_at = MAX(last_seen_at, excluded.last_seen_at),
             first_stop_id = COALESCE(first_stop_id, excluded.first_stop_id),
             last_stop_id = COALESCE(excluded.last_stop_id, last_stop_id)",
        )?
        .execute((uid, vehicle_id, now_seconds, &first_stop_id, stop_id))?;
        if let Some(first_stop_id) = first_stop_id.as_ref().filter(|first| Some(*first) != stop_id.as_ref()) {
            record_stop(db, gtfs, first_stop_id)?;
        }
        let last_written = written.and_then(|written| written.stop_id.as_ref());
        if let Some(stop_id) = stop_id.as_ref().filter(|stop_id| Some(*stop_id) != last_written) {
            record_stop(db, gtfs, stop_id)?;
        }
        self.vehicle_writes.insert(attachment, VehicleWrite { at: now_seconds, stop_id: stop_id.clone() });
        Ok(())
    }

    /// Date les arrêts de la course que le véhicule a franchis depuis le relevé précédent : ceux qui
    /// précèdent l'arrêt où on le situe maintenant, et celui-ci s'il y est arrêté — à l'instant de sa
    /// position, et non à celui du flux. Un arrêt où il était arrêté se date ainsi à son arrivée, et celui
    /// qu'il quitte, à son départ ; son premier arrêt ne se date qu'au départ, et non à son arrivée au
    /// terminus, où il patiente.
    ///
    /// Rien ne se date sans suivi continu : au premier relevé — le véhicule qui reprend une course en cours
    /// n'a pas franchi les arrêts d'avant —, ni quand on l'a perdu de vue plus de `HISTORY_PASSAGE_GAP`.
    /// Le départ d'un arrêt où il était arrêté se date toujours, si longtemps qu'il y soit resté : sa position
    /// n'avance pas pendant qu'il patiente. Plusieurs arrêts franchis d'un coup, eux, ne se datent que si sa
    /// position avançait encore — le SAE fige des véhicules qui roulent, et la reprise les daterait tous de
    /// l'instant où il les relâche —, et pas plus de `HISTORY_PASSAGE_JUMP` à la fois. Un passage déjà
    /// daté ne se redate pas.
    fn record_passages(
        &mut self,
        db: &Connection,
        gtfs: &StaticGtfs,
        uid: i64,
        observation: &VehicleObservation,
        stops: Schedule,
        now_seconds: i64,
    ) -> Result<()> {
        if self.stops_written.insert(uid) {
            record_course_stops(db, gtfs, uid, stops)?;
        }
        let VehicleObservation { vehicle_id, stopped_at, .. } = observation;
        let Some(stop_sequence) = observation.stop_sequence else { return Ok(()) };

        let at = observation.timestamp.unwrap_or(now_seconds).min(now_seconds);
        let key = (uid, vehicle_id.clone());
        let track = self.tracks.get(&key).copied();
        let still_stopped = track.is_some_and(|track| track.stopped && track.sequence == stop_sequence);
        let next = Track {
            sequence: track.map_or(stop_sequence, |track| track.sequence.max(stop_sequence)),
            stopped: *stopped_at || still_stopped,
            at,
            seen_at: now_seconds,
        };
        self.tracks.insert(key, next);

        let mut dated: Vec<TripStop> = Vec::new();
        if let Some(track) = track.filter(|track| now_seconds - track.seen_at <= HISTORY_PASSAGE_GAP) {
            let crossed = |stop: &TripStop| stop.stop_sequence >= track.sequence && stop.stop_sequence < stop_sequence;
            dated.extend(stops.iter().filter(crossed));
            let left_dwell = track.stopped && dated.len() == 1 && dated[0].stop_sequence == track.sequence;
            let moving = at - track.at <= HISTORY_PASSAGE_GAP && dated.len() as i64 <= HISTORY_PASSAGE_JUMP;
            if !left_dwell && !moving {
                dated.clear();
            }
        }
        if *stopped_at && stops.first().is_some_and(|first| first.stop_sequence != stop_sequence) {
            dated.extend(stops.iter().filter(|stop| stop.stop_sequence == stop_sequence));
        }

        for stop in dated {
            db.prepare_cached(
                "INSERT INTO course_passages (course_uid, vehicle_id, stop_sequence, stop_id, scheduled, passed_at)
                 VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
            )?
            .execute((uid, vehicle_id, stop.stop_sequence, stop.stop_id, stop.arrival, at))?;
            record_stop(db, gtfs, stop.stop_id)?;
        }
        Ok(())
    }

    /// Ce que la course est devenue, d'après ce que l'historique en sait (cf. `CourseStatus`).
    fn describe(
        &self,
        row: CourseRow,
        midnight: i64,
        seen: &[VehicleRow],
        miss: Option<&MissRow>,
        names: &FxHashMap<Id, String>,
        now_seconds: i64,
    ) -> HistoryCourse {
        let departs_at = midnight + row.departure;
        let arrives_at = midnight + row.arrival;
        let cancellation = if row.cancelled {
            Some(CourseCancellation::Modification)
        } else {
            miss.map(|miss| CourseCancellation::Missed {
                reason: miss.reason,
                detected_at: miss.detected_at,
                restored_at: miss.restored_at,
            })
        };
        let stop_name = |stop_id: &Id| names.get(stop_id).cloned().unwrap_or_else(|| stop_id.to_string());

        // Dans l'ordre où ils l'ont prise une fois partie : un véhicule qui en relaie un autre tombé en
        // rade vient après lui. Ceux qui ne l'ont qu'attendue à son terminus passent devant.
        let mut legs: Vec<CourseVehicle> = seen
            .iter()
            .map(|vehicle| CourseVehicle {
                vehicle_id: vehicle.vehicle_id.clone(),
                first_seen_at: vehicle.first_seen_at,
                last_seen_at: vehicle.last_seen_at,
                first_stop: vehicle.first_stop_id.as_ref().map(stop_name),
                last_stop: vehicle.last_stop_id.as_ref().map(stop_name),
                rode: vehicle.last_seen_at >= departs_at,
            })
            .collect();
        legs.sort_by_key(|leg| (leg.rode, leg.first_seen_at.max(departs_at), leg.last_seen_at));

        // Celui qu'on voit sur la course en ce moment ; deux le temps d'une relève, et c'est alors celui
        // qui vient d'arriver qui la porte — l'autre est en rade.
        let present = self.live.get(&row.course_uid).into_iter().flatten();
        let live_vehicle = present
            .filter(|(_, presence)| now_seconds - presence.at <= HISTORY_LIVE_WINDOW)
            .min_by_key(|(_, presence)| Reverse(presence.since))
            .map(|(vehicle_id, _)| vehicle_id.clone());
        let departed = departs_at <= now_seconds;

        // Ceux qui l'ont portée une fois partie, et jusqu'où : un véhicule vu en route vers son terminus,
        // ou à quai, l'a menée à son terme.
        let riders = || seen.iter().filter(|vehicle| vehicle.last_seen_at >= departs_at);
        let last_rider = legs.last().filter(|leg| leg.rode).map(|leg| leg.vehicle_id.clone());
        let last_ridden_at = riders().map(|vehicle| vehicle.last_seen_at).max();
        let reached_terminus = riders().any(|vehicle| vehicle.last_stop_id.as_ref() == Some(&row.destination_stop_id));
        // Un constat d'orpheline tient tant qu'aucun véhicule n'y a été vu depuis ; l'exploitant qui la
        // rétablit le lève.
        let miss_active = miss.is_some_and(|miss| {
            miss.restored_at.is_none() && last_ridden_at.is_none_or(|ridden_at| miss.detected_at > ridden_at)
        });

        let (status, vehicle_id) = if departed && live_vehicle.is_some() {
            (CourseStatus::Running, live_vehicle)
        } else if last_rider.is_some() && !miss_active && (reached_terminus || now_seconds >= arrives_at) {
            // Celui qui l'a menée à son terme.
            (CourseStatus::Done, last_rider)
        } else if miss_active || (row.cancelled && last_rider.is_none()) {
            (CourseStatus::Cancelled, None)
        } else if !departed {
            // Parti en avance de son terminus, il la porte déjà.
            (CourseStatus::Planned, live_vehicle)
        } else {
            // Celui qui la portait, perdu de vue depuis.
            (CourseStatus::Unobserved, last_rider)
        };

        HistoryCourse {
            course_id: row.course_uid,
            origin: stop_name(&row.origin_stop_id),
            destination: stop_name(&row.destination_stop_id),
            trip_id: row.trip_id,
            route_id: row.route_id,
            direction_id: row.direction_id,
            block_id: row.block_id,
            departure: row.departure,
            arrival: row.arrival,
            status,
            vehicle_id,
            vehicles: legs,
            cancellation,
            realtime_seen: row.realtime_from.is_some(),
        }
    }
}

/// Inscrit la journée telle que le GTFS chargé la prévoit. Une journée encore jamais inscrite l'est
/// tout entière, courses parties comprises — c'est ce qui était prévu, même si on ne les a pas vues
/// partir. Il en va de même d'une journée inscrite vide : le GTFS d'alors ne la couvrait pas — il
/// commençait au lendemain, ou était échu —, et elle n'a rien à protéger. Sinon, seul l'avenir se
/// réécrit : les courses qui ne sont pas parties prennent ce que le GTFS en dit, s'y ajoutent ou s'en
/// retirent.
fn plan_day(db: &Connection, gtfs: &StaticGtfs, day: &ServiceDay, version: i64, now_seconds: i64) -> Result<()> {
    db.execute(
        "INSERT INTO service_days (service_date, midnight, gtfs_version, planned_at) VALUES (?, ?, ?, ?)
         ON CONFLICT (service_date) DO UPDATE SET gtfs_version = excluded.gtfs_version, planned_at = excluded.planned_at",
        (&day.date, day.midnight, version, now_seconds),
    )?;

    struct Prior {
        uid: i64,
        departure: i64,
        withdrawn: bool,
    }
    let existing: Map<String, Prior> = list(
        db,
        "SELECT course_uid, course_key, departure, withdrawn_at IS NOT NULL FROM courses WHERE service_date = ?",
        [&day.date],
        |row| Ok((row.get(1)?, Prior { uid: row.get(0)?, departure: row.get(2)?, withdrawn: row.get(3)? })),
    )?
    .into_iter()
    .collect();
    let fresh = existing.is_empty();
    let departed = |departure: i64| day.midnight + departure <= now_seconds;
    let mut planned: FxHashSet<String> = FxHashSet::default();
    let mut routes: Set<Id> = Set::default();
    let mut stops: Set<Id> = Set::default();

    for trip_id in day.services.iter().filter_map(|service_id| gtfs.service_trips.get(service_id)).flatten() {
        let Some(schedule) = schedule_of(gtfs, trip_id) else { continue };
        let key = key_of(&schedule);
        // Deux services du jour qui décrivent la même course : elle n'est à réaliser qu'une fois.
        if planned.contains(&key) {
            continue;
        }

        match existing.get(&key) {
            None => {
                if fresh || !departed(schedule.departure.time) {
                    insert_course(db, &day.date, trip_id, &schedule, false)?;
                }
            }
            Some(prior) if !departed(prior.departure) => {
                // Une course qui n'est pas partie prend ce que le GTFS rechargé en dit ; rien ne s'écrit s'il n'en
                // dit rien de neuf.
                db.prepare_cached(
                    "UPDATE courses SET trip_id = ?1, block_id = ?2, destination_stop_id = ?3, arrival = ?4, withdrawn_at = NULL
                     WHERE course_uid = ?5 AND (trip_id IS NOT ?1 OR block_id IS NOT ?2 OR destination_stop_id IS NOT ?3
                     OR arrival IS NOT ?4 OR withdrawn_at IS NOT NULL)",
                )?
                .execute((trip_id, &schedule.block_id, &schedule.arrival.stop_id, schedule.arrival.time, prior.uid))?;
            }
            Some(_) => {}
        }

        planned.insert(key);
        routes.insert(schedule.route_id);
        stops.insert(schedule.departure.stop_id);
        stops.insert(schedule.arrival.stop_id);
    }

    // Ce que le GTFS ne prévoit plus et qui n'est pas parti n'est plus à réaliser.
    for (key, prior) in &existing {
        if !planned.contains(key) && !prior.withdrawn && !departed(prior.departure) {
            db.prepare_cached("UPDATE courses SET withdrawn_at = ? WHERE course_uid = ?")?
                .execute([now_seconds, prior.uid])?;
        }
    }

    for route_id in &routes {
        record_line(db, gtfs, route_id)?;
    }
    for stop_id in &stops {
        record_stop(db, gtfs, stop_id)?;
    }
    Ok(())
}

/// Inscrit une course d'après ce qu'en dit `schedule` ; rend son identifiant.
fn insert_course(db: &Connection, date: &Id, trip_id: &Id, schedule: &MissedTripSchedule, added: bool) -> Result<i64> {
    db.prepare_cached(
        "INSERT INTO courses (service_date, course_key, trip_id, route_id, direction_id, block_id, origin_stop_id,
         destination_stop_id, departure, arrival, added) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )?
    .execute(params![
        date,
        key_of(schedule),
        trip_id,
        schedule.route_id,
        schedule.direction_id,
        schedule.block_id,
        schedule.departure.stop_id,
        schedule.arrival.stop_id,
        schedule.departure.time,
        schedule.arrival.time,
        added,
    ])?;
    Ok(db.last_insert_rowid())
}

/// Le nom et les couleurs de la ligne, tels que le GTFS chargé les donne.
fn record_line(db: &Connection, gtfs: &StaticGtfs, route_id: &Id) -> Result<()> {
    let colors = gtfs.route_colors.get(route_id);
    db.prepare_cached(
        "INSERT INTO lines (route_id, name, long_name, color, text_color, sort_order) VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (route_id) DO UPDATE SET name = excluded.name, long_name = excluded.long_name,
         color = excluded.color, text_color = excluded.text_color, sort_order = excluded.sort_order",
    )?
    .execute((
        route_id,
        gtfs.route_names.get(route_id).map_or(local_id(route_id), String::as_str),
        gtfs.route_long_names.get(route_id),
        colors.map(|colors| &colors.color),
        colors.map(|colors| &colors.text_color),
        gtfs.route_sort_orders.get(route_id),
    ))?;
    Ok(())
}

fn record_stop(db: &Connection, gtfs: &StaticGtfs, stop_id: &Id) -> Result<()> {
    if let Some(name) = gtfs.stop_names.get(stop_id) {
        db.prepare_cached(
            "INSERT INTO stops (stop_id, name) VALUES (?, ?) ON CONFLICT (stop_id) DO UPDATE SET name = excluded.name",
        )?
        .execute((stop_id, name))?;
    }
    Ok(())
}

/// Recopie les arrêts de la course et leur heure théorique, la première fois qu'on y voit un véhicule :
/// la fenêtre de la course les montre tous, datés ou non. Un GTFS rechargé depuis n'y change rien.
fn record_course_stops(db: &Connection, gtfs: &StaticGtfs, uid: i64, stops: Schedule) -> Result<()> {
    for stop in stops.iter() {
        db.prepare_cached(
            "INSERT INTO course_stops (course_uid, stop_sequence, stop_id, scheduled) VALUES (?, ?, ?, ?)
             ON CONFLICT DO NOTHING",
        )?
        .execute((uid, stop.stop_sequence, stop.stop_id, stop.arrival))?;
        record_stop(db, gtfs, stop.stop_id)?;
    }
    Ok(())
}

fn midnight_of_day(db: &Connection, date: &str) -> Result<Option<i64>> {
    let mut statement = db.prepare_cached("SELECT midnight FROM service_days WHERE service_date = ?")?;
    Ok(statement.query_row([date], |row| row.get(0)).optional()?)
}

fn stop_names(db: &Connection, sql: &str, scope: impl rusqlite::Params) -> Result<FxHashMap<Id, String>> {
    Ok(list(db, sql, scope, |row| Ok((row.get(0)?, row.get(1)?)))?.into_iter().collect())
}

fn list<T>(
    db: &Connection,
    sql: &str,
    scope: impl rusqlite::Params,
    read: impl FnMut(&Row) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    Ok(db.prepare_cached(sql)?.query_map(scope, read)?.collect::<rusqlite::Result<_>>()?)
}

/// L'arrêt de référence d'un relevé : celui où le véhicule est arrêté (`STOPPED_AT`), sinon celui qui
/// précède, dans la course, l'arrêt vers lequel il roule — le dernier qu'il a laissé derrière lui. Faute de
/// rang dans la course (arrêt de substitution) ou d'arrêt qui précède, le quai où on le situe.
fn reference_stop_of(observation: &VehicleObservation, schedule: Option<Schedule>) -> Option<Id> {
    let VehicleObservation { stop_id, stop_sequence, stopped_at, .. } = observation;
    let Some(stop_sequence) = stop_sequence.filter(|_| !stopped_at) else { return stop_id.clone() };
    let previous = schedule.and_then(|stops| {
        let index = stops.iter().position(|stop| stop.stop_sequence == stop_sequence)?;
        stops.get(index.checked_sub(1)?)
    });
    previous.map(|stop| stop.stop_id.clone()).or_else(|| stop_id.clone())
}

/// La clé d'une course d'un GTFS à l'autre (cf. `course_key`).
fn key_of(schedule: &MissedTripSchedule) -> String {
    course_key(&schedule.route_id, schedule.direction_id, &schedule.departure.stop_id, schedule.departure.time)
}

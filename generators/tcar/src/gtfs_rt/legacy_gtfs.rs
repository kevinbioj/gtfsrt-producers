use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Result, ensure};
use gtfsrt_common::gtfs_rt::{StopTimeUpdate, TripDescriptor, TripUpdate};
use gtfsrt_disruptions::gtfs_rt::gtfs_files::{ArrivalTimes, Arrivals, GtfsArchive, read_stop_times};
use gtfsrt_disruptions::gtfs_rt::static_gtfs::StaticGtfs;
use gtfsrt_disruptions::utils::collections::Id;
use gtfsrt_disruptions::utils::geometry::{Coordinates, haversine};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::config::LEGACY_TERMINUS_TOLERANCE;
use crate::network::{HOME_NETWORK, network_of};

/// Ce que le GTFS de l'ancien GTFS-RT dit d'une course — juste de quoi la reconnaître dans le GTFS
/// publié : sa ligne, son sens, ses horaires de passage et ses deux terminus.
///
/// Les quais n'y sont pas comparables d'un GTFS à l'autre (« 201887 » d'un côté, « TCAR:RONCE1 » de
/// l'autre) : seules leurs coordonnées le sont.
#[derive(Clone, Copy)]
pub struct LegacyTrip<'a> {
    /// Ligne préfixée comme le GTFS publié (« TCAR:01 »).
    pub route_id: &'a str,
    pub direction_id: i64,
    /// Arrivées théoriques, arrêt après arrêt.
    arrivals: Arrivals<'a>,
    /// Rangs des arrêts, dans le même ordre que `arrivals`.
    stop_sequences: &'a [i32],
    origin: Option<Coordinates>,
    destination: Option<Coordinates>,
}

struct LegacyMeta {
    route_id: Id,
    direction_id: i64,
    /// Son rang dans `LegacyTrips.arrivals`.
    rank: u32,
    /// Rangs de ses arrêts, partagés par toutes les courses numérotées de même.
    stop_sequences: Arc<[i32]>,
    origin: Option<Coordinates>,
    destination: Option<Coordinates>,
}

/// Les courses de l'ancien GTFS, celles du moins qui ont un horaire.
#[derive(Default)]
pub struct LegacyTrips {
    trips: FxHashMap<Id, LegacyMeta>,
    arrivals: ArrivalTimes,
    /// `stop_code` → coordonnées de l'arrêt : c'est par lui que l'ancien GTFS-RT désigne ses arrêts.
    stop_codes: FxHashMap<String, Coordinates>,
}

impl LegacyTrips {
    pub fn len(&self) -> usize {
        self.trips.len()
    }

    pub fn is_empty(&self) -> bool {
        self.trips.is_empty()
    }

    pub fn contains(&self, trip_id: &str) -> bool {
        self.trips.contains_key(trip_id)
    }

    fn get(&self, trip_id: &str) -> Option<LegacyTrip<'_>> {
        let trip = self.trips.get(trip_id)?;
        Some(LegacyTrip {
            route_id: &trip.route_id,
            direction_id: trip.direction_id,
            origin: trip.origin,
            destination: trip.destination,
            arrivals: self.arrivals.get(trip.rank as usize),
            stop_sequences: &trip.stop_sequences,
        })
    }
}

/// Le GTFS dont l'ancien GTFS-RT tire ses identifiants de course, rapproché du GTFS publié. Ce ne sont
/// pas les mêmes : les deux sont régénérés chacun de leur côté, et rien ne garantit qu'un même
/// `trip_id` y désigne la même course (cf. [`LegacyMatcher::match_trip`]).
///
/// Les rapprochements déjà tranchés valent pour ce couple de versions : il se rebâtit dès que l'un des
/// deux GTFS change.
pub struct LegacyMatcher {
    trips: Arc<LegacyTrips>,
    gtfs: Arc<StaticGtfs>,
    /// Ligne, sens, départ et arrivée → courses TCAR publiées ; bâti à la première course sans homonyme.
    by_slot: OnceLock<FxHashMap<Slot, Vec<Id>>>,
    results: Mutex<FxHashMap<String, Option<Id>>>,
}

/// Ligne, sens, départ et arrivée.
type Slot = (String, i64, Option<i64>, Option<i64>);

impl LegacyMatcher {
    pub fn new(trips: Arc<LegacyTrips>, gtfs: Arc<StaticGtfs>) -> Self {
        Self { trips, gtfs, by_slot: OnceLock::new(), results: Mutex::default() }
    }

    pub fn trips(&self) -> &Arc<LegacyTrips> {
        &self.trips
    }

    /// La course du GTFS publié qui correspond à celle qu'annonce l'ancien GTFS-RT sous `trip_id` (son
    /// identifiant brut, sans préfixe), ou `None` si aucune ne lui correspond.
    ///
    /// Les deux GTFS partagent d'ordinaire leurs identifiants, mais ils sont régénérés chacun de leur
    /// côté : un même `trip_id` peut y désigner deux courses différentes, et l'annonce injecterait alors
    /// un véhicule sur une course qu'il n'assure pas. On vérifie donc, dans cet ordre :
    ///
    ///  1. que la course homonyme du GTFS publié est bien la même — même ligne, même sens, mêmes
    ///     horaires de passage ;
    ///  2. à défaut, on cherche dans le GTFS publié une course qui partage ces trois choses ;
    ///  3. à défaut encore — une course retouchée d'une minute en cours de route —, une course de même
    ///     ligne et même sens qui part et arrive aux mêmes heures, depuis et vers les mêmes terminus (à
    ///     `LEGACY_TERMINUS_TOLERANCE` près).
    ///
    /// Plusieurs courses publiées peuvent convenir : ce sont les versions d'une même course, une par
    /// service (cf. `course_versions`). N'importe laquelle fait l'affaire, la journée de service tranche
    /// ensuite (cf. `resolve_nearest_run`).
    ///
    /// Une course que le GTFS de l'ancien flux ne connaît pas n'est pas vérifiable : `None` aussi.
    /// L'appelant décide alors quoi faire de l'identifiant brut.
    pub fn match_trip(&self, trip_id: &str) -> Option<Id> {
        let legacy = self.trips.get(trip_id)?;
        let mut results = self.results.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = results.get(trip_id) {
            return cached.clone();
        }

        let homonym = format!("{HOME_NETWORK}:{trip_id}");
        let matched = if same_schedule(&self.gtfs, &homonym, &legacy) {
            Some(Id::from(homonym))
        } else {
            let by_slot = self.by_slot.get_or_init(|| index_slots(&self.gtfs));
            let slot =
                (legacy.route_id.to_owned(), legacy.direction_id, legacy.arrivals.first(), legacy.arrivals.last());
            let candidates = by_slot.get(&slot).map_or(&[][..], Vec::as_slice);
            let matched = candidates
                .iter()
                .find(|candidate| same_schedule(&self.gtfs, candidate, &legacy))
                .or_else(|| candidates.iter().find(|candidate| same_termini(&self.gtfs, candidate, &legacy)))
                .cloned();
            match &matched {
                Some(matched) if **matched == *homonym => {}
                Some(matched) => eprintln!("\t⚠ Legacy trip {trip_id} matched to {matched}."),
                None => {
                    eprintln!("\t⚠ Legacy trip {trip_id} has no counterpart in the published GTFS, kept as is.")
                }
            }
            matched
        };

        results.insert(trip_id.to_owned(), matched.clone());
        matched
    }

    /// Un trip update de l'ancien GTFS-RT, rapporté au GTFS publié, ou `None` lorsque sa course n'y a
    /// pas d'équivalent (cf. `match_trip`) ou qu'aucun de ses arrêts ne s'y reporte.
    ///
    /// Ses arrêts portent le `stop_code` de l'ancien GTFS, que rien ne relie au GTFS publié : seul leur
    /// rang compte. La course publiée qui lui correspond dessert les mêmes arrêts aux mêmes heures, le
    /// même arrêt est donc à la même place dans l'une et l'autre. Une course rapprochée sur ses seuls
    /// terminus n'a pas forcément autant d'arrêts : la place n'y dit plus rien, et elle est écartée.
    pub fn trip_update(&self, trip_update: &TripUpdate) -> Option<TripUpdate> {
        let legacy_id = trip_update.trip.as_ref()?.trip_id.as_deref().filter(|id| !id.is_empty())?;
        let legacy = self.trips.get(legacy_id)?;

        let trip_id = self.match_trip(legacy_id)?;
        let schedule = self.gtfs.trip_stop_sequences.get(&trip_id)?;
        if schedule.len() != legacy.stop_sequences.len() {
            return None;
        }

        let stop_time_update: Vec<StopTimeUpdate> = trip_update
            .stop_time_update
            .iter()
            .filter_map(|update| {
                // Un rang que la source tait vaut 0, sa valeur par défaut.
                let sequence = i64::from(update.stop_sequence.unwrap_or(0));
                let position = legacy.stop_sequences.iter().position(|known| i64::from(*known) == sequence)?;
                let stop = schedule.get(position)?;
                Some(StopTimeUpdate {
                    stop_sequence: Some(stop.stop_sequence as u32),
                    stop_id: Some(stop.stop_id.to_string()),
                    ..update.clone()
                })
            })
            .collect();
        if stop_time_update.is_empty() {
            return None;
        }

        Some(TripUpdate {
            trip: Some(TripDescriptor {
                trip_id: Some(trip_id.to_string()),
                route_id: Some(legacy.route_id.to_owned()),
                direction_id: Some(legacy.direction_id as u32),
                ..Default::default()
            }),
            stop_time_update,
            timestamp: trip_update.timestamp,
            ..Default::default()
        })
    }

    /// La course publiée sous laquelle relayer celle qu'une ligne de `LEGACY_RELAYED_LINES` annonce : son
    /// équivalent, arrêt pour arrêt (cf. `match_trip`), sinon elle-même. Si le GTFS publié donne déjà son
    /// identifiant à une autre course, elle en prend un à elle, pour ne pas passer pour celle-là.
    pub fn relayed_trip_id(&self, legacy_id: &str) -> Id {
        if let Some(matched) = self.counterpart(legacy_id) {
            return matched;
        }
        let homonym = format!("{HOME_NETWORK}:{legacy_id}");
        let taken = self.trips.contains(legacy_id) && self.gtfs.trips.contains_key(homonym.as_str());
        if taken { format!("{HOME_NETWORK}:NEW-{legacy_id}").into() } else { homonym.into() }
    }

    /// L'équivalent publié de la course, à condition qu'elle ait autant d'arrêts : le rang les y situe alors.
    fn counterpart(&self, legacy_id: &str) -> Option<Id> {
        let stops = self.trips.get(legacy_id)?.stop_sequences.len();
        let matched = self.match_trip(legacy_id)?;
        let schedule = self.gtfs.trip_stop_sequences.get(&matched)?;
        (schedule.len() == stops).then_some(matched)
    }

    /// Un trip update d'une ligne relayée. À la différence de `trip_update`, une course sans équivalent au
    /// GTFS publié n'est pas écartée : ses arrêts se retrouvent alors par leur emplacement (cf.
    /// `relayed_stop`). `None` si aucun ne s'y retrouve.
    pub fn relayed_trip_update(&self, route_id: &str, trip_update: &TripUpdate) -> Option<TripUpdate> {
        if let Some(converted) = self.trip_update(trip_update) {
            return Some(converted);
        }
        let trip = trip_update.trip.as_ref()?;
        let legacy_id = trip.trip_id.as_deref().filter(|id| !id.is_empty())?;
        let direction_id =
            self.trips.get(legacy_id).map_or(trip.direction_id.unwrap_or(0).into(), |legacy| legacy.direction_id);
        let stops = trip_update.stop_time_update.iter().filter_map(|update| {
            let stop_id = self.stop_near(route_id, direction_id, update.stop_id.as_deref()?)?;
            Some(StopTimeUpdate { stop_id: Some(stop_id.to_string()), ..update.clone() })
        });
        let stop_time_update: Vec<StopTimeUpdate> = stops.collect();
        if stop_time_update.is_empty() {
            return None;
        }

        Some(TripUpdate {
            trip: Some(TripDescriptor {
                trip_id: Some(self.relayed_trip_id(legacy_id).to_string()),
                route_id: Some(route_id.to_owned()),
                direction_id: Some(direction_id as u32),
                start_time: trip.start_time.clone(),
                ..Default::default()
            }),
            stop_time_update,
            timestamp: trip_update.timestamp,
            ..Default::default()
        })
    }

    /// Le rang et le quai publiés de l'arrêt où une ligne relayée situe un véhicule : par son rang sur la
    /// course équivalente, sinon par son emplacement.
    pub fn relayed_stop(
        &self,
        (route_id, direction_id): (&str, i64),
        legacy_id: Option<&str>,
        sequence: Option<u32>,
        stop_code: Option<&str>,
    ) -> Option<(Option<u32>, Id)> {
        let ranked = legacy_id.and_then(|legacy_id| {
            let matched = self.counterpart(legacy_id)?;
            let known = self.trips.get(legacy_id)?.stop_sequences;
            let position = known.iter().position(|known| i64::from(*known) == i64::from(sequence.unwrap_or(0)))?;
            let stop = self.gtfs.trip_stop_sequences.get(&matched)?.get(position)?;
            Some((Some(stop.stop_sequence as u32), stop.stop_id.clone()))
        });
        ranked.or_else(|| Some((sequence, self.stop_near(route_id, direction_id, stop_code?)?)))
    }

    /// Le quai de la ligne et du sens qui se trouve là où l'ancien GTFS place cet arrêt, à
    /// `LEGACY_TERMINUS_TOLERANCE` près.
    fn stop_near(&self, route_id: &str, direction_id: i64, stop_code: &str) -> Option<Id> {
        let at = *self.trips.stop_codes.get(stop_code)?;
        let served = self.gtfs.route_stop_sequences.get(route_id)?.get(&direction_id)?;
        served
            .iter()
            .flat_map(|sequence| sequence.iter())
            .filter_map(|stop| Some((haversine(*self.gtfs.stop_coordinates.get(&stop.stop_id)?, at), &stop.stop_id)))
            .filter(|(distance, _)| *distance <= LEGACY_TERMINUS_TOLERANCE)
            .min_by(|(left, _), (right, _)| left.total_cmp(right))
            .map(|(_, stop_id)| stop_id.clone())
    }
}

// ---

fn index_slots(gtfs: &StaticGtfs) -> FxHashMap<Slot, Vec<Id>> {
    let mut by_slot: FxHashMap<Slot, Vec<Id>> = FxHashMap::default();
    for (trip_id, meta) in &gtfs.trips {
        if network_of(trip_id) != HOME_NETWORK {
            continue;
        }
        let Some(schedule) = gtfs.trip_stop_sequences.get(trip_id) else { continue };
        let first = schedule.first().and_then(|stop| stop.arrival);
        let last = schedule.last().and_then(|stop| stop.arrival);
        by_slot.entry((meta.route_id.to_string(), meta.direction_id, first, last)).or_default().push(trip_id.clone());
    }
    by_slot
}

/// Vrai si la course publiée est de la même ligne et du même sens, et passe aux mêmes heures.
fn same_schedule(gtfs: &StaticGtfs, trip_id: &str, legacy: &LegacyTrip) -> bool {
    gtfs.trips
        .get(trip_id)
        .is_some_and(|meta| *meta.route_id == *legacy.route_id && meta.direction_id == legacy.direction_id)
        && gtfs
            .trip_stop_sequences
            .get(trip_id)
            .is_some_and(|schedule| schedule.arrivals().iter().eq(legacy.arrivals.iter()))
}

/// Vrai si la course publiée part et arrive aux mêmes endroits que celle de l'ancien GTFS.
fn same_termini(gtfs: &StaticGtfs, trip_id: &str, legacy: &LegacyTrip) -> bool {
    let Some(schedule) = gtfs.trip_stop_sequences.get(trip_id) else { return false };
    let near = |stop_id: Option<&Id>, legacy: Option<Coordinates>| {
        stop_id
            .and_then(|stop_id| gtfs.stop_coordinates.get(stop_id))
            .zip(legacy)
            .is_some_and(|(published, legacy)| haversine(*published, legacy) <= LEGACY_TERMINUS_TOLERANCE)
    };
    near(schedule.stop_ids().first(), legacy.origin) && near(schedule.stop_ids().last(), legacy.destination)
}

/// Lit l'archive de l'ancien GTFS.
pub fn read_legacy_gtfs(mut archive: GtfsArchive) -> Result<LegacyTrips> {
    let mut coordinates: FxHashMap<String, Coordinates> = FxHashMap::default();
    let mut rows = archive.scan("stops.txt")?;
    ensure!(!rows.is_empty(), "stops.txt is missing");
    let (id, latitude, longitude) = (rows.column("stop_id"), rows.column("stop_lat"), rows.column("stop_lon"));
    let code = rows.column("stop_code");
    let mut stop_codes: FxHashMap<String, Coordinates> = FxHashMap::default();
    while rows.advance()? {
        let stop_id = rows.text(id);
        if let (Some(latitude), Some(longitude)) = (rows.decimal(latitude), rows.decimal(longitude))
            && !stop_id.is_empty()
        {
            coordinates.insert(stop_id.to_owned(), Coordinates { latitude, longitude });
            stop_codes.insert(rows.text(code).to_owned(), Coordinates { latitude, longitude });
        }
    }
    drop(rows);

    let mut routes: FxHashMap<Id, (Id, i64)> = FxHashMap::default();
    let mut route_ids: FxHashMap<String, Id> = FxHashMap::default();
    let mut rows = archive.scan("trips.txt")?;
    ensure!(!rows.is_empty(), "trips.txt is missing");
    let (id, route, direction) = (rows.column("trip_id"), rows.column("route_id"), rows.column("direction_id"));
    while rows.advance()? {
        let (trip_id, route_id) = (rows.text(id), rows.text(route));
        let Some(direction_id) = rows.integer(direction) else { continue };
        if trip_id.is_empty() || route_id.is_empty() {
            continue;
        }
        let route_id = match route_ids.get(route_id) {
            Some(known) => known.clone(),
            None => {
                let prefixed: Id = format!("{HOME_NETWORK}:{route_id}").into();
                route_ids.insert(route_id.to_owned(), prefixed.clone());
                prefixed
            }
        };
        routes.insert(Arc::from(trip_id), (route_id, direction_id));
    }
    drop(rows);

    let rows = archive.scan("stop_times.txt")?;
    ensure!(!rows.is_empty(), "stop_times.txt is missing");
    let accept = |trip_id: &str| routes.get_key_value(trip_id).map(|(id, _)| id.clone());
    let times = read_stop_times(rows, accept)?.unwrap_or_default();

    let mut numberings: FxHashSet<Arc<[i32]>> = FxHashSet::default();
    let locate = |row: usize| coordinates.get(&*times.stop_ids[times.stops[row] as usize]).copied();
    let mut trips = FxHashMap::default();
    trips.reserve(times.trip_ids.len());
    for (rank, trip_id) in times.trip_ids.iter().enumerate() {
        let rows = times.rows(rank);
        let stop_sequences = &times.stop_sequences[rows.clone()];
        let stop_sequences = numberings.get(stop_sequences).cloned().unwrap_or_else(|| {
            let numbering: Arc<[i32]> = stop_sequences.into();
            numberings.insert(numbering.clone());
            numbering
        });
        let (route_id, direction_id) = routes[trip_id].clone();
        let (origin, destination) = (locate(rows.start), locate(rows.end - 1));
        let rank = rank as u32;
        trips.insert(trip_id.clone(), LegacyMeta { route_id, direction_id, rank, stop_sequences, origin, destination });
    }
    println!("✓ Loaded {} trips from legacy GTFS.", trips.len());
    Ok(LegacyTrips { trips, arrivals: times.arrivals, stop_codes })
}

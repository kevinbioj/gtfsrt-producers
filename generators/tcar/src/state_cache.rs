use std::fs;
use std::hash::Hash;
use std::io::ErrorKind;

use gtfsrt_disruptions::utils::collections::{Id, Map};
use serde::de::DeserializeOwned;
use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::gtfs_rt::line_locks::LineLock;
use crate::gtfs_rt::missed_trips::{MISSED_TRIPS_STATE_VERSION, MissedTripsState, RestoredMissedTripsState};
use crate::gtfs_rt::movement_tracker::TrackedVehicle;
use crate::gtfs_rt::stop_time_memory::RememberedRun;
use crate::gtfs_rt::vehicle_locator::LocatedVehicle;
use crate::gtfs_rt::vehicle_registry::RegisteredVehicle;

/// Tout ce que le producteur sait et que personne d'autre ne saurait lui redire, relu : le mouvement
/// qu'il a constaté, ce qu'il a publié, où il a situé chaque véhicule, les horaires que les sources ont
/// retirés de leurs trip updates, les courses qu'il a vues manquer. Les instantanés qu'il tient des
/// sources amont (vérification, girouettes, charge, trip updates) n'en sont pas : ceux-là se rechargent
/// d'eux-mêmes dès le démarrage, et les relire ne ferait que ressortir du périmé.
#[derive(Default)]
pub struct RestoredState {
    /// L'empreinte de position qui date les mouvements, un jeu par flux (cf. `MovementTracker`). Les
    /// entrées d'une forme antérieure sont jetées : le parc repasse alors par un ou deux relevés
    /// d'attente, le temps qu'un premier mouvement le prouve à nouveau.
    pub movements: Map<Id, TrackedVehicle>,
    /// Les entrées du feed, publiées ou en sursis (cf. `VehicleRegistry`).
    pub vehicles: Map<Id, RegisteredVehicle>,
    /// La ligne où chaque véhicule est verrouillé (cf. `LineLocks`). Absente d'un état antérieur, elle
    /// repart vide : chaque véhicule se reverrouille à sa première publication.
    pub line_locks: Map<Id, LineLock>,
    /// Le dernier projeté de chaque véhicule sur sa course (cf. `VehicleLocator`).
    pub locations: Map<Id, LocatedVehicle>,
    /// Le dernier horaire annoncé pour chaque arrêt de chaque course (cf. `StopTimeMemory`).
    pub stop_times: Map<String, RememberedRun>,
    /// Les courses vues rouler, celles vues manquer, et celles que l'exploitant a rétablies (cf.
    /// `MissedTrips`). Le module oublie lui-même les journées révolues. Les constats d'un état antérieur
    /// n'y portent pas ce qu'était la course au GTFS : le module le reprend au démarrage.
    pub missed_trips: RestoredMissedTripsState,
    /// La date du plus récent relevé que le SAE a donné de chaque véhicule (cf. `freshest_sae_record`).
    /// Sans elle, le premier relevé après un redémarrage prend pour neuve l'entité figée d'une course
    /// achevée, si la course en cours manque ce tour-là, et le véhicule recule. Absente d'un état
    /// antérieur, elle repart vide.
    pub freshest_sae_records: Map<Id, i64>,
}

/// Le même état, tel qu'il s'écrit (cf. [`RestoredState`]).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProducerState<'a> {
    pub saved_at: i64,
    #[serde(serialize_with = "pairs")]
    pub movements: &'a Map<Id, TrackedVehicle>,
    #[serde(serialize_with = "pairs")]
    pub vehicles: &'a Map<Id, RegisteredVehicle>,
    #[serde(serialize_with = "pairs")]
    pub line_locks: &'a Map<Id, LineLock>,
    #[serde(serialize_with = "pairs")]
    pub locations: &'a Map<Id, LocatedVehicle>,
    #[serde(serialize_with = "pairs")]
    pub stop_times: &'a Map<String, RememberedRun>,
    pub missed_trips: MissedTripsState,
    #[serde(serialize_with = "pairs")]
    pub freshest_sae_records: &'a Map<Id, i64>,
}

fn pairs<K: Serialize, V: Serialize, S: Serializer>(map: &Map<K, V>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(map)
}

/// Relit l'état laissé par le dernier arrêt du producteur, ou un état vierge.
///
/// Un redémarrage ne doit pas se voir dans le feed : sans cette relecture, tout le parc repasserait par
/// l'attente d'un premier mouvement (cf. `MovementTracker`) et le feed mettrait de longues minutes à se
/// repeupler — quand il ne ferait pas réapparaître, à l'inverse, des véhicules éteints.
///
/// L'état est relu quel que soit son âge. Un véhicule peut reparaître des heures après son dernier
/// relevé, et c'est précisément là que la dernière position connue sert : sans elle, le suivi ne sait
/// plus d'où il repart — le locator projette sur toute la shape faute de savoir où il a laissé le
/// véhicule, et le registre republie sur ce que la source raconte. Rien n'y périme donc ; le tri se fait
/// au premier relevé, où le registre laisse tomber ce qui est trop vieux (cf. `VehicleRegistry`).
///
/// Un fichier absent, vide, tronqué ou d'un autre format revient au même — il n'y a rien à en tirer, ce
/// n'est pas une erreur.
pub fn load_state(path: &str, now_seconds: i64) -> RestoredState {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(cause) => {
            if cause.kind() != ErrorKind::NotFound {
                eprintln!("✘ Failed to read state cache — starting fresh. {cause}");
            }
            return RestoredState::default();
        }
    };

    // Fichier vierge : c'est le gabarit que le montage Docker met en place, pas un état.
    if raw.trim().is_empty() {
        return RestoredState::default();
    }

    let mut parsed: Value = match serde_json::from_str(&raw) {
        Ok(parsed) => parsed,
        Err(cause) => {
            eprintln!("✘ Malformed state cache — starting fresh. {cause}");
            return RestoredState::default();
        }
    };
    drop(raw);

    let state = RestoredState {
        movements: entries_of(&mut parsed, "movements"),
        vehicles: entries_of(&mut parsed, "vehicles"),
        line_locks: entries_of(&mut parsed, "lineLocks"),
        locations: entries_of(&mut parsed, "locations"),
        stop_times: entries_of(&mut parsed, "stopTimes"),
        missed_trips: missed_trips_of(&mut parsed),
        freshest_sae_records: entries_of(&mut parsed, "freshestSaeRecords"),
    };

    let age = match parsed.get("savedAt").and_then(Value::as_i64) {
        Some(saved_at) => format!("saved {} min ago", (now_seconds - saved_at + 30).div_euclid(60)),
        None => "of unknown age".to_owned(),
    };
    println!(
        "✓ Restored state {age} ({} vehicles, {} line locks, {} tracked, {} located, {} trips with remembered stop times, {} missed trips).",
        state.vehicles.len(),
        state.line_locks.len(),
        state.movements.len(),
        state.locations.len(),
        state.stop_times.len(),
        state.missed_trips.missed.len()
    );
    state
}

/// Réécrit l'état sur disque, horodaté de l'instant de l'écriture.
///
/// L'écriture se fait en place, sans fichier temporaire : le cache est monté fichier par fichier dans le
/// conteneur, où un renommage ne passerait pas. Un arrêt en plein milieu laisse donc un JSON tronqué —
/// [`load_state`] le jette et repart vierge, ce qui coûte un feed à repeupler et rien de plus.
pub fn save_state(path: &str, state: &ProducerState) {
    let written = serde_json::to_vec(state).map_err(Into::into).and_then(|json| fs::write(path, json));
    if let Err(cause) = written {
        eprintln!("✘ Failed to persist state cache: {cause}");
    }
}

/// Les paires d'une table sérialisée sous `field`, celles qui ne tiennent pas la route en moins.
fn entries_of<C, K, V>(value: &mut Value, field: &str) -> C
where
    C: FromIterator<(K, V)>,
    K: DeserializeOwned + Hash + Eq,
    V: DeserializeOwned,
{
    let entries = match value.get_mut(field).map(Value::take) {
        Some(Value::Array(entries)) => entries,
        _ => Vec::new(),
    };
    entries.into_iter().filter_map(|entry| serde_json::from_value(entry).ok()).collect()
}

/// Ce que le module des courses non honorées retenait, ce qui ne tient pas la route en moins.
fn missed_trips_of(parsed: &mut Value) -> RestoredMissedTripsState {
    let Some(value) = parsed.get_mut("missedTrips") else { return RestoredMissedTripsState::default() };
    // Des rattachements d'une autre version ne disent pas la même chose (cf. `MISSED_TRIPS_STATE_VERSION`) :
    // le premier relevé les refait. Les constats et les rétablissements, eux, valent toujours.
    let current = value.get("version").and_then(Value::as_i64) == Some(MISSED_TRIPS_STATE_VERSION);
    let completed = value.get("completed").and_then(Value::as_array).filter(|_| current);
    RestoredMissedTripsState {
        version: MISSED_TRIPS_STATE_VERSION,
        completed: completed.into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect(),
        attached: if current { entries_of(value, "attached") } else { Vec::new() },
        missed: entries_of(value, "missed"),
        restored: entries_of(value, "restored"),
    }
}

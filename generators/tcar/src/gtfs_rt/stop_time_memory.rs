use gtfsrt_disruptions::utils::collections::{Id, Map};
use serde::{Deserialize, Serialize};

/// Ce qu'on retient d'un arrêt d'une course : le dernier horaire que la source en a annoncé.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RememberedStopTime {
    pub stop_id: Id,
    /// Arrivée annoncée, en secondes epoch, `None` si la source n'en a donné aucune.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arrival: Option<i64>,
    /// Départ annoncé, en secondes epoch, `None` si la source n'en a donné aucun.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub departure: Option<i64>,
    /// Instant, en secondes epoch, au-delà duquel l'arrêt est oublié.
    pub keep_until: i64,
}

/// Les arrêts retenus d'une course, par rang (`stop_sequence`).
pub type RememberedRun = Vec<(i64, RememberedStopTime)>;

/// Le dernier horaire que la source a annoncé pour chaque arrêt de chaque course, d'un relevé à
/// l'autre. La source retire de ses trip updates les arrêts que le véhicule a desservis — et l'ancien
/// GTFS-RT, celui où il se trouve encore. On les lui rend avec ce qu'elle en disait en dernier, soit
/// l'estimation faite juste avant le passage (cf. `backfill_stops`).
///
/// Les courses sont rangées sous leur journée de service (cf. `trip_run`). Un arrêt est oublié passé
/// son `keep_until`, que l'appelant fixe et que chaque relevé de la course repousse pour tous ses
/// arrêts ; une course, quand elle n'a plus d'arrêt retenu.
///
/// `restored` rend à la mémoire ce qu'elle tenait au dernier arrêt du producteur (cf. `load_state`) :
/// ce que la source a retiré entre-temps, elle ne le redira pas.
#[derive(Default)]
pub struct StopTimeMemory {
    runs: Map<String, RememberedRun>,
}

impl StopTimeMemory {
    pub fn new(restored: Map<String, RememberedRun>) -> Self {
        Self { runs: restored }
    }

    /// L'état de la mémoire, tel qu'il sera réécrit sur disque.
    pub fn snapshot(&self) -> &Map<String, RememberedRun> {
        &self.runs
    }

    /// Retient ce que la source annonce des arrêts de la course, par-dessus ce qu'elle en disait.
    pub fn remember(&mut self, run: String, stops: impl IntoIterator<Item = (i64, RememberedStopTime)>) {
        let remembered = self.runs.entry(run).or_default();

        let mut latest = i64::MIN;
        for (stop_sequence, stop_time) in stops {
            latest = latest.max(stop_time.keep_until);
            // Une course n'a que quelques dizaines d'arrêts : les parcourir vaut bien une table.
            match remembered.iter_mut().find(|(sequence, _)| *sequence == stop_sequence) {
                Some((_, known)) => *known = stop_time,
                None => remembered.push((stop_sequence, stop_time)),
            }
        }
        // Une course qui prend du retard repousse sa fin : ses arrêts desservis, que la source ne
        // redira plus, doivent tenir jusqu'à elle comme les autres.
        for (_, stop_time) in remembered {
            stop_time.keep_until = stop_time.keep_until.max(latest);
        }
    }

    /// Le dernier horaire annoncé pour cet arrêt de la course, `None` si on n'en a pas.
    pub fn recall(&self, run: &str, stop_sequence: i64) -> Option<&RememberedStopTime> {
        self.runs.get(run)?.iter().find(|(sequence, _)| *sequence == stop_sequence).map(|(_, stop_time)| stop_time)
    }

    /// Oublie les arrêts dont le `keep_until` est passé, et les courses qui n'en ont plus.
    pub fn prune(&mut self, now_seconds: i64) {
        self.runs.retain(|_, stops| {
            stops.retain(|(_, stop_time)| stop_time.keep_until >= now_seconds);
            !stops.is_empty()
        });
    }
}

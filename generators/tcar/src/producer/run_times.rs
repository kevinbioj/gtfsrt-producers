//! Les horaires des courses, sur leur journée de service : ce que le GTFS en prévoit, et ce que les trip
//! updates en annoncent.
use gtfsrt_common::gtfs_rt::{StopTimeEvent, StopTimeUpdate, TripUpdate};
use gtfsrt_disruptions::gtfs_rt::service_days::{ServiceDay, ServiceRun};
use gtfsrt_disruptions::gtfs_rt::static_gtfs::StaticGtfs;
use gtfsrt_disruptions::network::local_id;
use gtfsrt_disruptions::utils::collections::Map;
use rustc_hash::FxHashMap;

use crate::config::RUN_OVER_MARGIN;
use crate::network::HOME_NETWORK;

/// L'heure qu'annonce un passage : `None` s'il n'est pas décrit, 0 s'il l'est sans heure.
pub fn event_time(event: &Option<StopTimeEvent>) -> Option<i64> {
    event.as_ref().map(|event| event.time.unwrap_or(0))
}

/// L'arrivée annoncée à un arrêt, à défaut le départ.
pub fn arrival_time(stop: &StopTimeUpdate) -> Option<i64> {
    event_time(&stop.arrival).or_else(|| event_time(&stop.departure)).filter(|time| *time != 0)
}

/// Le départ annoncé d'un arrêt, à défaut l'arrivée.
pub fn departure_time(stop: &StopTimeUpdate) -> Option<i64> {
    event_time(&stop.departure).or_else(|| event_time(&stop.arrival)).filter(|time| *time != 0)
}

#[derive(Clone, Copy)]
pub struct RunTimes<'a> {
    pub gtfs: &'a StaticGtfs,
    pub trip_updates: &'a Map<String, TripUpdate>,
    pub departures: &'a FxHashMap<String, i64>,
    /// Les journées de service auxquelles une course annoncée peut appartenir.
    pub days: &'a [ServiceDay],
}

impl RunTimes<'_> {
    pub fn midnight(&self, date: &str) -> Option<i64> {
        self.days.iter().find(|day| *day.date == *date).map(|day| day.midnight)
    }

    /// Le départ théorique de la course, en secondes epoch.
    pub fn scheduled_departure(&self, run: &ServiceRun) -> Option<i64> {
        Some(self.midnight(&run.date)? + self.gtfs.trip_departures.get(&run.trip_id)?)
    }

    /// Le départ de la course, en secondes epoch : celui qu'annoncent les trip updates dès qu'ils en
    /// parlent, faute de quoi celui qu'inscrit le GTFS statique. Un véhicule mis à quai en avance sur une
    /// course déjà retardée n'est pas en retard pour autant, et le seul horaire théorique le sortirait du
    /// feed avant même son départ.
    ///
    /// L'horaire théorique se pose sur la journée de service de la course, et non sur celle qui le
    /// placerait au plus près de maintenant : un véhicule garé sur sa course du matin passerait le soir
    /// pour attendre celle de demain.
    ///
    /// `None` pour une course rattachée à aucune journée (cf. `resolve_service_run`) : le véhicule
    /// n'attend alors rien. De même pour une course qu'aucune des deux sources ne connaît — le GTFS
    /// statique peut dater d'avant le service en cours.
    pub fn departure(&self, run: &ServiceRun) -> Option<i64> {
        // Celui de cet exemplaire-là : après minuit, celui d'hier — parti — ne dit rien de celui du jour.
        self.departures.get(&super::run_key(run)).copied().or_else(|| self.scheduled_departure(run))
    }

    /// L'arrivée de la course à son terminus, en secondes epoch : la plus tardive de la théorique, posée sur
    /// sa journée de service, et de celle qu'annoncent ses trip updates. `None` quand on ignore son
    /// horaire, ou sa journée.
    pub fn arrival(&self, run: &ServiceRun) -> Option<i64> {
        let scheduled = self.midnight(&run.date)? + self.gtfs.trip_arrivals.get(&run.trip_id)?;
        let entity_id = format!("ET:{HOME_NETWORK}:{}:{}", local_id(&run.trip_id), run.date);
        let last = self.trip_updates.get(&entity_id).and_then(|trip_update| trip_update.stop_time_update.last());
        Some(scheduled.max(last.and_then(arrival_time).unwrap_or(0)))
    }

    /// Vrai si la course est derrière le véhicule : son arrivée (cf. `arrival`) est passée de plus de
    /// `RUN_OVER_MARGIN`. Une course dont on ignore l'arrivée ne l'est jamais : rien ne permet de le dire.
    pub fn is_over(&self, run: &ServiceRun, now: i64) -> bool {
        self.arrival(run).is_some_and(|arrival| now > arrival + RUN_OVER_MARGIN)
    }

    /// La voiture d'une course — son `block_id`, rapporté à sa journée de service : la même voiture n'est
    /// pas le même service d'un jour à l'autre. `None` pour une course que le GTFS ne rattache à aucune
    /// voiture, ou qu'il ne décrit pas.
    pub fn voiture(&self, run: &ServiceRun) -> Option<String> {
        voiture_of(self.gtfs, run)
    }

    /// Vrai si `claimed` est une course de la même voiture que `current` qui part avant elle, et dont
    /// l'arrivée est passée : le véhicule l'a achevée, il n'y revient pas (cf. `poll`).
    pub fn precedes_finished(&self, claimed: &ServiceRun, current: &ServiceRun, now: i64) -> bool {
        let voiture = self.voiture(claimed);
        if voiture.is_none() || voiture != self.voiture(current) {
            return false;
        }
        match (self.scheduled_departure(claimed), self.scheduled_departure(current)) {
            (Some(claimed), Some(current)) if claimed < current => {}
            _ => return false,
        }
        self.arrival(claimed).is_some_and(|arrival| now > arrival)
    }

    /// La course qui suit `run` dans sa voiture, la même journée : celle de la voiture qui part juste après
    /// elle. `None` pour une course sans voiture, ou la dernière de la sienne.
    pub fn next_of_voiture(&self, run: &ServiceRun) -> Option<ServiceRun> {
        let gtfs = self.gtfs;
        let block_id = &gtfs.trips.get(&run.trip_id)?.block_id;
        let day = self.days.iter().find(|day| day.date == run.date)?;
        let departure = *gtfs.trip_departures.get(&run.trip_id)?;
        if block_id.is_empty() {
            return None;
        }

        let trips = day.services.iter().filter_map(|service_id| gtfs.service_trips.get(service_id)).flatten();
        let next = trips
            .filter(|trip_id| gtfs.trips.get(*trip_id).is_some_and(|meta| meta.block_id == *block_id))
            .filter_map(|trip_id| Some((*gtfs.trip_departures.get(trip_id)?, trip_id)))
            .filter(|(candidate, _)| *candidate > departure)
            .min_by_key(|(candidate, _)| *candidate)?;
        Some(ServiceRun { trip_id: next.1.clone(), date: run.date.clone() })
    }
}

/// La voiture d'une course — son `block_id`, rapporté à sa journée de service : la même voiture n'est
/// pas le même service d'un jour à l'autre. `None` pour une course que le GTFS ne rattache à aucune
/// voiture, ou qu'il ne décrit pas.
pub fn voiture_of(gtfs: &StaticGtfs, run: &ServiceRun) -> Option<String> {
    let block_id = &gtfs.trips.get(&run.trip_id)?.block_id;
    if block_id.is_empty() { None } else { Some(format!("{}:{block_id}", run.date)) }
}

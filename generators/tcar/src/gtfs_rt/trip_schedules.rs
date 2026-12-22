use std::sync::Arc;

use rustc_hash::FxHashMap;

use super::gtfs_files::{ArrivalTimes, Arrivals};
use crate::utils::collections::Id;

/// Un arrêt dans l'horaire théorique d'un trip : sa position (stop_sequence), son quai, son abscisse
/// curviligne sur la shape de la course, en kilomètres, et son heure d'arrivée.
///
/// L'abscisse vaut `NaN` lorsqu'on n'a pas su la déterminer — le GTFS ne la déclare pas et l'arrêt n'a
/// pas de coordonnées. L'arrivée est absente lorsque `stop_times.txt` ne la donne pas ; elle se compte
/// en secondes depuis le minuit de la journée de service, comme `StaticGtfs::trip_departures`, et
/// dépasse donc 86 400 pour une course qui déborde sur le lendemain.
///
/// L'arrivée sert à rapporter deux tronçons déviés l'un à l'autre lorsqu'ils se suivent sur une même
/// course : c'est le seul endroit du GTFS qui dise le temps qui sépare deux de ses arrêts (cf.
/// `rebase_offset`).
#[derive(Clone, Copy, Debug)]
pub struct TripStop<'a> {
    pub stop_sequence: i64,
    pub stop_id: &'a Id,
    pub distance: f64,
    pub arrival: Option<i64>,
}

/// Ce que toutes les courses d'un même parcours ont en commun : tout leur horaire, sauf les heures.
#[derive(Debug, Default)]
pub struct StopLayout {
    pub stop_ids: Vec<Id>,
    pub stop_sequences: Vec<i32>,
    pub distances: Vec<f64>,
}

/// L'horaire d'une course : son parcours, partagé, et ses heures. Les arrêts s'assemblent à la lecture.
#[derive(Clone, Copy, Debug)]
pub struct Schedule<'a> {
    layout: &'a StopLayout,
    arrivals: Arrivals<'a>,
}

impl<'a> Schedule<'a> {
    pub fn len(&self) -> usize {
        self.arrivals.len()
    }

    pub fn is_empty(&self) -> bool {
        self.arrivals.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<TripStop<'a>> {
        Some(TripStop {
            stop_id: self.layout.stop_ids.get(index)?,
            stop_sequence: i64::from(self.layout.stop_sequences[index]),
            distance: self.layout.distances[index],
            arrival: self.arrivals.get(index),
        })
    }

    pub fn first(&self) -> Option<TripStop<'a>> {
        self.get(0)
    }

    pub fn last(&self) -> Option<TripStop<'a>> {
        self.get(self.len().checked_sub(1)?)
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = TripStop<'a>> + ExactSizeIterator + use<'a> {
        let schedule = *self;
        (0..self.len()).map(move |index| schedule.get(index).expect("rang de l'horaire"))
    }

    /// Les quais de la course, dans l'ordre.
    pub fn stop_ids(&self) -> &'a [Id] {
        &self.layout.stop_ids
    }

    /// Les arrivées de la course, dans le même ordre.
    pub fn arrivals(&self) -> Arrivals<'a> {
        self.arrivals
    }
}

/// L'horaire théorique de chaque course. Le GTFS en compte près de 600 000 arrêts : ils se rangent en
/// colonnes — le parcours et les heures, partagés par toutes les courses qui les suivent.
#[derive(Default)]
pub struct TripSchedules {
    ranks: FxHashMap<Id, u32>,
    layouts: Vec<Arc<StopLayout>>,
    arrivals: ArrivalTimes,
}

impl TripSchedules {
    pub fn new(trip_ids: Vec<Id>, arrivals: ArrivalTimes, layouts: Vec<Arc<StopLayout>>) -> Self {
        let ranks = trip_ids.into_iter().enumerate().map(|(rank, id)| (id, rank as u32)).collect();
        Self { ranks, layouts, arrivals }
    }

    pub fn len(&self) -> usize {
        self.ranks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ranks.is_empty()
    }

    /// L'horaire de la course, dans l'ordre de ses arrêts.
    pub fn get(&self, trip_id: &str) -> Option<Schedule<'_>> {
        let rank = *self.ranks.get(trip_id)? as usize;
        Some(Schedule { layout: &self.layouts[rank], arrivals: self.arrivals.get(rank) })
    }
}

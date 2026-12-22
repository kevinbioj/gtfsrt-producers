use std::sync::Arc;

use rustc_hash::FxHashMap;

use super::model::ProvisionalStop;
use super::splice_shape::SplicedShape;
use crate::config::DETOUR_RUN_SLACK;
use crate::gtfs_rt::static_gtfs::StaticGtfs;
use crate::gtfs_rt::trip_schedules::Schedule;
use crate::utils::collections::{Id, Map};
use crate::utils::geometry::{Polyline, Window, project_on_shape};

/// Un arrêt de la course telle qu'elle roule une fois déviée, et son abscisse sur le trajet qu'elle
/// suit alors.
///
/// `stop_sequence` est celui de l'horaire théorique pour un arrêt que la déviation laisse desservi, et
/// `None` pour un arrêt de substitution : la position publiée désigne la course d'origine, dont
/// aucun rang ne lui correspond.
#[derive(Clone, Debug)]
pub struct ItineraryStop {
    pub stop_id: Id,
    pub stop_sequence: Option<i64>,
    pub distance: f64,
}

/// Le chemin que suit une course déviée, et les arrêts qu'elle y dessert, dans l'ordre.
#[derive(Debug)]
pub struct DetourItinerary {
    /// Ce qui identifie le trajet : deux abscisses ne se comparent que sur le même (cf.
    /// `VehicleLocator`).
    pub key: String,
    pub shape: Arc<Polyline>,
    pub stops: Vec<ItineraryStop>,
}

/// Une course déviée un jour donné : son itinéraire, et quand elle roule, en secondes epoch.
#[derive(Clone, Debug)]
pub struct DetouredRun {
    pub departure: i64,
    pub arrival: i64,
    pub itinerary: Arc<DetourItinerary>,
}

/// tripId → ses circulations déviées, une par journée de service où elle l'est.
pub type DetourItineraries = FxHashMap<Id, Vec<DetouredRun>>;

/// Une modification publiée, vue de l'itinéraire : la plage qu'elle remplace, et par quoi.
#[derive(Clone, Debug)]
pub struct ItineraryModification {
    pub start_index: usize,
    pub end_index: usize,
    /// Faux pour une modification de tracé seul : elle ne remplace aucun arrêt.
    pub replaces: bool,
    pub stop_ids: Vec<Id>,
}

/// La circulation déviée de cette course qui roule en ce moment, s'il y en a une.
///
/// La position ne dit pas de quelle journée de service relève la course : on prend celle dont
/// l'horaire encadre l'instant, à `DETOUR_RUN_SLACK` près — un retard, une avance au départ.
/// Le même `trip_id` d'un autre jour en est à vingt-quatre heures, il ne s'y confond pas.
pub fn detoured_run<'a>(
    itineraries: &'a DetourItineraries,
    trip_id: &str,
    now_seconds: i64,
) -> Option<&'a DetouredRun> {
    itineraries
        .get(trip_id)?
        .iter()
        .map(|run| (run, 0.max(run.departure - now_seconds).max(now_seconds - run.arrival)))
        .filter(|(_, gap)| *gap <= DETOUR_RUN_SLACK)
        .min_by_key(|(_, gap)| *gap)
        .map(|(run, _)| run)
}

/// L'itinéraire d'une course une fois ses modifications appliquées : le trajet recousu s'il y en a
/// un — sinon celui d'origine —, et ses arrêts tels que la spécification les recompose, chaque plage
/// remplacée cédant la place à ses arrêts de substitution.
///
/// Les abscisses se reportent exactement là où le trajet reprend l'itinéraire d'origine : les arrêts
/// desservis hors des tronçons dessinés y gardent la leur, décalée de ce que les tronçons ont
/// allongé ou raccourci. Les autres — arrêts de substitution, arrêts restés desservis sur un tronçon
/// dessiné — se projettent sur le trajet, entre leurs voisins : la suite reste ainsi dans l'ordre de
/// la course, même sur un trajet qui repasse au même endroit.
///
/// Un arrêt qu'on ne sait pas situer — sans coordonnées — est laissé de côté.
pub fn build_itinerary(
    gtfs: &StaticGtfs,
    provisional: &Map<String, ProvisionalStop>,
    key: String,
    original: &Arc<Polyline>,
    spliced: Option<&SplicedShape>,
    schedule: Schedule,
    modifications: &[ItineraryModification],
) -> DetourItinerary {
    let shape = spliced.map_or(original, |spliced| &spliced.shape);

    // Les arrêts de la course modifiée, et l'abscisse d'origine de ceux qui en ont une.
    let mut sequence: Vec<(Id, Option<i64>, Option<f64>)> = Vec::new();
    let mut replacing: Vec<&ItineraryModification> =
        modifications.iter().filter(|modification| modification.replaces).collect();
    replacing.sort_by_key(|modification| modification.start_index);
    let mut index = 0;
    while let Some(stop) = schedule.get(index) {
        if let Some(replaced) = replacing.iter().find(|modification| modification.start_index == index) {
            sequence.extend(replaced.stop_ids.iter().map(|stop_id| (stop_id.clone(), None, None)));
            index = index.max(replaced.end_index) + 1;
            continue;
        }
        let anchor = Some(stop.distance).filter(|distance| distance.is_finite());
        sequence.push((stop.stop_id.clone(), Some(stop.stop_sequence), anchor));
        index += 1;
    }

    // Première passe : les arrêts que l'itinéraire d'origine situe sur le trajet, dans l'ordre.
    let mut anchored: Vec<Option<f64>> = Vec::with_capacity(sequence.len());
    let mut floor = f64::NEG_INFINITY;
    for (_, _, anchor) in &sequence {
        let distance = anchor.and_then(|anchor| match spliced {
            None => Some(anchor),
            Some(spliced) => carry(original, spliced, anchor, floor),
        });
        floor = distance.unwrap_or(floor);
        anchored.push(distance);
    }

    // Seconde passe : les autres, projetés entre le dernier arrêt situé et le prochain arrêt reporté.
    let mut stops = Vec::with_capacity(sequence.len());
    let mut previous = 0.0;
    for (index, (stop_id, stop_sequence, _)) in sequence.into_iter().enumerate() {
        let distance = match anchored[index] {
            Some(distance) => distance,
            None => {
                let coordinates = provisional
                    .get(&*stop_id)
                    .map(ProvisionalStop::coordinates)
                    .or_else(|| gtfs.stop_coordinates.get(&stop_id).copied());
                let Some(coordinates) = coordinates else { continue };
                let ceiling = anchored[index + 1..].iter().flatten().next().copied().unwrap_or(shape.extent());
                let window = Window { from: previous, to: ceiling };
                let Some(projection) = project_on_shape(shape, coordinates, Some(window)) else { continue };
                projection.distance.max(previous).min(ceiling)
            }
        };
        stops.push(ItineraryStop { stop_id, stop_sequence, distance });
        previous = distance;
    }

    DetourItinerary { key, shape: shape.clone(), stops }
}

/// Reporte une abscisse de l'itinéraire d'origine sur le trajet recousu : sur le premier segment,
/// au-delà de `floor`, que le trajet reprend tel quel de l'itinéraire et qui la porte. `None`
/// lorsqu'elle tombe dans ce que le trajet a remplacé.
fn carry(original: &Polyline, spliced: &SplicedShape, distance: f64, floor: f64) -> Option<f64> {
    let shape = &spliced.shape.distances;
    spliced.origins.windows(2).enumerate().find_map(|(index, origins)| {
        let (Some(from), Some(to)) = (origins[0], origins[1]) else { return None };
        if to != from + 1 {
            return None;
        }

        let (start, stop) = (original.distances[from], original.distances[to]);
        if distance < start || distance > stop {
            return None;
        }

        let fraction = if stop == start { 0.0 } else { (distance - start) / (stop - start) };
        let carried = shape[index] + (shape[index + 1] - shape[index]) * fraction;
        (carried >= floor).then_some(carried)
    })
}

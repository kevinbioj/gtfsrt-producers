use std::sync::Arc;

use serde::Serialize;

use crate::gtfs_rt::static_gtfs::{OrderedStop, RoutePattern, StaticGtfs};
use crate::utils::collections::{Id, Map, Set};

/// Les bornes d'un tronçon dévié, telles qu'un itinéraire de la ligne les donne.
///
/// Elles désignent les arrêts SUPPRIMÉS eux-mêmes, premier et dernier, bornes incluses : c'est ce que
/// demande `Modification.start_stop_selector` — « le sélecteur du premier arrêt affecté », la sélection
/// allant jusqu'à `end_stop_selector` compris. Les arrêts de substitution remplacent ce segment.
///
/// L'arrêt de référence, lui, est celui qui PRÉCÈDE la borne amont sur l'itinéraire : c'est depuis son
/// arrivée que se comptent les `travel_time_to_stop` des arrêts de substitution. Il n'existe pas
/// lorsque la déviation commence au premier arrêt de l'itinéraire — la référence est alors ce premier
/// arrêt, et les temps peuvent être négatifs, seul cas où la spec l'admet.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetourBounds {
    /// Le rang de l'itinéraire d'où ces bornes sont tirées : les rangs d'un autre ne veulent rien dire.
    pub itinerary: usize,
    pub start_stop_id: Id,
    pub end_stop_id: Id,
    /// L'arrêt d'où se comptent les temps de parcours, ou `None` si la déviation ouvre l'itinéraire.
    pub reference_stop_id: Option<Id>,
    /// Les quais supprimés que ce tronçon couvre, dans l'ordre de parcours.
    pub removed_stop_ids: Vec<Id>,
    /// Nombre d'arrêts que les bornes englobent — pour un tronçon, autant que de supprimés.
    pub span: usize,
    /// Vrai lorsque la borne amont ouvre l'itinéraire — il n'y a alors pas d'arrêt de référence.
    pub opens_route: bool,
}

/// Les tronçons que chaque itinéraire de la ligne/sens propose, du mieux couvert au moins bien.
///
/// Une ligne a plusieurs itinéraires par sens — branches, services partiels —, et ils ne voient pas
/// les mêmes arrêts supprimés : les index relevés sur l'un ne veulent rien dire sur l'autre, et il ne
/// faut surtout pas les réunir. On les traite donc séparément, et on classe par nombre d'arrêts
/// supprimés couverts : celui qui en voit le plus décrit le tronçon réellement dévié, les autres sont
/// des branches qui n'en effleurent qu'une partie.
///
/// Un itinéraire donne AUTANT DE TRONÇONS qu'il y a de suites d'arrêts supprimés séparées par des
/// arrêts encore desservis : une info trafic qui coupe la ligne en deux endroits distincts ne décrit
/// pas une seule déviation, et des bornes qui engloberaient tout supprimeraient au passage ce qui est
/// resté ouvert. Ils sortent dans l'ordre de parcours, prêts à devenir autant de segments.
///
/// `removed_stop_ids` porte TOUS les quais du nom supprimé, les deux sens confondus — c'est délibéré en
/// amont (cf. `resolve_removed_stop`). L'intersection avec l'itinéraire du sens fait le tri toute
/// seule : il ne faut jamais chercher le voisin « d'avant » par son nom.
///
/// Une modification qui ne vise que certains tracés ne regarde qu'eux : ce sont leurs arrêts qui
/// bornent ses tronçons, et une autre branche mieux couverte n'a rien à lui dicter.
pub fn deduce_bounds(
    gtfs: &StaticGtfs,
    route_id: &str,
    direction_id: i64,
    removed_stop_ids: &Set<Id>,
    pattern_ids: &[Id],
) -> Vec<DetourBounds> {
    let sequences: Vec<Arc<[OrderedStop]>> = if pattern_ids.is_empty() {
        let directions = gtfs.route_stop_sequences.get(route_id);
        directions.and_then(|directions| directions.get(&direction_id)).cloned().unwrap_or_default()
    } else {
        patterns_of(gtfs, route_id, direction_id, pattern_ids).map(|pattern| pattern.stops.clone()).collect()
    };

    let mut candidates: Vec<DetourBounds> = Vec::new();
    // Combien d'arrêts supprimés chaque itinéraire dessert : c'est lui qui classe ses tronçons.
    let mut coverage: Vec<usize> = Vec::with_capacity(sequences.len());
    for (itinerary, sequence) in sequences.iter().enumerate() {
        let runs = bounds_on(sequence, removed_stop_ids, itinerary);
        coverage.push(runs.iter().map(|run| run.removed_stop_ids.len()).sum());
        candidates.extend(runs);
    }

    candidates.sort_by(|a, b| coverage[b.itinerary].cmp(&coverage[a.itinerary]).then(a.itinerary.cmp(&b.itinerary)));
    candidates
}

/// Ce tronçon supprime-t-il des arrêts ?
///
/// Il le fait dès que sa plage — bornes comprises — porte un arrêt que l'info trafic supprime dans ce
/// sens. Sinon il n'en supprime aucun : le véhicule passe ailleurs entre deux arrêts qu'il dessert
/// toujours : sa `Modification` ne désigne que sa borne amont, sans rien remplacer — des sélecteurs qui
/// engloberaient des arrêts encore desservis mentiraient. Elle publie son tracé et son délai propagé.
///
/// Rien ne se déclare donc de plus : la nature d'un tronçon se lit du périmètre et des bornes, qui
/// sont déjà saisis. Ne cocher aucun arrêt supprimé, c'est dire que la desserte ne change pas.
///
/// Un tronçon sans borne aval n'en supprime jamais : il ne dit qu'où le chemin change, jusqu'au bout
/// de la course — un tracé repris, une course rallongée. Supprimer jusqu'au terminus de chaque course,
/// c'est l'affaire d'un tronçon dont on choisit le dernier arrêt.
///
/// Les bornes sont éprouvées d'abord pour elles-mêmes : une borne supprimée suffit, quand bien même
/// aucun itinéraire de la ligne ne porterait les deux — une branche que le GTFS a renumérotée.
///
/// Seuls comptent les tracés que la modification vise : la plage ne dit rien des courses qu'elle ne
/// touche pas.
pub fn removes_stops(
    gtfs: &StaticGtfs,
    route_id: &str,
    direction_id: i64,
    pattern_ids: &[Id],
    removed_stop_ids: &Set<Id>,
    segment: SegmentBounds,
) -> bool {
    let (Some(start_stop_id), Some(end_stop_id)) = (segment.start_stop_id, segment.end_stop_id) else {
        return false;
    };
    if removed_stop_ids.is_empty() {
        return false;
    }
    if removed_stop_ids.contains(start_stop_id) || removed_stop_ids.contains(end_stop_id) {
        return true;
    }

    patterns_of(gtfs, route_id, direction_id, pattern_ids).any(|pattern| {
        range_on(&pattern.stops, segment, &gtfs.parent_stations).is_some_and(|range| {
            pattern.stops[range.start..=range.end].iter().any(|stop| removed_stop_ids.contains(&stop.stop_id))
        })
    })
}

/// Les deux tronçons d'une déclaration dont les plages se recoupent sur l'un des itinéraires de la
/// ligne, ou `None` s'il n'y en a aucun.
///
/// Deux tronçons superposés supprimeraient deux fois les mêmes arrêts, et la spécification ne dit pas
/// ce qu'un consommateur devrait en faire. Entre deux infos trafic la publication sait les replier ;
/// dans une même déclaration, c'est une erreur de saisie — celui qui saisit voit les deux et peut les
/// fondre en un seul.
///
/// Un chevauchement sur UN SEUL des tracés visés suffit à refuser : c'est bien deux tronçons
/// superposés sur les courses de ce tracé.
pub fn overlapping_segments(
    gtfs: &StaticGtfs,
    route_id: &str,
    direction_id: i64,
    pattern_ids: &[Id],
    bounds: &[SegmentBounds],
) -> Option<(usize, usize)> {
    patterns_of(gtfs, route_id, direction_id, pattern_ids).find_map(|pattern| {
        let ranges: Vec<Option<StopRange>> =
            bounds.iter().map(|segment| range_on(&pattern.stops, *segment, &gtfs.parent_stations)).collect();

        ranges.iter().enumerate().find_map(|(first, a)| {
            let a = (*a)?;
            let second = ranges[first + 1..].iter().position(|b| b.is_some_and(|b| a.overlaps(b)))?;
            Some((first, first + 1 + second))
        })
    })
}

/// Les bornes d'un tronçon. Sans borne amont, il n'est pas arrêté ; sans borne aval, sa plage court
/// jusqu'au dernier arrêt de chaque course (cf. `range_on`).
#[derive(Clone, Copy, Debug)]
pub struct SegmentBounds<'a> {
    pub start_stop_id: Option<&'a str>,
    pub end_stop_id: Option<&'a str>,
}

/// Les rangs de deux bornes dans une suite d'arrêts, comprises l'une et l'autre.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StopRange {
    pub start: usize,
    pub end: usize,
}

impl StopRange {
    /// Les deux plages ont-elles au moins un arrêt en commun ?
    pub fn overlaps(self, other: Self) -> bool {
        self.start <= other.end && other.start <= self.end
    }
}

/// Ce qui désigne un quai : l'arrêt d'un tracé, ou l'identifiant seul dans l'horaire d'une course.
pub trait StopRef {
    fn stop_id(&self) -> &str;
}

impl StopRef for OrderedStop {
    fn stop_id(&self) -> &str {
        &self.stop_id
    }
}

impl StopRef for Id {
    fn stop_id(&self) -> &str {
        self
    }
}

/// La plage d'un tronçon sur une suite d'arrêts — un tracé, l'horaire d'une course : les rangs de ses
/// deux bornes, ou `None` si la suite ne les porte pas dans l'ordre. Sans borne aval, la plage
/// finit au dernier arrêt de la suite : c'est le bout de CETTE course, quel qu'il soit.
///
/// Une borne vaut pour sa STATION : à défaut du quai saisi, la suite peut porter un autre quai de la
/// même station (`parent_stations`). Le métro dessert Boulingrin à quai A, B, C ou D selon la branche,
/// et une modification qui vise tous les tracés vers Boulingrin n'a qu'une borne aval à donner : sans
/// cela, elle ne s'appliquerait qu'aux rames qui finissent au quai choisi. Le quai saisi garde la
/// priorité, et le quai que la suite dessert est celui que l'on publie (cf. `merge_overlaps`).
pub fn range_on<S: StopRef>(
    sequence: &[S],
    segment: SegmentBounds,
    parent_stations: &Map<Id, Id>,
) -> Option<StopRange> {
    let start = index_of_bound(sequence, segment.start_stop_id?, parent_stations, 0)?;
    let end = match segment.end_stop_id {
        None => sequence.len() - 1,
        Some(end_stop_id) => index_of_bound(sequence, end_stop_id, parent_stations, start)?,
    };
    Some(StopRange { start, end })
}

/// Le rang d'une borne dans la suite, à partir de `from` : le quai saisi s'il y figure, sinon le
/// premier quai de la même station.
fn index_of_bound<S: StopRef>(
    sequence: &[S],
    stop_id: &str,
    parent_stations: &Map<Id, Id>,
    from: usize,
) -> Option<usize> {
    let rest = &sequence[from..];
    let index = rest.iter().position(|stop| stop.stop_id() == stop_id).or_else(|| {
        let station = parent_stations.get(stop_id)?;
        rest.iter().position(|stop| parent_stations.get(stop.stop_id()) == Some(station))
    })?;
    Some(from + index)
}

/// Ces tracés visés comprennent-ils celui-ci ? Aucun tracé nommé, c'est les viser tous.
pub fn targets(pattern_ids: &[Id], pattern_id: &str) -> bool {
    pattern_ids.is_empty() || pattern_ids.iter().any(|targeted| **targeted == *pattern_id)
}

/// Les tracés du sens que la modification vise.
pub fn patterns_of<'a>(
    gtfs: &'a StaticGtfs,
    route_id: &str,
    direction_id: i64,
    pattern_ids: &'a [Id],
) -> impl Iterator<Item = &'a RoutePattern> + use<'a> {
    gtfs.route_patterns
        .get(route_id)
        .and_then(|directions| directions.get(&direction_id))
        .into_iter()
        .flatten()
        .filter(|pattern| targets(pattern_ids, &pattern.pattern_id))
}

/// Les tronçons d'un itinéraire donné : une suite d'arrêts supprimés sans interruption en donne un.
fn bounds_on(sequence: &[OrderedStop], removed_stop_ids: &Set<Id>, itinerary: usize) -> Vec<DetourBounds> {
    let mut runs = Vec::new();
    let mut index = 0;
    while index < sequence.len() {
        let length = sequence[index..].iter().take_while(|stop| removed_stop_ids.contains(&stop.stop_id)).count();
        if length == 0 {
            index += 1;
            continue;
        }
        let run = &sequence[index..index + length];
        runs.push(DetourBounds {
            itinerary,
            start_stop_id: run[0].stop_id.clone(),
            end_stop_id: run[length - 1].stop_id.clone(),
            reference_stop_id: index.checked_sub(1).map(|before| sequence[before].stop_id.clone()),
            removed_stop_ids: run.iter().map(|stop| stop.stop_id.clone()).collect(),
            span: length,
            opens_route: index == 0,
        });
        index += length;
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(names: &[&str]) -> Vec<Id> {
        names.iter().map(|name| Id::from(*name)).collect()
    }

    fn segment<'a>(start: &'a str, end: Option<&'a str>) -> SegmentBounds<'a> {
        SegmentBounds { start_stop_id: Some(start), end_stop_id: end }
    }

    #[test]
    fn a_bound_stands_for_its_station() {
        let sequence = ids(&["A", "B", "C1", "D"]);
        let stations: Map<Id, Id> =
            [("C1", "C"), ("C2", "C")].map(|(stop, station)| (Id::from(stop), Id::from(station))).into_iter().collect();

        assert_eq!(range_on(&sequence, segment("B", Some("C2")), &stations), Some(StopRange { start: 1, end: 2 }));
        assert_eq!(range_on(&sequence, segment("B", None), &stations), Some(StopRange { start: 1, end: 3 }));
        assert_eq!(range_on(&sequence, segment("D", Some("B")), &stations), None);
        assert_eq!(range_on(&sequence, segment("X", None), &stations), None);
    }

    #[test]
    fn each_run_of_removed_stops_gives_its_bounds() {
        let sequence: Vec<OrderedStop> = ids(&["A", "B", "C", "D", "E"])
            .into_iter()
            .map(|id| OrderedStop { name: id.clone(), stop_id: id })
            .collect();
        let removed: Set<Id> = ids(&["A", "C", "D"]).into_iter().collect();

        let runs = bounds_on(&sequence, &removed, 0);
        assert_eq!(runs.len(), 2);
        assert!(runs[0].opens_route && runs[0].reference_stop_id.is_none());
        assert_eq!((&*runs[1].start_stop_id, &*runs[1].end_stop_id, runs[1].span), ("C", "D", 2));
        assert_eq!(runs[1].reference_stop_id.as_deref(), Some("B"));
    }
}

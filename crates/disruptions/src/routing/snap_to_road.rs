//! L'accrochage d'un point au réseau routier.
use rustc_hash::FxHashSet;

use super::road_graph::RoadGraph;
use crate::utils::geometry::{Coordinates, haversine, project_on_segment};

/// Où un point tombe sur le réseau routier.
#[derive(Clone, Copy, Debug)]
pub struct RoadSnap {
    pub edge: usize,
    /// Abscisse curviligne du projeté depuis le carrefour amont de l'arête, en kilomètres.
    pub distance: f64,
    /// Écart entre le point demandé et le réseau, en kilomètres.
    pub offset: f64,
    /// Le projeté lui-même : c'est lui, et non le clic, qui entre dans le tracé.
    pub point: Coordinates,
}

/// Accroche un point au réseau routier : l'arête qui en passe le plus près, et où précisément.
///
/// La recherche part de la maille du point et s'élargit par anneaux, en s'arrêtant dès que le meilleur
/// candidat connu est plus proche que ne peut l'être quoi que ce soit de l'anneau suivant. Sur une grille
/// de cent vingt-cinq mètres, un point posé sur une rue est trouvé au premier anneau.
///
/// `max_offset` est un refus, pas un ajustement : au-delà, on rend `None` plutôt que d'accrocher à la rue
/// d'à côté. Un accrochage silencieux sur la mauvaise voie donnerait un itinéraire faux que personne ne
/// songerait à vérifier.
pub fn snap_to_road(graph: &RoadGraph, point: Coordinates, max_offset: f64) -> Option<RoadSnap> {
    let center_column = graph.grid_column(point.longitude) as i64;
    let center_row = graph.grid_row(point.latitude) as i64;
    let max_ring = (max_offset / graph.cell_reach).ceil() as i64 + 1;

    let mut examined: FxHashSet<u32> = FxHashSet::default();
    let mut best: Option<RoadSnap> = None;

    for ring in 0..=max_ring {
        // Tout ce qui se trouve à cet anneau ou au-delà est à au moins (anneau - 1) mailles du point :
        // si l'on a déjà mieux, il n'y a plus rien à espérer.
        if best.is_some_and(|best| best.offset <= (ring - 1) as f64 * graph.cell_reach) {
            break;
        }

        for row in (center_row - ring).max(0)..=(center_row + ring).min(graph.rows as i64 - 1) {
            let on_edge_of_ring = (row - center_row).abs() == ring;

            for column in (center_column - ring).max(0)..=(center_column + ring).min(graph.columns as i64 - 1) {
                // Le pourtour de l'anneau seulement : l'intérieur a été vu aux tours précédents.
                if !on_edge_of_ring && (column - center_column).abs() != ring {
                    continue;
                }

                let cell = row as usize * graph.columns + column as usize;
                let edges = graph.cell_start[cell] as usize..graph.cell_start[cell + 1] as usize;
                for &edge in &graph.cell_edges[edges] {
                    // Une arête traverse plusieurs mailles, et ce sont les anneaux qui les visitent.
                    if !examined.insert(edge) {
                        continue;
                    }
                    let candidate = project_on_edge(graph, edge as usize, point);
                    if best.is_none_or(|best| candidate.offset < best.offset) {
                        best = Some(candidate);
                    }
                }
            }
        }
    }

    best.filter(|best| best.offset <= max_offset)
}

/// Le projeté d'un point sur une arête, segment par segment.
fn project_on_edge(graph: &RoadGraph, edge: usize, point: Coordinates) -> RoadSnap {
    let mut travelled = 0.0;
    let origin = Coordinates { latitude: 0.0, longitude: 0.0 };
    let mut best = RoadSnap { edge, distance: 0.0, offset: f64::INFINITY, point: origin };

    let mut points = graph.edge_points(edge);
    let Some(mut start) = points.next() else { return best };
    for end in points {
        let length = haversine(start, end);
        let projection = project_on_segment(point, start, end);

        if projection.offset < best.offset {
            best = RoadSnap {
                edge,
                distance: travelled + length * projection.fraction,
                offset: projection.offset,
                point: between(start, end, projection.fraction),
            };
        }

        travelled += length;
        start = end;
    }

    best
}

/// Le point d'un segment, à cette fraction de sa longueur.
pub(super) fn between(start: Coordinates, end: Coordinates, fraction: f64) -> Coordinates {
    Coordinates {
        latitude: start.latitude + (end.latitude - start.latitude) * fraction,
        longitude: start.longitude + (end.longitude - start.longitude) * fraction,
    }
}

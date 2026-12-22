//! L'itinéraire routier entre deux points.
use std::sync::PoisonError;

use super::road_graph::RoadGraph;
use super::snap_to_road::{RoadSnap, between, snap_to_road};
use crate::utils::geometry::{Coordinates, haversine};

#[derive(Clone, Debug)]
pub struct RoadRoute {
    /// L'itinéraire, du projeté du départ à celui de l'arrivée, en suivant la chaussée.
    pub path: Vec<Coordinates>,
    /// Longueur parcourue, en kilomètres.
    pub distance: f64,
    pub from: RoadSnap,
    pub to: RoadSnap,
}

/// Les deux façons d'échouer, distinguées parce qu'elles appellent des gestes différents : déplacer
/// le point, ou renoncer à l'accrochage sur cette jambe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoadRouteFailure {
    NoRoad,
    Unreachable,
}

#[derive(Clone, Copy, Debug)]
pub struct RoutingOptions {
    /// Écart maximal entre un point demandé et la rue sur laquelle on l'accroche, en kilomètres.
    pub snap_radius: f64,
    /// Nombre de carrefours que la recherche s'autorise à développer avant d'abandonner.
    pub max_expansions: usize,
}

/// L'itinéraire routier entre deux points, par le plus court chemin.
///
/// Les deux points sont d'abord accrochés au réseau, et tombent donc presque toujours AU MILIEU d'une
/// arête et non sur un carrefour. La recherche part alors des DEUX extrémités de l'arête de départ,
/// pour le coût du bout d'arête parcouru, et s'achève symétriquement. Le cas où les deux points
/// partagent la même arête se traite à part : il n'y a rien à chercher, il suffit de longer la rue.
///
/// Aucune restriction de circulation n'est opposée au tracé : ni sens unique, ni interdiction
/// d'accès. Le dessinateur sait ce que l'exploitation a décidé — rue inversée pour un chantier, voie
/// fermée sauf aux bus — et le graphe n'a pas à lui refuser une rue qu'il a sous les yeux.
///
/// Le coût est la seule distance, sans préférence pour les grands axes : un autobus dévié emprunte
/// volontiers une rue secondaire, et c'est encore au dessinateur de trancher, en posant un point de
/// passage.
///
/// La géométrie rendue est celle des rues telles qu'OpenStreetMap les décrit, nœud pour nœud : aucun
/// angle n'est arrondi ni aucun point interpolé. Le tracé publié reste ainsi sur l'axe de la chaussée,
/// y compris dans les giratoires, dont le polygone est celui que la donnée décrit.
pub fn route_on_road(
    graph: &RoadGraph,
    from: Coordinates,
    to: Coordinates,
    options: RoutingOptions,
) -> Result<RoadRoute, RoadRouteFailure> {
    let snap = |point| snap_to_road(graph, point, options.snap_radius).ok_or(RoadRouteFailure::NoRoad);
    let (start, end) = (snap(from)?, snap(to)?);

    if start.edge == end.edge {
        return Ok(along_one_edge(graph, start, end));
    }

    let arcs = search(graph, start, end, options.max_expansions).ok_or(RoadRouteFailure::Unreachable)?;
    Ok(assemble(graph, start, end, &arcs))
}

/// Les deux points sur la même arête : la rue elle-même fait l'itinéraire, dans un sens ou l'autre.
fn along_one_edge(graph: &RoadGraph, start: RoadSnap, end: RoadSnap) -> RoadRoute {
    let mut path = vec![start.point];
    append_edge_portion(graph, start.edge, start.distance, end.distance, &mut path);
    RoadRoute { path, distance: (end.distance - start.distance).abs(), from: start, to: end }
}

/// Un arc emprunté : l'arête, et le sens dans lequel on la prend.
#[derive(Clone, Copy, Debug, Default)]
struct Arc {
    edge: usize,
    reversed: bool,
}

/// A* sur les carrefours.
///
/// L'heuristique est la distance à vol d'oiseau jusqu'au projeté de l'arrivée. Elle ne surestime jamais :
/// les longueurs d'arêtes sont des sommes de distances à vol d'oiseau, donc toujours supérieures ou égales
/// à celle qui joint directement leurs bouts. L'itinéraire rendu est donc bien le plus court.
///
/// Les tableaux de travail vivent avec le graphe, et une estampille incrémentée à chaque recherche tient
/// lieu de remise à zéro.
fn search(graph: &RoadGraph, start: RoadSnap, end: RoadSnap, max_expansions: usize) -> Option<Vec<Arc>> {
    let mut work = graph.workspace.lock().unwrap_or_else(PoisonError::into_inner);
    let work = &mut *work;
    work.generation += 1;
    let generation = work.generation;
    work.heap.0.clear();

    let length_of = |edge: usize| f64::from(graph.edge_lengths[edge]);
    let (from_of, to_of) = (|edge: usize| graph.edge_from[edge] as usize, |edge: usize| graph.edge_to[edge] as usize);

    // Ce qu'il en coûte de quitter un carrefour pour rejoindre le projeté de l'arrivée, et par quel
    // bout de l'arête d'arrivée. Une arête s'aborde par ses deux extrémités.
    let exit_cost = |node: usize| {
        if node == from_of(end.edge) {
            Some((end.distance, Arc { edge: end.edge, reversed: false }))
        } else if node == to_of(end.edge) {
            Some((length_of(end.edge) - end.distance, Arc { edge: end.edge, reversed: true }))
        } else {
            None
        }
    };

    let open = |work: &mut Workspace, node: usize, cost: f64, arc: Arc, previous: Option<usize>| {
        let known = &mut work.nodes[node];
        if known.stamp == generation && known.cost <= cost {
            return;
        }
        *known = Reached { stamp: generation, closed: known.closed, cost, arc, previous };
        work.heap.push(cost + haversine(graph.node(node), end.point), node);
    };

    // Les deux bouts de l'arête de départ, pour le prix du morceau de rue qui les en sépare.
    let start_length = length_of(start.edge);
    open(work, to_of(start.edge), start_length - start.distance, Arc { edge: start.edge, reversed: false }, None);
    open(work, from_of(start.edge), start.distance, Arc { edge: start.edge, reversed: true }, None);

    let mut best_cost = f64::INFINITY;
    let mut best: Option<(usize, Arc)> = None;
    let mut expansions = 0;

    while let Some((estimate, node)) = work.heap.pop() {
        // Rien au-delà ne peut faire mieux que ce qu'on tient déjà : l'heuristique ne surestimant
        // jamais, l'estimation du sommet du tas minore tout ce qui reste.
        if estimate >= best_cost {
            break;
        }
        // Un carrefour atteint plus tard par un chemin plus court a été réempilé : cette entrée-ci est
        // périmée, et le tas n'a pas de quoi l'effacer.
        if work.nodes[node].closed == generation {
            continue;
        }
        work.nodes[node].closed = generation;

        expansions += 1;
        if expansions > max_expansions {
            break;
        }

        let cost = work.nodes[node].cost;
        if let Some((exit, arc)) = exit_cost(node).filter(|(exit, _)| cost + exit < best_cost) {
            best_cost = cost + exit;
            best = Some((node, arc));
        }

        for &arc in &graph.arc_edges[graph.arc_start[node] as usize..graph.arc_start[node + 1] as usize] {
            let arc = Arc { edge: (arc >> 1) as usize, reversed: arc & 1 == 1 };
            let next = if arc.reversed { from_of(arc.edge) } else { to_of(arc.edge) };
            if work.nodes[next].closed != generation {
                open(work, next, cost + length_of(arc.edge), arc, Some(node));
            }
        }
    }

    // Remontée du chemin : chaque carrefour retient l'arc par lequel on y est arrivé. Le tout premier
    // est le morceau de l'arête de départ, et le dernier celui de l'arête d'arrivée.
    let (last, exit) = best?;
    let mut arcs = vec![exit];
    let mut node = Some(last);
    while let Some(reached) = node.map(|node| &work.nodes[node]) {
        arcs.push(reached.arc);
        node = reached.previous;
    }
    arcs.reverse();
    Some(arcs)
}

/// Recompose la géométrie et la longueur à partir des arcs empruntés.
fn assemble(graph: &RoadGraph, start: RoadSnap, end: RoadSnap, arcs: &[Arc]) -> RoadRoute {
    let mut path = vec![start.point];
    let mut distance = 0.0;

    for (index, arc) in arcs.iter().enumerate() {
        let length = f64::from(graph.edge_lengths[arc.edge]);
        let (whole_from, whole_to) = if arc.reversed { (length, 0.0) } else { (0.0, length) };
        // Le premier arc commence où le départ s'est accroché, le dernier s'arrête où l'arrivée s'est
        // accrochée ; les autres se parcourent d'un bout à l'autre.
        let from = if index == 0 { start.distance } else { whole_from };
        let to = if index == arcs.len() - 1 { end.distance } else { whole_to };

        append_edge_portion(graph, arc.edge, from, to, &mut path);
        distance += (to - from).abs();
    }

    RoadRoute { path, distance, from: start, to: end }
}

/// Ajoute la portion d'arête comprise entre deux abscisses, dans l'ordre où on la parcourt.
///
/// Les abscisses se comptent toujours dans le sens du chemin d'origine ; c'est leur ordre qui dit le
/// sens de parcours. Le point de départ n'est pas ajouté — il l'a été par l'arc précédent, ou c'est
/// le projeté du départ.
fn append_edge_portion(graph: &RoadGraph, edge: usize, from: f64, to: f64, into: &mut Vec<Coordinates>) {
    let (low, high) = (from.min(to), from.max(to));
    let first = into.len();

    // Les sommets intermédiaires, pour ne retenir que ceux de la portion.
    let mut travelled = 0.0;
    let mut previous = graph.edge_point(edge, 0);
    for position in 1..graph.edge_point_count(edge) - 1 {
        let point = graph.edge_point(edge, position);
        travelled += haversine(previous, point);
        if travelled > low && travelled < high {
            into.push(point);
        }
        previous = point;
    }

    if to < from {
        into[first..].reverse();
    }
    into.push(point_at(graph, edge, to));
}

/// Le point d'une arête à une abscisse donnée.
fn point_at(graph: &RoadGraph, edge: usize, distance: f64) -> Coordinates {
    let last = graph.edge_point_count(edge) - 1;

    // Aux deux bouts, le carrefour lui-même et non son interpolation : les longueurs s'additionnent
    // en flottants, et un raccord placé à un millimètre du carrefour se verrait au point suivant.
    if distance <= 0.0 {
        return graph.edge_point(edge, 0);
    }
    if distance >= f64::from(graph.edge_lengths[edge]) {
        return graph.edge_point(edge, last);
    }

    let mut travelled = 0.0;
    let mut previous = graph.edge_point(edge, 0);
    for position in 1..=last {
        let point = graph.edge_point(edge, position);
        let length = haversine(previous, point);
        if travelled + length >= distance || position == last {
            let fraction = if length == 0.0 { 0.0 } else { ((distance - travelled) / length).clamp(0.0, 1.0) };
            return between(previous, point, fraction);
        }
        travelled += length;
        previous = point;
    }
    previous
}

/// Les tableaux de travail de la recherche, attachés au graphe et non à l'appel.
///
/// Remettre à zéro cent soixante mille cases à chaque jambe coûterait plus cher que la recherche elle-même :
/// une estampille par carrefour, comparée à celle de la recherche en cours, dit si sa valeur est de ce
/// tour-ci ou d'un tour précédent.
pub(super) struct Workspace {
    generation: u32,
    nodes: Vec<Reached>,
    heap: Heap,
}

/// Comment un carrefour a été atteint.
#[derive(Clone, Copy, Default)]
struct Reached {
    stamp: u32,
    closed: u32,
    cost: f64,
    arc: Arc,
    previous: Option<usize>,
}

impl Workspace {
    pub(super) fn new(node_count: usize) -> Self {
        Self { generation: 0, nodes: vec![Reached::default(); node_count], heap: Heap::default() }
    }
}

/// Une file d'attente triée par estimation, en tas binaire.
///
/// Un carrefour peut y figurer plusieurs fois, avec des estimations différentes : plutôt que de
/// chercher puis corriger son entrée, on en ajoute une meilleure et l'ancienne est reconnue périmée
/// quand elle ressort.
#[derive(Default)]
struct Heap(Vec<(f64, usize)>);

impl Heap {
    fn push(&mut self, priority: f64, value: usize) {
        let mut child = self.0.len();
        self.0.push((priority, value));
        while child > 0 {
            let parent = (child - 1) / 2;
            if self.0[parent].0 <= priority {
                break;
            }
            self.0.swap(child, parent);
            child = parent;
        }
    }

    fn pop(&mut self) -> Option<(f64, usize)> {
        if self.0.is_empty() {
            return None;
        }
        let top = self.0.swap_remove(0);
        let mut parent = 0;
        loop {
            let mut child = parent * 2 + 1;
            if child >= self.0.len() {
                break;
            }
            if child + 1 < self.0.len() && self.0[child + 1].0 < self.0[child].0 {
                child += 1;
            }
            if self.0[child].0 >= self.0[parent].0 {
                break;
            }
            self.0.swap(parent, child);
            parent = child;
        }
        Some(top)
    }
}

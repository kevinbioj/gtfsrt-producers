//! Construit le graphe routier que l'éditeur de déviations emploie pour accrocher un tracé aux rues.
//!
//! ```sh
//! cargo run --release -p gtfsrt-disruptions --bin build-road-graph -- --input seine_maritime-latest.osm.pbf
//! ```
//!
//! À lancer à la main, jamais au démarrage du producteur, qui n'a plus qu'à relire le résultat. L'extrait
//! `.osm.pbf` n'a pas sa place dans le dépôt ; le fichier produit, lui, va dans `.cache`, déjà monté en
//! volume.
//!
//! Le travail tient en trois temps : indexer tous les nœuds du fichier, retenir les chemins carrossables et
//! compter leurs nœuds, puis découper ces chemins en arêtes aux carrefours.
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use gtfsrt_disruptions::config::ROAD_GRAPH_PATH;
use gtfsrt_disruptions::routing::graph_format::{COORDINATE_SCALE, GraphBounds, GraphData};
use gtfsrt_disruptions::routing::read_osm_pbf::{OsmSink, Way, read_osm_pbf};
use gtfsrt_disruptions::utils::geometry::{Coordinates, haversine};
use gtfsrt_disruptions::utils::polyline::round;
use rustc_hash::FxHashSet;

/// Les valeurs de `highway` qui décrivent une voie carrossable.
///
/// Y figurent les voies réservées et les rues piétonnes : un autobus dévié y passe, et c'est
/// justement là que l'exploitation le fait passer. En sont exclus les cheminements où aucun véhicule
/// ne tient — trottoirs, pistes cyclables, escaliers, chemins agricoles — non pas comme une
/// restriction, mais parce qu'accrocher un tracé sur le trottoir plutôt que sur la rue qu'il longe
/// donnerait un itinéraire faux.
const DRIVABLE: [&str; 18] = [
    "motorway",
    "motorway_link",
    "trunk",
    "trunk_link",
    "primary",
    "primary_link",
    "secondary",
    "secondary_link",
    "tertiary",
    "tertiary_link",
    "unclassified",
    "residential",
    "living_street",
    "service",
    "busway",
    "bus_guideway",
    "pedestrian",
    "road",
];

/// Un chemin est-il une voie carrossable ?
///
/// AUCUNE restriction de circulation n'entre en ligne de compte — ni sens unique, ni interdiction
/// d'accès, ni voie privée. Un tracé de déviation n'est pas un itinéraire calculé pour un véhicule :
/// c'est un dessin que fait quelqu'un qui sait ce que l'exploitation a décidé. Une rue inversée le
/// temps d'un chantier, un accès de service ouvert pour l'occasion, une voie fermée à tous sauf aux
/// bus : le graphe doit les offrir, et c'est au dessinateur de trancher. Lui connaît l'arrêté,
/// OpenStreetMap non.
///
/// Seule la géométrie garde un droit de veto : une aire — parking, place — est une surface et non un
/// axe, et router sur son contour ferait faire des tours de pâté de maisons.
fn is_drivable_road(way: &Way) -> bool {
    let drivable = way.tag("highway").is_some_and(|highway| DRIVABLE.iter().any(|known| known.as_bytes() == highway));
    drivable && way.tag("area") != Some(b"yes")
}

struct Bbox {
    min_latitude: f64,
    min_longitude: f64,
    max_latitude: f64,
    max_longitude: f64,
}

struct Arguments {
    input: PathBuf,
    output: PathBuf,
    bbox: Option<Bbox>,
}

fn parse_arguments(mut arguments: impl Iterator<Item = String>) -> Result<Arguments> {
    let (mut input, mut output, mut bbox) = (None, PathBuf::from(ROAD_GRAPH_PATH), None);

    while let Some(name) = arguments.next() {
        let mut value = || arguments.next().with_context(|| format!("{name} attend une valeur."));
        match name.as_str() {
            "--input" => input = Some(value()?.into()),
            "--output" => output = value()?.into(),
            "--bbox" => {
                let parts: Result<Vec<f64>, _> = value()?.split(',').map(|part| part.trim().parse()).collect();
                let Ok(&[min_latitude, min_longitude, max_latitude, max_longitude]) = parts.as_deref() else {
                    bail!("--bbox attend « latMin,lonMin,latMax,lonMax ».");
                };
                bbox = Some(Bbox { min_latitude, min_longitude, max_latitude, max_longitude });
            }
            _ => bail!("Argument inconnu : {name}."),
        }
    }

    let input = input.context("--input attend le chemin d'un extrait .osm.pbf.")?;
    Ok(Arguments { input, output, bbox })
}

/// Les voies retenues, et les nœuds de l'extrait.
///
/// TOUS les nœuds du fichier y passent, et pas seulement ceux des routes : les chemins n'arrivent qu'après
/// eux, et l'on ne sait donc pas encore lesquels serviront. Sept millions et demi de nœuds tiennent en cent
/// vingt mégaoctets ; c'est le prix d'une passe unique.
///
/// Les identifiants arrivent triés — les nœuds « denses » les écrivent en écarts croissants, et les blocs
/// se suivent dans l'ordre. La recherche se fait donc par dichotomie, sans table de hachage, qui coûterait
/// ici plusieurs fois la place de l'index lui-même.
#[derive(Default)]
struct Roads {
    bbox: Option<Bbox>,
    node_ids: Vec<i64>,
    latitudes: Vec<i32>,
    longitudes: Vec<i32>,
    /// Combien de fois une voie passe par chaque nœud, comptées jusqu'à deux : au-delà, seul importe que le
    /// nœud soit un carrefour. Vide avant le premier chemin.
    usage: Vec<u8>,
    ways: Vec<Vec<u32>>,
    incomplete: usize,
    outside: usize,
}

impl Roads {
    fn inside(&self, bbox: &Bbox, node: u32) -> bool {
        let Coordinates { latitude, longitude } = self.coordinates(node);
        latitude >= bbox.min_latitude
            && latitude <= bbox.max_latitude
            && longitude >= bbox.min_longitude
            && longitude <= bbox.max_longitude
    }

    fn coordinates(&self, node: u32) -> Coordinates {
        Coordinates {
            latitude: f64::from(self.latitudes[node as usize]) / COORDINATE_SCALE,
            longitude: f64::from(self.longitudes[node as usize]) / COORDINATE_SCALE,
        }
    }
}

impl OsmSink for Roads {
    fn node(&mut self, id: i64, latitude: f64, longitude: f64) -> Result<()> {
        if !self.usage.is_empty() {
            bail!("Nœud rencontré après un chemin : trier l'extrait avec osmium.");
        }
        if self.node_ids.last().is_some_and(|last| id <= *last) {
            bail!("Identifiants de nœuds non croissants : trier l'extrait avec osmium.");
        }

        self.node_ids.push(id);
        self.latitudes.push(round(latitude * COORDINATE_SCALE) as i32);
        self.longitudes.push(round(longitude * COORDINATE_SCALE) as i32);
        Ok(())
    }

    fn way(&mut self, way: Way) -> Result<()> {
        if !is_drivable_road(&way) {
            return Ok(());
        }

        // Le premier chemin clôt l'index des nœuds : rien n'y sera plus ajouté.
        if self.usage.is_empty() {
            self.usage = vec![0; self.node_ids.len()];
        }

        let references = way.references()?;
        let (Some(first), Some(last)) = (references.first(), references.last().filter(|_| references.len() >= 2))
        else {
            return Ok(());
        };
        let rank = |id: &i64| self.node_ids.binary_search(id).ok().map(|rank| rank as u32);

        // Un chemin dont un nœud manque déborde l'extrait. Le couper serait pire que l'écarter :
        // on obtiendrait une rue qui s'arrête au milieu de nulle part.
        let nodes: Option<Vec<u32>> = references.iter().map(rank).collect();
        let (Some(nodes), Some(first), Some(last)) = (nodes, rank(first), rank(last)) else {
            self.incomplete += 1;
            return Ok(());
        };

        if self.bbox.as_ref().is_some_and(|bbox| !nodes.iter().any(|node| self.inside(bbox, *node))) {
            self.outside += 1;
            return Ok(());
        }

        for node in &nodes {
            let usage = &mut self.usage[*node as usize];
            *usage = (*usage + 1).min(2);
        }
        // Les deux bouts d'un chemin sont des carrefours par construction — c'est là que s'arrête
        // l'arête, même si aucun autre chemin n'y aboutit.
        self.usage[first as usize] = 2;
        self.usage[last as usize] = 2;
        self.ways.push(nodes);
        Ok(())
    }
}

fn main() -> Result<()> {
    let Arguments { input, output, bbox } = parse_arguments(env::args().skip(1))?;
    let started = Instant::now();

    let mut roads = Roads { bbox, ..Default::default() };
    read_osm_pbf(&fs::read(&input).with_context(|| input.display().to_string())?, &mut roads)?;
    if roads.ways.is_empty() {
        bail!("Aucune route trouvée dans cet extrait.");
    }

    let but = |count: usize, what: &str| if count > 0 { format!(", {} {what}", grouped(count)) } else { String::new() };
    println!(
        "✓ {} nœuds indexés, {} chemins retenus{}{}.",
        grouped(roads.node_ids.len()),
        grouped(roads.ways.len()),
        but(roads.incomplete, "incomplets écartés"),
        but(roads.outside, "hors emprise"),
    );

    let (graph, total_length) = build_graph(&roads);
    let file = graph.encoded();
    if let Some(folder) = output.parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(&output, &file)?;

    println!(
        "✓ {} carrefours, {} arêtes, {} points de géométrie, {} km de voirie.",
        grouped(graph.node_latitudes.len()),
        grouped(graph.edge_from.len()),
        grouped(graph.geometry_latitudes.len()),
        grouped(total_length.round() as usize),
    );
    println!("✓ Grille {} × {}, {} appartenances.", graph.columns, graph.rows, grouped(graph.cell_edges.len()));
    println!("✓ {} — {:.1} Mo en {:.1} s.", output.display(), file.len() as f64 / 1e6, started.elapsed().as_secs_f64());
    Ok(())
}

/// Un entier, ses milliers séparés d'une espace fine.
fn grouped(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push('\u{202f}');
        }
        out.push(digit);
    }
    out
}

/// Découpe chaque chemin aux carrefours ; rend le graphe, et la longueur de voirie en kilomètres.
///
/// Un nœud vu par deux chemins, ou deux fois par le même, ouvre et ferme une arête ; les autres restent de
/// la géométrie intermédiaire, conservée telle quelle — c'est elle qui fait qu'un tracé accroché épouse la
/// courbe de la rue au lieu de la couper en corde.
fn build_graph(roads: &Roads) -> (GraphData, f64) {
    let used = || roads.ways.iter().flatten().map(|node| *node as usize);
    let latitudes = || used().map(|node| roads.latitudes[node]);
    let longitudes = || used().map(|node| roads.longitudes[node]);
    let mut graph = GraphData {
        bounds: GraphBounds {
            min_latitude: latitudes().min().unwrap_or(0),
            min_longitude: longitudes().min().unwrap_or(0),
            max_latitude: latitudes().max().unwrap_or(0),
            max_longitude: longitudes().max().unwrap_or(0),
        },
        columns: 0,
        rows: 0,
        node_latitudes: Vec::new(),
        node_longitudes: Vec::new(),
        edge_from: Vec::new(),
        edge_to: Vec::new(),
        edge_lengths: Vec::new(),
        edge_geometry_start: Vec::new(),
        geometry_latitudes: Vec::new(),
        geometry_longitudes: Vec::new(),
        arc_start: Vec::new(),
        arc_edges: Vec::new(),
        cell_start: Vec::new(),
        cell_edges: Vec::new(),
    };

    // Le rang d'un nœud du graphe, attribué à la première arête qui l'emploie : les carrefours sont
    // vingt fois moins nombreux que les nœuds du fichier, et les numéroter à part rend la liste
    // d'adjacence compacte.
    let mut ranks: Vec<Option<u32>> = vec![None; roads.usage.len()];
    let mut rank = |graph: &mut GraphData, node: u32| {
        *ranks[node as usize].get_or_insert_with(|| {
            graph.node_latitudes.push(roads.latitudes[node as usize]);
            graph.node_longitudes.push(roads.longitudes[node as usize]);
            graph.node_latitudes.len() as u32 - 1
        })
    };

    let mut total_length = 0.0;
    for way in &roads.ways {
        let mut anchor = 0;
        for (position, &node) in way.iter().enumerate().skip(1) {
            if roads.usage[node as usize] < 2 {
                continue;
            }

            // Une arête sans longueur — deux fois le même nœud à la suite — ne décrit rien.
            if position == anchor + 1 && way[anchor] == node {
                anchor = position;
                continue;
            }

            let from = rank(&mut graph, way[anchor]);
            let to = rank(&mut graph, node);
            graph.edge_from.push(from);
            graph.edge_to.push(to);
            graph.edge_geometry_start.push(graph.geometry_latitudes.len() as u32);

            let steps = way[anchor..=position].windows(2);
            let mut length = 0.0;
            for step in steps {
                length += haversine(roads.coordinates(step[0]), roads.coordinates(step[1]));
            }
            for &interior in &way[anchor + 1..position] {
                graph.geometry_latitudes.push(roads.latitudes[interior as usize]);
                graph.geometry_longitudes.push(roads.longitudes[interior as usize]);
            }

            // Les longueurs se mesurent en double et se rangent en simple : un kilomètre au millimètre près,
            // là où l'on compare des itinéraires de quelques kilomètres.
            graph.edge_lengths.push(length as f32);
            total_length += length;
            anchor = position;
        }
    }
    graph.edge_geometry_start.push(graph.geometry_latitudes.len() as u32);

    build_grid(&mut graph);
    build_arcs(&mut graph);
    (graph, total_length)
}

/// La grille d'accrochage : quelles arêtes traversent quelle maille.
///
/// Sa finesse se déduit du réseau plutôt que d'être fixée en mètres — environ quatre mailles par
/// arête. Un extrait rural et un extrait urbain donnent alors des mailles de tailles différentes mais
/// une densité comparable, et c'est la densité qui décide du coût d'un accrochage.
fn build_grid(graph: &mut GraphData) {
    let bounds = graph.bounds;
    let (min_latitude, min_longitude) = (f64::from(bounds.min_latitude), f64::from(bounds.min_longitude));
    let max_latitude = f64::from(bounds.max_latitude);
    let span_latitude = (max_latitude - min_latitude).max(1.0);
    let span_longitude = (f64::from(bounds.max_longitude) - min_longitude).max(1.0);

    let middle = (min_latitude + max_latitude) / 2.0 / COORDINATE_SCALE * (std::f64::consts::PI / 180.0);
    let width = span_longitude * middle.cos();

    let target = (graph.edge_from.len() * 4).max(1) as f64;
    let rows = (target * span_latitude / width).sqrt().round().max(1.0);
    let columns = (target / rows).round().max(1.0);
    (graph.rows, graph.columns) = (rows as usize, columns as usize);

    let column = |longitude: i32| {
        let position = ((f64::from(longitude) - min_longitude) / span_longitude * columns).floor();
        position.clamp(0.0, columns - 1.0) as usize
    };
    let row = |latitude: i32| {
        let position = ((f64::from(latitude) - min_latitude) / span_latitude * rows).floor();
        position.clamp(0.0, rows - 1.0) as usize
    };

    // Les couples maille-arête, dans l'ordre des arêtes.
    let mut memberships: Vec<(usize, u32)> = Vec::new();
    let mut seen: FxHashSet<usize> = FxHashSet::default();
    for edge in 0..graph.edge_from.len() {
        seen.clear();
        let (from, to) = (graph.edge_from[edge] as usize, graph.edge_to[edge] as usize);
        let interior = graph.edge_geometry_start[edge] as usize..graph.edge_geometry_start[edge + 1] as usize;
        let mut previous = (graph.node_latitudes[from], graph.node_longitudes[from]);
        let points = interior
            .map(|step| (graph.geometry_latitudes[step], graph.geometry_longitudes[step]))
            .chain([(graph.node_latitudes[to], graph.node_longitudes[to])]);

        for point in points {
            // Toutes les mailles du rectangle qui englobe le segment : une seule le plus souvent, deux
            // ou trois quand il en franchit une frontière.
            let (a, b) = (column(previous.1), column(point.1));
            let (c, d) = (row(previous.0), row(point.0));
            for y in c.min(d)..=c.max(d) {
                for x in a.min(b)..=a.max(b) {
                    let cell = y * graph.columns + x;
                    if seen.insert(cell) {
                        memberships.push((cell, edge as u32));
                    }
                }
            }
            previous = point;
        }
    }

    (graph.cell_start, graph.cell_edges) = compress(graph.columns * graph.rows, &memberships);
}

/// La liste d'adjacence : pour chaque carrefour, les arêtes qui y aboutissent.
///
/// Chaque arête y figure DEUX fois — une par extrémité — car elle se parcourt dans les deux sens, quoi qu'en
/// dise OpenStreetMap (cf. [`is_drivable_road`]). Son rang porte le sens de parcours dans son bit de poids
/// faible : l'explorateur sait ainsi, sans rien relire, s'il la prend à l'endroit ou à l'envers, et donc
/// par quel bout il en ressort.
fn build_arcs(graph: &mut GraphData) {
    let ends = graph.edge_from.iter().zip(&graph.edge_to).enumerate();
    let arcs: Vec<(usize, u32)> = ends
        .flat_map(|(edge, (from, to))| [(*from as usize, edge as u32 * 2), (*to as usize, edge as u32 * 2 + 1)])
        .collect();
    (graph.arc_start, graph.arc_edges) = compress(graph.node_latitudes.len(), &arcs);
}

/// Range des couples (propriétaire, valeur) en compression creuse, l'ordre des valeurs de chacun conservé.
fn compress(owners: usize, pairs: &[(usize, u32)]) -> (Vec<u32>, Vec<u32>) {
    let mut start = vec![0u32; owners + 1];
    for (owner, _) in pairs {
        start[owner + 1] += 1;
    }
    for owner in 0..owners {
        start[owner + 1] += start[owner];
    }

    let mut cursor = start.clone();
    let mut values = vec![0; pairs.len()];
    for (owner, value) in pairs {
        values[cursor[*owner] as usize] = *value;
        cursor[*owner] += 1;
    }
    (start, values)
}

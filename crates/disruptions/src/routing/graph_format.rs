//! La disposition du graphe routier sur disque, seule chose que l'outil de construction et le chargeur ont
//! à partager.
//!
//! Le fichier est fait pour être relu SANS être interprété : un en-tête de taille fixe donne les compteurs,
//! dont se déduit la position de chaque section, et le chargement se réduit à recopier des tableaux
//! d'entiers en petit-boutiste. C'est ce qui fait tenir trois cent mille arêtes dans quelques dizaines de
//! mégaoctets.
use anyhow::{Context, Result, bail};

pub const GRAPH_MAGIC: &[u8; 8] = b"TCARGRPH";

/// À incrémenter dès que la disposition change : un fichier d'une autre version est REFUSÉ, pas
/// deviné.
///
/// 2 — les sens de circulation disparaissent. Une arête se parcourt dans les deux sens, et la liste
///     d'adjacence porte les deux arcs de chacune. Un graphe de version 1 n'aurait, lui, que l'arc
///     autorisé : le relire en croyant qu'il les a tous donnerait un réseau silencieusement amputé.
pub const GRAPH_VERSION: u32 = 2;

pub const GRAPH_HEADER_LENGTH: usize = 64;

/// Les coordonnées sont stockées en entiers de dix-millionièmes de degré : un centimètre de
/// résolution, largement au-delà de la précision d'OpenStreetMap, et la moitié de la place d'un
/// flottant double.
pub const COORDINATE_SCALE: f64 = 1e7;

/// L'emprise du graphe, en dix-millionièmes de degré : c'est elle qui cale la grille.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GraphBounds {
    pub min_latitude: i32,
    pub min_longitude: i32,
    pub max_latitude: i32,
    pub max_longitude: i32,
}

/// Le graphe tel qu'il se range. Les trois listes en « start » sont des index de compression creuse : le
/// terme d'indice `i` donne où commence ce qui appartient à `i`, et le terme suivant où cela s'arrête. D'où
/// la sentinelle finale, et d'où l'absence de longueurs à stocker.
#[derive(Debug, PartialEq)]
pub struct GraphData {
    pub bounds: GraphBounds,
    pub columns: usize,
    pub rows: usize,

    pub node_latitudes: Vec<i32>,
    pub node_longitudes: Vec<i32>,

    pub edge_from: Vec<u32>,
    pub edge_to: Vec<u32>,
    /// Longueur de l'arête, en kilomètres.
    pub edge_lengths: Vec<f32>,

    /// Les points intermédiaires de l'arête `i` vont de `[i]` à `[i + 1]`.
    pub edge_geometry_start: Vec<u32>,
    pub geometry_latitudes: Vec<i32>,
    pub geometry_longitudes: Vec<i32>,

    /// Les arêtes qui aboutissent au carrefour `i`, chacune `(arête × 2) | sens inverse`. Toute arête y
    /// figure par ses deux bouts — aucune restriction de circulation n'entre en ligne de compte (cf.
    /// `is_drivable_road`).
    pub arc_start: Vec<u32>,
    pub arc_edges: Vec<u32>,

    /// Les arêtes qui traversent la maille `i`.
    pub cell_start: Vec<u32>,
    pub cell_edges: Vec<u32>,
}

/// Un terme de quatre octets, en petit-boutiste.
trait Term: Copy {
    fn read(bytes: [u8; 4]) -> Self;
    fn write(self) -> [u8; 4];
}

macro_rules! terms {
    ($($type:ty)+) => {$(
        impl Term for $type {
            fn read(bytes: [u8; 4]) -> Self {
                Self::from_le_bytes(bytes)
            }

            fn write(self) -> [u8; 4] {
                self.to_le_bytes()
            }
        }
    )+};
}
terms!(i32 u32 f32);

impl GraphData {
    pub fn encoded(&self) -> Vec<u8> {
        let count = |length: usize| length as u32;
        let mut out = GRAPH_MAGIC.to_vec();
        push(
            &mut out,
            &[
                GRAPH_VERSION,
                count(self.node_latitudes.len()),
                count(self.edge_from.len()),
                count(self.geometry_latitudes.len()),
                count(self.arc_edges.len()),
                count(self.cell_edges.len()),
            ],
        );
        let bounds = self.bounds;
        push(&mut out, &[bounds.min_latitude, bounds.min_longitude, bounds.max_latitude, bounds.max_longitude]);
        push(&mut out, &[count(self.columns), count(self.rows)]);
        out.resize(GRAPH_HEADER_LENGTH, 0);

        section(&mut out, &self.node_latitudes);
        section(&mut out, &self.node_longitudes);
        section(&mut out, &self.edge_from);
        section(&mut out, &self.edge_to);
        section(&mut out, &self.edge_lengths);
        section(&mut out, &self.edge_geometry_start);
        section(&mut out, &self.geometry_latitudes);
        section(&mut out, &self.geometry_longitudes);
        section(&mut out, &self.arc_start);
        section(&mut out, &self.arc_edges);
        section(&mut out, &self.cell_start);
        section(&mut out, &self.cell_edges);
        out
    }

    /// Relit un graphe, et refuse tout ce qui n'est pas exactement ce que ce module sait lire.
    pub fn decode(file: &[u8]) -> Result<Self> {
        if file.len() < GRAPH_HEADER_LENGTH || !file.starts_with(GRAPH_MAGIC) {
            bail!("Ce fichier n'est pas un graphe routier.");
        }
        let natural = |offset: usize| u32::read(four(&file[offset..]));
        let integer = |offset: usize| i32::read(four(&file[offset..]));

        let version = natural(8);
        if version != GRAPH_VERSION {
            bail!("Graphe routier en version {version}, attendue {GRAPH_VERSION} : le reconstruire.");
        }

        let count = |offset: usize| natural(offset) as usize;
        let (nodes, edges, geometry, arcs, cell_edges) = (count(12), count(16), count(20), count(24), count(28));
        let (columns, rows) = (count(48), count(52));
        let mut sections = Sections { file, offset: GRAPH_HEADER_LENGTH };
        Ok(Self {
            bounds: GraphBounds {
                min_latitude: integer(32),
                min_longitude: integer(36),
                max_latitude: integer(40),
                max_longitude: integer(44),
            },
            columns,
            rows,
            node_latitudes: sections.next(nodes)?,
            node_longitudes: sections.next(nodes)?,
            edge_from: sections.next(edges)?,
            edge_to: sections.next(edges)?,
            edge_lengths: sections.next(edges)?,
            edge_geometry_start: sections.next(edges + 1)?,
            geometry_latitudes: sections.next(geometry)?,
            geometry_longitudes: sections.next(geometry)?,
            arc_start: sections.next(nodes + 1)?,
            arc_edges: sections.next(arcs)?,
            cell_start: sections.next(columns * rows + 1)?,
            cell_edges: sections.next(cell_edges)?,
        })
    }
}

/// Chaque section commence sur un multiple de huit.
fn section<T: Term>(out: &mut Vec<u8>, values: &[T]) {
    out.resize(out.len().next_multiple_of(8), 0);
    push(out, values);
}

fn push<T: Term>(out: &mut Vec<u8>, values: &[T]) {
    out.extend(values.iter().flat_map(|value| value.write()));
}

fn four(bytes: &[u8]) -> [u8; 4] {
    [bytes[0], bytes[1], bytes[2], bytes[3]]
}

struct Sections<'a> {
    file: &'a [u8],
    offset: usize,
}

impl Sections<'_> {
    fn next<T: Term>(&mut self, length: usize) -> Result<Vec<T>> {
        let start = self.offset.next_multiple_of(8);
        self.offset = start + length * 4;
        let bytes = self
            .file
            .get(start..self.offset)
            .context("Graphe routier tronqué : le reconstruire avec build-road-graph.")?;
        Ok(bytes.as_chunks::<4>().0.iter().map(|bytes| T::read(*bytes)).collect())
    }
}

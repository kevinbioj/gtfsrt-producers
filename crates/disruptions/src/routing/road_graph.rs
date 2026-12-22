//! Le graphe routier en mémoire.
use std::f64::consts::PI;
use std::fs;
use std::io::ErrorKind;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Result;

use super::graph_format::{COORDINATE_SCALE, GraphData};
use super::route_on_road::Workspace;
use crate::utils::geometry::Coordinates;
use crate::utils::polyline::round;

pub struct RoadGraph {
    data: GraphData,
    /// Étendue d'une maille, en dix-millionièmes de degré.
    latitude_step: f64,
    longitude_step: f64,
    /// Côté le plus court d'une maille, en kilomètres : de quoi borner une recherche par anneaux.
    pub cell_reach: f64,
    pub(super) workspace: Mutex<Workspace>,
}

impl Deref for RoadGraph {
    type Target = GraphData;

    fn deref(&self) -> &GraphData {
        &self.data
    }
}

impl RoadGraph {
    pub fn new(data: GraphData) -> Self {
        let bounds = data.bounds;
        let (min_latitude, max_latitude) = (f64::from(bounds.min_latitude), f64::from(bounds.max_latitude));
        let latitude_step = (max_latitude - min_latitude) / data.rows as f64;
        let longitude_step = (f64::from(bounds.max_longitude) - f64::from(bounds.min_longitude)) / data.columns as f64;
        let middle = (min_latitude + max_latitude) / 2.0 / COORDINATE_SCALE * PI / 180.0;
        let height = latitude_step / COORDINATE_SCALE * 111.32;
        let width = longitude_step / COORDINATE_SCALE * 111.32 * middle.cos();

        Self {
            latitude_step,
            longitude_step,
            cell_reach: if width > 0.0 { height.min(width) } else { height },
            workspace: Mutex::new(Workspace::new(data.node_latitudes.len())),
            data,
        }
    }

    /// Ouvre le graphe.
    ///
    /// Fichier absent : `None`, et l'accrochage sera simplement indisponible — c'est un déploiement normal,
    /// et rien d'autre dans le producteur n'en dépend. Fichier présent mais illisible ou d'une autre
    /// version : c'est une ERREUR. Ce n'est plus un mode dégradé mais une erreur de déploiement, et la taire
    /// reviendrait à router sur des données qu'on n'a pas comprises.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        match fs::read(path) {
            Ok(file) => Ok(Some(Self::new(GraphData::decode(&file)?))),
            Err(cause) if cause.kind() == ErrorKind::NotFound => Ok(None),
            Err(cause) => Err(cause.into()),
        }
    }

    /// Le nombre de points d'une arête, ses deux carrefours compris.
    pub fn edge_point_count(&self, edge: usize) -> usize {
        (self.edge_geometry_start[edge + 1] - self.edge_geometry_start[edge]) as usize + 2
    }

    /// Le point d'indice `position` de l'arête, dans le sens du chemin d'origine.
    pub fn edge_point(&self, edge: usize, position: usize) -> Coordinates {
        if position == 0 {
            return self.node(self.edge_from[edge] as usize);
        }
        if position == self.edge_point_count(edge) - 1 {
            return self.node(self.edge_to[edge] as usize);
        }

        let index = self.edge_geometry_start[edge] as usize + position - 1;
        place(self.geometry_latitudes[index], self.geometry_longitudes[index])
    }

    /// Les points de l'arête, ses deux carrefours compris.
    pub fn edge_points(&self, edge: usize) -> impl Iterator<Item = Coordinates> {
        (0..self.edge_point_count(edge)).map(move |position| self.edge_point(edge, position))
    }

    pub fn node(&self, node: usize) -> Coordinates {
        place(self.node_latitudes[node], self.node_longitudes[node])
    }

    /// La colonne d'une longitude, bornée à la grille.
    pub fn grid_column(&self, longitude: f64) -> usize {
        cell_of(longitude, self.bounds.min_longitude, self.longitude_step, self.columns)
    }

    /// La ligne d'une latitude, bornée à la grille.
    pub fn grid_row(&self, latitude: f64) -> usize {
        cell_of(latitude, self.bounds.min_latitude, self.latitude_step, self.rows)
    }
}

fn place(latitude: i32, longitude: i32) -> Coordinates {
    Coordinates { latitude: f64::from(latitude) / COORDINATE_SCALE, longitude: f64::from(longitude) / COORDINATE_SCALE }
}

fn cell_of(coordinate: f64, origin: i32, step: f64, count: usize) -> usize {
    let scaled = round(coordinate * COORDINATE_SCALE) - i64::from(origin);
    // Une conversion vers `usize` ramène déjà les négatifs à zéro.
    ((scaled as f64 / step).floor() as usize).min(count - 1)
}

/// Le graphe, ouvert paresseusement.
///
/// Sa présence est constatée au démarrage — il faut bien la dire à l'éditeur — mais ses octets attendent le
/// premier accrochage : un producteur dont personne n'ouvre l'administration ne paie alors rien, ni en
/// mémoire ni en temps de démarrage.
pub struct RoadGraphHandle {
    path: PathBuf,
    /// Connue dès le démarrage, sans rien lire.
    pub available: bool,
    graph: Mutex<Option<Arc<RoadGraph>>>,
}

impl RoadGraphHandle {
    pub fn find(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let available = path.exists();
        if available {
            println!("➔ Road graph found at {}, loaded on first use.", path.display());
        } else {
            eprintln!("✘ Road graph missing at {} — detour path snapping disabled.", path.display());
        }
        Self { path, available, graph: Mutex::default() }
    }

    /// Le graphe, ouvert à la première demande.
    pub fn graph(&self) -> Result<Option<Arc<RoadGraph>>> {
        let mut graph = self.graph.lock().unwrap_or_else(PoisonError::into_inner);
        if self.available && graph.is_none() {
            *graph = RoadGraph::load(&self.path)?.map(Arc::new);
        }
        Ok(graph.clone())
    }
}

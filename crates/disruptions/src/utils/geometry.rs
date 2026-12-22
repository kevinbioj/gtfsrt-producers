use gtfsrt_common::gtfs_rt::Position;
use serde::{Deserialize, Serialize};

/// Rayon moyen de la Terre, en kilomètres. Toutes les distances de ce module sont exprimées ainsi.
const EARTH_RADIUS: f64 = 6371.0088;

const DEGREES_TO_RADIANS: f64 = std::f64::consts::PI / 180.0;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Coordinates {
    pub latitude: f64,
    pub longitude: f64,
}

/// Où se trouve un véhicule, d'après la position que porte un message. Une coordonnée absente vaut 0.
pub fn coordinates_of(position: &Position) -> Coordinates {
    let coordinate = |value: Option<f32>| f64::from(value.unwrap_or(0.0));
    Coordinates { latitude: coordinate(position.latitude), longitude: coordinate(position.longitude) }
}

/// Une polyligne et l'abscisse curviligne de chacun de ses points depuis l'origine, en colonnes : les
/// tracés du GTFS comptent deux cent mille points, qu'autant d'objets feraient peser quatre fois plus.
#[derive(Clone, Debug, Default)]
pub struct Polyline {
    pub points: Vec<Coordinates>,
    /// Abscisse de chaque point, cumulée d'un point au suivant à vol d'oiseau.
    pub distances: Vec<f64>,
}

impl Polyline {
    pub fn new(points: Vec<Coordinates>) -> Self {
        let mut distance = 0.0;
        let mut distances = Vec::with_capacity(points.len());
        for (index, point) in points.iter().enumerate() {
            if index > 0 {
                distance += haversine(points[index - 1], *point);
            }
            distances.push(distance);
        }
        Self { points, distances }
    }

    /// Nombre de points.
    pub fn len(&self) -> usize {
        self.points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// Longueur totale, en kilomètres.
    pub fn extent(&self) -> f64 {
        self.distances.last().copied().unwrap_or(0.0)
    }
}

/// Distance à vol d'oiseau entre deux points.
pub fn haversine(from: Coordinates, to: Coordinates) -> f64 {
    let delta_latitude = (to.latitude - from.latitude) * DEGREES_TO_RADIANS;
    let delta_longitude = (to.longitude - from.longitude) * DEGREES_TO_RADIANS;

    let chord = (delta_latitude / 2.0).sin().powi(2)
        + (from.latitude * DEGREES_TO_RADIANS).cos()
            * (to.latitude * DEGREES_TO_RADIANS).cos()
            * (delta_longitude / 2.0).sin().powi(2);

    2.0 * EARTH_RADIUS * chord.sqrt().min(1.0).asin()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SegmentProjection {
    /// Écart entre le point et le segment.
    pub offset: f64,
    /// Où tombe le projeté sur le segment : 0 à son début, 1 à sa fin.
    pub fraction: f64,
}

/// Projette un point sur un segment.
///
/// Le calcul se fait dans un plan local calé sur la latitude du segment, et non sur la sphère : à
/// l'échelle d'un segment de shape — quelques dizaines de mètres — la déformation est très inférieure
/// au mètre, alors qu'un haversine par segment coûterait deux trigonométries de plus par point de
/// chaque shape, à chaque relevé de chaque véhicule.
pub fn project_on_segment(point: Coordinates, start: Coordinates, end: Coordinates) -> SegmentProjection {
    // Mètres par degré, à cette latitude : l'écartement des méridiens s'y resserre en cos(latitude).
    let per_longitude = EARTH_RADIUS * DEGREES_TO_RADIANS * (start.latitude * DEGREES_TO_RADIANS).cos();
    let per_latitude = EARTH_RADIUS * DEGREES_TO_RADIANS;

    // Repère centré sur le début du segment.
    let segment_x = (end.longitude - start.longitude) * per_longitude;
    let segment_y = (end.latitude - start.latitude) * per_latitude;
    let point_x = (point.longitude - start.longitude) * per_longitude;
    let point_y = (point.latitude - start.latitude) * per_latitude;

    // Segment dégénéré : deux points de shape confondus, le projeté ne peut être que leur position.
    let length_squared = segment_x * segment_x + segment_y * segment_y;
    if length_squared == 0.0 {
        return SegmentProjection { offset: point_x.hypot(point_y), fraction: 0.0 };
    }

    // Bornée à [0, 1] : au-delà, le projeté sortirait du segment et empiéterait sur le suivant.
    let fraction = ((point_x * segment_x + point_y * segment_y) / length_squared).clamp(0.0, 1.0);

    SegmentProjection { offset: (point_x - fraction * segment_x).hypot(point_y - fraction * segment_y), fraction }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeProjection {
    /// Abscisse curviligne du projeté sur la polyligne.
    pub distance: f64,
    /// Écart entre le point et la polyligne.
    pub offset: f64,
}

/// Une plage d'abscisses, bornes comprises.
#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub from: f64,
    pub to: f64,
}

/// Projette un point sur une polyligne, au segment qui en passe le plus près.
///
/// `window` restreint les segments examinés à une plage d'abscisses. Une shape qui repasse au même
/// endroit — boucle, tronçon emprunté dans les deux sens — offre sinon plusieurs projetés également
/// plausibles, que la seule position ne départage pas : la plage les départage par l'avancement déjà
/// connu du véhicule. Aucun segment dans la plage — véhicule retrouvé loin de là où on l'attendait —
/// et la polyligne entière est reprise.
pub fn project_on_shape(shape: &Polyline, point: Coordinates, window: Option<Window>) -> Option<ShapeProjection> {
    if shape.len() < 2 {
        return None;
    }
    let restricted = nearest_segment(shape, point, window);
    if restricted.is_some() || window.is_none() { restricted } else { nearest_segment(shape, point, None) }
}

/// Le segment le plus proche parmi ceux de la plage, ou parmi tous.
fn nearest_segment(shape: &Polyline, point: Coordinates, window: Option<Window>) -> Option<ShapeProjection> {
    let mut best: Option<(usize, SegmentProjection)> = None;

    for index in 0..shape.len() - 1 {
        if let Some(window) = window {
            if shape.distances[index + 1] < window.from {
                continue;
            }
            // Les abscisses ne font que croître : plus rien, au-delà, ne tombe dans la plage.
            if shape.distances[index] > window.to {
                break;
            }
        }

        let projection = project_on_segment(point, shape.points[index], shape.points[index + 1]);
        if best.is_none_or(|(_, best)| projection.offset < best.offset) {
            best = Some((index, projection));
        }
    }

    best.map(|(index, SegmentProjection { offset, fraction })| {
        let start = shape.distances[index];
        ShapeProjection { distance: start + (shape.distances[index + 1] - start) * fraction, offset }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(latitude: f64, longitude: f64) -> Coordinates {
        Coordinates { latitude, longitude }
    }

    #[test]
    fn a_window_picks_the_pass_of_a_shape_that_doubles_back() {
        let shape = Polyline::new(vec![at(49.0, 1.0), at(49.0, 1.1), at(49.0, 1.0)]);
        let point = at(49.0, 1.025);
        let half = shape.extent() / 2.0;

        let out = project_on_shape(&shape, point, None).unwrap();
        assert!((out.distance - half / 4.0).abs() < 1e-6);
        let back = project_on_shape(&shape, point, Some(Window { from: half * 1.1, to: half * 2.0 })).unwrap();
        assert!((back.distance - half * 1.75).abs() < 1e-6);
        // Aucun segment dans la plage : toute la polyligne est reprise.
        assert!(project_on_shape(&shape, point, Some(Window { from: 1e6, to: 2e6 })).is_some());
    }
}

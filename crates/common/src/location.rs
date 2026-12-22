//! Locates vehicles along the shape of their trip.

use std::{collections::HashMap, mem};

use crate::gtfs_rt::VehicleStopStatus;

const EARTH_RADIUS: f64 = 6_371_008.8;
/// Coordinates are held as integers, precise to a centimetre: a point takes half the memory it would otherwise.
const COORDINATE_SCALE: f64 = 1e7;

#[derive(Clone, Copy)]
pub struct ShapePoint {
    latitude: i32,
    longitude: i32,
    /// Distance travelled along the shape, in metres.
    distance: f32,
}

impl ShapePoint {
    pub fn new(latitude: f64, longitude: f64, distance: f64) -> Self {
        let scaled = |degrees: f64| (degrees * COORDINATE_SCALE).round() as i32;
        Self { latitude: scaled(latitude), longitude: scaled(longitude), distance: distance as f32 }
    }

    fn latitude(&self) -> f64 {
        f64::from(self.latitude) / COORDINATE_SCALE
    }

    fn longitude(&self) -> f64 {
        f64::from(self.longitude) / COORDINATE_SCALE
    }

    fn distance(&self) -> f64 {
        f64::from(self.distance)
    }
}

pub struct Shape(Box<[ShapePoint]>);

#[derive(Clone, Copy, Debug)]
pub struct Projection {
    /// Distance travelled along the shape, in metres.
    pub distance: f64,
    /// Gap between the position and the shape, in metres.
    pub offset: f64,
}

impl Shape {
    /// Points come along with their sequence, in any order.
    pub fn new(mut points: Vec<(f64, ShapePoint)>) -> Self {
        points.sort_by(|(a, _), (b, _)| a.total_cmp(b));
        Self(points.into_iter().map(|(_, point)| point).collect())
    }

    /// Projects a position onto the shape, ignoring the segments that end before `from_distance`: this settles the
    /// ambiguity of shapes that go through the same place several times (loops, round trips).
    pub fn project(&self, latitude: f64, longitude: f64, from_distance: f64) -> Option<Projection> {
        let first_segment = self.0.partition_point(|point| point.distance() <= from_distance).saturating_sub(1);
        let mut best: Option<Projection> = None;

        for segment in self.0[first_segment..].windows(2) {
            let [from, to] = segment else { continue };

            // Local equirectangular projection: the error is negligible at the scale of a segment
            let y_scale = EARTH_RADIUS.to_radians();
            let x_scale = from.latitude().to_radians().cos() * y_scale;
            let (segment_x, segment_y) =
                ((to.longitude() - from.longitude()) * x_scale, (to.latitude() - from.latitude()) * y_scale);
            let (point_x, point_y) = ((longitude - from.longitude()) * x_scale, (latitude - from.latitude()) * y_scale);

            let squared_length = segment_x * segment_x + segment_y * segment_y;
            let ratio = if squared_length == 0.0 {
                0.0
            } else {
                ((point_x * segment_x + point_y * segment_y) / squared_length).clamp(0.0, 1.0)
            };

            let offset = (point_x - ratio * segment_x).hypot(point_y - ratio * segment_y);
            if best.is_none_or(|best| offset < best.offset) {
                let distance = from.distance() + ratio * (to.distance() - from.distance());
                best = Some(Projection { distance, offset });
            }
        }

        best
    }
}

/// Distances, in metres.
#[derive(Clone, Copy)]
pub struct Thresholds {
    /// Remaining distance to the next stop under which the vehicle is deemed stopped at it.
    pub stopped_at_radius: f64,
    /// Remaining distance to the next stop under which the vehicle is deemed incoming.
    pub incoming_at_radius: f64,
    /// How far back a vehicle that is already located may be projected.
    pub backward_tolerance: f64,
    /// Largest gap between a vehicle and the shape of its trip, beyond which it is not located.
    pub max_shape_offset: f64,
}

/// A stop of a trip.
pub trait Stop {
    /// Distance travelled along the shape of the trip, in metres.
    fn distance(&self) -> Option<f64>;
}

/// The stop a vehicle is at, or going to.
pub struct CurrentStop<'a, S> {
    pub stop: &'a S,
    pub status: VehicleStopStatus,
}

struct State {
    trip_key: String,
    distance: f64,
}

/// Remembers where vehicles were, by id.
pub struct Locator {
    thresholds: Thresholds,
    states: HashMap<String, State>,
    next_states: HashMap<String, State>,
}

impl Locator {
    pub fn new(thresholds: Thresholds) -> Self {
        Self { thresholds, states: HashMap::new(), next_states: HashMap::new() }
    }

    /// Projects a position onto the shape of the trip of the vehicle. Returns nothing if the vehicle is too far from it: it
    /// is then diverted, or not running the trip it is given.
    ///
    /// `trip_key` identifies the trip on its service day: the previous projection is only a starting point on that trip.
    pub fn locate<'a, S: Stop>(
        &mut self,
        vehicle_id: &str,
        (latitude, longitude): (f64, f64),
        trip_key: &str,
        shape: &Shape,
        stops: &'a [S],
    ) -> Option<CurrentStop<'a, S>> {
        let Thresholds { stopped_at_radius, incoming_at_radius, backward_tolerance, max_shape_offset } =
            self.thresholds;
        let previous = self.states.get(vehicle_id).filter(|state| state.trip_key == trip_key);
        let from_distance = previous.map_or(f64::NEG_INFINITY, |state| state.distance - backward_tolerance);

        let projection = shape
            .project(latitude, longitude, from_distance)
            .filter(|projection| projection.offset <= max_shape_offset)?;
        let (stop, remaining) = current_stop(stops, projection.distance, stopped_at_radius)?;

        let status = if remaining <= stopped_at_radius {
            VehicleStopStatus::StoppedAt
        } else if remaining <= incoming_at_radius {
            VehicleStopStatus::IncomingAt
        } else {
            VehicleStopStatus::InTransitTo
        };

        let state = State { trip_key: trip_key.to_owned(), distance: projection.distance };
        self.next_states.insert(vehicle_id.to_owned(), state);
        Some(CurrentStop { stop, status })
    }

    /// Ends a cycle: forgets the vehicles that were not located during it.
    pub fn sweep(&mut self) {
        self.states = mem::take(&mut self.next_states);
    }
}

/// Finds the stop at a distance travelled along the shape, and the distance that remains to reach it.
///
/// A stopped vehicle may go past its stop by a few metres: it remains there, rather than going to the next one, until it
/// leaves its surroundings.
fn current_stop<S: Stop>(stops: &[S], distance: f64, stopped_at_radius: f64) -> Option<(&S, f64)> {
    let mut behind = None;
    for stop in stops {
        let Some(stop_distance) = stop.distance() else { continue };
        if stop_distance < distance {
            behind = Some((stop, stop_distance));
            continue;
        }
        return match behind {
            Some((behind, behind_distance)) if distance - behind_distance <= stopped_at_radius => Some((behind, 0.0)),
            _ => Some((stop, stop_distance - distance)),
        };
    }

    // Past the last stop, the vehicle is at its terminus
    behind.map(|(stop, _)| (stop, 0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const THRESHOLDS: Thresholds = Thresholds {
        stopped_at_radius: 30.0,
        incoming_at_radius: 100.0,
        backward_tolerance: 150.0,
        max_shape_offset: 200.0,
    };

    /// 0.01° of latitude, in metres.
    const STEP: f64 = 1111.95;

    struct Called(&'static str, f64);

    impl Stop for Called {
        fn distance(&self) -> Option<f64> {
            Some(self.1).filter(|distance| *distance >= 0.0)
        }
    }

    fn shape(points: &[(f64, f64, f64)]) -> Shape {
        // Shuffled on purpose
        let points = points.iter().enumerate().rev();
        Shape::new(points.map(|(index, point)| (index as f64, ShapePoint::new(point.0, point.1, point.2))).collect())
    }

    /// Goes north for two steps, then back slightly to the west.
    fn round_trip() -> Shape {
        let points = [(0.0, 0.0), (0.01, 0.0), (0.02, 0.0), (0.01, -0.0005), (0.0, -0.0005)];
        let points: Vec<_> =
            points.iter().enumerate().map(|(index, point)| (point.0, point.1, index as f64 * STEP)).collect();
        shape(&points)
    }

    #[test]
    fn projects_from_the_given_distance() {
        let project = |from| round_trip().project(0.005, 0.001, from).unwrap();
        assert!((project(0.0).distance - 0.5 * STEP).abs() < 1.0);
        assert!((project(0.0).offset - 111.2).abs() < 1.0);
        assert!((project(-150.0).distance - 0.5 * STEP).abs() < 1.0);
        assert!((project(1.5 * STEP).distance - 3.5 * STEP).abs() < 1.0);
    }

    #[test]
    fn needs_a_segment() {
        assert!(Shape::new(Vec::new()).project(0.0, 0.0, 0.0).is_none());
        assert!(round_trip().project(0.0, 0.0, 4.0 * STEP + 1.0).is_none());
    }

    #[test]
    fn finds_the_stop_around_a_distance() {
        let stops = [Called("A", 0.0), Called("?", -1.0), Called("B", 500.0), Called("C", 2400.0)];
        let find = |distance| {
            let (stop, remaining) = current_stop(&stops, distance, 30.0).unwrap();
            (stop.0, remaining)
        };
        assert_eq!(find(20.0), ("A", 0.0));
        assert_eq!(find(420.0), ("B", 80.0));
        assert_eq!(find(530.0), ("B", 0.0));
        assert_eq!(find(531.0), ("C", 1869.0));
        assert_eq!(find(2401.0), ("C", 0.0));
        assert!(current_stop::<Called>(&[], 0.0, 30.0).is_none());
    }

    #[test]
    fn tells_how_close_the_next_stop_is() {
        // B is at a longitude of 0.01, C at 0.02
        let shape = shape(&[(0.0, 0.0, 0.0), (0.0, 0.02, 2226.4)]);
        let stops = [Called("A", 0.0), Called("B", 1113.2), Called("C", 2226.4)];
        for (longitude, stop, status) in [
            (0.0, "A", VehicleStopStatus::StoppedAt),
            (0.0002, "A", VehicleStopStatus::StoppedAt),
            (0.002, "B", VehicleStopStatus::InTransitTo),
            (0.0095, "B", VehicleStopStatus::IncomingAt),
            (0.0099, "B", VehicleStopStatus::StoppedAt),
            (0.0101, "B", VehicleStopStatus::StoppedAt),
            (0.021, "C", VehicleStopStatus::StoppedAt),
        ] {
            let mut locator = Locator::new(THRESHOLDS);
            let found = locator.locate("V", (0.0, longitude), "T", &shape, &stops).unwrap();
            assert_eq!((found.stop.0, found.status), (stop, status), "{longitude}");
        }
    }

    /// On a round trip, the position alone is ambiguous: the previous one settles it.
    #[test]
    fn resumes_from_the_previous_position() {
        let shape = shape(&[
            (49.5, 0.0, 0.0),
            (49.5, 0.01, 1000.0),
            (49.502, 0.01, 1200.0),
            (49.5, 0.01, 1400.0),
            (49.5, 0.0, 2400.0),
        ]);
        let stops = [Called("A", 0.0), Called("B", 500.0), Called("C", 2400.0)];
        let mut locator = Locator::new(THRESHOLDS);
        let mut locate = |latitude, longitude, trip| {
            let found = locator.locate("V", (latitude, longitude), trip, &shape, &stops);
            let found = found.map(|current| (current.stop.0, current.status));
            locator.sweep();
            found
        };
        assert_eq!(locate(49.5, 0.0042, "T"), Some(("B", VehicleStopStatus::IncomingAt)));
        assert_eq!(locate(49.502, 0.01, "T"), Some(("C", VehicleStopStatus::InTransitTo)));
        assert_eq!(locate(49.5, 0.0042, "T"), Some(("C", VehicleStopStatus::InTransitTo)));
        // Another trip starts over
        assert_eq!(locate(49.5, 0.0042, "U"), Some(("B", VehicleStopStatus::IncomingAt)));
        // Too far from the shape, then forgotten
        assert_eq!(locate(49.6, 0.0042, "U"), None);
        assert!(locator.states.is_empty());
    }
}

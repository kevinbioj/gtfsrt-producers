//! Ce qui est retenu du GTFS : le tracé des courses, et les arrêts qui le jalonnent.

use std::{
    collections::{HashMap, HashSet},
    io::{Read, Seek},
    sync::Arc,
};

use anyhow::Result;
use gtfsrt_common::{
    gtfs::{Archive, Interner},
    location::{Shape, ShapePoint, Stop},
};

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct TripStop {
    pub sequence: u32,
    /// Abscisse curviligne, en décimètres : un entier se compare, ce qui permet de partager les dessertes.
    distance: i32,
    pub stop_id: Arc<str>,
}

impl Stop for TripStop {
    fn distance(&self) -> Option<f64> {
        Some(f64::from(self.distance) / 10.0)
    }
}

pub struct Trip {
    pub shape: Arc<Shape>,
    /// Triés, et partagés par toutes les courses qui ont la même desserte.
    pub stops: Arc<[TripStop]>,
}

pub struct Gtfs {
    trips: HashMap<Box<str>, Trip>,
}

impl Gtfs {
    pub fn import(archive: &mut Archive<impl Read + Seek>) -> Result<Self> {
        let mut points: HashMap<Box<str>, Vec<(f64, ShapePoint)>> = HashMap::new();
        let columns = ["shape_id", "shape_pt_lat", "shape_pt_lon", "shape_pt_sequence", "shape_dist_traveled"];
        archive.read("shapes.txt", columns, [], |[id, latitude, longitude, sequence, distance], []| {
            let point = ShapePoint::new(number(latitude), number(longitude), number(distance));
            entry(&mut points, id).push((number(sequence), point));
            Ok(())
        })?;
        let shapes: HashMap<_, _> = points.into_iter().map(|(id, points)| (id, Arc::new(Shape::new(points)))).collect();

        // Une course sans tracé ne permet de localiser personne
        let mut trips: HashMap<Box<str>, (Arc<Shape>, Vec<TripStop>)> = HashMap::new();
        archive.read("trips.txt", ["trip_id", "shape_id"], [], |[id, shape_id], []| {
            if let Some(shape) = shapes.get(shape_id) {
                trips.insert(id.into(), (shape.clone(), Vec::new()));
            }
            Ok(())
        })?;

        let mut stop_ids = Interner::default();
        let columns = ["trip_id", "stop_id", "stop_sequence", "shape_dist_traveled"];
        archive.read("stop_times.txt", columns, [], |[trip_id, stop_id, sequence, distance], []| {
            if let Some((_, stops)) = trips.get_mut(trip_id) {
                stops.push(TripStop {
                    sequence: number(sequence) as u32,
                    distance: (number(distance) * 10.0).round() as i32,
                    stop_id: stop_ids.intern(stop_id),
                });
            }
            Ok(())
        })?;

        let mut patterns: HashSet<Arc<[TripStop]>> = HashSet::new();
        let share = |(id, (shape, mut stops)): (Box<str>, (Arc<Shape>, Vec<TripStop>))| {
            stops.sort_by_key(|stop| stop.sequence);
            let stops = patterns.get(&*stops).cloned().unwrap_or_else(|| {
                let stops: Arc<[TripStop]> = stops.into();
                patterns.insert(stops.clone());
                stops
            });
            (id, Trip { shape, stops })
        };
        Ok(Self { trips: trips.into_iter().map(share).collect() })
    }

    pub fn trip(&self, id: &str) -> Option<&Trip> {
        self.trips.get(id)
    }
}

/// N'alloue la clé qu'à sa première apparition.
fn entry<'a, T: Default>(map: &'a mut HashMap<Box<str>, T>, key: &str) -> &'a mut T {
    if !map.contains_key(key) {
        map.insert(key.into(), T::default());
    }
    map.get_mut(key).expect("the entry was just inserted")
}

/// Une valeur vide vaut 0, une valeur illisible `NaN`.
fn number(value: &str) -> f64 {
    match value.trim() {
        "" => 0.0,
        value => value.parse().unwrap_or(f64::NAN),
    }
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::gtfs::testing::archive;

    use super::*;

    #[test]
    fn imports_an_archive_with_bom_quotes_and_unsorted_records() {
        let gtfs = Gtfs::import(&mut archive(&[
            ("trips.txt", "\u{feff}trip_id,trip_headsign,shape_id\nT1,\"Gare, quai \"\"A\"\"\",S1\nT2,,S1\nT3,,S2\n"),
            (
                "stop_times.txt",
                "trip_id,stop_id,stop_sequence,shape_dist_traveled\nT1,B,10,50.5\nT1,A,2,\n\nT3,A,1,0\n\
                 T2,A,2,0\nT2,B,10,50.5\n",
            ),
            (
                "shapes.txt",
                "shape_id,shape_pt_lat,shape_pt_lon,shape_pt_sequence,shape_dist_traveled\n\
                 S1,49.2,0.2,2,50.5\nS1,49.1,0.1,1,0\n",
            ),
        ]))
        .unwrap();

        let stops = &gtfs.trip("T1").unwrap().stops;
        let read: Vec<_> = stops.iter().map(|stop| (stop.sequence, &*stop.stop_id, stop.distance().unwrap())).collect();
        assert_eq!(read, [(2, "A", 0.0), (10, "B", 50.5)]);
        assert!(Arc::ptr_eq(stops, &gtfs.trip("T2").unwrap().stops));
        assert!(gtfs.trip("T3").is_none());
    }
}

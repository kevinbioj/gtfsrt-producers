use std::sync::LazyLock;

use gtfsrt_common::gtfs_rt::{VehiclePosition, WheelchairAccessible};
use gtfsrt_disruptions::utils::collections::{Id, Map};
use regex::Regex;
use serde::Deserialize;

use crate::config::TEOR_ROUTES;
use crate::http::fetch_json;

/// Un véhicule du parc, réduit à ce que la publication en exploite. `None` : la source ne sait pas.
#[derive(Clone, Debug, PartialEq)]
struct FleetVehicle {
    wheelchair_accessible: Option<bool>,
    teor_accessible: Option<bool>,
    license_plate: Option<String>,
}

/// Une entrée de `vehicles.json`.
#[derive(Deserialize)]
struct VehicleRecord {
    #[serde(rename = "ref")]
    reference: Option<String>,
    wheelchair_accessible: Option<bool>,
    teor_accessible: Option<bool>,
    license_plate: Option<String>,
}

/// Le parc des véhicules, dont se déduisent le `wheelchair_accessible` et la `license_plate` de chaque
/// position publiée.
#[derive(Default)]
pub struct VehicleFleet {
    vehicles: Map<Id, FleetVehicle>,
}

impl VehicleFleet {
    /// La position, son véhicule qualifié de son accessibilité et de son immatriculation. Sur une
    /// ligne du TEOR, c'est l'accessibilité aux quais TEOR qui prime ; ailleurs — et là où la
    /// première est inconnue —, l'accessibilité générale. Ce qui n'est pas connu est laissé tel quel.
    pub fn describe(&self, position: &mut VehiclePosition) {
        let Some(descriptor) = &mut position.vehicle else { return };
        let Some(vehicle) = descriptor.id.as_deref().and_then(|id| self.vehicles.get(id)) else { return };

        let route_id = position.trip.as_ref().and_then(|trip| trip.route_id.as_deref()).unwrap_or("");
        let teor_accessible = vehicle.teor_accessible.filter(|_| TEOR_ROUTES.contains(&route_id));
        if let Some(accessible) = teor_accessible.or(vehicle.wheelchair_accessible) {
            descriptor.wheelchair_accessible = Some(if accessible {
                WheelchairAccessible::WheelchairAccessible as i32
            } else {
                WheelchairAccessible::WheelchairInaccessible as i32
            });
        }
        if vehicle.license_plate.is_some() {
            descriptor.license_plate = vehicle.license_plate.clone();
        }
    }
}

/// Le parc, indexé comme les véhicules publiés : « TCAR:Vehicle:3101:LOC » → « TCAR:3101 »,
/// « TAE141 » → « TAE:141 ». `None` en cas d'échec : l'appelant garde le parc précédent.
pub async fn load_vehicle_fleet(url: &str) -> Option<VehicleFleet> {
    println!("➔ Fetching vehicle fleet.");
    match fetch_json::<Vec<VehicleRecord>>(url).await {
        Ok(records) => {
            let fleet = index_fleet(records);
            println!("✓ Loaded {} fleet vehicles.", fleet.vehicles.len());
            Some(fleet)
        }
        Err(cause) => {
            eprintln!("✘ Failed to update vehicle fleet! {cause:#}");
            None
        }
    }
}

fn index_fleet(records: Vec<VehicleRecord>) -> VehicleFleet {
    static REFERENCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("^([A-Z]+)(?::Vehicle:+([^:]+):LOC|([0-9]+))$").expect("motif valide"));

    let vehicles = records.into_iter().filter_map(|record| {
        let reference = record.reference?;
        let captures = REFERENCE.captures(&reference)?;
        let number = captures.get(2).or(captures.get(3))?.as_str();
        let vehicle = FleetVehicle {
            wheelchair_accessible: record.wheelchair_accessible,
            teor_accessible: record.teor_accessible,
            license_plate: record.license_plate.filter(|plate| !plate.is_empty()),
        };
        Some((format!("{}:{number}", &captures[1]).into(), vehicle))
    });
    VehicleFleet { vehicles: vehicles.collect() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtfsrt_common::gtfs_rt::{TripDescriptor, VehicleDescriptor};

    #[test]
    fn teor_platforms_come_first_on_teor_lines() {
        let fleet = index_fleet(
            serde_json::from_str(
                r#"[{"ref":"TCAR:Vehicle:3101:LOC","wheelchair_accessible":true,"teor_accessible":false,"license_plate":""},
                    {"ref":"TAE141","license_plate":"AB-123-CD"},{"ref":"autre"}]"#,
            )
            .unwrap(),
        );
        let described = |id: &str, route_id: &str| {
            let mut position = VehiclePosition {
                trip: Some(TripDescriptor { route_id: Some(route_id.into()), ..Default::default() }),
                vehicle: Some(VehicleDescriptor { id: Some(id.into()), ..Default::default() }),
                ..Default::default()
            };
            fleet.describe(&mut position);
            let vehicle = position.vehicle.unwrap();
            (vehicle.wheelchair_accessible, vehicle.license_plate)
        };
        assert_eq!(
            described("TCAR:3101", "TCAR:91"),
            (Some(WheelchairAccessible::WheelchairInaccessible as i32), None)
        );
        assert_eq!(described("TCAR:3101", "TCAR:41"), (Some(WheelchairAccessible::WheelchairAccessible as i32), None));
        assert_eq!(described("TAE:141", "TAE:A"), (None, Some("AB-123-CD".into())));
    }
}

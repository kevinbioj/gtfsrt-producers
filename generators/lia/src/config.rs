use std::time::Duration;

use anyhow::Result;
use gtfsrt_common::{location::Thresholds, runtime::env_or};

pub struct Config {
    pub gtfs_resource_url: String,
    pub trip_updates_url: String,
    pub vehicle_positions_url: String,
    pub poll_interval: Duration,
    pub service_alerts_url: String,
    pub alerts_poll_interval: Duration,
    /// Seuils de localisation des véhicules sur les tracés.
    pub thresholds: Thresholds,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            gtfs_resource_url: env_or("GTFS_RESOURCE_URL", "https://gtfs.bus-tracker.fr/076-lia.zip".to_owned())?,
            trip_updates_url: env_or(
                "TRIP_UPDATES_URL",
                "https://opendata.transports-lia.fr/gtfs-rt/TripUpdate.pb".to_owned(),
            )?,
            vehicle_positions_url: env_or(
                "VEHICLE_POSITIONS_URL",
                "https://opendata.transports-lia.fr/gtfs-rt/VehiclePosition.pb".to_owned(),
            )?,
            poll_interval: Duration::from_millis(env_or("POLL_INTERVAL_MS", 15_000)?),
            service_alerts_url: env_or(
                "SERVICE_ALERTS_URL",
                "https://api.maas-fr.cityway.fr/disrupt/api/v1/fr/disruptions?IncludeLines=true&OperatorsIds=25"
                    .to_owned(),
            )?,
            alerts_poll_interval: Duration::from_millis(env_or("ALERTS_POLL_INTERVAL_MS", 300_000)?),
            thresholds: Thresholds {
                stopped_at_radius: env_or("STOPPED_AT_RADIUS", 30.0)?,
                incoming_at_radius: env_or("INCOMING_AT_RADIUS", 100.0)?,
                backward_tolerance: env_or("BACKWARD_TOLERANCE", 150.0)?,
                // Un véhicule en déviation reste rattaché à l'arrêt le plus proche sur son tracé
                max_shape_offset: f64::INFINITY,
            },
        })
    }
}

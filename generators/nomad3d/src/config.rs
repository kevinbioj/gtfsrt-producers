//! Settings read from the environment, all optional.

use std::{path::PathBuf, time::Duration};

use anyhow::Result;
use gtfsrt_common::{
    location::Thresholds,
    runtime::{env_or, env_var},
};

pub struct Config {
    pub gtfs_url: String,
    pub trip_updates_url: String,
    pub vehicle_positions_url: String,
    /// Boubet GTFS-RT feed (Maxtrip export), holding both trip updates and vehicle positions.
    pub boubet_feed_url: String,
    /// Maxtrip API key: Boubet lines are disabled without it.
    pub boubet_api_key: Option<String>,
    pub poll_interval: Duration,
    /// Largest gap, in seconds, between a source time and the scheduled time of the regular trip.
    pub max_time_deviation: i64,
    /// Where trip matches are persisted, to survive restarts.
    pub trip_cache_path: PathBuf,
    pub location: Thresholds,
}

impl Config {
    pub fn load() -> Result<Self> {
        Ok(Self {
            gtfs_url: env_or("GTFS_RESOURCE_URL", "https://gtfs.bus-tracker.fr/000-nomad.zip".into())?,
            trip_updates_url: env_or(
                "TRIP_UPDATES_URL",
                "https://lrn.geo3d.hanoverdisplays.com/api-1.0/gtfs-rt/trip-updates".into(),
            )?,
            vehicle_positions_url: env_or(
                "VEHICLE_POSITIONS_URL",
                "https://lrn.geo3d.hanoverdisplays.com/api-1.0/gtfs-rt/vehicle-positions".into(),
            )?,
            boubet_feed_url: env_or(
                "BOUBET_FEED_URL",
                "https://boubet2.maxtrip.fr/api/v1/Export/GtfsRealtime/boubet".into(),
            )?,
            boubet_api_key: env_var("BOUBET_API_KEY"),
            poll_interval: Duration::from_millis(env_or("POLL_INTERVAL_MS", 15_000)?),
            max_time_deviation: env_or("MAX_TIME_DEVIATION", 600)?,
            trip_cache_path: env_or("TRIP_CACHE_PATH", "data/trip-cache.json".into())?,
            location: Thresholds {
                stopped_at_radius: env_or("STOPPED_AT_RADIUS", 30.0)?,
                incoming_at_radius: env_or("INCOMING_AT_RADIUS", 1500.0)?,
                backward_tolerance: env_or("BACKWARD_TOLERANCE", 150.0)?,
                max_shape_offset: env_or("MAX_SHAPE_OFFSET", 150.0)?,
            },
        })
    }
}

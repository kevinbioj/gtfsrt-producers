//! Network configurations, read from `config/<network>.toml`.

use std::{collections::HashMap, fs, path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::{
    gtfs::{Route, StopTime},
    hawk::{ScheduledStop, Vehicle},
};

const CONFIG_DIRECTORY: &str = "config";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub gtfs_url: String,
    pub hawk_id: String,
    /// Seconds between two batches.
    refresh_interval: u64,
    route: RouteMatcher,
    stop: StopMatcher,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteMatcher {
    /// GTFS route field compared with the Hawk `RouteNumber`.
    r#match: RouteField,
    /// Hawk `RouteNumber` → value expected in the GTFS field.
    #[serde(default)]
    aliases: HashMap<String, String>,
    /// Whether an aliased `RouteNumber` also matches as is.
    #[serde(default)]
    keep_original: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RouteField {
    Id,
    Name,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StopMatcher {
    /// GTFS stop field compared with the Hawk `StopGraphKey`.
    r#match: StopField,
    /// Prepended to the `StopGraphKey` before comparing.
    #[serde(default)]
    prefix: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StopField {
    Id,
    Code,
    /// The stop id, or those it replaced (see `gtfs::Stop`).
    SourceId,
}

impl Config {
    pub fn load(network: &str) -> Result<Self> {
        let path = Path::new(CONFIG_DIRECTORY).join(format!("{network}.toml"));
        if !path.is_file() {
            bail!(
                "Unknown configuration '{network}' ('{}' not found). Available: {}.",
                path.display(),
                available_networks().join(", ")
            );
        }

        let content = fs::read_to_string(&path).with_context(|| format!("Unable to read '{}'", path.display()))?;
        toml::from_str(&content).with_context(|| format!("Invalid configuration '{}'", path.display()))
    }

    pub fn refresh_interval(&self) -> Duration {
        Duration::from_secs(self.refresh_interval)
    }

    pub fn match_route(&self, route: &Route, vehicle: &Vehicle) -> bool {
        let Some(number) = vehicle.route_number.as_deref() else {
            return false;
        };
        let field = match self.route.r#match {
            RouteField::Id => &*route.id,
            RouteField::Name => &*route.name,
        };

        match self.route.aliases.get(number) {
            Some(alias) => field == alias || (self.route.keep_original && field == number),
            None => field == number,
        }
    }

    pub fn match_stop_time(&self, stop_time: &StopTime, scheduled: &ScheduledStop) -> bool {
        let Some(key) = scheduled.stop_graph_key.as_deref() else {
            return false;
        };
        let matches = |value: &str| value.strip_prefix(self.stop.prefix.as_str()) == Some(key);

        match self.stop.r#match {
            StopField::Id => matches(&stop_time.stop.id),
            StopField::Code => stop_time.stop.code.as_deref().is_some_and(matches),
            StopField::SourceId => {
                matches(&stop_time.stop.id) || stop_time.stop.replaced_ids.iter().any(|id| matches(id))
            }
        }
    }
}

pub fn available_networks() -> Vec<String> {
    let mut networks: Vec<String> = fs::read_dir(CONFIG_DIRECTORY)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "toml"))
        .filter_map(|path| Some(path.file_stem()?.to_str()?.to_owned()))
        .collect();
    networks.sort();
    networks
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::gtfs::Stop;

    fn vehicle(route_number: &str) -> Vehicle {
        serde_json::from_value(serde_json::json!({
            "ParcNumber": "1", "RouteNumber": route_number, "Longitude": "0", "Latitude": "0", "Angle": 0,
        }))
        .unwrap()
    }

    fn matches_route(config: &Config, id: &str, name: &str, number: &str) -> bool {
        config.match_route(&Route { id: id.into(), name: name.into() }, &vehicle(number))
    }

    fn matches_stop(config: &Config, replaced_ids: &[&str], key: &str) -> bool {
        let stop_time = StopTime {
            sequence: 1,
            stop: Arc::new(Stop {
                id: "ID".into(),
                code: Some("CODE".into()),
                replaced_ids: replaced_ids.iter().map(|&id| id.into()).collect(),
            }),
            time: 0,
        };
        let scheduled =
            ScheduledStop { stop_graph_key: Some(key.into()), schedule: "00:00".into(), state: "Real".into() };
        config.match_stop_time(&stop_time, &scheduled)
    }

    #[test]
    fn every_configuration_loads() {
        let networks = available_networks();
        assert!(!networks.is_empty());
        for network in networks {
            Config::load(&network).unwrap();
        }
    }

    #[test]
    fn aliases_replace_the_route_number() {
        let fecamp = Config::load("fecamp").unwrap();
        assert!(matches_route(&fecamp, "x", "L1", "L10"));
        assert!(!matches_route(&fecamp, "x", "L10", "L10"));
        assert!(matches_route(&fecamp, "x", "L2", "L2"));
    }

    #[test]
    fn montargis_keeps_the_original_number() {
        let montargis = Config::load("montargis").unwrap();
        assert!(matches_route(&montargis, "C", "x", "CD"));
        assert!(matches_route(&montargis, "CD", "x", "CD"));
        assert!(!matches_route(&montargis, "x", "C", "CD"));
    }

    #[test]
    fn stops_match_on_the_configured_field() {
        let stop = |match_: &str| -> Config {
            toml::from_str(&format!(
                "gtfs_url = ''\nhawk_id = ''\nrefresh_interval = 1\n[route]\nmatch = 'id'\n[stop]\n{match_}"
            ))
            .unwrap()
        };
        assert!(matches_stop(&stop("match = 'id'"), &[], "ID"));
        assert!(!matches_stop(&stop("match = 'id'"), &[], "CODE"));
        assert!(matches_stop(&stop("match = 'code'"), &[], "CODE"));
        assert!(matches_stop(&stop("match = 'id'\nprefix = 'I'"), &[], "D"));
        assert!(!matches_stop(&stop("match = 'id'\nprefix = 'I'"), &[], "ID"));
        assert!(matches_stop(&stop("match = 'source_id'"), &["OLD"], "OLD"));
        assert!(matches_stop(&stop("match = 'source_id'"), &["OLD"], "ID"));
    }
}

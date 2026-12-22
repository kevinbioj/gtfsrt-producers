//! Realtime sources to be converted to the regular NOMAD GTFS.

use anyhow::{Context, Result};
use reqwest::Url;

use crate::{boubet, config::Config, geo3d};

/// Stop ids of the regular GTFS standing for a stop of the source.
pub type Platforms = &'static [&'static str];
/// NOMAD line number → source stop id → platforms.
pub type StopMapping = &'static [(&'static str, LineStops)];
type LineStops = &'static [(&'static str, Platforms)];

pub struct Source {
    /// Also prefixes the trip ids of the source in the trip cache.
    pub name: &'static str,
    pub trip_updates_url: Url,
    /// May be the one of the trip updates: the feed is then fetched once per cycle.
    pub vehicle_positions_url: Url,
    pub stop_mapping: StopMapping,
    /// Lines to be converted: source route id → NOMAD line number. Without it every line is, as the source already uses
    /// the NOMAD line numbers as route ids.
    pub lines: Option<&'static [(&'static str, &'static str)]>,
    /// Prepended to the fleet numbers to identify the vehicles of the source.
    pub vehicle_prefix: &'static str,
    /// NOMAD line some vehicles are assigned to, by fleet number (without prefix).
    pub vehicle_lines: &'static [(&'static str, &'static str)],
}

/// NOMAD line, as seen from a source.
#[derive(Clone, Copy)]
pub struct Line<'a> {
    /// `route_short_name` in the regular GTFS.
    pub number: &'a str,
    stops: LineStops,
}

impl Line<'_> {
    /// Nothing when the source stop is not mapped on this line.
    pub fn platforms(&self, source_stop_id: &str) -> Option<Platforms> {
        lookup(self.stops, source_stop_id)
    }
}

impl Source {
    /// NOMAD line designated by a route of the source, if it is to be converted.
    pub fn line<'a>(&self, route_id: Option<&'a str>) -> Option<Line<'a>> {
        let route_id = route_id.filter(|id| !id.is_empty())?;
        let number = match self.lines {
            Some(lines) => lookup(lines, route_id)?,
            None => route_id,
        };
        Some(Line { number, stops: lookup(self.stop_mapping, number).unwrap_or_default() })
    }

    /// Line a vehicle is assigned to, when the source has it running on another one: the trip it is given is then wrong.
    pub fn misassigned_line(&self, fleet_number: Option<&str>, line: Option<Line>) -> Option<&'static str> {
        let assigned_line = lookup(self.vehicle_lines, fleet_number?)?;
        (line?.number != assigned_line).then_some(assigned_line)
    }

    /// Key of a trip of the source in the trip cache.
    pub fn cache_key(&self, trip_id: &str) -> String {
        format!("{}:{trip_id}", self.name)
    }
}

fn lookup<T: Copy>(table: &[(&str, T)], key: &str) -> Option<T> {
    table.iter().find(|(candidate, _)| *candidate == key).map(|(_, value)| *value)
}

pub fn list(config: &Config) -> Result<Vec<Source>> {
    let mut sources = vec![Source {
        name: "geo3d",
        trip_updates_url: config.trip_updates_url.parse().context("Invalid TRIP_UPDATES_URL")?,
        vehicle_positions_url: config.vehicle_positions_url.parse().context("Invalid VEHICLE_POSITIONS_URL")?,
        stop_mapping: geo3d::STOP_MAPPING,
        lines: None,
        vehicle_prefix: "LRN",
        vehicle_lines: geo3d::VEHICLE_LINES,
    }];

    if let Some(api_key) = &config.boubet_api_key {
        let mut url: Url = config.boubet_feed_url.parse().context("Invalid BOUBET_FEED_URL")?;
        url.query_pairs_mut().append_pair("apiKey", api_key);
        sources.push(Source {
            name: "boubet",
            trip_updates_url: url.clone(),
            vehicle_positions_url: url,
            stop_mapping: boubet::STOP_MAPPING,
            lines: Some(boubet::LINES),
            vehicle_prefix: "BOUB",
            vehicle_lines: &[],
        });
    } else {
        eprintln!("⛛ BOUBET_API_KEY is not set, Boubet lines are disabled.");
    }

    Ok(sources)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Source with a line 1, of route id R1, serving the stops a, b and c. Vehicle 10 is assigned to line 2.
    pub fn source() -> Source {
        let url: Url = "http://localhost/".parse().unwrap();
        Source {
            name: "test",
            trip_updates_url: url.clone(),
            vehicle_positions_url: url,
            stop_mapping: &[("1", &[("a", &["A", "A2"]), ("b", &["B"]), ("c", &["C"])])],
            lines: Some(&[("R1", "1"), ("R2", "2")]),
            vehicle_prefix: "T",
            vehicle_lines: &[("10", "2")],
        }
    }

    #[test]
    fn resolves_lines() {
        let source = source();
        let line = source.line(Some("R1")).unwrap();
        assert_eq!(line.number, "1");
        assert_eq!(line.platforms("a"), Some(&["A", "A2"][..]));
        assert_eq!(line.platforms("z"), None);
        assert!(source.line(Some("R3")).is_none());
        assert!(source.line(Some("")).is_none());
        assert!(source.line(None).is_none());

        let unrestricted = Source { lines: None, ..source };
        assert_eq!(unrestricted.line(Some("R3")).unwrap().number, "R3");
    }

    #[test]
    fn detects_misassigned_vehicles() {
        let source = source();
        assert_eq!(source.misassigned_line(Some("10"), source.line(Some("R1"))), Some("2"));
        assert_eq!(source.misassigned_line(Some("10"), source.line(Some("R2"))), None);
        assert_eq!(source.misassigned_line(Some("10"), None), None);
        assert_eq!(source.misassigned_line(Some("11"), source.line(Some("R1"))), None);
    }

    #[test]
    fn mappings_have_no_duplicates() {
        for mapping in [geo3d::STOP_MAPPING, boubet::STOP_MAPPING] {
            for (line, stops) in mapping {
                let mut ids: Vec<_> = stops.iter().map(|(id, _)| id).collect();
                ids.sort();
                ids.dedup();
                assert_eq!(ids.len(), stops.len(), "line {line}");
            }
        }
    }
}

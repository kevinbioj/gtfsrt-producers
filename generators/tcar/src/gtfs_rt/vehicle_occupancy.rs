//! La charge des véhicules, lue sur la carte du constructeur.
use std::sync::LazyLock;

use anyhow::{Context, Result};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use gtfsrt_common::gtfs_rt::OccupancyStatus;
use gtfsrt_disruptions::utils::collections::Id;
use regex::Regex;
use rustc_hash::FxHashMap;

use crate::config::{FEED_FETCH_TIMEOUT, VEHICLE_OCCUPANCY_STALENESS, VEHICLE_OCCUPANCY_STATUS_URL};
use crate::http::fetch_bytes;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Reading {
    recorded_at: i64,
    status: i32,
}

/// La dernière charge relevée de chaque véhicule, par numéro de parc.
#[derive(Default)]
pub struct VehicleOccupancies {
    readings: FxHashMap<Id, Reading>,
}

impl VehicleOccupancies {
    pub fn status(&self, vehicle_id: &str) -> Option<i32> {
        self.readings.get(vehicle_id).map(|reading| reading.status)
    }

    /// Verse un relevé, et oublie ceux qui ont vieilli.
    pub fn record(&mut self, statuses: Vec<(Id, i32)>, now_seconds: i64) {
        for (vehicle_id, status) in statuses {
            self.readings.insert(vehicle_id, Reading { recorded_at: now_seconds, status });
        }
        self.prune(now_seconds);
    }

    pub fn prune(&mut self, now_seconds: i64) {
        let staleness = VEHICLE_OCCUPANCY_STALENESS.as_secs() as i64;
        self.readings.retain(|_, reading| now_seconds - reading.recorded_at <= staleness);
    }
}

/// Relève la charge des véhicules ; rien en cas d'échec.
pub async fn load_occupancies() -> Vec<(Id, i32)> {
    println!("➔ Fetching vehicle occupancy statuses.");
    match fetch_occupancies().await {
        Ok(statuses) => {
            println!("✓ Done fetching vehicle occupancy statuses.");
            statuses
        }
        Err(cause) => {
            eprintln!("✘ Failed to fetch vehicle occupancy statuses {cause:#}");
            Vec::new()
        }
    }
}

async fn fetch_occupancies() -> Result<Vec<(Id, i32)>> {
    let url = String::from_utf8(BASE64_STANDARD.decode(VEHICLE_OCCUPANCY_STATUS_URL)?).context("adresse")?;
    let page = fetch_bytes(&url, FEED_FETCH_TIMEOUT).await?;
    Ok(read_occupancies(&String::from_utf8_lossy(&page)))
}

fn read_occupancies(html: &str) -> Vec<(Id, i32)> {
    static LOAD: LazyLock<Regex> = LazyLock::new(|| Regex::new("([0-9]+)_load").expect("motif valide"));
    static VEHICLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<b>([0-9]+)</b>.*\( ([0-9]{3,4}) \)").expect("motif valide"));

    let start = html.find(r#"<script type="text/javascript">vehicles."#).unwrap_or(html.len());
    let end = html.find("positions.addTo(myMap);</script>").unwrap_or(html.len());
    let content = html.get(start..end).unwrap_or("");

    // La jauge d'un véhicule est sur la première ligne qui porte « <son identifiant>_load ». Les
    // identifiants sont relevés en une passe : les chercher un à un relirait toute la page pour chacun.
    let mut load_lines: FxHashMap<&str, &str> = FxHashMap::default();
    for line in content.lines() {
        for captures in LOAD.captures_iter(line) {
            load_lines.entry(captures.get(1).map_or("", |digits| digits.as_str())).or_insert(line);
        }
    }

    let statuses = content.lines().filter_map(|line| {
        let captures = VEHICLE.captures(line)?;
        let load_line = load_lines.get(&captures[1])?;
        let color = load_line.split_once("background-color:#").and_then(|(_, color)| color.get(..6));
        let status = match color {
            Some("1cc88a") => OccupancyStatus::ManySeatsAvailable as i32,
            Some("f6c23e") => OccupancyStatus::FewSeatsAvailable as i32,
            Some("e74a3b") => OccupancyStatus::Full as i32,
            _ => OccupancyStatus::NoDataAvailable as i32,
        };
        Some((captures[2].into(), status))
    });
    statuses.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occupancies_come_from_the_gauge_color() {
        let html = "<b>9</b> ( 111 )\n<script type=\"text/javascript\">vehicles.a\r\n<b>12</b> x ( 6232 ) y\r\n\
                    <b>13</b> x ( 845 ) y\r\n<i id=\"12_load\" style=\"background-color:#e74a3b;\">\r\n\
                    <i id=\"13_load\">\r\n<b>14</b> ( 999 )\r\npositions.addTo(myMap);</script>";
        let read = read_occupancies(html);
        assert_eq!(
            read,
            [("6232".into(), OccupancyStatus::Full as i32), ("845".into(), OccupancyStatus::NoDataAvailable as i32)]
        );
    }
}

//! Les flux de l'exploitant, remis d'équerre avec le GTFS.

use std::time::Duration;

use anyhow::Result;
use gtfsrt_common::{
    feed::{Kind, Published, SectionBuilder},
    gtfs::Resource,
    gtfs_rt::{FeedMessage, TripDescriptor, VehiclePosition},
    http,
    location::Locator,
    runtime,
};
use prost::Message;
use reqwest::Client;
use tokio::time::Instant;

use crate::{config::Config, gtfs::Gtfs};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn poll(client: &Client, config: &Config, gtfs: &Resource<Gtfs>, feeds: &Published) {
    let mut locator = Locator::new(config.thresholds);

    loop {
        let started_at = Instant::now();

        let results = tokio::join!(
            poll_trip_updates(client, &config.trip_updates_url, feeds),
            poll_vehicle_positions(client, &config.vehicle_positions_url, gtfs, &mut locator, feeds),
        );
        for result in [results.0, results.1] {
            if let Err(cause) = result {
                eprintln!("✘ Upstream poll failed, keeping last known feed: {cause:#}");
            }
        }

        runtime::rest(config.poll_interval.saturating_sub(started_at.elapsed())).await;
    }
}

async fn poll_trip_updates(client: &Client, url: &str, feeds: &Published) -> Result<()> {
    let feed = fetch_feed(client, url).await?;
    let timestamp = timestamp_of(&feed);

    let mut section = SectionBuilder::default();
    for mut entity in feed.entity {
        if let Some(trip) = entity.trip_update.as_mut().and_then(|update| update.trip.as_mut()) {
            entity.id = Some(format!("ET:{}", trip.trip_id.as_deref().unwrap_or_default()));
            normalize_trip(trip);
        }
        section.push_entity(&entity);
    }

    feeds.set(Kind::TripUpdates, section.finish(timestamp));
    Ok(())
}

async fn poll_vehicle_positions(
    client: &Client,
    url: &str,
    gtfs: &Resource<Gtfs>,
    locator: &mut Locator,
    feeds: &Published,
) -> Result<()> {
    let feed = fetch_feed(client, url).await?;
    let timestamp = timestamp_of(&feed);
    let gtfs = gtfs.current();

    let mut section = SectionBuilder::default();
    for mut entity in feed.entity {
        if let Some(vehicle) = &mut entity.vehicle
            && normalize_vehicle(vehicle)
        {
            entity.id = Some(format!("VM:{}", pad_vehicle_id(entity.id.as_deref().unwrap_or_default())));
            locate(vehicle, locator, &gtfs);
        }
        section.push_entity(&entity);
    }
    locator.sweep();

    feeds.set(Kind::VehiclePositions, section.finish(timestamp));
    Ok(())
}

async fn fetch_feed(client: &Client, url: &str) -> Result<FeedMessage> {
    Ok(FeedMessage::decode(http::fetch(client, url, REQUEST_TIMEOUT).await?)?)
}

fn timestamp_of(feed: &FeedMessage) -> i64 {
    feed.header.as_ref().and_then(|header| header.timestamp).unwrap_or_default() as i64
}

/// Détermine `current_status`, `current_stop_sequence` et `stop_id` en projetant la position du véhicule sur le tracé de
/// sa course. Le véhicule est laissé tel quel si sa course est inconnue du GTFS.
fn locate(vehicle: &mut VehiclePosition, locator: &mut Locator, gtfs: &Gtfs) -> Option<()> {
    let vehicle_id = vehicle.vehicle.as_ref()?.id.as_deref()?;
    let trip_id = vehicle.trip.as_ref()?.trip_id.as_deref()?;
    let position = vehicle.position?;
    let position = (round_coordinate(position.latitude?), round_coordinate(position.longitude?));

    let trip = gtfs.trip(trip_id)?;
    let current = locator.locate(vehicle_id, position, trip_id, &trip.shape, &trip.stops)?;

    vehicle.current_status = Some(current.status.into());
    vehicle.current_stop_sequence = Some(current.stop.sequence);
    vehicle.stop_id = Some(current.stop.stop_id.to_string());
    Some(())
}

/// Renvoie `false`, sans toucher au véhicule, s'il n'est pas identifié.
fn normalize_vehicle(vehicle: &mut VehiclePosition) -> bool {
    let Some(descriptor) = &mut vehicle.vehicle else { return false };
    let Some(id) = descriptor.id.as_mut().filter(|id| !id.is_empty()) else { return false };
    *id = pad_vehicle_id(id);
    descriptor.label = None;

    if let Some(trip) = &mut vehicle.trip {
        normalize_trip(trip);
    }

    if let Some(position) = &mut vehicle.position {
        position.latitude = position.latitude.map(|latitude| round_coordinate(latitude) as f32);
        position.longitude = position.longitude.map(|longitude| round_coordinate(longitude) as f32);
        // L'amont donne des km/h, la spécification attend des m/s.
        position.speed = position.speed.map(|speed| (f64::from(speed) / 3.6).round() as f32);
    }

    true
}

/// Les identifiants véhicule de LiA ne sont pas normalisés : "3" et "003" désignent le même bus.
fn pad_vehicle_id(vehicle_id: &str) -> String {
    format!("{vehicle_id:0>3}")
}

/// L'amont préfixe ses identifiants de ligne par un code réseau ("7-A") absent du GTFS ("A").
fn normalize_trip(trip: &mut TripDescriptor) {
    if let Some((network, route_id)) = trip.route_id.as_deref().and_then(|route_id| route_id.split_once('-'))
        && !network.is_empty()
        && network.bytes().all(|byte| byte.is_ascii_digit())
    {
        trip.route_id = Some(route_id.to_owned());
    }
}

/// Arrondit à 4 décimales, soit une dizaine de mètres. Le résultat reste en double précision : en `f32`, la
/// position dériverait de quelques décimètres le long du tracé.
fn round_coordinate(value: f32) -> f64 {
    (f64::from(value) * 1e4).round() / 1e4
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::gtfs_rt::{Position, VehicleDescriptor};

    use super::*;

    #[test]
    fn normalizes_vehicles() {
        let mut vehicle = VehiclePosition {
            vehicle: Some(VehicleDescriptor {
                id: Some("3".into()),
                label: Some("Bus 3".into()),
                ..Default::default()
            }),
            trip: Some(TripDescriptor { route_id: Some("7-A".into()), ..Default::default() }),
            position: Some(Position {
                latitude: Some(49.493_27),
                longitude: Some(0.108_64),
                speed: Some(36.0),
                ..Default::default()
            }),
            ..Default::default()
        };

        assert!(normalize_vehicle(&mut vehicle));
        let descriptor = vehicle.vehicle.unwrap();
        assert_eq!((descriptor.id.as_deref(), descriptor.label), (Some("003"), None));
        assert_eq!(vehicle.trip.unwrap().route_id.as_deref(), Some("A"));
        let position = vehicle.position.unwrap();
        assert_eq!((position.latitude, position.longitude, position.speed), (Some(49.4933), Some(0.1086), Some(10.0)));

        assert!(!normalize_vehicle(&mut VehiclePosition::default()));
    }

    #[test]
    fn pads_only_short_ids() {
        assert_eq!(pad_vehicle_id("12"), "012");
        assert_eq!(pad_vehicle_id("1234"), "1234");
    }

    #[test]
    fn strips_the_network_prefix_of_routes() {
        for (route_id, expected) in [("7-A", "A"), ("A", "A"), ("12-3-B", "3-B"), ("-A", "-A"), ("X7-A", "X7-A")] {
            let mut trip = TripDescriptor { route_id: Some(route_id.into()), ..Default::default() };
            normalize_trip(&mut trip);
            assert_eq!(trip.route_id.as_deref(), Some(expected));
        }
    }
}

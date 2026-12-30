use anyhow::Result;
use gtfsrt_common::gtfs_rt::{FeedMessage, Position};
use gtfsrt_disruptions::utils::collections::{Id, Map};
use gtfsrt_disruptions::utils::time::{local, now_seconds};
use prost::Message;

use crate::config::{FEED_FETCH_TIMEOUT, VERIFICATION_STALENESS};
use crate::http::fetch_bytes;

#[derive(Clone, Debug)]
pub struct VerifiedVehicle {
    pub position: Position,
    /// Instant du relevé, en secondes epoch.
    pub recorded_at: i64,
    /// Ligne préfixée comme le GTFS publié (« TCAR:92 »), pour se comparer au flux source.
    pub route_id: Id,
    /// Course telle que le flux l'écrit (« 7761 »), `None` s'il n'en dit rien. Elle est nommée d'après
    /// son propre GTFS, et non d'après celui qu'on publie (cf. `LegacyMatcher`).
    pub trip_id: Option<Id>,
    pub direction_id: i64,
    /// Où le flux situe le véhicule sur sa course, dans les termes de son propre GTFS : le rang, le
    /// `stop_code` du quai et le statut. Seules les lignes relayées s'en servent (cf. `LEGACY_RELAYED_LINES`).
    pub current_stop_sequence: Option<u32>,
    pub stop_code: Option<String>,
    pub current_status: Option<i32>,
}

/// Un instantané du flux de vérification, un relevé par véhicule. C'est la seule source qui porte la
/// ligne et le sens réels du véhicule, et celle dont on publie la position — jusqu'aux véhicules que le
/// SAE a perdus (cf. `legacy_only_vehicles`).
pub type VerifiedVehicles = Map<Id, VerifiedVehicle>;

/// Relève le flux. `None` en cas d'échec : l'appelant garde l'instantané précédent.
pub async fn load_verified_vehicles(url: &str) -> Option<VerifiedVehicles> {
    println!("➔ Fetching verification feed.");
    let loaded = match fetch_bytes(url, FEED_FETCH_TIMEOUT).await {
        Ok(bytes) => read_verified_vehicles(&bytes, now_seconds()),
        Err(cause) => Err(cause),
    };
    match loaded {
        Ok(vehicles) => {
            println!("✓ Loaded {} verified vehicles.", vehicles.len());
            Some(vehicles)
        }
        Err(cause) => {
            eprintln!("✘ Failed to update verification feed! {cause:#}");
            None
        }
    }
}

pub fn read_verified_vehicles(bytes: &[u8], now_seconds: i64) -> Result<VerifiedVehicles> {
    let feed = FeedMessage::decode(bytes)?;
    let mut vehicles = VerifiedVehicles::default();

    // La source date ses relevés en heure locale encodée en epoch : sans correction, ils paraissent
    // vieux de deux heures l'été. L'en-tête du feed, lui, est bel et bien en UTC.
    let offset = i64::from(local(now_seconds).offset().seconds());

    // Feed entier périmé : la source ne republie plus, rien de ce qu'elle dit ne vérifie plus rien.
    let published_at = feed.header.and_then(|header| header.timestamp).unwrap_or(0) as i64;
    if now_seconds - published_at > VERIFICATION_STALENESS {
        eprintln!("✘ Verification feed is stale, ignoring it.");
        return Ok(vehicles);
    }

    let filled = |text: Option<String>| text.filter(|text| !text.is_empty());
    for vehicle in feed.entity.into_iter().filter_map(|entity| entity.vehicle) {
        let Some(id) = vehicle.vehicle.and_then(|vehicle| filled(vehicle.id)) else { continue };
        let (Some(trip), Some(position)) = (vehicle.trip, vehicle.position) else { continue };
        let Some(route_id) = filled(trip.route_id) else { continue };

        let recorded_at = vehicle.timestamp.unwrap_or(0) as i64 + offset;
        if now_seconds - recorded_at > VERIFICATION_STALENESS {
            continue;
        }

        let verified = VerifiedVehicle {
            position: Position {
                latitude: Some(position.latitude.unwrap_or(0.0)),
                longitude: Some(position.longitude.unwrap_or(0.0)),
                bearing: Some(position.bearing.unwrap_or(0.0)),
                ..Default::default()
            },
            recorded_at,
            route_id: format!("TCAR:{route_id}").into(),
            trip_id: filled(trip.trip_id).map(Id::from),
            direction_id: trip.direction_id.unwrap_or(0).into(),
            current_stop_sequence: vehicle.current_stop_sequence,
            stop_code: filled(vehicle.stop_id),
            current_status: vehicle.current_status,
        };
        vehicles.insert(id.into(), verified);
    }
    Ok(vehicles)
}

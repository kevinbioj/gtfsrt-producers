//! Le feed GTFS-RT, assemblé et servi sans copie de ce qu'il publie.
use std::borrow::Cow;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Response, StatusCode, header};
use gtfsrt_common::server::{http_date, parse_http_date};
use serde::ser::{Serialize, SerializeMap, SerializeStruct, Serializer};

use super::proto::{
    FeedEntity, FeedHeader, Message, TripUpdate, VehiclePosition, canonical_json, incrementality, put_delimited,
    stop_schedule, trip_schedule,
};

/// Une entité à publier.
#[expect(clippy::large_enum_variant, reason = "écrites aussitôt assemblées, rien ne les garde")]
pub enum Entity<'a> {
    TripUpdate(&'a str, Cow<'a, TripUpdate>),
    Vehicle(String, VehiclePosition),
    /// Une entité déjà assemblée : déviation déclarée — arrêt provisoire, tracé, modification de course (cf.
    /// `build_detour_entities`) — ou info trafic republiée sous un identifiant préfixé (cf.
    /// `republished_alert_id`), celui que citent les `service_alert_id` des modifications.
    Assembled(Cow<'a, FeedEntity>),
}

impl<'a> Entity<'a> {
    /// Le trip update d'une course, ou `None` si elle n'a rien à dire : ni arrêt, ni annulation — le
    /// descripteur d'une course annulée dit tout.
    pub fn trip_update(id: &'a str, trip_update: &'a TripUpdate) -> Option<Self> {
        let relationship = trip_update.trip.as_ref().and_then(|trip| trip.schedule_relationship);
        if trip_update.stop_time_update.is_empty() && relationship != Some(trip_schedule::CANCELED) {
            return None;
        }
        Some(Self::TripUpdate(id, with_schedule_relationships(trip_update)))
    }

    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::TripUpdate(id, trip_update) => {
                put_delimited(out, 1, |out| out.extend_from_slice(id.as_bytes()));
                put_delimited(out, 3, |out| trip_update.encode(out));
            }
            Self::Vehicle(id, vehicle) => {
                put_delimited(out, 1, |out| out.extend_from_slice(id.as_bytes()));
                put_delimited(out, 4, |out| vehicle.encode(out));
            }
            Self::Assembled(entity) => entity.encode(out),
        }
    }
}

impl Serialize for Entity<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut entity = match self {
            Self::Assembled(entity) => return entity.serialize(serializer),
            _ => serializer.serialize_struct("FeedEntity", 2)?,
        };
        match self {
            Self::TripUpdate(id, trip_update) => {
                entity.serialize_field("id", id)?;
                entity.serialize_field("tripUpdate", trip_update)?;
            }
            Self::Vehicle(id, vehicle) => {
                entity.serialize_field("id", id)?;
                entity.serialize_field("vehicle", vehicle)?;
            }
            Self::Assembled(_) => {}
        }
        entity.end()
    }
}

/// Renseigne `SCHEDULED` sur les arrêts qui ne disent rien de leur desserte — arrêts rendus, courses
/// relayées ou rattachées à l'ancien GTFS-RT. C'est ce que le protobuf sous-entend, mais le JSON le
/// tait, et tous les consommateurs ne s'y fient pas. La course est copiée : celle du store reste
/// telle que la source l'a dite.
fn with_schedule_relationships(trip_update: &TripUpdate) -> Cow<'_, TripUpdate> {
    if trip_update.stop_time_update.iter().all(|stop| stop.schedule_relationship.is_some()) {
        return Cow::Borrowed(trip_update);
    }

    let mut trip_update = trip_update.clone();
    for stop in &mut trip_update.stop_time_update {
        stop.schedule_relationship.get_or_insert(stop_schedule::SCHEDULED);
    }
    Cow::Owned(trip_update)
}

/// Un feed complet, daté de la dernière modification de son contenu (cf. `ChangeTracker`).
pub struct Feed<'a> {
    pub timestamp: i64,
    pub entities: Vec<Entity<'a>>,
}

impl Feed<'_> {
    fn header(&self) -> FeedHeader {
        FeedHeader {
            gtfs_realtime_version: Some("2.0".to_owned()),
            incrementality: Some(incrementality::FULL_DATASET),
            timestamp: Some(self.timestamp),
            ..Default::default()
        }
    }

    pub fn encoded(&self) -> Vec<u8> {
        let mut out = Vec::new();
        put_delimited(&mut out, 1, |out| self.header().encode(out));
        for entity in &self.entities {
            put_delimited(&mut out, 2, |out| entity.encode(out));
        }
        out
    }
}

impl Serialize for Feed<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut feed = serializer.serialize_map(None)?;
        feed.serialize_entry("header", &self.header())?;
        if !self.entities.is_empty() {
            feed.serialize_entry("entity", &self.entities)?;
        }
        feed.end()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    Protobuf,
    Json,
}

/// Répond à une demande de feed. Un client qui en tient déjà la version du `timestamp` n'a rien à
/// recharger, et le feed ne s'assemble que s'il est à servir.
pub fn respond<'a>(
    method: &Method,
    headers: &HeaderMap,
    output: Output,
    timestamp: i64,
    entities: impl FnOnce() -> Vec<Entity<'a>>,
) -> Response<Body> {
    let mut response = Response::builder();
    if timestamp > 0 {
        response = response.header(header::LAST_MODIFIED, http_date(timestamp));
        let known = headers.get(header::IF_MODIFIED_SINCE).and_then(|known| known.to_str().ok());
        if known.and_then(parse_http_date).is_some_and(|known| timestamp <= known) {
            return finish(response.status(StatusCode::NOT_MODIFIED), Body::empty());
        }
    }

    let media_type = match output {
        Output::Protobuf => "application/octet-stream",
        Output::Json => "application/json",
    };
    let response = response.header(header::CONTENT_TYPE, media_type);
    if method == Method::HEAD {
        return finish(response, Body::empty());
    }

    let feed = Feed { timestamp, entities: entities() };
    let body = match output {
        Output::Protobuf => Body::from(feed.encoded()),
        Output::Json => Body::from(canonical_json(&feed)),
    };
    finish(response, body)
}

fn finish(response: axum::http::response::Builder, body: Body) -> Response<Body> {
    response.body(body).expect("les en-têtes sont valides")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_versions_are_not_sent_again() {
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_MODIFIED_SINCE, "Tue, 22 Dec 2026 07:34:00 GMT".parse().unwrap());
        let status = |timestamp| respond(&Method::GET, &headers, Output::Json, timestamp, Vec::new).status();
        assert_eq!(status(1_797_924_840), StatusCode::NOT_MODIFIED);
        assert_eq!(status(1_797_924_841), StatusCode::OK);
        assert_eq!(status(0), StatusCode::OK);
    }
}

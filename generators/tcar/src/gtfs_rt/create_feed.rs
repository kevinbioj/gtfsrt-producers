//! Le feed GTFS-RT, assemblé à la demande.
use std::borrow::Cow;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Response, StatusCode, header};
use gtfsrt_common::feed::{Format, SectionBuilder, body};
use gtfsrt_common::gtfs_rt::{
    FeedEntity, StopScheduleRelationship, TripScheduleRelationship, TripUpdate, VehiclePosition,
};
use gtfsrt_common::server::{OCTET_STREAM, http_date, parse_http_date};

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
        if trip_update.stop_time_update.is_empty() && relationship != Some(TripScheduleRelationship::Canceled as i32) {
            return None;
        }
        Some(Self::TripUpdate(id, with_schedule_relationships(trip_update)))
    }

    fn add_to(&self, section: &mut SectionBuilder) {
        match self {
            Self::TripUpdate(id, trip_update) => section.push(id, &**trip_update),
            Self::Vehicle(id, vehicle) => section.push(id, vehicle),
            Self::Assembled(entity) => section.push_entity(entity),
        }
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
        stop.schedule_relationship.get_or_insert(StopScheduleRelationship::Scheduled as i32);
    }
    Cow::Owned(trip_update)
}

/// Répond à une demande de feed. Un client qui en tient déjà la version du `timestamp` n'a rien à
/// recharger, et le feed ne s'assemble que s'il est à servir.
pub fn respond<'a>(
    method: &Method,
    headers: &HeaderMap,
    format: Format,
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

    let media_type = match format {
        Format::Protobuf => OCTET_STREAM,
        Format::Json => "application/json",
    };
    let response = response.header(header::CONTENT_TYPE, media_type);
    if method == Method::HEAD {
        return finish(response, Body::empty());
    }

    let mut section = SectionBuilder::default();
    for entity in entities() {
        entity.add_to(&mut section);
    }
    finish(response, body(&[Arc::new(section.finish(timestamp))], format, timestamp))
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
        let status = |timestamp| respond(&Method::GET, &headers, Format::Json, timestamp, Vec::new).status();
        assert_eq!(status(1_797_924_840), StatusCode::NOT_MODIFIED);
        assert_eq!(status(1_797_924_841), StatusCode::OK);
        assert_eq!(status(0), StatusCode::OK);
    }
}

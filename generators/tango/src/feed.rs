//! Feeds of the source, patched to match the GTFS, and their latest published state.
//!
//! Ids are replaced within the encoded message: whatever else the source publishes is kept as is, even fields unknown to
//! the schema.

use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use gtfsrt_common::gtfs_rt::FeedMessage;
use prost::{
    Message,
    encoding::{DecodeContext, WireType, decode_key, decode_varint, encode_key, encode_varint, skip_field},
};

use crate::gtfs::{TripIds, skip_chars};

/// Length of the prefix the source adds to stop ids.
const STOP_ID_PREFIX_LENGTH: usize = 2;

/// Latest state of a feed. Empty until the source answers for the first time.
#[derive(Default)]
pub struct Cache(Mutex<Option<Arc<Feed>>>);

impl Cache {
    pub fn get(&self) -> Option<Arc<Feed>> {
        self.0.lock().unwrap().clone()
    }

    pub fn set(&self, feed: Feed) {
        *self.0.lock().unwrap() = Some(Arc::new(feed));
    }
}

/// A feed ready to be served.
pub struct Feed {
    pub protobuf: Bytes,
    /// Only written once a client asks for it.
    json: OnceLock<Bytes>,
    pub entities: usize,
}

impl Feed {
    pub fn from_source(source: &[u8], trip_ids: &TripIds) -> Result<Self> {
        let message = FeedMessage::decode(source).context("Invalid GTFS-RT feed")?;
        // Required fields are not enforced by the decoder: without this, an empty response would be a valid feed
        ensure!(message.header.is_some(), "Invalid GTFS-RT feed: header is missing");

        let mut protobuf = Vec::with_capacity(source.len());
        patch(source, Location::Feed, trip_ids, &mut protobuf)?;
        let protobuf = protobuf.into_boxed_slice().into();
        Ok(Self { protobuf, json: OnceLock::new(), entities: message.entity.len() })
    }

    pub fn json(&self) -> Bytes {
        let write = || {
            let message = FeedMessage::decode(self.protobuf.clone()).expect("patched feeds are valid");
            serde_json::to_vec(&message).expect("messages are serializable").into()
        };
        self.json.get_or_init(write).clone()
    }
}

/// Messages that hold the ids, directly or not.
#[derive(Clone, Copy)]
enum Location {
    Feed,
    Entity,
    TripUpdate,
    StopTimeUpdate,
    Vehicle,
    Trip,
}

/// What a field of these messages is.
enum Field {
    Message(Location),
    TripId,
    StopId,
    Other,
}

impl Location {
    fn field(self, tag: u32) -> Field {
        match (self, tag) {
            (Self::Feed, 2) => Field::Message(Self::Entity),
            (Self::Entity, 3) => Field::Message(Self::TripUpdate),
            (Self::Entity, 4) => Field::Message(Self::Vehicle),
            (Self::TripUpdate, 1) | (Self::Vehicle, 1) => Field::Message(Self::Trip),
            (Self::TripUpdate, 2) => Field::Message(Self::StopTimeUpdate),
            (Self::StopTimeUpdate, 4) | (Self::Vehicle, 7) => Field::StopId,
            (Self::Trip, 1) => Field::TripId,
            _ => Field::Other,
        }
    }
}

/// Copies an encoded message, with the trip and stop ids of the source replaced by the GTFS ones.
fn patch(mut message: &[u8], location: Location, trip_ids: &TripIds, output: &mut Vec<u8>) -> Result<()> {
    while !message.is_empty() {
        let field = message;
        let (tag, wire_type) = decode_key(&mut message)?;
        let kind = match wire_type {
            WireType::LengthDelimited => location.field(tag),
            _ => Field::Other,
        };
        if let Field::Other = kind {
            skip_field(wire_type, tag, &mut message, DecodeContext::default())?;
            output.extend_from_slice(&field[..field.len() - message.len()]);
            continue;
        }

        let length = decode_varint(&mut message)?;
        let (value, rest) = message.split_at_checked(length as usize).context("Truncated GTFS-RT feed")?;
        message = rest;

        let mut nested = Vec::new();
        let value = match kind {
            Field::Message(location) => {
                patch(value, location, trip_ids, &mut nested)?;
                &nested
            }
            Field::TripId if !value.is_empty() => trip_ids.resolve(str::from_utf8(value)?).as_bytes(),
            Field::StopId => skip_chars(str::from_utf8(value)?, STOP_ID_PREFIX_LENGTH).as_bytes(),
            _ => value,
        };
        encode_key(tag, wire_type, output);
        encode_varint(value.len() as u64, output);
        output.extend_from_slice(value);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_response_is_not_a_feed() {
        assert!(Feed::from_source(b"", &TripIds::default()).is_err());
    }

    #[test]
    fn patches_ids_and_keeps_unknown_fields() {
        // header { version: "2.0" }, entity { id: "e", vehicle { trip { trip_id: "XX:42" }, stop_id: "1:S" } }, then
        // an extension: field 1500 set to "ext"
        let source = b"\x0a\x05\x0a\x032.0\x12\x13\x0a\x01e\x22\x0e\x0a\x07\x0a\x05XX:42\x3a\x031:S\xe2\x5d\x03ext";
        let feed = Feed::from_source(source, &TripIds::default()).unwrap();

        assert_eq!(feed.entities, 1);
        assert_eq!(
            feed.protobuf,
            &b"\x0a\x05\x0a\x032.0\x12\x0e\x0a\x01e\x22\x09\x0a\x04\x0a\x0242\x3a\x01S\xe2\x5d\x03ext"[..]
        );
        let json: serde_json::Value = serde_json::from_slice(&feed.json()).unwrap();
        assert_eq!(json["entity"][0]["vehicle"]["trip"]["tripId"], "42");
        assert_eq!(json["entity"][0]["vehicle"]["stopId"], "S");
    }

    #[test]
    fn patches_the_stops_of_trip_updates() {
        use gtfsrt_common::gtfs_rt::{FeedEntity, FeedHeader, StopTimeUpdate, TripUpdate};

        let feed = |stop_ids: [&str; 2]| {
            let stop_time_update = stop_ids.map(|id| StopTimeUpdate { stop_id: Some(id.into()), ..Default::default() });
            let update =
                TripUpdate { stop_time_update: stop_time_update.into(), timestamp: Some(5), ..Default::default() };
            let entity = FeedEntity { id: Some("e".into()), trip_update: Some(update), ..Default::default() };
            FeedMessage { header: Some(FeedHeader::default()), entity: vec![entity] }.encode_to_vec()
        };
        let patched = Feed::from_source(&feed(["1:A", "1"]), &TripIds::default()).unwrap();
        assert_eq!(patched.protobuf, feed(["A", ""]));
    }
}

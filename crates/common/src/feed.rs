//! Feeds, held in their encoded form.
//!
//! Producers do not keep the messages they publish: a [`Section`] holds the entities of a feed already encoded, several
//! times smaller. Protobuf messages can be concatenated, so a response is made of a header followed by the sections, none
//! of which gets copied. The JSON output is only written when a client asks for it.

use std::{
    io::Write,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    task::{Context, Poll},
};

use axum::body::{Body, Bytes, HttpBody};
use http_body::{Frame, SizeHint};
use prost::{
    Message,
    encoding::{self, WireType},
};

use crate::gtfs_rt::{
    Alert, FeedEntity, FeedHeader, FeedMessage, Incrementality, TripModifications, TripUpdate, VehiclePosition,
};

/// What a feed holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    TripUpdates,
    VehiclePositions,
    ServiceAlerts,
}

/// Encoded entities, along with their date.
#[derive(Debug, Default)]
pub struct Section {
    /// The `entity` fields of a `FeedMessage`.
    protobuf: Bytes,
    /// The same, as JSON objects separated by commas.
    json: OnceLock<Bytes>,
    len: usize,
    /// Unix timestamp, in seconds.
    pub timestamp: i64,
}

impl Section {
    /// Number of entities.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn protobuf(&self) -> Bytes {
        self.protobuf.clone()
    }

    pub fn json(&self) -> Bytes {
        self.json.get_or_init(|| entities_to_json(&self.protobuf).into()).clone()
    }

    /// The same content, as of another time.
    pub fn dated(&self, timestamp: i64) -> Self {
        Self { protobuf: self.protobuf(), json: self.json.clone(), len: self.len, timestamp }
    }

    /// Decodes the entities.
    pub fn entities(&self) -> Vec<FeedEntity> {
        FeedMessage::decode(self.protobuf()).expect("sections hold valid entities").entity
    }
}

/// Decodes the entities one at a time, so as not to hold them all.
fn entities_to_json(mut protobuf: &[u8]) -> Vec<u8> {
    let mut json = Vec::with_capacity(protobuf.len() * 4);
    while !protobuf.is_empty() {
        let (_, _) = encoding::decode_key(&mut protobuf).expect("sections hold valid entities");
        let entity = FeedEntity::decode_length_delimited(&mut protobuf).expect("sections hold valid entities");
        if !json.is_empty() {
            json.push(b',');
        }
        serde_json::to_writer(&mut json, &entity).expect("messages are serializable");
    }
    json.shrink_to_fit();
    json
}

// --- Encoding

/// What an entity may hold.
pub trait Payload: Message {
    /// Its field number in `FeedEntity`.
    const TAG: u32;
}

impl Payload for TripUpdate {
    const TAG: u32 = 3;
}

impl Payload for VehiclePosition {
    const TAG: u32 = 4;
}

impl Payload for Alert {
    const TAG: u32 = 5;
}

impl Payload for TripModifications {
    const TAG: u32 = 8;
}

/// Field number of the entities in `FeedMessage`, and of the id in `FeedEntity`.
const ENTITY_TAG: u32 = 2;
const ID_TAG: u32 = 1;

/// Encodes entities one after the other, without having to gather them.
#[derive(Default)]
pub struct SectionBuilder {
    buffer: Vec<u8>,
    len: usize,
}

impl SectionBuilder {
    pub fn push(&mut self, id: &str, payload: &impl Payload) {
        append_entity(&mut self.buffer, id, payload);
        self.len += 1;
    }

    pub fn push_entity(&mut self, entity: &FeedEntity) {
        encoding::message::encode(ENTITY_TAG, entity, &mut self.buffer);
        self.len += 1;
    }

    /// Adds the entities of another section.
    pub fn append(&mut self, section: &Section) {
        self.buffer.extend_from_slice(&section.protobuf);
        self.len += section.len;
    }

    /// Adds the outcome of [`encode_entity`].
    pub fn push_encoded(&mut self, entity: &[u8]) {
        self.buffer.extend_from_slice(entity);
        self.len += 1;
    }

    pub fn with_capacity(bytes: usize) -> Self {
        Self { buffer: Vec::with_capacity(bytes), len: 0 }
    }

    pub fn finish(self, timestamp: i64) -> Section {
        // The buffer is not kept larger than needed
        let protobuf = Bytes::from(self.buffer.into_boxed_slice());
        Section { protobuf, json: OnceLock::new(), len: self.len, timestamp }
    }
}

/// Encodes an entity, to be added to some sections later on.
pub fn encode_entity(id: &str, payload: &impl Payload) -> Box<[u8]> {
    let mut buffer = Vec::new();
    append_entity(&mut buffer, id, payload);
    buffer.into()
}

fn append_entity<P: Payload>(buffer: &mut Vec<u8>, id: &str, payload: &P) {
    let id_length = encoding::key_len(ID_TAG) + encoding::encoded_len_varint(id.len() as u64) + id.len();
    let length = id_length + encoding::message::encoded_len(P::TAG, payload);
    buffer.reserve(length + 12);

    encoding::encode_key(ENTITY_TAG, WireType::LengthDelimited, buffer);
    encoding::encode_varint(length as u64, buffer);
    encoding::encode_key(ID_TAG, WireType::LengthDelimited, buffer);
    encoding::encode_varint(id.len() as u64, buffer);
    buffer.extend_from_slice(id.as_bytes());
    encoding::message::encode(P::TAG, payload, buffer);
}

// --- Responses

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Protobuf,
    Json,
}

/// Body of a feed made of the given sections, dated from `timestamp`.
pub fn body(sections: &[Arc<Section>], format: Format, timestamp: i64) -> Body {
    let header = FeedHeader {
        gtfs_realtime_version: Some("2.0".to_owned()),
        incrementality: Some(Incrementality::FullDataset.into()),
        timestamp: Some(timestamp as u64),
        feed_version: None,
    };

    let mut chunks = Vec::with_capacity(sections.len() * 2 + 2);
    match format {
        Format::Protobuf => {
            chunks.push(FeedMessage { header: Some(header), entity: Vec::new() }.encode_to_vec().into());
            chunks.extend(sections.iter().map(|section| section.protobuf()));
        }
        Format::Json => {
            let mut prefix = Vec::with_capacity(128);
            prefix.extend_from_slice(br#"{"header":"#);
            serde_json::to_writer(&mut prefix, &header).expect("messages are serializable");
            prefix.write_all(br#","entity":["#).expect("writing to memory does not fail");
            chunks.push(prefix.into());
            for section in sections.iter().filter(|section| !section.is_empty()) {
                if chunks.len() > 1 {
                    chunks.push(Bytes::from_static(b","));
                }
                chunks.push(section.json());
            }
            chunks.push(Bytes::from_static(b"]}"));
        }
    }
    Body::new(Chunks::new(chunks))
}

/// A body of a known length, in several parts.
struct Chunks {
    chunks: std::vec::IntoIter<Bytes>,
    remaining: u64,
}

impl Chunks {
    fn new(mut chunks: Vec<Bytes>) -> Self {
        chunks.retain(|chunk| !chunk.is_empty());
        Self { remaining: chunks.iter().map(|chunk| chunk.len() as u64).sum(), chunks: chunks.into_iter() }
    }
}

impl HttpBody for Chunks {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(mut self: Pin<&mut Self>, _: &mut Context) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let chunk = self.chunks.next();
        self.remaining -= chunk.as_ref().map_or(0, |chunk| chunk.len() as u64);
        Poll::Ready(chunk.map(|chunk| Ok(Frame::data(chunk))))
    }

    fn is_end_stream(&self) -> bool {
        self.chunks.len() == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

// --- Publication

/// Where the server finds the feeds.
pub trait Feeds: Send + Sync + 'static {
    /// The latest section of each kind, all of the same moment.
    fn sections(&self, kinds: &[Kind]) -> Vec<Arc<Section>>;
}

/// Feeds replaced as a whole each time their source is read.
#[derive(Default)]
pub struct Published(Mutex<[Arc<Section>; 3]>);

impl Published {
    pub fn set(&self, kind: Kind, section: Section) {
        self.set_all([(kind, section)]);
    }

    /// Replaces several sections at once: no client gets the new one of a kind with the former one of another.
    pub fn set_all(&self, sections: impl IntoIterator<Item = (Kind, Section)>) {
        let mut published = self.0.lock().unwrap();
        for (kind, section) in sections {
            published[kind as usize] = Arc::new(section);
        }
    }

    pub fn get(&self, kind: Kind) -> Arc<Section> {
        self.0.lock().unwrap()[kind as usize].clone()
    }
}

impl Feeds for Published {
    fn sections(&self, kinds: &[Kind]) -> Vec<Arc<Section>> {
        let published = self.0.lock().unwrap();
        kinds.iter().map(|&kind| published[kind as usize].clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;

    use super::*;
    use crate::gtfs_rt::{StopTimeUpdate, TripDescriptor};

    fn update(trip_id: &str) -> TripUpdate {
        TripUpdate {
            trip: Some(TripDescriptor { trip_id: Some(trip_id.into()), ..Default::default() }),
            stop_time_update: vec![StopTimeUpdate { stop_sequence: Some(0), ..Default::default() }],
            timestamp: Some(5),
            ..Default::default()
        }
    }

    fn section(trip_ids: &[&str]) -> Arc<Section> {
        let mut builder = SectionBuilder::default();
        for id in trip_ids {
            builder.push(&format!("ET:{id}"), &update(id));
        }
        Arc::new(builder.finish(0))
    }

    async fn read(sections: &[Arc<Section>], format: Format) -> Bytes {
        let body = body(sections, format, 1_800_000_000);
        let length = body.size_hint().exact().unwrap();
        let bytes = body.collect().await.unwrap().to_bytes();
        assert_eq!(bytes.len() as u64, length);
        bytes
    }

    #[tokio::test]
    async fn sections_make_up_a_valid_message() {
        let sections = [section(&["A", "B"]), section(&[]), section(&["C"])];
        let message = FeedMessage::decode(read(&sections, Format::Protobuf).await).unwrap();
        let expected =
            |id: &str| FeedEntity { id: Some(format!("ET:{id}")), trip_update: Some(update(id)), ..Default::default() };
        assert_eq!(message.entity, ["A", "B", "C"].map(expected));
        assert_eq!(message.header.as_ref().unwrap().timestamp, Some(1_800_000_000));

        // As a whole, the encoding is the one of prost
        assert_eq!(read(&sections, Format::Protobuf).await, message.encode_to_vec());
        assert_eq!(read(&sections, Format::Json).await, serde_json::to_vec(&message).unwrap());
    }

    #[tokio::test]
    async fn empty_feeds_are_valid() {
        let json = r#"{"header":{"gtfsRealtimeVersion":"2.0","incrementality":"FULL_DATASET","timestamp":"1800000000"},"entity":[]}"#;
        assert_eq!(read(&[section(&[]), section(&[])], Format::Json).await, json);
        assert!(FeedMessage::decode(read(&[], Format::Protobuf).await).unwrap().entity.is_empty());
    }
}

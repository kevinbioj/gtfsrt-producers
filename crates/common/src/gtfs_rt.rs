//! The GTFS-RT messages <https://gtfs.org/documentation/realtime/proto/>, both read from the sources and published.
//!
//! They hold the whole specification (as of `CarriageDetails` and `TripModifications`), so that nothing a source publishes
//! gets lost, extensions aside. Every scalar is optional so that explicitly set default values get encoded, as proto2 does.
//! The messages serialize to the protobuf JSON mapping: enums by name, 64-bit integers as strings, unset fields left out.
//! Lists of entities and of stop times are the exception: they are written even when empty. Reading is more lenient: enums
//! and 64-bit integers may also be plain numbers.
//!
//! The rare fields are boxed, to spare the memory of those that do not have them.
#![allow(clippy::enum_variant_names)] // Named after the specification

use std::{fmt::Display, marker::PhantomData, str::FromStr};

use prost::{Enumeration, Message};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{Error, IntoDeserializer, value::StrDeserializer},
};
use serde_with::skip_serializing_none;

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FeedMessage {
    #[prost(message, optional, tag = "1")]
    pub header: Option<FeedHeader>,
    #[prost(message, repeated, tag = "2")]
    pub entity: Vec<FeedEntity>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FeedHeader {
    #[prost(string, optional, tag = "1")]
    pub gtfs_realtime_version: Option<String>,
    #[prost(enumeration = "Incrementality", optional, tag = "2")]
    #[serde(with = "Name::<Incrementality>")]
    pub incrementality: Option<i32>,
    #[prost(uint64, optional, tag = "3")]
    #[serde(with = "Text")]
    pub timestamp: Option<u64>,
    #[prost(string, optional, tag = "4")]
    pub feed_version: Option<String>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FeedEntity {
    #[prost(string, optional, tag = "1")]
    pub id: Option<String>,
    #[prost(bool, optional, tag = "2")]
    pub is_deleted: Option<bool>,
    #[prost(message, optional, tag = "3")]
    pub trip_update: Option<TripUpdate>,
    #[prost(message, optional, tag = "4")]
    pub vehicle: Option<VehiclePosition>,
    #[prost(message, optional, boxed, tag = "5")]
    pub alert: Option<Box<Alert>>,
    #[prost(message, optional, boxed, tag = "6")]
    pub shape: Option<Box<Shape>>,
    #[prost(message, optional, boxed, tag = "7")]
    pub stop: Option<Box<Stop>>,
    #[prost(message, optional, boxed, tag = "8")]
    pub trip_modifications: Option<Box<TripModifications>>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TripUpdate {
    #[prost(message, optional, tag = "1")]
    pub trip: Option<TripDescriptor>,
    #[prost(message, repeated, tag = "2")]
    pub stop_time_update: Vec<StopTimeUpdate>,
    #[prost(message, optional, tag = "3")]
    pub vehicle: Option<VehicleDescriptor>,
    #[prost(uint64, optional, tag = "4")]
    #[serde(with = "Text")]
    pub timestamp: Option<u64>,
    #[prost(int32, optional, tag = "5")]
    pub delay: Option<i32>,
    #[prost(message, optional, boxed, tag = "6")]
    pub trip_properties: Option<Box<TripProperties>>,
}

#[skip_serializing_none]
#[derive(Clone, Copy, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StopTimeEvent {
    #[prost(int32, optional, tag = "1")]
    pub delay: Option<i32>,
    #[prost(int64, optional, tag = "2")]
    #[serde(with = "Text")]
    pub time: Option<i64>,
    #[prost(int32, optional, tag = "3")]
    pub uncertainty: Option<i32>,
    #[prost(int64, optional, tag = "4")]
    #[serde(with = "Text")]
    pub scheduled_time: Option<i64>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StopTimeUpdate {
    #[prost(uint32, optional, tag = "1")]
    pub stop_sequence: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub arrival: Option<StopTimeEvent>,
    #[prost(message, optional, tag = "3")]
    pub departure: Option<StopTimeEvent>,
    #[prost(string, optional, tag = "4")]
    pub stop_id: Option<String>,
    #[prost(enumeration = "StopScheduleRelationship", optional, tag = "5")]
    #[serde(with = "Name::<StopScheduleRelationship>")]
    pub schedule_relationship: Option<i32>,
    #[prost(message, optional, boxed, tag = "6")]
    pub stop_time_properties: Option<Box<StopTimeProperties>>,
    #[prost(enumeration = "OccupancyStatus", optional, tag = "7")]
    #[serde(with = "Name::<OccupancyStatus>")]
    pub departure_occupancy_status: Option<i32>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StopTimeProperties {
    #[prost(string, optional, tag = "1")]
    pub assigned_stop_id: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub stop_headsign: Option<String>,
    #[prost(enumeration = "DropOffPickupType", optional, tag = "3")]
    #[serde(with = "Name::<DropOffPickupType>")]
    pub pickup_type: Option<i32>,
    #[prost(enumeration = "DropOffPickupType", optional, tag = "4")]
    #[serde(with = "Name::<DropOffPickupType>")]
    pub drop_off_type: Option<i32>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TripProperties {
    #[prost(string, optional, tag = "1")]
    pub trip_id: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub start_date: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub start_time: Option<String>,
    #[prost(string, optional, tag = "4")]
    pub shape_id: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub trip_headsign: Option<String>,
    #[prost(string, optional, tag = "6")]
    pub trip_short_name: Option<String>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VehiclePosition {
    #[prost(message, optional, tag = "1")]
    pub trip: Option<TripDescriptor>,
    #[prost(message, optional, tag = "2")]
    pub position: Option<Position>,
    #[prost(uint32, optional, tag = "3")]
    pub current_stop_sequence: Option<u32>,
    #[prost(enumeration = "VehicleStopStatus", optional, tag = "4")]
    #[serde(with = "Name::<VehicleStopStatus>")]
    pub current_status: Option<i32>,
    #[prost(uint64, optional, tag = "5")]
    #[serde(with = "Text")]
    pub timestamp: Option<u64>,
    #[prost(enumeration = "CongestionLevel", optional, tag = "6")]
    #[serde(with = "Name::<CongestionLevel>")]
    pub congestion_level: Option<i32>,
    #[prost(string, optional, tag = "7")]
    pub stop_id: Option<String>,
    #[prost(message, optional, tag = "8")]
    pub vehicle: Option<VehicleDescriptor>,
    #[prost(enumeration = "OccupancyStatus", optional, tag = "9")]
    #[serde(with = "Name::<OccupancyStatus>")]
    pub occupancy_status: Option<i32>,
    #[prost(uint32, optional, tag = "10")]
    pub occupancy_percentage: Option<u32>,
    #[prost(message, repeated, tag = "11")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub multi_carriage_details: Vec<CarriageDetails>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CarriageDetails {
    #[prost(string, optional, tag = "1")]
    pub id: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub label: Option<String>,
    #[prost(enumeration = "OccupancyStatus", optional, tag = "3")]
    #[serde(with = "Name::<OccupancyStatus>")]
    pub occupancy_status: Option<i32>,
    #[prost(int32, optional, tag = "4")]
    pub occupancy_percentage: Option<i32>,
    #[prost(uint32, optional, tag = "5")]
    pub carriage_sequence: Option<u32>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Alert {
    #[prost(message, repeated, tag = "1")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub active_period: Vec<TimeRange>,
    #[prost(message, repeated, tag = "2")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub communication_period: Vec<TimeRange>,
    #[prost(message, repeated, tag = "3")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub impact_period: Vec<TimeRange>,
    #[prost(message, repeated, tag = "5")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub informed_entity: Vec<EntitySelector>,
    #[prost(enumeration = "Cause", optional, tag = "6")]
    #[serde(with = "Name::<Cause>")]
    pub cause: Option<i32>,
    #[prost(enumeration = "Effect", optional, tag = "7")]
    #[serde(with = "Name::<Effect>")]
    pub effect: Option<i32>,
    #[prost(message, optional, tag = "8")]
    pub url: Option<TranslatedString>,
    #[prost(message, optional, tag = "10")]
    pub header_text: Option<TranslatedString>,
    #[prost(message, optional, tag = "11")]
    pub description_text: Option<TranslatedString>,
    #[prost(message, optional, tag = "12")]
    pub tts_header_text: Option<TranslatedString>,
    #[prost(message, optional, tag = "13")]
    pub tts_description_text: Option<TranslatedString>,
    #[prost(enumeration = "SeverityLevel", optional, tag = "14")]
    #[serde(with = "Name::<SeverityLevel>")]
    pub severity_level: Option<i32>,
    #[prost(message, optional, boxed, tag = "15")]
    pub image: Option<Box<TranslatedImage>>,
    #[prost(message, optional, tag = "16")]
    pub image_alternative_text: Option<TranslatedString>,
    #[prost(message, optional, tag = "17")]
    pub cause_detail: Option<TranslatedString>,
    #[prost(message, optional, tag = "18")]
    pub effect_detail: Option<TranslatedString>,
}

#[skip_serializing_none]
#[derive(Clone, Copy, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TimeRange {
    #[prost(uint64, optional, tag = "1")]
    #[serde(with = "Text")]
    pub start: Option<u64>,
    #[prost(uint64, optional, tag = "2")]
    #[serde(with = "Text")]
    pub end: Option<u64>,
}

#[skip_serializing_none]
#[derive(Clone, Copy, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Position {
    #[prost(float, optional, tag = "1")]
    pub latitude: Option<f32>,
    #[prost(float, optional, tag = "2")]
    pub longitude: Option<f32>,
    #[prost(float, optional, tag = "3")]
    pub bearing: Option<f32>,
    #[prost(double, optional, tag = "4")]
    pub odometer: Option<f64>,
    #[prost(float, optional, tag = "5")]
    pub speed: Option<f32>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TripDescriptor {
    #[prost(string, optional, tag = "1")]
    pub trip_id: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub start_time: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub start_date: Option<String>,
    #[prost(enumeration = "TripScheduleRelationship", optional, tag = "4")]
    #[serde(with = "Name::<TripScheduleRelationship>")]
    pub schedule_relationship: Option<i32>,
    #[prost(string, optional, tag = "5")]
    pub route_id: Option<String>,
    #[prost(uint32, optional, tag = "6")]
    pub direction_id: Option<u32>,
    #[prost(message, optional, boxed, tag = "7")]
    pub modified_trip: Option<Box<ModifiedTripSelector>>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModifiedTripSelector {
    #[prost(string, optional, tag = "1")]
    pub modifications_id: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub affected_trip_id: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub start_time: Option<String>,
    #[prost(string, optional, tag = "4")]
    pub start_date: Option<String>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VehicleDescriptor {
    #[prost(string, optional, tag = "1")]
    pub id: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub label: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub license_plate: Option<String>,
    #[prost(enumeration = "WheelchairAccessible", optional, tag = "4")]
    #[serde(with = "Name::<WheelchairAccessible>")]
    pub wheelchair_accessible: Option<i32>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EntitySelector {
    #[prost(string, optional, tag = "1")]
    pub agency_id: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub route_id: Option<String>,
    #[prost(int32, optional, tag = "3")]
    pub route_type: Option<i32>,
    #[prost(message, optional, boxed, tag = "4")]
    pub trip: Option<Box<TripDescriptor>>,
    #[prost(string, optional, tag = "5")]
    pub stop_id: Option<String>,
    #[prost(uint32, optional, tag = "6")]
    pub direction_id: Option<u32>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TranslatedString {
    #[prost(message, repeated, tag = "1")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub translation: Vec<Translation>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Translation {
    #[prost(string, optional, tag = "1")]
    pub text: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub language: Option<String>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TranslatedImage {
    #[prost(message, repeated, tag = "1")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub localized_image: Vec<LocalizedImage>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LocalizedImage {
    #[prost(string, optional, tag = "1")]
    pub url: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub media_type: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub language: Option<String>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Shape {
    #[prost(string, optional, tag = "1")]
    pub shape_id: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub encoded_polyline: Option<String>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Stop {
    #[prost(string, optional, tag = "1")]
    pub stop_id: Option<String>,
    #[prost(message, optional, tag = "2")]
    pub stop_code: Option<TranslatedString>,
    #[prost(message, optional, tag = "3")]
    pub stop_name: Option<TranslatedString>,
    #[prost(message, optional, tag = "4")]
    pub tts_stop_name: Option<TranslatedString>,
    #[prost(message, optional, tag = "5")]
    pub stop_desc: Option<TranslatedString>,
    #[prost(float, optional, tag = "6")]
    pub stop_lat: Option<f32>,
    #[prost(float, optional, tag = "7")]
    pub stop_lon: Option<f32>,
    #[prost(string, optional, tag = "8")]
    pub zone_id: Option<String>,
    #[prost(message, optional, tag = "9")]
    pub stop_url: Option<TranslatedString>,
    #[prost(string, optional, tag = "11")]
    pub parent_station: Option<String>,
    #[prost(string, optional, tag = "12")]
    pub stop_timezone: Option<String>,
    #[prost(enumeration = "WheelchairBoarding", optional, tag = "13")]
    #[serde(with = "Name::<WheelchairBoarding>")]
    pub wheelchair_boarding: Option<i32>,
    #[prost(string, optional, tag = "14")]
    pub level_id: Option<String>,
    #[prost(message, optional, tag = "15")]
    pub platform_code: Option<TranslatedString>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TripModifications {
    #[prost(message, repeated, tag = "1")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub selected_trips: Vec<SelectedTrips>,
    #[prost(string, repeated, tag = "2")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub start_times: Vec<String>,
    #[prost(string, repeated, tag = "3")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub service_dates: Vec<String>,
    #[prost(message, repeated, tag = "4")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub modifications: Vec<Modification>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Modification {
    #[prost(message, optional, tag = "1")]
    pub start_stop_selector: Option<StopSelector>,
    #[prost(message, optional, tag = "2")]
    pub end_stop_selector: Option<StopSelector>,
    #[prost(int32, optional, tag = "3")]
    pub propagated_modification_delay: Option<i32>,
    #[prost(message, repeated, tag = "4")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub replacement_stops: Vec<ReplacementStop>,
    #[prost(string, optional, tag = "5")]
    pub service_alert_id: Option<String>,
    #[prost(uint64, optional, tag = "6")]
    #[serde(with = "Text")]
    pub last_modified_time: Option<u64>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SelectedTrips {
    #[prost(string, repeated, tag = "1")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub trip_ids: Vec<String>,
    #[prost(string, optional, tag = "2")]
    pub shape_id: Option<String>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StopSelector {
    #[prost(uint32, optional, tag = "1")]
    pub stop_sequence: Option<u32>,
    #[prost(string, optional, tag = "2")]
    pub stop_id: Option<String>,
}

#[skip_serializing_none]
#[derive(Clone, PartialEq, Message, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReplacementStop {
    #[prost(int32, optional, tag = "1")]
    pub travel_time_to_stop: Option<i32>,
    #[prost(string, optional, tag = "2")]
    pub stop_id: Option<String>,
}

// --- Shorthands

impl StopTimeEvent {
    /// An event that is only known by its time, in seconds since the epoch.
    pub fn at(time: i64) -> Self {
        Self { time: Some(time), ..Default::default() }
    }
}

impl VehicleDescriptor {
    /// A vehicle labelled by its id.
    pub fn labelled(id: String) -> Self {
        Self { label: Some(id.clone()), id: Some(id), ..Default::default() }
    }
}

impl Cause {
    /// Reads the name of the specification, such as `STRIKE`.
    pub fn from_name(name: &str) -> Option<Self> {
        read_name(name)
    }
}

impl Effect {
    /// Reads the name of the specification, such as `NO_SERVICE`.
    pub fn from_name(name: &str) -> Option<Self> {
        read_name(name)
    }
}

fn read_name<'de, E: Deserialize<'de>>(name: &'de str) -> Option<E> {
    let name: StrDeserializer<serde::de::value::Error> = name.into_deserializer();
    E::deserialize(name).ok()
}

// --- Enumerations

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum Incrementality {
    FullDataset = 0,
    Differential = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum StopScheduleRelationship {
    Scheduled = 0,
    Skipped = 1,
    NoData = 2,
    Unscheduled = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum DropOffPickupType {
    Regular = 0,
    None = 1,
    PhoneAgency = 2,
    CoordinateWithDriver = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum VehicleStopStatus {
    IncomingAt = 0,
    StoppedAt = 1,
    InTransitTo = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum CongestionLevel {
    UnknownCongestionLevel = 0,
    RunningSmoothly = 1,
    StopAndGo = 2,
    Congestion = 3,
    SevereCongestion = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum OccupancyStatus {
    Empty = 0,
    ManySeatsAvailable = 1,
    FewSeatsAvailable = 2,
    StandingRoomOnly = 3,
    CrushedStandingRoomOnly = 4,
    Full = 5,
    NotAcceptingPassengers = 6,
    NoDataAvailable = 7,
    NotBoardable = 8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum Cause {
    UnknownCause = 1,
    OtherCause = 2,
    TechnicalProblem = 3,
    Strike = 4,
    Demonstration = 5,
    Accident = 6,
    Holiday = 7,
    Weather = 8,
    Maintenance = 9,
    Construction = 10,
    PoliceActivity = 11,
    MedicalEmergency = 12,
    SpecialEvent = 13,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum Effect {
    NoService = 1,
    ReducedService = 2,
    SignificantDelays = 3,
    Detour = 4,
    AdditionalService = 5,
    ModifiedService = 6,
    OtherEffect = 7,
    UnknownEffect = 8,
    StopMoved = 9,
    NoEffect = 10,
    AccessibilityIssue = 11,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum SeverityLevel {
    UnknownSeverity = 1,
    Info = 2,
    Warning = 3,
    Severe = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum TripScheduleRelationship {
    Scheduled = 0,
    Added = 1,
    Unscheduled = 2,
    Canceled = 3,
    Replacement = 5,
    Duplicated = 6,
    Deleted = 7,
    New = 8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum WheelchairAccessible {
    NoValue = 0,
    Unknown = 1,
    WheelchairAccessible = 2,
    WheelchairInaccessible = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(i32)]
pub enum WheelchairBoarding {
    Unknown = 0,
    Available = 1,
    NotAvailable = 2,
}

// --- JSON mapping

/// 64-bit integers, written as strings.
struct Text;

impl Text {
    fn serialize<T: Display, S: Serializer>(value: &Option<T>, serializer: S) -> Result<S::Ok, S::Error> {
        value.as_ref().map(T::to_string).serialize(serializer)
    }

    fn deserialize<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
    where
        T: Deserialize<'de> + FromStr<Err: Display>,
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Written<T> {
            Number(T),
            Text(String),
        }

        match Option::deserialize(deserializer)? {
            Some(Written::Number(value)) => Ok(Some(value)),
            Some(Written::Text(text)) => text.parse().map(Some).map_err(D::Error::custom),
            None => Ok(None),
        }
    }
}

/// Values of the enum `E`, written by name. Those unknown to it stay numbers.
struct Name<E>(PhantomData<E>);

impl<E> Name<E> {
    fn serialize<S: Serializer>(value: &Option<i32>, serializer: S) -> Result<S::Ok, S::Error>
    where
        E: TryFrom<i32> + Serialize,
    {
        match value.map(|value| E::try_from(value).map_err(|_| value)) {
            Some(Ok(name)) => name.serialize(serializer),
            Some(Err(number)) => serializer.serialize_i32(number),
            None => serializer.serialize_none(),
        }
    }

    fn deserialize<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
    where
        E: Deserialize<'de> + Into<i32>,
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Written<E> {
            Number(i32),
            Name(E),
        }

        Ok(match Option::<Written<E>>::deserialize(deserializer)? {
            Some(Written::Number(value)) => Some(value),
            Some(Written::Name(name)) => Some(name.into()),
            None => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_reads_back_from_either_form() {
        let entity = FeedEntity {
            id: Some("VM:1".into()),
            vehicle: Some(VehiclePosition {
                position: Some(Position { latitude: Some(49.4431), bearing: Some(90.0), ..Default::default() }),
                current_status: Some(VehicleStopStatus::StoppedAt.into()),
                // Unknown to the specification
                congestion_level: Some(12),
                timestamp: Some(1_790_000_000),
                ..Default::default()
            }),
            ..Default::default()
        };
        let json = serde_json::to_value(&entity).unwrap();
        assert_eq!(json["vehicle"]["timestamp"], "1790000000");
        assert_eq!(json["vehicle"]["currentStatus"], "STOPPED_AT");
        assert_eq!(serde_json::from_value::<FeedEntity>(json.clone()).unwrap(), entity);

        let mut numbers = json;
        numbers["vehicle"]["timestamp"] = 1_790_000_000.into();
        numbers["vehicle"]["currentStatus"] = 1.into();
        numbers["vehicle"]["position"]["latitude"] = f64::from(49.4431_f32).into();
        assert_eq!(serde_json::from_value::<FeedEntity>(numbers).unwrap(), entity);
    }

    #[test]
    fn causes_and_effects_are_read_by_name() {
        assert_eq!(Cause::from_name("STRIKE"), Some(Cause::Strike));
        assert_eq!(Effect::from_name("NO_SERVICE"), Some(Effect::NoService));
        assert_eq!(Effect::from_name("Detour"), None);
    }
}

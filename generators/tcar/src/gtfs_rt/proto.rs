//! Les messages du GTFS-RT, et leur double écriture : protobuf et JSON.
//!
//! Un codec sur mesure plutôt que du code généré : le feed se sert aussi en JSON, sous la forme
//! canonique de protobuf (énumérations par leur nom, entiers de 64 bits en chaînes), et l'état du
//! producteur se relit et s'écrit en JSON sous une autre (tout en nombres, cf. `state_cache`). Les
//! entiers sont tous des `i64` et les flottants des `f64` : le format du fil ne regarde que
//! l'encodage.
//!
//! Un champ absent est `None`. La valeur par défaut que le protobuf lui prête est à l'appelant de la
//! dire, là où elle compte.

use std::cell::Cell;

use anyhow::{Result, bail};
use serde::de::{Deserialize, Deserializer};
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::Value;

/// Un message : son encodage protobuf, et sa relecture depuis l'un ou l'autre format.
pub trait Message: Default + Serialize {
    fn encode(&self, out: &mut Vec<u8>);
    fn merge(&mut self, reader: &mut Reader) -> Result<()>;
    /// Relit la forme JSON qu'écrit l'état ; les noms d'énumération y sont admis aussi.
    fn from_json(value: &Value) -> Self;

    fn decode(bytes: &[u8]) -> Result<Self> {
        let mut message = Self::default();
        message.merge(&mut Reader { bytes })?;
        Ok(message)
    }

    fn encoded(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode(&mut out);
        out
    }
}

thread_local! {
    static CANONICAL: Cell<bool> = const { Cell::new(false) };
}

/// Le message en JSON canonique : énumérations par leur nom, entiers de 64 bits en chaînes.
pub fn canonical_json<T: Serialize>(value: &T) -> String {
    CANONICAL.set(true);
    let json = serde_json::to_string(value);
    CANONICAL.set(false);
    json.expect("un message se sérialise toujours")
}

// ---

/// Un curseur sur un message protobuf. Chaque champ est précédé d'un varint qui porte son numéro et son type
/// de codage, `(numéro << 3) | type` : c'est ce qui permet de sauter proprement ce qu'on ne connaît pas.
pub struct Reader<'a> {
    pub bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        for shift in (0..70).step_by(7) {
            let Some((&byte, rest)) = self.bytes.split_first() else { bail!("message tronqué") };
            self.bytes = rest;
            if shift < 64 {
                value |= u64::from(byte & 0x7f) << shift;
            }
            if byte < 0x80 {
                return Ok(value);
            }
        }
        bail!("varint invalide")
    }

    pub fn take(&mut self, length: usize) -> Result<&'a [u8]> {
        if length > self.bytes.len() {
            bail!("message tronqué");
        }
        let (head, rest) = self.bytes.split_at(length);
        self.bytes = rest;
        Ok(head)
    }

    pub fn delimited(&mut self) -> Result<&'a [u8]> {
        let length = self.varint()?;
        self.take(usize::try_from(length)?)
    }

    pub fn skip(&mut self, wire: u64) -> Result<()> {
        match wire {
            0 => drop(self.varint()?),
            1 => drop(self.take(8)?),
            2 => drop(self.delimited()?),
            3 => loop {
                let tag = self.varint()?;
                if tag & 7 == 4 {
                    break;
                }
                self.skip(tag & 7)?;
            },
            5 => drop(self.take(4)?),
            _ => bail!("type de champ inconnu"),
        }
        Ok(())
    }
}

pub fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Un champ à longueur préfixée, que `write` remplit en place.
pub fn put_delimited(out: &mut Vec<u8>, tag: u64, write: impl FnOnce(&mut Vec<u8>)) {
    put_varint(out, tag << 3 | 2);
    let start = out.len();
    out.push(0);
    write(out);
    let length = out.len() - start - 1;
    if length < 0x80 {
        out[start] = length as u8;
    } else {
        let mut prefix = Vec::with_capacity(5);
        put_varint(&mut prefix, length as u64);
        out.splice(start..=start, prefix);
    }
}

// ---

type Names = &'static [(i64, &'static str)];

/// Une énumération : son nom en JSON canonique, son numéro ailleurs.
struct EnumJson(i64, Names);
impl Serialize for EnumJson {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.1.iter().find(|(value, _)| CANONICAL.get() && *value == self.0) {
            Some((_, name)) => serializer.serialize_str(name),
            None => serializer.serialize_i64(self.0),
        }
    }
}

struct LongJson(i64);
impl Serialize for LongJson {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if CANONICAL.get() { serializer.collect_str(&self.0) } else { serializer.serialize_i64(self.0) }
    }
}

/// Un flottant, écrit sans décimale quand il est entier.
pub struct FloatJson(pub f64);
impl Serialize for FloatJson {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.fract() == 0.0 && self.0.abs() < 1e15 {
            serializer.serialize_i64(self.0 as i64)
        } else {
            serializer.serialize_f64(self.0)
        }
    }
}

fn integer_of(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| number.as_f64().map(|float| float as i64)),
        Value::String(text) => text.parse().ok(),
        // L'écriture qu'avaient les entiers de 64 bits décodés par la version Node du producteur.
        Value::Object(long) => {
            let part = |key| long.get(key).and_then(Value::as_i64).map(|bits| bits as u32 as u64);
            Some((part("high")? << 32 | part("low")?) as i64)
        }
        _ => None,
    }
}

fn enum_of(value: &Value, names: Names) -> Option<i64> {
    match value {
        Value::String(text) => names.iter().find(|(_, name)| name == text).map(|(value, _)| *value),
        other => integer_of(other),
    }
}

macro_rules! field_type {
    (string) => { Option<String> };
    (strings) => { Vec<String> };
    (float) => { Option<f64> };
    (double) => { Option<f64> };
    (boolean) => { Option<bool> };
    (enumeration $names:ident) => { Option<i64> };
    (message $type:ident) => { Option<$type> };
    (messages $type:ident) => { Vec<$type> };
    ($integer:ident) => { Option<i64> };
}

macro_rules! put_field {
    ($out:ident, $tag:literal, $value:expr, string) => {
        if let Some(text) = &$value {
            put_delimited($out, $tag, |out| out.extend_from_slice(text.as_bytes()));
        }
    };
    ($out:ident, $tag:literal, $value:expr, strings) => {
        for text in &$value {
            put_delimited($out, $tag, |out| out.extend_from_slice(text.as_bytes()));
        }
    };
    ($out:ident, $tag:literal, $value:expr, float) => {
        if let Some(float) = $value {
            put_varint($out, $tag << 3 | 5);
            $out.extend_from_slice(&(float as f32).to_le_bytes());
        }
    };
    ($out:ident, $tag:literal, $value:expr, double) => {
        if let Some(float) = $value {
            put_varint($out, $tag << 3 | 1);
            $out.extend_from_slice(&float.to_le_bytes());
        }
    };
    ($out:ident, $tag:literal, $value:expr, boolean) => {
        if let Some(flag) = $value {
            put_varint($out, $tag << 3);
            $out.push(u8::from(flag));
        }
    };
    ($out:ident, $tag:literal, $value:expr, message $type:ident) => {
        if let Some(message) = &$value {
            put_delimited($out, $tag, |out| message.encode(out));
        }
    };
    ($out:ident, $tag:literal, $value:expr, messages $type:ident) => {
        for message in &$value {
            put_delimited($out, $tag, |out| message.encode(out));
        }
    };
    ($out:ident, $tag:literal, $value:expr, $($integer:ident)+) => {
        if let Some(integer) = $value {
            put_varint($out, $tag << 3);
            put_varint($out, integer as u64);
        }
    };
}

macro_rules! read_field {
    ($reader:ident, $wire:ident, $slot:expr, string) => {
        if $wire == 2 {
            $slot = Some(String::from_utf8_lossy($reader.delimited()?).into_owned());
            continue;
        }
    };
    ($reader:ident, $wire:ident, $slot:expr, strings) => {
        if $wire == 2 {
            $slot.push(String::from_utf8_lossy($reader.delimited()?).into_owned());
            continue;
        }
    };
    ($reader:ident, $wire:ident, $slot:expr, float) => {
        if $wire == 5 {
            $slot = Some(f64::from(f32::from_le_bytes($reader.take(4)?.try_into()?)));
            continue;
        }
    };
    ($reader:ident, $wire:ident, $slot:expr, double) => {
        if $wire == 1 {
            $slot = Some(f64::from_le_bytes($reader.take(8)?.try_into()?));
            continue;
        }
    };
    ($reader:ident, $wire:ident, $slot:expr, boolean) => {
        if $wire == 0 {
            $slot = Some($reader.varint()? != 0);
            continue;
        }
    };
    ($reader:ident, $wire:ident, $slot:expr, message $type:ident) => {
        if $wire == 2 {
            let bytes = $reader.delimited()?;
            $slot.get_or_insert_with(<$type>::default).merge(&mut Reader { bytes })?;
            continue;
        }
    };
    ($reader:ident, $wire:ident, $slot:expr, messages $type:ident) => {
        if $wire == 2 {
            $slot.push(<$type>::decode($reader.delimited()?)?);
            continue;
        }
    };
    ($reader:ident, $wire:ident, $slot:expr, uint32) => {
        if $wire == 0 {
            $slot = Some(i64::from($reader.varint()? as u32));
            continue;
        }
    };
    ($reader:ident, $wire:ident, $slot:expr, long) => {
        if $wire == 0 {
            $slot = Some($reader.varint()? as i64);
            continue;
        }
    };
    ($reader:ident, $wire:ident, $slot:expr, $($integer:ident)+) => {
        if $wire == 0 {
            $slot = Some(i64::from($reader.varint()? as i32));
            continue;
        }
    };
}

macro_rules! write_json {
    ($map:ident, $key:literal, $value:expr, strings) => {
        if !$value.is_empty() {
            $map.serialize_entry($key, &$value)?;
        }
    };
    ($map:ident, $key:literal, $value:expr, messages $type:ident) => {
        if !$value.is_empty() {
            $map.serialize_entry($key, &$value)?;
        }
    };
    ($map:ident, $key:literal, $value:expr, $($kind:ident)+) => {
        if let Some(value) = &$value {
            $map.serialize_entry($key, &json_value!(value, $($kind)+))?;
        }
    };
}

macro_rules! json_value {
    ($value:ident, float) => {
        FloatJson(*$value)
    };
    ($value:ident, double) => {
        FloatJson(*$value)
    };
    ($value:ident, long) => {
        LongJson(*$value)
    };
    ($value:ident, enumeration $names:ident) => {
        EnumJson(*$value, $names)
    };
    ($value:ident, $($kind:ident)+) => {
        $value
    };
}

macro_rules! read_json {
    ($value:expr, string) => {
        $value.and_then(Value::as_str).map(str::to_owned)
    };
    ($value:expr, strings) => {
        $value.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
    };
    ($value:expr, float) => {
        $value.and_then(Value::as_f64)
    };
    ($value:expr, double) => {
        $value.and_then(Value::as_f64)
    };
    ($value:expr, boolean) => {
        $value.and_then(Value::as_bool)
    };
    ($value:expr, enumeration $names:ident) => {
        $value.and_then(|value| enum_of(value, $names))
    };
    ($value:expr, message $type:ident) => {
        $value.filter(|value| value.is_object()).map(<$type>::from_json)
    };
    ($value:expr, messages $type:ident) => {
        $value.and_then(Value::as_array).into_iter().flatten().map(<$type>::from_json).collect()
    };
    ($value:expr, $integer:ident) => {
        $value.and_then(integer_of)
    };
}

macro_rules! messages {
    ($($name:ident { $($tag:literal $field:ident $json:literal ($($kind:ident)+))* })*) => {$(
        #[derive(Clone, Debug, Default, PartialEq)]
        pub struct $name { $(pub $field: field_type!($($kind)+),)* }

        impl Message for $name {
            fn encode(&self, out: &mut Vec<u8>) {
                $(put_field!(out, $tag, self.$field, $($kind)+);)*
            }

            fn merge(&mut self, reader: &mut Reader) -> Result<()> {
                while !reader.bytes.is_empty() {
                    let key = reader.varint()?;
                    let wire = key & 7;
                    match key >> 3 {
                        $($tag => { read_field!(reader, wire, self.$field, $($kind)+); })*
                        _ => {}
                    }
                    reader.skip(wire)?;
                }
                Ok(())
            }

            fn from_json(value: &Value) -> Self {
                Self { $($field: read_json!(value.get($json), $($kind)+),)* }
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(None)?;
                $(write_json!(map, $json, self.$field, $($kind)+);)*
                map.end()
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Value::deserialize(deserializer).map(|value| Self::from_json(&value))
            }
        }
    )*};
}

macro_rules! enumerations {
    ($($module:ident $names:ident { $($variant:ident = $value:literal)* })*) => {$(
        pub mod $module { $(pub const $variant: i64 = $value;)* }
        pub const $names: Names = &[$(($value, stringify!($variant)),)*];
    )*};
}

enumerations! {
    incrementality INCREMENTALITY { FULL_DATASET = 0 DIFFERENTIAL = 1 }
    stop_schedule STOP_SCHEDULE { SCHEDULED = 0 SKIPPED = 1 NO_DATA = 2 UNSCHEDULED = 3 }
    pickup_type PICKUP_TYPE { REGULAR = 0 NONE = 1 PHONE_AGENCY = 2 COORDINATE_WITH_DRIVER = 3 }
    stop_status STOP_STATUS { INCOMING_AT = 0 STOPPED_AT = 1 IN_TRANSIT_TO = 2 }
    congestion CONGESTION_LEVEL { UNKNOWN_CONGESTION_LEVEL = 0 RUNNING_SMOOTHLY = 1 STOP_AND_GO = 2 CONGESTION = 3 SEVERE_CONGESTION = 4 }
    occupancy OCCUPANCY {
        EMPTY = 0 MANY_SEATS_AVAILABLE = 1 FEW_SEATS_AVAILABLE = 2 STANDING_ROOM_ONLY = 3 CRUSHED_STANDING_ROOM_ONLY = 4
        FULL = 5 NOT_ACCEPTING_PASSENGERS = 6 NO_DATA_AVAILABLE = 7 NOT_BOARDABLE = 8
    }
    cause CAUSE {
        UNKNOWN_CAUSE = 1 OTHER_CAUSE = 2 TECHNICAL_PROBLEM = 3 STRIKE = 4 DEMONSTRATION = 5 ACCIDENT = 6 HOLIDAY = 7
        WEATHER = 8 MAINTENANCE = 9 CONSTRUCTION = 10 POLICE_ACTIVITY = 11 MEDICAL_EMERGENCY = 12 SPECIAL_EVENT = 13
    }
    effect EFFECT {
        NO_SERVICE = 1 REDUCED_SERVICE = 2 SIGNIFICANT_DELAYS = 3 DETOUR = 4 ADDITIONAL_SERVICE = 5 MODIFIED_SERVICE = 6
        OTHER_EFFECT = 7 UNKNOWN_EFFECT = 8 STOP_MOVED = 9 NO_EFFECT = 10 ACCESSIBILITY_ISSUE = 11
    }
    severity SEVERITY { UNKNOWN_SEVERITY = 1 INFO = 2 WARNING = 3 SEVERE = 4 }
    trip_schedule TRIP_SCHEDULE {
        SCHEDULED = 0 ADDED = 1 UNSCHEDULED = 2 CANCELED = 3 REPLACEMENT = 5 DUPLICATED = 6 DELETED = 7 NEW = 8
    }
    wheelchair WHEELCHAIR { NO_VALUE = 0 UNKNOWN = 1 WHEELCHAIR_ACCESSIBLE = 2 WHEELCHAIR_INACCESSIBLE = 3 }
    boarding BOARDING { UNKNOWN = 0 AVAILABLE = 1 NOT_AVAILABLE = 2 }
}

messages! {
    FeedMessage { 1 header "header" (message FeedHeader) 2 entity "entity" (messages FeedEntity) }
    FeedHeader {
        1 gtfs_realtime_version "gtfsRealtimeVersion" (string)
        2 incrementality "incrementality" (enumeration INCREMENTALITY)
        3 timestamp "timestamp" (long)
        4 feed_version "feedVersion" (string)
    }
    FeedEntity {
        1 id "id" (string)
        2 is_deleted "isDeleted" (boolean)
        3 trip_update "tripUpdate" (message TripUpdate)
        4 vehicle "vehicle" (message VehiclePosition)
        5 alert "alert" (message Alert)
        6 shape "shape" (message Shape)
        7 stop "stop" (message Stop)
        8 trip_modifications "tripModifications" (message TripModifications)
    }
    TripUpdate {
        1 trip "trip" (message TripDescriptor)
        2 stop_time_update "stopTimeUpdate" (messages StopTimeUpdate)
        3 vehicle "vehicle" (message VehicleDescriptor)
        4 timestamp "timestamp" (long)
        5 delay "delay" (int32)
        6 trip_properties "tripProperties" (message TripProperties)
    }
    StopTimeEvent {
        1 delay "delay" (int32)
        2 time "time" (long)
        3 uncertainty "uncertainty" (int32)
        4 scheduled_time "scheduledTime" (long)
    }
    StopTimeUpdate {
        1 stop_sequence "stopSequence" (uint32)
        2 arrival "arrival" (message StopTimeEvent)
        3 departure "departure" (message StopTimeEvent)
        4 stop_id "stopId" (string)
        5 schedule_relationship "scheduleRelationship" (enumeration STOP_SCHEDULE)
        6 stop_time_properties "stopTimeProperties" (message StopTimeProperties)
        7 departure_occupancy_status "departureOccupancyStatus" (enumeration OCCUPANCY)
    }
    StopTimeProperties {
        1 assigned_stop_id "assignedStopId" (string)
        2 stop_headsign "stopHeadsign" (string)
        3 pickup_type "pickupType" (enumeration PICKUP_TYPE)
        4 drop_off_type "dropOffType" (enumeration PICKUP_TYPE)
    }
    TripProperties {
        1 trip_id "tripId" (string)
        2 start_date "startDate" (string)
        3 start_time "startTime" (string)
        4 shape_id "shapeId" (string)
        5 trip_headsign "tripHeadsign" (string)
        6 trip_short_name "tripShortName" (string)
    }
    VehiclePosition {
        1 trip "trip" (message TripDescriptor)
        2 position "position" (message Position)
        3 current_stop_sequence "currentStopSequence" (uint32)
        4 current_status "currentStatus" (enumeration STOP_STATUS)
        5 timestamp "timestamp" (long)
        6 congestion_level "congestionLevel" (enumeration CONGESTION_LEVEL)
        7 stop_id "stopId" (string)
        8 vehicle "vehicle" (message VehicleDescriptor)
        9 occupancy_status "occupancyStatus" (enumeration OCCUPANCY)
        10 occupancy_percentage "occupancyPercentage" (uint32)
        11 multi_carriage_details "multiCarriageDetails" (messages CarriageDetails)
    }
    CarriageDetails {
        1 id "id" (string)
        2 label "label" (string)
        3 occupancy_status "occupancyStatus" (enumeration OCCUPANCY)
        4 occupancy_percentage "occupancyPercentage" (int32)
        5 carriage_sequence "carriageSequence" (uint32)
    }
    Alert {
        1 active_period "activePeriod" (messages TimeRange)
        2 communication_period "communicationPeriod" (messages TimeRange)
        3 impact_period "impactPeriod" (messages TimeRange)
        5 informed_entity "informedEntity" (messages EntitySelector)
        6 cause "cause" (enumeration CAUSE)
        7 effect "effect" (enumeration EFFECT)
        8 url "url" (message TranslatedString)
        10 header_text "headerText" (message TranslatedString)
        11 description_text "descriptionText" (message TranslatedString)
        12 tts_header_text "ttsHeaderText" (message TranslatedString)
        13 tts_description_text "ttsDescriptionText" (message TranslatedString)
        14 severity_level "severityLevel" (enumeration SEVERITY)
        15 image "image" (message TranslatedImage)
        16 image_alternative_text "imageAlternativeText" (message TranslatedString)
        17 cause_detail "causeDetail" (message TranslatedString)
        18 effect_detail "effectDetail" (message TranslatedString)
    }
    TimeRange { 1 start "start" (long) 2 end "end" (long) }
    Position {
        1 latitude "latitude" (float)
        2 longitude "longitude" (float)
        3 bearing "bearing" (float)
        4 odometer "odometer" (double)
        5 speed "speed" (float)
    }
    TripDescriptor {
        1 trip_id "tripId" (string)
        2 start_time "startTime" (string)
        3 start_date "startDate" (string)
        4 schedule_relationship "scheduleRelationship" (enumeration TRIP_SCHEDULE)
        5 route_id "routeId" (string)
        6 direction_id "directionId" (uint32)
        7 modified_trip "modifiedTrip" (message ModifiedTripSelector)
    }
    ModifiedTripSelector {
        1 modifications_id "modificationsId" (string)
        2 affected_trip_id "affectedTripId" (string)
        3 start_time "startTime" (string)
        4 start_date "startDate" (string)
    }
    VehicleDescriptor {
        1 id "id" (string)
        2 label "label" (string)
        3 license_plate "licensePlate" (string)
        4 wheelchair_accessible "wheelchairAccessible" (enumeration WHEELCHAIR)
    }
    EntitySelector {
        1 agency_id "agencyId" (string)
        2 route_id "routeId" (string)
        3 route_type "routeType" (int32)
        4 trip "trip" (message TripDescriptor)
        5 stop_id "stopId" (string)
        6 direction_id "directionId" (uint32)
    }
    TranslatedString { 1 translation "translation" (messages Translation) }
    Translation { 1 text "text" (string) 2 language "language" (string) }
    TranslatedImage { 1 localized_image "localizedImage" (messages LocalizedImage) }
    LocalizedImage { 1 url "url" (string) 2 media_type "mediaType" (string) 3 language "language" (string) }
    Shape { 1 shape_id "shapeId" (string) 2 encoded_polyline "encodedPolyline" (string) }
    Stop {
        1 stop_id "stopId" (string)
        2 stop_code "stopCode" (message TranslatedString)
        3 stop_name "stopName" (message TranslatedString)
        4 tts_stop_name "ttsStopName" (message TranslatedString)
        5 stop_desc "stopDesc" (message TranslatedString)
        6 stop_lat "stopLat" (float)
        7 stop_lon "stopLon" (float)
        8 zone_id "zoneId" (string)
        9 stop_url "stopUrl" (message TranslatedString)
        11 parent_station "parentStation" (string)
        12 stop_timezone "stopTimezone" (string)
        13 wheelchair_boarding "wheelchairBoarding" (enumeration BOARDING)
        14 level_id "levelId" (string)
        15 platform_code "platformCode" (message TranslatedString)
    }
    TripModifications {
        1 selected_trips "selectedTrips" (messages SelectedTrips)
        2 start_times "startTimes" (strings)
        3 service_dates "serviceDates" (strings)
        4 modifications "modifications" (messages Modification)
    }
    Modification {
        1 start_stop_selector "startStopSelector" (message StopSelector)
        2 end_stop_selector "endStopSelector" (message StopSelector)
        3 propagated_modification_delay "propagatedModificationDelay" (int32)
        4 replacement_stops "replacementStops" (messages ReplacementStop)
        5 service_alert_id "serviceAlertId" (string)
        6 last_modified_time "lastModifiedTime" (long)
    }
    SelectedTrips { 1 trip_ids "tripIds" (strings) 2 shape_id "shapeId" (string) }
    StopSelector { 1 stop_sequence "stopSequence" (uint32) 2 stop_id "stopId" (string) }
    ReplacementStop { 1 travel_time_to_stop "travelTimeToStop" (int32) 2 stop_id "stopId" (string) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_survives_both_formats() {
        let feed = FeedMessage {
            header: Some(FeedHeader { timestamp: Some(1_790_000_000), incrementality: Some(0), ..Default::default() }),
            entity: vec![FeedEntity {
                id: Some("ET:TCAR:1".into()),
                trip_update: Some(TripUpdate {
                    delay: Some(-65),
                    stop_time_update: (0..40)
                        .map(|rank| StopTimeUpdate {
                            stop_sequence: Some(rank),
                            schedule_relationship: Some(stop_schedule::SKIPPED),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                }),
                ..Default::default()
            }],
        };

        assert_eq!(FeedMessage::decode(&feed.encoded()).unwrap(), feed);
        let state = serde_json::to_value(&feed).unwrap();
        assert_eq!(state["header"]["timestamp"], 1_790_000_000);
        assert_eq!(FeedMessage::from_json(&state), feed);

        let canonical: Value = serde_json::from_str(&canonical_json(&feed)).unwrap();
        assert_eq!(canonical["header"]["timestamp"], "1790000000");
        assert_eq!(canonical["header"]["incrementality"], "FULL_DATASET");
        assert_eq!(FeedMessage::from_json(&canonical), feed);
    }
}

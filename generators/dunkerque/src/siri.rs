//! The SIRI SOAP API of DKBus.

use std::time::Duration;

use gtfsrt_common::siri_soap::{self, Service};
use jiff::{Timestamp, fmt::temporal::Pieces, tz::Offset};
use serde::{Deserialize, Deserializer, de::Error};

pub const SERVICE: Service = Service {
    url: "https://ara-api.enroute.mobi/dkbus/siri",
    requestor_ref: "open-data",
    message_prefix: "BUS-TRACKER.FR::Message::",
    identified_requests: true,
    timeout: Duration::from_secs(10),
};

pub type JourneyFrame = siri_soap::JourneyFrame<VehicleJourney>;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct VehicleJourney {
    /// The GTFS trip headsign.
    #[serde(default)]
    pub destination_name: String,
    #[serde(default)]
    pub cancellation: bool,
    #[serde(default)]
    pub estimated_calls: EstimatedCalls,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct EstimatedCalls {
    #[serde(default)]
    pub estimated_call: Vec<EstimatedCall>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct EstimatedCall {
    /// The GTFS stop code.
    pub stop_point_ref: String,
    #[serde(default, deserialize_with = "optional_time")]
    pub aimed_arrival_time: Option<CallTime>,
    #[serde(default, deserialize_with = "optional_time")]
    pub expected_arrival_time: Option<CallTime>,
    #[serde(default, deserialize_with = "optional_time")]
    pub expected_departure_time: Option<CallTime>,
}

/// An instant that remembers the UTC offset it was written with.
#[derive(Clone, Copy)]
pub struct CallTime {
    pub timestamp: Timestamp,
    pub offset: Offset,
}

fn optional_time<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<CallTime>, D::Error> {
    let input = String::deserialize(deserializer)?;
    if input.is_empty() {
        return Ok(None);
    }

    let timestamp = input.parse().map_err(D::Error::custom)?;
    let offset = Pieces::parse(&input).map_err(D::Error::custom)?.to_numeric_offset().unwrap_or(Offset::UTC);
    Ok(Some(CallTime { timestamp, offset }))
}

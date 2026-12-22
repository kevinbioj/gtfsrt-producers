//! The SIRI SOAP API of Limoges Métropole.

use std::time::Duration;

use gtfsrt_common::siri_soap::{self, Service};
use jiff::Timestamp;
use serde::Deserialize;

pub const SERVICE: Service = Service {
    url: "https://api.okina.fr/gateway/nam/realtime/anshar/ws/services/?datasetId=CA_LIMOGES_METROPOLE",
    requestor_ref: "opendata",
    message_prefix: "",
    identified_requests: false,
    timeout: Duration::from_secs(10),
};

pub type JourneyFrame = siri_soap::JourneyFrame<VehicleJourney>;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct VehicleJourney {
    /// The GTFS route id, followed by `:LOC`.
    pub line_ref: String,
    /// `A` (outbound) or `R` (inbound).
    pub direction_name: Option<String>,
    pub framed_vehicle_journey_ref: FramedVehicleJourneyRef,
    pub vehicle_ref: Option<String>,
    #[serde(default)]
    pub estimated_calls: EstimatedCalls,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct FramedVehicleJourneyRef {
    /// The GTFS trip id.
    pub data_frame_ref: String,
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
    /// The GTFS stop id.
    pub stop_point_ref: String,
    pub order: u32,
    pub expected_arrival_time: Option<Timestamp>,
}

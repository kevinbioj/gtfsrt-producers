//! Client for the CTS SIRI Lite API.

use std::time::Duration;

use anyhow::{Context, Result};
use gtfsrt_common::http;
use jiff::Timestamp;
use reqwest::Client;
use serde::Deserialize;

const API_URL: &str = "https://api.cts-strasbourg.eu/v1/siri/2.0";
const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Siri {
    service_delivery: ServiceDelivery,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ServiceDelivery {
    estimated_timetable_delivery: Vec<EstimatedTimetableDelivery>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct EstimatedTimetableDelivery {
    estimated_journey_version_frame: Vec<JourneyFrame>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct JourneyFrame {
    pub recorded_at_time: Timestamp,
    pub estimated_vehicle_journey: Vec<VehicleJourney>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct VehicleJourney {
    pub framed_vehicle_journey_ref: FramedVehicleJourneyRef,
    pub estimated_calls: Vec<EstimatedCall>,
}

#[derive(Deserialize)]
pub struct FramedVehicleJourneyRef {
    /// The GTFS trip id.
    #[serde(rename = "DatedVehicleJourneySAERef")]
    pub dated_vehicle_journey_sae_ref: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct EstimatedCall {
    /// The GTFS stop id.
    pub stop_point_ref: String,
    pub expected_departure_time: Option<Timestamp>,
    pub expected_arrival_time: Option<Timestamp>,
}

pub async fn fetch_estimated_timetable(client: &Client, token: &str) -> Result<Vec<JourneyFrame>> {
    let url = format!("{API_URL}/estimated-timetable?GetStopIdInsteadOfStopCode=true");
    let response = http::send(client.get(url).basic_auth(token, Some("")), TIMEOUT).await?.bytes().await?;

    let siri: Siri = serde_json::from_slice(&response).context("Unexpected SIRI response")?;
    let delivery = siri.service_delivery.estimated_timetable_delivery.into_iter().next();
    Ok(delivery.context("The response holds no estimated timetable")?.estimated_journey_version_frame)
}

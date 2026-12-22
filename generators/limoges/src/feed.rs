//! Conversion of the SIRI journeys to trip updates.

use gtfsrt_common::{
    feed::Kind,
    gtfs_rt::{
        StopScheduleRelationship, StopTimeEvent, StopTimeUpdate, TripDescriptor, TripScheduleRelationship, TripUpdate,
        VehicleDescriptor,
    },
    live::LiveFeeds,
};

use crate::siri::{JourneyFrame, VehicleJourney};

/// Inserts or replaces the trip updates of the given frames; returns how many there were.
pub fn update(feeds: &LiveFeeds, frames: Vec<JourneyFrame>) -> usize {
    let mut trip_updates = feeds.entities(Kind::TripUpdates);
    let mut count = 0;
    for frame in frames {
        let recorded_at = frame.recorded_at_time.as_second();
        for journey in frame.estimated_vehicle_journey {
            let id = format!("ET:{}", journey.framed_vehicle_journey_ref.data_frame_ref);
            let Some(update) = trip_update(journey, recorded_at) else { continue };
            trip_updates.insert_trip_update(&id, &update);
            count += 1;
        }
    }
    count
}

/// Returns nothing when the journey has no estimated arrival.
fn trip_update(journey: VehicleJourney, recorded_at: i64) -> Option<TripUpdate> {
    let calls = journey.estimated_calls.estimated_call.into_iter();
    let stop_time_update: Vec<_> = calls
        .filter_map(|call| {
            // Only arrivals are provided: vehicles are deemed to leave at once
            let event = StopTimeEvent::at(call.expected_arrival_time?.as_second());
            Some(StopTimeUpdate {
                stop_sequence: Some(call.order),
                arrival: Some(event),
                departure: Some(event),
                stop_id: Some(call.stop_point_ref),
                schedule_relationship: Some(StopScheduleRelationship::Scheduled.into()),
                ..Default::default()
            })
        })
        .collect();
    if stop_time_update.is_empty() {
        return None;
    }

    Some(TripUpdate {
        trip: Some(TripDescriptor {
            trip_id: Some(journey.framed_vehicle_journey_ref.data_frame_ref),
            schedule_relationship: Some(TripScheduleRelationship::Scheduled.into()),
            route_id: Some(journey.line_ref.replacen(":LOC", "", 1)),
            direction_id: Some(if journey.direction_name.as_deref() == Some("A") { 0 } else { 1 }),
            ..Default::default()
        }),
        stop_time_update,
        vehicle: journey.vehicle_ref.filter(|id| !id.is_empty()).map(VehicleDescriptor::labelled),
        timestamp: Some(recorded_at as u64),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::siri_soap::testing::frames;
    use serde_json::{Value, json};

    use super::*;

    /// Entities published for a single journey, given the XML of its vehicle and calls.
    fn publish(journey: &str) -> Value {
        let feeds = LiveFeeds::default();
        let frames = frames(&format!(
            "<EstimatedJourneyVersionFrame>
                <RecordedAtTime>2026-12-21T23:00:00.546544588+01:00</RecordedAtTime>
                <EstimatedVehicleJourney>
                    <LineRef>Line:N1:LOC</LineRef>
                    <DirectionRef/>
                    <FramedVehicleJourneyRef><DataFrameRef>T</DataFrameRef></FramedVehicleJourneyRef>
                    <DirectionName>R</DirectionName>
                    {journey}
                </EstimatedVehicleJourney>
            </EstimatedJourneyVersionFrame>"
        ));
        let count = update(&feeds, frames);
        let entities = feeds.entities(Kind::TripUpdates).section().entities();
        assert_eq!(entities.len(), count);
        serde_json::to_value(entities).unwrap()
    }

    fn call(order: u32, arrival: &str) -> String {
        format!(
            "<EstimatedCall><StopPointRef>S{order}</StopPointRef><Order>{order}</Order>{arrival}<Extensions/>\
            </EstimatedCall>"
        )
    }

    #[test]
    fn converts_journeys() {
        let calls = [call(1, "<ExpectedArrivalTime>2026-12-21T23:01:00+01:00</ExpectedArrivalTime>"), call(2, "")];
        let journey = format!("<VehicleRef>633</VehicleRef><EstimatedCalls>{}</EstimatedCalls>", calls.concat());
        assert_eq!(
            publish(&journey),
            json!([{
                "id": "ET:T",
                "tripUpdate": {
                    "trip": {
                        "tripId": "T",
                        "scheduleRelationship": "SCHEDULED",
                        "routeId": "Line:N1",
                        "directionId": 1,
                    },
                    "stopTimeUpdate": [{
                        "stopSequence": 1,
                        "arrival": { "time": "1797890460" },
                        "departure": { "time": "1797890460" },
                        "stopId": "S1",
                        "scheduleRelationship": "SCHEDULED",
                    }],
                    "vehicle": { "id": "633", "label": "633" },
                    "timestamp": "1797890400",
                },
            }])
        );
    }

    #[test]
    fn ignores_journeys_without_arrivals() {
        for journey in ["", "<EstimatedCalls/>", &format!("<EstimatedCalls>{}</EstimatedCalls>", call(1, ""))] {
            assert_eq!(publish(journey), json!([]));
        }
    }
}

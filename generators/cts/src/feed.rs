//! Conversion of the SIRI journeys to trip updates.

use gtfsrt_common::{
    feed::Kind,
    gtfs_rt::{
        StopScheduleRelationship, StopTimeEvent, StopTimeUpdate, TripDescriptor, TripScheduleRelationship, TripUpdate,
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
            let id = format!("ET:{}", journey.framed_vehicle_journey_ref.dated_vehicle_journey_sae_ref);
            let update = trip_update(journey, recorded_at);
            trip_updates.insert_trip_update(&id, &update);
            count += 1;
        }
    }
    count
}

fn trip_update(journey: VehicleJourney, recorded_at: i64) -> TripUpdate {
    let calls = journey.estimated_calls.into_iter();
    TripUpdate {
        trip: Some(TripDescriptor {
            trip_id: Some(journey.framed_vehicle_journey_ref.dated_vehicle_journey_sae_ref),
            schedule_relationship: Some(TripScheduleRelationship::Scheduled.into()),
            ..Default::default()
        }),
        stop_time_update: calls
            .map(|call| StopTimeUpdate {
                arrival: call.expected_arrival_time.map(|time| StopTimeEvent::at(time.as_second())),
                departure: call.expected_departure_time.map(|time| StopTimeEvent::at(time.as_second())),
                stop_id: Some(call.stop_point_ref),
                schedule_relationship: Some(StopScheduleRelationship::Scheduled.into()),
                ..Default::default()
            })
            .collect(),
        timestamp: Some(recorded_at as u64),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::live::MAX_AGE;
    use serde_json::{Value, json};

    use super::*;

    const RECORDED_AT: i64 = 1_797_890_400; // 2026-12-21T23:00:00+01:00

    fn load(feeds: &LiveFeeds, calls: Value) {
        let frames = serde_json::from_value(json!([{
            "RecordedAtTime": "2026-12-21T23:00:00+01:00",
            "EstimatedVehicleJourney": [{
                "FramedVehicleJourneyRef": { "DatedVehicleJourneySAERef": "T" },
                "EstimatedCalls": calls,
            }],
        }]))
        .unwrap();
        assert_eq!(update(feeds, frames), 1);
    }

    fn entities(feeds: &LiveFeeds) -> Value {
        serde_json::to_value(feeds.entities(Kind::TripUpdates).section().entities()).unwrap()
    }

    #[test]
    fn converts_journeys() {
        let feeds = LiveFeeds::default();
        let call = json!({ "StopPointRef": "A", "ExpectedArrivalTime": null, "ExpectedDepartureTime": "2026-12-21T23:01:00+01:00" });
        load(&feeds, json!([call]));
        assert_eq!(
            entities(&feeds),
            json!([{
                "id": "ET:T",
                "tripUpdate": {
                    "trip": { "tripId": "T", "scheduleRelationship": "SCHEDULED" },
                    "stopTimeUpdate": [
                        { "departure": { "time": "1797890460" }, "stopId": "A", "scheduleRelationship": "SCHEDULED" },
                    ],
                    "timestamp": "1797890400",
                },
            }])
        );

        // Trip updates without stops are hidden
        load(&feeds, json!([]));
        assert_eq!(entities(&feeds), json!([]));
    }

    #[test]
    fn running_trips_outlive_the_maximum_age() {
        let feeds = LiveFeeds::default();
        let call = json!({ "StopPointRef": "A", "ExpectedArrivalTime": "2026-12-22T00:00:00+01:00", "ExpectedDepartureTime": null });
        load(&feeds, json!([call]));
        feeds.sweep(RECORDED_AT + MAX_AGE);
        assert_eq!(entities(&feeds).as_array().unwrap().len(), 1);
        feeds.sweep(RECORDED_AT + 3600 + 121);
        assert_eq!(entities(&feeds), json!([]));
    }
}

//! Matches the SIRI journeys with the GTFS trips.

use gtfsrt_common::{
    feed::Kind,
    gtfs_rt::{
        StopScheduleRelationship, StopTimeEvent, StopTimeUpdate, TripDescriptor, TripScheduleRelationship, TripUpdate,
    },
    live::LiveFeeds,
};
use jiff::{SignedDuration, civil::Date, tz::TimeZone};

use crate::{
    gtfs::{Gtfs, Trip},
    siri::{CallTime, EstimatedCall, JourneyFrame, VehicleJourney},
};

/// Publishes the journeys that match a trip operating on the given date; returns how many there were.
pub fn update(feeds: &LiveFeeds, frames: &[JourneyFrame], gtfs: &Gtfs, date: Date, timezone: &TimeZone) -> usize {
    let mut entities = feeds.entities(Kind::TripUpdates);
    let mut count = 0;
    for update in trip_updates(frames, gtfs, date, timezone) {
        let trip_id = update.trip.as_ref().and_then(|trip| trip.trip_id.as_deref()).unwrap_or_default();
        entities.insert_trip_update(&format!("ET:{trip_id}"), &update);
        count += 1;
    }
    count
}

fn trip_updates(
    frames: &[JourneyFrame],
    gtfs: &Gtfs,
    date: Date,
    timezone: &TimeZone,
) -> impl Iterator<Item = TripUpdate> {
    let shift = expected_times_shift(frames);
    let journeys = frames.iter().flat_map(|frame| frame.estimated_vehicle_journey.iter().map(move |it| (frame, it)));
    journeys.filter_map(move |(frame, journey)| {
        let trip = find_trip(journey, gtfs, date, timezone)?;
        let relationship = match journey.cancellation {
            true => TripScheduleRelationship::Canceled,
            false => TripScheduleRelationship::Scheduled,
        };
        let calls = journey.estimated_calls.estimated_call.iter();
        Some(TripUpdate {
            trip: Some(TripDescriptor {
                trip_id: Some(trip.id.to_string()),
                schedule_relationship: Some(relationship.into()),
                route_id: Some(trip.route_id.to_string()),
                direction_id: Some(trip.direction_id),
                ..Default::default()
            }),
            stop_time_update: calls.filter_map(|call| stop_time_update(call, trip, shift)).collect(),
            timestamp: Some(frame.recorded_at_time.as_second() as u64),
            ..Default::default()
        })
    })
}

/// Finds the trip with the same headsign that serves the next stop at its aimed time.
fn find_trip<'a>(journey: &VehicleJourney, gtfs: &'a Gtfs, date: Date, timezone: &TimeZone) -> Option<&'a Trip> {
    let next_call = journey.estimated_calls.estimated_call.first()?;
    let aimed_time = timezone.to_datetime(next_call.aimed_arrival_time?.timestamp).time();
    gtfs.trips_to(&journey.destination_name, date)
        .find(|trip| trip.stop_time_at(&next_call.stop_point_ref).is_some_and(|stop_time| stop_time.time == aimed_time))
}

/// The API may write expected times with a wrong UTC offset, shifting them from the actual instants: the offset of aimed
/// times is the right one. Returns the duration to subtract from expected times.
fn expected_times_shift(frames: &[JourneyFrame]) -> SignedDuration {
    frames
        .iter()
        .flat_map(|frame| &frame.estimated_vehicle_journey)
        .flat_map(|journey| &journey.estimated_calls.estimated_call)
        .find_map(|call| {
            let expected = call.expected_arrival_time.or(call.expected_departure_time)?;
            let shift = call.aimed_arrival_time?.offset.seconds() - expected.offset.seconds();
            Some(SignedDuration::from_secs(shift.into()))
        })
        .unwrap_or_default()
}

/// Returns nothing when the trip does not serve the stop.
fn stop_time_update(call: &EstimatedCall, trip: &Trip, shift: SignedDuration) -> Option<StopTimeUpdate> {
    let stop_time = trip.stop_time_at(&call.stop_point_ref)?;
    let event = |time: Option<CallTime>| Some(StopTimeEvent::at(time?.timestamp.as_second() - shift.as_secs()));
    let (arrival, departure) = (event(call.expected_arrival_time), event(call.expected_departure_time));
    let relationship = match arrival.or(departure) {
        Some(_) => StopScheduleRelationship::Scheduled,
        None => StopScheduleRelationship::Skipped,
    };
    Some(StopTimeUpdate {
        stop_sequence: Some(stop_time.sequence),
        arrival,
        departure,
        stop_id: Some(stop_time.stop.id.to_string()),
        schedule_relationship: Some(relationship.into()),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::siri_soap::testing::frames;
    use jiff::civil::date;
    use serde_json::{Value, json};

    use super::*;
    use crate::gtfs;

    /// Converts a journey heading to `H`, given its XML content, to JSON.
    fn convert(content: &str) -> Vec<Value> {
        let frames = frames(&format!(
            "<siri:EstimatedJourneyVersionFrame>
                <siri:RecordedAtTime>2026-12-21T08:00:00.5+01:00</siri:RecordedAtTime>
                <siri:EstimatedVehicleJourney>
                    <siri:LineRef>C1</siri:LineRef><siri:DestinationName>H</siri:DestinationName>{content}
                </siri:EstimatedVehicleJourney>
            </siri:EstimatedJourneyVersionFrame>"
        ));
        let gtfs = gtfs::tests::import(&gtfs::tests::base()).unwrap();
        let timezone = TimeZone::get("Europe/Paris").unwrap();
        trip_updates(&frames, &gtfs, date(2026, 12, 21), &timezone)
            .map(|update| serde_json::to_value(update).unwrap())
            .collect()
    }

    fn calls(calls: &[(&str, &str, &str, &str)]) -> String {
        let calls: String = calls
            .iter()
            .map(|(stop, aimed, arrival, departure)| {
                format!(
                    "<siri:EstimatedCall><siri:StopPointRef>{stop}</siri:StopPointRef>\
                    <siri:AimedArrivalTime>{aimed}</siri:AimedArrivalTime>\
                    <siri:ExpectedArrivalTime>{arrival}</siri:ExpectedArrivalTime>\
                    <siri:ExpectedDepartureTime>{departure}</siri:ExpectedDepartureTime></siri:EstimatedCall>"
                )
            })
            .collect();
        format!("<siri:EstimatedCalls>{calls}</siri:EstimatedCalls>")
    }

    #[test]
    fn converts_journeys() {
        let calls = calls(&[
            ("CA", "2026-12-21T08:05:30+01:00", "", "2026-12-21T08:06:00+01:00"),
            ("unknown", "2026-12-21T08:07:00+01:00", "2026-12-21T08:07:00+01:00", ""),
            ("CB", "2026-12-21T08:10:00+01:00", "", ""),
        ]);
        assert_eq!(
            convert(&calls),
            [json!({
                "trip": { "tripId": "T1", "scheduleRelationship": "SCHEDULED", "routeId": "R", "directionId": 1 },
                "stopTimeUpdate": [
                    {
                        "stopSequence": 1,
                        "departure": { "time": "1797836760" },
                        "stopId": "A",
                        "scheduleRelationship": "SCHEDULED",
                    },
                    { "stopSequence": 2, "stopId": "B", "scheduleRelationship": "SKIPPED" },
                ],
                "timestamp": "1797836400",
            })]
        );
    }

    #[test]
    fn matches_trips_past_midnight() {
        let calls = calls(&[("CB", "2026-12-22T00:10:00+01:00", "2026-12-22T00:10:00+01:00", "")]);
        assert_eq!(convert(&calls)[0]["trip"]["tripId"], "T2");
    }

    #[test]
    fn ignores_unmatched_journeys() {
        assert!(convert("").is_empty());
        assert!(convert(&calls(&[("CA", "2026-12-21T08:05:00+01:00", "", "")])).is_empty());
        assert!(convert(&calls(&[("CA", "", "2026-12-21T08:05:30+01:00", "")])).is_empty());
    }

    #[test]
    fn flags_cancelled_journeys() {
        let calls = calls(&[("CA", "2026-12-21T08:05:30+01:00", "", "")]);
        let updates = convert(&format!("<siri:Cancellation>true</siri:Cancellation>{calls}"));
        assert_eq!(updates[0]["trip"]["scheduleRelationship"], "CANCELED");
    }

    #[test]
    fn fixes_the_offset_of_expected_times() {
        let calls = calls(&[("CA", "2026-12-21T08:05:30+01:00", "2026-12-21T08:06:00Z", "")]);
        assert_eq!(convert(&calls)[0]["stopTimeUpdate"][0]["arrival"]["time"], "1797836760");
    }
}

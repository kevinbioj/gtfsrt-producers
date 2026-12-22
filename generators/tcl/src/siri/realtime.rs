//! Trip updates and vehicle positions from the Estimated Timetable and the Vehicle Monitoring.

use anyhow::Result;
use gtfsrt_common::gtfs_rt::{
    OccupancyStatus, Position, StopScheduleRelationship, StopTimeEvent, StopTimeUpdate, TripDescriptor,
    TripScheduleRelationship, TripUpdate, VehicleDescriptor, VehiclePosition, VehicleStopStatus,
};
use indexmap::IndexMap;
use jiff::{SpanRelativeTo, SpanRound, Timestamp, Unit};
use serde::{Deserialize, Deserializer};

use super::{
    EstimatedCall, EstimatedVehicleJourney, MonitoredCall, SiriClient, VehicleActivity, operators::operator_of,
    parse_ref, parse_trip_ref,
};
use crate::realtime::{Entry, RETENTION, Realtime, trip_entity_id, vehicle_entity_id, vehicle_id};

/// Seconds a trip is still published after its scheduled arrival at the terminus.
const TERMINUS_GRACE: i64 = 2 * 60;
/// Minimum seconds during which what the source has just listed is published: the Estimated Timetable holds trips whose
/// timestamp sometimes is 45 minutes old. Enough to last until the next refresh.
const LISTED_GRACE: i64 = 60;

/// What the source currently tells.
pub struct Batch {
    /// By trip id. A trip without any realtime schedule has no update.
    trips: IndexMap<String, Option<Update>>,
    /// By vehicle id.
    vehicles: Vec<(String, Entry)>,
    has_vehicles: bool,
}

/// Trip update of a trip, along with its next stop.
struct Update {
    entry: Entry,
    next_stop: NextStop,
}

struct NextStop {
    sequence: Option<u32>,
    stop_id: Option<String>,
}

/// A journey of the Estimated Timetable, translated as soon as it is read.
struct Journey {
    trip_id: Option<String>,
    update: Option<Update>,
}

pub async fn fetch_batch(client: &SiriClient) -> Result<Batch> {
    let journeys = client.fetch_estimated_journeys().await?;
    let activities = match client.fetch_vehicle_activities().await {
        Ok(activities) => Some(activities),
        Err(error) => {
            eprintln!("✘ Unable to update SIRI Lite vehicles, keeping the previous ones: {error:#}");
            None
        }
    };
    let batch = translate(journeys, activities.as_deref());
    println!("✓ SIRI Lite: {} trips and {} vehicles received.", batch.trips.len(), batch.vehicles.len());
    Ok(batch)
}

impl Batch {
    pub fn apply(self, realtime: &mut Realtime, now: i64) {
        let listed = |mut entry: Entry| {
            entry.expires_at = entry.expires_at.max(now + LISTED_GRACE);
            entry
        };
        for (trip_id, update) in self.trips {
            let id = trip_entity_id(&trip_id, None);
            if let Some(update) = update {
                realtime.trip_updates.insert(id, listed(update.entry));
            } else if self.has_vehicles {
                // Without the Vehicle Monitoring, nothing tells that a late trip has no schedule anymore
                realtime.trip_updates.swap_remove(&id);
            }
        }
        for (id, entry) in self.vehicles {
            realtime.vehicle_positions.insert(vehicle_entity_id(&id), listed(entry));
        }
        realtime.drop_expired(now);
    }
}

fn translate(journeys: Vec<Journey>, activities: Option<&[VehicleActivity]>) -> Batch {
    let journeys = journeys.into_iter();
    let mut trips: IndexMap<_, _> = journeys.filter_map(|journey| Some((journey.trip_id?, journey.update))).collect();

    let mut monitored_updates = Vec::new();
    let mut vehicles = Vec::new();
    for activity in activities.unwrap_or_default() {
        let Some(vehicle_number) = parse_ref(&activity.vehicle_monitoring_ref.value) else {
            continue;
        };

        let journey = &activity.monitored_vehicle_journey;
        let trip_id = parse_trip_ref(&journey.framed_vehicle_journey_ref.dated_vehicle_journey_ref);
        let estimated = trip_id.as_ref().and_then(|trip_id| trips.get(trip_id)?.as_ref());
        let next_stop = estimated.map(|update| &update.next_stop);
        if let (Some(trip_id), None) = (&trip_id, next_stop)
            && let Some(update) = monitored_trip_update(activity, trip_id)
        {
            monitored_updates.push((trip_id.clone(), Update::of(update)));
        }
        vehicles.push(vehicle_position(activity, vehicle_number, trip_id, next_stop));
    }
    trips.extend(monitored_updates);

    Batch { trips, vehicles, has_vehicles: activities.is_some() }
}

impl Update {
    /// `None` if the update tells no stop.
    fn of(update: TripUpdate) -> Option<Self> {
        let next_stop = update.stop_time_update.first()?;
        let next_stop = NextStop { sequence: next_stop.stop_sequence, stop_id: next_stop.stop_id.clone() };

        let retained_until = update.timestamp.unwrap_or(0) as i64 + RETENTION;
        let expires_at = retained_until.max(scheduled_end(&update).unwrap_or(0) + TERMINUS_GRACE);
        let id = trip_entity_id(update.trip.as_ref()?.trip_id.as_deref()?, None);
        Some(Self { entry: Entry::trip_update(&id, &update, expires_at), next_stop })
    }
}

fn scheduled_end(update: &TripUpdate) -> Option<i64> {
    let terminus = update.stop_time_update.last()?.arrival?;
    Some(terminus.time? - i64::from(terminus.delay.unwrap_or(0)))
}

impl<'de> Deserialize<'de> for Journey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let journey = EstimatedVehicleJourney::deserialize(deserializer)?;
        let trip_id = parse_trip_ref(&journey.framed_vehicle_journey_ref.dated_vehicle_journey_ref);
        let update = trip_id.as_deref().and_then(|trip_id| Update::of(estimated_trip_update(&journey, trip_id)));
        Ok(Self { trip_id, update })
    }
}

fn estimated_trip_update(journey: &EstimatedVehicleJourney, trip_id: &str) -> TripUpdate {
    let mut calls: Vec<_> = journey.estimated_calls.estimated_call.iter().collect();
    calls.sort_by_key(|call| call.order);
    TripUpdate {
        trip: Some(trip_descriptor(&journey.line_ref.value, &journey.direction_ref.value, Some(trip_id.to_owned()))),
        stop_time_update: calls.into_iter().filter_map(estimated_stop_time_update).collect(),
        timestamp: Some(journey.recorded_at_time.as_second() as u64),
        ..Default::default()
    }
}

fn estimated_stop_time_update(call: &EstimatedCall) -> Option<StopTimeUpdate> {
    let arrival = stop_time_event(call.expected_arrival_time, call.aimed_arrival_time);
    let departure = stop_time_event(call.expected_departure_time, call.aimed_departure_time);
    if arrival.is_none() && departure.is_none() {
        return None;
    }
    Some(StopTimeUpdate {
        stop_sequence: Some(call.order),
        arrival,
        departure,
        stop_id: call.stop_point_ref.as_ref().and_then(|stop| parse_ref(&stop.value)).map(ToOwned::to_owned),
        schedule_relationship: Some(StopScheduleRelationship::Scheduled.into()),
        ..Default::default()
    })
}

fn stop_time_event(expected: Option<Timestamp>, aimed: Option<Timestamp>) -> Option<StopTimeEvent> {
    let expected = expected?;
    let delay = aimed.map(|aimed| expected.duration_since(aimed).as_secs() as i32);
    Some(StopTimeEvent { delay, ..StopTimeEvent::at(expected.as_second()) })
}

/// Trip update of a trip that the Vehicle Monitoring tracks but whose schedule the Estimated Timetable does not tell: its
/// last reached stop (`MonitoredCall`), shifted by the delay of the vehicle.
///
/// The Estimated Timetable stops telling the stops whose scheduled time is past, then removes the whole trip past its
/// scheduled arrival at the terminus, whether it arrived or not: a late vehicle ends its trip without any upcoming stop.
/// The Vehicle Monitoring tracks it until the end, with a delay that agrees to the minute with the one of the Estimated
/// Timetable as long as the latter tells it. A single stop is enough: the delay propagates to the next ones, as GTFS-RT
/// specifies.
///
/// A vehicle `AT_ORIGIN` has not started its trip, and its delay tells nothing: it is left out.
fn monitored_trip_update(activity: &VehicleActivity, trip_id: &str) -> Option<TripUpdate> {
    let journey = &activity.monitored_vehicle_journey;
    if journey.vehicle_status.as_deref() == Some("AT_ORIGIN") {
        return None;
    }
    let delay = parse_delay(journey.delay.as_deref()?)?;
    let call = journey.monitored_call.as_ref()?;

    // The departure time only, for the arrival too: it is the one of the GTFS, whereas the scheduled arrival of the
    // `MonitoredCall` often is a few seconds AFTER the departure, which makes for an inconsistent stop
    let time = call.aimed_departure_time?.as_second() + i64::from(delay);
    let event = StopTimeEvent { delay: Some(delay), ..StopTimeEvent::at(time) };

    Some(TripUpdate {
        trip: Some(trip_descriptor(&journey.line_ref.value, &journey.direction_ref.value, Some(trip_id.to_owned()))),
        stop_time_update: vec![StopTimeUpdate {
            stop_sequence: Some(call.order),
            arrival: Some(event),
            departure: Some(event),
            stop_id: parse_ref(&call.stop_point_ref.value).map(ToOwned::to_owned),
            schedule_relationship: Some(StopScheduleRelationship::Scheduled.into()),
            ..Default::default()
        }],
        timestamp: Some(activity.recorded_at_time.as_second() as u64),
        ..Default::default()
    })
}

/// Parses an ISO 8601 duration to seconds.
fn parse_delay(input: &str) -> Option<i32> {
    let span: jiff::Span = input.parse().ok()?;
    let round = SpanRound::new().largest(Unit::Second).smallest(Unit::Second);
    let seconds = span.round(round.relative(SpanRelativeTo::days_are_24_hours())).ok()?.get_seconds();
    i32::try_from(seconds).ok()
}

fn vehicle_position(
    activity: &VehicleActivity,
    vehicle_number: &str,
    trip_id: Option<String>,
    next_stop: Option<&NextStop>,
) -> (String, Entry) {
    let journey = &activity.monitored_vehicle_journey;
    let id = vehicle_id(operator_of(parse_ref(&journey.line_ref.value), vehicle_number), vehicle_number);
    let position = VehiclePosition {
        trip: Some(trip_descriptor(&journey.line_ref.value, &journey.direction_ref.value, trip_id)),
        position: Some(Position {
            latitude: Some(journey.vehicle_location.latitude),
            longitude: Some(journey.vehicle_location.longitude),
            bearing: journey.bearing,
            ..Default::default()
        }),
        timestamp: Some(activity.recorded_at_time.as_second() as u64),
        vehicle: Some(VehicleDescriptor::labelled(id.clone())),
        occupancy_status: journey.occupancy.as_deref().and_then(occupancy_status).map(Into::into),
        ..stop_status(journey.monitored_call.as_ref(), next_stop)
    };
    let expires_at = activity.recorded_at_time.as_second() + RETENTION;
    let entry = Entry::vehicle(&vehicle_entity_id(&id), &position, expires_at);
    (id, entry)
}

fn stop_status(monitored_call: Option<&MonitoredCall>, next_stop: Option<&NextStop>) -> VehiclePosition {
    let Some(next_stop) = next_stop else {
        return VehiclePosition::default();
    };
    let (status, stop_id) = match monitored_call.filter(|call| Some(call.order) == next_stop.sequence) {
        Some(call) => (VehicleStopStatus::StoppedAt, parse_ref(&call.stop_point_ref.value).map(ToOwned::to_owned)),
        None => (VehicleStopStatus::IncomingAt, next_stop.stop_id.clone()),
    };
    VehiclePosition {
        current_status: Some(status.into()),
        current_stop_sequence: next_stop.sequence,
        stop_id,
        ..Default::default()
    }
}

fn occupancy_status(occupancy: &str) -> Option<OccupancyStatus> {
    Some(match occupancy {
        "EMPTY" => OccupancyStatus::Empty,
        "MANY_SEATS_AVAILABLE" | "SEATS_AVAILABLE" => OccupancyStatus::ManySeatsAvailable,
        "FEW_SEATS_AVAILABLE" | "STANDING_AVAILABLE" => OccupancyStatus::FewSeatsAvailable,
        "STANDING_ROOM_ONLY" => OccupancyStatus::StandingRoomOnly,
        "CRUSH_STANDING_ROOM_ONLY" => OccupancyStatus::CrushedStandingRoomOnly,
        "FULL" => OccupancyStatus::Full,
        "NOT_ACCEPTING_PASSENGERS" => OccupancyStatus::NotAcceptingPassengers,
        _ => return None,
    })
}

fn trip_descriptor(line_ref: &str, direction_ref: &str, trip_id: Option<String>) -> TripDescriptor {
    TripDescriptor {
        trip_id,
        schedule_relationship: Some(TripScheduleRelationship::Scheduled.into()),
        route_id: parse_ref(line_ref).map(ToOwned::to_owned),
        direction_id: Some(if direction_ref == "outbound" { 0 } else { 1 }),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::gtfs_rt::FeedEntity;
    use serde_json::json;

    use super::*;

    const NOW: i64 = 1_798_000_000;

    fn journey(calls: serde_json::Value) -> Journey {
        serde_json::from_value(json!({
            "RecordedAtTime": "2026-12-21T22:17:35.086197507Z",
            "LineRef": { "value": "ActIV:Line::107:SYTRAL" },
            "DirectionRef": { "value": "inbound" },
            "FramedVehicleJourneyRef": { "DatedVehicleJourneyRef": "ActIV:VehicleJourney::T:LOC" },
            "EstimatedCalls": { "EstimatedCall": calls },
        }))
        .unwrap()
    }

    fn activity(status: &str) -> VehicleActivity {
        serde_json::from_value(json!({
            "RecordedAtTime": "2026-12-21T22:17:30.4861936Z",
            "VehicleMonitoringRef": { "value": "ActIV:Vehicle:Bus:2703:LOC" },
            "MonitoredVehicleJourney": {
                "LineRef": { "value": "ActIV:Line::107:SYTRAL" },
                "DirectionRef": { "value": "inbound" },
                "FramedVehicleJourneyRef": { "DatedVehicleJourneyRef": "ActIV:VehicleJourney::T:LOC" },
                "VehicleLocation": { "Longitude": 4.8, "Latitude": 45.6 },
                "Delay": "PT1M30S",
                "VehicleStatus": status,
                "MonitoredCall": {
                    "AimedDepartureTime": "2026-12-21T22:20:00Z",
                    "StopPointRef": { "value": "ActIV:StopArea:SP:1:SYTRAL" },
                    "Order": 1,
                },
            },
        }))
        .unwrap()
    }

    fn calls() -> serde_json::Value {
        json!([
            {
                "StopPointRef": { "value": "ActIV:StopArea:SP:2:SYTRAL" },
                "Order": 2,
                "AimedArrivalTime": "2026-12-21T22:25:25Z",
                "ExpectedArrivalTime": "2026-12-21T22:24:25Z",
                "AimedDepartureTime": "2026-12-21T22:25:00Z",
            },
            { "Order": 1, "AimedArrivalTime": "2026-12-21T22:17:00Z", "AimedDepartureTime": "2026-12-21T22:17:00Z" },
        ])
    }

    fn stops_of(batch: &Batch) -> Option<Vec<StopTimeUpdate>> {
        let entity: FeedEntity = batch.trips["T"].as_ref()?.entry.decode();
        Some(entity.trip_update.unwrap().stop_time_update)
    }

    #[test]
    fn estimated_calls_prevail_over_the_monitored_one() {
        let batch = translate(vec![journey(calls())], Some(&[activity("IN_PROGRESS")]));
        let stops = stops_of(&batch).unwrap();
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].stop_id.as_deref(), Some("2"));
        assert_eq!(stops[0].arrival.unwrap().delay, Some(-60));

        let (id, vehicle) = &batch.vehicles[0];
        assert_eq!(id, "KEOLIS_LYON:2703");
        let vehicle = vehicle.decode().vehicle.unwrap();
        assert_eq!(vehicle.current_status, Some(VehicleStopStatus::IncomingAt.into()));
        assert_eq!(vehicle.stop_id.as_deref(), Some("2"));
    }

    #[test]
    fn late_trips_fall_back_to_the_monitored_call() {
        let batch = translate(vec![journey(json!([]))], Some(&[activity("IN_PROGRESS")]));
        let stop = &stops_of(&batch).unwrap()[0];
        assert_eq!(stop.arrival.unwrap().delay, Some(90));
        assert_eq!(stop.arrival, stop.departure);

        let batch = translate(vec![journey(json!([]))], Some(&[activity("AT_ORIGIN")]));
        assert!(stops_of(&batch).is_none());
    }

    #[test]
    fn trips_without_schedule_are_removed_only_when_vehicles_are_known() {
        let mut realtime = Realtime::default();
        translate(vec![journey(calls())], None).apply(&mut realtime, NOW);
        assert_eq!(realtime.trip_updates.len(), 1);
        translate(vec![journey(json!([]))], None).apply(&mut realtime, NOW);
        assert_eq!(realtime.trip_updates.len(), 1);
        translate(vec![journey(json!([]))], Some(&[])).apply(&mut realtime, NOW);
        assert!(realtime.trip_updates.is_empty());
    }

    #[test]
    fn parses_delays() {
        assert_eq!(parse_delay("PT1M59S"), Some(119));
        assert_eq!(parse_delay("-PT2M26S"), Some(-146));
        assert_eq!(parse_delay("PT1H0.6S"), Some(3601));
        assert_eq!(parse_delay("P1DT1S"), Some(86_401));
        assert_eq!(parse_delay("soon"), None);
    }
}

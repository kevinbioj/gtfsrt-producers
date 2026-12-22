//! Matches Hawk vehicles with GTFS trips and publishes them.

use anyhow::{Context, Result};
use gtfsrt_common::{
    feed::Kind,
    gtfs::{Resource, service_day},
    gtfs_rt::{
        Position, StopScheduleRelationship, StopTimeEvent, StopTimeUpdate, TripDescriptor, TripScheduleRelationship,
        TripUpdate, VehicleDescriptor, VehiclePosition, VehicleStopStatus,
    },
    live::{LiveFeeds, MAX_AGE},
    runtime,
};
use jiff::{Timestamp, ZonedDateTime, civil::Time, tz::TimeZone};
use reqwest::Client;

use crate::{
    config::Config,
    gtfs::{Gtfs, Trip},
    hawk::{self, ScheduledStop, Vehicle},
};

const TIMEZONE: &str = "Europe/Paris";

pub async fn process_batch(client: &Client, config: &Config, gtfs: &Resource<Gtfs>, feeds: &LiveFeeds) -> Result<()> {
    let started_at = runtime::now();
    let timezone = TimeZone::get(TIMEZONE)?;

    println!("➔ Fetching vehicles from Hawk public map.");
    for vehicle in hawk::download_vehicles(client, &config.hawk_id).await? {
        let schedule = hawk::download_schedule(client, &config.hawk_id, &vehicle.parc_number).await?;
        let now = Timestamp::now().to_zoned_datetime(timezone.clone());
        process_vehicle(config, feeds, &gtfs.current(), &vehicle, schedule, started_at, &now)
            .with_context(|| format!("Vehicle {}", vehicle.parc_number))?;
    }
    Ok(())
}

fn process_vehicle(
    config: &Config,
    feeds: &LiveFeeds,
    gtfs: &Gtfs,
    vehicle: &Vehicle,
    schedule: Option<Vec<ScheduledStop>>,
    timestamp: i64,
    now: &ZonedDateTime,
) -> Result<()> {
    let id = &vehicle.parc_number;

    let Some(schedule) = schedule else {
        eprintln!("    {id}\tNo schedule information for vehicle.");
        return Ok(());
    };
    // Once every stop has been served, the last one remains the reference
    let estimated_stop = schedule.iter().find(|stop| stop.is_estimated());
    let Some(reference_stop) = estimated_stop.or(schedule.last()) else {
        eprintln!("    {id}\tFailed to compute reference time.");
        return Ok(());
    };
    let (Ok(latitude), Ok(longitude)) = (vehicle.latitude.trim().parse(), vehicle.longitude.trim().parse()) else {
        eprintln!("    {id}\tInvalid position '{}, {}'.", vehicle.latitude, vehicle.longitude);
        return Ok(());
    };

    let trip = find_trip(config, gtfs.operating_trips(service_day(now)), vehicle, &schedule, reference_stop)?;

    let trip_descriptor = trip.map(|trip| TripDescriptor {
        trip_id: Some(trip.id.to_string()),
        schedule_relationship: Some(TripScheduleRelationship::Scheduled.into()),
        route_id: Some(trip.route.id.to_string()),
        direction_id: Some(trip.direction_id),
        ..Default::default()
    });
    let vehicle_descriptor =
        VehicleDescriptor { id: Some(id.clone()), label: vehicle.destination_name.clone(), ..Default::default() };

    if let (Some(trip), Some(descriptor)) = (trip, &trip_descriptor) {
        let update = TripUpdate {
            trip: Some(descriptor.clone()),
            vehicle: Some(vehicle_descriptor.clone()),
            stop_time_update: stop_time_updates(config, trip, &schedule, now)?,
            timestamp: Some(timestamp as u64),
            ..Default::default()
        };
        feeds.entities(Kind::TripUpdates).insert_trip_update(&trip.id, &update);
    }

    let current_stop = trip
        .zip(estimated_stop)
        .and_then(|(trip, stop)| trip.stop_times.iter().find(|stop_time| config.match_stop_time(stop_time, stop)));

    let position = VehiclePosition {
        trip: trip_descriptor,
        position: Some(Position {
            latitude: Some(latitude),
            longitude: Some(longitude),
            bearing: Some(((270.0 + vehicle.angle) % 360.0) as f32),
            ..Default::default()
        }),
        current_stop_sequence: current_stop.map(|stop_time| stop_time.sequence),
        current_status: current_stop.map(|_| VehicleStopStatus::InTransitTo.into()),
        stop_id: current_stop.map(|stop_time| stop_time.stop.id.to_string()),
        timestamp: Some(timestamp as u64),
        vehicle: Some(vehicle_descriptor),
        ..Default::default()
    };
    feeds.entities(Kind::VehiclePositions).insert(id, &position, timestamp + MAX_AGE);

    match trip {
        Some(trip) => println!(
            "    {id}\t{} {} > {} ({})",
            trip.route.name,
            trip.direction_id,
            vehicle.destination_name.as_deref().unwrap_or("?"),
            trip.id
        ),
        None => eprintln!("    {id}\tFailed to find trip, publishing as non-commercial."),
    }
    Ok(())
}

/// Finds the trip with the same route, first and last stops, whose time at the reference stop is the closest.
fn find_trip<'a>(
    config: &Config,
    trips: impl Iterator<Item = &'a Trip>,
    vehicle: &Vehicle,
    schedule: &[ScheduledStop],
    reference_stop: &ScheduledStop,
) -> Result<Option<&'a Trip>> {
    let (Some(first_stop), Some(last_stop)) = (schedule.first(), schedule.last()) else {
        return Ok(None);
    };
    let reference_time = seconds_since_midnight(parse_schedule(&reference_stop.schedule)?);

    Ok(trips
        .filter(|trip| config.match_route(&trip.route, vehicle))
        .filter(|trip| {
            let matches = |stop_time: Option<_>, stop| stop_time.is_some_and(|time| config.match_stop_time(time, stop));
            matches(trip.stop_times.first(), first_stop) && matches(trip.stop_times.last(), last_stop)
        })
        .filter_map(|trip| {
            let stop_time = trip.stop_times.iter().find(|time| config.match_stop_time(time, reference_stop))?;
            Some((trip, (reference_time - stop_time.time).abs()))
        })
        .min_by_key(|(_, difference)| *difference)
        .map(|(trip, _)| trip))
}

fn stop_time_updates(
    config: &Config,
    trip: &Trip,
    schedule: &[ScheduledStop],
    now: &ZonedDateTime,
) -> Result<Vec<StopTimeUpdate>> {
    let mut updates = Vec::with_capacity(schedule.len());
    for stop in schedule {
        let Some(stop_time) = trip.stop_times.iter().find(|stop_time| config.match_stop_time(stop_time, stop)) else {
            continue;
        };

        let time = now.with().time(parse_schedule(&stop.schedule)?).build()?.timestamp().as_second();
        updates.push(StopTimeUpdate {
            stop_sequence: Some(stop_time.sequence),
            arrival: (stop_time.sequence > 1).then_some(StopTimeEvent::at(time)),
            departure: ((stop_time.sequence as usize) < trip.stop_times.len()).then_some(StopTimeEvent::at(time)),
            stop_id: Some(stop_time.stop.id.to_string()),
            schedule_relationship: Some(StopScheduleRelationship::Scheduled.into()),
            ..Default::default()
        });
    }
    Ok(updates)
}

fn parse_schedule(input: &str) -> Result<Time> {
    Time::strptime("%H:%M", input).with_context(|| format!("Invalid schedule '{input}'"))
}

fn seconds_since_midnight(time: Time) -> i32 {
    i32::from(time.hour()) * 3600 + i32::from(time.minute()) * 60
}

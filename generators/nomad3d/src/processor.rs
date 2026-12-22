//! Polls the sources and converts their feeds to the regular GTFS.

use std::{collections::HashMap, time::Duration};

use anyhow::Result;
use gtfsrt_common::{
    feed::{Section, SectionBuilder},
    gtfs_rt::{
        FeedMessage, StopTimeEvent, StopTimeUpdate, TripDescriptor, TripUpdate, VehicleDescriptor, VehiclePosition,
    },
    http,
    location::Locator,
    runtime,
};
use indexmap::IndexMap;
use jiff::tz::TimeZone;
use prost::Message;
use reqwest::{Client, Url};

use crate::{
    cache::TripCache,
    config::Config,
    gtfs::Gtfs,
    matching::{self, Call, TripMatch},
    sources::{Line, Source},
};

const TIMEOUT: Duration = Duration::from_secs(10);

pub struct Processor {
    client: Client,
    config: Config,
    timezone: TimeZone,
    cache: TripCache,
    sources: Vec<SourceState>,
}

/// A source and what came out of its last successful polls.
struct SourceState {
    source: Source,
    locator: Locator,
    trip_updates: Section,
    vehicle_positions: Section,
    /// Matches of the trip updates by source trip id, for the vehicle positions to use. Nothing for the trips that were
    /// not matched, or discarded in favour of another one.
    matches: HashMap<String, Option<TripMatch>>,
}

/// What converting a feed relies on.
struct Context<'a> {
    config: &'a Config,
    timezone: &'a TimeZone,
    gtfs: &'a Gtfs,
    now: i64,
}

impl Processor {
    pub fn new(client: Client, config: Config, timezone: TimeZone, sources: Vec<Source>) -> Self {
        let cache = TripCache::restore(config.trip_cache_path.clone());
        let sources =
            sources.into_iter().map(|source| SourceState::new(source, Locator::new(config.location))).collect();
        Self { client, config, timezone, cache, sources }
    }

    /// Runs a cycle; returns the trip updates and the vehicle positions. Sources that cannot be polled keep their last
    /// known entities.
    pub async fn poll(&mut self, gtfs: &Gtfs) -> (Section, Section) {
        let now = runtime::now();
        let context = Context { config: &self.config, timezone: &self.timezone, gtfs, now };
        for state in &mut self.sources {
            state.poll(&self.client, &context, &mut self.cache).await;
        }
        self.cache.persist(now);

        (
            merge(self.sources.iter().map(|state| &state.trip_updates)),
            merge(self.sources.iter().map(|state| &state.vehicle_positions)),
        )
    }
}

fn merge<'a>(sections: impl Iterator<Item = &'a Section> + Clone) -> Section {
    let timestamp = sections.clone().map(|section| section.timestamp).max().unwrap_or_default();
    let mut merged = SectionBuilder::default();
    sections.for_each(|section| merged.append(section));
    merged.finish(timestamp)
}

async fn fetch_feed(client: &Client, url: &Url) -> Result<FeedMessage> {
    Ok(FeedMessage::decode(http::fetch(client, url.as_str(), TIMEOUT).await?)?)
}

impl SourceState {
    fn new(source: Source, locator: Locator) -> Self {
        Self {
            source,
            locator,
            trip_updates: Section::default(),
            vehicle_positions: Section::default(),
            matches: HashMap::new(),
        }
    }

    async fn poll(&mut self, client: &Client, context: &Context<'_>, cache: &mut TripCache) {
        // Vehicle positions rely on the matches of the trip updates, which are thus processed first
        let mut trip_updates_feed = None;
        match fetch_feed(client, &self.source.trip_updates_url).await {
            Ok(mut feed) => {
                self.process_trip_updates(context, cache, &mut feed);
                trip_updates_feed = Some(feed);
            }
            Err(error) => {
                eprintln!("✘ [{}] Trip updates poll failed, keeping last known feed: {error:#}", self.source.name)
            }
        }

        let same_feed = self.source.vehicle_positions_url == self.source.trip_updates_url;
        let feed = match trip_updates_feed.filter(|_| same_feed) {
            Some(feed) => Ok(feed),
            None => fetch_feed(client, &self.source.vehicle_positions_url).await,
        };
        match feed {
            Ok(feed) => self.process_vehicle_positions(context, cache, feed),
            Err(error) => {
                eprintln!("✘ [{}] Vehicle positions poll failed, keeping last known feed: {error:#}", self.source.name)
            }
        }
    }

    /// Takes the trip updates out of the feed.
    fn process_trip_updates(&mut self, context: &Context, cache: &mut TripCache, feed: &mut FeedMessage) {
        let source = &self.source;
        let mut matches: HashMap<String, Option<TripMatch>> = HashMap::new();
        /// Source trip id, its match, and the converted trip update.
        type Claim = (String, TripMatch, TripUpdate);
        let mut claims: IndexMap<String, Claim> = IndexMap::new();

        for mut update in feed.entity.iter_mut().filter_map(|entity| entity.trip_update.take()) {
            let Some(trip) = &update.trip else { continue };
            let Some(source_trip_id) = trip.trip_id.clone().filter(|id| !id.is_empty()) else { continue };
            let Some(line) = source.line(trip.route_id.as_deref()) else { continue };
            let log_prefix = format!("    ⛛ [{}/{source_trip_id}]", source.name);

            let fleet_number = fleet_number(update.vehicle.as_ref());
            if let Some(assigned_line) = source.misassigned_line(fleet_number, Some(line)) {
                eprintln!(
                    "{log_prefix} Vehicle '{}' belongs to line '{assigned_line}', not '{}', dropping trip update.",
                    fleet_number.unwrap_or_default(),
                    line.number
                );
                matches.insert(source_trip_id, None);
                continue;
            }

            let calls = to_calls(line, &update.stop_time_update);
            let Some(found) = find_trip(context, cache, source.cache_key(&source_trip_id), line, &calls) else {
                eprintln!("{log_prefix} No matching trip on line '{}', dropping trip update.", line.number);
                matches.insert(source_trip_id, None);
                continue;
            };

            // Two source trips cannot stand for the same regular one: the closest is kept
            let key = found.key();
            if let Some((claimant, claimed, _)) = claims.get(&key) {
                let outbid = found.is_better_than(claimed);
                let loser = if outbid { claimant } else { &source_trip_id };
                eprintln!("    ⛛ [{}/{loser}] Trip '{key}' is already claimed, dropping trip update.", source.name);
                matches.insert(loser.clone(), None);
                if !outbid {
                    continue;
                }
            }

            convert_trip_update(source, &mut update, &found);
            matches.insert(source_trip_id.clone(), Some(found.clone()));
            claims.insert(key, (source_trip_id, found, update));
        }

        self.matches = matches;
        let mut section = SectionBuilder::default();
        for (key, (_, _, update)) in &claims {
            section.push(&format!("ET:{key}"), update);
        }
        self.trip_updates = section.finish(feed_timestamp(feed));
    }

    fn process_vehicle_positions(&mut self, context: &Context, cache: &TripCache, feed: FeedMessage) {
        let timestamp = feed_timestamp(&feed);
        let mut section = SectionBuilder::default();

        for entity in feed.entity {
            let Some(mut vehicle) = entity.vehicle else { continue };
            // A source restricted to some lines publishes neither the vehicles of the others, nor the ones without trip
            let route_id = vehicle.trip.as_ref().and_then(|trip| trip.route_id.clone());
            let line = self.source.line(route_id.as_deref());
            if self.source.lines.is_some() && line.is_none() {
                continue;
            }

            self.convert_vehicle(context, cache, line, &mut vehicle);

            let vehicle_id = vehicle.vehicle.as_ref().and_then(|vehicle| vehicle.id.as_ref());
            let id = vehicle_id.filter(|id| !id.is_empty()).map(|id| format!("VM:{id}")).or(entity.id);
            section.push(&id.unwrap_or_default(), &vehicle);
        }

        self.locator.sweep();
        self.vehicle_positions = section.finish(timestamp);
    }

    fn convert_vehicle(
        &mut self,
        context: &Context,
        cache: &TripCache,
        line: Option<Line>,
        vehicle: &mut VehiclePosition,
    ) {
        let gtfs = context.gtfs;
        let source_trip_id = vehicle.trip.as_ref().and_then(|trip| trip.trip_id.clone()).filter(|id| !id.is_empty());

        let misassigned_line = self.source.misassigned_line(fleet_number(vehicle.vehicle.as_ref()), line);
        convert_vehicle_descriptor(&self.source, vehicle.vehicle.as_mut());
        let vehicle_id = vehicle.vehicle.as_ref().and_then(|vehicle| vehicle.id.clone()).unwrap_or_default();
        let log_prefix = format!("    ⛛ [{}/{}]", self.source.name, source_trip_id.as_deref().unwrap_or("-"));

        // Vehicle announced on a line that is not its own: it is moved to the latter, without a trip
        if let Some(assigned_line) = misassigned_line {
            eprintln!("{log_prefix} Vehicle '{vehicle_id}' belongs to line '{assigned_line}', keeping route only.");
            keep_route_only(vehicle, gtfs.route_id(assigned_line));
            return;
        }

        let found = source_trip_id.as_ref().zip(line).and_then(|(trip_id, line)| match self.matches.get(trip_id) {
            Some(found) => found.clone(),
            None => cache.recall(gtfs, context.timezone, &self.source.cache_key(trip_id), line, None),
        });
        let (Some(line), Some(found), Some(trip)) = (line, found, vehicle.trip.as_mut()) else {
            // The vehicle remains published, on its line
            if source_trip_id.is_some() {
                eprintln!("{log_prefix} No matching trip for vehicle '{vehicle_id}', keeping route only.");
            }
            keep_route_only(vehicle, line.and_then(|line| gtfs.route_id(line.number)));
            return;
        };

        convert_trip_descriptor(trip, &found);

        // The shape of the regular trip locates the vehicle more accurately than the stop announced by the source, which
        // is only used when the projection is not possible
        let located = vehicle.position.as_ref().filter(|_| !vehicle_id.is_empty()).and_then(|position| {
            let (position, shape) =
                ((position.latitude?.into(), position.longitude?.into()), found.trip.shape.as_ref()?);
            self.locator.locate(&vehicle_id, position, &found.key(), shape, &found.trip.stop_times)
        });
        if let Some(current_stop) = located {
            vehicle.current_status = Some(current_stop.status.into());
            vehicle.current_stop_sequence = Some(current_stop.stop.sequence);
            vehicle.stop_id = Some(current_stop.stop.stop_id.to_string());
            return;
        }

        let announced = vehicle.stop_id.as_ref().and_then(|stop_id| {
            let index = matching::find_stop(&found.trip.stop_times, line.platforms(stop_id)?, 0)?;
            Some(&found.trip.stop_times[index])
        });
        match announced {
            Some(stop_time) => {
                vehicle.stop_id = Some(stop_time.stop_id.to_string());
                vehicle.current_stop_sequence = Some(stop_time.sequence);
            }
            None => clear_current_stop(vehicle),
        }
    }
}

fn find_trip(context: &Context, cache: &mut TripCache, key: String, line: Line, calls: &[Call]) -> Option<TripMatch> {
    let Context { config, timezone, gtfs, now } = context;

    if let Some(found) = matching::match_timed_trip(gtfs, timezone, line, calls, config.max_time_deviation) {
        cache.remember(key, line, calls, &found);
        return Some(found);
    }

    if calls.iter().any(|call| call.arrival.or(call.departure).is_some()) {
        return None;
    }
    cache
        .recall(gtfs, timezone, &key, line, Some(calls))
        .or_else(|| matching::match_running_trip(gtfs, timezone, line, calls, *now))
}

fn feed_timestamp(feed: &FeedMessage) -> i64 {
    feed.header.as_ref().and_then(|header| header.timestamp).unwrap_or_default() as i64
}

/// Announced time, in seconds since the epoch. Some events only hold a delay (e.g. Boubet departures).
fn event_time(event: &StopTimeEvent) -> Option<i64> {
    event.time.filter(|time| *time > 0)
}

fn to_calls(line: Line, updates: &[StopTimeUpdate]) -> Vec<Call> {
    // The delay is often missing, hence zero
    let scheduled_time = |event: &Option<StopTimeEvent>| {
        event.as_ref().and_then(|event| Some(event_time(event)? - i64::from(event.delay.unwrap_or(0))))
    };

    updates
        .iter()
        .map(|update| {
            let stop_id = update.stop_id.clone().unwrap_or_default();
            Call {
                platforms: line.platforms(&stop_id),
                stop_id,
                arrival: scheduled_time(&update.arrival),
                departure: scheduled_time(&update.departure),
            }
        })
        .collect()
}

fn fleet_number(vehicle: Option<&VehicleDescriptor>) -> Option<&str> {
    vehicle?.label.as_deref().filter(|label| !label.is_empty())
}

/// Identifies the vehicle by its fleet number (label), prefixed according to the source, rather than by its hardware id.
fn convert_vehicle_descriptor(source: &Source, vehicle: Option<&mut VehicleDescriptor>) {
    let Some(vehicle) = vehicle else { return };
    vehicle.license_plate = None;
    if let Some(fleet_number) = fleet_number(Some(vehicle)) {
        let id = format!("{}{fleet_number}", source.vehicle_prefix);
        vehicle.label = Some(id.clone());
        vehicle.id = Some(id);
    }
}

fn convert_trip_descriptor(trip: &mut TripDescriptor, found: &TripMatch) {
    trip.trip_id = Some(found.trip.id.to_string());
    trip.route_id = Some(found.trip.route_id.to_string());
    trip.start_date = Some(found.start_date());
    // The start time of the source is not necessarily the one of the regular trip
    trip.start_time = None;
    trip.direction_id = found.trip.direction_id.or(trip.direction_id);
}

fn convert_trip_update(source: &Source, update: &mut TripUpdate, found: &TripMatch) {
    if let Some(trip) = &mut update.trip {
        convert_trip_descriptor(trip, found);
    }
    convert_vehicle_descriptor(source, update.vehicle.as_mut());

    // A delay without a time relates to the source schedule, not necessarily to the regular one
    update.delay = None;
    let convert_event = |event: Option<StopTimeEvent>, scheduled_time: i32| {
        let event = event?;
        let delay = event_time(&event)? - (found.service_base + i64::from(scheduled_time));
        Some(StopTimeEvent { delay: Some(delay as i32), ..event })
    };

    update.stop_time_update = std::mem::take(&mut update.stop_time_update)
        .into_iter()
        .zip(&found.alignment)
        .filter_map(|(update, index)| {
            let stop_time = &found.trip.stop_times[(*index)?];
            Some(StopTimeUpdate {
                stop_sequence: Some(stop_time.sequence),
                stop_id: Some(stop_time.stop_id.to_string()),
                arrival: convert_event(update.arrival, stop_time.arrival),
                departure: convert_event(update.departure, stop_time.departure),
                ..update
            })
        })
        .collect();
    // The AVL system and the regular GTFS may serve two neighbouring stops in a different order
    update.stop_time_update.sort_by_key(|update| update.stop_sequence);
}

/// Only publishes the line of the vehicle, for want of a reliable trip.
fn keep_route_only(vehicle: &mut VehiclePosition, route_id: Option<&str>) {
    vehicle.trip = route_id.map(|id| TripDescriptor { route_id: Some(id.to_owned()), ..Default::default() });
    clear_current_stop(vehicle);
}

fn clear_current_stop(vehicle: &mut VehiclePosition) {
    vehicle.stop_id = None;
    vehicle.current_stop_sequence = None;
    vehicle.current_status = None;
}

//! Les véhicules des lignes republiées telles que l'ancien GTFS-RT les dit (cf. `LEGACY_RELAYED_LINES`).

use gtfsrt_common::gtfs_rt::{TripDescriptor, TripScheduleRelationship, VehicleDescriptor, VehiclePosition};
use gtfsrt_disruptions::gtfs_rt::static_gtfs::{StopContext, canonical_stop_id, start_time_of};
use gtfsrt_disruptions::utils::collections::Id;

use super::positions::{Round, Tally};
use super::{Producer, run_key};
use crate::config::VEHICLE_STALENESS;
use crate::gtfs_rt::legacy_relay::{is_legacy_relayed, relayed_run, template_trip};
use crate::gtfs_rt::movement_tracker::PositionSource;
use crate::gtfs_rt::verification_feed::VerifiedVehicle;

impl Producer {
    /// Publie les véhicules des lignes relayées, sans rien vérifier de ce que l'ancien GTFS-RT en dit. Celui
    /// qu'il n'y voit plus, ou qu'il a cessé de réhorodater, en sort aussitôt.
    pub(super) fn relay_legacy_vehicles(&mut self, round: &Round, tally: &mut Tally) {
        let now = round.now;
        let vehicles: Vec<(Id, VerifiedVehicle)> = self
            .verified_vehicles
            .iter()
            .filter(|(_, vehicle)| {
                is_legacy_relayed(&vehicle.route_id, now) && now - vehicle.recorded_at <= VEHICLE_STALENESS
            })
            .map(|(vehicle_id, vehicle)| (vehicle_id.clone(), vehicle.clone()))
            .collect();

        for (vehicle_id, vehicle) in vehicles {
            self.relay_legacy_vehicle(&vehicle_id, vehicle, round);
            tally.relayed.insert(vehicle_id);
        }
        self.registry
            .retain_on(|route_id| is_legacy_relayed(route_id, now), |vehicle_id| tally.relayed.contains(vehicle_id));
    }

    fn relay_legacy_vehicle(&mut self, vehicle_id: &Id, vehicle: VerifiedVehicle, round: &Round) {
        let gtfs = &*round.gtfs;
        let legacy_id = vehicle.trip_id.as_deref();
        let announced_id = legacy_id.map(|legacy_id| self.legacy.relayed_trip_id(legacy_id));
        let relayed = announced_id.and_then(|trip_id| relayed_run(gtfs, &round.days, &trip_id, round.now));
        let trip_id = relayed.as_ref().map(|relayed| &*relayed.run.trip_id);
        let direction_id =
            trip_id.and_then(|trip_id| gtfs.trips.get(trip_id)).map_or(vehicle.direction_id, |meta| meta.direction_id);

        let line = (&*vehicle.route_id, direction_id);
        let stop_code = vehicle.stop_code.as_deref();
        let mut stop = self.legacy.relayed_stop(line, legacy_id, vehicle.current_stop_sequence, stop_code);
        // Une course que le GTFS ne décrit pas prend les rangs de son modèle, comme ses horaires (cf.
        // `complete_relayed_trip`).
        if let Some((sequence, stop_id)) = &mut stop
            && trip_id.is_none_or(|trip_id| gtfs.trip_stop_sequences.get(trip_id).is_none())
        {
            let template = template_trip(gtfs, &vehicle.route_id, direction_id, None);
            let schedule = template.and_then(|template| gtfs.trip_stop_sequences.get(template));
            let ranked = schedule.and_then(|schedule| schedule.iter().find(|known| *known.stop_id == *stop_id));
            *sequence = ranked.map(|known| known.stop_sequence as u32);
        }
        let stop_id = stop.as_ref().map(|(sequence, stop_id)| {
            let context = StopContext {
                route_id: Some(&vehicle.route_id),
                direction_id: Some(direction_id),
                trip_id,
                stop_sequence: sequence.map(i64::from),
            };
            canonical_stop_id(gtfs, stop_id, context)
        });

        let is_new = relayed.as_ref().is_some_and(|relayed| !relayed.scheduled);
        let relationship = if is_new { TripScheduleRelationship::New } else { TripScheduleRelationship::Scheduled };
        println!(
            "\t⛛ {vehicle_id:<4}  {:<10} {direction_id} (legacy, as is) — course {}{}.",
            vehicle.route_id,
            trip_id.unwrap_or("inconnue"),
            if is_new { ", NEW" } else { "" },
        );
        let entity = VehiclePosition {
            trip: Some(TripDescriptor {
                trip_id: trip_id.map(str::to_owned),
                route_id: Some(vehicle.route_id.to_string()),
                direction_id: Some(direction_id as u32),
                start_time: trip_id.and_then(|trip_id| start_time_of(gtfs, trip_id)),
                start_date: relayed.as_ref().map(|relayed| relayed.run.date.to_string()),
                schedule_relationship: Some(relationship as i32),
                ..Default::default()
            }),
            vehicle: Some(VehicleDescriptor { id: Some(format!("TCAR:{vehicle_id}")), ..Default::default() }),
            position: Some(vehicle.position),
            current_stop_sequence: stop.as_ref().and_then(|(sequence, _)| *sequence),
            current_status: vehicle.current_status.filter(|_| stop.is_some()),
            stop_id,
            timestamp: Some(vehicle.recorded_at as u64),
            occupancy_status: self.occupancies.status(vehicle_id),
            ..Default::default()
        };
        self.registry.publish(vehicle_id, entity, vehicle.recorded_at, None);

        // Ce qu'on retenait du véhicule sur une autre ligne ne vaut plus ; ce que le relevé apprend servira à
        // le juger quand il en changera.
        self.block_changes.remove(vehicle_id);
        self.detour_relays.remove(vehicle_id);
        self.handovers.remove(vehicle_id);
        let run = relayed.map(|relayed| relayed.run);
        match run {
            Some(run) => {
                self.announced_runs.insert(vehicle_id.clone(), run_key(&run));
                self.last_runs.insert(vehicle_id.clone(), run);
            }
            None => {
                self.announced_runs.remove(vehicle_id);
                self.last_runs.remove(vehicle_id);
            }
        }
        self.movement_tracker.observe(
            vehicle_id,
            PositionSource::Astuce,
            vehicle.position,
            vehicle.recorded_at,
            round.now,
            false,
        );
    }
}

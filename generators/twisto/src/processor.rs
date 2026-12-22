//! Verse chaque relevé dans le store, et en rend compte au journal.

use std::{
    collections::{BTreeSet, HashSet},
    mem,
};

use gtfsrt_common::gtfs_rt::VehicleStopStatus;

use crate::{
    config::{CANDIDATE_DAY_OFFSETS, FEED_PREFIX, RECORD_STALENESS},
    entities::{BuiltEntities, build_entities},
    gtfs::Gtfs,
    matching::{TripMatch, match_trip},
    modifications::modifications_id,
    propagation::{PredictedTrip, propagate_delay},
    service_days::service_days,
    siri::MonitoredJourney,
    store::{Retention, Store},
};

pub struct Processor {
    pub store: Store,
    retention: Retention,
    /// Les courses dont le dernier relevé a publié un retard DÉDUIT de leur bloc. Elles se retirent dès que le relevé
    /// suivant ne les reconduit pas : le véhicule qui les précède a rattrapé son retard, et laisser vieillir la prévision
    /// annoncerait un retard que plus rien n'appuie.
    predicted_trips: HashSet<String>,
}

#[derive(Default)]
struct Report {
    scheduled: usize,
    extra: usize,
    ambiguous: usize,
    cancelled: usize,
    modified: usize,
    stale: usize,
    silent: usize,
    recovered_stops: BTreeSet<String>,
    added_stops: BTreeSet<String>,
    undescribed_stops: BTreeSet<String>,
    unknown_stops: BTreeSet<String>,
}

impl Processor {
    pub fn new(retention: Retention, now: i64) -> Self {
        Self { store: Store::new(now), retention, predicted_trips: HashSet::new() }
    }

    pub fn process(&mut self, gtfs: &Gtfs, journeys: &[MonitoredJourney], now: i64) {
        // GTFS indisponible : tout le parc passerait pour des courses supplémentaires sur des lignes inconnues. Le store
        // garde ce qu'il a, et se vide de lui-même en vieillissant.
        if gtfs.is_empty() {
            eprintln!("✘ Static GTFS unavailable, skipping this poll.");
            self.store.sweep(now);
            return;
        }

        let days = service_days(now, &CANDIDATE_DAY_OFFSETS);
        let mut report = Report::default();
        let mut predictions = Vec::new();
        // Ce que la source a dit elle-même de chaque course : une prévision ne s'y substitue jamais.
        let mut observed_trips = HashSet::new();

        for journey in journeys {
            if matches!(self.retention, Retention::Limited) && now - journey.recorded_at > RECORD_STALENESS {
                report.stale += 1;
                continue;
            }

            let matched = match_trip(gtfs, &days, journey);
            let built = build_entities(gtfs, journey, &matched);

            // Le véhicule assurera d'autres courses après celle-ci : son retard les concerne déjà, et la source n'en dira
            // rien avant qu'il ne s'y déclare en service.
            if !built.cancelled {
                predictions.extend(propagate_delay(gtfs, journey, &matched, now));
            }

            println!("\t⛛ {}", describe_journey(journey, &matched, &built));
            observed_trips.insert(trip_update_id(&matched.key()));
            report.count(&matched, &built);
            self.publish(journey, &matched, built, now);
        }

        let predicted = self.publish_predictions(predictions, &observed_trips, now);
        let forgotten = self.store.sweep(now);

        report.warn();
        println!(
            "✓ {} positions, {} trip updates ({} scheduled, {} extra, {} cancelled, {} modified, {predicted} predicted from \
             blocks, {} ambiguous, {} stale records, {} without realtime, {forgotten} forgotten).",
            self.store.vehicle_positions.len(),
            self.store.trip_updates.len(),
            report.scheduled,
            report.extra,
            report.cancelled,
            report.modified,
            report.ambiguous,
            report.stale,
            report.silent,
        );
    }

    fn publish(&mut self, journey: &MonitoredJourney, matched: &TripMatch, built: BuiltEntities, now: i64) {
        let Store { vehicle_positions, trip_updates, trip_modifications } = &mut self.store;

        let vehicle_id = format!("VM:{FEED_PREFIX}:{}", journey.vehicle_id);
        vehicle_positions.set(vehicle_id, &built.vehicle_position, self.retention.vehicle(journey.recorded_at), now);

        let keep_until = self.retention.trip(journey.recorded_at, matched.ends_at());
        if let Some(update) = built.trip_update {
            trip_updates.set(trip_update_id(&matched.key()), &update, keep_until, now);
        }

        let modified_trip_id = format!("EM:{FEED_PREFIX}:{}", matched.key());
        match built.modifications {
            Some(modified) => {
                trip_modifications.set(modifications_id(matched), &modified.trip_modifications, keep_until, now);
                if let Some(update) = modified.trip_update {
                    trip_updates.set(modified_trip_id, &update, keep_until, now);
                }
            }
            // La course a rejoint son itinéraire : ce qui l'en écartait n'a plus cours, et le laisser vieillir ferait
            // doublon avec la course théorique jusqu'à son échéance.
            None => {
                trip_modifications.remove(&modifications_id(matched), now);
                trip_updates.remove(&modified_trip_id, now);
            }
        }
    }

    /// Publie les retards déduits des blocs, et retire ceux que ce relevé ne reconduit pas. Une prévision ne se substitue
    /// jamais à ce que la source dit. Renvoie le nombre de courses annoncées sans avoir été observées.
    fn publish_predictions(&mut self, predictions: Vec<PredictedTrip>, observed: &HashSet<String>, now: i64) -> usize {
        let mut predicted = HashSet::new();
        for prediction in predictions {
            let id = trip_update_id(&prediction.key);
            if observed.contains(&id) {
                continue;
            }
            let keep_until = self.retention.trip(prediction.recorded_at, Some(prediction.ends_at));
            self.store.trip_updates.set(id.clone(), &prediction.entity, keep_until, now);
            predicted.insert(id);
        }

        for id in mem::replace(&mut self.predicted_trips, predicted) {
            if !self.predicted_trips.contains(&id) && !observed.contains(&id) {
                self.store.trip_updates.remove(&id, now);
            }
        }
        self.predicted_trips.len()
    }
}

fn trip_update_id(key: &str) -> String {
    format!("ET:{FEED_PREFIX}:{key}")
}

// --- Journal

impl Report {
    fn count(&mut self, matched: &TripMatch, built: &BuiltEntities) {
        self.scheduled += usize::from(matched.trip.is_some());
        self.extra += usize::from(matched.trip.is_none());
        self.ambiguous += usize::from(matched.ambiguous);
        self.cancelled += usize::from(built.cancelled);
        self.modified += usize::from(built.modifications.is_some());
        self.silent += usize::from(built.trip_update.is_none());
        self.recovered_stops.extend(built.recovered_stops.iter().cloned());
        self.added_stops.extend(built.added_stops.iter().cloned());
        self.undescribed_stops.extend(built.undescribed_stops.iter().cloned());
        self.unknown_stops.extend(built.unknown_stops.iter().cloned());
    }

    fn warn(&self) {
        let warn = |stops: &BTreeSet<String>, label| {
            if !stops.is_empty() {
                let list: Vec<_> = stops.iter().map(String::as_str).collect();
                eprintln!("\t⚠ {} {label}: {}.", stops.len(), list.join(", "));
            }
        };
        warn(&self.recovered_stops, "stops matched by sequence alone");
        warn(&self.added_stops, "extra stops described as trip modifications");
        warn(&self.undescribed_stops, "extra stops left undescribed");
        warn(&self.unknown_stops, "stops unknown to the GTFS");
    }
}

/// Le véhicule tel qu'il s'écrit au journal : sa course, où il en est, et son retard.
fn describe_journey(journey: &MonitoredJourney, matched: &TripMatch, built: &BuiltEntities) -> String {
    let line = if journey.line_ref.is_empty() { &journey.line_name } else { &journey.line_ref };
    let ambiguous = if matched.ambiguous { ", ambiguous" } else { "" };
    let trip = format!(
        "{:<12} {line:<4} {}  {:<34} ({}{ambiguous})",
        journey.vehicle_id,
        matched.direction_id,
        matched.trip_id,
        matched.by.label()
    );
    if built.cancelled {
        return format!("{trip} — course annulée");
    }

    let location = describe_location(built);
    let delay = describe_delay(journey.delay);
    let detour = if built.modifications.is_some() {
        format!(", dévié par {}", built.added_stops.join(", "))
    } else {
        String::new()
    };
    format!("{trip} — {location}{delay}{detour}")
}

fn describe_location(built: &BuiltEntities) -> String {
    let Some((name, sequence)) = &built.current_stop else { return "arrêt inconnu".to_owned() };
    let status = match built.vehicle_position.current_status.map(VehicleStopStatus::try_from) {
        Some(Ok(VehicleStopStatus::StoppedAt)) => "à quai",
        Some(Ok(VehicleStopStatus::IncomingAt)) => "approche",
        _ => "vers",
    };
    format!("{status} {name} #{sequence}")
}

fn describe_delay(delay: Option<i64>) -> String {
    let Some(delay) = delay.filter(|delay| delay.abs() >= 60) else { return String::new() };
    let minutes = (delay as f64 / 60.0).round();
    if minutes > 0.0 { format!(", {minutes} min de retard") } else { format!(", {} min d'avance", -minutes) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gtfs::tests::{MIDNIGHT, gtfs};

    const NOW: i64 = MIDNIGHT + 8 * 3600;

    fn journey(trip_id: &str, delay: i64) -> MonitoredJourney {
        MonitoredJourney {
            vehicle_id: "Keolis_1".into(),
            line_ref: "5".into(),
            journey_name: trip_id.into(),
            origin_aimed_departure: Some(NOW),
            recorded_at: NOW,
            delay: Some(delay),
            ..Default::default()
        }
    }

    fn trips(processor: &Processor) -> Vec<&str> {
        processor.store.trip_updates.ids()
    }

    #[test]
    fn predictions_are_withdrawn_once_the_delay_is_made_up() {
        let mut processor = Processor::new(Retention::Limited, NOW);
        processor.process(&gtfs(), &[journey("T1", 600)], NOW);
        assert_eq!(trips(&processor), ["ET:TWISTO:T2:20261222", "ET:TWISTO:T3:20261222"]);
        processor.process(&gtfs(), &[journey("T1", 0)], NOW);
        assert!(trips(&processor).is_empty());
    }

    #[test]
    fn predictions_never_replace_what_the_source_says() {
        let mut processor = Processor::new(Retention::Limited, NOW);
        // T2 est observée, sans aucun horaire à en dire.
        processor.process(&gtfs(), &[journey("T1", 600), journey("T2", 0)], NOW);
        assert_eq!(trips(&processor), ["ET:TWISTO:T3:20261222"]);
    }

    #[test]
    fn stale_records_are_ignored() {
        let mut processor = Processor::new(Retention::Limited, NOW);
        processor.process(&gtfs(), &[journey("T1", 0)], NOW + RECORD_STALENESS + 1);
        assert_eq!(processor.store.vehicle_positions.len(), 0);
        processor.process(&gtfs(), &[journey("T1", 0)], NOW + RECORD_STALENESS);
        assert_eq!(processor.store.vehicle_positions.len(), 1);
        processor.process(&gtfs(), &[], NOW + 1800);
        assert_eq!(processor.store.vehicle_positions.len(), 1);
        processor.process(&gtfs(), &[], NOW + 1801);
        assert_eq!(processor.store.vehicle_positions.len(), 0);
    }
}

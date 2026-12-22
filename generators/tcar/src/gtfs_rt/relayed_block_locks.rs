use gtfsrt_common::gtfs_rt::{TripDescriptor, VehiclePosition};
use gtfsrt_disruptions::utils::collections::Map;
use gtfsrt_disruptions::utils::polyline::round;
use rustc_hash::FxHashSet;

use crate::config::{RELAYED_BLOCK_CHANGE_CONFIRMATION, RELAYED_BLOCK_LOCK_MEMORY};

/// Ce que le verrou retient d'un véhicule relayé.
struct RelayedBlockLock {
    /// La dernière course qu'on a laissée passer, telle qu'on l'a publiée.
    trip: TripDescriptor,
    /// La voiture qui tient le véhicule (cf. `voiture_of`).
    voiture: String,
    /// Dernière capture où la source prêtait une course au véhicule, en secondes epoch.
    claimed_at: i64,
    /// L'autre voiture que la source annonce sans interruption, et depuis quand.
    pending: Option<Pending>,
    /// La course écartée à la dernière capture : ses trip updates ne nomment plus le véhicule.
    rejected_trip_id: Option<String>,
}

struct Pending {
    voiture: String,
    since: i64,
}

impl RelayedBlockLock {
    /// L'annonce d'une autre voiture n'est plus tenue sans interruption.
    fn interrupt(&mut self) {
        self.pending = None;
        self.rejected_trip_id = None;
    }
}

/// Le verrou de voiture d'un réseau relayé (cf. `RelayedNetwork.lock_blocks`), une instance par réseau :
/// chaque capture ne parle que du sien.
///
/// La source prête parfois à un véhicule la course d'un autre, le temps de quelques relevés — sur une
/// autre ligne, le plus souvent. Faute de girouette ou de flux de contrôle pour la démentir, c'est la
/// voiture (`block_id`) qui tranche : un bus reste sur la sienne, et toute course qu'elle porte passe
/// d'emblée, quelle qu'en soit la ligne (TAE, voiture 901 : course F, puis course I).
///
/// Une course d'une autre voiture n'est crue qu'au bout de `RELAYED_BLOCK_CHANGE_CONFIRMATION` de
/// captures consécutives qui la maintiennent — une capture qui rend au véhicule sa voiture, ou qui le
/// donne sans course, ou sans lui, remet le compte à zéro. D'ici là, seule la position passe : la
/// course publiée reste la dernière qu'on a laissée passer, et ce que la source dit de l'arrêt — quai,
/// rang, statut — est retiré, puisqu'il se rapporte à la course écartée.
///
/// Un véhicule que la source n'a plus mis sur aucune course depuis `RELAYED_BLOCK_LOCK_MEMORY`
/// — hors du flux, ou sans course — perd son verrou : il repart le lendemain, ou après sa pause, sur
/// la voiture qu'on lui annonce.
#[derive(Default)]
pub struct RelayedBlockLocks {
    locks: Map<String, RelayedBlockLock>,
}

impl RelayedBlockLocks {
    /// Passe une capture du flux au verrou, et en remanie les positions en place. Ne l'appeler qu'avec
    /// une capture effectivement reçue : c'est elle qui fait courir, ou interrompt, la confirmation.
    ///
    /// `block_of` donne la voiture (`block_id`) d'une course du GTFS publié, `None` s'il n'en dit rien.
    pub fn apply<'a>(
        &mut self,
        positions: impl IntoIterator<Item = &'a mut VehiclePosition>,
        block_of: impl Fn(&str) -> Option<String>,
        now_seconds: i64,
    ) {
        let mut seen: FxHashSet<String> = FxHashSet::default();

        for vehicle in positions {
            let id = vehicle.vehicle.as_ref().and_then(|descriptor| descriptor.id.clone());
            let Some(vehicle_id) = id.filter(|id| !id.is_empty()) else { continue };
            seen.insert(vehicle_id.clone());

            let claim = vehicle.trip.as_ref().and_then(|trip| {
                let trip_id = trip.trip_id.as_deref().filter(|id| !id.is_empty())?;
                let route_id = trip.route_id.as_deref().filter(|id| !id.is_empty())?;
                Some((trip, trip_id, route_id))
            });
            let Some((trip, trip_id, route_id)) = claim else {
                if let Some(lock) = self.locks.get_mut(&vehicle_id) {
                    lock.interrupt();
                }
                continue;
            };

            // La voiture de la course : son `block_id`, ou à défaut sa ligne — une course que le GTFS ne
            // rattache à aucune voiture tient au moins le véhicule sur sa ligne.
            let voiture = block_of(trip_id).unwrap_or_else(|| format!("ligne {route_id}"));

            let held = self
                .locks
                .get_mut(&vehicle_id)
                .filter(|lock| now_seconds - lock.claimed_at <= RELAYED_BLOCK_LOCK_MEMORY && lock.voiture != voiture);
            if let Some(lock) = held {
                let since = match &lock.pending {
                    Some(pending) if pending.voiture == voiture => pending.since,
                    _ => now_seconds,
                };
                let waited = now_seconds - since;
                if waited < RELAYED_BLOCK_CHANGE_CONFIRMATION {
                    eprintln!(
                        "\t✘ {vehicle_id:<8}  {route_id:<10} — tenu par {} ({}), course {trip_id} de {voiture} annoncée depuis {} min.",
                        lock.voiture,
                        lock.trip.route_id.as_deref().unwrap_or_default(),
                        waited / 60,
                    );
                    lock.pending = Some(Pending { voiture, since });
                    lock.claimed_at = now_seconds;
                    lock.rejected_trip_id = Some(trip_id.to_owned());
                    vehicle.trip = Some(lock.trip.clone());
                    vehicle.stop_id = None;
                    vehicle.current_stop_sequence = None;
                    vehicle.current_status = None;
                    continue;
                }
                println!(
                    "\t⇄ {vehicle_id:<8}  {route_id:<10} — change de voiture après {} min : {} → {voiture}.",
                    round(waited as f64 / 60.0),
                    lock.voiture,
                );
            }

            let lock = RelayedBlockLock {
                trip: trip.clone(),
                voiture,
                claimed_at: now_seconds,
                pending: None,
                rejected_trip_id: None,
            };
            self.locks.insert(vehicle_id, lock);
        }

        self.locks.retain(|vehicle_id, lock| {
            if !seen.contains(vehicle_id) {
                lock.interrupt();
            }
            now_seconds - lock.claimed_at <= RELAYED_BLOCK_LOCK_MEMORY
        });
    }

    /// Vrai si la course a été écartée pour ce véhicule à la dernière capture : ses trip updates ne
    /// doivent pas le nommer davantage que ses positions.
    pub fn rejects(&self, vehicle_id: &str, trip_id: &str) -> bool {
        self.locks.get(vehicle_id).is_some_and(|lock| lock.rejected_trip_id.as_deref() == Some(trip_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtfsrt_common::gtfs_rt::VehicleDescriptor;

    fn capture(trip_id: &str) -> VehiclePosition {
        VehiclePosition {
            vehicle: Some(VehicleDescriptor { id: Some("TAE:802".into()), ..Default::default() }),
            trip: Some(TripDescriptor {
                trip_id: Some(trip_id.into()),
                route_id: Some("TAE:F".into()),
                ..Default::default()
            }),
            stop_id: Some("TAE:1".into()),
            ..Default::default()
        }
    }

    #[test]
    fn another_block_is_believed_only_once_confirmed() {
        let mut locks = RelayedBlockLocks::default();
        let mut see = |trip_id: &str, now: i64| {
            let mut vehicle = capture(trip_id);
            // La voiture est la première lettre de la course.
            locks.apply([&mut vehicle], |trip_id| Some(trip_id[..1].to_owned()), now);
            (vehicle.trip.unwrap().trip_id.unwrap(), vehicle.stop_id.is_some(), locks.rejects("TAE:802", trip_id))
        };

        assert_eq!(see("a1", 0), ("a1".into(), true, false));
        assert_eq!(see("a2", 10), ("a2".into(), true, false));
        assert_eq!(see("b1", 20), ("a2".into(), false, true));
        assert_eq!(see("a2", 30), ("a2".into(), true, false));
        assert_eq!(see("b1", 40), ("a2".into(), false, true));
        assert_eq!(see("b1", 40 + RELAYED_BLOCK_CHANGE_CONFIRMATION), ("b1".into(), true, false));
    }
}

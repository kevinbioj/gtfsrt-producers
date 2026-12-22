//! Le store des entités publiées.
//!
//! Il n'est pas vidé à chaque relevé : une entité y survit à l'absence de son véhicule dans la réponse du service (un trou
//! de couverture, une requête qui échoue, une course qui s'achève), puis en sort d'elle-même passé son échéance.

use gtfsrt_common::feed::{Kind, Payload, Section, SectionBuilder, encode_entity};
use indexmap::IndexMap;

use crate::config::{TRIP_RETENTION, VEHICLE_RETENTION};

pub struct Store {
    pub vehicle_positions: Entities,
    pub trip_updates: Entities,
    pub trip_modifications: Entities,
}

impl Store {
    pub fn new(now: i64) -> Self {
        Self {
            vehicle_positions: Entities::new(now),
            trip_updates: Entities::new(now),
            trip_modifications: Entities::new(now),
        }
    }

    /// Oublie les entités dont l'échéance est passée. Renvoie leur nombre.
    pub fn sweep(&mut self, now: i64) -> usize {
        self.vehicle_positions.sweep(now) + self.trip_updates.sweep(now) + self.trip_modifications.sweep(now)
    }

    /// Les feeds, tels que le store les décrit.
    pub fn sections(&self) -> [(Kind, Section); 2] {
        [
            // Les modifications d'abord : les courses qui s'y réfèrent ne veulent rien dire sans elles.
            (Kind::TripUpdates, section(&[&self.trip_modifications, &self.trip_updates])),
            (Kind::VehiclePositions, section(&[&self.vehicle_positions])),
        ]
    }
}

fn section(parts: &[&Entities]) -> Section {
    let encoded = parts.iter().flat_map(|part| part.entries.values()).map(|(encoded, _)| encoded);
    let mut section = SectionBuilder::with_capacity(encoded.clone().map(|encoded| encoded.len()).sum());
    encoded.for_each(|encoded| section.push_encoded(encoded));
    section.finish(parts.iter().map(|part| part.last_modified).max().unwrap_or_default())
}

/// Une collection d'entités, qui retient la date de sa dernière modification. C'est elle qui date le feed plutôt que
/// l'heure de la requête : entre deux relevés, le producteur n'a rien de neuf à dire.
pub struct Entities {
    /// Par identifiant, déjà encodées, avec l'instant jusqu'auquel l'entité reste au feed.
    entries: IndexMap<String, (Box<[u8]>, i64)>,
    last_modified: i64,
}

impl Entities {
    fn new(now: i64) -> Self {
        Self { entries: IndexMap::new(), last_modified: now }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn ids(&self) -> Vec<&str> {
        self.entries.keys().map(String::as_str).collect()
    }

    pub fn set(&mut self, id: String, entity: &impl Payload, keep_until: i64, now: i64) {
        let encoded = encode_entity(&id, entity);
        self.entries.insert(id, (encoded, keep_until));
        self.touch(now);
    }

    pub fn remove(&mut self, id: &str, now: i64) {
        if self.entries.shift_remove(id).is_some() {
            self.touch(now);
        }
    }

    fn sweep(&mut self, now: i64) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, (_, keep_until)| now <= *keep_until);
        let forgotten = before - self.entries.len();
        if forgotten > 0 {
            self.touch(now);
        }
        forgotten
    }

    /// La date ne recule pas, quand bien même l'horloge du système le ferait : un `Last-Modified` qui remonterait dans le
    /// temps ferait tenir pour frais un feed que le consommateur a déjà dépassé.
    fn touch(&mut self, now: i64) {
        self.last_modified = self.last_modified.max(now);
    }
}

/// Jusqu'à quand garder ce qui vient d'être relevé.
#[derive(Clone, Copy)]
pub enum Retention {
    Limited,
    /// Un enregistrement rejoué date forcément d'avant : tout disparaîtrait au premier relevé.
    Unlimited,
}

impl Retention {
    pub fn vehicle(self, recorded_at: i64) -> i64 {
        self.apply(recorded_at + VEHICLE_RETENTION)
    }

    /// Le délai court depuis le dernier relevé ou depuis la fin théorique de la course, la plus tardive des deux
    /// échéances l'emportant : une course terminée en avance reste publiée jusqu'à sa fin théorique passée, et une course
    /// en retard au-delà de son horaire le reste tant qu'on la relève.
    pub fn trip(self, recorded_at: i64, ends_at: Option<i64>) -> i64 {
        self.apply(recorded_at.max(ends_at.unwrap_or(0)) + TRIP_RETENTION)
    }

    fn apply(self, keep_until: i64) -> i64 {
        match self {
            Self::Limited => keep_until,
            Self::Unlimited => i64::MAX,
        }
    }
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::gtfs_rt::VehiclePosition;

    use super::*;

    #[test]
    fn entities_expire_past_their_deadline() {
        let mut entities = Entities::new(0);
        entities.set("a".into(), &VehiclePosition::default(), 100, 10);
        assert_eq!((entities.sweep(100), entities.last_modified), (0, 10));
        assert_eq!((entities.sweep(101), entities.last_modified), (1, 101));
        assert_eq!(entities.len(), 0);
    }

    #[test]
    fn last_modified_only_moves_forward() {
        let mut entities = Entities::new(50);
        entities.remove("unknown", 60);
        assert_eq!(entities.last_modified, 50);
        entities.set("a".into(), &VehiclePosition::default(), 100, 40);
        assert_eq!(entities.last_modified, 50);
    }

    #[test]
    fn trips_outlive_their_schedule() {
        assert_eq!(Retention::Limited.trip(1000, Some(5000)), 5000 + TRIP_RETENTION);
        assert_eq!(Retention::Limited.trip(6000, Some(5000)), 6000 + TRIP_RETENTION);
        assert_eq!(Retention::Limited.trip(1000, None), 1000 + TRIP_RETENTION);
    }
}

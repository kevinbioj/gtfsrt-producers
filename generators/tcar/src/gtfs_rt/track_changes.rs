use std::hash::{DefaultHasher, Hash, Hasher};

use prost::Message;
use rustc_hash::FxHashMap;

struct Clock {
    digest: u64,
    modified_at: i64,
}

/// Retient l'empreinte du dernier contenu publié sous chaque clé, pour que l'horodatage d'un flux date
/// sa dernière modification et non son dernier relevé : un client qui interroge avec If-Modified-Since
/// n'a rien à recharger tant que le contenu n'a pas changé.
#[derive(Default)]
pub struct ChangeTracker {
    clocks: FxHashMap<String, Clock>,
}

impl ChangeTracker {
    /// Constate le contenu publié sous `key`, d'après son empreinte (cf. [`Digest`]), et rend la date de
    /// sa dernière modification, en secondes epoch. Une modification survenue dans la seconde même de la
    /// précédente avance la date d'une seconde, pour qu'un client servi entre les deux ne s'entende pas
    /// répondre 304.
    pub fn stamp(&mut self, key: &str, content: Digest, now_seconds: i64) -> i64 {
        let digest = content.hasher.finish();
        match self.clocks.get_mut(key) {
            Some(clock) if clock.digest == digest => clock.modified_at,
            Some(clock) => {
                *clock = Clock { digest, modified_at: now_seconds.max(clock.modified_at + 1) };
                clock.modified_at
            }
            None => {
                self.clocks.insert(key.to_owned(), Clock { digest, modified_at: now_seconds });
                now_seconds
            }
        }
    }

    /// La date de la dernière modification constatée sous `key`, ou 0 si rien ne l'a encore été.
    pub fn modified_at(&self, key: &str) -> i64 {
        self.clocks.get(key).map_or(0, |clock| clock.modified_at)
    }
}

/// L'empreinte d'un contenu, entité par entité, sans jamais le tenir encodé tout entier.
#[derive(Default)]
pub struct Digest {
    hasher: DefaultHasher,
    buffer: Vec<u8>,
}

impl Digest {
    pub fn add(&mut self, id: &str, message: &impl Message) {
        self.buffer.clear();
        message.encode(&mut self.buffer).expect("un tampon en mémoire s'agrandit à la demande");
        id.hash(&mut self.hasher);
        self.buffer.hash(&mut self.hasher);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtfsrt_common::gtfs_rt::TripUpdate;

    #[test]
    fn dates_only_move_with_the_content() {
        let content = |delay| {
            let mut digest = Digest::default();
            digest.add("a", &TripUpdate { delay: Some(delay), ..Default::default() });
            digest
        };
        let mut changes = ChangeTracker::default();
        assert_eq!(changes.modified_at("k"), 0);
        assert_eq!(changes.stamp("k", content(1), 100), 100);
        assert_eq!(changes.stamp("k", content(1), 200), 100);
        assert_eq!(changes.stamp("k", content(2), 100), 101);
        assert_eq!(changes.modified_at("k"), 101);
    }
}

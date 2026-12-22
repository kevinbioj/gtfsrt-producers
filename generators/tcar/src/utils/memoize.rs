use std::sync::Mutex;

use rustc_hash::FxHashMap;

/// Retient ce qu'une fonction pure rend pour chaque chaîne. Tout s'oublie d'un bloc au-delà de `limit`
/// entrées : les textes amont changent d'un jour à l'autre, et rien ne doit s'accumuler. Ce qui est
/// rendu est partagé d'un appel à l'autre, et ne se modifie donc pas.
pub struct Memo<T> {
    known: Mutex<Option<FxHashMap<String, T>>>,
    limit: usize,
}

impl<T: Clone> Memo<T> {
    pub const fn new(limit: usize) -> Self {
        Self { known: Mutex::new(None), limit }
    }

    pub fn get(&self, key: &str, compute: impl FnOnce(&str) -> T) -> T {
        let lock = || self.known.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(value) = lock().as_ref().and_then(|known| known.get(key)) {
            return value.clone();
        }

        let value = compute(key);
        let mut known = lock();
        let known = known.get_or_insert_default();
        if known.len() >= self.limit {
            known.clear();
        }
        known.insert(key.to_owned(), value.clone());
        value
    }
}

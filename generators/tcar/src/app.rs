//! Ce que les relevés et les requêtes se partagent.
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::producer::Producer;
use crate::routing::road_graph::RoadGraphHandle;

pub struct App {
    producer: Mutex<Producer>,
    pub road_graph: RoadGraphHandle,
}

impl App {
    pub fn new(producer: Producer, road_graph: RoadGraphHandle) -> Arc<Self> {
        Arc::new(Self { producer: Mutex::new(producer), road_graph })
    }

    /// Le producteur, le temps d'un relevé ou d'une requête. À ne pas garder d'une attente à l'autre.
    pub fn producer(&self) -> MutexGuard<'_, Producer> {
        self.producer.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

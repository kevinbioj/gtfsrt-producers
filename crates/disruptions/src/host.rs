//! Ce que l'administration et les relevés attendent du générateur.
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Result;
use serde::Serialize;

use crate::gtfs_rt::service_alerts::AlertsSnapshot;
use crate::routing::road_graph::RoadGraphHandle;
use crate::state::Disruptions;

/// Quand un flux a été réassemblé, et modifié, pour la dernière fois, en secondes epoch.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedClock {
    pub generated_at: Option<i64>,
    pub modified_at: Option<i64>,
}

/// Le générateur, tel que le voit la gestion des perturbations : il en tient l'état, et le republie.
pub trait Host: Send + 'static {
    fn disruptions(&self) -> &Disruptions;
    fn disruptions_mut(&mut self) -> &mut Disruptions;

    /// Réassemble et publie les déviations, avec les trip updates qu'elles accompagnent.
    fn publish_detours(&mut self);
    /// Publie les infos trafic telles qu'elles sont.
    fn publish_alerts(&mut self);

    /// Où en est chaque flux : infos trafic, modifications, trip updates.
    fn feed_clocks(&self) -> [FeedClock; 3];
    /// Ce que comptent les sections que le générateur ajoute à l'administration.
    fn counts(&self) -> Vec<(&'static str, usize)> {
        Vec::new()
    }

    /// Republie tout après une saisie : les modifications se rebâtissent, les flux suivent.
    fn refresh(&mut self) {
        self.disruptions_mut().reindex();
        self.rebuild();
    }

    /// Republie tout, sans rebâtir les modifications.
    fn rebuild(&mut self) {
        self.publish_detours();
        // Publier ou dépublier une info trafic, ou en saisir les périodes, change aussi ce que le flux d'alertes republie.
        self.review_alerts();
        self.disruptions().unpublication_changed.notify_one();
    }

    /// Abandonne ce qui s'était réglé d'infos trafic qui ont changé, puis les publie.
    fn review_alerts(&mut self) {
        if let Err(cause) = self.disruptions_mut().drop_stale_settings() {
            eprintln!("✘ Failed to review alert settings: {cause:#}");
        }
        self.publish_alerts();
    }

    /// Publie un relevé d'infos trafic, sans attendre son analyse.
    fn receive_alerts(&mut self, snapshot: AlertsSnapshot) {
        let Disruptions { alerts, analysis_cache, .. } = self.disruptions_mut();
        alerts.receive(snapshot, analysis_cache);
        self.review_alerts();
    }

    /// Retient l'analyse du relevé `revision`, et rebâtit ce qui en dépend. Faux s'il n'est plus le relevé
    /// courant : c'est alors celui-ci qu'il reste à analyser.
    fn alerts_analyzed(&mut self, revision: u64) -> bool {
        let Disruptions { alerts, analysis_cache, gtfs, .. } = self.disruptions_mut();
        if !alerts.analyzed(revision, analysis_cache, gtfs) {
            return false;
        }
        self.disruptions_mut().reindex();
        self.review_alerts();
        true
    }

    /// Dépublie les infos trafic créées à la main dont l'échéance est passée : chacune sort du flux et repasse
    /// en brouillon (cf. `DetourStore::unpublish_due`), et ce qu'elle activait cesse.
    fn unpublish_due(&mut self) -> Result<()> {
        if self.disruptions_mut().unpublish_due()? {
            self.publish_detours();
            self.review_alerts();
        }
        Ok(())
    }
}

/// Ce que les relevés et les requêtes se partagent.
pub struct App<H> {
    producer: Mutex<H>,
    pub road_graph: RoadGraphHandle,
}

impl<H> App<H> {
    pub fn new(producer: H, road_graph: RoadGraphHandle) -> Arc<Self> {
        Arc::new(Self { producer: Mutex::new(producer), road_graph })
    }

    /// Le producteur, le temps d'un relevé ou d'une requête. À ne pas garder d'une attente à l'autre.
    pub fn producer(&self) -> MutexGuard<'_, H> {
        self.producer.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

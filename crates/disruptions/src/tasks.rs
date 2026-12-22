//! Les tâches de fond communes : aucune ne s'arrête jamais d'elle-même.
use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use tokio::sync::Notify;
use tokio::time::{MissedTickBehavior, interval, sleep};

use crate::ai::analyze_alert::request_analyses;
use crate::detours::line_cartridges::load_line_cartridges;
use crate::{App, Host};

const LINE_CARTRIDGES_INTERVAL: Duration = Duration::from_secs(12 * 3_600);
/// Le délai avant de retenter une dépublication programmée qui a échoué.
const UNPUBLICATION_RETRY: Duration = Duration::from_secs(60);
/// La plus longue attente d'une dépublication programmée : l'horloge peut être remise à l'heure entre-temps.
const UNPUBLICATION_CHECK: Duration = Duration::from_secs(3_600);

/// Analyse chaque relevé d'infos trafic. Un appel à l'IA peut durer plus que la ronde : un relevé publié
/// entre-temps est alors analysé à son tour, et l'analyse de l'ancien ne vaut plus que pour le cache.
pub async fn analyze_alerts(app: Arc<App<impl Host>>, analysis_wanted: Arc<Notify>) {
    let prompt = app.producer().disruptions().settings.alert_prompt;
    loop {
        analysis_wanted.notified().await;
        let (revision, missing) = {
            let producer = app.producer();
            let (revision, inputs) = producer.disruptions().alerts.inputs();
            (revision, producer.disruptions().analysis_cache.missing(&inputs))
        };
        let analyses = if missing.is_empty() { Default::default() } else { request_analyses(prompt, &missing).await };

        let mut producer = app.producer();
        producer.disruptions_mut().analysis_cache.store(&missing, analyses);
        producer.alerts_analyzed(revision);
    }
}

/// Arme la dépublication programmée la plus proche des infos trafic créées à la main : à l'échéance, elle
/// sort du flux et repasse en brouillon (cf. `unpublish_due`), et ce qu'elle activait cesse. Une minuterie
/// à la seconde plutôt qu'une ronde : un client qui interroge avec If-Modified-Since doit voir le flux
/// changer dès l'échéance. Une échéance lointaine se réarme en route (cf. `UNPUBLICATION_CHECK`).
pub async fn unpublish_alerts(app: Arc<App<impl Host>>) {
    let changed = app.producer().disruptions().unpublication_changed.clone();
    loop {
        let next = app.producer().disruptions().next_unpublication();
        let delay = next.map_or(UNPUBLICATION_CHECK, until).min(UNPUBLICATION_CHECK);
        tokio::select! {
            () = sleep(delay) => {}
            () = changed.notified() => continue,
        }
        let unpublished = app.producer().unpublish_due();
        if let Err(cause) = unpublished {
            // L'échéance reste due : se réarmer tout de suite tournerait en boucle.
            eprintln!("✘ Scheduled unpublication failed, retrying in a minute: {cause:#}");
            sleep(UNPUBLICATION_RETRY).await;
        }
    }
}

/// Le temps qui reste jusqu'à un instant, en secondes epoch.
fn until(seconds: i64) -> Duration {
    let elapsed = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    Duration::from_secs(seconds.max(0).unsigned_abs()).saturating_sub(elapsed)
}

/// Rien qu'une affaire d'affichage : on ne les attend pas pour démarrer.
pub async fn poll_line_cartridges(app: Arc<App<impl Host>>, client: Client, url: &str) {
    let mut ticks = interval(LINE_CARTRIDGES_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        if let Some(cartridges) = load_line_cartridges(&client, url).await {
            app.producer().disruptions_mut().cartridges = cartridges;
        }
    }
}

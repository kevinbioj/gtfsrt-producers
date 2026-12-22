use anyhow::{Context, Result, bail};
use gtfsrt_common::gtfs_rt::Position;
use gtfsrt_disruptions::utils::collections::{Id, Map};
use gtfsrt_disruptions::utils::time::{now_seconds, parse_date_time};
use reqwest::StatusCode;
use reqwest::header::{HeaderValue, IF_MODIFIED_SINCE, LAST_MODIFIED};
use serde_json::Value;

use crate::config::{FEED_FETCH_TIMEOUT, VERIFICATION_STALENESS};
use crate::http::CLIENT;

/// Une course active telle que le SAE la publie. La source raisonne par course et non par véhicule :
/// un véhicule au terminus porte deux entrées, celle qu'il termine et celle qu'il entame.
#[derive(Clone, Debug)]
pub struct MonitoredJourney {
    /// Numéro de parc, extrait du `VehicleRef` — la clé partagée avec la source de vérité.
    pub vehicle_id: Id,
    pub trip_id: Id,
    pub route_id: Id,
    pub direction_id: i64,
    /// Quai où le SAE situe le véhicule, toujours desservi par la course annoncée.
    pub stop_id: Id,
    /// Rang de ce quai selon le SAE — pas toujours le `stop_sequence` du GTFS (cf. le métro).
    pub stop_order: i64,
    pub destination_stop_id: Id,
    /// Girouette du véhicule, abrégée comme sur l'afficheur (« HDV Sotteville »).
    pub destination_name: String,
    /// Instant du relevé, en secondes epoch.
    pub recorded_at: i64,
    pub position: Position,
    pub monitored: bool,
}

/// La course en cours de chaque véhicule, par numéro de parc.
pub type MonitoredJourneys = Map<Id, MonitoredJourney>;

/// Le flux SAE détaillé, une course par véhicule. Il ne sert pas à publier mais à vérifier : c'est la
/// seule source qui porte la girouette du véhicule.
///
/// Retient la dernière version connue du flux et sa date de publication. La source ne compresse pas ses
/// 190 Ko de JSON, mais elle date ses versions et répond 304 : une bonne partie des requêtes se règle
/// ainsi sans transférer un octet.
#[derive(Default)]
pub struct VehicleMonitoring {
    last_modified: Option<HeaderValue>,
    journeys: Vec<MonitoredJourney>,
}

impl VehicleMonitoring {
    /// Relève le flux. `None` en cas d'échec : l'appelant garde l'instantané précédent.
    pub async fn load(&mut self, url: &str) -> Option<MonitoredJourneys> {
        println!("➔ Fetching vehicle monitoring.");
        match self.refresh(url).await {
            Ok(()) => {
                let current = select_current_journeys(&self.journeys, now_seconds());
                println!("✓ Loaded {} monitored journeys.", current.len());
                Some(current)
            }
            Err(cause) => {
                eprintln!("✘ Failed to update vehicle monitoring! {cause:#}");
                None
            }
        }
    }

    async fn refresh(&mut self, url: &str) -> Result<()> {
        // L'ETag de la source vaut « * », qui satisferait n'importe quel If-None-Match et figerait le
        // flux : seule la date de publication est exploitable.
        let mut request = CLIENT.get(url).timeout(FEED_FETCH_TIMEOUT);
        if let Some(last_modified) = &self.last_modified {
            request = request.header(IF_MODIFIED_SINCE, last_modified);
        }
        let response = request.send().await?;

        if response.status() == StatusCode::NOT_MODIFIED && self.last_modified.is_some() {
            return Ok(());
        }
        if !response.status().is_success() || response.status() == StatusCode::NO_CONTENT {
            bail!("HTTP {}", response.status().as_u16());
        }

        let last_modified = response.headers().get(LAST_MODIFIED).cloned();
        self.journeys = read_journeys(&response.bytes().await?)?;
        self.last_modified = last_modified;
        Ok(())
    }
}

pub fn read_journeys(json: &[u8]) -> Result<Vec<MonitoredJourney>> {
    let records: Vec<Value> = serde_json::from_slice(json).context("not a list of journeys")?;
    Ok(records.iter().filter_map(to_journey).collect())
}

/// Ne garde qu'une course par véhicule : la plus fraîchement relevée. À fraîcheur égale — deux courses
/// relevées dans la même seconde au terminus —, on préfère celle que le SAE dit suivre, puis celle qui
/// est la moins avancée, c'est-à-dire celle qui commence.
///
/// Les relevés périmés sont écartés à chaque relevé, y compris quand la source a répondu 304 : une
/// version qui cesse d'être republiée doit finir par cesser d'être diffusée. La source élague déjà les
/// siens au bout d'un quart d'heure environ ; le garde-fou vaut surtout pour le jour où elle se met à
/// traîner des courses terminées.
pub fn select_current_journeys(journeys: &[MonitoredJourney], now_seconds: i64) -> MonitoredJourneys {
    let mut current = MonitoredJourneys::default();
    for journey in journeys.iter().filter(|journey| now_seconds - journey.recorded_at <= VERIFICATION_STALENESS) {
        if current.get(&journey.vehicle_id).is_none_or(|previous| outranks(journey, previous)) {
            current.insert(journey.vehicle_id.clone(), journey.clone());
        }
    }
    current
}

fn outranks(journey: &MonitoredJourney, previous: &MonitoredJourney) -> bool {
    if journey.recorded_at != previous.recorded_at {
        return journey.recorded_at > previous.recorded_at;
    }
    if journey.monitored != previous.monitored {
        return journey.monitored;
    }
    journey.stop_order < previous.stop_order
}

fn to_journey(record: &Value) -> Option<MonitoredJourney> {
    let text = |key: &str| record.get(key).and_then(Value::as_str).filter(|text| !text.is_empty());
    let integer = |key: &str| record.get(key).and_then(Value::as_i64);
    let float = |key: &str| record.get(key).and_then(Value::as_f64).map(|value| value as f32);

    // « TCAR:Vehicle::3121:LOC » → « 3121 », le numéro de parc que publie aussi la source de vérité.
    let vehicle_id = text("VehicleRef")?.split(':').nth(3).filter(|id| !id.is_empty())?;
    Some(MonitoredJourney {
        vehicle_id: vehicle_id.into(),
        trip_id: format!("TCAR:{}", text("VJourneyRef")?).into(),
        route_id: format!("TCAR:{}", text("LineRef")?).into(),
        // Le SAE numérote ses sens à partir de 1, le GTFS à partir de 0.
        direction_id: integer("Direction").unwrap_or(1) - 1,
        stop_id: format!("TCAR:{}", text("StopPointRef")?).into(),
        stop_order: integer("StopPointOrder").unwrap_or(0),
        destination_stop_id: text("DestinationRef").map(|id| format!("TCAR:{id}")).unwrap_or_default().into(),
        destination_name: text("DestinationName").unwrap_or_default().to_owned(),
        // Une date locale sans fuseau (« 2026-09-05T07:56:53 ») : la lire brute la décalerait de l'offset parisien.
        recorded_at: parse_date_time(text("RecordedAtTime")?)?,
        position: Position {
            latitude: Some(float("Latitude")?),
            longitude: Some(float("Longitude")?),
            bearing: Some(float("Bearing").unwrap_or(0.0)),
            ..Default::default()
        },
        monitored: record.get("IsMonitored") == Some(&Value::Bool(true)),
    })
}

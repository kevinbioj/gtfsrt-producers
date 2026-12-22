use anyhow::{Context, Result};
use gtfsrt_common::gtfs_rt::{FeedMessage, TripDescriptor, TripUpdate, VehicleDescriptor, VehiclePosition};
use gtfsrt_disruptions::utils::collections::Map;
use prost::Message;
use rustc_hash::FxHashMap;

use super::relayed_block_locks::RelayedBlockLocks;
use crate::config::{FEED_FETCH_TIMEOUT, VEHICLE_STALENESS};
use crate::http::fetch_bytes;

#[derive(Debug)]
pub struct RelayedNetwork {
    pub provider: &'static str,
    pub trip_updates_url: &'static str,
    pub vehicle_positions_url: &'static str,
    /// Le champ du descripteur de véhicule qui porte le numéro de parc.
    pub vehicle_number: VehicleNumberField,
    /// Vrai pour verrouiller chaque véhicule sur sa voiture (`block_id`) : la source qui lui prête la
    /// course d'une autre n'est crue qu'après confirmation (cf. `RelayedBlockLocks`).
    pub lock_blocks: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VehicleNumberField {
    Id,
    Label,
}

/// Les trip updates d'un réseau relayé, identifiants préfixés comme ceux du GTFS.
pub struct RelayedTripUpdates {
    pub network: &'static str,
    pub trip_updates: Vec<TripUpdate>,
}

/// Ce que le relais demande au GTFS publié.
pub trait RelayContext {
    /// Le quai du GTFS qu'un `stop_id` de la source désigne pour la course du véhicule, les arrêts
    /// fusionnés ou éclatés y étant remplacés.
    fn canonical_stop_id(&self, stop_id: &str, trip: Option<&TripDescriptor>, stop_sequence: Option<i64>) -> String;
    /// Le `start_time` théorique d'une course du GTFS, pour les positions (cf. `start_time_of`).
    fn start_time_of(&self, trip_id: &str) -> Option<String>;
    /// La voiture (`block_id`) d'une course du GTFS, pour le verrou de voiture.
    fn block_of(&self, trip_id: &str) -> Option<String>;
}

/// Relaie le temps réel des réseaux voisins (cf. `RELAYED_NETWORKS`). Chaque relevé remplace le
/// précédent, flux par flux : un échec ponctuel laisse en place ce qu'on savait, et les positions qui
/// vieillissent sortent d'elles-mêmes du feed à la lecture.
///
/// Les positions sortent telles quelles, hormis la course qu'écarte le verrou de voiture des réseaux qui
/// en ont un (cf. `RelayedBlockLocks`). Les trip updates, eux, passent ensuite par le même traitement
/// que ceux de TCAR — journée de service, annulations, arrêts supprimés — qui les remanie en place :
/// c'est pourquoi on garde le flux brut, et qu'on en redonne une copie neuve à chaque lecture. Une
/// annulation levée entre-temps ne doit rien avoir effacé de ce que la source annonçait.
pub struct RelayedNetworks {
    networks: &'static [RelayedNetwork],
    trip_feeds: FxHashMap<&'static str, Vec<u8>>,
    vehicle_positions: FxHashMap<&'static str, Map<String, VehiclePosition>>,
    block_locks: FxHashMap<&'static str, RelayedBlockLocks>,
}

impl RelayedNetworks {
    pub fn new(networks: &'static [RelayedNetwork]) -> Self {
        let locked = networks.iter().filter(|network| network.lock_blocks);
        Self {
            networks,
            trip_feeds: FxHashMap::default(),
            vehicle_positions: FxHashMap::default(),
            block_locks: locked.map(|network| (network.provider, RelayedBlockLocks::default())).collect(),
        }
    }

    /// Retient un relevé des positions ; `None`, un échec, laisse en place ce qu'on savait.
    pub fn receive_vehicle_positions(
        &mut self,
        network: &RelayedNetwork,
        feed: Option<FeedMessage>,
        context: &impl RelayContext,
        now_seconds: i64,
    ) {
        let provider = network.provider;
        if let Some(feed) = feed {
            let mut positions = relay_vehicle_positions(network, feed, context);
            if let Some(locks) = self.block_locks.get_mut(provider) {
                locks.apply(positions.values_mut(), |trip_id| context.block_of(trip_id), now_seconds);
            }
            self.vehicle_positions.insert(provider, positions);
        }

        println!("✓ {provider}: {} vehicle positions.", self.vehicle_positions.get(provider).map_or(0, Map::len));
    }

    /// Retient un relevé des trip updates, encore encodé (cf. [`fetch_trip_updates`]).
    pub fn receive_trip_updates(&mut self, network: &RelayedNetwork, feed: Vec<u8>) {
        self.trip_feeds.insert(network.provider, feed);
    }

    /// Les trip updates de chaque réseau relayé, dans une copie que l'appelant peut remanier.
    pub fn trip_updates(&self) -> Vec<RelayedTripUpdates> {
        self.networks
            .iter()
            .filter_map(|network| {
                let feed = FeedMessage::decode(&**self.trip_feeds.get(network.provider)?).ok()?;

                // Le véhicule qu'on a tenu à l'écart d'une course n'y est pas davantage nommé ici.
                let mut trip_updates = relay_trip_updates(network, feed);
                if let Some(locks) = self.block_locks.get(network.provider) {
                    for trip_update in &mut trip_updates {
                        let trip_id = trip_update.trip.as_ref().and_then(|trip| trip.trip_id.as_deref()).unwrap_or("");
                        let vehicle_id = trip_update.vehicle.as_ref().and_then(|vehicle| vehicle.id.as_deref());
                        if vehicle_id.is_some_and(|vehicle_id| locks.rejects(vehicle_id, trip_id)) {
                            trip_update.vehicle = None;
                        }
                    }
                }

                Some(RelayedTripUpdates { network: network.provider, trip_updates })
            })
            .collect()
    }

    /// Les positions de tous les réseaux relayés, hormis celles que la source a cessé de réhorodater.
    pub fn vehicle_positions(&self, now_seconds: i64) -> impl Iterator<Item = (&String, &VehiclePosition)> {
        self.networks
            .iter()
            .filter_map(|network| self.vehicle_positions.get(network.provider))
            .flatten()
            .filter(move |(_, vehicle)| now_seconds - vehicle.timestamp.unwrap_or(0) as i64 <= VEHICLE_STALENESS)
    }
}

// ---

/// Relève les positions d'un réseau. `None` si le flux ne répond pas, ou ne se lit pas.
pub async fn fetch_vehicle_positions(network: &RelayedNetwork) -> Option<FeedMessage> {
    let feed = load_feed(network.vehicle_positions_url).await;
    log_failure(network, "vehicle positions", feed).map(|(_, message)| message)
}

/// Relève les trip updates d'un réseau, laissés encodés : chaque lecture en veut une copie neuve.
pub async fn fetch_trip_updates(network: &RelayedNetwork) -> Option<Vec<u8>> {
    let feed = load_feed(network.trip_updates_url).await;
    log_failure(network, "trip updates", feed).map(|(bytes, _)| bytes)
}

async fn load_feed(url: &str) -> Result<(Vec<u8>, FeedMessage)> {
    let bytes = fetch_bytes(url, FEED_FETCH_TIMEOUT).await?;
    let message = FeedMessage::decode(&*bytes).context("unreadable feed")?;
    Ok((bytes, message))
}

fn log_failure<T>(network: &RelayedNetwork, label: &str, feed: Result<T>) -> Option<T> {
    feed.inspect_err(|cause| eprintln!("✘ {} {label} poll error: {cause:#}", network.provider)).ok()
}

/// L'identifiant, préfixé du réseau quand la source l'omet (« 307 » → « TNI:307 »).
fn with_prefix(provider: &str, id: &str) -> String {
    let prefixed = id.strip_prefix(provider).is_some_and(|rest| rest.starts_with(':'));
    if prefixed { id.to_owned() } else { format!("{provider}:{id}") }
}

/// Le numéro de parc du véhicule, lu dans le champ que déclare le réseau et débarrassé du préfixe que
/// certaines sources y collent (« TAE802 » → « 802 ») : c'est le réseau qui préfixe, à la publication,
/// comme pour TCAR. `None` quand la source ne le donne pas.
fn vehicle_number(network: &RelayedNetwork, descriptor: Option<&VehicleDescriptor>) -> Option<String> {
    let descriptor = descriptor?;
    let raw = match network.vehicle_number {
        VehicleNumberField::Id => descriptor.id.as_deref(),
        VehicleNumberField::Label => descriptor.label.as_deref(),
    };
    let raw = raw.filter(|raw| !raw.is_empty())?;
    let number = raw.strip_prefix(network.provider).map_or(raw, |rest| rest.strip_prefix(':').unwrap_or(rest));
    Some(number.to_owned())
}

/// Préfixe un identifiant renseigné, en place.
fn prefix(provider: &str, id: &mut Option<String>) {
    if let Some(id) = id.as_mut().filter(|id| !id.is_empty()) {
        *id = with_prefix(provider, id);
    }
}

/// Préfixe la course et la ligne du descripteur.
fn prefix_trip(provider: &str, trip: &mut TripDescriptor) {
    prefix(provider, &mut trip.trip_id);
    prefix(provider, &mut trip.route_id);
}

/// Le descripteur publié : le seul numéro de parc, sous son réseau.
fn published_vehicle(provider: &str, number: &str) -> VehicleDescriptor {
    VehicleDescriptor { id: Some(format!("{provider}:{number}")), ..Default::default() }
}

fn relay_trip_updates(network: &RelayedNetwork, feed: FeedMessage) -> Vec<TripUpdate> {
    let provider = network.provider;
    let mut relayed = Vec::with_capacity(feed.entity.len());

    for mut trip_update in feed.entity.into_iter().filter_map(|entity| entity.trip_update) {
        let Some(trip) = &mut trip_update.trip else { continue };
        if trip.trip_id.as_deref().unwrap_or("").is_empty() {
            continue;
        }

        prefix_trip(provider, trip);
        for stop_time_update in &mut trip_update.stop_time_update {
            prefix(provider, &mut stop_time_update.stop_id);
        }

        // Seul le numéro de parc survit, sous la forme qu'il prend dans les positions.
        trip_update.vehicle =
            vehicle_number(network, trip_update.vehicle.as_ref()).map(|number| published_vehicle(provider, &number));

        relayed.push(trip_update);
    }

    relayed
}

fn relay_vehicle_positions(
    network: &RelayedNetwork,
    feed: FeedMessage,
    context: &impl RelayContext,
) -> Map<String, VehiclePosition> {
    let provider = network.provider;
    let mut relayed = Map::default();

    for mut vehicle in feed.entity.into_iter().filter_map(|entity| entity.vehicle) {
        let Some(number) = vehicle_number(network, vehicle.vehicle.as_ref()) else { continue };
        if vehicle.position.is_none() {
            continue;
        }

        if let Some(trip) = &mut vehicle.trip {
            prefix_trip(provider, trip);
            let start_time = trip.trip_id.as_deref().and_then(|trip_id| context.start_time_of(trip_id));
            if start_time.is_some() {
                trip.start_time = start_time;
            }
        }
        if let Some(stop_id) = vehicle.stop_id.as_deref().filter(|stop_id| !stop_id.is_empty()) {
            // Un rang que la source tait vaut 0, sa valeur par défaut.
            let sequence = Some(vehicle.current_stop_sequence.unwrap_or(0).into());
            let stop_id = with_prefix(provider, stop_id);
            vehicle.stop_id = Some(context.canonical_stop_id(&stop_id, vehicle.trip.as_ref(), sequence));
        }
        vehicle.vehicle = Some(published_vehicle(provider, &number));

        relayed.insert(format!("VM:{provider}:{number}"), vehicle);
    }

    relayed
}

//! Les endpoints publics : le feed entier, et chacune de ses parties.
use std::borrow::Cow;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, Response, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use gtfsrt_common::feed::Format;
use gtfsrt_common::rate_limit::limited;
use gtfsrt_disruptions::utils::time::now_seconds;

use crate::app::App;
use crate::equipments::{EquipmentStatuses, equipment_statuses};
use crate::gtfs_rt::create_feed::{Entity, respond};
use crate::network::HOME_NETWORK;
use crate::producer::{ALL_NETWORKS, Producer};

/// Les endpoints publics, sous leur limiteur.
///
/// Le limiteur ne couvre que les endpoints publics. L'interface d'administration est protégée par son
/// authentification, et son usage normal — la page, deux appels d'API, un enregistrement — dépasserait
/// d'emblée un quota taillé pour des consommateurs de feed. Sa clé est de surcroît l'en-tête que pose
/// Cloudflare : en accès direct, tous les clients la partageraient.
pub fn public_routes(app: Arc<App>) -> Router {
    use Format::Protobuf;
    let router = Router::new()
        .route("/", get(feed))
        .route("/vehicle-positions", get(|app, request| vehicle_positions(app, Protobuf, request)))
        .route("/vehicle-positions.json", get(|app, request| vehicle_positions(app, Format::Json, request)))
        .route("/trip-updates", get(|app, request| trip_updates(app, Protobuf, request)))
        .route("/trip-updates.json", get(|app, request| trip_updates(app, Format::Json, request)))
        .route("/service-alerts", get(|app, request| service_alerts(app, Protobuf, request)))
        .route("/service-alerts.json", get(|app, request| service_alerts(app, Format::Json, request)))
        .route("/equipments.json", get(equipments))
        .with_state(app)
        .fallback(async || (StatusCode::NOT_FOUND, "404 Not Found"));
    limited(router)
}

type Demand = (Method, HeaderMap, Query<Vec<(String, String)>>);

fn parameter<'a>(query: &'a [(String, String)], name: &str) -> Option<&'a str> {
    query.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
}

/// Un interrupteur de la requête : `1` l'allume, `0` l'éteint. Absent — ou toute autre valeur —, il
/// garde sa position par défaut.
fn flag(query: &[(String, String)], name: &str, fallback: bool) -> bool {
    match parameter(query, name) {
        Some("1") => true,
        Some("0") => false,
        _ => fallback,
    }
}

/// Les réseaux que la requête demande, un interrupteur chacun à son nom en minuscules : `tcar`, `tae`,
/// `tni`. Seul TCAR est allumé par défaut. Ce choix vaut pour tout ce que le feed publie — positions,
/// trip updates, modifications et infos trafic.
fn requested_networks(query: &[(String, String)]) -> Vec<&'static str> {
    let requested = |network: &&&str| flag(query, &network.to_lowercase(), **network == HOME_NETWORK);
    ALL_NETWORKS.iter().filter(requested).copied().collect()
}

fn trip_update_entities<'a>(producer: &'a Producer, networks: &'a [&str]) -> impl Iterator<Item = Entity<'a>> {
    let trip_updates = producer.published_trip_updates(networks);
    trip_updates.filter_map(|(id, trip_update)| Entity::trip_update(id, trip_update))
}

/// Les modifications, et ce qu'elles citent : tracés et arrêts provisoires.
fn detour_entities<'a>(producer: &'a Producer, networks: &[&str]) -> impl Iterator<Item = Entity<'a>> {
    let entities = producer.disruptions.published_entities(networks).into_iter();
    entities.map(|entity| Entity::Assembled(Cow::Borrowed(entity)))
}

fn alert_entities<'a>(producer: &Producer, networks: &[&str]) -> impl Iterator<Item = Entity<'a>> {
    producer.disruptions.published_alerts(networks).into_iter().map(|entity| Entity::Assembled(Cow::Owned(entity)))
}

async fn vehicle_positions(
    State(app): State<Arc<App>>,
    format: Format,
    (method, headers, Query(query)): Demand,
) -> Response<Body> {
    let networks = requested_networks(&query);
    let mut producer = app.producer();
    let positions = producer.published_positions(&networks);
    let modified_at = producer.positions_modified_at(&positions, &networks);
    drop(producer);
    respond(&method, &headers, format, modified_at, || {
        positions.into_iter().map(|(id, position)| Entity::Vehicle(id, position)).collect()
    })
}

async fn trip_updates(
    State(app): State<Arc<App>>,
    format: Format,
    (method, headers, Query(query)): Demand,
) -> Response<Body> {
    let networks = requested_networks(&query);
    let producer = app.producer();
    let modified_at = producer.modified_at("trip-updates", &networks);
    respond(&method, &headers, format, modified_at, || {
        trip_update_entities(&producer, &networks).chain(detour_entities(&producer, &networks)).collect()
    })
}

async fn service_alerts(
    State(app): State<Arc<App>>,
    format: Format,
    (method, headers, Query(query)): Demand,
) -> Response<Body> {
    let networks = requested_networks(&query);
    let producer = app.producer();
    let modified_at = producer.modified_at("service-alerts", &networks);
    respond(&method, &headers, format, modified_at, || alert_entities(&producer, &networks).collect())
}

async fn equipments(State(app): State<Arc<App>>) -> Json<EquipmentStatuses> {
    Json(equipment_statuses(&app.producer().disruptions.alerts, now_seconds()))
}

/// Tout le feed d'un tenant, en protobuf, ou en JSON avec `?format=json`.
async fn feed(State(app): State<Arc<App>>, (method, headers, Query(query)): Demand) -> Response<Body> {
    let networks = requested_networks(&query);
    let format = if parameter(&query, "format") == Some("json") { Format::Json } else { Format::Protobuf };
    let mut producer = app.producer();
    let positions = producer.published_positions(&networks);
    let modified_at = producer
        .positions_modified_at(&positions, &networks)
        .max(producer.modified_at("trip-updates", &networks))
        .max(producer.modified_at("service-alerts", &networks));
    respond(&method, &headers, format, modified_at, || {
        trip_update_entities(&producer, &networks)
            .chain(positions.into_iter().map(|(id, position)| Entity::Vehicle(id, position)))
            .chain(detour_entities(&producer, &networks))
            .chain(alert_entities(&producer, &networks))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_home_network_is_published_by_default() {
        let query = |text: &[(&str, &str)]| -> Vec<(String, String)> {
            text.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect()
        };
        assert_eq!(requested_networks(&query(&[])), ["TCAR"]);
        assert_eq!(requested_networks(&query(&[("tae", "1"), ("tcar", "0"), ("tni", "oui")])), ["TAE"]);
    }
}

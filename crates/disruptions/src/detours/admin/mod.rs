//! L'interface de gestion des perturbations, et l'API qu'elle consomme.
mod alerts;
mod departures;
mod input;
mod modifications;
mod stops;
mod ui;

use std::cmp::Ordering;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use rustc_hash::FxHashMap;
use serde::Serialize;
use serde_json::{Value, json};

use crate::gtfs_rt::static_gtfs::{RoutePattern, StaticGtfs};
use crate::network::local_id;
use crate::utils::collate::by_number;
use crate::{App, Disruptions, Host};

pub const DEFAULT_COLOR: &str = "#5B626A";
pub const DEFAULT_TEXT_COLOR: &str = "#FFFFFF";

/// Une saisie tient largement en dessous : un tracé dessiné compte quelques milliers de points.
const BODY_LIMIT: usize = 16 * 1024 * 1024;

/// L'interface de gestion des modifications, et l'API qu'elle consomme. Trois sections : les infos
/// trafic — ce qu'on en republie, ce qu'elles suppriment et activent —, les modifications elles-mêmes —
/// les déviations —, et la base des arrêts provisoires. `sections` porte les routes de celles que le générateur
/// y ajoute, sous `/admin/api`.
///
/// Le sous-routeur est monté sous `/admin` et s'ouvre par son authentification : tout ce qui suit est
/// en accès restreint, y compris l'interface elle-même — elle porte les textes des infos trafic et la
/// géographie du réseau, rien de secret, mais rien qui ait à traîner non plus.
pub fn admin_routes<H: Host>(
    app: Arc<App<H>>,
    username: String,
    password: String,
    sections: Router<Arc<App<H>>>,
) -> Router {
    let name = app.producer().disruptions().settings.name;
    let access = Arc::new(Access {
        credentials: format!("{username}:{password}"),
        challenge: format!("Basic realm=\"Administration {name}\""),
    });
    Router::new()
        .route("/admin/api/site", get(site::<H>))
        .route("/admin/api/status", get(status::<H>))
        .route("/admin/api/modifications", get(modifications::list::<H>).post(modifications::create::<H>))
        .route(
            "/admin/api/modifications/{uid}",
            get(modifications::read::<H>).put(modifications::save::<H>).delete(modifications::remove::<H>),
        )
        .route("/admin/api/modifications/{uid}/manual", put(modifications::set_manual::<H>))
        .route("/admin/api/modifications/{uid}/departures", get(modifications::departures::<H>))
        .route("/admin/api/bulk", post(modifications::bulk::<H>))
        .route("/admin/api/labels", get(modifications::labels::<H>).post(modifications::create_label::<H>))
        .route("/admin/api/labels/{label_id}/modifications", put(modifications::assign_label::<H>))
        .route("/admin/api/trip-count", get(modifications::trip_count::<H>))
        .route("/admin/api/routes", get(modifications::routes::<H>))
        .route("/admin/api/alerts", get(alerts::list::<H>).post(alerts::create::<H>))
        .route(
            "/admin/api/alerts/{alert_number}",
            get(alerts::read::<H>).put(alerts::save::<H>).delete(alerts::remove::<H>),
        )
        .route("/admin/api/alerts/{alert_number}/checked", put(alerts::set_checked::<H>))
        .route("/admin/api/alerts/{alert_number}/hidden", put(alerts::set_hidden::<H>))
        .route("/admin/api/alerts/{alert_number}/departures", get(alerts::departures::<H>))
        .route("/admin/api/stops", get(stops::search::<H>))
        .route("/admin/api/stops/all", get(stops::all::<H>))
        .route("/admin/api/provisional-stops", get(stops::provisional::<H>).post(stops::create::<H>))
        .route("/admin/api/provisional-stops/{stop_id}", put(stops::save::<H>).delete(stops::remove::<H>))
        .route("/admin/api/stop-references", get(stops::references::<H>))
        .route("/admin/api/route", post(stops::route_leg::<H>))
        .merge(sections)
        .route("/admin/api/{*rest}", get(async || unknown_route()))
        // L'interface elle-même : ses fichiers, puis sa page pour toute autre adresse — c'est elle qui route.
        .route("/admin/logo", get(ui::logo::<H>))
        .route("/admin/assets/{*path}", get(ui::asset::<H>))
        .route("/admin", get(ui::page::<H>))
        .route("/admin/", get(ui::page::<H>))
        .route("/admin/{*rest}", get(ui::page::<H>))
        .method_not_allowed_fallback(async || unknown_route())
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(from_fn_with_state(access, authenticate))
        .with_state(app)
}

fn unknown_route() -> Refusal {
    Refusal::missing("Route inconnue.")
}

/// Ce que l'administration demande au navigateur, et ce qu'elle en attend (« nom:mot de passe »).
struct Access {
    credentials: String,
    challenge: String,
}

/// N'ouvre qu'à qui donne le nom et le mot de passe attendus (« nom:mot de passe »).
async fn authenticate(State(access): State<Arc<Access>>, headers: HeaderMap, request: Request, next: Next) -> Response {
    let given = headers.get(header::AUTHORIZATION).and_then(|value| {
        let (scheme, token) = value.to_str().ok()?.trim().split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("basic") {
            return None;
        }
        BASE64_STANDARD.decode(token.trim()).ok()
    });
    if given.is_some_and(|given| same_bytes(&given, access.credentials.as_bytes())) {
        return next.run(request).await;
    }
    let challenge = [(header::WWW_AUTHENTICATE, access.challenge.clone())];
    (StatusCode::UNAUTHORIZED, challenge, "Unauthorized").into_response()
}

/// Compare sans s'arrêter à la première différence : le temps de réponse ne dit rien du mot de passe.
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |difference, (a, b)| difference | (a ^ b)) == 0
}

// --- Réponses

/// Ce qu'on refuse, et pourquoi : la phrase s'affiche telle quelle dans l'interface.
pub struct Refusal(pub StatusCode, pub String);

pub type Reply<T = Json<Value>> = Result<T, Refusal>;

impl Refusal {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }

    pub fn missing(message: impl Into<String>) -> Self {
        Self(StatusCode::NOT_FOUND, message.into())
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self(StatusCode::CONFLICT, message.into())
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let Self(status, message) = self;
        (status, Json(json!({ "code": status.as_u16(), "message": message }))).into_response()
    }
}

impl From<anyhow::Error> for Refusal {
    fn from(cause: anyhow::Error) -> Self {
        eprintln!("✘ Administration: request failed. {cause:#}");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "Erreur interne : le journal du serveur en dit plus.".into())
    }
}

/// Une saisie refusée.
impl From<String> for Refusal {
    fn from(message: String) -> Self {
        Self::invalid(message)
    }
}

pub fn done(message: impl Into<String>) -> Json<Value> {
    Json(json!({ "code": 200, "message": message.into() }))
}

// --- Requêtes

pub type Params = Query<FxHashMap<String, String>>;
pub type Object = serde_json::Map<String, Value>;

/// Le corps d'une requête, s'il est un objet JSON.
pub fn read_object(body: &Bytes) -> Reply<Object> {
    match serde_json::from_slice(body) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(Refusal::invalid("Corps de requête attendu : un objet.")),
        Err(_) => Err(Refusal::invalid("Corps de requête illisible.")),
    }
}

pub fn read_flag(payload: &Object, name: &str) -> Reply<bool> {
    let flag = payload.get(name).and_then(Value::as_bool);
    flag.ok_or_else(|| Refusal::invalid(format!("Booléen « {name} » attendu.")))
}

/// Le sens que nomme l'adresse, s'il est un nombre.
pub fn direction_param(params: &Params) -> Option<i64> {
    params.get("directionId").and_then(|value| value.trim().parse().ok())
}

/// La date « AAAA-MM-JJ » que nomme l'adresse, s'il y en a une.
pub fn date_param(params: &Params) -> Reply<Option<&str>> {
    let date = params.get("date").map(String::as_str);
    if date.is_some_and(|date| !is_date(date)) {
        return Err(Refusal::invalid("Date « AAAA-MM-JJ » attendue."));
    }
    Ok(date)
}

fn is_date(text: &str) -> bool {
    text.len() == 10
        && text
            .bytes()
            .enumerate()
            .all(|(rank, byte)| if matches!(rank, 4 | 7) { byte == b'-' } else { byte.is_ascii_digit() })
}

// --- Réseau

/// De quoi habiller l'interface, commune à tous les générateurs.
async fn site<H: Host>(State(app): State<Arc<App<H>>>) -> Json<Value> {
    let producer = app.producer();
    let Disruptions { settings, gtfs, .. } = producer.disruptions();
    Json(json!({
        "name": settings.name,
        // Le réseau de tous les identifiants, ou `null` quand ils le portent en préfixe (cf. `Networks`).
        "network": gtfs.networks.single(),
        "center": settings.center,
        "sections": settings.sections,
    }))
}

// --- État

/// De quoi remplir la barre latérale : l'état des flux, et ce que compte chaque section.
async fn status<H: Host>(State(app): State<Arc<App<H>>>) -> Json<Value> {
    let producer = app.producer();
    let [service_alerts, trip_modifications, trip_updates] = producer.feed_clocks();
    let alerts = &producer.disruptions().modification_index.alerts;
    // Une info trafic créée à la main n'a rien à vérifier : tout en est saisi.
    let unchecked =
        |number: &str, custom: bool| !custom && producer.disruptions().store.alert_settings(number).checked.is_none();
    let mut counts = json!({
        "alerts": alerts.len(),
        "uncheckedAlerts": alerts.values().filter(|alert| unchecked(&alert.alert_number, alert.custom)).count(),
        "modifications": producer.disruptions().modification_index.modifications.len(),
        "provisionalStops": producer.disruptions().store.provisional_stops.len(),
    });
    for (section, count) in producer.counts() {
        counts[section] = json!(count);
    }
    Json(json!({
        "feeds": {
            "serviceAlerts": service_alerts,
            "tripModifications": trip_modifications,
            "tripUpdates": trip_updates,
        },
        "gtfsImportedAt": producer.disruptions().gtfs_imported_at(),
        "counts": counts,
        "roadRouting": app.road_graph.available,
    }))
}

// --- Ce que plusieurs sections affichent

/// Une ligne telle que l'interface l'affiche.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Line<'a> {
    pub route_id: &'a str,
    pub line: &'a str,
    pub color: &'a str,
    pub text_color: &'a str,
}

pub fn line_of<'a>(gtfs: &'a StaticGtfs, route_id: &'a str) -> Line<'a> {
    let colors = gtfs.route_colors.get(route_id);
    Line {
        route_id,
        line: line_name(gtfs, route_id),
        color: colors.map_or(DEFAULT_COLOR, |colors| &colors.color),
        text_color: colors.map_or(DEFAULT_TEXT_COLOR, |colors| &colors.text_color),
    }
}

/// Le nom commercial d'une ligne (« F7 », « Métro »), ou à défaut le bout de son identifiant.
pub fn line_name<'a>(gtfs: &'a StaticGtfs, route_id: &'a str) -> &'a str {
    gtfs.route_names.get(route_id).map_or(local_id(route_id), String::as_str)
}

/// Dans l'ordre où le réseau présente ses lignes (`route_sort_order`), les trois réseaux entremêlés
/// comme dans le GTFS. Une ligne sans rang vient après, par nom — les nombres comparés comme tels.
pub fn compare_lines(gtfs: &StaticGtfs, a: &str, b: &str) -> Ordering {
    let rank = |route_id: &str| gtfs.route_sort_orders.get(route_id).copied().unwrap_or(i64::MAX);
    rank(a).cmp(&rank(b)).then_with(|| by_number(line_name(gtfs, a), line_name(gtfs, b)))
}

/// Les destinations d'un sens, telles que le GTFS les affiche.
pub fn headsigns_of<'a>(gtfs: &'a StaticGtfs, route_id: &str, direction_id: i64) -> &'a [String] {
    let mut directions = gtfs.route_directions.get(route_id).into_iter().flatten();
    directions.find(|direction| direction.direction_id == direction_id).map_or(&[], |direction| &direction.headsigns)
}

/// Vrai si la ligne dessert ce sens.
pub fn has_direction(gtfs: &StaticGtfs, route_id: &str, direction_id: i64) -> bool {
    let mut directions = gtfs.route_directions.get(route_id).into_iter().flatten();
    directions.any(|direction| direction.direction_id == direction_id)
}

/// Les tracés d'une ligne et d'un sens, du plus long au plus court.
pub fn patterns_for<'a>(gtfs: &'a StaticGtfs, route_id: &str, direction_id: i64) -> &'a [RoutePattern] {
    let directions = gtfs.route_patterns.get(route_id);
    directions.and_then(|directions| directions.get(&direction_id)).map_or(&[], Vec::as_slice)
}

/// Le nom d'un quai, ou son code s'il a quitté le GTFS.
pub fn stop_name<'a>(gtfs: &'a StaticGtfs, stop_id: &'a str) -> &'a str {
    gtfs.stop_names.get(stop_id).map_or(stop_id, String::as_str)
}

/// Une voiture sans son réseau : « TCAR:01-03 » se lit « 01-03 ».
pub fn block_name(block_id: &str) -> &str {
    block_id.split_once(':').map_or(block_id, |(_, name)| name)
}

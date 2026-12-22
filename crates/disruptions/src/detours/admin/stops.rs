//! Les arrêts désignables, la base des arrêts provisoires, et l'accrochage d'un tracé aux rues.
use std::sync::Arc;

use anyhow::Context;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use rustc_hash::FxHashSet;
use serde_json::{Value, json};
use tokio::task::spawn_blocking;

use super::input::{parse_provisional_stop, read_point};
use super::{Object, Params, Refusal, Reply, headsigns_of, line_name, read_object};
use crate::config::{ROAD_ROUTING_MAX_EXPANSIONS, ROAD_SNAP_RADIUS};
use crate::detours::model::Modification;
use crate::gtfs_rt::stop_names::normalize_stop_name;
use crate::routing::road_graph::RoadGraphHandle;
use crate::routing::route_on_road::{RoadRouteFailure, RoutingOptions, route_on_road};
use crate::utils::collate::by_name;
use crate::utils::collections::Map;
use crate::utils::geometry::Coordinates;
use crate::utils::polyline::round;
use crate::utils::time::now_seconds;
use crate::{App, Disruptions, Host};

/// Nombre de quais que la recherche d'arrêts renvoie au plus. Un libellé court — « gare » — en touche
/// des dizaines, et la liste cesse d'être lisible bien avant d'être longue.
const STOP_SEARCH_LIMIT: usize = 50;

/// Un objet et un champ de plus.
fn with_field(object: impl serde::Serialize, name: &str, value: impl Into<Value>) -> Value {
    let mut object = json!(object);
    object[name] = value.into();
    object
}

/// Les arrêts désignables, du GTFS comme de la base provisoire, dans une seule liste. C'est la même
/// chose du point de vue d'une déviation — un endroit où le véhicule s'arrête — et les séparer
/// obligerait à savoir d'avance dans laquelle des deux chercher.
///
/// La recherche passe par `normalize_stop_name` : on cherche « champ de mars » sans se soucier des
/// accents ni de la casse, comme le fait déjà le rapprochement des noms d'info trafic.
pub async fn search<H: Host>(State(app): State<Arc<App<H>>>, params: Params) -> Json<Vec<Value>> {
    let query = normalize_stop_name(params.get("q").map_or("", String::as_str));
    if query.encode_utf16().count() < 2 {
        return Json(Vec::new());
    }

    let producer = app.producer();
    let gtfs = &*producer.disruptions().gtfs;
    // Les arrêts provisoires passent devant : ils sont peu nombreux, et c'est précisément eux qu'on
    // cherche quand on en réemploie un.
    let provisional = producer.disruptions().store.provisional_stops.values();
    let provisional = provisional.filter(|stop| normalize_stop_name(&stop.fields.name).contains(&*query));
    let mut matches: Vec<Value> = provisional.map(|stop| with_field(stop, "provisional", true)).collect();

    let named = gtfs.stop_names.iter().filter(|(_, name)| normalize_stop_name(name).contains(&*query));
    // Un quai sans coordonnées ne se pose pas sur la carte : il n'a rien à faire dans la liste.
    let placed = named.filter_map(|(stop_id, name)| Some((stop_id, name, gtfs.stop_coordinates.get(stop_id)?)));
    let room = STOP_SEARCH_LIMIT.saturating_sub(matches.len());
    matches.extend(placed.take(room).map(|(stop_id, name, Coordinates { latitude, longitude })| {
        json!({
            "stopId": stop_id,
            "name": name,
            "latitude": latitude,
            "longitude": longitude,
            "provisional": false,
        })
    }));
    Json(matches)
}

/// Tous les arrêts désignables, du GTFS comme de la base provisoire, pour les poser sur la carte : un
/// arrêt de substitution se choisit alors d'un clic, là où il est. En tableaux plutôt qu'en objets —
/// le réseau compte quelques milliers de quais.
pub async fn all<H: Host>(State(app): State<Arc<App<H>>>) -> Json<Value> {
    let producer = app.producer();
    let gtfs = &*producer.disruptions().gtfs;
    let provisional = producer.disruptions().store.provisional_stops.values();
    let mut stops: Vec<(&str, &str, f64, f64, bool)> = provisional
        .map(|stop| (&*stop.stop_id, &*stop.fields.name, stop.fields.latitude, stop.fields.longitude, true))
        .collect();
    stops.extend(gtfs.stop_names.iter().filter_map(|(stop_id, name)| {
        let Coordinates { latitude, longitude } = gtfs.stop_coordinates.get(stop_id)?;
        Some((&**stop_id, name.as_str(), *latitude, *longitude, false))
    }));
    Json(json!(stops))
}

/// La base des arrêts provisoires, chacun avec les modifications qui le désignent. C'est ce qu'il
/// faut voir avant d'en renommer ou d'en déplacer un : le changement vaudra pour toutes, et un arrêt
/// que rien ne désigne plus est le seul qu'on puisse retirer sans rien toucher d'autre.
pub async fn provisional<H: Host>(State(app): State<Arc<App<H>>>) -> Json<Vec<Value>> {
    let producer = app.producer();
    let mut usages: Map<&str, Vec<Value>> = Map::default();
    for modification in producer.disruptions().store.modifications.values() {
        let stops = modification.segments.iter().flat_map(|segment| &segment.stops);
        let designated: FxHashSet<&str> = stops.map(|stop| stop.stop_id.as_str()).collect();
        for stop_id in designated {
            usages.entry(stop_id).or_default().push(describe_usage(modification, producer.disruptions()));
        }
    }

    let mut stops: Vec<_> = producer.disruptions().store.provisional_stops.values().collect();
    stops.sort_by(|a, b| by_name(&a.fields.name, &b.fields.name));
    let described = stops.into_iter().map(|stop| {
        let usages = usages.get(stop.stop_id.as_str()).cloned().unwrap_or_default();
        with_field(stop, "usages", usages)
    });
    Json(described.collect())
}

/// Une modification qui désigne un arrêt provisoire, telle que la liste des arrêts la cite.
fn describe_usage(modification: &Modification, disruptions: &Disruptions) -> Value {
    let Modification { uid, route_id, direction_id, .. } = modification;
    let resolved = disruptions.modification_index.modifications.get(uid);
    json!({
        "uid": uid,
        "line": line_name(&disruptions.gtfs, route_id),
        "directionId": direction_id,
        "headsigns": headsigns_of(&disruptions.gtfs, route_id, *direction_id),
        "label": resolved.and_then(|resolved| resolved.record.description.as_deref()),
        "open": resolved.is_some(),
    })
}

/// Ce parmi quoi se choisissent la zone tarifaire et la station parente d'un arrêt provisoire : les
/// zones du GTFS, et ses stations — en tableaux, il y en a un bon millier.
pub async fn references<H: Host>(State(app): State<Arc<App<H>>>) -> Json<Value> {
    let producer = app.producer();
    let gtfs = &*producer.disruptions().gtfs;
    let mut areas: Vec<(&String, &String)> = gtfs.fare_areas.iter().collect();
    areas.sort_by(|a, b| by_name(a.1, b.1));
    let mut stations: Vec<_> = gtfs.stations.iter().collect();
    stations.sort_by(|a, b| by_name(&a.1.name, &b.1.name));

    let area = |(area_id, name): (&String, &String)| json!({ "areaId": area_id, "name": name });
    let stations = stations.into_iter().map(|(station_id, station)| {
        let position = station.coordinates;
        let (latitude, longitude) = (position.map(|at| at.latitude), position.map(|at| at.longitude));
        json!([station_id, station.name, latitude, longitude])
    });
    Json(json!({
        "fareAreas": areas.into_iter().map(area).collect::<Vec<_>>(),
        "stations": stations.collect::<Vec<_>>(),
    }))
}

fn unknown_stop() -> Refusal {
    Refusal::missing("Arrêt provisoire inconnu.")
}

pub async fn create<H: Host>(State(app): State<Arc<App<H>>>, body: Bytes) -> Reply {
    let payload = read_object(&body)?;
    let mut producer = app.producer();
    let fields = parse_provisional_stop(&payload, None, &producer.disruptions().gtfs)?;
    let created = producer.disruptions_mut().store.create_provisional_stop(&fields, now_seconds())?;
    Ok(Json(json!(created)))
}

pub async fn save<H: Host>(State(app): State<Arc<App<H>>>, Path(stop_id): Path<String>, body: Bytes) -> Reply {
    let mut producer = app.producer();
    let current = producer.disruptions().store.provisional_stops.get(&stop_id).ok_or_else(unknown_stop)?;
    let payload: Object = read_object(&body)?;
    let fields = parse_provisional_stop(&payload, Some(current), &producer.disruptions().gtfs)?;
    if !producer.disruptions_mut().store.update_provisional_stop(&stop_id, &fields)? {
        return Err(unknown_stop());
    }

    // Ce que le feed publie de l'arrêt vient de changer : il doit suivre.
    producer.rebuild();
    Ok(Json(json!(producer.disruptions().store.provisional_stops.get(&stop_id))))
}

/// Retire un arrêt provisoire, et le retire au passage de toutes les déviations qui le désignent.
pub async fn remove<H: Host>(State(app): State<Arc<App<H>>>, Path(stop_id): Path<String>) -> Reply {
    let mut producer = app.producer();
    let withdrawn =
        producer.disruptions_mut().store.delete_provisional_stop(&stop_id, now_seconds())?.ok_or_else(unknown_stop)?;
    // Des déviations publiées viennent de perdre un arrêt de substitution : le feed doit suivre.
    if withdrawn > 0 {
        producer.rebuild();
    }
    Ok(Json(json!({ "code": 200, "message": "Arrêt provisoire supprimé.", "withdrawn": withdrawn })))
}

/// Une jambe de tracé, accrochée aux rues : deux points cliqués, et l'itinéraire routier qui les
/// joint.
///
/// Une jambe par appel, et non le tracé entier : déplacer un point de passage ne remet en cause que
/// les deux jambes qui le touchent, et l'interface n'a alors qu'à redemander celles-là.
pub async fn route_leg<H: Host>(State(app): State<Arc<App<H>>>, body: Bytes) -> Reply {
    // Le graphe s'ouvre et se parcourt à l'écart : les relevés n'ont pas à l'attendre.
    let leg = spawn_blocking(move || compute_leg(&app.road_graph, &body)).await;
    leg.context("le calcul d'itinéraire s'est interrompu")?
}

fn compute_leg(road_graph: &RoadGraphHandle, body: &Bytes) -> Reply {
    // Le graphe s'ouvre à la première demande, et peut refuser de s'ouvrir : fichier tronqué par un
    // transfert, ou d'une version que ce code ne sait plus lire. On rend alors la raison telle
    // quelle — l'éditeur l'affiche sur la jambe, et elle dit quoi faire.
    let graph = road_graph
        .graph()
        .map_err(|cause| Refusal(StatusCode::INTERNAL_SERVER_ERROR, cause.to_string()))?
        .ok_or_else(|| {
            let message = "Graphe routier absent : le mode accrochage est indisponible.";
            Refusal(StatusCode::SERVICE_UNAVAILABLE, message.into())
        })?;

    let payload = read_object(body)?;
    let (Some(from), Some(to)) = (read_point(payload.get("from")), read_point(payload.get("to"))) else {
        return Err(Refusal::invalid("Deux points attendus, chacun en [latitude, longitude]."));
    };

    let options = RoutingOptions { snap_radius: ROAD_SNAP_RADIUS, max_expansions: ROAD_ROUTING_MAX_EXPANSIONS };
    let route = route_on_road(&graph, from, to, options).map_err(|failure| {
        let message = match failure {
            RoadRouteFailure::NoRoad => "Point trop éloigné d'une rue.",
            RoadRouteFailure::Unreachable => "Aucun itinéraire entre ces deux points.",
        };
        Refusal(StatusCode::UNPROCESSABLE_ENTITY, message.into())
    })?;

    // Les points partent en paires [latitude, longitude], comme le tracé d'un tronçon : l'interface
    // les recoud bout à bout sans rien convertir.
    let path: Vec<[f64; 2]> = route.path.iter().map(|point| [point.latitude, point.longitude]).collect();
    Ok(Json(json!({
        "path": path,
        "distance": round(route.distance * 1000.0),
        "fromOffset": round(route.from.offset * 1000.0),
        "toOffset": round(route.to.offset * 1000.0),
    })))
}

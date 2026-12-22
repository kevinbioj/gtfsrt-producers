//! Les modifications : ce que l'interface en montre, et ce qu'elle en change.
use std::cmp::Ordering;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use rustc_hash::FxHashSet;
use serde::Serialize;
use serde_json::{Value, json};

use super::alerts::{current_period, format_bound, last_end, next_period, window_suffix};
use super::departures::{
    TripSetView, departure_days, describe_trip_set, pattern_labels, scheduled_offsets, trips_per_weekday,
};
use super::input::{integer, length, numeric_ids, parse_input, quoted};
use super::{
    Line, Object, Params, Refusal, Reply, compare_lines, direction_param, done, headsigns_of, line_name, line_of,
    patterns_for, read_flag, read_object, stop_name,
};
use crate::detours::bounds::{DetourBounds, SegmentBounds, deduce_bounds, removes_stops, targets};
use crate::detours::build_entities::count_selectable_trips;
use crate::detours::model::{DetourSegment, DetourTerminus, DetourWaypoint, Modification};
use crate::detours::modifications::{AlertLink, ResolvedModification, collides};
use crate::gtfs_rt::alert_periods::has_ended;
use crate::gtfs_rt::static_gtfs::StaticGtfs;
use crate::utils::collate::by_letters_and_number;
use crate::utils::collections::{Id, Map, Set};
use crate::utils::geometry::Coordinates;
use crate::utils::polyline::encode_polyline;
use crate::utils::time::{local, now_seconds};
use crate::{App, Disruptions, Host};

/// Un nom d'étiquette se lit d'un coup d'œil dans une pastille.
const LABEL_MAX_LENGTH: usize = 40;

// --- Requêtes

fn unknown_modification() -> Refusal {
    Refusal::missing("Modification inconnue.")
}

/// La modification résolue que désigne `:uid`, ou `None`.
fn resolve<'a>(disruptions: &'a Disruptions, uid: &str) -> Reply<&'a ResolvedModification> {
    let uid: Option<i64> = uid.parse().ok();
    uid.and_then(|uid| disruptions.modification_index.modifications.get(&uid)).ok_or_else(unknown_modification)
}

/// Les modifications citées qui existent encore.
fn known_uids(disruptions: &Disruptions, payload: &Object) -> Vec<i64> {
    let mut uids = numeric_ids(payload.get("uids"));
    uids.retain(|uid| disruptions.modification_index.modifications.contains_key(uid));
    uids
}

/// Toutes les modifications, actives ou non : c'est l'interface qui les filtre.
pub async fn list<H: Host>(State(app): State<Arc<App<H>>>) -> Json<Value> {
    let producer = app.producer();
    let now = now_seconds();
    let modifications = producer.disruptions().modification_index.modifications.values();
    let mut modifications: Vec<Summary> =
        modifications.map(|modification| summarize(modification, producer.disruptions(), now)).collect();
    modifications.sort_by(|a, b| compare_rows(a, b, &producer.disruptions().gtfs));
    Json(json!({ "modifications": modifications }))
}

pub async fn read<H: Host>(State(app): State<Arc<App<H>>>, Path(uid): Path<String>) -> Reply {
    let producer = app.producer();
    Ok(Json(json!(detail(resolve(producer.disruptions(), &uid)?, producer.disruptions()))))
}

/// Crée une modification : sa ligne, son sens, ses tracés, sa description — et, si l'éditeur l'a déjà
/// fait dessiner, tout le reste d'un coup. Créée depuis une info trafic (`alert_numbers`), elle lui est
/// associée ; sinon, rien ne l'active encore.
pub async fn create<H: Host>(State(app): State<Arc<App<H>>>, body: Bytes) -> Reply {
    let mut payload = read_object(&body)?;
    let mut producer = app.producer();
    let gtfs = producer.disruptions().gtfs.clone();

    let route_id = payload.get("routeId").and_then(Value::as_str);
    let known = route_id.and_then(|route_id| gtfs.route_directions.get_key_value(route_id));
    let (route_id, directions) = known
        .ok_or_else(|| Refusal::invalid(format!("Ligne « {} » inconnue du GTFS.", quoted(payload.get("routeId")))))?;
    let direction_id = payload.get("directionId").and_then(integer);
    let direction_id = direction_id
        .filter(|id| directions.iter().any(|direction| direction.direction_id == *id))
        .ok_or_else(|| {
            let direction = quoted(payload.get("directionId"));
            Refusal::invalid(format!("La ligne {} n'a pas de sens {direction}.", line_name(&gtfs, route_id)))
        })?;

    for list in ["removedStopIds", "segments", "tripSets"] {
        payload.entry(list).or_insert_with(|| json!([]));
    }
    let input = parse_input(&payload, route_id, direction_id, 0, producer.disruptions())?;

    // Créée depuis une info trafic, elle lui est associée d'emblée.
    let alert_numbers = payload.get("alertNumbers").and_then(Value::as_array).into_iter().flatten();
    let alert_numbers: Vec<String> = alert_numbers.map(|number| quoted(Some(number))).collect();
    let is_unknown = |number: &&String| !producer.disruptions().modification_index.alerts.contains_key(*number);
    if let Some(unknown) = alert_numbers.iter().find(is_unknown) {
        return Err(Refusal::invalid(format!("Info trafic {unknown} inconnue.")));
    }

    let created =
        producer.disruptions_mut().store.create(route_id, direction_id, &input, &alert_numbers, now_seconds())?;
    producer.refresh();
    Ok(Json(json!({ "uid": created.uid })))
}

/// Enregistre tout d'un bloc : description, tracés, arrêts supprimés, tronçons, priorité.
pub async fn save<H: Host>(State(app): State<Arc<App<H>>>, Path(uid): Path<String>, body: Bytes) -> Reply {
    let mut producer = app.producer();
    let record = resolve(producer.disruptions(), &uid)?.record.clone();
    let payload = read_object(&body)?;
    let input = parse_input(&payload, &record.route_id, record.direction_id, record.priority, producer.disruptions())?;

    producer.disruptions_mut().store.save(record.uid, &input, now_seconds())?;
    producer.refresh();
    Ok(Json(json!(detail(resolve(producer.disruptions(), &uid)?, producer.disruptions()))))
}

/// Active une modification à la main — elle vaut jusqu'à ce qu'on la désactive —, ou la désactive.
pub async fn set_manual<H: Host>(State(app): State<Arc<App<H>>>, Path(uid): Path<String>, body: Bytes) -> Reply {
    let mut producer = app.producer();
    let uid = resolve(producer.disruptions(), &uid)?.uid();
    let active = read_flag(&read_object(&body)?, "active")?;
    producer.disruptions_mut().store.set_manual(&[uid], active, now_seconds())?;
    producer.refresh();
    Ok(done(if active { "Activée à la main." } else { "Désactivée." }))
}

/// Les départs de sa ligne et de son sens qu'une modification peut annuler, jour par jour d'après le
/// GTFS du moment (cf. `departure_days`), tous tracés confondus : chacun dit de quels tracés il relève, et l'éditeur ne
/// retient que ceux qu'il a cochés — enregistrés ou non.
pub async fn departures<H: Host>(State(app): State<Arc<App<H>>>, Path(uid): Path<String>) -> Reply {
    let producer = app.producer();
    let modification = resolve(producer.disruptions(), &uid)?;
    let Modification { route_id, direction_id, .. } = &*modification.record;
    let days =
        departure_days(&producer.disruptions().gtfs, route_id, *direction_id, &modification.periods, now_seconds());
    Ok(Json(json!(days)))
}

pub async fn remove<H: Host>(State(app): State<Arc<App<H>>>, Path(uid): Path<String>) -> Reply {
    let mut producer = app.producer();
    let uid = resolve(producer.disruptions(), &uid)?.uid();
    producer.disruptions_mut().store.remove(&[uid])?;
    producer.refresh();
    Ok(done("Modification supprimée."))
}

/// Une action sur les modifications cochées, d'un bloc : les supprimer, les activer à la main, les
/// désactiver. Ce qui a disparu entre l'affichage et le clic est passé sous silence.
pub async fn bulk<H: Host>(State(app): State<Arc<App<H>>>, body: Bytes) -> Reply {
    let payload = read_object(&body)?;
    let mut producer = app.producer();
    let uids = known_uids(producer.disruptions(), &payload);
    match payload.get("action").and_then(Value::as_str) {
        Some("delete") => producer.disruptions_mut().store.remove(&uids)?,
        Some("activate") => producer.disruptions_mut().store.set_manual(&uids, true, now_seconds())?,
        Some("deactivate") => producer.disruptions_mut().store.set_manual(&uids, false, now_seconds())?,
        _ => return Err(Refusal::invalid("Action attendue : « delete », « activate » ou « deactivate ».")),
    };
    producer.refresh();
    Ok(done(format!("{} modification(s) traitée(s).", uids.len())))
}

/// Les étiquettes, dans l'ordre de leurs noms.
pub async fn labels<H: Host>(State(app): State<Arc<App<H>>>) -> Json<Value> {
    Json(json!(app.producer().disruptions().store.labels.values().collect::<Vec<_>>()))
}

/// Crée une étiquette, et la pose d'emblée sur les modifications données — fût-ce aucune.
pub async fn create_label<H: Host>(State(app): State<Arc<App<H>>>, body: Bytes) -> Reply {
    let payload = read_object(&body)?;
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Err(Refusal::invalid("L'étiquette doit porter un nom."));
    }
    if length(&name) > LABEL_MAX_LENGTH {
        return Err(Refusal::invalid(format!("Un nom d'étiquette tient en {LABEL_MAX_LENGTH} caractères.")));
    }
    let color = payload.get("color").and_then(Value::as_str).filter(|color| is_color(color));
    let color = color.ok_or_else(|| Refusal::invalid("Couleur « #RRGGBB » attendue."))?.to_uppercase();

    let mut producer = app.producer();
    let label = producer.disruptions_mut().store.create_label(
        &name,
        &color,
        &numeric_ids(payload.get("uids")),
        now_seconds(),
    )?;
    let label = label.ok_or_else(|| Refusal::conflict(format!("L'étiquette « {name} » existe déjà.")))?;
    producer.refresh();
    Ok(Json(json!(label)))
}

/// Une couleur « #RRGGBB ».
fn is_color(text: &str) -> bool {
    text.strip_prefix('#').is_some_and(|hex| hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// Pose une étiquette sur des modifications, ou la leur retire. Ce qui a disparu entre l'affichage et
/// le clic est passé sous silence.
pub async fn assign_label<H: Host>(State(app): State<Arc<App<H>>>, Path(label_id): Path<String>, body: Bytes) -> Reply {
    let payload = read_object(&body)?;
    let assigned = read_flag(&payload, "assigned")?;

    let mut producer = app.producer();
    let label_id: Option<i64> = label_id.parse().ok();
    let label = label_id.and_then(|label_id| producer.disruptions().store.labels.get(&label_id)).cloned();
    let label = label.ok_or_else(|| Refusal::missing("Étiquette inconnue."))?;
    let uids = known_uids(producer.disruptions(), &payload);
    producer.disruptions_mut().store.set_label(label.label_id, &uids, assigned)?;
    producer.refresh();
    let action = if assigned { "posée sur" } else { "retirée de" };
    Ok(done(format!("« {} » {action} {} modification(s).", label.name, uids.len())))
}

/// Combien de courses ces bornes-là modifieraient, tracé par tracé, sans rien enregistrer. L'éditeur
/// l'interroge dès qu'une borne change, avant même la création : c'est le chiffre qui dit si le
/// tronçon sortira du feed, et sur quels tracés.
pub async fn trip_count<H: Host>(State(app): State<Arc<App<H>>>, params: Params) -> Json<Value> {
    let stop = |name: &str| params.get(name).map(String::as_str).filter(|stop_id| !stop_id.is_empty());
    let bounds = SegmentBounds { start_stop_id: stop("start"), end_stop_id: stop("end") };
    let route_id = params.get("routeId").map_or("", String::as_str);
    let counts = match direction_param(&params).filter(|_| bounds.start_stop_id.is_some()) {
        None => Map::default(),
        Some(direction_id) => {
            count_selectable_trips(&app.producer().disruptions().gtfs, route_id, direction_id, bounds, now_seconds())
        }
    };
    Json(json!({ "tripsByPattern": counts }))
}

/// Les lignes du réseau, leurs sens et leurs tracés : de quoi créer une modification. Chaque tracé
/// dit combien d'arrêts il dessert, et combien de courses l'empruntent un jour ouvré.
pub async fn routes<H: Host>(State(app): State<Arc<App<H>>>) -> Json<Value> {
    let producer = app.producer();
    let gtfs = &*producer.disruptions().gtfs;
    let per_day = trips_per_weekday(gtfs);
    let mut routes: Vec<_> = gtfs.route_directions.iter().collect();
    routes.sort_by(|(a, _), (b, _)| compare_lines(gtfs, a, b));

    let describe = |(route_id, directions): (&Id, &Vec<_>)| {
        let directions = directions.iter().map(|direction: &crate::gtfs_rt::static_gtfs::RouteDirection| {
            let patterns = patterns_for(gtfs, route_id, direction.direction_id);
            let described = patterns.iter().zip(pattern_labels(patterns, gtfs)).map(|(pattern, label)| {
                json!({
                    "patternId": pattern.pattern_id,
                    "label": label,
                    "stopCount": pattern.stops.len(),
                    "tripsPerDay": per_day.get(&*pattern.pattern_id).copied().unwrap_or(0),
                })
            });
            json!({
                "directionId": direction.direction_id,
                "headsigns": direction.headsigns,
                "patterns": described.collect::<Vec<_>>(),
            })
        });
        let mut route = json!(line_of(gtfs, route_id));
        route["cartridgeHref"] = json!(producer.disruptions().cartridges.of(route_id));
        route["directions"] = directions.collect();
        route
    };
    Json(routes.into_iter().map(describe).collect())
}

// --- Description

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum State_ {
    Manual,
    Live,
    Planned,
    Off,
}

/// Où en est la publication d'une modification : activée à la main, publiée via une info trafic en
/// vigueur, planifiée, ou rien de tout cela — avec la phrase qui le dit.
fn publication_of(modification: &ResolvedModification, now: i64) -> (State_, String) {
    let record = &modification.record;
    if record.manual {
        return (State_::Manual, format!("depuis le {}", local(record.updated_at).strftime("%d/%m à %H:%M")));
    }

    if modification.silent {
        let detail = if record.segments.is_empty() && modification.removed_stop_ids.is_empty() {
            "brouillon · tracé à dessiner"
        } else if modification.alerts.is_empty() {
            "aucune alerte, inactive"
        } else if modification.alerts.iter().all(|alert| !alert.in_feed && !alert.custom) {
            "alerte retirée du flux"
        } else {
            "alerte non publiée"
        };
        return (State_::Off, detail.into());
    }

    let periods = &*modification.periods;
    if modification.active {
        let start = current_period(periods, now).and_then(|period| period.start.as_deref());
        let detail = start.map_or("en continu".into(), |start| format!("depuis le {}", format_bound(start)));
        return (State_::Live, detail);
    }
    if has_ended(periods, now) {
        let detail = last_end(periods).map(|end| format!("alerte expirée le {}", format_bound(end)));
        return (State_::Off, detail.unwrap_or_else(|| "alerte expirée".into()));
    }
    let next = next_period(periods, now);
    let detail = match next.and_then(|period| period.start.as_deref()) {
        Some(start) => format!("dès le {}{}", format_bound(start), window_suffix(next)),
        None => format!("hors plage horaire{}", window_suffix(periods.first())),
    };
    (State_::Planned, detail)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary<'a> {
    uid: i64,
    description: Option<&'a str>,
    route_id: &'a str,
    direction_id: i64,
    line: Line<'a>,
    headsigns: &'a [String],
    state: State_,
    state_detail: String,
    manual: bool,
    draft: bool,
    alerts: &'a [AlertLink],
    label_ids: &'a [i64],
    active: bool,
    kind: &'static str,
    from_stop: Option<&'a str>,
    to_stop: Option<&'a str>,
    pattern_labels: Vec<String>,
    all_patterns: bool,
    priority: i64,
    /// Les tronçons écrasés en ce moment par un tronçon plus prioritaire, sur au moins un tracé.
    overridden_count: usize,
    removed_stop_count: usize,
    segment_count: usize,
    publishable_segments: usize,
    provisional_stop_count: usize,
    created_at: i64,
    updated_at: i64,
}

/// Ce que la liste affiche d'une modification, sans la géographie que seule l'édition demande.
fn summarize<'a>(modification: &'a ResolvedModification, disruptions: &'a Disruptions, now: i64) -> Summary<'a> {
    let gtfs = &*disruptions.gtfs;
    let record = &*modification.record;
    let (route_id, direction_id) = (&*record.route_id, record.direction_id);
    let (state, state_detail) = publication_of(modification, now);
    let patterns = patterns_for(gtfs, route_id, direction_id);
    let labels = pattern_labels(patterns, gtfs).into_iter().zip(patterns);
    let name_of = |stop_id: &'a String| {
        let provisional = || disruptions.store.provisional_stops.get(stop_id).map(|stop| stop.fields.name.as_str());
        gtfs.stop_names.get(stop_id.as_str()).map(String::as_str).or_else(provisional).unwrap_or(stop_id)
    };
    let (first, last) = (record.segments.first(), record.segments.last());
    let stops = record.segments.iter().flat_map(|segment| &segment.stops);
    let designated: FxHashSet<&str> = stops.map(|stop| stop.stop_id.as_str()).collect();
    let is_publishable = |segment: &&DetourSegment| is_segment_publishable(segment, modification, gtfs);

    Summary {
        uid: record.uid,
        description: record.description.as_deref(),
        route_id,
        direction_id,
        line: line_of(gtfs, route_id),
        headsigns: headsigns_of(gtfs, route_id, direction_id),
        state,
        state_detail,
        manual: record.manual,
        draft: record.segments.is_empty()
            && modification.removed_stop_ids.is_empty()
            && !record.trip_sets.iter().any(|set| set.enabled),
        alerts: &modification.alerts,
        label_ids: &record.label_ids,
        active: modification.active,
        kind: match first.and_then(|segment| segment.terminus) {
            Some(DetourTerminus::Start) => "start",
            Some(DetourTerminus::End) => "end",
            None => "intra",
        },
        from_stop: first.and_then(|segment| segment.start_stop_id.as_ref()).map(name_of),
        to_stop: last.map(|segment| segment.end_stop_id.as_ref().map_or("terminus", name_of)),
        pattern_labels: labels
            .filter(|(_, pattern)| targets(&record.pattern_ids, &pattern.pattern_id))
            .map(|(label, _)| label)
            .collect(),
        all_patterns: record.pattern_ids.is_empty(),
        priority: record.priority,
        overridden_count: modification.overridden.len(),
        removed_stop_count: count_removed_on_course(modification, gtfs),
        segment_count: record.segments.len(),
        publishable_segments: record.segments.iter().filter(is_publishable).count(),
        provisional_stop_count: designated
            .iter()
            .filter(|stop_id| disruptions.store.provisional_stops.contains_key(**stop_id))
            .count(),
        created_at: record.created_at,
        updated_at: record.updated_at,
    }
}

/// Par ligne, dans l'ordre du réseau, puis par titre (les modifications sans titre en dernier), puis par
/// direction. Le reste du rangement — onglets, groupes, filtres — se fait dans l'interface.
fn compare_rows(a: &Summary, b: &Summary, gtfs: &StaticGtfs) -> Ordering {
    if a.route_id != b.route_id {
        return compare_lines(gtfs, a.route_id, b.route_id);
    }
    let title = |row: &Summary| row.description.unwrap_or("").to_owned();
    let headsigns = |row: &Summary| row.headsigns.join(" / ");
    title(a)
        .is_empty()
        .cmp(&title(b).is_empty())
        .then_with(|| by_letters_and_number(&title(a), &title(b)))
        .then_with(|| by_letters_and_number(&headsigns(a), &headsigns(b)))
}

/// Les arrêts supprimés que desservent les tracés visés. Une saisie ancienne peut en porter d'autres —
/// ceux d'autres lignes, de l'autre sens — qui ne suppriment rien ici et n'ont pas à se compter.
fn count_removed_on_course(modification: &ResolvedModification, gtfs: &StaticGtfs) -> usize {
    let Modification { route_id, direction_id, pattern_ids, .. } = &*modification.record;
    let patterns = patterns_for(gtfs, route_id, *direction_id).iter();
    let served: FxHashSet<&Id> = patterns
        .filter(|pattern| targets(pattern_ids, &pattern.pattern_id))
        .flat_map(|pattern| pattern.stops.iter().map(|stop| &stop.stop_id))
        .collect();
    modification.removed_stop_ids.iter().filter(|stop_id| served.contains(stop_id)).count()
}

/// Un tronçon n'entre dans le feed qu'avec sa borne amont — c'est elle qui désigne les courses, avec
/// la borne aval s'il en a une — et de quoi dire quelque chose. Sans borne aval, il court jusqu'au
/// bout de la course et ne supprime rien : il lui faut un tracé.
///
/// Quand sa plage supprime des arrêts, ce quelque chose est des arrêts de substitution, un tracé, ou
/// les deux : le tracé seul suffit, le segment est alors supprimé sans report, et l'itinéraire porte
/// toute l'information. Quand elle n'en supprime aucun, c'est le tracé et rien d'autre — il n'y a
/// rien à remplacer (cf. `removes_stops`).
fn is_segment_publishable(segment: &DetourSegment, modification: &ResolvedModification, gtfs: &StaticGtfs) -> bool {
    if segment.start_stop_id.is_none() {
        return false;
    }
    let Modification { route_id, direction_id, pattern_ids, .. } = &*modification.record;
    let removed = &modification.removed_stop_ids;
    let removes = removes_stops(gtfs, route_id, *direction_id, pattern_ids, removed, segment.bounds());
    segment.path.len() >= 2 || (removes && !segment.stops.is_empty())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Detail<'a> {
    #[serde(flatten)]
    summary: Summary<'a>,
    pattern_ids: &'a [Id],
    removed_stop_ids: &'a Set<Id>,
    patterns: Vec<PatternView<'a>>,
    shapes: Vec<Value>,
    bounds_candidates: Vec<DetourBounds>,
    /// Les déviations dont un tronçon recouvre l'un des siens : celles que sa priorité écrase quand
    /// elles valent ensemble, et celles qui l'écrasent. À priorité égale, les tronçons se fusionnent.
    overrides: Vec<Value>,
    overridden_by: Vec<Value>,
    segments: Vec<SegmentView<'a>>,
    trip_sets: Vec<TripSetView<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PatternView<'a> {
    pattern_id: &'a str,
    shape_id: &'a str,
    label: String,
    stop_count: usize,
    trips_per_day: usize,
    sequence: Vec<SequenceStop<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SequenceStop<'a> {
    stop_id: &'a str,
    name: &'a str,
    latitude: Option<f64>,
    longitude: Option<f64>,
    removed: bool,
    station_id: Option<&'a str>,
    offset: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SegmentView<'a> {
    start_stop_id: Option<String>,
    end_stop_id: Option<String>,
    propagated_delay: i64,
    terminus: Option<DetourTerminus>,
    stops: Vec<Value>,
    waypoints: Vec<DetourWaypoint>,
    path: Vec<Coordinates>,
    publishable: bool,
    trips_by_pattern: Map<Id, usize>,
    /// Les tracés où un tronçon plus prioritaire l'écrase en ce moment.
    overridden_on: Vec<&'a Id>,
}

/// Tout ce que l'édition doit afficher, en un seul aller-retour : ce qui a été saisi, les tracés du
/// sens avec leurs arrêts, leurs shapes, les bornes déduites, et les tronçons.
///
/// Les shapes partent en polylignes encodées plutôt qu'en tableaux de coordonnées : une ligne de bus
/// en compte quelques milliers de points, et la page sait les décoder en quinze lignes.
fn detail<'a>(modification: &'a ResolvedModification, disruptions: &'a Disruptions) -> Value {
    let gtfs = &*disruptions.gtfs;
    let now = now_seconds();
    let record = &*modification.record;
    let (route_id, direction_id) = (&*record.route_id, record.direction_id);
    let removed = &*modification.removed_stop_ids;

    // Les tracés empruntés du sens, services partiels compris : la modification peut n'en viser que
    // certains, et c'est sur leurs arrêts que se choisissent les bornes de ses tronçons.
    let route_patterns = patterns_for(gtfs, route_id, direction_id);
    let per_day = trips_per_weekday(gtfs);
    let offsets = scheduled_offsets(gtfs, route_patterns);
    let patterns = route_patterns.iter().zip(pattern_labels(route_patterns, gtfs)).map(|(pattern, label)| {
        let offsets = offsets.get(&*pattern.pattern_id);
        let sequence = pattern.stops.iter().enumerate().map(|(rank, stop)| {
            let position = gtfs.stop_coordinates.get(&stop.stop_id);
            SequenceStop {
                stop_id: &stop.stop_id,
                name: gtfs.stop_names.get(&stop.stop_id).map_or(&*stop.name, String::as_str),
                latitude: position.map(|position| position.latitude),
                longitude: position.map(|position| position.longitude),
                removed: removed.contains(&stop.stop_id),
                station_id: gtfs.parent_stations.get(&stop.stop_id).map(|station| &**station),
                offset: offsets.and_then(|offsets| *offsets.get(rank)?),
            }
        });
        PatternView {
            pattern_id: &pattern.pattern_id,
            shape_id: &pattern.shape_id,
            label,
            stop_count: pattern.stops.len(),
            trips_per_day: per_day.get(&*pattern.pattern_id).copied().unwrap_or(0),
            sequence: sequence.collect(),
        }
    });

    let shape_ids: Set<&Id> = route_patterns.iter().map(|pattern| &pattern.shape_id).collect();
    let shapes = shape_ids.into_iter().filter_map(|shape_id| {
        let polyline = encode_polyline(gtfs.shapes.get(shape_id)?.points.iter().copied());
        Some(json!({ "shapeId": shape_id, "encodedPolyline": polyline }))
    });

    // Rien n'a encore été déclaré : les suites d'arrêts supprimés du meilleur itinéraire proposent
    // d'emblée un tronçon chacune. Sans arrêt supprimé, c'est un tronçon vierge qu'on propose — entre
    // quels arrêts la course passe ailleurs reste à choisir.
    let bounds_candidates = deduce_bounds(gtfs, route_id, direction_id, removed, &record.pattern_ids);
    let proposed: Vec<DetourSegment>;
    let segments = if !record.segments.is_empty() {
        &record.segments
    } else if removed.is_empty() {
        proposed = vec![DetourSegment::default()];
        &proposed
    } else {
        let best = bounds_candidates.iter().take_while(|bounds| bounds.itinerary == bounds_candidates[0].itinerary);
        let segment = |bounds: &DetourBounds| DetourSegment {
            start_stop_id: Some(bounds.start_stop_id.to_string()),
            end_stop_id: Some(bounds.end_stop_id.to_string()),
            ..Default::default()
        };
        proposed = best.map(segment).collect();
        &proposed
    };

    // Un arrêt n'est que désigné : son libellé et sa position se relisent à l'affichage, du GTFS ou de
    // la base provisoire. `trips_by_pattern` dit combien de courses ces bornes-là modifieraient sur
    // chaque tracé — zéro partout, et le tronçon ne sortira pas du tout dans le feed.
    let segments = segments.iter().enumerate().map(|(rank, segment)| SegmentView {
        start_stop_id: segment.start_stop_id.clone(),
        end_stop_id: segment.end_stop_id.clone(),
        propagated_delay: segment.propagated_delay,
        terminus: segment.terminus,
        stops: segment.stops.iter().map(|stop| describe_stop(&stop.stop_id, stop.travel_time, disruptions)).collect(),
        waypoints: segment.waypoints.clone(),
        path: segment.path.clone(),
        publishable: is_segment_publishable(segment, modification, gtfs),
        trips_by_pattern: match &segment.start_stop_id {
            None => Map::default(),
            Some(_) => count_selectable_trips(gtfs, route_id, direction_id, segment.bounds(), now),
        },
        overridden_on: modification.overridden.get(&rank).into_iter().flatten().collect(),
    });

    // Les déviations dont un tronçon recouvre l'un de ceux-ci, actives ou non : ce qui les active peut
    // changer d'un jour à l'autre, et c'est en les préparant qu'il faut savoir laquelle l'emporte.
    let others = disruptions.modification_index.modifications.values().filter(|other| other.uid() != record.uid);
    let rivals: Vec<&ResolvedModification> = others.filter(|other| collides(record, &other.record, gtfs)).collect();
    let rivals_by = |order: Ordering| {
        let rivals = rivals.iter().filter(|other| other.record.priority.cmp(&record.priority) == order);
        rivals.map(|other| describe_other(other, now)).collect::<Vec<_>>()
    };

    let targeted = Some(record.pattern_ids.as_slice()).filter(|pattern_ids| !pattern_ids.is_empty());
    let trip_sets = record.trip_sets.iter().map(|set| {
        let scope = (route_id, direction_id);
        describe_trip_set(gtfs, scope, (set.enabled, &set.selection), &modification.periods, targeted)
    });

    json!(Detail {
        summary: summarize(modification, disruptions, now),
        pattern_ids: &record.pattern_ids,
        removed_stop_ids: removed,
        patterns: patterns.collect(),
        shapes: shapes.collect(),
        overrides: rivals_by(Ordering::Less),
        overridden_by: rivals_by(Ordering::Greater),
        segments: segments.collect(),
        trip_sets: trip_sets.collect(),
        bounds_candidates,
    })
}

/// Une modification telle que l'édition d'une autre la cite : de quoi la reconnaître, et l'ouvrir.
fn describe_other(modification: &ResolvedModification, now: i64) -> Value {
    let record = &modification.record;
    json!({
        "uid": record.uid,
        "description": record.description,
        "state": publication_of(modification, now).0,
        "active": modification.active,
        "priority": record.priority,
        "segmentCount": record.segments.len(),
    })
}

/// Un arrêt désigné, tel que l'interface l'affiche : son libellé, sa position, et d'où il vient.
fn describe_stop(stop_id: &str, travel_time: i64, disruptions: &Disruptions) -> Value {
    let provisional = disruptions.store.provisional_stops.get(stop_id);
    let position = match provisional {
        Some(stop) => Some(stop.coordinates()),
        None => disruptions.gtfs.stop_coordinates.get(stop_id).copied(),
    };
    json!({
        "stopId": stop_id,
        "travelTime": travel_time,
        "name": provisional.map_or_else(|| stop_name(&disruptions.gtfs, stop_id), |stop| &stop.fields.name),
        "latitude": position.map(|position| position.latitude),
        "longitude": position.map(|position| position.longitude),
        "provisional": provisional.is_some(),
    })
}

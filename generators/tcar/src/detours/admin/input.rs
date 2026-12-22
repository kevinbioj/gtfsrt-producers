//! Ce que l'interface envoie, relu et contrôlé. Tout est vérifié ici : au-delà, on écrit en base et l'on
//! publie. Une saisie refusée l'est par la phrase que l'interface affichera.
use std::sync::LazyLock;

use jiff::civil::{Date, Time};
use regex::Regex;
use rustc_hash::FxHashSet;
use serde_json::Value;

use super::{Object, has_direction, is_date, patterns_for};
use crate::ai::analyze_alert::DailyWindow;
use crate::detours::bounds::{SegmentBounds, overlapping_segments};
use crate::detours::impact::{canonical_impact, impact_key};
use crate::detours::model::{
    AlertOverrides, AlertSettingsInput, Departure, DetourLegMode, DetourSegment, DetourStop, DetourTerminus,
    DetourWaypoint, ImpactEntity, ImpactOverride, ModificationInput, ModificationTripSetInput, ProvisionalStop,
    ProvisionalStopFields, SavedPeriod, SkipOverride, TripSelection, TripSetInput,
};
use crate::detours::store::DetourStore;
use crate::gtfs_rt::alert_text::image_media_type;
use crate::gtfs_rt::proto::{CAUSE, EFFECT};
use crate::gtfs_rt::static_gtfs::{RoutePattern, StaticGtfs};
use crate::producer::Producer;
use crate::utils::collections::{Id, Map};
use crate::utils::geometry::Coordinates;
use crate::utils::network::network_of;
use crate::utils::time::{add_days, now_seconds, parse_date, parse_time};

/// Une saisie relue, ou ce qui ne va pas.
pub type Checked<T> = Result<T, String>;

/// Bornes larges du réseau, qui n'écartent qu'une coordonnée manifestement fautive.
const LATITUDE_RANGE: std::ops::RangeInclusive<f64> = 48.0..=51.0;
const LONGITUDE_RANGE: std::ops::RangeInclusive<f64> = -1.0..=3.0;

/// Au-delà, un horaire n'est plus celui d'une journée de service, fût-elle débordante.
const MAX_DEPARTURE: i64 = 48 * 3600;

/// Assez pour un titre d'info trafic ; une description, elle, n'est pas bornée.
const HEADER_MAX_LENGTH: usize = 300;

/// La longueur maximale d'une adresse saisie : lien, ou image.
const LINK_MAX_LENGTH: usize = 2000;

const ENUM_MAX_LENGTH: usize = 40;

/// Assez pour reconnaître une modification dans la liste, pas pour en faire un texte.
const DESCRIPTION_MAX_LENGTH: usize = 80;

// --- Valeurs

/// Une valeur présente : ni absente, ni `None`.
fn filled(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| !value.is_null())
}

/// Un entier, fût-il écrit « 12.0 ».
pub fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_f64().filter(|number| number.fract() == 0.0).map(|number| number as i64))
}

/// Un identifiant numérique, donné en nombre ou en texte.
pub fn numeric_id(value: &Value) -> Option<i64> {
    integer(value).or_else(|| value.as_str()?.trim().parse().ok())
}

/// Les identifiants d'une liste, sans ce qui n'en est pas un.
pub fn numeric_ids(value: Option<&Value>) -> Vec<i64> {
    value.and_then(Value::as_array).into_iter().flatten().filter_map(numeric_id).collect()
}

/// Une valeur refusée, telle qu'on la cite.
pub fn quoted(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// La longueur d'un texte, comptée comme le navigateur la compte.
pub fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

fn trimmed<'a>(payload: &'a Object, name: &str) -> &'a str {
    payload.get(name).and_then(Value::as_str).unwrap_or("").trim()
}

fn known_stop<'a>(gtfs: &'a StaticGtfs, value: Option<&Value>) -> Option<&'a Id> {
    gtfs.stop_names.get_key_value(value?.as_str()?).map(|(stop_id, _)| stop_id)
}

/// Un point tel que l'interface l'envoie : une paire [latitude, longitude].
pub fn read_point(value: Option<&Value>) -> Option<Coordinates> {
    let pair = value?.as_array()?;
    read_coordinates(pair.first(), pair.get(1))
}

fn read_coordinates(latitude: Option<&Value>, longitude: Option<&Value>) -> Option<Coordinates> {
    let (latitude, longitude) = (latitude?.as_f64()?, longitude?.as_f64()?);
    let inside = LATITUDE_RANGE.contains(&latitude) && LONGITUDE_RANGE.contains(&longitude);
    inside.then_some(Coordinates { latitude, longitude })
}

/// Une liste d'objets, ou une erreur qui nomme le champ.
fn read_list<'a>(raw: Option<&'a Value>, field: &str) -> Checked<Vec<&'a Object>> {
    static NOTHING: LazyLock<Object> = LazyLock::new(Object::new);
    let list = raw.and_then(Value::as_array).ok_or_else(|| format!("Liste « {field} » attendue."))?;
    Ok(list.iter().map(|value| value.as_object().unwrap_or(&NOTHING)).collect())
}

/// Une liste qui peut manquer.
fn read_optional_list<'a>(payload: &'a Object, field: &str) -> Checked<Vec<&'a Object>> {
    filled(payload.get(field)).map_or(Ok(Vec::new()), |raw| read_list(Some(raw), field))
}

/// Une ligne et un sens du GTFS, ou une erreur.
fn read_route_direction(entry: &Object, gtfs: &StaticGtfs, label: &str) -> Checked<(Id, i64)> {
    let route = entry.get("routeId").and_then(Value::as_str).and_then(|id| gtfs.route_directions.get_key_value(id));
    let direction = entry.get("directionId").and_then(integer);
    match (route, direction) {
        (Some((route_id, _)), Some(direction_id)) if has_direction(gtfs, route_id, direction_id) => {
            Ok((route_id.clone(), direction_id))
        }
        _ => Err(format!("{label} : ligne ou sens inconnu du GTFS.")),
    }
}

// --- Modifications

/// La description d'une modification, ou `None` si elle a été laissée vide.
fn parse_description(raw: Option<&Value>) -> Checked<Option<String>> {
    let Some(raw) = filled(raw) else { return Ok(None) };
    let description = raw.as_str().ok_or("Description attendue : un texte.")?.trim();
    if length(description) > DESCRIPTION_MAX_LENGTH {
        return Err(format!("Description trop longue : {DESCRIPTION_MAX_LENGTH} caractères au plus."));
    }
    Ok(Some(description.to_owned()).filter(|description| !description.is_empty()))
}

/// Les tracés visés. Facultatifs : sans eux, la modification les vise tous. Un tracé inconnu est
/// refusé plutôt qu'écarté — l'écarter élargirait en silence la modification à des courses qu'on n'a
/// pas choisies. Les nommer tous revient à n'en nommer aucun, et cette forme-là survit à un tracé que
/// le GTFS ajouterait demain.
fn parse_patterns(raw: Option<&Value>, patterns: &[RoutePattern]) -> Checked<Vec<Id>> {
    let Some(raw) = filled(raw) else { return Ok(Vec::new()) };
    let raw = raw.as_array().ok_or("Tracés visés attendus : une liste.")?;

    let mut ids: Vec<Id> = Vec::new();
    for value in raw {
        let known = patterns.iter().find(|pattern| value.as_str() == Some(&*pattern.pattern_id));
        let known = known
            .ok_or_else(|| format!("Tracé « {} » inconnu du GTFS pour cette ligne et ce sens.", quoted(Some(value))))?;
        if !ids.contains(&known.pattern_id) {
            ids.push(known.pattern_id.clone());
        }
    }
    Ok(if ids.len() == patterns.len() { Vec::new() } else { ids })
}

/// Relit et contrôle ce que l'interface envoie. Tout est vérifié ici : au-delà, on écrit en base et on
/// publie dans le feed, où une coordonnée fantaisiste ou un temps de parcours qui recule se verrait
/// chez tous les consommateurs.
pub fn parse_input(
    payload: &Object,
    route_id: &str,
    direction_id: i64,
    current_priority: i64,
    producer: &Producer,
) -> Checked<ModificationInput> {
    let gtfs = &*producer.gtfs;
    let mut input = ModificationInput {
        description: parse_description(payload.get("description"))?,
        pattern_ids: parse_patterns(payload.get("patternIds"), patterns_for(gtfs, route_id, direction_id))?,
        priority: current_priority,
        ..Default::default()
    };

    let removed = payload.get("removedStopIds").and_then(Value::as_array);
    for value in removed.ok_or("Arrêts supprimés attendus : une liste.")? {
        let stop_id = known_stop(gtfs, Some(value));
        let stop_id = stop_id.ok_or_else(|| format!("Arrêt « {} » inconnu du GTFS.", quoted(Some(value))))?;
        input.removed_stop_ids.push(stop_id.clone());
    }

    let segments = payload.get("segments").and_then(Value::as_array).ok_or("Liste de tronçons attendue.")?;
    // Deux entrées qui désignent le même arrêt donneraient deux `replacement_stops` de même `stop_id` :
    // la course s'y arrêterait deux fois. Tous tronçons confondus — ils se suivent sur la même course.
    let mut designated = FxHashSet::default();
    for (index, raw) in segments.iter().enumerate() {
        let label = format!("Tronçon {}", index + 1);
        input.segments.push(parse_segment(raw, &label, &mut designated, gtfs, &producer.store)?);
    }

    if let Some(priority) = filled(payload.get("priority")) {
        input.priority = integer(priority).ok_or("Priorité attendue : un nombre entier.")?;
    }

    for (index, entry) in read_list(payload.get("tripSets"), "tripSets")?.into_iter().enumerate() {
        input.trip_sets.push(read_trip_set(entry, &format!("Ensemble de courses {}", index + 1), gtfs)?);
    }

    let bounds: Vec<SegmentBounds> = input.segments.iter().map(DetourSegment::bounds).collect();
    if let Some((a, b)) = overlapping_segments(gtfs, route_id, direction_id, &input.pattern_ids, &bounds) {
        return Err(format!(
            "Tronçons {} et {} : leurs plages se recoupent sur l'un des tracés visés. Un même arrêt ne peut être \
             supprimé deux fois — fondre les deux tronçons, ou reprendre les bornes.",
            a + 1,
            b + 1
        ));
    }
    Ok(input)
}

/// Un tronçon tel que l'interface l'envoie, contrôlé de bout en bout.
fn parse_segment<'a>(
    raw: &'a Value,
    label: &str,
    designated: &mut FxHashSet<&'a str>,
    gtfs: &StaticGtfs,
    store: &DetourStore,
) -> Checked<DetourSegment> {
    let payload = raw.as_object().ok_or_else(|| format!("{label} : illisible."))?;
    let bound = |name: &str, which: &str| match filled(payload.get(name)) {
        None => Ok(None),
        Some(value) => match known_stop(gtfs, Some(value)) {
            Some(stop_id) => Ok(Some(stop_id.to_string())),
            None => Err(format!("{label} : borne {which} inconnue du GTFS.")),
        },
    };
    let start_stop_id = bound("startStopId", "amont")?;
    let end_stop_id = bound("endStopId", "aval")?;

    let propagated_delay = filled(payload.get("propagatedDelay")).map_or(Some(0), integer);
    let propagated_delay =
        propagated_delay.ok_or_else(|| format!("{label} : le délai propagé doit être un entier de secondes."))?;

    // Rien n'est refusé ici à un tronçon dont la plage ne supprime aucun arrêt : le périmètre peut
    // changer APRÈS l'enregistrement, et cet état-là est de toute façon à traverser. Ses arrêts de
    // substitution sont alors laissés de côté à la publication, qui le dit (cf. `collect_candidates`).
    let stops = parse_replacement_stops(payload.get("stops"), label, designated, gtfs, store)?;

    let points = payload.get("path").and_then(Value::as_array);
    let points = points.ok_or_else(|| format!("{label} : tracé attendu, une liste de points."))?;
    let mut path = Vec::with_capacity(points.len());
    for (index, entry) in points.iter().enumerate() {
        let outside = || format!("{label}, point {} du tracé : coordonnées hors du réseau.", index + 1);
        path.push(read_point(Some(entry)).ok_or_else(outside)?);
    }
    // Un tracé d'un seul point ne décrit rien, et `Shape` en réclame deux au minimum.
    if path.len() == 1 {
        return Err(format!("{label} : un tracé doit compter au moins deux points."));
    }

    let waypoints = parse_waypoints(payload.get("waypoints"), label, &path)?;
    // Le seul lien qu'on impose entre les deux : ils vont de pair. On ne vérifie PAS que le tracé
    // redérive des points de passage — ce serait rejouer le routage ici, et le tracé, déjà contrôlé
    // point par point, fait foi de toute façon.
    if waypoints.len() == 1 {
        return Err(format!("{label} : un tracé doit compter au moins deux points de passage."));
    }
    if path.is_empty() != waypoints.is_empty() {
        return Err(format!(
            "{label} : tracé et points de passage doivent être tous deux vides, ou tous deux remplis."
        ));
    }

    // Seul un tracé ouvre ou ferme la course : c'est lui qui en remplace le bout.
    let terminus = match filled(payload.get("terminus")).map(Value::as_str) {
        None => None,
        Some(Some("start")) => Some(DetourTerminus::Start),
        Some(Some("end")) => Some(DetourTerminus::End),
        Some(_) => return Err(format!("{label} : bout de course attendu, « start », « end » ou rien.")),
    };
    if terminus.is_some() && path.is_empty() {
        return Err(format!("{label} : seul un tracé peut ouvrir ou fermer la course."));
    }

    Ok(DetourSegment { start_stop_id, end_stop_id, propagated_delay, terminus, stops, waypoints, path })
}

/// Les arrêts de substitution d'un tronçon, dans l'ordre où la course les dessert.
fn parse_replacement_stops<'a>(
    raw: Option<&'a Value>,
    label: &str,
    designated: &mut FxHashSet<&'a str>,
    gtfs: &StaticGtfs,
    store: &DetourStore,
) -> Checked<Vec<DetourStop>> {
    let raw = raw.and_then(Value::as_array);
    let raw = raw.ok_or_else(|| format!("{label} : liste d'arrêts de substitution attendue."))?;

    let mut stops: Vec<DetourStop> = Vec::with_capacity(raw.len());
    for (index, entry) in raw.iter().enumerate() {
        let label = format!("{label}, arrêt {}", index + 1);
        let stop = entry.as_object().ok_or_else(|| format!("{label} : illisible."))?;

        // Un tronçon ne fait que DÉSIGNER des arrêts : ce qu'ils sont — leur nom, leur position — vit
        // dans le GTFS ou dans la base provisoire, jamais ici. Rien à valider de plus que l'existence.
        let stop_id = stop.get("stopId").and_then(Value::as_str).filter(|stop_id| !stop_id.is_empty());
        let stop_id = stop_id.ok_or_else(|| format!("{label} : identifiant manquant."))?;
        if !gtfs.stop_names.contains_key(stop_id) && !store.provisional_stops.contains_key(stop_id) {
            return Err(format!("{label} : « {stop_id} » n'existe ni dans le GTFS ni dans les arrêts provisoires."));
        }
        if !designated.insert(stop_id) {
            return Err(format!("{label} : cet arrêt figure déjà dans la déclaration."));
        }

        let travel_time = stop.get("travelTime").and_then(integer);
        let travel_time = travel_time.ok_or_else(|| format!("{label} : temps de parcours attendu en secondes."))?;
        // La spec l'exige croissant : c'est un temps cumulé depuis l'arrêt de référence, pas un intervalle.
        if stops.last().is_some_and(|previous| travel_time <= previous.travel_time) {
            return Err(format!("{label} : le temps de parcours doit dépasser celui de l'arrêt précédent."));
        }
        stops.push(DetourStop { stop_id: stop_id.to_owned(), travel_time });
    }
    Ok(stops)
}

// Les points de passage sont facultatifs : sans eux, le tracé EST sa propre suite de points de
// passage, tirés droit — c'est le dessin libre d'avant, et un PUT écrit à la main reste valable.
fn parse_waypoints(raw: Option<&Value>, label: &str, path: &[Coordinates]) -> Checked<Vec<DetourWaypoint>> {
    let waypoint = |Coordinates { latitude, longitude }, mode| DetourWaypoint { latitude, longitude, mode };
    let Some(raw) = raw else {
        return Ok(path.iter().map(|point| waypoint(*point, DetourLegMode::Free)).collect());
    };

    let raw = raw.as_array().ok_or_else(|| format!("{label} : points de passage attendus, une liste."))?;
    let mut waypoints = Vec::with_capacity(raw.len());
    for (index, entry) in raw.iter().enumerate() {
        let label = format!("{label}, point de passage {}", index + 1);
        let entry = entry.as_object().ok_or_else(|| format!("{label} : illisible."))?;
        let point = read_point(entry.get("point")).ok_or_else(|| format!("{label} : coordonnées hors du réseau."))?;
        let mode = match entry.get("mode").and_then(Value::as_str) {
            Some("route") => DetourLegMode::Route,
            Some("free") => DetourLegMode::Free,
            _ => return Err(format!("{label} : mode attendu, « route » ou « free ».")),
        };
        waypoints.push(waypoint(point, mode));
    }
    Ok(waypoints)
}

/// Un ensemble de courses saisi, sa ligne et son sens à part : coché ou non, et sa sélection.
fn read_trip_set(entry: &Object, label: &str, gtfs: &StaticGtfs) -> Checked<ModificationTripSetInput> {
    let enabled = filled(entry.get("enabled")).map_or(Some(true), Value::as_bool);
    let enabled = enabled.ok_or_else(|| format!("{label} : booléen « enabled » attendu."))?;

    let selection = entry.get("selection").and_then(Value::as_object);
    let field = |name: &str| selection.and_then(|selection| selection.get(name));
    match field("kind").and_then(Value::as_str) {
        Some("range") => {
            let clock = |name: &str| match filled(field(name)) {
                None => Ok(None),
                Some(value) => match integer(value).filter(|clock| (0..86_400).contains(clock)) {
                    Some(clock) => Ok(Some(clock)),
                    None => Err(format!("{label} : heures attendues en secondes depuis minuit.")),
                },
            };
            let (from, to) = (clock("from")?, clock("to")?);
            if from.is_some() != to.is_some() {
                return Err(format!("{label} : saisir le début et la fin de la tranche, ou aucun."));
            }
            Ok(ModificationTripSetInput { enabled, selection: TripSelection::Range { from, to } })
        }
        Some("departures") => {
            let mut departures = Vec::new();
            for (rank, value) in read_list(field("departures"), "departures")?.into_iter().enumerate() {
                let label = format!("{label}, départ {}", rank + 1);
                let stop_id = known_stop(gtfs, value.get("stopId"));
                let stop_id = stop_id.ok_or_else(|| format!("{label} : arrêt inconnu du GTFS."))?.clone();
                let departure = value.get("departure").and_then(integer);
                let departure = departure.filter(|departure| (0..MAX_DEPARTURE).contains(departure));
                let departure =
                    departure.ok_or_else(|| format!("{label} : horaire attendu en secondes depuis minuit."))?;
                departures.push(Departure { stop_id, departure });
            }
            if departures.is_empty() {
                return Err(format!("{label} : aucun départ choisi."));
            }
            Ok(ModificationTripSetInput { enabled, selection: TripSelection::Departures { departures } })
        }
        _ => Err(format!("{label} : type attendu, « range » ou « departures ».")),
    }
}

// --- Infos trafic

/// Un texte qui remplace celui du flux ; `None` : celui du flux reste.
fn read_text(raw: Option<&Value>, label: &str, max_length: usize) -> Checked<Option<String>> {
    let Some(raw) = filled(raw) else { return Ok(None) };
    let value = raw.as_str().ok_or_else(|| format!("{label} attendu : un texte, ou null."))?.trim();
    if length(value) > max_length {
        return Err(format!("{label} trop long : {max_length} caractères au plus."));
    }
    Ok(Some(value.to_owned()))
}

/// Relit ce qui se réécrit d'une info trafic. Un titre, une description, une cause ou un effet vides
/// gardent ceux du flux ; un lien, une image ou son texte alternatif vides les retirent.
fn parse_overrides(payload: &Object) -> Checked<AlertOverrides> {
    static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^https?://\S+$").expect("motif valide"));
    let raw = payload.get("overrides").and_then(Value::as_object);
    let field = |name: &str| raw.and_then(|raw| raw.get(name));
    let rewritten = |name: &str, label: &str, max_length: usize| {
        read_text(field(name), label, max_length).map(|text| text.filter(|text| !text.is_empty()))
    };

    let overrides = AlertOverrides {
        header_text: rewritten("headerText", "Titre", HEADER_MAX_LENGTH)?,
        description_text: rewritten("descriptionText", "Description", usize::MAX)?,
        cause: rewritten("cause", "Cause", ENUM_MAX_LENGTH)?,
        effect: rewritten("effect", "Effet", ENUM_MAX_LENGTH)?,
        url: read_text(field("url"), "Lien", LINK_MAX_LENGTH)?,
        image_url: read_text(field("imageUrl"), "Image", LINK_MAX_LENGTH)?,
        image_alternative_text: read_text(field("imageAlternativeText"), "Texte alternatif", HEADER_MAX_LENGTH)?,
    };

    let is_known = |names: &[(i64, &str)], name: &str| names.iter().any(|(_, known)| *known == name);
    if let Some(cause) = overrides.cause.as_deref().filter(|cause| !is_known(CAUSE, cause)) {
        return Err(format!("Cause « {cause} » inconnue."));
    }
    if let Some(effect) = overrides.effect.as_deref().filter(|effect| !is_known(EFFECT, effect)) {
        return Err(format!("Effet « {effect} » inconnu."));
    }
    if overrides.url.as_deref().is_some_and(|url| !url.is_empty() && !LINK.is_match(url)) {
        return Err("Lien attendu : une adresse en https:// ou http://.".into());
    }
    if let Some(url) = overrides.image_url.as_deref().filter(|url| !url.is_empty()) {
        // Comme pour les images du flux (cf. `sanitize_html`) : https:// seulement.
        let is_secure = url.get(..8).is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"));
        if !is_secure || !LINK.is_match(url) {
            return Err("Image attendue : une adresse en https://.".into());
        }
        if image_media_type(url).is_none() {
            return Err("Image : l'adresse doit finir par .png, .jpg, .jpeg, .gif ou .webp.".into());
        }
    }
    Ok(overrides)
}

/// Relit et contrôle ce que l'interface envoie d'une info trafic. Tout est vérifié ici : au-delà, on
/// écrit en base et l'on publie — un quai inconnu ou un horaire fantaisiste se verraient chez tous les
/// consommateurs.
pub fn parse_alert_input(payload: &Object, alert_number: &str, producer: &Producer) -> Checked<AlertSettingsInput> {
    let gtfs = &*producer.gtfs;
    let overrides = parse_overrides(payload)?;
    let periods = filled(payload.get("periods")).map(parse_periods).transpose()?;

    let mut skip_stops = Vec::new();
    for (index, entry) in read_optional_list(payload, "skipStops")?.into_iter().enumerate() {
        let label = format!("Arrêt corrigé {}", index + 1);
        let (route_id, direction_id) = read_route_direction(entry, gtfs, &label)?;
        let stop_id = known_stop(gtfs, entry.get("stopId"));
        let stop_id = stop_id.ok_or_else(|| format!("{label} : quai inconnu du GTFS."))?.clone();
        let removed = entry.get("removed").and_then(Value::as_bool);
        let removed = removed.ok_or_else(|| format!("{label} : booléen « removed » attendu."))?;
        skip_stops.push(SkipOverride { route_id, direction_id, stop_id, removed });
    }

    let mut ignored_scopes = Vec::new();
    for (index, entry) in read_optional_list(payload, "ignoredScopes")?.into_iter().enumerate() {
        ignored_scopes.push(read_route_direction(entry, gtfs, &format!("Sens ignoré {}", index + 1))?);
    }

    let mut trip_sets = Vec::new();
    for (index, entry) in read_optional_list(payload, "tripSets")?.into_iter().enumerate() {
        let label = format!("Ensemble de courses {}", index + 1);
        let (route_id, direction_id) = read_route_direction(entry, gtfs, &label)?;
        let ModificationTripSetInput { enabled, selection } = read_trip_set(entry, &label, gtfs)?;
        trip_sets.push(TripSetInput { route_id, direction_id, enabled, selection });
    }

    let raw_uids = payload.get("modificationUids").and_then(Value::as_array);
    let mut modification_uids = Vec::new();
    for raw in raw_uids.ok_or("Liste « modificationUids » attendue.")? {
        let uid = numeric_id(raw).filter(|uid| producer.modification_index.modifications.contains_key(uid));
        modification_uids.push(uid.ok_or_else(|| format!("Modification {} inconnue.", quoted(Some(raw))))?);
    }

    // Celles d'une modification qu'on dissocie n'ont plus de quoi s'appliquer : elles s'ignorent.
    let mut modification_periods = Map::default();
    if let Some(raw) = filled(payload.get("modificationPeriods")) {
        for (key, raw) in raw.as_object().ok_or("Objet « modificationPeriods » attendu.")? {
            let Some(uid) = key.parse().ok().filter(|uid| modification_uids.contains(uid)) else { continue };
            let periods = parse_periods(raw).map_err(|message| format!("Modification MOD-{uid:04} : {message}"))?;
            modification_periods.insert(uid, periods);
        }
    }

    let mut impact = None;
    if let Some(raw) = filled(payload.get("impact")) {
        let entities = parse_impact(raw, producer)?;
        // Un impact identique à celui du flux n'est pas une réécriture.
        let basis = impact_key(&received_impact(alert_number, producer));
        if impact_key(&entities) != basis {
            impact = Some(ImpactOverride { entities, basis });
        }
    }

    let unpublish_at = match filled(payload.get("unpublishAt")) {
        None => None,
        Some(raw) => {
            Some(integer(raw).ok_or("Dépublication automatique : un instant en secondes epoch, ou null, attendu.")?)
        }
    };

    Ok(AlertSettingsInput {
        overrides,
        periods,
        skip_stops,
        ignored_scopes,
        trip_sets,
        modification_uids,
        modification_periods,
        impact,
        unpublish_at,
    })
}

/// Ce qui manque à une info trafic créée à la main pour être publiée.
#[derive(Clone, Copy, PartialEq)]
pub enum Lacking {
    Title,
    Impact,
}

/// Ce qui empêche une info trafic créée à la main d'être publiée : un titre manquant, ou un impact vide —
/// GTFS-RT veut au moins une entité touchée. `None` : rien.
pub fn unpublishable(overrides: &AlertOverrides, impact: Option<&ImpactOverride>) -> Option<Lacking> {
    if overrides.header_text.is_none() {
        return Some(Lacking::Title);
    }
    impact.is_none_or(|impact| impact.entities.is_empty()).then_some(Lacking::Impact)
}

/// Ce qui ne va pas dans une dépublication programmée, ou `None`. Elle doit être à venir : échue, elle
/// dépublierait l'alerte à l'instant — c'est le bouton « Dépublier » qui fait cela.
pub fn check_unpublish_at(unpublish_at: Option<i64>) -> Checked<()> {
    if unpublish_at.is_none_or(|at| at > now_seconds()) {
        return Ok(());
    }
    Err("La dépublication automatique doit être programmée dans le futur.".into())
}

/// Une alerte dont une période court « à nouvel avis » ne se dépublie pas d'elle-même : rien ne dit
/// quand la perturbation finit, et c'est à la main qu'on la retirera.
pub fn check_open_ended(unpublish_at: Option<i64>, periods: &[SavedPeriod]) -> Checked<()> {
    if unpublish_at.is_none() || periods.iter().all(|period| period.end.is_some()) {
        return Ok(());
    }
    Err("Une période court à nouvel avis : la dépublication automatique n'est pas possible.".into())
}

/// L'impact que le flux donne à une info trafic, avant toute réécriture, sous sa forme canonique (cf.
/// `canonical_impact`) — vide hors du flux.
pub fn received_impact(alert_number: &str, producer: &Producer) -> Vec<ImpactEntity> {
    producer.received_alert(alert_number).map(|alert| producer.received_impact(alert)).unwrap_or_default()
}

/// L'impact réécrit, tel que l'interface l'envoie : chaque entité une agence, une ligne — avec un sens
/// qu'elle a, ou aucun —, ou un arrêt du GTFS ou de la base provisoire.
fn parse_impact(raw: &Value, producer: &Producer) -> Checked<Vec<ImpactEntity>> {
    let gtfs = &*producer.gtfs;
    let agencies: FxHashSet<&str> = gtfs.route_directions.keys().map(|route_id| network_of(route_id)).collect();

    let mut entities = Vec::new();
    for (index, entry) in read_list(Some(raw), "impact")?.into_iter().enumerate() {
        let label = format!("Impact, entité {}", index + 1);
        let text = |name: &str| Some(trimmed(entry, name)).filter(|text| !text.is_empty());
        let (agency_id, route_id, stop_id) = (text("agencyId"), text("routeId"), text("stopId"));
        if agency_id.is_none() && route_id.is_none() && stop_id.is_none() {
            return Err(format!("{label} : vide."));
        }
        if let Some(agency_id) = agency_id.filter(|agency_id| !agencies.contains(agency_id)) {
            return Err(format!("{label} : agence « {agency_id} » inconnue."));
        }
        if let Some(route_id) = route_id.filter(|route_id| !gtfs.route_directions.contains_key(*route_id)) {
            return Err(format!("{label} : ligne « {route_id} » inconnue du GTFS."));
        }
        let mut direction_id = None;
        if let Some(raw) = filled(entry.get("directionId")) {
            let route_id = route_id.ok_or_else(|| format!("{label} : un sens sans ligne."))?;
            direction_id = integer(raw).filter(|direction_id| has_direction(gtfs, route_id, *direction_id));
            if direction_id.is_none() {
                return Err(format!("{label} : la ligne n'a pas ce sens."));
            }
        }
        let is_known = |id: &str| gtfs.stop_names.contains_key(id) || producer.store.provisional_stops.contains_key(id);
        if let Some(stop_id) = stop_id.filter(|stop_id| !is_known(stop_id)) {
            return Err(format!("{label} : arrêt « {stop_id} » inconnu."));
        }
        entities.push(ImpactEntity {
            agency_id: agency_id.map(str::to_owned),
            route_id: route_id.map(str::to_owned),
            direction_id,
            stop_id: stop_id.map(str::to_owned),
        });
    }
    Ok(canonical_impact(&entities, gtfs))
}

// --- Périodes

/// Les périodes saisies d'une info trafic : une liste de `{ start, end, daily_window }`, chaque borne un
/// objet `{ date, time }` — la date est obligatoire, l'heure facultative. `daily_window`, `{ from, to }`
/// ou rien, restreint la période à une tranche horaire chaque jour de ses dates. Une période laissée
/// entièrement vide est passée sous silence — c'est une ligne du formulaire qu'on n'a pas remplie.
/// Aucune : l'info trafic vaut tant qu'elle est au flux.
///
/// Les périodes repartent dans l'ordre de leur début ; elles peuvent se recouvrir, l'info trafic vaut
/// alors sur leur réunion.
fn parse_periods(raw: &Value) -> Checked<Vec<SavedPeriod>> {
    let raw = raw.as_array().ok_or("Périodes attendues : une liste, ou null.")?;

    let mut periods = Vec::new();
    for (index, entry) in raw.iter().enumerate() {
        let which = if raw.len() > 1 { format!("Période {} : ", index + 1) } else { String::new() };
        periods.extend(parse_period(entry).map_err(|message| which + &message)?);
    }
    // « AAAA-MM-JJ » se range avant « AAAA-MM-JJTHH:MM » du même jour : c'est bien minuit.
    periods.sort_by(|a, b| a.start.cmp(&b.start));
    Ok(periods)
}

/// Une période saisie, ou `None` si elle a été laissée vide. La fin peut manquer — la période est
/// alors ouverte — et doit sinon venir après le début.
///
/// Avec une tranche horaire, les bornes se saisissent à la journée : la tranche se répète de la date de
/// début à celle de fin, incluses (cf. `is_day_in_envelope`), et une heure de borne n'y changerait rien.
fn parse_period(raw: &Value) -> Checked<Option<SavedPeriod>> {
    let empty = Object::new();
    let entry = match raw {
        Value::Object(entry) => entry,
        Value::Array(_) => &empty,
        _ => return Err("Période illisible.".into()),
    };

    let start = read_bound(entry.get("start"), "début")?;
    let end = read_bound(entry.get("end"), "fin")?;
    let daily_window = read_daily_window(entry.get("dailyWindow"))?;

    let Some(start) = start else {
        if end.is_some() {
            return Err("Une fin sans début : saisir aussi la date de début.".into());
        }
        if daily_window.is_some() {
            return Err("Une tranche horaire sans dates : saisir aussi la date de début.".into());
        }
        return Ok(None);
    };

    if daily_window.is_some() && (start.time.is_some() || end.as_ref().is_some_and(|end| end.time.is_some())) {
        return Err("Avec une tranche horaire quotidienne, les dates se saisissent sans heure.".into());
    }

    // La fin se compare comme elle se jauge : exclusive, et à la journée entière quand elle est sans
    // heure (cf. `period_end`). « Du 24 au 24 » couvre donc bien la journée.
    if let Some(end) = &end {
        let from = start.date.to_datetime(start.time.unwrap_or(Time::midnight()));
        let until = match end.time {
            None => add_days(end.date, 1).to_datetime(Time::midnight()),
            Some(time) => end.date.to_datetime(time),
        };
        if until <= from {
            return Err("La fin doit venir après le début.".into());
        }
    }

    Ok(Some(SavedPeriod { start: Some(start.text), end: end.map(|end| end.text), daily_window }))
}

/// Une borne de période : telle qu'elle se garde, et ce qu'elle vaut.
struct Bound {
    text: String,
    date: Date,
    time: Option<Time>,
}

/// Une borne `{ date, time }` telle que le formulaire l'envoie, ou `None` pour une borne absente.
fn read_bound(raw: Option<&Value>, which: &str) -> Checked<Option<Bound>> {
    let Some(raw) = filled(raw) else { return Ok(None) };
    let payload = raw.as_object().ok_or_else(|| format!("Borne de {which} illisible."))?;
    let (date, time) = (trimmed(payload, "date"), trimmed(payload, "time"));

    if date.is_empty() {
        return if time.is_empty() { Ok(None) } else { Err(format!("Heure de {which} sans date.")) };
    }
    if !is_date(date) {
        return Err(format!("Date de {which} attendue au format AAAA-MM-JJ."));
    }
    if !time.is_empty() && !is_time(time) {
        return Err(format!("Heure de {which} attendue au format HH:MM."));
    }
    let day = parse_date(date).ok_or_else(|| format!("Date de {which} invalide."))?;

    let text = if time.is_empty() { date.to_owned() } else { format!("{date}T{time}") };
    Ok(Some(Bound { text, date: day, time: parse_time(time) }))
}

/// Une heure « HH:MM ».
fn is_time(text: &str) -> bool {
    text.len() == 5 && parse_time(text).is_some()
}

/// La tranche horaire quotidienne d'une période, ou `None` si elle a été laissée vide. Une fin qui ne
/// vient pas après le début passe minuit : « 21:00 → 05:00 » court jusqu'au lendemain matin.
fn read_daily_window(raw: Option<&Value>) -> Checked<Option<DailyWindow>> {
    let Some(raw) = filled(raw) else { return Ok(None) };
    let payload = raw.as_object().ok_or("Tranche horaire illisible.")?;
    let (from, to) = (trimmed(payload, "from"), trimmed(payload, "to"));

    if from.is_empty() && to.is_empty() {
        return Ok(None);
    }
    if from.is_empty() || to.is_empty() {
        return Err("Tranche horaire : saisir l'heure de début et celle de fin.".into());
    }
    if !is_time(from) || !is_time(to) {
        return Err("Tranche horaire attendue au format HH:MM.".into());
    }
    if from == to {
        return Err("Tranche horaire vide : le début et la fin sont à la même heure.".into());
    }
    Ok(Some(DailyWindow { from: from.to_owned(), to: to.to_owned() }))
}

// --- Arrêts provisoires

/// Relit un arrêt provisoire : `current` est celui qu'on modifie, s'il existe déjà. Le nom et la position
/// sont obligatoires ; des détails, seuls ceux que la requête cite changent — l'éditeur de déviation ne
/// fait que renommer ou déplacer l'arrêt, et n'a pas à connaître le reste pour ne pas l'effacer.
pub fn parse_provisional_stop(
    payload: &Object,
    current: Option<&ProvisionalStop>,
    gtfs: &StaticGtfs,
) -> Checked<ProvisionalStopFields> {
    let name = trimmed(payload, "name");
    if name.is_empty() {
        return Err("Le nom de l'arrêt est obligatoire.".into());
    }
    let coordinates = read_coordinates(payload.get("latitude"), payload.get("longitude"));
    let Coordinates { latitude, longitude } = coordinates.ok_or("Coordonnées hors du réseau.")?;

    let current = current.map(|stop| &stop.fields);
    let detail = |field: &str, kept: fn(&ProvisionalStopFields) -> &Option<String>| match payload.get(field) {
        None => Ok(current.and_then(|current| kept(current).clone())),
        Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim().to_owned()).filter(|text| !text.is_empty())),
        Some(_) => Err(format!("Champ {field} attendu : un texte, ou null.")),
    };
    let fields = ProvisionalStopFields {
        name: name.to_owned(),
        latitude,
        longitude,
        stop_code: detail("stopCode", |stop| &stop.stop_code)?,
        description: detail("description", |stop| &stop.description)?,
        zone_id: detail("zoneId", |stop| &stop.zone_id)?,
        parent_station: detail("parentStation", |stop| &stop.parent_station)?,
        platform_code: detail("platformCode", |stop| &stop.platform_code)?,
        wheelchair_boarding: match payload.get("wheelchairBoarding") {
            None => current.map_or(0, |current| current.wheelchair_boarding),
            Some(value) => integer(value)
                .filter(|boarding| (0..=2).contains(boarding))
                .ok_or("Accessibilité attendue : 0 (inconnue), 1 (accessible) ou 2 (inaccessible).")?,
        },
    };

    // La zone tarifaire ou la station qui ne figure pas au GTFS, s'il y en a une. Celle que l'arrêt porte
    // déjà reste admise, quand bien même le GTFS l'aurait retirée depuis : c'est à qui en change de la
    // remplacer.
    let is_new = |chosen: &Option<String>, kept: Option<&Option<String>>| kept != Some(chosen);
    if let Some(zone_id) = &fields.zone_id
        && is_new(&fields.zone_id, current.map(|current| &current.zone_id))
        && !gtfs.fare_areas.contains_key(zone_id)
    {
        return Err(format!("Zone tarifaire inconnue du GTFS : {zone_id}."));
    }
    if let Some(station) = &fields.parent_station
        && is_new(&fields.parent_station, current.map(|current| &current.parent_station))
        && !gtfs.stations.contains_key(station.as_str())
    {
        return Err(format!("Station inconnue du GTFS : {station}."));
    }
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn periods_are_checked_then_sorted() {
        let day = |date: &str| json!({ "date": date, "time": null });
        let periods = json!([
            { "start": { "date": "2026-10-26", "time": "08:30" }, "end": null, "dailyWindow": null },
            { "start": null, "end": null, "dailyWindow": null },
            { "start": day("2026-10-24"), "end": day("2026-10-24"), "dailyWindow": { "from": "21:00", "to": "05:00" } },
        ]);
        let parsed = parse_periods(&periods).unwrap();
        let starts: Vec<_> = parsed.iter().map(|period| period.start.as_deref().unwrap()).collect();
        assert_eq!(starts, ["2026-10-24", "2026-10-26T08:30"]);

        let refused = |start: Value, end: Value| parse_periods(&json!([{ "start": start, "end": end }])).unwrap_err();
        assert_eq!(refused(Value::Null, day("2026-10-24")), "Une fin sans début : saisir aussi la date de début.");
        assert_eq!(refused(day("2026-02-30"), Value::Null), "Date de début invalide.");
        assert_eq!(refused(day("2026-10-24"), day("2026-10-23")), "La fin doit venir après le début.");
    }

    #[test]
    fn points_outside_the_network_are_refused() {
        assert!(read_point(Some(&json!([49.44, 1.09]))).is_some());
        assert!(read_point(Some(&json!([1.09, 49.44]))).is_none());
        assert!(read_point(Some(&json!(["49.44", 1.09]))).is_none());
    }
}

//! Les infos trafic : ce que l'interface en montre, et ce qu'elle en règle.
use std::sync::{Arc, LazyLock};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use gtfsrt_common::gtfs_rt::{Alert, Cause, Effect, TimeRange};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};

use super::departures::{TripSetView, departure_days, describe_trip_set};
use super::input::{Lacking, check_open_ended, check_unpublish_at, parse_alert_input, received_impact, unpublishable};
use super::{
    Line, Params, Refusal, Reply, compare_lines, direction_param, done, has_direction, line_of, patterns_for,
    read_flag, read_object,
};
use crate::ai::analyze_alert::AlertPeriod;
use crate::detours::modifications::{ResolvedAlert, ResolvedModification};
use crate::gtfs_rt::alert_periods::{
    custom_published_periods, has_ended, is_active, periods_overlap, published_periods,
};
use crate::gtfs_rt::alert_text::translations;
use crate::gtfs_rt::static_gtfs::{OrderedStop, RoutePattern};
use crate::utils::collate::by_number;
use crate::utils::collections::{Map, Set};
use crate::utils::html::sanitize_html;
use crate::utils::time::{local, now_seconds};
use crate::{App, Disruptions, Host};

// --- Requêtes

fn unknown_alert() -> Refusal {
    Refusal::missing("Info trafic inconnue.")
}

/// L'info trafic résolue que désigne `:alert_number`, ou `None`.
fn resolve<'a>(disruptions: &'a Disruptions, alert_number: &str) -> Reply<&'a ResolvedAlert> {
    disruptions.modification_index.alerts.get(alert_number).ok_or_else(unknown_alert)
}

/// Les infos trafic : celles du flux, et celles qui l'ont quitté en gardant des modifications
/// associées — il reste à les associer à celle qui leur succède, ou à les dissocier.
pub async fn list<H: Host>(State(app): State<Arc<App<H>>>) -> Json<Value> {
    let producer = app.producer();
    let now = now_seconds();
    let mut alerts: Vec<&ResolvedAlert> = producer.disruptions().modification_index.alerts.values().collect();
    alerts.sort_by(|a, b| {
        b.first_seen_at.cmp(&a.first_seen_at).then_with(|| by_number(&b.alert_number, &a.alert_number))
    });
    Json(alerts.into_iter().map(|alert| summarize(alert, producer.disruptions(), now)).collect())
}

pub async fn read<H: Host>(State(app): State<Arc<App<H>>>, Path(alert_number): Path<String>) -> Reply {
    let producer = app.producer();
    Ok(Json(summarize(resolve(producer.disruptions(), &alert_number)?, producer.disruptions(), now_seconds())))
}

/// Crée une info trafic à la main, en brouillon, d'après tout ce qui s'en saisit : c'est son premier
/// enregistrement. Rien n'existe avant — un formulaire abandonné ne laisse rien derrière lui.
pub async fn create<H: Host>(State(app): State<Arc<App<H>>>, body: Bytes) -> Reply<(StatusCode, Json<Value>)> {
    let payload = read_object(&body)?;
    let mut producer = app.producer();

    // Aucun numéro encore : rien de reçu ne s'y rattache, et l'impact saisi est tout l'impact.
    let input = parse_alert_input(&payload, "", producer.disruptions())?;
    if input.overrides.header_text.is_none() {
        return Err(Refusal::invalid("Titre attendu."));
    }
    check_open_ended(input.unpublish_at, input.periods.as_deref().unwrap_or_default())?;
    check_unpublish_at(input.unpublish_at)?;

    let alert_number = producer.disruptions_mut().store.create_custom_alert(input, now_seconds())?;
    producer.refresh();
    let created =
        producer.disruptions().modification_index.alerts.get(&alert_number).ok_or_else(|| {
            Refusal(StatusCode::INTERNAL_SERVER_ERROR, "Info trafic introuvable après création.".into())
        })?;
    Ok((StatusCode::CREATED, Json(summarize(created, producer.disruptions(), now_seconds()))))
}

/// Enregistre ce qui se règle d'une info trafic, d'un bloc : son texte, sa cause et son effet
/// republiés, ses périodes, ses arrêts supprimés corrigés, ses courses annulées et ses modifications
/// associées. Le masquage, lui, se bascule à part.
pub async fn save<H: Host>(State(app): State<Arc<App<H>>>, Path(alert_number): Path<String>, body: Bytes) -> Reply {
    let mut producer = app.producer();
    let alert = resolve(producer.disruptions(), &alert_number)?;
    let payload = read_object(&body)?;

    let mut input = parse_alert_input(&payload, &alert_number, producer.disruptions())?;
    if alert.custom {
        // Elle n'a d'autres périodes que les siennes : il n'y a pas d'analyse où revenir.
        let periods = &*input.periods.get_or_insert_default();
        match unpublishable(&input.overrides, input.impact.as_ref()) {
            Some(Lacking::Title) => return Err(Refusal::invalid("Titre attendu.")),
            Some(Lacking::Impact) if !alert.hidden => {
                let message = "Publiée, l'alerte doit toucher au moins une entité : la dépublier d'abord.";
                return Err(Refusal::invalid(message));
            }
            _ => {}
        }
        check_open_ended(input.unpublish_at, periods)?;
        // Une échéance déjà enregistrée, et passée depuis l'ouverture du formulaire, a fait son office : la
        // dépublication l'a oubliée (cf. `unpublish_due`).
        if input.unpublish_at != alert.unpublish_at {
            check_unpublish_at(input.unpublish_at)?;
        }
    } else {
        // Celles du flux suivent sa période de communication.
        input.unpublish_at = None;
    }

    if !producer.disruptions_mut().store.save_alert(&alert_number, &input, now_seconds())? {
        return Err(never_seen(&alert_number));
    }
    producer.refresh();
    Ok(Json(summarize(resolve(producer.disruptions(), &alert_number)?, producer.disruptions(), now_seconds())))
}

fn never_seen(alert_number: &str) -> Refusal {
    Refusal::missing(format!("Info trafic {alert_number} jamais relevée."))
}

/// Marque une info trafic traitée, ou la rend à traiter. Traitée, elle l'est pour l'alerte reçue en ce
/// moment : qu'elle change à la source, et elle redevient à traiter (cf. `drop_stale_checks`).
pub async fn set_checked<H: Host>(
    State(app): State<Arc<App<H>>>,
    Path(alert_number): Path<String>,
    body: Bytes,
) -> Reply {
    let mut producer = app.producer();
    resolve(producer.disruptions(), &alert_number)?;
    let checked = read_flag(&read_object(&body)?, "checked")?;

    let received = producer.disruptions().alerts.entities().iter().find(|entity| entity.alert_number == alert_number);
    let source_key = received.map(|entity| entity.source_key.clone()).unwrap_or_default();
    let basis = checked.then_some(source_key.as_str());
    if !producer.disruptions_mut().store.set_alert_checked(&alert_number, basis, now_seconds())? {
        return Err(never_seen(&alert_number));
    }
    Ok(done(if checked { "Alerte traitée." } else { "Alerte à traiter." }))
}

/// Dépublie une info trafic — plus aucun effet, plus republiée —, ou la publie. Une info trafic créée à
/// la main ne se publie qu'avec un titre et au moins une entité touchée, que GTFS-RT exige.
pub async fn set_hidden<H: Host>(
    State(app): State<Arc<App<H>>>,
    Path(alert_number): Path<String>,
    body: Bytes,
) -> Reply {
    let mut producer = app.producer();
    let custom = resolve(producer.disruptions(), &alert_number)?.custom;
    let hidden = read_flag(&read_object(&body)?, "hidden")?;

    if custom && !hidden {
        let settings = producer.disruptions().store.alert_settings(&alert_number);
        match unpublishable(&settings.overrides, settings.impact.as_ref()) {
            None => {}
            Some(Lacking::Title) => {
                return Err(Refusal::conflict("Sans titre, l'alerte ne peut pas être publiée."));
            }
            Some(Lacking::Impact) => {
                let message = "Sans entité touchée dans l'impact, l'alerte ne peut pas être publiée.";
                return Err(Refusal::conflict(message));
            }
        }
    }

    producer.disruptions_mut().store.set_alert_hidden(&alert_number, hidden, now_seconds())?;
    producer.refresh();
    Ok(done(if hidden { "Info trafic dépubliée." } else { "Info trafic publiée." }))
}

/// Efface une info trafic sortie du flux ou créée à la main, et ce qui s'en était réglé ; ses
/// modifications restent, détachées. Une info trafic encore au flux ne s'efface pas : relevée de
/// nouveau dans la minute, elle reviendrait comme neuve, ses réglages perdus — elle se dépublie.
pub async fn remove<H: Host>(State(app): State<Arc<App<H>>>, Path(alert_number): Path<String>) -> Reply {
    let mut producer = app.producer();
    if resolve(producer.disruptions(), &alert_number)?.in_feed {
        let message = "Encore au flux, elle reviendrait au prochain relevé : la dépublier plutôt.";
        return Err(Refusal::conflict(message));
    }
    producer.disruptions_mut().store.delete_alert(&alert_number, now_seconds())?;
    producer.refresh();
    Ok(done(format!("Info trafic {alert_number} supprimée.")))
}

/// Les départs d'une ligne et d'un sens que l'info trafic peut annuler, jour par jour d'après le GTFS
/// du moment (cf. `departure_days`). Chacun dit de quels tracés il relève, et s'il tombe dans ses périodes.
pub async fn departures<H: Host>(
    State(app): State<Arc<App<H>>>,
    Path(alert_number): Path<String>,
    params: Params,
) -> Reply {
    let producer = app.producer();
    let gtfs = &*producer.disruptions().gtfs;
    let alert = resolve(producer.disruptions(), &alert_number)?;
    let route_id = params.get("routeId").map_or("", String::as_str);
    let direction_id = direction_param(&params).filter(|direction_id| has_direction(gtfs, route_id, *direction_id));
    let direction_id = direction_id.ok_or_else(|| Refusal::invalid("Ligne ou sens inconnu du GTFS."))?;
    Ok(Json(json!(departure_days(gtfs, route_id, direction_id, &alert.periods, now_seconds()))))
}

// --- Périodes en clair

/// « 2026-10-26 » donne « 26/10 », « 2026-10-26T08:30 » « 26/10 à 08:30 ».
pub fn format_bound(bound: &str) -> String {
    let (date, time) = bound.split_once('T').map_or((bound, None), |(date, time)| (date, Some(time)));
    let mut parts = date.split('-').skip(1);
    let (month, day) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    match time {
        None => format!("{day}/{month}"),
        Some(time) => format!("{day}/{month} à {time}"),
    }
}

/// La tranche horaire d'une période, en clair : « , de 09:00 à 12:00 » — rien sans tranche.
pub fn window_suffix(period: Option<&AlertPeriod>) -> String {
    let window = period.and_then(|period| period.daily_window.as_ref());
    window.map(|window| format!(", de {} à {}", window.from, window.to)).unwrap_or_default()
}

/// Un instant à la minute, écrit comme une borne de période.
fn minute_of(seconds: i64) -> String {
    local(seconds).strftime("%Y-%m-%dT%H:%M").to_string()
}

/// Le début de période à venir le plus proche ; `None` : rien ne commence plus.
pub fn next_period(periods: &[AlertPeriod], now: i64) -> Option<&AlertPeriod> {
    let today = minute_of(now);
    let upcoming = periods.iter().filter(|period| period.start.as_ref().is_some_and(|start| *start > today));
    upcoming.min_by(|a, b| a.start.cmp(&b.start))
}

/// La période qui court en ce moment.
pub fn current_period(periods: &[AlertPeriod], now: i64) -> Option<&AlertPeriod> {
    periods.iter().find(|period| is_active(std::slice::from_ref(period), now))
}

/// La fin la plus tardive des périodes, telle que saisie ; `None` si l'une est ouverte.
pub fn last_end(periods: &[AlertPeriod]) -> Option<&str> {
    let ends: Option<Vec<&str>> = periods.iter().map(|period| period.end.as_deref()).collect();
    ends?.into_iter().max()
}

/// Où se range une info trafic : ce qui n'a pas commencé, ce qui court, ce qui est fini — d'après ses
/// périodes, masquée ou non, dans le flux ou non. Une période sans borne court toujours, et une
/// tranche horaire court tant qu'on est dans ses dates : les travaux de nuit sont en cours à midi.
fn is_current(alert: &ResolvedAlert, now: i64) -> bool {
    // La minute la plus proche.
    let minute = now + 30;
    let instant = AlertPeriod { start: Some(minute_of(minute)), end: Some(minute_of(minute + 60)), daily_window: None };
    periods_overlap(&alert.periods, &[instant])
}

/// Où en est une info trafic d'après ses périodes, publiée ou non : en cours, dans ses dates mais hors
/// de ses heures, à venir, terminée. Avec la date qui va avec, s'il y en a une.
fn phase_of(alert: &ResolvedAlert, now: i64) -> (&'static str, String) {
    let periods = &*alert.periods;
    // Aucune période, c'est « sans borne » : elle court, comme le veut `is_active`.
    if periods.is_empty() {
        return ("current", String::new());
    }
    if let Some(period) = current_period(periods, now) {
        let start = period.start.as_deref();
        return ("current", start.map(|start| format!("Depuis le {}", format_bound(start))).unwrap_or_default());
    }
    if is_current(alert, now) {
        return ("paused", String::new());
    }
    if !has_ended(periods, now) {
        let next = next_period(periods, now);
        let start = next.and_then(|period| period.start.as_deref());
        let detail = start.map(|start| format!("À partir du {}{}", format_bound(start), window_suffix(next)));
        return ("planned", detail.unwrap_or_default());
    }
    let end = last_end(periods);
    ("expired", end.map(|end| format!("Terminée le {}", format_bound(end))).unwrap_or_default())
}

/// Les périodes que l'alerte republie, calculées comme pour le flux (cf. `published_periods`) : de quoi
/// voir d'où viennent ses bornes quand l'analyse n'en lit aucune. Pour une info trafic créée à la main,
/// rien n'est reçu, et rien ne se communique tant qu'elle n'est pas publiée (cf. `custom_published_periods`).
fn feed_periods(alert: &ResolvedAlert, received: Option<&Alert>, now: i64) -> Option<Value> {
    let ranges = |list: &[TimeRange]| -> Value {
        let set = |bound: Option<u64>| bound.filter(|bound| *bound != 0);
        list.iter().map(|range| json!({ "start": set(range.start), "end": set(range.end) })).collect()
    };
    if alert.custom {
        let published_at = alert.published_at.unwrap_or(0);
        let published = custom_published_periods(&alert.periods, published_at, alert.unpublish_at, now);
        let communication = if alert.published_at.is_some() { &published.communication_period[..] } else { &[] };
        return Some(json!({
            "received": [],
            "communication": ranges(communication),
            "impact": ranges(&published.impact_period),
        }));
    }
    let communication = &received.filter(|_| alert.in_feed)?.communication_period;
    let published = published_periods(Some(&alert.periods), communication, now);
    Some(json!({
        "received": ranges(communication),
        "communication": ranges(&published.communication_period),
        "impact": ranges(&published.impact_period),
    }))
}

/// Si une info trafic se republie : dépubliée ou sortie du flux, elle ne l'est pas (cf. `republished`).
fn publication_of(alert: &ResolvedAlert) -> &'static str {
    match (alert.custom, alert.hidden, alert.in_feed) {
        (true, true, _) => "draft",
        (false, true, _) => "hidden",
        (false, false, false) => "withdrawn",
        _ => "published",
    }
}

// --- Description

/// Ce qui se lit d'une info trafic, reçu ou republié.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Text {
    header_text: String,
    description_text: String,
    cause: Option<String>,
    effect: Option<String>,
    url: Option<String>,
    image_url: Option<String>,
    image_alternative_text: Option<String>,
}

/// Le nom d'une valeur d'énumération du GTFS-RT, ou `None`.
fn enum_name<E: TryFrom<i32> + Serialize>(value: Option<i32>) -> Option<String> {
    let name = serde_json::to_value(E::try_from(value?).ok()?).ok()?;
    name.as_str().map(str::to_owned)
}

/// Le texte que le flux donne.
fn received_text(alert: &ResolvedAlert, received: Option<&Alert>) -> Text {
    let first = |text| translations(text).first().and_then(|translation| translation.text.clone());
    let filled = |text: Option<String>| text.filter(|text| !text.is_empty());
    let image = received.and_then(|received| received.image.as_ref()?.localized_image.first()?.url.clone());
    Text {
        header_text: alert.header_text.clone(),
        description_text: html_to_text(&alert.description_text),
        cause: received.and_then(|received| enum_name::<Cause>(received.cause)),
        effect: received.and_then(|received| enum_name::<Effect>(received.effect)),
        url: filled(received.and_then(|received| first(&received.url))),
        image_url: filled(image),
        image_alternative_text: filled(received.and_then(|received| first(&received.image_alternative_text))),
    }
}

/// Le texte republié : celui du flux, réécrit.
fn published_text(alert: &ResolvedAlert, received: &Text) -> Text {
    let overrides = &alert.overrides;
    let kept = |rewritten: &Option<String>, received: &Option<String>| rewritten.clone().or_else(|| received.clone());
    // `""` retire ce que porte le flux.
    let removable = |rewritten: &Option<String>, received: &Option<String>| {
        kept(rewritten, received).filter(|text| rewritten.is_none() || !text.is_empty())
    };
    Text {
        header_text: overrides.header_text.clone().unwrap_or_else(|| received.header_text.clone()),
        description_text: overrides.description_text.clone().unwrap_or_else(|| received.description_text.clone()),
        cause: kept(&overrides.cause, &received.cause),
        effect: kept(&overrides.effect, &received.effect),
        url: removable(&overrides.url, &received.url),
        image_url: removable(&overrides.image_url, &received.image_url),
        image_alternative_text: removable(&overrides.image_alternative_text, &received.image_alternative_text),
    }
}

/// Le texte brut d'un fragment HTML : ses paragraphes et ses retours à la ligne gardés, ses balises ôtées.
fn html_to_text(html: &str) -> String {
    static RULES: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        let rules = [
            (r"(?i)<br\s*/?>", "\n"),
            (r"(?i)</(p|div|li|h\d)>", "\n"),
            (r"(?i)<li[^>]*>", "• "),
            (r"<[^>]+>", ""),
            ("&nbsp;", " "),
            ("&amp;", "&"),
            ("&lt;", "<"),
            ("&gt;", ">"),
            ("&quot;", "\""),
            ("&#39;|&apos;", "'"),
            (r"[ \t]+\n", "\n"),
            (r"\n{3,}", "\n\n"),
        ];
        rules.map(|(pattern, text)| (Regex::new(pattern).expect("motif valide"), text)).into()
    });
    let text = RULES.iter().fold(html.to_owned(), |text, (rule, by)| rule.replace_all(&text, *by).into_owned());
    text.trim().to_owned()
}

/// Les arrêts d'un sens, tous tracés confondus, dans l'ordre de parcours : le plus long d'abord, puis
/// les arrêts propres à chaque branche glissés après celui qui les précède. Ce n'est pas un itinéraire
/// — deux branches s'y suivent —, c'est de quoi poser chaque arrêt sur un schéma de ligne.
fn merged_sequence(patterns: &[RoutePattern]) -> Vec<&OrderedStop> {
    let mut merged: Vec<&OrderedStop> = Vec::new();
    for pattern in patterns {
        let mut insert_at = 0;
        for stop in pattern.stops.iter() {
            match merged.iter().position(|known| known.stop_id == stop.stop_id) {
                Some(at) => insert_at = at + 1,
                None => {
                    merged.insert(insert_at, stop);
                    insert_at += 1;
                }
            }
        }
    }
    merged
}

/// Une ligne et un sens d'une info trafic, arrêt par arrêt.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StopGroup<'a> {
    route_id: &'a str,
    direction_id: i64,
    line: Line<'a>,
    headsign: String,
    stops: Vec<StripStop<'a>>,
    ignored: bool,
    analyzed: bool,
    replaced_by: Vec<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StripStop<'a> {
    stop_id: &'a str,
    name: &'a str,
    ai: bool,
    removed: bool,
    overridden: bool,
}

/// Pour chaque ligne citée et chaque sens, ses arrêts sur un schéma de ligne.
fn stop_groups<'a>(
    alert: &'a ResolvedAlert,
    associated: &[&ResolvedModification],
    disruptions: &'a Disruptions,
) -> Vec<StopGroup<'a>> {
    let gtfs = &*disruptions.gtfs;
    let cited = alert.route_ids.iter().chain(alert.ai_skips.iter().map(|skip| &skip.route_id));
    let mut route_ids: Set<_> = cited.collect();
    route_ids.sort_by(|a, b| compare_lines(gtfs, a, b));

    let mut groups = Vec::new();
    for route_id in route_ids {
        for direction in gtfs.route_directions.get(route_id).into_iter().flatten() {
            let direction_id = direction.direction_id;
            let skip = alert.ai_skips.iter().find(|s| s.route_id == *route_id && s.direction_id == direction_id);
            let sequence = merged_sequence(patterns_for(gtfs, route_id, direction_id));
            let stops: Vec<StripStop> = sequence
                .into_iter()
                .map(|stop| StripStop {
                    stop_id: &stop.stop_id,
                    name: gtfs.stop_names.get(&stop.stop_id).map_or(&*stop.name, String::as_str),
                    ai: skip.is_some_and(|skip| skip.ai_stop_ids.contains(&stop.stop_id)),
                    removed: skip.is_some_and(|skip| skip.stop_ids.contains(&stop.stop_id)),
                    overridden: skip.is_some_and(|skip| skip.overrides.contains_key(&stop.stop_id)),
                })
                .collect();
            let scope = (alert.alert_number.clone(), route_id.clone(), direction_id);
            let replacing = associated.iter().map(|modification| &modification.record);
            groups.push(StopGroup {
                route_id,
                direction_id,
                line: line_of(gtfs, route_id),
                headsign: direction.headsigns.join(" / "),
                // Retenu en base, que l'analyse lise ou non quelque chose dans ce sens : sinon le formulaire le
                // renverrait décoché, et l'enregistrement l'effacerait.
                ignored: disruptions.store.ignored_scopes.contains(&scope),
                analyzed: stops.iter().any(|stop| stop.ai),
                replaced_by: replacing
                    .filter(|record| record.route_id == *route_id && record.direction_id == direction_id)
                    .map(|record| record.uid)
                    .collect(),
                stops,
            });
        }
    }
    groups
}

/// Ce que l'interface affiche d'une info trafic : son texte reçu et republié, son état, et pour chaque
/// ligne citée et chaque sens, ses arrêts sur un schéma de ligne. Les suppressions de l'analyse ne
/// gardent que les quais que la ligne dessert dans ce sens : l'analyse porte tous les quais d'un nom,
/// et un nom que la ligne ne dessert pas ici ne supprime rien.
fn summarize(alert: &ResolvedAlert, disruptions: &Disruptions, now: i64) -> Value {
    let gtfs = &*disruptions.gtfs;
    let settings = disruptions.store.alert_settings(&alert.alert_number);
    let feed = disruptions.received_alert(&alert.alert_number);
    // Créée à la main, elle n'a rien reçu : tout ce qu'elle publie est saisi, et se range en réécriture.
    let received = if alert.custom {
        Text {
            header_text: String::new(),
            description_text: String::new(),
            cause: None,
            effect: None,
            url: None,
            image_url: None,
            image_alternative_text: None,
        }
    } else {
        received_text(alert, feed)
    };
    let published = published_text(alert, &received);

    let modifications = &disruptions.modification_index.modifications;
    let associated: Vec<&ResolvedModification> =
        alert.modification_uids.iter().filter_map(|uid| modifications.get(uid)).collect();
    let stop_groups = stop_groups(alert, &associated, disruptions);
    let trip_sets: Vec<TripSetView> = alert
        .trip_sets
        .iter()
        .map(|set| {
            let scope = (&*set.route_id, set.direction_id);
            describe_trip_set(gtfs, scope, (set.enabled, &set.selection), &alert.periods, None)
        })
        .collect();

    let received_impact = received_impact(&alert.alert_number, disruptions);
    let rewritten = settings.impact.as_ref().map(|impact| &impact.entities);
    let published_impact = rewritten.unwrap_or(&received_impact);
    let mut warnings = warnings(&published, &stop_groups, &trip_sets, associated.len());
    if alert.custom && published_impact.is_empty() {
        warnings.insert(0, "Aucune entité touchée dans l'impact : l'alerte ne peut pas être publiée.".into());
    }

    let (phase, phase_detail) = phase_of(alert, now);
    let mut routes: Set<_> = alert.route_ids.iter().collect();
    routes.sort_by(|a, b| compare_lines(gtfs, a, b));
    let own_periods = associated.iter().filter_map(|modification| {
        Some((modification.uid(), modification.record.alert_periods.get(&alert.alert_number)?))
    });
    // Nettoyé plutôt qu'échappé : le flux amont reprend ce que le CMS de l'exploitant a saisi,
    // listes et plans de déviation compris (cf. `sanitize_html`).
    let description_html = if alert.custom { String::new() } else { sanitize_html(&alert.description_text) };
    let mut received = json!(received);
    received["descriptionHtml"] = description_html.into();

    json!({
        "alertNumber": alert.alert_number,
        "inFeed": alert.in_feed,
        "custom": alert.custom,
        "publishedAt": alert.published_at,
        "unpublishAt": alert.unpublish_at,
        "hidden": alert.hidden,
        "active": alert.active,
        "publication": publication_of(alert),
        "phase": phase,
        "phaseDetail": phase_detail,
        "received": received,
        "published": published,
        "overrides": alert.overrides,
        "periods": alert.periods,
        "analysisPeriods": alert.analysis_periods,
        // Créée à la main, elle n'a d'autres périodes que les siennes.
        "periodsOverridden": alert.custom || alert.periods_overridden,
        "feedPeriods": feed_periods(alert, feed, now),
        "lines": routes.into_iter().map(|route_id| line_of(gtfs, route_id)).collect::<Vec<_>>(),
        "stopGroups": stop_groups,
        "tripSets": trip_sets,
        "modifications": alert.modification_uids,
        "modificationPeriods": own_periods.collect::<Map<i64, _>>(),
        "warnings": warnings,
        "firstSeenAt": alert.first_seen_at,
        "checkedAt": settings.checked.as_ref().map(|checked| checked.at),
        "impact": {
            "received": received_impact,
            "published": published_impact,
            "overridden": rewritten.is_some(),
        },
    })
}

/// Ce qui, dans une info trafic, mérite qu'on relise l'analyse : un texte qui dit « dans les deux sens »
/// quand les arrêts supprimés diffèrent d'un sens à l'autre ; un effet qui annonce une perturbation
/// que rien ne traduit ; des départs annulés que le GTFS ne connaît plus.
fn warnings(
    published: &Text,
    groups: &[StopGroup],
    trip_sets: &[TripSetView],
    modification_count: usize,
) -> Vec<String> {
    static BOTH_WAYS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(deux|2) (sens|directions)").expect("motif valide"));
    let mut warnings = Vec::new();

    if BOTH_WAYS.is_match(&published.header_text) || BOTH_WAYS.is_match(&published.description_text) {
        let mut by_route: Map<&str, Vec<&StopGroup>> = Map::default();
        for group in groups {
            by_route.entry(group.route_id).or_default().push(group);
        }
        for pair in by_route.values() {
            let [a, b, ..] = pair[..] else { continue };
            let removed = |group: &StopGroup| -> Set<String> {
                group.stops.iter().filter(|stop| stop.removed).map(|stop| stop.name.to_owned()).collect()
            };
            let (names_a, names_b) = (removed(a), removed(b));
            if names_a.is_empty() && names_b.is_empty() {
                continue;
            }
            let missing = |from: &Set<String>, other: &Set<String>, headsign: &str| {
                let names: Vec<&str> = from.difference(other).map(String::as_str).collect();
                let is_missing = !names.is_empty();
                is_missing.then(|| format!("{} manque en direction {headsign}", names.join(", ")))
            };
            let parts = [missing(&names_a, &names_b, &b.headsign), missing(&names_b, &names_a, &a.headsign)];
            let parts: Vec<String> = parts.into_iter().flatten().collect();
            if !parts.is_empty() {
                warnings.push(format!(
                    "Le texte indique « dans les deux sens » mais les arrêts supprimés de la ligne {} diffèrent : {}.",
                    a.line.line,
                    parts.join(" ; ")
                ));
            }
        }
    }

    // Les effets qui annoncent forcément des arrêts ou des courses en moins — ceux qu'un avertissement
    // relève quand rien ne les traduit. « Service modifié » ou « Arrêt déplacé » peuvent n'en rien dire.
    let label = match published.effect.as_deref() {
        Some("DETOUR") => Some("Déviation"),
        Some("NO_SERVICE") => Some("Aucun service"),
        _ => None,
    };
    let is_translated =
        groups.iter().any(|group| group.replaced_by.is_empty() && group.stops.iter().any(|stop| stop.removed))
            || trip_sets.iter().any(|set| set.enabled)
            || modification_count > 0;
    if let Some(label) = label.filter(|_| !is_translated) {
        warnings.push(format!(
            "L'effet « {label} » n'est traduit par aucun arrêt supprimé, aucune course annulée ni aucune modification \
             associée."
        ));
    }

    let unknown = trip_sets.iter().flat_map(|set| &set.departures).filter(|entry| !entry.known).count();
    if unknown > 0 {
        warnings.push(format!("{unknown} départ(s) annulé(s) ne figure(nt) plus au GTFS : ils n'annulent plus rien."));
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_read_as_french_dates() {
        assert_eq!(format_bound("2026-10-26"), "26/10");
        assert_eq!(format_bound("2026-10-26T08:30"), "26/10 à 08:30");
    }

    #[test]
    fn html_keeps_its_paragraphs_and_loses_its_tags() {
        let html = "<p>Arrêt&nbsp;<b>Gare</b> &amp; Mairie</p><ul><li class=\"x\">un</li><li>deux</li></ul>";
        assert_eq!(html_to_text(html), "Arrêt Gare & Mairie\n• un\n• deux");
    }
}

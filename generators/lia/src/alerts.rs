//! Les perturbations publiées par Cityway, converties en alertes.

use std::{collections::HashSet, sync::LazyLock, time::Duration};

use anyhow::{Context, Result, bail};
use gtfsrt_common::{
    feed::{Kind, Published, Section, SectionBuilder},
    gtfs_rt::{Alert, Effect, EntitySelector, TimeRange, TranslatedString, Translation},
    http, runtime,
};
use jiff::civil::DateTime;
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Deserializer};
use tokio::time::Instant;
use unicode_normalization::UnicodeNormalization;

use crate::{config::Config, sanitize_html::html_to_text};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const TIME_ZONE: &str = "Europe/Paris";
/// Le réseau LiA chez Cityway : une ligne d'un autre réseau n'a pas d'équivalent dans le GTFS.
const NETWORK_ID: i64 = 25;
const AGENCY_ID: &str = "LIA";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DisruptionsResponse {
    status_code: i64,
    message: Option<String>,
    #[serde(default)]
    data: Option<Vec<Disruption>>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Disruption {
    internal_id: i64,
    title: String,
    description: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    is_published: bool,
    effect: Option<DisruptionCode>,
    effective_start_date: Option<String>,
    effective_end_date: Option<String>,
    publication_start_date: Option<String>,
    publication_end_date: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    affected_lines: Vec<DisruptionLine>,
    #[serde(default, deserialize_with = "null_as_default")]
    affected_stops: Vec<DisruptionStop>,
    #[serde(default, deserialize_with = "null_as_default")]
    affected_networks: Vec<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct DisruptionCode {
    code: Option<String>,
}

#[derive(Deserialize)]
struct DisruptionStop {
    code: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DisruptionLine {
    code: String,
    network_id: Option<i64>,
    #[serde(default, deserialize_with = "null_as_default")]
    affected_directions: Vec<DisruptionDirection>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DisruptionDirection {
    internal_id: Option<i64>,
    #[serde(default, deserialize_with = "null_as_default")]
    affected_stops: Vec<DisruptionStop>,
}

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// L'effet d'une perturbation, lu dans son texte faute d'être renseigné par l'exploitant. La première
/// règle qui correspond l'emporte : un « Nouvel itinéraire » qui cite ses « arrêts provisoires » est
/// une déviation, pas un arrêt déplacé.
///
/// `None` désigne l'arrêt non desservi, dont l'effet dépend de ce que l'alerte cible (cf. `match_effect`).
static EFFECT_RULES: LazyLock<Vec<(Regex, Option<Effect>)>> = LazyLock::new(|| {
    [
        (
            r"\bascenseurs?\b|\bescalators?\b|escaliers? mecaniques?|accessibilite|\bpmr\b",
            Some(Effect::AccessibilityIssue),
        ),
        (
            r"interromp|ne circulen?t? pas|ne circuleront pas|aucun (bus|tram|service|vehicule)|suspendue?s?\b|pas de service|trafic coupe|(ligne|service) (non assuree?|supprimee?)",
            Some(Effect::NoService),
        ),
        (
            r"\bdevi(e|ee|es|ees|ation|ations)\b|nouvel itineraire|itineraire modifie|\bemprunte(ra|nt|ront)?\b",
            Some(Effect::Detour),
        ),
        (
            r"\breport(e|ee|es|ees)\b|\bdeplace(e|es|ees)?\b|(arret|poteau|terminus) provisoire|\btransfere(e|es|ees)?\b",
            Some(Effect::StopMoved),
        ),
        (r"non desservie?s?|pas desservie?s?|ne dessert (pas|plus)|ne desservira pas", None),
        (r"\bretards?\b|ralenti", Some(Effect::SignificantDelays)),
        (r"renfort|supplementaire|\bnavettes?\b", Some(Effect::AdditionalService)),
        (r"frequence reduite|service reduit|allege|reduction", Some(Effect::ReducedService)),
        (r"horaires? modifies?|modification|substitution", Some(Effect::ModifiedService)),
    ]
    // Les motifs s'appliquent à du texte sans accents : l'ASCII suffit à `\b`.
    .map(|(pattern, effect)| (Regex::new(&format!("(?-u){pattern}")).unwrap(), effect))
    .into()
});

pub async fn poll(client: &Client, config: &Config, feeds: &Published) {
    loop {
        let started_at = Instant::now();

        match fetch_alerts(client, &config.service_alerts_url).await {
            Ok(section) => feeds.set(Kind::ServiceAlerts, section),
            Err(cause) => eprintln!("✘ Service alerts poll failed, keeping last known feed: {cause:#}"),
        }

        runtime::rest(config.alerts_poll_interval.saturating_sub(started_at.elapsed())).await;
    }
}

async fn fetch_alerts(client: &Client, url: &str) -> Result<Section> {
    let response = http::fetch(client, url, REQUEST_TIMEOUT).await?;
    let payload: DisruptionsResponse = serde_json::from_slice(&response).context("Unexpected disruptions response")?;
    let disruptions = match payload.data {
        Some(data) if payload.status_code == 200 => data,
        _ => bail!(
            "Disruptions API answered with status {} ({})",
            payload.status_code,
            payload.message.as_deref().unwrap_or("no message")
        ),
    };

    let now = runtime::now();
    let mut section = SectionBuilder::default();
    for disruption in disruptions.iter().filter(|disruption| disruption.is_published) {
        let publication_end = to_epoch(disruption.publication_end_date.as_deref())?;
        if publication_end.is_none_or(|end| end >= now as u64) {
            section.push(&format!("SA:{}", disruption.internal_id), &to_alert(disruption)?);
        }
    }
    Ok(section.finish(now))
}

/// `active_period` est déprécié par la spécification, mais reste le seul champ que lisent la plupart des clients.
fn to_alert(disruption: &Disruption) -> Result<Alert> {
    let informed_entity = informed_entities(disruption);
    let description = html_to_text(disruption.description.as_deref().unwrap_or_default());
    let effect = match_effect(disruption, &description, &informed_entity);

    let active_period = to_time_range(&disruption.effective_start_date, &disruption.effective_end_date)?;
    let communication_period = to_time_range(&disruption.publication_start_date, &disruption.publication_end_date)?;

    Ok(Alert {
        active_period: active_period.into_iter().collect(),
        communication_period: communication_period.into_iter().collect(),
        informed_entity,
        effect: Some(effect.into()),
        header_text: Some(in_french(disruption.title.clone())),
        description_text: (!description.is_empty()).then(|| in_french(description)),
        ..Default::default()
    })
}

fn in_french(text: String) -> TranslatedString {
    TranslatedString { translation: vec![Translation { text: Some(text), language: Some("fr".to_owned()) }] }
}

/// Ce que la perturbation cible. Les identifiants Cityway sont ceux du GTFS : le `code` d'une ligne
/// est son `route_id`, le `code` d'un arrêt son `stop_id`, et ses sens 1 et 2 sont les `direction_id`
/// 0 et 1.
///
/// Un sens qui cite des arrêts ne concerne qu'eux ; une ligne citée dans tous ses sens sans arrêt la
/// concerne tout entière.
fn informed_entities(disruption: &Disruption) -> Vec<EntitySelector> {
    // (agency_id, route_id, direction_id, stop_id)
    type Target<'a> = (Option<&'a str>, Option<&'a str>, Option<u32>, Option<&'a str>);
    let mut targets: Vec<Target> = Vec::new();

    for line in disruption.affected_lines.iter().filter(|line| line.network_id == Some(NETWORK_ID)) {
        let route_id = Some(line.code.as_str());
        let directions: Vec<(u32, &[DisruptionStop])> = line
            .affected_directions
            .iter()
            .filter_map(|direction| match direction.internal_id {
                Some(1) => Some((0, direction.affected_stops.as_slice())),
                Some(2) => Some((1, direction.affected_stops.as_slice())),
                _ => None,
            })
            .collect();

        let covers = |id: u32| directions.iter().any(|(direction_id, _)| *direction_id == id);
        let whole_line = directions.iter().all(|(_, stops)| stops.is_empty()) && covers(0) == covers(1);
        if whole_line {
            targets.push((None, route_id, None, None));
            continue;
        }

        for (direction_id, stops) in directions {
            if stops.is_empty() {
                targets.push((None, route_id, Some(direction_id), None));
            }
            targets.extend(stops.iter().map(|stop| (None, route_id, Some(direction_id), Some(stop.code.as_str()))));
        }
    }

    targets.extend(disruption.affected_stops.iter().map(|stop| (None, None, None, Some(stop.code.as_str()))));

    if !disruption.affected_networks.is_empty() || targets.is_empty() {
        targets.push((Some(AGENCY_ID), None, None, None));
    }

    // Un même arrêt peut revenir dans plusieurs sens d'une ligne qui le dessert dans les deux.
    let mut seen = HashSet::new();
    targets.retain(|target| seen.insert(*target));

    targets
        .into_iter()
        .map(|(agency_id, route_id, direction_id, stop_id)| EntitySelector {
            agency_id: agency_id.map(str::to_owned),
            route_id: route_id.map(str::to_owned),
            direction_id,
            stop_id: stop_id.map(str::to_owned),
            ..Default::default()
        })
        .collect()
}

fn match_effect(disruption: &Disruption, description: &str, informed_entity: &[EntitySelector]) -> Effect {
    let upstream = disruption.effect.as_ref().and_then(|effect| effect.code.as_deref());
    if let Some(effect) = upstream.and_then(effect_from_upstream) {
        return effect;
    }

    // Le titre résume l'effet ; la description, plus bavarde, ne sert qu'à défaut.
    for text in [&disruption.title, description] {
        let normalized = normalize(text);
        let Some((_, effect)) = EFFECT_RULES.iter().find(|(pattern, _)| pattern.is_match(&normalized)) else {
            continue;
        };

        return match effect {
            Some(effect) => *effect,
            // Un arrêt non desservi : sans arrêt ciblé, NO_SERVICE se lirait sur tout le sens de la ligne.
            None if informed_entity.iter().any(|entity| entity.stop_id.as_deref().is_some_and(|id| !id.is_empty())) => {
                Effect::NoService
            }
            None => Effect::ReducedService,
        };
    }

    Effect::UnknownEffect
}

/// L'effet GTFS-RT depuis le code que Cityway renseigne pour d'autres exploitants,
/// tantôt tel quel (`STOP_MOVED`), tantôt en PascalCase (`OtherEffect`).
fn effect_from_upstream(code: &str) -> Option<Effect> {
    let mut name = String::with_capacity(code.len() + 2);
    let mut after_lowercase = false;
    for character in code.chars() {
        if after_lowercase && character.is_ascii_uppercase() {
            name.push('_');
        }
        after_lowercase = character.is_ascii_lowercase();
        name.push(character.to_ascii_uppercase());
    }
    Effect::from_name(&name)
}

/// Le texte en minuscules, sans accents ni apostrophes typographiques, pour la recherche de mots-clés.
fn normalize(text: &str) -> String {
    static DIACRITIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Diacritic}").unwrap());

    let decomposed: String = text.nfd().collect();
    DIACRITIC.replace_all(&decomposed, "").replace(['’', '‘'], "'").to_lowercase()
}

/// Les dates Cityway sont locales et sans décalage : « 2026-04-28T08:45:00 ».
fn to_epoch(date: Option<&str>) -> Result<Option<u64>> {
    let Some(date) = date.filter(|date| !date.is_empty()) else { return Ok(None) };
    let instant = date
        .parse::<DateTime>()
        .and_then(|date| date.in_tz(TIME_ZONE))
        .with_context(|| format!("Invalid disruption date '{date}'"))?;
    Ok(Some(instant.timestamp().as_second().try_into()?))
}

fn to_time_range(start: &Option<String>, end: &Option<String>) -> Result<Option<TimeRange>> {
    let range = TimeRange { start: to_epoch(start.as_deref())?, end: to_epoch(end.as_deref())? };
    Ok((range.start.is_some() || range.end.is_some()).then_some(range))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disruption(json: serde_json::Value) -> Disruption {
        let mut base = serde_json::json!({ "internalId": 1, "title": "Info", "isPublished": true });
        base.as_object_mut().unwrap().extend(json.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    fn targets(json: serde_json::Value) -> Vec<String> {
        informed_entities(&disruption(json))
            .iter()
            .map(|e| {
                let direction = e.direction_id.map(|id| id.to_string()).unwrap_or_default();
                let [agency, route, stop] =
                    [&e.agency_id, &e.route_id, &e.stop_id].map(|id| id.as_deref().unwrap_or_default());
                format!("{agency}|{route}|{direction}|{stop}")
            })
            .collect()
    }

    #[test]
    fn targets_lines_directions_stops_or_the_network() {
        let line = |directions: serde_json::Value| {
            serde_json::json!({ "affectedLines": [
                { "code": "A", "networkId": 25, "affectedDirections": directions },
                { "code": "Z", "networkId": 1, "affectedDirections": [] },
            ] })
        };
        let empty = |id| serde_json::json!({ "internalId": id, "affectedStops": [] });

        assert_eq!(targets(serde_json::json!({ "affectedLines": null })), ["LIA|||"]);
        assert_eq!(targets(line(serde_json::json!([]))), ["|A||"]);
        assert_eq!(targets(line(serde_json::json!([empty(1), empty(2)]))), ["|A||"]);
        assert_eq!(targets(line(serde_json::json!([empty(2)]))), ["|A|1|"]);
        let stops = serde_json::json!({ "internalId": 1, "affectedStops": [{ "code": "10" }, { "code": "10" }] });
        assert_eq!(targets(line(serde_json::json!([stops, empty(2)]))), ["|A|0|10", "|A|1|"]);
    }

    #[test]
    fn matches_effects() {
        let effect = |json| {
            let disruption = disruption(json);
            match_effect(&disruption, "", &informed_entities(&disruption))
        };
        let titled = |title: &str| serde_json::json!({ "title": title });

        assert_eq!(effect(titled("Ligne A déviée")), Effect::Detour);
        assert_eq!(effect(titled("Nouvel itinéraire et arrêts provisoires")), Effect::Detour);
        assert_eq!(effect(titled("Arrêt non desservi")), Effect::ReducedService);
        assert_eq!(effect(titled("Bonne année")), Effect::UnknownEffect);
        let stop = serde_json::json!({ "title": "Arrêt non desservi", "affectedStops": [{ "code": "1" }] });
        assert_eq!(effect(stop), Effect::NoService);
        let upstream = serde_json::json!({ "title": "Déviation", "effect": { "code": "OtherEffect" } });
        assert_eq!(effect(upstream), Effect::OtherEffect);
    }

    #[test]
    fn reads_local_dates() {
        assert_eq!(to_epoch(Some("2026-04-28T08:45:00")).unwrap(), Some(1_777_358_700));
        assert_eq!(to_epoch(Some("2026-12-21T08:45:00")).unwrap(), Some(1_797_839_100));
        assert_eq!(to_epoch(None).unwrap(), None);
        assert!(to_epoch(Some("demain")).is_err());
    }
}

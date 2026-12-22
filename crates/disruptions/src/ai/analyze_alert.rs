use std::path::PathBuf;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Duration;
use std::{fs, io};

use anthropic::ClientBuilder;
use anthropic::types::messages::{JsonOutputFormat, MessageCreateParams, MessageParam, OutputConfig};
use anyhow::Result;
use futures_util::future::join_all;
use regex::Regex;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::ANTHROPIC_MODEL;
use crate::gtfs_rt::static_gtfs::RouteDirection;
use crate::gtfs_rt::stop_names::{normalize_stop_name, stop_name_matches};
use crate::utils::collections::{Id, Map};

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertRouteContext {
    pub route_id: Id,
    pub short_name: String,
    pub directions: Vec<RouteDirection>,
}

#[derive(Clone, Debug)]
pub struct AlertInput {
    pub id: String,
    pub header_text: String,
    pub description_text: String,
    pub routes: Vec<AlertRouteContext>,
    /// Date du jour (ISO AAAA-MM-JJ) pour lever les ambiguïtés de dates relatives / années à 2 chiffres.
    pub today: String,
}

/// Un arrêt supprimé (ou une plage d'arrêts), avec les lignes/sens concernés. `to_stop_name` non vide =
/// plage « de `stop_name` à `to_stop_name` » (tous les arrêts intermédiaires de l'itinéraire sont aussi
/// supprimés).
///
/// `interruption` distingue une CIRCULATION COUPÉE entre deux points (« ligne interrompue entre X et
/// Y ») d'arrêts simplement sautés (« arrêts non desservis de X à Y ») : dans le premier cas les
/// véhicules font demi-tour aux bornes citées, qui restent donc desservies en terminus provisoire —
/// sauf celle qui est déjà un terminus de la ligne, au-delà de laquelle il n'y a plus rien à
/// desservir. Le tri se fait en aval (cf. `resolve_removed_stop`), seul à connaître les itinéraires.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RemovedStop {
    pub stop_name: String,
    pub to_stop_name: String,
    pub interruption: bool,
    pub routes: Vec<RemovedStopRoute>,
}

/// Une ligne qui perd l'arrêt, et le sens — `None` = les deux.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovedStopRoute {
    pub route_id: String,
    pub direction_id: Option<i64>,
}

/// Tranche horaire quotidienne (heures locales) d'une perturbation récurrente. `to` <= `from`
/// signifie que la tranche passe minuit (elle se termine le lendemain matin).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DailyWindow {
    pub from: String,
    pub to: String,
}

/// Période d'effet de la perturbation, extraite du texte. `None` = non précisé / ouvert.
/// Les bornes valent soit `AAAA-MM-JJ` (journée entière, fin incluse), soit `AAAA-MM-JJTHH:MM`
/// (instant exact, fin exclue). `daily_window` restreint la période à une tranche horaire répétée chaque
/// jour de l'enveloppe.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AlertPeriod {
    pub start: Option<String>,
    pub end: Option<String>,
    pub daily_window: Option<DailyWindow>,
}

/// Une entrée par plage de dates DISJOINTE (« du 17 au 21 et les 24 et 25 août » en donne deux) : la
/// perturbation est active dès que l'une d'elles l'est. Liste vide = aucune borne connue, donc toujours
/// active.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertAnalysis {
    pub removed_stops: Vec<RemovedStop>,
    pub periods: Vec<AlertPeriod>,
}

// Chaque appel porte plusieurs alertes : le schéma renvoie un résultat par alerte, identifié par
// l'`id` fourni en entrée.
const BATCH_SCHEMA: &str = include_str!("alert-schema.json");

/// Les analyses déjà rendues par l'IA, persistées : aucun réappel au redémarrage pour une alerte
/// inchangée.
#[derive(Default)]
pub struct AnalysisCache {
    entries: Map<String, CachedAnalysis>,
    path: PathBuf,
    dirty: bool,
}

#[derive(Serialize, Deserialize)]
struct CachedAnalysis {
    hash: String,
    result: AlertAnalysis,
}

impl AnalysisCache {
    /// Charge le cache persistant depuis le disque au démarrage. Une entrée illisible est ignorée.
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let entries = match read_entries(&path) {
            Ok(entries) => {
                println!("✓ Loaded {} cached alert analyses.", entries.len());
                entries
            }
            Err(cause) => {
                let missing = cause.downcast_ref::<io::Error>().is_some_and(|io| io.kind() == io::ErrorKind::NotFound);
                if !missing {
                    eprintln!("✘ Failed to read alert cache — starting fresh. {cause:#}");
                }
                Map::default()
            }
        };
        Self { entries, path, dirty: false }
    }

    /// Supprime du cache les alertes qui ne sont plus présentes dans le flux.
    pub fn prune(&mut self, current_ids: &FxHashSet<String>) {
        let before = self.entries.len();
        self.entries.retain(|id, _| current_ids.contains(id));
        self.dirty |= self.entries.len() != before;
    }

    /// Écrit le cache sur disque s'il a changé.
    pub fn flush(&mut self) {
        if !self.dirty {
            return;
        }
        let written = self.path.parent().map_or(Ok(()), fs::create_dir_all).and_then(|()| {
            let json = serde_json::to_vec(&self.entries)?;
            fs::write(&self.path, json)
        });
        match written {
            Ok(()) => self.dirty = false,
            Err(cause) => eprintln!("✘ Failed to persist alert cache: {cause}"),
        }
    }

    /// Les analyses que le cache sert sans appel à l'IA : celles des alertes dont le texte et le contexte
    /// n'ont pas changé (hash inchangé). Les autres sont absentes du résultat.
    pub fn analyses(&self, alerts: &[AlertInput]) -> FxHashMap<String, AlertAnalysis> {
        let known = alerts.iter().filter_map(|alert| {
            let cached = self.entries.get(&alert.id).filter(|cached| cached.hash == hash_alert(alert))?;
            // Le cache conserve la sortie brute de l'IA : les garde-fous sont réappliqués à chaque fois,
            // pour qu'une correction de leur logique profite aussi aux alertes déjà analysées.
            Some((alert.id.clone(), apply_guards(&cached.result, alert)))
        });
        known.collect()
    }

    /// Les alertes qu'il reste à soumettre à l'IA (cf. [`request_analyses`]).
    pub fn missing(&self, alerts: &[AlertInput]) -> Vec<AlertInput> {
        let known =
            |alert: &AlertInput| self.entries.get(&alert.id).is_some_and(|cached| cached.hash == hash_alert(alert));
        alerts.iter().filter(|alert| !known(alert)).cloned().collect()
    }

    // Mise en cache uniquement des alertes réellement renvoyées : une troncature ou une
    // erreur ne fige pas un résultat vide (elles seront réanalysées au prochain changement).
    pub fn store(&mut self, alerts: &[AlertInput], mut analyses: FxHashMap<String, AlertAnalysis>) {
        for alert in alerts {
            if let Some(result) = analyses.remove(&alert.id) {
                self.entries.insert(alert.id.clone(), CachedAnalysis { hash: hash_alert(alert), result });
                self.dirty = true;
            }
        }
    }
}

fn read_entries(path: &PathBuf) -> Result<Map<String, CachedAnalysis>> {
    let raw: Map<String, Value> = serde_json::from_slice(&fs::read(path)?)?;
    let entries = raw.into_iter().filter_map(|(id, entry)| Some((id, serde_json::from_value(entry).ok()?)));
    Ok(entries.collect())
}

/// Relectures du texte appliquées à la sortie brute de l'IA : on écarte d'abord ce que le texte ne
/// cite que comme destination, puis on relit le sens de ce qui reste.
fn apply_guards(analysis: &AlertAnalysis, alert: &AlertInput) -> AlertAnalysis {
    let mut analysis = analysis.clone();
    drop_destinations(&mut analysis, alert);
    resolve_directions(&mut analysis, alert);
    analysis
}

// ---

/// Nombre d'alertes envoyées par appel. Le modèle décroche sur un lot trop gros : à une quarantaine
/// d'alertes en un seul appel, sa sortie varie d'un run à l'autre — sur les alertes qui visent
/// plusieurs lignes, des lignes entières disparaissent des arrêts supprimés ou changent de sens. Le
/// surcoût du découpage ne se paie qu'aux changements du flux, le cache servant tout le reste.
const BATCH_SIZE: usize = 10;

/// Analyse un lot d'alertes en le découpant en appels de `BATCH_SIZE`. Les appels sont
/// indépendants et partent ensemble : l'échec de l'un n'emporte pas les autres, et les alertes qu'il
/// portait seront simplement réanalysées au prochain poll.
pub async fn request_analyses(prompt: &str, alerts: &[AlertInput]) -> FxHashMap<String, AlertAnalysis> {
    if client().is_none() {
        return FxHashMap::default();
    }
    let chunks: Vec<&[AlertInput]> = alerts.chunks(BATCH_SIZE).collect();
    println!("➔ Analyzing {} alerts in {} batch(es).", alerts.len(), chunks.len());

    let analyses = join_all(chunks.into_iter().map(async |chunk| {
        request_batch(prompt, chunk).await.unwrap_or_else(|cause| {
            eprintln!("✘ Alert batch analysis failed: {cause:#}");
            Vec::new()
        })
    }));
    analyses.await.into_iter().flatten().collect()
}

async fn request_batch(prompt: &str, alerts: &[AlertInput]) -> Result<Vec<(String, AlertAnalysis)>> {
    let Some(client) = client() else { return Ok(Vec::new()) };

    let payload: Vec<Value> = alerts
        .iter()
        .map(|alert| {
            json!({
                "id": alert.id,
                "headerText": alert.header_text,
                "descriptionText": alert.description_text,
                "routes": alert.routes,
            })
        })
        .collect();
    let user_content = [
        format!("Date du jour : {}", alerts.first().map_or("", |alert| &alert.today)),
        String::new(),
        "Alertes à analyser (chaque objet : id, headerText, descriptionText, routes[routeId, nom, sens/terminus]) :"
            .to_owned(),
        serde_json::to_string(&payload)?,
    ]
    .join("\n");

    let schema: Value = serde_json::from_str(BATCH_SCHEMA)?;
    let params = MessageCreateParams::new(ANTHROPIC_MODEL, [MessageParam::user(user_content)], 16_000)
        .system(prompt)
        .output_config(OutputConfig::new().format(JsonOutputFormat::new(schema)));
    let text = client.messages().create(params).await?.text();
    if text.is_empty() {
        return Ok(Vec::new());
    }

    let parsed: Value = serde_json::from_str(&text)?;
    let results = parsed["results"].as_array().into_iter().flatten();
    Ok(results.filter_map(|item| Some((item["id"].as_str()?.to_owned(), normalize_analysis(item)))).collect())
}

// --- Relecture du sens dans le texte
//
// Le modèle rattache parfois à une ligne la direction déduite pour une AUTRE ligne de la même alerte
// (« F8 : Terminus à l'arrêt Rue du 8-Mai… » / « 43 : Déviation dans les deux sens… ») : l'arrêt n'est
// alors supprimé que dans un sens. Le texte, lui, est explicite — on le relit donc après coup, sur la
// sortie de l'IA comme sur celle relue du cache.
//
// La lecture se fait au grain de la CLAUSE, car une même phrase mêle les deux cas : « Arrêts non
// desservis Place Ferrer et Emile Zola dans les deux sens, Complexe Sportif vers Pôle Multimodal ».
//
// Une clause porte parfois PLUSIEURS mentions de sens, chacune ne valant que pour le groupe d'arrêts
// qui la précède (« arrêts non desservis Douaumont et Gare de St Etienne vers Gare de St Etienne et
// de Gare de St Etienne à Corneille vers Les Bouttières ») : on les repère donc avec leur position.

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid pattern")
}

/// Mention explicite d'une perturbation bidirectionnelle.
static BOTH_DIRECTIONS: LazyLock<Regex> = LazyLock::new(|| regex(r"\bdans les (?:deux|2) sens\b"));

/// Toute mention de sens : les deux sens, ou l'amorce d'une destination (« vers … », « en direction de … »).
static DIRECTION_MENTION: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\bdans les (?:deux|2) sens\b|\b(?:vers|en direction(?: des| du| de)?)\b\s*"));

/// Longueur maximale d'un préfixe de lignes (« Lignes 13-14 : ») — au-delà, le « : » sépare de la prose.
const MAX_PREFIX_LENGTH: usize = 40;

/// Sens exprimé par une clause : les deux sens, ou une destination à rapprocher des terminus.
#[derive(Debug, PartialEq)]
enum ClauseDirection {
    Both,
    Towards(String),
}

/// Mention de sens et sa position dans la clause : elle qualifie les arrêts qui la PRÉCÈDENT.
#[derive(Debug, PartialEq)]
struct DirectionMention {
    index: usize,
    direction: ClauseDirection,
}

/// Un fragment de phrase, avec les lignes qu'il vise et les sens qu'il exprime.
struct Clause {
    /// Texte normalisé, pour y retrouver les noms d'arrêts.
    text: Arc<str>,
    /// Puce d'origine : le contexte le plus proche prime sur les mentions des autres puces.
    bullet: usize,
    /// Lignes visées par le préfixe de la puce (`None` = toute l'alerte).
    route_ids: Option<Vec<Id>>,
    /// Mentions de sens portées par la clause, dans l'ordre du texte. Vide si elle n'en exprime aucun.
    directions: Vec<DirectionMention>,
}

/// Réécrit le sens des arrêts supprimés à partir du texte, quand celui-ci le dit sans ambiguïté. Corrige
/// aussi bien un sens unique attribué à tort (« dans les deux sens » → `None`) qu'un « any » trop large
/// (« Complexe Sportif vers Pôle Multimodal » → le sens de ce terminus).
///
/// Volontairement prudent : on s'abstient dès que le texte est illisible ou que ses mentions se
/// contredisent, l'analyse de l'IA faisant alors foi.
fn resolve_directions(analysis: &mut AlertAnalysis, alert: &AlertInput) {
    if analysis.removed_stops.is_empty() {
        return;
    }

    let clauses = split_clauses(&format!("{}\n{}", alert.header_text, alert.description_text), &alert.routes);
    if clauses.iter().all(|clause| clause.directions.is_empty()) {
        return;
    }

    for removed_stop in &mut analysis.removed_stops {
        let names = [&removed_stop.stop_name, &removed_stop.to_stop_name].map(|name| normalize_stop_name(name));
        let names: Vec<&str> = names.iter().map(|name| &**name).filter(|name| !name.is_empty()).collect();
        if names.is_empty() {
            continue;
        }
        for route in &mut removed_stop.routes {
            let context = alert.routes.iter().find(|context| *context.route_id == *route.route_id);
            if let Some(direction_id) = context.and_then(|context| text_direction(&clauses, &names, context)) {
                route.direction_id = direction_id;
            }
        }
    }
}

/// Sens que le texte donne à cet arrêt sur cette ligne — `Some(None)` : les deux —, `None` s'il n'en donne
/// pas de lisible. On lit d'abord les clauses qui CITENT l'arrêt, puis le reste de leur puce, puis les
/// mentions générales : le contexte le plus proche prime (« 43 : Déviation dans les deux sens, arrêts non
/// desservis de X à Y » porte le sens dans une clause, les arrêts dans l'autre).
fn text_direction(clauses: &[Clause], names: &[&str], route: &AlertRouteContext) -> Option<Option<i64>> {
    let applies = |clause: &&Clause| clause.route_ids.as_ref().is_none_or(|ids| ids.contains(&route.route_id));
    let cites = |clause: &&Clause| names.iter().any(|name| clause.text.contains(name));

    let (citing, others): (Vec<&Clause>, Vec<&Clause>) = clauses.iter().filter(applies).partition(cites);
    // Arrêt introuvable dans le texte (libellé reformulé par l'IA) : rien ne dit quelle mention le vise.
    if citing.is_empty() {
        return None;
    }

    let bullets: FxHashSet<usize> = citing.iter().map(|clause| clause.bullet).collect();
    let (nearby, distant): (Vec<&Clause>, Vec<&Clause>) =
        others.into_iter().partition(|clause| bullets.contains(&clause.bullet));

    // Une clause qui cite l'arrêt ne vaut que par la mention qui le qualifie ; les autres, plus
    // lointaines, pèsent de toutes leurs mentions (une seule, le plus souvent).
    let mut found = FxHashSet::default();
    for mention in citing.iter().filter_map(|clause| qualifying_mention(clause, names)) {
        // La clause CITE l'arrêt et lui donne un sens qu'on ne sait pas lire : se rabattre sur un
        // contexte plus large dirait autre chose qu'elle. Plus loin, en revanche, une mention
        // illisible (« déviation vers Collège J. Verne ») ne doit pas masquer celles qui sont claires.
        found.insert(clause_direction(&mention.direction, route)?);
    }
    for level in [nearby, distant] {
        if !found.is_empty() {
            break;
        }
        let mentions = level.iter().flat_map(|clause| &clause.directions);
        found.extend(mentions.filter_map(|mention| clause_direction(&mention.direction, route)));
    }

    // Mentions contradictoires → prudence.
    if found.len() == 1 { found.into_iter().next() } else { None }
}

/// La mention de sens qui, dans cette clause, qualifie ces arrêts : celle qui SUIT le dernier d'entre
/// eux, car le réseau écrit la destination après le groupe qu'elle concerne (« … Douaumont et Gare de
/// St Etienne vers Gare de St Etienne et de Gare de St Etienne à Corneille vers Les Bouttières » donne
/// le premier « vers » à Douaumont, le second à la plage). À défaut, la dernière mention qui les
/// précède — une clause n'en porte le plus souvent qu'une, dont la place ne change alors rien.
fn qualifying_mention<'a>(clause: &'a Clause, names: &[&str]) -> Option<&'a DirectionMention> {
    // Première occurrence de chaque extrémité : un nom répété plus loin l'est dans la destination
    // d'un « vers » ou dans une autre plage, pas dans le groupe qu'on cherche à situer.
    let position = names.iter().filter_map(|name| clause.text.find(name)).max();
    let following = clause.directions.iter().find(|mention| position.is_none_or(|position| mention.index > position));
    following.or(clause.directions.last())
}

/// Traduit le sens d'une clause pour une ligne donnée — `Some(None)` : les deux. Une destination ne vaut
/// que pour les lignes dont elle est un terminus : dans un lot de lignes (« F3-310-311 : … Complexe Sportif
/// vers Pôle Multimodal / Tourville »), chacune est confrontée à SES propres headsigns, et celles qui ne
/// vont ni à l'une ni à l'autre des destinations restent indéterminées.
fn clause_direction(direction: &ClauseDirection, route: &AlertRouteContext) -> Option<Option<i64>> {
    let ClauseDirection::Towards(towards) = direction else { return Some(None) };

    let mut matches = route.directions.iter().filter(|candidate| {
        candidate
            .headsigns
            .iter()
            .any(|headsign| stop_name_matches(&normalize_stop_name(headsign_name(headsign)), towards))
    });
    // Les deux sens reconnus (terminus cités de part et d'autre) → indécidable, on n'invente pas.
    let only = matches.next()?;
    if matches.next().is_some() { None } else { Some(Some(only.direction_id)) }
}

/// Commune que le GTFS accole en capitales à un terminus (« Pôle Multimodal OISSEL »).
static TRAILING_LOCALITY: LazyLock<Regex> = LazyLock::new(|| regex(r"\s+\p{Lu}[\p{Lu}0-9'’\-\s]*$"));

/// Nom du terminus, débarrassé de sa commune.
fn headsign_name(headsign: &str) -> &str {
    let name = TRAILING_LOCALITY.find(headsign).map_or(headsign, |locality| &headsign[..locality.start()]).trim();
    if name.is_empty() { headsign } else { name }
}

/// Découpe le texte en clauses : d'abord les puces — dont on lit l'éventuel préfixe de lignes, qui vaut
/// pour toute la puce — puis les fragments séparés par une virgule, un point-virgule ou un point.
fn split_clauses(text: &str, routes: &[AlertRouteContext]) -> Vec<Clause> {
    let mut clauses = Vec::new();
    let bullets = text.split(['\n', '•']).map(str::trim).filter(|bullet| !bullet.is_empty());
    for (bullet, segment) in bullets.enumerate() {
        let route_ids = route_prefix(segment, routes);
        for fragment in split_fragments(segment) {
            let text = normalize_stop_name(fragment);
            if !text.is_empty() {
                let directions = parse_directions(&text);
                clauses.push(Clause { text, bullet, route_ids: route_ids.clone(), directions });
            }
        }
    }
    clauses
}

/// Sépare deux clauses d'une même puce. Le point ne coupe que s'il termine une phrase : ni celui d'une
/// initiale (« rue G. Gaillard », « Collège J. Verne »), ni celui d'une date (« 12.01.2025 »), sans quoi
/// la mention de sens serait tronquée et deviendrait illisible.
fn split_fragments(segment: &str) -> Vec<&str> {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut fragments = Vec::new();
    let mut start = 0;
    let (mut before_last, mut last) = (None, None);
    for (index, c) in segment.char_indices() {
        let separates = match c {
            ',' | ';' => true,
            '.' => {
                let initial = last.is_some_and(|letter: char| {
                    letter.is_alphabetic() && is_word(letter) != before_last.is_some_and(is_word)
                });
                !initial && segment[index + 1..].chars().next().is_none_or(char::is_whitespace)
            }
            _ => false,
        };
        if separates {
            fragments.push(&segment[start..index]);
            start = index + c.len_utf8();
        }
        (before_last, last) = (last, Some(c));
    }
    fragments.push(&segment[start..]);
    fragments
}

/// Mentions de sens d'une clause (texte normalisé), dans l'ordre du texte. La destination d'un « vers »
/// s'arrête à la mention SUIVANTE, et non à la fin de la clause : sans cela, une phrase qui enchaîne
/// deux groupes (« … vers Gare de St Etienne et de Gare de St Etienne à Corneille vers Les Bouttières »)
/// donnerait une destination couvrant les deux terminus de la ligne, donc illisible.
fn parse_directions(text: &str) -> Vec<DirectionMention> {
    let matches: Vec<regex::Match> = DIRECTION_MENTION.find_iter(text).collect();
    let mentions = matches.iter().enumerate().filter_map(|(position, mention)| {
        let index = mention.start();
        if BOTH_DIRECTIONS.is_match(mention.as_str()) {
            return Some(DirectionMention { index, direction: ClauseDirection::Both });
        }
        let end = matches.get(position + 1).map_or(text.len(), regex::Match::start);
        let towards = text[mention.end()..end].trim();
        (!towards.is_empty())
            .then(|| DirectionMention { index, direction: ClauseDirection::Towards(towards.to_owned()) })
    });
    mentions.collect()
}

/// Lignes visées par un segment préfixé (« 43 : … », « Lignes 13-14 : … »), ou `None` s'il vaut pour
/// toute l'alerte. Le préfixe n'est retenu que si TOUS ses mots désignent une ligne de l'alerte : sinon
/// le « : » sépare simplement de la prose (« Arrêts non desservis : de Beauvoisine à Foyer Municipal »).
fn route_prefix(segment: &str, routes: &[AlertRouteContext]) -> Option<Vec<Id>> {
    let (prefix, _) = segment.split_once(':')?;
    if prefix.encode_utf16().count() > MAX_PREFIX_LENGTH {
        return None;
    }

    let prefix = normalize_stop_name(prefix);
    let tokens = prefix.split(' ').filter(|token| !matches!(*token, "" | "ligne" | "lignes"));
    let route_ids: Option<Vec<Id>> = tokens
        .map(|token| {
            // Le nom exact d'abord : « T1 » et « F1 » ont le même numéro, et l'alerte cite souvent les deux.
            let named = routes.iter().find(|route| *normalize_stop_name(&route.short_name) == *token);
            let matching = named.or_else(|| {
                let number = line_number(token)?;
                routes.iter().find(|route| line_number(&route.short_name).as_ref() == Some(&number))
            });
            matching.map(|route| route.route_id.clone())
        })
        .collect();
    route_ids.filter(|route_ids| !route_ids.is_empty())
}

/// Numéro comparable d'une ligne : « F8 », « 08 » et « T8 » donnent tous « 8 ». `None` si ce n'en est pas une.
fn line_number(label: &str) -> Option<String> {
    let label = normalize_stop_name(label);
    let digits = label.trim_start_matches(|c: char| c.is_ascii_lowercase());
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(digits.trim_start_matches('0').to_owned()).filter(|number| !number.is_empty())
}

// --- Destinations prises pour des arrêts supprimés
//
// Une alerte qui vise plusieurs lignes énumère derrière un SEUL « vers » une destination par ligne
// (« Complexe Sportif vers Pôle Multimodal / Tourville, Pôle Multimodal-Cotoni et Champ de Foire ») :
// le modèle prend celles qui suivent la première pour de nouveaux arrêts supprimés, et annonce ainsi
// un terminus supprimé dans le sens même qui y mène.
//
// On écarte donc l'arrêt supprimé qui est un TERMINUS d'une des lignes de l'alerte et que le texte ne
// cite QUE dans le sillage d'un « vers ». Les deux conditions comptent : ailleurs qu'après un « vers »
// un terminus peut être réellement supprimé, et derrière un « vers » un nom qui n'est le terminus
// d'aucune ligne de l'alerte n'a rien d'une destination.

/// Élément de texte autonome. Une destination ne déborde pas de l'élément où elle est écrite : les
/// balises HTML de la description bornent l'énumération autant que les retours à la ligne, chaque
/// puce du réseau étant un `<li>` distinct.
static TEXT_ELEMENT: LazyLock<Regex> = LazyLock::new(|| regex(r"[\n•]|<[^>]*>"));

/// Reprise d'un groupe d'arrêts derrière une destination : l'énumération des terminus s'y arrête
/// (« … vers Pôle Multimodal, arrêt Champ des Oiseaux non desservi »).
static GROUP_RESUMPTION: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"\b(?:arret|arrets|non|ne|sans|supprim\w*|ferm\w*|desserv\w*|dessert|interrompu\w*|devi\w*",
        r"|terminus|circulation|trafic)\b",
    ))
});

/// Ouverture (« de ») et charnière (« à ») d'une plage : ce qui suit décrit des arrêts, pas des terminus.
static RANGE_OPENER: LazyLock<Regex> = LazyLock::new(|| regex(r"\bde\b"));
static RANGE_LINK: LazyLock<Regex> = LazyLock::new(|| regex(r"\ba\b"));

/// Un élément de texte normalisé et les tranches où il énumère des destinations.
struct TextElement {
    text: Arc<str>,
    destinations: Vec<(usize, usize)>,
}

/// Retire les arrêts supprimés que le texte ne cite que comme destination d'un « vers ». Volontairement
/// prudent : on ne retire qu'un nom qui est terminus d'une ligne de l'alerte, seul cas où une lecture
/// en destination est certaine.
fn drop_destinations(analysis: &mut AlertAnalysis, alert: &AlertInput) {
    if analysis.removed_stops.is_empty() {
        return;
    }

    let elements = split_elements(&format!("{}\n{}", alert.header_text, alert.description_text));
    if elements.iter().all(|element| element.destinations.is_empty()) {
        return;
    }

    analysis.removed_stops.retain(|removed_stop| {
        // Une plage « de X à Y » se donne pour ce qu'elle est : aucune énumération de destinations ne
        // s'écrit ainsi, ses deux bornes sont donc bien des arrêts.
        if !removed_stop.to_stop_name.is_empty() {
            return true;
        }
        let name = normalize_stop_name(&removed_stop.stop_name);
        !is_terminus(&name, &alert.routes) || !cited_only_as_destination(&name, &elements)
    });
}

/// Découpe le texte en éléments normalisés, chacun avec ses tranches de destinations.
fn split_elements(text: &str) -> Vec<TextElement> {
    let elements = TEXT_ELEMENT.split(text).map(normalize_stop_name).filter(|text| !text.is_empty());
    elements.map(|text| TextElement { destinations: destination_ranges(&text), text }).collect()
}

/// Tranches d'un élément qui énumèrent des destinations : ce qui suit un « vers » jusqu'à la mention de
/// sens suivante, la reprise d'un groupe d'arrêts ou l'ouverture d'une plage — la fin de l'élément à
/// défaut. « dans les deux sens » n'introduit aucune destination.
fn destination_ranges(text: &str) -> Vec<(usize, usize)> {
    let mentions: Vec<regex::Match> = DIRECTION_MENTION.find_iter(text).collect();
    let ranges = mentions.iter().enumerate().filter_map(|(position, mention)| {
        if BOTH_DIRECTIONS.is_match(mention.as_str()) {
            return None;
        }
        let start = mention.end();
        let limit = mentions.get(position + 1).map_or(text.len(), regex::Match::start);
        let end = first_index(&GROUP_RESUMPTION, text, start, limit).min(range_start(text, start, limit));
        (end > start).then_some((start, end))
    });
    ranges.collect()
}

/// Ouverture de la plage « de X à Y » qui suit la destination, `limit` à défaut. On coupe au « de » qui
/// précède le « à », et au « à » lui-même si aucun « de » ne le précède : le « de » d'un nom d'arrêt
/// (« Champ de Foire ») coupe ainsi trop tôt plutôt que trop tard, ce qui ne fait que garder un arrêt
/// de plus.
fn range_start(text: &str, start: usize, limit: usize) -> usize {
    let link = first_index(&RANGE_LINK, text, start, limit);
    if link == limit { limit } else { first_index(&RANGE_OPENER, text, start, link) }
}

/// Position de la première occurrence du motif dans [`start`, `limit`[, `limit` à défaut.
fn first_index(pattern: &Regex, text: &str, start: usize, limit: usize) -> usize {
    pattern.find_at(text, start).map_or(limit, |found| found.start().min(limit))
}

/// Vrai si le texte cite ce nom, et seulement dans des tranches de destinations.
fn cited_only_as_destination(name: &str, elements: &[TextElement]) -> bool {
    if name.is_empty() {
        return false;
    }

    let mut cited = false;
    for TextElement { text, destinations } in elements {
        for index in occurrences(text, name) {
            cited = true;
            if !destinations.iter().any(|(start, end)| index >= *start && index + name.len() <= *end) {
                return false;
            }
        }
    }
    cited
}

/// Positions du nom dans le texte normalisé, aux frontières de mots (tout y est séparé par des espaces).
fn occurrences(text: &str, name: &str) -> Vec<usize> {
    let bounded = |index: usize| {
        let (before, after) = (&text[..index], &text[index + name.len()..]);
        (before.is_empty() || before.ends_with(' ')) && (after.is_empty() || after.starts_with(' '))
    };
    let starts = text.char_indices().map(|(index, _)| index).filter(|index| text[*index..].starts_with(name));
    starts.filter(|index| bounded(*index)).collect()
}

/// Vrai si ce nom est le terminus d'un des sens d'une des lignes de l'alerte.
fn is_terminus(name: &str, routes: &[AlertRouteContext]) -> bool {
    let mut headsigns = routes.iter().flat_map(|route| &route.directions).flat_map(|direction| &direction.headsigns);
    headsigns.any(|headsign| *normalize_stop_name(headsign_name(headsign)) == *name)
}

// ---

fn normalize_analysis(raw: &Value) -> AlertAnalysis {
    let Some(stops) = raw["removedStops"].as_array() else { return AlertAnalysis::default() };

    let removed_stops = stops.iter().filter_map(|stop| {
        let stop_name = stop["stopName"].as_str()?;
        let routes = stop["routes"].as_array()?.iter().filter_map(|route| {
            Some(RemovedStopRoute {
                route_id: route["routeId"].as_str()?.to_owned(),
                direction_id: parse_direction(&route["directionId"]),
            })
        });
        let routes: Vec<RemovedStopRoute> = routes.collect();
        (!routes.is_empty()).then(|| RemovedStop {
            stop_name: strip_locality(stop_name).to_owned(),
            to_stop_name: strip_locality(stop["toStopName"].as_str().unwrap_or("")).to_owned(),
            interruption: stop["interruption"] == true,
            routes,
        })
    });

    AlertAnalysis { removed_stops: removed_stops.collect(), periods: parse_periods(&raw["periods"]) }
}

/// Nom d'arrêt débarrassé de la commune d'un headsign (« Hôtel de Ville SOTTEVILLE-LÈS-ROUEN » → « Hôtel
/// de Ville ») : le modèle recopie parfois le terminus fourni en contexte plutôt que le libellé de
/// l'alerte, et ces mots en trop empêchent tout rapprochement avec le nom d'arrêt du GTFS.
///
/// Ne s'applique qu'aux noms qui portent AUSSI des minuscules : un libellé entièrement capitalisé
/// (« GARE RUE VERTE ») est écrit ainsi par l'info trafic, il n'y a là aucune commune à retirer.
fn strip_locality(name: &str) -> &str {
    static LOWERCASE: LazyLock<Regex> = LazyLock::new(|| regex(r"\p{Ll}"));
    if LOWERCASE.is_match(name) { headsign_name(name) } else { name }
}

/// Périodes d'effet, une par plage de dates disjointe. Liste vide = perturbation sans borne connue, donc
/// toujours active — comme une entrée entièrement vide, qu'on écarte à ce titre : la garder au milieu de
/// périodes bornées rendrait l'alerte permanente.
fn parse_periods(raw: &Value) -> Vec<AlertPeriod> {
    let periods = raw.as_array().into_iter().flatten().map(|period| AlertPeriod {
        start: parse_date(&period["start"]),
        end: parse_date(&period["end"]),
        daily_window: parse_daily_window(&period["dailyWindow"]),
    });
    periods.filter(|period| *period != AlertPeriod::default()).collect()
}

/// L'IA renvoie "AAAA-MM-JJ", "AAAA-MM-JJTHH:MM" ou "" (borne inconnue / ouverte).
fn parse_date(value: &Value) -> Option<String> {
    static DATE: LazyLock<Regex> = LazyLock::new(|| regex(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}(T[0-9]{2}:[0-9]{2})?$"));
    value.as_str().filter(|text| DATE.is_match(text)).map(str::to_owned)
}

/// Tranche horaire quotidienne, ignorée si l'une des deux bornes manque (cas courant : perturbation continue).
fn parse_daily_window(value: &Value) -> Option<DailyWindow> {
    static TIME: LazyLock<Regex> = LazyLock::new(|| regex(r"^[0-9]{2}:[0-9]{2}$"));
    let time = |value: &Value| value.as_str().filter(|text| TIME.is_match(text)).map(str::to_owned);
    Some(DailyWindow { from: time(&value["from"])?, to: time(&value["to"])? })
}

fn parse_direction(value: &Value) -> Option<i64> {
    match value.as_str() {
        Some("0") => Some(0),
        Some("1") => Some(1),
        _ => None,
    }
}

/// Le client de l'API, ou `None` sans clé : la détection des arrêts supprimés est alors désactivée.
fn client() -> Option<&'static anthropic::Client> {
    static CLIENT: OnceLock<Option<anthropic::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            if std::env::var("ANTHROPIC_API_KEY").unwrap_or_default().is_empty() {
                eprintln!("✘ ANTHROPIC_API_KEY is not set — skipped-stop detection is disabled.");
                return None;
            }
            let client = ClientBuilder::from_env().timeout(Duration::from_secs(60)).max_retries(3).build();
            client.inspect_err(|cause| eprintln!("✘ Failed to set up the Claude client: {cause}")).ok()
        })
        .as_ref()
}

// Version du schéma/prompt d'analyse : à incrémenter quand la logique change, pour invalider
// proprement les caches existants (ex. ajout des bornes horaires dans la période d'effet).
const ANALYSIS_VERSION: i64 = 12;

/// Le texte et le contexte dont dépend une analyse. C'est la forme déjà écrite dans les caches : elle ne
/// doit pas bouger, sous peine de tout réanalyser.
fn hash_alert(alert: &AlertInput) -> String {
    #[derive(Serialize)]
    struct Hashed<'a> {
        v: i64,
        header: &'a str,
        desc: &'a str,
        routes: &'a [AlertRouteContext],
    }
    // On inclut le contexte des lignes (terminus/sens) : si le GTFS change, l'analyse est
    // ré-invalidée automatiquement pour les seules alertes concernées. `today` est exclu
    // à dessein (les dates extraites sont absolues → pas d'invalidation quotidienne).
    let hashed = Hashed {
        v: ANALYSIS_VERSION,
        header: &alert.header_text,
        desc: &alert.description_text,
        routes: &alert.routes,
    };
    serde_json::to_string(&hashed).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(id: &str, name: &str, headsigns: [&str; 2]) -> AlertRouteContext {
        let direction = |(direction_id, headsign): (usize, &str)| RouteDirection {
            direction_id: direction_id as i64,
            headsigns: vec![headsign.to_owned()],
        };
        AlertRouteContext {
            route_id: id.into(),
            short_name: name.to_owned(),
            directions: headsigns.into_iter().enumerate().map(direction).collect(),
        }
    }

    fn guarded(text: &str, stops: &[(&str, &str)], routes: Vec<AlertRouteContext>) -> Vec<(String, Vec<Option<i64>>)> {
        let removed_stops = stops.iter().map(|(from, to)| RemovedStop {
            stop_name: (*from).into(),
            to_stop_name: (*to).into(),
            interruption: false,
            routes: routes
                .iter()
                .map(|route| RemovedStopRoute { route_id: route.route_id.to_string(), direction_id: Some(1) })
                .collect(),
        });
        let analysis = AlertAnalysis { removed_stops: removed_stops.collect(), periods: Vec::new() };
        let alert = AlertInput {
            id: "1".into(),
            header_text: String::new(),
            description_text: text.into(),
            routes,
            today: "2026-12-22".into(),
        };
        let stops = apply_guards(&analysis, &alert).removed_stops.into_iter();
        stops.map(|stop| (stop.stop_name, stop.routes.iter().map(|route| route.direction_id).collect())).collect()
    }

    #[test]
    fn each_group_takes_the_direction_that_follows_it() {
        let text = "arrêts non desservis Douaumont et Gare de St Etienne vers Gare de St Etienne et de Gare de \
                    St Etienne à Corneille vers Les Bouttières";
        let routes = vec![route("TCAR:42", "42", ["Les Bouttières", "Gare de St Etienne"])];
        let stops = [("Douaumont", ""), ("Gare de St Etienne", "Corneille")];
        let expected = [("Douaumont".to_owned(), vec![Some(1)]), ("Gare de St Etienne".to_owned(), vec![Some(0)])];
        assert_eq!(guarded(text, &stops, routes), expected);
    }

    #[test]
    fn a_direction_is_only_worth_for_the_lines_it_names() {
        let text = "F8 : arrêt non desservi Mairie vers Monod\n43 : déviation dans les deux sens, arrêt Mairie";
        let routes = vec![route("TCAR:08", "F8", ["Monod", "Plateau"]), route("TCAR:43", "43", ["Gare", "Bourg"])];
        assert_eq!(guarded(text, &[("Mairie", "")], routes), [("Mairie".to_owned(), vec![Some(0), None])]);
    }

    #[test]
    fn a_terminus_cited_as_a_destination_is_still_served() {
        let text = "arrêts non desservis Complexe Sportif vers Pôle Multimodal / Tourville et Champ de Foire";
        let routes = vec![
            route("TCAR:03", "F3", ["Pôle Multimodal OISSEL", "Théâtre"]),
            route("TCAR:310", "310", ["Champ de Foire ELBEUF", "Théâtre"]),
        ];
        let stops: Vec<String> = guarded(text, &[("Complexe Sportif", ""), ("Champ de Foire", "")], routes)
            .into_iter()
            .map(|stop| stop.0)
            .collect();
        assert_eq!(stops, ["Complexe Sportif"]);
    }

    #[test]
    fn a_dot_after_an_initial_does_not_split() {
        assert_eq!(
            split_fragments("rue G. Gaillard. Fin, le 12.01.2025"),
            ["rue G. Gaillard", " Fin", " le 12.01.2025"]
        );
    }
}
